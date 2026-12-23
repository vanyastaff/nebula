//! Value-validation rules — operate on a single JSON value, no context.
//!
//! **Strict on JSON type mismatch.** A value rule bound to a JSON kind
//! (`MinLength` → string, `Min` → number, `MinItems` → array, …) returns
//! `ValidationError::type_mismatch` when the input's JSON kind does not
//! match. `null` is a distinct kind and does not match any typed rule —
//! schema layers are expected to filter optional/nullable fields upstream
//! before dispatching rules (see `nebula-schema::validated`). Strictness
//! this boundary prevents schema validation from silently accepting the wrong
//! JSON shape.

use serde::Serialize;

use super::{
    RulePattern, TextFormat,
    helpers::{format_json_number, json_number_cmp},
};
use crate::{
    engine::DiagnosticDisclosure,
    foundation::{Validate, ValidationError, validatable::json_type_name},
    validators::{
        content::{email_regex, url_regex},
        max_length, max_size, min_length, min_size,
    },
};

/// Value-validation rule. Takes a JSON value, returns `Ok` or a
/// `ValidationError` whose `params` include rule-specific placeholders
/// (`{min}`, `{max}`, `{pattern}`, `{allowed}`) for template rendering.
#[derive(Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ValueRule {
    /// String must be at least `n` characters.
    MinLength(usize),
    /// String must be at most `n` characters.
    MaxLength(usize),
    /// String must take at most `n` bytes in UTF-8.
    MaxBytes(usize),
    /// String must have the spelling of the format.
    Format(TextFormat),
    /// String must match the regex.
    Pattern(RulePattern),
    /// Number must be >= bound.
    Min(serde_json::Number),
    /// Number must be <= bound.
    Max(serde_json::Number),
    /// Number must be strictly > bound.
    GreaterThan(serde_json::Number),
    /// Number must be strictly < bound.
    LessThan(serde_json::Number),
    /// Value must be one of the given alternatives (type-matched).
    OneOf(Vec<serde_json::Value>),
    /// Collection must contain at least `n` items.
    MinItems(usize),
    /// Collection must contain at most `n` items.
    MaxItems(usize),
    /// Value must be a valid email address.
    Email,
    /// Value must be a valid URL.
    Url,
}

impl std::fmt::Debug for ValueRule {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::MinLength(_) => "ValueRule::MinLength(<protected>)",
            Self::MaxLength(_) => "ValueRule::MaxLength(<protected>)",
            Self::MaxBytes(_) => "ValueRule::MaxBytes(<protected>)",
            Self::Format(_) => "ValueRule::Format(<protected>)",
            Self::Pattern(_) => "ValueRule::Pattern(<protected>)",
            Self::Min(_) => "ValueRule::Min(<protected>)",
            Self::Max(_) => "ValueRule::Max(<protected>)",
            Self::GreaterThan(_) => "ValueRule::GreaterThan(<protected>)",
            Self::LessThan(_) => "ValueRule::LessThan(<protected>)",
            Self::OneOf(_) => "ValueRule::OneOf(<protected>)",
            Self::MinItems(_) => "ValueRule::MinItems(<protected>)",
            Self::MaxItems(_) => "ValueRule::MaxItems(<protected>)",
            Self::Email => "ValueRule::Email",
            Self::Url => "ValueRule::Url",
        })
    }
}

/// Builds a `type_mismatch` error with the rule-wide `{value}` param so
/// templates can still render the offending input.
fn with_input_value(
    error: ValidationError,
    value: &serde_json::Value,
    disclosure: DiagnosticDisclosure,
) -> ValidationError {
    match disclosure {
        DiagnosticDisclosure::IncludeValue => error.with_param("value", format!("{value}")),
        DiagnosticDisclosure::OmitValue => error,
    }
}

fn type_mismatch(
    value: &serde_json::Value,
    expected: &'static str,
    disclosure: DiagnosticDisclosure,
) -> ValidationError {
    with_input_value(
        ValidationError::type_mismatch("", expected, json_type_name(value)),
        value,
        disclosure,
    )
}

impl ValueRule {
    /// Validates a JSON value against this rule.
    ///
    /// Kind-bound rules (`MinLength`, `MaxLength`, `MaxBytes`, `Pattern`, `Format`,
    /// `Email`, `Url`
    /// → string; `Min`, `Max`, `GreaterThan`, `LessThan` → number;
    /// `MinItems`, `MaxItems` → array) return `ValidationError::type_mismatch`
    /// (code `type_mismatch`, params `expected` / `actual` / `value`) when
    /// the input's JSON kind does not match. Callers that want tolerant
    /// behaviour on mismatched kinds should check the shape upstream — see
    /// `nebula-schema::validated` for the canonical pattern.
    ///
    /// `OneOf` is kind-agnostic: a value that is not in the allowed set
    /// reports `one_of` regardless of kind (mismatched kind is just a
    /// non-member). An empty allowed set rejects every value.
    ///
    /// Rule-specific validation failures carry `params` for
    /// message-template rendering: `{min}`, `{max}`, `{pattern}`,
    /// `{allowed}`, plus always `{value}`.
    ///
    /// Patterns are compiled during construction or deserialization, so invalid
    /// regex configuration cannot reach value evaluation.
    pub fn validate_value(
        &self,
        value: &serde_json::Value,
        disclosure: DiagnosticDisclosure,
    ) -> Result<(), ValidationError> {
        match self {
            Self::MinLength(n) => {
                let s = value
                    .as_str()
                    .ok_or_else(|| type_mismatch(value, "string", disclosure))?;
                min_length(*n).validate(s).map_err(|e| {
                    with_input_value(e.with_param("min", n.to_string()), value, disclosure)
                })
            },
            Self::MaxLength(n) => {
                let s = value
                    .as_str()
                    .ok_or_else(|| type_mismatch(value, "string", disclosure))?;
                max_length(*n).validate(s).map_err(|e| {
                    with_input_value(e.with_param("max", n.to_string()), value, disclosure)
                })
            },
            Self::MaxBytes(n) => {
                let s = value
                    .as_str()
                    .ok_or_else(|| type_mismatch(value, "string", disclosure))?;
                if s.len() > *n {
                    return Err(with_input_value(
                        ValidationError::new("max_bytes", "Must be at most {max} bytes")
                            .with_param("max", n.to_string())
                            .with_param("actual", s.len().to_string()),
                        value,
                        disclosure,
                    ));
                }
                Ok(())
            },
            Self::Format(format) => {
                let s = value
                    .as_str()
                    .ok_or_else(|| type_mismatch(value, "string", disclosure))?;
                if !format.accepts(s) {
                    return Err(with_input_value(
                        ValidationError::invalid_format("", format.as_str()),
                        value,
                        disclosure,
                    ));
                }
                Ok(())
            },
            Self::Pattern(p) => {
                let s = value
                    .as_str()
                    .ok_or_else(|| type_mismatch(value, "string", disclosure))?;
                if !p.is_match(s) {
                    return Err(with_input_value(
                        ValidationError::invalid_format("", "regex")
                            .with_param("pattern", p.as_str().to_owned()),
                        value,
                        disclosure,
                    ));
                }
                Ok(())
            },
            Self::Min(bound) => {
                let ord = json_number_cmp(value, bound)
                    .ok_or_else(|| type_mismatch(value, "number", disclosure))?;
                if ord.is_lt() {
                    return Err(with_input_value(
                        ValidationError::new("min", "Value must be at least {min}")
                            .with_param("min", format_json_number(bound)),
                        value,
                        disclosure,
                    ));
                }
                Ok(())
            },
            Self::Max(bound) => {
                let ord = json_number_cmp(value, bound)
                    .ok_or_else(|| type_mismatch(value, "number", disclosure))?;
                if ord.is_gt() {
                    return Err(with_input_value(
                        ValidationError::new("max", "Value must be at most {max}")
                            .with_param("max", format_json_number(bound)),
                        value,
                        disclosure,
                    ));
                }
                Ok(())
            },
            Self::GreaterThan(bound) => {
                let ord = json_number_cmp(value, bound)
                    .ok_or_else(|| type_mismatch(value, "number", disclosure))?;
                if !ord.is_gt() {
                    return Err(with_input_value(
                        ValidationError::new("greater_than", "Value must be greater than {min}")
                            .with_param("min", format_json_number(bound)),
                        value,
                        disclosure,
                    ));
                }
                Ok(())
            },
            Self::LessThan(bound) => {
                let ord = json_number_cmp(value, bound)
                    .ok_or_else(|| type_mismatch(value, "number", disclosure))?;
                if !ord.is_lt() {
                    return Err(with_input_value(
                        ValidationError::new("less_than", "Value must be less than {max}")
                            .with_param("max", format_json_number(bound)),
                        value,
                        disclosure,
                    ));
                }
                Ok(())
            },
            // OneOf is kind-agnostic: the allowed set defines both the
            // accepted kinds and the accepted values, so a mismatched kind
            // is just "not one of the allowed values" — no need for a
            // separate type_mismatch path.
            Self::OneOf(values) => {
                if values.contains(value) {
                    return Ok(());
                }
                let allowed = values
                    .iter()
                    .map(|v| format!("{v}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                #[expect(
                    clippy::literal_string_with_formatting_args,
                    reason = "{allowed} is a ValidationError message-template placeholder, not a format arg"
                )]
                Err(with_input_value(
                    ValidationError::new("one_of", "Value must be one of {allowed}")
                        .with_param("allowed", allowed),
                    value,
                    disclosure,
                ))
            },
            Self::MinItems(n) => {
                let items = value
                    .as_array()
                    .ok_or_else(|| type_mismatch(value, "array", disclosure))?;
                min_size::<serde_json::Value>(*n)
                    .validate(items.as_slice())
                    .map_err(|e| {
                        with_input_value(e.with_param("min", n.to_string()), value, disclosure)
                    })
            },
            Self::MaxItems(n) => {
                let items = value
                    .as_array()
                    .ok_or_else(|| type_mismatch(value, "array", disclosure))?;
                max_size::<serde_json::Value>(*n)
                    .validate(items.as_slice())
                    .map_err(|e| {
                        with_input_value(e.with_param("max", n.to_string()), value, disclosure)
                    })
            },
            Self::Email => {
                let s = value
                    .as_str()
                    .ok_or_else(|| type_mismatch(value, "string", disclosure))?;
                if !email_regex()?.is_match(s) {
                    return Err(with_input_value(
                        ValidationError::invalid_format("", "email"),
                        value,
                        disclosure,
                    ));
                }
                Ok(())
            },
            Self::Url => {
                let s = value
                    .as_str()
                    .ok_or_else(|| type_mismatch(value, "string", disclosure))?;
                if !url_regex()?.is_match(s) {
                    return Err(with_input_value(
                        ValidationError::invalid_format("", "url"),
                        value,
                        disclosure,
                    ));
                }
                Ok(())
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const DISCLOSURE: DiagnosticDisclosure = DiagnosticDisclosure::IncludeValue;

    #[test]
    fn min_length_ok_and_err() {
        assert!(
            ValueRule::MinLength(3)
                .validate_value(&json!("alice"), DISCLOSURE)
                .is_ok()
        );
        assert!(
            ValueRule::MinLength(3)
                .validate_value(&json!("ab"), DISCLOSURE)
                .is_err()
        );
    }

    #[test]
    fn min_length_rejects_non_string_with_type_mismatch() {
        let err = ValueRule::MinLength(3)
            .validate_value(&json!(42), DISCLOSURE)
            .unwrap_err();
        assert_eq!(err.code.as_ref(), "type_mismatch");
        assert_eq!(err.param("expected"), Some("string"));
        assert_eq!(err.param("actual"), Some("number"));
    }

    #[test]
    fn min_rejects_below_bound() {
        let rule = ValueRule::Min(serde_json::Number::from(10));
        assert!(rule.validate_value(&json!(5), DISCLOSURE).is_err());
        assert!(rule.validate_value(&json!(15), DISCLOSURE).is_ok());
    }

    #[test]
    fn min_rejects_non_number_with_type_mismatch() {
        let err = ValueRule::Min(serde_json::Number::from(10))
            .validate_value(&json!("hi"), DISCLOSURE)
            .unwrap_err();
        assert_eq!(err.code.as_ref(), "type_mismatch");
        assert_eq!(err.param("expected"), Some("number"));
        assert_eq!(err.param("actual"), Some("string"));
    }

    #[test]
    fn min_items_rejects_non_array_with_type_mismatch() {
        let err = ValueRule::MinItems(1)
            .validate_value(&json!("not-an-array"), DISCLOSURE)
            .unwrap_err();
        assert_eq!(err.code.as_ref(), "type_mismatch");
        assert_eq!(err.param("expected"), Some("array"));
    }

    #[test]
    fn email_rejects_non_string_with_type_mismatch() {
        let err = ValueRule::Email
            .validate_value(&json!(42), DISCLOSURE)
            .unwrap_err();
        assert_eq!(err.code.as_ref(), "type_mismatch");
        assert_eq!(err.param("expected"), Some("string"));
    }

    #[test]
    fn one_of_rejects_wrong_type_instead_of_silent_pass() {
        // Issue #264: OneOf(["a","b"]).validate(42) must not silently pass.
        let rule = ValueRule::OneOf(vec![json!("a"), json!("b")]);
        let err = rule.validate_value(&json!(42), DISCLOSURE).unwrap_err();
        assert_eq!(err.code.as_ref(), "one_of");
    }

    #[test]
    fn one_of_empty_rejects() {
        let error = ValueRule::OneOf(vec![])
            .validate_value(&json!("x"), DISCLOSURE)
            .unwrap_err();
        assert_eq!(error.code, "one_of");
    }

    #[test]
    fn null_rejected_as_type_mismatch() {
        let err = ValueRule::MinLength(3)
            .validate_value(&json!(null), DISCLOSURE)
            .unwrap_err();
        assert_eq!(err.code.as_ref(), "type_mismatch");
        assert_eq!(err.param("actual"), Some("null"));
    }

    #[test]
    fn wire_form_scalar_is_tuple() {
        let r = ValueRule::MinLength(3);
        let j = serde_json::to_value(&r).unwrap();
        assert_eq!(j, json!({"min_length": 3}));
    }

    #[test]
    fn wire_form_unit_is_bare_string() {
        let r = ValueRule::Email;
        let j = serde_json::to_value(&r).unwrap();
        assert_eq!(j, json!("email"));
    }

    #[test]
    fn error_injects_params_for_template_rendering() {
        let err = ValueRule::MinLength(3)
            .validate_value(&json!("hi"), DISCLOSURE)
            .unwrap_err();
        assert_eq!(err.param("min"), Some("3"));
    }
}
