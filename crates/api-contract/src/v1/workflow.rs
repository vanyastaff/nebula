//! Workflow DTOs

use serde::{Deserialize, Deserializer, Serialize};
#[cfg(feature = "openapi")]
use utoipa::ToSchema;

use super::problem::ValidationFieldError;

fn deserialize_present_json_value<'de, D>(
    deserializer: D,
) -> Result<Option<serde_json::Value>, D::Error>
where
    D: Deserializer<'de>,
{
    serde_json::Value::deserialize(deserializer).map(Some)
}

/// Create workflow request
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct CreateWorkflowRequest {
    /// Workflow name
    pub name: String,

    /// Description
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Workflow definition (JSON)
    pub definition: serde_json::Value,
}

/// Update workflow request
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct UpdateWorkflowRequest {
    /// Workflow name
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// Description
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Workflow definition (JSON)
    #[serde(
        default,
        deserialize_with = "deserialize_present_json_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub definition: Option<serde_json::Value>,
}

/// Editable workflow update with an optional revision fence.
/// Flattening preserves the existing update wire shape and Rust request type.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct UpdateWorkflowDocumentRequest {
    /// Existing workflow update fields.
    #[serde(flatten)]
    pub update: UpdateWorkflowRequest,
    /// Revision observed by the editor. A stale revision returns 409 without writing.
    /// Legacy callers may omit it and retain server-side race protection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
}

/// Whether a workflow starts on this build of the server. A start can still be
/// refused for another reason, for example because a resource that the workflow
/// uses was deleted.
///
/// More states may be added. One that this build does not know reads as
/// [`Unknown`](Self::Unknown).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WorkflowState {
    /// No version is activated. The workflow does not start.
    Inactive,
    /// A version is activated and fits this build. `has_draft` says whether
    /// something else was saved since.
    Active,
    /// The activated version was activated on another build of the server and
    /// does not start on this one: something that it uses has changed. `errors`
    /// says what to check in that version. With `has_draft` an activation
    /// publishes the draft instead, which `POST .../workflows/{wf}/validate`
    /// checks.
    NeedsActivation,
    /// A state that this build does not know.
    #[serde(other)]
    Unknown,
}

/// Workflow response
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct WorkflowResponse {
    /// Workflow ID
    pub id: String,

    /// Workflow name
    pub name: String,

    /// Description
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Created at (timestamp)
    pub created_at: i64,

    /// Updated at (timestamp)
    pub updated_at: i64,

    /// Whether the workflow is activated for this build of the server. Absent if
    /// the server cannot tell, for example because it does not start workflows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<WorkflowState>,

    /// What to check in a workflow whose `state` is `needs_activation`, in the
    /// shape that a refused start and a refused activation have. The paths are
    /// places of the activated version, also if a draft was saved since. A list
    /// of workflows gives the first three for each of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<ValidationFieldError>,

    /// Whether the saved workflow is a draft: it is another one than the
    /// activated version, which starts use until the draft is activated.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_draft: bool,
}

/// Editable workflow snapshot. Revision is the storage CAS counter, not semver.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct WorkflowDocumentResponse {
    /// Workflow metadata, flattened for compatibility with metadata-only readers.
    #[serde(flatten)]
    pub workflow: WorkflowResponse,
    /// Full persisted definition, including server-owned identity fields. It is
    /// the one that was saved last, and the activated one in the answer of
    /// `GET .../workflows/{wf}/active`.
    pub definition: serde_json::Value,
    /// Revision to supply as `expected_revision` on the next save or activation.
    pub revision: u64,
}

/// Optional editor revision fence for activation and deactivation; legacy
/// callers may omit it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams))]
#[cfg_attr(feature = "openapi", into_params(parameter_in = Query))]
pub struct ActivateWorkflowParams {
    /// Change only the revision that the operator reviewed.
    #[serde(default)]
    pub expected_revision: Option<u64>,
}

/// List workflows response
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ListWorkflowsResponse {
    /// Workflows
    pub workflows: Vec<WorkflowResponse>,

    /// Total count
    pub total: usize,

    /// Page number
    pub page: usize,

    /// Page size
    pub page_size: usize,
}

/// Workflow validate response
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct WorkflowValidateResponse {
    /// Whether the workflow definition is valid
    pub valid: bool,

    /// What activation would refuse, in the shape its own rejection has (empty
    /// when `valid` is `true`)
    pub errors: Vec<ValidationFieldError>,
}
