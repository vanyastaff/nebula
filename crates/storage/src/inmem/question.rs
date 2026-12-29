//! In-memory [`QuestionStore`] over the state of the execution store, so that a
//! commit, an answer and the command it queues share one lock.

use std::sync::Arc;

use nebula_core::accessor::Clock;
use nebula_core::id::QuestionId;
use nebula_storage_port::dto::{
    AnswerOutcome, OpenQuestionQuery, QuestionAnswer, QuestionPage, QuestionRecord, QuestionStatus,
};
use nebula_storage_port::store::QuestionStore;
use nebula_storage_port::{
    ExecutionListingStatus, MicrosInstant, Scope, StorageError, TransitionBatch,
};

use super::execution::{SharedState, State};
use crate::question::refused_answer;

/// In-memory questions. Obtain one from
/// [`super::InMemoryExecutionStore::question_store`].
#[derive(Clone)]
pub struct InMemoryQuestionStore {
    inner: SharedState,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for InMemoryQuestionStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InMemoryQuestionStore")
            .finish_non_exhaustive()
    }
}

impl InMemoryQuestionStore {
    pub(super) fn new(inner: SharedState, clock: Arc<dyn Clock>) -> Self {
        Self { inner, clock }
    }

    fn now(&self) -> MicrosInstant {
        MicrosInstant::floor(self.clock.now())
    }
}

/// Whether the run takes no more answers: it is over, or on its way there.
fn run_ends(st: &State, execution_id: &str) -> bool {
    st.rows.get(execution_id).is_none_or(|row| {
        row.cancel_requested_at.is_some()
            || !matches!(
                row.listing.status(),
                ExecutionListingStatus::Created
                    | ExecutionListingStatus::Running
                    | ExecutionListingStatus::Paused
            )
    })
}

/// The question with what its run says of it now.
fn read(st: &State, record: &QuestionRecord) -> QuestionRecord {
    QuestionRecord {
        run_ends: run_ends(st, &record.execution_id),
        ..record.clone()
    }
}

/// What the unique keys of the SQL backends refuse. Checked before the commit
/// changes anything, because this adapter cannot roll back.
pub(super) fn check_commit(st: &State, batch: &TransitionBatch) -> Result<(), StorageError> {
    let questions = batch.questions();
    for (index, question) in questions.iter().enumerate() {
        let earlier = &questions[..index];
        if st.questions.contains_key(&question.id())
            || earlier.iter().any(|other| other.id() == question.id())
        {
            return Err(StorageError::Duplicate {
                entity: "question",
                detail: "the id is taken".into(),
            });
        }
        if earlier
            .iter()
            .any(|other| other.node_key() == question.node_key())
            || st.questions.values().any(|other| {
                other.status == QuestionStatus::Open
                    && other.execution_id == batch.execution_id()
                    && other.node_key == question.node_key()
            })
        {
            return Err(StorageError::Duplicate {
                entity: "question",
                detail: "the node has an open question".into(),
            });
        }
    }
    Ok(())
}

/// Store the questions of a commit and, if it ends the run, close every open
/// one.
pub(super) fn apply_commit(st: &mut State, batch: &TransitionBatch, workflow_id: &str) {
    for question in batch.questions() {
        st.questions.insert(
            question.id(),
            QuestionRecord {
                id: question.id(),
                scope: batch.scope().clone(),
                execution_id: batch.execution_id().to_owned(),
                workflow_id: workflow_id.to_owned(),
                node_key: question.node_key().to_owned(),
                body: question.body().clone(),
                audience: question.audience().clone(),
                asked_at: question.asked_at(),
                expires_at: question.expires_at(),
                status: QuestionStatus::Open,
                answer: None,
                settled_at: None,
                run_ends: false,
            },
        );
    }
    if batch.listing().status().is_terminal() {
        let now = MicrosInstant::now();
        for record in st.questions.values_mut().filter(|record| {
            record.execution_id == batch.execution_id() && record.status == QuestionStatus::Open
        }) {
            record.status = QuestionStatus::Closed;
            record.settled_at = Some(now);
        }
    }
}

#[async_trait::async_trait]
impl QuestionStore for InMemoryQuestionStore {
    async fn get(
        &self,
        scope: &Scope,
        id: QuestionId,
    ) -> Result<Option<QuestionRecord>, StorageError> {
        let st = self.inner.lock();
        Ok(st
            .questions
            .get(&id)
            .filter(|record| &record.scope == scope)
            .map(|record| read(&st, record)))
    }

    async fn latest_of_node(
        &self,
        scope: &Scope,
        execution_id: &str,
        node_key: &str,
    ) -> Result<Option<QuestionRecord>, StorageError> {
        let st = self.inner.lock();
        Ok(st
            .questions
            .values()
            .filter(|record| {
                &record.scope == scope
                    && record.execution_id == execution_id
                    && record.node_key == node_key
            })
            .max_by_key(|record| (record.asked_at, record.id))
            .map(|record| read(&st, record)))
    }

    async fn list_open(
        &self,
        scope: &Scope,
        query: &OpenQuestionQuery,
    ) -> Result<QuestionPage, StorageError> {
        let now = self.now();
        let st = self.inner.lock();
        let mut records: Vec<QuestionRecord> = st
            .questions
            .values()
            .filter(|record| {
                &record.scope == scope
                    && query.admits(record, now)
                    && !run_ends(&st, &record.execution_id)
            })
            .cloned()
            .collect();
        records.sort_by_key(|record| std::cmp::Reverse((record.asked_at, record.id)));
        records.truncate(usize::from(query.fetch_limit()));
        Ok(QuestionPage::from_overfetched(records, query))
    }

    async fn answer(
        &self,
        scope: &Scope,
        answer: &QuestionAnswer,
    ) -> Result<AnswerOutcome, StorageError> {
        let now = self.now();
        let mut st = self.inner.lock();
        let Some(record) = st
            .questions
            .get(&answer.id())
            .filter(|record| &record.scope == scope)
            .map(|record| read(&st, record))
        else {
            return Ok(AnswerOutcome::NotFound);
        };
        let is_open = record.status == QuestionStatus::Open && !record.is_past_deadline(now);
        if record.run_ends || !is_open {
            return Ok(refused_answer(record));
        }
        let message = answer.resume_message(scope, &record.execution_id);
        super::control_queue::insert_message_locked(&mut st, message)?;
        let record = QuestionRecord {
            status: QuestionStatus::Answered,
            answer: Some(answer.answer().clone()),
            settled_at: Some(now),
            ..record
        };
        st.questions.insert(record.id, record.clone());
        Ok(AnswerOutcome::Accepted(record))
    }

    async fn settle(
        &self,
        scope: &Scope,
        id: QuestionId,
        now: MicrosInstant,
    ) -> Result<Option<QuestionRecord>, StorageError> {
        let settled_at = self.now();
        let mut st = self.inner.lock();
        let Some(record) = st
            .questions
            .get_mut(&id)
            .filter(|record| &record.scope == scope)
        else {
            return Ok(None);
        };
        if record.status == QuestionStatus::Open && record.is_past_deadline(now) {
            record.status = QuestionStatus::Expired;
            record.settled_at = Some(settled_at);
        }
        let record = record.clone();
        Ok(Some(read(&st, &record)))
    }
}
