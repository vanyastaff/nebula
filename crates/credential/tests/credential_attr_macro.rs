//! Integration coverage for the `#[nebula_credential::credential]` attribute
//! macro (ADR-0088 D1).
//!
//! The built-in credentials (api_key / basic_auth / oauth2) are dogfooded onto
//! the macro and their own suites are the primary oracle, but they only
//! exercise the `StaticSecret` and `RefreshPair` shapes. These synthetic
//! credentials cover the paths the built-ins do not:
//!
//! - capability **inference from method presence** for every sub-trait, folded
//!   through [`compute_capabilities`],
//! - the **synthesized** `metadata()` (the built-ins all hand-write theirs).
//!
//! Every state is `SecretToken` (itself a `CredentialState` via
//! `identity_state!`), so the fixtures need no bespoke state type.

use std::time::Duration;

use nebula_credential::{
    AuthPattern, AuthScheme, Capabilities, Component, Credential, CredentialContext,
    CredentialRegistry, EgressShape, InstanceBinding, PendingState, RefreshAttempt,
    RefreshExecutionMode, RefreshPolicy, RefreshReport, RefreshStrategyKind, RegisterError,
    RetryDelay, SchemeFamily, SecretString, compute_capabilities,
    error::CredentialError,
    resolve::{InteractionRequest, ResolveResult, StaticResolveResult, TestResult, UserInput},
    scheme::{OAuth2Token, SecretToken},
};
use serde::{Deserialize, Serialize};

fn token() -> SecretToken {
    SecretToken::new(SecretString::new("t"))
}

struct MetadataOnly;

#[nebula_credential::credential(
    key = "test_metadata_only",
    name = "Metadata Only",
    description = "fixture",
    icon = "key",
    doc_url = "https://example.test/credentials/metadata-only"
)]
impl MetadataOnly {
    type Config = serde_json::Value;
    type Scheme = SecretToken;
    type State = SecretToken;

    fn project(state: &SecretToken) -> SecretToken {
        state.clone()
    }

    async fn resolve(
        _properties: &serde_json::Value,
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(token()))
    }
}

#[test]
fn synthesized_metadata_uses_curated_inline_icon() {
    let mut registry = CredentialRegistry::new();
    registry
        .register(MetadataOnly, "credential-attribute-metadata-test")
        .expect("the synthesized static credential metadata is valid");
    let metadata = registry
        .definition(MetadataOnly::KEY)
        .expect("registered metadata is available");

    assert_eq!(
        metadata.base().icon(),
        &nebula_credential::Icon::inline("key")
    );
    assert_eq!(metadata.pattern(), AuthPattern::SecretToken);
    assert_eq!(
        metadata.base().documentation_url(),
        Some("https://example.test/credentials/metadata-only")
    );
}

// ── Refreshable-only: synthesized metadata ───────────────────────────────

struct RefreshOnly;

#[nebula_credential::credential(
    key = "test_refresh_only",
    name = "Refresh Only",
    description = "fixture",
    icon = "sync",
    doc_url = "https://example.test/credentials/refresh-only"
)]
impl RefreshOnly {
    type Config = serde_json::Value;
    type Scheme = SecretToken;
    type State = SecretToken;

    const REFRESH_EXECUTION_MODE: RefreshExecutionMode = RefreshExecutionMode::Local;

    fn project(state: &SecretToken) -> SecretToken {
        state.clone()
    }

    async fn resolve(
        _properties: &serde_json::Value,
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(token()))
    }

    async fn refresh(_state: &mut SecretToken, attempt: RefreshAttempt<'_>) -> RefreshReport {
        attempt.local_refresh_completed()
    }
}

#[test]
fn refresh_only_infers_refreshable() {
    assert_eq!(
        compute_capabilities::<RefreshOnly>(),
        Capabilities::REFRESHABLE,
        "only `fn refresh` is present, so only REFRESHABLE should be reported"
    );
}

#[test]
fn erased_credential_exposes_exact_computed_capabilities() {
    let credential: &dyn nebula_credential::AnyCredential = &RefreshOnly;

    assert_eq!(credential.capabilities(), Capabilities::REFRESHABLE);
}

#[test]
fn refresh_only_synthesizes_metadata_from_args() {
    assert_eq!(
        RefreshOnly::metadata(),
        nebula_credential::Metadata::new(
            nebula_credential::metadata_name!("Refresh Only"),
            "fixture",
        )
        .with_icon(nebula_credential::Icon::inline("sync"))
        .with_documentation_url("https://example.test/credentials/refresh-only")
    );
}

// ── Dynamic (leased): infers DYNAMIC ─────────────────────────────────────

struct LeasedThing;

#[nebula_credential::credential(key = "test_leased", name = "Leased Thing")]
impl LeasedThing {
    type Config = serde_json::Value;
    type Scheme = SecretToken;
    type State = SecretToken;

    fn project(state: &SecretToken) -> SecretToken {
        state.clone()
    }

    async fn resolve(
        _properties: &serde_json::Value,
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(token()))
    }

    async fn release(
        _state: &SecretToken,
        _ctx: &CredentialContext,
    ) -> Result<(), CredentialError> {
        Ok(())
    }
}

#[test]
fn release_infers_dynamic() {
    assert_eq!(
        compute_capabilities::<LeasedThing>(),
        Capabilities::DYNAMIC,
        "only `fn release` is present, so only DYNAMIC should be reported"
    );
}

// ── Revocable + Testable: multi-flag inference ───────────────────────────

struct RevTest;

#[nebula_credential::credential(key = "test_revtest", name = "Rev Test")]
impl RevTest {
    type Config = serde_json::Value;
    type Scheme = SecretToken;
    type State = SecretToken;

    fn project(state: &SecretToken) -> SecretToken {
        state.clone()
    }

    async fn resolve(
        _properties: &serde_json::Value,
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(token()))
    }

    async fn revoke(
        _state: &mut SecretToken,
        _ctx: &CredentialContext,
    ) -> Result<(), CredentialError> {
        Ok(())
    }

    async fn test(
        _scheme: &SecretToken,
        _ctx: &CredentialContext,
    ) -> Result<TestResult, CredentialError> {
        Ok(TestResult::Success)
    }
}

#[test]
fn revoke_and_test_infer_both_flags() {
    assert_eq!(
        compute_capabilities::<RevTest>(),
        Capabilities::REVOCABLE | Capabilities::TESTABLE,
        "`fn revoke` + `fn test` present, neither refresh nor release"
    );
}

// ── Interactive: happy-path continue_resolve + type Pending ───────────────

#[derive(Clone, Serialize, Deserialize, zeroize::Zeroize, zeroize::ZeroizeOnDrop)]
struct MyPending {
    nonce: String,
}

impl PendingState for MyPending {
    const KIND: &'static str = "test_interactive_pending";

    fn expires_in(&self) -> Duration {
        Duration::from_mins(10)
    }
}

struct InteractiveThing;

#[nebula_credential::credential(key = "test_interactive", name = "Interactive Thing")]
impl InteractiveThing {
    type Config = serde_json::Value;
    type Scheme = SecretToken;
    type State = SecretToken;
    type Pending = MyPending;

    fn project(state: &SecretToken) -> SecretToken {
        state.clone()
    }

    async fn resolve(
        _properties: &serde_json::Value,
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(token()))
    }

    async fn begin(
        _properties: &serde_json::Value,
        _ctx: &CredentialContext,
    ) -> Result<ResolveResult<SecretToken, MyPending>, CredentialError> {
        Ok(ResolveResult::Pending {
            state: MyPending {
                nonce: "nonce".to_owned(),
            },
            interaction: InteractionRequest::Redirect {
                url: "https://example.test/authorize".to_owned(),
            },
        })
    }

    async fn continue_resolve(
        _pending: &MyPending,
        _input: &UserInput,
        _ctx: &CredentialContext,
    ) -> Result<ResolveResult<SecretToken, MyPending>, CredentialError> {
        Ok(ResolveResult::Complete(token()))
    }
}

#[test]
fn continue_resolve_with_pending_infers_interactive() {
    assert_eq!(
        compute_capabilities::<InteractiveThing>(),
        Capabilities::INTERACTIVE,
        "`fn continue_resolve` + `type Pending` present, no other capability methods"
    );
}

// ── F3 containment law: registration rejects a Refreshable credential whose ──
// scheme family declares no active refresh class.

#[test]
fn register_rejects_refreshable_on_static_only_family() {
    // `RefreshOnly` implements `Refreshable` (it has `fn refresh`) but its
    // `type Scheme = SecretToken`, whose family (`SecretTokenFamily`) declares
    // `refresh_classes = [Static]`. The F3 containment law must reject it at
    // registration rather than ship a credential whose refresh is unsound.
    let mut registry = CredentialRegistry::new();
    let err = registry
        .register(RefreshOnly, "test_crate")
        .expect_err("Refreshable on a Static-only family must be rejected");
    match err {
        RegisterError::UnsoundFamily { key, .. } => {
            assert_eq!(key, "test_refresh_only");
        },
        other => panic!("expected UnsoundFamily, got {other:?}"),
    }
}

#[test]
fn register_accepts_non_refreshable_on_static_family() {
    // `RevTest` is Revocable + Testable but NOT Refreshable, so the containment
    // gate does not apply — a Static-family credential that never refreshes is
    // sound and registers cleanly.
    let mut registry = CredentialRegistry::new();
    registry
        .register(RevTest, "test_crate")
        .expect("non-Refreshable credential on a Static family is sound");
}

// ── Refreshable on non-`RefreshToken` families ───────────────────────────
//
// Any engine-drivable refresh class makes a Refreshable credential sound, not
// only a refresh-token grant.

struct ReAcquireOnly;

#[nebula_credential::credential(key = "test_reacquire_only", name = "ReAcquire Only")]
impl ReAcquireOnly {
    type Config = serde_json::Value;
    // `InstanceBindingFamily` declares only `ReAcquire`.
    type Scheme = InstanceBinding;
    type State = SecretToken;

    const REFRESH_EXECUTION_MODE: RefreshExecutionMode = RefreshExecutionMode::Local;

    fn project(_state: &SecretToken) -> InstanceBinding {
        InstanceBinding::new("aws", "arn:aws:iam::123456789012:role/Test")
    }

    async fn resolve(
        _properties: &serde_json::Value,
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(token()))
    }

    async fn refresh(_state: &mut SecretToken, attempt: RefreshAttempt<'_>) -> RefreshReport {
        attempt.local_refresh_completed()
    }
}

/// A plugin-style family whose only renewal is a local key-to-token mint.
struct LocalMintFamily;

impl SchemeFamily for LocalMintFamily {
    const EGRESS: &'static [EgressShape] = &[EgressShape::InlineSecret];
    fn refresh_classes() -> &'static [RefreshStrategyKind] {
        &[RefreshStrategyKind::ReMintLocal]
    }
    fn pattern() -> AuthPattern {
        AuthPattern::Custom
    }
}

#[derive(AuthScheme)]
#[auth_scheme(pattern = Custom, family = LocalMintFamily, public)]
struct LocalMintAssertion {
    audience: String,
}

struct ReMintOnly;

#[nebula_credential::credential(key = "test_remint_only", name = "ReMint Only")]
impl ReMintOnly {
    type Config = serde_json::Value;
    type Scheme = LocalMintAssertion;
    type State = SecretToken;

    const REFRESH_EXECUTION_MODE: RefreshExecutionMode = RefreshExecutionMode::Local;

    fn project(_state: &SecretToken) -> LocalMintAssertion {
        LocalMintAssertion {
            audience: "https://example.test".to_owned(),
        }
    }

    async fn resolve(
        _properties: &serde_json::Value,
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(token()))
    }

    async fn refresh(_state: &mut SecretToken, attempt: RefreshAttempt<'_>) -> RefreshReport {
        attempt.local_refresh_completed()
    }
}

#[test]
fn register_accepts_refreshable_on_reacquire_only_family() {
    CredentialRegistry::new()
        .register(ReAcquireOnly, "test_crate")
        .expect("Refreshable credential on a ReAcquire family is sound");
}

#[test]
fn register_accepts_refreshable_on_remint_local_only_family() {
    assert_eq!(
        ReMintOnly::project(&token()).audience,
        "https://example.test"
    );
    CredentialRegistry::new()
        .register(ReMintOnly, "test_crate")
        .expect("Refreshable credential on a ReMintLocal family is sound");
}

struct InvalidRetryFloor;

#[nebula_credential::credential(key = "test_invalid_retry_floor", name = "Invalid Retry Floor")]
impl InvalidRetryFloor {
    type Config = serde_json::Value;
    type Scheme = OAuth2Token;
    type State = SecretToken;

    const REFRESH_POLICY: RefreshPolicy = RefreshPolicy {
        early_refresh: Duration::from_mins(5),
        min_retry_backoff: Duration::from_secs(RetryDelay::MAX_SECS)
            .saturating_add(Duration::from_nanos(1)),
        jitter: Duration::from_secs(30),
    };

    fn project(state: &SecretToken) -> OAuth2Token {
        OAuth2Token::new(state.token().clone())
    }

    async fn resolve(
        _properties: &serde_json::Value,
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(token()))
    }

    async fn refresh(_state: &mut SecretToken, attempt: RefreshAttempt<'_>) -> RefreshReport {
        attempt.local_refresh_completed()
    }
}

#[test]
fn registration_rejects_retry_floor_above_durable_limit() {
    let mut registry = CredentialRegistry::new();
    let error = registry
        .register(InvalidRetryFloor, "invalid-retry-floor-test")
        .expect_err("an unrepresentable retry floor must fail startup admission");

    assert!(
        registry.is_empty(),
        "failed admission must not mutate the registry"
    );
    assert!(matches!(
        error,
        RegisterError::InvalidRefreshRetryBackoff {
            key: "test_invalid_retry_floor",
            source: nebula_credential::RetryDelayError::TooLong,
        }
    ));
}
