//! `POST .../actions/{key}/options` and `.../fields`: a form asks for the options
//! of a select and for the fields of a dynamic record, some of them with the
//! credential that it has chosen.
//!
//! The resource type routes share the handler code after the registry lookup.
//! Their success path runs in `examples/tests/sdk_component_forms.rs`, because this
//! crate may not depend on `nebula-resource`.

mod common;

use std::sync::Arc;

use axum::{body::Body, http::StatusCode, response::Response};
use common::{
    TEST_ORG, TEST_WS, build_me_state, create_test_jwt,
    form_fixture::{PROVIDER_WORDS, with_form_action},
    http_helpers::{auth_get, auth_json, body_string},
    memory_credential_service, ws_path,
};
use nebula_api::{ApiConfig, build_app, ports::credential_command::test_controller_from_service};
use nebula_credential::{
    AllowedHosts, CredentialActor, CredentialCommand, CredentialCommandResult, CredentialDisplay,
    CredentialId, CredentialService,
};
use nebula_engine::FormSources;
use nebula_storage_port::Scope;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn ask(path: &str, body: &Value) -> Response<Body> {
    ask_with(FormSources::default(), path, body).await
}

async fn ask_with(sources: FormSources, path: &str, body: &Value) -> Response<Body> {
    let state = build_me_state()
        .with_insecure_tenant_rbac_bypass_for_tests()
        .with_form_sources(sources);
    let app = build_app(with_form_action(state), &ApiConfig::for_test());
    app.oneshot(auth_json("POST", &ws_path(path), &create_test_jwt(), body))
        .await
        .expect("app must respond")
}

async fn options(body: &Value) -> (StatusCode, Value) {
    ask_json("/actions/chat.send/options", body).await
}

async fn ask_json(path: &str, body: &Value) -> (StatusCode, Value) {
    let response = ask(path, body).await;
    let status = response.status();
    let body = body_string(response).await;
    (status, serde_json::from_str(&body).expect("JSON body"))
}

#[tokio::test]
async fn options_follow_the_form_page_by_page() {
    let (status, page) = options(&json!({
        "field": "/channel",
        "values": {"workspace": "acme"},
        "filter": "gen",
    }))
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        page,
        json!({
            "options": [{
                "value": "C1",
                "label": "acme/gen/first",
                "description": "Where the team talks",
                "disabled": false,
            }],
            "next_cursor": "second",
            "total": 2,
        })
    );

    let (status, page) = options(&json!({
        "field": "/channel",
        "values": {"workspace": "acme"},
        "cursor": page["next_cursor"],
    }))
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["options"][0]["label"], "acme/all/second");
    assert_eq!(page.get("next_cursor"), None);
}

/// A form that opens with stored values asks for their labels.
#[tokio::test]
async fn chosen_values_get_their_options_back() {
    let ask = |chosen: Value| json!({"field": "/channel", "values": {"workspace": "acme"}, "chosen": chosen});

    let (status, page) = options(&ask(json!(["C0", "C1"]))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["options"].as_array().map(Vec::len), Some(1), "{page}");
    assert_eq!(page["options"][0]["value"], "C1");
    assert_eq!(page.get("next_cursor"), None);

    let (status, problem) = options(&ask(json!(vec!["C1"; 101]))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(problem["errors"][0]["pointer"], "/chosen");
}

/// A new form has no values yet, and an expression has none until it runs.
#[tokio::test]
async fn a_value_the_form_does_not_know_is_left_out() {
    for body in [
        json!({"field": "/channel"}),
        json!({
            "field": "/channel",
            "values": {"workspace": {"$expr": "{{ $input.workspace }}"}},
        }),
    ] {
        let (status, page) = options(&body).await;

        assert_eq!(status, StatusCode::OK, "{body}: {page}");
        assert_eq!(page["options"][0]["label"], "none/all/first");
    }
}

#[tokio::test]
async fn a_request_that_does_not_fit_the_form_points_at_its_mistake() {
    for (field, code) in [
        ("/nope", "field.not_found"),
        ("channel", "field.not_found"),
        ("/workspace", "field.type_mismatch"),
    ] {
        let (status, problem) = options(&json!({"field": field, "values": {}})).await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}");
        assert_eq!(problem["errors"][0]["code"], code, "{field}");
        assert_eq!(problem["errors"][0]["pointer"], "/field", "{field}");
    }
}

#[tokio::test]
async fn a_record_gets_its_fields_from_the_source() {
    let path = "/actions/chat.send/fields";
    let body = json!({"field": "/extras", "values": {"workspace": "acme"}});

    let (status, page) = ask_json(path, &body).await;

    assert_eq!(status, StatusCode::OK, "{page}");
    let fields = &page["fields"];
    assert_eq!(fields[0]["key"], "acme: priority");
    assert_eq!(fields[0]["input"]["type"], "number");
    assert_eq!(fields[1]["key"], "Topic");
    assert_eq!(fields[1]["required"], "always");

    let (status, problem) = ask_json(path, &json!({"field": "/channel"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(problem["errors"][0]["code"], "field.type_mismatch");

    let paged = json!({"field": "/extras", "cursor": "2"});
    let (status, _) = ask_json(path, &paged).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "it has no pages");
}

#[tokio::test]
async fn a_failing_source_is_a_bad_gateway_that_does_not_quote_the_provider() {
    for (path, field) in [
        ("/actions/chat.send/options", "/channel"),
        ("/actions/chat.send/fields", "/extras"),
    ] {
        let response = ask(
            path,
            &json!({"field": field, "values": {"workspace": "down"}}),
        )
        .await;

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = body_string(response).await;
        assert!(!body.contains(PROVIDER_WORDS), "{body}");
        assert!(!body.contains("chat.unauthorized"), "{body}");
    }
}

#[tokio::test]
async fn an_unknown_component_is_not_found_and_a_missing_registry_unavailable() {
    let body = json!({"field": "/channel"});

    for what in ["options", "fields"] {
        let unknown = ask(&format!("/actions/chat.unknown/{what}"), &body).await;
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

        let unwired = ask(&format!("/resource-types/chat/{what}"), &body).await;
        assert_eq!(unwired.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}

/// Stores an API key in the workspace `scope` and returns its id.
async fn store_key(service: &Arc<CredentialService>, scope: Scope, key: &str) -> String {
    let created = test_controller_from_service(Arc::clone(service))
        .execute(
            &CredentialActor::user(nebula_core::UserId::new()),
            &scope,
            CredentialCommand::Create {
                credential_key: nebula_core::credential_key!("api_key"),
                properties: json!({ "api_key": key }),
                display: CredentialDisplay::default(),
            },
        )
        .await
        .expect("the credential is created");
    let CredentialCommandResult::Head(head) = created else {
        panic!("creation returns the stored head");
    };
    head.id
}

/// Gives the credential `id` a list with the one host `host`.
async fn limit_to(service: &Arc<CredentialService>, id: &str, host: &str) {
    test_controller_from_service(Arc::clone(service))
        .execute(
            &CredentialActor::user(nebula_core::UserId::new()),
            &Scope::new(TEST_WS, TEST_ORG),
            CredentialCommand::LimitHosts {
                credential_id: id.parse().expect("a credential id"),
                hosts: AllowedHosts::parse([host]).expect("a list of hosts"),
                expected_version: None,
            },
        )
        .await
        .expect("the credential is limited");
}

/// The form names the credential by its id. The key stays on the server.
#[tokio::test]
async fn options_are_listed_with_the_credential_of_the_form() {
    let service = memory_credential_service().await;
    let own = store_key(&service, Scope::new(TEST_WS, TEST_ORG), "sk-live-team").await;
    let foreign = store_key(
        &service,
        Scope::new(
            "ws_00000000000000000000000002",
            "org_00000000000000000000000002",
        ),
        "sk-live-rival",
    )
    .await;
    let limited = store_key(&service, Scope::new(TEST_WS, TEST_ORG), "sk-live-limited").await;
    limit_to(&service, &limited, "api.example.com").await;
    let sources = FormSources::default().with_credentials(service);
    let people = |credential: Option<&str>| {
        let bindings = credential.map(|id| ("account".to_owned(), json!(id)));
        let bindings = serde_json::Map::from_iter(bindings);
        json!({"field": "/mention", "credential_bindings": bindings})
    };

    let path = "/actions/chat.send/options";
    let response = ask_with(sources.clone(), path, &people(Some(&own))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let page = body_string(response).await;
    assert!(page.contains("known to team"), "{page}");
    assert!(!page.contains("sk-live"), "{page}");

    let unknown = CredentialId::new().to_string();
    for (credential, code) in [
        (None, "credential.required"),
        (Some("not an id"), "credential.not_found"),
        (Some(unknown.as_str()), "credential.not_found"),
        (Some(foreign.as_str()), "credential.not_found"),
        (Some(limited.as_str()), "credential.limited"),
    ] {
        let response = ask_with(sources.clone(), path, &people(credential)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{credential:?}");
        let problem: Value =
            serde_json::from_str(&body_string(response).await).expect("a problem document");
        assert_eq!(problem["errors"][0]["code"], code, "{credential:?}");
        assert_eq!(
            problem["errors"][0]["pointer"],
            "/credential_bindings/account"
        );
    }

    let unwired = ask(path, &people(Some(&own))).await;
    assert_eq!(unwired.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn an_action_names_the_credentials_it_takes() {
    let state = with_form_action(build_me_state());
    let app = build_app(state, &ApiConfig::for_test());
    let path = "/api/v1/actions/chat.send/credential-slots";
    let response = app
        .oneshot(auth_get(path, &create_test_jwt()))
        .await
        .expect("app must respond");

    assert_eq!(response.status(), StatusCode::OK);
    let taken: Value = serde_json::from_str(&body_string(response).await).expect("JSON body");
    assert_eq!(
        taken,
        json!({
            "slots": [{
                "name": "account",
                "credential_key": "api_key",
                "required": true,
                "purpose": "The account that posts",
            }],
            "at_most_one": false,
        })
    );
}

/// Two slots may take resources of one type, so a client has to know the slots by
/// name to say which resource goes where.
#[tokio::test]
async fn an_action_names_the_resources_it_takes() {
    let state = with_form_action(build_me_state());
    let app = build_app(state, &ApiConfig::for_test());
    let path = "/api/v1/actions/chat.send/resource-slots";
    let response = app
        .oneshot(auth_get(path, &create_test_jwt()))
        .await
        .expect("app must respond");

    assert_eq!(response.status(), StatusCode::OK);
    let taken: Value = serde_json::from_str(&body_string(response).await).expect("JSON body");
    assert_eq!(
        taken,
        json!({
            "slots": [
                {
                    "name": "archive",
                    "kind": "chat.archive",
                    "required": true,
                    "purpose": "Where the message is kept",
                },
                {"name": "copy", "kind": "chat.archive", "required": false},
            ],
        })
    );
}
