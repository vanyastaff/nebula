//! Workspace-scoped route assembly — authenticated + tenant-scoped.
//!
//! Tenant-prefix nesting concern: this module merges the workflow /
//! execution / resource / credential domain route tables into the
//! `/api/v1/orgs/{org}/workspaces/{ws}/*` group behind auth + tenancy +
//! RBAC middleware (applied in [`crate::domain::create_routes`]).
//!
//! `execution::terminate_execution` is fully implemented end-to-end via
//! the durable control queue (durable control queue; `ControlCommand::Terminate` →
//! `EngineControlDispatch::dispatch_terminate`, control-queue terminate dispatch / cooperative cancel) —
//! it is no longer a stub. The resource catalog surface
//! (`resource::{list,get,create,update,delete}_resource` +
//! `resource::get_resource_config` + `resource::get_resource_status` +
//! `resource::get_resource_failures`) is likewise fully implemented:
//! config-CRUD + CAS + a read-only runtime-status projection (resource runtime status) —
//! it is no longer a stub. `execution::restart_execution` is still
//! stubbed (501) and carries `#[deprecated]` so the OpenAPI spec flags it
//! per stub endpoint policy. The deprecation lint is silenced at
//! module level — that handler is intentionally mounted so the route
//! table stays in sync with the published spec.
#![expect(
    deprecated,
    reason = "the stub restart handler stays mounted so the route table matches the published spec"
)]

use axum::middleware;
use nebula_core::Permission;
use utoipa_axum::{
    router::{OpenApiRouter, UtoipaMethodRouterExt},
    routes,
};

use crate::{
    access,
    domain::{
        catalog::handler as catalog,
        credential::handler as credential,
        execution::handler as execution,
        question::handler as question,
        resource::handler as resource,
        webhook::handler as webhook,
        workflow::{handler as workflow, node_upgrade},
        workspace_membership::handler as workspace_membership,
    },
    middleware::no_store_authority_response,
    state::AppState,
};

/// Workspace-scoped routes.
pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        // Explicit workspace grants. The path remains parent-qualified so
        // neither reads nor writes can address a workspace outside its org.
        .routes(access::protected(
            Permission::WorkspaceMemberRead,
            routes!(workspace_membership::list_workspace_members),
        ))
        .routes(access::protected(
            Permission::WorkspaceMemberManage,
            routes!(workspace_membership::upsert_workspace_member),
        ))
        .routes(access::protected(
            Permission::WorkspaceMemberManage,
            routes!(workspace_membership::remove_workspace_member),
        ))
        // Workflows
        .routes(access::protected(
            Permission::WorkflowRead,
            routes!(workflow::list_workflows),
        ))
        .routes(access::protected(
            Permission::WorkflowRead,
            routes!(workflow::get_workflow),
        ))
        .routes(access::protected(
            Permission::WorkflowRead,
            routes!(workflow::get_active_workflow),
        ))
        .routes(access::protected(
            Permission::WorkflowWrite,
            routes!(workflow::create_workflow),
        ))
        .routes(access::protected(
            Permission::WorkflowWrite,
            routes!(workflow::update_workflow),
        ))
        .routes(access::protected(
            Permission::WorkflowWrite,
            routes!(workflow::activate_workflow),
        ))
        .routes(access::protected(
            Permission::WorkflowWrite,
            routes!(workflow::deactivate_workflow),
        ))
        .routes(access::protected(
            Permission::WorkflowWrite,
            routes!(workflow::discard_workflow_draft),
        ))
        .routes(access::protected(
            Permission::WorkflowWrite,
            routes!(node_upgrade::upgrade_workflow_node),
        ))
        .routes(access::protected(
            Permission::WorkflowWrite,
            routes!(workflow::validate_workflow_handler),
        ))
        .routes(access::protected(
            Permission::WorkflowDelete,
            routes!(workflow::delete_workflow),
        ))
        .routes(access::protected(
            Permission::WorkflowExecute,
            routes!(workflow::execute_workflow),
        ))
        // What a form loads while it is filled in. It belongs to a workspace, unlike the form:
        // a source may answer differently for each tenant.
        .routes(access::protected(
            Permission::WorkflowWrite,
            routes!(catalog::load_action_options),
        ))
        .routes(access::protected(
            Permission::ResourceWrite,
            routes!(catalog::load_resource_type_options),
        ))
        .routes(access::protected(
            Permission::WorkflowWrite,
            routes!(catalog::load_action_fields),
        ))
        .routes(access::protected(
            Permission::ResourceWrite,
            routes!(catalog::load_resource_type_fields),
        ))
        // Executions
        .routes(access::protected(
            Permission::ExecutionRead,
            routes!(execution::list_executions_for_workflow),
        ))
        .routes(access::protected(
            Permission::ExecutionRead,
            routes!(execution::list_executions),
        ))
        .routes(access::protected(
            Permission::ExecutionRead,
            routes!(execution::get_execution),
        ))
        .routes(access::protected(
            Permission::WorkflowExecute,
            routes!(execution::start_execution),
        ))
        .routes(access::protected(
            Permission::ExecutionCancel,
            routes!(execution::cancel_execution),
        ))
        .routes(access::protected(
            Permission::ExecutionTerminate,
            routes!(execution::terminate_execution),
        ))
        .routes(access::protected(
            Permission::ExecutionRestart,
            routes!(execution::restart_execution),
        ))
        // Questions that executions ask people. Whether this person may answer
        // this question is for the handler: a question can name a viewer.
        .routes(access::protected(
            Permission::ExecutionRead,
            routes!(question::list_questions),
        ))
        .routes(access::protected(
            Permission::ExecutionRead,
            routes!(question::get_question),
        ))
        .routes(access::protected(
            Permission::ExecutionRead,
            routes!(question::get_node_question),
        ))
        .routes(access::protected(
            Permission::ExecutionAnswer,
            routes!(question::answer_question),
        ))
        // Resources. Config-CRUD collection + by-id, the settings to edit, then
        // the READ-ONLY runtime-status projection. Resource lifecycle
        // (acquire/release/drain/reload) is engine-owned and deliberately
        // NOT exposed over HTTP (INTEGRATION_MODEL integration seam.1):
        // `{res}/config`, `{res}/status` and `{res}/status/failures` are the
        // only `{res}/...` sub-routes, each a GET only — there is
        // intentionally no
        // acquire/release/drain route. The settings take the permission to
        // write, because they are for the form that writes them back.
        .routes(access::protected(
            Permission::ResourceRead,
            routes!(resource::list_resources),
        ))
        .routes(access::protected(
            Permission::ResourceRead,
            routes!(resource::get_resource),
        ))
        .routes(access::protected(
            Permission::ResourceWrite,
            routes!(resource::get_resource_config),
        ))
        .routes(access::protected(
            Permission::ResourceRead,
            routes!(resource::get_resource_status),
        ))
        .routes(access::protected(
            Permission::ResourceRead,
            routes!(resource::get_resource_failures),
        ))
        .routes(access::protected(
            Permission::ResourceWrite,
            routes!(resource::create_resource),
        ))
        .routes(access::protected(
            Permission::ResourceWrite,
            routes!(resource::update_resource),
        ))
        .routes(access::protected(
            Permission::ResourceDelete,
            routes!(resource::delete_resource),
        ))
        // Webhooks — registration producer (`mode=Prod`; mints secret + URL once).
        .routes(
            access::protected(
                Permission::WorkflowWrite,
                routes!(webhook::register_webhook),
            )
            .layer(middleware::from_fn(no_store_authority_response)),
        )
        // Credentials (Plane B). Universal acquisition literals first, then
        // collection, then parameterized `{cred}` and lifecycle sub-resources.
        .routes(
            access::protected(
                Permission::CredentialWrite,
                routes!(credential::resolve_credential),
            )
            .layer(middleware::from_fn(no_store_authority_response)),
        )
        .routes(
            access::protected(
                Permission::CredentialWrite,
                routes!(credential::continue_resolve_credential),
            )
            .layer(middleware::from_fn(no_store_authority_response)),
        )
        .routes(
            access::protected(
                Permission::CredentialWrite,
                routes!(credential::reauthorize_credential),
            )
            .layer(middleware::from_fn(no_store_authority_response)),
        )
        .routes(access::protected(
            Permission::CredentialRead,
            routes!(credential::list_credentials),
        ))
        .routes(access::protected(
            Permission::CredentialWrite,
            routes!(credential::create_credential),
        ))
        .routes(access::protected(
            Permission::CredentialRead,
            routes!(credential::get_credential),
        ))
        .routes(access::protected(
            Permission::CredentialWrite,
            routes!(credential::update_credential),
        ))
        .routes(access::protected(
            Permission::CredentialDelete,
            routes!(credential::delete_credential),
        ))
        .routes(access::protected(
            Permission::CredentialWrite,
            routes!(credential::test_credential),
        ))
        .routes(access::protected(
            Permission::CredentialWrite,
            routes!(credential::refresh_credential),
        ))
        .routes(access::protected(
            Permission::CredentialDelete,
            routes!(credential::revoke_credential),
        ))
        // Reconciliation is not a credential write: recording what a provider
        // did to a claim the local store could not resolve is its own authority
        // (`Permission::CredentialReconcile`), which is why it does not ride
        // `CredentialWrite` like every lifecycle route above.
        .routes(access::protected(
            Permission::CredentialReconcile,
            routes!(credential::reconcile_credential),
        ))
        .routes(access::protected(
            Permission::CredentialWrite,
            routes!(credential::get_credential_data),
        ))
        .routes(access::protected(
            Permission::CredentialRead,
            routes!(credential::get_credential_hosts),
        ))
        // Taking hosts away is a credential write. The handler asks for
        // `Permission::CredentialHosts` too when the list lets the credential go
        // further than before.
        .routes(access::protected(
            Permission::CredentialWrite,
            routes!(credential::set_credential_hosts),
        ))
        .routes(access::protected(
            Permission::CredentialHosts,
            routes!(credential::delete_credential_hosts),
        ))
}
