//! Moving the nodes of a workflow to the versions of its actions that this
//! build has.
//!
//! An activation writes into each enabled node for which version its parameters
//! are filled in. A workflow that an older server activated does not have that,
//! but its activated plan does.

use std::sync::Arc;

use nebula_plugin::{NodeActionVersions, NodeUpgrade, NodeUpgradeError, OutdatedNode};
use nebula_storage_port::dto::WorkflowActivation;
use nebula_workflow::NodeDefinition;
use semver::Version;
use serde_json::Value;

use super::{WorkflowStartError, WorkflowStartService, carry_over::unavailable};

/// Why a node was not moved to the version of this build.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum NodeUpgradeFailure {
    /// There is no way from the version of its parameters.
    #[error(transparent)]
    Refused(#[from] NodeUpgradeError),
    /// Only the activated plan says the version of its parameters, and it is not
    /// available now.
    #[error("the versions of the activated workflow are not available")]
    Unavailable(#[source] WorkflowStartError),
}

impl WorkflowStartService {
    /// The nodes of a workflow document whose parameters were filled in for
    /// another version line of their action than this build has.
    ///
    /// The document may be a draft. `activation` is the one of the version that
    /// starts use, if there is one.
    ///
    /// # Errors
    ///
    /// Returns why the answer is not known, such as a catalog that is away.
    pub async fn outdated_nodes(
        &self,
        document: &Value,
        activation: Option<WorkflowActivation>,
    ) -> Result<Vec<OutdatedNode>, WorkflowStartError> {
        let activated = self
            .activated_versions(activation, says_every_version(document))
            .await?;
        Ok(self.registry.outdated_nodes(document, &activated))
    }

    /// Bring the parameters of a node to the version of its action that this
    /// build has. Nothing is stored.
    ///
    /// `from` is the version that they were filled in for, if the caller knows
    /// it. Else the node or the activated plan says it.
    ///
    /// # Errors
    ///
    /// Returns why the node stays as it is.
    pub async fn upgrade_node(
        &self,
        node: &NodeDefinition,
        from: Option<&Version>,
        activation: Option<WorkflowActivation>,
    ) -> Result<NodeUpgrade, NodeUpgradeFailure> {
        let is_said = from.is_some() || node.form_version.is_some();
        let activated = self
            .activated_versions(activation, is_said)
            .await
            .map_err(NodeUpgradeFailure::Unavailable)?;
        Ok(self.registry.upgrade_node(node, from, &activated)?)
    }

    /// Write the versions of the activated plan into the nodes of a workflow
    /// document that do not say one.
    ///
    /// Call this before another version of the workflow, or none, is in use: then
    /// nobody finds the plan any more. If it is not available now, the document
    /// stays as it is, and a person has to name the version later.
    pub async fn note_form_versions(
        &self,
        document: &mut Value,
        activation: Option<WorkflowActivation>,
    ) {
        match self
            .activated_versions(activation, says_every_version(document))
            .await
        {
            Ok(versions) => versions.note_in(document),
            Err(error) => tracing::warn!(
                %error,
                "the nodes of a workflow do not get the versions that they were filled in for"
            ),
        }
    }

    /// The versions in the activated plan, unless nobody needs them.
    async fn activated_versions(
        &self,
        activation: Option<WorkflowActivation>,
        is_known: bool,
    ) -> Result<Arc<NodeActionVersions>, WorkflowStartError> {
        let Some(activation) = activation.filter(|_| !is_known) else {
            return Ok(Arc::default());
        };
        let version = activation.workflow_version_id();
        if let Some(versions) = self.node_versions.get(version) {
            return Ok(versions);
        }
        let versions = match self.loader.load_recorded(activation.revisions()).await {
            Ok(plan) => Arc::new(plan.node_action_versions()),
            // A person can still say the version.
            Err(error) if error.is_unknown_to_this_build() => {
                tracing::warn!(
                    workflow_version_id = %version,
                    %error,
                    "this build cannot read for which versions the nodes of a workflow were filled in"
                );
                Arc::default()
            },
            Err(error) => return Err(unavailable(error)),
        };
        self.node_versions.remember(version, versions.clone());
        Ok(versions)
    }
}

fn says_every_version(document: &Value) -> bool {
    let nodes = document.get("nodes").and_then(Value::as_array);
    nodes
        .into_iter()
        .flatten()
        .all(|node| node.get("form_version").is_some_and(Value::is_string))
}
