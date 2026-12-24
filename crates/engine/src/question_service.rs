//! Reading the questions of waiting runs, and answering them.
//!
//! The one owner of who may answer and of what an answer has to be. Every
//! surface (the HTTP handlers today) calls this service instead of copying the
//! rules.
//!
//! - A question that names people is answered by them, whatever role they have.
//! - A question that names nobody is answered by whoever may run workflows.
//! - An admin of the workspace may answer in the place of others.
//! - Only a person answers. A service account cannot take a decision that the
//!   author of the workflow left to people.

use std::{collections::BTreeSet, fmt, sync::Arc};

use nebula_action::question::{Assignee, Question, QuestionChoice};
use nebula_core::{QuestionId, W3cTraceContext, WorkspaceRole, id::UserId};
use nebula_storage_port::{
    Scope, StorageError,
    dto::{
        AnswerOutcome, MicrosInstant, OpenQuestionQuery, QuestionAnswer, QuestionAudience,
        QuestionContentError, QuestionCursor, QuestionRecipient, QuestionRecord, QuestionStatus,
    },
    store::QuestionStore,
};
use nebula_tenancy::ScopedQuestionStore;
use serde_json::{Map, Value};

use crate::question::{self, AnswerBody, AnswerVia};
use nebula_schema::FormDesign;

/// Longest comment to an answer, in bytes.
pub const MAX_ANSWER_COMMENT_BYTES: usize = 4 * 1024;

/// A signed-in person.
///
/// `Debug` does not show the address.
#[derive(Clone, PartialEq, Eq)]
pub struct Person {
    id: UserId,
    email: Option<Assignee>,
    via: AnswerVia,
}

impl Person {
    /// The person with the account `id`, signed in as `via` says.
    ///
    /// `verified_email` is the address that the account has proven to be its
    /// own. An address without proof must not be passed: it would answer the
    /// questions of its real owner.
    #[must_use]
    pub fn new(id: UserId, verified_email: Option<&str>, via: AnswerVia) -> Self {
        Self {
            id,
            email: verified_email.and_then(|address| Assignee::email(address).ok()),
            via,
        }
    }
}

impl fmt::Debug for Person {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Person")
            .field("id", &self.id)
            .field("via", &self.via)
            .finish_non_exhaustive()
    }
}

/// On whose behalf questions are read or answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionCaller {
    /// Whether the way the caller signed in admits an answer. A token that can
    /// only read shows its owner the questions and does not decide them.
    pub can_decide: bool,
    /// The person, `None` for a program. A program reads and never answers.
    pub person: Option<Person>,
    /// The role in the workspace of the questions.
    pub role: WorkspaceRole,
}

impl QuestionCaller {
    fn may_answer_unnamed(&self) -> bool {
        self.person.is_some() && self.role >= WorkspaceRole::WorkspaceRunner
    }

    /// Whose questions a list of one's own shows. The right of an admin to
    /// answer for others does not make those questions the admin's own.
    fn recipient(&self) -> QuestionRecipient {
        let names = self.person.iter().flat_map(|person| {
            [Some(Assignee::user(person.id)), person.email.clone()]
                .into_iter()
                .flatten()
                .map(String::from)
        });
        QuestionRecipient {
            names: names.collect::<BTreeSet<_>>(),
            unrestricted: self.may_answer_unnamed(),
        }
    }

    fn may_answer(&self, audience: &QuestionAudience) -> bool {
        self.can_decide
            && self.person.is_some()
            && (self.role >= WorkspaceRole::WorkspaceAdmin || self.recipient().receives(audience))
    }
}

/// What a person answers.
///
/// `Debug` shows neither the values nor the comment.
#[derive(Clone, PartialEq, Eq)]
pub struct Answer {
    /// The port of the choice.
    pub choice: String,
    /// What the person filled in, by the names of the fields.
    pub values: Map<String, Value>,
    /// What the person adds.
    pub comment: Option<String>,
}

impl fmt::Debug for Answer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Answer")
            .field("choice", &self.choice)
            .finish_non_exhaustive()
    }
}

/// An answer that was given.
///
/// `Debug` shows neither the values, nor the comment, nor the address.
#[derive(Clone, PartialEq, Eq)]
pub struct GivenAnswer {
    /// The port of the choice.
    pub choice: String,
    /// What the person filled in: every field of the form, `null` where nothing
    /// was given. Empty for a question without a form.
    pub values: Map<String, Value>,
    /// What the person added.
    pub comment: Option<String>,
    /// The user id of the person.
    pub user_id: String,
    /// The address the person had then.
    pub email: Option<String>,
    /// How the person was signed in.
    pub via: AnswerVia,
}

impl fmt::Debug for GivenAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GivenAnswer")
            .field("choice", &self.choice)
            .field("user_id", &self.user_id)
            .field("via", &self.via)
            .finish_non_exhaustive()
    }
}

/// A question as one caller sees it.
///
/// `Debug` shows neither the question nor the people.
#[derive(Clone, PartialEq, Eq)]
pub struct QuestionView {
    /// Identity of the question.
    pub id: QuestionId,
    /// The run that asks.
    pub execution_id: String,
    /// The workflow of that run.
    pub workflow_id: String,
    /// The node that asks.
    pub node_key: String,
    /// The question itself, with the people who may answer it.
    pub question: Question,
    /// What became of the question. One whose deadline has passed is expired
    /// here also when its run has not noticed yet, and one whose run is being
    /// cancelled is closed.
    pub status: QuestionStatus,
    /// When it was asked.
    pub asked_at: MicrosInstant,
    /// The deadline.
    pub expires_at: Option<MicrosInstant>,
    /// When it stopped being open, if its run has noticed.
    pub settled_at: Option<MicrosInstant>,
    /// The answer.
    pub answer: Option<GivenAnswer>,
    /// Whether an answer of the caller would be taken now.
    pub can_answer: bool,
}

impl QuestionView {
    fn new(
        record: &QuestionRecord,
        caller: &QuestionCaller,
        now: MicrosInstant,
    ) -> Result<Self, QuestionServiceError> {
        let question = question::decode(record).ok_or_else(|| {
            tracing::error!(question_id = %record.id, "the record of a question cannot be read");
            QuestionServiceError::Unreadable
        })?;
        let answer = match &record.answer {
            None => None,
            Some(answer) => {
                let body = AnswerBody::decode(&answer.value).ok_or_else(|| {
                    tracing::error!(question_id = %record.id, "the stored answer cannot be read");
                    QuestionServiceError::Unreadable
                })?;
                Some(GivenAnswer {
                    choice: String::from(body.choice),
                    values: body.values,
                    comment: body.comment,
                    user_id: answer.answered_by.clone(),
                    email: body.email,
                    via: body.via,
                })
            },
        };
        let status = match record.status {
            QuestionStatus::Open if record.run_ends => QuestionStatus::Closed,
            QuestionStatus::Open if record.is_past_deadline(now) => QuestionStatus::Expired,
            status => status,
        };
        Ok(Self {
            id: record.id,
            execution_id: record.execution_id.clone(),
            workflow_id: record.workflow_id.clone(),
            node_key: record.node_key.clone(),
            question,
            status,
            asked_at: record.asked_at,
            expires_at: record.expires_at,
            settled_at: record.settled_at,
            answer,
            can_answer: status == QuestionStatus::Open && caller.may_answer(&record.audience),
        })
    }

    /// Description of the form that the person fills in, `None` without one.
    ///
    /// Its fields take values alone: an answer is data, and an expression in it
    /// would be kept as text.
    #[must_use]
    pub fn form(&self) -> Option<Value> {
        let failed = |error: &dyn std::error::Error| {
            tracing::error!(question_id = %self.id, %error, "a question has no form description");
        };
        if self.question.form.is_empty() {
            return None;
        }
        let schema = self
            .question
            .form
            .schema()
            .inspect_err(|error| failed(error))
            .ok()?;
        let form = schema.form().inspect_err(|error| failed(error)).ok()?;
        serde_json::to_value(form.literal_only())
            .inspect_err(|error| failed(error))
            .ok()
    }

    /// Whether `person` has given exactly this answer already, as after a
    /// response that got lost.
    fn is_answered_by(&self, person: &Person, answer: &Answer) -> bool {
        self.answer.as_ref().is_some_and(|given| {
            let is_same_person = given.user_id == person.id;
            is_same_person
                && given.choice == answer.choice
                && given.values == answer.values
                && given.comment == answer.comment
        })
    }
}

impl fmt::Debug for QuestionView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuestionView")
            .field("id", &self.id)
            .field("execution_id", &self.execution_id)
            .field("node_key", &self.node_key)
            .field("status", &self.status)
            .field("can_answer", &self.can_answer)
            .finish_non_exhaustive()
    }
}

/// One page of open questions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionList {
    /// Questions, newest first.
    pub items: Vec<QuestionView>,
    /// Where the next page starts, `None` on the last one.
    pub next_cursor: Option<QuestionCursor>,
}

/// What is wrong with an answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum InvalidAnswer {
    /// The question does not offer this choice.
    #[error("the question does not offer this choice")]
    UnknownChoice,
    /// The choice asks for a comment.
    #[error("this choice needs a comment")]
    CommentMissing,
    /// The comment is over [`MAX_ANSWER_COMMENT_BYTES`].
    #[error("the comment is longer than {MAX_ANSWER_COMMENT_BYTES} bytes")]
    CommentTooLong,
    /// The comment holds a NUL character, which not every database can store.
    #[error("the comment holds a NUL character")]
    NulCharacter,
    /// Values came with a choice that takes no form.
    #[error("this choice takes no values")]
    ValuesNotTaken,
    /// The values do not fit the form.
    #[error("the values do not fit the form of the question")]
    InvalidValues(Vec<InvalidValue>),
    /// The answer as a whole is larger than a question can keep.
    #[error("the answer is too large")]
    TooLarge,
}

/// What is wrong with one value of a form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidValue {
    /// RFC 6901 pointer into the values.
    pub path: String,
    /// The rule of the schema that the value breaks.
    pub code: String,
    /// The rule in words.
    pub message: String,
}

/// Why a question could not be read or answered.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum QuestionServiceError {
    /// This tenant has no such question.
    #[error("question not found")]
    NotFound,
    /// The caller may see the question and may not answer it.
    #[error("the question is for other people")]
    NotAllowed,
    /// The question takes no answer any more. The view says why.
    #[error("the question is not open any more")]
    NotOpen(Box<QuestionView>),
    /// The answer does not fit the question.
    #[error(transparent)]
    Invalid(#[from] InvalidAnswer),
    /// What is stored of the question makes no sense.
    #[error("the stored question cannot be read")]
    Unreadable,
    /// The store failed. Whether an answer was taken is known only for an error
    /// that is not [`StorageError::AcknowledgementUnknown`]; the same answer can
    /// be sent again in either case.
    #[error("the questions cannot be reached")]
    Store(#[source] StorageError),
}

/// Reads and answers the questions of one tenant at a time.
#[derive(Clone)]
pub struct QuestionService {
    questions: Arc<dyn QuestionStore>,
}

impl fmt::Debug for QuestionService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuestionService").finish_non_exhaustive()
    }
}

impl QuestionService {
    /// Compose the service over the shared (unscoped) store; every call binds it
    /// to the tenant of the caller.
    #[must_use]
    pub fn new(questions: Arc<dyn QuestionStore>) -> Self {
        Self { questions }
    }

    fn store(&self, scope: &Scope) -> ScopedQuestionStore {
        ScopedQuestionStore::new(Arc::clone(&self.questions), scope.clone())
    }

    /// The question `id`, whatever became of it.
    ///
    /// # Errors
    ///
    /// See [`QuestionServiceError`].
    #[tracing::instrument(name = "question.get", skip_all, fields(question_id = %id))]
    pub async fn get(
        &self,
        scope: &Scope,
        caller: &QuestionCaller,
        id: QuestionId,
    ) -> Result<QuestionView, QuestionServiceError> {
        let record = self.store(scope).get(scope, id).await;
        Self::view(record, caller)
    }

    /// The question that a node of a run asked last, whatever became of it.
    ///
    /// # Errors
    ///
    /// See [`QuestionServiceError`].
    #[tracing::instrument(name = "question.of_node", skip(self, scope, caller))]
    pub async fn of_node(
        &self,
        scope: &Scope,
        caller: &QuestionCaller,
        execution_id: &str,
        node_key: &str,
    ) -> Result<QuestionView, QuestionServiceError> {
        let record = self
            .store(scope)
            .latest_of_node(scope, execution_id, node_key)
            .await;
        Self::view(record, caller)
    }

    /// The questions that can be answered now, newest first.
    ///
    /// With `is_own` only those that wait for the caller.
    ///
    /// # Errors
    ///
    /// See [`QuestionServiceError`].
    #[tracing::instrument(name = "question.list", skip(self, scope, caller, query))]
    pub async fn list(
        &self,
        scope: &Scope,
        caller: &QuestionCaller,
        query: OpenQuestionQuery,
        is_own: bool,
    ) -> Result<QuestionList, QuestionServiceError> {
        let query = if is_own {
            query.with_recipient(caller.recipient())
        } else {
            query
        };
        let page = self
            .store(scope)
            .list_open(scope, &query)
            .await
            .map_err(QuestionServiceError::Store)?;
        let now = now();
        Ok(QuestionList {
            // One damaged record must not hide the others. It is in the log.
            items: page
                .items
                .iter()
                .filter_map(|record| QuestionView::new(record, caller, now).ok())
                .collect(),
            next_cursor: page.next_cursor,
        })
    }

    /// Answer a question and wake the run that waits for it.
    ///
    /// The same answer of the same person once more is no error, and the run is
    /// not told again. So a client that lost the response sends it again.
    ///
    /// # Errors
    ///
    /// In this order: [`QuestionServiceError::NotFound`],
    /// [`QuestionServiceError::NotAllowed`], [`QuestionServiceError::NotOpen`],
    /// [`QuestionServiceError::Invalid`], [`QuestionServiceError::Store`].
    #[tracing::instrument(
        name = "question.answer",
        skip_all,
        fields(question_id = %id, outcome = tracing::field::Empty),
    )]
    pub async fn answer(
        &self,
        scope: &Scope,
        caller: &QuestionCaller,
        id: QuestionId,
        answer: Answer,
        w3c: Option<W3cTraceContext>,
    ) -> Result<QuestionView, QuestionServiceError> {
        let result = self.answer_inner(scope, caller, id, answer, w3c).await;
        let outcome = match &result {
            Ok(_) => "answered",
            Err(QuestionServiceError::NotFound) => "not_found",
            Err(QuestionServiceError::NotAllowed) => "not_allowed",
            Err(QuestionServiceError::NotOpen(_)) => "not_open",
            Err(QuestionServiceError::Invalid(_)) => "invalid",
            Err(QuestionServiceError::Unreadable | QuestionServiceError::Store(_)) => "failed",
        };
        tracing::Span::current().record("outcome", outcome);
        result
    }

    async fn answer_inner(
        &self,
        scope: &Scope,
        caller: &QuestionCaller,
        id: QuestionId,
        answer: Answer,
        w3c: Option<W3cTraceContext>,
    ) -> Result<QuestionView, QuestionServiceError> {
        let answer = Answer {
            comment: answer.comment.filter(|comment| !comment.trim().is_empty()),
            ..answer
        };
        let store = self.store(scope);
        let record = store
            .get(scope, id)
            .await
            .map_err(QuestionServiceError::Store)?
            .ok_or(QuestionServiceError::NotFound)?;
        let person = match &caller.person {
            Some(person) if caller.may_answer(&record.audience) => person,
            _ => return Err(QuestionServiceError::NotAllowed),
        };
        let asked = QuestionView::new(&record, caller, now())?;
        let checked = check(&asked.question, &answer);
        if asked.status != QuestionStatus::Open {
            // What does not fit was not taken before either.
            return match checked {
                Ok((_, values)) => Self::settled(asked, person, &Answer { values, ..answer }),
                Err(_) => Err(QuestionServiceError::NotOpen(Box::new(asked))),
            };
        }

        let (choice, values) = checked?;
        let answer = Answer { values, ..answer };
        let body = AnswerBody {
            choice: choice.port.clone(),
            values: answer.values.clone(),
            comment: answer.comment.clone(),
            email: person.email.clone().map(String::from),
            via: person.via,
        };
        let value = question::encode_answer(&body).map_err(|_| QuestionServiceError::Unreadable)?;
        let message = ulid::Ulid::generate().to_bytes();
        let stored = QuestionAnswer::new(id, value, person.id.to_string(), message)
            .map_err(|error| match error {
                QuestionContentError::TooLarge { .. } => InvalidAnswer::TooLarge.into(),
                _ => QuestionServiceError::Unreadable,
            })?
            .with_traceparent(w3c.map(|context| context.traceparent().to_owned()));
        let view = |record: &QuestionRecord, status: Option<QuestionStatus>| {
            QuestionView::new(record, caller, now()).map(|view| QuestionView {
                status: status.unwrap_or(view.status),
                can_answer: false,
                ..view
            })
        };
        match store
            .answer(scope, &stored)
            .await
            .map_err(QuestionServiceError::Store)?
        {
            AnswerOutcome::Accepted(record) => {
                tracing::info!(
                    org_id = %scope.org_id,
                    workspace_id = %scope.workspace_id,
                    execution_id = %record.execution_id,
                    user_id = %person.id,
                    via = ?person.via,
                    choice = %body.choice,
                    "a person answered the question of a run"
                );
                view(&record, None)
            },
            // Somebody was faster, perhaps the same person with a second click.
            AnswerOutcome::NotOpen(record) => Self::settled(view(&record, None)?, person, &answer),
            AnswerOutcome::PastDeadline(record) => Err(QuestionServiceError::NotOpen(Box::new(
                view(&record, Some(QuestionStatus::Expired))?,
            ))),
            AnswerOutcome::RunEnding(record) => Err(QuestionServiceError::NotOpen(Box::new(view(
                &record, None,
            )?))),
            AnswerOutcome::NotFound => Err(QuestionServiceError::NotFound),
        }
    }

    fn settled(
        question: QuestionView,
        person: &Person,
        answer: &Answer,
    ) -> Result<QuestionView, QuestionServiceError> {
        if question.is_answered_by(person, answer) {
            Ok(question)
        } else {
            Err(QuestionServiceError::NotOpen(Box::new(question)))
        }
    }

    fn view(
        record: Result<Option<QuestionRecord>, StorageError>,
        caller: &QuestionCaller,
    ) -> Result<QuestionView, QuestionServiceError> {
        let record = record
            .map_err(QuestionServiceError::Store)?
            .ok_or(QuestionServiceError::NotFound)?;
        QuestionView::new(&record, caller, now())
    }
}

fn now() -> MicrosInstant {
    MicrosInstant::floor(chrono::Utc::now())
}

/// The choice of an answer that fits the question, and its values as they are
/// kept.
fn check<'a>(
    question: &'a Question,
    answer: &Answer,
) -> Result<(&'a QuestionChoice, Map<String, Value>), InvalidAnswer> {
    let choice = question
        .choice(&answer.choice)
        .ok_or(InvalidAnswer::UnknownChoice)?;
    match answer.comment.as_deref() {
        None if choice.needs_comment => return Err(InvalidAnswer::CommentMissing),
        Some(comment) if comment.len() > MAX_ANSWER_COMMENT_BYTES => {
            return Err(InvalidAnswer::CommentTooLong);
        },
        Some(comment) if comment.contains('\0') => return Err(InvalidAnswer::NulCharacter),
        _ => {},
    }
    if choice.skip_form {
        return if FormDesign::says_nothing(&answer.values) {
            Ok((choice, question.form.blank()))
        } else {
            Err(InvalidAnswer::ValuesNotTaken)
        };
    }
    let values = question
        .form
        .read(Value::Object(answer.values.clone()))
        .map_err(|report| {
            InvalidAnswer::InvalidValues(
                report
                    .errors()
                    .map(|error| InvalidValue {
                        path: error.path().to_string(),
                        code: error.code().to_owned(),
                        message: error.message().to_owned(),
                    })
                    .collect(),
            )
        })?;
    Ok((choice, values))
}

#[cfg(test)]
#[path = "question_service_tests.rs"]
mod tests;
