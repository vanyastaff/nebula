//! What a finished node hands to the nodes after it.
//!
//! The next node reads plain JSON, so a file an action returned becomes a
//! [`File`] object. An output that has no JSON form is withheld: the node that
//! reads it fails with the reason instead of running on `null`.

use std::collections::{BTreeMap, HashMap, HashSet};

use nebula_action::{ActionOutput, ActionResult, BinaryData, BinaryStorage};
use nebula_core::NodeKey;
use nebula_execution::{ExecutionCheckpoint, NodeCheckpoint, state::ExecutionState};
use nebula_schema::{File, FileError};
use nebula_workflow::{DependencyGraph, NodeDefinition, ParamValue};
use serde_json::Value;

use super::{checkpoint, primary_output};
use crate::error::{EngineError, OutputWithheld};

/// Finished nodes whose output nobody after them can read.
pub(super) type Withheld = BTreeMap<NodeKey, OutputWithheld>;

const UNNAMED_FILE: &str = "file";

/// The primary output as the next node reads it, `None` without an output.
///
/// # Errors
///
/// Returns why the output cannot be handed on.
pub(super) fn handoff(result: &ActionResult<Value>) -> Result<Option<Value>, OutputWithheld> {
    primary_output(result).map_or(Ok(None), value_of)
}

/// The outputs a resumed execution withholds: those its checkpoint holds and
/// cannot hand on.
pub(super) fn withheld_outputs(state: &ExecutionState) -> Result<Withheld, EngineError> {
    let mut withheld = Withheld::new();
    for (node, evidence) in state.checkpoint.iter().flat_map(ExecutionCheckpoint::nodes) {
        if matches!(evidence, NodeCheckpoint::ActionResult { .. })
            && let checkpoint::CheckpointRouting::Action(result) =
                checkpoint::checkpoint_routing(evidence)?
            && let Err(reason) = handoff(&result)
        {
            withheld.insert(node.clone(), reason);
        }
    }
    Ok(withheld)
}

/// Refuse to start a node that reads a withheld output: through a connection, or
/// by naming the other node in a parameter.
///
/// # Errors
///
/// Returns [`EngineError::OutputWithheld`] for the first such output.
pub(super) fn refuse_withheld(
    node: &NodeDefinition,
    graph: &DependencyGraph,
    activated_edges: &HashMap<NodeKey, HashSet<NodeKey>>,
    withheld: &Withheld,
) -> Result<(), EngineError> {
    if withheld.is_empty() {
        return Ok(());
    }
    let reads_flow = reads_flow_input(&node.parameters);
    let incoming = graph.incoming_connections(node.id.clone());
    let activated = activated_edges.get(&node.id);
    let connected = |source: &NodeKey| {
        activated.is_some_and(|sources| sources.contains(source))
            && incoming.iter().any(|connection| {
                connection.from_node == *source && (connection.to_port.is_some() || reads_flow)
            })
    };
    let read = withheld
        .iter()
        .find(|&(source, _)| connected(source) || names_node(&node.parameters, source));
    read.map_or(Ok(()), |(source, reason)| {
        Err(EngineError::OutputWithheld {
            node_key: node.id.clone(),
            source_node: source.clone(),
            reason: reason.clone(),
        })
    })
}

/// The flow input is the whole input of a node without parameters; otherwise
/// only an expression reads it.
fn reads_flow_input(parameters: &HashMap<String, ParamValue>) -> bool {
    parameters.is_empty()
        || programs(parameters).any(|source| source.contains("$input") || source.contains("$json"))
}

/// Whether a parameter reads the output of `node` as a reference, `$node.key`
/// or `$node["key"]`.
fn names_node(parameters: &HashMap<String, ParamValue>, node: &NodeKey) -> bool {
    let after_name = |rest: &'_ str| -> Option<char> {
        rest.strip_prefix(node.as_str())
            .map(|after| after.chars().next().unwrap_or(' '))
    };
    let named = |source: &str| {
        source.split("$node").skip(1).any(|rest| {
            if let Some(member) = rest.strip_prefix('.') {
                after_name(member).is_some_and(|next| !next.is_alphanumeric() && next != '_')
            } else if let Some(index) = rest.strip_prefix("[\"").or_else(|| rest.strip_prefix("['"))
            {
                after_name(index).is_some_and(|next| matches!(next, '"' | '\''))
            } else {
                false
            }
        })
    };
    programs(parameters).any(named)
        || parameters.values().any(
            |parameter| matches!(parameter, ParamValue::Reference { node_key, .. } if node_key == node),
        )
}

fn programs(parameters: &HashMap<String, ParamValue>) -> impl Iterator<Item = &str> {
    parameters.values().filter_map(|parameter| match parameter {
        ParamValue::Expression { expr } => Some(expr.as_str()),
        ParamValue::Template { template } => Some(template.as_str()),
        _ => None,
    })
}

fn value_of(output: &ActionOutput<Value>) -> Result<Option<Value>, OutputWithheld> {
    Ok(match output {
        ActionOutput::Value(value) => Some(value.clone()),
        ActionOutput::Binary(data) => {
            let file = file_of(data)?;
            Some(serde_json::to_value(file).map_err(|_| OutputWithheld::Unsupported)?)
        },
        ActionOutput::Collection(items) => Some(Value::Array(
            items
                .iter()
                .map(|item| value_of(item).map(Option::unwrap_or_default))
                .collect::<Result<_, _>>()?,
        )),
        ActionOutput::Empty => None,
        ActionOutput::Deferred(_) => return Err(OutputWithheld::NotReady),
        ActionOutput::Reference(_) => return Err(OutputWithheld::External),
        _ => return Err(OutputWithheld::Unsupported),
    })
}

fn file_of(data: &BinaryData) -> Result<File, OutputWithheld> {
    let bytes = match &data.data {
        BinaryStorage::Inline { bytes } => bytes.as_slice(),
        BinaryStorage::Stored { .. } => return Err(OutputWithheld::External),
        _ => return Err(OutputWithheld::Unsupported),
    };
    let file = File::inline(UNNAMED_FILE, bytes)
        .map_err(|error| match error {
            FileError::TooLarge { actual, limit } => OutputWithheld::TooLarge { actual, limit },
            _ => OutputWithheld::Unsupported,
        })?
        .with_mime_type(data.content_type.as_str());
    // A name an action copied from elsewhere may carry a path.
    let named = data
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("filename"))
        .and_then(Value::as_str)
        .and_then(|name| name.rsplit(['/', '\\']).next())
        .and_then(|name| file.clone().with_name(name).ok());
    Ok(named.unwrap_or(file))
}

#[cfg(test)]
#[path = "handoff_tests.rs"]
mod tests;
