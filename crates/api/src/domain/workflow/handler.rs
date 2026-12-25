//! Workflow handlers

use axum::{
    Extension, Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use chrono::Utc;
use nebula_core::{TenantContext, WorkflowId};
use nebula_engine::WorkflowActivationError;
use nebula_storage_port::dto::WorkflowVersionRecord;
use nebula_workflow::WorkflowDefinition;
use serde_json::Value;

use crate::{
    domain::{
        execution::{
            dto::{ExecutionResponse, StartExecutionRequest},
            handler::start_workflow,
        },
        shared::PaginationParams,
        workflow::dto::{
            ActivateWorkflowParams, CreateWorkflowRequest, ListWorkflowsResponse,
            UpdateWorkflowDocumentRequest, WorkflowDocumentResponse, WorkflowResponse,
            WorkflowState, WorkflowValidateResponse,
        },
        workflow::{node_upgrade::outdated_nodes, stored::StoredWorkflow},
    },
    error::{
        ApiError, ApiResult, ProblemDetails, ValidationFieldError,
        problem::validation_error_from_diagnostic, workflow_field_errors,
    },
    extractors::{ApiJson, ApiQuery},
    state::AppState,
};

/// How many places a list names for a workflow that needs a new activation. The
/// workflow itself names all of them.
const MAX_LISTED_ERRORS: usize = 3;

/// Identity and control fields inside a stored workflow definition that the
/// API must never let a client overwrite via `update_workflow`.
///
/// Mutating these drifts the stored identity away from the repository key and
/// corrupts downstream consumers that rely on canonical `WorkflowDefinition`
/// invariants (version, ownership, schema version). See issue #344.
const IMMUTABLE_DEFINITION_FIELDS: &[&str] = &[
    "id",
    "version",
    "owner_id",
    "schema_version",
    "created_at",
    "updated_at",
    // `name` / `description` have dedicated top-level payload fields already,
    // so they must not be smuggled through a nested `definition` update either.
    "name",
    "description",
];

/// Extract a Unix-epoch timestamp from a workflow definition field.
///
/// Canonical `WorkflowDefinition` serializes timestamps as RFC3339 strings
/// (because `chrono::DateTime<Utc>` uses string representation), while the
/// current API write path still stores them as raw i64 unix seconds. This
/// helper accepts **both** shapes so responses remain correct regardless of
/// which path produced the stored blob.
///
/// Returns `None` when the field is absent or has an unsupported shape — the
/// caller decides whether to fall back to `0`, surface an internal error, or
/// omit the field. Fixes issue #343.
pub(crate) fn extract_timestamp(definition: &Value, key: &str) -> Option<i64> {
    let field = definition.get(key)?;
    if let Some(n) = field.as_i64() {
        return Some(n);
    }
    if let Some(s) = field.as_str()
        && let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s)
    {
        return Some(dt.timestamp());
    }
    None
}

/// List workflows
/// GET /api/v1/orgs/{org}/workspaces/{ws}/workflows
#[utoipa::path(
    get,
    path = "/orgs/{org}/workspaces/{ws}/workflows",
    tag = "workspaces.workflows",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        PaginationParams,
    ),
    responses(
        (status = 200, description = "Paginated workflow summaries.", body = ListWorkflowsResponse),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to this workspace.", body = ProblemDetails),
        (status = 500, description = "Workflow repository unavailable.", body = ProblemDetails),
    ),
)]
pub async fn list_workflows(
    State(state): State<AppState>,
    Extension(tenant): Extension<TenantContext>,
    ApiQuery(params): ApiQuery<PaginationParams>,
) -> ApiResult<Json<ListWorkflowsResponse>> {
    let scope = crate::middleware::tenancy::request_scope(&tenant)?;
    let offset = params.offset();
    let limit = params.limit();

    // Fetch workflows scoped to the caller's tenant (a freshly bound
    // tenancy decorator keyed by the request scope).
    let workflows = state.workflow_list_scoped(&scope, offset, limit).await?;

    let total = state.workflow_count_scoped(&scope).await?;

    let mut workflow_responses = Vec::with_capacity(workflows.len());
    for (id, stored) in workflows {
        let mut workflow = described(&state, id, &stored, &stored.saved).await;
        workflow.errors.truncate(MAX_LISTED_ERRORS);
        workflow_responses.push(workflow);
    }

    Ok(Json(ListWorkflowsResponse {
        workflows: workflow_responses,
        total,
        page: params.page,
        page_size: params.page_size,
    }))
}

/// Get workflow by ID
/// GET /api/v1/orgs/{org}/workspaces/{ws}/workflows/{wf}
#[utoipa::path(
    get,
    path = "/orgs/{org}/workspaces/{ws}/workflows/{wf}",
    tag = "workspaces.workflows",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        ("wf" = String, Path, description = "Workflow identifier (`wf_<ULID>`)."),
    ),
    responses(
        (status = 200, description = "The workflow that was saved last, with its revision. With `has_draft` starts use another one.", body = WorkflowDocumentResponse),
        (status = 400, description = "Invalid workflow identifier.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to this workspace.", body = ProblemDetails),
        (status = 404, description = "Workflow does not exist.", body = ProblemDetails),
        (status = 500, description = "Workflow repository unavailable.", body = ProblemDetails),
    ),
)]
pub async fn get_workflow(
    State(state): State<AppState>,
    Extension(tenant): Extension<TenantContext>,
    Path((_org, _ws, id)): Path<(String, String, String)>,
) -> ApiResult<Json<WorkflowDocumentResponse>> {
    let scope = crate::middleware::tenancy::request_scope(&tenant)?;
    // Parse workflow ID
    let workflow_id = WorkflowId::parse(&id)
        .map_err(|e| ApiError::validation_message(format!("Invalid workflow ID: {e}")))?;

    // Fetch the workflow scoped to the caller's tenant.
    let stored = state
        .stored_workflow_scoped(&scope, workflow_id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Workflow {id} not found")))?;

    Ok(Json(
        workflow_document(&state, workflow_id, &stored, &stored.saved).await,
    ))
}

/// Get the activated version of a workflow
/// GET /api/v1/orgs/{org}/workspaces/{ws}/workflows/{wf}/active
#[utoipa::path(
    get,
    path = "/orgs/{org}/workspaces/{ws}/workflows/{wf}/active",
    tag = "workspaces.workflows",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        ("wf" = String, Path, description = "Workflow identifier (`wf_<ULID>`)."),
    ),
    responses(
        (status = 200, description = "The workflow that starts use, to compare a draft with. `revision` is the one of the workflow, to supply on the next save.", body = WorkflowDocumentResponse),
        (status = 400, description = "Invalid workflow identifier.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to this workspace.", body = ProblemDetails),
        (status = 404, description = "Workflow does not exist or is not activated.", body = ProblemDetails),
        (status = 500, description = "Workflow repository unavailable.", body = ProblemDetails),
    ),
)]
pub async fn get_active_workflow(
    State(state): State<AppState>,
    Extension(tenant): Extension<TenantContext>,
    Path((_org, _ws, id)): Path<(String, String, String)>,
) -> ApiResult<Json<WorkflowDocumentResponse>> {
    let scope = crate::middleware::tenancy::request_scope(&tenant)?;
    let workflow_id = WorkflowId::parse(&id)
        .map_err(|e| ApiError::validation_message(format!("Invalid workflow ID: {e}")))?;
    let stored = state
        .stored_workflow_scoped(&scope, workflow_id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Workflow {id} not found")))?;
    let activated = stored
        .activated()
        .ok_or_else(|| ApiError::NotFound(format!("Workflow {id} is not activated")))?;

    Ok(Json(
        workflow_document(&state, workflow_id, &stored, activated).await,
    ))
}

/// One of the versions of a workflow, for somebody who reads or edits it.
pub(super) async fn workflow_document(
    state: &AppState,
    id: WorkflowId,
    stored: &StoredWorkflow,
    version: &WorkflowVersionRecord,
) -> WorkflowDocumentResponse {
    WorkflowDocumentResponse {
        workflow: described(state, id, stored, version).await,
        definition: version.definition.clone(),
        revision: stored.revision,
        outdated_nodes: outdated_nodes(state, id, stored, version).await,
    }
}

/// A workflow as the author of `version` described it, and whether it starts.
async fn described(
    state: &AppState,
    id: WorkflowId,
    stored: &StoredWorkflow,
    version: &WorkflowVersionRecord,
) -> WorkflowResponse {
    let mut workflow = saved_workflow(id.to_string(), &version.definition);
    (workflow.state, workflow.errors) = workflow_state(state, id, stored).await;
    workflow.has_draft = stored.has_draft();
    workflow
}

/// A stored workflow as its author described it.
fn saved_workflow(id: String, definition: &Value) -> WorkflowResponse {
    let text = |field: &str| {
        definition
            .get(field)
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    };
    WorkflowResponse {
        id,
        name: text("name").unwrap_or_else(|| "Unnamed Workflow".to_owned()),
        description: text("description"),
        created_at: extract_timestamp(definition, "created_at").unwrap_or(0),
        updated_at: extract_timestamp(definition, "updated_at").unwrap_or(0),
        state: None,
        errors: Vec::new(),
        has_draft: false,
    }
}

/// Whether a workflow starts on this server, and what to check if a person has
/// to activate it again.
async fn workflow_state(
    state: &AppState,
    id: WorkflowId,
    stored: &StoredWorkflow,
) -> (Option<WorkflowState>, Vec<ValidationFieldError>) {
    let activated = stored
        .activated()
        .and_then(|version| Some((version.activation?, &version.definition)));
    let Some((activation, definition)) = activated else {
        return (Some(WorkflowState::Inactive), Vec::new());
    };
    let Some(starts) = &state.workflow_start else {
        return (None, Vec::new());
    };
    match starts.check_activated(activation, definition).await {
        Ok(places) if places.is_empty() => (Some(WorkflowState::Active), Vec::new()),
        Ok(places) => (
            Some(WorkflowState::NeedsActivation),
            places
                .iter()
                .map(validation_error_from_diagnostic)
                .collect(),
        ),
        // One workflow that cannot be read must not hide the others.
        Err(error) => {
            tracing::warn!(workflow_id = %id, %error, "cannot tell whether a workflow starts");
            (None, Vec::new())
        },
    }
}

/// Create workflow
/// POST /api/v1/orgs/{org}/workspaces/{ws}/workflows
#[utoipa::path(
    post,
    path = "/orgs/{org}/workspaces/{ws}/workflows",
    tag = "workspaces.workflows",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
    ),
    request_body = CreateWorkflowRequest,
    responses(
        (status = 201, description = "Workflow created.", body = WorkflowResponse),
        (status = 400, description = "Validation error (e.g. blank name).", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to this workspace.", body = ProblemDetails),
        (status = 422, description = "Request body does not match the request schema, or the definition holds a secret as plain text; `errors` name the fields.", body = ProblemDetails),
        (status = 500, description = "Workflow repository unavailable.", body = ProblemDetails),
    ),
)]
pub async fn create_workflow(
    State(state): State<AppState>,
    Extension(tenant): Extension<TenantContext>,
    ApiJson(payload): ApiJson<CreateWorkflowRequest>,
) -> ApiResult<(StatusCode, Json<WorkflowResponse>)> {
    let scope = crate::middleware::tenancy::request_scope(&tenant)?;
    // Validate workflow name
    if payload.name.trim().is_empty() {
        return Err(ApiError::validation_message(
            "Workflow name cannot be empty",
        ));
    }

    // Generate new workflow ID
    let workflow_id = WorkflowId::new();

    // Current timestamp — `chrono::Utc::now()` is monotonic through time
    // shifts and does not panic on clocks set before 1970, unlike
    // `SystemTime::duration_since(UNIX_EPOCH).unwrap()`.
    //
    // The stored definition must round-trip as a `WorkflowDefinition`
    // (its `created_at`/`updated_at` are `DateTime<Utc>`, which serde
    // encodes as RFC 3339 strings). Writing raw Unix-seconds integers
    // here produces a JSON object that *looks* like a workflow but fails
    // `WorkflowDefinition::from_document` — the parse the
    // activate path performs before flipping the active flag. Persist the
    // RFC 3339 form; the `WorkflowResponse` API field stays Unix seconds
    // and is derived from the same instant.
    let now = Utc::now();
    let now_secs = now.timestamp();
    let now_rfc3339 = now.to_rfc3339();

    // Build workflow definition by merging request definition with metadata.
    // A workflow definition must be an object: wrapping arrays / strings /
    // null into an outer metadata object creates JSON that cannot
    // deserialize as `WorkflowDefinition` on activation.
    let mut definition = payload.definition.clone();
    // An older client says which format it wrote. Without a number the document
    // has to be in the current one.
    if definition.get("schema_version").is_some() {
        nebula_workflow::upgrade_document(&mut definition)?;
    }
    nebula_workflow::check_document_parameters(&definition)?;
    refuse_plain_secrets(&state, &definition)?;
    let Some(obj) = definition.as_object_mut() else {
        return Err(ApiError::validation_message(
            "Workflow definition must be a JSON object",
        ));
    };
    // The server owns every immutable identity/control field — a
    // client must not smuggle its own `id` / `version` / `owner_id`
    // / `schema_version` through the create `definition` (the update
    // path *rejects* these per issue #344; create previously
    // persisted them verbatim, so the stored definition's identity
    // could diverge from the server-generated `workflow_id` used as
    // the repository key). These are *overwritten* with
    // server-authoritative values, not stripped: `id` / `version` /
    // `schema_version` are required by the canonical
    // `WorkflowDefinition` schema, so removing them would yield a
    // blob that fails the `WorkflowDefinition::from_document` parse the
    // activate path performs. A client-supplied `owner_id` is
    // dropped (the field is optional; create assigns no owner here).
    obj.insert("id".to_string(), serde_json::json!(workflow_id.to_string()));
    obj.insert(
        "version".to_string(),
        serde_json::json!({ "major": 0, "minor": 1, "patch": 0 }),
    );
    obj.insert(
        "schema_version".to_string(),
        serde_json::json!(nebula_workflow::CURRENT_SCHEMA_VERSION),
    );
    obj.remove("owner_id");
    obj.insert("name".to_string(), serde_json::json!(payload.name));
    if let Some(desc) = &payload.description {
        obj.insert("description".to_string(), serde_json::json!(desc));
    }
    obj.insert("created_at".to_string(), serde_json::json!(now_rfc3339));
    obj.insert("updated_at".to_string(), serde_json::json!(now_rfc3339));

    // Save workflow with version 0 (new workflow) scoped to the tenant.
    state
        .workflow_save_scoped(&scope, workflow_id, 0, true, definition.clone())
        .await?;

    // Build response
    let response = WorkflowResponse {
        id: workflow_id.to_string(),
        name: payload.name,
        description: payload.description,
        created_at: now_secs,
        updated_at: now_secs,
        state: Some(WorkflowState::Inactive),
        errors: Vec::new(),
        has_draft: false,
    };

    Ok((StatusCode::CREATED, Json(response)))
}

/// A draft is stored as it is written, so it must not have a secret in it. Only
/// the catalog of an activation knows which fields are secret.
pub(super) fn refuse_plain_secrets(state: &AppState, definition: &Value) -> ApiResult<()> {
    let Some(service) = &state.workflow_activation else {
        return Ok(());
    };
    service
        .refuse_plain_secrets(definition)
        .map_err(ApiError::WorkflowPlainSecret)
}

/// Update workflow
/// PUT /api/v1/orgs/{org}/workspaces/{ws}/workflows/{wf}
#[utoipa::path(
    put,
    path = "/orgs/{org}/workspaces/{ws}/workflows/{wf}",
    tag = "workspaces.workflows",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        ("wf" = String, Path, description = "Workflow identifier (`wf_<ULID>`)."),
    ),
    request_body = UpdateWorkflowDocumentRequest,
    responses(
        (status = 200, description = "Workflow saved with its new revision.", body = WorkflowDocumentResponse),
        (status = 400, description = "Validation error or attempt to mutate immutable identity field.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to this workspace.", body = ProblemDetails),
        (status = 404, description = "Workflow does not exist.", body = ProblemDetails),
        (status = 409, description = "Concurrent modification detected (optimistic concurrency).", body = ProblemDetails),
        (status = 422, description = "Request body does not match the request schema, or the definition holds a secret as plain text; `errors` name the fields.", body = ProblemDetails),
        (status = 500, description = "Workflow repository unavailable.", body = ProblemDetails),
    ),
)]
pub async fn update_workflow(
    State(state): State<AppState>,
    Extension(tenant): Extension<TenantContext>,
    Path((_org, _ws, id)): Path<(String, String, String)>,
    ApiJson(payload): ApiJson<UpdateWorkflowDocumentRequest>,
) -> ApiResult<Json<WorkflowDocumentResponse>> {
    let scope = crate::middleware::tenancy::request_scope(&tenant)?;
    // Parse workflow ID
    let workflow_id = WorkflowId::parse(&id)
        .map_err(|e| ApiError::validation_message(format!("Invalid workflow ID: {e}")))?;

    // Get current workflow with version, scoped to the tenant.
    let stored = state
        .stored_workflow_scoped(&scope, workflow_id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Workflow {id} not found")))?;
    let version = stored.revision;
    let mut definition = stored.saved.definition.clone();

    if payload
        .expected_revision
        .is_some_and(|expected| expected != version)
    {
        return Err(ApiError::Conflict(
            "Workflow was modified by another request".into(),
        ));
    }

    let is_edit_of_this_revision = payload.expected_revision.is_some();
    let mut payload = payload.update;
    if is_edit_of_this_revision && let Some(edited) = &mut payload.definition {
        super::node_upgrade::keep_form_versions(&definition, edited);
    }

    // Current timestamp — `chrono::Utc::now()` is monotonic through time
    // shifts and does not panic on clocks set before 1970, unlike
    // `SystemTime::duration_since(UNIX_EPOCH).unwrap()`. Persist the
    // RFC 3339 form so the stored definition stays a parseable
    // `WorkflowDefinition` (see `create_workflow` for the rationale);
    // the response timestamp is derived via `extract_timestamp`, which
    // accepts both encodings.
    let now_rfc3339 = Utc::now().to_rfc3339();

    if let Some(replacement) = &payload.definition {
        nebula_workflow::check_document_parameters(replacement)?;
        refuse_plain_secrets(&state, replacement)?;
        // New nodes are in the current format. A stored document that could not
        // be moved there because of its old nodes can be now.
        if replacement.get("nodes").is_some()
            && let Some(stored) = definition.as_object_mut()
        {
            stored.insert("nodes".to_owned(), serde_json::json!([]));
            nebula_workflow::upgrade_document(&mut definition)?;
        }
    }

    // Update definition with new values
    if let Some(obj) = definition.as_object_mut() {
        // Update name if provided
        if let Some(name) = &payload.name {
            if name.trim().is_empty() {
                return Err(ApiError::validation_message(
                    "Workflow name cannot be empty",
                ));
            }
            obj.insert("name".to_string(), serde_json::json!(name));
        }

        // Update description if provided
        if let Some(desc) = &payload.description {
            obj.insert("description".to_string(), serde_json::json!(desc));
        }

        // Merge definition if provided.
        //
        // Reject any attempt to mutate immutable identity/control fields
        // inside the nested `definition` payload (issue #344). A client that
        // wants a different identity must create a new workflow — otherwise
        // the stored id/version/owner would silently diverge from the
        // repository key used to route the request.
        if let Some(new_def) = &payload.definition {
            let Some(new_obj) = new_def.as_object() else {
                return Err(ApiError::validation_message(
                    "Workflow definition must be a JSON object",
                ));
            };
            for key in new_obj.keys() {
                if IMMUTABLE_DEFINITION_FIELDS.contains(&key.as_str()) {
                    return Err(ApiError::validation_message(format!(
                        "Cannot modify immutable workflow field '{key}'",
                    )));
                }
            }
            for (key, value) in new_obj {
                obj.insert(key.clone(), value.clone());
            }
        }

        // Update the updated_at timestamp
        obj.insert("updated_at".to_string(), serde_json::json!(now_rfc3339));
    } else {
        return Err(ApiError::Internal(
            "Invalid workflow definition format".to_string(),
        ));
    }

    // Save with optimistic concurrency control via the accessor (a CAS
    // miss is mapped to the same 409 message the legacy path produced). An
    // activated version stays in use: this one is a draft beside it.
    let stored = stored.with_saved(definition);
    let saved = &stored.saved;
    state
        .workflow_save_scoped(
            &scope,
            workflow_id,
            version,
            saved.published,
            saved.definition.clone(),
        )
        .await?;

    Ok(Json(
        workflow_document(&state, workflow_id, &stored, saved).await,
    ))
}

/// Delete workflow
/// DELETE /api/v1/orgs/{org}/workspaces/{ws}/workflows/{wf}
#[utoipa::path(
    delete,
    path = "/orgs/{org}/workspaces/{ws}/workflows/{wf}",
    tag = "workspaces.workflows",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        ("wf" = String, Path, description = "Workflow identifier (`wf_<ULID>`)."),
    ),
    responses(
        (status = 204, description = "Workflow deleted."),
        (status = 400, description = "Invalid workflow identifier.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to this workspace.", body = ProblemDetails),
        (status = 404, description = "Workflow does not exist.", body = ProblemDetails),
        (status = 500, description = "Workflow repository unavailable.", body = ProblemDetails),
    ),
)]
pub async fn delete_workflow(
    State(state): State<AppState>,
    Extension(tenant): Extension<TenantContext>,
    Path((_org, _ws, id)): Path<(String, String, String)>,
) -> ApiResult<StatusCode> {
    let scope = crate::middleware::tenancy::request_scope(&tenant)?;
    // Parse workflow ID
    let workflow_id = WorkflowId::parse(&id)
        .map_err(|e| ApiError::validation_message(format!("Invalid workflow ID: {e}")))?;

    // Delete the workflow scoped to the tenant (missing ⇒ false).
    let existed = state.workflow_delete_scoped(&scope, workflow_id).await?;

    // Return 404 if workflow didn't exist, 204 No Content if it was deleted
    if existed {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound(format!("Workflow {id} not found")))
    }
}

/// Activate workflow
/// POST /api/v1/orgs/{org}/workspaces/{ws}/workflows/{wf}/activate
#[utoipa::path(
    post,
    path = "/orgs/{org}/workspaces/{ws}/workflows/{wf}/activate",
    tag = "workspaces.workflows",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        ("wf" = String, Path, description = "Workflow identifier (`wf_<ULID>`)."),
        ActivateWorkflowParams,
    ),
    responses(
        (status = 200, description = "Workflow activated.", body = WorkflowResponse),
        (status = 400, description = "Invalid workflow identifier.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to this workspace.", body = ProblemDetails),
        (status = 404, description = "Workflow does not exist.", body = ProblemDetails),
        (status = 409, description = "Concurrent modification detected.", body = ProblemDetails),
        (status = 422, description = "The workflow definition cannot be compiled for the selected worker release, or a slot of a node needs a resource or a credential. `errors` names every place to repair.", body = ProblemDetails),
        (status = 500, description = "Workflow repository unavailable.", body = ProblemDetails),
        (status = 503, description = "Activation is unavailable or publication outcome is indeterminate. An indeterminate outcome identifies the original attempt for reconciliation.", body = ProblemDetails),
    ),
)]
pub async fn activate_workflow(
    State(state): State<AppState>,
    Extension(tenant): Extension<TenantContext>,
    Path((_org, _ws, id)): Path<(String, String, String)>,
    ApiQuery(params): ApiQuery<ActivateWorkflowParams>,
) -> ApiResult<Json<WorkflowResponse>> {
    let scope = crate::middleware::tenancy::request_scope(&tenant)?;
    // Parse workflow ID
    let workflow_id = WorkflowId::parse(&id)
        .map_err(|e| ApiError::validation_message(format!("Invalid workflow ID: {e}")))?;

    // Get current workflow with version for optimistic concurrency,
    // scoped to the tenant.
    let stored = state
        .stored_workflow_scoped(&scope, workflow_id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Workflow {id} not found")))?;
    let version = stored.revision;
    if params
        .expected_revision
        .is_some_and(|expected| expected != version)
    {
        return Err(ApiError::Conflict(
            "Workflow was modified by another request".into(),
        ));
    }

    let mut definition = stored.saved.definition.clone();
    super::node_upgrade::note_form_versions(&state, &stored, &mut definition).await;
    let workflow_def = WorkflowDefinition::from_document(definition)?;

    let service = state.workflow_activation.as_ref().ok_or_else(|| {
        ApiError::ServiceUnavailable("Workflow activation is not configured".into())
    })?;
    let receipt = service
        .activate(&scope, workflow_id, version, workflow_def)
        .await?;
    let persisted = WorkflowDefinition::from_document(receipt.version().definition.clone())
        .map_err(|_| ApiError::Internal("Invalid persisted activation receipt".into()))?;

    Ok(Json(WorkflowResponse {
        id,
        name: persisted.name,
        description: persisted.description,
        created_at: persisted.created_at.timestamp(),
        updated_at: persisted.updated_at.timestamp(),
        state: Some(WorkflowState::Active),
        errors: Vec::new(),
        has_draft: false,
    }))
}

/// Deactivate workflow
/// POST /api/v1/orgs/{org}/workspaces/{ws}/workflows/{wf}/deactivate
///
/// No version starts from then on, by hand or by a trigger. Executions that
/// have begun go on. The saved workflow stays, with a draft if there is one.
#[utoipa::path(
    post,
    path = "/orgs/{org}/workspaces/{ws}/workflows/{wf}/deactivate",
    tag = "workspaces.workflows",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        ("wf" = String, Path, description = "Workflow identifier (`wf_<ULID>`)."),
        ActivateWorkflowParams,
    ),
    responses(
        (status = 200, description = "Workflow deactivated, or it was not activated.", body = WorkflowResponse),
        (status = 400, description = "Invalid workflow identifier.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to this workspace.", body = ProblemDetails),
        (status = 404, description = "Workflow does not exist.", body = ProblemDetails),
        (status = 409, description = "Concurrent modification detected.", body = ProblemDetails),
        (status = 500, description = "Workflow repository unavailable.", body = ProblemDetails),
    ),
)]
pub async fn deactivate_workflow(
    State(state): State<AppState>,
    Extension(tenant): Extension<TenantContext>,
    Path((_org, _ws, id)): Path<(String, String, String)>,
    ApiQuery(params): ApiQuery<ActivateWorkflowParams>,
) -> ApiResult<Json<WorkflowResponse>> {
    let scope = crate::middleware::tenancy::request_scope(&tenant)?;
    let workflow_id = WorkflowId::parse(&id)
        .map_err(|e| ApiError::validation_message(format!("Invalid workflow ID: {e}")))?;
    let stored = state
        .stored_workflow_scoped(&scope, workflow_id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Workflow {id} not found")))?;
    if params
        .expected_revision
        .is_some_and(|expected| expected != stored.revision)
    {
        return Err(ApiError::Conflict(
            "Workflow was modified by another request".into(),
        ));
    }
    let mut workflow = saved_workflow(id, &stored.saved.definition);
    workflow.state = Some(WorkflowState::Inactive);
    if stored.activated().is_some() {
        // Starts look at the last published version, and this one is not
        // activated.
        let mut saved = stored.saved.definition.clone();
        super::node_upgrade::note_form_versions(&state, &stored, &mut saved).await;
        state
            .workflow_save_scoped(&scope, workflow_id, stored.revision, true, saved)
            .await?;
    }
    Ok(Json(workflow))
}

/// Discard the draft of an activated workflow
/// DELETE /api/v1/orgs/{org}/workspaces/{ws}/workflows/{wf}/draft
///
/// The activated version is what was saved last from then on. Without a draft
/// nothing changes.
#[utoipa::path(
    delete,
    path = "/orgs/{org}/workspaces/{ws}/workflows/{wf}/draft",
    tag = "workspaces.workflows",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        ("wf" = String, Path, description = "Workflow identifier (`wf_<ULID>`)."),
        ActivateWorkflowParams,
    ),
    responses(
        (status = 200, description = "The workflow without a draft, with its revision.", body = WorkflowDocumentResponse),
        (status = 400, description = "Invalid workflow identifier.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to this workspace.", body = ProblemDetails),
        (status = 404, description = "Workflow does not exist.", body = ProblemDetails),
        (status = 409, description = "Concurrent modification detected.", body = ProblemDetails),
        (status = 500, description = "Workflow repository unavailable.", body = ProblemDetails),
    ),
)]
pub async fn discard_workflow_draft(
    State(state): State<AppState>,
    Extension(tenant): Extension<TenantContext>,
    Path((_org, _ws, id)): Path<(String, String, String)>,
    ApiQuery(params): ApiQuery<ActivateWorkflowParams>,
) -> ApiResult<Json<WorkflowDocumentResponse>> {
    let scope = crate::middleware::tenancy::request_scope(&tenant)?;
    let workflow_id = WorkflowId::parse(&id)
        .map_err(|e| ApiError::validation_message(format!("Invalid workflow ID: {e}")))?;
    let mut stored = state
        .stored_workflow_scoped(&scope, workflow_id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Workflow {id} not found")))?;
    let version = stored.revision;
    if params
        .expected_revision
        .is_some_and(|expected| expected != version)
    {
        return Err(ApiError::Conflict(
            "Workflow was modified by another request".into(),
        ));
    }
    if stored.has_draft()
        && let Some(activated) = stored.activated()
    {
        let definition = activated.definition.clone();
        stored = stored.with_saved(definition.clone());
        let published = stored.saved.published;
        state
            .workflow_save_scoped(&scope, workflow_id, version, published, definition)
            .await?;
    }
    Ok(Json(
        workflow_document(&state, workflow_id, &stored, &stored.saved).await,
    ))
}

/// Execute workflow (enqueue and return 202 Accepted)
/// POST /api/v1/orgs/{org}/workspaces/{ws}/workflows/{wf}/execute
#[utoipa::path(
    post,
    path = "/orgs/{org}/workspaces/{ws}/workflows/{wf}/execute",
    tag = "workspaces.workflows",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        ("wf" = String, Path, description = "Workflow identifier (`wf_<ULID>`)."),
        ("Idempotency-Key" = Option<String>, Header, description = "Caller start identity, shared with /executions. Replays retain the original execution across workflow republication."),
    ),
    request_body = StartExecutionRequest,
    responses(
        (status = 202, description = "Execution, exact contract bundle and Start command committed atomically. A keyed replay reports the original execution's persisted state.", body = ExecutionResponse),
        (status = 400, description = "Invalid workflow identifier, start key or input.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to this workspace.", body = ProblemDetails),
        (status = 404, description = "Workflow does not exist.", body = ProblemDetails),
        (status = 409, description = "Start key mismatch or exact revision admission conflict; nothing was written.", body = ProblemDetails),
        (status = 422, description = "The workflow is not activated, a slot of a node needs a resource or a credential, its recorded runtime requirements cannot be admitted, or it was activated on another build and does not carry over to this one. `errors` names the slots to fill, or the places to check before activating the workflow again.", body = ProblemDetails),
        (status = 500, description = "Stored workflow or receipt identities are inconsistent.", body = ProblemDetails),
        (status = 503, description = "Start admission is unavailable, its outcome is indeterminate, or an accepted execution's receipt cannot be read. Reconcile any returned original execution identity before submitting another start.", body = ProblemDetails),
    ),
)]
pub async fn execute_workflow(
    State(state): State<AppState>,
    Extension(tenant): Extension<TenantContext>,
    Path((_org, _ws, id)): Path<(String, String, String)>,
    headers: HeaderMap,
    ApiJson(payload): ApiJson<StartExecutionRequest>,
) -> ApiResult<(StatusCode, Json<ExecutionResponse>)> {
    let scope = crate::middleware::tenancy::request_scope(&tenant)?;
    // Parse workflow ID
    let workflow_id = WorkflowId::parse(&id)
        .map_err(|e| ApiError::validation_message(format!("Invalid workflow ID: {e}")))?;

    start_workflow(&state, &scope, workflow_id, &headers, payload).await
}

/// Validate workflow
/// POST /api/v1/orgs/{org}/workspaces/{ws}/workflows/{wf}/validate
///
/// Makes the checks of an activation on the stored workflow and changes nothing:
/// the structure (cycles, node references, schema version), the fields of every
/// node, and what the slots of the nodes hold in this workspace right now.
///
/// Returns **200 OK** when the checks ran. The body indicates the outcome:
/// - `{valid: true, errors: []}`: the workflow can be activated.
/// - `{valid: false, errors: [{…}]}`: every place to repair. `path` is
///   `/nodes/{key}/parameters/…` for a field of a node's form, and `rule` the rule
///   of the form that its value broke. `path` is
///   `/nodes/{key}/slot_bindings/{slot}` for a slot, and `rule` one of `required`
///   (nothing is chosen), `not_found` (what is chosen does not exist),
///   `ambiguous` (nothing is chosen, and several have the name of the slot) and
///   `incompatible` (what is chosen has another type).
///
/// A 422 is only returned when the stored JSON cannot be parsed at all (i.e.
/// the blob is not a `WorkflowDefinition`), which is treated as a validation
/// error rather than a not-found condition.
#[utoipa::path(
    post,
    path = "/orgs/{org}/workspaces/{ws}/workflows/{wf}/validate",
    tag = "workspaces.workflows",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        ("wf" = String, Path, description = "Workflow identifier (`wf_<ULID>`)."),
    ),
    responses(
        (status = 200, description = "The checks of an activation ran; the body names every place to repair, also each slot that needs a resource or a credential.", body = WorkflowValidateResponse),
        (status = 400, description = "Invalid workflow identifier.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to this workspace.", body = ProblemDetails),
        (status = 404, description = "Workflow does not exist.", body = ProblemDetails),
        (status = 422, description = "Stored definition cannot be parsed as a workflow.", body = ProblemDetails),
        (status = 500, description = "Workflow repository unavailable.", body = ProblemDetails),
        (status = 503, description = "What the slots of the workflow hold could not be found out.", body = ProblemDetails),
    ),
)]
pub async fn validate_workflow_handler(
    State(state): State<AppState>,
    Extension(tenant): Extension<TenantContext>,
    Path((_org, _ws, id)): Path<(String, String, String)>,
) -> ApiResult<Json<WorkflowValidateResponse>> {
    let scope = crate::middleware::tenancy::request_scope(&tenant)?;
    let workflow_id = WorkflowId::parse(&id)
        .map_err(|e| ApiError::validation_message(format!("Invalid workflow ID: {e}")))?;

    let stored = state
        .stored_workflow_scoped(&scope, workflow_id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Workflow {id} not found")))?;

    // Use the same decoding and frozen compiler snapshot as activation. A mutable
    // authoring registry can otherwise accept a definition that the exact
    // activation compiler rejects.
    let workflow_def = WorkflowDefinition::from_document(stored.saved.definition)?;

    let service = state.workflow_activation.as_ref().ok_or_else(|| {
        ApiError::ServiceUnavailable("Workflow activation is not configured".into())
    })?;
    let errors = match service.validate_definition(&scope, &workflow_def).await {
        Ok(()) => Vec::new(),
        Err(WorkflowActivationError::Refused(faults)) => workflow_field_errors(&faults),
        Err(error) => return Err(error.into()),
    };
    Ok(Json(WorkflowValidateResponse {
        valid: errors.is_empty(),
        errors,
    }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{IMMUTABLE_DEFINITION_FIELDS, extract_timestamp};

    #[test]
    fn extract_timestamp_parses_i64() {
        let v = json!({ "created_at": 1_700_000_000_i64 });
        assert_eq!(extract_timestamp(&v, "created_at"), Some(1_700_000_000));
    }

    #[test]
    fn extract_timestamp_parses_rfc3339_string() {
        // Regression for #343: canonical WorkflowDefinition stores
        // `DateTime<Utc>` as an RFC3339 string, not a unix-seconds i64.
        let v = json!({ "updated_at": "2024-01-15T12:34:56Z" });
        let ts = extract_timestamp(&v, "updated_at").expect("rfc3339 parses");
        assert_eq!(ts, 1_705_322_096);
    }

    #[test]
    fn extract_timestamp_rejects_garbage() {
        let v = json!({ "created_at": "not-a-date" });
        assert_eq!(extract_timestamp(&v, "created_at"), None);
    }

    #[test]
    fn extract_timestamp_handles_missing_field() {
        let v = json!({});
        assert_eq!(extract_timestamp(&v, "created_at"), None);
    }

    #[test]
    fn immutable_fields_cover_identity_and_metadata() {
        // Regression for #344: identity/control fields must be in the
        // blocklist so a nested `definition` payload cannot overwrite them.
        for key in ["id", "version", "owner_id", "schema_version"] {
            assert!(
                IMMUTABLE_DEFINITION_FIELDS.contains(&key),
                "identity field `{key}` must be immutable in update_workflow",
            );
        }
        for key in ["name", "description", "created_at", "updated_at"] {
            assert!(
                IMMUTABLE_DEFINITION_FIELDS.contains(&key),
                "metadata field `{key}` must be immutable in update_workflow",
            );
        }
    }
}
