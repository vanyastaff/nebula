//! The plugin against a local server that answers as a model service does: a row
//! registered through its factory, the action run through its own, as the engine
//! does both.

use std::{any::Any, error::Error as _, sync::Arc};

use nebula_action::{
    ActionError, ActionHandle, ActionInput, ActionResult, testing::TestContextBuilder,
};
use nebula_core::{
    CoreError, CredentialId, CredentialKey, ResourceKey, Scope, ScopeLevel,
    accessor::ResourceAccessor, node_key,
};
use nebula_credential::{
    CredentialGuard, CredentialGuardMetadata, ErasedCredentialGuard, SecretString, SecretToken,
    TenantScope,
};
use nebula_plugin::Plugin;
use nebula_plugin_ai::{AddressPolicy, AiPlugin};
use nebula_resource::{
    AcquireOptions, CredentialSlotInstall, Manager, RegisterRequest, ResourceActivatorRegistry,
    ResourceConfigInput, ResourceContext, SlotBinding, SlotIdentity, call::OperationError,
};
use nebula_workflow::NodeDefinition;
use rstest::rstest;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const ANTHROPIC: &str = "anthropic_messages";
const OPENAI: &str = "openai_chat";

/// One `ai.model` row and the action over it.
struct Row {
    plugin: AiPlugin,
    manager: Arc<Manager>,
    identity: SlotIdentity,
}

impl Row {
    async fn new(config: Value, credential: Option<&'static str>) -> Self {
        let plugin = AiPlugin::try_new()
            .expect("plugin admits")
            .connecting_to(AddressPolicy::Any);
        let manager = Arc::new(Manager::new());
        let mut kinds = ResourceActivatorRegistry::new();
        for factory in plugin.resources() {
            kinds
                .insert(factory.key().as_str().to_owned(), factory)
                .expect("one kind");
        }
        let (slot_bindings, slot_installs) = credential
            .map(|slot| {
                let key = CredentialKey::new(slot).expect("credential key");
                let binding = SlotBinding {
                    slot_name: slot.to_owned(),
                    credential_key: key.clone(),
                    credential_id: None,
                    credential_scope: None,
                };
                let guard = ErasedCredentialGuard::from_typed(
                    CredentialGuard::new(SecretToken::new(SecretString::new("s3cret"))),
                    CredentialGuardMetadata::new(CredentialId::new(), key, 1, 1)
                        .with_scope(TenantScope::new("org", "workspace")),
                );
                let install = CredentialSlotInstall {
                    slot_name: slot.to_owned(),
                    guard,
                };
                (binding, install)
            })
            .into_iter()
            .unzip();
        let request = RegisterRequest {
            config: ResourceConfigInput::data(config),
            expr_engine: &nebula_expression::ExpressionEngine::default(),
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
            .register("ai.model", &manager, request)
            .await
            .expect("registers");
        Self {
            plugin,
            manager,
            identity: registered.slot_identity,
        }
    }

    /// A model behind `api` at `server`, without a credential.
    async fn at(server: &MockServer, api: &str) -> Self {
        Self::new(
            json!({"api": api, "model": "m-1", "base_url": server.uri()}),
            None,
        )
        .await
    }

    async fn ask(&self, input: Value) -> Result<Value, ActionError> {
        let context = TestContextBuilder::new()
            .build()
            .with_resources(Arc::new(BoundRow {
                manager: Arc::clone(&self.manager),
                identity: self.identity.clone(),
            }));
        let node = NodeDefinition::new(node_key!("ask"), "Ask", "ai", "ask").expect("node");
        let factory = self.plugin.actions().remove(0);
        let handle = factory.instantiate(&node, &context).await?;
        let ActionHandle::Stateless(action) = handle else {
            panic!("ai.ask is stateless");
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

/// What the record of a run says about `error`: the engine passes on the text of
/// a resource's error and no other.
fn recorded(error: &ActionError) -> String {
    error
        .source()
        .and_then(|source| source.downcast_ref::<OperationError>())
        .expect("a failure of the resource")
        .to_string()
}

/// A server that gives `answers` one after another, the last one from then on.
async fn server(answers: Vec<ResponseTemplate>) -> MockServer {
    let server = MockServer::start().await;
    let last = answers.len() - 1;
    for (index, answer) in answers.into_iter().enumerate() {
        let mock = Mock::given(any()).respond_with(answer);
        if index == last {
            mock.mount(&server).await;
        } else {
            mock.up_to_n_times(1).mount(&server).await;
        }
    }
    server
}

/// An answer of the service behind `api`, ended as that interface says it.
fn said(api: &str, text: &str, ending: &str) -> ResponseTemplate {
    let body = if api == ANTHROPIC {
        json!({
            "type": "message",
            "role": "assistant",
            "content": [
                {"type": "thinking", "thinking": "", "signature": "x"},
                {"type": "text", "text": text},
            ],
            "stop_reason": ending,
            "usage": {"input_tokens": 100, "output_tokens": 7, "cache_read_input_tokens": 0},
        })
    } else {
        json!({
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": text, "refusal": null},
                "finish_reason": ending,
            }],
            "usage": {"prompt_tokens": 100, "completion_tokens": 7, "total_tokens": 107},
        })
    };
    ResponseTemplate::new(200).set_body_json(body)
}

/// A complete answer of the service behind `api`.
fn full(api: &str, text: &str) -> ResponseTemplate {
    said(
        api,
        text,
        if api == ANTHROPIC { "end_turn" } else { "stop" },
    )
}

async fn seen(server: &MockServer) -> Vec<Request> {
    server.received_requests().await.expect("recorded")
}

fn body(request: &Request) -> Value {
    request.body_json().expect("JSON")
}

fn letter() -> Value {
    json!({
        "instructions": "Read the letter.",
        "context": {"letter": "Pay 40 EUR today!"},
        "fields": [
            {"name": "amount", "label": "Amount", "type": "integer", "required": true, "max": 100},
            {"name": "due", "label": "Due", "type": "date"},
        ],
    })
}

#[tokio::test]
async fn anthropic_gets_the_question_in_its_own_terms() {
    let server = server(vec![full(ANTHROPIC, r#"{"amount": 40, "due": null}"#)]).await;
    let row = Row::at(&server, ANTHROPIC).await;

    let answer = row.ask(letter()).await.expect("fits");

    assert_eq!(
        answer,
        json!({
            "values": {"amount": 40, "due": null},
            "usage": {"input_tokens": 100, "output_tokens": 7},
        })
    );
    let request = &seen(&server).await[0];
    assert_eq!(request.url.path(), "/v1/messages");
    assert!(request.headers.contains_key("anthropic-version"));
    let body = body(request);
    assert_eq!(body["model"], "m-1");
    assert_eq!(body["max_tokens"], 16000);
    let system = body["system"].as_str().expect("system");
    assert!(system.ends_with("Read the letter."), "{system}");
    assert!(!system.contains("40 EUR"), "data is not an instruction");
    assert_eq!(
        body["messages"],
        json!([{"role": "user", "content": r#"{"letter":"Pay 40 EUR today!"}"#}])
    );
    let format = &body["output_config"]["format"];
    assert_eq!(format["type"], "json_schema");
    assert_eq!(format["schema"]["required"], json!(["amount", "due"]));
}

#[tokio::test]
async fn openai_gets_the_question_in_its_own_terms() {
    let server = server(vec![full(OPENAI, r#"{"amount": 40, "due": "2026-12-24"}"#)]).await;
    let row = Row::at(&server, OPENAI).await;

    let answer = row.ask(letter()).await.expect("fits");

    assert_eq!(answer["values"], json!({"amount": 40, "due": "2026-12-24"}));
    assert_eq!(
        answer["usage"],
        json!({"input_tokens": 100, "output_tokens": 7})
    );
    let request = &seen(&server).await[0];
    assert_eq!(request.url.path(), "/chat/completions");
    let body = body(request);
    assert_eq!(body["max_completion_tokens"], 16000);
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(body["messages"][1]["role"], "user");
    let format = &body["response_format"];
    assert_eq!(format["type"], "json_schema");
    assert_eq!(format["json_schema"]["strict"], true);
    assert_eq!(
        format["json_schema"]["schema"]["additionalProperties"],
        false
    );
}

#[rstest]
#[case::anthropic_key(ANTHROPIC, "api_key", "x-api-key", "s3cret")]
#[case::openai_key(OPENAI, "api_key", "authorization", "Bearer s3cret")]
#[case::anthropic_token(ANTHROPIC, "bearer_token", "authorization", "Bearer s3cret")]
#[case::openai_token(OPENAI, "bearer_token", "authorization", "Bearer s3cret")]
#[tokio::test]
async fn the_credential_goes_where_the_interface_reads_it(
    #[case] api: &str,
    #[case] slot: &'static str,
    #[case] header: &str,
    #[case] value: &str,
) {
    let server = server(vec![full(api, r#"{"amount": 1, "due": null}"#)]).await;
    let config = json!({"api": api, "model": "m", "base_url": server.uri()});
    let row = Row::new(config, Some(slot)).await;

    row.ask(letter()).await.expect("fits");

    let headers = &seen(&server).await[0].headers;
    assert_eq!(headers.get(header).expect("sent"), value);
    let sent = ["x-api-key", "authorization"]
        .into_iter()
        .filter(|name| headers.contains_key(*name));
    assert_eq!(sent.count(), 1);
}

/// The limits of a form hold for a model as they do for a person.
#[rstest]
#[case::over_the_limit(r#"{"amount": 400, "due": null}"#, "/amount")]
#[case::missing(r#"{"amount": null, "due": null}"#, "/amount")]
#[case::not_a_date(r#"{"amount": 1, "due": "today"}"#, "/due")]
#[case::unknown_field(r#"{"amount": 1, "due": null, "note": "x"}"#, "/note")]
#[case::not_json("Forty euros.", "not JSON")]
#[tokio::test]
async fn an_answer_that_does_not_fit_is_asked_for_again_with_what_is_wrong(
    #[case] first: &str,
    #[case] named: &str,
    #[values(ANTHROPIC, OPENAI)] api: &str,
) {
    let server = server(vec![
        full(api, first),
        full(api, r#"{"amount": 40, "due": null}"#),
    ])
    .await;
    let row = Row::at(&server, api).await;

    let answer = row.ask(letter()).await.expect("the second one fits");

    assert_eq!(answer["values"]["amount"], 40);
    assert_eq!(
        answer["usage"],
        json!({"input_tokens": 200, "output_tokens": 14})
    );
    let requests = seen(&server).await;
    let messages = body(&requests[1])["messages"].clone();
    let messages = messages.as_array().expect("messages");
    let [.., answered, told] = messages.as_slice() else {
        panic!("{messages:?}");
    };
    assert_eq!(*answered, json!({"role": "assistant", "content": first}));
    assert_eq!(told["role"], "user");
    let told = told["content"].as_str().expect("text");
    assert!(told.contains(named), "{told}");
}

#[tokio::test]
async fn a_model_that_never_fits_fails_the_node_without_its_words() {
    let server = server(vec![full(OPENAI, r#"{"amount": 400, "due": "s3cret"}"#)]).await;
    let row = Row::at(&server, OPENAI).await;

    let error = row.ask(letter()).await.expect_err("never fits");

    assert!(error.is_fatal(), "{error}");
    let text = recorded(&error);
    assert!(
        text.contains("three times") && text.contains("; sent"),
        "{text}"
    );
    assert!(!format!("{text} {error:?}").contains("s3cret"), "{error:?}");
    assert_eq!(seen(&server).await.len(), 3);
}

#[rstest]
#[case::cut_off(ANTHROPIC, "max_tokens", "max_output_tokens")]
#[case::cut_off(OPENAI, "length", "max_output_tokens")]
#[case::declined(ANTHROPIC, "refusal", "declined")]
#[case::filtered(OPENAI, "content_filter", "declined")]
#[tokio::test]
async fn an_answer_that_is_none_fails_the_node_at_once(
    #[case] api: &str,
    #[case] ending: &str,
    #[case] says: &str,
) {
    let server = server(vec![said(api, r#"{"amount": 40, "due": null}"#, ending)]).await;
    let row = Row::at(&server, api).await;

    let error = row.ask(letter()).await.expect_err("no answer");

    assert!(error.is_fatal(), "{error}");
    assert!(recorded(&error).contains(says), "{error}");
    assert_eq!(seen(&server).await.len(), 1);
}

/// The service then answers `200` with a text that cannot be used.
#[tokio::test]
async fn an_answer_off_the_schema_is_asked_for_again() {
    let server = server(vec![
        said(ANTHROPIC, "", "schema_enforcement_failed"),
        full(ANTHROPIC, r#"{"amount": 40, "due": null}"#),
    ])
    .await;
    let row = Row::at(&server, ANTHROPIC).await;

    row.ask(letter()).await.expect("the second one fits");

    let requests = seen(&server).await;
    assert_eq!(body(&requests[0]), body(&requests[1]));
}

#[rstest]
#[case::bad_request(400)]
#[case::forbidden(403)]
#[case::no_such_model(404)]
#[case::too_large(413)]
#[case::unprocessable(422)]
#[tokio::test]
async fn a_refused_request_is_named_and_not_quoted(#[case] status: u16) {
    let answer = json!({"error": {"type": "invalid_request_error", "message": "s3cret"}});
    let server = server(vec![ResponseTemplate::new(status).set_body_json(answer)]).await;
    let row = Row::at(&server, OPENAI).await;

    let error = row.ask(letter()).await.expect_err("refused");

    assert!(error.is_fatal(), "{error}");
    let text = recorded(&error);
    assert!(text.contains(&format!("{status}: ")), "{text}");
    assert!(
        !format!("{error} {error:?}").contains("s3cret"),
        "{error:?}"
    );
    assert_eq!(seen(&server).await.len(), 1);
}

#[tokio::test]
async fn a_busy_service_is_asked_again() {
    let server = server(vec![
        ResponseTemplate::new(529),
        ResponseTemplate::new(500),
        full(ANTHROPIC, r#"{"amount": 40, "due": null}"#),
    ])
    .await;
    let row = Row::at(&server, ANTHROPIC).await;

    row.ask(letter()).await.expect("the third one answers");

    assert_eq!(seen(&server).await.len(), 3);
}

#[tokio::test]
async fn a_service_that_stays_down_leaves_it_to_the_retry_policy() {
    let server = server(vec![ResponseTemplate::new(500)]).await;
    let row = Row::at(&server, OPENAI).await;

    let error = row.ask(letter()).await.expect_err("down");

    assert!(error.is_retryable(), "{error}");
    assert_eq!(seen(&server).await.len(), 3);
}

/// A wrong key does not get better, and is not asked for three times.
#[tokio::test]
async fn a_key_the_service_does_not_take_fails_the_node() {
    let server = server(vec![ResponseTemplate::new(401)]).await;
    let config = json!({"api": OPENAI, "model": "m", "base_url": server.uri()});
    let row = Row::new(config, Some("api_key")).await;

    let error = row.ask(letter()).await.expect_err("401");

    assert!(error.is_fatal(), "{error}");
    assert!(recorded(&error).contains("401"), "{error}");
    assert_eq!(seen(&server).await.len(), 1);
}

#[rstest]
#[case::another_api(json!({"ok": true}))]
#[case::no_choice(json!({"choices": []}))]
#[tokio::test]
async fn an_answer_of_another_interface_is_named_as_such(#[case] answer: Value) {
    let server = server(vec![ResponseTemplate::new(200).set_body_json(answer)]).await;
    let row = Row::at(&server, OPENAI).await;

    let error = row.ask(letter()).await.expect_err("not a completion");

    assert!(error.is_fatal(), "{error}");
    assert!(recorded(&error).contains("base URL"), "{error}");
}

#[rstest]
#[case::plain(r#"{"amount": 40, "due": null}"#)]
#[case::fenced("```json\n{\"amount\": 40, \"due\": null}\n```\n")]
#[tokio::test]
async fn without_structured_output_the_schema_is_in_the_prompt(
    #[case] text: &str,
    #[values(ANTHROPIC, OPENAI)] api: &str,
) {
    let server = server(vec![full(api, text)]).await;
    let config = json!({
        "api": api, "model": "m", "base_url": server.uri(), "structured_output": false
    });
    let row = Row::new(config, None).await;

    row.ask(letter()).await.expect("fits");

    let body = body(&seen(&server).await[0]);
    assert!(body.get("output_config").is_none() && body.get("response_format").is_none());
    assert!(body.to_string().contains("additionalProperties"));
}

#[rstest]
#[case::too_large(json!("x".repeat(64 * 1024)), "64 KiB")]
#[tokio::test]
async fn a_context_over_the_limit_is_not_sent(#[case] context: Value, #[case] says: &str) {
    let server = server(vec![full(OPENAI, "{}")]).await;
    let row = Row::at(&server, OPENAI).await;
    let mut input = letter();
    input["context"] = context;

    let error = row.ask(input).await.expect_err("too large");

    assert!(
        error.is_fatal() && error.to_string().contains(says),
        "{error}"
    );
    assert!(seen(&server).await.is_empty());
}
