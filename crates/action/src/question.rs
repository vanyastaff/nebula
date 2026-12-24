//! A question that a run asks a person in the middle of a workflow.
//!
//! An action asks by returning [`ActionResult::Wait`](crate::ActionResult::Wait)
//! with [`WaitCondition::Question`](crate::WaitCondition::Question). Its node
//! waits, and the run holds no place on a server meanwhile. The answer completes
//! the node: the run goes on along the port of the choice, and the action is not
//! called again.
//!
//! The output of the node is an object of the engine:
//!
//! | Key | Value |
//! |---|---|
//! | `data` | the `partial_output` of the wait, `null` without one |
//! | `question_id` | the id of the question |
//! | `choice` | the port of the choice, `null` after the deadline |
//! | `values` | what the person filled in: every field of the form, `null` where nothing was given |
//! | `comment` | what the person added, or `null` |
//! | `answered_by` | `{id, email}` of the person, `null` after the deadline |
//! | `answered_at` | when, `null` after the deadline |
//!
//! A question whose deadline passes (`timeout` of the wait) goes on along
//! [`NO_ANSWER_PORT`]. If nothing is connected there, the node fails, so that a
//! forgotten deadline does not look like an answer.

use std::{fmt, str::FromStr};

use nebula_core::{PortKey, id::UserId};
use nebula_schema::FormDesign;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The port of a question that nobody answered in time.
pub const NO_ANSWER_PORT: &str = "no_answer";
/// Longest text of a question, in characters.
pub const MAX_QUESTION_CHARS: usize = 500;
/// Longest details of a question, in bytes.
pub const MAX_QUESTION_DETAILS_BYTES: usize = 16 * 1024;
/// Most choices a question may offer.
pub const MAX_QUESTION_CHOICES: usize = 10;
/// Longest label of a choice, in characters.
pub const MAX_CHOICE_LABEL_CHARS: usize = 100;
/// Most people a question may name.
pub const MAX_QUESTION_ASSIGNEES: usize = 100;
/// Largest question, encoded as JSON, in bytes.
pub const MAX_QUESTION_BYTES: usize = 256 * 1024;
/// Longest e-mail address that names a person, in bytes.
const MAX_EMAIL_BYTES: usize = 254;

/// Ports that mean something else already, so that no choice can have them.
pub const RESERVED_QUESTION_PORTS: [&str; 4] = [NO_ANSWER_PORT, "error", "out", "default"];

/// Why a question cannot be asked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum QuestionError {
    /// The text is blank.
    #[error("the question has no text")]
    NoText,
    /// The text is over [`MAX_QUESTION_CHARS`].
    #[error("the question is longer than {MAX_QUESTION_CHARS} characters")]
    TextTooLong,
    /// The details are over [`MAX_QUESTION_DETAILS_BYTES`].
    #[error("the details are longer than {MAX_QUESTION_DETAILS_BYTES} bytes")]
    DetailsTooLong,
    /// A text holds a NUL character, which not every database can store.
    #[error("a text of the question holds a NUL character")]
    NulCharacter,
    /// There is nothing to choose from.
    #[error("the question offers no choice")]
    NoChoices,
    /// There are more choices than [`MAX_QUESTION_CHOICES`].
    #[error("the question offers more than {MAX_QUESTION_CHOICES} choices")]
    TooManyChoices,
    /// Two choices lead to one port.
    #[error("two choices have the port `{0}`")]
    DuplicatePort(PortKey),
    /// A choice has a port with another meaning.
    #[error("a choice cannot have the port `{0}`")]
    ReservedPort(PortKey),
    /// The label of a choice is blank or over [`MAX_CHOICE_LABEL_CHARS`].
    #[error("the choice `{0}` needs a label of 1 to {MAX_CHOICE_LABEL_CHARS} characters")]
    InvalidLabel(PortKey),
    /// The question names an empty list of people, so nobody could answer it.
    #[error("the question names nobody who may answer")]
    NobodyNamed,
    /// The question as a whole is over [`MAX_QUESTION_BYTES`].
    #[error("the question takes more than {MAX_QUESTION_BYTES} bytes")]
    TooLarge,
    /// The fields of the form make no form.
    #[error("the form of the question cannot be shown: {0}")]
    InvalidForm(String),
    /// The question names more people than [`MAX_QUESTION_ASSIGNEES`].
    #[error("the question names more than {MAX_QUESTION_ASSIGNEES} people")]
    TooManyAssignees,
}

/// A name for a person that is neither a user id nor an e-mail address.
///
/// The message does not repeat the name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a person is named by a user id (`usr_...`) or an e-mail address")]
pub struct AssigneeError;

/// A person who may answer a question, by user id or by e-mail address.
///
/// An address is kept in lower case, as accounts keep theirs. It names the
/// person whose account has this address verified. `Debug` does not show it.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Assignee(String);

impl Assignee {
    /// The person with this account.
    #[must_use]
    pub fn user(id: UserId) -> Self {
        Self(id.to_string())
    }

    /// The person with this e-mail address.
    ///
    /// # Errors
    ///
    /// Returns [`AssigneeError`] if this is not an e-mail address.
    pub fn email(address: &str) -> Result<Self, AssigneeError> {
        let address = address.trim();
        let named = address.split_once('@').is_some_and(|(name, domain)| {
            !name.is_empty() && !domain.is_empty() && !domain.contains('@')
        });
        if !named
            || address.len() > MAX_EMAIL_BYTES
            || address.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(AssigneeError);
        }
        Ok(Self(address.to_lowercase()))
    }

    /// The name in the one form it is stored and compared in.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Assignee {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Assignee").finish_non_exhaustive()
    }
}

impl FromStr for Assignee {
    type Err = AssigneeError;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name.trim().parse::<UserId>() {
            Ok(id) => Ok(Self::user(id)),
            Err(_) => Self::email(name),
        }
    }
}

impl TryFrom<String> for Assignee {
    type Error = AssigneeError;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        name.parse()
    }
}

impl From<Assignee> for String {
    fn from(assignee: Assignee) -> Self {
        assignee.0
    }
}

impl fmt::Display for Assignee {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One possible answer: a button for the person, a port for the workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct QuestionChoice {
    /// The port that the run goes on along.
    pub port: PortKey,
    /// What the button says.
    pub label: String,
    /// Whether the person has to say why.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_comment: bool,
    /// Whether the person leaves the form of the question out, as with a refusal
    /// that needs no data.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skip_form: bool,
}

impl QuestionChoice {
    /// The choice `label` that leads to `port`.
    #[must_use]
    pub fn new(port: PortKey, label: impl Into<String>) -> Self {
        Self {
            port,
            label: label.into(),
            needs_comment: false,
            skip_form: false,
        }
    }

    /// Ask for a comment with this choice.
    #[must_use]
    pub fn with_comment(mut self) -> Self {
        self.needs_comment = true;
        self
    }

    /// Take this choice without the form of the question.
    #[must_use]
    pub fn without_form(mut self) -> Self {
        self.skip_form = true;
        self
    }
}

/// A question to a person.
///
/// An action checks it ([`Self::check`]) before it returns it, so that its node
/// fails like any other and an error connection works. The engine checks it
/// again and stops the run.
///
/// `Debug` shows the choices, and neither the texts nor the people.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Question {
    /// The question itself, in one or two sentences.
    pub text: String,
    /// What the person needs to know to answer. Plain text: it is shown as it
    /// is, so that what somebody else wrote into it cannot look like a link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    /// What the person can choose from.
    pub choices: Vec<QuestionChoice>,
    /// Who may answer. `None` is everybody who may run workflows here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignees: Option<Vec<Assignee>>,
    /// What the person fills in. Empty if a choice is all there is to answer.
    #[serde(default, skip_serializing_if = "FormDesign::is_empty")]
    pub form: FormDesign,
    /// What stands in the form when the person opens it.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub proposal: Map<String, Value>,
}

impl fmt::Debug for Question {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Question")
            .field("choices", &self.choices)
            .field("fields", &self.form.fields().len())
            .field("named_people", &self.assignees.as_ref().map(Vec::len))
            .finish_non_exhaustive()
    }
}

impl Question {
    /// Ask `text` with these choices.
    #[must_use]
    pub fn new(text: impl Into<String>, choices: Vec<QuestionChoice>) -> Self {
        Self {
            text: text.into(),
            details: None,
            choices,
            assignees: None,
            form: FormDesign::default(),
            proposal: Map::new(),
        }
    }

    /// Say what the person needs to know to answer.
    #[must_use]
    pub fn with_details(mut self, details: impl Into<String>) -> Self {
        self.details = Some(details.into());
        self
    }

    /// Let the person fill in a form.
    ///
    /// `proposal` stands in it when the person opens it. A value that does not
    /// fit its field is left out.
    #[must_use]
    pub fn with_form(mut self, form: FormDesign, proposal: &Value) -> Self {
        self.proposal = form.proposal(proposal);
        self.form = form;
        self
    }

    /// Let only these people answer.
    #[must_use]
    pub fn for_people(mut self, people: impl IntoIterator<Item = Assignee>) -> Self {
        self.assignees = Some(people.into_iter().collect());
        self
    }

    /// The choice that leads to `port`.
    #[must_use]
    pub fn choice(&self, port: &str) -> Option<&QuestionChoice> {
        self.choices
            .iter()
            .find(|choice| choice.port.as_str() == port)
    }

    /// Whether the question can be asked.
    ///
    /// # Errors
    ///
    /// Returns the first [`QuestionError`].
    pub fn check(&self) -> Result<(), QuestionError> {
        let texts = [Some(&self.text), self.details.as_ref()]
            .into_iter()
            .flatten()
            .chain(self.choices.iter().map(|choice| &choice.label));
        if texts.into_iter().any(|text| text.contains('\0')) {
            return Err(QuestionError::NulCharacter);
        }
        if self.text.trim().is_empty() {
            return Err(QuestionError::NoText);
        }
        if self.text.chars().count() > MAX_QUESTION_CHARS {
            return Err(QuestionError::TextTooLong);
        }
        if self
            .details
            .as_ref()
            .is_some_and(|details| details.len() > MAX_QUESTION_DETAILS_BYTES)
        {
            return Err(QuestionError::DetailsTooLong);
        }
        if self.choices.is_empty() {
            return Err(QuestionError::NoChoices);
        }
        if self.choices.len() > MAX_QUESTION_CHOICES {
            return Err(QuestionError::TooManyChoices);
        }
        for (index, choice) in self.choices.iter().enumerate() {
            let port = &choice.port;
            if RESERVED_QUESTION_PORTS.contains(&port.as_str()) {
                return Err(QuestionError::ReservedPort(port.clone()));
            }
            if self.choices[..index]
                .iter()
                .any(|other| other.port == *port)
            {
                return Err(QuestionError::DuplicatePort(port.clone()));
            }
            if choice.label.trim().is_empty()
                || choice.label.chars().count() > MAX_CHOICE_LABEL_CHARS
            {
                return Err(QuestionError::InvalidLabel(port.clone()));
            }
        }
        if let Err(report) = self.form.schema() {
            let reasons: Vec<_> = report.errors().map(ToString::to_string).collect();
            return Err(QuestionError::InvalidForm(reasons.join("; ")));
        }
        let size = serde_json::to_string(self).map_or(usize::MAX, |text| text.len());
        if size > MAX_QUESTION_BYTES {
            return Err(QuestionError::TooLarge);
        }
        match self.assignees.as_deref() {
            Some([]) => Err(QuestionError::NobodyNamed),
            Some(people) if people.len() > MAX_QUESTION_ASSIGNEES => {
                Err(QuestionError::TooManyAssignees)
            },
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use nebula_schema::{DesignedField, DesignedKind};

    use super::*;
    use crate::port_key;

    fn choice(port: &str) -> QuestionChoice {
        QuestionChoice::new(PortKey::new(port).expect("a port"), "Label")
    }

    fn question() -> Question {
        Question::new("Pay?", vec![choice("yes"), choice("no")])
    }

    fn text_field(name: &str) -> DesignedField {
        DesignedField::new(name, "Label", DesignedKind::Text)
    }

    #[test]
    fn a_plain_question_can_be_asked() {
        question().check().expect("two choices and a text");
        let full = question()
            .with_details("Invoice 17\n\t€ 1 200")
            .with_form(
                FormDesign::new([text_field("why").required()]),
                &serde_json::json!({"why": "late", "other": 1}),
            )
            .for_people([Assignee::user(UserId::new())]);
        assert_eq!(
            Value::from(full.proposal.clone()),
            serde_json::json!({"why": "late"})
        );
        full.check().expect("details may have several lines");
        let json = serde_json::to_value(&full).expect("a question is JSON");
        assert_eq!(
            serde_json::from_value::<Question>(json).expect("and back"),
            full
        );
    }

    #[test]
    fn what_cannot_be_asked_says_why() {
        let with = |change: fn(&mut Question)| {
            let mut question = question();
            change(&mut question);
            question.check().expect_err("this cannot be asked")
        };
        assert_eq!(with(|q| q.text = " \n".into()), QuestionError::NoText);
        assert_eq!(
            with(|q| q.text = "я".repeat(MAX_QUESTION_CHARS + 1)),
            QuestionError::TextTooLong
        );
        assert_eq!(
            with(|q| q.details = Some("x".repeat(MAX_QUESTION_DETAILS_BYTES + 1))),
            QuestionError::DetailsTooLong
        );
        assert_eq!(
            with(|q| q.details = Some("\0".into())),
            QuestionError::NulCharacter
        );
        assert_eq!(with(|q| q.choices.clear()), QuestionError::NoChoices);
        assert_eq!(
            with(|q| q.choices = (0..=MAX_QUESTION_CHOICES)
                .map(|n| choice(&format!("c{n}")))
                .collect()),
            QuestionError::TooManyChoices
        );
        assert_eq!(
            with(|q| q.choices.push(choice("yes"))),
            QuestionError::DuplicatePort(port_key!("yes"))
        );
        for reserved in RESERVED_QUESTION_PORTS {
            let mut question = question();
            question.choices.push(choice(reserved));
            assert!(
                matches!(question.check(), Err(QuestionError::ReservedPort(_))),
                "{reserved}"
            );
        }
        assert_eq!(
            with(|q| q.choices[1].label = " ".into()),
            QuestionError::InvalidLabel(port_key!("no"))
        );
        assert_eq!(
            with(|q| q.form = FormDesign::new([text_field("a"), text_field("a b")])),
            QuestionError::InvalidForm(
                FormDesign::new([text_field("a"), text_field("a b")])
                    .schema()
                    .expect_err("a bad name")
                    .errors()
                    .map(ToString::to_string)
                    .collect()
            )
        );
        assert_eq!(
            with(|q| {
                let value = "x".repeat(MAX_QUESTION_BYTES);
                q.proposal.insert("a".to_owned(), value.into());
            }),
            QuestionError::TooLarge
        );
        assert_eq!(
            with(|q| q.assignees = Some(Vec::new())),
            QuestionError::NobodyNamed
        );
        assert_eq!(
            with(|q| q.assignees = Some(vec![Assignee("usr_x".into()); MAX_QUESTION_ASSIGNEES + 1])),
            QuestionError::TooManyAssignees
        );
        let mut longest = question();
        longest.text = "я".repeat(MAX_QUESTION_CHARS);
        longest.check().expect("the limit counts characters");
    }

    #[test]
    fn debug_shows_neither_texts_nor_people() {
        let secret = "ann@example.com";
        let asked = Question::new(secret, vec![choice("yes")])
            .with_details(secret)
            .for_people([Assignee::email(secret).expect("an address")]);
        let text = format!("{asked:?} {:?}", asked.assignees);
        assert!(!text.contains(secret), "{text}");
    }

    #[test]
    fn a_person_has_one_name() {
        let id = UserId::new();
        assert_eq!(id.to_string().parse(), Ok(Assignee::user(id)));
        for (written, stored) in [
            ("Ann@Example.com", "ann@example.com"),
            ("  bob+x@example.com ", "bob+x@example.com"),
        ] {
            assert_eq!(
                written.parse::<Assignee>().map(|name| name.to_string()),
                Ok(stored.to_owned())
            );
        }
        for refused in [
            "",
            "ann",
            "@example.com",
            "ann@",
            "a@b@c",
            "a b@c.d",
            "usr_1",
        ] {
            assert_eq!(refused.parse::<Assignee>(), Err(AssigneeError), "{refused}");
        }
        assert!(serde_json::from_value::<Assignee>(serde_json::json!("nobody")).is_err());
    }
}
