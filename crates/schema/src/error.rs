//! Unified structured error type for schema build, lint, validation, and resolution.

use std::{borrow::Cow, fmt, sync::Arc};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use nebula_validator::foundation::FieldPath as ValuePath;

use crate::path::FieldPath;

/// Severity of a single issue.
#[non_exhaustive]
#[derive(Copy, Clone, PartialEq, Eq, Debug, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// A hard error that must be resolved.
    Error,
    /// A non-fatal advisory warning.
    Warning,
}

impl<'de> Deserialize<'de> for Severity {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // Forward-compatible AND fail-closed. `Severity` is `#[non_exhaustive]`,
        // so a newer writer may emit a value this version does not know. We do not
        // fail the parse — `ValidationReport` is `#[serde(transparent)]`, so a
        // derived "unknown variant" error would poison the *whole* report. But an
        // unknown severity is read as `Error`, NOT `Warning`: a future severity
        // could be *more* severe than `Error`, and the validation gate stops on
        // `has_errors()` — downgrading an unknown (possibly blocking) issue to an
        // advisory `Warning` would let the gate fail OPEN. Over-blocking on an
        // unrecognized severity is the safe direction; under-blocking is not.
        let raw = Cow::<str>::deserialize(d)?;
        Ok(match raw.as_ref() {
            "warning" => Self::Warning,
            _ => Self::Error,
        })
    }
}

/// A single structured validation or schema issue.
///
/// Serializable for wire transport (API responses, cross-process error
/// propagation): `code` is the stable machine-readable vocabulary
/// ([`STANDARD_CODES`]) and `path`/`severity`/`params`/`message` are the
/// client-facing payload. The internal `source` cause chain is **not** part of
/// the wire contract — it is `#[serde(skip)]` (a `dyn Error` has no serialized
/// form and is debug-only), so a deserialized error has `source: None`.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ValidationError(Box<ValidationErrorDetails>);

#[derive(Clone, Serialize, Deserialize)]
struct ValidationErrorDetails {
    /// Machine-readable issue code (e.g. `"required"`, `"type_mismatch"`,
    /// or a validator-native rule code such as `"max_length"`).
    code: Cow<'static, str>,
    /// Path within the schema where the issue was observed.
    path: ValuePath,
    /// Severity level of this issue.
    severity: Severity,
    /// Structured key-value parameters for the issue (e.g. `max`, `actual`).
    params: Arc<[(Cow<'static, str>, Value)]>,
    /// Human-readable message describing the issue.
    message: Cow<'static, str>,
    /// Optional underlying cause — debug-only, not serialized (a `dyn Error`
    /// has no wire form; a deserialized error always has `source: None`).
    #[serde(skip)]
    source: Option<Arc<dyn std::error::Error + Send + Sync>>,
}

// Retain a typed cause internally without letting diagnostic-chain traversal
// publish payloads embedded by a parser or deserializer in its error text.
struct RedactedCause<E>(E);

impl<E> fmt::Debug for RedactedCause<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedactedCause")
            .field("cause_type", &std::any::type_name_of_val(&self.0))
            .finish_non_exhaustive()
    }
}

impl<E> fmt::Display for RedactedCause<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("diagnostic details contain private input")
    }
}

impl<E: fmt::Debug> std::error::Error for RedactedCause<E> {}

impl ValidationError {
    /// Machine-readable code, including validator-native and plugin codes.
    #[must_use]
    pub fn code(&self) -> &str {
        &self.0.code
    }

    /// Location of the issue in the value or schema tree.
    #[must_use]
    pub fn path(&self) -> &ValuePath {
        &self.0.path
    }

    /// Whether the issue prevents validation from succeeding.
    #[must_use]
    pub fn severity(&self) -> Severity {
        self.0.severity
    }

    /// Structured diagnostic parameters.
    #[must_use]
    pub fn params(&self) -> &[(Cow<'static, str>, Value)] {
        &self.0.params
    }

    /// Human-readable diagnostic message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.0.message
    }

    /// Reattach an issue at a boundary without discarding its parameters or cause.
    #[must_use]
    pub fn at(mut self, path: impl Into<ValuePath>) -> Self {
        self.0.path = path.into();
        self
    }

    /// Reclassify an issue while retaining all diagnostic context.
    #[must_use]
    pub fn with_code(mut self, code: impl Into<Cow<'static, str>>) -> Self {
        self.0.code = code.into();
        self
    }

    /// Begin building a new `ValidationError` with the given machine-readable code.
    ///
    /// Returns a [`ValidationErrorBuilder`] — call `.build()` to finalise.
    ///
    /// # Example
    ///
    /// ```rust
    /// use nebula_schema::{FieldPath, ValidationError};
    ///
    /// let err = ValidationError::builder("required")
    ///.at(FieldPath::parse("user.email").unwrap())
    ///.message("field is required")
    ///.build();
    ///
    /// assert_eq!(err.code(), "required");
    /// ```
    pub fn builder(code: impl Into<Cow<'static, str>>) -> ValidationErrorBuilder {
        let code = code.into();
        // Default message = code so that build() without.message() produces
        // "[code]: code" rather than "[code]: " (empty message looks broken).
        let default_message = code.clone();
        ValidationErrorBuilder {
            code,
            path: ValuePath::root(),
            severity: Severity::Error,
            params: Vec::new(),
            message: default_message,
            source: None,
        }
    }

    /// Build `field.not_found` for a schema path lookup miss.
    #[must_use]
    pub(crate) fn field_not_found(path: FieldPath) -> Self {
        let key = path.to_string();
        Self::builder("field.not_found")
            .at(path)
            .param("key", Value::String(key.clone()))
            .message(format!("field `{key}` not found in schema"))
            .build()
    }

    /// Build `field.type_mismatch` when a field exists but is the wrong kind.
    #[must_use]
    pub(crate) fn field_type_mismatch(path: FieldPath, expected: &str, actual: &str) -> Self {
        let key = path.to_string();
        Self::builder("field.type_mismatch")
            .at(path)
            .param("key", Value::String(key.clone()))
            .param("expected", Value::String(expected.to_owned()))
            .param("actual", Value::String(actual.to_owned()))
            .message(format!(
                "field `{key}` is not a {expected} field (got {actual})"
            ))
            .build()
    }

    /// Build `loader.missing_config` when a loader-backed field has no loader key.
    #[must_use]
    pub(crate) fn loader_missing_config(path: FieldPath) -> Self {
        let key = path.to_string();
        Self::builder("loader.missing_config")
            .at(path)
            .param("key", Value::String(key.clone()))
            .message(format!("field `{key}` has no loader configured"))
            .build()
    }

    /// Build `invalid_key` with a caller-supplied detail message.
    #[must_use]
    pub(crate) fn invalid_key(path: FieldPath, key: &str, detail: impl fmt::Display) -> Self {
        Self::builder("invalid_key")
            .at(path)
            .param("key", Value::String(key.to_owned()))
            .message(format!("invalid key `{key}`: {detail}"))
            .build()
    }
}

impl fmt::Debug for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValidationError")
            .field("code", &self.code())
            .field("path", self.path())
            .field("severity", &self.severity())
            .field("params", &self.params())
            .field("message", &self.message())
            .field("has_source", &self.0.source.is_some())
            .finish()
    }
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.path().is_root() {
            write!(f, "[{}]: {}", self.code(), self.message())
        } else {
            write!(
                f,
                "[{}] at {}: {}",
                self.code(),
                self.path(),
                self.message()
            )
        }
    }
}

impl std::error::Error for ValidationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0
            .source
            .as_deref()
            .map(|e| e as &(dyn std::error::Error + 'static))
    }
}

/// Builder for [`ValidationError`].
#[must_use = "call .build() to produce a ValidationError"]
#[derive(Debug)]
pub struct ValidationErrorBuilder {
    code: Cow<'static, str>,
    path: ValuePath,
    severity: Severity,
    params: Vec<(Cow<'static, str>, Value)>,
    message: Cow<'static, str>,
    source: Option<Arc<dyn std::error::Error + Send + Sync>>,
}

impl ValidationErrorBuilder {
    /// Set the path at which the error occurred.
    #[must_use = "builder methods must be chained or built"]
    pub fn at(mut self, path: impl Into<ValuePath>) -> Self {
        self.path = path.into();
        self
    }
    /// Downgrade severity to [`Severity::Warning`].
    #[must_use = "builder methods must be chained or built"]
    pub const fn warn(mut self) -> Self {
        self.severity = Severity::Warning;
        self
    }
    /// Set the human-readable message.
    #[must_use = "builder methods must be chained or built"]
    pub fn message(mut self, msg: impl Into<Cow<'static, str>>) -> Self {
        self.message = msg.into();
        self
    }
    /// Attach a named parameter to the error.
    #[must_use = "builder methods must be chained or built"]
    pub fn param(mut self, key: &'static str, value: impl Into<Value>) -> Self {
        self.params.push((Cow::Borrowed(key), value.into()));
        self
    }
    /// Attach an underlying error cause.
    #[must_use = "builder methods must be chained or built"]
    pub fn source<E>(mut self, err: E) -> Self
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        self.source = Some(Arc::new(err));
        self
    }

    pub(crate) fn private_source<E>(mut self, error: E) -> Self
    where
        E: std::error::Error + Send + Sync + 'static,
    {
        self.source = Some(Arc::new(RedactedCause(error)));
        self
    }
    /// Finalise and return the [`ValidationError`].
    #[must_use]
    pub fn build(self) -> ValidationError {
        ValidationError(Box::new(ValidationErrorDetails {
            code: self.code,
            path: self.path,
            severity: self.severity,
            params: self.params.into(),
            message: self.message,
            source: self.source,
        }))
    }
}

/// Accumulates [`ValidationError`] issues produced during schema build, lint, or validation.
///
/// Serializes **transparently** as a flat JSON array of [`ValidationError`] — a
/// report *is* its list of issues — so a wire payload is `[{…}, {…}]`, not
/// `{"issues": […]}`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ValidationReport {
    issues: Vec<ValidationError>,
}

impl ValidationReport {
    /// Create an empty report.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    /// Append an issue to the report.
    pub fn push(&mut self, issue: ValidationError) {
        self.issues.push(issue);
    }
    /// Iterate over hard errors only.
    pub fn errors(&self) -> impl Iterator<Item = &ValidationError> {
        self.issues
            .iter()
            .filter(|i| i.severity() == Severity::Error)
    }
    /// Iterate over warnings only.
    pub fn warnings(&self) -> impl Iterator<Item = &ValidationError> {
        self.issues
            .iter()
            .filter(|i| i.severity() == Severity::Warning)
    }
    /// Iterate over all issues regardless of severity.
    pub fn iter(&self) -> impl Iterator<Item = &ValidationError> {
        self.issues.iter()
    }
    /// Iterate over issues whose path starts with `prefix`.
    pub fn at_path(&self, prefix: &ValuePath) -> impl Iterator<Item = &ValidationError> {
        let prefix = prefix.clone();
        self.issues
            .iter()
            .filter(move |i| i.path().starts_with(&prefix))
    }
    /// Returns `true` if the report contains at least one hard error.
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.errors().next().is_some()
    }
    /// Returns `true` if the report contains at least one warning.
    #[must_use]
    pub fn has_warnings(&self) -> bool {
        self.warnings().next().is_some()
    }
    /// Total number of issues (errors + warnings).
    #[must_use]
    pub const fn len(&self) -> usize {
        self.issues.len()
    }
    /// Returns `true` when the report has no issues.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.issues.is_empty()
    }
}

impl From<ValidationError> for ValidationReport {
    fn from(err: ValidationError) -> Self {
        let mut r = Self::new();
        r.push(err);
        r
    }
}

impl Extend<ValidationError> for ValidationReport {
    fn extend<I: IntoIterator<Item = ValidationError>>(&mut self, iter: I) {
        self.issues.extend(iter);
    }
}

impl IntoIterator for ValidationReport {
    type Item = ValidationError;
    type IntoIter = std::vec::IntoIter<ValidationError>;
    fn into_iter(self) -> Self::IntoIter {
        self.issues.into_iter()
    }
}

impl fmt::Display for ValidationReport {
    /// Formats the report as a newline-separated list of issues.
    ///
    /// Each line is the `Display` of the individual [`ValidationError`].
    /// An empty report formats as `"(no issues)"`.
    ///
    /// # Example
    ///
    /// ```rust
    /// use nebula_schema::{FieldPath, ValidationError, ValidationReport};
    ///
    /// let mut report = ValidationReport::new();
    /// report.push(
    /// ValidationError::builder("required")
    ///.at(FieldPath::parse("name").unwrap())
    ///.message("field is required")
    ///.build(),
    /// );
    ///
    /// let text = report.to_string();
    /// assert!(text.contains("[required]"));
    /// assert!(text.contains("name"));
    /// ```
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.issues.is_empty() {
            return write!(f, "(no issues)");
        }
        for (i, issue) in self.issues.iter().enumerate() {
            if i > 0 {
                writeln!(f)?;
            }
            write!(f, "{issue}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ValidationReport {}

/// Discoverable built-in diagnostic codes emitted by schema operations.
///
/// Two provenances:
/// - **Schema-owned structural codes** — emitted by the schema crate itself
///   (`required`, `type_mismatch`, `items.*`, `option.*`, `mode.*`,
///   `expression.*`, and all build-time/lint codes). Stable.
/// - **Rule-failure codes** — produced by `nebula-validator` and surfaced
///   verbatim (no namespace remap). A failing length/range/format rule
///   reports the validator-native `min_length` / `max_length` / `min` /
///   `max` / `invalid_format`. This replaced the former schema-side
///   `length.*` / `range.*` / `pattern` / `url` / `email` remap.
///
/// Plugins may add codes under a namespace prefix (e.g. `my_plugin.foo`), and
/// additional validator-native codes pass through unchanged. This is not an
/// exhaustive vocabulary or a filter for accepting diagnostics. Union ingress,
/// canonical encoding, and checked transformer construction return their own
/// typed diagnostics directly; they are not remapped to `type_mismatch`.
/// Integration coverage is split across the flow, wire, transformer, loader,
/// and proof-contract suites.
pub const STANDARD_CODES: &[&str] = &[
    // alias subsystem
    "alias.duplicate",
    "alias.emit_collision",
    "alias.emit_on_secret",
    "alias.emit_scope_duplicate",
    "alias.invalid_key",
    "alias.read_emit_collision",
    "alias.scope_collision",
    "alias.scope_duplicate",
    "alias.self_collision",
    // value validation — schema-owned structural code
    "required",
    "type_mismatch",
    // rule failures — surfaced verbatim from nebula-validator
    "min_length",
    "max_length",
    "max_bytes",
    "min",
    "max",
    "invalid_format",
    "items.min",
    "items.max",
    "items.unique",
    "option.invalid",
    "file.max_size",
    "file.type",
    "file.content",
    // mode
    "mode.required",
    "mode.invalid",
    "union.default_variant",
    "union.unknown_variant",
    "union.malformed_wire",
    "union.invalid_root",
    "schema.scalar_bounds",
    // schema graph admission
    "schema.graph.invalid_document",
    "schema.graph.unsupported_version",
    "schema.graph.unknown_facet",
    "schema.graph.unknown_body",
    "schema.graph.unknown_required_extension",
    "schema.graph.invalid_identifier",
    "schema.graph.duplicate_definition",
    "schema.graph.duplicate_local_key",
    "schema.graph.definition_limit",
    "schema.graph.reference_limit",
    "schema.graph.identifier_bytes_limit",
    "schema.graph.budget_overflow",
    "schema.graph.dangling_reference",
    "schema.graph.unreachable_definition",
    "schema.graph.nonproductive_definition",
    "schema.graph.invalid_bounds",
    "schema.graph.invalid_rule",
    "schema.graph.invalid_transformer",
    "schema.graph.inapplicable_facet",
    "schema.graph.invalid_default",
    "schema.graph.canonical_bytes_limit",
    "schema.graph.diagnostic_limit",
    "schema.graph.index_overflow",
    // schema graph lowering
    "schema.graph.lower.root_array",
    "schema.graph.lower.bytes",
    "schema.graph.lower.union",
    "schema.graph.lower.alias_body",
    "schema.graph.lower.nested_container",
    "schema.graph.lower.closed_additional_properties",
    "schema.graph.lower.typed_additional_properties",
    "schema.graph.lower.cycle_or_recursive",
    "schema.graph.lower.default",
    "schema.graph.lower.accepted_domain",
    "schema.graph.lower.protection",
    "schema.graph.lower.rules",
    "schema.graph.lower.transformers",
    "schema.graph.lower.expression",
    "schema.graph.lower.occurrence",
    // expression
    "expression.forbidden",
    "expression.required",
    "expression.parse",
    "expression.type_mismatch",
    "expression.runtime",
    "expression.time_limit",
    "validation.incomplete",
    // checked transformer construction
    "transformer.invalid_pattern",
    "transformer.invalid_capture_group",
    // canonical value encoding
    "secret.not_hashable",
    "value.non_canonical_float",
    "value.limit_exceeded",
    // loader
    "loader.not_registered",
    "loader.duplicate_key",
    "loader.missing_config",
    "loader.failed",
    "loader.result_too_large",
    // field resolution
    "field.not_found",
    "field.type_mismatch",
    // default value type mismatch
    "default.type_mismatch",
    // build-time
    "invalid_key",
    "duplicate_key",
    "dangling_reference",
    "widget.key_value_item",
    "file.invalid_accept",
    "self_dependency",
    "visibility_cycle",
    "required_cycle",
    "loader_dependency_cycle",
    "rule.contradictory",
    "missing_item_schema",
    "invalid_default_variant",
    "duplicate_variant",
    "schema.index_overflow",
    "schema.depth_limit",
    "recursion_limit",
    "secret.default_forbidden",
    "secret.loader_dependency",
    // option lint
    "option.type_inconsistent",
    "option.duplicate",
    // warnings
    "rule.incompatible",
    "notice.misuse",
    "missing_loader",
    "loader_without_dynamic",
    "duplicate_dependency",
    "missing_variant_label",
    "notice_missing_description",
    // lint and declaration construction
    "reference.legacy_root",
    "rule.budget_exceeded",
    "secret.predicate_on_value",
    "rule.impossible_value",
    "mode.no_payload_variant_must_forbid_expression",
    "union.root_rules",
    "union.newtype_not_record",
    "union.newtype_root_rules",
    "schema.invalid_numeric_bound",
    "schema.invalid_pattern",
    "schema.unsupported_policy",
    "schema.unsupported_property_kind",
    "expression.unresolved",
    // derive and typed codec definitions
    "derive.unsupported_nested_root",
    "derive.unsupported_nested_tagging",
    "derive.unsupported_nested_rules",
    "schema.codec.default_encoding",
    "schema.codec.default_mismatch",
    "schema.codec.rule_encoding",
    "schema.codec.tag_encoding",
    "schema.type.encoding",
    "schema.type.unsupported_facet",
    "schema.direction.unsupported_facet",
    // directional contracts and custody
    "schema.input.contract_mismatch",
    "schema.contract.evidence_mismatch",
    "schema.output.protected_domain",
    "schema.output.unprojected_key",
    "schema.reference.ambiguous",
    "schema.reference.literal_conflict",
    "schema.reference.undeclared",
    "validation.symbolic_input",
    // graph runtime value admission
    "value.null_rejected",
    "value.empty_rejected",
    "value.array_bounds",
    "value.array_unique",
    "value.undeclared",
    "union.malformed",
    "secret.undeclared",
    "secret.domain_mismatch",
    // checked slot conditions
    "schema.condition.ambiguous_reference",
    "schema.condition.incompatible_predicate",
    "schema.condition.invalid",
    "schema.condition.invalid_grammar",
    "schema.condition.invalid_name",
    "schema.condition.invalid_number",
    "schema.condition.invalid_pointer",
    "schema.condition.invalid_rule",
    "schema.condition.invalid_scope",
    "schema.condition.invalid_table",
    "schema.condition.noncanonical_reference",
    "schema.condition.nonscalar_reference",
    "schema.condition.protected_reference",
    "schema.condition.reference_budget",
    "schema.condition.rule_budget",
    "schema.condition.table_budget",
    "schema.condition.undeclared_reference",
    "schema.condition.unknown_name",
    // legacy schema to graph bridge
    "schema.graph.bridge.null_rules",
    "schema.graph.bridge.union",
    "schema.graph.bridge.document",
    "schema.graph.bridge.definition_limit",
    "schema.graph.bridge.conditional_presence",
    "schema.graph.bridge.integer_property",
    "schema.graph.bridge.property_kind",
    "schema.graph.bridge.serialization",
];

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn field_not_found_factory_is_stable() {
        let path = FieldPath::parse("user.email").unwrap();
        let err = ValidationError::field_not_found(path.clone());
        assert_eq!(err.code(), "field.not_found");
        assert_eq!(err.path(), &ValuePath::from(path));
        assert_eq!(err.params()[0].1, json!("user.email"));
    }

    #[test]
    fn builder_produces_full_error() {
        let path = FieldPath::parse("user.email").unwrap();
        let err = ValidationError::builder("length.max")
            .at(path.clone())
            .message("value too long")
            .param("max", json!(20))
            .param("actual", json!(42))
            .build();

        assert_eq!(err.code(), "length.max");
        assert_eq!(err.path(), &ValuePath::from(path));
        assert_eq!(err.severity(), Severity::Error);
        assert_eq!(err.params().len(), 2);
        assert!(err.message().contains("too long"));
    }

    #[test]
    fn warn_lowers_severity() {
        let err = ValidationError::builder("notice.misuse").warn().build();
        assert_eq!(err.severity(), Severity::Warning);
    }

    #[test]
    fn display_format_is_stable() {
        let err = ValidationError::builder("required")
            .at(FieldPath::parse("x").unwrap())
            .message("missing")
            .build();
        assert_eq!(format!("{err}"), "[required] at /x: missing");
    }

    #[test]
    fn display_omits_at_for_root_path() {
        let err = ValidationError::builder("required")
            .message("missing")
            .build();
        assert_eq!(format!("{err}"), "[required]: missing");
    }

    #[test]
    fn report_splits_errors_and_warnings() {
        let mut report = ValidationReport::new();
        report.push(ValidationError::builder("required").build());
        report.push(ValidationError::builder("notice.misuse").warn().build());
        assert!(report.has_errors());
        assert!(report.has_warnings());
        assert_eq!(report.errors().count(), 1);
        assert_eq!(report.warnings().count(), 1);
    }

    #[test]
    fn report_display_empty() {
        let report = ValidationReport::new();
        assert_eq!(report.to_string(), "(no issues)");
    }

    #[test]
    fn report_display_single_error() {
        let mut report = ValidationReport::new();
        report.push(
            ValidationError::builder("required")
                .at(FieldPath::parse("name").unwrap())
                .message("field is required")
                .build(),
        );
        let text = report.to_string();
        assert!(text.contains("[required]"), "code missing: {text}");
        assert!(text.contains("name"), "path missing: {text}");
        assert!(
            text.contains("field is required"),
            "message missing: {text}"
        );
    }

    #[test]
    fn report_display_multiple_issues_newline_separated() {
        let mut report = ValidationReport::new();
        report.push(
            ValidationError::builder("required")
                .at(FieldPath::parse("a").unwrap())
                .message("missing a")
                .build(),
        );
        report.push(
            ValidationError::builder("type_mismatch")
                .at(FieldPath::parse("b").unwrap())
                .message("wrong type for b")
                .build(),
        );
        let text = report.to_string();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "expected 2 lines, got: {text:?}");
        assert!(lines[0].contains("[required]"));
        assert!(lines[1].contains("[type_mismatch]"));
    }

    #[test]
    fn standard_codes_are_unique_and_nonempty() {
        assert!(!STANDARD_CODES.is_empty());
        let mut sorted: Vec<&str> = STANDARD_CODES.to_vec();
        sorted.sort_unstable();
        let before = sorted.len();
        sorted.dedup();
        assert_eq!(before, sorted.len(), "duplicate code in STANDARD_CODES");
        for code in STANDARD_CODES {
            assert!(!code.is_empty());
            assert!(
                code.chars()
                    .all(|c| c.is_ascii_lowercase() || c == '_' || c == '.')
            );
        }
    }

    #[test]
    fn validation_error_serde_round_trips() {
        let original = ValidationError::builder("length.max")
            .at(FieldPath::parse("user.email").unwrap())
            .warn()
            .message("value too long")
            .param("max", json!(20))
            .param("actual", json!(42))
            .build();
        let wire = serde_json::to_value(&original).expect("serialize");
        let restored: ValidationError = serde_json::from_value(wire).expect("deserialize");

        assert_eq!(restored.code(), original.code());
        assert_eq!(restored.path(), original.path());
        assert_eq!(restored.severity(), original.severity());
        assert_eq!(restored.message(), original.message());
        assert_eq!(restored.params(), original.params());
        assert!(restored.0.source.is_none());
    }

    #[test]
    fn source_is_not_serialized() {
        // The internal cause chain is debug-only and has no wire form.
        let cause = "nan".parse::<i32>().unwrap_err();
        let err = ValidationError::builder("type_mismatch")
            .source(cause)
            .build();
        assert!(err.0.source.is_some(), "source is attached in memory");

        let wire = serde_json::to_value(&err).expect("serialize");
        assert!(
            wire.get("source").is_none(),
            "source must not appear on the wire, got: {wire}"
        );
        let restored: ValidationError = serde_json::from_value(wire).expect("deserialize");
        assert!(
            restored.0.source.is_none(),
            "source drops to None across the wire"
        );
    }

    #[test]
    fn report_serializes_as_flat_array() {
        let mut report = ValidationReport::new();
        report.push(
            ValidationError::builder("required")
                .at(FieldPath::parse("a").unwrap())
                .build(),
        );
        report.push(ValidationError::builder("type_mismatch").warn().build());

        let wire = serde_json::to_value(&report).expect("serialize");
        assert!(
            wire.is_array(),
            "report serializes transparently as an array"
        );
        assert_eq!(wire.as_array().map(Vec::len), Some(2));

        let restored: ValidationReport = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(restored.len(), 2);
        assert!(restored.has_errors() && restored.has_warnings());
    }

    #[test]
    fn severity_serializes_snake_case() {
        assert_eq!(
            serde_json::to_value(Severity::Error).unwrap(),
            json!("error")
        );
        assert_eq!(
            serde_json::to_value(Severity::Warning).unwrap(),
            json!("warning")
        );
        assert_eq!(
            serde_json::from_value::<Severity>(json!("warning")).unwrap(),
            Severity::Warning
        );
    }

    #[test]
    fn unknown_severity_deserializes_as_error_fail_closed() {
        // Forward compat + fail-closed: a severity a newer writer emits that this
        // version does not know reads as Error (never a parse failure, never a
        // silent downgrade), while a known `warning` still reads as Warning.
        assert_eq!(
            serde_json::from_value::<Severity>(json!("critical")).unwrap(),
            Severity::Error
        );
        assert_eq!(
            serde_json::from_value::<Severity>(json!("warning")).unwrap(),
            Severity::Warning
        );

        // A transparent report with an unknown severity still parses; the unknown
        // entry surfaces as a hard error so a downstream gate fails closed.
        let wire = json!([
            {"code": "notice.x", "path": "", "severity": "warning", "params": [], "message": "w"},
            {"code": "future", "path": "/a", "severity": "critical", "params": [], "message": "y"},
        ]);
        let report: ValidationReport = serde_json::from_value(wire).expect("report parses");
        assert_eq!(report.len(), 2);
        assert!(
            report.has_errors(),
            "the unknown severity fails closed as an error"
        );
        assert!(report.has_warnings(), "the known warning is preserved");
    }
}
