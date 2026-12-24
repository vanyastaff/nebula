//! A service refused the material before its expiry: the credential is due for
//! its refresh at once, if a refresh can help, and nothing else about it moves.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use nebula_storage_port::{
    CredentialPersistenceError, DueCredentialRefresh, RefreshRetryEvidence, RefreshRetryGate,
    StoredCredential, StoredLiveCredential,
};
use tokio_util::sync::CancellationToken;

use super::credentials::RevocableCredential;
use super::fixtures::{
    ProviderAnswer, Replica, ScriptedClaims, ScriptedProvider, an_hour_from_now, decode_state,
    first_epoch, oauth2_row_with, reauth_required_oauth2_row, second_epoch, test_id, test_scope,
    test_selector, usable_oauth2_row,
};
use super::store::{Race, ScriptedStore};
use crate::runtime::refresh::{ScheduledRefreshDisposition, ScheduledRefreshExecutor};
use crate::{
    AnyCredential, BearerTokenCredential, CredentialAvailabilityObserver, CredentialObserveError,
    CredentialProjectionRuntime, CredentialRefusalOutcome, CredentialRegistry,
    LAST_VALIDATED_AT_METADATA_KEY, OAuth2Credential, OAuth2State, RefreshErrorKind,
    RefreshNotAppliedPhase, TenantScope, key_of,
};

use CredentialRefusalOutcome::{Kept, Refreshing, Replaced};

/// What a worker composes: it can read, project and report.
fn worker(
    credential: &dyn AnyCredential,
    store: &Arc<ScriptedStore>,
) -> CredentialProjectionRuntime {
    let mut registry = CredentialRegistry::new();
    registry
        .register(credential)
        .expect("the test credential is admitted");
    CredentialProjectionRuntime::from_secure_parts(Arc::clone(store) as _, Arc::new(registry))
}

/// The worker reports that the material of the first epoch was refused.
async fn report(
    store: &Arc<ScriptedStore>,
) -> Result<CredentialRefusalOutcome, CredentialObserveError> {
    report_epoch(
        &worker(&OAuth2Credential, store),
        first_epoch().get() as u64,
    )
    .await
}

async fn report_epoch(
    observer: &dyn CredentialAvailabilityObserver,
    material_epoch: u64,
) -> Result<CredentialRefusalOutcome, CredentialObserveError> {
    observer
        .report_refusal(
            &test_scope(),
            test_id(),
            key_of::<OAuth2Credential>(),
            material_epoch,
            CancellationToken::new(),
        )
        .await
}

/// `row` with material the provider issued or confirmed at `issued`.
fn issued_at(row: &StoredCredential, issued: DateTime<Utc>) -> StoredCredential {
    let row = row.as_live().expect("fixture is live");
    let mut metadata = row.metadata().clone();
    metadata.insert(
        LAST_VALIDATED_AT_METADATA_KEY.to_owned(),
        issued.to_rfc3339().into(),
    );
    with(row, metadata, None)
}

fn gated(gate: RefreshRetryGate) -> StoredCredential {
    let row = usable_oauth2_row();
    let row = row.as_live().expect("fixture is live");
    with(row, row.metadata().clone(), Some(gate))
}

fn with(
    row: &StoredLiveCredential,
    metadata: serde_json::Map<String, serde_json::Value>,
    gate: Option<RefreshRetryGate>,
) -> StoredCredential {
    StoredLiveCredential::new(
        row.credential_id(),
        row.name().map(str::to_owned),
        row.credential_key().to_owned(),
        row.data().clone(),
        row.state_kind().to_owned(),
        row.state_version(),
        row.version(),
        row.material_epoch(),
        row.created_at(),
        row.updated_at(),
        row.expires_at(),
        row.reauth_required(),
        metadata,
        gate,
    )
    .expect("fixture stays a valid live credential")
    .into()
}

#[tokio::test]
async fn a_refused_token_is_renewed_by_the_next_scheduled_run() {
    let store = Arc::new(ScriptedStore::new(usable_oauth2_row()));
    let before = store.live_snapshot();
    let worker = worker(&OAuth2Credential, &store);

    assert_eq!(report_epoch(&worker, 1).await, Ok(Refreshing));

    let marked = store.live_snapshot();
    assert!(
        marked.expires_at() <= Some(marked.updated_at()),
        "the row expired with the write that marked it"
    );
    assert_eq!(marked.material_epoch(), before.material_epoch());
    assert_eq!(marked.data().as_ref(), before.data().as_ref());
    assert_eq!(marked.metadata(), before.metadata());
    assert!(!marked.reauth_required());
    let fence = store.last_fence().expect("the write is fenced");
    assert_eq!(fence.expected_material_epoch(), first_epoch());

    // Everyone else who held the token learns the same without another write.
    assert_eq!(report_epoch(&worker, 1).await, Ok(Refreshing));
    assert_eq!(store.replacement_count(), 1);

    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
    let server = Replica::new(
        &OAuth2Credential,
        &store,
        &Arc::new(ScriptedClaims::default()),
        &provider,
    );
    let due = DueCredentialRefresh::new(
        test_selector(),
        marked.credential_key().to_owned(),
        marked.expires_at().expect("a marked row has an expiry"),
        Utc::now(),
    );
    assert_eq!(
        server.service.refresh_due(due).await,
        ScheduledRefreshDisposition::Refreshed
    );
    assert_eq!(provider.call_count(), 1);
    let renewed = store.live_snapshot();
    assert_eq!(renewed.material_epoch(), second_epoch());
    let state: OAuth2State = decode_state(&renewed);
    assert_eq!(state.access_token.expose_secret(), "new-access-token");

    // A call that was still under way with the old token is told so, and one
    // with the new token does not start it all over.
    assert_eq!(report_epoch(&worker, 1).await, Ok(Replaced));
    assert_eq!(report_epoch(&worker, 2).await, Ok(Kept));
    assert_eq!(report_epoch(&*server.service, 1).await, Ok(Replaced));
    assert_eq!(store.live_snapshot(), renewed);
}

#[tokio::test]
async fn a_credential_that_a_refresh_cannot_help_is_left_alone() {
    let never = RefreshRetryGate::Never {
        evidence: RefreshRetryEvidence::new(
            RefreshNotAppliedPhase::ProviderConfirmedNotApplied,
            RefreshErrorKind::ProtocolError,
            None,
        ),
    };
    let without_refresh_token =
        oauth2_row_with(None, "https://provider.example/token", an_hour_from_now());
    let now = Utc::now();
    for (case, row) in [
        ("no refresh token", without_refresh_token),
        ("waits for a new login", reauth_required_oauth2_row()),
        ("a refresh is refused for good", gated(never)),
        (
            "the token was issued four minutes ago",
            issued_at(&usable_oauth2_row(), now - chrono::Duration::minutes(4)),
        ),
        (
            "the clock that stamped the token runs ahead",
            issued_at(&usable_oauth2_row(), now + chrono::Duration::minutes(1)),
        ),
    ] {
        let store = Arc::new(ScriptedStore::new(row.clone()));
        assert_eq!(report(&store).await, Ok(Kept), "{case}");
        assert_eq!(store.snapshot(), row, "{case}");
        assert_eq!(store.replacement_count(), 0, "{case}");
    }

    let store = Arc::new(ScriptedStore::new(super::fixtures::stored_row(
        "bearer_token",
        "secret_token",
        1,
        Vec::new(),
        None,
        false,
    )));
    let outcome = worker(&BearerTokenCredential, &store)
        .report_refusal(
            &test_scope(),
            test_id(),
            key_of::<BearerTokenCredential>(),
            1,
            CancellationToken::new(),
        )
        .await;
    assert_eq!(outcome, Ok(Kept), "a type that cannot refresh");
    assert_eq!(
        store.material_read_count(),
        0,
        "the registered type alone decides"
    );
}

#[tokio::test]
async fn a_token_older_than_five_minutes_is_not_taken_for_a_new_one() {
    let store = Arc::new(ScriptedStore::new(issued_at(
        &usable_oauth2_row(),
        Utc::now() - chrono::Duration::minutes(6),
    )));
    assert_eq!(report(&store).await, Ok(Refreshing));
    assert_eq!(store.replacement_count(), 1);
}

#[tokio::test]
async fn a_refresh_that_is_due_or_running_is_not_asked_for_again() {
    let expired = Arc::new(ScriptedStore::new(super::fixtures::oauth2_row()));
    let running = Arc::new(ScriptedStore::refresh_in_flight(
        usable_oauth2_row(),
        1,
        false,
    ));
    for (case, store) in [("expired", expired), ("running", running)] {
        assert_eq!(report(&store).await, Ok(Refreshing), "{case}");
        assert_eq!(store.replacement_count(), 0, "{case}");
    }
}

#[tokio::test]
async fn a_pause_in_force_survives_the_report() {
    let gate = RefreshRetryGate::OutcomeUnknown {
        not_before: an_hour_from_now(),
        attempts: std::num::NonZeroU8::MIN,
    };
    let store = Arc::new(ScriptedStore::new(gated(gate.clone())));
    assert_eq!(report(&store).await, Ok(Refreshing));
    assert_eq!(store.live_snapshot().refresh_retry_gate(), Some(&gate));
}

#[tokio::test]
async fn a_concurrent_write_is_looked_at_before_the_row_is_marked() {
    for (race, outcome) in [
        (Race::RenameBeforeFirstWrite, Ok(Refreshing)),
        (Race::MaterialBeforeFirstWrite, Ok(Replaced)),
        (Race::ReauthBeforeFirstWrite, Ok(Kept)),
        (Race::GateBeforeFirstWrite, Ok(Kept)),
        (
            Race::RevokeBeforeFirstWrite,
            Err(CredentialObserveError::Absent),
        ),
        (
            Race::RenameBeforeEveryWrite,
            Err(CredentialObserveError::Unavailable),
        ),
    ] {
        let store = Arc::new(ScriptedStore::racing(usable_oauth2_row(), race));
        assert_eq!(report(&store).await, outcome, "{race:?}");
        if race == Race::RenameBeforeFirstWrite {
            let row = store.live_snapshot();
            assert_eq!(row.name(), Some("renamed-concurrently"));
            assert!(row.expires_at() <= Some(row.updated_at()));
        }
    }
}

#[tokio::test]
async fn a_report_that_cannot_be_stored_or_read_says_so() {
    for (error, reported) in [
        (
            CredentialPersistenceError::Unavailable,
            CredentialObserveError::Unavailable,
        ),
        (
            CredentialPersistenceError::OutcomeUnknown,
            CredentialObserveError::Unavailable,
        ),
        (
            CredentialPersistenceError::CorruptRecord,
            CredentialObserveError::InvalidState,
        ),
    ] {
        let store = Arc::new(ScriptedStore::failing_replace(usable_oauth2_row(), error));
        assert_eq!(report(&store).await, Err(reported));
        let store =
            Arc::new(ScriptedStore::new(usable_oauth2_row()).losing_material_reads(0, error));
        assert_eq!(report(&store).await, Err(reported));
        assert_eq!(store.replacement_count(), 0);
    }

    let revoking = Arc::new(ScriptedStore::failing_replace(
        usable_oauth2_row(),
        CredentialPersistenceError::OperationBlocked {
            operation: crate::CredentialOperationKind::Revoke,
        },
    ));
    assert_eq!(report(&revoking).await, Ok(Kept), "a revoke took over");
}

#[tokio::test]
async fn only_the_owner_and_the_bound_type_can_report() {
    let store = Arc::new(ScriptedStore::new(usable_oauth2_row()));
    let worker = worker(&OAuth2Credential, &store);
    let other_tenant = TenantScope::new("test-org", "other-workspace");
    let report = |scope, key, cancel| {
        let worker = &worker;
        async move {
            worker
                .report_refusal(scope, test_id(), key, 1, cancel)
                .await
        }
    };
    let scope = test_scope();
    let cancelled = CancellationToken::new();
    cancelled.cancel();

    assert_eq!(
        report(
            &other_tenant,
            key_of::<OAuth2Credential>(),
            CancellationToken::new()
        )
        .await,
        Err(CredentialObserveError::Absent)
    );
    assert_eq!(
        report(
            &scope,
            key_of::<RevocableCredential>(),
            CancellationToken::new()
        )
        .await,
        Err(CredentialObserveError::WrongCredentialKey)
    );
    assert_eq!(
        report(&scope, key_of::<OAuth2Credential>(), cancelled).await,
        Err(CredentialObserveError::Cancelled)
    );
    assert_eq!(store.replacement_count(), 0);
    assert_eq!(store.material_read_count(), 0);
}
