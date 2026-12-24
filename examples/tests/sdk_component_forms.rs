//! Authored action, resource and credential types read back as forms, and the
//! stored settings a resource form edits.
//!
//! The types below are declared the way an integration author declares them and
//! are served by the real API router, so this covers the whole path from a
//! derive attribute to the document an editor draws. It lives in the examples
//! member because `nebula-api` itself must not depend on `nebula-resource`.

use std::sync::Arc;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use nebula_api::{
    ApiConfig, AppState, app,
    error::ApiError,
    ports::{
        credential_command::test_gateway_from_service,
        credential_schema_registry::try_default_registry_port,
        credential_service_factory::with_memory_store,
    },
    state::{OrgResolver, WorkspaceResolver},
};
use nebula_core::{CredentialId, OrgId, WorkspaceId};
use nebula_credential::{ApiKeyCredential, BasicAuthCredential, CredentialService};
use nebula_engine::{
    ActionRegistry, FormSources, ResourceFactory,
    resource::{KindActivator, ResourceActivatorRegistry},
};
use nebula_resource::{CredentialSlot, Resource, prelude::*, topology::pooled::PoolProvider};
use nebula_sdk::{
    prelude::{
        AuthoredValue, FieldSource, LoaderContext, LoaderResult, OptionSource, Property, Schema,
        SecretString, SelectOption, SourceField, ValidationError, WithCredential,
    },
    simple_action,
};
use nebula_storage::{
    credential::EnvKeyProvider,
    inmem::{
        InMemoryControlQueue, InMemoryExecutionStore, InMemoryJournalReader,
        InMemoryNodeResultStore, InMemoryResourceStore, InMemoryStartAcceptanceStore,
        InMemoryTurnHandoff, InMemoryWorkflowStore, InMemoryWorkflowVersionStore,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct Retry {
    #[property(display(label = "Strategy"))]
    strategy: String,
    #[property(
        display(label = "Delay, ms", visible_when(eq(field(strategy), "fixed"))),
        input(required_when(eq(field(strategy), "fixed"))),
        validate(range(1..=60000))
    )]
    delay_ms: Option<u32>,
}

/// Lists what exists behind the address that the form holds.
struct Known;

impl OptionSource for Known {
    type Access = ();
    const KEY: &'static str = "example.known";

    async fn load(context: LoaderContext) -> Result<LoaderResult<SelectOption>, ValidationError> {
        let place = ["endpoint", "message"]
            .into_iter()
            .find_map(|name| context.values.get(name).and_then(AuthoredValue::as_str))
            .unwrap_or("nowhere");
        Ok(vec![SelectOption::new("main", format!("main of {place}"))].into())
    }
}

/// Lists what the account of the form may read.
struct Readable;

impl OptionSource for Readable {
    type Access = WithCredential<ApiKeyCredential>;
    const KEY: &'static str = "example.readable";

    async fn load(
        context: LoaderContext<Self::Access>,
    ) -> Result<LoaderResult<SelectOption>, ValidationError> {
        let key = context.access.token().expose_secret();
        let account = key.rsplit('-').next().unwrap_or("nobody");
        Ok(vec![SelectOption::new("logs", format!("logs of {account}"))].into())
    }
}

/// Names the placeholders of the text that the form holds.
struct Placeholders;

impl FieldSource for Placeholders {
    type Access = ();
    const KEY: &'static str = "example.placeholders";

    async fn load(context: LoaderContext) -> Result<Vec<SourceField>, ValidationError> {
        let text = ["endpoint", "message"]
            .into_iter()
            .find_map(|name| context.values.get(name).and_then(AuthoredValue::as_str))
            .unwrap_or_default();
        Ok(text
            .split('{')
            .skip(1)
            .filter_map(|rest| rest.split_once('}'))
            .map(|(name, _)| SourceField::new(name, |key| Property::string(key).required()))
            .collect())
    }
}

#[derive(Debug, Clone, Deserialize, Schema)]
struct SearchConfig {
    #[property(display(label = "Endpoint", group = "Connection"), validate(url))]
    endpoint: String,
    #[property(options(source = Known, depends_on(endpoint)))]
    index: String,
    #[property(options(source = Readable))]
    collection: Option<String>,
    #[property(fields(source = Placeholders, depends_on(endpoint)))]
    variables: Option<serde_json::Map<String, Value>>,
    #[property(display(label = "Retry"))]
    retry: Retry,
    /// Plain text in [`FirstSearchConfig`].
    #[property(input(secret))]
    legacy_token: Option<SecretString>,
}

impl ResourceConfig for SearchConfig {
    fn fingerprint(&self) -> u64 {
        nebula_resource::ConfigFingerprint::new()
            .field("endpoint", &self.endpoint)
            .field("index", &self.index)
            .field("collection", &self.collection.is_some())
            .field("variables", &json!(self.variables).to_string())
            .field("strategy", &self.retry.strategy)
            .field("legacy_token", &self.legacy_token.is_some())
            .finish()
    }
}

/// Signs in with a key or with a login.
#[derive(Resource)]
struct Search {
    #[credential(key = "key", purpose = "API key", optional)]
    key: CredentialSlot<ApiKeyCredential>,
    #[credential(key = "login", optional)]
    login: CredentialSlot<BasicAuthCredential>,
}

impl Component for Search {
    type Kind = kind::Resource;
    type Config = SearchConfig;

    const KEY: &'static str = "example.search";

    fn metadata() -> Metadata {
        Metadata::new(nebula_resource::metadata_name!("Search"), "Search cluster")
    }
}

#[async_trait::async_trait]
impl Provider for Search {
    type Instance = ();
    type Topology = Pooled<Self>;

    async fn create(&self, _: &SearchConfig, _: &ResourceContext) -> Result<(), Error> {
        Ok(())
    }
}

impl PoolProvider for Search {}

/// The settings of [`Search`] before it had credentials.
#[derive(Debug, Clone, Deserialize, Schema)]
struct FirstSearchConfig {
    endpoint: String,
    legacy_token: String,
    api_key: String,
    retry: String,
}

impl ResourceConfig for FirstSearchConfig {
    fn fingerprint(&self) -> u64 {
        nebula_resource::ConfigFingerprint::new()
            .field("endpoint", &self.endpoint)
            .field("legacy_token", &self.legacy_token)
            .field("api_key", &self.api_key)
            .field("retry", &self.retry)
            .finish()
    }
}

#[derive(Clone)]
struct FirstSearch;

impl Component for FirstSearch {
    type Kind = kind::Resource;
    type Config = FirstSearchConfig;

    const KEY: &'static str = Search::KEY;

    fn metadata() -> Metadata {
        Search::metadata()
    }
}

#[async_trait::async_trait]
impl Provider for FirstSearch {
    type Instance = ();
    type Topology = Pooled<Self>;

    async fn create(&self, _: &FirstSearchConfig, _: &ResourceContext) -> Result<(), Error> {
        Ok(())
    }
}

nebula_resource::no_credential_slots!(FirstSearch);

impl nebula_core::DeclaresDependencies for FirstSearch {}

impl PoolProvider for FirstSearch {}

#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
#[serde(tag = "mode", content = "value", rename_all = "snake_case")]
pub enum Recipient {
    #[property(display(label = "Everyone"))]
    Everyone,
    #[property(display(label = "One channel"))]
    Channel {
        #[property(display(label = "Channel"), validate(non_empty))]
        name: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct NotifyInput {
    #[property(display(label = "Message", widget = textarea), validate(non_empty))]
    message: String,
    #[property(display(label = "Recipient"))]
    recipient: Recipient,
    #[property(options(source = Known, depends_on(message)))]
    template: Option<String>,
    #[property(fields(source = Placeholders, depends_on(message)))]
    placeholders: Option<serde_json::Map<String, Value>>,
    retry: Retry,
}

simple_action! {
    name: Notify,
    key: "example.notify",
    input: NotifyInput,
    output: Value,
    async fn execute(&self, input, _ctx) {
        Ok(nebula_action::ActionResult::success(json!({"sent": input.message})))
    }
}

const ORG: &str = "org_00000000000000000000000001";
const WORKSPACE: &str = "ws_00000000000000000000000001";

/// One tenant with one workspace.
struct Tenant;

#[async_trait::async_trait]
impl OrgResolver for Tenant {
    async fn resolve_by_slug(&self, _slug: &str) -> Result<OrgId, ApiError> {
        Ok(ORG.parse().unwrap())
    }
}

#[async_trait::async_trait]
impl WorkspaceResolver for Tenant {
    async fn resolve_by_slug(&self, _org: OrgId, _slug: &str) -> Result<WorkspaceId, ApiError> {
        Ok(WORKSPACE.parse().unwrap())
    }

    async fn resolve_by_id(&self, _org: OrgId, id: WorkspaceId) -> Result<WorkspaceId, ApiError> {
        Ok(id)
    }
}

/// A server with one version of the resource kind and the rows it stored.
struct Installed {
    kind: Arc<dyn ResourceFactory>,
    stored: InMemoryResourceStore,
    credentials: Option<Arc<CredentialService>>,
}

impl Installed {
    fn today(stored: &InMemoryResourceStore) -> Self {
        Self {
            kind: Arc::new(
                KindActivator::configurable(|| Search {
                    key: CredentialSlot::<ApiKeyCredential>::empty(),
                    login: CredentialSlot::<BasicAuthCredential>::empty(),
                })
                .with_one_credential(),
            ),
            stored: stored.clone(),
            credentials: None,
        }
    }

    fn first_version(stored: &InMemoryResourceStore) -> Self {
        Self {
            kind: Arc::new(KindActivator::configurable(|| FirstSearch)),
            stored: stored.clone(),
            credentials: None,
        }
    }
}

fn router(config: &ApiConfig, installed: &Installed) -> Router {
    let executions = InMemoryExecutionStore::new();
    let versions = InMemoryWorkflowVersionStore::new();
    let workflows = InMemoryWorkflowStore::new_with_versions(&versions, &executions);

    let mut resources = ResourceActivatorRegistry::new();
    resources
        .insert(Search::KEY, Arc::clone(&installed.kind))
        .expect("resource definition is admitted");
    let actions = ActionRegistry::new();
    actions
        .register_stateless_instance(Notify)
        .expect("action definition is admitted");

    let state = AppState::new(
        Arc::new(workflows),
        Arc::new(versions),
        Arc::new(executions.clone()),
        Arc::new(InMemoryNodeResultStore::new()),
        Arc::new(InMemoryJournalReader::new(&executions)),
        Arc::new(InMemoryControlQueue::new(&executions)),
        Arc::new(InMemoryStartAcceptanceStore::new(&executions)),
        Arc::new(InMemoryTurnHandoff::new(&executions)),
        Arc::new(InMemoryStartAcceptanceStore::new(&executions)),
        config.jwt_secret.clone(),
    )
    .with_org_resolver(Arc::new(Tenant))
    .with_workspace_resolver(Arc::new(Tenant))
    .with_insecure_tenant_rbac_bypass_for_tests()
    .with_resource_registrars(Arc::new(resources))
    .with_resource_store(Arc::new(installed.stored.clone()))
    .with_action_registry(Arc::new(actions))
    .with_credential_schema(try_default_registry_port().expect("first-party credential catalog"));
    let state = match &installed.credentials {
        Some(service) => state
            .with_form_sources(FormSources::default().with_credentials(Arc::clone(service) as _))
            .with_credential_gateway(test_gateway_from_service(Arc::clone(service))),
        None => state,
    };
    app::build_app(state, config)
}

async fn get(path: &str) -> Value {
    call(Request::get(format!("/api/v1{path}")), Body::empty()).await
}

/// Ask for the `options` or the `fields` of a form field, as an editor does.
async fn load(what: &str, component: &str, field: &str, values: Value) -> Value {
    let request = editor_post(&format!("/{component}/{what}"));
    let body = json!({"field": field, "values": values});
    call(request, Body::from(body.to_string())).await[what].take()
}

fn editor_post(path: &str) -> axum::http::request::Builder {
    Request::post(format!("/api/v1/orgs/{ORG}/workspaces/{WORKSPACE}{path}"))
        .header("content-type", "application/json")
        .header("x-csrf-token", "token")
        .header("cookie", "__Host-nebula-csrf=token")
}

async fn call(request: axum::http::request::Builder, body: Body) -> Value {
    let (status, answer) = send(
        &Installed::today(&InMemoryResourceStore::new()),
        request,
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    answer
}

/// Ask for a resource of the workspace, or change it, as an editor does.
async fn resources(
    installed: &Installed,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(format!(
            "/api/v1/orgs/{ORG}/workspaces/{WORKSPACE}/resources{path}"
        ))
        .header("content-type", "application/json")
        .header("x-csrf-token", "token")
        .header("cookie", "__Host-nebula-csrf=token");
    let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
    send(installed, request, body).await
}

async fn send(
    installed: &Installed,
    request: axum::http::request::Builder,
    body: Body,
) -> (StatusCode, Value) {
    let config = ApiConfig::for_test();
    let now = chrono::Utc::now().timestamp().unsigned_abs();
    let token = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &nebula_api::middleware::auth::Claims {
            sub: nebula_core::UserId::new().to_string(),
            iat: now,
            exp: now + 3_600,
        },
        &jsonwebtoken::EncodingKey::from_secret(config.jwt_secret.as_bytes()).unwrap(),
    )
    .unwrap();
    let response = router(&config, installed)
        .oneshot(
            request
                .header("authorization", format!("Bearer {token}"))
                .body(body)
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

fn field<'a>(fields: &'a Value, key: &str) -> &'a Value {
    fields
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["key"] == key)
        .unwrap_or_else(|| panic!("field `{key}`"))
}

fn assert_retry_condition(retry: &Value) {
    let delay = field(&retry["input"]["fields"], "delay_ms");
    let fixed = json!({"when": {"op": "eq", "path": "/retry/strategy", "value": "fixed"}});
    assert_eq!(delay["visible"], fixed);
    assert_eq!(delay["required"], fixed);
    assert_eq!(delay["constraints"], json!({"min": 1, "max": 60_000}));
}

#[tokio::test]
async fn a_resource_type_serves_its_config_and_topology_forms() {
    let listed = get("/resource-types").await;
    assert_eq!(
        listed,
        json!({"types": [{"key": "example.search", "name": "Search", "description": "Search cluster", "version": "1.0.0"}]})
    );

    let detail = get("/resource-types/example.search/form").await;
    let fields = &detail["form"]["root"]["fields"];
    let endpoint = field(fields, "endpoint");
    assert_eq!(endpoint["group"], "Connection");
    assert_eq!(endpoint["constraints"], json!({"format": "url"}));
    assert_eq!(
        endpoint["expression"], "forbidden",
        "configs are literal data"
    );
    assert_retry_condition(field(fields, "retry"));
    let index = &field(fields, "index")["input"];
    assert_eq!(
        index["source"],
        json!({"loader": "example.known", "depends_on": ["/endpoint"]})
    );
    assert_eq!(index["allow_custom"], true, "the options are suggestions");
    assert_eq!(detail["topology_form"]["root"]["kind"], "fields");
}

#[tokio::test]
async fn an_action_serves_its_input_form() {
    let detail = get("/actions/example.notify/form").await;
    let fields = &detail["form"]["root"]["fields"];
    assert_eq!(
        field(fields, "message")["input"],
        json!({"type": "string", "hint": "text", "widget": "multiline"})
    );
    assert_retry_condition(field(fields, "retry"));

    let recipient = field(fields, "recipient");
    assert_eq!(recipient["label"], "Recipient");
    assert_eq!(recipient["input"]["type"], "mode");
    let [everyone, channel] = recipient["input"]["variants"]
        .as_array()
        .unwrap()
        .as_slice()
    else {
        panic!("two variants");
    };
    assert_eq!(*everyone, json!({"key": "everyone", "label": "Everyone"}));
    assert_eq!(channel["label"], "One channel");
    let name = field(&channel["payload"]["input"]["fields"], "name");
    assert_eq!(name["required"], "always");
}

#[tokio::test]
async fn a_form_loads_the_options_of_its_fields() {
    let indexes = load(
        "options",
        "resource-types/example.search",
        "/index",
        json!({"endpoint": "https://search.example"}),
    )
    .await;
    assert_eq!(
        indexes,
        json!([{"value": "main", "label": "main of https://search.example", "disabled": false}])
    );

    let templates = load(
        "options",
        "actions/example.notify",
        "/template",
        json!({"message": "hi"}),
    )
    .await;
    assert_eq!(templates[0]["label"], "main of hi");
}

#[tokio::test]
async fn a_form_loads_the_fields_of_its_records() {
    let variables = load(
        "fields",
        "resource-types/example.search",
        "/variables",
        json!({"endpoint": "https://{Region 1}.example"}),
    )
    .await;
    assert_eq!(variables[0]["key"], "Region 1");
    assert_eq!(variables[0]["expression"], "forbidden");

    let placeholders = load(
        "fields",
        "actions/example.notify",
        "/placeholders",
        json!({"message": "Hi {name}"}),
    )
    .await;
    assert_eq!(placeholders[0]["key"], "name");
    assert_eq!(placeholders[0]["expression"], "allowed");
}

#[tokio::test]
async fn every_first_party_credential_serves_its_form() {
    let listed = get("/credentials/types").await;
    let types = listed["types"].as_array().unwrap();
    assert!(!types.is_empty());
    for entry in types {
        let key = entry["key"].as_str().unwrap();
        let served = get(&format!("/credentials/types/{key}/form")).await;
        assert_eq!(served["form"]["version"], 2, "{key}");
        assert!(
            !served["form"]
                .to_string()
                .contains(r#""expression":"allowed""#),
            "{key} offers an expression credentials never evaluate",
        );
    }
    let api_key = get("/credentials/types/api_key/form").await;
    let secret = field(&api_key["form"]["root"]["fields"], "api_key");
    assert_eq!(secret["input"]["type"], "secret");

    // One of several grants: the editor offers a choice, then its fields.
    let oauth2 = get("/credentials/types/oauth2/form").await;
    assert_eq!(oauth2["form"]["root"]["kind"], "choice");
}

/// The editor sends the id of the credential, and the server lists with its key.
#[tokio::test]
async fn a_form_lists_what_its_credential_may_read() {
    let key = EnvKeyProvider::from_base64("QkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkI=").unwrap();
    let installed = Installed {
        credentials: Some(with_memory_store(Arc::new(key)).await.unwrap()),
        ..Installed::today(&InMemoryResourceStore::new())
    };
    let body = json!({
        "credential_key": "api_key",
        "name": "Search key",
        "data": {"api_key": "sk-live-team"},
    });
    let request = editor_post("/credentials");
    let (status, stored) = send(&installed, request, Body::from(body.to_string())).await;
    assert_eq!(status, StatusCode::OK, "{stored}");

    for (slot, expected) in [("key", StatusCode::OK), ("login", StatusCode::BAD_REQUEST)] {
        let body = json!({"field": "/collection", "credential_bindings": {slot: stored["id"]}});
        let request = editor_post("/resource-types/example.search/options");
        let (status, answer) = send(&installed, request, Body::from(body.to_string())).await;
        assert_eq!(status, expected, "{answer}");
        if status == StatusCode::OK {
            assert_eq!(answer["options"][0]["label"], "logs of team");
        }
        assert!(!answer.to_string().contains("sk-live"), "{answer}");
    }
}

/// What an editor needs to offer credentials: which slots there are, what goes
/// into each, and that they are alternatives.
#[tokio::test]
async fn a_resource_type_names_the_credentials_it_takes() {
    let taken = get("/resource-types/example.search/credential-slots").await;
    assert_eq!(
        taken,
        json!({
            "slots": [
                {"name": "key", "credential_key": "api_key", "required": false, "purpose": "API key"},
                {"name": "login", "credential_key": "basic_auth", "required": false},
            ],
            "at_most_one": true,
        })
    );

    let mut bindings = serde_json::Map::new();
    for (slot, expected) in taken["slots"]
        .as_array()
        .unwrap()
        .iter()
        .zip([StatusCode::CREATED, StatusCode::UNPROCESSABLE_ENTITY])
    {
        let credential_key = slot["credential_key"].as_str().unwrap();
        let credential_type = get(&format!("/credentials/types/{credential_key}")).await;
        assert_eq!(credential_type["key"], credential_key);

        let name = slot["name"].as_str().unwrap().to_owned();
        bindings.insert(name, json!(CredentialId::new().to_string()));
        let resource = json!({
            "slug": "search",
            "display_name": "Search",
            "kind": "example.search",
            "config": {
                "endpoint": "https://search.example",
                "index": "main",
                "retry": {"strategy": "none"},
            },
            "credential_bindings": bindings,
        });
        let installed = Installed::today(&InMemoryResourceStore::new());
        let (status, answer) = resources(&installed, "POST", "", Some(resource)).await;
        assert_eq!(status, expected, "{} bound: {answer}", bindings.len());
    }
}

#[tokio::test]
async fn a_resource_type_without_credentials_has_no_slots() {
    let request = Request::get("/api/v1/resource-types/example.search/credential-slots");
    let installed = Installed::first_version(&InMemoryResourceStore::new());
    let (status, taken) = send(&installed, request, Body::empty()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(taken, json!({"slots": [], "at_most_one": false}));
}

/// An update replaces every setting, so an editor that changes one sends back
/// all the others as it read them.
#[tokio::test]
async fn one_setting_of_a_stored_resource_is_changed_and_the_others_stay() {
    let installed = Installed::today(&InMemoryResourceStore::new());
    let settings = json!({
        "display_name": "Search",
        "kind": "example.search",
        "config": {
            "endpoint": "https://search.example",
            "index": "main",
            "retry": {"strategy": "fixed", "delay_ms": 250},
        },
        "topology": {"max_size": 4},
    });
    let mut created = settings.clone();
    created["slug"] = json!("search");
    let (status, created) = resources(&installed, "POST", "", Some(created)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let path = format!("/{}", created["id"].as_str().unwrap());

    let (status, mut read) = resources(&installed, "GET", &format!("{path}/config"), None).await;

    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["id"], created["id"]);
    for setting in ["display_name", "kind", "config", "topology"] {
        assert_eq!(read[setting], settings[setting], "{setting}");
    }
    assert_eq!(read["withheld"], json!([]));
    assert_eq!(read["credential_bindings"], json!({}));
    assert_eq!(read["resilience_override"], Value::Null);

    read["config"]["index"] = json!("archive");
    read["expected_version"] = read["version"].take();
    let (status, updated) = resources(&installed, "PUT", &path, Some(read.clone())).await;
    assert_eq!(status, StatusCode::OK, "{updated}");

    let (_, again) = resources(&installed, "GET", &format!("{path}/config"), None).await;
    assert_eq!(again["config"], read["config"]);
    assert_eq!(again["topology"], settings["topology"]);
    assert_eq!(again["version"], updated["version"]);
}

/// The form puts each text next to its field, and nothing submitted comes back.
#[tokio::test]
async fn refused_settings_are_named_one_by_one() {
    let installed = Installed::today(&InMemoryResourceStore::new());
    let refused = async |config: Value| {
        let resource = json!({
            "slug": "search",
            "display_name": "Search",
            "kind": "example.search",
            "config": config,
        });
        let (status, answer) = resources(&installed, "POST", "", Some(resource)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        assert!(!answer.to_string().contains("canary"), "{answer}");
        let mut errors: Vec<_> = answer["errors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|error| {
                assert!(!error["detail"].as_str().unwrap().is_empty());
                [&error["pointer"], &error["code"]]
                    .map(|member| member.as_str().unwrap().to_owned())
            })
            .collect();
        errors.sort();
        errors
    };
    assert_eq!(
        refused(json!({
            "endpoint": "canary",
            "retry": {"strategy": "fixed", "delay_ms": 0},
        }))
        .await,
        [
            ["/config/endpoint", "invalid_format"],
            ["/config/index", "required"],
            ["/config/retry/delay_ms", "min"],
        ]
    );
    let mut valid = json!({
        "endpoint": "https://search.example",
        "index": "main",
        "retry": {"strategy": "none"},
    });
    valid["legacy_token"] = json!("canary");
    assert_eq!(
        refused(valid.clone()).await,
        [["/config/legacy_token", "secret.plain_text"]]
    );
    valid["legacy_token"].take();
    valid["retry"]["pause"] = json!("canary");
    assert_eq!(
        refused(valid).await,
        [["/config/retry/pause", "field.not_found"]]
    );
}

/// The first version of the kind took both tokens as plain settings. Since then
/// the kind made one a secret and dropped the other.
#[tokio::test]
async fn settings_from_an_older_version_of_a_kind_are_read_without_their_secrets() {
    let stored = InMemoryResourceStore::new();
    let written = json!({
        "slug": "search",
        "display_name": "Search",
        "kind": "example.search",
        "config": {
            "endpoint": "https://search.example",
            "legacy_token": "s3cret",
            "api_key": "s3cret",
            "retry": "always",
        },
    });
    let old = Installed::first_version(&stored);
    let (status, created) = resources(&old, "POST", "", Some(written)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let path = format!("/{}/config", created["id"].as_str().unwrap());

    let (status, read) = resources(&Installed::today(&stored), "GET", &path, None).await;

    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(
        read["config"],
        json!({"endpoint": "https://search.example", "retry": "always"}),
        "a setting that no longer fits is there to be repaired"
    );
    let mut withheld = read["withheld"].as_array().unwrap().clone();
    withheld.sort_by_key(|value| value["path"].to_string());
    assert_eq!(
        withheld,
        [
            json!({"path": "/api_key", "reason": "undeclared"}),
            json!({"path": "/legacy_token", "reason": "secret"}),
        ]
    );
    assert!(!read.to_string().contains("s3cret"), "{read}");
}
