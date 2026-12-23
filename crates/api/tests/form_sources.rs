//! `POST .../actions/{key}/options` and `.../fields`: a form asks for the options
//! of a select and for the fields of a dynamic record.
//!
//! The resource type routes share the handler code after the registry lookup.
//! Their success path runs in `examples/tests/sdk_component_forms.rs`, because this
//! crate may not depend on `nebula-resource`.

mod common;

use axum::{body::Body, http::StatusCode, response::Response};
use common::{
    build_me_state, create_test_jwt,
    form_fixture::{PROVIDER_WORDS, with_form_action},
    http_helpers::{auth_json, body_string},
    ws_path,
};
use nebula_api::{ApiConfig, build_app};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn ask(path: &str, body: &Value) -> Response<Body> {
    let state = build_me_state().with_insecure_tenant_rbac_bypass_for_tests();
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
