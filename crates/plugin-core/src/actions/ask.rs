//! `core.ask` — ask a person in the middle of a workflow and go on with the
//! answer.
//!
//! The node puts a question to people and waits. The run holds no place on a
//! server meanwhile. The person picks one of the choices, may add a comment,
//! and the run goes on along the port of that choice. A question that nobody
//! answers in time goes on along `no_answer`; if nothing is connected there,
//! the node fails.
//!
//! ## Input
//!
//! ```json
//! {
//!   "question": "Pay invoice 17?",
//!   "details": "ACME, 1 200 EUR, due on Friday",
//!   "choices": [
//!     { "port": "approved", "label": "Approve" },
//!     { "port": "declined", "label": "Decline", "needs_comment": true, "skip_form": true }
//!   ],
//!   "fields": [
//!     { "name": "cost_centre", "label": "Cost centre", "type": "text", "required": true }
//!   ],
//!   "proposal": { "cost_centre": "4711" },
//!   "assignees": ["ann@example.com"],
//!   "open_for": { "amount": 2, "unit": "days" },
//!   "data": { "invoice": 17 }
//! }
//! ```
//!
//! - `choices` cannot hold expressions: they are the ports of the node, and a
//!   workflow connects them before it runs.
//! - `fields` is a form that the person fills in; `proposal` is an object with
//!   what stands in it at first. A choice with `skip_form`, such as a refusal,
//!   leaves the form out. The form is fixed when the workflow is written, and
//!   the proposal can come from an expression: what does not fit is left out.
//! - `assignees` names the people who may answer, by user id (`usr_…`) or by
//!   e-mail address. Without it, everybody who may run workflows here can. An
//!   expression that gives an empty list fails the node, so that a lookup that
//!   finds nobody does not open the question to all.
//! - `details` is plain text and is shown as it is.
//! - `open_for` is required, because a question without an end is a run without
//!   one. The time limit of the run counts while the question is open.
//!
//! ## Output
//!
//! `{data, question_id, choice, values, comment, answered_by, answered_at}` on the port
//! of the choice; see [`nebula_action::question`]. `data` is the input `data`.
//!
//! ## What stands behind the question
//!
//! A node behind the question runs only if the answer leads there, whatever
//! else it is connected to. So a payment may take the invoice from a node
//! before the question: it is not made when the person declines, or when nobody
//! answers. If a node has to run in every case, connect every port to it
//! directly: a step in between can fail or go on elsewhere.
//!
//! - Two questions side by side that lead to one node need both approvals.
//!   Name both people in one question if either may answer.
//! - A question after the `no_answer` of another one may approve in its place.
//! - A run that goes past the question is not held: small sums need no answer.

use std::{fmt, sync::OnceLock, time::Duration};

use nebula_action::{
    ActionContext, ActionError, ActionOutput, ActionResult, StatelessAction,
    port::{DynamicPort, OutputPort, default_input_ports},
    port_key,
    question::{
        Assignee, MAX_CHOICE_LABEL_CHARS, MAX_QUESTION_ASSIGNEES, MAX_QUESTION_CHARS,
        MAX_QUESTION_CHOICES, MAX_QUESTION_DETAILS_BYTES, Question, QuestionChoice,
        RESERVED_QUESTION_PORTS,
    },
    result::WaitCondition,
};
use nebula_schema::{
    FormDesign, HasSchema, Predicate, Property, Rule, Schema, StringWidget, ValidSchema,
    ValidationReport, ValuePath, field_key,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::instrument;

use crate::actions::{datetime::DurationUnit, input_schema::admit_rule};

/// Longest time a question may stay open: 365 days.
pub const MAX_OPEN_FOR: Duration = Duration::from_hours(365 * 24);

/// The units that the form offers, each with the largest amount within
/// [`MAX_OPEN_FOR`].
const UNITS: [(&str, &str, u32); 4] = [
    ("minutes", "Minutes", 525_600),
    ("hours", "Hours", 8_760),
    ("days", "Days", 365),
    ("weeks", "Weeks", 52),
];

/// What names a person, as [`Assignee`] admits it: a user id, or a text with
/// one `@` and no space. Which account it is shows only when somebody answers.
const PERSON_PATTERN: &str = r"^\s*(usr_[0-9A-Za-z]{26}|[^\s@]+@[^\s@]+)\s*$";

/// The spelling of a port, as [`nebula_core::PortKey`] admits it.
const PORT_PATTERN: &str = "^[A-Za-z0-9]+([_-][A-Za-z0-9]+)*$";
/// Longest name of a port, as [`nebula_core::PortKey`] admits it.
const MAX_PORT_CHARS: usize = 64;

/// How long a question stays open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenFor {
    /// Number of units, at least 1.
    pub amount: u32,
    /// Unit of the time. The form offers minutes and longer ones.
    pub unit: DurationUnit,
}

impl OpenFor {
    fn duration(self) -> Result<Duration, ActionError> {
        let millis = u64::try_from(self.unit.millis_per_unit())
            .ok()
            .and_then(|unit| unit.checked_mul(u64::from(self.amount)));
        millis
            .map(Duration::from_millis)
            .filter(|time| !time.is_zero() && *time <= MAX_OPEN_FOR)
            .ok_or_else(|| {
                ActionError::fatal(
                    "core.ask: `open_for` must be longer than 0 and at most 365 days",
                )
            })
    }
}

/// Resolved input for `core.ask`.
///
/// `Debug` shows neither the texts nor the people.
#[derive(Clone, Serialize, Deserialize)]
pub struct AskInput {
    /// The question itself, in one or two sentences.
    pub question: String,
    /// What the person needs to know to answer. Plain text.
    #[serde(default)]
    pub details: Option<String>,
    /// What the person can choose from; every choice is a port.
    pub choices: Vec<QuestionChoice>,
    /// What the person fills in.
    #[serde(default)]
    pub fields: FormDesign,
    /// What stands in the form at first, by the names of the fields.
    #[serde(default)]
    pub proposal: Option<Value>,
    /// Who may answer, by user id or e-mail address. `None` is everybody who
    /// may run workflows here.
    #[serde(default)]
    pub assignees: Option<Vec<String>>,
    /// How long the question stays open.
    pub open_for: OpenFor,
    /// Payload for the nodes after the question.
    #[serde(default)]
    pub data: Option<Value>,
}

impl fmt::Debug for AskInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AskInput")
            .field("choices", &self.choices)
            .field("open_for", &self.open_for)
            .finish_non_exhaustive()
    }
}

impl HasSchema for AskInput {
    fn schema() -> Result<ValidSchema, ValidationReport> {
        static SCHEMA: OnceLock<Result<ValidSchema, ValidationReport>> = OnceLock::new();
        SCHEMA.get_or_init(build_ask_input_schema).clone()
    }
}

#[instrument(name = "core.ask.schema", skip_all, err)]
fn build_ask_input_schema() -> Result<ValidSchema, ValidationReport> {
    let free_port = admit_rule(
        Rule::one_of(RESERVED_QUESTION_PORTS)
            .and_then(Rule::not)
            .and_then(|rule| rule.with_message("this port has another meaning, take another name")),
    )?;
    let one_choice_per_port = admit_rule(Rule::unique_by("port"))?;
    let a_person = admit_rule(Rule::pattern(PERSON_PATTERN).and_then(|rule| {
        rule.with_message("a person is named by a user id (`usr_...`) or an e-mail address")
    }))?;

    let choice = Property::object(field_key!("item"))
        .property(
            Property::string(field_key!("label"))
                .label("Button")
                .description("What the person sees.")
                .max_length(MAX_CHOICE_LABEL_CHARS)
                .required(),
        )
        .property(
            Property::string(field_key!("port"))
                .label("Port")
                .description("Name of the output that the run takes with this choice.")
                .placeholder("approved")
                .pattern(PORT_PATTERN)?
                .max_length(MAX_PORT_CHARS)
                .with_rule(free_port)
                .required(),
        )
        .property(
            Property::boolean(field_key!("needs_comment"))
                .label("Ask why")
                .description("The person cannot take this choice without a comment."),
        )
        .property(
            Property::boolean(field_key!("skip_form"))
                .label("Without the form")
                .description("The person leaves the fields out with this choice."),
        );

    Schema::builder()
        .property(
            Property::string(field_key!("question"))
                .label("Question")
                .placeholder("Pay this invoice?")
                .max_length(MAX_QUESTION_CHARS)
                .required(),
        )
        .property(
            Property::string(field_key!("details"))
                .label("Details")
                .description("What the person needs to know to answer. Plain text, shown as it is.")
                .widget(StringWidget::Multiline)
                .max_bytes(MAX_QUESTION_DETAILS_BYTES),
        )
        .property(
            Property::list(field_key!("choices"))
                .label("Choices")
                .description("Every choice is an output of this node.")
                .item(choice)
                .max_items(items(MAX_QUESTION_CHOICES))
                .with_rule(one_choice_per_port)
                .default(json!([
                    {"port": "approved", "label": "Approve"},
                    {"port": "declined", "label": "Decline"}
                ]))
                .no_expression()
                .required(),
        )
        .property(
            FormDesign::property(field_key!("fields"))?
                .label("Fields")
                .description("What the person fills in. The workflow finds it in `values`."),
        )
        .property(
            Property::json(field_key!("proposal"))
                .label("Proposal")
                .description(
                    "What stands in the fields at first: an object with their names. A value \
                     that does not fit its field is left out.",
                ),
        )
        .property(
            Property::list(field_key!("assignees"))
                .label("Who answers")
                .description(
                    "User ids or e-mail addresses. Without them, everybody who may run \
                     workflows here can answer.",
                )
                .item(
                    Property::string(field_key!("item"))
                        .with_rule(a_person)
                        .required(),
                )
                .min_items(1)
                .max_items(items(MAX_QUESTION_ASSIGNEES)),
        )
        .property(
            Property::object(field_key!("open_for"))
                .label("Open for")
                .description(
                    "Without an answer the run then goes on along `no_answer`, and fails if \
                     nothing is connected there. At most 365 days.",
                )
                .property(
                    Property::integer(field_key!("amount"))
                        .label("Amount")
                        .min_int(1)
                        .max(u32::MAX)
                        .with_rule(at_most_a_year()?)
                        .required(),
                )
                .property(
                    UNITS
                        .iter()
                        .fold(
                            Property::select(field_key!("unit")).label("Unit"),
                            |field, (unit, label, _)| field.option(*unit, *label),
                        )
                        .required(),
                )
                .required(),
        )
        .property(
            Property::json(field_key!("data"))
                .label("Data")
                .description("For the nodes after the question, which take their input from it."),
        )
        .build()
}

/// The amount fits [`MAX_OPEN_FOR`] in the unit beside it.
fn at_most_a_year() -> Result<Rule, ValidationReport> {
    let open_for = ValuePath::root().push("open_for");
    let mut limits = Vec::with_capacity(UNITS.len());
    for (unit, _, limit) in UNITS {
        let other_unit = Predicate::Ne(open_for.push("unit"), unit.into());
        let fits = Predicate::Lte(open_for.push("amount"), limit.into());
        limits.push(admit_rule(Rule::any([
            admit_rule(Rule::predicate(other_unit))?,
            admit_rule(Rule::predicate(fits))?,
        ]))?);
    }
    admit_rule(
        Rule::all(limits)
            .and_then(|rule| rule.with_message("a question stays open for at most 365 days")),
    )
}

/// A limit on a list as the schema counts it.
const fn items(limit: usize) -> u32 {
    assert!(limit <= u32::MAX as usize, "a limit on items fits a u32");
    limit as u32
}

/// Asks a person and goes on along the port of the choice.
///
/// Keyed `core.ask`. The node waits for the answer in the engine; the action
/// itself only puts the question.
#[derive(Debug, Clone, Default)]
pub struct CoreAsk;

impl nebula_action::action::Action for CoreAsk {
    const KEY: &'static str = "core.ask";
    type Input = AskInput;
    type Output = Value;

    fn metadata() -> nebula_action::ActionMetadata {
        nebula_action::ActionMetadata::new(
            nebula_action::metadata_name!("Ask a person"),
            "Asks a person to choose, waits for the answer and goes on along the port of the choice",
        )
        .with_inputs(default_input_ports())
        .with_outputs(vec![
            OutputPort::Dynamic(DynamicPort {
                key: port_key!("choice"),
                source_field: "choices".into(),
                label_field: Some("port".into()),
                include_fallback: false,
            }),
            OutputPort::flow(port_key!("no_answer")),
        ])
        .as_gate()
        .with_version(nebula_action::MetadataVersion::new(1, 1, 0))
        .with_effect_contract(nebula_action::effect::ActionEffectContract::ReadOnly)
    }

    fn dependencies() -> &'static nebula_action::Dependencies {
        static DEPS: OnceLock<nebula_action::Dependencies> = OnceLock::new();
        DEPS.get_or_init(nebula_action::Dependencies::new)
    }
}

impl nebula_action::from_workflow_node::FromWorkflowNode for CoreAsk {
    type Error = ActionError;

    async fn from_workflow_node(
        _node: &nebula_workflow::NodeDefinition,
        _ctx: &dyn ActionContext,
    ) -> Result<Self, Self::Error> {
        Ok(CoreAsk)
    }
}

impl StatelessAction for CoreAsk {
    #[instrument(name = "core.ask", skip_all, fields(choices = input.choices.len()))]
    async fn execute(
        &self,
        input: AskInput,
        _ctx: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<Value>, ActionError> {
        let open_for = input.open_for.duration()?;
        let mut question = Question::new(input.question, input.choices);
        question.details = input.details;
        question = question.with_form(input.fields, &input.proposal.unwrap_or(Value::Null));
        question.assignees = input.assignees.map(people).transpose()?;
        question
            .check()
            .map_err(|error| ActionError::fatal(format!("core.ask: {error}")))?;

        Ok(ActionResult::Wait {
            condition: WaitCondition::Question(Box::new(question)),
            timeout: Some(open_for),
            partial_output: Some(ActionOutput::Value(input.data.unwrap_or(Value::Null))),
        })
    }
}

/// Read the names of the people who may answer.
///
/// The error says which name is wrong and not what it is: an address does not
/// belong in the error of a run.
fn people(names: Vec<String>) -> Result<Vec<Assignee>, ActionError> {
    names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            name.parse().map_err(|error| {
                ActionError::fatal(format!("core.ask: `assignees` {}: {error}", index + 1))
            })
        })
        .collect()
}

#[cfg(test)]
#[path = "ask_tests.rs"]
mod tests;
