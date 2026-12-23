use std::{sync::Arc, time::Duration};

use nebula_core::{CoreError, CredentialKey};

use serde::{Deserialize, Serialize};

/// Retry-strategy hint attached by the action body to a failing
/// `Retryable` or `Fatal` error.
///
/// This is a **user-supplied** hint about *how* the engine should retry,
/// not a framework-level error classifier. For the cross-crate taxonomy
/// tag (`ACTION:VALIDATION`, `ACTION:CANCELLED`, ...), use
/// `<ActionError as nebula_error::Classify>::code()`.
///
/// The two concepts used to collide under the name `ErrorCode` — the
/// rename to `RetryHintCode` disambiguates them at the type level.
///
/// Engine matches on these hints for smarter retry strategies:
/// - `RateLimited` → respect Retry-After header
/// - `AuthExpired` → refresh credential before retry
/// - `UpstreamTimeout` → increase timeout on retry
///
/// # Examples
///
/// ```
/// use nebula_action::RetryHintCode;
///
/// let hint = RetryHintCode::RateLimited;
/// assert_eq!(serde_json::to_string(&hint).unwrap(), "\"RateLimited\"");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum RetryHintCode {
    /// Remote API returned 429 Too Many Requests.
    RateLimited,
    /// Concurrent modification conflict (optimistic lock failure).
    Conflict,
    /// Credential expired — engine may refresh and retry.
    AuthExpired,
    /// Remote service is down or unreachable.
    UpstreamUnavailable,
    /// Remote call timed out.
    UpstreamTimeout,
    /// Input data invalid for the remote service (not action validation).
    InvalidInput,
    /// Usage quota exhausted (API call limit).
    QuotaExhausted,
    /// Action panicked during execution (caught by runtime).
    ActionPanicked,
}

/// Categorized reason for an [`ActionError::Validation`] failure.
///
/// Separating the reason from the free-form `detail` string lets
/// observability pipelines bucket validation failures by category
/// without regex-parsing a message that may include sanitized
/// attacker-supplied fragments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ValidationReason {
    /// Required field missing from input.
    MissingField,
    /// Property present but wrong type (e.g., string where `u64` expected).
    WrongType,
    /// Property out of allowed range or enum.
    OutOfRange,
    /// Input bytes are not valid JSON.
    MalformedJson,
    /// Persisted state failed to deserialize — likely schema drift.
    StateDeserialization,
    /// Generic validation failure — use only when none of the above apply.
    Other,
}

impl ValidationReason {
    /// Short, stable identifier suitable for logs, metrics, and dashboards.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MissingField => "missing_field",
            Self::WrongType => "wrong_type",
            Self::OutOfRange => "out_of_range",
            Self::MalformedJson => "malformed_json",
            Self::StateDeserialization => "state_deserialization",
            Self::Other => "other",
        }
    }
}

/// Maximum byte length of the `detail` field in
/// [`ActionError::Validation`]. Untrusted input is sanitized and
/// truncated to this budget at construction.
pub const MAX_VALIDATION_DETAIL: usize = 256;

/// Sanitize a validation detail string for safe inclusion in logs
/// and error reports.
///
/// Escapes every control character (newlines, carriage returns,
/// tabs, nulls, ANSI escapes, etc.) as `\uXXXX`. Truncates to
/// [`MAX_VALIDATION_DETAIL`] bytes with a trailing `…` marker so
/// that callers can tell the output was cut.
fn sanitize_detail(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_VALIDATION_DETAIL));
    for ch in raw.chars() {
        // Leave room for the truncation marker ('…' is 3 bytes in UTF-8).
        if out.len() >= MAX_VALIDATION_DETAIL.saturating_sub(3) {
            out.push('…');
            break;
        }
        if ch.is_control() {
            // Writes "\u000a" and friends — safe for any log sink.
            out.push_str(&format!("\\u{:04x}", ch as u32));
        } else {
            out.push(ch);
        }
    }
    out
}

/// Thin wrapper that turns any `Display + Debug + Send + Sync` value
/// into a `dyn Error`. Used by the `retryable()` / `fatal()` convenience
/// constructors that accept displayable values rather than typed errors.
struct DisplayError {
    message: String,
}

impl DisplayError {
    fn new(source: impl std::fmt::Display + std::fmt::Debug + Send + Sync + 'static) -> Self {
        Self {
            message: format!("{source}"),
        }
    }
}

impl std::fmt::Display for DisplayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::fmt::Debug for DisplayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DisplayError {}

/// Cloneable owner for an action error's concrete source.
///
/// This pointer deliberately implements [`std::ops::Deref`] without
/// implementing [`std::error::Error`] itself. That lets `thiserror` follow
/// the pointer to the original `dyn Error`, so [`std::error::Error::source`]
/// exposes the concrete cause directly while [`ActionError`] remains cloneable.
#[derive(Clone)]
pub struct ActionErrorSource(Arc<dyn std::error::Error + Send + Sync>);

impl ActionErrorSource {
    fn new(source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self(Arc::new(source))
    }
}

impl std::ops::Deref for ActionErrorSource {
    type Target = dyn std::error::Error + Send + Sync;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref()
    }
}

impl std::fmt::Display for ActionErrorSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self.0.as_ref(), formatter)
    }
}

impl std::fmt::Debug for ActionErrorSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.0.as_ref(), formatter)
    }
}

/// Error type for all action operations.
///
/// Distinguishes retryable from fatal errors so the engine can decide
/// retry policy (backoff, max attempts, budget) without the action
/// needing to know about resilience patterns.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum ActionError {
    /// Transient failure — engine may retry based on its policy.
    ///
    /// The `backoff_hint` is a suggestion from the action; the engine
    /// may ignore it in favor of its own retry configuration.
    #[error("retryable action failure")]
    Retryable {
        /// Full error chain wrapped in `Arc` for `Clone` support.
        #[source]
        error: ActionErrorSource,
        /// Machine-readable error code for engine decisions.
        code: Option<RetryHintCode>,
        /// Suggested delay before retry (engine may override).
        backoff_hint: Option<Duration>,
        /// Partial result produced before failure.
        partial_output: Option<serde_json::Value>,
    },

    /// Permanent failure — never retry.
    ///
    /// Invalid credentials, schema mismatch, business logic rejection.
    #[error("fatal action failure")]
    Fatal {
        /// Full error chain wrapped in `Arc` for `Clone` support.
        #[source]
        error: ActionErrorSource,
        /// Machine-readable error code for engine decisions.
        code: Option<RetryHintCode>,
        /// Optional structured details about the failure.
        details: Option<serde_json::Value>,
    },

    /// Input validation failed before execution began.
    ///
    /// # Security
    ///
    /// `detail` is framework-authored **by construction**: construct it either
    /// from a compile-time constant of this crate, or — when describing a decode
    /// failure — through [`nebula_error::decode::value_free_decode_summary`].
    /// A producer MUST NOT
    /// interpolate a foreign error's `Display`, nor any value derived from
    /// untrusted input: this variant's `Display` renders `detail`, and that
    /// `Display` is what reaches log lines, spans, API bodies, and the durable
    /// execution error record. Canon L2 forbids secrets in error strings.
    ///
    /// The framework sanitizes `detail` at construction via
    /// [`ActionError::validation`]:
    /// - control characters are escaped as `\uXXXX` (no newlines / carriage returns / tabs / nulls
    ///   survive — this defeats log injection)
    /// - length is capped at [`MAX_VALIDATION_DETAIL`] bytes
    ///
    /// Sanitizing is **not** redacting: `serde_json`'s `invalid type: string "…"`
    /// keeps its quotation marks and the quoted value through both steps, so a
    /// payload that has been escaped and capped is still a payload that has been
    /// published. That is why the *value* must never reach `detail` in the first
    /// place, rather than being filtered on the way out.
    ///
    /// `field` is `&'static str` by design: it is the one piece of
    /// the error that will always appear in logs, so it MUST be a
    /// compile-time constant chosen by the action author — never
    /// user input.
    #[error("validation ({}): field `{field}`{}",
        reason.as_str(),
        detail.as_deref().map_or_default(|detail| format!(" — {detail}"))
    )]
    Validation {
        /// The field or input area that failed validation. Must be a
        /// static string (action-author constant), not user input.
        field: &'static str,
        /// Classification for log aggregation and metrics.
        reason: ValidationReason,
        /// Optional sanitized detail, capped at [`MAX_VALIDATION_DETAIL`]
        /// bytes with control characters escaped.
        detail: Option<String>,
    },

    /// Action requested a capability it was not granted.
    #[error("capability violation: capability `{capability}` denied for action `{action_id}`")]
    CapabilityViolation {
        /// The capability that was denied.
        capability: String,
        /// The action that requested the capability.
        action_id: String,
    },

    /// Execution cancelled via cancellation token.
    #[error("cancelled")]
    Cancelled,

    /// Output exceeds the configured data limit.
    #[error("data limit exceeded: {actual_bytes} bytes > {limit_bytes} bytes limit")]
    DataLimitExceeded {
        /// Maximum allowed output size in bytes.
        limit_bytes: u64,
        /// Actual output size in bytes.
        actual_bytes: u64,
    },

    /// Proactive credential refresh failed before the action was dispatched.
    ///
    /// Raised by the engine when a configured credential-refresh hook
    /// returns an error prior to [`execute_action_versioned`]. The action
    /// body never runs — the node transitions directly to Failed with this
    /// typed cause.
    ///
    /// Classified as **retryable by default** — the credential store may
    /// be transiently unavailable (rate-limited refresh endpoint, network
    /// blip, leader election) and a retry in 100ms–1s is often enough.
    /// Operators who want different handling can configure the workflow's
    /// `ErrorStrategy` (`FailFast` / `ContinueOnError` / `IgnoreErrors`)
    /// or route this failure through `OnError` edges with matchers, rather
    /// than relying on a per-action `ErrorStrategy` override (which does
    /// not exist).
    ///
    /// [`execute_action_versioned`]: https://docs.rs/nebula-runtime
    #[error("credential refresh failed for action '{action_key}'")]
    CredentialRefreshFailed {
        /// Action key identifying the dispatch target that was waiting on
        /// the refresh. Free-form string (not typed) to avoid a back-edge
        /// from `nebula-action` to `nebula-core`.
        action_key: String,
        /// Underlying error from the refresh hook. Wrapped in `Arc` so
        /// `ActionError` stays `Clone` (consistent with the other variants
        /// that wrap `dyn Error` in `Arc`).
        #[source]
        source: ActionErrorSource,
    },
}

impl nebula_error::Classify for ActionError {
    fn category(&self) -> nebula_error::ErrorCategory {
        match self {
            Self::Retryable { .. } => nebula_error::ErrorCategory::External,
            Self::Fatal { .. } => nebula_error::ErrorCategory::Internal,
            Self::Validation { .. } => nebula_error::ErrorCategory::Validation,
            Self::CapabilityViolation { .. } => nebula_error::ErrorCategory::Authorization,
            Self::Cancelled => nebula_error::ErrorCategory::Cancelled,
            Self::DataLimitExceeded { .. } => nebula_error::ErrorCategory::Exhausted,
            // Credential store trouble is an external dependency issue,
            // not an internal bug — route it through the External bucket
            // so it lands next to other transient infra failures.
            Self::CredentialRefreshFailed { .. } => nebula_error::ErrorCategory::External,
        }
    }

    fn code(&self) -> nebula_error::ErrorCode {
        nebula_error::ErrorCode::new(match self {
            Self::Retryable { .. } => "ACTION:RETRYABLE",
            Self::Fatal { .. } => "ACTION:FATAL",
            Self::Validation { .. } => "ACTION:VALIDATION",
            Self::CapabilityViolation { .. } => "ACTION:CAPABILITY_VIOLATION",
            Self::Cancelled => "ACTION:CANCELLED",
            Self::DataLimitExceeded { .. } => "ACTION:DATA_LIMIT",
            Self::CredentialRefreshFailed { .. } => "ACTION:CREDENTIAL_REFRESH_FAILED",
        })
    }

    fn is_retryable(&self) -> bool {
        ActionError::is_retryable(self)
    }

    fn retry_hint(&self) -> Option<nebula_error::RetryHint> {
        self.backoff_hint().map(nebula_error::RetryHint::after)
    }
}

/// Why a `#[credential]` slot of an action could not be filled.
///
/// It is the source of the [`ActionError`] a failed slot becomes. Its text is a
/// slot key and a static reason, so it cannot quote a provider or a secret, and
/// the engine puts it on the record of the failed node.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("credential slot `{slot}`: {reason}")]
pub struct CredentialSlotError {
    slot: CredentialKey,
    reason: &'static str,
    code: nebula_error::ErrorCode,
}

impl CredentialSlotError {
    /// The slot that could not be filled.
    #[must_use]
    pub const fn slot(&self) -> &CredentialKey {
        &self.slot
    }

    /// Which failure it was.
    #[must_use]
    pub const fn code(&self) -> &nebula_error::ErrorCode {
        &self.code
    }

    /// The error of an action whose slot `slot` failed with `error`: retryable
    /// when `error` says that waiting helps, fatal otherwise.
    ///
    /// An error with free-form text is reported without that text.
    pub(crate) fn fail(slot: CredentialKey, error: CoreError) -> ActionError {
        let code = nebula_error::Classify::code(&error);
        let (reason, retry) = match error {
            CoreError::CredentialAccessDenied { .. } => return error.into(),
            CoreError::CredentialUnavailable {
                detail,
                retryable,
                retry_after,
                ..
            } => (detail, retryable.then_some(retry_after)),
            CoreError::CredentialNotFound { .. } => ("the bound credential does not exist", None),
            _ => ("it could not be read", None),
        };
        let error = Self { slot, reason, code };
        match retry {
            Some(retry_after) => ActionError::retryable_after(error, retry_after),
            None => ActionError::fatal_from(error),
        }
    }
}

impl From<CoreError> for ActionError {
    fn from(err: CoreError) -> Self {
        match err {
            CoreError::CredentialAccessDenied {
                capability,
                action_id,
            } => ActionError::CapabilityViolation {
                capability,
                action_id,
            },
            CoreError::ResourceUnavailable {
                key,
                detail,
                retryable: true,
                retry_after: Some(backoff),
            } => ActionError::retryable_with_backoff(format!("{key}: {detail}"), backoff),
            CoreError::ResourceUnavailable {
                key,
                detail,
                retryable: true,
                retry_after: None,
            } => ActionError::retryable(format!("{key}: {detail}")),
            CoreError::ResourceUnavailable {
                key,
                detail,
                retryable: false,
                ..
            } => ActionError::fatal(format!("{key}: {detail}")),
            CoreError::CredentialUnavailable {
                retryable: true,
                retry_after,
                ..
            } => ActionError::retryable_after(err, retry_after),
            other => ActionError::fatal_from(other),
        }
    }
}

impl From<nebula_resource::call::OperationError> for ActionError {
    /// Classifies a managed call unit's error through the resource error
    /// surface: a retryable unit becomes [`ActionError::Retryable`] with its
    /// backoff hint, and a unit whose provider effect may have been applied
    /// without being replay safe
    /// ([`OutcomeUnknown`](nebula_resource::ErrorKind::OutcomeUnknown)) is
    /// fatal, so the engine never retries it blindly.
    fn from(err: nebula_resource::call::OperationError) -> Self {
        nebula_resource::Error::from(err).to_core_error().into()
    }
}

impl ActionError {
    /// A retryable error from a typed one, with the delay it names.
    fn retryable_after(
        error: impl std::error::Error + Send + Sync + 'static,
        backoff_hint: Option<Duration>,
    ) -> Self {
        Self::Retryable {
            error: ActionErrorSource::new(error),
            code: None,
            backoff_hint,
            partial_output: None,
        }
    }

    /// Create a retryable error with no backoff hint.
    ///
    /// Accepts any type that implements `Display + Debug + Send + Sync`.
    /// For typed errors, use [`Self::retryable_from`] to preserve the error chain.
    #[must_use]
    pub fn retryable(
        error: impl std::fmt::Display + std::fmt::Debug + Send + Sync + 'static,
    ) -> Self {
        Self::Retryable {
            error: ActionErrorSource::new(DisplayError::new(error)),
            code: None,
            backoff_hint: None,
            partial_output: None,
        }
    }

    /// Create a retryable error from a typed error, preserving the full chain.
    #[must_use]
    pub fn retryable_from(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Retryable {
            error: ActionErrorSource::new(error),
            code: None,
            backoff_hint: None,
            partial_output: None,
        }
    }

    /// Create a retryable error with a suggested backoff duration.
    #[must_use]
    pub fn retryable_with_backoff(
        error: impl std::fmt::Display + std::fmt::Debug + Send + Sync + 'static,
        backoff: Duration,
    ) -> Self {
        Self::Retryable {
            error: ActionErrorSource::new(DisplayError::new(error)),
            code: None,
            backoff_hint: Some(backoff),
            partial_output: None,
        }
    }

    /// Create a retryable error with a retry-strategy hint.
    #[must_use]
    pub fn retryable_with_hint(
        error: impl std::fmt::Display + std::fmt::Debug + Send + Sync + 'static,
        hint: RetryHintCode,
    ) -> Self {
        Self::Retryable {
            error: ActionErrorSource::new(DisplayError::new(error)),
            code: Some(hint),
            backoff_hint: None,
            partial_output: None,
        }
    }

    /// Create a retryable error carrying a partial result.
    #[must_use]
    pub fn retryable_with_partial(
        error: impl std::fmt::Display + std::fmt::Debug + Send + Sync + 'static,
        partial: serde_json::Value,
    ) -> Self {
        Self::Retryable {
            error: ActionErrorSource::new(DisplayError::new(error)),
            code: None,
            backoff_hint: None,
            partial_output: Some(partial),
        }
    }

    /// Create a fatal (non-retryable) error.
    ///
    /// Accepts any type that implements `Display + Debug + Send + Sync`.
    /// For typed errors, use [`Self::fatal_from`] to preserve the error chain.
    #[must_use]
    pub fn fatal(error: impl std::fmt::Display + std::fmt::Debug + Send + Sync + 'static) -> Self {
        Self::Fatal {
            error: ActionErrorSource::new(DisplayError::new(error)),
            code: None,
            details: None,
        }
    }

    /// Create a fatal error from a typed error, preserving the full chain.
    #[must_use]
    pub fn fatal_from(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Fatal {
            error: ActionErrorSource::new(error),
            code: None,
            details: None,
        }
    }

    /// Create a fatal error with structured details.
    #[must_use]
    pub fn fatal_with_details(
        error: impl std::fmt::Display + std::fmt::Debug + Send + Sync + 'static,
        details: serde_json::Value,
    ) -> Self {
        Self::Fatal {
            error: ActionErrorSource::new(DisplayError::new(error)),
            code: None,
            details: Some(details),
        }
    }

    /// Create a fatal error with a retry-strategy hint.
    ///
    /// Fatal errors are not retried, but the hint is preserved for
    /// observability and metrics (e.g., `QuotaExhausted` vs
    /// `InvalidInput` in an error dashboard).
    #[must_use]
    pub fn fatal_with_hint(
        error: impl std::fmt::Display + std::fmt::Debug + Send + Sync + 'static,
        hint: RetryHintCode,
    ) -> Self {
        Self::Fatal {
            error: ActionErrorSource::new(DisplayError::new(error)),
            code: Some(hint),
            details: None,
        }
    }

    /// Retry-strategy hint attached by the action body, if any.
    ///
    /// Returns `Some` only for `Retryable` and `Fatal` variants where
    /// the action explicitly attached a [`RetryHintCode`]. For the
    /// cross-crate classifier tag covering every variant, use
    /// `<ActionError as nebula_error::Classify>::code()`.
    ///
    /// Returned by value because [`RetryHintCode`] is `Copy`.
    #[must_use]
    pub fn retry_hint_code(&self) -> Option<RetryHintCode> {
        match self {
            Self::Retryable { code, .. } | Self::Fatal { code, .. } => *code,
            _ => None,
        }
    }

    /// Create a validation error with a sanitized, bounded detail.
    ///
    /// # Arguments
    ///
    /// - `field` — a compile-time constant identifying the input area that failed. MUST NOT be user
    ///   input — this is the one part of the error that will always appear in logs.
    /// - `reason` — categorical classification for log aggregation and metrics.
    /// - `detail` — optional free-form context that MUST be framework-authored. Write a static
    ///   diagnostic, or describe a decode failure via
    ///   [`nebula_error::decode::value_free_decode_summary`]. Never pass a
    ///   foreign error's `Display`, nor any fragment of untrusted input: `Display` renders this
    ///   text, and that rendering reaches logs, spans, API bodies, and the durable execution error
    ///   record (canon L2). The framework escapes control characters as `\uXXXX` and truncates to
    ///   [`MAX_VALIDATION_DETAIL`] bytes before storing, so log injection via newlines/ANSI/null
    ///   bytes is not possible through this path — but sanitizing is not redacting, so escaping a
    ///   quoted value does not make it safe to publish.
    ///
    /// # Examples
    ///
    /// ```
    /// use nebula_action::{ActionError, ValidationReason};
    ///
    /// let err = ActionError::validation("email", ValidationReason::MissingField, None::<String>);
    /// assert!(err.is_fatal());
    /// ```
    #[must_use]
    pub fn validation(
        field: &'static str,
        reason: ValidationReason,
        detail: Option<impl Into<String>>,
    ) -> Self {
        Self::Validation {
            field,
            reason,
            detail: detail.map(|d| sanitize_detail(&d.into())),
        }
    }

    /// Returns `true` if the engine should consider retrying this error.
    ///
    /// Includes both the explicit [`Self::Retryable`] variant and
    /// [`Self::CredentialRefreshFailed`] — credential-store outages are
    /// expected to be transient and the engine's retry loop is the right
    /// place to smooth over them.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Retryable { .. } | Self::CredentialRefreshFailed { .. }
        )
    }

    /// Returns `true` if this error is permanent and should never be retried.
    #[must_use]
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            Self::Fatal { .. }
                | Self::Validation { .. }
                | Self::CapabilityViolation { .. }
                | Self::DataLimitExceeded { .. }
        )
    }

    /// Extract the backoff hint, if present.
    #[must_use]
    pub fn backoff_hint(&self) -> Option<Duration> {
        match self {
            Self::Retryable { backoff_hint, .. } => *backoff_hint,
            _ => None,
        }
    }

    /// Extract the partial output, if present.
    #[must_use]
    pub fn partial_output(&self) -> Option<&serde_json::Value> {
        match self {
            Self::Retryable { partial_output, .. } => partial_output.as_ref(),
            _ => None,
        }
    }

    /// Construct a [`Self::CredentialRefreshFailed`] from a refresh-hook
    /// error.
    ///
    /// The engine calls this when a proactive `credential_refresh` hook
    /// returns an error before the action is dispatched. Wrapping the
    /// source in `Arc` keeps `ActionError` `Clone` without forcing the
    /// caller to construct an `Arc` themselves.
    #[must_use]
    pub fn credential_refresh_failed(
        action_key: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::CredentialRefreshFailed {
            action_key: action_key.into(),
            source: ActionErrorSource::new(source),
        }
    }
}

/// Extension trait for converting `Result<T, E>` into `Result<T, ActionError>`.
///
/// Provides ergonomic `.retryable()?` and `.fatal()?` conversions that
/// eliminate verbose `.map_err(|e| ActionError::retryable_from(e))` chains
/// in action bodies.
///
/// # Examples
///
/// ```rust
/// use nebula_action::prelude::*;
///
/// fn fetch_data() -> Result<String, ActionError> {
///     // `.parse()` yields `Result<_, ParseIntError>`; `.fatal()` maps the
///     // error into `ActionError::Fatal` so the `?` propagates the right type.
///     let value: i32 = "42".parse().fatal()?;
///     Ok(format!("got {value}"))
/// }
///
/// assert_eq!(fetch_data().unwrap(), "got 42");
///
/// // A parse failure surfaces as a fatal (non-retryable) ActionError.
/// fn parse_bad() -> Result<i32, ActionError> {
///     Ok("not a number".parse::<i32>().fatal()?)
/// }
/// assert!(parse_bad().unwrap_err().is_fatal());
/// ```
pub trait ActionErrorExt<T> {
    /// Convert error to retryable [`ActionError`] (transient — engine may retry).
    ///
    /// Use for network errors, timeouts, and other transient failures where
    /// retrying the same operation may succeed.
    fn retryable(self) -> Result<T, ActionError>;

    /// Convert error to fatal [`ActionError`] (permanent — never retry).
    ///
    /// Use for validation errors, schema mismatches, and other permanent
    /// failures where retrying would produce the same error.
    fn fatal(self) -> Result<T, ActionError>;

    /// Convert error to retryable [`ActionError`] with a retry-strategy hint.
    ///
    /// The hint enables the engine to apply smarter retry strategies
    /// (e.g., refresh credentials on [`RetryHintCode::AuthExpired`]).
    fn retryable_with_hint(self, hint: RetryHintCode) -> Result<T, ActionError>;

    /// Convert error to fatal [`ActionError`] with a retry-strategy hint.
    ///
    /// Fatal errors are not retried, but the hint is preserved for
    /// observability (e.g., `QuotaExhausted` vs `InvalidInput`).
    fn fatal_with_hint(self, hint: RetryHintCode) -> Result<T, ActionError>;
}

impl<T, E> ActionErrorExt<T> for Result<T, E>
where
    E: std::error::Error + Send + Sync + 'static,
{
    fn retryable(self) -> Result<T, ActionError> {
        self.map_err(ActionError::retryable_from)
    }

    fn fatal(self) -> Result<T, ActionError> {
        self.map_err(ActionError::fatal_from)
    }

    fn retryable_with_hint(self, hint: RetryHintCode) -> Result<T, ActionError> {
        self.map_err(|e| ActionError::retryable_with_hint(e, hint))
    }

    fn fatal_with_hint(self, hint: RetryHintCode) -> Result<T, ActionError> {
        self.map_err(|e| ActionError::fatal_with_hint(e, hint))
    }
}

#[cfg(test)]
#[path = "error_tests.rs"]
mod tests;
