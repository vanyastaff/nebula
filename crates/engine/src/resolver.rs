//! Schema-bound admission of authored node parameters and retained-program evaluation.

use std::{collections::HashSet, fmt, sync::Arc};

use dashmap::DashMap;
use nebula_core::{ExecutionId, NodeKey, WorkflowId};
use nebula_expression::{EvaluationContext, ExpressionEngine, ExpressionError};
use nebula_schema::{
    CompiledProgram, EvalFuture, ExpressionContext, ResolvedValues, ValidSchema, ValidValues,
    ValidationError, ValidationReport, ValuePath,
};
use nebula_workflow::{NodeParameters, ValueSource};
use tokio_util::sync::CancellationToken;

use crate::error::EngineError;

/// Admits node parameters against their selected action contract.
pub(crate) struct ParamResolver {
    expression_engine: Arc<ExpressionEngine>,
}

/// Complete context for one node-input admission operation.
pub(crate) struct NodeInputRequest<'a> {
    /// `$execution.id`, so that a node can send a link to the run.
    pub(crate) execution_id: ExecutionId,
    /// `$workflow.id`.
    pub(crate) workflow_id: WorkflowId,
    pub(crate) node_key: &'a NodeKey,
    pub(crate) parameters: &'a NodeParameters,
    pub(crate) predecessor_input: serde_json::Value,
    pub(crate) outputs: &'a DashMap<NodeKey, serde_json::Value>,
    pub(crate) shared_outputs: &'a DashMap<NodeKey, Arc<nebula_expression::RuntimeValue>>,
    pub(crate) schema: &'a ValidSchema,
    pub(crate) cancellation: CancellationToken,
}

impl ParamResolver {
    /// Create a new resolver backed by the given expression engine.
    pub(crate) fn new(expression_engine: Arc<ExpressionEngine>) -> Self {
        Self { expression_engine }
    }

    /// Parameters are the input of the action. Without them the input is what the
    /// previous node sent, as raw serde wire.
    #[tracing::instrument(name = "engine.input.prepare", skip_all, fields(node_key = %request.node_key), err)]
    pub(crate) fn prepare(
        &self,
        request: NodeInputRequest<'_>,
    ) -> Result<PreparedNodeInput, EngineError> {
        let NodeInputRequest {
            execution_id,
            workflow_id,
            node_key,
            parameters: params,
            predecessor_input,
            outputs,
            shared_outputs,
            schema,
            cancellation,
        } = request;
        let (authored, context) = if params.is_empty() {
            let values = schema
                .values_from_wire(predecessor_input)
                .map_err(|error| {
                    input_error(node_key, error.into(), "input wire shape is invalid")
                })?;
            (values, None)
        } else {
            let referenced_nodes: HashSet<&NodeKey> = params
                .sources()
                .iter()
                .filter_map(|source| match source {
                    ValueSource::Reference { node, .. } => Some(node),
                    _ => None,
                })
                .collect();
            // The predicate runs over the sources that evaluate something: a
            // reference only copies a value, and a chosen component is no program.
            let has_expressions = params.sources().iter().any(|source| {
                matches!(
                    source,
                    ValueSource::Expression { .. } | ValueSource::Template { .. }
                )
            });
            let mut expression_values = EvaluationContext::new();
            if has_expressions || !referenced_nodes.is_empty() {
                let snapshot = outputs
                    .iter()
                    .filter(|entry| has_expressions || referenced_nodes.contains(entry.key()))
                    .collect::<Vec<_>>();
                EvaluationContext::validate_node_data_snapshot(
                    snapshot
                        .iter()
                        .map(|entry| (entry.key().as_str(), entry.value())),
                )
                .map_err(|source| expression_snapshot_error(node_key, source))?;

                if has_expressions {
                    for entry in snapshot {
                        if !shared_outputs.contains_key(entry.key()) {
                            let shared = share_output_for_expressions(entry.value())
                                .map_err(|source| expression_snapshot_error(node_key, source))?;
                            shared_outputs.insert(entry.key().clone(), shared);
                        }
                    }
                    expression_values
                        .try_set_shared_node_data_batch(shared_outputs.iter().filter_map(|entry| {
                            outputs
                                .contains_key(entry.key())
                                .then(|| (entry.key().clone(), Arc::clone(entry.value())))
                        }))
                        .map_err(|source| expression_snapshot_error(node_key, source))?;
                }
            }
            let values = params
                .authored(|place, node, output| referenced_value(place, node, output, outputs))
                .map_err(|fault| fault.at_node(node_key))?;
            let context = has_expressions.then(|| {
                expression_values.set_input(predecessor_input);
                expression_values.set_execution_var("id", execution_id.to_string().into());
                expression_values.set_workflow(serde_json::json!({
                    "id": workflow_id.to_string(),
                }));
                NodeExpressionContext {
                    engine: Arc::clone(&self.expression_engine),
                    values: expression_values,
                    cancellation,
                }
            });
            (values, context)
        };
        let values = schema
            .validate(authored)
            .map_err(|report| input_error(node_key, report, "input schema validation failed"))?;
        Ok(PreparedNodeInput {
            node_key: node_key.clone(),
            values,
            context,
        })
    }
}

/// The value a reference takes from the output of another node.
fn referenced_value(
    parameter: &ValuePath,
    node: &NodeKey,
    path: &ValuePath,
    outputs: &DashMap<NodeKey, serde_json::Value>,
) -> Result<serde_json::Value, InputFault> {
    let missing = |error| InputFault::Reference {
        parameter: parameter.clone(),
        error,
    };
    let output = outputs
        .get(node)
        .ok_or_else(|| missing(format!("referenced node {node} has no output")))?;
    output.pointer(path.as_str()).cloned().ok_or_else(|| {
        missing(format!(
            "referenced node {node} output path `{path}` does not resolve"
        ))
    })
}

/// Why the parameters of a node do not make up an input.
enum InputFault {
    Reference { parameter: ValuePath, error: String },
    Data(ValidationError),
}

impl From<ValidationError> for InputFault {
    fn from(error: ValidationError) -> Self {
        Self::Data(error)
    }
}

impl InputFault {
    fn at_node(self, node_key: &NodeKey) -> EngineError {
        match self {
            Self::Reference { parameter, error } => EngineError::ParameterResolution {
                node_key: node_key.clone(),
                parameter,
                error,
                source: None,
            },
            Self::Data(error) => input_error(node_key, error.into(), "input data is invalid"),
        }
    }
}

pub(crate) fn share_output_for_expressions(
    value: &serde_json::Value,
) -> Result<Arc<nebula_expression::RuntimeValue>, ExpressionError> {
    EvaluationContext::try_share_value(value)
}

/// An admitted input whose retained programs have not yet been evaluated.
pub(crate) struct PreparedNodeInput {
    node_key: NodeKey,
    values: ValidValues,
    context: Option<NodeExpressionContext>,
}

impl fmt::Debug for PreparedNodeInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedNodeInput")
            .field("node_key", &self.node_key)
            .finish_non_exhaustive()
    }
}

impl PreparedNodeInput {
    #[tracing::instrument(name = "engine.input.resolve", skip_all, fields(node_key = %self.node_key), err)]
    pub(crate) async fn resolve(self) -> Result<ResolvedValues, EngineError> {
        let resolved = match self.context {
            Some(context) => {
                tokio::select! {
                    biased;
                    () = context.cancellation.cancelled() => return Err(EngineError::Cancelled),
                    resolved = self.values.resolve(&context) => resolved,
                }
            },
            None => self.values.resolve_data(),
        };
        resolved.map_err(|report| {
            let message = if report
                .errors()
                .any(|error| error.code() == EXPRESSION_TIME_LIMIT)
            {
                "input expression exceeded its evaluation time budget"
            } else {
                "input expression resolution failed"
            };
            input_error(&self.node_key, report, message)
        })
    }
}

struct NodeExpressionContext {
    engine: Arc<ExpressionEngine>,
    values: EvaluationContext,
    cancellation: CancellationToken,
}

impl ExpressionContext for NodeExpressionContext {
    fn evaluate<'a>(&'a self, program: &'a CompiledProgram) -> EvalFuture<'a> {
        let engine = Arc::clone(&self.engine);
        let values = self.values.clone();
        let program = program.clone();
        Box::pin(async move {
            // The blocking thread cannot be stopped from here; the evaluator
            // enforces its own wall-clock budget (`max_eval_duration`).
            tokio::task::spawn_blocking(move || engine.evaluate_compiled(&program, &values))
                .await
                .map_err(|source| {
                    ValidationError::builder("expression.runtime")
                        .message("expression evaluation failed")
                        .source(PrivateInputCause { _source: source })
                        .build()
                })?
                .map_err(|source| {
                    let (code, message) = match source {
                        ExpressionError::TimeLimitExceeded { .. } => (
                            EXPRESSION_TIME_LIMIT,
                            "expression exceeded its evaluation time budget",
                        ),
                        _ => ("expression.runtime", "expression evaluation failed"),
                    };
                    ValidationError::builder(code)
                        .message(message)
                        .source(PrivateInputCause { _source: source })
                        .build()
                })
        })
    }
}

/// Validation code of an expression stopped by its wall-clock budget.
const EXPRESSION_TIME_LIMIT: &str = "expression.time_limit";

// Preserve typed causes without exposing evaluator sources or input payloads.
struct PrivateInputCause<E> {
    _source: E,
}

impl<E> fmt::Debug for PrivateInputCause<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PrivateInputCause(..)")
    }
}

impl<E> fmt::Display for PrivateInputCause<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("input processing failed")
    }
}

impl<E> std::error::Error for PrivateInputCause<E> {}

fn expression_snapshot_error(node_key: &NodeKey, error: ExpressionError) -> EngineError {
    let message = "expression context exceeds fixed resource limits";
    let source = ValidationError::builder("expression.context_limit")
        .message(message)
        .source(PrivateInputCause { _source: error })
        .build();
    EngineError::ParameterResolution {
        node_key: node_key.clone(),
        parameter: ValuePath::root(),
        error: message.to_owned(),
        source: Some(Box::new(source)),
    }
}

fn input_error(node_key: &NodeKey, report: ValidationReport, message: &'static str) -> EngineError {
    let parameter = report
        .errors()
        .next()
        .map_or_else(ValuePath::root, |error| error.path().clone());
    let source = ValidationError::builder("input.validation")
        .message(message)
        .source(PrivateInputCause { _source: report })
        .build();
    EngineError::ParameterResolution {
        node_key: node_key.clone(),
        parameter,
        error: message.to_owned(),
        source: Some(Box::new(source)),
    }
}

#[cfg(test)]
#[path = "resolver_tests.rs"]
mod tests;
