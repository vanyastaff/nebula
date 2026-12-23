//! Failures to store a result that already exists: which error the caller
//! gets, and whether the claim is kept.

use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use nebula_error::{Classify, ErrorCategory};
use nebula_storage_port::{
    CredentialAlreadyExistsKey, CredentialPersistenceError, StoredCredential,
};

use super::credentials::{
    LOCAL_REFRESH_CALLS, LocalCredential, SERIALIZER_CANARY, UnencodableCredential,
    UnencodableLocalCredential, UnencodableState,
};
use super::fixtures::{
    ProviderAnswer, Replica, ScriptedClaims, ScriptedProvider, an_hour_from_now, assert_classified,
    first_epoch, five_minutes_ago, oauth2_row, oauth2_row_with, stored_row,
    test_state_row_expiring, usable_oauth2_row,
};
use super::store::{Race, ScriptedStore};
use crate::{Component, CredentialState, OAuth2Credential};

fn unencodable_row(key: &str) -> StoredCredential {
    let data = serde_json::to_vec(&UnencodableState {
        fail_serialization: false,
    })
    .expect("the state encodes before its refresh");
    stored_row(
        key,
        UnencodableState::KIND,
        UnencodableState::VERSION,
        data,
        Some(five_minutes_ago()),
        false,
    )
}

#[tokio::test]
async fn refreshed_state_that_cannot_be_encoded_keeps_the_claim_and_leaks_nothing() {
    let store = Arc::new(ScriptedStore::new(unencodable_row(
        UnencodableCredential::KEY,
    )));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
    let replica = Replica::new(&UnencodableCredential, &store, &claims, &provider);

    let error = replica
        .refresh()
        .await
        .expect_err("a result that cannot be stored must fail");

    assert_classified(
        &error,
        "CREDENTIAL_SERVICE:REFRESH_POST_PROVIDER_PERSISTENCE",
        ErrorCategory::Internal,
        false,
    );
    let mut cause: Option<&dyn Error> = Some(&error);
    while let Some(current) = cause {
        assert!(!current.to_string().contains(SERIALIZER_CANARY));
        assert!(!format!("{current:?}").contains(SERIALIZER_CANARY));
        cause = current.source();
    }
    assert_eq!(provider.call_count(), 1);
    assert_eq!(store.replacement_count(), 0);
    assert_eq!(replica.result_counts(), [0, 0, 0, 0, 1]);
    claims.assert_retained().await;
}

#[tokio::test]
async fn local_state_that_cannot_be_encoded_releases_the_claim() {
    let store = Arc::new(ScriptedStore::new(unencodable_row(
        UnencodableLocalCredential::KEY,
    )));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));

    let error = Replica::new(&UnencodableLocalCredential, &store, &claims, &provider)
        .refresh()
        .await
        .expect_err("a result that cannot be stored must fail");

    assert_classified(
        &error,
        "CREDENTIAL_SERVICE:INTERNAL",
        ErrorCategory::Internal,
        false,
    );
    assert_eq!(provider.call_count(), 0);
    assert_eq!(store.replacement_count(), 0);
    claims.assert_released().await;
}

/// The provider issued new material that could not be stored. The old grant
/// may be spent, so the caller must not be told to try again.
#[tokio::test]
async fn a_provider_result_that_is_not_stored_is_never_retried() {
    for (store_error, code, counts) in [
        (
            CredentialPersistenceError::AlreadyExists {
                key: CredentialAlreadyExistsKey::Name,
            },
            "CREDENTIAL_SERVICE:REFRESH_POST_PROVIDER_PERSISTENCE",
            [0, 0, 0, 0, 1],
        ),
        (
            CredentialPersistenceError::Unavailable,
            "CREDENTIAL_SERVICE:REFRESH_POST_PROVIDER_PERSISTENCE",
            [0, 0, 0, 0, 1],
        ),
        (
            CredentialPersistenceError::OutcomeUnknown,
            "CREDENTIAL_SERVICE:OUTCOME_UNKNOWN",
            [0, 0, 0, 1, 0],
        ),
    ] {
        let store = Arc::new(ScriptedStore::failing_replace(oauth2_row(), store_error));
        let claims = Arc::new(ScriptedClaims::default());
        let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
        let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

        let error = replica
            .refresh()
            .await
            .expect_err("a refresh whose result was not stored must fail");

        assert_classified(&error, code, ErrorCategory::Internal, false);
        assert_eq!(provider.call_count(), 1, "{store_error:?}");
        assert_eq!(store.replacement_count(), 1, "{store_error:?}");
        assert_eq!(replica.result_counts(), counts, "{store_error:?}");
        claims.assert_retained().await;
    }
}

/// Without a provider the store's own error reaches the caller, even while the
/// old material is still usable. Nothing outside needs to be reconciled, so the
/// next attempt is not held up.
#[tokio::test]
async fn a_local_result_that_is_not_stored_reports_the_store_error_and_releases_the_claim() {
    for (attempt, (store_error, code, category, retryable)) in [
        (
            CredentialPersistenceError::Unavailable,
            "CREDENTIAL_SERVICE:PERSISTENCE_UNAVAILABLE",
            ErrorCategory::External,
            true,
        ),
        (
            CredentialPersistenceError::OutcomeUnknown,
            "CREDENTIAL_SERVICE:OUTCOME_UNKNOWN",
            ErrorCategory::Internal,
            false,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let store = Arc::new(ScriptedStore::failing_replace(
            test_state_row_expiring::<LocalCredential>("local-live", an_hour_from_now()),
            store_error,
        ));
        let claims = Arc::new(ScriptedClaims::default());
        let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
        let replica = Replica::new(&LocalCredential, &store, &claims, &provider);

        let error = replica
            .refresh()
            .await
            .expect_err("a refresh whose result was not stored must fail");

        assert_classified(&error, code, category, retryable);
        assert_eq!(LOCAL_REFRESH_CALLS.load(Ordering::SeqCst), attempt + 1);
        assert_eq!(provider.call_count(), 0);
        assert_eq!(store.replacement_count(), 1);
        claims.assert_released().await;
    }
}

/// A refused grant is only reported as "reauthenticate" once that decision is
/// stored. Until then another replica could send the dead grant again.
#[tokio::test]
async fn an_unstored_provider_rejection_keeps_the_claim() {
    let store = Arc::new(ScriptedStore::failing_replace(
        oauth2_row(),
        CredentialPersistenceError::Unavailable,
    ));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::InvalidGrant));
    let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

    let error = replica
        .refresh()
        .await
        .expect_err("a decision that was not stored must not be reported as made");

    assert_classified(
        &error,
        "CREDENTIAL_SERVICE:REAUTH_DECISION_FINALIZATION",
        ErrorCategory::Internal,
        false,
    );
    assert_eq!(provider.call_count(), 1);
    assert_eq!(store.replacement_count(), 1);
    assert!(!store.live_snapshot().reauth_required());
    claims.assert_retained().await;
}

/// Nothing was sent to the provider, so nothing can be repeated by accident
/// and the next request may try again.
#[tokio::test]
async fn an_unstored_local_reauth_decision_releases_the_claim() {
    let store = Arc::new(ScriptedStore::failing_replace(
        oauth2_row_with(None, "https://provider.example/token", five_minutes_ago()),
        CredentialPersistenceError::Unavailable,
    ));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::InvalidGrant));
    let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

    let error = replica
        .refresh()
        .await
        .expect_err("missing refresh material cannot be recorded during the outage");

    assert_classified(
        &error,
        "CREDENTIAL_SERVICE:PERSISTENCE_UNAVAILABLE",
        ErrorCategory::External,
        true,
    );
    assert_eq!(provider.call_count(), 0);
    let row = store.live_snapshot();
    assert!(!row.reauth_required());
    assert_eq!(row.material_epoch(), first_epoch());
    claims.assert_released().await;
}

/// The provider refused, but whether that decision reached the store is
/// unknown, so it can be neither reported as made nor tried again.
#[tokio::test]
async fn an_unconfirmed_decision_write_is_unknown_and_keeps_the_claim() {
    for answer in [ProviderAnswer::InvalidGrant, ProviderAnswer::InvalidClient] {
        let store = Arc::new(ScriptedStore::failing_replace(
            oauth2_row(),
            CredentialPersistenceError::OutcomeUnknown,
        ));
        let claims = Arc::new(ScriptedClaims::default());
        let provider = Arc::new(ScriptedProvider::new(answer));

        let error = Replica::new(&OAuth2Credential, &store, &claims, &provider)
            .refresh()
            .await
            .expect_err("an unconfirmed decision must not be reported as made");

        assert_classified(
            &error,
            "CREDENTIAL_SERVICE:OUTCOME_UNKNOWN",
            ErrorCategory::Internal,
            false,
        );
        assert_eq!(provider.call_count(), 1, "{answer:?}");
        assert_eq!(store.replacement_count(), 1, "{answer:?}");
        claims.assert_retained().await;
    }
}

/// A rename makes the first write miss, and the store goes away before the row
/// can be read again. The provider has answered, so the claim must be kept.
#[tokio::test]
async fn an_outage_while_merging_a_rename_keeps_the_claim() {
    use CredentialPersistenceError::{OutcomeUnknown, Unavailable};

    for (answer, outage, code) in [
        (
            ProviderAnswer::Success,
            Unavailable,
            "CREDENTIAL_SERVICE:REFRESH_POST_PROVIDER_PERSISTENCE",
        ),
        (
            ProviderAnswer::InvalidGrant,
            Unavailable,
            "CREDENTIAL_SERVICE:REAUTH_DECISION_FINALIZATION",
        ),
        (
            ProviderAnswer::InvalidGrant,
            OutcomeUnknown,
            "CREDENTIAL_SERVICE:OUTCOME_UNKNOWN",
        ),
        (
            ProviderAnswer::InvalidClient,
            Unavailable,
            "CREDENTIAL_SERVICE:REFRESH_RETRY_GATE_FINALIZATION",
        ),
        (
            ProviderAnswer::InvalidClient,
            OutcomeUnknown,
            "CREDENTIAL_SERVICE:OUTCOME_UNKNOWN",
        ),
    ] {
        let store = Arc::new(
            ScriptedStore::racing(oauth2_row(), Race::RenameBeforeFirstWrite)
                .losing_material_reads(2, outage),
        );
        let claims = Arc::new(ScriptedClaims::default());
        let provider = Arc::new(ScriptedProvider::new(answer));

        let error = Replica::new(&OAuth2Credential, &store, &claims, &provider)
            .refresh()
            .await
            .expect_err("the answer could not be stored");

        assert_classified(&error, code, ErrorCategory::Internal, false);
        assert_eq!(provider.call_count(), 1, "{answer:?}");
        assert_eq!(store.replacement_count(), 1, "{answer:?}");
        claims.assert_retained().await;
    }
}

/// Two callers in one process share an attempt. The one that only waited gets
/// no result of its own, so it must learn whether it may try again.
#[tokio::test]
async fn a_caller_that_joined_an_attempt_learns_how_it_ended() {
    use CredentialPersistenceError::{OutcomeUnknown, Unavailable};

    let without_grant = oauth2_row_with(None, "https://provider.example/token", an_hour_from_now());
    for (row, answer, store_error, own, joined, provider_calls) in [
        (
            usable_oauth2_row(),
            ProviderAnswer::Success,
            Some(Unavailable),
            "CREDENTIAL_SERVICE:REFRESH_POST_PROVIDER_PERSISTENCE",
            "CREDENTIAL_SERVICE:REFRESH_RECONCILIATION_REQUIRED",
            1,
        ),
        (
            usable_oauth2_row(),
            ProviderAnswer::Success,
            Some(OutcomeUnknown),
            "CREDENTIAL_SERVICE:OUTCOME_UNKNOWN",
            "CREDENTIAL_SERVICE:OUTCOME_UNKNOWN",
            1,
        ),
        (
            usable_oauth2_row(),
            ProviderAnswer::InvalidGrant,
            None,
            "CREDENTIAL_SERVICE:REAUTH_REQUIRED",
            "CREDENTIAL_SERVICE:REAUTH_REQUIRED",
            1,
        ),
        (
            usable_oauth2_row(),
            ProviderAnswer::InvalidClient,
            None,
            "CREDENTIAL_SERVICE:REFRESH_NOT_APPLIED",
            "CREDENTIAL_SERVICE:REFRESH_NOT_APPLIED",
            1,
        ),
        (
            without_grant,
            ProviderAnswer::Success,
            Some(Unavailable),
            "CREDENTIAL_SERVICE:PERSISTENCE_UNAVAILABLE",
            "CREDENTIAL_SERVICE:INTERNAL",
            0,
        ),
    ] {
        let store = Arc::new(match store_error {
            Some(error) => ScriptedStore::failing_replace(row, error),
            None => ScriptedStore::new(row),
        });
        let claims = Arc::new(ScriptedClaims::default());
        let provider = Arc::new(ScriptedProvider::new(answer));
        let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

        let (first, second) = tokio::join!(replica.refresh(), replica.refresh());

        let first = first.expect_err("the attempt failed");
        let second = second.expect_err("joining a failed attempt is no success");
        assert_eq!(first.code().as_str(), own);
        assert_eq!(second.code().as_str(), joined, "after {own}");
        assert_eq!(claims.try_claim_count(), 1, "after {own}");
        assert_eq!(provider.call_count(), provider_calls, "after {own}");
    }
}

/// A refusal is gated on top of a rename only once the store confirms that no
/// other gate came first.
#[tokio::test]
async fn an_outage_while_looking_for_an_earlier_gate_keeps_the_claim() {
    for (outage, code) in [
        (
            CredentialPersistenceError::Unavailable,
            "CREDENTIAL_SERVICE:REFRESH_RETRY_GATE_FINALIZATION",
        ),
        (
            CredentialPersistenceError::OutcomeUnknown,
            "CREDENTIAL_SERVICE:OUTCOME_UNKNOWN",
        ),
    ] {
        let store = Arc::new(
            ScriptedStore::racing(oauth2_row(), Race::RenameBeforeFirstWrite)
                .losing_retry_reads(2, outage),
        );
        let claims = Arc::new(ScriptedClaims::default());
        let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::InvalidClient));

        let error = Replica::new(&OAuth2Credential, &store, &claims, &provider)
            .refresh()
            .await
            .expect_err("the refusal could not be stored");

        assert_classified(&error, code, ErrorCategory::Internal, false);
        assert_eq!(store.replacement_count(), 1);
        claims.assert_retained().await;
    }
}
