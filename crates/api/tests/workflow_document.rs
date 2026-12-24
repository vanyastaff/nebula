mod common;

use axum::{body::Body, http::Request};
use common::*;
use nebula_api::{ApiConfig, AppState, app};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn exchange(state: &AppState, method: &str, path: &str, body: Value) -> (u16, Value) {
    let response = app::build_app(state.clone(), &ApiConfig::for_test())
        .oneshot(
            Request::builder()
                .method(method)
                .uri(ws_path(path))
                .header("authorization", format!("Bearer {}", create_test_jwt()))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn document_read_and_stale_editor_save_cross_the_public_router() {
    let (state, handles) = create_state_with_port_handles().await;
    let id = nebula_core::WorkflowId::new();
    let definition = make_valid_workflow_definition(&id);
    handles.seed_workflow(id, definition.clone()).await;
    let path = format!("/workflows/{id}");
    let (status, loaded) = exchange(&state, "GET", &path, Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(loaded["definition"], definition);
    assert_eq!(loaded["revision"], 1);
    let (status, saved) = exchange(
        &state,
        "PUT",
        &path,
        json!({"expected_revision":1,"definition":{"settings":{"label":"first"}}}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(saved["revision"], 2);
    let (status, _) = exchange(
        &state,
        "PUT",
        &path,
        json!({"expected_revision":1,"definition":{"settings":{"label":"stale"}}}),
    )
    .await;
    assert_eq!(status, 409);
    let (_, current) = exchange(&state, "GET", &path, Value::Null).await;
    assert_eq!(current["definition"]["settings"]["label"], "first");
    assert_eq!(current["revision"], 2);
    let (status, _) = exchange(
        &state,
        "POST",
        &format!("{path}/activate?expected_revision=1"),
        json!({}),
    )
    .await;
    assert_eq!(status, 409);
    let (_, after) = exchange(&state, "GET", &path, Value::Null).await;
    assert_eq!(after["revision"], 2);
}

/// A definition with these nodes, written in the format whose parameters had a
/// `type` each.
fn older_definition(id: nebula_core::WorkflowId, parameters: &Value) -> Value {
    let mut definition = make_valid_workflow_definition(&id);
    definition["schema_version"] = json!(2);
    definition["nodes"][0]["parameters"] = parameters.clone();
    definition
}

#[tokio::test]
async fn an_older_document_is_read_and_activated_in_the_current_format() {
    let (state, handles) = create_state_with_port_handles().await;
    let id = nebula_core::WorkflowId::new();
    let older = older_definition(
        id,
        &json!({
            "to": {"type": "literal", "value": "ops@example.com"},
            "count": {"type": "expression", "expr": "{{ $input.count }}"}
        }),
    );
    handles.seed_workflow(id, older).await;
    let path = format!("/workflows/{id}");

    let (status, loaded) = exchange(&state, "GET", &path, Value::Null).await;
    assert_eq!(status, 200);
    let current = nebula_workflow::CURRENT_SCHEMA_VERSION;
    assert_eq!(loaded["definition"]["schema_version"], current);
    let parameters = json!({
        "data": {"to": "ops@example.com", "count": null},
        "sources": [{"kind": "expression", "path": "/count", "text": "$input.count"}]
    });
    assert_eq!(loaded["definition"]["nodes"][0]["parameters"], parameters);

    let (status, body) = exchange(&state, "POST", &format!("{path}/activate"), json!({})).await;
    assert_eq!(status, 200, "{body}");
    let (_, activated) = exchange(&state, "GET", &path, Value::Null).await;
    assert_eq!(
        activated["definition"]["nodes"][0]["parameters"],
        parameters
    );
}

/// Activated before an update of the server, and edited after it.
#[tokio::test]
async fn an_older_activated_version_is_read_in_the_current_format_beside_a_draft() {
    let (state, handles) = create_state_with_port_handles().await;
    let id = nebula_core::WorkflowId::new();
    let current = make_valid_workflow_definition(&id);
    handles.seed_workflow(id, current).await;
    let path = format!("/workflows/{id}");
    let (status, body) = exchange(&state, "POST", &format!("{path}/activate"), json!({})).await;
    assert_eq!(status, 200, "{body}");
    let older = older_definition(id, &json!({"to": {"type": "literal", "value": "ops"}}));
    handles.replace_activated_definition(older);

    let (status, saved) = exchange(&state, "PUT", &path, json!({"name": "Edited"})).await;
    assert_eq!(status, 200);
    assert_eq!(saved["has_draft"], true);
    let (status, active) = exchange(&state, "GET", &format!("{path}/active"), Value::Null).await;
    assert_eq!(status, 200);
    let definition = &active["definition"];
    assert_eq!(
        definition["schema_version"],
        nebula_workflow::CURRENT_SCHEMA_VERSION
    );
    assert_eq!(
        definition["nodes"][0]["parameters"]["data"],
        json!({"to": "ops"})
    );
}

#[tokio::test]
async fn an_older_document_that_cannot_be_read_is_repaired_by_new_nodes() {
    let (state, handles) = create_state_with_port_handles().await;
    let id = nebula_core::WorkflowId::new();
    let older = older_definition(id, &json!({"to": {"type": "secret"}}));
    handles.seed_workflow(id, older.clone()).await;
    let path = format!("/workflows/{id}");

    let (status, loaded) = exchange(&state, "GET", &path, Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(loaded["definition"], older);
    let (status, refused) = exchange(&state, "POST", &format!("{path}/activate"), json!({})).await;
    assert_eq!(status, 400);
    assert_eq!(refused["errors"][0]["path"], "/nodes/step_a/parameters/to");

    let mut nodes = older["nodes"].clone();
    nodes[0]["parameters"] = json!({"data": {"to": "ops@example.com"}});
    let update = json!({"definition": {"nodes": nodes}});
    let (status, saved) = exchange(&state, "PUT", &path, update).await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(
        saved["definition"]["schema_version"],
        nebula_workflow::CURRENT_SCHEMA_VERSION
    );
    let (status, body) = exchange(&state, "POST", &format!("{path}/activate"), json!({})).await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test]
async fn a_draft_with_parameters_that_cannot_be_read_is_refused_at_their_place() {
    let (state, handles) = create_state_with_port_handles().await;
    let id = nebula_core::WorkflowId::new();
    let stored = make_valid_workflow_definition(&id);
    handles.seed_workflow(id, stored.clone()).await;
    for (parameters, code, place) in [
        (
            json!({"data": {}, "sources": [{"kind": "expression", "path": "/to", "text": "1"}]}),
            "WORKFLOW:PARAMETER_SOURCE_PLACE",
            "/to",
        ),
        (
            json!({"data": {"to": 1}, "sources": [{"kind": "template", "path": "/to", "text": ""}]}),
            "WORKFLOW:PARAMETER_SOURCE_OCCUPIED",
            "/to",
        ),
        // Written for the previous format, by a client that does not say so.
        (
            json!({"to": {"type": "literal", "value": "ops@example.com"}}),
            "WORKFLOW:PARAMETERS_RECORD",
            "/to",
        ),
    ] {
        let mut nodes = stored["nodes"].clone();
        nodes[0]["parameters"] = parameters;
        for (method, path) in [
            ("POST", "/workflows".to_owned()),
            ("PUT", format!("/workflows/{id}")),
        ] {
            let body = json!({"name": "Draft", "definition": {"nodes": nodes, "connections": []}});
            let (status, refused) = exchange(&state, method, &path, body).await;
            assert_eq!(status, 400, "{refused}");
            let error = &refused["errors"][0];
            assert_eq!(error["code"], code);
            assert_eq!(error["path"], format!("/nodes/step_a/parameters{place}"));
            assert!(!refused.to_string().contains("ops@example.com"));
        }
    }
}

#[tokio::test]
async fn a_client_that_names_the_previous_format_can_still_create() {
    let (state, _) = create_state_with_port_handles().await;
    let definition = older_definition(
        nebula_core::WorkflowId::new(),
        &json!({"to": {"type": "template", "template": "{{ $input.to }}"}}),
    );
    let body = json!({"name": "Older client", "definition": definition});
    let (status, created) = exchange(&state, "POST", "/workflows", body).await;
    assert_eq!(status, 201, "{created}");
    let path = format!("/workflows/{}", created["id"].as_str().unwrap());
    let (_, loaded) = exchange(&state, "GET", &path, Value::Null).await;
    assert_eq!(
        loaded["definition"]["nodes"][0]["parameters"],
        json!({
            "data": {"to": null},
            "sources": [{"kind": "template", "path": "/to", "text": "{{ $input.to }}"}]
        })
    );
}

const PASSWORD: &str = "hunter2-must-not-be-stored";

/// The nodes of a draft whose only node has a secret field, with this value.
fn login_nodes(password: &Value) -> Value {
    json!([{
        "id": "login",
        "name": "Login",
        "plugin_key": "core",
        "action_key": "login",
        "parameters": {"data": {"password": password}},
    }])
}

fn assert_password_refused(status: u16, refused: &Value) {
    assert_eq!(status, 422, "{refused}");
    let error = &refused["errors"][0];
    assert_eq!(error["path"], "/nodes/login/parameters/password");
    assert_eq!(error["rule"], "secret.plain_text");
    assert!(!refused.to_string().contains(PASSWORD));
}

#[tokio::test]
async fn a_new_draft_cannot_hold_a_secret_as_plain_text() {
    let (state, _) = create_state_with_port_handles().await;
    let create = |definition: Value| {
        let state = &state;
        async move {
            let body = json!({"name": "Draft", "definition": definition});
            exchange(state, "POST", "/workflows", body).await
        }
    };

    let (status, refused) = create(json!({"nodes": login_nodes(&json!(PASSWORD))})).await;
    assert_password_refused(status, &refused);
    let mut older = login_nodes(&Value::Null);
    older[0]["parameters"] = json!({"password": {"type": "literal", "value": PASSWORD}});
    let (status, refused) = create(json!({"schema_version": 2, "nodes": older})).await;
    assert_password_refused(status, &refused);
    let (_, saved) = exchange(&state, "GET", "/workflows", Value::Null).await;
    assert_eq!(saved["workflows"], json!([]), "{saved}");

    // The action needs a user, but a draft may be saved before it has one.
    for unset in [Value::Null, json!("")] {
        let (status, saved) = create(json!({"nodes": login_nodes(&unset)})).await;
        assert_eq!(status, 201, "{saved}");
    }
}

#[tokio::test]
async fn a_saved_draft_cannot_get_a_secret_as_plain_text() {
    let (state, handles) = create_state_with_port_handles().await;
    let id = nebula_core::WorkflowId::new();
    let mut stored = make_valid_workflow_definition(&id);
    stored["nodes"] = login_nodes(&json!(PASSWORD));
    handles.seed_workflow(id, stored).await;
    let path = format!("/workflows/{id}");
    let nodes = |password: Value| json!({"definition": {"nodes": login_nodes(&password)}});

    let (status, refused) = exchange(&state, "PUT", &path, nodes(json!(PASSWORD))).await;
    assert_password_refused(status, &refused);
    let (_, unchanged) = exchange(&state, "GET", &path, Value::Null).await;
    assert_eq!(unchanged["revision"], 1);

    // An older draft that has one can still be renamed, and repaired.
    let (status, renamed) = exchange(&state, "PUT", &path, json!({"name": "Renamed"})).await;
    assert_eq!(status, 200, "{renamed}");
    let (status, repaired) = exchange(&state, "PUT", &path, nodes(Value::Null)).await;
    assert_eq!(status, 200, "{repaired}");
    assert!(!repaired.to_string().contains(PASSWORD));
}
