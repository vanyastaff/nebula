//! Refuses a comparison that cannot come out as the author meant it.
//!
//! With the options `email` and `phone`, `kind == "mail"` names an existing
//! field, so the reference lints pass it, and the field it controls never
//! appears. An order between a date and a number never holds. The author learns
//! about it here instead of the person who fills in the form.

use nebula_validator::{
    Predicate, Relation, Rule, RuleView, TextFormat, ValueRule, foundation::FieldPath as DataPath,
};
use serde_json::Value;

use super::{field_required_rule, field_visible_rule};
use crate::{
    FieldPath, ModeField, Property, SelectField, ValuePath,
    embed::{MODE_PAYLOAD_KEY, MODE_SELECTOR_KEY},
    error::{ValidationError, ValidationReport},
    field_tree::walk_schema_fields,
};

/// Check the visibility, requiredness and value rules of every field.
pub(super) fn lint_field_conditions(fields: &[Property], report: &mut ValidationReport) {
    walk_schema_fields(fields, |node| {
        let conditions = [
            field_visible_rule(node.property),
            field_required_rule(node.property),
        ];
        for rule in conditions
            .into_iter()
            .flatten()
            .chain(node.property.rules())
        {
            lint_rule(rule, fields, &node.path, report);
        }
    });
}

/// Check every comparison in `rule`; `path` is the declaration that holds it.
pub(super) fn lint_rule(
    rule: &Rule,
    fields: &[Property],
    path: &FieldPath,
    report: &mut ValidationReport,
) {
    let mut pending = vec![rule.root()];
    while let Some(rule) = pending.pop() {
        match rule.view() {
            RuleView::Predicate(predicate) => lint_predicate(predicate, fields, path, report),
            RuleView::Relation(relation) if relation.kind().compares_values() => {
                lint_order(relation, fields, path, report);
            },
            RuleView::All(children) | RuleView::Any(children) => pending.extend(children),
            RuleView::Not(inner) | RuleView::Described { inner, .. } => pending.push(inner),
            _ => {},
        }
    }
}

fn lint_predicate(
    predicate: &Predicate,
    fields: &[Property],
    path: &FieldPath,
    report: &mut ValidationReport,
) {
    let (literals, comparison) = match predicate {
        Predicate::Eq(_, value) | Predicate::Ne(_, value) => {
            (std::slice::from_ref(value), Comparison::Whole)
        },
        Predicate::In(_, values) => (values.as_slice(), Comparison::Whole),
        Predicate::Contains(_, value) => (std::slice::from_ref(value), Comparison::Item),
        _ => return,
    };
    let targets = targets_of(predicate.field(), fields);
    if targets.is_empty() {
        return;
    }
    for literal in literals {
        if targets
            .iter()
            .any(|target| target.may_hold(literal, comparison))
        {
            continue;
        }
        report.push(
            ValidationError::builder("rule.impossible_value")
                .at(path.clone())
                .param("reference", predicate.field().as_str())
                .param("value", literal.clone())
                .message(format!(
                    "condition compares `{}` with a value that the field never holds",
                    predicate.field().as_str()
                ))
                .build(),
        );
    }
}

/// What decides which of two values comes first.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Order {
    Size,
    Format(TextFormat),
}

/// Check that each field of `relation` can be compared with the next one.
fn lint_order(
    relation: &Relation,
    fields: &[Property],
    path: &FieldPath,
    report: &mut ValidationReport,
) {
    for pair in relation.fields().windows(2) {
        let [left, right] = [&pair[0], &pair[1]].map(|field| targets_of(field, fields));
        // Another check names a reference that leads nowhere, and one to a secret.
        let elsewhere = |targets: &[Target<'_>]| {
            targets.is_empty()
                || targets
                    .iter()
                    .any(|target| matches!(target, Target::Field(Property::Secret(_))))
        };
        if elsewhere(&left) || elsewhere(&right) {
            continue;
        }
        let comparable = left.iter().any(|left| {
            left.order().is_some_and(|order| {
                right
                    .iter()
                    .any(|right| right.order().is_some_and(|other| other == order))
            })
        });
        if !comparable {
            report.push(
                ValidationError::builder("rule.no_order")
                    .at(path.clone())
                    .param("reference", pair[1].as_str().to_owned())
                    .message(format!(
                        "`{}` cannot compare `{}` with `{}`; both must be numbers, or texts with \
                         one format that has an order, such as `date`",
                        relation.kind().as_str(),
                        pair[0].as_str(),
                        pair[1].as_str()
                    ))
                    .build(),
            );
        }
    }
}

#[derive(Clone, Copy)]
enum Comparison {
    /// The literal is compared with the whole value.
    Whole,
    /// The literal is looked for among the items of the value.
    Item,
}

/// What a predicate address reads.
enum Target<'a> {
    Field(&'a Property),
    /// The key that names the chosen variant.
    Selector(&'a ModeField),
}

/// Whether the address over the submitted value names something declared.
pub(super) fn leads_to_a_field(reference: &str, fields: &[Property]) -> bool {
    DataPath::parse(reference).is_some_and(|path| !targets_of(&path, fields).is_empty())
}

/// Whether the address over the submitted value can read a secret.
pub(super) fn leads_to_a_secret(reference: &DataPath, fields: &[Property]) -> bool {
    targets_of(reference, fields)
        .iter()
        .any(|target| matches!(target, Target::Field(Property::Secret(_))))
}

/// What the address can read; one inside a mode can mean a field of several
/// variants.
fn targets_of<'a>(reference: &DataPath, fields: &'a [Property]) -> Vec<Target<'a>> {
    let segments: Vec<_> = reference.segments().collect();
    let segments: Vec<&str> = segments.iter().map(AsRef::as_ref).collect();
    let mut targets = Vec::new();
    if let Some((key, rest)) = segments.split_first()
        && let Some(field) = fields.iter().find(|field| field.key().as_str() == *key)
    {
        collect_targets(field, rest, &mut targets);
    }
    targets
}

/// Follow the address of a submitted value, in which a mode is
/// `{"mode": key, "value": payload}` and a list item has a position.
fn collect_targets<'a>(field: &'a Property, rest: &[&str], targets: &mut Vec<Target<'a>>) {
    let Some((segment, rest)) = rest.split_first() else {
        targets.push(Target::Field(field));
        return;
    };
    match field {
        Property::Object(object) => {
            if let Some(child) = object
                .fields
                .iter()
                .find(|child| child.key().as_str() == *segment)
            {
                collect_targets(child, rest, targets);
            }
        },
        Property::List(list) => {
            if let Some(item) = list.item.as_deref()
                && (*segment == ValuePath::SAME_ROW
                    || segment.bytes().all(|byte| byte.is_ascii_digit()))
            {
                collect_targets(item, rest, targets);
            }
        },
        Property::Mode(mode) if *segment == MODE_SELECTOR_KEY && rest.is_empty() => {
            targets.push(Target::Selector(mode));
        },
        Property::Mode(mode) if *segment == MODE_PAYLOAD_KEY => {
            let payloads = mode.variants.iter().map(|variant| &variant.field);
            // A variant without a payload has a placeholder for one.
            let payloads =
                payloads.filter(|field| field.key().as_str() != ModeField::EMPTY_PLACEHOLDER_KEY);
            for payload in payloads {
                collect_targets(payload, rest, targets);
            }
        },
        _ => {},
    }
}

impl Target<'_> {
    fn order(&self) -> Option<Order> {
        match self {
            Self::Field(Property::Number(_)) => Some(Order::Size),
            Self::Field(Property::String(text)) => {
                text.rules.iter().find_map(|rule| match rule.view() {
                    // Both are exact numbers in text.
                    RuleView::Value(ValueRule::Format(TextFormat::Int64)) => {
                        Some(Order::Format(TextFormat::Decimal))
                    },
                    RuleView::Value(ValueRule::Format(format)) if format.has_order() => {
                        Some(Order::Format(*format))
                    },
                    _ => None,
                })
            },
            _ => None,
        }
    }

    fn may_hold(&self, literal: &Value, comparison: Comparison) -> bool {
        match (self, comparison) {
            (Self::Selector(mode), Comparison::Whole) => literal
                .as_str()
                .is_some_and(|key| mode.variants.iter().any(|variant| variant.key == key)),
            (Self::Field(Property::Select(select)), comparison) => {
                select_may_hold(select, literal, comparison)
            },
            // A rule can ask whether a component is chosen, not which one.
            (Self::Field(Property::Use(_)), _) => false,
            // An optional field may hold null.
            (Self::Field(_), Comparison::Whole) if literal.is_null() => true,
            (Self::Field(field), Comparison::Whole) => match field {
                Property::String(text) => literal
                    .as_str()
                    .is_some_and(|literal| has_format(&text.rules, literal)),
                Property::Code(_) => literal.is_string(),
                Property::Number(_) => literal.is_number(),
                Property::Boolean(_) => literal.is_boolean(),
                _ => true,
            },
            (Self::Field(Property::List(list)), Comparison::Item) => list
                .item
                .as_deref()
                .is_none_or(|item| Self::Field(item).may_hold(literal, Comparison::Whole)),
            // Part of a text.
            (Self::Selector(_) | Self::Field(_), Comparison::Item) => true,
        }
    }
}

fn select_may_hold(select: &SelectField, literal: &Value, comparison: Comparison) -> bool {
    if select.dynamic || select.allow_custom || select.options.is_empty() {
        return true;
    }
    let offered = |value: &Value| select.options.iter().any(|option| option.value == *value);
    match (comparison, literal) {
        (Comparison::Whole, Value::Null) => true,
        (Comparison::Whole, Value::Array(items)) if select.multiple => items.iter().all(offered),
        (Comparison::Whole, _) if select.multiple => false,
        (Comparison::Whole, _) => offered(literal),
        (Comparison::Item, _) if select.multiple => offered(literal),
        // Part of the text of an option.
        (Comparison::Item, _) => true,
    }
}

/// Whether the text has the spelling that the field requires of its value.
fn has_format(rules: &[Rule], text: &str) -> bool {
    rules.iter().all(|rule| match rule.view() {
        RuleView::Value(ValueRule::Format(format)) => format.accepts(text),
        _ => true,
    })
}
