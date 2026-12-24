//! Scope-enforcing [`QuestionStore`] decorator.

use std::sync::Arc;

use nebula_core::id::QuestionId;
use nebula_storage_port::dto::{
    AnswerOutcome, OpenQuestionQuery, QuestionAnswer, QuestionPage, QuestionRecord,
};
use nebula_storage_port::store::QuestionStore;
use nebula_storage_port::{MicrosInstant, Scope, StorageError};

/// Wraps a [`QuestionStore`] and forces every call into a single bound
/// [`Scope`]. The caller-supplied scope is **ignored**.
#[derive(Clone)]
pub struct ScopedQuestionStore {
    inner: Arc<dyn QuestionStore>,
    bound: Scope,
}

impl std::fmt::Debug for ScopedQuestionStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScopedQuestionStore")
            .field("bound", &self.bound)
            .finish_non_exhaustive()
    }
}

impl ScopedQuestionStore {
    /// Bind `inner` to `scope`. Constructed at the composition root from
    /// the request principal via a `ScopeResolver`.
    #[must_use]
    pub fn new(inner: Arc<dyn QuestionStore>, scope: Scope) -> Self {
        Self {
            inner,
            bound: scope,
        }
    }
}

#[async_trait::async_trait]
impl QuestionStore for ScopedQuestionStore {
    async fn get(
        &self,
        _scope: &Scope,
        id: QuestionId,
    ) -> Result<Option<QuestionRecord>, StorageError> {
        self.inner.get(&self.bound, id).await
    }

    async fn latest_of_node(
        &self,
        _scope: &Scope,
        execution_id: &str,
        node_key: &str,
    ) -> Result<Option<QuestionRecord>, StorageError> {
        self.inner
            .latest_of_node(&self.bound, execution_id, node_key)
            .await
    }

    async fn list_open(
        &self,
        _scope: &Scope,
        query: &OpenQuestionQuery,
    ) -> Result<QuestionPage, StorageError> {
        self.inner.list_open(&self.bound, query).await
    }

    async fn answer(
        &self,
        _scope: &Scope,
        answer: &QuestionAnswer,
    ) -> Result<AnswerOutcome, StorageError> {
        self.inner.answer(&self.bound, answer).await
    }

    async fn settle(
        &self,
        _scope: &Scope,
        id: QuestionId,
        now: MicrosInstant,
    ) -> Result<Option<QuestionRecord>, StorageError> {
        self.inner.settle(&self.bound, id, now).await
    }
}
