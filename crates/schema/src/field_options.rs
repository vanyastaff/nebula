//! Loading the options a form offers for one of its fields.
//!
//! A form addresses a field by where its value sits in the submitted data, so
//! this is the only place that turns such an address back into a declaration.
//! The loader sees the values its field depends on and nothing else: they are
//! what the form knows to ask again for, and what a cache has to be keyed by.

use std::collections::HashSet;

use serde_json::Value;

use crate::{
    AuthoredValue, FieldPath, LoaderContext, LoaderRegistry, LoaderResult, Property, RootShape,
    SelectOption, SerdeTagging, UnionShape, ValidSchema, ValidationError, ValidationReport,
    ValuePath,
    context::projected_values,
    embed::{MODE_PAYLOAD_KEY, MODE_SELECTOR_KEY},
    field::{ModeField, SelectField},
    field_tree::{declared_value_path, push_children},
};

/// A form's request for the options of one field.
///
/// `Debug` never prints the values, which may hold what a user typed into a
/// secret field.
#[derive(Clone)]
#[non_exhaustive]
pub struct FieldOptionsRequest {
    /// JSON Pointer to the field's value in the submitted data, for example
    /// `/recipients/0/channel`. The value itself need not exist yet.
    pub field: String,
    /// The form's current data, in the shape it submits.
    pub values: Value,
    /// Text the user typed to narrow the options.
    pub filter: Option<String>,
    /// Where the previous page ended.
    pub cursor: Option<String>,
    literal: bool,
}

impl std::fmt::Debug for FieldOptionsRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FieldOptionsRequest")
            .field("field", &self.field)
            .field("literal", &self.literal)
            .finish_non_exhaustive()
    }
}

impl FieldOptionsRequest {
    /// Ask for the first page of options of the field at `field`.
    #[must_use]
    pub fn new(field: impl Into<String>, values: Value) -> Self {
        Self {
            field: field.into(),
            values,
            filter: None,
            cursor: None,
            literal: false,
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
    /// This applies no timeout, rate limit or cache; see [`crate::loader`].
    ///
    /// # Errors
    ///
    /// - `field.not_found`: no field has a value at that address.
    /// - `field.type_mismatch`: the field is not a select.
    /// - `loader.missing_config`: the select has only declared options.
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
        request: FieldOptionsRequest,
    ) -> Result<LoaderResult<SelectOption>, ValidationError> {
        let address = ValuePath::from_pointer(&request.field).map_err(|error| {
            ValidationError::builder("field.not_found")
                .message("the field address is not a JSON Pointer")
                .source(error)
                .build()
        })?;
        let select = select_at(self, &address, &request.values)?;
        let loader = select
            .loader
            .as_deref()
            .filter(|key| !key.trim().is_empty())
            .ok_or_else(|| {
                ValidationError::builder("loader.missing_config")
                    .at(address.clone())
                    .message("the field has only declared options")
                    .build()
            })?;
        let values = if request.literal {
            self.values_from_wire(request.values)?
        } else {
            self.authored_from_wire(request.values)?
        };
        let mut context = LoaderContext::new(
            request.field,
            dependency_values(self.properties(), &select.depends_on, &values)?,
        );
        context.filter = request.filter;
        context.cursor = request.cursor;
        registry.load_options(loader, context.projected()).await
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
                    .message(format!("two option sources use the key `{key}`"))
                    .build(),
            );
        }
        let mut pending: Vec<&Property> = self.properties().iter().collect();
        while let Some(property) = pending.pop() {
            let missing = match property {
                Property::Select(field) => field
                    .loader
                    .as_deref()
                    .filter(|key| !registry.has_option_loader(key)),
                Property::Dynamic(field) => field
                    .loader
                    .as_deref()
                    .filter(|key| !registry.has_record_loader(key)),
                _ => None,
            };
            if let Some(key) = missing {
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
}

/// The select whose value sits at `address` in `wire`.
fn select_at<'s>(
    schema: &'s ValidSchema,
    address: &ValuePath,
    wire: &Value,
) -> Result<&'s SelectField, ValidationError> {
    let property = property_at(schema, address, wire).ok_or_else(|| {
        ValidationError::builder("field.not_found")
            .at(address.clone())
            .message("no field has a value at this address")
            .build()
    })?;
    match property {
        Property::Select(select) => Ok(select),
        other => Err(ValidationError::builder("field.type_mismatch")
            .at(address.clone())
            .param("expected", "select")
            .param("actual", other.type_name())
            .message(format!(
                "the field is not a select field (got {})",
                other.type_name()
            ))
            .build()),
    }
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
    values: &AuthoredValue,
) -> Result<AuthoredValue, ValidationError> {
    let mut selected = AuthoredValue::object();
    if depends_on.is_empty() {
        return Ok(selected);
    }
    let projected = projected_values(properties, values)?;
    let paths: Vec<(&FieldPath, ValuePath)> = depends_on
        .iter()
        .filter_map(|path| Some((path, declared_value_path(properties, path)?)))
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
