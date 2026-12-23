//! When a refresh may answer with the material already stored, and when it
//! must report the failure instead.

use std::sync::Arc;

use nebula_error::ErrorCategory;
use nebula_storage_port::store::CredentialOperationKind;
use nebula_storage_port::{CredentialPersistenceError, StoredCredential};

use super::fixtures::{
    ClaimRefusal, HeldProvider, ProviderAnswer, Replica, ScriptedClaims, ScriptedProvider,
    assert_classified, decode_state, oauth2_row, second_epoch, usable_oauth2_row,
};
use super::store::ScriptedStore;
use crate::{OAuth2Credential, OAuth2State};

/// Everything that can stop a refresh of `row` before the provider is asked
/// without saying anything about the row itself.
fn outages_before_dispatch(
    row: &StoredCredential,
) -> [(&'static str, ScriptedStore, ScriptedClaims); 3] {
    [
        (
            "another replica holds the claim for too long",
            ScriptedStore::new(row.clone()),
            ScriptedClaims::held_elsewhere(),
        ),
        (
            "the claim store is unreachable",
            ScriptedStore::new(row.clone()),
            ScriptedClaims::refusing(ClaimRefusal::Unreachable),
        ),
        (
            "the row cannot be checked again under the claim",
            ScriptedStore::new(row.clone())
                .losing_retry_reads(1, CredentialPersistenceError::Unavailable),
            ScriptedClaims::default(),
        ),
    ]
}

#[tokio::test(start_paused = true)]
async fn an_outage_before_dispatch_serves_usable_material_without_calling_it_refreshed() {
    for (outage, store, claims) in outages_before_dispatch(&usable_oauth2_row()) {
        let store = Arc::new(store);
        let claims = Arc::new(claims);
        let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
        let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

        let report = replica
            .refresh()
            .await
            .unwrap_or_else(|error| panic!("{outage}: {error}"));

        assert!(!report.refreshed, "{outage}");
        assert_eq!(
            report.head.version,
            store.live_snapshot().version().get() as u64,
            "{outage}"
        );
        assert_eq!(replica.result_counts(), [0, 0, 0, 0, 1], "{outage}");
        assert_eq!(replica.announced_refreshes(), 0, "{outage}");
        assert_eq!(claims.sentinel_count(), 0, "{outage}");
        assert_eq!(provider.call_count(), 0, "{outage}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_outage_before_dispatch_is_reported_once_the_material_has_expired() {
    for (outage, store, claims) in outages_before_dispatch(&oauth2_row()) {
        let store = Arc::new(store);
        let claims = Arc::new(claims);
        let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
        let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

        let Err(error) = replica.refresh().await else {
            panic!("{outage}: expired material must not be served");
        };

        assert_classified(
            &error,
            "CREDENTIAL_SERVICE:TRANSIENT_PROVIDER",
            ErrorCategory::External,
            true,
        );
        assert_eq!(claims.sentinel_count(), 0, "{outage}");
        assert_eq!(provider.call_count(), 0, "{outage}");
    }
}

/// The stored token still looks usable, but the provider may already have
/// replaced it, and nothing durable says so.
#[tokio::test]
async fn usable_material_never_hides_a_failure_after_dispatch() {
    for (answer, store_error, code) in [
        (
            ProviderAnswer::ResponseLost,
            CredentialPersistenceError::Unavailable,
            "CREDENTIAL_SERVICE:OUTCOME_UNKNOWN",
        ),
        (
            ProviderAnswer::Success,
            CredentialPersistenceError::Unavailable,
            "CREDENTIAL_SERVICE:REFRESH_POST_PROVIDER_PERSISTENCE",
        ),
        (
            ProviderAnswer::Success,
            CredentialPersistenceError::OutcomeUnknown,
            "CREDENTIAL_SERVICE:OUTCOME_UNKNOWN",
        ),
        (
            ProviderAnswer::InvalidGrant,
            CredentialPersistenceError::Unavailable,
            "CREDENTIAL_SERVICE:REAUTH_DECISION_FINALIZATION",
        ),
        (
            ProviderAnswer::InvalidClient,
            CredentialPersistenceError::Unavailable,
            "CREDENTIAL_SERVICE:REFRESH_RETRY_GATE_FINALIZATION",
        ),
    ] {
        let store = Arc::new(ScriptedStore::failing_replace(
            usable_oauth2_row(),
            store_error,
        ));
        let claims = Arc::new(ScriptedClaims::default());
        let provider = Arc::new(ScriptedProvider::new(answer));

        let Err(error) = Replica::new(&OAuth2Credential, &store, &claims, &provider)
            .refresh()
            .await
        else {
            panic!("{answer:?} with {store_error:?} must not be hidden");
        };

        assert_classified(&error, code, ErrorCategory::Internal, false);
        assert_eq!(provider.call_count(), 1, "{answer:?}");
        claims.assert_retained().await;
    }
}

/// The refresh is sent again by itself, and the stored token serves until it
/// expires. Whoever asked for the refresh still hears that it did not happen.
#[tokio::test]
async fn usable_material_keeps_working_after_an_unconfirmed_refresh() {
    let store = Arc::new(ScriptedStore::new(usable_oauth2_row()));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::ServerError));
    let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

    let error = replica
        .refresh()
        .await
        .expect_err("the provider did not confirm the refresh");

    assert_classified(
        &error,
        "CREDENTIAL_SERVICE:REFRESH_UNCONFIRMED",
        ErrorCategory::External,
        true,
    );
    claims.assert_released().await;
    let projected = replica.project::<OAuth2Credential>().await;
    assert!(projected.is_ok(), "the stored token has not expired");
}

#[tokio::test(start_paused = true)]
async fn a_caller_that_times_out_during_dispatch_is_told_the_outcome_is_unknown() {
    let store = Arc::new(ScriptedStore::new(usable_oauth2_row()));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(HeldProvider::default());
    let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

    let error = replica
        .refresh()
        .await
        .expect_err("the provider has not answered yet");

    assert_classified(
        &error,
        "CREDENTIAL_SERVICE:OUTCOME_UNKNOWN",
        ErrorCategory::Internal,
        false,
    );
    assert_eq!(replica.result_counts(), [0, 0, 0, 1, 0]);
    claims.assert_retained().await;

    provider.finish();
    claims.assert_released().await;
    let row = store.live_snapshot();
    assert_eq!(row.material_epoch(), second_epoch());
    let state: OAuth2State = decode_state(&row);
    assert_eq!(state.access_token.expose_secret(), "new-access-token");
}

#[tokio::test]
async fn an_unreconciled_claim_blocks_the_refresh_and_is_reported() {
    for (operation, code, category) in [
        (
            CredentialOperationKind::Refresh,
            "CREDENTIAL_SERVICE:OUTCOME_UNKNOWN",
            ErrorCategory::Internal,
        ),
        (
            CredentialOperationKind::Revoke,
            "CREDENTIAL_SERVICE:OPERATION_BLOCKED",
            ErrorCategory::Conflict,
        ),
    ] {
        let store = Arc::new(ScriptedStore::new(usable_oauth2_row()));
        let claims = Arc::new(ScriptedClaims::refusing(ClaimRefusal::Unreconciled(
            operation,
        )));
        let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));

        let error = Replica::new(&OAuth2Credential, &store, &claims, &provider)
            .refresh()
            .await
            .expect_err("an earlier operation still waits to be reconciled");

        assert_classified(&error, code, category, false);
        assert_eq!(claims.try_claim_count(), 1, "{operation:?}");
        assert_eq!(provider.call_count(), 0, "{operation:?}");
        assert_eq!(store.replacement_count(), 0, "{operation:?}");
    }
}

/// The head this caller read first still looks usable, but there is nothing
/// left to refresh, and trying again later cannot help.
#[tokio::test]
async fn a_row_gone_before_the_claim_is_not_served_from_the_earlier_read() {
    let store = Arc::new(ScriptedStore::new(usable_oauth2_row()));
    let claims = Arc::new(ScriptedClaims::refusing(ClaimRefusal::RowGone));
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));

    let error = Replica::new(&OAuth2Credential, &store, &claims, &provider)
        .refresh()
        .await
        .expect_err("the credential is gone");

    assert_classified(
        &error,
        "CREDENTIAL_SERVICE:NOT_FOUND",
        ErrorCategory::Validation,
        false,
    );
    assert_eq!(provider.call_count(), 0);
}

/// A damaged row is not an outage that passes, so it is reported even while
/// the head still reads as usable.
#[tokio::test]
async fn a_row_found_corrupt_under_the_claim_is_reported() {
    let store = Arc::new(
        ScriptedStore::new(usable_oauth2_row())
            .losing_retry_reads(1, CredentialPersistenceError::CorruptRecord),
    );
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));

    let error = Replica::new(&OAuth2Credential, &store, &claims, &provider)
        .refresh()
        .await
        .expect_err("a corrupt row cannot be refreshed");

    assert_classified(
        &error,
        "CREDENTIAL_SERVICE:INTERNAL",
        ErrorCategory::Internal,
        false,
    );
    assert_eq!(provider.call_count(), 0);
    claims.assert_released().await;
}

/// Nothing was sent, so the claim must not outlive the outage.
#[tokio::test]
async fn an_outage_while_reloading_under_the_claim_releases_it() {
    let store = Arc::new(
        ScriptedStore::new(oauth2_row())
            .losing_material_reads(1, CredentialPersistenceError::Unavailable),
    );
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));

    let error = Replica::new(&OAuth2Credential, &store, &claims, &provider)
        .refresh()
        .await
        .expect_err("the material to refresh cannot be read");

    assert_classified(
        &error,
        "CREDENTIAL_SERVICE:PERSISTENCE_UNAVAILABLE",
        ErrorCategory::External,
        true,
    );
    assert_eq!(provider.call_count(), 0);
    claims.assert_released().await;
}
