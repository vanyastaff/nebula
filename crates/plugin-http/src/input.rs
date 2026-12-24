//! What `http.request` is asked to send.

use std::num::NonZeroU32;

use http::HeaderName;
use nebula_schema::{EnumSelect, Schema};
use nebula_sdk::integration::resource::http::{Method, Request};
use serde::Deserialize;
use serde_json::Value;
use url::form_urlencoded;

use nebula_resource::call::OperationError;

/// Attempts of a node that does not say.
const DEFAULT_ATTEMPTS: u32 = 3;

/// The request method.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, EnumSelect)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    /// Reads.
    #[default]
    #[property(display(label = "GET"))]
    Get,
    /// Writes; safe to repeat only with an idempotency key.
    #[property(display(label = "POST"))]
    Post,
    /// Replaces; safe to repeat.
    #[property(display(label = "PUT"))]
    Put,
    /// Changes; safe to repeat only with an idempotency key.
    #[property(display(label = "PATCH"))]
    Patch,
    /// Deletes; safe to repeat.
    #[property(display(label = "DELETE"))]
    Delete,
    /// Reads the headers only.
    #[property(display(label = "HEAD"))]
    Head,
    /// Asks what the resource allows.
    #[property(display(label = "OPTIONS"))]
    Options,
}

/// A name and its value: a query parameter, a header or a form field.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Schema)]
#[serde(deny_unknown_fields)]
pub struct Parameter {
    /// Its name.
    #[property(display(label = "Name"))]
    pub name: String,
    /// Its value.
    #[property(display(label = "Value"))]
    pub value: String,
}

/// The request body.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Schema)]
#[serde(tag = "mode", content = "value", rename_all = "snake_case")]
pub enum Body {
    /// No body.
    #[default]
    #[property(display(label = "None"))]
    None,
    /// JSON, sent as `application/json`.
    #[property(display(label = "JSON"))]
    Json {
        /// The document.
        #[property(display(label = "JSON"))]
        json: Value,
    },
    /// Form fields, sent as `application/x-www-form-urlencoded`.
    #[property(display(label = "Form"))]
    Form {
        /// The fields; a name may repeat.
        #[property(display(label = "Fields", widget = key_value))]
        fields: Vec<Parameter>,
    },
    /// Text as it is.
    #[property(display(label = "Text"))]
    Text {
        /// The text.
        #[property(display(label = "Text", widget = textarea))]
        text: String,
        /// Its `Content-Type`; `text/plain; charset=utf-8` when absent.
        #[property(display(label = "Content type", placeholder = "application/xml"))]
        content_type: Option<String>,
    },
}

/// Input of `http.request`. Only the path is required.
#[derive(Clone, Deserialize, Schema)]
#[serde(deny_unknown_fields)]
pub struct RequestInput {
    /// The method; `GET` when absent.
    #[property(display(label = "Method"), input(default = "GET"))]
    pub method: Option<HttpMethod>,
    /// Path below the resource's base URL, starting with `/`.
    #[property(display(
        label = "Path",
        placeholder = "/orders/42",
        description = "Starts with / and is added to the base URL of the resource."
    ))]
    pub path: String,
    /// Query parameters; a name may repeat.
    #[property(display(label = "Query", widget = key_value))]
    pub query: Option<Vec<Parameter>>,
    /// Headers. The credential header comes from the resource and cannot be
    /// set here.
    #[property(
        display(
            label = "Headers",
            widget = key_value,
            description = "The credential comes from the resource and cannot be set here."
        ),
        validate(unique_by(name))
    )]
    pub headers: Option<Vec<Parameter>>,
    /// The body.
    #[property(display(label = "Body"))]
    pub body: Option<Body>,
    /// Makes a `POST` or `PATCH` safe to repeat: the provider receives an
    /// `Idempotency-Key` made from it and absorbs a second request with it.
    #[property(display(
        label = "Idempotency key",
        placeholder = "order-42",
        description = "For POST and PATCH, when the API supports the Idempotency-Key header. The same text always gives the same key, in every run."
    ))]
    pub idempotency_key: Option<String>,
    /// Whether a refusal that a repeat would not change, such as `404` or
    /// `422`, is an answer. The node fails on it otherwise.
    #[property(
        display(
            label = "Return refusals",
            description = "Pass on an answer such as 404 or 422 instead of failing."
        ),
        input(default = false)
    )]
    pub accept_rejections: Option<bool>,
    /// Most attempts of one run of the node, 3 when absent. A request is repeated only when
    /// the first one was not sent, was throttled, or is safe to repeat.
    #[property(display(label = "Attempts"), input(default = 3), validate(range(1..=10)))]
    pub max_attempts: Option<u32>,
}

impl std::fmt::Debug for RequestInput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RequestInput")
            .field("method", &self.method)
            .field("max_attempts", &self.max_attempts)
            .finish_non_exhaustive()
    }
}

/// Whether the connection sets `name` itself: a value from a workflow could
/// send the request elsewhere, or have the provider read it as two.
pub(crate) fn framing_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "content-length"
            | "expect"
            | "host"
            | "keep-alive"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    ) || name.as_str().starts_with("proxy-")
}

fn invalid(detail: &'static str) -> OperationError {
    OperationError::new(nebula_resource::ErrorKind::Permanent, detail)
}

impl RequestInput {
    /// Completes `request`, made for the input's method and path.
    pub(crate) fn fill<M: Method>(
        &self,
        request: Request<M>,
    ) -> Result<Request<M>, OperationError> {
        let query: Vec<(&str, &str)> = pairs(self.query.as_deref()).collect();
        let request = self
            .body
            .as_ref()
            .unwrap_or(&Body::None)
            .put_into(request.query(&query))?;
        // After the body, so that a `Content-Type` of the workflow wins.
        let mut request =
            pairs(self.headers.as_deref()).try_fold(request, |request, (name, value)| {
                if name.parse().is_ok_and(|name| framing_header(&name)) {
                    return Err(invalid("a request header is set by the connection itself"));
                }
                request.header(name, value)
            })?;
        if self.accept_rejections == Some(true) {
            request = request.accept_rejections();
        }
        let attempts = NonZeroU32::new(self.max_attempts.unwrap_or(DEFAULT_ATTEMPTS))
            .ok_or_else(|| invalid("max_attempts must be positive"))?;
        Ok(request.max_attempts(attempts))
    }
}

fn pairs(parameters: Option<&[Parameter]>) -> impl Iterator<Item = (&str, &str)> {
    parameters
        .unwrap_or_default()
        .iter()
        .map(|parameter| (parameter.name.as_str(), parameter.value.as_str()))
}

impl Body {
    fn put_into<M: Method>(&self, request: Request<M>) -> Result<Request<M>, OperationError> {
        match self {
            Self::None => Ok(request),
            Self::Json { json } => request.json(json),
            Self::Form { fields } => {
                let form = form_urlencoded::Serializer::new(String::new())
                    .extend_pairs(pairs(Some(fields)))
                    .finish();
                request
                    .header("content-type", "application/x-www-form-urlencoded")
                    .map(|request| request.body(form))
            },
            Self::Text { text, content_type } => request
                .header(
                    "content-type",
                    content_type
                        .as_deref()
                        .unwrap_or("text/plain; charset=utf-8"),
                )
                .map(|request| request.body(text.clone())),
        }
    }
}
