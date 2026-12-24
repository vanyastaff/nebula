//! How each answer of an OAuth2 token endpoint ends a refresh.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use nebula_error::{Classify as _, ErrorCategory};
use nebula_storage_port::DueCredentialRefresh;

use super::fixtures::{
    ProviderAnswer, Replica, ScriptedClaims, ScriptedProvider, assert_classified, first_epoch,
    five_minutes_ago, oauth2_row, oauth2_row_with, stored_row, test_selector,
};
use super::store::ScriptedStore;
use crate::runtime::refresh::{ScheduledRefreshDisposition, ScheduledRefreshExecutor};
use crate::{
    Component, CredentialServiceError, CredentialState, OAuth2Credential, OAuth2State,
    ReauthReason, RefreshDiagnosticCode, RefreshErrorKind, RetryAdvice,
};

/// A lost, failed or unusable answer does not say whether the provider already
/// replaced the grant. The same request goes out again after a pause that every
/// replica keeps.
#[tokio::test]
async fn an_unconfirmed_refresh_waits_and_binds_every_replica() {
    for answer in [
        ProviderAnswer::ResponseLost,
        ProviderAnswer::ServerError,
        ProviderAnswer::MalformedSuccess,
    ] {
        let store = Arc::new(ScriptedStore::new(oauth2_row()));
        let claims = Arc::new(ScriptedClaims::default());
        let provider = Arc::new(ScriptedProvider::new(answer));
        let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

        let error = replica
            .refresh()
            .await
            .expect_err("an inconclusive answer must not count as an outcome");

        assert_classified(
            &error,
            "CREDENTIAL_SERVICE:REFRESH_UNCONFIRMED",
            ErrorCategory::External,
            true,
        );
        assert_eq!(retry_after(&error), Duration::from_mins(1), "{answer:?}");
        assert_eq!(replica.result_counts(), [0, 0, 0, 1, 0], "{answer:?}");
        let row = store.live_snapshot();
        assert_eq!(row.material_epoch(), first_epoch(), "{answer:?}");
        assert!(!row.reauth_required(), "{answer:?}");
        claims.assert_released().await;

        let second = Replica::new(&OAuth2Credential, &store, &claims, &provider);
        let error = second
            .refresh()
            .await
            .expect_err("the pause binds the other replica");
        assert_eq!(retry_after(&error), Duration::from_mins(1), "{answer:?}");
        assert_eq!(provider.call_count(), 1, "nobody asks during the pause");
        assert_eq!(claims.try_claim_count(), 1, "{answer:?}");
    }
}

#[track_caller]
fn retry_after(error: &CredentialServiceError) -> Duration {
    match error {
        CredentialServiceError::RefreshUnconfirmed { retry_after } => retry_after.get(),
        other => panic!("expected an unconfirmed refresh, got {other:?}"),
    }
}

/// A provider that is down for a while is asked less and less often. The first
/// clear answer ends the count.
#[tokio::test]
async fn the_pause_grows_until_the_provider_answers() {
    let store = Arc::new(ScriptedStore::new(oauth2_row()));
    let claims = Arc::new(ScriptedClaims::default());
    let refresh_with = async |answer| {
        let provider = Arc::new(ScriptedProvider::new(answer));
        let result = Replica::new(&OAuth2Credential, &store, &claims, &provider)
            .refresh()
            .await;
        (result, provider.call_count())
    };
    let last_moment = Duration::from_secs(1);

    for minutes in [1, 2, 4, 8, 15, 15] {
        let until_last_moment = Duration::from_secs(minutes * 60 - 1);
        let pause = until_last_moment + last_moment;
        let (result, calls) = refresh_with(ProviderAnswer::ServerError).await;
        let error = result.expect_err("the provider is still down");
        assert_eq!((retry_after(&error), calls), (pause, 1));

        store.advance_clock(until_last_moment);
        let (result, calls) = refresh_with(ProviderAnswer::Success).await;
        let error = result.expect_err("the pause is not over yet");
        assert_eq!((retry_after(&error), calls), (last_moment, 0));
        store.advance_clock(last_moment);
    }

    let (result, calls) = refresh_with(ProviderAnswer::Success).await;
    assert!(result.expect("the provider is back").refreshed);
    assert_eq!(calls, 1);
    assert!(store.live_snapshot().refresh_retry_gate().is_none());

    let (result, _) = refresh_with(ProviderAnswer::ServerError).await;
    let error = result.expect_err("the provider is down again");
    assert_eq!(retry_after(&error), Duration::from_mins(1));
}

/// The lost answer did replace the grant, so the repeat is refused. The
/// credential then asks for a new login.
#[tokio::test]
async fn a_repeat_with_a_used_grant_asks_for_a_new_login() {
    let store = Arc::new(ScriptedStore::new(oauth2_row()));
    for (answer, code) in [
        (
            ProviderAnswer::ResponseLost,
            "CREDENTIAL_SERVICE:REFRESH_UNCONFIRMED",
        ),
        (
            ProviderAnswer::InvalidGrant,
            "CREDENTIAL_SERVICE:REAUTH_REQUIRED",
        ),
    ] {
        let claims = Arc::new(ScriptedClaims::default());
        let provider = Arc::new(ScriptedProvider::new(answer));
        let error = Replica::new(&OAuth2Credential, &store, &claims, &provider)
            .refresh()
            .await
            .expect_err("neither answer brings a token");
        assert_eq!(error.code().as_str(), code);
        assert_eq!(provider.call_count(), 1);
        claims.assert_released().await;
        store.advance_clock(Duration::from_mins(1));
    }
    let row = store.live_snapshot();
    assert!(row.reauth_required());
    assert!(row.refresh_retry_gate().is_none());
}

/// A provider that is asked too often refuses before it looks at the grant. The
/// credential waits and is renewed later, without anybody's help.
#[tokio::test]
async fn a_throttled_refresh_waits_and_binds_every_replica() {
    let store = Arc::new(ScriptedStore::new(oauth2_row()));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Throttled));
    let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

    let error = replica
        .refresh()
        .await
        .expect_err("a throttled refresh got no token");

    assert_classified(
        &error,
        "CREDENTIAL_SERVICE:REFRESH_NOT_APPLIED",
        ErrorCategory::External,
        true,
    );
    let CredentialServiceError::RefreshNotApplied(context) = error else {
        unreachable!("the code above names this variant");
    };
    assert_eq!(context.kind(), RefreshErrorKind::ProviderUnavailable);
    assert!(matches!(context.retry(), RetryAdvice::After(_)));
    assert_eq!(
        context.diagnostic_code().map(RefreshDiagnosticCode::as_str),
        Some("temporarily_unavailable")
    );
    assert_eq!(replica.result_counts(), [0, 0, 1, 0, 0]);
    assert!(!store.live_snapshot().reauth_required());
    claims.assert_released().await;

    let second = Replica::new(&OAuth2Credential, &store, &claims, &provider);
    assert!(matches!(
        second.refresh().await,
        Err(CredentialServiceError::RefreshNotApplied(_))
    ));
    assert_eq!(
        provider.call_count(),
        1,
        "nobody asks before the wait is over"
    );
}

#[tokio::test]
async fn a_refused_grant_is_stored_as_reauth_and_releases_the_claim() {
    let store = Arc::new(ScriptedStore::new(oauth2_row()));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::InvalidGrant));
    let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

    let error = replica
        .refresh()
        .await
        .expect_err("a refused grant needs a new authorization");

    assert!(matches!(
        error,
        CredentialServiceError::ReauthRequired {
            reason: ReauthReason::ProviderRejected,
            ..
        }
    ));
    assert_classified(
        &error,
        "CREDENTIAL_SERVICE:REAUTH_REQUIRED",
        ErrorCategory::Validation,
        false,
    );
    assert_eq!(replica.result_counts(), [0, 1, 0, 0, 0]);
    assert_eq!(provider.call_count(), 1);
    assert_eq!(store.replacement_count(), 1);
    assert!(store.live_snapshot().reauth_required());
    claims.assert_released().await;
}

#[tokio::test]
async fn a_missing_refresh_token_is_reauth_without_a_provider_call() {
    let store = Arc::new(ScriptedStore::new(oauth2_row_with(
        None,
        "https://provider.example/token",
        five_minutes_ago(),
    )));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::InvalidGrant));
    let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

    let error = replica
        .refresh()
        .await
        .expect_err("there is nothing to refresh with");

    assert!(matches!(
        error,
        CredentialServiceError::ReauthRequired {
            reason: ReauthReason::MissingRefreshMaterial,
            ..
        }
    ));
    assert_eq!(provider.call_count(), 0);
    assert_eq!(store.replacement_count(), 1);
    assert!(store.live_snapshot().reauth_required());
    claims.assert_released().await;
}

/// The provider refused the client before looking at the grant, so nothing
/// changed. The refusal is stored, and every replica stops asking.
#[tokio::test]
async fn a_refused_client_is_exact_and_binds_every_replica() {
    let store = Arc::new(ScriptedStore::new(oauth2_row()));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::InvalidClient));
    let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

    let error = replica
        .refresh()
        .await
        .expect_err("a refused client cannot refresh");

    assert_classified(
        &error,
        "CREDENTIAL_SERVICE:REFRESH_NOT_APPLIED",
        ErrorCategory::External,
        false,
    );
    let CredentialServiceError::RefreshNotApplied(context) = error else {
        unreachable!("the code above names this variant");
    };
    assert_eq!(context.kind(), RefreshErrorKind::ProtocolError);
    assert_eq!(context.retry(), RetryAdvice::Never);
    assert_eq!(
        context.diagnostic_code().map(RefreshDiagnosticCode::as_str),
        Some("invalid_client")
    );
    assert_eq!(replica.result_counts(), [0, 0, 1, 0, 0]);
    assert_eq!(provider.call_count(), 1);
    assert_eq!(store.replacement_count(), 1);
    claims.assert_released().await;

    let error = Replica::new(&OAuth2Credential, &store, &claims, &provider)
        .refresh()
        .await
        .expect_err("the stored refusal binds the other replica");
    assert!(matches!(
        error,
        CredentialServiceError::RefreshNotApplied(_)
    ));
    assert_eq!(provider.call_count(), 1);
}

#[tokio::test]
async fn unreadable_stored_state_releases_the_claim_without_a_provider_call() {
    let store = Arc::new(ScriptedStore::new(stored_row(
        OAuth2Credential::KEY,
        OAuth2State::KIND,
        OAuth2State::VERSION,
        b"not-json".to_vec(),
        Some(five_minutes_ago()),
        false,
    )));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
    let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

    let error = replica
        .refresh()
        .await
        .expect_err("corrupt state must fail before the provider is called");

    assert!(matches!(error, CredentialServiceError::Internal(_)));
    assert_eq!(provider.call_count(), 0);
    assert_eq!(store.replacement_count(), 0);
    claims.assert_released().await;
}

fn due_candidate(store: &ScriptedStore, credential_key: &str) -> DueCredentialRefresh {
    DueCredentialRefresh::new(
        test_selector(),
        credential_key.to_owned(),
        store
            .live_snapshot()
            .expires_at()
            .expect("the OAuth2 fixture expires"),
        Utc::now(),
    )
}

/// A stored row can outlive the plugin that contributed its type. The scheduler
/// must not count such a row as a failure to retry, nor touch it.
#[tokio::test]
async fn a_due_row_of_an_unknown_type_is_left_alone() {
    let store = Arc::new(ScriptedStore::new(oauth2_row()));
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
    let replica = Replica::new(
        &OAuth2Credential,
        &store,
        &Arc::new(ScriptedClaims::default()),
        &provider,
    );

    assert_eq!(
        replica
            .service
            .refresh_due(due_candidate(&store, "acme.unknown"))
            .await,
        ScheduledRefreshDisposition::Unsupported
    );
    assert_eq!(
        (store.head_read_count(), store.material_read_count()),
        (0, 0)
    );
    assert_eq!(store.replacement_count(), 0);
    assert_eq!(provider.call_count(), 0);
    assert_eq!(replica.result_counts(), [0; 5]);
}

#[tokio::test]
async fn scheduled_refresh_records_one_terminal_result() {
    for (answer, expected, counts) in [
        (
            ProviderAnswer::Success,
            ScheduledRefreshDisposition::Refreshed,
            [1, 0, 0, 0, 0],
        ),
        (
            ProviderAnswer::InvalidGrant,
            ScheduledRefreshDisposition::ReauthRequired,
            [0, 1, 0, 0, 0],
        ),
        (
            ProviderAnswer::Throttled,
            ScheduledRefreshDisposition::Deferred,
            [0, 0, 1, 0, 0],
        ),
        (
            ProviderAnswer::ResponseLost,
            ScheduledRefreshDisposition::OutcomeUnknown,
            [0, 0, 0, 1, 0],
        ),
    ] {
        let store = Arc::new(ScriptedStore::new(oauth2_row()));
        let candidate = due_candidate(&store, OAuth2Credential::KEY);
        let provider = Arc::new(ScriptedProvider::new(answer));
        let replica = Replica::new(
            &OAuth2Credential,
            &store,
            &Arc::new(ScriptedClaims::default()),
            &provider,
        );

        assert_eq!(replica.service.refresh_due(candidate).await, expected);
        assert_eq!(replica.result_counts(), counts, "{answer:?}");
        assert_eq!(provider.call_count(), 1, "{answer:?}");
    }
}

/// The scheduler sees the row at every pass and is the one that sends the
/// request again.
#[tokio::test]
async fn the_scheduler_repeats_an_unconfirmed_refresh_after_the_pause() {
    let store = Arc::new(ScriptedStore::new(oauth2_row()));
    let claims = Arc::new(ScriptedClaims::default());
    let refresh_due = async |answer| {
        let provider = Arc::new(ScriptedProvider::new(answer));
        let disposition = Replica::new(&OAuth2Credential, &store, &claims, &provider)
            .service
            .refresh_due(due_candidate(&store, OAuth2Credential::KEY))
            .await;
        (disposition, provider.call_count())
    };

    assert_eq!(
        refresh_due(ProviderAnswer::ServerError).await,
        (ScheduledRefreshDisposition::OutcomeUnknown, 1)
    );
    assert_eq!(
        refresh_due(ProviderAnswer::Success).await,
        (ScheduledRefreshDisposition::Deferred, 0)
    );
    store.advance_clock(Duration::from_mins(1));
    assert_eq!(
        refresh_due(ProviderAnswer::Success).await,
        (ScheduledRefreshDisposition::Refreshed, 1)
    );
}
