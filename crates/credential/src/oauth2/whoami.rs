//! Whether a token still works, and whose account it is.

use std::fmt;

use serde_json::{Map, Value};

use crate::{
    AccountName, CredentialContext, OAuth2Token, TestFailureCode, TestResult,
    error::{CredentialError, ProviderErrorContext, ProviderErrorKind, SecretFreeMessage},
    runtime::{AccountRequest, OAuthResponse, OAuthServerEndpoint},
};

/// The request by which a service tells whose token it gets.
///
/// One request answers both questions a user has about a credential: whether it
/// still works, and whose account it is. It is the body of `test` of a
/// credential type:
///
/// ```
/// use nebula_credential::OAuth2Whoami;
///
/// const WHOAMI: OAuth2Whoami<'static> =
///     OAuth2Whoami::get("https://api.acme.example/me", "login");
/// # let _ = WHOAMI;
/// ```
///
/// Take a request that changes nothing at the service and that every token may
/// send, whatever its scopes. Otherwise a working token is reported as refused.
#[derive(Clone, Copy)]
pub struct OAuth2Whoami<'a> {
    url: &'a str,
    posts: bool,
    name_field: &'a str,
}

impl fmt::Debug for OAuth2Whoami<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OAuth2Whoami")
            .field("posts", &self.posts)
            .field("name_field", &self.name_field)
            .finish_non_exhaustive()
    }
}

impl<'a> OAuth2Whoami<'a> {
    /// `GET url`, whose JSON answer has the name in the field `name_field`.
    #[must_use]
    pub const fn get(url: &'a str, name_field: &'a str) -> Self {
        Self {
            url,
            posts: false,
            name_field,
        }
    }

    /// As [`get`](Self::get), with a `POST` that has no body.
    #[must_use]
    pub const fn post(url: &'a str, name_field: &'a str) -> Self {
        Self {
            url,
            posts: true,
            name_field,
        }
    }

    /// Ask the service about `token`.
    ///
    /// # Errors
    ///
    /// [`CredentialError`] when the answer does not say whether the token works:
    /// there was none, the service has a failure or gets too many requests.
    pub async fn test(
        self,
        token: &OAuth2Token,
        ctx: &CredentialContext,
    ) -> Result<TestResult, CredentialError> {
        let transport = ctx
            .acquisition_transport()
            .ok_or(CredentialError::AcquisitionTransportUnavailable)?;
        let endpoint = OAuthServerEndpoint::parse(self.url).map_err(|_| {
            undecided(
                ProviderErrorKind::Schema,
                "the address of the check is invalid",
            )
        })?;
        let request = AccountRequest::new(endpoint, self.posts, token.access_token().clone());
        let response = transport.ask_account(request).await.map_err(|_| {
            undecided(
                ProviderErrorKind::Network,
                "the provider did not answer the check",
            )
        })?;
        read_answer(&response, self.name_field)
    }
}

/// The verdict of one complete answer. Provider text does not leave this
/// function, except for the name.
fn read_answer(response: &OAuthResponse, name_field: &str) -> Result<TestResult, CredentialError> {
    let failed = |code| Ok(TestResult::Failed { code });
    let body = response.body().as_ref();
    match response.status() {
        200..300 => {},
        401 => return failed(TestFailureCode::AuthenticationRejected),
        // GitHub answers too many requests with this status as well.
        403 if !mentions_rate_limit(body) => return failed(TestFailureCode::PermissionDenied),
        403 | 429 => {
            return Err(undecided(
                ProviderErrorKind::RateLimit,
                "the provider gets too many requests to answer the check",
            ));
        },
        _ => return Err(no_answer_now()),
    }
    let answer: Map<String, Value> = serde_json::from_slice(body).map_err(|_| {
        undecided(
            ProviderErrorKind::Schema,
            "the answer to the check is not a JSON object",
        )
    })?;
    // Slack refuses with status 200.
    if answer.get("ok") == Some(&Value::Bool(false)) {
        let code = answer.get("error").and_then(Value::as_str);
        return code
            .and_then(slack_refusal)
            .map_or_else(|| Err(no_answer_now()), failed);
    }
    let account = answer
        .get(name_field)
        .and_then(Value::as_str)
        .and_then(AccountName::new);
    Ok(TestResult::Success { account })
}

fn mentions_rate_limit(body: &[u8]) -> bool {
    String::from_utf8_lossy(body)
        .to_ascii_lowercase()
        .contains("rate limit")
}

/// What an `error` of <https://docs.slack.dev/reference/methods/auth.test/> says
/// about the token, or nothing if it is about the request or the service.
fn slack_refusal(code: &str) -> Option<TestFailureCode> {
    Some(match code {
        "invalid_auth" | "not_authed" | "token_expired" | "token_revoked" => {
            TestFailureCode::AuthenticationRejected
        },
        "account_inactive" => TestFailureCode::AccountRestricted,
        "access_denied"
        | "enterprise_is_restricted"
        | "missing_scope"
        | "no_permission"
        | "not_allowed_token_type"
        | "team_access_not_granted" => TestFailureCode::PermissionDenied,
        _ => return None,
    })
}

fn no_answer_now() -> CredentialError {
    undecided(
        ProviderErrorKind::ServerError,
        "the provider cannot answer the check now",
    )
}

/// The check gave no verdict.
fn undecided(kind: ProviderErrorKind, message: &'static str) -> CredentialError {
    CredentialError::Provider(Box::new(ProviderErrorContext::new(
        kind,
        SecretFreeMessage::new(message),
    )))
}

#[cfg(test)]
#[path = "whoami_tests.rs"]
mod tests;
