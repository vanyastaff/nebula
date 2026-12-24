//! Moving a node to the version of its action that the server has.

mod common;

use axum::{body::Body, http::Request};
use common::*;
use nebula_api::{ApiConfig, AppState, app};
use pretty_assertions::assert_eq;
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

/// An exchange that has to succeed.
async fn ok(state: &AppState, method: &str, path: &str, body: Value) -> Value {
    let (status, answer) = exchange(state, method, path, body).await;
    assert!((200..300).contains(&status), "{status}: {answer}");
    answer
}

fn letter(parameters: &Value) -> Value {
    json!({
        "id": "letter",
        "name": "Letter",
        "plugin_key": "core",
        "action_key": "letter",
        "description": "Kept as it is",
        "parameters": parameters,
    })
}

/// A saved workflow with a node of `core.letter`, filled in for version 1.
struct Letter {
    state: AppState,
    handles: PortHandles,
    path: String,
}

impl Letter {
    async fn saved(parameters: Value) -> Self {
        Self::saved_with(json!([letter(&parameters)])).await
    }

    async fn saved_with(nodes: Value) -> Self {
        let (state, handles) = create_state_with_port_handles().await;
        let id = nebula_core::WorkflowId::new();
        let mut definition = make_valid_workflow_definition(&id);
        definition["nodes"] = nodes;
        handles.seed_workflow(id, definition).await;
        let path = format!("/workflows/{id}");
        Self {
            state,
            handles,
            path,
        }
    }

    /// Activated on version 1, before the server has version 2.
    async fn activated(parameters: Value) -> Self {
        let mut letter = Self::saved(parameters).await;
        letter.activate().await;
        letter.handles.update_server(&mut letter.state, "2.0.0");
        letter
    }

    /// As [`activated`](Self::activated), by a server before 0.47: it did not
    /// write the version into the nodes.
    async fn activated_by_an_older_server(nodes: Value) -> Self {
        let mut letter = Self::saved_with(nodes).await;
        letter.activate().await;
        letter.handles.update_server(&mut letter.state, "2.0.0");
        let mut definition = letter.active().await["definition"].clone();
        for node in definition["nodes"].as_array_mut().unwrap() {
            let node = node.as_object_mut().unwrap();
            assert_eq!(node.remove("form_version"), Some(json!("1.0.0")));
        }
        letter.handles.replace_activated_definition(definition);
        letter
    }

    async fn activate(&self) -> Value {
        let path = format!("{}/activate", self.path);
        ok(&self.state, "POST", &path, Value::Null).await
    }

    async fn get(&self) -> Value {
        ok(&self.state, "GET", &self.path, Value::Null).await
    }

    async fn active(&self) -> Value {
        let path = format!("{}/active", self.path);
        ok(&self.state, "GET", &path, Value::Null).await
    }

    async fn upgrade(&self, body: Value) -> (u16, Value) {
        let path = format!("{}/nodes/letter/upgrade", self.path);
        exchange(&self.state, "POST", &path, body).await
    }
}

fn first_version() -> Value {
    json!({
        "data": { "subject": null, "format": "markdown" },
        "sources": [{ "kind": "template", "path": "/subject", "text": "Order {{ $input.id }}" }],
    })
}

fn second_version() -> Value {
    json!({
        "data": { "message": { "title": null }, "format": "md" },
        "sources": [
            { "kind": "template", "path": "/message/title", "text": "Order {{ $input.id }}" },
        ],
    })
}

fn code(refused: &Value) -> &str {
    refused["errors"][0]["code"].as_str().unwrap_or_default()
}

#[tokio::test]
async fn a_preview_shows_the_new_parameters_and_saves_nothing() {
    let letter = Letter::activated(first_version()).await;
    let before = letter.get().await;
    assert_eq!(before["state"], "needs_activation");
    assert_eq!(
        before["outdated_nodes"],
        json!([{
            "node": "letter",
            "action_key": "core.letter",
            "from_version": "1.0.0",
            "to_version": "2.0.0",
            "can_upgrade": true,
        }])
    );

    let revision = &before["revision"];
    let (status, preview) = letter
        .upgrade(json!({ "expected_revision": revision }))
        .await;
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["parameters"], second_version());
    assert_eq!(
        preview["changes"],
        json!([
            { "op": "move", "from": "/subject", "to": "/message/title" },
            { "op": "replace_value", "path": "/format" },
        ])
    );
    let [error] = preview["errors"].as_array().unwrap().as_slice() else {
        panic!("expected one field to fill in: {preview}");
    };
    assert_eq!(error["path"], "/nodes/letter/parameters/channel");
    assert_eq!(error["rule"], "required");
    assert_eq!(
        (&preview["from_version"], &preview["to_version"]),
        (&json!("1.0.0"), &json!("2.0.0"))
    );
    assert_eq!(preview["applied"], false);
    assert_eq!(preview.get("document"), None);
    assert_eq!(letter.get().await, before);
}

#[tokio::test]
async fn an_activated_workflow_gets_a_draft_that_can_be_finished_and_activated() {
    let letter = Letter::activated(first_version()).await;
    let active = letter.active().await;
    let revision = active["revision"].as_u64().unwrap();
    let (status, applied) = letter
        .upgrade(json!({ "expected_revision": revision, "apply": true }))
        .await;
    assert_eq!(status, 200, "{applied}");
    assert_eq!(applied["applied"], true);

    let saved = letter.get().await;
    assert_eq!(applied["document"], saved);
    assert_eq!(saved["revision"], revision + 1);
    assert_eq!(saved["has_draft"], true);
    assert_eq!(saved.get("outdated_nodes"), None);
    let mut node = active["definition"]["nodes"][0].clone();
    node["parameters"] = second_version();
    node["form_version"] = json!("2.0.0");
    assert_eq!(saved["definition"]["nodes"], json!([node]));
    assert_ne!(
        saved["definition"]["updated_at"],
        active["definition"]["updated_at"]
    );
    let still_active = letter.active().await;
    assert_eq!(still_active["definition"], active["definition"]);
    assert_eq!(still_active["outdated_nodes"][0]["node"], "letter");

    // A second time there is nothing left to do.
    let (status, again) = letter
        .upgrade(json!({ "expected_revision": revision + 1, "apply": true }))
        .await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["applied"], false);
    assert_eq!(again["changes"], json!([]));
    assert_eq!(again["parameters"], second_version());
    assert_eq!(letter.get().await, saved);

    node["parameters"]["data"]["channel"] = json!("mail");
    let update = json!({ "definition": { "nodes": [node] } });
    ok(&letter.state, "PUT", &letter.path, update).await;
    letter.activate().await;
    assert_eq!(letter.get().await["state"], "active");
    let execute = format!("{}/execute", letter.path);
    ok(&letter.state, "POST", &execute, json!({})).await;
}

#[tokio::test]
async fn a_workflow_that_is_not_activated_is_replaced() {
    let mut letter = Letter::saved(first_version()).await;
    letter.handles.update_server(&mut letter.state, "2.3.0");
    // Nobody recorded for which version the node was filled in.
    assert_eq!(letter.get().await.get("outdated_nodes"), None);
    let mut request = json!({ "expected_revision": 1, "apply": true });
    let (status, refused) = letter.upgrade(request.clone()).await;
    assert_eq!(status, 422);
    assert_eq!(
        refused["type"],
        "https://nebula.dev/problems/node-upgrade-unavailable"
    );
    assert_eq!(code(&refused), "PLUGIN_NODE_UPGRADE:VERSION_UNKNOWN");
    assert_eq!(refused["errors"][0]["path"], "/nodes/letter/form_version");

    request["from_version"] = json!("1.4.2");
    let (status, applied) = letter.upgrade(request).await;
    assert_eq!(status, 200, "{applied}");
    assert_eq!(applied["from_version"], "1.4.2");
    let saved = letter.get().await;
    assert_eq!(saved["state"], "inactive");
    assert_eq!(saved.get("has_draft"), None);
    let node = &saved["definition"]["nodes"][0];
    assert_eq!(node["parameters"], second_version());
    assert_eq!(node["form_version"], "2.3.0");
}

#[tokio::test]
async fn a_workflow_that_an_older_server_activated_has_its_versions_in_the_plan() {
    let nodes = json!([letter(&first_version())]);
    let letter = Letter::activated_by_an_older_server(nodes).await;
    let read = letter.get().await;
    let node = &read["definition"]["nodes"][0];
    assert_eq!(node.get("form_version"), None);
    assert_eq!(read["outdated_nodes"][0]["from_version"], "1.0.0");
    let revision = &read["revision"];
    let (status, preview) = letter
        .upgrade(json!({ "expected_revision": revision }))
        .await;
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["parameters"], second_version());
}

/// Nobody finds the activated plan any more when the workflow is turned off.
#[tokio::test]
async fn turning_a_workflow_off_keeps_the_versions_of_its_nodes() {
    let nodes = json!([letter(&first_version())]);
    let letter = Letter::activated_by_an_older_server(nodes).await;
    let before = letter.get().await;
    let path = format!("{}/deactivate", letter.path);
    ok(&letter.state, "POST", &path, Value::Null).await;
    let after = letter.get().await;
    assert_eq!(after["state"], "inactive");
    assert_eq!(after["outdated_nodes"], before["outdated_nodes"]);
    let mut nodes = before["definition"]["nodes"].clone();
    nodes[0]["form_version"] = json!("1.0.0");
    assert_eq!(after["definition"]["nodes"], nodes);
}

/// A person turns off the one node that does not fit, to get the others running.
#[tokio::test]
async fn an_activation_keeps_the_version_of_a_node_that_is_disabled_in_it() {
    let mut echo = letter(&json!({}));
    echo["id"] = json!("echo");
    echo["action_key"] = json!("echo");
    let nodes = json!([letter(&first_version()), echo]);
    let letter = Letter::activated_by_an_older_server(nodes).await;
    let mut nodes = letter.get().await["definition"]["nodes"].clone();
    nodes[0]["enabled"] = json!(false);
    let update = json!({ "definition": { "nodes": nodes } });
    ok(&letter.state, "PUT", &letter.path, update).await;
    letter.activate().await;
    letter.handles.keep_activated_definition();

    let read = letter.get().await;
    assert_eq!(read["state"], "active");
    assert_eq!(read["definition"]["nodes"][0]["form_version"], "1.0.0");
    assert_eq!(read["definition"]["nodes"][1]["form_version"], "2.0.0");
    assert_eq!(read["outdated_nodes"][0]["node"], "letter");
    assert_eq!(read["outdated_nodes"][0]["can_upgrade"], true);
}

/// An editor of before 0.47 sends back all it knows of a node.
#[tokio::test]
async fn an_edit_keeps_the_version_that_the_editor_left_out() {
    let letter = Letter::activated(first_version()).await;
    let revision = letter.get().await["revision"].as_u64().unwrap();
    let request = json!({ "expected_revision": revision, "apply": true });
    let (_, applied) = letter.upgrade(request).await;
    let mut nodes = applied["document"]["definition"]["nodes"].clone();
    let node = nodes[0].as_object_mut().unwrap();
    assert_eq!(node.remove("form_version"), Some(json!("2.0.0")));
    node.insert("description".to_owned(), json!("Edited"));

    let mut update = json!({
        "definition": { "nodes": nodes },
        "expected_revision": revision + 1,
    });
    let saved = ok(&letter.state, "PUT", &letter.path, update.clone()).await;
    let node = &saved["definition"]["nodes"][0];
    assert_eq!(node["form_version"], "2.0.0");
    assert_eq!(node["description"], "Edited");
    assert_eq!(saved.get("outdated_nodes"), None);

    // It is another node, or a document of which nobody says what it was before.
    update["expected_revision"] = json!(revision + 2);
    update["definition"]["nodes"][0]["action_key"] = json!("echo");
    let saved = ok(&letter.state, "PUT", &letter.path, update.clone()).await;
    let node = &saved["definition"]["nodes"][0];
    assert_eq!(node.get("form_version"), None);
    update.as_object_mut().unwrap().remove("expected_revision");
    update["definition"]["nodes"][0]["action_key"] = json!("letter");
    let saved = ok(&letter.state, "PUT", &letter.path, update).await;
    assert_eq!(saved["outdated_nodes"][0]["from_version"], "1.0.0");
}

/// The person has seen what version 2.0.0 makes of the node. The server was
/// updated since, or the request reached another one.
#[tokio::test]
async fn another_version_than_the_one_of_the_preview_is_a_conflict() {
    let mut letter = Letter::activated(first_version()).await;
    let before = letter.get().await;
    let request = json!({
        "expected_revision": before["revision"], "apply": true, "to_version": "2.0.0",
    });
    for version in ["2.1.0", "1.4.0"] {
        letter.handles.update_server(&mut letter.state, version);
        let (status, refused) = letter.upgrade(request.clone()).await;
        assert_eq!(status, 409, "{refused}");
        assert_eq!(letter.get().await["revision"], before["revision"]);
    }
    letter.handles.update_server(&mut letter.state, "2.0.0");
    let (status, applied) = letter.upgrade(request).await;
    assert_eq!(status, 200, "{applied}");
    assert_eq!(applied["applied"], true);
}

/// An editor of before does not know the version and does not send it back.
#[tokio::test]
async fn the_version_of_the_form_alone_does_not_make_a_draft() {
    let mut letter = Letter::saved(first_version()).await;
    letter.activate().await;
    let mut nodes = letter.get().await["definition"]["nodes"].clone();
    for version in [Value::Null, json!("1.7.0")] {
        nodes[0]["form_version"] = version;
        let update = json!({ "definition": { "nodes": nodes } });
        let saved = ok(&letter.state, "PUT", &letter.path, update).await;
        assert_eq!(saved.get("has_draft"), None, "{saved}");
    }
    letter.handles.update_server(&mut letter.state, "2.0.0");
    nodes[0]["form_version"] = json!("2.0.0");
    let update = json!({ "definition": { "nodes": nodes } });
    let saved = ok(&letter.state, "PUT", &letter.path, update).await;
    assert_eq!(saved["has_draft"], true);
}

/// The steps would still change a node of an active workflow. Its plan says the
/// version of the action that runs it, not the one of its parameters.
#[tokio::test]
async fn an_older_version_in_an_active_workflow_outlives_an_editor_that_does_not_know_it() {
    let mut node = letter(&second_version());
    node["parameters"]["data"]["channel"] = json!("mail");
    let mut letter = Letter::saved_with(json!([node.clone()])).await;
    letter.handles.update_server(&mut letter.state, "2.0.0");
    letter.activate().await;
    let mut definition = letter.active().await["definition"].clone();
    definition["nodes"][0]["form_version"] = json!("1.0.0");
    letter.handles.replace_activated_definition(definition);
    let outdated = letter.get().await["outdated_nodes"].clone();
    assert_eq!(outdated[0]["from_version"], "1.0.0");

    let update = json!({ "definition": { "nodes": [node] } });
    let saved = ok(&letter.state, "PUT", &letter.path, update.clone()).await;
    let revision = &saved["revision"];
    let node = &saved["definition"]["nodes"][0];
    assert_eq!(node.get("form_version"), None);
    assert_eq!(saved["outdated_nodes"], outdated);
    let (_, preview) = letter
        .upgrade(json!({ "expected_revision": revision }))
        .await;
    assert_eq!(preview["from_version"], "1.0.0");

    // Somebody has looked at the node and says that it is for this version.
    let request = json!({ "expected_revision": revision, "from_version": "2.0.0", "apply": true });
    let (_, applied) = letter.upgrade(request).await;
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["changes"], json!([]));
    assert_eq!(letter.get().await.get("outdated_nodes"), None);

    ok(&letter.state, "PUT", &letter.path, update).await;
    let path = format!("{}/deactivate", letter.path);
    ok(&letter.state, "POST", &path, Value::Null).await;
    assert_eq!(letter.get().await["outdated_nodes"], outdated);
}

#[tokio::test]
async fn a_text_of_a_field_that_holds_a_secret_now_is_dropped() {
    const PASSWORD: &str = "hunter2-must-not-be-stored";
    let mut parameters = first_version();
    parameters["data"]["password"] = json!(PASSWORD);
    let letter = Letter::activated(parameters).await;
    let (status, applied) = letter
        .upgrade(json!({ "expected_revision": 2, "apply": true }))
        .await;
    assert_eq!(status, 200, "{applied}");
    let changes = applied["changes"].as_array().unwrap();
    let dropped = json!({ "op": "drop_secret", "path": "/password" });
    assert_eq!(changes.last(), Some(&dropped));
    assert!(!applied.to_string().contains(PASSWORD));
    assert!(!letter.get().await.to_string().contains(PASSWORD));
}

#[tokio::test]
async fn the_other_nodes_of_an_unfinished_draft_are_not_in_the_way() {
    let mut node = letter(&first_version());
    node["form_version"] = json!("1.0.0");
    node["enabled"] = json!(false);
    let mut letter = Letter::saved_with(json!([
        { "id": "unfinished" },
        node,
        { "id": "other", "plugin_key": "none", "action_key": "missing" },
    ]))
    .await;
    letter.handles.update_server(&mut letter.state, "2.0.0");
    let before = letter.get().await;
    let (status, applied) = letter
        .upgrade(json!({ "expected_revision": 1, "apply": true }))
        .await;
    assert_eq!(status, 200, "{applied}");
    let mut nodes = before["definition"]["nodes"].clone();
    nodes[1]["parameters"] = second_version();
    nodes[1]["form_version"] = json!("2.0.0");
    assert_eq!(applied["document"]["definition"]["nodes"], nodes);
}

#[tokio::test]
async fn an_action_that_does_not_say_how_leaves_the_node_as_it_is() {
    let mut nodes = json!([letter(&json!({})), letter(&json!({}))]);
    nodes[0]["action_key"] = json!("echo");
    nodes[0]["form_version"] = json!("1.0.0");
    nodes[1]["id"] = json!("newer");
    nodes[1]["form_version"] = json!("3.1.0");
    let mut letter = Letter::saved_with(nodes).await;
    letter.handles.update_server(&mut letter.state, "2.0.0");
    let before = letter.get().await;
    for node in before["outdated_nodes"].as_array().unwrap() {
        assert_eq!(node["can_upgrade"], false, "{node}");
    }
    let request = json!({ "expected_revision": 1, "apply": true });
    let (status, refused) = letter.upgrade(request.clone()).await;
    assert_eq!(status, 422);
    assert_eq!(code(&refused), "PLUGIN_NODE_UPGRADE:NOT_DESCRIBED");
    let path = format!("{}/nodes/newer/upgrade", letter.path);
    let (status, refused) = exchange(&letter.state, "POST", &path, request).await;
    assert_eq!(status, 422);
    assert_eq!(code(&refused), "PLUGIN_NODE_UPGRADE:INSTALLED_IS_OLDER");

    // Who has seen a preview for another version has to look again first.
    for (node, version, expected) in [
        ("letter", "2.0.0", 422),
        ("letter", "1.8.0", 409),
        ("newer", "3.2.0", 409),
    ] {
        let path = format!("{}/nodes/{node}/upgrade", letter.path);
        let request = json!({ "expected_revision": 1, "to_version": version });
        let (status, refused) = exchange(&letter.state, "POST", &path, request).await;
        assert_eq!(status, expected, "{node} {version}: {refused}");
    }
    assert_eq!(letter.get().await, before);
}

#[tokio::test]
async fn a_request_that_does_not_fit_changes_nothing() {
    let mut twice = json!([letter(&first_version()), letter(&first_version())]);
    twice[1]["id"] = json!("broken");
    twice[1]["parameters"] = json!({ "subject": "Hello" });
    let letter = Letter::saved_with(twice.clone()).await;
    let nowhere = format!("/workflows/{}", nebula_core::WorkflowId::new());
    let fits = json!({ "expected_revision": 1, "apply": true });
    let mut misspelled = fits.clone();
    misspelled["applies"] = json!(true);
    let mut no_version = fits.clone();
    no_version["from_version"] = json!("one");
    let mut no_line = fits.clone();
    no_line["to_version"] = json!("2.x");
    for (path, body, expected) in [
        (format!("{nowhere}/nodes/letter/upgrade"), &fits, 404),
        (format!("{}/nodes/none/upgrade", letter.path), &fits, 404),
        (format!("{}/nodes/broken/upgrade", letter.path), &fits, 400),
        (
            format!("{}/nodes/letter/upgrade", letter.path),
            &json!({ "expected_revision": 7 }),
            409,
        ),
        (
            format!("{}/nodes/letter/upgrade", letter.path),
            &misspelled,
            422,
        ),
        (
            format!("{}/nodes/letter/upgrade", letter.path),
            &no_version,
            400,
        ),
        (
            format!("{}/nodes/letter/upgrade", letter.path),
            &no_line,
            400,
        ),
    ] {
        let (status, refused) = exchange(&letter.state, "POST", &path, body.clone()).await;
        assert_eq!(status, expected, "{path} {body}: {refused}");
    }

    // Which of the two is meant?
    twice[1] = twice[0].clone();
    let letter = Letter::saved_with(twice).await;
    let (status, refused) = letter.upgrade(fits).await;
    assert_eq!(status, 422, "{refused}");
    assert_eq!(letter.get().await["revision"], 1);
}
