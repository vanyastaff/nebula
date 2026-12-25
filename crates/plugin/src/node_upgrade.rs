//! Moving a node of a stored workflow to the version line of its action that
//! this build has.

use std::collections::BTreeMap;

use nebula_action::ActionDefinition;
use nebula_core::{ActionKey, NodeKey, PluginKey};
use nebula_error::{ActivationDiagnostic, ActivationDiagnostics, ErrorCategory, ErrorCode};
use nebula_schema::ValidationError;
use nebula_workflow::{
    NodeDefinition, NodeParameters, ParameterChange, ParameterStep, ParameterUpgrade, VersionLine,
    WorkflowDefinition,
};
use semver::Version;
use serde_json::Value;

use crate::{
    compiler::{AuthoredSite, JsonPointer, qualify_action_key},
    plan::{ExecutablePlanRevision, draft_secrets},
    registry::FrozenPluginRegistry,
};

/// The version that the action of each node had when a workflow was compiled.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeActionVersions(BTreeMap<String, (String, Version)>);

/// A node whose parameters were filled in for another version line of its action
/// than the one this build has.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OutdatedNode {
    /// The node.
    pub node: String,
    /// The namespaced key of its action.
    pub action_key: ActionKey,
    /// The version for whose form the parameters were filled in.
    pub from: Version,
    /// The version of this build.
    pub to: Version,
    /// Whether the action says how to get from one to the other.
    pub can_upgrade: bool,
}

/// The parameters of a node for the version of its action that this build has.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct NodeUpgrade {
    /// The namespaced key of the action.
    pub action_key: ActionKey,
    /// The version for whose form the parameters were filled in.
    pub from: Version,
    /// The version of this build.
    pub to: Version,
    /// The parameters after the steps of the action.
    pub parameters: NodeParameters,
    /// What the steps did.
    pub changes: Vec<ParameterChange>,
    /// What the new form still asks for at this node.
    ///
    /// Without any the workflow may still not be ready: whether what the node
    /// reads from other nodes fits its new fields, and what they read from it,
    /// only the compilation of the workflow says. It also looks at the slots of
    /// a node whose parameters are wrong.
    pub diagnostics: Vec<ActivationDiagnostic>,
    /// Whether the caller named `from`, who may know more than the node says.
    is_from_named: bool,
}

/// Why a node cannot be moved to the version of this build.
#[derive(Debug, Clone, thiserror::Error)]
#[error("node `{node}` cannot be moved to the version of this build: {reason}")]
pub struct NodeUpgradeError {
    node: NodeKey,
    reason: Box<NodeUpgradeRefusal>,
}

/// The reason in a [`NodeUpgradeError`].
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum NodeUpgradeRefusal {
    /// This build has no such action.
    #[error("this build does not have its action")]
    MissingAction {
        /// The key as the node spells it.
        action_key: ActionKey,
    },
    /// Nothing says for which version the parameters were filled in.
    #[error("it is not known for which version its parameters were filled in")]
    VersionUnknown,
    /// The parameters are for a newer version line than this build has.
    #[error("its parameters are for {from} and this build has {installed}")]
    InstalledIsOlder {
        /// The version of the parameters.
        from: Version,
        /// The version of this build.
        installed: Version,
    },
    /// The action does not say what became of the parameters of that version.
    #[error("version {installed} of its action does not say how to come from {from}")]
    NotDescribed {
        /// The version of the parameters.
        from: Version,
        /// The version of this build.
        installed: Version,
        /// The older versions that the action knows.
        described: Vec<VersionLine>,
    },
    /// The parameters are over the limits of a value.
    #[error("its parameters are too large")]
    TooLarge(ValidationError),
}

impl NodeUpgradeError {
    /// Why the node stays as it is.
    #[must_use]
    pub fn reason(&self) -> &NodeUpgradeRefusal {
        &self.reason
    }

    /// The version of the action in this build, if there is no way to it.
    #[must_use]
    pub fn installed(&self) -> Option<&Version> {
        match &*self.reason {
            NodeUpgradeRefusal::InstalledIsOlder { installed, .. }
            | NodeUpgradeRefusal::NotDescribed { installed, .. } => Some(installed),
            _ => None,
        }
    }
}

impl nebula_error::Classify for NodeUpgradeError {
    fn category(&self) -> ErrorCategory {
        ErrorCategory::Validation
    }

    fn code(&self) -> ErrorCode {
        ErrorCode::new("PLUGIN_NODE_UPGRADE:UNAVAILABLE")
    }
}

impl ActivationDiagnostics for NodeUpgradeError {
    fn activation_diagnostics(&self) -> Vec<ActivationDiagnostic> {
        let (code, field, expected, actual, remediation) = match &*self.reason {
            NodeUpgradeRefusal::MissingAction { action_key } => (
                "MISSING_ACTION",
                "action_key",
                "<registered-action>".to_owned(),
                action_key.to_string(),
                "use a server that has the plugin of the action",
            ),
            NodeUpgradeRefusal::VersionUnknown => (
                "VERSION_UNKNOWN",
                "form_version",
                "<version-of-the-form>".to_owned(),
                "<missing>".to_owned(),
                "name the version of the action for which the parameters were filled in",
            ),
            NodeUpgradeRefusal::InstalledIsOlder { from, installed } => (
                "INSTALLED_IS_OLDER",
                "form_version",
                VersionLine::of(installed).to_string(),
                from.to_string(),
                "use a server with a newer version of the plugin",
            ),
            NodeUpgradeRefusal::NotDescribed {
                from, described, ..
            } => (
                "NOT_DESCRIBED",
                "form_version",
                if described.is_empty() {
                    "<no-older-version>".to_owned()
                } else {
                    let lines: Vec<_> = described.iter().map(ToString::to_string).collect();
                    lines.join("|")
                },
                from.to_string(),
                "fill in the parameters for the version of this build by hand",
            ),
            NodeUpgradeRefusal::TooLarge(_) => (
                "INVALID_PARAMETERS",
                "parameters",
                "<valid-parameter-contract>".to_owned(),
                "<unsupported-variant>".to_owned(),
                "make the parameters of the node smaller",
            ),
        };
        let place = JsonPointer::root("nodes").child(self.node.as_str());
        let diagnostic = ActivationDiagnostic::new(
            format!("PLUGIN_NODE_UPGRADE:{code}"),
            place.child(field).into_string(),
            expected,
            actual,
            remediation,
        );
        let rule = match &*self.reason {
            NodeUpgradeRefusal::TooLarge(error) => Some((error.code(), error.message())),
            _ => None,
        };
        diagnostic
            .into_iter()
            .map(|it| match rule {
                Some((code, message)) => it.with_rule(code, message),
                None => it,
            })
            .collect()
    }
}

impl NodeUpgrade {
    /// Write the upgrade into a node of a stored workflow document.
    ///
    /// Only what belongs to the version is written: the parameters, the version
    /// they are for, and a version that the author asked for and this build does
    /// not have. The rest of the node stays as it is stored.
    ///
    /// The answer is whether something was written: a node that is on this
    /// version line already stays as it is. Only if the caller named that version
    /// and the node says none, it gets the version, because an activated plan may
    /// say an older one.
    ///
    /// # Errors
    ///
    /// A serialization error, which parameters that were read before do not
    /// cause.
    pub fn write_to(&self, node: &mut Value) -> Result<bool, serde_json::Error> {
        let line = VersionLine::of(&self.to);
        let is_other = |version: Option<Version>| version.is_some_and(|it| !line.contains(&it));
        let has_other_pin = is_other(pinned_version(node));
        let said = form_version(node);
        let is_news = said.is_none() && self.is_from_named;
        if line.contains(&self.from) && !has_other_pin && !is_other(said) && !is_news {
            return Ok(false);
        }
        let parameters = serde_json::to_value(&self.parameters)?;
        let version = Value::String(self.to.to_string());
        if has_other_pin {
            node["interface_version"] = version.clone();
        }
        node["form_version"] = version;
        node["parameters"] = parameters;
        Ok(true)
    }
}

impl ExecutablePlanRevision {
    /// The version that the action of each node had when this plan was compiled,
    /// also when that was on another build. Disabled nodes are not in a plan.
    #[must_use]
    pub fn node_action_versions(&self) -> NodeActionVersions {
        let nodes = self.recorded().content.nodes.iter();
        NodeActionVersions(
            nodes
                .filter_map(|node| {
                    let version = Version::try_from(&node.action_version).ok()?;
                    Some((node.id.clone(), (node.action_key.clone(), version)))
                })
                .collect(),
        )
    }
}

impl NodeActionVersions {
    /// The version, if the node had the same action then.
    fn get(&self, node: &str, action_key: &ActionKey) -> Option<&Version> {
        let (key, version) = self.0.get(node)?;
        (key == action_key.as_str()).then_some(version)
    }

    /// Write these versions into the nodes of a workflow document that do not say
    /// one themselves.
    ///
    /// The document outlives the plan it was compiled to: when another version
    /// of the workflow or none is activated, nobody looks at the older plan any
    /// more.
    pub fn note_in(&self, document: &mut Value) {
        let nodes = document.get_mut("nodes").and_then(Value::as_array_mut);
        for node in nodes.into_iter().flatten() {
            if node.get("form_version").is_some_and(Value::is_string) {
                continue;
            }
            let text = |field: &str| node.get(field).and_then(Value::as_str);
            let version = text("id").and_then(|id| {
                let plugin_key = PluginKey::new(text("plugin_key")?).ok()?;
                let action_key = ActionKey::new(text("action_key")?).ok()?;
                self.get(id, &qualify_action_key(&plugin_key, &action_key)?)
            });
            if let Some(version) = version {
                node["form_version"] = Value::String(version.to_string());
            }
        }
    }
}

/// The version for whose form the parameters of a stored node were filled in.
///
/// The node says it itself after an activation or an upgrade. A workflow that an
/// older server activated has it in its plan, and an author who asked for a
/// version filled in the form of that one.
fn filled_in_for(site: &AuthoredSite<'_>, activated: &NodeActionVersions) -> Option<Version> {
    form_version(site.value)
        .or_else(|| {
            let id = site.value.get("id")?.as_str()?;
            activated.get(id, &site.action_key).cloned()
        })
        .or_else(|| pinned_version(site.value))
}

fn form_version(node: &Value) -> Option<Version> {
    version_at(node, "form_version")
}

fn pinned_version(node: &Value) -> Option<Version> {
    version_at(node, "interface_version")
}

fn version_at(node: &Value, field: &str) -> Option<Version> {
    Version::parse(node.get(field)?.as_str()?).ok()
}

/// The steps from the versions of `line`, if the action knows them.
fn steps_from(action: &ActionDefinition, line: VersionLine) -> Option<&ParameterUpgrade> {
    action.upgrades().iter().find(|it| it.from == line)
}

/// The parameters after the steps, and what is to be told of them.
fn after_steps(
    parameters: NodeParameters,
    steps: &[ParameterStep],
    action: &ActionDefinition,
) -> Result<(NodeParameters, Vec<ParameterChange>), ValidationError> {
    let form = action.base().schema();
    let upgraded = parameters.upgrade(steps, form)?;
    let (mut parameters, mut changes) = (upgraded.parameters, upgraded.changes);
    // A field may hold a secret now that was plain text before. A workflow that
    // writes a secret down is not saved, so the text cannot stay.
    let data = Value::Object(parameters.data().clone());
    for secret in draft_secrets(form, &data) {
        let path = secret.error.path().clone();
        if parameters.remove(&path) {
            changes.push(ParameterChange::DropSecret { path });
        }
    }
    if parameters.is_empty() && !(steps.is_empty() && changes.is_empty()) {
        changes.push(ParameterChange::TakesInput);
    }
    Ok((parameters, changes))
}

impl FrozenPluginRegistry {
    /// Write into each compiled node for which version of its action its
    /// parameters are filled in. `plan` is what this registry made of `workflow`.
    ///
    /// That is the version it was compiled with, because its form takes the
    /// parameters. A node that says an older version keeps that one as long as
    /// the steps from there would still do something: a default that has changed
    /// is no error of the form, and a person has to hear of it. A disabled node
    /// was not compiled and stays as it is.
    pub fn write_form_versions(
        &self,
        plan: &ExecutablePlanRevision,
        workflow: &mut WorkflowDefinition,
    ) {
        let NodeActionVersions(compiled) = plan.node_action_versions();
        for node in &mut workflow.nodes {
            let Some((_, version)) = compiled.get(node.id.as_str()) else {
                continue;
            };
            let is_open = node.form_version.as_ref().is_some_and(|older| {
                self.action_of(&node.plugin_key, &node.action_key)
                    .is_some_and(|(_, action)| {
                        steps_from(&action, VersionLine::of(older)).is_some_and(|upgrade| {
                            after_steps(node.parameters.clone(), &upgrade.steps, &action)
                                .is_ok_and(|(_, changes)| !changes.is_empty())
                        })
                    })
            });
            if is_open {
                tracing::info!(
                    node = %node.id,
                    installed = %version,
                    "a node is activated with parameters of an older version of its action"
                );
            } else {
                node.form_version = Some(version.clone());
            }
        }
    }

    /// The nodes of a workflow document whose action has another version line in
    /// this build than when their parameters were filled in.
    ///
    /// The document may be a draft. `activated` says what an earlier activation
    /// compiled, for the nodes that do not say it themselves. A node of unknown
    /// version, or whose action this build does not have, is not in the answer.
    #[must_use]
    pub fn outdated_nodes(
        &self,
        document: &Value,
        activated: &NodeActionVersions,
    ) -> Vec<OutdatedNode> {
        self.authored_sites(document, "nodes")
            .filter_map(|site| {
                let from = filled_in_for(&site, activated)?;
                let to = site.action.base().version();
                let line = VersionLine::of(&from);
                (!line.contains(to)).then(|| OutdatedNode {
                    node: site.id(),
                    can_upgrade: steps_from(&site.action, line).is_some(),
                    action_key: site.action_key.clone(),
                    to: to.clone(),
                    from,
                })
            })
            .collect()
    }

    /// Bring the parameters of a node to the form of the version of its action
    /// that this build has.
    ///
    /// `from` is the version for whose form they were filled in. Without it the
    /// node and `activated` say it, as for [`outdated_nodes`](Self::outdated_nodes).
    /// Parameters that already are for this version line stay as they are.
    ///
    /// Nothing is stored. The answer also says what the new form still asks for
    /// at this node. Its connections, whether what it reads from other nodes fits
    /// and what they read from it are left to the compilation of the workflow.
    ///
    /// # Errors
    ///
    /// A [`NodeUpgradeError`] when there is no way from that version.
    #[tracing::instrument(
        skip_all,
        fields(
            node = %node.id,
            action_key = %node.action_key,
            from = tracing::field::Empty,
            to = tracing::field::Empty,
            change_count = tracing::field::Empty,
            diagnostic_count = tracing::field::Empty,
        ),
        err(level = "info")
    )]
    pub fn upgrade_node(
        &self,
        node: &NodeDefinition,
        from: Option<&Version>,
        activated: &NodeActionVersions,
    ) -> Result<NodeUpgrade, NodeUpgradeError> {
        let refuse = |reason| NodeUpgradeError {
            node: node.id.clone(),
            reason: Box::new(reason),
        };
        let Some((action_key, action)) = self.action_of(&node.plugin_key, &node.action_key) else {
            return Err(refuse(NodeUpgradeRefusal::MissingAction {
                action_key: node.action_key.clone(),
            }));
        };
        let is_from_named = from.is_some();
        let from = from
            .or(node.form_version.as_ref())
            .or_else(|| activated.get(node.id.as_str(), &action_key))
            .or(node.interface_version.as_ref())
            .cloned()
            .ok_or_else(|| refuse(NodeUpgradeRefusal::VersionUnknown))?;
        let installed = action.base().version().clone();
        let (old, new) = (VersionLine::of(&from), VersionLine::of(&installed));
        let span = tracing::Span::current();
        span.record("from", tracing::field::display(&from));
        span.record("to", tracing::field::display(&installed));

        if old > new {
            return Err(refuse(NodeUpgradeRefusal::InstalledIsOlder {
                from,
                installed,
            }));
        }
        let parameters = node.parameters.clone();
        let (parameters, changes) = if old == new {
            (parameters, Vec::new())
        } else if let Some(upgrade) = steps_from(&action, old) {
            after_steps(parameters, &upgrade.steps, &action)
                .map_err(|error| refuse(NodeUpgradeRefusal::TooLarge(error)))?
        } else {
            let described = action.upgrades().iter().map(|it| it.from).collect();
            return Err(refuse(NodeUpgradeRefusal::NotDescribed {
                from,
                installed,
                described,
            }));
        };

        let mut current = node.clone();
        current.parameters = parameters.clone();
        let diagnostics = self.check_node(current);
        span.record("change_count", changes.len() as u64);
        span.record("diagnostic_count", diagnostics.len() as u64);
        Ok(NodeUpgrade {
            action_key,
            from,
            to: installed,
            parameters,
            changes,
            diagnostics,
            is_from_named,
        })
    }
}
