//! Workflow building utilities.
//!
//! This module provides helpers for constructing workflows programmatically.
//!
//! # Examples
//!
//! ```rust,no_run
//! use nebula_sdk::{prelude::*, workflow::WorkflowBuilder};
//!
//! let workflow = WorkflowBuilder::new("my_workflow")
//!     .with_description("Processes data")
//!     .add_node("start", "core", "echo")
//!     .add_node("process", "http", "http_request")
//!     .connect("start", "process")
//!     .build();
//! ```

use std::collections::{HashMap, HashSet};

use nebula_core::{NodeKey, WorkflowId};
use nebula_workflow::{
    CURRENT_SCHEMA_VERSION, NodeParameters, Version, WorkflowConfig, WorkflowDefinition,
    connection::Connection, node::NodeDefinition,
};

/// Builder for constructing workflows.
///
/// # Examples
///
/// ```
/// use nebula_sdk::workflow::WorkflowBuilder;
///
/// let workflow = WorkflowBuilder::new("data_pipeline")
///     .with_description("ETL pipeline")
///     .add_node("extract", "files", "read_csv")
///     .add_node("transform", "core", "map")
///     .add_node("load", "db", "insert")
///     .connect("extract", "transform")
///     .connect("transform", "load")
///     .build()
///     .expect("valid workflow");
///
/// assert_eq!(workflow.nodes.len(), 3);
/// assert_eq!(workflow.connections.len(), 2);
/// ```
pub struct WorkflowBuilder {
    id: WorkflowId,
    name: String,
    description: Option<String>,
    nodes: Vec<NodeConfig>,
    connections: Vec<(String, String)>,
    variables: HashMap<String, serde_json::Value>,
    version: Version,
}

#[derive(Debug, Clone)]
struct NodeConfig {
    id: String,
    name: String,
    plugin_key: String,
    action_key: String,
    parameters: NodeParameters,
}

impl WorkflowBuilder {
    /// Create a new workflow builder.
    ///
    /// # Arguments
    ///
    /// * `id` - Unique workflow identifier
    pub fn new(id: impl Into<String>) -> Self {
        let id_str = id.into();
        Self {
            name: id_str,
            id: WorkflowId::new(),
            description: None,
            nodes: Vec::new(),
            connections: Vec::new(),
            variables: HashMap::new(),
            version: Version::new(1, 0, 0),
        }
    }

    /// Set the workflow display name.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Set the workflow description.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the workflow version.
    pub fn with_version(mut self, major: u32, minor: u32, patch: u32) -> Self {
        self.version = Version::new(major, minor, patch);
        self
    }

    /// Add a node to the workflow.
    ///
    /// # Arguments
    ///
    /// * `id` - Node identifier within the workflow
    /// * `plugin_key` - Plugin that provides the action (e.g. `"core"`, `"http"`)
    /// * `action_key` - Action key within the plugin (e.g. `"echo"`, `"http_request"`)
    pub fn add_node(
        mut self,
        id: impl Into<String>,
        plugin_key: impl Into<String>,
        action_key: impl Into<String>,
    ) -> Self {
        let id_str = id.into();
        self.nodes.push(NodeConfig {
            id: id_str.clone(),
            name: id_str,
            plugin_key: plugin_key.into(),
            action_key: action_key.into(),
            parameters: NodeParameters::default(),
        });
        self
    }

    /// Add a node with its parameters.
    ///
    /// ```
    /// use nebula_sdk::{prelude::*, workflow::WorkflowBuilder};
    ///
    /// let mut parameters = NodeParameters::default();
    /// parameters.set_value("to", "ops@example.com");
    /// parameters.set_template("subject", "Order {{ $input.number }}");
    ///
    /// let workflow = WorkflowBuilder::new("notify")
    ///     .add_node_with_params("mail", "email", "send", parameters)
    ///     .build()?;
    /// assert_eq!(workflow.nodes[0].parameters.data()["to"], "ops@example.com");
    /// # Ok::<(), nebula_sdk::Error>(())
    /// ```
    pub fn add_node_with_params(
        mut self,
        id: impl Into<String>,
        plugin_key: impl Into<String>,
        action_key: impl Into<String>,
        parameters: NodeParameters,
    ) -> Self {
        let id_str = id.into();
        self.nodes.push(NodeConfig {
            id: id_str.clone(),
            name: id_str,
            plugin_key: plugin_key.into(),
            action_key: action_key.into(),
            parameters,
        });
        self
    }

    /// Connect two nodes.
    ///
    /// # Arguments
    ///
    /// * `from` - Source node ID
    /// * `to` - Target node ID
    pub fn connect(mut self, from: impl Into<String>, to: impl Into<String>) -> Self {
        self.connections.push((from.into(), to.into()));
        self
    }

    /// Add a workflow variable.
    pub fn with_variable(
        mut self,
        name: impl Into<String>,
        value: impl Into<serde_json::Value>,
    ) -> Self {
        self.variables.insert(name.into(), value.into());
        self
    }

    /// Build the workflow definition.
    ///
    /// # Errors
    ///
    /// Returns an error if the workflow is invalid: a node id that is not a
    /// valid [`NodeKey`] (non-empty after whitespace-trimming, at most 64
    /// characters, ASCII letters, digits, `_`, `-`, `.` only, no trailing
    /// separator, no consecutive identical separators), a duplicate node id
    /// after whitespace-trimming, or a reference to a non-existent node.
    pub fn build(self) -> crate::Result<WorkflowDefinition> {
        use chrono::Utc;

        let mut seen = HashSet::new();
        for node in &self.nodes {
            if !seen.insert(node.id.clone()) {
                return Err(crate::Error::workflow(format!(
                    "Duplicate node id: {}",
                    node.id
                )));
            }
        }

        // Node ids become typed `NodeKey`s, so every id must satisfy the
        // domain-key rules up front. Fail fast instead of silently renaming:
        // a synthetic `node_{i}` fallback both hides the authoring error and
        // collides with a user node genuinely named `node_{i}`.
        let node_key_error = |id: &str| {
            crate::Error::workflow(format!(
                "Invalid node id: '{id}' — node keys must be non-empty (surrounding whitespace is \
                 trimmed), at most 64 characters, use only ASCII letters, digits, '_', '-', or '.', \
                 not end in a separator, and have no consecutive identical separators ('__', '--', '..')"
            ))
        };
        // Graph identity uses normalized keys; connection authoring still
        // uses the original node ids, including surrounding whitespace.
        let mut seen_keys = HashSet::new();
        let mut node_id_by_name = HashMap::new();
        for node in &self.nodes {
            let key = NodeKey::new(&node.id).map_err(|_| node_key_error(&node.id))?;
            if !seen_keys.insert(key.clone()) {
                return Err(crate::Error::workflow(format!(
                    "Duplicate node id: {}",
                    node.id
                )));
            }
            node_id_by_name.insert(node.id.clone(), key);
        }

        // Validate all edge references.
        for (from, to) in &self.connections {
            if !node_id_by_name.contains_key(from) {
                return Err(crate::Error::workflow(format!(
                    "Connection references unknown source node: {from}"
                )));
            }
            if !node_id_by_name.contains_key(to) {
                return Err(crate::Error::workflow(format!(
                    "Connection references unknown target node: {to}"
                )));
            }
        }

        // Build nodes.
        let nodes: Vec<NodeDefinition> = self
            .nodes
            .into_iter()
            .map(|config| -> crate::Result<NodeDefinition> {
                let node_key = node_id_by_name.get(&config.id).cloned().ok_or_else(|| {
                    crate::Error::workflow(format!("Node id not found in mapping: {}", config.id))
                })?;

                let node = NodeDefinition::new(
                    node_key,
                    config.name,
                    &config.plugin_key,
                    &config.action_key,
                )
                .map_err(|e| crate::Error::workflow(e.to_string()))?;

                Ok(node.with_parameters(config.parameters))
            })
            .collect::<crate::Result<Vec<_>>>()?;

        // Build connections.
        let connections: Vec<Connection> = self
            .connections
            .into_iter()
            .map(|(from, to)| -> crate::Result<Connection> {
                let from_node = node_id_by_name.get(&from).cloned().ok_or_else(|| {
                    crate::Error::workflow(format!("Unknown source node in connection: {from}"))
                })?;
                let to_node = node_id_by_name.get(&to).cloned().ok_or_else(|| {
                    crate::Error::workflow(format!("Unknown target node in connection: {to}"))
                })?;

                Ok(Connection {
                    from_node,
                    to_node,
                    from_port: None,
                    to_port: None,
                })
            })
            .collect::<crate::Result<Vec<_>>>()?;

        let now = Utc::now();

        Ok(WorkflowDefinition {
            id: self.id,
            name: self.name,
            description: self.description,
            version: self.version,
            nodes,
            connections,
            variables: self.variables,
            config: WorkflowConfig::default(),
            trigger_bindings: Vec::new(),
            tags: Vec::new(),
            created_at: now,
            updated_at: now,
            owner_id: None,
            ui_metadata: None,
            schema_version: CURRENT_SCHEMA_VERSION,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_workflow_builder_basic() {
        let workflow = WorkflowBuilder::new("test_workflow")
            .with_description("Test workflow")
            .add_node("start", "core", "echo")
            .add_node("end", "core", "http_request")
            .connect("start", "end")
            .build();

        assert!(workflow.is_ok());
        let wf = workflow.unwrap();
        assert_eq!(wf.nodes.len(), 2);
        assert_eq!(wf.connections.len(), 1);
    }

    #[test]
    fn test_workflow_builder_invalid_connection() {
        let result = WorkflowBuilder::new("test")
            .add_node("start", "core", "echo")
            .connect("start", "nonexistent")
            .build();

        assert!(result.is_err());
    }

    #[test]
    fn build_rejects_invalid_node_id() {
        for invalid in ["My Node!", "trailing_", "a__b", ""] {
            let result = WorkflowBuilder::new("test")
                .add_node(invalid, "core", "echo")
                .build();

            let err = result.expect_err("build must reject node ids that are not valid NodeKeys");
            let message = err.to_string();
            assert!(
                message.contains(invalid),
                "error must name the offending id {invalid:?}: {message}"
            );
            assert!(
                message.contains("letters, digits"),
                "error must state the allowed-key rule: {message}"
            );
        }
    }

    #[test]
    fn build_accepts_node_ids_node_key_accepts() {
        // `NodeKey::new` trims surrounding whitespace and preserves case, so
        // these ids are valid as-is — build must keep them, not rename them.
        for (id, expected_key) in [("FetchUsers", "FetchUsers"), ("  extract  ", "extract")] {
            let workflow = WorkflowBuilder::new("test")
                .add_node(id, "core", "echo")
                .build()
                .expect("id is a valid NodeKey, so build must succeed");
            assert_eq!(workflow.nodes[0].id.as_str(), expected_key);
            assert_eq!(workflow.nodes[0].name, id);
        }
    }

    #[test]
    fn build_rejects_normalized_node_id_collisions() {
        for (first, second) in [("extract", " extract "), (" extract ", "extract")] {
            let error = WorkflowBuilder::new("test")
                .add_node(first, "core", "echo")
                .add_node_with_params(second, "core", "echo", NodeParameters::default())
                .connect(first, second)
                .build()
                .expect_err("distinct author ids must not produce duplicate graph keys");
            assert!(error.to_string().contains("Duplicate node id"));
        }
    }

    #[test]
    fn build_preserves_raw_connection_ids_and_case_sensitive_keys() {
        let workflow = WorkflowBuilder::new("test")
            .add_node(" extract ", "core", "echo")
            .add_node("Extract", "core", "echo")
            .connect(" extract ", "Extract")
            .build()
            .expect("padded ids and distinct case-sensitive keys remain valid");

        assert_eq!(workflow.nodes[0].id.as_str(), "extract");
        assert_eq!(workflow.nodes[0].name, " extract ");
        assert_eq!(workflow.nodes[1].id.as_str(), "Extract");
        assert_eq!(workflow.connections[0].from_node, workflow.nodes[0].id);
        assert_eq!(workflow.connections[0].to_node, workflow.nodes[1].id);

        let error = WorkflowBuilder::new("test")
            .add_node(" extract ", "core", "echo")
            .add_node("end", "core", "echo")
            .connect("extract", "end")
            .build()
            .expect_err("connection authoring uses the original id");
        assert!(error.to_string().contains("unknown source node: extract"));
    }

    #[test]
    fn test_workflow_builder_invalid_action_key() {
        let result = WorkflowBuilder::new("test")
            .add_node("start", "core", "")
            .build();

        assert!(result.is_err());
    }

    #[test]
    fn test_workflow_builder_invalid_plugin_key() {
        let result = WorkflowBuilder::new("test")
            .add_node("start", "", "echo")
            .build();

        assert!(result.is_err());
    }
}
