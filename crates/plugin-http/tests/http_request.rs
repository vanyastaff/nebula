//! The plugin against a local HTTP server: a row registered through its
//! factory, the action run through its own, as the engine does both.

use std::{
    any::Any,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use nebula_action::{
    ActionError, ActionHandle, ActionInput, ActionResult, testing::TestContextBuilder,
};
use nebula_core::{
    CoreError, CredentialId, CredentialKey, ResourceKey, Scope, ScopeLevel,
    accessor::ResourceAccessor, node_key,
};
use nebula_credential::{
    AllowedHosts, CredentialAvailability, CredentialAvailabilityObservation,
    CredentialAvailabilityObserver, CredentialGuard, CredentialGuardMetadata,
    CredentialObserveError, CredentialRefusalOutcome, ErasedCredentialGuard, IdentityPassword,
    OAuth2Token, SecretString, SecretToken, TenantScope,
};
use nebula_plugin::Plugin;
use nebula_plugin_http::{AddressPolicy, HttpPlugin};
use nebula_resource::{
    AcquireOptions, CredentialSlotInstall, Manager, ManagerConfig, RegisterRequest,
    ResourceActivatorRegistry, ResourceConfigInput, ResourceContext, SlotBinding,
    SlotDispatchOutcome, SlotIdentity,
};
use nebula_workflow::NodeDefinition;
use rstest::rstest;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{any, method, path},
};

/// A credential for one slot, already projected.
struct Bound {
    slot: &'static str,
    guard: ErasedCredentialGuard,
}

impl Bound {
    /// A built-in type has the name of its slot.
    fn new<S: zeroize::Zeroize + Send + Sync + 'static>(slot: &'static str, material: S) -> Self {
        Self::of_type(slot, slot, material)
    }

    fn of_type<S: zeroize::Zeroize + Send + Sync + 'static>(
        slot: &'static str,
        key: &str,
        material: S,
    ) -> Self {
        let key = CredentialKey::new(key).expect("credential key");
        Self {
            slot,
            guard: ErasedCredentialGuard::from_typed(
                CredentialGuard::new(material),
                CredentialGuardMetadata::new(CredentialId::new(), key, 1, 1)
                    .with_scope(TenantScope::new("org", "workspace")),
            ),
        }
    }

    fn token(slot: &'static str, value: &str) -> Self {
        Self::new(slot, SecretToken::new(SecretString::new(value)))
    }

    /// The same credential with a list of hosts it may be sent to.
    fn only_to<const N: usize>(self, hosts: [&str; N]) -> Self {
        let hosts = AllowedHosts::parse(hosts).expect("hosts");
        let metadata = self.guard.metadata().clone().with_allowed_hosts(hosts);
        let token = self.guard.into_typed::<SecretToken>().expect("a token");
        let token = SecretToken::new(SecretString::new(token.token().expose_secret()));
        Self {
            slot: self.slot,
            guard: ErasedCredentialGuard::from_typed(CredentialGuard::new(token), metadata),
        }
    }

    /// The account of a service that has a plugin.
    fn account(service: &'static str) -> Self {
        let token = OAuth2Token::new(SecretString::new(format!("{service}-token")));
        Self::of_type(service, &format!("{service}.oauth2"), token)
    }
}

fn plugin(addresses: AddressPolicy) -> HttpPlugin {
    HttpPlugin::try_new()
        .expect("plugin admits")
        .connecting_to(addresses)
}

/// One `http.api` row and the action over it.
struct Row {
    plugin: HttpPlugin,
    manager: Arc<Manager>,
    identity: SlotIdentity,
}

impl Row {
    async fn new(
        addresses: AddressPolicy,
        config: Value,
        bound: Vec<Bound>,
    ) -> Result<Self, String> {
        Self::on(Manager::new(), addresses, config, bound).await
    }

    async fn on(
        manager: Manager,
        addresses: AddressPolicy,
        config: Value,
        bound: Vec<Bound>,
    ) -> Result<Self, String> {
        let plugin = plugin(addresses);
        let manager = Arc::new(manager);
        let mut kinds = ResourceActivatorRegistry::new();
        for factory in plugin.resources() {
            kinds
                .insert(factory.key().as_str().to_owned(), factory)
                .expect("one kind");
        }
        let expressions = nebula_expression::ExpressionEngine::default();
        let (slot_bindings, slot_installs) = bound
            .into_iter()
            .map(|bound| {
                let binding = SlotBinding {
                    slot_name: bound.slot.to_owned(),
                    credential_key: bound.guard.metadata().credential_key().clone(),
                    credential_id: None,
                    credential_scope: None,
                };
                let install = CredentialSlotInstall {
                    slot_name: bound.slot.to_owned(),
                    guard: bound.guard,
                };
                (binding, install)
            })
            .unzip();
        let request = RegisterRequest {
            config: ResourceConfigInput::data(config),
            expr_engine: &expressions,
            slot_bindings,
            slot_installs,
            scope: ScopeLevel::Global,
            recovery_gate: None,
            topology: None,
            resilience_override: None,
            limit_key: None,
            row_id: None,
        };
        let registered = kinds
            .register("http.api", &manager, request)
            .await
            .map_err(|error| error.to_string())?;
        Ok(Self {
            plugin,
            manager,
            identity: registered.slot_identity,
        })
    }

    /// A row at `server`, free to connect to it.
    async fn at(server: &MockServer, bound: Vec<Bound>) -> Self {
        Self::new(AddressPolicy::Any, json!({"base_url": server.uri()}), bound)
            .await
            .expect("registers")
    }

    async fn send(&self, input: Value) -> Result<Value, ActionError> {
        let context = TestContextBuilder::new()
            .build()
            .with_resources(Arc::new(BoundRow {
                manager: Arc::clone(&self.manager),
                identity: self.identity.clone(),
            }));
        let node = NodeDefinition::new(node_key!("call"), "Call", "http", "request").expect("node");
        let factory = self.plugin.actions().remove(0);
        let handle = factory.instantiate(&node, &context).await?;
        let ActionHandle::Stateless(action) = handle else {
            panic!("http.request is stateless");
        };
        let prepared = action.prepare_input(ActionInput::Raw(input))?;
        match action.dispatch(prepared, &context).await? {
            ActionResult::Success { output } => Ok(output.into_value().expect("a value")),
            other => panic!("unexpected result: {other:?}"),
        }
    }
}

/// The row a node is bound to, found by the credentials it holds: the test
/// context of the action crate only finds a row without any.
struct BoundRow {
    manager: Arc<Manager>,
    identity: SlotIdentity,
}

impl ResourceAccessor for BoundRow {
    fn has(&self, key: &ResourceKey) -> bool {
        self.resource_handle_any(key).is_ok()
    }

    fn resource_handle_any(
        &self,
        key: &ResourceKey,
    ) -> Result<Box<dyn Any + Send + Sync>, CoreError> {
        let context = ResourceContext::minimal(Scope::default(), CancellationToken::new());
        self.manager
            .handle_any(key, &context, &AcquireOptions::default(), &self.identity)
            .map_err(|error| error.to_core_error())
    }
}

/// A server that gives every request `answer`.
async fn server(answer: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any()).respond_with(answer).mount(&server).await;
    server
}

async fn seen(server: &MockServer) -> Vec<Request> {
    server.received_requests().await.expect("recorded")
}

fn header<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request
        .headers
        .get(name)
        .map(|value| value.to_str().expect("text"))
}

#[tokio::test]
async fn an_answer_reaches_the_next_node_as_data() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/orders/42"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-request-id", "r-1")
                .set_body_json(json!({"id": 42})),
        )
        .mount(&server)
        .await;
    let row = Row::new(
        AddressPolicy::Any,
        json!({"base_url": format!("{}/v1", server.uri())}),
        vec![],
    )
    .await
    .expect("registers");

    let answer = row
        .send(json!({"path": "/orders/42", "query": [{"name": "expand", "value": "a b"}]}))
        .await
        .expect("answers");

    assert_eq!(answer["status"], 200);
    assert_eq!(answer["body"], json!({"id": 42}));
    assert_eq!(answer["body_format"], "json");
    assert_eq!(answer["headers"]["x-request-id"], "r-1");
    let request = &seen(&server).await[0];
    assert_eq!(request.url.query(), Some("expand=a+b"));
    assert_eq!(header(request, "user-agent"), Some("nebula"));
    assert_eq!(header(request, "authorization"), None);
}

#[rstest]
#[case::bearer(Bound::token("bearer_token", "t0k"), "authorization", "Bearer t0k")]
#[case::api_key(Bound::token("api_key", "k3y"), "x-service-key", "k3y")]
#[case::basic(
    Bound::new("basic_auth", IdentityPassword::new("ada", SecretString::new("pw"))),
    "authorization",
    "Basic YWRhOnB3"
)]
#[case::github(Bound::account("github"), "authorization", "Bearer github-token")]
#[case::google(Bound::account("google"), "authorization", "Bearer google-token")]
#[case::microsoft(Bound::account("microsoft"), "authorization", "Bearer microsoft-token")]
#[case::slack(Bound::account("slack"), "authorization", "Bearer slack-token")]
#[case::oauth2(
    Bound::new("oauth2", OAuth2Token::new(SecretString::new("0auth"))),
    "authorization",
    "Bearer 0auth"
)]
#[tokio::test]
async fn the_bound_credential_signs_the_request(
    #[case] bound: Bound,
    #[case] name: &str,
    #[case] value: &str,
) {
    let server = server(ResponseTemplate::new(204)).await;
    let row = Row::new(
        AddressPolicy::Any,
        json!({"base_url": server.uri(), "api_key_header": "X-Service-Key"}),
        vec![bound],
    )
    .await
    .expect("registers");

    let answer = row.send(json!({"path": "/"})).await.expect("answers");

    assert_eq!(
        (&answer["status"], &answer["body"]),
        (&json!(204), &Value::Null)
    );
    assert_eq!(header(&seen(&server).await[0], name), Some(value));
}

#[tokio::test]
async fn a_row_takes_one_credential() {
    let two = vec![
        Bound::token("bearer_token", "t"),
        Bound::token("api_key", "k"),
    ];
    let config = json!({"base_url": "https://api.example.com"});

    let refused = Row::new(AddressPolicy::PublicOnly, config, two).await;

    let error = refused.err().expect("refused");
    assert!(error.contains("takes one credential"), "{error}");
}

#[tokio::test]
async fn a_credential_with_a_list_goes_only_to_its_hosts() {
    let server = server(ResponseTemplate::new(200)).await;
    let config = json!({"base_url": server.uri()});
    let token = || Bound::token("bearer_token", "t");

    let elsewhere = vec![token().only_to(["api.example.com"])];
    let refused = Row::new(AddressPolicy::Any, config.clone(), elsewhere).await;
    let error = refused.err().expect("the row sends it to another host");
    assert!(error.contains("credential"), "{error}");
    assert!(!error.contains("api.example.com"), "{error}");

    let here = vec![token().only_to(["api.example.com", "127.0.0.1"])];
    let row = Row::new(AddressPolicy::Any, config, here)
        .await
        .expect("the host is on the list");
    row.send(json!({"path": "/"})).await.expect("answers");
    assert_eq!(
        header(&seen(&server).await[0], "authorization"),
        Some("Bearer t")
    );
}

#[tokio::test]
async fn a_revoked_credential_never_leaves_an_anonymous_request() {
    let server = server(ResponseTemplate::new(200)).await;
    let row = Row::at(&server, vec![Bound::token("bearer_token", "t")]).await;
    row.send(json!({"path": "/"})).await.expect("answers");

    let key = nebula_core::resource_key!("http.api");
    let revoked = row
        .manager
        .revoke_slot_for_identity(&key, ScopeLevel::Global, "bearer_token", &row.identity)
        .await
        .expect("revokes");
    std::assert_matches!(revoked, SlotDispatchOutcome::Completed { .. });

    row.send(json!({"path": "/"})).await.expect_err("refused");
    assert_eq!(seen(&server).await.len(), 1);
}

#[rstest]
#[case::json(json!({"mode": "json", "value": {"json": {"a": [1, null]}}}), "application/json", r#"{"a":[1,null]}"#)]
#[case::form(
    json!({"mode": "form", "value": {"fields": [
        {"name": "to", "value": "a&b"}, {"name": "to", "value": "c d"}
    ]}}),
    "application/x-www-form-urlencoded",
    "to=a%26b&to=c+d"
)]
#[case::text(json!({"mode": "text", "value": {"text": "<a/>", "content_type": "application/xml"}}), "application/xml", "<a/>")]
#[case::plain_text(json!({"mode": "text", "value": {"text": "é"}}), "text/plain; charset=utf-8", "é")]
#[tokio::test]
async fn a_body_is_sent_with_its_type(
    #[case] body: Value,
    #[case] content_type: &str,
    #[case] sent: &str,
) {
    let server = server(ResponseTemplate::new(200)).await;
    let row = Row::at(&server, vec![]).await;

    row.send(json!({"method": "POST", "path": "/", "body": body}))
        .await
        .expect("answers");

    let request = &seen(&server).await[0];
    assert_eq!(header(request, "content-type"), Some(content_type));
    assert_eq!(String::from_utf8_lossy(&request.body), sent);
}

#[tokio::test]
async fn a_header_of_the_node_wins_over_the_type_of_the_body() {
    let server = server(ResponseTemplate::new(200)).await;
    let row = Row::at(&server, vec![]).await;

    row.send(json!({
        "method": "PATCH",
        "path": "/",
        "headers": [{"name": "Content-Type", "value": "application/merge-patch+json"}],
        "body": {"mode": "json", "value": {"json": {}}},
    }))
    .await
    .expect("answers");

    let request = &seen(&server).await[0];
    assert_eq!(request.method.as_str(), "PATCH");
    assert_eq!(
        header(request, "content-type"),
        Some("application/merge-patch+json")
    );
}

#[tokio::test]
async fn a_refusal_fails_the_node_unless_it_is_asked_for() {
    let server = server(ResponseTemplate::new(404).set_body_json(json!({"why": "gone"}))).await;
    let row = Row::at(&server, vec![]).await;

    let error = row.send(json!({"path": "/x"})).await.expect_err("404");
    assert!(error.is_fatal(), "{error}");
    let answer = row
        .send(json!({"path": "/x", "accept_rejections": true}))
        .await
        .expect("answers");

    assert_eq!(answer["status"], 404);
    assert_eq!(answer["body"], json!({"why": "gone"}));
    assert_eq!(seen(&server).await.len(), 2, "neither was repeated");
}

/// The credentials' side of a deployment: every credential can be used, and a
/// refused one is answered with `outcome`.
struct Credentials {
    outcome: CredentialRefusalOutcome,
    refused: Mutex<Vec<(String, u64)>>,
}

type Answer<'a, T> = Pin<Box<dyn Future<Output = Result<T, CredentialObserveError>> + Send + 'a>>;

impl CredentialAvailabilityObserver for Credentials {
    fn observe_availability<'a>(
        &'a self,
        _scope: &'a TenantScope,
        _credential_id: CredentialId,
        _expected_key: CredentialKey,
        _cancel: CancellationToken,
    ) -> Answer<'a, CredentialAvailabilityObservation> {
        let usable =
            CredentialAvailabilityObservation::new(1, 1, CredentialAvailability::Available);
        Box::pin(std::future::ready(Ok(usable)))
    }

    fn report_refusal<'a>(
        &'a self,
        _scope: &'a TenantScope,
        _credential_id: CredentialId,
        expected_key: CredentialKey,
        material_epoch: u64,
        _cancel: CancellationToken,
    ) -> Answer<'a, CredentialRefusalOutcome> {
        self.refused
            .lock()
            .expect("not poisoned")
            .push((expected_key.to_string(), material_epoch));
        Box::pin(std::future::ready(Ok(self.outcome)))
    }
}

/// A `401` is about the credential, a `403` about what it may do.
#[rstest]
#[case::renewed(
    401,
    CredentialRefusalOutcome::Refreshing,
    Some(Duration::from_secs(40))
)]
#[case::replaced(401, CredentialRefusalOutcome::Replaced, Some(Duration::from_secs(1)))]
#[case::not_renewable(401, CredentialRefusalOutcome::Kept, None)]
#[case::forbidden(403, CredentialRefusalOutcome::Refreshing, None)]
#[tokio::test]
async fn a_refused_credential_is_reported_and_the_node_waits_for_a_new_one(
    #[case] status: u16,
    #[case] outcome: CredentialRefusalOutcome,
    #[case] waits: Option<Duration>,
    #[values("GET", "POST")] method: &str,
) {
    let server = server(ResponseTemplate::new(status)).await;
    let credentials = Arc::new(Credentials {
        outcome,
        refused: Mutex::default(),
    });
    let observer = Arc::clone(&credentials) as Arc<dyn CredentialAvailabilityObserver>;
    let row = Row::on(
        Manager::with_config(ManagerConfig::default().with_credential_observer(observer)),
        AddressPolicy::Any,
        json!({"base_url": server.uri()}),
        vec![Bound::account("github")],
    )
    .await
    .expect("registers");
    let reported = || credentials.refused.lock().expect("not poisoned").clone();

    let error = row
        .send(json!({"path": "/x", "method": method}))
        .await
        .expect_err("refused");
    assert_eq!(error.is_retryable(), waits.is_some(), "{error}");
    assert_eq!(error.backoff_hint(), waits);
    let expected = if status == 401 {
        vec![("github.oauth2".to_owned(), 1)]
    } else {
        vec![]
    };
    assert_eq!(reported(), expected);
    assert_eq!(seen(&server).await.len(), 1, "not repeated in the node");

    // Taken as an answer, it is the workflow's to deal with.
    let answer = row
        .send(json!({"path": "/x", "method": method, "accept_rejections": true}))
        .await
        .expect("answers");
    assert_eq!(answer["status"], status);
    assert_eq!(reported(), expected);
}

/// A `500` says nothing about whether the provider acted.
#[rstest]
#[case::read(json!({"method": "GET"}), 3)]
#[case::one_attempt(json!({"method": "GET", "max_attempts": 1}), 1)]
#[case::replace(json!({"method": "PUT"}), 3)]
#[case::write(json!({"method": "POST"}), 1)]
#[case::write_with_a_key(json!({"method": "POST", "idempotency_key": "order-42"}), 3)]
#[tokio::test]
async fn only_a_request_safe_to_repeat_is_repeated(
    #[case] mut input: Value,
    #[case] requests: usize,
) {
    let server = server(ResponseTemplate::new(500)).await;
    let row = Row::at(&server, vec![]).await;
    input["path"] = json!("/");
    let keyed = input.get("idempotency_key").is_some();

    row.send(input).await.expect_err("500");

    let seen = seen(&server).await;
    assert_eq!(seen.len(), requests);
    let keys: Vec<_> = seen
        .iter()
        .map(|request| header(request, "idempotency-key"))
        .collect();
    assert!(
        keys.iter()
            .all(|key| *key == keys[0] && key.is_some() == keyed)
    );
}

#[tokio::test]
async fn an_idempotency_key_is_the_same_in_every_run() {
    let server = server(ResponseTemplate::new(200)).await;
    let row = Row::at(&server, vec![]).await;
    for key in ["order-42", "order-42", "order-43"] {
        row.send(json!({"method": "POST", "path": "/", "idempotency_key": key}))
            .await
            .expect("answers");
    }

    let seen = seen(&server).await;
    let keys: Vec<_> = seen
        .iter()
        .map(|request| header(request, "idempotency-key").expect("keyed"))
        .collect();
    assert_eq!(keys[0], keys[1]);
    assert_ne!(keys[0], keys[2]);
}

#[rstest]
#[case::credential(json!({"path": "/", "headers": [{"name": "Authorization", "value": "s3cret"}]}))]
#[case::cookie(json!({"path": "/", "headers": [{"name": "cookie", "value": "s3cret"}]}))]
#[case::host(json!({"path": "/", "headers": [{"name": "Host", "value": "s3cret"}]}))]
#[case::length(json!({"path": "/", "headers": [{"name": "content-length", "value": "0"}]}))]
#[case::proxy(json!({"path": "/", "headers": [{"name": "Proxy-Connection", "value": "s3cret"}]}))]
#[case::other_origin(json!({"path": "//s3cret.example/"}))]
#[case::out_of_the_prefix(json!({"path": "/../s3cret"}))]
#[case::key_on_a_read(json!({"path": "/", "idempotency_key": "s3cret"}))]
#[case::no_attempts(json!({"path": "/", "max_attempts": 0}))]
#[case::too_many_attempts(json!({"path": "/", "max_attempts": 11}))]
#[case::unknown_field(json!({"path": "/", "url": "s3cret"}))]
#[tokio::test]
async fn a_request_that_breaks_the_rules_is_not_sent(#[case] input: Value) {
    let server = server(ResponseTemplate::new(200)).await;
    let row = Row::at(&server, vec![]).await;

    let error = row.send(input).await.expect_err("refused");

    assert!(error.is_fatal(), "{error}");
    assert!(
        !format!("{error} {error:?}").contains("s3cret"),
        "{error:?}"
    );
    assert!(seen(&server).await.is_empty());
}

#[tokio::test]
async fn a_row_does_not_reach_the_workers_own_network_by_default() {
    let server = server(ResponseTemplate::new(200)).await;
    let row = Row::new(
        AddressPolicy::PublicOnly,
        json!({"base_url": server.uri()}),
        vec![],
    )
    .await
    .expect("registers");

    let error = row.send(json!({"path": "/"})).await.expect_err("refused");

    assert!(error.is_fatal(), "{error}");
    assert!(seen(&server).await.is_empty());
    let default = format!("{:?}", HttpPlugin::try_new().expect("admits"));
    assert!(default.contains("PublicOnly"), "{default}");
}

#[rstest]
#[case::minimal(json!({"base_url": "https://api.example.com"}), true)]
#[case::plain_http(json!({"base_url": "http://api.example.com"}), false)]
#[case::no_url(json!({}), false)]
#[case::bad_header(json!({"base_url": "https://a.example", "api_key_header": "a b"}), false)]
#[case::framing_header(json!({"base_url": "https://a.example", "api_key_header": "Host"}), false)]
#[case::no_time(json!({"base_url": "https://a.example", "request_timeout_ms": 0}), false)]
#[case::unknown_field(json!({"base_url": "https://a.example", "token": "t"}), false)]
fn a_config_is_checked_when_it_is_saved(#[case] config: Value, #[case] valid: bool) {
    let factory = plugin(AddressPolicy::PublicOnly).resources().remove(0);
    assert_eq!(factory.validate(config).is_ok(), valid);
}
