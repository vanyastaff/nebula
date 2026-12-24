//! Moving a node to the version of its action that the server has: what the
//! operator sees and chooses.

use crate::{document::Draft, theme};
use eframe::egui;
use nebula_api_contract::v1::workflow::{
    KeptValueReason, OutdatedWorkflowNode, UpgradeWorkflowNodeRequest, UpgradeWorkflowNodeResponse,
    WorkflowNodeChange,
};

/// The answers of the server for the nodes of a workflow, one for each.
#[derive(Default)]
pub(crate) struct Previews(Vec<Preview>);

/// What the server would do to a node of one revision, or what it has done.
struct Preview {
    revision: u64,
    answer: UpgradeWorkflowNodeResponse,
}

/// What the operator wants to do with an outdated node.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Choice {
    Preview,
    Save,
    Close,
}

impl Previews {
    /// Keep the answer for this revision, unless it leaves nothing to look at.
    pub(crate) fn answered(&mut self, revision: u64, answer: UpgradeWorkflowNodeResponse) {
        self.close(&answer.node);
        let preview = Preview { revision, answer };
        if !preview.answer.applied || !preview.work_left().is_empty() {
            self.0.push(preview);
        }
    }

    pub(crate) fn close(&mut self, node: &str) {
        self.0.retain(|it| it.answer.node != node);
    }

    fn of(&self, node: &str) -> Option<&Preview> {
        self.0.iter().find(|it| it.answer.node == node)
    }
}

impl Preview {
    /// Whether a save would do to the node what the preview shows.
    fn is_about(&self, draft: &Draft, node: &OutdatedWorkflowNode) -> bool {
        !self.answer.applied
            && self.answer.to_version == node.to_version
            && self.revision == draft.base.revision
            && !draft.dirty()
    }

    /// What the server did not do, for the person to finish.
    fn work_left(&self) -> Vec<String> {
        let changes = self.answer.changes.iter().filter(|change| {
            matches!(
                change,
                WorkflowNodeChange::Keep { .. } | WorkflowNodeChange::TakesInput
            )
        });
        changes
            .map(|change| change_line(change, &self.answer))
            .chain(error_lines(&self.answer))
            .collect()
    }
}

/// What to ask the server for a node. It answers with a conflict if it has
/// another version of the action than the one that the operator reads about.
pub(crate) fn request(draft: &Draft, node: &str, apply: bool) -> UpgradeWorkflowNodeRequest {
    UpgradeWorkflowNodeRequest {
        expected_revision: draft.base.revision,
        apply,
        from_version: None,
        to_version: outdated(draft, node).map(|it| it.to_version.clone()),
    }
}

fn outdated<'a>(draft: &'a Draft, node: &str) -> Option<&'a OutdatedWorkflowNode> {
    draft.base.outdated_nodes.iter().find(|it| it.node == node)
}

/// What a node says of its version.
enum Said<'a> {
    /// It is moved, and something is left to do.
    Moved(&'a Preview),
    /// It is for another version, with what a save would do if the operator has
    /// asked for that.
    Outdated(&'a OutdatedWorkflowNode, Option<&'a Preview>),
}

fn said<'a>(draft: &'a Draft, node: &str) -> Option<Said<'a>> {
    let preview = draft.previews.of(node);
    match outdated(draft, node) {
        // Also one that was moved and brought back, or on a newer server.
        Some(node) => Some(Said::Outdated(
            node,
            preview.filter(|it| it.is_about(draft, node)),
        )),
        None => preview.filter(|it| it.answer.applied).map(Said::Moved),
    }
}

/// The part of a node that says that it is outdated, if it is, or what is left
/// to do after it was moved.
pub(crate) fn show(ui: &mut egui::Ui, draft: &Draft, node: &str) -> Option<Choice> {
    let (outdated, preview) = match said(draft, node)? {
        Said::Moved(moved) => return show_moved(ui, moved),
        Said::Outdated(outdated, preview) => (outdated, preview),
    };
    ui.colored_label(theme::WARNING, outdated_note(outdated));
    if !outdated.can_upgrade {
        return None;
    }
    let Some(preview) = preview else {
        let button = egui::Button::new(format!("Move to version {}", outdated.to_version));
        let clicked = ui.add_enabled(draft.is_settled(), button).clicked();
        return clicked.then_some(Choice::Preview);
    };
    for line in preview_lines(&preview.answer) {
        ui.label(line);
    }
    ui.horizontal_wrapped(|ui| {
        let save = theme::primary("Save the new version");
        if ui.add_enabled(draft.is_settled(), save).clicked() {
            return Some(Choice::Save);
        }
        ui.button("Cancel").clicked().then_some(Choice::Close)
    })
    .inner
}

fn show_moved(ui: &mut egui::Ui, moved: &Preview) -> Option<Choice> {
    ui.label(format!(
        "Moved to version {}. This was left to do:",
        moved.answer.to_version
    ));
    for line in moved.work_left() {
        ui.label(line);
    }
    theme::caption(
        ui,
        "This app changes the parameters that are there. Use the HTTP API to add or remove one.",
    );
    let hide = ui.button("Hide this list").clicked();
    hide.then_some(Choice::Close)
}

fn outdated_note(node: &OutdatedWorkflowNode) -> String {
    let versions = format!(
        "Filled in for version {}. The server has version {}.",
        node.from_version, node.to_version
    );
    if node.can_upgrade {
        format!("{versions} Until you move the node, it keeps its parameters as they are.")
    } else {
        // The server may also have the older of the two.
        format!("{versions} Check that the parameters fit that version before you publish.")
    }
}

/// What the operator reads before saving.
fn preview_lines(answer: &UpgradeWorkflowNodeResponse) -> Vec<String> {
    let mut lines: Vec<_> = answer
        .changes
        .iter()
        .map(|change| change_line(change, answer))
        .collect();
    if lines.is_empty() {
        lines.push("The parameters stay as they are.".into());
    }
    lines.extend(error_lines(answer));
    lines
}

fn error_lines(answer: &UpgradeWorkflowNodeResponse) -> impl Iterator<Item = String> {
    let parameters = format!("/nodes/{}/parameters", answer.node);
    answer.errors.iter().map(move |error| {
        let place = error.path.as_deref().unwrap_or_default();
        let place = place.strip_prefix(&parameters).unwrap_or(place);
        format!("To do before publishing: {}: {}", name(place), error.detail)
    })
}

fn change_line(change: &WorkflowNodeChange, answer: &UpgradeWorkflowNodeResponse) -> String {
    // The start of the value that now stands at a place.
    let value = |path: &str| {
        let value = answer.parameters.get("data")?.pointer(path)?.to_string();
        Some(format!(": {}", value.chars().take(64).collect::<String>()))
    };
    match change {
        WorkflowNodeChange::Move { from, to } => format!("{} becomes {}.", name(from), name(to)),
        WorkflowNodeChange::ReplaceValue { path } => format!(
            "{} gets the new name of its value{}",
            name(path),
            value(path).unwrap_or_default()
        ),
        WorkflowNodeChange::SetMissing { path } => format!(
            "{} had no value and gets one{}",
            name(path),
            value(path).unwrap_or_default()
        ),
        WorkflowNodeChange::Remove { path } => {
            format!(
                "{} is removed. The new version does not have it.",
                name(path)
            )
        },
        WorkflowNodeChange::DropSecret { path } => format!(
            "{} is removed. It is a secret now, and a workflow does not store one.",
            name(path)
        ),
        WorkflowNodeChange::Keep { path, reason } => {
            let reason = match reason {
                KeptValueReason::Computed => "It is computed when the workflow runs",
                KeptValueReason::Taken => "Its new place already has a value",
                KeptValueReason::NotAGroup => "Its new place is not a group of parameters",
                _ => "The server could not move it",
            };
            format!("{} stays as it is. {reason}. Check it.", name(path))
        },
        WorkflowNodeChange::TakesInput => "The node has no parameters: it takes what the previous node sends. Check that this fits the new version.".into(),
        _ => "The server makes a change that this app does not know. Check the node.".into(),
    }
}

/// `/message/title` as a person reads it.
fn name(path: &str) -> String {
    let names: Vec<_> = path
        .split('/')
        .skip(1)
        .map(|part| part.replace("~1", "/").replace("~0", "~"))
        .collect();
    if names.is_empty() {
        "The node".into()
    } else {
        names.join(" / ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::tests::snapshot;
    use nebula_api_contract::v1::workflow::WorkflowDocumentResponse;
    use serde_json::json;

    fn answer() -> UpgradeWorkflowNodeResponse {
        serde_json::from_value(json!({
            "node": "echo",
            "action_key": "core.echo",
            "from_version": "1.0.0",
            "to_version": "2.0.0",
            "parameters": { "data": { "format": "md", "priority": "n".repeat(100) } },
            "changes": [
                { "op": "move", "from": "/subject", "to": "/message/title" },
                { "op": "replace_value", "path": "/format" },
                { "op": "set_missing", "path": "/priority" },
                { "op": "keep", "path": "/rows/0/a~1b", "reason": "computed" },
                { "op": "split", "path": "/name" },
            ],
            "errors": [{
                "code": "PLUGIN_PLAN_GRAPH_V1:INVALID_PARAMETER_CONTRACT",
                "detail": "Field is required",
                "path": "/nodes/echo/parameters/channel",
            }],
            "applied": false,
        }))
        .unwrap()
    }

    #[test]
    fn a_preview_names_the_places_as_a_person_reads_them() {
        assert_eq!(
            preview_lines(&answer()),
            [
                "subject becomes message / title.",
                "format gets the new name of its value: \"md\"",
                &format!("priority had no value and gets one: \"{}", "n".repeat(63)),
                "rows / 0 / a/b stays as it is. It is computed when the workflow runs. Check it.",
                "The server makes a change that this app does not know. Check the node.",
                "To do before publishing: channel: Field is required",
            ]
        );
        let mut nothing = answer();
        nothing.changes.clear();
        nothing.errors.clear();
        assert_eq!(
            preview_lines(&nothing),
            ["The parameters stay as they are."]
        );
    }

    /// A workflow with one node that is for version 1.0.0.
    fn outdated_draft(revision: u64) -> Draft {
        Draft::new(outdated_snapshot(revision, "2.0.0")).unwrap()
    }

    fn outdated_snapshot(revision: u64, to: &str) -> WorkflowDocumentResponse {
        let mut document = snapshot(revision, 7);
        document.outdated_nodes = vec![OutdatedWorkflowNode {
            node: "echo".into(),
            action_key: "core.echo".into(),
            from_version: "1.0.0".into(),
            to_version: to.into(),
            can_upgrade: true,
        }];
        document
    }

    /// What the operator sees: the text of a moved node, or whether an outdated
    /// one has its preview.
    fn seen(draft: &Draft) -> Option<Result<Vec<String>, bool>> {
        said(draft, "echo").map(|said| match said {
            Said::Moved(moved) => Ok(moved.work_left()),
            Said::Outdated(_, preview) => Err(preview.is_some()),
        })
    }

    #[test]
    fn a_preview_is_gone_as_soon_as_the_node_is_another_one() {
        let mut draft = outdated_draft(3);
        assert_eq!(seen(&draft), Some(Err(false)));
        draft.previews.answered(3, answer());
        assert_eq!(seen(&draft), Some(Err(true)));
        assert!(said(&draft, "other").is_none());

        draft.edit("echo", "message", "8").unwrap();
        assert_eq!(seen(&draft), Some(Err(false)));
        draft.undo().unwrap();
        assert_eq!(seen(&draft), Some(Err(true)));
        // The server was updated once more.
        draft.saved(outdated_snapshot(3, "3.0.0"));
        assert_eq!(seen(&draft), Some(Err(false)));
        draft.saved(outdated_snapshot(4, "2.0.0"));
        assert_eq!(seen(&draft), Some(Err(false)));
    }

    /// The server refuses when it has another version than the one that the
    /// operator reads on the button or in the preview.
    #[test]
    fn a_request_names_the_version_that_the_operator_sees() {
        let draft = outdated_draft(3);
        for apply in [false, true] {
            let request = request(&draft, "echo", apply);
            assert_eq!(request.to_version.as_deref(), Some("2.0.0"));
            assert_eq!((request.expected_revision, request.apply), (3, apply));
        }
    }

    /// A moved node is not outdated any more, and the server says what it still
    /// needs only once.
    #[test]
    fn what_is_left_to_do_stays_while_the_node_is_edited() {
        let mut draft = outdated_draft(3);
        let mut answer = answer();
        answer.applied = true;
        draft.saved(snapshot(4, 7));
        draft.previews.answered(4, answer.clone());
        let left = Some(Ok(vec![
            "rows / 0 / a/b stays as it is. It is computed when the workflow runs. Check it."
                .to_owned(),
            "To do before publishing: channel: Field is required".to_owned(),
        ]));
        assert_eq!(seen(&draft), left);
        draft.edit("echo", "message", "8").unwrap();
        draft.remote = Some(snapshot(5, 9));
        draft.reapply().unwrap();
        assert_eq!(seen(&draft), left);
        draft.saved(snapshot(6, 8));
        assert_eq!(seen(&draft), left);

        // Another node does not push it out.
        let mut other = answer.clone();
        other.node = "other".into();
        draft.previews.answered(6, other);
        assert_eq!(seen(&draft), left);
        // Somebody has brought the older version back.
        draft.saved(outdated_snapshot(7, "2.0.0"));
        assert_eq!(seen(&draft), Some(Err(false)));

        draft.saved(snapshot(8, 7));
        draft.previews.close("echo");
        assert_eq!(seen(&draft), None);
        answer.changes.truncate(3);
        answer.errors.clear();
        draft.previews.answered(8, answer);
        assert_eq!(seen(&draft), None);
    }
}
