//! The two interfaces: what is sent, and what an answer says.

use std::fmt;

use http::StatusCode;
use nebula_resource::{ErrorKind, call::OperationError};
use nebula_sdk::integration::resource::http::{Post, Request, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    form::json_schema,
    input::Usage,
    model::{ModelApi, Settings},
    question::{Question, Speaker},
};

/// The version of the Anthropic interface that this plugin speaks.
const ANTHROPIC_VERSION: &str = "2026-10-21";
/// The name the OpenAI interface wants a schema to have.
const SCHEMA_NAME: &str = "answer";

/// Refusals of the request itself: a repeat gets the same one. Their body names
/// the reason, which goes to the log.
const REFUSALS: [(StatusCode, &str); 5] = [
    (
        StatusCode::BAD_REQUEST,
        "400: the service does not take the request; check the model's limit of tokens, and turn structured output off if the model has none",
    ),
    (
        StatusCode::FORBIDDEN,
        "403: the credential may not use this model",
    ),
    (
        StatusCode::NOT_FOUND,
        "404: the service knows no such model; check its name and the base URL",
    ),
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        "413: the question is too large for the service",
    ),
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        "422: the service does not take the request; check the interface, and turn structured output off if the model has none",
    ),
];
/// Longest name of a reason that is logged.
const MAX_REASON_BYTES: usize = 64;

/// What the model said. An execution journal records it.
///
/// `Debug` does not show the text.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Reply {
    /// `None`: the service could not keep the answer to the schema. Asking again
    /// can work.
    pub(crate) text: Option<String>,
    pub(crate) usage: Usage,
}

impl fmt::Debug for Reply {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Reply")
            .field("usage", &self.usage)
            .finish_non_exhaustive()
    }
}

/// `question` for the service of `settings`.
pub(crate) fn request(
    settings: &Settings,
    question: &Question,
) -> Result<Request<Post>, OperationError> {
    let turns = question.turns.iter().map(|turn| {
        let role = match turn.speaker {
            Speaker::Workflow => "user",
            Speaker::Model => "assistant",
        };
        json!({"role": role, "content": turn.text})
    });
    let schema = json_schema(&question.form);
    let mut system = question.system.clone();
    if !settings.structured_output {
        system.push_str("\n\nThe JSON schema of the object:\n");
        system.push_str(&schema.to_string());
    }
    let request = match settings.api {
        ModelApi::AnthropicMessages => {
            let mut body = json!({
                "model": settings.model,
                "max_tokens": settings.max_output_tokens,
                "system": system,
                "messages": turns.collect::<Vec<_>>(),
            });
            if settings.structured_output {
                body["output_config"] = json!({
                    "format": {"type": "json_schema", "schema": schema},
                });
            }
            Request::post("/v1/messages")?
                .header("anthropic-version", ANTHROPIC_VERSION)?
                .json(&body)?
        },
        ModelApi::OpenaiChat => {
            let first = json!({"role": "system", "content": system});
            let mut body = json!({
                "model": settings.model,
                "max_completion_tokens": settings.max_output_tokens,
                "messages": std::iter::once(first).chain(turns).collect::<Vec<_>>(),
            });
            if settings.structured_output {
                body["response_format"] = json!({
                    "type": "json_schema",
                    "json_schema": {
                        "name": SCHEMA_NAME,
                        "strict": true,
                        "schema": schema,
                    },
                });
            }
            Request::post("/chat/completions")?.json(&body)?
        },
    };
    Ok(REFUSALS.into_iter().fold(request, |request, (status, _)| {
        request.accept_status(status)
    }))
}

/// What the service said.
///
/// # Errors
///
/// A permanent one if there is no answer to use and asking again would not
/// change that.
pub(crate) fn reply(api: ModelApi, response: &Response) -> Result<Reply, OperationError> {
    let status = response.status();
    if let Some((_, detail)) = REFUSALS.iter().find(|(refusal, _)| *refusal == status) {
        let body = response.json::<Value>().unwrap_or_default();
        tracing::warn!(
            status = status.as_u16(),
            reason = reason(&body),
            "the service of a model refused a request"
        );
        return Err(no_answer(detail));
    }
    let body = response.json::<Value>().map_err(|_| unreadable())?;
    match api {
        ModelApi::AnthropicMessages => anthropic(body),
        ModelApi::OpenaiChat => openai(body),
    }
}

/// The run shows `detail`: only such a text of a failed node reaches it.
pub(crate) fn no_answer(detail: &'static str) -> OperationError {
    OperationError::new(ErrorKind::Permanent, detail)
}

fn unreadable() -> OperationError {
    no_answer(
        "the answer is not one of the configured interface; check the interface and the base URL",
    )
}

fn cut_off() -> OperationError {
    no_answer("the answer does not fit into `max_output_tokens` of the model")
}

fn declined() -> OperationError {
    no_answer("the model declined to answer")
}

/// The name of an error, never its message: that may quote the request.
fn reason(body: &Value) -> Option<&str> {
    let error = &body["error"];
    [&error["code"], &error["type"]]
        .into_iter()
        .filter_map(Value::as_str)
        .find(|name| {
            (1..=MAX_REASON_BYTES).contains(&name.len())
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        })
}

#[derive(Deserialize)]
struct AnthropicMessage {
    content: Vec<AnthropicBlock>,
    stop_reason: Option<String>,
    #[serde(default)]
    usage: AnthropicUsage,
}

#[derive(Deserialize)]
struct AnthropicBlock {
    #[serde(rename = "type")]
    kind: String,
    text: Option<String>,
}

#[derive(Default, Deserialize)]
struct AnthropicUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
}

fn anthropic(body: Value) -> Result<Reply, OperationError> {
    let message: AnthropicMessage = serde_json::from_value(body).map_err(|_| unreadable())?;
    let off_schema = match message.stop_reason.as_deref() {
        Some("max_tokens" | "model_context_window_exceeded") => return Err(cut_off()),
        Some("refusal") => return Err(declined()),
        ending => ending == Some("schema_enforcement_failed"),
    };
    // Blocks before the last one are thinking, or what the model said on the way.
    let text = message
        .content
        .into_iter()
        .rev()
        .find(|block| block.kind == "text")
        .and_then(|block| block.text);
    Ok(Reply {
        text: (!off_schema).then(|| text.unwrap_or_default()),
        usage: Usage {
            input_tokens: message.usage.input_tokens,
            output_tokens: message.usage.output_tokens,
        },
    })
}

#[derive(Deserialize)]
struct OpenaiCompletion {
    choices: Vec<OpenaiChoice>,
    #[serde(default)]
    usage: Option<OpenaiUsage>,
}

#[derive(Deserialize)]
struct OpenaiChoice {
    message: OpenaiMessage,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct OpenaiMessage {
    content: Option<String>,
    refusal: Option<String>,
}

#[derive(Default, Deserialize)]
struct OpenaiUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
}

fn openai(body: Value) -> Result<Reply, OperationError> {
    let completion: OpenaiCompletion = serde_json::from_value(body).map_err(|_| unreadable())?;
    let choice = completion
        .choices
        .into_iter()
        .next()
        .ok_or_else(unreadable)?;
    let refusal = choice.message.refusal.unwrap_or_default();
    match choice.finish_reason.as_deref() {
        _ if !refusal.is_empty() => return Err(declined()),
        Some("content_filter") => return Err(declined()),
        Some("length") => return Err(cut_off()),
        _ => {},
    }
    let usage = completion.usage.unwrap_or_default();
    Ok(Reply {
        text: Some(choice.message.content.unwrap_or_default()),
        usage: Usage {
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
        },
    })
}
