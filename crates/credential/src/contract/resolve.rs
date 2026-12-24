//! Resolve result types for the v2 credential flow.
//!
//! These types model every possible outcome of credential resolution:
//! immediate completion, interactive pending states, and polling retries.
//! They also cover refresh, test, and interaction request/response types.

use std::{collections::HashMap, fmt, time::Duration};

use serde::{Deserialize, Serialize};

use crate::{AccountName, NoPendingState, PendingState};

// ── ResolveResult ──────────────────────────────────────────────────────

/// Outcome of an interactive [`Interactive::begin`](crate::Interactive::begin)
/// or [`Interactive::continue_resolve`](crate::Interactive::continue_resolve).
///
/// # Variants
///
/// - **Complete** -- credential ready immediately (API key, basic auth).
/// - **Pending** -- requires user interaction (OAuth2, SAML, or an out-of-band challenge).
/// - **Retry** -- framework should poll `continue_resolve()` after a delay;
///   valid only when continuing with [`UserInput::Poll`].
pub enum ResolveResult<S, P: PendingState = NoPendingState> {
    /// The credential is ready.
    Complete {
        /// What is stored.
        state: S,
        /// Whose account it is, if the provider said so on the way. The framework
        /// asks a [`Testable`](crate::Testable) type for the name when it is
        /// absent.
        account: Option<AccountName>,
    },

    /// Requires user interaction (OAuth2 redirect, SAML, or 2FA).
    ///
    /// **Credential returns raw `PendingState`.** Framework handles:
    /// - Encrypting and storing the state in `PendingStateStore`
    /// - Generating a CSPRNG `PendingToken` bound to owner
    /// - Atomically consuming state before one-shot callback/form/code
    ///   continuations; polling reads retain state until completion
    ///
    /// Credential author never calls `store_pending()` or
    /// `consume_pending()`.
    Pending {
        /// Raw typed pending state -- framework stores this securely.
        state: P,
        /// What to show/redirect the user.
        interaction: InteractionRequest,
    },

    /// Framework should call `continue_resolve()` again after delay.
    /// Used by polling-based interactive flows.
    Retry {
        /// How long to wait before the next poll.
        after: Duration,
    },
}

const REDACTED: &str = "[REDACTED]";

impl<S, P: PendingState> fmt::Debug for ResolveResult<S, P> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Complete { account, .. } => formatter
                .debug_struct("Complete")
                .field("state", &REDACTED)
                .field("account", account)
                .finish(),
            Self::Pending { .. } => formatter
                .debug_struct("Pending")
                .field("state", &REDACTED)
                .field("interaction", &REDACTED)
                .finish(),
            Self::Retry { after } => formatter
                .debug_struct("Retry")
                .field("after", after)
                .finish(),
        }
    }
}

/// Outcome of base [`Credential::resolve`](crate::Credential::resolve).
///
/// Pending state is intentionally absent. Credentials that advertise the
/// [`Interactive`](crate::Interactive) capability start through its required
/// typed `begin` method instead.
pub enum StaticResolveResult<S> {
    /// Credential resolved synchronously.
    Complete(S),
    /// Framework should retry the initial operation after this delay.
    Retry {
        /// Minimum delay before retrying.
        after: Duration,
    },
}

impl<S> fmt::Debug for StaticResolveResult<S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Complete(_) => formatter.debug_tuple("Complete").field(&REDACTED).finish(),
            Self::Retry { after } => formatter
                .debug_struct("Retry")
                .field("after", after)
                .finish(),
        }
    }
}

// ── InteractionRequest ─────────────────────────────────────────────────

/// What the UI should show or do after `resolve()` returns `Pending`.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub enum InteractionRequest {
    /// Redirect user's browser to this URL (OAuth2 authorization code).
    Redirect {
        /// Authorization URL to redirect to.
        url: String,
    },

    /// Auto-submit a POST form to IdP (SAML POST binding).
    FormPost {
        /// IdP endpoint URL.
        url: String,
        /// Form fields to submit.
        fields: Vec<(String, String)>,
    },

    /// Display information to user (SMS code, TOTP, or another challenge).
    DisplayInfo {
        /// Dialog title.
        title: String,
        /// Instructional message.
        message: String,
        /// Structured display payload.
        data: DisplayData,
        /// Seconds until this information expires.
        expires_in: Option<u64>,
    },
}

impl fmt::Debug for InteractionRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Redirect { .. } => formatter
                .debug_struct("Redirect")
                .field("url", &REDACTED)
                .finish(),
            Self::FormPost { fields, .. } => formatter
                .debug_struct("FormPost")
                .field("url", &REDACTED)
                .field("field_count", &fields.len())
                .finish(),
            Self::DisplayInfo { expires_in, .. } => formatter
                .debug_struct("DisplayInfo")
                .field("payload", &REDACTED)
                .field("expires_in", expires_in)
                .finish(),
        }
    }
}

/// Structured data to display during an interactive flow.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub enum DisplayData {
    /// User types this code in an out-of-band verifier.
    UserCode {
        /// The user code to enter.
        code: String,
        /// URL where the user enters the code.
        verification_uri: String,
        /// Pre-filled verification URL (optional).
        verification_uri_complete: Option<String>,
    },
    /// Generic text display (instructions, QR codes, etc.).
    Text(String),
}

impl fmt::Debug for DisplayData {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UserCode { .. } => formatter.debug_tuple("UserCode").field(&REDACTED).finish(),
            Self::Text(_) => formatter.debug_tuple("Text").field(&REDACTED).finish(),
        }
    }
}

// ── UserInput ──────────────────────────────────────────────────────────

/// What the user/callback provides back to `continue_resolve()`.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub enum UserInput {
    /// OAuth2 callback: GET with query parameters (code, state).
    Callback {
        /// Query parameters from the callback URL.
        params: HashMap<String, String>,
    },

    /// SAML callback: POST with form data (SAMLResponse, RelayState).
    FormData {
        /// Form fields from the POST body.
        params: HashMap<String, String>,
    },

    /// Check whether a polling-based interaction has completed.
    Poll,

    /// User entered a code (SMS, TOTP, 2FA).
    Code {
        /// The code the user entered.
        code: String,
    },
}

impl fmt::Debug for UserInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Callback { params } => formatter
                .debug_struct("Callback")
                .field("param_count", &params.len())
                .finish(),
            Self::FormData { params } => formatter
                .debug_struct("FormData")
                .field("param_count", &params.len())
                .finish(),
            Self::Poll => formatter.write_str("Poll"),
            Self::Code { .. } => formatter.debug_tuple("Code").field(&REDACTED).finish(),
        }
    }
}

/// Why a credential transitioned to
/// a refresh report requiring full authentication.
///
/// Surfaces per sub-spec §3.4 (sentinel threshold) and the existing
/// rotation-failure path (`refresh_token` invalidated by the IdP).
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReauthReason {
    /// The IdP rejected the refresh — typically a rotated `refresh_token`
    /// that has been invalidated. Provider text is deliberately discarded:
    /// it may echo tokens or request material.
    ProviderRejected,
    /// Sentinel threshold exceeded — the credential keeps crashing
    /// mid-refresh. Per sub-spec §3.4 N=3 events within 1h escalate the
    /// credential to `ReauthRequired`.
    SentinelRepeated {
        /// Number of sentinel events observed within `window_secs`.
        event_count: u32,
        /// Length of the rolling window over which `event_count` was
        /// counted (seconds).
        window_secs: u64,
    },
    /// The credential lacks the refresh material required for a refresh
    /// (e.g., OAuth2 state has no `refresh_token`). Locally detected;
    /// the IdP was never contacted. Operators should re-auth (likely
    /// after fixing scope / `grant_type` configuration).
    ///
    /// Distinct from [`ReauthReason::ProviderRejected`] — that variant
    /// implies the IdP returned an error; this one means we never even
    /// reached the IdP because the local state was unusable for refresh.
    MissingRefreshMaterial,
}

impl ReauthReason {
    /// Stable, payload-free reason code for UI, metrics, audit, and errors.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::ProviderRejected => "provider_rejected",
            Self::SentinelRepeated { .. } => "sentinel_repeated",
            Self::MissingRefreshMaterial => "missing_refresh_material",
        }
    }
}

impl fmt::Debug for ReauthReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProviderRejected => formatter.write_str("ProviderRejected"),
            Self::SentinelRepeated {
                event_count,
                window_secs,
            } => formatter
                .debug_struct("SentinelRepeated")
                .field("event_count", event_count)
                .field("window_secs", window_secs)
                .finish(),
            Self::MissingRefreshMaterial => formatter.write_str("MissingRefreshMaterial"),
        }
    }
}

// ── TestResult ─────────────────────────────────────────────────────────

/// Stable, secret-free classification for a provider-side credential-test
/// rejection.
///
/// Provider response text is untrusted and may echo tokens, authorization
/// headers, account identifiers, or request bodies. Implementations must map
/// it to this payload-free, extensible vocabulary locally and discard the raw
/// text before returning from [`Testable::test`](crate::Testable::test).
///
/// This represents a definitive negative probe outcome
/// (`Ok(TestResult::Failed { .. })`). It deliberately does not reuse
/// [`ProviderErrorKind`](crate::ProviderErrorKind), which classifies failures
/// that prevented the operation from determining validity (including their
/// retryability) and therefore travel through `Err`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TestFailureCode {
    /// The provider rejected the presented authentication material.
    AuthenticationRejected,
    /// Authentication succeeded but the principal lacks required permission.
    PermissionDenied,
    /// The provider account is disabled, locked, suspended, or restricted.
    AccountRestricted,
    /// The credential or its provider-specific setup is invalid.
    InvalidConfiguration,
    /// A classified rejection that does not fit another stable category.
    Other,
}

/// Outcome of [`Testable::test`](crate::Testable::test).
///
/// Per Tech Spec §15.4 the type-level `Testable` membership already
/// encodes "this credential supports testing," so the post-§15.4
/// signature is `Result<TestResult, CredentialError>` without an
/// `Option` carve-out for "not testable" — non-testable credentials
/// simply do not implement [`Testable`](crate::Testable).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TestResult {
    /// Credential works -- authenticated successfully.
    Success {
        /// Whose account it is, if the provider said so.
        account: Option<AccountName>,
    },
    /// Credential was rejected with a stable, secret-free classification.
    Failed {
        /// Payload-free failure category. Raw provider text never crosses this
        /// seam.
        code: TestFailureCode,
    },
}

impl TestResult {
    /// Whether the provider accepted the credential.
    #[must_use]
    pub const fn is_success(&self) -> bool {
        matches!(self, Self::Success { .. })
    }

    /// The stable rejection code, or `None` for [`Success`](Self::Success).
    #[must_use]
    pub const fn failure_code(&self) -> Option<TestFailureCode> {
        match self {
            Self::Success { .. } => None,
            Self::Failed { code } => Some(*code),
        }
    }
}

// ── RefreshPolicy ──────────────────────────────────────────────────────

/// Controls when and how the framework refreshes this credential.
///
/// Used as an associated const on the
/// [`Refreshable`](crate::Refreshable) sub-trait:
/// [`Refreshable::REFRESH_POLICY`](crate::Refreshable::REFRESH_POLICY).
/// Non-refreshable credentials do not declare a policy because they do
/// not implement [`Refreshable`](crate::Refreshable).
///
/// All fields are const-compatible (`Duration::from_secs` is `const fn`
/// since Rust 1.53).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefreshPolicy {
    /// Refresh this long before `expires_at()`. Default: 5 minutes.
    pub early_refresh: Duration,
    /// Minimum backoff between retry attempts on refresh failure.
    /// Default: 5 seconds.
    pub min_retry_backoff: Duration,
    /// Add random jitter `(0..jitter)` to `early_refresh` to prevent
    /// thundering herd. Default: 30 seconds.
    pub jitter: Duration,
}

impl RefreshPolicy {
    /// Sensible defaults for most credential types.
    pub const DEFAULT: Self = Self {
        early_refresh: Duration::from_mins(5),
        min_retry_backoff: Duration::from_secs(5),
        jitter: Duration::from_secs(30),
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroize::{Zeroize, ZeroizeOnDrop};

    const SECRET_CANARY: &str = "credential-contract-secret-NEVER-DEBUG-7c2e";

    #[derive(Debug, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
    struct SecretPending {
        secret: String,
    }

    impl PendingState for SecretPending {
        const KIND: &'static str = "secret_debug_probe";

        fn expires_in(&self) -> Duration {
            Duration::from_mins(1)
        }
    }

    #[test]
    fn resolve_result_debug_redacts_complete_and_pending_state() {
        let complete = ResolveResult::<String>::Complete {
            state: SECRET_CANARY.to_owned(),
            account: AccountName::new(SECRET_CANARY),
        };
        let pending = ResolveResult::<String, SecretPending>::Pending {
            state: SecretPending {
                secret: SECRET_CANARY.to_owned(),
            },
            interaction: InteractionRequest::Redirect {
                url: format!("https://provider.example/?state={SECRET_CANARY}"),
            },
        };

        for debug in [format!("{complete:?}"), format!("{pending:?}")] {
            assert!(
                !debug.contains(SECRET_CANARY),
                "resolve result Debug must not expose state or interaction payload: {debug}"
            );
        }
    }

    #[test]
    fn interaction_request_debug_redacts_every_payload_shape() {
        let interactions = [
            InteractionRequest::Redirect {
                url: format!("https://provider.example/?state={SECRET_CANARY}"),
            },
            InteractionRequest::FormPost {
                url: format!("https://provider.example/?state={SECRET_CANARY}"),
                fields: vec![(SECRET_CANARY.to_owned(), SECRET_CANARY.to_owned())],
            },
            InteractionRequest::DisplayInfo {
                title: SECRET_CANARY.to_owned(),
                message: SECRET_CANARY.to_owned(),
                data: DisplayData::Text(SECRET_CANARY.to_owned()),
                expires_in: Some(60),
            },
        ];

        for interaction in interactions {
            let debug = format!("{interaction:?}");
            assert!(
                !debug.contains(SECRET_CANARY),
                "interaction Debug must not expose its payload: {debug}"
            );
        }
    }

    #[test]
    fn display_data_debug_redacts_user_code_and_text() {
        let values = [
            DisplayData::UserCode {
                code: SECRET_CANARY.to_owned(),
                verification_uri: format!("https://provider.example/{SECRET_CANARY}"),
                verification_uri_complete: Some(format!(
                    "https://provider.example/?code={SECRET_CANARY}"
                )),
            },
            DisplayData::Text(SECRET_CANARY.to_owned()),
        ];

        for value in values {
            let debug = format!("{value:?}");
            assert!(
                !debug.contains(SECRET_CANARY),
                "display data Debug must not expose user-facing codes or text: {debug}"
            );
        }
    }

    #[test]
    fn user_input_debug_redacts_callback_form_and_code_values() {
        let inputs = [
            UserInput::Callback {
                params: HashMap::from([(SECRET_CANARY.to_owned(), SECRET_CANARY.to_owned())]),
            },
            UserInput::FormData {
                params: HashMap::from([(SECRET_CANARY.to_owned(), SECRET_CANARY.to_owned())]),
            },
            UserInput::Code {
                code: SECRET_CANARY.to_owned(),
            },
        ];

        for input in inputs {
            let debug = format!("{input:?}");
            assert!(
                !debug.contains(SECRET_CANARY),
                "user input Debug must not expose callback or code values: {debug}"
            );
        }
    }

    #[test]
    fn test_result_accessors_and_debug_expose_only_payload_free_codes() {
        let success = TestResult::Success { account: None };
        assert!(success.is_success());
        assert_eq!(success.failure_code(), None);
        let named = TestResult::Success {
            account: AccountName::new(SECRET_CANARY),
        };
        assert!(!format!("{named:?}").contains(SECRET_CANARY));

        for code in [
            TestFailureCode::AuthenticationRejected,
            TestFailureCode::PermissionDenied,
            TestFailureCode::AccountRestricted,
            TestFailureCode::InvalidConfiguration,
            TestFailureCode::Other,
        ] {
            let result = TestResult::Failed { code };
            assert!(!result.is_success());
            assert_eq!(result.failure_code(), Some(code));
            let debug = format!("{result:?}");
            assert!(debug.contains(&format!("{code:?}")));
            assert!(!debug.contains(SECRET_CANARY));
        }
    }
}
