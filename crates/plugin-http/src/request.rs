//! `http.request`: sends one request to an [`Api`].

use nebula_action::{
    Action, ActionContext, ActionError, ActionResult, StatelessAction, ValidationReason,
};
use nebula_resource::call::{OperationError, ResourceHandle};
use nebula_sdk::integration::resource::http::{Method, Request, Response};

use crate::{
    answer::Answer,
    api::Api,
    input::{HttpMethod, RequestInput},
};

/// `http.request`: sends one request and returns the provider's answer.
///
/// A `2xx` or `3xx` is an answer; redirects are not followed. A `4xx` fails the
/// node unless [`RequestInput::accept_rejections`] is set, and a `5xx` always
/// does. A `401` also has the credential renewed, where that is possible, and the
/// error then says that a retry policy may repeat the node, whatever its method.
/// Whether another failed request is repeated follows from its method: a `POST`
/// or `PATCH` that may have arrived is not, unless it has an idempotency key.
#[derive(Action)]
#[action(
    key = "http.request",
    name = "HTTP request",
    description = "Sends a request to an HTTP API and returns its answer",
    input = RequestInput,
    output = Answer
)]
pub struct SendRequest {
    #[resource]
    api: ResourceHandle<Api>,
}

impl std::fmt::Debug for SendRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SendRequest")
            .finish_non_exhaustive()
    }
}

impl SendRequest {
    async fn send<M: Method>(
        &self,
        request: Result<Request<M>, OperationError>,
        input: &RequestInput,
    ) -> Result<Response, OperationError> {
        self.api.submit(input.fill(request?)?).await
    }
}

impl StatelessAction for SendRequest {
    async fn execute(
        &self,
        input: RequestInput,
        _context: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<Answer>, ActionError> {
        let path = input.path.as_str();
        let response = match (
            input.method.unwrap_or_default(),
            input.idempotency_key.as_deref(),
        ) {
            (HttpMethod::Post, Some(key)) => {
                let request = Request::post(path).map(|request| request.idempotency_key(key));
                self.send(request, &input).await
            },
            (HttpMethod::Patch, Some(key)) => {
                let request = Request::patch(path).map(|request| request.idempotency_key(key));
                self.send(request, &input).await
            },
            (_, Some(_)) => {
                return Err(ActionError::validation(
                    "idempotency_key",
                    ValidationReason::WrongType,
                    Some(
                        "an idempotency key is for POST and PATCH; the other methods are safe to repeat without one",
                    ),
                ));
            },
            (HttpMethod::Get, None) => self.send(Request::get(path), &input).await,
            (HttpMethod::Head, None) => self.send(Request::head(path), &input).await,
            (HttpMethod::Options, None) => self.send(Request::options(path), &input).await,
            (HttpMethod::Post, None) => self.send(Request::post(path), &input).await,
            (HttpMethod::Put, None) => self.send(Request::put(path), &input).await,
            (HttpMethod::Patch, None) => self.send(Request::patch(path), &input).await,
            (HttpMethod::Delete, None) => self.send(Request::delete(path), &input).await,
        }?;
        Ok(ActionResult::success(Answer::from(response)))
    }
}
