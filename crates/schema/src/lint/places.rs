//! Checks that need the place where a rule stands in the submitted value.
//!
//! `/to/*/kind` means the `kind` of the row that holds the reader. A field
//! outside `to` has no such row, so its condition would never see a value and
//! its option source would never receive one.
//!
//! With a field that is always required, `at_least_one` always holds, and
//! `exactly_one` or `at_most_one` forbid every other field of the group.

use nebula_validator::{Rule, RuleView};

use super::{field_required_rule, field_visible_rule};
use crate::{
    Property, RequiredMode, ValuePath,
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
        for rule in conditions.into_iter().flatten() {
            lint_references(rule, &place, report);
        }
        let members = match field {
            Property::Object(object) => object.fields.as_slice(),
            _ => &[],
        };
        for rule in field.rules() {
            lint_rule(rule, members, &place, report);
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

/// Check `rule`, which stands at `place` on a value with these `members`.
pub(super) fn lint_rule(
    rule: &Rule,
    members: &[Property],
    place: &ValuePath,
    report: &mut ValidationReport,
) {
    lint_references(rule, place, report);
    let mut pending = vec![rule.root()];
    while let Some(rule) = pending.pop() {
        match rule.view() {
            RuleView::Relation(relation) if !relation.kind().compares_values() => {
                for field in relation.fields() {
                    if let Some(member) = field.strip_prefix(place)
                        && always_filled(members, &member)
                    {
                        report.push(
                            ValidationError::builder("rule.always_filled")
                                .at(place.clone())
                                .param("reference", field.as_str().to_owned())
                                .message(format!(
                                    "`{}` always has a value, so `{}` has nothing to decide; make \
                                     the field optional or leave it out",
                                    field.as_str(),
                                    relation.kind().as_str()
                                ))
                                .build(),
                        );
                    }
                }
            },
            RuleView::All(children) | RuleView::Any(children) => pending.extend(children),
            RuleView::Not(inner) | RuleView::Described { inner, .. } => pending.push(inner),
            _ => {},
        }
    }
}

/// Whether `path` leads through objects to a field that nobody can leave empty.
/// A required `json` field may still hold `[]`, which counts as no value.
fn always_filled(members: &[Property], path: &ValuePath) -> bool {
    let mut members = members;
    let mut found = false;
    for segment in path.segments() {
        let Some(field) = members
            .iter()
            .find(|field| field.key().as_str() == segment.as_ref())
        else {
            return false;
        };
        if !matches!(field.required(), RequiredMode::Always) || matches!(field, Property::Json(_)) {
            return false;
        }
        found = true;
        members = match field {
            Property::Object(object) => &object.fields,
            _ => &[],
        };
    }
    found
}

fn lint_references(rule: &Rule, place: &ValuePath, report: &mut ValidationReport) {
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
