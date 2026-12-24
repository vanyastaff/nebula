//! Embedding an admitted record or union inside a larger schema.
//!
//! Conditions and loader dependencies address the submitted value from its root.
//! A schema that was admitted on its own therefore speaks about *its* root, and
//! has to be moved when a derive makes it a member of another record or a union
//! payload. Without that step `field(mode)` in a nested record would read the
//! parent's `mode`.

use nebula_validator::{
    Rule, RuleBuildError, RuleView, ValueRule, foundation::FieldPath as DataPath,
};

use crate::{
    FieldKey, FieldPath, ObjectField, Property, RecordShape, RequiredMode, RootShape, ScalarKind,
    ScalarSchema, SchemaBuilder, SerdeTagging, StringField, UnionShape, ValidSchema,
    ValidationError, ValidationReport, VisibilityMode, context::field_subtree_has_secret,
    field::ModeField,
};

/// Key of the variant selector in the internal `{mode, value}` envelope.
pub(crate) const MODE_SELECTOR_KEY: &str = "mode";

/// Key of the payload in the internal `{mode, value}` envelope.
pub(crate) const MODE_PAYLOAD_KEY: &str = "value";

/// The record as the object declared at `key`, with the rules of the record.
///
/// # Errors
///
/// Returns `schema.condition.rebase` when a rebased condition no longer fits the
/// rule text budget.
#[tracing::instrument(name = "schema.embed.record", level = "trace", skip_all, fields(key = %key))]
pub fn embedded_record(
    key: &FieldKey,
    record: &RecordShape,
) -> Result<ObjectField, ValidationReport> {
    moved_object(record_object(key, record), Location::member(key))
}

/// The record as an object, with every reference still relative to the record.
pub(crate) fn record_object(key: &FieldKey, record: &RecordShape) -> ObjectField {
    let mut object = Property::object(key.clone()).properties(record.properties().to_vec());
    object.rules = record.root_rules().to_vec();
    object
}

/// The object with the conditions that the record around it puts on its field
/// `key`. They hold together with the field's own ones, and they speak about the
/// record around, so nothing moves.
///
/// # Errors
///
/// Returns `derive.unknown_nested_field` when the object has no such field and
/// `schema.condition.rebase` when the conditions together exceed the rule budget.
#[tracing::instrument(name = "schema.embed.narrow", level = "trace", skip_all, fields(key = %key))]
pub fn narrowed_field(
    mut object: ObjectField,
    key: &str,
    visible: Option<Rule>,
    required: Option<Rule>,
) -> Result<ObjectField, ValidationReport> {
    let field = object
        .fields
        .iter_mut()
        .find(|field| field.key().as_str() == key)
        .ok_or_else(|| {
            ValidationError::builder("derive.unknown_nested_field")
                .param("field", key.to_owned())
                .message(format!("`{}` has no field `{key}`", object.key))
                .build()
        })?;
    field.narrow(visible, required).map_err(over_budget)?;
    Ok(object)
}

fn moved_object(mut object: ObjectField, to: Location) -> Result<ObjectField, ValidationReport> {
    let relocation = Relocation {
        from: Location::root(),
        to,
    };
    relocation.move_rules(&mut object.rules)?;
    relocation.apply(object.fields.iter_mut().collect())?;
    Ok(object)
}

/// The object as the payload of the variant it is named after, in the union
/// whose root property is `union_root`.
///
/// # Errors
///
/// Returns `schema.condition.rebase` when a rebased condition no longer fits the
/// rule text budget.
#[tracing::instrument(name = "schema.embed.union_payload", level = "trace", skip_all)]
pub fn union_payload(
    union_root: &FieldKey,
    payload: ObjectField,
) -> Result<ObjectField, ValidationReport> {
    let place = Location::payload(union_root, &payload.key);
    moved_object(payload, place)
}

/// The union as a mode field declared at `key`.
///
/// A mode submits `{"mode": .., "value": ..}`, so serde reads the same value
/// only for an enum tagged that way.
///
/// # Errors
///
/// Returns `derive.unsupported_nested_tagging` for any other tagging and
/// `schema.condition.rebase` when a moved condition no longer fits the rule text
/// budget.
#[tracing::instrument(name = "schema.embed.union", level = "trace", skip_all, fields(key = %key))]
pub fn embedded_union(key: &FieldKey, union: &UnionShape) -> Result<ModeField, ValidationReport> {
    moved_union(key, union, Location::member(key))
}

fn moved_union(
    key: &FieldKey,
    union: &UnionShape,
    to: Location,
) -> Result<ModeField, ValidationReport> {
    let mut mode = mode_field(key, union)?;
    let relocation = Relocation {
        from: Location::member(union.property().key()),
        to,
    };
    relocation.move_rules(&mut mode.rules)?;
    let payloads = mode
        .variants
        .iter_mut()
        .map(|variant| variant.field.as_mut())
        .collect();
    relocation.apply(payloads)?;
    Ok(mode)
}

/// The union as the item, declared at `item`, of the list declared at `list`.
///
/// # Errors
///
/// Returns what [`embedded_union`] does.
#[tracing::instrument(name = "schema.embed.list_item_union", level = "trace", skip_all, fields(key = %list))]
pub fn list_item_union(
    list: &FieldKey,
    item: &FieldKey,
    union: &UnionShape,
) -> Result<ModeField, ValidationReport> {
    moved_union(item, union, Location::row(list))
}

/// The union's mode under a new key; the use site decides whether it is
/// required.
fn mode_field(key: &FieldKey, union: &UnionShape) -> Result<ModeField, ValidationReport> {
    let same_wire = matches!(
        union.tagging(),
        SerdeTagging::Adjacent { tag, content }
            if tag == MODE_SELECTOR_KEY && content == MODE_PAYLOAD_KEY
    );
    let Property::Mode(mode) = union.property() else {
        return Err(unsupported_tagging(key));
    };
    if !same_wire {
        return Err(unsupported_tagging(key));
    }
    let mut mode = mode.clone();
    mode.key = key.clone();
    mode.required = RequiredMode::Never;
    Ok(mode)
}

fn unsupported_tagging(key: &FieldKey) -> ValidationReport {
    ValidationError::builder("derive.unsupported_nested_tagging")
        .param("field", key.as_str().to_owned())
        .message(format!(
            "`{key}` holds an enum, which is submitted as {{\"mode\": .., \"value\": ..}}; \
             tag the enum with #[serde(tag = \"mode\", content = \"value\")]"
        ))
        .build()
        .into()
}

/// The field as a change to a stored value: an optional mode whose variant `set`
/// carries the value and `clear` nothing, which is what
/// [`Patch`](crate::Patch) reads.
///
/// # Errors
///
/// Returns `schema.condition.rebase` when a moved condition no longer fits the
/// rule text budget.
#[tracing::instrument(name = "schema.embed.patch", level = "trace", skip_all, fields(key = %value.key()))]
pub fn patch_field(mut value: Property) -> Result<Property, ValidationReport> {
    let key = value.key().clone();
    let set = FieldKey::new("set")?;
    let mut mode = Property::mode(key.clone()).placeholder("Keep as is");
    // Its own conditions name neighbours in the record and stay where they are.
    value.hand_place_to(&mut mode, set.clone(), "New value");
    Relocation {
        from: Location::member(&key),
        to: Location::payload(&key, &set),
    }
    .apply(vec![&mut value])?;
    Ok(mode
        .variant(set.as_str(), "Set", value)
        .variant_empty("clear", "Clear")
        .into())
}

/// Add the fields and rules of a record that serde reads from the keys of the
/// record around it. They address the same place, so nothing moves.
///
/// # Errors
///
/// Returns `derive.flattened_secret` for a record with a secret: serde copies the
/// values of a flattened record into memory that is not erased, and
/// `derive.flattened_non_record` for a schema without keys of its own.
#[tracing::instrument(name = "schema.embed.flatten", level = "trace", skip_all, fields(kind = ?schema.kind()))]
pub fn flatten_into(
    around: SchemaBuilder,
    schema: &ValidSchema,
) -> Result<SchemaBuilder, ValidationReport> {
    schema.ensure_current_semantics()?;
    let RootShape::Record(record) = schema.root_shape() else {
        return Err(ValidationError::builder("derive.flattened_non_record")
            .message("only a record has fields to flatten")
            .build()
            .into());
    };
    if let Some(field) = record
        .properties()
        .iter()
        .find(|property| field_subtree_has_secret(property))
    {
        return Err(ValidationError::builder("derive.flattened_secret")
            .param("field", field.key().as_str().to_owned())
            .message(format!(
                "`{}` holds a secret, and serde copies the values of a flattened struct into \
                 memory that is not erased; keep the secret in a field of its own",
                field.key()
            ))
            .build()
            .into());
    }
    let around = around.properties(record.properties().iter().cloned());
    Ok(record
        .root_rules()
        .iter()
        .cloned()
        .fold(around, SchemaBuilder::root_rule))
}

/// The text input of a member whose type is a text with rules of its own, such
/// as a date.
///
/// # Errors
///
/// Returns `derive.unsupported_nested_root` for a number, a boolean or null:
/// only a text has a type of its own that a derive meets as a scalar.
pub fn embedded_text(
    key: FieldKey,
    scalar: &ScalarSchema,
) -> Result<StringField, ValidationReport> {
    if scalar.kind() != ScalarKind::String {
        return Err(ValidationError::builder("derive.unsupported_nested_root")
            .message("a nested scalar root cannot be represented by record field derivation")
            .build()
            .into());
    }
    let mut field = Property::string(key);
    for rule in scalar.root_rules() {
        field = match rule.view() {
            RuleView::Value(ValueRule::Format(format)) => field.format(*format),
            _ => field.with_rule(rule.clone()),
        };
    }
    Ok(field)
}

/// The record as the item, declared at `item`, of the list declared at `list`.
///
/// # Errors
///
/// Returns `schema.condition.rebase` when a rebased condition no longer fits the
/// rule text budget.
#[tracing::instrument(name = "schema.embed.list_item", level = "trace", skip_all, fields(key = %list))]
pub fn list_item_record(
    list: &FieldKey,
    item: &FieldKey,
    record: &RecordShape,
) -> Result<ObjectField, ValidationReport> {
    moved_object(record_object(item, record), Location::row(list))
}

pub(crate) fn is_conditional(property: &Property) -> bool {
    let mut references = Vec::new();
    if let VisibilityMode::When(rule) = property.visible() {
        rule.field_references(&mut references);
    }
    if let RequiredMode::When(rule) = property.required() {
        rule.field_references(&mut references);
    }
    for rule in property.rules() {
        rule.field_references(&mut references);
    }
    !references.is_empty()
}

/// One place of a schema, as conditions and as loader dependencies name it.
struct Location {
    /// Address in the evaluated value, where a mode payload is under `value`.
    value: DataPath,
    /// Address in the declaration, where a mode payload is under its variant.
    declaration: FieldPath,
}

impl Location {
    fn root() -> Self {
        Self {
            value: DataPath::root(),
            declaration: FieldPath::root(),
        }
    }

    fn member(key: &FieldKey) -> Self {
        Self {
            value: DataPath::single(key.as_str()),
            declaration: FieldPath::root().join(key.clone()),
        }
    }

    /// The payload of `variant` in the union whose root property is `root`.
    fn payload(root: &FieldKey, variant: &FieldKey) -> Self {
        Self {
            value: DataPath::single(root.as_str()).push(MODE_PAYLOAD_KEY),
            declaration: FieldPath::root().join(root.clone()).join(variant.clone()),
        }
    }

    /// The row of the list at `key` that holds the reader. A declaration has no
    /// segment for it, because the items of a list are anonymous.
    fn row(key: &FieldKey) -> Self {
        let member = Self::member(key);
        Self {
            value: member.value.push(DataPath::SAME_ROW),
            ..member
        }
    }
}

/// Moves every reference below `from` to `to`.
struct Relocation {
    from: Location,
    to: Location,
}

impl Relocation {
    fn move_rules(&self, rules: &mut [Rule]) -> Result<(), ValidationReport> {
        for rule in rules {
            *rule = rule
                .moved(&self.from.value, &self.to.value)
                .map_err(over_budget)?;
        }
        Ok(())
    }

    fn apply(&self, mut pending: Vec<&mut Property>) -> Result<(), ValidationReport> {
        while let Some(property) = pending.pop() {
            property
                .move_conditions(&self.from.value, &self.to.value)
                .map_err(over_budget)?;
            property.move_loader_dependencies(&self.from.declaration, &self.to.declaration);
            match property {
                Property::Object(object) => pending.extend(&mut object.fields),
                Property::List(list) => pending.extend(list.item.as_deref_mut()),
                Property::Mode(mode) => {
                    pending.extend(
                        mode.variants
                            .iter_mut()
                            .map(|variant| variant.field.as_mut()),
                    );
                },
                _ => {},
            }
        }
        Ok(())
    }
}

fn over_budget(error: RuleBuildError) -> ValidationReport {
    ValidationError::builder("schema.condition.rebase")
        .message("a condition of a nested field exceeds the rule budget where it is embedded")
        .source(error)
        .build()
        .into()
}
