//! What a credential was made from stays beside its state, for its edit form.

use std::sync::Arc;

use nebula_schema::{HasSchema, WithheldReason};
use serde_json::{Value, json};

use super::fixtures::{
    ProviderAnswer, Replica, ScriptedClaims, ScriptedProvider, decode_state, oauth2_row,
    oauth2_row_beside, test_id, test_scope,
};
use super::store::{Race, ScriptedStore};
use crate::credentials::oauth2::OAuth2Properties;
use crate::service::hosts::HostsChange;
use crate::service::properties::{CredentialProperties, OpenProperties};
use crate::state_envelope::Extras;
use crate::{AllowedHosts, OAuth2Credential, OAuth2State};

fn submitted() -> Value {
    json!({"client_credentials": {
        "client": {"client_id": "app", "client_secret": "secret-canary"},
        "token_url": "https://provider.example/token",
        "auth_style": "header",
    }})
}

fn open_part(submitted: &Value) -> Option<OpenProperties> {
    let schema = OAuth2Properties::schema().expect("the form is valid");
    OpenProperties::of(&schema, submitted)
}

fn replica(store: &Arc<ScriptedStore>) -> Replica {
    Replica::new(
        &OAuth2Credential,
        store,
        &Arc::new(ScriptedClaims::default()),
        &Arc::new(ScriptedProvider::new(ProviderAnswer::Success)),
    )
}

async fn form(replica: &Replica) -> CredentialProperties {
    replica
        .service
        .properties(&test_scope(), &test_id().to_string())
        .await
        .expect("the form can be filled")
}

/// A renewal and a new list of hosts bring no properties, so they keep those of
/// the row, also when both write at once.
#[tokio::test]
async fn a_write_without_properties_keeps_those_of_the_row() {
    let made_from = || {
        oauth2_row_beside(&Extras {
            hosts: None,
            properties: open_part(&submitted()),
        })
    };
    let mut open = submitted();
    open["client_credentials"]["client"]
        .as_object_mut()
        .expect("an object")
        .remove("client_secret");

    for store in [
        ScriptedStore::new(made_from()),
        ScriptedStore::racing(made_from(), Race::HostsBeforeFirstWrite("api.example.com")),
    ] {
        let store = Arc::new(store);
        let replica = replica(&store);
        replica.refresh().await.expect("the refresh is stored");
        let hosts = AllowedHosts::parse(["api.example.com"]).expect("a host");
        let id = test_id().to_string();
        replica
            .service
            .set_hosts(&test_scope(), &id, Some(hosts), HostsChange::Any, None)
            .await
            .expect("the list is stored");

        let state: OAuth2State = decode_state(&store.live_snapshot());
        assert_eq!(state.access_token.expose_secret(), "new-access-token");
        let form = form(&replica).await;
        assert_eq!(form.credential_key, "oauth2");
        assert_eq!(form.data.as_ref(), Some(&open));
        let [secret] = &form.withheld[..] else {
            panic!("one secret was submitted: {form:?}");
        };
        assert_eq!(
            secret.path.to_string(),
            "/client_credentials/client/client_secret"
        );
        assert_eq!(secret.reason, WithheldReason::Secret);
        assert_eq!(form.version, store.live_snapshot().version().get() as u64);
        let printed = format!("{form:?}");
        assert!(!printed.contains("provider.example"), "{printed}");
    }
}

#[tokio::test]
async fn a_credential_from_before_the_properties_has_none() {
    let replica = replica(&Arc::new(ScriptedStore::new(oauth2_row())));
    let form = form(&replica).await;
    assert_eq!(form.data, None);
    assert_eq!(form.withheld, []);
}

/// The form of the type decides what is shown, not the one of the day the
/// credential was saved.
#[tokio::test]
async fn a_field_that_became_a_secret_is_not_shown() {
    // As an older form left it: the client secret was an open field there.
    let properties = serde_json::from_value(json!({"data": submitted(), "secrets": []}));
    let row = oauth2_row_beside(&Extras {
        hosts: None,
        properties: properties.expect("stored properties"),
    });
    let replica = replica(&Arc::new(ScriptedStore::new(row)));

    let form = form(&replica).await;

    let shown = form.data.expect("the rest is shown").to_string();
    assert!(shown.contains("provider.example"), "{shown}");
    assert!(!shown.contains("secret-canary"), "{shown}");
    assert_eq!(form.withheld.len(), 1);
}
