//! Questions that waiting runs ask people, and their answers.

use std::fmt;

use serde::{Deserialize, Serialize};
#[cfg(feature = "openapi")]
use utoipa::ToSchema;

/// Longest comment to an answer, in bytes of UTF-8.
pub const MAX_ANSWER_COMMENT_BYTES: usize = 4 * 1024;

/// A question that a run asks people.
///
/// `Debug` shows neither the texts nor the people.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct Question {
    /// Question ID (`qst_<ULID>`).
    pub id: String,
    /// The execution that asks and waits (`exe_<ULID>`).
    pub execution_id: String,
    /// Its workflow (`wf_<ULID>`).
    pub workflow_id: String,
    /// The node that asks.
    pub node_key: String,
    /// The question, in one or two sentences. Plain text: show it as it is,
    /// without Markdown or HTML, because it can hold data from outside, line
    /// breaks among it.
    pub text: String,
    /// What a person needs to know to decide. Plain text of several lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    /// What can be answered, in the order to show it.
    pub choices: Vec<QuestionChoice>,
    /// Whether the person fills in a form. A list says only this; read the
    /// question itself for `form` and `proposal`.
    #[serde(default)]
    pub has_form: bool,
    /// Description of the form, as the catalog describes the input of an action:
    /// fields, labels, widgets, constraints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form: Option<serde_json::Value>,
    /// What to put into the form before the person sees it, by the names of the
    /// fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<serde_json::Value>,
    /// Who may answer: user ids and lowercase e-mail addresses. Absent if the
    /// question names nobody; then every person with the role `runner` or above
    /// may. Admins of the workspace may answer in either case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignees: Option<Vec<String>>,
    /// What became of the question.
    pub status: QuestionStatus,
    /// When it was asked (RFC 3339).
    pub asked_at: String,
    /// When it stops taking an answer (RFC 3339). Absent if it waits for ever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    /// When it was answered, expired or was closed (RFC 3339). Absent while
    /// the execution has not noticed that the time is over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_at: Option<String>,
    /// The answer, once there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<QuestionAnswer>,
    /// Whether an answer of the caller would be taken now.
    pub can_answer: bool,
}

impl fmt::Debug for Question {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Question")
            .field("id", &self.id)
            .field("execution_id", &self.execution_id)
            .field("node_key", &self.node_key)
            .field("status", &self.status)
            .field("can_answer", &self.can_answer)
            .finish_non_exhaustive()
    }
}

/// One of the answers that a question offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct QuestionChoice {
    /// What to send back as `choice`. It is the port of the node that the run
    /// goes on along.
    pub port: String,
    /// What to write on the button.
    pub label: String,
    /// Whether this choice takes a comment only, such as the reason of a refusal.
    pub needs_comment: bool,
    /// Whether this choice leaves the form out: send no `values` with it.
    #[serde(default)]
    pub skip_form: bool,
}

/// What became of a question. More may follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum QuestionStatus {
    /// It waits for an answer.
    Open,
    /// A person answered.
    Answered,
    /// Nobody answered in time.
    Expired,
    /// Its execution ended before an answer.
    Closed,
    /// A status that this build does not know.
    #[serde(other)]
    Unknown,
}

/// The answer to a question.
///
/// `Debug` shows neither the values, nor the comment, nor the address.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct QuestionAnswer {
    /// The `port` of the choice.
    pub choice: String,
    /// What the person filled in: an object with every field of the form, `null`
    /// where nothing was given. Absent for a question without a form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<serde_json::Value>,
    /// What the person added. Plain text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    /// Who answered.
    pub user_id: String,
    /// The verified address the person had then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// How the person was signed in.
    pub via: AnswerVia,
}

impl fmt::Debug for QuestionAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuestionAnswer")
            .field("choice", &self.choice)
            .field("user_id", &self.user_id)
            .field("via", &self.via)
            .finish_non_exhaustive()
    }
}

/// How a person was signed in when they answered. More may follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AnswerVia {
    /// With a session of the client.
    Session,
    /// With a signed token.
    Jwt,
    /// With a personal access token.
    Pat,
    /// A way that this build does not know.
    #[serde(other)]
    Unknown,
}

/// Filters and cursor for the list of open questions.
///
/// Newest first. `limit` defaults to 20 and is capped at 100. Unknown
/// parameters are rejected.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::IntoParams))]
#[cfg_attr(feature = "openapi", into_params(parameter_in = Query))]
pub struct ListQuestionsParams {
    /// Only questions of this workflow (`wf_<ULID>`).
    #[serde(default)]
    #[cfg_attr(feature = "openapi", param(nullable = false))]
    pub workflow_id: Option<String>,
    /// Only questions of this execution (`exe_<ULID>`).
    #[serde(default)]
    #[cfg_attr(feature = "openapi", param(nullable = false))]
    pub execution_id: Option<String>,
    /// `me` for the questions that wait for the caller: those that name the
    /// caller, and those that name nobody if the caller may answer them. The
    /// questions an admin could answer for others are not among them.
    #[serde(default, rename = "for")]
    #[cfg_attr(feature = "openapi", param(nullable = false, example = "me"))]
    pub recipient: Option<String>,
    /// Opaque cursor from a previous response's `next_cursor`.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", param(nullable = false))]
    pub cursor: Option<String>,
    /// Page size, 1..=100 (larger values are capped; default 20).
    #[serde(default)]
    #[cfg_attr(feature = "openapi", param(nullable = false, minimum = 1))]
    pub limit: Option<u32>,
}

/// One page of open questions, newest first.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ListQuestionsResponse {
    /// Questions on this page.
    pub items: Vec<Question>,
    /// Pass back as `cursor` for the next page; absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// `true` when more questions follow this page.
    pub has_more: bool,
}

/// The answer to give.
///
/// `Debug` shows neither the values nor the comment.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct AnswerQuestionRequest {
    /// The `port` of one of the choices of the question.
    pub choice: String,
    /// What the person filled in, by the names of the fields. A field left out,
    /// `null` or an empty text counts as not given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub values: Option<serde_json::Map<String, serde_json::Value>>,
    /// What the person adds, up to 4 KiB. A comment of spaces alone counts as
    /// none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

impl fmt::Debug for AnswerQuestionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnswerQuestionRequest")
            .field("choice", &self.choice)
            .finish_non_exhaustive()
    }
}
