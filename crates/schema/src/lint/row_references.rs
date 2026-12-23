//! Refuses a reference to "the same row" from a place that is in no row.
//!
//! `/to/*/kind` means the `kind` of the row that holds the reader. A field
//! outside `to` has no such row, so its condition would never see a value and
//! its option source would never receive one.

use nebula_validator::Rule;

use super::{field_required_rule, field_visible_rule};
use crate::{
    Property, ValuePath,
    embed::MODE_PAYLOAD_KEY,
    error::{ValidationError, ValidationReport},
    field_tree::declared_value_path,
};

/// Check the conditions, rules and option dependencies of every declaration,
/// including anonymous items and variants that no schema path names.
pub(super) fn lint_fields(fields: &[Property], report: &mut ValidationReport) {
    let mut pending: Vec<_> = fields
        .iter()
        .map(|field| (field, ValuePath::single(field.key().as_str())))
        .collect();
    while let Some((field, place)) = pending.pop() {
        let conditions = [field_visible_rule(field), field_required_rule(field)];
        for rule in conditions.into_iter().flatten().chain(field.rules()) {
            lint_rule(rule, &place, report);
        }
        for dependency in field.loader_dependencies() {
            if let Some(reference) = declared_value_path(fields, dependency) {
                lint_reference(&reference, &place, report);
            }
        }
        match field {
            Property::Object(object) => pending.extend(
                object
                    .fields
                    .iter()
                    .map(|child| (child, place.push(child.key().as_str()))),
            ),
            Property::List(list) => pending.extend(
                list.item
                    .as_deref()
                    .map(|item| (item, place.push(ValuePath::SAME_ROW))),
            ),
            Property::Mode(mode) => pending.extend(
                mode.variants
                    .iter()
                    .map(|variant| (variant.field.as_ref(), place.push(MODE_PAYLOAD_KEY))),
            ),
            _ => {},
        }
    }
}

/// Check every reference in `rule`, which stands at `place`.
pub(super) fn lint_rule(rule: &Rule, place: &ValuePath, report: &mut ValidationReport) {
    let mut references = Vec::new();
    rule.field_references(&mut references);
    for reference in references {
        if let Ok(reference) = ValuePath::from_pointer(reference) {
            lint_reference(&reference, place, report);
        }
    }
}

fn lint_reference(reference: &ValuePath, place: &ValuePath, report: &mut ValidationReport) {
    if reference.seen_from(place).is_some() {
        return;
    }
    report.push(
        ValidationError::builder("rule.outside_row")
            .at(place.clone())
            .param("reference", reference.as_str().to_owned())
            .message(format!(
                "`{}` reads the row that holds the field, and this field is in no row of that list",
                reference.as_str()
            ))
            .build(),
    );
}
