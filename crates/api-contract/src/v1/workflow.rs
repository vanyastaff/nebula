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
    ///
    /// With it the server keeps the `form_version` of a node that the editor left
    /// out. Without it an editor sends that field back as it has read it, or a
    /// node counts as one of the activated version again.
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
    /// The nodes of this `definition` that were filled in for another version of
    /// their action than the server has. Such a version may ask for other
    /// parameters: `POST .../workflows/{wf}/nodes/{node}/upgrade` moves a node.
    ///
    /// A node whose version nobody recorded is not here, for example one that
    /// was never activated and asks for no version. The list is also absent when
    /// the server cannot tell at the moment. An activated workflow may have such
    /// nodes: it runs with their parameters as they are, and they stay here as
    /// long as an upgrade would change them or have something to look at.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outdated_nodes: Vec<OutdatedWorkflowNode>,
}

/// A node whose parameters are for another version of its action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct OutdatedWorkflowNode {
    /// Identifier of the node.
    pub node: String,
    /// Key of its action.
    pub action_key: String,
    /// The version that its parameters were filled in for.
    pub from_version: String,
    /// The version that the server has.
    pub to_version: String,
    /// Whether the action says how to come from one to the other. If not, a
    /// person fills in the parameters. It is also `false` when the server has the
    /// older of the two, for example after a rollback: a server with the newer
    /// one runs the node as it is.
    pub can_upgrade: bool,
}

/// Request to move a node to the version of its action that the server has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(deny_unknown_fields)]
pub struct UpgradeWorkflowNodeRequest {
    /// Revision that the person sees. Another one returns 409.
    pub expected_revision: u64,
    /// Whether to save the result. Without it the answer is a preview.
    #[serde(default)]
    pub apply: bool,
    /// The version that the parameters were filled in for, if the server does not
    /// know it or is wrong. If a person has filled in the form of `to_version` by
    /// hand, naming that version here with `apply` tells the server so and
    /// changes no parameter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_version: Option<String>,
    /// The version that the person saw in the preview. If the server has another
    /// one by now, it returns 409.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_version: Option<String>,
}

/// A node in the version of its action that the server has.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct UpgradeWorkflowNodeResponse {
    /// Identifier of the node.
    pub node: String,
    /// Key of its action.
    pub action_key: String,
    /// The version that its parameters were filled in for.
    pub from_version: String,
    /// The version that the server has.
    pub to_version: String,
    /// The parameters for this version, in the shape of the `parameters` of a
    /// node.
    pub parameters: serde_json::Value,
    /// What was done to the parameters to get there, in this order. With `apply`
    /// the node also gets `to_version` as its `form_version`, and as its
    /// `interface_version` if that asked for another line.
    pub changes: Vec<WorkflowNodeChange>,
    /// What the parameters still need before the workflow can be activated. A
    /// node can be saved with it.
    ///
    /// An empty list is not all: other nodes, the connections and whether what
    /// this node reads from others fits its new fields are not checked here.
    /// `POST .../workflows/{wf}/validate` does that after `apply`.
    pub errors: Vec<ValidationFieldError>,
    /// Whether the workflow was saved with the result. `false` for a preview,
    /// and also if there was nothing to do.
    pub applied: bool,
    /// The saved workflow, if it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document: Option<WorkflowDocumentResponse>,
}

/// One thing that was done to the parameters of a node.
///
/// The places are RFC 6901 pointers with the rows of a list by their number. A
/// place where a value is now points into the `data` of `parameters`, unless a
/// later change says that the value is gone. No value is named.
///
/// More kinds may be added. One that this build does not know reads as
/// [`Unknown`](Self::Unknown).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(tag = "op", rename_all = "snake_case")]
#[non_exhaustive]
pub enum WorkflowNodeChange {
    /// A value stands at another place.
    Move {
        /// Where it was.
        from: String,
        /// Where it is.
        to: String,
    },
    /// A value is spelled in another way.
    ReplaceValue {
        /// The place of the value.
        path: String,
    },
    /// A value that was missing was written.
    SetMissing {
        /// The place of the value.
        path: String,
    },
    /// A value that this version does not have is gone.
    Remove {
        /// Where it was.
        path: String,
    },
    /// A value is gone because the field now holds a secret. It belongs into a
    /// credential.
    DropSecret {
        /// Where it was.
        path: String,
    },
    /// A value was left as it was, and somebody has to look at it.
    Keep {
        /// The place of the value.
        path: String,
        /// What was in the way.
        reason: KeptValueReason,
    },
    /// The node has no parameters, so its input is what the previous node sends.
    /// The action has another form now, and somebody has to look whether that
    /// input still fits.
    TakesInput,
    /// A kind that this build does not know.
    #[serde(other)]
    Unknown,
}

/// Why a value was left as it was. One that this build does not know reads as
/// [`Unknown`](Self::Unknown).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum KeptValueReason {
    /// It is computed when the node runs, so nobody can tell whether it still
    /// has the older form.
    Computed,
    /// Its new place already has a value, or its field has one under the key,
    /// which is read before the other name that this value has.
    Taken,
    /// Its new place is inside something that is not a group of fields.
    NotAGroup,
    /// A reason that this build does not know.
    #[serde(other)]
    Unknown,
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
