//! The stored retry gate: a refusal that is proven to have changed nothing
//! stops every replica from asking again, forever or until a set time.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nebula_error::ErrorCategory;
use nebula_storage_port::{CredentialPersistenceError, RefreshRetryGate};

use super::credentials::{
    DeferredCredential, MISDECLARED_REFRESH_CALLS, MisdeclaredCredential, TestState,
};
use super::fixtures::{
    ProviderAnswer, Replica, ScriptedClaims, ScriptedProvider, assert_classified, decode_state,
    first_epoch, five_minutes_ago, oauth2_row, oauth2_row_with, reauth_required_oauth2_row,
    second_epoch, test_selector, test_state_row,
};
use super::store::{Race, ScriptedStore};
use crate::contract::RefreshReportKind;
use crate::runtime::refresh::{
    ReauthWrite, RetryGateWrite, persist_reauth_required, persist_retry_gate,
};
use crate::{
    CredentialContext, CredentialServiceError, OAuth2Credential, RefreshAttempt,
    RefreshDiagnosticCode, RefreshErrorKind, RefreshExecutionMode, RefreshFailureSpec,
    RefreshNotAppliedContext, RefreshNotAppliedPhase, Refreshable, RetryAdvice, RetryDelay,
};

fn transient_failure_before_dispatch() -> RefreshNotAppliedContext {
    RefreshNotAppliedContext::from_spec(
        RefreshNotAppliedPhase::BeforeDispatch,
        RefreshFailureSpec::new(RefreshErrorKind::TransientNetwork, RetryAdvice::Never),
    )
}

#[tokio::test]
async fn linear_refresh_evidence_separates_predispatch_from_unknown_dispatch() {
    let ctx = CredentialContext::for_owner("test-owner");
    let exact = RefreshAttempt::new(&ctx, RefreshExecutionMode::Provider)
        .not_dispatched(RefreshFailureSpec::new(
            RefreshErrorKind::ProtocolError,
            RetryAdvice::Never,
        ))
        .into_kind();
    let RefreshReportKind::NotApplied(context) = exact else {
        panic!("a failure before dispatch must stay exact");
    };
    assert_eq!(context.retry(), RetryAdvice::Never);

    let unknown = RefreshAttempt::new(&ctx, RefreshExecutionMode::Provider)
        .dispatch(|| async { Err::<(), ()>(()) })
        .await;
    let Err(unknown) = unknown else {
        panic!("a failed dispatch must not prove a completed response");
    };
    assert!(matches!(
        unknown.into_report().into_kind(),
        RefreshReportKind::OutcomeUnknown
    ));
}

#[tokio::test]
async fn a_misdeclared_local_completion_is_refused_and_gated() {
    let store = Arc::new(ScriptedStore::new(test_state_row::<MisdeclaredCredential>(
        "live",
    )));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));

    let error = Replica::new(&MisdeclaredCredential, &store, &claims, &provider)
        .refresh()
        .await
        .expect_err("a provider credential must not complete without its provider");

    let CredentialServiceError::RefreshNotApplied(context) = error else {
        panic!("the refusal must keep its proof that nothing was sent");
    };
    assert_eq!(context.phase(), RefreshNotAppliedPhase::BeforeDispatch);
    assert_eq!(context.kind(), RefreshErrorKind::ProtocolError);
    assert_eq!(context.retry(), RetryAdvice::Never);
    assert_eq!(
        context.diagnostic_code().map(RefreshDiagnosticCode::as_str),
        Some("refresh.execution_mode_mismatch")
    );
    assert_eq!(MISDECLARED_REFRESH_CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(provider.call_count(), 0);
    claims.assert_released().await;

    let row = store.live_snapshot();
    assert_eq!(row.material_epoch(), first_epoch());
    assert!(matches!(
        row.refresh_retry_gate(),
        Some(RefreshRetryGate::Never { .. })
    ));
    let state: TestState = decode_state(&row);
    assert_eq!(state.token, "live", "the changed state must not be stored");

    let other_claims = Arc::new(ScriptedClaims::default());
    let error = Replica::new(&MisdeclaredCredential, &store, &other_claims, &provider)
        .refresh()
        .await
        .expect_err("the stored gate binds the other replica");
    assert!(matches!(
        error,
        CredentialServiceError::RefreshNotApplied(_)
    ));
    assert_eq!(MISDECLARED_REFRESH_CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(provider.call_count(), 0);
    assert_eq!(
        other_claims.try_claim_count(),
        0,
        "the gate answers before a claim is taken"
    );
}

#[tokio::test]
async fn a_failure_before_dispatch_is_gated_before_the_claim_is_released() {
    // The endpoint check refuses plain HTTP, so no request is ever built.
    let store = Arc::new(ScriptedStore::new(oauth2_row_with(
        Some("refresh-grant"),
        "http://provider.example/token",
        five_minutes_ago(),
    )));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
    let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

    let error = replica
        .refresh()
        .await
        .expect_err("an invalid endpoint must fail before dispatch");

    let CredentialServiceError::RefreshNotApplied(context) = error else {
        panic!("a failure before dispatch must keep its typed context");
    };
    assert_eq!(context.phase(), RefreshNotAppliedPhase::BeforeDispatch);
    assert_eq!(context.kind(), RefreshErrorKind::ProtocolError);
    assert_eq!(context.retry(), RetryAdvice::Never);
    assert_eq!(replica.result_counts(), [0, 0, 1, 0, 0]);
    assert_eq!(provider.call_count(), 0);
    assert_eq!(store.replacement_count(), 1);
    assert!(matches!(
        store.live_snapshot().refresh_retry_gate(),
        Some(RefreshRetryGate::Never { .. })
    ));
    claims.assert_released().await;

    let other_claims = Arc::new(ScriptedClaims::default());
    let error = Replica::new(&OAuth2Credential, &store, &other_claims, &provider)
        .refresh()
        .await
        .expect_err("a restarted process must honour the stored gate");
    assert!(matches!(
        error,
        CredentialServiceError::RefreshNotApplied(_)
    ));
    assert_eq!(other_claims.try_claim_count(), 0);
    assert_eq!(provider.call_count(), 0);
}

#[tokio::test]
async fn a_gated_refresh_is_not_counted_as_a_coordinated_result() {
    let store = Arc::new(ScriptedStore::new(oauth2_row()));
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::InvalidClient));
    Replica::new(
        &OAuth2Credential,
        &store,
        &Arc::new(ScriptedClaims::default()),
        &provider,
    )
    .refresh()
    .await
    .expect_err("the first refusal stores the gate");

    let claims = Arc::new(ScriptedClaims::default());
    let restarted = Replica::new(&OAuth2Credential, &store, &claims, &provider);
    let error = restarted
        .refresh()
        .await
        .expect_err("the gate refuses before the coordinator is entered");

    assert!(matches!(
        error,
        CredentialServiceError::RefreshNotApplied(_)
    ));
    assert_eq!(restarted.result_counts(), [0; 5]);
    assert_eq!(claims.try_claim_count(), 0);
    assert_eq!(provider.call_count(), 1);
}

#[tokio::test]
async fn a_rename_racing_the_gate_does_not_repeat_the_provider_call() {
    let store = Arc::new(ScriptedStore::racing(
        oauth2_row(),
        Race::RenameBeforeFirstWrite,
    ));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::InvalidClient));

    let error = Replica::new(&OAuth2Credential, &store, &claims, &provider)
        .refresh()
        .await
        .expect_err("the provider refused the client");

    assert!(matches!(
        error,
        CredentialServiceError::RefreshNotApplied(_)
    ));
    assert_eq!(provider.call_count(), 1);
    assert_eq!(store.replacement_count(), 2);
    let row = store.live_snapshot();
    assert_eq!(row.name(), Some("renamed-concurrently"));
    assert!(matches!(
        row.refresh_retry_gate(),
        Some(RefreshRetryGate::Never { .. })
    ));
    claims.assert_released().await;

    let error = Replica::new(&OAuth2Credential, &store, &claims, &provider)
        .refresh()
        .await
        .expect_err("the merged gate binds the other replica");
    assert!(matches!(
        error,
        CredentialServiceError::RefreshNotApplied(_)
    ));
    assert_eq!(provider.call_count(), 1);
}

#[tokio::test]
async fn a_gate_that_cannot_be_stored_keeps_the_claim() {
    let store = Arc::new(ScriptedStore::failing_replace(
        test_state_row::<DeferredCredential>("live"),
        CredentialPersistenceError::Unavailable,
    ));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::ServerError));
    let replica = Replica::new(&DeferredCredential, &store, &claims, &provider);

    let error = replica
        .refresh()
        .await
        .expect_err("a refusal without its gate must fail closed");

    assert_classified(
        &error,
        "CREDENTIAL_SERVICE:REFRESH_RETRY_GATE_FINALIZATION",
        ErrorCategory::Internal,
        false,
    );
    assert_eq!(provider.call_count(), 1);
    assert_eq!(store.replacement_count(), 1);
    claims.assert_retained().await;
}

/// The gate lasts at least the policy's minimum backoff, however soon the
/// provider invites a retry, and it is measured on the store's clock.
#[tokio::test]
async fn a_timed_gate_blocks_every_replica_until_the_store_clock_passes_it() {
    let backoff = DeferredCredential::REFRESH_POLICY.min_retry_backoff;
    let store = Arc::new(ScriptedStore::new(test_state_row::<DeferredCredential>(
        "live",
    )));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::ServerError));
    let replica = || Replica::new(&DeferredCredential, &store, &claims, &provider);

    let error = replica()
        .refresh()
        .await
        .expect_err("the provider asked for a later retry");
    assert_classified(
        &error,
        "CREDENTIAL_SERVICE:REFRESH_NOT_APPLIED",
        ErrorCategory::External,
        true,
    );
    let CredentialServiceError::RefreshNotApplied(context) = error else {
        unreachable!("the code above names this variant");
    };
    assert_eq!(
        context.retry(),
        RetryAdvice::After(RetryDelay::new(backoff).expect("the policy backoff is valid"))
    );
    assert_eq!(provider.call_count(), 1);
    claims.assert_released().await;

    let last_moment = Duration::from_millis(1);
    let almost_all = backoff
        .checked_sub(last_moment)
        .expect("the backoff is longer than a millisecond");
    for step in [Duration::ZERO, almost_all] {
        store.advance_clock(step);
        let error = replica()
            .refresh()
            .await
            .expect_err("another replica must honour the gate until it expires");
        assert!(matches!(
            error,
            CredentialServiceError::RefreshNotApplied(_)
        ));
        assert_eq!(provider.call_count(), 1);
    }

    store.advance_clock(last_moment);
    let claims_before = claims.try_claim_count();
    let replicas = [replica(), replica()];
    for request in replicas.each_ref().map(Replica::spawn_refresh) {
        let result = tokio::time::timeout(Duration::from_secs(3), request)
            .await
            .expect("both replicas finish under the renewed gate")
            .expect("the refresh does not panic");
        assert!(matches!(
            result,
            Err(CredentialServiceError::RefreshNotApplied(_))
        ));
    }
    assert!(
        claims.try_claim_count() >= claims_before + 2,
        "both replicas must find the gate open, or nothing raced"
    );
    assert_eq!(
        provider.call_count(),
        2,
        "an expired gate lets exactly one replica ask again"
    );
}

#[tokio::test]
async fn stale_same_epoch_retry_gate_cannot_reattach_after_durable_reauth() {
    let store = ScriptedStore::new(oauth2_row());
    let observed = store.live_snapshot();

    assert!(matches!(
        persist_reauth_required(&store, &test_selector(), observed.clone()).await,
        ReauthWrite::Applied
    ));
    assert!(matches!(
        persist_retry_gate(
            &store,
            &test_selector(),
            observed,
            Box::new(transient_failure_before_dispatch()),
            Duration::ZERO,
        )
        .await,
        RetryGateWrite::Superseded(CredentialPersistenceError::VersionConflict { .. })
    ));

    let current = store.live_snapshot();
    assert!(current.reauth_required());
    assert_eq!(current.material_epoch(), second_epoch());
    assert!(
        current.refresh_retry_gate().is_none(),
        "a gate from the old epoch must not attach to the reauthentication decision"
    );
}

#[tokio::test]
async fn bounded_display_churn_is_definite_conflict_not_unknown_outcome() {
    let gate_store = ScriptedStore::racing(oauth2_row(), Race::RenameBeforeEveryWrite);
    assert!(matches!(
        persist_retry_gate(
            &gate_store,
            &test_selector(),
            gate_store.live_snapshot(),
            Box::new(transient_failure_before_dispatch()),
            Duration::ZERO,
        )
        .await,
        RetryGateWrite::DefiniteFailure(CredentialPersistenceError::VersionConflict { .. })
    ));
    assert!(
        gate_store.replacement_count() > 1,
        "the fixture must use up the bounded merge loop"
    );

    let reauth_store = ScriptedStore::racing(oauth2_row(), Race::RenameBeforeEveryWrite);
    assert!(matches!(
        persist_reauth_required(
            &reauth_store,
            &test_selector(),
            reauth_store.live_snapshot()
        )
        .await,
        ReauthWrite::DefiniteFailure(CredentialPersistenceError::VersionConflict { .. })
    ));
    let current = reauth_store.live_snapshot();
    assert!(!current.reauth_required());
    assert_eq!(current.material_epoch(), first_epoch());
}

/// The material moved on and its new owner was refused for good. The caller
/// asked for a refresh, so it hears about the refusal, not about a success.
#[tokio::test]
async fn a_gate_on_newer_material_is_reported_to_a_superseded_refresh() {
    let store = Arc::new(ScriptedStore::racing(
        oauth2_row(),
        Race::GatedMaterialBeforeDispatch,
    ));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));

    let error = Replica::new(&OAuth2Credential, &store, &claims, &provider)
        .refresh()
        .await
        .expect_err("the newer material cannot be refreshed");

    assert!(matches!(
        error,
        CredentialServiceError::RefreshNotApplied(_)
    ));
    assert_eq!(provider.call_count(), 0);
    claims.assert_released().await;
}

#[tokio::test]
async fn a_permanent_gate_is_not_replaced_by_a_timed_one() {
    let store = Arc::new(ScriptedStore::racing(
        test_state_row::<DeferredCredential>("live"),
        Race::GateBeforeFirstWrite,
    ));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::ServerError));

    let error = Replica::new(&DeferredCredential, &store, &claims, &provider)
        .refresh()
        .await
        .expect_err("the provider asked for a later retry");

    let CredentialServiceError::RefreshNotApplied(context) = error else {
        panic!("a gated refresh must keep its typed context");
    };
    assert_eq!(
        context.retry(),
        RetryAdvice::Never,
        "the caller is told what the stored gate says"
    );
    assert_eq!(store.replacement_count(), 1);
    assert!(matches!(
        store.live_snapshot().refresh_retry_gate(),
        Some(RefreshRetryGate::Never { .. })
    ));
    claims.assert_released().await;
}

#[tokio::test]
async fn a_gate_does_not_clear_a_stored_reauth_flag() {
    let store = ScriptedStore::new(reauth_required_oauth2_row());

    assert!(matches!(
        persist_retry_gate(
            &store,
            &test_selector(),
            store.live_snapshot(),
            Box::new(transient_failure_before_dispatch()),
            Duration::ZERO,
        )
        .await,
        RetryGateWrite::Applied(_)
    ));

    assert!(store.live_snapshot().reauth_required());
}
