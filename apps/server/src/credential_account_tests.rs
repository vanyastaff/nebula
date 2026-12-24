//! Whose account a credential is, at the services Nebula knows and on the wire.

use std::{
    collections::HashMap,
    future::Future,
    net::{IpAddr, Ipv4Addr},
    pin::Pin,
    sync::{Arc, Mutex},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use nebula_api::ports::credential_command::test_controller_from_service;
use nebula_core::{CredentialId, CredentialKey, UserId};
use nebula_credential::{
    AccountName, Acquisition, AuthStyle, CredentialActor, CredentialAuthenticationBinding,
    CredentialCommand, CredentialCommandResult, CredentialContext, CredentialController,
    CredentialControllerError, CredentialDisplay, CredentialHead, CredentialRegistry,
    InteractionRequest, OAuth2State, OAuth2Token, OAuth2Whoami, SecretString, TestFailureCode,
    error::CredentialError,
    resolve::{StaticResolveResult, TestResult, UserInput},
    runtime::{
        AccountRequest, AcquisitionTransport, AcquisitionTransportError, OAuthResponse,
        RefreshTransport, RefreshTransportError, TokenPostRequest,
    },
};
use nebula_metrics::MetricsRegistry;
use nebula_storage::credential::SqliteCredentialPersistence;
use nebula_storage_port::{CredentialOwner, Scope};
use serde_json::{Value, json};

use super::{
    CredentialLifecyclePolicy, CredentialRuntime, CredentialRuntimeParts, DEVELOPMENT_KEY_BASE64,
    compose_runtime_with, encryption, linked_credential_types, provision_owner_on_pool,
};
use crate::credential_adapters::transport_security_tests::TlsFixture;

/// A deployment with one user, whose providers are behind `transport`.
struct Deployment {
    runtime: CredentialRuntime,
    controller: CredentialController,
    actor: CredentialActor,
    scope: Scope,
}

impl Deployment {
    async fn new<T>(types: Arc<CredentialRegistry>, transport: Arc<T>) -> Self
    where
        T: RefreshTransport + AcquisitionTransport + 'static,
    {
        let pool = nebula_storage::sqlite::open_memory_deployment()
            .await
            .expect("in-memory deployment database");
        let store = SqliteCredentialPersistence::connect_pool(pool.clone())
            .await
            .expect("credential store on the deployment database");
        let runtime = compose_runtime_with(
            CredentialRuntimeParts {
                callback_url: Some("https://nebula.example/callback".to_owned()),
                ..CredentialRuntimeParts::sqlite(
                    types,
                    store,
                    encryption(DEVELOPMENT_KEY_BASE64),
                    Arc::new(MetricsRegistry::new()),
                )
            },
            transport,
            CredentialLifecyclePolicy::default(),
        )
        .expect("first-party runtime composes");
        let scope = Scope::new("ws_account", "org_account");
        provision_owner_on_pool(&pool, &CredentialOwner::from_scope(&scope)).await;
        Self {
            controller: test_controller_from_service(runtime.service()),
            runtime,
            actor: CredentialActor::user(UserId::new()),
            scope,
        }
    }

    async fn execute(
        &self,
        command: CredentialCommand,
    ) -> Result<CredentialCommandResult, CredentialControllerError> {
        self.controller
            .execute(&self.actor, &self.scope, command)
            .await
    }

    /// Sign in the way the browser does: start, and come back with a code.
    async fn sign_in(&self, key: &str, form: Value) -> CredentialHead {
        let credential_key: CredentialKey = key.parse().expect("a valid key");
        let binding = || {
            CredentialAuthenticationBinding::parse("A".repeat(43)).expect("a valid session binding")
        };
        let started = self
            .execute(CredentialCommand::Resolve {
                credential_key: credential_key.clone(),
                properties: form,
                authentication_binding: binding(),
            })
            .await;
        let Ok(CredentialCommandResult::Acquisition(Acquisition::Pending {
            token,
            interaction: InteractionRequest::Redirect { url },
        })) = started
        else {
            panic!("{key} waits for the browser, got {started:?}");
        };
        let url = url::Url::parse(&url).expect("an absolute URL");
        let state = url
            .query_pairs()
            .find_map(|(name, value)| (name == "state").then(|| value.into_owned()))
            .expect("a login has a state");
        let params = [("code", "code".to_owned()), ("state", state)];
        let finished = self
            .execute(CredentialCommand::ContinueResolve {
                credential_key,
                pending_token: token,
                user_input: UserInput::Callback {
                    params: params.map(|(name, value)| (name.to_owned(), value)).into(),
                },
                authentication_binding: binding(),
            })
            .await;
        match finished {
            Ok(CredentialCommandResult::Acquisition(Acquisition::Complete { head })) => head,
            other => panic!("{key} is signed in, got {other:?}"),
        }
    }

    async fn check(&self, head: &CredentialHead) -> TestResult {
        let credential_id: CredentialId = head.id.parse().expect("a stored id parses");
        match self
            .execute(CredentialCommand::Test { credential_id })
            .await
        {
            Ok(CredentialCommandResult::Tested(verdict)) => verdict,
            other => panic!("the check has a verdict, got {other:?}"),
        }
    }
}

/// The services, each with the answers its documentation shows.
#[derive(Default)]
struct Services {
    answers: Mutex<HashMap<String, String>>,
    asked: Mutex<Vec<String>>,
}

type Answer<'a, E> = Pin<Box<dyn Future<Output = Result<OAuthResponse, E>> + Send + 'a>>;

impl Services {
    fn answers(&self, request: &str, body: impl Into<String>) {
        self.answers
            .lock()
            .expect("no test panics with this lock")
            .insert(request.to_owned(), body.into());
    }

    fn answer(&self, request: String) -> OAuthResponse {
        let answers = self.answers.lock().expect("no test panics with this lock");
        let body = answers
            .get(&request)
            .unwrap_or_else(|| panic!("{request} is not a request of this service"));
        let answer =
            OAuthResponse::try_new(200, body.clone().into_bytes().into()).expect("a short answer");
        drop(answers);
        self.asked
            .lock()
            .expect("no test panics with this lock")
            .push(request);
        answer
    }

    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.asked.lock().expect("no test panics with this lock"))
    }
}

impl AcquisitionTransport for Services {
    fn post_token(&self, request: TokenPostRequest) -> Answer<'_, AcquisitionTransportError> {
        let answer = self.answer(format!("POST {}", request.endpoint().expose_url()));
        Box::pin(async move { Ok(answer) })
    }

    fn ask_account(&self, request: AccountRequest) -> Answer<'_, AcquisitionTransportError> {
        assert_eq!(request.access_token().expose_secret(), "token");
        let method = if request.posts() { "POST" } else { "GET" };
        let answer = self.answer(format!("{method} {}", request.endpoint().expose_url()));
        Box::pin(async move { Ok(answer) })
    }
}

impl RefreshTransport for Services {
    fn post_token(&self, _request: TokenPostRequest) -> Answer<'_, RefreshTransportError> {
        panic!("a new token needs no renewal");
    }
}

fn account(name: &str) -> Option<AccountName> {
    Some(AccountName::new(name).expect("a usable name"))
}

fn with_id_token(claims: &str) -> String {
    let claims = URL_SAFE_NO_PAD.encode(claims);
    json!({
        "access_token": "token",
        "token_type": "Bearer",
        "expires_in": 3599,
        "refresh_token": "refresh",
        "id_token": format!("e30.{claims}.c2ln"),
    })
    .to_string()
}

#[tokio::test]
async fn github_tells_the_login_when_asked() {
    let services = Arc::new(Services::default());
    let mut deployment = Deployment::new(linked_credential_types(), Arc::clone(&services)).await;
    services.answers(
        "POST https://github.com/login/oauth/access_token",
        r#"{"access_token":"token","scope":"repo,gist","token_type":"bearer"}"#,
    );
    services.answers(
        "GET https://api.github.com/user",
        r#"{"login":"octocat","id":1,"type":"User","name":"monalisa octocat"}"#,
    );

    let app = json!({"client_id": "app", "client_secret": "secret", "scopes": ["repo", "gist"]});
    let head = deployment.sign_in("github.oauth2", app).await;
    assert_eq!(head.account, account("octocat"));
    assert_eq!(
        services.asked(),
        [
            "POST https://github.com/login/oauth/access_token",
            "GET https://api.github.com/user"
        ]
    );
    let verdict = deployment.check(&head).await;
    assert_eq!(
        verdict,
        TestResult::Success {
            account: account("octocat")
        }
    );
    deployment.runtime.shutdown().await;
}

#[tokio::test]
async fn slack_tells_the_workspace_when_asked() {
    let services = Arc::new(Services::default());
    let mut deployment = Deployment::new(linked_credential_types(), Arc::clone(&services)).await;
    services.answers(
        "POST https://slack.com/api/oauth.v2.access",
        r#"{"ok":true,"access_token":"token","token_type":"bot","scope":"chat:write","bot_user_id":"U1","team":{"name":"Slack Softball Team","id":"T1"}}"#,
    );
    services.answers(
        "POST https://slack.com/api/auth.test",
        r#"{"ok":true,"url":"https://subarachnoid.slack.com/","team":"Subarachnoid Workspace","user":"grace","team_id":"T1","user_id":"W1"}"#,
    );

    let app = json!({"client_id": "1.2", "client_secret": "secret", "scopes": ["chat:write"]});
    let head = deployment.sign_in("slack.oauth2", app).await;
    assert_eq!(head.account, account("Subarachnoid Workspace"));

    services.answers(
        "POST https://slack.com/api/auth.test",
        r#"{"ok":false,"error":"token_revoked"}"#,
    );
    let verdict = deployment.check(&head).await;
    assert_eq!(
        verdict,
        TestResult::Failed {
            code: TestFailureCode::AuthenticationRejected
        }
    );
    deployment.runtime.shutdown().await;
}

#[tokio::test]
async fn google_and_microsoft_tell_the_address_with_the_login() {
    let services = Arc::new(Services::default());
    let mut deployment = Deployment::new(linked_credential_types(), Arc::clone(&services)).await;
    let google = "POST https://oauth2.googleapis.com/token";
    let microsoft = "POST https://login.microsoftonline.com/common/oauth2/v2.0/token";
    services.answers(
        google,
        with_id_token(r#"{"iss":"https://accounts.google.com","sub":"1","email":"ann@gmail.example","email_verified":true}"#),
    );
    services.answers(
        microsoft,
        with_id_token(r#"{"ver":"2.0","name":"Ann","preferred_username":"ann@contoso.example"}"#),
    );

    let app = json!({"client_id": "app", "client_secret": "secret", "scopes": ["scope"]});
    let head = deployment.sign_in("google.oauth2", app.clone()).await;
    assert_eq!(head.account, account("ann@gmail.example"));
    let head = deployment.sign_in("microsoft.oauth2", app).await;
    assert_eq!(head.account, account("ann@contoso.example"));
    assert_eq!(
        services.asked(),
        [google, microsoft],
        "nothing else is asked"
    );
    deployment.runtime.shutdown().await;
}

/// A type whose check goes where its form says. The scopes carry it there: they
/// are the only part of a token a type may fill freely.
struct Asked;

#[nebula_credential::credential(key = "asked.oauth2", name = "Asked")]
impl Asked {
    type Config = Value;
    type Scheme = OAuth2Token;
    type State = OAuth2State;

    fn project(state: &OAuth2State) -> OAuth2Token {
        state.token()
    }

    async fn resolve(
        form: &Value,
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<OAuth2State>, CredentialError> {
        let text = |name: &str| form[name].as_str().unwrap_or_default().to_owned();
        Ok(StaticResolveResult::Complete(OAuth2State {
            access_token: SecretString::new("wire-token"),
            token_type: "Bearer".to_owned(),
            refresh_token: None,
            expires_at: None,
            scopes: vec![text("method"), text("url")],
            client_id: SecretString::new("client"),
            client_secret: SecretString::new("secret"),
            token_url: text("url"),
            auth_style: AuthStyle::Header,
        }))
    }

    async fn test(
        token: &OAuth2Token,
        ctx: &CredentialContext,
    ) -> Result<TestResult, CredentialError> {
        let [method, url] = token.scopes.as_slice() else {
            return Err(CredentialError::InvalidInput);
        };
        let whoami = match method.as_str() {
            "GET" => OAuth2Whoami::get(url, "login"),
            _ => OAuth2Whoami::post(url, "login"),
        };
        whoami.test(token, ctx).await
    }
}

#[tokio::test]
async fn the_question_on_the_wire_has_the_token_and_names_the_client() {
    let fixture = TlsFixture::account().await;
    let transport = fixture.transport(vec![IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))]);
    let mut types = CredentialRegistry::new();
    types.register(&Asked).expect("the fixture is admitted");
    let mut deployment = Deployment::new(Arc::new(types), Arc::new(transport)).await;

    for method in ["GET", "POST"] {
        let created = deployment
            .execute(CredentialCommand::Create {
                credential_key: "asked.oauth2".parse().expect("a valid key"),
                properties: json!({"method": method, "url": fixture.endpoint()}),
                display: CredentialDisplay::default(),
            })
            .await;
        let Ok(CredentialCommandResult::Head(head)) = created else {
            panic!("the credential is stored, got {created:?}");
        };
        assert_eq!(
            deployment.check(&head).await,
            TestResult::Success {
                account: account("octocat")
            }
        );

        let request = String::from_utf8(fixture.last_request()).expect("a request without a body");
        let mut lines = request.lines();
        assert_eq!(
            lines.next(),
            Some(format!("{method} /token HTTP/1.1").as_str())
        );
        let headers: HashMap<_, _> = lines
            .filter_map(|line| line.split_once(": "))
            .map(|(name, value)| (name.to_ascii_lowercase(), value))
            .collect();
        assert_eq!(headers["authorization"], "Bearer wire-token");
        assert_eq!(headers["accept"], "application/json");
        assert_eq!(headers["user-agent"], "nebula");
        assert!(request.ends_with("\r\n\r\n"), "{method} has no body");
    }
    assert_eq!(fixture.request_count(), 2);
    deployment.runtime.shutdown().await;
}
