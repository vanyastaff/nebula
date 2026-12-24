//! Workflow editing commands and draft recovery, independent of presentation.

use crate::node_upgrade::Previews;
use nebula_api_contract::v1::workflow::{
    UpdateWorkflowDocumentRequest, UpdateWorkflowRequest, WorkflowDocumentResponse,
    WorkflowResponse,
};
use serde_json::{Value, json};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum EditError {
    #[error("This server does not expose an editable workflow document.")]
    UnsupportedDocument,
    #[error("The selected parameter no longer exists or is computed when the node runs.")]
    MissingParameter,
    #[error("Enter a valid JSON value for the parameter.")]
    InvalidValue,
}

#[derive(Clone)]
struct ParameterEdit {
    node: String,
    parameter: String,
    before: Value,
    after: Value,
}

pub(crate) struct Draft {
    pub(crate) base: WorkflowDocumentResponse,
    pub(crate) definition: Value,
    undo: Vec<ParameterEdit>,
    redo: Vec<ParameterEdit>,
    /// A read never replaces an unsaved draft. Conflict recovery is explicit.
    pub(crate) remote: Option<WorkflowDocumentResponse>,
    pub(crate) uncertain_save: bool,
    pub(crate) save_conflict: bool,
    /// What the server said about moving the nodes to another version.
    pub(crate) previews: Previews,
    /// Set before dispatch; retained through disconnect until a receipt is known.
    pub(crate) start_key: Option<String>,
    pub(crate) execution_id: Option<String>,
}

fn parameter_mut<'a>(
    definition: &'a mut Value,
    node: &str,
    parameter: &str,
) -> Result<&'a mut Value, EditError> {
    let nodes = definition
        .get_mut("nodes")
        .and_then(Value::as_array_mut)
        .ok_or(EditError::MissingParameter)?;
    let entry = nodes
        .iter_mut()
        .find(|entry| entry["id"].as_str() == Some(node))
        .ok_or(EditError::MissingParameter)?;
    if source_kind(&entry["parameters"], parameter).is_some() {
        return Err(EditError::MissingParameter);
    }
    entry
        .pointer_mut("/parameters/data")
        .and_then(|data| data.get_mut(parameter))
        .ok_or(EditError::MissingParameter)
}

/// Show in the list what the server has just said about one of its workflows.
pub(crate) fn refresh_listed(listed: &mut [WorkflowResponse], workflow: &WorkflowResponse) {
    if let Some(entry) = listed.iter_mut().find(|entry| entry.id == workflow.id) {
        entry.clone_from(workflow);
    }
}

/// The kind of source that fills a parameter, or a place inside it, when the node
/// runs. Such a parameter is not edited as plain data.
pub(crate) fn source_kind<'a>(parameters: &'a Value, parameter: &str) -> Option<&'a str> {
    let sources = parameters["sources"].as_array()?;
    let source = sources.iter().find(|source| {
        source["path"]
            .as_str()
            .and_then(|path| path.strip_prefix('/'))
            .and_then(|path| path.split('/').next())
            .is_some_and(|key| key.replace("~1", "/").replace("~0", "~") == parameter)
    })?;
    Some(source["kind"].as_str().unwrap_or("unknown"))
}

impl Draft {
    pub(crate) fn new(base: WorkflowDocumentResponse) -> Result<Self, EditError> {
        if base.revision == 0
            || !base.definition["nodes"].is_array()
            || base.definition["id"].as_str() != Some(&base.workflow.id)
        {
            return Err(EditError::UnsupportedDocument);
        }
        Ok(Self {
            definition: base.definition.clone(),
            base,
            undo: Vec::new(),
            redo: Vec::new(),
            remote: None,
            uncertain_save: false,
            save_conflict: false,
            previews: Previews::default(),
            start_key: None,
            execution_id: None,
        })
    }

    pub(crate) fn dirty(&self) -> bool {
        self.definition != self.base.definition
    }

    /// Whether the server has what the operator sees, so that it can work on it.
    pub(crate) fn is_settled(&self) -> bool {
        !self.dirty() && self.remote.is_none() && !self.uncertain_save && !self.save_conflict
    }

    /// Whether `document` has the nodes that the operator published. The server
    /// writes out what a node leaves to a default, and for which version of its
    /// action it was filled in.
    pub(crate) fn is_published_as(&self, document: &WorkflowDocumentResponse) -> bool {
        let nodes = |definition: &'_ Value| definition["nodes"].as_array().cloned();
        let (Some(mine), Some(theirs)) = (nodes(&self.definition), nodes(&document.definition))
        else {
            return false;
        };
        let keeps = |mine: &Value, theirs: &Value| {
            mine.as_object().is_some_and(|fields| {
                fields
                    .iter()
                    .all(|(name, value)| name == "form_version" || theirs[name] == *value)
            })
        };
        mine.len() == theirs.len() && mine.iter().zip(&theirs).all(|(a, b)| keeps(a, b))
    }

    #[tracing::instrument(name = "client.document.edit", skip_all)]
    pub(crate) fn edit(
        &mut self,
        node: &str,
        parameter: &str,
        text: &str,
    ) -> Result<(), EditError> {
        let after: Value = serde_json::from_str(text).map_err(|_| EditError::InvalidValue)?;
        let slot = parameter_mut(&mut self.definition, node, parameter)?;
        if *slot != after {
            let before = std::mem::replace(slot, after.clone());
            self.undo.push(ParameterEdit {
                node: node.into(),
                parameter: parameter.into(),
                before,
                after,
            });
            self.redo.clear();
        }
        Ok(())
    }

    pub(crate) fn undo(&mut self) -> Result<(), EditError> {
        if let Some(edit) = self.undo.last() {
            *parameter_mut(&mut self.definition, &edit.node, &edit.parameter)? =
                edit.before.clone();
        }
        if let Some(edit) = self.undo.pop() {
            self.redo.push(edit);
        }
        Ok(())
    }

    pub(crate) fn redo(&mut self) -> Result<(), EditError> {
        if let Some(edit) = self.redo.last() {
            *parameter_mut(&mut self.definition, &edit.node, &edit.parameter)? = edit.after.clone();
        }
        if let Some(edit) = self.redo.pop() {
            self.undo.push(edit);
        }
        Ok(())
    }

    pub(crate) fn save_request(&self) -> UpdateWorkflowDocumentRequest {
        // Only the nodes field is edited. Preserve every other server field verbatim.
        UpdateWorkflowDocumentRequest {
            expected_revision: Some(self.base.revision),
            update: UpdateWorkflowRequest {
                name: None,
                description: None,
                definition: Some(json!({"nodes": self.definition["nodes"]})),
            },
        }
    }

    pub(crate) fn saved(&mut self, document: WorkflowDocumentResponse) {
        self.definition = document.definition.clone();
        self.base = document;
        self.undo.clear();
        self.redo.clear();
        self.remote = None;
        self.uncertain_save = false;
        self.save_conflict = false;
    }

    /// Reapply only the operator's parameter commands to a freshly read snapshot.
    /// The presentation must make any overlapping overwrite explicit before calling.
    pub(crate) fn reapply(&mut self) -> Result<(), EditError> {
        let Some(remote) = &self.remote else {
            return Ok(());
        };
        let mut next = Self::new(remote.clone())?;
        for edit in &self.undo {
            let slot = parameter_mut(&mut next.definition, &edit.node, &edit.parameter)?;
            let before = std::mem::replace(slot, edit.after.clone());
            next.undo.push(ParameterEdit {
                before,
                ..edit.clone()
            });
        }
        next.previews = std::mem::take(&mut self.previews);
        next.start_key.clone_from(&self.start_key);
        next.execution_id.clone_from(&self.execution_id);
        *self = next;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    pub(crate) fn snapshot(revision: u64, value: i64) -> WorkflowDocumentResponse {
        serde_json::from_value(json!({"id":"wf_test","name":"Echo","created_at":0,"updated_at":0,"revision":revision,"definition":{"id":"wf_test","nodes":[{"id":"echo","parameters":{
            "data":{"message":value,"computed":null},
            "sources":[{"kind":"expression","path":"/computed","text":"$input"}]
        }}],"unknown_future_field":true}})).unwrap()
    }
    #[test]
    fn typed_edits_undo_redo_and_wire_patch_preserve_server_identity() {
        let mut draft = Draft::new(snapshot(1, 7)).unwrap();
        draft.edit("echo", "message", "8").unwrap();
        assert!(draft.dirty());
        draft.undo().unwrap();
        assert!(!draft.dirty());
        draft.redo().unwrap();
        let request = draft.save_request();
        assert_eq!(request.expected_revision, Some(1));
        assert_eq!(
            request.update.definition.unwrap()["nodes"][0]["parameters"]["data"]["message"],
            8
        );
        assert_eq!(draft.definition["unknown_future_field"], true);
        assert!(draft.edit("echo", "message", "invalid json").is_err());
        assert_eq!(
            draft.edit("echo", "computed", "8"),
            Err(EditError::MissingParameter)
        );
        assert_eq!(
            draft.definition["nodes"][0]["parameters"]["data"]["message"],
            8
        );
    }
    #[test]
    fn what_a_publication_writes_out_is_not_another_workflow() {
        let draft = Draft::new(snapshot(1, 7)).unwrap();
        let mut published = snapshot(2, 7);
        let node = &mut published.definition["nodes"][0];
        node["form_version"] = json!("1.2.0");
        node["enabled"] = json!(true);
        assert!(draft.is_published_as(&published));
        assert!(!draft.is_published_as(&snapshot(2, 8)));
        published.definition["nodes"] = json!([]);
        assert!(!draft.is_published_as(&published));
        // Published again, on a server with a newer version of the action.
        let mut later = snapshot(3, 7);
        later.definition["nodes"][0]["form_version"] = json!("1.2.0");
        let mut newer = later.clone();
        newer.definition["nodes"][0]["form_version"] = json!("2.0.0");
        assert!(Draft::new(later).unwrap().is_published_as(&newer));
    }
    #[test]
    fn a_published_workflow_is_no_longer_listed_as_one_to_publish() {
        use nebula_api_contract::v1::workflow::WorkflowState;
        let mut published = snapshot(2, 7).workflow;
        published.state = Some(WorkflowState::Active);
        let mut other = published.clone();
        other.id = "wf_other".into();
        let mut listed = [other, published.clone()];
        for entry in &mut listed {
            entry.state = Some(WorkflowState::NeedsActivation);
        }
        refresh_listed(&mut listed, &published);
        assert_eq!(listed[0].state, Some(WorkflowState::NeedsActivation));
        assert_eq!(listed[1].state, Some(WorkflowState::Active));
    }
    #[test]
    fn a_source_inside_a_parameter_makes_all_of_it_computed() {
        let parameters = json!({
            "data": {"a/b": {"rows": [null]}, "a": 1},
            "sources": [{"kind": "template", "path": "/a~1b/rows/0", "text": ""}]
        });
        assert_eq!(source_kind(&parameters, "a/b"), Some("template"));
        assert_eq!(source_kind(&parameters, "a"), None);
    }
    #[test]
    fn conflict_recovery_reapplies_commands_without_losing_other_remote_changes() {
        let mut draft = Draft::new(snapshot(1, 7)).unwrap();
        draft.edit("echo", "message", "9").unwrap();
        let mut remote = snapshot(2, 8);
        remote.definition["new_remote_field"] = json!(42);
        draft.remote = Some(remote);
        draft.reapply().unwrap();
        assert_eq!(draft.base.revision, 2);
        assert_eq!(draft.definition["new_remote_field"], 42);
        draft.undo().unwrap();
        assert_eq!(
            draft.definition["nodes"][0]["parameters"]["data"]["message"],
            8
        );
    }
    #[test]
    fn deleted_node_during_conflict_does_not_destroy_local_draft() {
        let mut draft = Draft::new(snapshot(1, 7)).unwrap();
        draft.edit("echo", "message", "9").unwrap();
        let mut remote = snapshot(2, 8);
        remote.definition["nodes"] = json!([]);
        draft.remote = Some(remote);
        assert_eq!(draft.reapply(), Err(EditError::MissingParameter));
        assert!(draft.dirty());
        assert_eq!(draft.base.revision, 1);
    }
}
