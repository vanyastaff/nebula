//! Embedding an admitted record inside a larger schema.
//!
//! Conditions address the submitted value from its root. A record that was
//! admitted on its own therefore speaks about *its* root, and has to be rebased
//! when a derive makes it a member of another record or a union payload. Without
//! that step `field(mode)` in a nested record would read the parent's `mode`.

use nebula_validator::{RuleBuildError, foundation::FieldPath as DataPath};

use crate::{
    FieldKey, Property, RecordShape, RequiredMode, ValidationError, ValidationReport,
    VisibilityMode,
};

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
    rebase(
        record.properties().to_vec(),
        &DataPath::single(key.as_str()),
    )
}

/// The fields as a payload of the union whose root property is `union_root`.
///
/// # Errors
///
/// Returns `schema.condition.rebase` when a rebased condition no longer fits the
/// rule text budget.
#[tracing::instrument(name = "schema.embed.union_payload", level = "trace", skip_all)]
pub fn union_payload_fields(
    union_root: &FieldKey,
    fields: Vec<Property>,
) -> Result<Vec<Property>, ValidationReport> {
    rebase(
        fields,
        &DataPath::single(union_root.as_str()).push(MODE_PAYLOAD_KEY),
    )
}

/// The record's fields as the item of a list.
///
/// # Errors
///
/// Returns `schema.condition.list_item` when any field depends on another one:
/// a condition has a single address, and a list has one value per row.
#[tracing::instrument(name = "schema.embed.list_item", level = "trace", skip_all)]
pub fn list_item_fields(record: &RecordShape) -> Result<Vec<Property>, ValidationReport> {
    let mut pending: Vec<&Property> = record.properties().iter().collect();
    while let Some(property) = pending.pop() {
        if is_conditional(property) {
            return Err(ValidationError::builder("schema.condition.list_item")
                .param("field", property.key().as_str().to_owned())
                .message("a list item cannot declare conditions between its own fields")
                .build()
                .into());
        }
        push_children(property, &mut pending);
    }
    Ok(record.properties().to_vec())
}

fn is_conditional(property: &Property) -> bool {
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

fn push_children<'a>(property: &'a Property, pending: &mut Vec<&'a Property>) {
    match property {
        Property::Object(object) => pending.extend(&object.fields),
        Property::List(list) => pending.extend(list.item.as_deref()),
        Property::Mode(mode) => {
            pending.extend(mode.variants.iter().map(|variant| variant.field.as_ref()));
        },
        _ => {},
    }
}

fn rebase(mut fields: Vec<Property>, prefix: &DataPath) -> Result<Vec<Property>, ValidationReport> {
    let mut pending: Vec<&mut Property> = fields.iter_mut().collect();
    while let Some(property) = pending.pop() {
        property.rebase_conditions(prefix).map_err(over_budget)?;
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
    Ok(fields)
}

fn over_budget(error: RuleBuildError) -> ValidationReport {
    ValidationError::builder("schema.condition.rebase")
        .message("a nested condition exceeds the rule budget at its embedded path")
        .source(error)
        .build()
        .into()
}
