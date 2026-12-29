//! Questions that waiting runs ask people: what the operator reads, fills in and
//! answers.

use crate::{theme, transport::FieldError};
use eframe::egui;
use nebula_api_contract::v1::{
    question::{
        AnswerQuestionRequest, ListQuestionsResponse, Question, QuestionChoice, QuestionStatus,
    },
    workflow::WorkflowResponse,
};
use serde::Deserialize;
use serde_json::{Map, Number, Value};

/// The open questions of a workspace, and the one that the operator looks at.
#[derive(Default)]
pub(crate) struct Questions {
    /// Whether the main area shows them.
    pub(crate) is_open: bool,
    /// Also those that wait for somebody else.
    for_everybody: bool,
    page: Option<ListQuestionsResponse>,
    opened: Option<Opened>,
}

/// What the operator wants to do.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Choice {
    List(ListRequest),
    Read(String),
    Answer(String, AnswerQuestionRequest),
    Close,
}

/// Which open questions to list.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct ListRequest {
    pub(crate) for_everybody: bool,
    pub(crate) cursor: Option<String>,
}

struct Opened {
    question: Question,
    form: Form,
    comment: String,
    /// What does not belong to a field of the form.
    errors: Vec<String>,
}

impl Questions {
    /// What to ask the server for the first page.
    pub(crate) fn first_page(&self) -> ListRequest {
        ListRequest {
            for_everybody: self.for_everybody,
            cursor: None,
        }
    }

    pub(crate) fn listed(&mut self, page: ListQuestionsResponse) {
        self.page = Some(page);
    }

    /// Show a question as the server has it. What was filled in stays while the
    /// question can still be answered.
    pub(crate) fn read(&mut self, question: Question) {
        self.is_open = true;
        let is_open = question.status == QuestionStatus::Open;
        if !is_open && let Some(page) = &mut self.page {
            page.items.retain(|listed| listed.id != question.id);
        }
        match &mut self.opened {
            Some(opened) if is_open && opened.question.id == question.id => {
                opened.question = question;
            },
            _ => self.opened = Some(Opened::new(question)),
        }
    }

    /// Say beside the fields why the server did not take the answer.
    pub(crate) fn refused(&mut self, errors: Vec<FieldError>) {
        let Some(opened) = &mut self.opened else {
            return;
        };
        opened.forget_errors();
        for error in errors {
            opened.place(error);
        }
    }

    /// `workflows` are those that the app knows by name.
    pub(crate) fn show(
        &mut self,
        ui: &mut egui::Ui,
        workflows: &[WorkflowResponse],
    ) -> Option<Choice> {
        let choice = match &mut self.opened {
            Some(opened) => opened.show(ui, workflows),
            None => self.show_list(ui, workflows),
        };
        if choice == Some(Choice::Close) {
            self.opened = None;
            // It may have been opened from a run, before any list was read.
            return self.page.is_none().then(|| Choice::List(self.first_page()));
        }
        choice
    }

    fn show_list(&mut self, ui: &mut egui::Ui, workflows: &[WorkflowResponse]) -> Option<Choice> {
        ui.heading("Questions");
        theme::caption(ui, "Runs that wait for the decision of a person.");
        let mut choice = None;
        ui.horizontal_wrapped(|ui| {
            let scope = ui.checkbox(&mut self.for_everybody, "Also those for other people");
            if ui.button("Refresh").clicked() || scope.changed() {
                choice = Some(Choice::List(self.first_page()));
            }
        });
        let Some(page) = &self.page else {
            return choice;
        };
        if page.items.is_empty() {
            ui.label("Nothing waits for an answer.");
        }
        for question in &page.items {
            ui.separator();
            ui.label(egui::RichText::new(&question.text).strong());
            theme::caption(ui, asked(question, workflows));
            let label = if question.can_answer {
                "Answer"
            } else {
                "Read"
            };
            let button = egui::Button::new(label);
            if ui
                .push_id(&question.id, |ui| ui.add(button))
                .inner
                .clicked()
            {
                choice = Some(Choice::Read(question.id.clone()));
            }
        }
        if let Some(cursor) = &page.next_cursor
            && ui.button("Older questions").clicked()
        {
            choice = Some(Choice::List(ListRequest {
                for_everybody: self.for_everybody,
                cursor: Some(cursor.clone()),
            }));
        }
        choice
    }
}

impl Opened {
    fn new(question: Question) -> Self {
        Self {
            form: Form::of(&question),
            question,
            comment: String::new(),
            errors: Vec::new(),
        }
    }

    fn forget_errors(&mut self) {
        self.errors.clear();
        for field in &mut self.form.fields {
            field.error = None;
        }
    }

    fn place(&mut self, error: FieldError) {
        let name = error.pointer.strip_prefix("/values/");
        let field = name.and_then(|name| {
            // The name of a field has nothing to escape.
            self.form.fields.iter_mut().find(|field| field.key == name)
        });
        match field {
            Some(field) if field.error.is_none() => field.error = Some(error.detail),
            Some(_) => {},
            None if error.pointer == "/comment" => {
                self.errors.push(format!("Comment: {}", error.detail));
            },
            None => self.errors.push(error.detail),
        }
    }

    /// The answer to send, or `None` after marking what cannot be read.
    fn answer(&mut self, choice: &QuestionChoice) -> Option<AnswerQuestionRequest> {
        self.forget_errors();
        let mut values = Map::new();
        if !choice.skip_form {
            for field in &mut self.form.fields {
                match field.value() {
                    Ok(Some(value)) => {
                        values.insert(field.key.clone(), value);
                    },
                    Ok(None) => {},
                    Err(error) => field.error = Some(error.into()),
                }
            }
        }
        let comment = self.comment.trim();
        if choice.needs_comment && comment.is_empty() {
            let label = &choice.label;
            self.errors
                .push(format!("\u{201c}{label}\u{201d} needs a comment."));
        }
        let has_errors =
            !self.errors.is_empty() || self.form.fields.iter().any(|it| it.error.is_some());
        (!has_errors).then(|| AnswerQuestionRequest {
            choice: choice.port.clone(),
            values: (!values.is_empty()).then_some(values),
            comment: (!comment.is_empty()).then(|| comment.to_owned()),
        })
    }

    fn show(&mut self, ui: &mut egui::Ui, workflows: &[WorkflowResponse]) -> Option<Choice> {
        let mut choice = None;
        ui.horizontal_wrapped(|ui| {
            if ui.button("All questions").clicked() {
                choice = Some(Choice::Close);
            }
            if ui.button("Refresh").clicked() {
                choice = Some(Choice::Read(self.question.id.clone()));
            }
        });
        // Plain text from outside: a label shows it as it is.
        ui.label(egui::RichText::new(&self.question.text).size(20.0).strong());
        theme::caption(ui, asked(&self.question, workflows));
        if let Some(details) = &self.question.details {
            ui.label(details);
        }
        ui.separator();
        if self.question.status != QuestionStatus::Open {
            for line in outcome(&self.question, &self.form) {
                ui.label(line);
            }
            return choice;
        }
        if !self.question.can_answer {
            ui.label(not_for_you(&self.question));
            return choice;
        }
        for field in &mut self.form.fields {
            field.show(ui);
        }
        ui.label("Comment");
        ui.add(
            egui::TextEdit::multiline(&mut self.comment)
                .id_salt("comment")
                .desired_rows(2)
                .desired_width(f32::INFINITY),
        );
        for error in &self.errors {
            ui.colored_label(theme::ERROR, error);
        }
        if self.form.is_unknown {
            ui.colored_label(
                theme::WARNING,
                "This app does not know a part of the form. Use a newer app or the HTTP API.",
            );
        }
        let mut chosen = None;
        ui.horizontal_wrapped(|ui| {
            for option in &self.question.choices {
                let can_send = option.skip_form || !self.form.is_unknown;
                let button = ui.add_enabled(can_send, egui::Button::new(&option.label));
                if button.clicked() {
                    chosen = Some(option.clone());
                }
            }
        });
        theme::caption(ui, "The run goes on at once. An answer cannot be changed.");
        if let Some(chosen) = chosen
            && let Some(answer) = self.answer(&chosen)
        {
            choice = Some(Choice::Answer(self.question.id.clone(), answer));
        }
        choice
    }
}

/// Where a question comes from, and how long it waits.
fn asked(question: &Question, workflows: &[WorkflowResponse]) -> String {
    let workflow = workflows.iter().find(|it| it.id == question.workflow_id);
    let workflow = workflow.map_or_else(String::new, |it| format!("{} \u{2022} ", it.name));
    let until = question.expires_at.as_deref().map(time);
    let until = until.map_or_else(String::new, |until| format!(" \u{2022} open until {until}"));
    format!(
        "{workflow}node {} \u{2022} asked {}{until}",
        question.node_key,
        time(&question.asked_at)
    )
}

/// `2026-12-24T09:30:00Z` as a person reads it.
fn time(at: &str) -> String {
    let minutes = at.get(..16).unwrap_or(at).replace('T', " ");
    format!("{minutes} UTC")
}

fn not_for_you(question: &Question) -> String {
    match &question.assignees {
        Some(people) => format!("This question is for {}.", people.join(", ")),
        None => "Your role in this workspace does not allow you to answer.".into(),
    }
}

/// What became of a question that takes no answer any more.
fn outcome(question: &Question, form: &Form) -> Vec<String> {
    let Some(answer) = &question.answer else {
        let line = match question.status {
            QuestionStatus::Expired => "Nobody answered in time.",
            QuestionStatus::Closed => "The run ended before somebody answered.",
            _ => "This question takes no answer any more.",
        };
        return vec![line.into()];
    };
    let chosen = question.choices.iter().find(|it| it.port == answer.choice);
    let who = answer.email.as_deref().unwrap_or(&answer.user_id);
    let mut lines = vec![format!(
        "Answered by {who}: {}",
        chosen.map_or(answer.choice.as_str(), |it| it.label.as_str())
    )];
    for field in &form.fields {
        let value = answer.values.as_ref().and_then(|it| it.get(&field.key));
        let shown = match (value, &field.entry) {
            (None | Some(Value::Null), _) => continue,
            (Some(value), Entry::Option(_, options)) => options
                .iter()
                .find(|option| option.value == *value)
                .map_or_else(|| value.to_string(), |option| option.label.clone()),
            (Some(Value::String(text)), _) => text.clone(),
            (Some(Value::Bool(is_set)), _) => if *is_set { "Yes" } else { "No" }.into(),
            (Some(other), _) => other.to_string(),
        };
        lines.push(format!("{}: {shown}", field.label));
    }
    lines.extend(answer.comment.iter().map(|it| format!("Comment: {it}")));
    lines
}

/// The form of a question while a person fills it in.
#[derive(Default)]
struct Form {
    fields: Vec<Field>,
    /// The server asks for something that this app cannot show.
    is_unknown: bool,
}

struct Field {
    key: String,
    label: String,
    is_required: bool,
    help: Option<String>,
    /// How to write a text that has a format.
    example: Option<&'static str>,
    entry: Entry,
    error: Option<String>,
}

#[derive(Clone, PartialEq)]
enum Entry {
    Text { text: String, is_long: bool },
    Number(String),
    Flag(Option<bool>),
    Option(Option<usize>, Vec<WireOption>),
}

impl Form {
    fn of(question: &Question) -> Self {
        let Some(form) = &question.form else {
            return Self {
                is_unknown: question.has_form,
                ..Self::default()
            };
        };
        let Ok(form) = WireForm::deserialize(form) else {
            return Self {
                is_unknown: true,
                ..Self::default()
            };
        };
        let mut read = Self::default();
        for field in form.root.fields {
            let proposal = question.proposal.as_ref().and_then(|it| it.get(&field.key));
            match Entry::new(field.input, proposal) {
                Some(entry) => read.fields.push(Field {
                    key: field.key,
                    label: field.label,
                    is_required: field.required == "always",
                    example: match field.constraints.format.as_deref() {
                        Some("date") => Some("A date such as 2026-12-31."),
                        Some("decimal") => Some("A number such as 12.50."),
                        _ => None,
                    },
                    help: field.description,
                    entry,
                    error: None,
                }),
                None => read.is_unknown = true,
            }
        }
        read
    }
}

impl Entry {
    fn new(input: WireInput, proposal: Option<&Value>) -> Option<Self> {
        let text = || match proposal {
            Some(Value::String(text)) => text.clone(),
            Some(value @ Value::Number(_)) => value.to_string(),
            _ => String::new(),
        };
        Some(match input {
            WireInput::String { widget } => Self::Text {
                text: text(),
                is_long: widget == "multiline",
            },
            WireInput::Number {} => Self::Number(text()),
            WireInput::Boolean {} => Self::Flag(proposal.and_then(Value::as_bool)),
            WireInput::Select {
                options,
                multiple: false,
            } => {
                let chosen = options.iter().position(|it| Some(&it.value) == proposal);
                Self::Option(chosen, options)
            },
            _ => return None,
        })
    }
}

impl Field {
    /// What to send. The server checks everything else.
    fn value(&self) -> Result<Option<Value>, &'static str> {
        Ok(match &self.entry {
            Entry::Text { text, .. } if text.trim().is_empty() => None,
            Entry::Text {
                text,
                is_long: true,
            } => Some(text.clone().into()),
            Entry::Text { text, .. } => Some(text.trim().into()),
            Entry::Number(text) if text.trim().is_empty() => None,
            Entry::Number(text) => {
                let number: Number = text
                    .trim()
                    .parse()
                    .map_err(|_| "Enter a number, with a point before the fraction.")?;
                Some(number.into())
            },
            Entry::Flag(flag) => flag.map(Value::Bool),
            Entry::Option(chosen, options) => chosen
                .and_then(|index| options.get(index))
                .map(|option| option.value.clone()),
        })
    }

    fn show(&mut self, ui: &mut egui::Ui) {
        let mark = if self.is_required { " *" } else { "" };
        let label = ui.label(format!("{}{mark}", self.label));
        let key = &self.key;
        let before = self.entry.clone();
        match &mut self.entry {
            Entry::Text {
                text,
                is_long: true,
            } => {
                let field = egui::TextEdit::multiline(text)
                    .id_salt(key)
                    .desired_rows(3)
                    .desired_width(f32::INFINITY);
                ui.add(field).labelled_by(label.id);
            },
            Entry::Text { text, .. } | Entry::Number(text) => {
                ui.add(theme::field(text).id_salt(key))
                    .labelled_by(label.id);
            },
            Entry::Flag(flag) => {
                ui.horizontal(|ui| {
                    ui.push_id(key, |ui| {
                        ui.radio_value(flag, Some(true), "Yes");
                        ui.radio_value(flag, Some(false), "No");
                    });
                });
            },
            Entry::Option(chosen, options) => {
                let shown = chosen.and_then(|index| options.get(index));
                let shown = shown.map_or("Choose\u{2026}", |option| option.label.as_str());
                egui::ComboBox::from_id_salt(key)
                    .selected_text(shown)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(chosen, None, "Not chosen");
                        for (index, option) in options.iter().enumerate() {
                            ui.selectable_value(chosen, Some(index), &option.label);
                        }
                    });
            },
        }
        if self.entry != before {
            // The server has not seen this value yet.
            self.error = None;
        }
        for hint in self.help.as_deref().into_iter().chain(self.example) {
            theme::caption(ui, hint);
        }
        if let Some(error) = &self.error {
            ui.colored_label(theme::ERROR, error);
        }
    }
}

/// The part of the form format of the server that a question uses.
#[derive(Deserialize)]
struct WireForm {
    root: WireRoot,
}

#[derive(Deserialize)]
struct WireRoot {
    fields: Vec<WireField>,
}

#[derive(Deserialize)]
struct WireField {
    key: String,
    label: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    required: Value,
    #[serde(default)]
    constraints: WireConstraints,
    input: WireInput,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireInput {
    String {
        #[serde(default)]
        widget: String,
    },
    Number {},
    Boolean {},
    Select {
        options: Vec<WireOption>,
        #[serde(default)]
        multiple: bool,
    },
    #[serde(other)]
    Other,
}

#[derive(Default, Deserialize)]
struct WireConstraints {
    #[serde(default)]
    format: Option<String>,
}

#[derive(Clone, PartialEq, Deserialize)]
struct WireOption {
    value: Value,
    label: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn wire() -> Value {
        let field = |key: &str, input: Value| {
            json!({
                "key": key, "label": key.to_uppercase(), "visible": "always",
                "required": if key == "sum" { "always" } else { "never" },
                "expression": "forbidden", "input": input
            })
        };
        json!({
            "id": "qst_1", "execution_id": "exe_1", "workflow_id": "wf_1", "node_key": "ask",
            "text": "Pay ACME?", "status": "open", "can_answer": true, "has_form": true,
            "asked_at": "2026-12-24T09:30:00.000000Z", "expires_at": "2026-12-25T09:30:00Z",
            "choices": [
                {"port": "approved", "label": "Pay", "needs_comment": false, "skip_form": false},
                {"port": "declined", "label": "Decline", "needs_comment": true, "skip_form": true}
            ],
            "proposal": {"sum": "12.50", "copies": 2, "team": "b"},
            "form": {"version": 2, "root": {"kind": "fields", "fields": [
                field("sum", json!({"type": "string", "hint": "text", "widget": "plain"})),
                field("note", json!({"type": "string", "hint": "text", "widget": "multiline"})),
                field("copies", json!({"type": "number", "integer": true, "widget": "plain"})),
                field("urgent", json!({"type": "boolean", "widget": "toggle"})),
                field("team", json!({
                    "type": "select", "multiple": false, "allow_custom": false,
                    "searchable": false, "widget": "dropdown",
                    "options": [{"value": "a", "label": "A"}, {"value": "b", "label": "B"}]
                }))
            ]}}
        })
    }

    fn question(change: impl FnOnce(&mut Value)) -> Question {
        let mut question = wire();
        change(&mut question);
        serde_json::from_value(question).unwrap()
    }

    fn sent(opened: &mut Opened, choice: usize) -> Option<Value> {
        let choice = opened.question.choices[choice].clone();
        let answer = opened.answer(&choice)?;
        Some(serde_json::to_value(answer).unwrap())
    }

    #[test]
    fn the_answer_has_what_the_person_filled_in() {
        let mut opened = Opened::new(question(|_| {}));
        let labels: Vec<_> = opened.form.fields.iter().map(|it| &*it.label).collect();
        assert_eq!(labels, ["SUM", "NOTE", "COPIES", "URGENT", "TEAM"]);
        assert!(opened.form.fields[0].is_required && !opened.form.fields[1].is_required);
        assert_eq!(
            sent(&mut opened, 0),
            Some(json!({
                "choice": "approved",
                "values": {"sum": "12.50", "copies": 2, "team": "b"}
            }))
        );
        opened.form.fields[0].entry = Entry::Text {
            text: "  ".into(),
            is_long: false,
        };
        opened.form.fields[3].entry = Entry::Flag(Some(false));
        opened.comment = " fine ".into();
        assert_eq!(
            sent(&mut opened, 0),
            Some(json!({
                "choice": "approved", "comment": "fine",
                "values": {"copies": 2, "urgent": false, "team": "b"}
            }))
        );
    }

    #[test]
    fn a_choice_without_the_form_sends_no_values() {
        let mut opened = Opened::new(question(|_| {}));
        assert_eq!(sent(&mut opened, 1), None);
        assert_eq!(opened.errors, ["\u{201c}Decline\u{201d} needs a comment."]);
        opened.comment = "Not ours".into();
        opened.form.fields[2].entry = Entry::Number("many".into());
        assert_eq!(
            sent(&mut opened, 1),
            Some(json!({"choice": "declined", "comment": "Not ours"}))
        );
        assert_eq!(sent(&mut opened, 0), None);
        assert!(opened.form.fields[2].error.is_some());
    }

    #[test]
    fn a_refusal_stands_beside_its_field_and_keeps_the_input() {
        let mut questions = Questions::default();
        questions.read(question(|_| {}));
        let error = |pointer: &str, detail: &str| FieldError {
            pointer: pointer.into(),
            detail: detail.into(),
        };
        questions.refused(vec![
            error("/values/sum", "Invalid format"),
            error("/values/gone", "the form has no such field"),
            error("/comment", "too long"),
        ]);
        let opened = questions.opened.as_mut().unwrap();
        assert_eq!(
            opened.form.fields[0].error.as_deref(),
            Some("Invalid format")
        );
        assert_eq!(
            opened.errors,
            ["the form has no such field", "Comment: too long"]
        );
        opened.comment = "kept".into();
        questions.read(question(|_| {}));
        assert_eq!(questions.opened.as_ref().unwrap().comment, "kept");
    }

    #[test]
    fn an_answered_question_leaves_the_list_and_says_who_answered() {
        let mut questions = Questions::default();
        let list = json!({"items": [wire()], "has_more": false});
        questions.listed(serde_json::from_value(list).unwrap());
        questions.read(question(|it| {
            it["status"] = json!("answered");
            it["can_answer"] = json!(false);
            it["answer"] = json!({
                "choice": "approved", "user_id": "usr_1", "email": "ann@example.com",
                "via": "session", "comment": "ok",
                "values": {"sum": "12.50", "note": null, "urgent": true, "team": "b"}
            });
        }));
        assert!(questions.page.as_ref().unwrap().items.is_empty());
        let opened = questions.opened.as_ref().unwrap();
        assert_eq!(
            outcome(&opened.question, &opened.form),
            [
                "Answered by ann@example.com: Pay",
                "SUM: 12.50",
                "URGENT: Yes",
                "TEAM: B",
                "Comment: ok"
            ]
        );
        let expired = question(|it| it["status"] = json!("expired"));
        assert_eq!(
            outcome(&expired, &Form::default()),
            ["Nobody answered in time."]
        );
    }

    /// A newer server can ask for something that this app cannot show. The form
    /// must not be sent without it.
    #[test]
    fn an_unknown_field_is_noticed() {
        let unknown = question(|it| {
            it["form"]["root"]["fields"][1]["input"] = json!({"type": "signature"});
        });
        let form = Form::of(&unknown);
        assert!(form.is_unknown);
        assert_eq!(form.fields.len(), 4);
        for form in [json!({"root": {"kind": "any"}}), json!(null)] {
            assert!(Form::of(&question(|it| it["form"] = form)).is_unknown);
        }
        let without = question(|it| {
            it["has_form"] = json!(false);
            it["form"] = json!(null);
        });
        assert!(!Form::of(&without).is_unknown);
    }

    #[test]
    fn a_question_says_how_long_it_waits_and_whom_it_is_for() {
        let workflow = json!({"id": "wf_1", "name": "Payments", "created_at": 0, "updated_at": 0});
        let workflows = [serde_json::from_value(workflow).unwrap()];
        assert_eq!(
            asked(&question(|_| {}), &workflows),
            "Payments \u{2022} node ask \u{2022} asked 2026-12-24 09:30 UTC \u{2022} open until 2026-12-25 09:30 UTC"
        );
        let named = question(|it| it["assignees"] = json!(["ann@example.com"]));
        assert_eq!(not_for_you(&named), "This question is for ann@example.com.");
    }
}
