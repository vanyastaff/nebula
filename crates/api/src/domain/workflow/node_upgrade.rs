//! Moving a node of a workflow to the version of its action that this server
//! has.

use std::borrow::Cow;

use axum::{
    Extension, Json,
    extract::{Path, State},
};
use chrono::Utc;
use nebula_core::{TenantContext, WorkflowId};
use nebula_engine::NodeUpgradeFailure;
use nebula_storage_port::dto::WorkflowVersionRecord;
use nebula_workflow::{DocumentError, KeepReason, NodeDefinition, ParameterChange};
use semver::Version;
use serde_json::{Value, json};

use super::{
    dto::{
        KeptValueReason, OutdatedWorkflowNode, UpgradeWorkflowNodeRequest,
        UpgradeWorkflowNodeResponse, WorkflowNodeChange,
    },
    handler::{refuse_plain_secrets, workflow_document},
    stored::StoredWorkflow,
};
use crate::{
    error::{ApiError, ApiResult, ProblemDetails, problem::validation_error_from_diagnostic},
    extractors::ApiJson,
    state::AppState,
};

/// Move a node to the version of its action that this server has
/// POST /api/v1/orgs/{org}/workspaces/{ws}/workflows/{wf}/nodes/{node}/upgrade
///
/// The steps are those that the author of the action gave for the older version.
/// Without `apply` nothing is saved, and the answer shows what they would do. With
/// `apply` the node also gets the version as its `form_version`, and an
/// `interface_version` of another line becomes this version.
///
/// The parameters of a node that already is on this version line stay as they
/// are. If somebody has filled in the newer form by hand, `apply` with
/// `from_version` of this line tells the server so.
#[utoipa::path(
    post,
    path = "/orgs/{org}/workspaces/{ws}/workflows/{wf}/nodes/{node}/upgrade",
    tag = "workspaces.workflows",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        ("wf" = String, Path, description = "Workflow identifier (`wf_<ULID>`)."),
        ("node" = String, Path, description = "Identifier of the node in the workflow that was saved last."),
    ),
    request_body = UpgradeWorkflowNodeRequest,
    responses(
        (status = 200, description = "The parameters for this version, what was done to get there, and what is left to fill in. With `apply` they are saved, as a draft if the workflow is activated.", body = UpgradeWorkflowNodeResponse),
        (status = 400, description = "Invalid workflow identifier or version, or the node cannot be read.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to this workspace.", body = ProblemDetails),
        (status = 404, description = "Workflow or node does not exist.", body = ProblemDetails),
        (status = 409, description = "Concurrent modification detected, or the server has another version of the action than `to_version`.", body = ProblemDetails),
        (status = 422, description = "Request body does not match the request schema, two nodes have this identifier, or the node cannot be moved. In the last case `errors` says why: the server does not have the action or has an older version of it, the action does not say how to come from the version of the node, or that version is not known and `from_version` has to name it.", body = ProblemDetails),
        (status = 500, description = "Workflow repository unavailable.", body = ProblemDetails),
        (status = 503, description = "Workflow start admission is not configured, or the record of the activated versions is unavailable.", body = ProblemDetails),
    ),
)]
pub async fn upgrade_workflow_node(
    State(state): State<AppState>,
    Extension(tenant): Extension<TenantContext>,
    Path((_org, _ws, id, node_id)): Path<(String, String, String, String)>,
    ApiJson(request): ApiJson<UpgradeWorkflowNodeRequest>,
) -> ApiResult<Json<UpgradeWorkflowNodeResponse>> {
    let scope = crate::middleware::tenancy::request_scope(&tenant)?;
    let workflow_id = WorkflowId::parse(&id)
        .map_err(|e| ApiError::validation_message(format!("Invalid workflow ID: {e}")))?;
    let from = version("from_version", request.from_version.as_deref())?;
    let to = version("to_version", request.to_version.as_deref())?;
    let starts = state.workflow_start.as_ref().ok_or_else(|| {
        ApiError::ServiceUnavailable("Workflow start admission is not configured".into())
    })?;
    let stored = state
        .stored_workflow_scoped(&scope, workflow_id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Workflow {id} not found")))?;
    let version = stored.revision;
    if request.expected_revision != version {
        return Err(ApiError::Conflict(
            "Workflow was modified by another request".into(),
        ));
    }

    let mut definition = stored.saved.definition.clone();
    let place = node_mut(&mut definition, &node_id)?;
    if let Some(activated) = stored.activated() {
        keep_form_version(&activated.definition, place);
    }
    let upgrade = starts
        .upgrade_node(&read_node(place)?, from.as_ref(), activation(&stored))
        .await;
    // Whoever saw a preview for another version has to look again, also when
    // there is no way to this one.
    let installed = match &upgrade {
        Ok(upgrade) => Some(&upgrade.to),
        Err(NodeUpgradeFailure::Refused(error)) => error.installed(),
        Err(_) => None,
    };
    if let (Some(seen), Some(installed)) = (&to, installed)
        && seen != installed
    {
        return Err(ApiError::Conflict(format!(
            "The server has version {installed} of the action now"
        )));
    }
    let upgrade = upgrade?;
    let applied = request.apply
        && upgrade
            .write_to(place)
            .map_err(|_| ApiError::Internal("Upgraded node cannot be written".into()))?;
    let document = if applied {
        // An older secret in another node is not a matter of this one.
        refuse_plain_secrets(&state, &json!({ "nodes": [&*place] }))?;
        definition["updated_at"] = json!(Utc::now().to_rfc3339());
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
        Some(workflow_document(&state, workflow_id, &stored, saved).await)
    } else {
        None
    };
    Ok(Json(UpgradeWorkflowNodeResponse {
        node: node_id,
        action_key: upgrade.action_key.to_string(),
        from_version: upgrade.from.to_string(),
        to_version: upgrade.to.to_string(),
        parameters: serde_json::to_value(&upgrade.parameters)
            .map_err(|_| ApiError::Internal("Upgraded parameters cannot be written".into()))?,
        changes: upgrade.changes.iter().map(change).collect(),
        errors: upgrade
            .diagnostics
            .iter()
            .map(validation_error_from_diagnostic)
            .collect(),
        applied,
        document,
    }))
}

/// The nodes of `version` whose action has another version on this server.
pub(super) async fn outdated_nodes(
    state: &AppState,
    id: WorkflowId,
    stored: &StoredWorkflow,
    version: &WorkflowVersionRecord,
) -> Vec<OutdatedWorkflowNode> {
    let Some(starts) = &state.workflow_start else {
        return Vec::new();
    };
    let mut definition = Cow::Borrowed(&version.definition);
    if let Some(activated) = stored.activated()
        && activated.number != version.number
    {
        keep_form_versions(&activated.definition, definition.to_mut());
    }
    match starts.outdated_nodes(&definition, activation(stored)).await {
        Ok(nodes) => nodes
            .into_iter()
            .map(|it| OutdatedWorkflowNode {
                node: it.node,
                action_key: it.action_key.to_string(),
                from_version: it.from.to_string(),
                to_version: it.to.to_string(),
                can_upgrade: it.can_upgrade,
            })
            .collect(),
        // The workflow can be read and edited without this.
        Err(error) => {
            tracing::warn!(workflow_id = %id, %error, "cannot tell which nodes of a workflow are outdated");
            Vec::new()
        },
    }
}

/// Write into the nodes of `definition` for which version they were filled in,
/// as far as only the activated version says it. Another one is about to be
/// published, and then nobody finds the activated one and its plan any more.
pub(super) async fn note_form_versions(
    state: &AppState,
    stored: &StoredWorkflow,
    definition: &mut Value,
) {
    if let Some(activated) = stored.activated() {
        keep_form_versions(&activated.definition, definition);
    }
    if let Some(starts) = &state.workflow_start {
        starts
            .note_form_versions(definition, activation(stored))
            .await;
    }
}

/// Give the nodes of `edited` without a version the one that they have in
/// `before`.
///
/// An editor that does not know the field leaves it out. Without it a node that
/// was moved already would count as one of the activated version again. And one
/// that was activated with the parameters of an older version would count as one
/// of the version in the activated plan.
pub(super) fn keep_form_versions(before: &Value, edited: &mut Value) {
    let edited = edited.get_mut("nodes").and_then(Value::as_array_mut);
    for node in edited.into_iter().flatten() {
        keep_form_version(before, node);
    }
}

fn keep_form_version(before: &Value, node: &mut Value) {
    if node.get("form_version").is_some_and(Value::is_string) {
        return;
    }
    let same = ["id", "plugin_key", "action_key"];
    let mut nodes = nodes_of(before);
    let old = nodes.find(|old| {
        same.iter()
            .all(|key| node.get(key).is_some() && old.get(key) == node.get(key))
    });
    if let Some(version) = old.and_then(|old| old.get("form_version")) {
        node["form_version"] = version.clone();
    }
}

fn nodes_of(document: &Value) -> impl Iterator<Item = &Value> {
    let nodes = document.get("nodes").and_then(Value::as_array);
    nodes.into_iter().flatten()
}

fn version(field: &str, text: Option<&str>) -> ApiResult<Option<Version>> {
    text.map(Version::parse)
        .transpose()
        .map_err(|e| ApiError::validation_message(format!("Invalid `{field}`: {e}")))
}

fn activation(stored: &StoredWorkflow) -> Option<nebula_storage_port::dto::WorkflowActivation> {
    stored.activated()?.activation
}

/// The node of a stored document. A draft may have two of the same name.
fn node_mut<'a>(definition: &'a mut Value, node_id: &str) -> ApiResult<&'a mut Value> {
    let nodes = definition.get_mut("nodes").and_then(Value::as_array_mut);
    let mut found = nodes
        .into_iter()
        .flatten()
        .filter(|node| node.get("id").and_then(Value::as_str) == Some(node_id));
    let node = found
        .next()
        .ok_or_else(|| ApiError::NotFound(format!("Node {node_id} not found")))?;
    if found.next().is_some() {
        return Err(ApiError::Unprocessable(format!(
            "The workflow has several nodes called {node_id}"
        )));
    }
    Ok(node)
}

fn read_node(node: &Value) -> ApiResult<NodeDefinition> {
    nebula_workflow::check_document_parameters(&json!({ "nodes": [node] }))?;
    // Keys are read from text alone, not from a tree in memory.
    let node = serde_json::from_str(&node.to_string()).map_err(DocumentError::Decode)?;
    Ok(node)
}

fn change(change: &ParameterChange) -> WorkflowNodeChange {
    match change {
        ParameterChange::Move { from, to } => WorkflowNodeChange::Move {
            from: from.to_string(),
            to: to.to_string(),
        },
        ParameterChange::ReplaceValue { path } => WorkflowNodeChange::ReplaceValue {
            path: path.to_string(),
        },
        ParameterChange::SetMissing { path } => WorkflowNodeChange::SetMissing {
            path: path.to_string(),
        },
        ParameterChange::Remove { path } => WorkflowNodeChange::Remove {
            path: path.to_string(),
        },
        ParameterChange::DropSecret { path } => WorkflowNodeChange::DropSecret {
            path: path.to_string(),
        },
        ParameterChange::Keep { path, reason } => WorkflowNodeChange::Keep {
            path: path.to_string(),
            reason: match reason {
                KeepReason::Computed => KeptValueReason::Computed,
                KeepReason::Taken => KeptValueReason::Taken,
                KeepReason::NotAGroup => KeptValueReason::NotAGroup,
                _ => KeptValueReason::Unknown,
            },
        },
        ParameterChange::TakesInput => WorkflowNodeChange::TakesInput,
        _ => WorkflowNodeChange::Unknown,
    }
}
