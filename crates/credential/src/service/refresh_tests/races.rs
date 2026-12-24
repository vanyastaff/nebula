//! Writes by other callers that land inside a refresh.

use std::sync::Arc;

use nebula_error::ErrorCategory;
use nebula_storage_port::{
    CredentialMaterial, CredentialMaterialTransition, CredentialPersistenceError,
    CredentialReplacement, CredentialReplacementFence, MaterialUpdate, StoredCredential,
    StoredLiveCredential,
};

use super::fixtures::{
    ProviderAnswer, Replica, ScriptedClaims, ScriptedProvider, assert_classified, decode_state,
    first_epoch, oauth2_row, reauth_required_oauth2_row, second_epoch, test_selector,
};
use super::store::{Race, ScriptedStore};
use crate::runtime::refresh::{ReauthWrite, persist_reauth_required, write_refreshed};
use crate::state_envelope::Extras;
use crate::{
    Component, CredentialServiceError, OAuth2Credential, OAuth2State, ReauthReason, SecretString,
};

#[tokio::test]
async fn a_rename_before_dispatch_is_kept_and_does_not_count_as_a_refresh() {
    let store = Arc::new(ScriptedStore::racing(
        oauth2_row(),
        Race::RenameBeforeDispatch,
    ));
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
    let replica = Replica::new(
        &OAuth2Credential,
        &store,
        &Arc::new(ScriptedClaims::default()),
        &provider,
    );

    replica
        .refresh()
        .await
        .expect("a rename must not suppress the refresh");

    assert_eq!(
        provider.call_count(),
        1,
        "a new row version with the same material epoch is not a refresh"
    );
    assert_eq!(store.replacement_count(), 1);
    let row = store.live_snapshot();
    assert_eq!(row.name(), Some("renamed-before-dispatch"));
    assert_eq!(row.material_epoch(), second_epoch());
    let state: OAuth2State = decode_state(&row);
    assert_eq!(state.access_token.expose_secret(), "new-access-token");
}

/// The bytes are identical on purpose: the epoch, not the content, says that
/// someone else already replaced the material this request set out to refresh.
#[tokio::test]
async fn material_replaced_before_dispatch_supersedes_the_refresh() {
    let store = Arc::new(ScriptedStore::racing(
        oauth2_row(),
        Race::MaterialBeforeDispatch,
    ));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
    let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

    let report = replica
        .refresh()
        .await
        .expect("the newer material satisfies the request");

    assert!(report.refreshed);
    assert_eq!(
        provider.call_count(),
        0,
        "a superseded attempt must not reach the provider"
    );
    assert_eq!(store.replacement_count(), 0);
    let row = store.live_snapshot();
    assert_eq!(row.material_epoch(), second_epoch());
    assert_eq!(report.head.version, row.version().get() as u64);
    claims.assert_released().await;
}

#[tokio::test]
async fn a_revoke_racing_the_write_back_is_not_undone() {
    let store = Arc::new(ScriptedStore::racing(
        oauth2_row(),
        Race::RevokeBeforeFirstWrite,
    ));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
    let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

    let error = replica
        .refresh()
        .await
        .expect_err("a refresh that lost to a revoke must fail");

    assert_classified(
        &error,
        "CREDENTIAL_SERVICE:REFRESH_POST_PROVIDER_PERSISTENCE",
        ErrorCategory::Internal,
        false,
    );
    assert_eq!(replica.result_counts(), [0, 0, 0, 0, 1]);
    assert!(
        matches!(store.snapshot(), StoredCredential::Tombstoned(_)),
        "the tombstone must survive"
    );
    assert_eq!(store.replacement_count(), 1);
    assert_eq!(
        store.material_read_count(),
        3,
        "the first load, the reload before dispatch, and one read after the \
         conflict that finds the tombstone and stops the write-back"
    );
    assert_eq!(provider.call_count(), 1);
    claims.assert_retained().await;
}

/// The provider has already spent the old refresh token when the write-back
/// runs. Refusing it over a rename would leave a token the provider no longer
/// accepts, so the write is repeated on top of the renamed row.
#[tokio::test]
async fn a_rename_racing_the_write_back_keeps_the_rotated_token() {
    let store = Arc::new(ScriptedStore::racing(
        oauth2_row(),
        Race::RenameBeforeFirstWrite,
    ));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
    let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

    let report = replica
        .refresh()
        .await
        .expect("a rename must not fail a refresh the provider confirmed");

    assert_eq!(provider.call_count(), 1);
    assert_eq!(store.replacement_count(), 2);
    assert_eq!(
        store.last_fence(),
        Some(CredentialReplacementFence::new(
            first_epoch(),
            OAuth2Credential::KEY.to_owned()
        )),
        "the repeated write still names the material the provider was asked about"
    );
    let row = store.live_snapshot();
    assert_eq!(row.name(), Some("renamed-concurrently"));
    assert_eq!(
        report.head.display.description.as_deref(),
        Some("renamed-concurrently"),
        "the caller sees the display fields that were stored"
    );
    assert_eq!(row.material_epoch(), second_epoch());
    let state: OAuth2State = decode_state(&row);
    assert_eq!(
        state
            .refresh_token
            .as_ref()
            .map(SecretString::expose_secret),
        Some("new-refresh-token")
    );
    claims.assert_released().await;
}

/// The write-back absorbs renames within its bound, then reports the conflict
/// it still has; a revoke stops it at once.
#[tokio::test]
async fn refresh_write_back_bounds_display_churn_and_stops_at_a_tombstone() {
    let rebuild = |base: &StoredLiveCredential, _: &Extras| {
        CredentialReplacement::new(
            base.version(),
            base.name().map(str::to_owned),
            false,
            base.metadata().clone(),
            CredentialMaterialTransition::advance(MaterialUpdate::Replace(
                CredentialMaterial::new(
                    b"refreshed".to_vec().into(),
                    base.state_kind().to_owned(),
                    base.state_version(),
                    base.expires_at(),
                ),
            )),
        )
    };

    let churn = ScriptedStore::racing(oauth2_row(), Race::RenameBeforeEveryWrite);
    let error = write_refreshed(&churn, &test_selector(), &churn.live_snapshot(), rebuild)
        .await
        .expect_err("endless renames cannot hold the write-back forever");
    assert!(matches!(
        error,
        CredentialPersistenceError::VersionConflict { .. }
    ));
    assert_eq!(
        churn.replacement_count(),
        4,
        "the first attempt and three bounded repeats"
    );

    let revoked = ScriptedStore::racing(oauth2_row(), Race::RevokeBeforeFirstWrite);
    let error = write_refreshed(
        &revoked,
        &test_selector(),
        &revoked.live_snapshot(),
        rebuild,
    )
    .await
    .expect_err("a revoke that lands before the write-back wins");
    assert!(matches!(
        error,
        CredentialPersistenceError::VersionConflict { .. }
    ));
    assert_eq!(revoked.replacement_count(), 1);
    assert!(matches!(
        revoked.snapshot(),
        StoredCredential::Tombstoned(_)
    ));
}

#[tokio::test]
async fn a_rename_racing_a_reauth_decision_does_not_repeat_the_provider_call() {
    let store = Arc::new(ScriptedStore::racing(
        oauth2_row(),
        Race::RenameBeforeFirstWrite,
    ));
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::InvalidGrant));
    let first = Replica::new(
        &OAuth2Credential,
        &store,
        &Arc::new(ScriptedClaims::default()),
        &provider,
    );

    let error = first
        .refresh()
        .await
        .expect_err("the provider refused the grant");

    assert!(matches!(
        error,
        CredentialServiceError::ReauthRequired { .. }
    ));
    assert_eq!(provider.call_count(), 1);
    assert_eq!(store.replacement_count(), 2);
    let row = store.live_snapshot();
    assert_eq!(row.name(), Some("renamed-concurrently"));
    assert!(row.reauth_required());
    assert_eq!(
        row.material_epoch(),
        second_epoch(),
        "a stored reauthentication decision outdates every earlier refresh attempt"
    );

    let second = Replica::new(
        &OAuth2Credential,
        &store,
        &Arc::new(ScriptedClaims::default()),
        &provider,
    );
    let error = second
        .refresh()
        .await
        .expect_err("the stored decision binds the other replica");
    assert!(matches!(
        error,
        CredentialServiceError::ReauthRequired { .. }
    ));
    assert_eq!(provider.call_count(), 1);
}

/// A request that waited behind another replica learns the outcome from the
/// stored row, and only then counts it.
#[tokio::test]
async fn a_waiting_refresh_counts_the_reauth_it_reads_back_once() {
    let store = Arc::new(ScriptedStore::new(oauth2_row()));
    let claims = Arc::new(ScriptedClaims::held_elsewhere());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
    let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

    let waiting = replica.spawn_refresh();
    claims.wait_for_try_claims(1).await;
    assert_eq!(replica.result_counts(), [0; 5]);
    assert!(matches!(
        persist_reauth_required(store.as_ref(), &test_selector(), store.live_snapshot()).await,
        ReauthWrite::Applied
    ));

    let error = tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
        .await
        .expect("the waiting request re-reads the stored state")
        .expect("the waiting request does not panic")
        .expect_err("joining the other replica must keep its reauthentication decision");

    assert!(matches!(
        error,
        CredentialServiceError::ReauthRequired {
            reason: ReauthReason::ProviderRejected,
            ..
        }
    ));
    assert_eq!(replica.result_counts(), [0, 1, 0, 0, 0]);
    assert_eq!(store.replacement_count(), 1);
    assert_eq!(provider.call_count(), 0);
}

#[tokio::test]
async fn a_revoked_credential_is_not_refreshed() {
    let store = Arc::new(ScriptedStore::new(oauth2_row()));
    store.revoke();
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
    let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

    let error = replica
        .refresh()
        .await
        .expect_err("a revoked credential must not refresh");

    assert_classified(
        &error,
        "CREDENTIAL_SERVICE:NOT_FOUND",
        ErrorCategory::Validation,
        false,
    );
    assert_eq!(claims.try_claim_count(), 0);
    assert_eq!(provider.call_count(), 0);
    assert_eq!(store.replacement_count(), 0);
}

/// Everything the provider said was about material that is no longer stored,
/// so none of it may touch the row that replaced it.
#[tokio::test]
async fn an_answer_about_replaced_material_changes_nothing() {
    for (answer, code, category, claim_kept) in [
        (
            ProviderAnswer::Success,
            "CREDENTIAL_SERVICE:REFRESH_POST_PROVIDER_PERSISTENCE",
            ErrorCategory::Internal,
            true,
        ),
        (
            ProviderAnswer::InvalidGrant,
            "CREDENTIAL_SERVICE:VERSION_CONFLICT",
            ErrorCategory::Validation,
            false,
        ),
        (
            ProviderAnswer::InvalidClient,
            "CREDENTIAL_SERVICE:VERSION_CONFLICT",
            ErrorCategory::Validation,
            false,
        ),
        (
            ProviderAnswer::ResponseLost,
            "CREDENTIAL_SERVICE:VERSION_CONFLICT",
            ErrorCategory::Validation,
            false,
        ),
    ] {
        let store = Arc::new(ScriptedStore::racing(
            oauth2_row(),
            Race::MaterialBeforeFirstWrite,
        ));
        let claims = Arc::new(ScriptedClaims::default());
        let provider = Arc::new(ScriptedProvider::new(answer));

        let error = Replica::new(&OAuth2Credential, &store, &claims, &provider)
            .refresh()
            .await
            .expect_err("the refresh lost to a material replacement");

        assert_classified(&error, code, category, false);
        assert_eq!(provider.call_count(), 1, "{answer:?}");
        assert_eq!(store.replacement_count(), 1, "{answer:?}");
        let row = store.live_snapshot();
        assert_eq!(row.material_epoch(), second_epoch(), "{answer:?}");
        assert!(!row.reauth_required(), "{answer:?}");
        assert!(row.refresh_retry_gate().is_none(), "{answer:?}");
        let state: OAuth2State = decode_state(&row);
        assert_eq!(state.access_token.expose_secret(), "old-access-token");
        if claim_kept {
            claims.assert_retained().await;
        } else {
            claims.assert_released().await;
        }
    }
}

#[tokio::test]
async fn a_revoke_racing_a_refusal_ends_the_refresh_as_not_found() {
    for answer in [ProviderAnswer::InvalidGrant, ProviderAnswer::InvalidClient] {
        let store = Arc::new(ScriptedStore::racing(
            oauth2_row(),
            Race::RevokeBeforeFirstWrite,
        ));
        let claims = Arc::new(ScriptedClaims::default());
        let provider = Arc::new(ScriptedProvider::new(answer));

        let error = Replica::new(&OAuth2Credential, &store, &claims, &provider)
            .refresh()
            .await
            .expect_err("nothing is left to record the refusal on");

        assert_classified(
            &error,
            "CREDENTIAL_SERVICE:NOT_FOUND",
            ErrorCategory::Validation,
            false,
        );
        assert_eq!(store.replacement_count(), 1, "{answer:?}");
        assert!(matches!(store.snapshot(), StoredCredential::Tombstoned(_)));
        claims.assert_released().await;
    }
}

/// Someone else recorded the same decision first. That is the outcome this
/// refresh wanted, not a conflict.
#[tokio::test]
async fn a_reauth_decision_already_stored_is_reported_without_a_second_write() {
    let store = Arc::new(ScriptedStore::racing(
        oauth2_row(),
        Race::ReauthBeforeFirstWrite,
    ));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::InvalidGrant));

    let error = Replica::new(&OAuth2Credential, &store, &claims, &provider)
        .refresh()
        .await
        .expect_err("the provider refused the grant");

    assert!(matches!(
        error,
        CredentialServiceError::ReauthRequired { .. }
    ));
    assert_eq!(store.replacement_count(), 1);
    assert_eq!(store.live_snapshot().material_epoch(), second_epoch());
    claims.assert_released().await;
}

/// The flag alone is enough. A decision found before the claim never closes
/// the credential to its users, and one that appears later, even without a new
/// epoch, still stops the provider call.
#[tokio::test]
async fn a_stored_reauth_flag_stops_the_refresh_on_either_side_of_the_claim() {
    for (store, sentinels) in [
        (ScriptedStore::new(reauth_required_oauth2_row()), 0),
        (
            ScriptedStore::racing(oauth2_row(), Race::ReauthBeforeDispatch),
            1,
        ),
    ] {
        let store = Arc::new(store);
        let claims = Arc::new(ScriptedClaims::default());
        let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));

        let error = Replica::new(&OAuth2Credential, &store, &claims, &provider)
            .refresh()
            .await
            .expect_err("a refresh cannot stand in for a new authorization");

        assert!(matches!(
            error,
            CredentialServiceError::ReauthRequired { .. }
        ));
        assert_eq!(claims.sentinel_count(), sentinels);
        assert_eq!(provider.call_count(), 0);
        assert_eq!(store.replacement_count(), 0);
        claims.assert_released().await;
    }
}

#[tokio::test]
async fn a_revoke_between_the_claim_and_the_reload_stops_the_refresh() {
    let store = Arc::new(ScriptedStore::racing(
        oauth2_row(),
        Race::RevokeBeforeDispatch,
    ));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));

    let error = Replica::new(&OAuth2Credential, &store, &claims, &provider)
        .refresh()
        .await
        .expect_err("a revoked credential must not refresh");

    assert_classified(
        &error,
        "CREDENTIAL_SERVICE:NOT_FOUND",
        ErrorCategory::Validation,
        false,
    );
    assert_eq!(provider.call_count(), 0);
    assert_eq!(store.replacement_count(), 0);
    claims.assert_released().await;
}

/// A request waiting behind another replica, and what it finds when the row
/// changes under it.
async fn refresh_behind_another_replica(
    store: ScriptedStore,
    change: impl FnOnce(&ScriptedStore),
) -> (
    Replica,
    Arc<ScriptedStore>,
    Result<crate::ManagementRefreshReport, CredentialServiceError>,
) {
    let store = Arc::new(store);
    let claims = Arc::new(ScriptedClaims::held_elsewhere());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
    let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

    let waiting = replica.spawn_refresh();
    claims.wait_for_try_claims(1).await;
    change(&store);
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
        .await
        .expect("the change ends the wait although the claim is still held")
        .expect("the waiting request does not panic");

    assert_eq!(provider.call_count(), 0);
    (replica, store, result)
}

#[tokio::test]
async fn a_waiting_refresh_serves_what_the_other_replica_stored() {
    let (replica, store, result) = refresh_behind_another_replica(
        ScriptedStore::new(oauth2_row()),
        ScriptedStore::replace_material,
    )
    .await;

    let report = result.expect("the other replica's refresh satisfies the request");
    assert!(report.refreshed);
    assert_eq!(
        report.head.version,
        store.live_snapshot().version().get() as u64
    );
    assert_eq!(replica.announced_refreshes(), 1);
    assert_eq!(replica.result_counts(), [1, 0, 0, 0, 0]);
}

#[tokio::test]
async fn a_waiting_refresh_stops_when_the_credential_is_revoked() {
    let (_, _, result) =
        refresh_behind_another_replica(ScriptedStore::new(oauth2_row()), ScriptedStore::revoke)
            .await;

    assert_classified(
        &result.expect_err("a revoked credential must not refresh"),
        "CREDENTIAL_SERVICE:NOT_FOUND",
        ErrorCategory::Validation,
        false,
    );
}

/// The epoch says another replica finished, but the material this process
/// reads back is still the old one. Calling that a refresh would hand out a
/// token the provider may have retired.
#[tokio::test]
async fn a_refresh_that_cannot_be_read_back_is_not_reported_as_done() {
    let (replica, _, result) = refresh_behind_another_replica(
        ScriptedStore::new(oauth2_row()).caching_material(),
        ScriptedStore::replace_material,
    )
    .await;

    assert_classified(
        &result.expect_err("the old material is not a refreshed credential"),
        "CREDENTIAL_SERVICE:OUTCOME_UNKNOWN",
        ErrorCategory::Internal,
        false,
    );
    assert_eq!(replica.announced_refreshes(), 0);
}
