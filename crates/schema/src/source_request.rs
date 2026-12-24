//! Loading what a form offers for one of its fields while a user fills it in:
//! the options of a select or the fields of a dynamic record.
//!
//! A form addresses a field by where its value sits in the submitted data, so
//! this is the only place that turns such an address back into a declaration.
//! The loader sees the values its field depends on and nothing else: they are
//! what the form knows to ask again for, and what a cache has to be keyed by.

use std::collections::HashSet;

use serde_json::Value;

use crate::{
    AuthoredValue, FieldKey, FieldPath, FormField, FormRoot, LoaderContext, LoaderRegistry,
    LoaderResult, MAX_CHOSEN_VALUES, Property, RedactedLoaderContext, RootShape, Schema,
    SelectOption, SerdeTagging, SourceField, SourceGrant, UnionShape, ValidSchema, ValidationError,
    ValidationReport, ValuePath,
    context::{field_subtree_has_secret, projected_values},
    embed::{MODE_PAYLOAD_KEY, MODE_SELECTOR_KEY, is_conditional},
    field::ModeField,
    field_tree::{declared_value_path, push_children},
    validated::rekeyed,
};

/// A form's request for what the source of one field offers.
///
/// `Debug` never prints the values, which may hold what a user typed into a
/// secret field.
#[non_exhaustive]
pub struct SourceRequest {
    /// JSON Pointer to the field's value in the submitted data, for example
    /// `/recipients/0/channel`. The value itself need not exist yet.
    pub field: String,
    /// The form's current data, in the shape it submits.
    pub values: Value,
    /// Text the user typed to narrow the options.
    pub filter: Option<String>,
    /// Where the previous page ended.
    pub cursor: Option<String>,
    /// Values already chosen in the field, to get their options instead of a
    /// page.
    pub chosen: Vec<Value>,
    literal: bool,
    grant: SourceGrant,
}

impl std::fmt::Debug for SourceRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SourceRequest")
            .field("field", &self.field)
            .field("literal", &self.literal)
            .finish_non_exhaustive()
    }
}

impl SourceRequest {
    /// Ask for the first page of what the field at `field` offers.
    #[must_use]
    pub fn new(field: impl Into<String>, values: Value) -> Self {
        Self {
            field: field.into(),
            values,
            filter: None,
            cursor: None,
            chosen: Vec::new(),
            literal: false,
            grant: SourceGrant::default(),
        }
    }

    /// Narrow the options by text.
    #[must_use]
    pub fn with_filter(mut self, filter: Option<String>) -> Self {
        self.filter = filter;
        self
    }

    /// Continue after a previous page.
    #[must_use]
    pub fn with_cursor(mut self, cursor: Option<String>) -> Self {
        self.cursor = cursor;
        self
    }

    /// Ask for the options of these values instead of a page, unless there are
    /// none. A filter and a cursor do not apply then.
    #[must_use]
    pub fn with_chosen(mut self, chosen: Vec<Value>) -> Self {
        self.chosen = chosen;
        self
    }

    /// Hand the source what [`ValidSchema::source_credential`] says it needs.
    #[must_use]
    pub fn with_grant(mut self, grant: SourceGrant) -> Self {
        self.grant = grant;
        self
    }

    /// Read the values as data whose owner never evaluates expressions, as
    /// [`FormSchema::literal_only`](crate::FormSchema::literal_only) describes.
    #[must_use]
    pub const fn literal_only(mut self) -> Self {
        self.literal = true;
        self
    }
}

impl ValidSchema {
    /// Load one page of options for the select a form shows at `request.field`.
    ///
    /// The loader receives in [`LoaderContext::values`] only what the field
    /// declares in `depends_on`, keyed by the name of the field it comes from,
    /// so a record reads its own neighbours wherever it is embedded. Two
    /// dependencies with the same name are keyed by their full path. A value
    /// that is missing, is an expression or is a secret is left out.
    ///
    /// For [`SourceRequest::chosen`] values the result has the options that the
    /// source found for them, on one page.
    ///
    /// This applies no timeout, rate limit or cache; see [`crate::loader`].
    ///
    /// # Errors
    ///
    /// - `field.not_found`: no field has a value at that address.
    /// - `field.type_mismatch`: the field is not a select.
    /// - `loader.missing_config`: the select has only declared options.
    /// - `loader.too_many_chosen`: more than [`MAX_CHOSEN_VALUES`] values are
    ///   looked up.
    /// - `loader.not_registered`, `loader.failed`, `loader.result_too_large`:
    ///   the loader is unknown, failed or returned too much.
    /// - `union.*`, `value.limit_exceeded`, `recursion_limit`: the values do not
    ///   have the shape of this schema's data or exceed a limit.
    #[tracing::instrument(
        name = "schema.field_options",
        level = "debug",
        skip_all,
        fields(field = %request.field)
    )]
    pub async fn load_field_options(
        &self,
        registry: &LoaderRegistry,
        request: SourceRequest,
    ) -> Result<LoaderResult<SelectOption>, ValidationError> {
        let chosen = request.chosen.clone();
        if chosen.len() > MAX_CHOSEN_VALUES {
            return Err(ValidationError::builder("loader.too_many_chosen")
                .message("too many chosen values in one request")
                .param("limit", MAX_CHOSEN_VALUES as u64)
                .build());
        }
        let (loader, context) = self.source_call(request, "select")?;
        let page = registry.load_options(loader, context).await?;
        if chosen.is_empty() {
            return Ok(page);
        }
        let mut found = page.items;
        found.retain(|option| chosen.contains(&option.value));
        Ok(LoaderResult::done(found))
    }

    /// Load the fields of the dynamic record a form shows at `request.field`.
    ///
    /// The loader receives what it does in
    /// [`load_field_options`](Self::load_field_options). Each returned field
    /// describes one key of the record: `key` is the name to submit the value
    /// under and may be any text.
    ///
    /// # Errors
    ///
    /// Those of [`load_field_options`](Self::load_field_options) for a field that
    /// is not dynamic or names no loader, and `loader.failed` when the loader
    /// returns fields that a form cannot offer or only a page of them.
    #[tracing::instrument(
        name = "schema.record_fields",
        level = "debug",
        skip_all,
        fields(field = %request.field)
    )]
    pub async fn load_record_fields(
        &self,
        registry: &LoaderRegistry,
        request: SourceRequest,
    ) -> Result<Vec<FormField>, ValidationError> {
        let literal = request.literal;
        let (loader, context) = self.source_call(request, "dynamic")?;
        let page = registry.load_records(loader, context).await?;
        let fields = if page.next_cursor.is_some() {
            // A form asks once, so the rest would be missing without a trace.
            Err(ValidationError::builder("loader.failed")
                .message("a record is returned whole, not in pages")
                .build())
        } else {
            record_form(page.items, literal)
        };
        fields.inspect_err(|error| {
            tracing::warn!(
                target: "nebula_schema::loader",
                loader_key = %loader,
                reason = %error.message(),
                "record loader returned unusable fields"
            );
        })
    }

    /// Key of the credential type that the source behind `request.field` works
    /// with, or `None` when it needs no credential.
    ///
    /// The host opens a credential of that type, one the owner of the form was
    /// given, and hands it over with [`SourceRequest::with_grant`].
    ///
    /// # Errors
    ///
    /// Returns `field.not_found` when no field has a value at that address.
    pub fn source_credential(
        &self,
        request: &SourceRequest,
    ) -> Result<Option<&str>, ValidationError> {
        let (_, property) = self.source_property(request)?;
        Ok(property.loader_credential())
    }

    /// The field that a form shows at `request.field`.
    fn source_property(
        &self,
        request: &SourceRequest,
    ) -> Result<(ValuePath, &Property), ValidationError> {
        let address = ValuePath::from_pointer(&request.field).map_err(|error| {
            ValidationError::builder("field.not_found")
                .message("the field address is not a JSON Pointer")
                .source(error)
                .build()
        })?;
        let property = property_at(self, &address, &request.values).ok_or_else(|| {
            ValidationError::builder("field.not_found")
                .at(address.clone())
                .message("no field has a value at this address")
                .build()
        })?;
        Ok((address, property))
    }

    /// The loader behind the field of type `expected` at `request.field`, and
    /// what it may see.
    fn source_call(
        &self,
        request: SourceRequest,
        expected: &'static str,
    ) -> Result<(&str, RedactedLoaderContext), ValidationError> {
        let (address, property) = self.source_property(&request)?;
        if property.type_name() != expected {
            return Err(ValidationError::builder("field.type_mismatch")
                .at(address)
                .param("expected", expected)
                .param("actual", property.type_name())
                .message(format!(
                    "the field is not a {expected} field (got {})",
                    property.type_name()
                ))
                .build());
        }
        let loader = property
            .loader_key()
            .filter(|key| !key.trim().is_empty())
            .ok_or_else(|| {
                ValidationError::builder("loader.missing_config")
                    .at(address.clone())
                    .message("the field has no source")
                    .build()
            })?;
        let values = if request.literal {
            self.values_from_wire(request.values)?
        } else {
            self.authored_from_wire(request.values)?
        };
        let mut context = LoaderContext::new(
            request.field,
            dependency_values(
                self.properties(),
                property.loader_dependencies(),
                &evaluated_address(self, &address),
                &values,
            )?,
        );
        if request.chosen.is_empty() {
            context.filter = request.filter;
            context.cursor = request.cursor;
        }
        context.chosen = request.chosen;
        Ok((loader, context.projected(request.grant)))
    }

    /// Check that `registry` can serve every loader this schema names.
    ///
    /// A form offers what the schema names, so the owner of both runs this once,
    /// when it admits the component, instead of failing in front of a user.
    ///
    /// # Errors
    ///
    /// Reports `loader.not_registered` for a missing loader and
    /// `loader.duplicate_key` for a key two different sources claim.
    pub fn check_loaders(&self, registry: &LoaderRegistry) -> Result<(), ValidationReport> {
        let mut report = ValidationReport::new();
        for key in registry.conflicts() {
            report.push(
                ValidationError::builder("loader.duplicate_key")
                    .param("loader", key.to_owned())
                    .message(format!("two sources use the key `{key}`"))
                    .build(),
            );
        }
        let mut pending: Vec<&Property> = self.properties().iter().collect();
        while let Some(property) = pending.pop() {
            let registered = |key: &str| match property {
                Property::Dynamic(_) => registry.has_record_loader(key),
                _ => registry.has_option_loader(key),
            };
            if let Some(key) = property.loader_key().filter(|key| !registered(key)) {
                report.push(
                    ValidationError::builder("loader.not_registered")
                        .param("field", property.key().as_str().to_owned())
                        .param("loader", key.to_owned())
                        .message(format!(
                            "field `{}` names the loader `{key}`, which is not registered",
                            property.key()
                        ))
                        .build(),
                );
            }
            push_children(property, &mut pending);
        }
        if report.has_errors() {
            return Err(report);
        }
        Ok(())
    }

    /// Check that the owner of the schema can give each source its credential.
    ///
    /// `slots` are the keys of the credential types that the owner has slots for,
    /// a key once for every slot. Its admission runs this next to
    /// [`check_loaders`](Self::check_loaders).
    ///
    /// # Errors
    ///
    /// Reports `loader.no_credential_slot` for a source whose credential type has
    /// no slot, and `loader.ambiguous_credential_slot` for one with several, of
    /// which the form could not tell the right one.
    pub fn check_source_credentials<'a>(
        &self,
        slots: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), ValidationReport> {
        let slots: Vec<&str> = slots.into_iter().collect();
        let mut report = ValidationReport::new();
        let mut pending: Vec<&Property> = self.properties().iter().collect();
        while let Some(property) = pending.pop() {
            push_children(property, &mut pending);
            let Some(credential) = property.loader_credential() else {
                continue;
            };
            let (code, count) = match slots.iter().filter(|slot| **slot == credential).count() {
                0 => ("loader.no_credential_slot", "no slot"),
                1 => continue,
                _ => ("loader.ambiguous_credential_slot", "more than one slot"),
            };
            report.push(
                ValidationError::builder(code)
                    .param("field", property.key().as_str().to_owned())
                    .param("credential", credential.to_owned())
                    .message(format!(
                        "the source of field `{}` works with a credential of type \
                         `{credential}`, for which there is {count}",
                        property.key()
                    ))
                    .build(),
            );
        }
        if report.has_errors() {
            return Err(report);
        }
        Ok(())
    }
}

/// Describe the fields a source returned the way the form describes its own.
fn record_form(fields: Vec<SourceField>, literal: bool) -> Result<Vec<FormField>, ValidationError> {
    // Messages never quote a field: its name is the provider's data.
    let unusable =
        |message: &'static str| ValidationError::builder("loader.failed").message(message);
    let mut names = Vec::with_capacity(fields.len());
    let mut seen = HashSet::with_capacity(fields.len());
    let mut schema = Schema::builder();
    for (index, SourceField { name, property }) in fields.into_iter().enumerate() {
        if name.is_empty() {
            return Err(unusable("a returned field has no name").build());
        }
        if !seen.insert(name.clone()) {
            return Err(unusable("two returned fields have the same name").build());
        }
        if field_subtree_has_secret(&property) {
            return Err(unusable(
                "a returned field holds a secret, which only a declared field protects",
            )
            .build());
        }
        if refers_elsewhere(&property) {
            return Err(
                unusable("a returned field has a source or a condition of its own").build(),
            );
        }
        names.push((name, property.label().is_some()));
        // Names are free text and keys are identifiers, so admission sees a
        // stand-in for each name.
        schema = schema.property(rekeyed(property, FieldKey::new(format!("field_{index}"))?));
    }
    let form = schema
        .build()
        .map_err(|report| {
            unusable("a returned field is not a valid declaration")
                .private_source(report)
                .build()
        })?
        .form()
        .map_err(|error| {
            unusable("a returned field cannot be shown in a form")
                .private_source(error)
                .build()
        })?;
    let form = if literal { form.literal_only() } else { form };
    let FormRoot::Fields { mut fields } = form.root else {
        return Ok(Vec::new());
    };
    for (field, (name, labelled)) in fields.iter_mut().zip(names) {
        if !labelled {
            field.label.clone_from(&name);
        }
        field.key = name;
    }
    Ok(fields)
}

/// Whether anything in `property` needs a value outside it or a loader.
fn refers_elsewhere(property: &Property) -> bool {
    let mut pending = vec![property];
    while let Some(property) = pending.pop() {
        if is_conditional(property) || property.loader_key().is_some() {
            return true;
        }
        push_children(property, &mut pending);
    }
    false
}

/// Walks the declaration and the value together, because only the value says
/// which variant of a mode is chosen.
fn property_at<'s>(
    schema: &'s ValidSchema,
    address: &ValuePath,
    wire: &Value,
) -> Option<&'s Property> {
    let mut segments = address.segments();
    let first = segments.next()?;
    let mut property = match schema.root_shape() {
        RootShape::Union(union) => union_payload(union, &first, wire)?,
        _ => named(schema.properties(), &first)?,
    };
    let mut value = wire.get(first.as_ref());
    for segment in segments {
        property = match property {
            Property::Object(object) => named(&object.fields, &segment)?,
            Property::List(list) => {
                segment.parse::<usize>().ok()?;
                list.item.as_deref()?
            },
            Property::Mode(mode) if segment == MODE_PAYLOAD_KEY => {
                let chosen = value.and_then(|value| value.get(MODE_SELECTOR_KEY));
                payload(mode, chosen.and_then(Value::as_str))?
            },
            _ => return None,
        };
        value = value.and_then(|value| child(value, &segment));
    }
    Some(property)
}

/// The submitted `address` in the value that dependencies are read from, which
/// keeps the payload of a root union in its `{mode, value}` envelope.
fn evaluated_address(schema: &ValidSchema, address: &ValuePath) -> ValuePath {
    let RootShape::Union(union) = schema.root_shape() else {
        return address.clone();
    };
    let payload = ValuePath::single(union.property().key().as_str()).push(MODE_PAYLOAD_KEY);
    // The first submitted segment names the payload in serde's shape.
    address
        .segments()
        .skip(1)
        .fold(payload, |path, segment| path.push(segment))
}

fn named<'s>(properties: &'s [Property], key: &str) -> Option<&'s Property> {
    properties
        .iter()
        .find(|property| property.key().as_str() == key)
}

fn payload<'s>(mode: &'s ModeField, chosen: Option<&str>) -> Option<&'s Property> {
    let chosen = chosen.or(mode.default_variant.as_deref())?;
    mode.variants
        .iter()
        .find(|variant| variant.key == chosen)
        .map(|variant| variant.field.as_ref())
}

/// The payload property a root union keeps under `key` in serde's shape.
fn union_payload<'s>(union: &'s UnionShape, key: &str, wire: &Value) -> Option<&'s Property> {
    let Property::Mode(mode) = union.property() else {
        return None;
    };
    match union.tagging() {
        SerdeTagging::External => payload(mode, Some(key)),
        SerdeTagging::Adjacent { tag, content } if content == key => {
            payload(mode, wire.get(tag).and_then(Value::as_str))
        },
        SerdeTagging::Adjacent { .. } => None,
    }
}

fn child<'v>(value: &'v Value, segment: &str) -> Option<&'v Value> {
    match value {
        Value::Array(items) => items.get(segment.parse::<usize>().ok()?),
        other => other.get(segment),
    }
}

fn dependency_values(
    properties: &[Property],
    depends_on: &[FieldPath],
    reader: &ValuePath,
    values: &AuthoredValue,
) -> Result<AuthoredValue, ValidationError> {
    let mut selected = AuthoredValue::object();
    if depends_on.is_empty() {
        return Ok(selected);
    }
    let projected = projected_values(properties, values)?;
    let paths: Vec<(&FieldPath, ValuePath)> = depends_on
        .iter()
        .filter_map(|path| {
            let value = declared_value_path(properties, path)?;
            Some((path, value.seen_from(reader)?.into_owned()))
        })
        .collect();
    let mut seen = HashSet::new();
    let shared: HashSet<_> = paths
        .iter()
        .filter_map(|(_, path)| path.last_segment())
        .filter(|name| !seen.insert(name.clone()))
        .collect();
    for (declared, path) in &paths {
        let Some(name) = path.last_segment() else {
            continue;
        };
        let Some(value) = projected.pointer(path.as_str()) else {
            continue;
        };
        let name = if shared.contains(&name) {
            declared.to_string()
        } else {
            name.into_owned()
        };
        selected.insert_data(name, value.clone())?;
    }
    Ok(selected)
}
