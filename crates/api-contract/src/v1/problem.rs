//! RFC 9457 Problem Details shape.
//!
//! `ProblemDetails` is the **wire type** for every error response this API
//! emits.  Its field names, `#[serde(rename)]` annotations,
//! `skip_serializing_if` conditions, and the `application/problem+json`
//! content-type header are a **public contract** enforced by
//! `tests/openapi_canon_compliance.rs` — do not alter them.

use serde::{Deserialize, Serialize};
#[cfg(feature = "openapi")]
use utoipa::ToSchema;

/// RFC 9457 Problem Details
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ProblemDetails {
    /// URI reference identifying the problem type
    #[serde(rename = "type")]
    pub type_uri: String,

    /// Short human-readable summary
    pub title: String,

    /// HTTP status code
    pub status: u16,

    /// Human-readable explanation specific to this occurrence
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,

    /// URI reference identifying the specific occurrence
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,

    /// Additional extension members — RFC 9457 allows arbitrary
    /// problem-type-specific keys to be flattened onto the document. utoipa
    /// describes the `Value` payload as an open `Object`.
    #[serde(
        flatten,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "absent_extensions_as_none"
    )]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<serde_json::Value>))]
    pub extensions: Option<serde_json::Value>,

    /// Validation errors
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errors: Option<Vec<ValidationFieldError>>,
}

/// A flattened field always receives the leftover members as an object, so a
/// body without extension members would otherwise decode as `Some({})`.
fn absent_extensions_as_none<'de, D>(deserializer: D) -> Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let members = serde_json::Value::deserialize(deserializer)?;
    Ok(match &members {
        serde_json::Value::Object(map) if map.is_empty() => None,
        _ => Some(members),
    })
}

/// One structured validation or activation rejection.
///
/// `code` and the location fields are stable machine-readable contracts: a
/// client matches on them rather than parsing `detail`. Exactly one location
/// field is populated — `pointer` when the target is addressable by RFC 6901,
/// `path` when it is a logical workflow element. `expected`, `actual`, and
/// `remediation` are the activation-diagnostic fields — present whenever
/// the rejection came from an activation diagnostic, absent for the
/// request-level validators that have no contract to compare against.
///
/// Flattening these into `detail` prose was the previous shape and it cost
/// every one of them: a client could not tell which rule fired, a UI could not
/// point at the offending element, and an author was told a count rather than
/// what to change.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ValidationFieldError {
    /// Stable machine-readable rejection code.
    pub code: String,
    /// Human-readable message. Never the only place a field appears.
    pub detail: String,
    /// The rule of the form that the value broke, such as `required`.
    ///
    /// `code` says that the settings of a node or a trigger do not fit its
    /// action; this says why, and `detail` is a text to show next to the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    /// RFC 6901 JSON Pointer into the request body, e.g. `/age`.
    ///
    /// Present for request-level validators, which reject a malformed field in
    /// a document whose shape the pointer can actually address. Absent for
    /// activation diagnostics — see [`Self::path`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pointer: Option<String>,

    /// Stable logical path to the offending workflow element, e.g.
    /// `/nodes/fetch_users`.
    ///
    /// Deliberately **not** an RFC 6901 pointer. `nodes` and `connections` are
    /// JSON arrays, so RFC 6901 addresses their elements by index (`/nodes/3`),
    /// and a key-shaped segment does not resolve against the document at all —
    /// which is what the previous `pointer` value claimed to be and was not.
    ///
    /// A key-based path is the stronger contract for a diagnostic. An index
    /// silently changes meaning the moment an author inserts a node above the
    /// offending one, so a stored or diffed diagnostic would point somewhere
    /// else; the author-defined key is the identity the author actually edits
    /// in, and it survives reordering. Node keys are restricted to
    /// `[0-9A-Za-z_.-]`, so they need no escaping.
    ///
    /// After `/nodes/{key}/parameters` and `/trigger_bindings/{key}/config` the
    /// rest is an RFC 6901 pointer into the settings themselves, so
    /// `/nodes/send/parameters/to/0/kind` is the field `/to/0/kind` of the form.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Secret-free description of the contract that was required.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    /// Secret-free description of what was found, or a safe sentinel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual: Option<String>,
    /// Stable, actionable guidance for resolving the rejection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
}

impl ValidationFieldError {
    /// Build a request-level validation error with no contract comparison.
    ///
    /// Request-level validators reject a malformed field rather than a
    /// mismatched contract, so they have no `expected`/`actual` pair to report
    /// and deliberately omit activation-contract fields instead of inventing them.
    #[must_use]
    pub fn field(
        code: impl Into<String>,
        detail: impl Into<String>,
        pointer: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            detail: detail.into(),
            rule: None,
            pointer: Some(pointer.into()),
            path: None,
            expected: None,
            actual: None,
            remediation: None,
        }
    }
}

impl ProblemDetails {
    /// Create a new ProblemDetails
    pub fn new(type_uri: impl Into<String>, title: impl Into<String>, status: u16) -> Self {
        Self {
            type_uri: type_uri.into(),
            title: title.into(),
            status,
            detail: None,
            instance: None,
            extensions: None,
            errors: None,
        }
    }

    /// Add detail message
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// Add instance URI
    pub fn with_instance(mut self, instance: impl Into<String>) -> Self {
        self.instance = Some(instance.into());
        self
    }

    /// Add extension data
    pub fn with_extensions(mut self, extensions: serde_json::Value) -> Self {
        self.extensions = Some(extensions);
        self
    }

    /// Add validation errors
    pub fn with_errors(mut self, errors: Vec<ValidationFieldError>) -> Self {
        self.errors = Some(errors);
        self
    }
}
