//! The hosts a credential may be sent to, through the authenticated HTTP
//! boundary: who may take hosts away and who may add some.
mod common;

use std::{str::FromStr, sync::Arc};

use axum::{Router, http::StatusCode};
use common::{
    TEST_ORG, TEST_WS, create_state_with_queue,
    http_helpers::{auth_get, auth_json, body_string},
    me_support::jwt_for,
    ws_path,
};
use nebula_api::{
    ApiConfig, app,
    domain::{
        auth::backend::{
            AuthBackend, CreatePatParams, InMemoryAuthBackend, SignupRequest, dto::SecretString,
        },
        org::InMemoryMembershipStore,
    },
    state::MembershipStore,
};
use nebula_core::{OrgRole, Principal, UserId, WorkspaceRole};
use serde_json::{Value, json};
use tower::ServiceExt;

const ANOTHER_ORIGIN: &str = "https://attacker.example";

/// A workspace with one credential, seen by users of different roles.
struct Workspace {
    router: Router,
    admin: String,
    editor: String,
    viewer: String,
    /// A token of the administrator with the scope of an editor.
    limited_token: String,
    /// A token of the administrator that may add hosts.
    hosts_token: String,
    hosts: String,
    credential: String,
}

impl Workspace {
    async fn new() -> Self {
        let backend = Arc::new(InMemoryAuthBackend::new());
        let owner = backend
            .register_user(SignupRequest {
                email: "hosts-e2e@nebula.dev".to_owned(),
                password: SecretString::new("hunter22".to_owned()),
                display_name: "Hosts E2E".to_owned(),
            })
            .await
            .expect("registers");
        let mut tokens = Vec::new();
        for scopes in [
            &["credentials:read", "credentials:write"][..],
            &["credentials:read", "credentials:write", "credentials:hosts"],
        ] {
            let token = backend
                .create_pat(
                    &owner.user_id,
                    CreatePatParams {
                        name: "hosts-e2e".to_owned(),
                        scopes: scopes.iter().map(|&scope| scope.to_owned()).collect(),
                        ttl_seconds: None,
                    },
                )
                .await
                .expect("a token");
            tokens.push(token.plaintext);
        }
        let owner = UserId::from_str(&owner.user_id).expect("user id");
        let (editor, viewer) = (UserId::new(), UserId::new());

        let org = TEST_ORG.parse().expect("org id");
        let members = InMemoryMembershipStore::new();
        for (user, role) in [
            (owner, WorkspaceRole::WorkspaceAdmin),
            (editor, WorkspaceRole::WorkspaceEditor),
            (viewer, WorkspaceRole::WorkspaceViewer),
        ] {
            let user = Principal::User(user);
            members
                .seed_for_test(org, user.clone(), OrgRole::OrgMember)
                .await;
            members
                .upsert_workspace_member(org, TEST_WS.parse().expect("ws id"), &user, role)
                .await
                .expect("a member of the workspace");
        }

        let (state, _) = create_state_with_queue().await;
        let backend: Arc<dyn AuthBackend> = backend;
        let router = app::build_app(
            state
                .with_auth_backend(backend)
                .with_membership_store(Arc::new(members)),
            &ApiConfig::for_test(),
        );
        let [limited_token, hosts_token] = tokens.try_into().expect("two tokens");
        let mut workspace = Self {
            router,
            admin: jwt_for(&owner.to_string()),
            editor: jwt_for(&editor.to_string()),
            viewer: jwt_for(&viewer.to_string()),
            limited_token,
            hosts_token,
            hosts: String::new(),
            credential: String::new(),
        };
        let (status, created) = workspace
            .send(
                &workspace.editor,
                "POST",
                &ws_path("/credentials"),
                &json!({
                    "credential_key": "bearer_token",
                    "name": "Service",
                    "data": {"token": "secret-canary"},
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let id = created["id"].as_str().expect("id");
        workspace.credential = ws_path(&format!("/credentials/{id}"));
        workspace.hosts = format!("{}/hosts", workspace.credential);
        workspace
    }

    async fn send(
        &self,
        token: &str,
        method: &str,
        path: &str,
        body: &Value,
    ) -> (StatusCode, Value) {
        let request = if method == "GET" {
            auth_get(path, token)
        } else {
            auth_json(method, path, token, body)
        };
        let response = self.router.clone().oneshot(request).await.expect("answers");
        let status = response.status();
        let raw = body_string(response).await;
        assert!(!raw.contains("secret-canary"), "a secret in the answer");
        (status, serde_json::from_str(&raw).unwrap_or(Value::Null))
    }

    async fn put(&self, token: &str, hosts: &[&str]) -> (StatusCode, Value) {
        self.send(token, "PUT", &self.hosts, &json!({ "hosts": hosts }))
            .await
    }

    async fn delete(&self, token: &str) -> (StatusCode, Value) {
        self.send(token, "DELETE", &self.hosts, &json!({})).await
    }

    /// The list as anyone in the workspace reads it.
    async fn stored(&self) -> Value {
        let (status, body) = self
            .send(&self.viewer, "GET", &self.hosts, &Value::Null)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["hosts"].clone()
    }
}

#[tokio::test]
async fn an_editor_takes_hosts_away_and_an_administrator_adds_them() {
    let workspace = Workspace::new().await;
    assert_eq!(workspace.stored().await, Value::Null, "no limit at first");

    // A credential without a list goes anywhere, so any list is narrower.
    let (status, body) = workspace
        .put(&workspace.editor, &["*.Example.com", "api.example.org"])
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["hosts"], json!(["*.example.com", "api.example.org"]));

    let (status, body) = workspace
        .put(&workspace.editor, &["eu.api.example.com"])
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(workspace.stored().await, json!(["eu.api.example.com"]));

    for hosts in [
        &["eu.api.example.com", "attacker.example"][..],
        &["*.example.com"],
        &["attacker.example"],
    ] {
        let (status, body) = workspace.put(&workspace.editor, hosts).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{hosts:?}: {body}");
        let text = body.to_string();
        assert!(text.contains("credentials:hosts"), "{text}");
        assert!(!text.contains("attacker"), "{text}");
    }
    assert_eq!(
        workspace.delete(&workspace.editor).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(workspace.stored().await, json!(["eu.api.example.com"]));

    let (status, body) = workspace
        .put(&workspace.admin, &["*.example.com", "example.com"])
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = workspace.delete(&workspace.admin).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["hosts"], Value::Null);
    assert_eq!(workspace.stored().await, Value::Null);
}

#[tokio::test]
async fn a_token_of_an_administrator_adds_hosts_only_with_the_scope() {
    let workspace = Workspace::new().await;
    let (status, _) = workspace
        .put(&workspace.limited_token, &["api.example.com"])
        .await;
    assert_eq!(status, StatusCode::OK, "a write token may narrow");

    assert_eq!(
        workspace
            .put(&workspace.limited_token, &["attacker.example"])
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        workspace.delete(&workspace.limited_token).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(workspace.stored().await, json!(["api.example.com"]));

    let (status, body) = workspace
        .put(&workspace.hosts_token, &["api.example.com", "example.org"])
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        workspace.delete(&workspace.hosts_token).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_viewer_only_reads_the_list() {
    let workspace = Workspace::new().await;
    assert_eq!(
        workspace
            .put(&workspace.viewer, &["api.example.com"])
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        workspace.delete(&workspace.viewer).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(workspace.stored().await, Value::Null);
}

/// The reason for the list: whoever may edit the credential does not get to
/// send its secret elsewhere by editing it.
#[tokio::test]
async fn an_update_of_the_credential_keeps_the_list() {
    let workspace = Workspace::new().await;
    let (_, body) = workspace.put(&workspace.editor, &["api.example.com"]).await;
    let limited = body["version"].as_u64().expect("a version");

    let (status, updated) = workspace
        .send(
            &workspace.editor,
            "PUT",
            &workspace.credential,
            &json!({"name": "Renamed", "data": {"token": "secret-canary-2"}, "version": limited}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(workspace.stored().await, json!(["api.example.com"]));

    let stale = json!({"hosts": ["api.example.com"], "version": limited});
    let (status, body) = workspace
        .send(&workspace.editor, "PUT", &workspace.hosts, &stale)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
}

#[tokio::test]
async fn what_is_no_list_of_hosts_is_refused_with_its_place() {
    let workspace = Workspace::new().await;
    let many = (0..65).map(|n| format!("h{n}.example")).collect::<Vec<_>>();
    for (hosts, code, pointer) in [
        (json!([]), "hosts_empty", "/hosts"),
        (json!(many), "hosts_too_many", "/hosts"),
        (
            json!(["api.example.com", ANOTHER_ORIGIN]),
            "host_invalid",
            "/hosts/1",
        ),
        (json!(["*"]), "host_invalid", "/hosts/0"),
    ] {
        let (status, body) = workspace
            .send(
                &workspace.admin,
                "PUT",
                &workspace.hosts,
                &json!({ "hosts": hosts }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["errors"][0]["code"], code, "{body}");
        assert_eq!(body["errors"][0]["pointer"], pointer, "{body}");
        assert!(!body.to_string().contains("attacker"), "{body}");
    }
    assert_eq!(workspace.stored().await, Value::Null);

    let missing = ws_path(&format!(
        "/credentials/{}/hosts",
        nebula_core::CredentialId::new()
    ));
    for method in ["GET", "PUT", "DELETE"] {
        let (status, _) = workspace
            .send(
                &workspace.admin,
                method,
                &missing,
                &json!({"hosts": ["api.example.com"]}),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method}");
    }
}
