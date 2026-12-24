mod common;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use common::*;
use nebula_api::{ApiConfig, AppState, app};
use tower::ServiceExt;

async fn request(
    state: &AppState,
    workflow: nebula_core::WorkflowId,
    route: &str,
    key: Option<&str>,
    input: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri(ws_path(&format!("/workflows/{workflow}/{route}")))
        .header("authorization", format!("Bearer {}", create_test_jwt()))
        .header("x-csrf-token", TEST_CSRF_TOKEN)
        .header("cookie", TEST_CSRF_COOKIE)
        .header("content-type", "application/json");
    if let Some(key) = key {
        request = request.header("Idempotency-Key", key);
    }
    let response = app::build_app(state.clone(), &ApiConfig::for_test())
        .oneshot(
            request
                .body(Body::from(serde_json::json!({"input": input}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(response.headers().get("retry-after").is_none());
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn publish(state: &AppState, workflow: nebula_core::WorkflowId, expected: u64) {
    let definition =
        serde_json::from_str(&make_valid_workflow_definition(&workflow).to_string()).unwrap();
    state
        .workflow_activation
        .as_ref()
        .unwrap()
        .activate(&port_scope(), workflow, expected, definition)
        .await
        .unwrap();
}

#[tokio::test]
async fn keyed_replay_crosses_routes_and_survives_republication() {
    let (state, handles) = create_state_with_port_handles().await;
    let workflow = nebula_core::WorkflowId::new();
    handles
        .seed_workflow(workflow, make_valid_workflow_definition(&workflow))
        .await;
    publish(&state, workflow, 1).await;
    let (status, original) = request(
        &state,
        workflow,
        "executions",
        Some("same-intent"),
        serde_json::json!({"value": 7}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let id = original["id"].as_str().unwrap();
    let bundle = state
        .start_acceptance_scoped(&port_scope())
        .read_contract_bundle(&port_scope(), id)
        .await
        .unwrap()
        .unwrap();
    publish(&state, workflow, 2).await;
    let (status, replay) = request(
        &state,
        workflow,
        "execute",
        Some("same-intent"),
        serde_json::json!({"value": 7}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(replay, original);
    assert_eq!(
        state
            .start_acceptance_scoped(&port_scope())
            .read_contract_bundle(&port_scope(), id)
            .await
            .unwrap()
            .unwrap(),
        bundle
    );
    assert_eq!(handles.control_queue.snapshot().len(), 1);
    let (status, _) = request(
        &state,
        workflow,
        "execute",
        Some("same-intent"),
        serde_json::json!({"value": 8}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(handles.control_queue.snapshot().len(), 1);
}

#[tokio::test]
async fn unkeyed_starts_each_commit_a_checked_bundle_and_command() {
    let (state, handles) = create_state_with_port_handles().await;
    let workflow = nebula_core::WorkflowId::new();
    handles
        .seed_workflow(workflow, make_valid_workflow_definition(&workflow))
        .await;
    publish(&state, workflow, 1).await;
    let mut ids = Vec::new();
    for route in ["execute", "executions"] {
        let (status, receipt) =
            request(&state, workflow, route, None, serde_json::Value::Null).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let id = receipt["id"].as_str().unwrap();
        let stored = state
            .execution_store
            .get(&port_scope(), id)
            .await
            .unwrap()
            .unwrap();
        let bundle = state
            .start_acceptance_scoped(&port_scope())
            .read_contract_bundle(&port_scope(), id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bundle.execution_id(), id);
        assert_eq!(
            stored.state["executable_plan_revision_id"],
            serde_json::json!(bundle.record().identity().revisions().plan())
        );
        assert!(receipt["started_at"].as_i64().unwrap() > 0);
        ids.push(id.to_string());
    }
    assert_ne!(ids[0], ids[1]);
    assert_eq!(handles.control_queue.snapshot().len(), 2);
}

#[tokio::test]
async fn an_active_workflow_keeps_starting_on_a_new_build() {
    let (mut state, handles) = create_state_with_port_handles().await;
    let workflow = nebula_core::WorkflowId::new();
    handles
        .seed_workflow(workflow, make_valid_workflow_definition(&workflow))
        .await;
    publish(&state, workflow, 1).await;

    state.workflow_start = Some(handles.start_on_another_build("1.1.0"));
    for route in ["execute", "executions"] {
        let (status, receipt) =
            request(&state, workflow, route, None, serde_json::Value::Null).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
    }
    assert_eq!(handles.control_queue.snapshot().len(), 2);
}

#[tokio::test]
async fn a_workflow_that_does_not_fit_a_new_build_says_what_to_check() {
    let (mut state, handles) = create_state_with_port_handles().await;
    let workflow = nebula_core::WorkflowId::new();
    handles
        .seed_workflow(workflow, make_valid_workflow_definition(&workflow))
        .await;
    publish(&state, workflow, 1).await;

    state.workflow_start = Some(handles.start_on_another_build("2.0.0"));
    for route in ["execute", "executions"] {
        let (status, problem) =
            request(&state, workflow, route, None, serde_json::Value::Null).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
        assert_eq!(
            problem["type"],
            "https://nebula.dev/problems/workflow-incompatible-build"
        );
        let errors = problem["errors"].as_array().unwrap();
        assert!(!errors.is_empty(), "{problem}");
        for error in errors {
            assert_eq!(error["code"], "PLUGIN_PLAN_SUCCESSION:ACTION_CHANGED");
            assert!(
                error["path"].as_str().unwrap().starts_with("/nodes/"),
                "{error}"
            );
            assert_eq!(error["expected"], "1.x");
            assert_eq!(error["actual"], "2.0.0");
        }
    }
    assert!(handles.control_queue.snapshot().is_empty());
}

#[tokio::test]
async fn missing_start_owner_fails_closed_without_writes() {
    let (mut state, handles) = create_state_with_port_handles().await;
    state.workflow_start = None;
    for route in ["execute", "executions"] {
        let (status, _) = request(
            &state,
            nebula_core::WorkflowId::new(),
            route,
            None,
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }
    assert!(handles.control_queue.snapshot().is_empty());
}

async fn send(
    state: &AppState,
    method: &str,
    path: &str,
    body: serde_json::Value,
) -> serde_json::Value {
    let request = Request::builder()
        .method(method)
        .uri(ws_path(path))
        .header("authorization", format!("Bearer {}", create_test_jwt()))
        .header("x-csrf-token", TEST_CSRF_TOKEN)
        .header("cookie", TEST_CSRF_COOKIE)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app::build_app(state.clone(), &ApiConfig::for_test())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes).unwrap();
    assert!(status.is_success(), "{method} {path}: {status} {body}");
    body
}

#[tokio::test]
async fn a_workflow_says_whether_it_starts_and_what_to_check_if_not() {
    let (mut state, handles) = create_state_with_port_handles().await;
    let nodes: Vec<_> = ["a", "b", "c", "d"]
        .iter()
        .map(|id| {
            serde_json::json!({
                "id": id, "name": id, "plugin_key": "core", "action_key": "echo"
            })
        })
        .collect();
    let create = serde_json::json!({
        "name": "Echoes", "definition": { "nodes": nodes, "connections": [] }
    });
    let created = send(&state, "POST", "/workflows", create).await;
    assert_eq!(created["state"], "inactive");
    let workflow = format!("/workflows/{}", created["id"].as_str().unwrap());

    /// The state in the list and in the workflow itself.
    async fn states(state: &AppState, workflow: &str) -> [serde_json::Value; 2] {
        let mut list = send(state, "GET", "/workflows", serde_json::Value::Null).await;
        assert_eq!(list["total"], 1);
        let one = send(state, "GET", workflow, serde_json::Value::Null).await;
        [list["workflows"][0].take(), one]
    }
    for shown in states(&state, &workflow).await {
        assert_eq!(shown["state"], "inactive");
        assert!(shown.get("errors").is_none(), "{shown}");
    }

    let activate = format!("{workflow}/activate");
    let activated = send(&state, "POST", &activate, serde_json::Value::Null).await;
    assert_eq!(activated["state"], "active");
    let this_build = state.workflow_start.clone();
    for starts in [this_build, Some(handles.start_on_another_build("1.1.0"))] {
        state.workflow_start = starts;
        for shown in states(&state, &workflow).await {
            assert_eq!(shown["state"], "active");
            assert!(shown.get("errors").is_none(), "{shown}");
        }
    }

    state.workflow_start = Some(handles.start_on_another_build("2.0.0"));
    let [listed, one] = states(&state, &workflow).await;
    let paths = |shown: &serde_json::Value| -> Vec<_> {
        assert_eq!(shown["state"], "needs_activation");
        let errors = shown["errors"].as_array().unwrap();
        errors.iter().map(|error| error["path"].clone()).collect()
    };
    assert_eq!(
        paths(&one),
        ["a", "b", "c", "d"].map(|id| format!("/nodes/{id}/action_key"))
    );
    assert_eq!(paths(&listed), paths(&one)[..3], "a list stays short");

    state.workflow_start = None;
    for shown in states(&state, &workflow).await {
        assert!(shown.get("state").is_none(), "{shown}");
    }

    let rename = serde_json::json!({ "name": "Renamed" });
    let saved = send(&state, "PUT", &workflow, rename).await;
    assert_eq!(saved["state"], "inactive");
}

#[tokio::test]
async fn an_execution_says_what_keeps_it_from_going_on_after_an_update() {
    let (mut state, handles) = create_state_with_port_handles().await;
    let workflow = nebula_core::WorkflowId::new();
    handles
        .seed_workflow(workflow, make_valid_workflow_definition(&workflow))
        .await;
    publish(&state, workflow, 1).await;
    let start = format!("/workflows/{workflow}/executions");
    let started = send(&state, "POST", &start, serde_json::json!({})).await;
    let execution = format!("/executions/{}", started["id"].as_str().unwrap());
    let read =
        async |state: &AppState| send(state, "GET", &execution, serde_json::Value::Null).await;

    for service in [None, Some(handles.carry_over_on_another_build("1.1.0"))] {
        state.execution_carry_over = service;
        let shown = read(&state).await;
        assert!(shown.get("blocked_by").is_none(), "{shown}");
    }

    state.execution_carry_over = Some(handles.carry_over_on_another_build("2.0.0"));
    let shown = read(&state).await;
    let [place] = shown["blocked_by"].as_array().unwrap().as_slice() else {
        panic!("one node is in the way: {shown}");
    };
    assert!(place["path"].as_str().unwrap().ends_with("/action_key"));
    assert!(
        place["remediation"]
            .as_str()
            .unwrap()
            .contains("cancel the execution"),
        "{place}"
    );
    assert_eq!(shown["status"], "created");
}
