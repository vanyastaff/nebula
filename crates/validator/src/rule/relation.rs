//! Relations — rules over how many fields of a group have a value.
//!
//! The same can be written as predicates under `any` and `not`, but then a form
//! would have to recognize the pattern to explain it. A relation keeps its name
//! and its fields, so a client can say "fill in one of these" by itself.

use super::{RuleBuildError, context::PredicateContext, predicate::is_filled};
use crate::foundation::{FieldPath, ValidationError};

/// How many fields of a group must have a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum RelationKind {
    /// One field or more.
    AtLeastOne,
    /// One field, not more.
    ExactlyOne,
    /// One field or none.
    AtMostOne,
}

impl RelationKind {
    /// Every kind, for a consumer that must handle all of them.
    pub const ALL: &'static [Self] = &[Self::AtLeastOne, Self::ExactlyOne, Self::AtMostOne];

    /// The name in the wire form, which is also the code of a violation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AtLeastOne => "at_least_one",
            Self::ExactlyOne => "exactly_one",
            Self::AtMostOne => "at_most_one",
        }
    }

    const fn violation(self) -> &'static str {
        match self {
            Self::AtLeastOne => "at least one of the fields must have a value",
            Self::ExactlyOne => "exactly one of the fields must have a value",
            Self::AtMostOne => "at most one of the fields can have a value",
        }
    }

    /// The verdict when at least `filled` fields have a value and at most
    /// `possible` can turn out to have one; `None` while both are open.
    const fn verdict(self, filled: usize, possible: usize) -> Option<bool> {
        match self {
            Self::AtLeastOne if filled >= 1 => Some(true),
            Self::AtLeastOne if possible == 0 => Some(false),
            Self::ExactlyOne if filled > 1 || possible == 0 => Some(false),
            Self::ExactlyOne if filled == 1 && possible == 1 => Some(true),
            Self::AtMostOne if filled > 1 => Some(false),
            Self::AtMostOne if possible <= 1 => Some(true),
            _ => None,
        }
    }
}

/// A group of fields and how many of them must have a value.
///
/// "Has a value" means what [`Predicate::Set`](super::Predicate::Set) means:
/// null, an empty text and an empty list do not count, `false` and `0` do.
///
/// # Examples
///
/// ```
/// use nebula_validator::{PredicateContext, Relation, RelationKind, foundation::FieldPath};
/// use serde_json::json;
/// let contact = Relation::new(
///     RelationKind::AtLeastOne,
///     [FieldPath::single("email"), FieldPath::single("phone")],
/// )?;
/// let filled = PredicateContext::from_json(json!({"phone": "+1"}));
/// assert!(contact.evaluate(&filled).is_ok());
/// let empty = PredicateContext::from_json(json!({"phone": ""}));
/// assert_eq!(contact.evaluate(&empty).unwrap_err().code, "at_least_one");
/// # Ok::<(), nebula_validator::RuleBuildError>(())
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct Relation {
    kind: RelationKind,
    fields: Vec<FieldPath>,
}

impl std::fmt::Debug for Relation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Relation")
            .field("kind", &self.kind)
            .field("fields", &self.fields.len())
            .finish()
    }
}

impl Relation {
    /// Creates a relation over two or more different fields.
    ///
    /// # Errors
    /// Returns [`RuleBuildError::InvalidRelation`] when a field is named twice
    /// or there are fewer than two.
    pub fn new(
        kind: RelationKind,
        fields: impl IntoIterator<Item = FieldPath>,
    ) -> Result<Self, RuleBuildError> {
        let fields = super::constructors::collect_operands(fields)?;
        let repeated = fields
            .iter()
            .enumerate()
            .any(|(index, field)| fields[..index].contains(field));
        if fields.len() < 2 || repeated {
            return Err(RuleBuildError::InvalidRelation);
        }
        Ok(Self { kind, fields })
    }

    /// How many of the fields must have a value.
    #[must_use]
    pub const fn kind(&self) -> RelationKind {
        self.kind
    }

    /// The fields of the group, in the order the author gave.
    #[must_use]
    pub fn fields(&self) -> &[FieldPath] {
        &self.fields
    }

    pub(super) fn fields_mut(&mut self) -> &mut [FieldPath] {
        &mut self.fields
    }

    /// Checks the group against `ctx`.
    ///
    /// A field that waits for an expression can leave the answer open, but does
    /// not have to: two given fields already break `ExactlyOne`.
    ///
    /// # Errors
    /// Returns a violation whose code is [`RelationKind::as_str`] and whose
    /// param `fields` names the group, or an unavailable diagnostic while the
    /// answer depends on a pending field.
    #[tracing::instrument(level = "trace", skip_all, fields(kind = self.kind.as_str()))]
    pub fn evaluate(&self, ctx: &PredicateContext) -> Result<(), ValidationError> {
        let (mut filled, mut pending) = (0, 0);
        for field in &self.fields {
            if ctx.is_pending(field) {
                pending += 1;
            } else if is_filled(ctx, field) {
                filled += 1;
            }
        }
        match self.kind.verdict(filled, filled + pending) {
            Some(true) => Ok(()),
            Some(false) => {
                let fields: Vec<_> = self
                    .fields
                    .iter()
                    .map(|field| ctx.reported(field).as_str().to_owned())
                    .collect();
                Err(
                    ValidationError::new(self.kind.as_str(), self.kind.violation())
                        .with_param("fields", fields.join(", ")),
                )
            },
            None => Err(ValidationError::unavailable(
                "a field of the group is pending resolution",
            )),
        }
    }
}

impl serde::Serialize for Relation {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;

        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry(self.kind.as_str(), &self.fields)?;
        map.end()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        DiagnosticDisclosure, ExecutionMode, Rule,
        engine::{DeferredReason, EvaluationOutcome},
        foundation::ValidationErrorKind,
    };

    fn group(kind: RelationKind) -> Relation {
        Relation::new(kind, ["a", "b", "c"].map(FieldPath::single)).unwrap()
    }

    /// `true` holds, `false` is violated, `None` is open.
    fn verdict(kind: RelationKind, ctx: &PredicateContext) -> Option<bool> {
        match group(kind).evaluate(ctx) {
            Ok(()) => Some(true),
            Err(error) if error.kind() == ValidationErrorKind::Unavailable => None,
            Err(error) => {
                assert_eq!(error.code, kind.as_str());
                assert_eq!(error.param("fields"), Some("/a, /b, /c"));
                Some(false)
            },
        }
    }

    #[test]
    fn counts_the_fields_that_have_a_value() {
        use RelationKind::{AtLeastOne, AtMostOne, ExactlyOne};
        for (value, at_least, exactly, at_most) in [
            (json!({}), false, false, true),
            (json!({"a": null, "b": "", "c": []}), false, false, true),
            (json!({"a": "x"}), true, true, true),
            (json!({"a": false}), true, true, true),
            (json!({"a": "x", "c": 0}), true, false, false),
            (json!({"a": "x", "b": "y", "c": "z"}), true, false, false),
        ] {
            let ctx = PredicateContext::from_json(value.clone());
            assert_eq!(verdict(AtLeastOne, &ctx), Some(at_least), "{value}");
            assert_eq!(verdict(ExactlyOne, &ctx), Some(exactly), "{value}");
            assert_eq!(verdict(AtMostOne, &ctx), Some(at_most), "{value}");
        }
    }

    #[test]
    fn a_pending_field_leaves_open_only_what_it_can_change() {
        use RelationKind::{AtLeastOne, AtMostOne, ExactlyOne};
        for (value, at_least, exactly, at_most) in [
            (json!({}), None, None, Some(true)),
            (json!({"a": "x"}), Some(true), None, None),
            (
                json!({"a": "x", "b": "y"}),
                Some(true),
                Some(false),
                Some(false),
            ),
        ] {
            let ctx = PredicateContext::from_json(value.clone())
                .with_pending_paths([FieldPath::single("c")]);
            assert_eq!(verdict(AtLeastOne, &ctx), at_least, "{value}");
            assert_eq!(verdict(ExactlyOne, &ctx), exactly, "{value}");
            assert_eq!(verdict(AtMostOne, &ctx), at_most, "{value}");
        }
    }

    #[test]
    fn a_withheld_value_counts() {
        let ctx = PredicateContext::from_json(json!({"a": "x"}))
            .with_withheld_paths([FieldPath::single("b")]);
        assert_eq!(verdict(RelationKind::ExactlyOne, &ctx), Some(false));
    }

    #[test]
    fn a_group_needs_two_different_fields() {
        for fields in [vec![], vec!["a"], vec!["a", "b", "a"]] {
            let fields = fields.into_iter().map(FieldPath::single);
            assert_eq!(
                Relation::new(RelationKind::AtMostOne, fields).unwrap_err(),
                RuleBuildError::InvalidRelation
            );
        }
    }

    #[test]
    fn a_rule_keeps_the_group_on_the_wire_and_when_it_moves() {
        for kind in RelationKind::ALL {
            let rule = Rule::relation(group(*kind)).unwrap();
            let wire = serde_json::to_value(&rule).unwrap();
            assert_eq!(wire, json!({ (kind.as_str()): ["/a", "/b", "/c"] }));
            assert_eq!(serde_json::from_value::<Rule>(wire).unwrap(), rule);
            let moved = rule.rebased(&FieldPath::single("mail")).unwrap();
            let mut references = Vec::new();
            moved.field_references(&mut references);
            assert_eq!(references, ["/mail/a", "/mail/b", "/mail/c"]);
        }
        for wire in [
            json!({"at_least_one": ["/a"]}),
            json!({"at_least_one": ["/a", "/a"]}),
            json!({"at_least_one": ["a", "b"]}),
            json!({"at_least_one": "/a"}),
        ] {
            assert!(
                serde_json::from_value::<Rule>(wire.clone()).is_err(),
                "{wire}"
            );
        }
    }

    #[test]
    fn a_rule_without_an_answer_is_deferred_before_the_run_only() {
        let rule = Rule::relation(group(RelationKind::ExactlyOne)).unwrap();
        let ctx = PredicateContext::from_json(json!({"a": "x"}))
            .with_pending_paths([FieldPath::single("b")]);
        let run = |ctx: Option<&PredicateContext>, mode| {
            rule.validate(&json!({}), ctx, mode, DiagnosticDisclosure::IncludeValue)
        };
        for ctx in [Some(&ctx), None] {
            assert_eq!(
                run(ctx, ExecutionMode::StaticOnly).unwrap(),
                EvaluationOutcome::Deferred(vec![DeferredReason::PredicateContext])
            );
            assert_eq!(
                run(ctx, ExecutionMode::Full).unwrap_err().kind(),
                ValidationErrorKind::Unavailable
            );
        }
        assert_eq!(
            rule.matches(&ctx).unwrap_err().kind(),
            ValidationErrorKind::Unavailable
        );
        assert!(
            !rule
                .matches(&PredicateContext::from_json(json!({})))
                .unwrap()
        );
    }
}
