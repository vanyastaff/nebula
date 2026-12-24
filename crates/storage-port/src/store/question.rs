//! Questions of waiting runs: reading them, answering them, closing them.
use async_trait::async_trait;

use crate::dto::{
    AnswerOutcome, MicrosInstant, OpenQuestionQuery, QuestionAnswer, QuestionPage, QuestionRecord,
};
use crate::error::StorageError;
use crate::ids::QuestionId;
use crate::scope::Scope;

/// The questions that runs ask people.
///
/// A question is written by the commit that parks its node and closed by the
/// commit that ends its run ([`crate::store::ExecutionStore::commit`]). What is
/// between the two is here.
///
/// # Contract
///
/// - A question of another tenant does not exist for the caller.
/// - Exactly one of [`Self::answer`] and [`Self::settle`] ends an open question,
///   however they race.
/// - [`Self::answer`] stores the answer and queues the command that wakes the
///   node in one transaction. It locks the run before the question, in the order
///   of a commit.
/// - An answer is refused from the deadline on, by the clock of the backend,
///   also when the run has not noticed the deadline yet.
#[async_trait]
pub trait QuestionStore: Send + Sync {
    /// The question `id`, whatever became of it.
    async fn get(
        &self,
        scope: &Scope,
        id: QuestionId,
    ) -> Result<Option<QuestionRecord>, StorageError>;

    /// The question that the node of a run asked last, whatever became of it.
    async fn latest_of_node(
        &self,
        scope: &Scope,
        execution_id: &str,
        node_key: &str,
    ) -> Result<Option<QuestionRecord>, StorageError>;

    /// The questions that can be answered now, newest first.
    async fn list_open(
        &self,
        scope: &Scope,
        query: &OpenQuestionQuery,
    ) -> Result<QuestionPage, StorageError>;

    /// Answer a question and wake its node.
    async fn answer(
        &self,
        scope: &Scope,
        answer: &QuestionAnswer,
    ) -> Result<AnswerOutcome, StorageError>;

    /// What became of a question whose node is awake at `now`.
    ///
    /// An open question whose deadline is `now` or earlier becomes
    /// [`crate::dto::QuestionStatus::Expired`]. Everything else is returned as it
    /// stands, so asking again after a crash gives the same answer. `now` is the
    /// clock of the engine, which has set the deadline.
    async fn settle(
        &self,
        scope: &Scope,
        id: QuestionId,
        now: MicrosInstant,
    ) -> Result<Option<QuestionRecord>, StorageError>;
}
