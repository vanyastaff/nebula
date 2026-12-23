use std::collections::BTreeMap;

use nebula_credential::{
    AuthStyle, Capabilities, Credential, CredentialContext, InteractionRequest, Interactive,
    OAuth2Pending, OAuth2State, ResolveResult,
};
use nebula_plugin::{PluginRegistry, ResolvedPlugin};
use serde_json::{Value, json};
use url::Url;

use super::*;

const CALLBACK: &str = "https://nebula.example/callback";

/// The form of `C` with these values, checked as a stored one is.
fn form<C: Credential>(values: Value) -> Result<C::Config, Vec<String>> {
    let schema = nebula_schema::schema_of::<C::Config>().expect("a valid form");
    let authored = nebula_schema::AuthoredValue::from_data(values).expect("plain data");
    schema
        .validate(authored)
        .and_then(nebula_schema::ValidValues::resolve_data)
        .and_then(|resolved| resolved.into_typed_exposing_secrets().map_err(Into::into))
        .map_err(|report| {
            let code = |error: &nebula_schema::ValidationError| {
                format!("{} {}", error.path(), error.code())
            };
            report.errors().map(code).collect()
        })
}

/// Start a login: the address without its query, the query, and what is kept.
async fn login<C>(values: Value) -> (String, BTreeMap<String, String>, OAuth2Pending)
where
    C: Credential<State = OAuth2State> + Interactive<Pending = OAuth2Pending>,
{
    let ctx = CredentialContext::for_owner("owner").with_callback_url(CALLBACK);
    let form = form::<C>(values).expect("the form is valid");
    let Ok(ResolveResult::Pending {
        state,
        interaction: InteractionRequest::Redirect { url },
    }) = C::begin(&form, &ctx).await
    else {
        panic!("a login waits for the browser");
    };
    let mut url = Url::parse(&url).expect("an absolute URL");
    let query = url.query_pairs().into_owned().collect();
    url.set_query(None);
    (url.into(), query, state)
}

#[tokio::test]
async fn github_signs_in() {
    let app = json!({"client_id": "app", "client_secret": "secret", "scopes": ["repo", "gist"]});
    let (address, query, pending) = login::<GitHubOAuth2Credential>(app).await;
    assert_eq!(address, "https://github.com/login/oauth/authorize");
    assert_eq!(query["client_id"], "app");
    assert_eq!(query["redirect_uri"], CALLBACK);
    assert_eq!(query["scope"], "repo gist");
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(
        pending.token_url,
        "https://github.com/login/oauth/access_token"
    );
    assert_eq!(pending.auth_style, AuthStyle::PostBody);

    // A GitHub App has no scopes.
    let app = json!({"client_id": "app", "client_secret": "secret"});
    let (_, query, _) = login::<GitHubOAuth2Credential>(app).await;
    assert!(!query.contains_key("scope"));
}

#[tokio::test]
async fn google_signs_in_for_a_token_that_can_be_renewed() {
    let scope = "https://www.googleapis.com/auth/drive.readonly";
    let app = json!({"client_id": "app", "client_secret": "secret", "scopes": [scope, "email"]});
    let (address, query, pending) = login::<GoogleOAuth2Credential>(app).await;
    assert_eq!(address, "https://accounts.google.com/o/oauth2/v2/auth");
    assert_eq!(query["access_type"], "offline");
    assert_eq!(query["prompt"], "consent");
    assert_eq!(query["scope"], format!("{scope} email openid"));
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(pending.token_url, "https://oauth2.googleapis.com/token");
    assert_eq!(pending.auth_style, AuthStyle::PostBody);
}

#[tokio::test]
async fn microsoft_signs_in_to_a_tenant_for_a_token_that_can_be_renewed() {
    let app = json!({"client_id": "app", "client_secret": "secret", "scopes": ["Mail.Read"]});
    let (address, query, pending) = login::<MicrosoftOAuth2Credential>(app).await;
    let common = "https://login.microsoftonline.com/common/oauth2/v2.0";
    assert_eq!(address, format!("{common}/authorize"));
    assert_eq!(query["scope"], "Mail.Read offline_access openid profile");
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(pending.token_url, format!("{common}/token"));
    assert_eq!(pending.auth_style, AuthStyle::PostBody);

    let app = json!({
        "client_id": "app",
        "client_secret": "secret",
        "tenant": "contoso.onmicrosoft.com",
        "scopes": ["offline_access", "Mail.Read"],
    });
    let (address, query, pending) = login::<MicrosoftOAuth2Credential>(app).await;
    let contoso = "https://login.microsoftonline.com/contoso.onmicrosoft.com/oauth2/v2.0";
    assert_eq!(address, format!("{contoso}/authorize"));
    assert_eq!(query["scope"], "offline_access Mail.Read openid profile");
    assert_eq!(pending.token_url, format!("{contoso}/token"));
}

#[test]
fn a_tenant_is_one_part_of_the_address() {
    for tenant in ["", "a/b", "..", "common?x=1", "a b", "a%2Fb", "a#b"] {
        let app = json!({
            "client_id": "app",
            "client_secret": "secret",
            "tenant": tenant,
            "scopes": ["Mail.Read"],
        });
        let errors = form::<MicrosoftOAuth2Credential>(app)
            .err()
            .unwrap_or_else(|| panic!("{tenant:?} must be refused"));
        assert!(errors.iter().all(|error| error.starts_with("/tenant ")));
    }
}

#[tokio::test]
async fn slack_signs_in_as_the_bot_of_an_app() {
    let scopes = ["chat:write", "channels:read"];
    let app = json!({"client_id": "1.2", "client_secret": "secret", "scopes": scopes});
    let (address, query, pending) = login::<SlackOAuth2Credential>(app).await;
    assert_eq!(address, "https://slack.com/oauth/v2/authorize");
    assert_eq!(query["scope"], "chat:write,channels:read");
    assert!(!query.contains_key("code_challenge"));
    assert!(!query["state"].is_empty());
    assert_eq!(pending.token_url, "https://slack.com/api/oauth.v2.access");
    assert_eq!(pending.auth_style, AuthStyle::Header);
    assert!(pending.pkce_verifier.is_none());
}

/// The form leaves room for the added scopes.
#[tokio::test]
async fn a_form_with_every_scope_it_takes_can_log_in() {
    fn app(scopes: usize) -> Value {
        let scopes: Vec<_> = (0..scopes).map(|index| format!("scope{index}")).collect();
        json!({"client_id": "app", "client_secret": "secret", "scopes": scopes})
    }
    let (_, query, _) = login::<GoogleOAuth2Credential>(app(62)).await;
    assert!(query["scope"].ends_with(" openid email"));
    assert!(form::<GoogleOAuth2Credential>(app(63)).is_err());
    let (_, query, _) = login::<MicrosoftOAuth2Credential>(app(61)).await;
    assert!(query["scope"].ends_with(" offline_access openid profile"));
    assert!(form::<MicrosoftOAuth2Credential>(app(62)).is_err());
}

/// Google, Microsoft and Slack refuse a login that asks for nothing.
#[test]
fn a_service_that_needs_scopes_asks_for_them_in_the_form() {
    let without = json!({"client_id": "app", "client_secret": "secret"});
    let empty = json!({"client_id": "app", "client_secret": "secret", "scopes": []});
    for values in [without, empty] {
        for errors in [
            form::<GoogleOAuth2Credential>(values.clone()).err(),
            form::<MicrosoftOAuth2Credential>(values.clone()).err(),
            form::<SlackOAuth2Credential>(values).err(),
        ] {
            let errors = errors.expect("the form needs a scope");
            assert!(errors.iter().all(|error| error.starts_with("/scopes ")));
        }
    }
}

/// The user enters the application and what it may do, and no addresses.
#[test]
fn a_form_asks_for_the_application_only() {
    fn keys<C: Credential>() -> Vec<String> {
        let form = nebula_schema::schema_of::<C::Config>().expect("a valid form");
        let form = form.form().expect("a form");
        let form = serde_json::to_value(form).expect("serializes");
        let fields = form["root"]["fields"].as_array().expect("fields").clone();
        let key = |field: &Value| field["key"].as_str().expect("a key").to_owned();
        fields.iter().map(key).collect()
    }
    let application = ["client_id", "client_secret", "scopes"];
    assert_eq!(keys::<GitHubOAuth2Credential>(), application);
    assert_eq!(keys::<GoogleOAuth2Credential>(), application);
    assert_eq!(keys::<SlackOAuth2Credential>(), application);
    assert_eq!(
        keys::<MicrosoftOAuth2Credential>(),
        ["client_id", "client_secret", "tenant", "scopes"]
    );
}

#[test]
fn every_service_registers_a_type_that_logs_in_and_renews() {
    let mut plugins = PluginRegistry::new();
    for plugin in ServicePlugin::all().expect("the manifests are valid") {
        let plugin = ResolvedPlugin::from(plugin).expect("the credential is in its namespace");
        plugins
            .register(Arc::new(plugin))
            .expect("no key is taken twice");
    }
    let frozen = plugins
        .freeze(
            nebula_core::ArtifactSetDigest::from_bytes([0; 32]),
            nebula_plugin::RuntimeContractVersion::current(),
        )
        .expect("the set is closed");
    let renews = Capabilities::INTERACTIVE | Capabilities::REFRESHABLE;
    // The login at Google and at Microsoft names the account itself.
    for (key, expected) in [
        ("github.oauth2", renews | Capabilities::TESTABLE),
        ("google.oauth2", renews),
        ("microsoft.oauth2", renews),
        ("slack.oauth2", renews | Capabilities::TESTABLE),
    ] {
        let capabilities = frozen
            .credential_registry()
            .capabilities_of(key)
            .unwrap_or_else(|| panic!("{key} is registered"));
        assert_eq!(capabilities, expected, "{key}");
    }
}
