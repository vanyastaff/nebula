//! Whether an answer fits the fields.

use nebula_schema::{FormDesign, ValidationReport};
use serde_json::{Map, Value};

use crate::wire::Reply;

/// Most errors of one answer that the model is told.
const MAX_TOLD_ERRORS: usize = 20;

/// Why an answer cannot be used.
pub(crate) struct Problem {
    /// What the model is told about it.
    pub(crate) told: String,
    /// The kinds of errors, for the log. Not where they are: a field that the
    /// form does not have is a word of the model.
    kinds: Vec<String>,
}

impl Problem {
    fn new(told: impl Into<String>, kind: &str) -> Self {
        Self {
            told: told.into(),
            kinds: vec![kind.to_owned()],
        }
    }

    pub(crate) fn log(&self) {
        tracing::warn!(kinds = ?self.kinds, "the answer of a model does not fit the fields");
    }
}

/// The values of `reply`, with every field of `form`.
pub(crate) fn check(form: &FormDesign, reply: &Reply) -> Result<Map<String, Value>, Problem> {
    let Some(text) = &reply.text else {
        return Err(Problem::new(
            "The answer does not have the fields that were asked for.",
            "off_schema",
        ));
    };
    let Ok(answer) = serde_json::from_str::<Value>(without_fence(text)) else {
        return Err(Problem::new(
            "The answer is not JSON. Answer with the JSON object alone.",
            "not_json",
        ));
    };
    form.read(answer).map_err(|report| misfit(&report))
}

fn misfit(report: &ValidationReport) -> Problem {
    let errors = || report.errors().take(MAX_TOLD_ERRORS);
    let lines: Vec<String> = errors()
        .map(|error| format!("- {}: {}", error.path().as_str(), error.message()))
        .collect();
    Problem {
        told: format!(
            "The answer does not fit the form:\n{}\nAnswer again with the whole JSON object.",
            lines.join("\n")
        ),
        kinds: errors().map(|error| error.code().to_owned()).collect(),
    }
}

/// `text` without the Markdown fence some models put around JSON.
fn without_fence(text: &str) -> &str {
    let text = text.trim();
    text.strip_prefix("```")
        .and_then(|rest| rest.strip_suffix("```"))
        .map_or(text, |inside| {
            inside.strip_prefix("json").unwrap_or(inside).trim()
        })
}
