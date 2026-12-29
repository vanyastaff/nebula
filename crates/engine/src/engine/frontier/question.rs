//! The wait for the answer of a person: how a node starts to wait for it, and
//! how it goes on.
//!
//! The record of the question decides, not what woke the node. A wake by the
//! answer and a wake by the deadline both read it, so they cannot disagree, and
//! a wake that comes twice does the same twice.

use std::{collections::BTreeSet, sync::atomic::Ordering};

use nebula_action::{ActionOutput, ActionResult, PortKey, Question, port_key};
use nebula_core::{NodeKey, QuestionId, id::ExecutionId};
use nebula_execution::ExecutionState;
use nebula_metrics::naming::{NEBULA_ENGINE_QUESTIONS_TOTAL, question_outcome};
use nebula_storage_port::{
    Scope, StorageError,
    dto::{MicrosInstant, NewQuestion, QuestionAudience, QuestionRecord, QuestionStatus},
};
use nebula_workflow::DependencyGraph;
use serde_json::{Map, Value, json};

use crate::engine::{
    WorkflowEngine,
    checkpoint::{action_checkpoint, validate_checkpoint_size},
};
use crate::question::{self, AnswerBody};
use crate::runtime::error::RuntimeError;

use super::FrontierCtx;

/// How a node goes on whose question woke it.
pub(super) enum Settled {
    /// It is completed, and the port of the result fires.
    Completed {
        /// One of [`question_outcome`].
        outcome: &'static str,
        result: Box<ActionResult<Value>>,
    },
    /// There is nothing to go on with.
    Failed(RuntimeError),
    /// The record could not be read just now.
    Unknown,
}

/// The record of a question that `node_key` asks at `asked_at`.
///
/// # Errors
///
/// Returns [`RuntimeError::InvalidQuestion`] for a question that nobody could
/// answer.
pub(super) fn new_question(
    node_key: &NodeKey,
    question: &Question,
    asked_at: MicrosInstant,
    expires_at: Option<MicrosInstant>,
) -> Result<NewQuestion, RuntimeError> {
    let invalid = |reason: String| RuntimeError::InvalidQuestion { reason };
    question
        .check()
        .map_err(|error| invalid(error.to_string()))?;
    let audience = match &question.assignees {
        None => QuestionAudience::Anyone,
        Some(people) => QuestionAudience::Named(
            people
                .iter()
                .map(|person| person.as_str().to_owned())
                .collect::<BTreeSet<_>>(),
        ),
    };
    NewQuestion::new(
        QuestionId::new(),
        node_key.as_str(),
        question::encode(question).map_err(|_| invalid("it cannot be stored".to_owned()))?,
        audience,
        asked_at,
        expires_at,
    )
    .map_err(|error| invalid(error.to_string()))
}

impl WorkflowEngine {
    /// Count what a commit has just recorded about a question.
    pub(super) fn count_question(&self, outcome: &'static str) {
        let labels = self.metrics.interner().single("outcome", outcome);
        match self
            .metrics
            .counter_labeled(NEBULA_ENGINE_QUESTIONS_TOTAL, &labels)
        {
            Ok(counter) => counter.inc(),
            Err(error) => tracing::warn!(%error, outcome, "a question could not be counted"),
        }
    }

    /// Read what became of the question `id` of the node `node_key`, and say how
    /// the node goes on.
    #[tracing::instrument(
        name = "execution.question.settle",
        skip_all,
        fields(%execution_id, %node_key, question_id = %id, outcome = tracing::field::Empty),
    )]
    pub(super) async fn settle_question(
        &self,
        ctx: &FrontierCtx<'_>,
        scope: &Scope,
        graph: &DependencyGraph,
        execution_id: ExecutionId,
        node_key: &NodeKey,
        id: QuestionId,
    ) -> Settled {
        let span = tracing::Span::current();
        let Some(stores) = &self.stores else {
            span.record("outcome", "no_store");
            return Settled::Failed(RuntimeError::QuestionLost { state: "missing" });
        };
        let now = MicrosInstant::floor(self.clock.now());
        let record = match stores.questions.settle(scope, id, now).await {
            Ok(Some(record)) => record,
            Ok(None) => {
                span.record("outcome", "missing");
                return Settled::Failed(RuntimeError::QuestionLost { state: "missing" });
            },
            Err(
                error @ (StorageError::Connection(_)
                | StorageError::Timeout { .. }
                | StorageError::AcknowledgementUnknown { .. }
                | StorageError::Internal(_)),
            ) => {
                tracing::warn!(
                    target = "engine::wait",
                    %error,
                    "the question cannot be read; the node asks again"
                );
                span.record("outcome", "unknown");
                return Settled::Unknown;
            },
            Err(error) => {
                tracing::error!(target = "engine::wait", %error, "the question cannot be read");
                span.record("outcome", "unreadable");
                return Settled::Failed(RuntimeError::QuestionLost {
                    state: "unreadable",
                });
            },
        };
        span.record("outcome", record.status.as_str());
        let data = ctx
            .outputs
            .get(node_key)
            .map_or(Value::Null, |output| output.value().clone());
        match record.status {
            QuestionStatus::Answered => answered(&record, data),
            QuestionStatus::Expired => {
                let port = port_key!("no_answer");
                let is_connected = graph
                    .outgoing_connections(node_key.clone())
                    .iter()
                    .any(|connection| *connection.effective_from_port() == port);
                if is_connected {
                    completed(question_outcome::EXPIRED, port, output(&record, data, None))
                } else {
                    Settled::Failed(RuntimeError::QuestionNotAnswered)
                }
            },
            // Only the answer and the deadline wake the node, and the end of a
            // run closes a question. So neither can be met here, and an open
            // question has no choice to go on with.
            status @ (QuestionStatus::Open | QuestionStatus::Closed) => {
                Settled::Failed(RuntimeError::QuestionLost {
                    state: status.as_str(),
                })
            },
        }
    }

    /// Put the output of a settled question in the place of what the node had
    /// while it waited.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::QuestionOverBudget`] if the run may not keep an
    /// output of this size, or its state with this output. Nothing is changed
    /// then. The commit would refuse such a state, and every turn would come to
    /// the same end.
    pub(super) fn hand_on_answer(
        ctx: &mut FrontierCtx<'_>,
        node_key: &NodeKey,
        result: &ActionResult<Value>,
        max_output_bytes: Option<u64>,
    ) -> Result<(), RuntimeError> {
        let ActionResult::Route {
            data: ActionOutput::Value(output),
            ..
        } = result
        else {
            return Err(RuntimeError::QuestionLost {
                state: "unreadable",
            });
        };
        let size = |value: &Value| value.to_string().len() as u64;
        let before = ctx
            .outputs
            .get(node_key)
            .map_or(0, |output| size(output.value()));
        let total = ctx
            .total_output_bytes
            .load(Ordering::Relaxed)
            .saturating_sub(before)
            .saturating_add(size(output));
        if max_output_bytes.is_some_and(|limit| total > limit)
            || !fits_checkpoint(ctx.exec_state, node_key, result)
        {
            return Err(RuntimeError::QuestionOverBudget);
        }
        ctx.total_output_bytes.store(total, Ordering::Relaxed);
        ctx.exec_state.total_output_bytes = total;
        ctx.outputs.insert(node_key.clone(), output.clone());
        ctx.withheld.forget(node_key);
        ctx.shared_expression_outputs.remove(node_key);
        Ok(())
    }
}

/// Whether the state of a run can be stored once `node_key` completes with
/// `result`.
fn fits_checkpoint(
    state: &mut ExecutionState,
    node_key: &NodeKey,
    result: &ActionResult<Value>,
) -> bool {
    let Ok(evidence) = action_checkpoint(result) else {
        return false;
    };
    let Some(checkpoint) = state.checkpoint.as_mut() else {
        return true;
    };
    let before = checkpoint.insert(node_key.clone(), evidence);
    let fits = validate_checkpoint_size(state).is_ok();
    if let Some(checkpoint) = state.checkpoint.as_mut() {
        match before {
            Some(before) => checkpoint.insert(node_key.clone(), before),
            None => checkpoint.remove(node_key),
        };
    }
    fits
}

/// The node goes on along the port of the choice.
fn answered(record: &QuestionRecord, data: Value) -> Settled {
    let body = record
        .answer
        .as_ref()
        .and_then(|answer| AnswerBody::decode(&answer.value));
    match body {
        Some(body) => completed(
            question_outcome::ANSWERED,
            body.choice.clone(),
            output(record, data, Some(&body)),
        ),
        None => Settled::Failed(RuntimeError::QuestionLost {
            state: "unreadable",
        }),
    }
}

fn completed(outcome: &'static str, port: PortKey, output: Value) -> Settled {
    Settled::Completed {
        outcome,
        result: Box::new(ActionResult::Route {
            port,
            data: ActionOutput::Value(output),
        }),
    }
}

/// What the nodes after a question read, see [`nebula_action::question`].
///
/// `values` has every field of the form in any case, so that an expression can
/// name one also where the person was not asked for it.
fn output(record: &QuestionRecord, data: Value, answer: Option<&AnswerBody>) -> Value {
    let values = match answer {
        Some(answer) if !answer.values.is_empty() => answer.values.clone(),
        _ => question::decode(record).map_or_else(Map::new, |question| question.form.blank()),
    };
    let person = record.answer.as_ref().map(|answer| &answer.answered_by);
    json!({
        "data": data,
        "question_id": record.id.to_string(),
        "choice": answer.map(|answer| answer.choice.as_str()),
        "values": values,
        "comment": answer.and_then(|answer| answer.comment.as_deref()),
        "answered_by": answer.map(|answer| json!({
            "id": person,
            "email": answer.email,
        })),
        "answered_at": answer
            .and(record.settled_at)
            .map(|at| at.to_datetime().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
    })
}
