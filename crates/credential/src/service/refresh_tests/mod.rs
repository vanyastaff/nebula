//! The guarantees of the refresh and revoke critical sections, checked on the
//! path production runs: `CredentialService::refresh` and
//! `CredentialService::revoke` for the write side and the slot projection for
//! the read side.
//!
//! One rule runs through every module here. A provider call that may have
//! consumed a rotating grant is never repeated: either its result is durable
//! and the claim is released, or the claim is kept until someone reconciles it.

mod credentials;
mod durability;
mod fallback;
mod fixtures;
mod hosts;
mod oauth;
mod projection;
mod properties;
mod races;
mod refusal;
mod retry_gate;
mod revoke;
mod store;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use chrono::Utc;
use credentials::{
    CancellationAwareCredential, SAME_KEY_REFRESH_CALLS, SameKeyCredential, TestState,
    VersionTwoCredential, VersionTwoState,
};
use fixtures::{
    ACCOUNT, HeldProvider, ProviderAnswer, Replica, ScriptedClaims, ScriptedProvider, decode_state,
    oauth2_row, second_epoch, stored_row, test_state_row,
};
use store::ScriptedStore;

use crate::{
    Component, CredentialState, LAST_VALIDATED_AT_METADATA_KEY, OAuth2Credential, OAuth2State,
    OAuth2Token,
};

#[tokio::test]
async fn refresh_without_a_race_commits_once_and_stamps_validation() {
    let store = Arc::new(ScriptedStore::new(oauth2_row()));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
    let replica = Replica::new(&OAuth2Credential, &store, &claims, &provider);

    let report = replica
        .refresh()
        .await
        .expect("an uncontended refresh succeeds");

    assert!(report.refreshed);
    assert_eq!(replica.result_counts(), [1, 0, 0, 0, 0]);
    assert_eq!(provider.call_count(), 1);
    assert_eq!(store.replacement_count(), 1);
    assert_eq!(
        (store.head_read_count(), store.material_read_count()),
        (1, 2),
        "the head, the first load and the reload before dispatch; a confirmed write is not read back"
    );

    let row = store.live_snapshot();
    assert_eq!(row.material_epoch(), second_epoch());
    let state: OAuth2State = decode_state(&row);
    assert_eq!(state.access_token.expose_secret(), "new-access-token");
    assert!(
        row.expires_at() > Some(Utc::now()),
        "the elapsed expiry is replaced along with the token"
    );
    assert_eq!(row.expires_at(), state.expires_at);
    assert_eq!(report.head.expires_at, state.expires_at);
    let stamped = row
        .metadata()
        .get(LAST_VALIDATED_AT_METADATA_KEY)
        .and_then(serde_json::Value::as_str)
        .expect("a refresh that reached the provider stamps the validation time");
    assert_eq!(
        report.head.last_validated_at.map(|at| at.to_rfc3339()),
        Some(stamped.to_owned())
    );
    assert_eq!(
        report.head.account.map(String::from).as_deref(),
        Some(ACCOUNT)
    );
    assert_eq!(row.metadata()["account"], ACCOUNT);
    assert_eq!(report.head.version, row.version().get() as u64);
    assert_eq!(replica.announced_refreshes(), 1);
    claims.assert_released().await;
}

/// The first bump of a state type's version reads rows the previous build
/// wrote. A rewrite that kept the old number on the row would make the next
/// read refuse the row this refresh just stored.
#[tokio::test]
async fn refresh_rewrites_a_legacy_row_with_the_current_state_version() {
    let legacy = serde_json::to_vec(&VersionTwoState {
        token: "legacy".to_owned(),
    })
    .expect("legacy fixture state encodes");
    let store = Arc::new(ScriptedStore::new(stored_row(
        VersionTwoCredential::KEY,
        VersionTwoState::KIND,
        1,
        legacy,
        None,
        false,
    )));
    let replica = Replica::new(
        &VersionTwoCredential,
        &store,
        &Arc::new(ScriptedClaims::default()),
        &Arc::new(ScriptedProvider::new(ProviderAnswer::Success)),
    );

    replica
        .refresh()
        .await
        .expect("an uncontended refresh of a legacy row succeeds");

    let row = store.live_snapshot();
    assert_eq!(row.state_version(), VersionTwoState::VERSION);
    let state: VersionTwoState = decode_state(&row);
    assert_eq!(state.token, "refreshed-v2");
    let projected = replica
        .project::<VersionTwoCredential>()
        .await
        .expect("the same build reads back the row it wrote")
        .into_typed::<OAuth2Token>()
        .expect("the registered scheme type");
    assert_eq!(projected.access_token().expose_secret(), "refreshed-v2");
}

#[tokio::test]
async fn refresh_runs_the_registered_type_even_when_its_key_matches_oauth2() {
    let store = Arc::new(ScriptedStore::new(test_state_row::<SameKeyCredential>(
        "same-key-live",
    )));
    let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
    let replica = Replica::new(
        &SameKeyCredential,
        &store,
        &Arc::new(ScriptedClaims::default()),
        &provider,
    );

    replica
        .refresh()
        .await
        .expect("the credential refreshes through its own implementation");

    assert_eq!(SAME_KEY_REFRESH_CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(provider.call_count(), 0, "no OAuth2 token request is made");
    let state: TestState = decode_state(&store.live_snapshot());
    assert_eq!(state.token, "same-key-typed-refresh");
}

/// Once the provider has been asked for new material, the caller going away
/// must not lose the answer: the old grant may already be spent.
#[tokio::test]
async fn a_caller_that_leaves_after_dispatch_does_not_abort_the_refresh() {
    let store = Arc::new(ScriptedStore::new(test_state_row::<
        CancellationAwareCredential,
    >("live")));
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(HeldProvider::default());
    let replica = Replica::new(&CancellationAwareCredential, &store, &claims, &provider);

    let request = replica.spawn_refresh();
    provider.wait_until_called().await;
    request.abort();
    assert!(
        request
            .await
            .expect_err("the caller left before the provider answered")
            .is_cancelled()
    );
    assert_eq!(store.replacement_count(), 0);
    provider.finish();

    claims.assert_released().await;
    assert_eq!(store.replacement_count(), 1);
    let state: TestState = decode_state(&store.live_snapshot());
    assert_eq!(state.token, "refreshed-after-caller-left");
}
