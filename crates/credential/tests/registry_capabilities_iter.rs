//! What `CredentialRegistry` reports about the types it holds.
//!
//! 1. `capabilities_of(key)` is exactly the set of operations the type implements.
//! 2. `iter_compatible(required)` returns the types that have **every** required
//!    capability; an empty set returns all of them. An operator UI that asks
//!    "which credentials can refresh and revoke" relies on it.

use nebula_core::auth::{
    AuthPattern, AuthScheme, EgressShape, RefreshStrategyKind, SchemeFamily, SensitiveScheme,
};
use nebula_credential::{
    Capabilities, CredentialContext, CredentialRegistry, CredentialState, RefreshAttempt,
    RefreshExecutionMode, RefreshReport, SecretString, StateWireFingerprint,
    error::CredentialError, resolve::StaticResolveResult, scheme::SecretToken,
};
use serde::{Deserialize, Serialize};

// ── Static probe credential — zero capabilities ────────────────────

pub struct StaticProbe;

#[nebula_credential::credential(key = "probe.static", name = "StaticProbe")]
impl StaticProbe {
    type Config = ();
    type Scheme = SecretToken;
    type State = SecretToken;

    fn project(state: &SecretToken) -> SecretToken {
        state.clone()
    }

    async fn resolve(
        _properties: &(),
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(SecretToken::new(
            SecretString::new("static-probe"),
        )))
    }
}

// ── Active-refresh probe scheme + family ────────────────────────────
//
// A `Refreshable` credential is sound only on a scheme whose family declares an
// active wire-intrinsic refresh class (F3 containment law, enforced at
// registration). `SecretToken`'s family is `Static`-only, so the refreshable
// probe carries its own minimal scheme whose family permits `RefreshToken`.

pub struct ProbeRefreshFamily;

impl SchemeFamily for ProbeRefreshFamily {
    const EGRESS: &'static [EgressShape] = &[EgressShape::InlineSecret];
    fn refresh_classes() -> &'static [RefreshStrategyKind] {
        &[RefreshStrategyKind::RefreshToken]
    }
    fn pattern() -> AuthPattern {
        AuthPattern::OAuth2
    }
}

#[derive(
    Clone, Serialize, Deserialize, zeroize::Zeroize, zeroize::ZeroizeOnDrop, StateWireFingerprint,
)]
pub struct ProbeToken {
    token: String,
}

impl AuthScheme for ProbeToken {
    type Family = ProbeRefreshFamily;
    fn pattern() -> AuthPattern {
        AuthPattern::OAuth2
    }
}

impl SensitiveScheme for ProbeToken {}

impl CredentialState for ProbeToken {
    const KIND: &'static str = "probe.refreshable.token";
    const VERSION: u32 = 1;
}

// ── Refreshable + Revocable probe credential ────────────────────────

pub struct RefreshableProbe;

#[nebula_credential::credential(key = "probe.refreshable", name = "RefreshableProbe")]
impl RefreshableProbe {
    type Config = ();
    type Scheme = ProbeToken;
    type State = ProbeToken;

    const REFRESH_EXECUTION_MODE: RefreshExecutionMode = RefreshExecutionMode::Local;

    fn project(state: &ProbeToken) -> ProbeToken {
        state.clone()
    }

    async fn resolve(
        _properties: &(),
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<ProbeToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(ProbeToken {
            token: "refreshable-probe".to_owned(),
        }))
    }

    async fn refresh(_state: &mut ProbeToken, attempt: RefreshAttempt<'_>) -> RefreshReport {
        attempt.local_refresh_completed()
    }

    async fn revoke(
        _state: &mut ProbeToken,
        _ctx: &CredentialContext,
    ) -> Result<(), CredentialError> {
        Ok(())
    }
}

// ── Probe assertions ────────────────────────────────────────────────

#[test]
fn capabilities_of_reports_static_probe_as_empty() {
    let mut registry = CredentialRegistry::new();
    registry
        .register(&StaticProbe)
        .expect("static-probe registration must succeed");

    let caps = registry
        .capabilities_of("probe.static")
        .expect("registered key must have a capability set");
    assert_eq!(
        caps,
        Capabilities::empty(),
        "static probe declares no capabilities; bitflag set must be empty"
    );
}

#[test]
fn capabilities_of_reports_refreshable_probe_as_refreshable_plus_revocable() {
    let mut registry = CredentialRegistry::new();
    registry
        .register(&RefreshableProbe)
        .expect("refreshable-probe registration must succeed");

    let caps = registry
        .capabilities_of("probe.refreshable")
        .expect("registered key must have a capability set");
    assert_eq!(
        caps,
        Capabilities::REFRESHABLE | Capabilities::REVOCABLE,
        "refreshable probe declares Refreshable + Revocable; bitflag set must reflect that"
    );
}

#[test]
fn capabilities_of_returns_none_for_unknown_key() {
    let registry = CredentialRegistry::new();
    assert!(registry.capabilities_of("nonexistent.key").is_none());
}

#[test]
fn iter_compatible_with_empty_filter_returns_every_entry() {
    let mut registry = CredentialRegistry::new();
    registry
        .register(&StaticProbe)
        .expect("static registration");
    registry
        .register(&RefreshableProbe)
        .expect("refreshable registration");

    let mut keys: Vec<&str> = registry
        .iter_compatible(Capabilities::empty())
        .map(|(k, _)| k)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, vec!["probe.refreshable", "probe.static"]);
}

#[test]
fn iter_compatible_with_refreshable_filter_excludes_static_probe() {
    let mut registry = CredentialRegistry::new();
    registry
        .register(&StaticProbe)
        .expect("static registration");
    registry
        .register(&RefreshableProbe)
        .expect("refreshable registration");

    let matched: Vec<&str> = registry
        .iter_compatible(Capabilities::REFRESHABLE)
        .map(|(k, _)| k)
        .collect();

    assert_eq!(
        matched,
        vec!["probe.refreshable"],
        "Refreshable filter must include refreshable probe and exclude the static one"
    );
}

#[test]
fn iter_compatible_with_anded_filter_requires_every_flag() {
    let mut registry = CredentialRegistry::new();
    registry
        .register(&StaticProbe)
        .expect("static registration");
    registry
        .register(&RefreshableProbe)
        .expect("refreshable registration");

    // RefreshableProbe declares REFRESHABLE + REVOCABLE; the filter
    // matches it because both required flags are present.
    let combined: Vec<&str> = registry
        .iter_compatible(Capabilities::REFRESHABLE | Capabilities::REVOCABLE)
        .map(|(k, _)| k)
        .collect();
    assert_eq!(combined, vec!["probe.refreshable"]);

    // Asking for a flag the refreshable probe does NOT declare (TESTABLE)
    // returns nothing.
    assert!(
        registry
            .iter_compatible(Capabilities::REFRESHABLE | Capabilities::TESTABLE)
            .next()
            .is_none(),
        "AND filter requires every flag; missing TESTABLE must exclude every entry"
    );
}
