//! Whose account a credential is, through the public HTTP boundary.
mod common;

use std::{sync::Arc, time::Duration};

use axum::{Router, http::StatusCode};
use common::{
    create_state_with_queue, create_test_jwt,
    http_helpers::{auth_get_csrf, auth_json, body_string},
    ws_path,
};
use nebula_api::{
    ApiConfig, app,
    ports::{
        credential_command::test_gateway_from_service,
        credential_service_factory::with_memory_store_parts,
    },
};
use nebula_credential::{
    AccountName, CredentialContext, CredentialRegistry, PendingState, SecretString,
    TestFailureCode, TestResult,
    error::CredentialError,
    resolve::{InteractionRequest, ResolveResult, StaticResolveResult, UserInput},
    scheme::SecretToken,
};
use nebula_storage::credential::EnvKeyProvider;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, Serialize, Deserialize, zeroize::Zeroize, zeroize::ZeroizeOnDrop)]
struct Waiting;

impl PendingState for Waiting {
    const KIND: &'static str = "account_http_pending";
    fn expires_in(&self) -> Duration {
        Duration::from_mins(10)
    }
}

/// The user signs in by entering a name, which is the token too. A name after
/// `told:` stands in the answer to the login; any other is learned by asking.
struct Account;

#[nebula_credential::credential(key = "account_http", name = "Account")]
impl Account {
    type Config = Value;
    type Scheme = SecretToken;
    type State = SecretToken;
    type Pending = Waiting;

    fn project(state: &SecretToken) -> SecretToken {
        state.clone()
    }

    async fn resolve(
        _properties: &Value,
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(SecretToken::new(
            SecretString::new("pasted"),
        )))
    }

    async fn begin(
        _properties: &Value,
        _ctx: &CredentialContext,
    ) -> Result<ResolveResult<SecretToken, Waiting>, CredentialError> {
        Ok(ResolveResult::Pending {
            state: Waiting,
            interaction: InteractionRequest::Redirect {
                url: "https://provider.example/authorize".to_owned(),
            },
        })
    }

    async fn continue_resolve(
        _pending: &Waiting,
        input: &UserInput,
        _ctx: &CredentialContext,
    ) -> Result<ResolveResult<SecretToken, Waiting>, CredentialError> {
        let UserInput::Code { code } = input else {
            return Err(CredentialError::InvalidInput);
        };
        Ok(ResolveResult::Complete {
            state: SecretToken::new(SecretString::new(code.as_str())),
            account: code.strip_prefix("told:").and_then(AccountName::new),
        })
    }

    async fn test(
        scheme: &SecretToken,
        _ctx: &CredentialContext,
    ) -> Result<TestResult, CredentialError> {
        let token = scheme.token().expose_secret();
        assert!(!token.starts_with("told:"), "the login has said it already");
        Ok(match token {
            "revoked" => TestResult::Failed {
                code: TestFailureCode::AuthenticationRejected,
            },
            account => TestResult::Success {
                account: AccountName::new(account),
            },
        })
    }
}

/// One signed-in session: a login is finished by the session that started it.
struct Client {
    router: Router,
    token: String,
}

impl Client {
    async fn new() -> Self {
        let (state, _) = create_state_with_queue().await;
        let mut registry = CredentialRegistry::new();
        registry.register(&Account).expect("register");
        let key = EnvKeyProvider::from_base64("QkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkI=")
            .expect("key");
        let service = with_memory_store_parts(Arc::new(key), registry)
            .await
            .expect("compose");
        let router = app::build_app(
            state.with_credential_gateway(test_gateway_from_service(service)),
            &ApiConfig::for_test(),
        );
        Self {
            router,
            token: create_test_jwt(),
        }
    }

    async fn ask(&self, request: axum::http::Request<axum::body::Body>) -> Value {
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("a response");
        let status = response.status();
        let body = body_string(response).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        serde_json::from_str(&body).expect("a JSON body")
    }

    async fn get(&self, path: &str) -> Value {
        self.ask(auth_get_csrf(&ws_path(path), &self.token)).await
    }

    async fn send(&self, method: &str, path: &str, body: Value) -> Value {
        let request = auth_json(method, &ws_path(path), &self.token, &body);
        self.ask(request).await
    }

    /// Finish the login that `path` starts, as `name`.
    async fn sign_in(&self, path: &str, body: Value, name: &str) -> String {
        let pending = self.send("POST", path, body).await;
        let answer = json!({
            "credential_key": "account_http",
            "pending_token": pending["pending_token"],
            "user_input": {"Code": {"code": name}},
        });
        let done = self
            .send("POST", "/credentials/resolve/continue", answer)
            .await;
        done["credential_id"].as_str().expect("an id").to_owned()
    }

    async fn create(&self, name: &str) -> String {
        let body = json!({"credential_key": "account_http", "data": {}});
        self.sign_in("/credentials/resolve", body, name).await
    }

    /// The account in the credential itself, which its list has as well.
    async fn account(&self, id: &str) -> String {
        let credential = self.get(&format!("/credentials/{id}")).await;
        let list = self.get("/credentials").await;
        let listed = list["credentials"]
            .as_array()
            .expect("a list")
            .iter()
            .find(|row| row["id"] == id)
            .expect("the credential is listed");
        assert_eq!(listed.get("account"), credential.get("account"));
        credential["account"].as_str().unwrap_or("none").to_owned()
    }
}

#[tokio::test]
async fn a_login_stores_whose_account_it_is() {
    let client = Client::new().await;
    let told = client.create("told:ann@acme.example").await;
    let asked = client.create("octocat").await;
    let refused = client.create("revoked").await;
    assert_eq!(client.account(&told).await, "ann@acme.example");
    assert_eq!(client.account(&asked).await, "octocat");
    assert_eq!(client.account(&refused).await, "none");
}

#[tokio::test]
async fn the_name_follows_the_material() {
    let client = Client::new().await;
    let id = client.create("octocat").await;
    let path = format!("/credentials/{id}");

    let renamed = client.send("PUT", &path, json!({"name": "Work"})).await;
    assert_eq!(renamed["account"], "octocat");
    assert_eq!(client.account(&id).await, "octocat");

    // Another account in the same credential.
    let again = format!("{path}/reauthorize");
    let same = client.sign_in(&again, json!({"data": {}}), "hubot").await;
    assert_eq!(same, id);
    assert_eq!(client.account(&id).await, "hubot");

    // One that nobody names must not keep the name before it.
    client.sign_in(&again, json!({"data": {}}), "revoked").await;
    assert_eq!(client.account(&id).await, "none");

    client.sign_in(&again, json!({"data": {}}), "octocat").await;
    let replaced = client.send("PUT", &path, json!({"data": {}})).await;
    assert_eq!(replaced.get("account"), None);
    assert_eq!(client.account(&id).await, "none");
}

#[tokio::test]
async fn a_check_answers_with_the_account() {
    let client = Client::new().await;
    let id = client.create("octocat").await;
    let checked = client
        .send("POST", &format!("/credentials/{id}/test"), json!({}))
        .await;
    assert_eq!(checked["status"], "success");
    assert_eq!(checked["account"], "octocat");

    let id = client.create("revoked").await;
    let checked = client
        .send("POST", &format!("/credentials/{id}/test"), json!({}))
        .await;
    assert_eq!(checked["status"], "failed");
    assert_eq!(checked.get("account"), None);
}
