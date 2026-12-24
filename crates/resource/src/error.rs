//! Unified error types for the resource subsystem.
//!
//! Every resource error carries an [`ErrorKind`] describing what happened.
//! The framework uses it to decide whether to retry, back off, or propagate.
//!
//! # `ErrorKind` → caller action
//!
//! | Kind | Retryable? | Caller action |
//! |------|------------|----------------|
//! | [`Transient`](ErrorKind::Transient) | Yes | Retry with backoff (network blip, connect timeout). |
//! | [`Permanent`](ErrorKind::Permanent) | No | Fail the operation — auth failure or invalid config will not resolve on retry. |
//! | [`Exhausted`](ErrorKind::Exhausted) | Yes, after `retry_after` | Back off until the hint elapses (rate limit, quota depleted), then retry. |
//! | [`Backpressure`](ErrorKind::Backpressure) | Caller decides | Shed load or queue — do **not** hot-retry; the pool/semaphore is full, not broken. |
//! | [`NotFound`](ErrorKind::NotFound) | No | Fail the operation — no resource of that key/scope is registered; this is a wiring bug, not a transient condition. |
//! | [`Cancelled`](ErrorKind::Cancelled) | No | Propagate cancellation — the caller's own `CancellationToken` fired or the manager is shutting down. |
//! | [`Revoked`](ErrorKind::Revoked) | Yes, after re-bind | Retry after the credential is re-registered; the resource is tainted until then, not permanently broken. |
//! | [`Ambiguous`](ErrorKind::Ambiguous) | No | Fail the operation and fix the caller: acquire through a slot-identity-pinned path (`acquire_<topology>_for_identity`) instead of the identity-agnostic one. |
//! | [`CredentialUnavailable`](ErrorKind::CredentialUnavailable) | Yes, after `retry_after` | A bound credential refuses new work: it denies use at its current material (reauthentication required, or an operation blocks use — the row is suspended, not broken), or a strict availability read found it rebinding, refreshing, unreadable or absent. Retry after the hint; reauthentication is operator-paced. |
//! | [`OutcomeUnknown`](ErrorKind::OutcomeUnknown) | No | A call that may have reached the provider failed without a known outcome, and its effect is not replay-safe. Reconcile against the provider before acting again; never blind-retry. |
//!
//! Use [`Error::is_retryable`] to branch without matching every variant, and
//! [`Error::retry_after`] to respect a rate-limit hint. `ErrorKind` is
//! `#[non_exhaustive]` — match with a wildcard arm.

use std::{fmt, time::Duration};

use nebula_core::ResourceKey;
use nebula_schema::{ValidationError, ValidationReport};

/// Why a bound credential refuses a new unit of work.
///
/// Secret-free and deliberately coarse: it names the operator action, not the
/// credential's internal state or incident.
///
/// Only [`ReauthRequired`](Self::ReauthRequired) and
/// [`OperationBlocked`](Self::OperationBlocked) — a denial at the current
/// material — and [`HostNotAllowed`](Self::HostNotAllowed) — the row's own
/// settings against the credential's list of hosts — suspend a row and appear
/// in a [`CredentialSuspension`](crate::state::CredentialSuspension). The other
/// reasons come from a strict manager's availability read — per acquire, and
/// per attempt of a managed call unit — and refuse that one acquire or
/// attempt without changing the row: the credential is
/// between two materials ([`Rebinding`](Self::Rebinding),
/// [`RefreshInFlight`](Self::RefreshInFlight)), its availability could not be
/// read ([`CheckUnavailable`](Self::CheckUnavailable)), or it is gone
/// ([`Absent`](Self::Absent)). One comes from a provider's answer
/// ([`Refused`](Self::Refused)); it does not change the row either.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CredentialUnavailableReason {
    /// The credential needs interactive reauthentication; use resumes only
    /// after an operator (or the account owner) reauthenticates it.
    ReauthRequired,
    /// A credential operation (a revoke in flight, or one awaiting
    /// reconciliation) blocks use for now.
    OperationBlocked,
    /// A refresh is still crossing the provider boundary after the bounded
    /// join; it commits new material or leaves the current one usable.
    RefreshInFlight,
    /// The credential moved to newer material the row has not installed
    /// yet; new work waits for the install instead of running on the old.
    ///
    /// Also the refusal of a managed call attempt whose unit pinned its
    /// credential slots before a rotation superseded them: the unit's
    /// attempts never switch material mid-unit, so the attempt is refused
    /// unsent and the next unit pins the new material. Whether the unit is
    /// retried follows its settled outcome (a `Write` with an earlier
    /// attempt sent has an unknown outcome). Retry hint: one second, as for
    /// every refusal between two materials.
    Rebinding,
    /// The credential's availability could not be read (store or source
    /// unavailable, inconsistent state, or the read timed out). Credentialed
    /// egress is no more available than the credential store.
    CheckUnavailable,
    /// The credential no longer exists for this owner (deleted, or bound to
    /// another contract); only a new binding helps.
    Absent,
    /// The provider refused the credential in an answer to a call, and new
    /// material was asked for: it applied nothing, and the next unit runs on
    /// the new material. Not a refusal of the runtime, unlike every other
    /// reason.
    Refused,
    /// The credential has a list of hosts it may be sent to, and the row's
    /// settings send it elsewhere or do not say where
    /// ([`ResourceConfig::credential_hosts`](crate::ResourceConfig::credential_hosts)).
    /// Use resumes when a person changes the list or the settings.
    HostNotAllowed,
}

impl CredentialUnavailableReason {
    /// The wait before retrying a call refused for this reason: 30 s for what a
    /// person has to put right (a new login, an absent credential, a host that
    /// is not allowed), 40 s for a refused credential (the server looks for due
    /// refreshes every 30 s), 1 s otherwise.
    #[must_use]
    pub fn retry_after(self) -> Duration {
        match self {
            Self::ReauthRequired | Self::Absent | Self::HostNotAllowed => Duration::from_secs(30),
            Self::Refused => Duration::from_secs(40),
            Self::OperationBlocked
            | Self::RefreshInFlight
            | Self::Rebinding
            | Self::CheckUnavailable => Duration::from_secs(1),
        }
    }

    /// Which reason is told when several slots refuse: the higher one, which is
    /// the one that passes last by itself.
    pub(crate) const fn rank(self) -> u8 {
        match self {
            Self::Absent => 8,
            Self::ReauthRequired => 7,
            Self::HostNotAllowed => 6,
            Self::OperationBlocked => 5,
            // Never read: it comes from a provider's answer.
            Self::Refused => 4,
            Self::Rebinding => 3,
            Self::RefreshInFlight => 2,
            Self::CheckUnavailable => 1,
        }
    }
}

impl fmt::Display for CredentialUnavailableReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ReauthRequired => "reauthentication required",
            Self::OperationBlocked => "credential operation blocks use",
            Self::RefreshInFlight => "credential refresh in flight",
            Self::Rebinding => "credential rebinding to newer material",
            Self::CheckUnavailable => "credential availability could not be checked",
            Self::Absent => "credential absent",
            Self::Refused => "credential refused by the provider and being renewed",
            Self::HostNotAllowed => "credential may not be sent to the host of this resource",
        })
    }
}

/// How the framework should handle this error.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorKind {
    /// Network blip, timeout — retry with backoff.
    Transient,
    /// Auth failure, invalid config — never retry.
    ///
    /// This is a caller/configuration fault (the caller presented state the
    /// resource will never accept), so it classifies as a client error
    /// (4xx), **not** a server (5xx) failure.
    Permanent,
    /// Rate limit, quota depleted — retry after cooldown.
    Exhausted {
        /// Optional hint for how long the caller should wait before retrying.
        retry_after: Option<Duration>,
    },
    /// Pool/semaphore full — caller decides.
    Backpressure,
    /// Resource key not in registry.
    NotFound,
    /// `CancellationToken` fired.
    Cancelled,
    /// Resource tainted by a credential revoke — new acquires are
    /// rejected until the credential is re-registered.
    ///
    /// Non-terminal: the taint is lifted when the resource is
    /// re-registered with a fresh credential, so this classifies as a
    /// transient/unavailable condition (retry after a short backoff),
    /// **not** a cancellation.
    Revoked,
    /// More than one resolved-credential registration exists for the
    /// requested `(key, scope)` and the caller supplied no slot identity
    /// to disambiguate — a fail-closed deny.
    ///
    /// This is a caller/wiring fault, not an internal invariant breach:
    /// either register the resource single-tenant per `(key, scope)`, or
    /// acquire through a slot-identity-pinned path. It is a permanent
    /// caller error (never auto-retried — the caller must change how it
    /// resolves the resource), classified as a client conflict, **not** a
    /// server (5xx) failure.
    Ambiguous,
    /// A credential bound to the row denies use at its current material, so
    /// the row is suspended: it admits no new work until the credential is
    /// usable again (for example after reauthentication), and leases
    /// admitted before the suspension observe closing.
    ///
    /// Non-terminal and not a backend fault: it never trips the recovery
    /// gate. Retry after [`Error::retry_after`], which the reason fixes.
    ///
    /// The hint is derived from `reason` rather than carried: an extra
    /// `Option<Duration>` would grow every [`Error`] by a word.
    CredentialUnavailable {
        /// Why the credential denies use.
        reason: CredentialUnavailableReason,
    },
    /// A provider call was, or may have been, sent and ended without a known
    /// outcome, and its effect is not replay-safe: repeating it could apply
    /// the effect twice.
    ///
    /// Terminal for automatic retry. The caller reconciles against the
    /// provider (read back, idempotency key, operator review) before acting
    /// again. The managed call facade (the `call` module) produces it when a
    /// retry-unsafe unit fails after a provider attempt was granted.
    ///
    /// Classified as an external fault (the provider side is where the
    /// outcome lives), never as retryable. The vocabulary is interim until
    /// the facade's error surface is frozen (CONTRACT.md:112 leaves it open).
    OutcomeUnknown,
}

impl ErrorKind {
    /// Returns the `(category, code-string)` classification for this error kind.
    ///
    /// Consolidates the per-variant category and code into a single match so
    /// that adding a new variant only requires one update site.
    pub(crate) fn classification(&self) -> (nebula_error::ErrorCategory, &'static str) {
        match self {
            Self::Transient => (nebula_error::ErrorCategory::External, "RESOURCE:TRANSIENT"),
            Self::Permanent => (
                nebula_error::ErrorCategory::Validation,
                "RESOURCE:PERMANENT",
            ),
            Self::Exhausted { .. } => {
                (nebula_error::ErrorCategory::Exhausted, "RESOURCE:EXHAUSTED")
            },
            Self::Backpressure => (
                nebula_error::ErrorCategory::RateLimit,
                "RESOURCE:BACKPRESSURE",
            ),
            Self::NotFound => (nebula_error::ErrorCategory::NotFound, "RESOURCE:NOT_FOUND"),
            Self::Cancelled => (nebula_error::ErrorCategory::Cancelled, "RESOURCE:CANCELLED"),
            Self::Revoked => (nebula_error::ErrorCategory::Unavailable, "RESOURCE:REVOKED"),
            Self::Ambiguous => (nebula_error::ErrorCategory::Conflict, "RESOURCE:AMBIGUOUS"),
            Self::CredentialUnavailable { .. } => (
                nebula_error::ErrorCategory::Unavailable,
                "RESOURCE:CREDENTIAL_UNAVAILABLE",
            ),
            Self::OutcomeUnknown => (
                nebula_error::ErrorCategory::External,
                "RESOURCE:OUTCOME_UNKNOWN",
            ),
        }
    }

    /// Whether this error kind is retryable by default.
    ///
    /// `Transient`, `Exhausted`, `Backpressure`, `Revoked`, and
    /// `CredentialUnavailable` represent conditions that resolve with time or
    /// backoff.
    pub(crate) fn is_default_retryable(&self) -> bool {
        matches!(
            self,
            Self::Transient
                | Self::Exhausted { .. }
                | Self::Backpressure
                | Self::Revoked
                | Self::CredentialUnavailable { .. }
        )
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transient => f.write_str("transient"),
            Self::Permanent => f.write_str("permanent"),
            Self::Exhausted { retry_after } => {
                if let Some(after) = retry_after {
                    write!(f, "exhausted (retry after {after:?})")
                } else {
                    f.write_str("exhausted")
                }
            },
            Self::Backpressure => f.write_str("backpressure"),
            Self::NotFound => f.write_str("not found"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::Revoked => f.write_str("revoked"),
            Self::Ambiguous => f.write_str("ambiguous"),
            Self::CredentialUnavailable { reason, .. } => {
                write!(f, "credential unavailable ({reason})")
            },
            Self::OutcomeUnknown => f.write_str("outcome unknown"),
        }
    }
}

/// Unified resource error.
#[derive(Debug)]
pub struct Error {
    kind: ErrorKind,
    /// Boxed, so that a `Result` with this error stays small.
    text: Box<Text>,
    resource_key: Option<ResourceKey>,
    source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

/// What an [`Error`] says, and to whom.
#[derive(Debug, Clone)]
struct Text {
    /// For logs.
    message: String,
    /// For the record of the node that failed.
    detail: Option<&'static str>,
    /// The credential slot at fault, when one is.
    slot: Option<Box<str>>,
}

impl Error {
    /// Creates a new error with the given kind and message.
    ///
    /// The message is for logs: it may quote the provider, so a failed node's
    /// record leaves it out. See [`with_detail`](Self::with_detail).
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            text: Box::new(Text {
                message: message.into(),
                detail: None,
                slot: None,
            }),
            resource_key: None,
            source: None,
        }
    }

    /// This error for another caller that waited on the same outcome.
    ///
    /// The source is not cloneable and stays with the original.
    pub(crate) fn duplicate(&self) -> Self {
        Self {
            kind: self.kind.clone(),
            text: self.text.clone(),
            resource_key: self.resource_key.clone(),
            source: None,
        }
    }

    /// Returns the error kind.
    pub fn kind(&self) -> &ErrorKind {
        &self.kind
    }

    /// What [`with_detail`](Self::with_detail) said, if anything.
    #[must_use]
    pub fn detail(&self) -> Option<&'static str> {
        self.text.detail
    }

    /// The credential slot whose credential the error is about, if it is about
    /// one of them.
    #[must_use]
    pub fn credential_slot(&self) -> Option<&str> {
        self.text.slot.as_deref()
    }

    /// What the schema of a configuration refused in it, with the place and the
    /// code of each mistake. Empty for any other error.
    ///
    /// A message may quote a submitted value, so it is for logs.
    pub fn schema_errors(&self) -> impl Iterator<Item = &ValidationError> {
        let source = self.source.as_deref();
        let one = source.and_then(|source| source.downcast_ref::<ValidationError>());
        let report = source.and_then(|source| source.downcast_ref::<ValidationReport>());
        one.into_iter()
            .chain(report.into_iter().flat_map(ValidationReport::errors))
    }

    /// Returns the resource key, if set.
    pub fn resource_key(&self) -> Option<&ResourceKey> {
        self.resource_key.as_ref()
    }

    /// Returns `true` if the error is retryable.
    ///
    /// `Transient`, `Exhausted`, `Backpressure`, and `Revoked` are
    /// retryable because they represent transient conditions that resolve
    /// with time or backoff (`Revoked` clears once the credential is
    /// re-registered).
    pub fn is_retryable(&self) -> bool {
        self.kind.is_default_retryable()
    }

    /// Returns the retry-after hint, if available.
    ///
    /// - `Exhausted` errors carry an explicit `retry_after` from the upstream.
    /// - `Backpressure` errors return a default 50ms hint (pool slots free up quickly).
    /// - `Revoked` errors return a 100ms hint (re-registration is operator-paced;
    ///   a short floor avoids a hot retry loop without stalling recovery).
    /// - `CredentialUnavailable` errors return the reason's hint
    ///   ([`CredentialUnavailableReason::retry_after`]): 30 s for what a person
    ///   has to put right, 40 s for a refused credential (the server renews it),
    ///   1 s otherwise (operations, refreshes and store outages settle quickly).
    pub fn retry_after(&self) -> Option<Duration> {
        match &self.kind {
            ErrorKind::Exhausted { retry_after } => *retry_after,
            ErrorKind::Backpressure => Some(Duration::from_millis(50)),
            ErrorKind::Revoked => Some(Duration::from_millis(100)),
            ErrorKind::CredentialUnavailable { reason } => Some(reason.retry_after()),
            _ => None,
        }
    }

    /// Attaches a resource key to this error.
    pub fn with_resource_key(mut self, key: ResourceKey) -> Self {
        self.resource_key = Some(key);
        self
    }

    /// Says on the record of the node that failed what went wrong, to whoever
    /// runs the workflow: "the server requires TLS". Without it the record
    /// names the kind of failure only.
    ///
    /// The text is static, as an
    /// [`OperationError`](crate::call::OperationError)'s is, so it cannot quote
    /// the provider or the configuration.
    #[must_use]
    pub fn with_detail(mut self, detail: &'static str) -> Self {
        self.text.detail = Some(detail);
        self
    }

    /// Names the credential slot the error is about.
    pub(crate) fn in_credential_slot(mut self, slot: &str) -> Self {
        self.text.slot = Some(slot.into());
        self
    }

    /// Attaches a source error.
    pub fn with_source(mut self, source: impl std::error::Error + Send + Sync + 'static) -> Self {
        self.source = Some(Box::new(source));
        self
    }

    // --- Convenience constructors ---

    /// Creates a transient (retryable) error.
    pub fn transient(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Transient, message)
    }

    /// Creates a permanent (non-retryable) error.
    pub fn permanent(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Permanent, message)
    }

    /// Creates an exhausted (rate-limited) error.
    pub fn exhausted(message: impl Into<String>, retry_after: Option<Duration>) -> Self {
        Self::new(ErrorKind::Exhausted { retry_after }, message)
    }

    /// Creates a not-found error for a missing resource key.
    pub fn not_found(key: &ResourceKey) -> Self {
        Self::new(ErrorKind::NotFound, format!("resource not found: {key}"))
            .with_resource_key(key.clone())
    }

    /// Creates a cancelled error.
    pub fn cancelled() -> Self {
        Self::new(ErrorKind::Cancelled, "operation cancelled")
    }

    /// Creates a revoked error (resource tainted by a credential revoke).
    ///
    /// Non-terminal — retryable with a short backoff (see
    /// [`is_retryable`](Self::is_retryable) / [`retry_after`](Self::retry_after)).
    pub fn revoked(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Revoked, message)
    }

    /// Creates an ambiguous-resolution error (more than one resolved-
    /// credential registration matched `(key, scope)` and no slot identity
    /// was supplied to disambiguate).
    ///
    /// Permanent caller error — never retried (the caller must supply a
    /// resolved slot identity or register single-tenant); classified as a
    /// client conflict, not a server failure.
    pub fn ambiguous(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Ambiguous, message)
    }

    /// Creates a credential-unavailable error: a bound credential denies use
    /// at its current material and the row is suspended.
    /// [`retry_after`](Self::retry_after) reports the reason's hint.
    pub fn credential_unavailable(reason: CredentialUnavailableReason) -> Self {
        Self::new(
            ErrorKind::CredentialUnavailable { reason },
            format!("bound credential unavailable: {reason}"),
        )
    }

    /// Creates an outcome-unknown error: a retry-unsafe provider call may
    /// have been applied, so it must not be retried blindly.
    pub fn outcome_unknown(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::OutcomeUnknown, message)
    }

    /// Creates a backpressure error.
    pub fn backpressure(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Backpressure, message)
    }

    /// An unknown credential slot rotated.
    ///
    /// Per slot model invariant: the engine emits a slot-name to
    /// `Resource::on_credential_refresh`; the implementer must handle
    /// every declared slot. If rotation arrives for a slot that was
    /// not declared via `#[credential]`, the engine surfaces this
    /// error so the operator can correlate it with a misconfigured
    /// dependency.
    pub fn unknown_credential_slot(key: ResourceKey, slot_name: &str) -> Self {
        Self::permanent(format!(
            "{key}: rotation for unknown credential slot `{slot_name}` — \
             slot was not declared via `#[credential(key = ...)]` on the resource struct"
        ))
        .with_resource_key(key)
    }

    /// Maps this error into the accessor [`nebula_core::CoreError`] surface.
    #[must_use]
    pub fn to_core_error(&self) -> nebula_core::CoreError {
        let key_label = self
            .resource_key()
            .map(|k| k.as_str().to_owned())
            .unwrap_or_else(|| "resource".to_owned());
        let detail = self.to_string();
        match self.kind() {
            ErrorKind::NotFound => nebula_core::CoreError::resource_not_found(key_label),
            ErrorKind::Ambiguous => nebula_core::CoreError::scope_violation(key_label, detail),
            ErrorKind::Cancelled => {
                nebula_core::CoreError::resource_unavailable(key_label, detail, false, None)
            },
            ErrorKind::Permanent => {
                nebula_core::CoreError::resource_unavailable(key_label, detail, false, None)
            },
            // Retrying could apply the effect twice: the only safe projection
            // is non-retryable.
            ErrorKind::OutcomeUnknown => {
                nebula_core::CoreError::resource_unavailable(key_label, detail, false, None)
            },
            ErrorKind::Transient
            | ErrorKind::Exhausted { .. }
            | ErrorKind::Backpressure
            | ErrorKind::Revoked
            | ErrorKind::CredentialUnavailable { .. } => {
                nebula_core::CoreError::resource_unavailable(
                    key_label,
                    detail,
                    true,
                    self.retry_after(),
                )
            },
        }
    }
}

impl From<nebula_core::CoreError> for Error {
    /// Maps an accessor-seam [`CoreError`](nebula_core::CoreError) back into a
    /// resource [`Error`], preserving the retryable / `retry_after`
    /// classification that [`to_core_error`](Error::to_core_error) projected
    /// onto `CoreError`.
    ///
    /// `CoreError::ResourceUnavailable` collapses the richer
    /// `Revoked`/`Backpressure`/`Exhausted` taxonomy into a single
    /// `retryable + retry_after` shape, so the inverse cannot recover that
    /// precision: a retryable error with a hint maps to `Exhausted`, a
    /// retryable error without one to `Transient`. That is enough for
    /// [`is_retryable`](Error::is_retryable) to stay correct, which is what
    /// retry machinery reads. Callers attach the resource key via
    /// [`with_resource_key`](Error::with_resource_key).
    ///
    /// `CoreError::CredentialUnavailable` follows the same rule: a resource
    /// whose credential cannot be read for now is retried, not given up.
    ///
    /// `CoreError::ResourceNotFound` maps back to
    /// [`NotFound`](ErrorKind::NotFound) with its key.
    /// `CoreError::CredentialNotFound` maps to
    /// [`Permanent`](ErrorKind::Permanent), not `NotFound`: `NotFound` means
    /// "no row under this resource key".
    ///
    /// The source chain is preserved (`err` becomes
    /// [`with_source`](Error::with_source)'s payload) so a caller walking
    /// `std::error::Error::source` still reaches the original `CoreError`
    /// instead of a dead end at the re-wrapped message.
    fn from(err: nebula_core::CoreError) -> Self {
        use nebula_core::CoreError;
        // Match on `&err` (not by value) so every arm can read the fields it
        // needs while leaving `err` itself intact to hand to `with_source`
        // below — the alternative (moving `err` into the match) would
        // partial-move `detail` out of the `ResourceUnavailable` arm and
        // make the source-chain attachment impossible.
        let unavailable = |retryable: bool, retry_after: Option<Duration>| match retry_after {
            _ if !retryable => ErrorKind::Permanent,
            Some(after) => ErrorKind::Exhausted {
                retry_after: Some(after),
            },
            None => ErrorKind::Transient,
        };
        let built = match &err {
            CoreError::ResourceUnavailable {
                detail,
                retryable,
                retry_after,
                ..
            } => Self::new(unavailable(*retryable, *retry_after), detail.clone()),
            CoreError::CredentialUnavailable {
                detail,
                retryable,
                retry_after,
                ..
            } => Self::new(unavailable(*retryable, *retry_after), *detail),
            CoreError::ResourceNotFound { key } => {
                let not_found =
                    Self::new(ErrorKind::NotFound, format!("resource not found: {key}"));
                match ResourceKey::new(key) {
                    Ok(key) => not_found.with_resource_key(key),
                    Err(_) => not_found,
                }
            },
            // A missing credential is not a missing resource: `NotFound`
            // means "no row under this resource key", and an optional
            // resource lookup reads it as "absent". It stays a permanent
            // fault of the caller's wiring.
            CoreError::CredentialNotFound { key } => {
                Self::new(ErrorKind::Permanent, format!("credential not found: {key}"))
            },
            CoreError::ScopeViolation { .. } => Self::new(ErrorKind::Ambiguous, err.to_string()),
            _ => Self::new(ErrorKind::Permanent, err.to_string()),
        };
        built.with_source(err)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(ref key) = self.resource_key {
            write!(f, "[{key}] ")?;
        }
        write!(f, "{}", self.text.message)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_ref()
            .map(|e| e.as_ref() as &(dyn std::error::Error + 'static))
    }
}

impl nebula_error::Classify for Error {
    fn category(&self) -> nebula_error::ErrorCategory {
        self.kind.classification().0
    }

    fn code(&self) -> nebula_error::ErrorCode {
        nebula_error::ErrorCode::new(self.kind.classification().1)
    }

    fn is_retryable(&self) -> bool {
        self.kind.is_default_retryable()
    }

    fn retry_hint(&self) -> Option<nebula_error::RetryHint> {
        self.retry_after().map(nebula_error::RetryHint::after)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_is_retryable() {
        let err = Error::transient("timeout");
        assert!(err.is_retryable());
        assert_eq!(*err.kind(), ErrorKind::Transient);
    }

    #[test]
    fn permanent_is_not_retryable() {
        let err = Error::permanent("bad config");
        assert!(!err.is_retryable());
        assert_eq!(*err.kind(), ErrorKind::Permanent);
    }

    #[test]
    fn exhausted_carries_retry_after() {
        let err = Error::exhausted("rate limited", Some(Duration::from_secs(30)));
        assert!(err.is_retryable());
        assert_eq!(err.retry_after(), Some(Duration::from_secs(30)));
    }

    #[test]
    fn exhausted_without_retry_after() {
        let err = Error::exhausted("quota depleted", None);
        assert!(err.is_retryable());
        assert_eq!(err.retry_after(), None);
    }

    #[test]
    fn to_core_error_maps_retryable_transient() {
        use nebula_error::Classify as _;
        let key = nebula_core::resource_key!("postgres");
        let err = Error::transient("upstream timeout").with_resource_key(key);
        let core = err.to_core_error();
        assert!(matches!(
            core,
            nebula_core::CoreError::ResourceUnavailable {
                retryable: true,
                ..
            }
        ));
        assert!(core.is_retryable());
    }

    #[test]
    fn to_core_error_reports_a_missing_resource_as_a_resource() {
        use nebula_error::Classify;

        let key = nebula_core::resource_key!("postgres");
        let core = Error::not_found(&key).to_core_error();
        assert!(
            matches!(&core, nebula_core::CoreError::ResourceNotFound { key } if key == "postgres"),
            "a missing resource is not a missing credential, got {core:?}"
        );
        assert_eq!(core.code().as_str(), "CORE:RESOURCE_NOT_FOUND");
        assert!(!core.is_retryable());
    }

    #[test]
    fn a_missing_resource_round_trips_through_core_error() {
        let key = nebula_core::resource_key!("postgres");
        let back = Error::from(Error::not_found(&key).to_core_error());
        assert_eq!(*back.kind(), ErrorKind::NotFound);
        assert_eq!(back.resource_key(), Some(&key));
    }

    #[test]
    fn a_missing_credential_is_never_read_as_a_missing_resource() {
        // An optional resource lookup turns `NotFound` into "absent"; a
        // credential that does not exist must not disappear that way.
        let missing =
            nebula_core::CoreError::credential_not_found(nebula_core::credential_key!("oauth"));
        let error = Error::from(missing);
        assert_eq!(*error.kind(), ErrorKind::Permanent);
        assert!(!error.is_retryable());
        assert!(
            matches!(
                error.to_core_error(),
                nebula_core::CoreError::ResourceUnavailable {
                    retryable: false,
                    ..
                }
            ),
            "stays a fatal, non-retryable fault at the action boundary"
        );
    }

    #[test]
    fn not_found_carries_resource_key() {
        let key = nebula_core::resource_key!("postgres");
        let err = Error::not_found(&key);
        assert_eq!(*err.kind(), ErrorKind::NotFound);
        assert_eq!(err.resource_key(), Some(&key));
        assert!(!err.is_retryable());
    }

    #[test]
    fn cancelled_is_not_retryable() {
        let err = Error::cancelled();
        assert!(!err.is_retryable());
        assert_eq!(*err.kind(), ErrorKind::Cancelled);
    }

    #[test]
    fn backpressure_is_retryable() {
        let err = Error::backpressure("pool full");
        assert!(err.is_retryable());
        assert_eq!(*err.kind(), ErrorKind::Backpressure);
    }

    #[test]
    fn backpressure_has_default_retry_after() {
        let err = Error::backpressure("pool full");
        assert_eq!(err.retry_after(), Some(Duration::from_millis(50)));
    }

    #[test]
    fn revoked_is_retryable_and_not_cancelled() {
        use nebula_error::{Classify, ErrorCategory};

        let err = Error::revoked("tainted by revoke");
        // A tainted resource is acquirable again once the credential is
        // re-registered — semantically transient, NOT terminal.
        assert!(err.is_retryable());
        assert_eq!(*err.kind(), ErrorKind::Revoked);
        assert_ne!(
            Classify::category(&err),
            ErrorCategory::Cancelled,
            "Revoked must not classify as Cancelled (it is non-terminal)"
        );
        assert_eq!(Classify::category(&err), ErrorCategory::Unavailable);
        assert_eq!(Classify::code(&err).as_str(), "RESOURCE:REVOKED");
        assert_eq!(
            err.retry_after(),
            Some(Duration::from_millis(100)),
            "Revoked carries a short retry hint"
        );
        let hint = Classify::retry_hint(&err).expect("Revoked has a retry hint");
        assert_eq!(hint.after, Some(Duration::from_millis(100)));
    }

    #[test]
    fn credential_unavailable_is_retryable_unavailable_with_reason_hints() {
        use nebula_error::{Classify, ErrorCategory};

        let reauth = Error::credential_unavailable(CredentialUnavailableReason::ReauthRequired);
        assert_eq!(
            *reauth.kind(),
            ErrorKind::CredentialUnavailable {
                reason: CredentialUnavailableReason::ReauthRequired,
            }
        );
        assert!(reauth.is_retryable());
        assert_eq!(Classify::category(&reauth), ErrorCategory::Unavailable);
        assert_eq!(
            Classify::code(&reauth).as_str(),
            "RESOURCE:CREDENTIAL_UNAVAILABLE"
        );
        assert_eq!(reauth.retry_after(), Some(Duration::from_secs(30)));
        assert_eq!(
            Classify::retry_hint(&reauth).and_then(|hint| hint.after),
            Some(Duration::from_secs(30))
        );

        let blocked = Error::credential_unavailable(CredentialUnavailableReason::OperationBlocked);
        assert_eq!(blocked.retry_after(), Some(Duration::from_secs(1)));
        // The strict availability read's refusals classify the same way and
        // carry their own hint: an absent credential is operator-paced, the
        // rest settle within a second.
        for (reason, hint, shown) in [
            (
                CredentialUnavailableReason::RefreshInFlight,
                Duration::from_secs(1),
                "credential refresh in flight",
            ),
            (
                CredentialUnavailableReason::Rebinding,
                Duration::from_secs(1),
                "credential rebinding to newer material",
            ),
            (
                CredentialUnavailableReason::CheckUnavailable,
                Duration::from_secs(1),
                "credential availability could not be checked",
            ),
            (
                CredentialUnavailableReason::Absent,
                Duration::from_secs(30),
                "credential absent",
            ),
            (
                CredentialUnavailableReason::Refused,
                Duration::from_secs(40),
                "credential refused by the provider and being renewed",
            ),
        ] {
            let error = Error::credential_unavailable(reason);
            assert!(error.is_retryable(), "{reason} is retryable");
            assert_eq!(Classify::category(&error), ErrorCategory::Unavailable);
            assert_eq!(
                Classify::code(&error).as_str(),
                "RESOURCE:CREDENTIAL_UNAVAILABLE"
            );
            assert_eq!(reason.retry_after(), hint);
            assert_eq!(error.retry_after(), Some(hint));
            assert_eq!(
                Classify::retry_hint(&error).and_then(|hint| hint.after),
                Some(hint)
            );
            assert_eq!(reason.to_string(), shown);
        }
        assert!(
            size_of::<ErrorKind>() <= 16,
            "the reason-derived hint keeps ErrorKind two words"
        );

        let core = reauth.to_core_error();
        assert!(matches!(
            core,
            nebula_core::CoreError::ResourceUnavailable {
                retryable: true,
                ..
            }
        ));
        assert!(
            !reauth.to_string().contains("secret"),
            "the message names the reason only"
        );
    }

    #[test]
    fn outcome_unknown_is_terminal_external_and_never_retried() {
        use nebula_error::{Classify, ErrorCategory};

        let key = nebula_core::resource_key!("ledger");
        let err = Error::outcome_unknown("write may have been applied").with_resource_key(key);
        assert_eq!(*err.kind(), ErrorKind::OutcomeUnknown);
        assert!(!err.is_retryable(), "an unknown outcome is never retried");
        assert!(!Classify::is_retryable(&err));
        assert_eq!(Classify::category(&err), ErrorCategory::External);
        assert_eq!(Classify::code(&err).as_str(), "RESOURCE:OUTCOME_UNKNOWN");
        assert_eq!(err.retry_after(), None);
        assert!(Classify::retry_hint(&err).is_none());
        assert_eq!(ErrorKind::OutcomeUnknown.to_string(), "outcome unknown");
        assert!(err.to_string().contains("ledger"));

        let core = err.to_core_error();
        assert!(matches!(
            core,
            nebula_core::CoreError::ResourceUnavailable {
                retryable: false,
                retry_after: None,
                ..
            }
        ));
        assert!(!core.is_retryable());
    }

    #[test]
    fn ambiguous_is_caller_conflict_not_internal() {
        use nebula_error::{Classify, ErrorCategory};

        let err = Error::ambiguous("two resolved-credential rows; supply slot identity");
        // An ambiguous resolution is a caller/wiring fault (the caller did
        // not pin a slot identity), NOT an internal invariant breach.
        assert_eq!(*err.kind(), ErrorKind::Ambiguous);
        assert_eq!(
            Classify::category(&err),
            ErrorCategory::Conflict,
            "Ambiguous must classify as a client conflict"
        );
        assert_ne!(
            Classify::category(&err),
            ErrorCategory::Internal,
            "Ambiguous must not surface as a 5xx server error"
        );
        assert!(
            ErrorCategory::Conflict.is_client_error(),
            "Conflict must be a client error"
        );
        assert!(
            !ErrorCategory::Conflict.is_server_error(),
            "Conflict must not be a server error"
        );
        // Permanent caller error — the caller must change how it resolves
        // the resource; never auto-retried.
        assert!(
            !err.is_retryable(),
            "Ambiguous is a permanent caller error, not retryable"
        );
        assert!(
            !Classify::category(&err).is_default_retryable(),
            "Conflict must not be default-retryable"
        );
        assert_eq!(Classify::code(&err).as_str(), "RESOURCE:AMBIGUOUS");
        assert_eq!(
            err.retry_after(),
            None,
            "Ambiguous carries no retry hint (permanent caller error)"
        );
        assert!(
            Classify::retry_hint(&err).is_none(),
            "Ambiguous exposes no retry hint"
        );
    }

    #[test]
    fn display_includes_resource_key() {
        let key = nebula_core::resource_key!("redis");
        let err = Error::transient("connection reset").with_resource_key(key);
        let msg = err.to_string();
        assert!(msg.contains("redis"), "expected 'redis' in: {msg}");
        assert!(msg.contains("connection reset"));
    }

    #[test]
    fn display_without_resource_key() {
        let err = Error::permanent("bad config");
        assert_eq!(err.to_string(), "bad config");
    }

    #[test]
    fn with_source_chains_error() {
        let inner = std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out");
        let err = Error::transient("connection failed").with_source(inner);
        let source = std::error::Error::source(&err);
        assert!(source.is_some());
    }

    #[test]
    fn permanent_is_caller_fault_not_internal() {
        use nebula_error::{Classify, ErrorCategory};

        let err = Error::permanent("invalid connection config");
        // `Permanent` is a caller/config fault (auth failure, bad config),
        // so it must surface as a 4xx client error, never a 5xx server one.
        assert_eq!(*err.kind(), ErrorKind::Permanent);
        assert_ne!(
            Classify::category(&err),
            ErrorCategory::Internal,
            "Permanent must not surface as a 5xx server error"
        );
        assert!(
            Classify::category(&err).is_client_error(),
            "Permanent must classify as a client error"
        );
        assert!(
            !Classify::category(&err).is_server_error(),
            "Permanent must not classify as a server error"
        );
        assert!(!err.is_retryable(), "Permanent is never retried");
    }

    #[test]
    fn from_core_error_preserves_retryable_classification() {
        use nebula_core::CoreError;

        // Retryable-with-hint round-trips to Exhausted (retryable).
        let retryable_with_hint = Error::from(CoreError::resource_unavailable(
            "postgres",
            "pool exhausted",
            true,
            Some(Duration::from_millis(250)),
        ));
        assert!(retryable_with_hint.is_retryable());
        assert_eq!(
            retryable_with_hint.retry_after(),
            Some(Duration::from_millis(250))
        );

        // Retryable-without-hint round-trips to Transient (retryable).
        let retryable_no_hint = Error::from(CoreError::resource_unavailable(
            "postgres",
            "upstream blip",
            true,
            None,
        ));
        assert!(retryable_no_hint.is_retryable());
        assert_eq!(*retryable_no_hint.kind(), ErrorKind::Transient);

        // Non-retryable round-trips to Permanent (not retryable).
        let permanent = Error::from(CoreError::resource_unavailable(
            "postgres",
            "auth rejected",
            false,
            None,
        ));
        assert!(!permanent.is_retryable());
        assert_eq!(*permanent.kind(), ErrorKind::Permanent);
    }
}
