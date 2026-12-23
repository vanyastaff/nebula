//! What a consumer of the material sees around a refresh: the slot projection
//! refuses the same rows the refresh refuses, and waits for one in flight.

use std::sync::Arc;

use chrono::Utc;
use nebula_error::ErrorCategory;
use nebula_storage_port::DueCredentialRefresh;
use tokio_util::sync::CancellationToken;

use super::credentials::{DeferredCredential, TestState};
use super::fixtures::{
    ProviderAnswer, Replica, ScriptedClaims, ScriptedProvider, assert_classified, oauth2_row,
    reauth_required_oauth2_row, second_epoch, stored_row, test_id, test_scope, test_selector,
    usable_oauth2_row,
};
use super::store::ScriptedStore;
use crate::runtime::refresh::{ScheduledRefreshDisposition, ScheduledRefreshExecutor};
use crate::{
    Component, CredentialAvailability, CredentialKey, CredentialOperationKind,
    CredentialServiceError, CredentialSlotResolveError, CredentialSlotResolver, CredentialState,
    ExternalProvider, ExternalReference, OAuth2Credential, ProviderFuture,
    REFRESH_BUSY_RETRY_AFTER, REFRESH_JOIN_WAIT, ReauthReason, StateEnvelopeError, StateSource,
    StateWireFingerprint, TenantFingerprint, ValidatedCredentialBinding,
};

fn oauth2_replica(store: &Arc<ScriptedStore>, provider: &Arc<ScriptedProvider>) -> Replica {
    Replica::new(
        &OAuth2Credential,
        store,
        &Arc::new(ScriptedClaims::default()),
        provider,
    )
}

#[tokio::test]
async fn a_revoked_credential_stops_projecting() {
    let store = Arc::new(ScriptedStore::new(usable_oauth2_row()));
    let replica = oauth2_replica(
        &store,
        &Arc::new(ScriptedProvider::new(ProviderAnswer::Success)),
    );
    let binding = replica
        .service
        .validate_credential_binding(&test_scope(), &test_id().to_string())
        .await
        .expect("a live credential can be bound");
    drop(
        replica
            .project::<OAuth2Credential>()
            .await
            .expect("a live credential projects"),
    );

    store.revoke();

    assert_eq!(
        replica
            .project::<OAuth2Credential>()
            .await
            .expect_err("no material leaves a revoked credential"),
        CredentialSlotResolveError::Revoked
    );
    let error = replica
        .service
        .resolve_for_slot::<OAuth2Credential>(&test_scope(), &binding, CancellationToken::new())
        .await
        .expect_err("a binding made while it was live gives no way around the revoke");
    assert_classified(
        &error,
        "CREDENTIAL_SERVICE:NOT_FOUND",
        ErrorCategory::Validation,
        false,
    );
}

#[tokio::test]
async fn stored_reauth_blocks_projection_and_refresh_without_provider_work() {
    let store = Arc::new(ScriptedStore::new(reauth_required_oauth2_row()));
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
    let replica = oauth2_replica(&store, &provider);

    assert_eq!(
        replica
            .project::<OAuth2Credential>()
            .await
            .expect_err("the projection honours stored reauthentication"),
        CredentialSlotResolveError::ReauthRequired
    );
    assert_eq!(
        store.material_read_count(),
        0,
        "the head alone is enough to refuse"
    );

    let binding = replica
        .service
        .validate_credential_binding(&test_scope(), &test_id().to_string())
        .await
        .expect("a credential awaiting reauthentication is still bound");
    let typed = replica
        .service
        .resolve_for_slot::<OAuth2Credential>(&test_scope(), &binding, CancellationToken::new())
        .await
        .expect_err("the typed projection honours stored reauthentication");
    let refresh = replica
        .refresh()
        .await
        .expect_err("a refresh honours stored reauthentication");
    for error in [typed, refresh] {
        assert!(matches!(
            error,
            CredentialServiceError::ReauthRequired {
                reason: ReauthReason::ProviderRejected,
                ..
            }
        ));
    }
    assert_eq!(provider.call_count(), 0);
    assert_eq!(store.replacement_count(), 0);
}

#[derive(Debug)]
struct UnreachedProvider;

impl ExternalProvider for UnreachedProvider {
    fn resolve<'a>(&'a self, _reference: &'a ExternalReference) -> ProviderFuture<'a> {
        unreachable!("an unwired source is refused before it is asked")
    }

    fn provider_name(&self) -> &'static str {
        "unreached"
    }
}

/// Reading an external source is not wired yet. The row that happens to exist
/// locally is not the configured credential, so it must not stand in for it.
#[tokio::test]
async fn an_external_source_is_never_replaced_by_the_local_row() {
    let store = Arc::new(ScriptedStore::new(usable_oauth2_row()));
    let replica = oauth2_replica(
        &store,
        &Arc::new(ScriptedProvider::new(ProviderAnswer::Success)),
    )
    .with_source(StateSource::External(Arc::new(UnreachedProvider)));

    assert_eq!(
        replica
            .project::<OAuth2Credential>()
            .await
            .expect_err("an unwired source projects nothing"),
        CredentialSlotResolveError::SourceUnavailable
    );
    let binding =
        ValidatedCredentialBinding::new(test_id(), TenantFingerprint::from_scope(&test_scope()));
    let error = replica
        .service
        .resolve_for_slot::<OAuth2Credential>(&test_scope(), &binding, CancellationToken::new())
        .await
        .expect_err("the typed projection refuses the same source");
    assert!(matches!(
        error,
        CredentialServiceError::ExternalSourceNotWired { .. }
    ));
    assert_eq!(store.head_read_count(), 0);
    assert_eq!(store.material_read_count(), 0);
}

/// The same local row must not be renewed, probed or revoked in place of the
/// configured credential: a revoke would even destroy it.
#[tokio::test]
async fn an_external_source_is_never_changed_through_the_local_row() {
    let store = Arc::new(ScriptedStore::new(oauth2_row()));
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
    let replica = oauth2_replica(&store, &provider)
        .with_source(StateSource::External(Arc::new(UnreachedProvider)));
    let (scope, id) = (test_scope(), test_id().to_string());
    let due = DueCredentialRefresh::new(
        test_selector(),
        OAuth2Credential::KEY.to_owned(),
        store
            .live_snapshot()
            .expires_at()
            .expect("the OAuth2 fixture expires"),
        Utc::now(),
    );

    for (operation, refusal) in [
        ("refresh", replica.refresh().await.err()),
        ("revoke", replica.revoke().await.err()),
        ("test", replica.service.test(&scope, &id).await.err()),
    ] {
        assert!(
            matches!(
                refusal,
                Some(CredentialServiceError::ExternalSourceNotWired { .. })
            ),
            "{operation}: {refusal:?}"
        );
    }
    assert_eq!(
        (store.head_read_count(), store.material_read_count()),
        (0, 0)
    );

    assert_eq!(
        replica.service.refresh_due(due).await,
        ScheduledRefreshDisposition::Unsupported,
        "the scheduler does not count it as a failure to retry"
    );
    assert_eq!(store.replacement_count(), 0);
    assert_eq!(provider.call_count(), 0);
    assert_eq!(replica.result_counts(), [0; 5]);
}

/// A [`TestState`] envelope with the given facets around an honest body.
fn envelope(interface_version: u32, schema_fingerprint: u64, kind_tag: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "interface_version": interface_version,
        "schema_fingerprint": schema_fingerprint.to_le_bytes(),
        "kind_tag": kind_tag,
        "body": { "token": "live" },
    }))
    .expect("fixture envelope encodes")
}

/// State this build cannot vouch for is refused by name on every path, and
/// neither the provider nor the row is touched.
#[tokio::test]
async fn refused_state_envelopes_stop_projection_and_refresh() {
    const VERSION: u32 = TestState::VERSION;
    const FUTURE: u32 = VERSION + 1;
    const FINGERPRINT: u64 = <TestState as StateWireFingerprint>::SCHEMA_FINGERPRINT;
    let row = |state_version, data| {
        stored_row(
            DeferredCredential::KEY,
            TestState::KIND,
            state_version,
            data,
            None,
            false,
        )
    };

    let honest = Arc::new(ScriptedStore::new(row(
        VERSION,
        envelope(VERSION, FINGERPRINT, TestState::KIND),
    )));
    drop(
        Replica::new(
            &DeferredCredential,
            &honest,
            &Arc::new(ScriptedClaims::default()),
            &Arc::new(ScriptedProvider::new(ProviderAnswer::Success)),
        )
        .project::<DeferredCredential>()
        .await
        .expect("the unaltered envelope projects, so each refusal below is its own"),
    );

    for (refused, expected) in [
        (
            row(VERSION, envelope(VERSION, FINGERPRINT ^ 1, TestState::KIND)),
            StateEnvelopeError::SchemaFingerprintMismatch {
                expected: FINGERPRINT,
                stored: FINGERPRINT ^ 1,
            },
        ),
        (
            row(VERSION, envelope(VERSION, FINGERPRINT, "intruder_kind")),
            StateEnvelopeError::KindMismatch {
                expected: TestState::KIND,
            },
        ),
        (
            row(FUTURE, envelope(FUTURE, FINGERPRINT, TestState::KIND)),
            StateEnvelopeError::UnknownSchemaVersion {
                stored_version: FUTURE,
                supported_version: VERSION,
            },
        ),
        (
            row(FUTURE, envelope(VERSION, FINGERPRINT, TestState::KIND)),
            StateEnvelopeError::VersionAxesDisagree {
                envelope_version: VERSION,
                row_version: FUTURE,
            },
        ),
        // Not an envelope at all: only the row says the state is too new.
        (
            row(FUTURE, br#"{"token":"live"}"#.to_vec()),
            StateEnvelopeError::UnknownSchemaVersion {
                stored_version: FUTURE,
                supported_version: VERSION,
            },
        ),
    ] {
        let store = Arc::new(ScriptedStore::new(refused));
        let claims = Arc::new(ScriptedClaims::default());
        let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
        let replica = Replica::new(&DeferredCredential, &store, &claims, &provider);

        assert_eq!(
            replica
                .project::<DeferredCredential>()
                .await
                .expect_err("refused state must not project"),
            CredentialSlotResolveError::StoredStateRefused(expected)
        );
        let binding = ValidatedCredentialBinding::new(
            test_id(),
            TenantFingerprint::from_scope(&test_scope()),
        );
        let typed = replica
            .service
            .resolve_for_slot::<DeferredCredential>(
                &test_scope(),
                &binding,
                CancellationToken::new(),
            )
            .await
            .expect_err("refused state must not project as a typed guard");
        let refresh = replica
            .refresh()
            .await
            .expect_err("refused state must not refresh");
        for error in [typed, refresh] {
            assert_classified(
                &error,
                "CREDENTIAL_SERVICE:STATE_ENVELOPE_REFUSED",
                ErrorCategory::Validation,
                false,
            );
            assert!(
                matches!(&error, CredentialServiceError::StateEnvelopeRefused(refusal) if *refusal == expected),
                "expected {expected:?}, got {error}"
            );
        }
        assert_eq!(provider.call_count(), 0, "{expected:?}");
        assert_eq!(store.replacement_count(), 0, "{expected:?}");
        claims.assert_released().await;
    }
}

/// A consumer that arrives while another replica refreshes waits for that
/// refresh and gets the material it committed.
#[tokio::test(start_paused = true)]
async fn a_projection_joins_a_refresh_in_flight_and_serves_its_result() {
    let store = Arc::new(ScriptedStore::refresh_in_flight(
        usable_oauth2_row(),
        3,
        true,
    ));
    let replica = oauth2_replica(
        &store,
        &Arc::new(ScriptedProvider::new(ProviderAnswer::Success)),
    );

    let started = tokio::time::Instant::now();
    let guard = replica
        .project::<OAuth2Credential>()
        .await
        .expect("a joined refresh that commits admits the use");

    assert!(started.elapsed() < REFRESH_JOIN_WAIT);
    assert_eq!(
        guard.metadata().material_epoch(),
        second_epoch().get() as u64,
        "the refreshed material is served, not what was stored on arrival"
    );
    assert_eq!(
        store.material_read_count(),
        1,
        "no material is read before the refresh commits"
    );
}

#[tokio::test(start_paused = true)]
async fn a_projection_stops_joining_at_its_bound() {
    let store = Arc::new(ScriptedStore::refresh_in_flight(
        usable_oauth2_row(),
        u32::MAX,
        false,
    ));
    let replica = oauth2_replica(
        &store,
        &Arc::new(ScriptedProvider::new(ProviderAnswer::Success)),
    );

    let started = tokio::time::Instant::now();
    assert_eq!(
        replica
            .project::<OAuth2Credential>()
            .await
            .expect_err("a refresh still outstanding at the bound refuses new use"),
        CredentialSlotResolveError::RefreshInFlight {
            retry_after: REFRESH_BUSY_RETRY_AFTER,
        }
    );
    assert!(started.elapsed() <= REFRESH_JOIN_WAIT);
    assert_eq!(store.material_read_count(), 0);

    let binding = replica
        .service
        .validate_credential_binding(&test_scope(), &test_id().to_string())
        .await
        .expect("a live credential can be bound");
    let reads_before = store.material_read_count();
    let started = tokio::time::Instant::now();
    let error = replica
        .service
        .resolve_for_slot::<OAuth2Credential>(&test_scope(), &binding, CancellationToken::new())
        .await
        .expect_err("the typed projection has the same bound");
    assert!(matches!(
        error,
        CredentialServiceError::OperationBlocked {
            operation: CredentialOperationKind::Refresh,
        }
    ));
    assert!(started.elapsed() <= REFRESH_JOIN_WAIT);
    assert_eq!(store.material_read_count(), reads_before);
}

#[tokio::test]
async fn the_management_service_hands_out_an_owned_observer() {
    let store = Arc::new(ScriptedStore::new(oauth2_row()));
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::InvalidClient));
    let replica = oauth2_replica(&store, &provider);
    let resolver: Arc<dyn CredentialSlotResolver> = replica.service.clone();
    let observer = resolver
        .into_availability_observer()
        .expect("the management service is an observer");

    let observation = observer
        .observe_availability(
            &test_scope(),
            test_id(),
            CredentialKey::new(OAuth2Credential::KEY).expect("static key is valid"),
            CancellationToken::new(),
        )
        .await
        .expect("a live credential is observed");

    assert_eq!(
        observation.availability(),
        CredentialAvailability::Available
    );
    assert_eq!(store.head_read_count(), 1);
    assert_eq!(
        store.material_read_count(),
        0,
        "observing never decrypts material"
    );
    assert_eq!(store.replacement_count(), 0);
    assert_eq!(provider.call_count(), 0);
}
