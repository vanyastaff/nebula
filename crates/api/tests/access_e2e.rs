//! Runtime access-control E2E tests.
//!
//! These tests prove tenant RBAC and PAT grants are both enforced at request
//! time. The route metadata/OpenAPI coverage tests live elsewhere; this file
//! drives real HTTP requests through the app router.

mod common;

use std::{str::FromStr, sync::Arc};

use axum::{
    body::Body,
    http::{Request, Response, StatusCode},
};
use nebula_api::{
    ApiConfig, AppState, app,
    domain::auth::backend::{
        AuthBackend, CreatePatParams, InMemoryAuthBackend, SignupRequest, dto::SecretString,
    },
    error::ApiError,
    state::{
        AddMemberOutcome, MembershipStore, OrgMember, RemoveMemberOutcome,
        TenantMembershipSnapshot, WorkspaceMember,
    },
};
use nebula_core::{OrgId, OrgRole, Principal, ResourceId, UserId, WorkspaceId, WorkspaceRole};
use tower::ServiceExt;

use common::{
    TEST_ORG, TEST_WS, build_me_state, create_state_with_queue, form_fixture, me_support::jwt_for,
    ws_path,
};

#[derive(Clone)]
struct FixedMembershipStore {
    principal: Principal,
    org_role: OrgRole,
    workspace_role: WorkspaceRole,
}

#[async_trait::async_trait]
impl MembershipStore for FixedMembershipStore {
    async fn get_tenant_membership(
        &self,
        org_id: OrgId,
        workspace_id: Option<WorkspaceId>,
        principal: &Principal,
    ) -> Result<TenantMembershipSnapshot, ApiError> {
        let org_matches = org_id == test_org_id() && principal == &self.principal;
        let workspace_matches = workspace_id == Some(test_ws_id()) && org_matches;
        Ok(TenantMembershipSnapshot {
            org_role: org_matches.then_some(self.org_role),
            workspace_role: workspace_matches.then_some(self.workspace_role),
        })
    }

    async fn get_org_role(
        &self,
        org_id: OrgId,
        principal: &Principal,
    ) -> Result<Option<OrgRole>, ApiError> {
        if org_id == test_org_id() && principal == &self.principal {
            Ok(Some(self.org_role))
        } else {
            Ok(None)
        }
    }

    async fn list_members(&self, org_id: OrgId) -> Result<Vec<OrgMember>, ApiError> {
        if org_id == test_org_id() {
            Ok(vec![OrgMember {
                principal: self.principal.clone(),
                role: self.org_role,
            }])
        } else {
            Ok(Vec::new())
        }
    }

    async fn list_workspace_members(
        &self,
        org_id: OrgId,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<WorkspaceMember>, ApiError> {
        if org_id == test_org_id() && workspace_id == test_ws_id() {
            Ok(vec![WorkspaceMember {
                principal: self.principal.clone(),
                role: self.workspace_role,
            }])
        } else {
            Ok(Vec::new())
        }
    }

    async fn upsert_workspace_member(
        &self,
        _org_id: OrgId,
        _workspace_id: WorkspaceId,
        _principal: &Principal,
        _role: WorkspaceRole,
    ) -> Result<(), ApiError> {
        Ok(())
    }

    async fn remove_workspace_member(
        &self,
        _org_id: OrgId,
        _workspace_id: WorkspaceId,
        _principal: &Principal,
    ) -> Result<bool, ApiError> {
        Ok(false)
    }

    async fn add_member_guarded(
        &self,
        _org_id: OrgId,
        _principal: &Principal,
        _role: OrgRole,
    ) -> Result<AddMemberOutcome, ApiError> {
        Ok(AddMemberOutcome::Added)
    }

    async fn remove_member_guarded(
        &self,
        _org_id: OrgId,
        _principal: &Principal,
    ) -> Result<RemoveMemberOutcome, ApiError> {
        Ok(RemoveMemberOutcome::NotFound)
    }

    async fn list_orgs_for_principal(
        &self,
        principal: &Principal,
    ) -> Result<Vec<(OrgId, OrgRole)>, ApiError> {
        if principal == &self.principal {
            Ok(vec![(test_org_id(), self.org_role)])
        } else {
            Ok(Vec::new())
        }
    }
}

fn test_org_id() -> OrgId {
    TEST_ORG.parse().expect("TEST_ORG must be a valid OrgId")
}

fn test_ws_id() -> WorkspaceId {
    TEST_WS
        .parse()
        .expect("TEST_WS must be a valid WorkspaceId")
}

async fn state_with_pat_and_workspace_role(
    scopes: Vec<&str>,
    workspace_role: WorkspaceRole,
) -> (AppState, String) {
    let backend = Arc::new(InMemoryAuthBackend::new());
    let profile = backend
        .register_user(SignupRequest {
            email: "access-e2e@nebula.dev".to_owned(),
            password: SecretString::new("hunter22".to_owned()),
            display_name: "Access E2E".to_owned(),
        })
        .await
        .expect("register access e2e user");
    let user_id = UserId::from_str(&profile.user_id).expect("registered user id parses");
    let minted = backend
        .create_pat(
            &profile.user_id,
            CreatePatParams {
                name: "access-e2e".to_owned(),
                scopes: scopes.into_iter().map(str::to_owned).collect(),
                ttl_seconds: None,
            },
        )
        .await
        .expect("mint access e2e PAT");

    let backend_dyn: Arc<dyn AuthBackend> = backend;
    let membership_dyn: Arc<dyn MembershipStore> = Arc::new(FixedMembershipStore {
        principal: Principal::User(user_id),
        org_role: OrgRole::OrgMember,
        workspace_role,
    });
    let state = build_me_state()
        .with_auth_backend(backend_dyn)
        .with_membership_store(membership_dyn);

    (state, minted.plaintext)
}

async fn post_workflows_with_pat(state: AppState, pat: &str) -> Response<Body> {
    let app = app::build_app(state, &ApiConfig::for_test());
    let create_request = serde_json::json!({
        "name": "Access E2E Workflow",
        "description": "Created by access runtime test",
        "definition": {
            "nodes": [],
            "edges": []
        }
    });

    app.oneshot(
        Request::builder()
            .method("POST")
            .uri(ws_path("/workflows"))
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {pat}"))
            .body(Body::from(serde_json::to_string(&create_request).unwrap()))
            .unwrap(),
    )
    .await
    .expect("app must respond")
}

async fn load_source_with_pat(
    state: AppState,
    pat: &str,
    what: &str,
    field: &str,
) -> Response<Body> {
    app::build_app(
        form_fixture::with_form_action(state),
        &ApiConfig::for_test(),
    )
    .oneshot(
        Request::builder()
            .method("POST")
            .uri(ws_path(&format!("/actions/chat.send/{what}")))
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {pat}"))
            .body(Body::from(format!(r#"{{"field":"{field}"}}"#)))
            .unwrap(),
    )
    .await
    .expect("app must respond")
}

async fn workspace_members_with_pat(state: AppState, pat: &str, method: &str) -> Response<Body> {
    let path = match method {
        "GET" => ws_path("/members"),
        "PUT" => format!("{}/{}", ws_path("/members"), UserId::new()),
        _ => unreachable!("test supports GET and PUT only"),
    };
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {pat}"));
    let body = if method == "PUT" {
        request = request.header("content-type", "application/json");
        Body::from(r#"{"role":"viewer"}"#)
    } else {
        Body::empty()
    };
    app::build_app(state, &ApiConfig::for_test())
        .oneshot(request.body(body).unwrap())
        .await
        .expect("app must respond")
}

#[tokio::test]
async fn workspace_member_routes_require_both_pat_scope_and_tenant_role() {
    let (state, pat) = state_with_pat_and_workspace_role(
        vec!["workspace_members:read"],
        WorkspaceRole::WorkspaceAdmin,
    )
    .await;
    assert_eq!(
        workspace_members_with_pat(state, &pat, "GET")
            .await
            .status(),
        StatusCode::OK
    );

    let (state, pat) = state_with_pat_and_workspace_role(
        vec!["workspace_members:read"],
        WorkspaceRole::WorkspaceAdmin,
    )
    .await;
    assert_eq!(
        workspace_members_with_pat(state, &pat, "PUT")
            .await
            .status(),
        StatusCode::FORBIDDEN,
        "admin role cannot substitute for the missing manage token scope"
    );

    let (state, pat) = state_with_pat_and_workspace_role(
        vec!["workspace_members:manage"],
        WorkspaceRole::WorkspaceViewer,
    )
    .await;
    assert_eq!(
        workspace_members_with_pat(state, &pat, "PUT")
            .await
            .status(),
        StatusCode::FORBIDDEN,
        "manage token scope cannot substitute for workspace-admin membership"
    );
}

/// Loading reaches out to other systems for the workspace, so reading the form
/// is not enough.
#[tokio::test]
async fn form_sources_need_the_right_to_edit_workflows() {
    for (scope, role, status) in [
        (
            "workflows:write",
            WorkspaceRole::WorkspaceEditor,
            StatusCode::OK,
        ),
        (
            "workflows:write",
            WorkspaceRole::WorkspaceViewer,
            StatusCode::FORBIDDEN,
        ),
        (
            "workflows:read",
            WorkspaceRole::WorkspaceEditor,
            StatusCode::FORBIDDEN,
        ),
    ] {
        for (what, field) in [("options", "/channel"), ("fields", "/extras")] {
            let (state, pat) = state_with_pat_and_workspace_role(vec![scope], role).await;

            let response = load_source_with_pat(state, &pat, what, field).await;

            assert_eq!(response.status(), status, "{what}: {scope} as {role:?}");
        }
    }
}

/// The settings are for the form that writes them back, so seeing that the
/// resource exists is not enough.
#[tokio::test]
async fn resource_settings_need_the_right_to_edit_resources() {
    for (scope, role, allowed) in [
        ("resources:write", WorkspaceRole::WorkspaceEditor, true),
        ("resources:write", WorkspaceRole::WorkspaceViewer, false),
        ("resources:write", WorkspaceRole::WorkspaceRunner, false),
        ("resources:read", WorkspaceRole::WorkspaceEditor, false),
    ] {
        let (state, pat) = state_with_pat_and_workspace_role(vec![scope], role).await;
        let response = app::build_app(state, &ApiConfig::for_test())
            .oneshot(
                Request::get(ws_path(&format!("/resources/{}/config", ResourceId::new())))
                    .header("authorization", format!("Bearer {pat}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // The fixture has no resource backend, which only the handler reports.
        let expected = if allowed {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::FORBIDDEN
        };
        assert_eq!(response.status(), expected, "{scope} as {role:?}");
    }
}

#[tokio::test]
async fn editor_pat_without_write_scope_cannot_create_workflow() {
    let (state, pat) =
        state_with_pat_and_workspace_role(vec!["workflows:read"], WorkspaceRole::WorkspaceEditor)
            .await;

    let response = post_workflows_with_pat(state, &pat).await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn viewer_full_access_pat_cannot_create_workflow() {
    let (state, pat) =
        state_with_pat_and_workspace_role(vec!["full_access"], WorkspaceRole::WorkspaceViewer)
            .await;

    let response = post_workflows_with_pat(state, &pat).await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn editor_full_access_pat_can_create_workflow() {
    let (state, pat) =
        state_with_pat_and_workspace_role(vec!["full_access"], WorkspaceRole::WorkspaceEditor)
            .await;

    let response = post_workflows_with_pat(state, &pat).await;

    assert_eq!(response.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn editor_pat_with_write_scope_reaches_workflow_handler() {
    let (state, pat) =
        state_with_pat_and_workspace_role(vec!["workflows:write"], WorkspaceRole::WorkspaceEditor)
            .await;

    let response = post_workflows_with_pat(state, &pat).await;

    assert_eq!(response.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn jwt_bypass_harness_without_membership_store_can_still_list_workflows() {
    let (state, _queue) = create_state_with_queue().await;
    let jwt = jwt_for(&UserId::new().to_string());
    let app = app::build_app(state, &ApiConfig::for_test());

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(ws_path("/workflows"))
                .header("authorization", format!("Bearer {jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn configured_membership_store_with_no_roles_denies_tenant_access() {
    let request_user_id = UserId::new();
    let seeded_other_user_id = UserId::new();
    let membership_dyn: Arc<dyn MembershipStore> = Arc::new(FixedMembershipStore {
        principal: Principal::User(seeded_other_user_id),
        org_role: OrgRole::OrgMember,
        workspace_role: WorkspaceRole::WorkspaceViewer,
    });
    let (state, _queue) = create_state_with_queue().await;
    let state = state.with_membership_store(membership_dyn);
    let app = app::build_app(state, &ApiConfig::for_test());
    let jwt = jwt_for(&request_user_id.to_string());

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(ws_path("/workflows"))
                .header("authorization", format!("Bearer {jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}
