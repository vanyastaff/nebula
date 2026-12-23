//! What a finished node hands to the nodes after it.
//!
//! The next node reads plain JSON, so a file an action returned becomes a
//! [`File`] object. An output that has no JSON form is withheld: the node that
//! reads it fails with the reason instead of running on `null`.

use std::collections::{BTreeMap, HashMap, HashSet};

use nebula_action::{ActionOutput, ActionResult, BinaryData, BinaryStorage};
use nebula_core::{NodeKey, PortKey};
use nebula_execution::{
    ExecutionCheckpoint, NodeCheckpoint, OutputWithheld, state::ExecutionState,
};
use nebula_expression::CompiledProgram;
use nebula_schema::{File, FileError};
use nebula_workflow::{DependencyGraph, NodeDefinition, ParamValue};
use serde_json::Value;

use super::{ActivatedEdges, checkpoint, primary_output};
use crate::error::EngineError;

/// What the nodes after a finished node cannot read.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Withheld {
    /// Nodes that hand on nothing, and why.
    nodes: BTreeMap<NodeKey, OutputWithheld>,
    /// Ports that carry something else than what their node hands on.
    ports: BTreeMap<NodeKey, HashSet<PortKey>>,
}

impl Withheld {
    /// Replace what is known about `node` by its new result, and return what the
    /// node hands on.
    ///
    /// # Errors
    ///
    /// Returns why the output cannot be handed on.
    pub(super) fn record(
        &mut self,
        node: &NodeKey,
        result: &ActionResult<Value>,
    ) -> Result<Option<Value>, OutputWithheld> {
        self.forget(node);
        let ports = differing_ports(result);
        if !ports.is_empty() {
            self.ports.insert(node.clone(), ports);
        }
        handoff(result).inspect_err(|reason| {
            self.nodes.insert(node.clone(), reason.clone());
        })
    }

    pub(super) fn forget(&mut self, node: &NodeKey) {
        self.nodes.remove(node);
        self.ports.remove(node);
    }

    fn is_empty(&self) -> bool {
        self.nodes.is_empty() && self.ports.is_empty()
    }

    /// Why `node` hands on nothing.
    pub(super) fn reason(&self, node: &NodeKey) -> Option<&OutputWithheld> {
        self.nodes.get(node)
    }
}

/// The port of a node that has one output.
const MAIN_PORT: &str = "out";
const UNNAMED_FILE: &str = "file";

/// The primary output as the next node reads it, `None` without an output.
///
/// # Errors
///
/// Returns why the output cannot be handed on.
pub(super) fn handoff(result: &ActionResult<Value>) -> Result<Option<Value>, OutputWithheld> {
    handed_output(result)?.map_or(Ok(None), value_of)
}

/// A node hands on one output, whichever of its ports an edge leaves: its main
/// output, else what its `out` port or all of its ports carry.
pub(super) fn handed_output(
    result: &ActionResult<Value>,
) -> Result<Option<&ActionOutput<Value>>, OutputWithheld> {
    let ActionResult::MultiOutput {
        outputs,
        main_output,
    } = result
    else {
        return Ok(primary_output(result));
    };
    if let Some(main) = main_output.as_ref().or_else(|| outputs.get(MAIN_PORT)) {
        return Ok(Some(main));
    }
    let mut ports = outputs.values();
    let first = ports.next();
    if ports.any(|output| Some(output) != first) {
        return Err(OutputWithheld::PortsDiffer);
    }
    Ok(first)
}

/// The ports whose output is not the one their node hands on. The node after such
/// a port would run on the data of another port. The main output of an action
/// stands for its `out` port, so that port never differs.
fn differing_ports(result: &ActionResult<Value>) -> HashSet<PortKey> {
    let (ActionResult::MultiOutput { outputs, .. }, Ok(Some(handed))) =
        (result, handed_output(result))
    else {
        return HashSet::new();
    };
    outputs
        .iter()
        .filter(|(port, output)| port.as_str() != MAIN_PORT && *output != handed)
        .map(|(port, _)| port.clone())
        .collect()
}

/// The outputs a resumed execution withholds: those its checkpoint holds and
/// cannot hand on.
pub(super) fn withheld_outputs(state: &ExecutionState) -> Result<Withheld, EngineError> {
    let mut withheld = Withheld::default();
    for (node, evidence) in state.checkpoint.iter().flat_map(ExecutionCheckpoint::nodes) {
        match evidence {
            NodeCheckpoint::ActionResult { .. } => {
                if let checkpoint::CheckpointRouting::Action(result) =
                    checkpoint::checkpoint_routing(evidence)?
                {
                    // Only what cannot be handed on matters here; the outputs
                    // themselves are restored from the same checkpoint.
                    let _ = withheld.record(node, &result);
                }
            },
            NodeCheckpoint::TimerCompleted {
                withheld: Some(reason),
                ..
            } => {
                withheld.nodes.insert(node.clone(), reason.clone());
            },
            _ => {},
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
    activated_edges: &ActivatedEdges,
    withheld: &Withheld,
) -> Result<(), EngineError> {
    if withheld.is_empty() {
        return Ok(());
    }
    let reads_flow = reads_flow_input(&node.parameters);
    let activated = activated_edges.get(&node.id);
    let incoming: Vec<_> = graph
        .incoming_connections(node.id.clone())
        .into_iter()
        .filter(|connection| {
            let edge = (
                connection.from_node.clone(),
                connection.effective_from_port().clone(),
            );
            activated.is_some_and(|edges| edges.contains(&edge))
                && (connection.to_port.is_some()
                    || reads_flow
                    || names_node(&node.parameters, &connection.from_node))
        })
        .collect();
    let connected = |source: &NodeKey| {
        incoming
            .iter()
            .any(|connection| connection.from_node == *source)
    };
    let read = withheld
        .nodes
        .iter()
        .find(|&(source, _)| connected(source) || names_node(&node.parameters, source))
        .or_else(|| {
            incoming.iter().find_map(|connection| {
                let (source, ports) = withheld.ports.get_key_value(&connection.from_node)?;
                ports
                    .contains(connection.effective_from_port())
                    .then_some((source, &OutputWithheld::PortsDiffer))
            })
        });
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
        || parameters
            .values()
            .any(|parameter| program(parameter).is_some_and(|program| program.may_read_input()))
}

/// Whether a parameter may read the output of `node`, by a reference or in an
/// expression.
fn names_node(parameters: &HashMap<String, ParamValue>, node: &NodeKey) -> bool {
    parameters.values().any(|parameter| match parameter {
        ParamValue::Reference { node_key, .. } => node_key == node,
        _ => program(parameter).is_some_and(|program| program.may_read_node(node.as_str())),
    })
}

/// The program of a parameter. One that does not compile reads nothing: resolving
/// the parameter reports the mistake.
fn program(parameter: &ParamValue) -> Option<CompiledProgram> {
    match parameter {
        ParamValue::Expression { expr } => CompiledProgram::compile(expr),
        ParamValue::Template { template } => CompiledProgram::compile_template(template),
        _ => return None,
    }
    .ok()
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
