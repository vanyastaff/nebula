//! The list of hosts a credential may be sent to: who changes it, what a change
//! leaves alone, and that no other write loses it.

use std::sync::Arc;

use nebula_error::ErrorCategory;
use nebula_storage_port::store::CredentialOperationKind;
use nebula_storage_port::{CredentialPersistence as _, StoredCredential, StoredLiveCredential};

use super::fixtures::{
    ProviderAnswer, Replica, ScriptedClaims, ScriptedProvider, assert_classified, decode_state,
    limited_oauth2_row, oauth2_row, reauth_required_oauth2_row, second_epoch, test_id, test_scope,
    test_selector, usable_oauth2_row,
};
use super::store::{Race, ScriptedStore};
use crate::service::hosts::{CredentialHosts, HostsChange};
use crate::state_envelope::{StateEnvelopeError, allowed_hosts, same_state};
use crate::{
    AllowedHosts, CredentialEvent, CredentialServiceError, CredentialSlotResolveError,
    OAuth2Credential, OAuth2State, SecretString,
};

fn hosts(entries: &[&str]) -> AllowedHosts {
    AllowedHosts::parse(entries).expect("the fixture lists hosts")
}

fn replica(store: &Arc<ScriptedStore>, answer: ProviderAnswer) -> (Replica, Arc<ScriptedClaims>) {
    let claims = Arc::new(ScriptedClaims::default());
    let provider = Arc::new(ScriptedProvider::new(answer));
    (
        Replica::new(&OAuth2Credential, store, &claims, &provider),
        claims,
    )
}

async fn change(
    replica: &Replica,
    hosts: Option<AllowedHosts>,
    change: HostsChange,
    expected_version: Option<u64>,
) -> Result<CredentialHosts, CredentialServiceError> {
    replica
        .service
        .set_hosts(
            &test_scope(),
            &test_id().to_string(),
            hosts,
            change,
            expected_version,
        )
        .await
}

async fn read(replica: &Replica) -> CredentialHosts {
    replica
        .service
        .hosts(&test_scope(), &test_id().to_string())
        .await
        .expect("the list is readable")
}

#[track_caller]
fn stored_list(row: &StoredLiveCredential) -> Option<AllowedHosts> {
    allowed_hosts(row.data()).expect("the stored list is readable")
}

#[tokio::test]
async fn a_list_changes_and_nothing_else_does() {
    for row in [
        usable_oauth2_row(),
        oauth2_row(),
        // A credential that waits for a new login goes on waiting for it.
        reauth_required_oauth2_row(),
    ] {
        let store = Arc::new(ScriptedStore::new(row));
        let before = store.live_snapshot();
        let (replica, _) = replica(&store, ProviderAnswer::Success);
        let mut events = replica.service.observer.event_bus().subscribe();
        assert_eq!(
            read(&replica).await,
            CredentialHosts {
                hosts: None,
                version: 1
            }
        );

        let list = hosts(&["api.example.com", "*.example.org"]);
        let limited = CredentialHosts {
            hosts: Some(list.clone()),
            version: 2,
        };
        let changed = change(&replica, Some(list.clone()), HostsChange::Narrow, Some(1))
            .await
            .expect("a credential without a list may get any");

        assert_eq!(changed, limited);
        assert_eq!(read(&replica).await, limited);
        let after = store.live_snapshot();
        assert!(same_state(before.data(), after.data()));
        let state: OAuth2State = decode_state(&after);
        assert_eq!(state.access_token.expose_secret(), "old-access-token");
        assert_eq!(
            after.material_epoch(),
            second_epoch(),
            "whoever holds the credential reads it again"
        );
        assert_eq!(after.expires_at(), before.expires_at());
        assert_eq!(after.reauth_required(), before.reauth_required());
        assert_eq!(after.metadata(), before.metadata());
        assert!(matches!(
            events.try_recv(),
            Some(CredentialEvent::MaterialReplaced { credential_id, .. })
                if credential_id == test_id()
        ));

        // The same list again is no change, so nothing is read anew.
        change(&replica, Some(list), HostsChange::Any, None)
            .await
            .expect("the same list");
        assert_eq!(store.replacement_count(), 1);
        assert!(events.try_recv().is_none());
    }
}

/// What a workspace editor may do to a list: take hosts away. The rest is for
/// an administrator.
#[tokio::test]
async fn a_narrowing_change_cannot_let_a_credential_go_further() {
    let store = Arc::new(ScriptedStore::new(limited_oauth2_row(&hosts(&[
        "api.example.com",
        "*.example.org",
    ]))));
    let (replica, _) = replica(&store, ProviderAnswer::Success);

    for wider in [
        &["evil.example"][..],
        &["api.example.com", "evil.example"],
        &["example.org"],
        &["*.example.com"],
    ] {
        let error = change(&replica, Some(hosts(wider)), HostsChange::Narrow, None)
            .await
            .expect_err("a host the list does not have");
        assert_classified(
            &error,
            "CREDENTIAL_SERVICE:HOSTS_WIDENED",
            ErrorCategory::Authorization,
            false,
        );
    }
    let error = change(&replica, None, HostsChange::Narrow, None)
        .await
        .expect_err("no list allows any host");
    assert!(matches!(error, CredentialServiceError::HostsWidened));
    assert_eq!(store.replacement_count(), 0);

    let narrower = hosts(&["files.example.org"]);
    change(&replica, Some(narrower.clone()), HostsChange::Narrow, None)
        .await
        .expect("a host the list allows");
    assert_eq!(stored_list(&store.live_snapshot()), Some(narrower));

    change(&replica, None, HostsChange::Any, None)
        .await
        .expect("an administrator lifts the limit");
    let open = store.live_snapshot();
    assert_eq!(stored_list(&open), None);
    let state: OAuth2State = decode_state(&open);
    assert_eq!(state.access_token.expose_secret(), "old-access-token");
}

#[tokio::test]
async fn a_list_is_not_changed_behind_the_back_of_another_writer() {
    let store = Arc::new(ScriptedStore::new(oauth2_row()));
    let (stale, _) = replica(&store, ProviderAnswer::Success);
    let error = change(
        &stale,
        Some(hosts(&["api.example.com"])),
        HostsChange::Any,
        Some(7),
    )
    .await
    .expect_err("the caller saw another version");
    assert!(matches!(
        error,
        CredentialServiceError::VersionConflict {
            expected: 7,
            actual: 1,
            ..
        }
    ));

    let store = Arc::new(ScriptedStore::refresh_in_flight(oauth2_row(), 1, false));
    let (busy, _) = replica(&store, ProviderAnswer::Success);
    let error = change(
        &busy,
        Some(hosts(&["api.example.com"])),
        HostsChange::Any,
        None,
    )
    .await
    .expect_err("a refresh is under way");
    assert!(matches!(
        error,
        CredentialServiceError::OperationBlocked {
            operation: CredentialOperationKind::Refresh
        }
    ));
    assert_eq!(store.replacement_count(), 0);
}

/// A refresh keeps the list it finds, also one that was changed after the
/// provider had been asked: neither the new token nor the new list is lost.
#[tokio::test]
async fn a_refresh_keeps_the_list_of_the_row_it_writes_over() {
    let before = hosts(&["api.example.com", "files.example.com"]);
    let meanwhile = hosts(&["api.example.com"]);
    for (store, kept, epoch, writes) in [
        (
            ScriptedStore::new(limited_oauth2_row(&before)),
            &before,
            second_epoch(),
            1,
        ),
        (
            ScriptedStore::racing(
                limited_oauth2_row(&before),
                Race::HostsBeforeFirstWrite("api.example.com"),
            ),
            &meanwhile,
            second_epoch().next().expect("epoch headroom"),
            2,
        ),
        (
            ScriptedStore::racing(oauth2_row(), Race::HostsBeforeFirstWrite("api.example.com")),
            &meanwhile,
            second_epoch().next().expect("epoch headroom"),
            2,
        ),
    ] {
        let store = Arc::new(store);
        let (replica, claims) = replica(&store, ProviderAnswer::Success);

        let report = replica.refresh().await.expect("the refresh is stored");

        assert!(report.refreshed);
        assert_eq!(store.replacement_count(), writes);
        let row = store.live_snapshot();
        assert_eq!(row.material_epoch(), epoch);
        assert_eq!(stored_list(&row).as_ref(), Some(kept));
        let state: OAuth2State = decode_state(&row);
        assert_eq!(state.access_token.expose_secret(), "new-access-token");
        assert_eq!(
            state
                .refresh_token
                .as_ref()
                .map(SecretString::expose_secret),
            Some("new-refresh-token")
        );
        claims.assert_released().await;
    }
}

/// A list that changes while the provider is asked does not turn its answer
/// into one about other material.
#[tokio::test]
async fn a_refusal_counts_although_the_list_changed_meanwhile() {
    for answer in [
        ProviderAnswer::InvalidGrant,
        ProviderAnswer::InvalidClient,
        ProviderAnswer::ResponseLost,
    ] {
        let store = Arc::new(ScriptedStore::racing(
            oauth2_row(),
            Race::HostsBeforeFirstWrite("api.example.com"),
        ));
        let (replica, claims) = replica(&store, answer);

        replica
            .refresh()
            .await
            .expect_err("the provider did not renew the credential");

        let row = store.live_snapshot();
        assert!(
            row.reauth_required() || row.refresh_retry_gate().is_some(),
            "{answer:?} is on record, so nobody asks again at once"
        );
        assert_eq!(stored_list(&row), Some(hosts(&["api.example.com"])));
        claims.assert_released().await;
    }
}

/// A list that changed says nothing about the state, but a decision that the
/// credential needs a new login does. New material does not undo it.
#[tokio::test]
async fn a_refresh_does_not_undo_a_login_that_is_asked_for_meanwhile() {
    let store = Arc::new(ScriptedStore::racing(
        oauth2_row(),
        Race::HostsAndReauthBeforeFirstWrite("api.example.com"),
    ));
    let (replica, claims) = replica(&store, ProviderAnswer::Success);

    let error = replica
        .refresh()
        .await
        .expect_err("somebody decided about the credential meanwhile");

    assert!(matches!(
        error,
        CredentialServiceError::RefreshPostProviderPersistence
    ));
    let row = store.live_snapshot();
    assert!(row.reauth_required());
    let state: OAuth2State = decode_state(&row);
    assert_eq!(state.access_token.expose_secret(), "old-access-token");
    claims.assert_retained().await;
}

/// The one who takes the credential out of the guard needs the list to know
/// where it may go.
#[tokio::test]
async fn a_projected_guard_names_the_hosts() {
    let list = hosts(&["api.example.com"]);
    for (row, expected) in [
        (usable_oauth2_row(), None),
        (limited_oauth2_row(&list), Some(&list)),
    ] {
        let store = Arc::new(ScriptedStore::new(row));
        let (replica, _) = replica(&store, ProviderAnswer::Success);
        let guard = replica
            .project::<OAuth2Credential>()
            .await
            .expect("the credential is usable");
        assert_eq!(guard.metadata().allowed_hosts(), expected);
        assert!(!format!("{:?}", guard.metadata()).contains("example.com"));
    }
}

/// Taken for "no list", an unreadable one would let the credential go anywhere.
#[tokio::test]
async fn a_list_that_cannot_be_read_stops_every_use() {
    let limited = limited_oauth2_row(&hosts(&["api.example.com"]));
    let limited = limited.as_live().expect("the fixture is live");
    let text = String::from_utf8(limited.data().to_vec()).expect("JSON");
    for broken in [
        text.replace(r#"["api.example.com"]"#, r#"["https://api.example.com"]"#),
        text.replace(r#"["api.example.com"]"#, r#"{"api.example.com":{}}"#),
        text.replace(r#""hosts":"#, r#""later":"#),
    ] {
        assert_ne!(broken, text);
        let row: StoredCredential = StoredLiveCredential::new(
            limited.credential_id(),
            None,
            limited.credential_key().to_owned(),
            broken.into_bytes().into(),
            limited.state_kind().to_owned(),
            limited.state_version(),
            limited.version(),
            limited.material_epoch(),
            limited.created_at(),
            limited.updated_at(),
            limited.expires_at(),
            false,
            limited.metadata().clone(),
            None,
        )
        .expect("a valid row")
        .into();
        let store = Arc::new(ScriptedStore::new(row));
        let provider = Arc::new(ScriptedProvider::new(ProviderAnswer::Success));
        let replica = Replica::new(
            &OAuth2Credential,
            &store,
            &Arc::new(ScriptedClaims::default()),
            &provider,
        );

        let refused = replica
            .project::<OAuth2Credential>()
            .await
            .expect_err("nobody knows where the credential may go");
        assert_eq!(
            refused,
            CredentialSlotResolveError::StoredStateRefused(StateEnvelopeError::HostsUnreadable)
        );
        replica
            .refresh()
            .await
            .expect_err("a renewed token would lose the list");
        assert_eq!(provider.call_count(), 0, "the old token is not spent");
        assert_eq!(store.replacement_count(), 0);
        assert!(store.exists(&test_selector()).await.expect("readable"));
    }
}

/// A pause that a refresh left stays through a change of the list: the refresh
/// token it is about is the same one.
#[tokio::test]
async fn a_pause_outlives_a_change_of_the_list() {
    let store = Arc::new(ScriptedStore::new(oauth2_row()));
    let (replica, _) = replica(&store, ProviderAnswer::ResponseLost);
    replica
        .refresh()
        .await
        .expect_err("the answer never arrived");
    let paused = store.live_snapshot().refresh_retry_gate().cloned();
    assert!(paused.is_some());

    change(
        &replica,
        Some(hosts(&["api.example.com"])),
        HostsChange::Narrow,
        None,
    )
    .await
    .expect("a pause does not keep a list from changing");

    assert_eq!(store.live_snapshot().refresh_retry_gate().cloned(), paused);
}
