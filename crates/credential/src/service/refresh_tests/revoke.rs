//! The revoke critical section: the provider is asked at most once, and the row
//! turns into a tombstone only after the provider confirmed.

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use nebula_error::{Classify, ErrorCategory};
use nebula_storage_port::store::{CredentialOperationIntent, CredentialOperationKind};
use nebula_storage_port::{CredentialPersistenceError, StoredCredential};

use super::credentials::{LocalCredential, RevocableCredential, TestState, UNFINISHED_REVOKE};
use super::fixtures::{
    ClaimRefusal, ProviderAnswer, Replica, ScriptedClaims, ScriptedProvider, assert_classified,
    first_epoch, stored_row, test_id, test_state_row,
};
use super::store::{Race, ScriptedStore};
use crate::{
    Component, CredentialServiceError, CredentialState, ExternalProvider, ExternalReference,
    LeaseHandle, LeasedProvider, ProviderFuture, ProviderResolution, SecretString,
};

fn revocable_row(token: &str) -> StoredCredential {
    test_state_row::<RevocableCredential>(token)
}

#[derive(Debug)]
struct LeaseIssuer;

impl ExternalProvider for LeaseIssuer {
    fn resolve<'a>(&'a self, _reference: &'a ExternalReference) -> ProviderFuture<'a> {
        unreachable!("the lease is already issued")
    }

    fn provider_name(&self) -> &'static str {
        "lease-issuer"
    }
}

impl LeasedProvider for LeaseIssuer {
    fn renew<'a>(&'a self, _lease: &'a LeaseHandle) -> ProviderFuture<'a> {
        unreachable!("the lease outlives the test")
    }

    fn revoke<'a>(&'a self, _lease: &'a LeaseHandle) -> ProviderFuture<'a> {
        ProviderFuture::ready(Ok(ProviderResolution::empty()))
    }
}

#[tokio::test]
async fn a_confirmed_revoke_leaves_a_tombstone_and_no_leases() {
    let store = Arc::new(ScriptedStore::new(revocable_row("live")));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
    let replica = Replica::revocable(&store, &claims, &provider);
    replica
        .service
        .lease
        .track(
            Arc::new(LeaseIssuer),
            ProviderResolution::with_lease(
                SecretString::new("leased"),
                LeaseHandle::new(
                    Cow::Borrowed("lease-issuer"),
                    "lease",
                    chrono::Utc::now(),
                    Duration::from_hours(1),
                ),
            ),
            Some(test_id()),
        )
        .await
        .expect("the lease is tracked");
    assert_eq!(replica.service.active_lease_count().await, 1);

    replica
        .revoke()
        .await
        .expect("an uncontended revoke succeeds");

    assert_eq!(provider.call_count(), 1);
    assert!(matches!(store.snapshot(), StoredCredential::Tombstoned(_)));
    assert_eq!(replica.service.active_lease_count().await, 0);
    assert_eq!(replica.announced_revokes(), 1);
    assert_eq!(
        claims.intents(),
        [CredentialOperationIntent::Revoke {
            material_epoch: first_epoch()
        }],
        "recovery must be able to tell this claim from a refresh"
    );
    claims.assert_released().await;

    assert_classified(
        &replica
            .revoke()
            .await
            .expect_err("a tombstone cannot be revoked again"),
        "CREDENTIAL_SERVICE:NOT_FOUND",
        ErrorCategory::Validation,
        false,
    );
    assert_eq!(provider.call_count(), 1);
}

#[tokio::test]
async fn callers_that_revoke_together_ask_the_provider_once() {
    let store = Arc::new(ScriptedStore::new(revocable_row("live")));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
    let replica = Replica::revocable(&store, &claims, &provider);

    let (first, second) = tokio::join!(replica.revoke(), replica.revoke());

    first.expect("the first caller revokes");
    second.expect("the credential is revoked, which is what the second caller asked for");
    assert_eq!(provider.call_count(), 1);
    assert_eq!(replica.announced_revokes(), 1);
    claims.assert_released().await;
}

/// The provider may have revoked the credential, but the row does not say so.
/// The claim keeps everyone from asking again, and the caller that only waited
/// is told the same as the one that asked.
#[tokio::test]
async fn a_revoke_that_is_not_recorded_keeps_the_claim() {
    use CredentialPersistenceError::{OutcomeUnknown, Unavailable};

    for (token, answer, store_error, code) in [
        (
            "live",
            ProviderAnswer::ResponseLost,
            None,
            "CREDENTIAL_SERVICE:OUTCOME_UNKNOWN",
        ),
        (
            UNFINISHED_REVOKE,
            ProviderAnswer::Success,
            None,
            "CREDENTIAL_SERVICE:REVOKE_POST_PROVIDER_PERSISTENCE",
        ),
        (
            "live",
            ProviderAnswer::Success,
            Some(Unavailable),
            "CREDENTIAL_SERVICE:REVOKE_POST_PROVIDER_PERSISTENCE",
        ),
        (
            "live",
            ProviderAnswer::Success,
            Some(OutcomeUnknown),
            "CREDENTIAL_SERVICE:OUTCOME_UNKNOWN",
        ),
    ] {
        let row = revocable_row(token);
        let store = Arc::new(match store_error {
            Some(error) => ScriptedStore::failing_tombstone(row, error),
            None => ScriptedStore::new(row),
        });
        let claims = Arc::new(ScriptedClaims::default());
        let provider = Arc::new(ScriptedProvider::new(answer));
        let replica = Replica::revocable(&store, &claims, &provider);

        let outcomes: [_; 2] = tokio::join!(replica.revoke(), replica.revoke()).into();

        for outcome in outcomes {
            assert_classified(
                &outcome.expect_err("an unrecorded revoke must fail"),
                code,
                ErrorCategory::Internal,
                false,
            );
        }
        assert_eq!(provider.call_count(), 1, "{token} {answer:?}");
        assert!(store.snapshot().as_live().is_some(), "{token} {answer:?}");
        assert_eq!(replica.announced_revokes(), 0, "{token} {answer:?}");
        claims.assert_retained().await;
    }
}

#[tokio::test]
async fn a_revoke_overtaken_before_dispatch_does_not_reach_the_provider() {
    let row = || revocable_row("live");
    for (store, code) in [
        (
            ScriptedStore::racing(row(), Race::MaterialBeforeDispatch),
            Some("CREDENTIAL_SERVICE:VERSION_CONFLICT"),
        ),
        (
            ScriptedStore::racing(row(), Race::RevokeBeforeDispatch),
            None,
        ),
        (
            ScriptedStore::new(row())
                .losing_material_reads(1, CredentialPersistenceError::Unavailable),
            Some("CREDENTIAL_SERVICE:TRANSIENT_PROVIDER"),
        ),
    ] {
        let store = Arc::new(store);
        let claims = Arc::new(ScriptedClaims::default());
        let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));

        let outcome = Replica::revocable(&store, &claims, &provider)
            .revoke()
            .await;

        assert_eq!(
            outcome.err().map(|error| error.code().as_str().to_owned()),
            code.map(str::to_owned)
        );
        assert_eq!(provider.call_count(), 0, "{code:?}");
        assert_eq!(claims.sentinel_count(), 0, "{code:?}");
        claims.assert_released().await;
    }
}

/// Nothing here proves that the credential is gone, so none of it may be
/// reported as a revoke. That includes a claim store that says the material
/// moved while the row still shows the old epoch.
#[tokio::test]
async fn a_revoke_that_gets_no_claim_is_reported_as_a_failure() {
    use CredentialOperationKind::{Refresh, Revoke};

    for (refusal, code, category, retryable) in [
        (
            ClaimRefusal::Unreachable,
            "CREDENTIAL_SERVICE:TRANSIENT_PROVIDER",
            ErrorCategory::External,
            true,
        ),
        (
            ClaimRefusal::Unreconciled(Refresh),
            "CREDENTIAL_SERVICE:OUTCOME_UNKNOWN",
            ErrorCategory::Internal,
            false,
        ),
        (
            ClaimRefusal::Unreconciled(Revoke),
            "CREDENTIAL_SERVICE:OPERATION_BLOCKED",
            ErrorCategory::Conflict,
            false,
        ),
        (
            ClaimRefusal::MaterialMoved,
            "CREDENTIAL_SERVICE:OUTCOME_UNKNOWN",
            ErrorCategory::Internal,
            false,
        ),
        (
            ClaimRefusal::RowGone,
            "CREDENTIAL_SERVICE:NOT_FOUND",
            ErrorCategory::Validation,
            false,
        ),
    ] {
        let store = Arc::new(ScriptedStore::new(revocable_row("live")));
        let claims = Arc::new(ScriptedClaims::refusing(refusal));
        let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));

        let Err(error) = Replica::revocable(&store, &claims, &provider)
            .revoke()
            .await
        else {
            panic!("{refusal:?} must not count as a revoke");
        };

        assert_classified(&error, code, category, retryable);
        assert_eq!(provider.call_count(), 0, "{refusal:?}");
        assert!(store.snapshot().as_live().is_some(), "{refusal:?}");
    }
}

/// This process still reads the old material from a cache. The conflict must be
/// explained by the row itself, or the caller could not tell that a refresh
/// won and that revoking again is safe.
#[tokio::test]
async fn a_revoke_that_lost_to_a_refresh_is_explained_past_a_stale_cache() {
    let store = Arc::new(ScriptedStore::new(revocable_row("live")).caching_material());
    store.replace_material();
    let claims = Arc::new(ScriptedClaims::refusing(ClaimRefusal::MaterialMoved));
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));

    let error = Replica::revocable(&store, &claims, &provider)
        .revoke()
        .await
        .expect_err("the material to revoke was replaced");

    assert!(matches!(
        error,
        CredentialServiceError::VersionConflict {
            expected: 1,
            actual: 2,
            ..
        }
    ));
    assert_eq!(provider.call_count(), 0);
}

#[tokio::test]
async fn unreadable_stored_state_releases_the_claim_without_a_provider_call() {
    let store = Arc::new(ScriptedStore::new(stored_row(
        RevocableCredential::KEY,
        TestState::KIND,
        TestState::VERSION,
        b"not-json".to_vec(),
        None,
        false,
    )));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));

    let error = Replica::revocable(&store, &claims, &provider)
        .revoke()
        .await
        .expect_err("corrupt state must fail before the provider is called");

    assert!(matches!(error, CredentialServiceError::Internal(_)));
    assert_eq!(provider.call_count(), 0);
    assert!(store.snapshot().as_live().is_some());
    claims.assert_released().await;
}

#[tokio::test]
async fn an_operation_the_credential_type_lacks_takes_no_claim() {
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));

    let local = Arc::new(ScriptedStore::new(test_state_row::<LocalCredential>(
        "live",
    )));
    let revoke = Replica::new(&LocalCredential, &local, &claims, &provider)
        .revoke()
        .await
        .expect_err("this credential cannot be revoked");
    let revocable = Arc::new(ScriptedStore::new(revocable_row("live")));
    let refresh = Replica::revocable(&revocable, &claims, &provider)
        .refresh()
        .await
        .expect_err("this credential cannot be refreshed");

    for error in [revoke, refresh] {
        assert!(matches!(
            error,
            CredentialServiceError::CapabilityUnsupported { .. }
        ));
    }
    assert_eq!(claims.try_claim_count(), 0);
    assert_eq!(provider.call_count(), 0);
}
