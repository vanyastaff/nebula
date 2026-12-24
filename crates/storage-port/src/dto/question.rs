//! A question that a waiting node of a run puts to a person.
//!
//! The run that asks owns the question. It is written in the commit that parks
//! the node ([`crate::TransitionBatch::with_questions`]), it is the only home of
//! the answer until the node completes, and it is purged with the run.
//!
//! The port does not know what a question looks like: the text, the choices and
//! the answer are JSON of the engine. What a backend has to reason about, who
//! may answer, how long, and whether the question is still open, are fields.

use std::collections::BTreeSet;

use serde_json::Value;

use super::execution_listing::MicrosInstant;
use crate::ids::QuestionId;
use crate::scope::Scope;

/// Largest encoded question body.
pub const MAX_QUESTION_BODY_BYTES: usize = 256 * 1024;
/// Largest encoded answer.
pub const MAX_QUESTION_ANSWER_BYTES: usize = 256 * 1024;
/// Most people one question may name.
pub const MAX_QUESTION_ASSIGNEES: usize = 100;
/// Longest name of a person: a user id or an e-mail address.
pub const MAX_QUESTION_ASSIGNEE_BYTES: usize = 320;

/// What makes a question or an answer impossible to store.
///
/// None of the messages shows the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum QuestionContentError {
    /// The encoded JSON is over the limit.
    #[error("the content takes more than {limit} bytes")]
    TooLarge {
        /// Largest encoded size.
        limit: usize,
    },
    /// The JSON holds a NUL character, which PostgreSQL cannot store in text.
    #[error("the content holds a NUL character")]
    NulCharacter,
    /// The question names more people than [`MAX_QUESTION_ASSIGNEES`].
    #[error("a question can name at most {MAX_QUESTION_ASSIGNEES} people")]
    TooManyAssignees,
    /// A person's name is empty, too long or holds a control character.
    #[error("the name of a person is empty, too long or holds a control character")]
    InvalidAssignee,
}

/// Refuse what one of the backends could not store, so that all of them refuse
/// the same.
fn check_content(value: &Value, limit: usize) -> Result<(), QuestionContentError> {
    fn has_nul(value: &Value) -> bool {
        match value {
            Value::String(text) => text.contains('\0'),
            Value::Array(items) => items.iter().any(has_nul),
            Value::Object(entries) => entries
                .iter()
                .any(|(key, value)| key.contains('\0') || has_nul(value)),
            Value::Null | Value::Bool(_) | Value::Number(_) => false,
        }
    }
    if has_nul(value) {
        return Err(QuestionContentError::NulCharacter);
    }
    if value.to_string().len() > limit {
        return Err(QuestionContentError::TooLarge { limit });
    }
    Ok(())
}

/// Who may answer a question.
///
/// `Debug` says how many people are named, and not who: a name can be an e-mail
/// address.
#[derive(Clone, PartialEq, Eq)]
pub enum QuestionAudience {
    /// The question names nobody. Who may answer is for the caller to decide.
    Anyone,
    /// The people with these names, and only they. A backend that lost the
    /// names answers with an empty set, never with [`Self::Anyone`].
    Named(BTreeSet<String>),
}

impl QuestionAudience {
    /// Whether the question names the people who may answer it.
    #[must_use]
    pub const fn is_restricted(&self) -> bool {
        matches!(self, Self::Named(_))
    }

    /// The people that the question names, in byte order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        match self {
            Self::Anyone => None,
            Self::Named(names) => Some(names),
        }
        .into_iter()
        .flatten()
        .map(String::as_str)
    }
}

impl std::fmt::Debug for QuestionAudience {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Anyone => f.write_str("Anyone"),
            Self::Named(names) => write!(f, "Named({} people)", names.len()),
        }
    }
}

/// A question to store with the commit that parks its node.
///
/// The tenant and the run are those of the commit, so a question cannot name
/// others.
///
/// `Debug` shows neither the text nor the people.
#[derive(Clone, PartialEq, Eq)]
pub struct NewQuestion {
    id: QuestionId,
    node_key: String,
    body: Value,
    audience: QuestionAudience,
    asked_at: MicrosInstant,
    expires_at: Option<MicrosInstant>,
}

impl NewQuestion {
    /// The question `id` of the node `node_key`, asked at `asked_at`.
    ///
    /// # Errors
    ///
    /// Returns [`QuestionContentError`] if a backend could not store the body
    /// or a name of the audience.
    pub fn new(
        id: QuestionId,
        node_key: impl Into<String>,
        body: Value,
        audience: QuestionAudience,
        asked_at: MicrosInstant,
        expires_at: Option<MicrosInstant>,
    ) -> Result<Self, QuestionContentError> {
        check_content(&body, MAX_QUESTION_BODY_BYTES)?;
        if audience.names().count() > MAX_QUESTION_ASSIGNEES {
            return Err(QuestionContentError::TooManyAssignees);
        }
        if audience.names().any(|name| {
            name.is_empty()
                || name.len() > MAX_QUESTION_ASSIGNEE_BYTES
                || name.chars().any(char::is_control)
        }) {
            return Err(QuestionContentError::InvalidAssignee);
        }
        Ok(Self {
            id,
            node_key: node_key.into(),
            body,
            audience,
            asked_at,
            expires_at,
        })
    }

    /// Identity of the question.
    #[must_use]
    pub const fn id(&self) -> QuestionId {
        self.id
    }

    /// The node of the run that asks.
    #[must_use]
    pub fn node_key(&self) -> &str {
        &self.node_key
    }

    /// What is asked, as the engine encoded it.
    #[must_use]
    pub const fn body(&self) -> &Value {
        &self.body
    }

    /// Who may answer.
    #[must_use]
    pub const fn audience(&self) -> &QuestionAudience {
        &self.audience
    }

    /// When the question was asked.
    #[must_use]
    pub const fn asked_at(&self) -> MicrosInstant {
        self.asked_at
    }

    /// The deadline: from this instant on no answer is taken.
    #[must_use]
    pub const fn expires_at(&self) -> Option<MicrosInstant> {
        self.expires_at
    }
}

impl std::fmt::Debug for NewQuestion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewQuestion")
            .field("id", &self.id)
            .field("node_key", &self.node_key)
            .field("asked_at", &self.asked_at)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// What became of a question.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuestionStatus {
    /// Nobody has answered, and the run still waits.
    Open,
    /// Somebody answered.
    Answered,
    /// The deadline passed first.
    Expired,
    /// The run ended without an answer.
    Closed,
}

/// A name outside the closed [`QuestionStatus`] set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("unknown question status")]
pub struct UnknownQuestionStatus;

impl QuestionStatus {
    /// The stored name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Answered => "answered",
            Self::Expired => "expired",
            Self::Closed => "closed",
        }
    }
}

impl std::str::FromStr for QuestionStatus {
    type Err = UnknownQuestionStatus;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name {
            "open" => Ok(Self::Open),
            "answered" => Ok(Self::Answered),
            "expired" => Ok(Self::Expired),
            "closed" => Ok(Self::Closed),
            _ => Err(UnknownQuestionStatus),
        }
    }
}

/// The answer to a question, and whose it is.
///
/// `Debug` does not show the answer.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredAnswer {
    /// The answer, as the engine encoded it.
    pub value: Value,
    /// Who answered.
    pub answered_by: String,
}

impl std::fmt::Debug for StoredAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredAnswer")
            .field("answered_by", &self.answered_by)
            .finish_non_exhaustive()
    }
}

/// One stored question.
///
/// `Debug` shows neither the text nor the answer.
#[derive(Clone, PartialEq, Eq)]
pub struct QuestionRecord {
    /// Identity of the question.
    pub id: QuestionId,
    /// Tenant of the run that asks.
    pub scope: Scope,
    /// The run that asks (opaque string form).
    pub execution_id: String,
    /// The workflow of that run (opaque string form).
    pub workflow_id: String,
    /// The node of the run that asks.
    pub node_key: String,
    /// What is asked, as the engine encoded it.
    pub body: Value,
    /// Who may answer.
    pub audience: QuestionAudience,
    /// When the question was asked.
    pub asked_at: MicrosInstant,
    /// The deadline: from this instant on no answer is taken.
    pub expires_at: Option<MicrosInstant>,
    /// What became of the question. A question past its deadline stays
    /// [`QuestionStatus::Open`] until its run notices.
    pub status: QuestionStatus,
    /// The answer, exactly when the status is [`QuestionStatus::Answered`].
    pub answer: Option<StoredAnswer>,
    /// When the question stopped being open.
    pub settled_at: Option<MicrosInstant>,
    /// Whether the run has ended or is being cancelled, so that it takes no
    /// answer any more. A question that is still [`QuestionStatus::Open`] then
    /// is closed by the commit that ends the run.
    pub run_ends: bool,
}

impl QuestionRecord {
    /// Cursor positioned just after this question.
    #[must_use]
    pub const fn cursor(&self) -> QuestionCursor {
        QuestionCursor::new(self.asked_at, self.id)
    }

    /// Whether the deadline has passed at `now`.
    #[must_use]
    pub fn is_past_deadline(&self, now: MicrosInstant) -> bool {
        self.expires_at.is_some_and(|deadline| deadline <= now)
    }
}

impl std::fmt::Debug for QuestionRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuestionRecord")
            .field("id", &self.id)
            .field("scope", &self.scope)
            .field("execution_id", &self.execution_id)
            .field("node_key", &self.node_key)
            .field("status", &self.status)
            .field("asked_at", &self.asked_at)
            .field("expires_at", &self.expires_at)
            .field("settled_at", &self.settled_at)
            .field("run_ends", &self.run_ends)
            .finish_non_exhaustive()
    }
}

/// An answer to store.
///
/// `Debug` does not show the answer.
#[derive(Clone)]
pub struct QuestionAnswer {
    id: QuestionId,
    answer: StoredAnswer,
    message_id: [u8; 16],
    w3c_traceparent: Option<String>,
}

impl QuestionAnswer {
    /// `value` as the answer of `answered_by` to the question `id`.
    ///
    /// `message_id` is the identity of the resume command that the same
    /// transaction queues; the store builds the rest of the command from the
    /// question, so that it cannot name another run.
    ///
    /// # Errors
    ///
    /// Returns [`QuestionContentError`] if a backend could not store the answer.
    pub fn new(
        id: QuestionId,
        value: Value,
        answered_by: impl Into<String>,
        message_id: [u8; 16],
    ) -> Result<Self, QuestionContentError> {
        check_content(&value, MAX_QUESTION_ANSWER_BYTES)?;
        Ok(Self {
            id,
            answer: StoredAnswer {
                value,
                answered_by: answered_by.into(),
            },
            message_id,
            w3c_traceparent: None,
        })
    }

    /// The trace that the resume command continues.
    #[must_use]
    pub fn with_traceparent(mut self, traceparent: Option<String>) -> Self {
        self.w3c_traceparent = traceparent;
        self
    }

    /// The question that is answered.
    #[must_use]
    pub const fn id(&self) -> QuestionId {
        self.id
    }

    /// The answer and whose it is.
    #[must_use]
    pub const fn answer(&self) -> &StoredAnswer {
        &self.answer
    }

    /// The command that wakes the node of `question`.
    #[must_use]
    pub fn resume_message(&self, scope: &Scope, execution_id: &str) -> super::ControlMsg {
        super::ControlMsg {
            id: self.message_id,
            execution_id: execution_id.to_owned(),
            command: super::ControlCommand::Resume,
            scope: scope.clone(),
            w3c_traceparent: self.w3c_traceparent.clone(),
            reclaim_count: 0,
            resume_target: Some(super::ResumeTarget::Question {
                question_id: self.id.to_string(),
            }),
        }
    }
}

impl std::fmt::Debug for QuestionAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuestionAnswer")
            .field("id", &self.id)
            .field("answer", &self.answer)
            .finish_non_exhaustive()
    }
}

/// Result of [`crate::store::QuestionStore::answer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerOutcome {
    /// The answer is stored and the run is told.
    Accepted(QuestionRecord),
    /// The question was answered, expired or closed before. The record says
    /// which, so that the same answer sent twice can be told from another one.
    NotOpen(QuestionRecord),
    /// The deadline has passed, and the run has not noticed yet.
    PastDeadline(QuestionRecord),
    /// The run has ended or is being cancelled: it would not take the answer.
    RunEnding(QuestionRecord),
    /// This tenant has no such question.
    NotFound,
}

/// Bounded number of questions returned by one page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct QuestionPageSize(u8);

/// The page size of a question list lies outside `1..=100`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("question page size is outside 1..=100")]
pub struct QuestionPageSizeError;

impl Default for QuestionPageSize {
    fn default() -> Self {
        Self(20)
    }
}

impl QuestionPageSize {
    /// Largest admitted page.
    pub const MAX: Self = Self(100);

    /// Construct a non-zero bounded page size.
    ///
    /// # Errors
    /// Returns [`QuestionPageSizeError`] outside `1..=100`.
    pub const fn new(value: u8) -> Result<Self, QuestionPageSizeError> {
        if value == 0 || value > Self::MAX.0 {
            return Err(QuestionPageSizeError);
        }
        Ok(Self(value))
    }

    /// The admitted page size.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// Stable keyset position: just after `(asked_at, id)`, newest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct QuestionCursor {
    asked_at: MicrosInstant,
    id: QuestionId,
}

impl QuestionCursor {
    /// Position just after the question `id` asked at `asked_at`.
    #[must_use]
    pub const fn new(asked_at: MicrosInstant, id: QuestionId) -> Self {
        Self { asked_at, id }
    }

    /// When the last question already returned was asked.
    #[must_use]
    pub const fn asked_at(&self) -> MicrosInstant {
        self.asked_at
    }

    /// Id of the last question already returned.
    #[must_use]
    pub const fn id(&self) -> QuestionId {
        self.id
    }
}

/// Whose questions a list shows.
///
/// `Debug` does not show the names, one of which can be an e-mail address.
#[derive(Clone, PartialEq, Eq)]
pub struct QuestionRecipient {
    /// The names a question may use for this person.
    pub names: BTreeSet<String>,
    /// Whether questions that name nobody are for this person too.
    pub unrestricted: bool,
}

impl std::fmt::Debug for QuestionRecipient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuestionRecipient")
            .field("unrestricted", &self.unrestricted)
            .finish_non_exhaustive()
    }
}

impl QuestionRecipient {
    /// Whether a question with this audience is for this person.
    #[must_use]
    pub fn receives(&self, audience: &QuestionAudience) -> bool {
        match audience {
            QuestionAudience::Anyone => self.unrestricted,
            QuestionAudience::Named(names) => !names.is_disjoint(&self.names),
        }
    }
}

/// Filters and position for [`crate::store::QuestionStore::list_open`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenQuestionQuery {
    workflow_id: Option<String>,
    execution_id: Option<String>,
    recipient: Option<QuestionRecipient>,
    page_size: QuestionPageSize,
    cursor: Option<QuestionCursor>,
}

impl OpenQuestionQuery {
    /// Every open question in scope, first page, default page size.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Only questions of runs of this workflow.
    #[must_use]
    pub fn with_workflow(mut self, workflow_id: impl Into<String>) -> Self {
        self.workflow_id = Some(workflow_id.into());
        self
    }

    /// Only questions of this run.
    #[must_use]
    pub fn with_execution(mut self, execution_id: impl Into<String>) -> Self {
        self.execution_id = Some(execution_id.into());
        self
    }

    /// Only questions for this person.
    #[must_use]
    pub fn with_recipient(mut self, recipient: QuestionRecipient) -> Self {
        self.recipient = Some(recipient);
        self
    }

    /// Page size.
    #[must_use]
    pub const fn with_page_size(mut self, page_size: QuestionPageSize) -> Self {
        self.page_size = page_size;
        self
    }

    /// Continue after a cursor from a previous page.
    #[must_use]
    pub const fn with_cursor(mut self, cursor: QuestionCursor) -> Self {
        self.cursor = Some(cursor);
        self
    }

    /// Workflow filter.
    #[must_use]
    pub fn workflow_id(&self) -> Option<&str> {
        self.workflow_id.as_deref()
    }

    /// Run filter.
    #[must_use]
    pub fn execution_id(&self) -> Option<&str> {
        self.execution_id.as_deref()
    }

    /// Person filter.
    #[must_use]
    pub const fn recipient(&self) -> Option<&QuestionRecipient> {
        self.recipient.as_ref()
    }

    /// Requested page size.
    #[must_use]
    pub const fn page_size(&self) -> QuestionPageSize {
        self.page_size
    }

    /// Keyset position, `None` for the first page.
    #[must_use]
    pub const fn cursor(&self) -> Option<QuestionCursor> {
        self.cursor
    }

    /// Rows a backend fetches for one page: the page plus one row that only
    /// proves another page exists.
    #[must_use]
    pub fn fetch_limit(&self) -> u16 {
        u16::from(self.page_size.get()) + 1
    }

    /// `true` when the question `record` belongs in the result set at `now`.
    ///
    /// The reference predicate: SQL backends express the same conditions in
    /// their `WHERE` clause, the in-memory adapter calls this directly, and
    /// conformance holds every backend to it.
    #[must_use]
    pub fn admits(&self, record: &QuestionRecord, now: MicrosInstant) -> bool {
        record.status == QuestionStatus::Open
            && !record.is_past_deadline(now)
            && self
                .workflow_id
                .as_deref()
                .is_none_or(|workflow| workflow == record.workflow_id)
            && self
                .execution_id
                .as_deref()
                .is_none_or(|execution| execution == record.execution_id)
            && self
                .recipient
                .as_ref()
                .is_none_or(|recipient| recipient.receives(&record.audience))
            && self
                .cursor
                .is_none_or(|cursor| (record.asked_at, record.id) < (cursor.asked_at, cursor.id))
    }
}

/// One page of open questions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionPage {
    /// Questions, newest first.
    pub items: Vec<QuestionRecord>,
    /// Cursor for the next page; `None` when this page is the last.
    pub next_cursor: Option<QuestionCursor>,
}

impl QuestionPage {
    /// Build a page from up to [`OpenQuestionQuery::fetch_limit`] rows, newest
    /// first. The extra row only proves another page exists.
    #[must_use]
    pub fn from_overfetched(mut rows: Vec<QuestionRecord>, query: &OpenQuestionQuery) -> Self {
        let size = usize::from(query.page_size().get());
        let has_more = rows.len() > size;
        rows.truncate(size);
        let next_cursor = rows.last().filter(|_| has_more).map(QuestionRecord::cursor);
        Self {
            items: rows,
            next_cursor,
        }
    }
}
