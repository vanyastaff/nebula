//! Questions that runs ask people: what their records hold.
//!
//! The storage port keeps a question and its answer as JSON it does not look
//! into. Both shapes are here, so that the engine and the service that answers
//! agree on them.

use nebula_action::{PortKey, Question};
use nebula_storage_port::dto::QuestionRecord;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// What the record of a question keeps of it. Who may answer has columns of its
/// own there.
pub(crate) fn encode(question: &Question) -> Result<Value, serde_json::Error> {
    let mut question = question.clone();
    question.assignees = None;
    serde_json::to_value(question)
}

/// Read a stored question; `None` if it is not one.
pub(crate) fn decode(record: &QuestionRecord) -> Option<Question> {
    let mut question = Question::deserialize(&record.body).ok()?;
    if record.audience.is_restricted() {
        let people = record.audience.names().map(str::parse);
        question.assignees = Some(people.collect::<Result<_, _>>().ok()?);
    }
    Some(question)
}

/// What the record of a question keeps of `answer`.
pub(crate) fn encode_answer(answer: &AnswerBody) -> Result<Value, serde_json::Error> {
    serde_json::to_value(answer)
}

/// How a person was signed in when they answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AnswerVia {
    /// In the client, with a session.
    Session,
    /// With a signed token.
    Jwt,
    /// With a personal access token.
    Pat,
}

/// What the record of a question keeps of the answer. Who gave it has a column
/// of its own there.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AnswerBody {
    /// The port of the choice.
    pub(crate) choice: PortKey,
    /// What the person filled in, with every field of the form.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub(crate) values: Map<String, Value>,
    /// What the person added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) comment: Option<String>,
    /// The address of the person when they answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) email: Option<String>,
    /// How the person was signed in.
    pub(crate) via: AnswerVia,
}

impl AnswerBody {
    /// Read a stored answer; `None` if it is not one.
    pub(crate) fn decode(value: &Value) -> Option<Self> {
        Self::deserialize(value).ok()
    }
}
