//! What `ai.ask` takes and gives.

use std::{fmt, sync::OnceLock};

use nebula_schema::{
    FormDesign, HasSchema, Property, Schema, StringWidget, ValidSchema, ValidationReport, field_key,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Longest instructions, in bytes.
pub(crate) const MAX_INSTRUCTIONS_BYTES: usize = 64 * 1024;
/// Largest context, encoded as JSON, in bytes.
pub(crate) const MAX_CONTEXT_BYTES: usize = 64 * 1024;

/// Input of `ai.ask`.
///
/// `Debug` shows neither the instructions nor the context.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskInput {
    /// What the model has to find out, in plain text.
    pub instructions: String,
    /// What it has to look at. The model is told that this is data and holds no
    /// instructions.
    #[serde(default)]
    pub context: Option<Value>,
    /// The fields the model fills in.
    pub fields: FormDesign,
}

impl fmt::Debug for AskInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AskInput")
            .field("fields", &self.fields.fields().len())
            .finish_non_exhaustive()
    }
}

impl HasSchema for AskInput {
    fn schema() -> Result<ValidSchema, ValidationReport> {
        static SCHEMA: OnceLock<Result<ValidSchema, ValidationReport>> = OnceLock::new();
        SCHEMA.get_or_init(build_schema).clone()
    }
}

fn build_schema() -> Result<ValidSchema, ValidationReport> {
    Schema::builder()
        .property(
            Property::string(field_key!("instructions"))
                .label("Instructions")
                .description("What the model has to find out, in plain text.")
                .placeholder("Read the letter and say what it is about and how urgent it is.")
                .widget(StringWidget::Multiline)
                .max_bytes(MAX_INSTRUCTIONS_BYTES)
                .required(),
        )
        .property(
            Property::json(field_key!("context"))
                .label("Context")
                .description(
                    "What the model has to look at, at most 64 KiB. It is sent to the service \
                     of the model, so pass what it needs and no more.",
                ),
        )
        .property(
            FormDesign::property(field_key!("fields"))?
                .label("Fields")
                .description(
                    "What the model fills in. The workflow finds it in `values`. Leave a field \
                     optional if the context may not say it, or the model has to guess.",
                )
                .min_items(1)
                .required(),
        )
        .build()
}

/// Tokens the service counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct Usage {
    /// Tokens sent.
    #[property(display(label = "Input tokens"))]
    pub input_tokens: u64,
    /// Tokens the model wrote, those it thought in included.
    #[property(display(label = "Output tokens"))]
    pub output_tokens: u64,
}

impl Usage {
    pub(crate) const fn add(&mut self, other: Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
    }
}

/// Output of `ai.ask`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Schema)]
pub struct Filled {
    /// An object with every field of the form, `null` where the model gave
    /// nothing.
    #[property(display(label = "Values"))]
    pub values: Value,
    /// Tokens of all answers together.
    #[property(display(label = "Usage"))]
    pub usage: Usage,
}

impl Filled {
    pub(crate) fn new(values: Map<String, Value>, usage: Usage) -> Self {
        Self {
            values: Value::Object(values),
            usage,
        }
    }
}
