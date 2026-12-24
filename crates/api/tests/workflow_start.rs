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

async fn answer(
    state: &AppState,
    method: &str,
    path: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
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
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn send(
    state: &AppState,
    method: &str,
    path: &str,
    body: serde_json::Value,
) -> serde_json::Value {
    let (status, body) = answer(state, method, path, body).await;
    assert!(status.is_success(), "{method} {path}: {status} {body}");
    body
}

async fn read(state: &AppState, path: &str) -> serde_json::Value {
    send(state, "GET", path, serde_json::Value::Null).await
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
    assert!(saved.get("state").is_none(), "{saved}");
    assert_eq!(saved["has_draft"], true);
}

#[tokio::test]
async fn a_save_leaves_the_activated_version_in_use() {
    let (mut state, handles) = create_state_with_port_handles().await;
    let echo = |id: &str| {
        serde_json::json!({
            "id": id, "name": id, "plugin_key": "core", "action_key": "echo"
        })
    };
    let one_node = serde_json::json!({ "nodes": [echo("a")], "connections": [] });
    let two_nodes = serde_json::json!({ "nodes": [echo("a"), echo("b")], "connections": [] });
    let save = |name: &str, definition: &serde_json::Value| serde_json::json!({ "name": name, "definition": definition });
    let nothing = || serde_json::Value::Null;
    let created = send(&state, "POST", "/workflows", save("First", &one_node)).await;
    let id: nebula_core::WorkflowId = created["id"].as_str().unwrap().parse().unwrap();
    let workflow = format!("/workflows/{id}");
    let active = format!("{workflow}/active");
    let activate = format!("{workflow}/activate");
    let deactivate = format!("{workflow}/deactivate");
    let nodes = |shown: &serde_json::Value| shown["definition"]["nodes"].as_array().unwrap().len();
    let version_of_a_run = async |state: &AppState| {
        let (status, run) = request(state, id, "executions", None, nothing()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{run}");
        let run = run["id"].as_str().unwrap().parse().unwrap();
        let (_, state) = handles.execution_state(run).await.unwrap();
        state["workflow_version_number"].clone()
    };

    // Nothing is in use yet.
    let (status, _) = answer(&state, "GET", &active, nothing()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let saved = send(&state, "PUT", &workflow, save("First", &one_node)).await;
    assert_eq!(saved["state"], "inactive");
    assert!(saved.get("has_draft").is_none(), "{saved}");

    send(&state, "POST", &activate, nothing()).await;
    let in_use = version_of_a_run(&state).await;
    let first = read(&state, &active).await;
    assert_eq!(first["name"], "First");

    // Two saves in a row, as an editor makes them. The second one adds to the
    // draft, not to the activated version.
    send(&state, "PUT", &workflow, save("Second", &one_node)).await;
    let only_nodes = serde_json::json!({ "definition": two_nodes });
    let saved = send(&state, "PUT", &workflow, only_nodes).await;
    let mut list = read(&state, "/workflows").await;
    for shown in [
        saved.clone(),
        read(&state, &workflow).await,
        list["workflows"][0].take(),
    ] {
        assert_eq!(shown["name"], "Second");
        assert_eq!(shown["state"], "active");
        assert_eq!(shown["has_draft"], true);
    }
    assert_eq!(nodes(&read(&state, &workflow).await), 2);
    let shown = read(&state, &active).await;
    assert_eq!(shown["definition"], first["definition"]);
    assert_eq!(shown["name"], "First");
    assert_eq!(shown["has_draft"], true);
    assert_eq!(shown["revision"], saved["revision"]);
    assert_eq!(version_of_a_run(&state).await, in_use);

    // A build that the activated version does not fit says so, with the draft.
    let this_build = state.workflow_start.clone();
    state.workflow_start = Some(handles.start_on_another_build("2.0.0"));
    let shown = read(&state, &workflow).await;
    assert_eq!(shown["state"], "needs_activation");
    assert_eq!(shown["errors"].as_array().unwrap().len(), 1, "{shown}");
    assert_eq!(shown["has_draft"], true);
    state.workflow_start = this_build;

    // Saving what is in use leaves nothing to activate.
    let back = serde_json::json!({
        "nodes": shown_nodes(&first), "connections": first["definition"]["connections"]
    });
    let saved = send(&state, "PUT", &workflow, save("First", &back)).await;
    assert_eq!(saved["state"], "active");
    assert!(saved.get("has_draft").is_none(), "{saved}");

    // A draft that is not yet a workflow is one all the same.
    let unfinished = serde_json::json!({ "nodes": [{ "id": "a" }], "connections": [] });
    let saved = send(&state, "PUT", &workflow, save("Second", &unfinished)).await;
    assert_eq!(
        (&saved["state"], &saved["has_draft"]),
        (&"active".into(), &true.into())
    );
    let (status, _) = answer(&state, "POST", &activate, nothing()).await;
    assert!(status.is_client_error(), "{status}");

    // Discarded, it takes with it what the activated version does not have.
    let mut more = two_nodes.clone();
    more["trigger_bindings"] = serde_json::json!([
        { "id": "later", "plugin_key": "core", "action_key": "later" }
    ]);
    let more = serde_json::json!({ "description": "New", "definition": more });
    let saved = send(&state, "PUT", &workflow, more).await;
    let draft = format!("{workflow}/draft");
    let stale = format!("{draft}?expected_revision=1");
    let (status, _) = answer(&state, "DELETE", &stale, nothing()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let reviewed = format!("{draft}?expected_revision={}", saved["revision"]);
    let discarded = send(&state, "DELETE", &reviewed, nothing()).await;
    assert_eq!(discarded["definition"], first["definition"]);
    assert_eq!(discarded["state"], "active");
    assert!(discarded.get("description").is_none(), "{discarded}");
    assert_eq!(read(&state, &workflow).await, discarded);
    assert_eq!(send(&state, "DELETE", &draft, nothing()).await, discarded);
    assert_eq!(version_of_a_run(&state).await, in_use);

    send(&state, "PUT", &workflow, save("Second", &two_nodes)).await;
    let activated = send(&state, "POST", &activate, nothing()).await;
    assert!(activated.get("has_draft").is_none(), "{activated}");
    let shown = read(&state, &active).await;
    assert_eq!((shown["name"].as_str(), nodes(&shown)), (Some("Second"), 2));
    assert!(shown.get("has_draft").is_none(), "{shown}");
    assert_ne!(version_of_a_run(&state).await, in_use);

    // Turned off, it keeps what was saved last.
    let saved = send(&state, "PUT", &workflow, save("Third", &one_node)).await;
    let stale = format!("{deactivate}?expected_revision=1");
    let (status, _) = answer(&state, "POST", &stale, nothing()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let reviewed = format!("{deactivate}?expected_revision={}", saved["revision"]);
    let stopped = send(&state, "POST", &reviewed, nothing()).await;
    assert_eq!(stopped["state"], "inactive");
    let shown = read(&state, &workflow).await;
    assert_eq!(shown["state"], "inactive");
    assert_eq!((shown["name"].as_str(), nodes(&shown)), (Some("Third"), 1));
    assert!(shown.get("has_draft").is_none(), "{shown}");
    let (status, _) = request(&state, id, "executions", None, nothing()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = answer(&state, "GET", &active, nothing()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    send(&state, "POST", &deactivate, nothing()).await;
    send(&state, "DELETE", &draft, nothing()).await;
    assert_eq!(read(&state, &workflow).await, shown);
}

fn shown_nodes(shown: &serde_json::Value) -> serde_json::Value {
    shown["definition"]["nodes"].clone()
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
