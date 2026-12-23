//! Embedding an admitted record or union inside a larger schema.
//!
//! Conditions and loader dependencies address the submitted value from its root.
//! A schema that was admitted on its own therefore speaks about *its* root, and
//! has to be moved when a derive makes it a member of another record or a union
//! payload. Without that step `field(mode)` in a nested record would read the
//! parent's `mode`.

use nebula_validator::{RuleBuildError, RuleView, ValueRule, foundation::FieldPath as DataPath};

use crate::{
    FieldKey, FieldPath, Property, RecordShape, RequiredMode, ScalarKind, ScalarSchema,
    SerdeTagging, StringField, UnionShape, ValidationError, ValidationReport, VisibilityMode,
    field::ModeField, field_tree::push_children,
};

/// Key of the variant selector in the internal `{mode, value}` envelope.
pub(crate) const MODE_SELECTOR_KEY: &str = "mode";

/// Key of the payload in the internal `{mode, value}` envelope.
pub(crate) const MODE_PAYLOAD_KEY: &str = "value";

/// The record's fields as members of the object declared at `key`.
///
/// # Errors
///
/// Returns `schema.condition.rebase` when a rebased condition no longer fits the
/// rule text budget.
#[tracing::instrument(name = "schema.embed.record", level = "trace", skip_all, fields(key = %key))]
pub fn embedded_record_fields(
    key: &FieldKey,
    record: &RecordShape,
) -> Result<Vec<Property>, ValidationReport> {
    let mut fields = record.properties().to_vec();
    Relocation {
        from: Location::root(),
        to: Location::member(key),
    }
    .apply(fields.iter_mut().collect())?;
    Ok(fields)
}

/// The fields as the payload of `variant` in the union whose root property is
/// `union_root`.
///
/// # Errors
///
/// Returns `schema.condition.rebase` when a rebased condition no longer fits the
/// rule text budget.
#[tracing::instrument(name = "schema.embed.union_payload", level = "trace", skip_all)]
pub fn union_payload_fields(
    union_root: &FieldKey,
    variant: &FieldKey,
    mut fields: Vec<Property>,
) -> Result<Vec<Property>, ValidationReport> {
    Relocation {
        from: Location::root(),
        to: Location {
            value: DataPath::single(union_root.as_str()).push(MODE_PAYLOAD_KEY),
            declaration: FieldPath::root()
                .join(union_root.clone())
                .join(variant.clone()),
        },
    }
    .apply(fields.iter_mut().collect())?;
    Ok(fields)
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
    let mut mode = mode_field(key, union)?;
    let relocation = Relocation {
        from: Location::member(union.property().key()),
        to: Location::member(key),
    };
    for rule in &mut mode.rules {
        *rule = rule
            .moved(&relocation.from.value, &relocation.to.value)
            .map_err(over_budget)?;
    }
    let payloads = mode
        .variants
        .iter_mut()
        .map(|variant| variant.field.as_mut())
        .collect();
    relocation.apply(payloads)?;
    Ok(mode)
}

/// The union as the item of a list.
///
/// # Errors
///
/// Returns `derive.unsupported_nested_tagging` as [`embedded_union`] does, and
/// `schema.condition.list_item` as [`list_item_fields`] does.
#[tracing::instrument(name = "schema.embed.list_item_union", level = "trace", skip_all, fields(key = %key))]
pub fn list_item_union(key: &FieldKey, union: &UnionShape) -> Result<ModeField, ValidationReport> {
    let mode = mode_field(key, union)?;
    refuse_references(vec![union.property()])?;
    Ok(mode)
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

/// The record's fields as the item of a list.
///
/// # Errors
///
/// Returns `schema.condition.list_item` when any field depends on another one:
/// a reference has a single address, and a list has one value per row.
#[tracing::instrument(name = "schema.embed.list_item", level = "trace", skip_all)]
pub fn list_item_fields(record: &RecordShape) -> Result<Vec<Property>, ValidationReport> {
    refuse_references(record.properties().iter().collect())?;
    Ok(record.properties().to_vec())
}

fn refuse_references(mut pending: Vec<&Property>) -> Result<(), ValidationReport> {
    while let Some(property) = pending.pop() {
        if is_conditional(property) || !property.loader_dependencies().is_empty() {
            return Err(ValidationError::builder("schema.condition.list_item")
                .param("field", property.key().as_str().to_owned())
                .message(
                    "a list item cannot declare conditions or option dependencies between its \
                     own fields",
                )
                .build()
                .into());
        }
        push_children(property, &mut pending);
    }
    Ok(())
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
}

/// Moves every reference below `from` to `to`.
struct Relocation {
    from: Location,
    to: Location,
}

impl Relocation {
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
        .message("a nested condition exceeds the rule budget at its embedded path")
        .source(error)
        .build()
        .into()
}
