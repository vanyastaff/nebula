//! Renewal of issued tokens.

use std::time::Duration;

use nebula_core::Context as _;

use super::{
    OAuth2State, Renewal,
    answer::{Refusal, TokenAnswer, read_token_answer},
    log_refusal, log_unclear,
    request::{Grant, token_request},
};
use crate::{
    RefreshAttempt, RefreshReport,
    error::{RefreshDiagnosticCode, RefreshErrorKind, RefreshFailureSpec, RetryAdvice},
};

impl OAuth2State {
    /// Renew the token, with the refresh token of the login or by repeating the
    /// client-credentials grant.
    pub async fn refresh(&mut self, attempt: RefreshAttempt<'_>) -> RefreshReport {
        let Some(renewal) = self.renewal() else {
            return attempt.missing_refresh_material();
        };
        let repeats_grant = matches!(renewal, Renewal::ClientCredentials);
        let grant = match renewal {
            Renewal::RefreshToken(token) => Grant::RefreshToken(token),
            Renewal::ClientCredentials => Grant::ClientCredentials {
                scopes: &self.scopes,
            },
        };
        let request = match token_request(&self.token_url, self.client(), grant) {
            Ok(request) => request,
            Err(invalid) => {
                return attempt.not_dispatched(failure(
                    RefreshErrorKind::ProtocolError,
                    RetryAdvice::Never,
                    invalid.code(),
                ));
            },
        };
        let Some(transport) = attempt.context().refresh_transport() else {
            return attempt.not_dispatched(failure(
                RefreshErrorKind::ProviderUnavailable,
                retry_later(),
                "oauth.transport_not_configured",
            ));
        };
        let clock = attempt.context().clock();
        let completed = match attempt.dispatch(|| transport.post_token(request)).await {
            Ok(completed) => completed,
            Err(unknown) => return unknown.into_report(),
        };
        let (response, proof) = completed.into_parts();
        match read_token_answer(&response, clock.now()) {
            TokenAnswer::Issued(tokens) => {
                self.renew(tokens);
                proof.refreshed()
            },
            TokenAnswer::Refused(Refusal::InvalidGrant) => proof.provider_rejected(),
            // This grant is nothing but the client, so only new values help.
            TokenAnswer::Refused(Refusal::InvalidClient) if repeats_grant => {
                proof.provider_rejected()
            },
            TokenAnswer::Refused(refusal) => {
                log_refusal(refusal, response.status());
                let (kind, retry) = match refusal {
                    // Nothing says that the same request will not do later.
                    Refusal::TemporarilyUnavailable | Refusal::NoReason => {
                        (RefreshErrorKind::ProviderUnavailable, retry_later())
                    },
                    _ => (RefreshErrorKind::ProtocolError, RetryAdvice::Never),
                };
                proof.confirmed_not_applied(failure(kind, retry, refusal.as_str()))
            },
            TokenAnswer::Unclear(answer) => {
                log_unclear(answer);
                proof.outcome_unknown()
            },
        }
    }
}

fn retry_later() -> RetryAdvice {
    crate::RetryDelay::new(Duration::from_mins(1)).map_or(RetryAdvice::Never, RetryAdvice::After)
}

fn failure(
    kind: RefreshErrorKind,
    retry: RetryAdvice,
    diagnostic_code: &str,
) -> RefreshFailureSpec {
    let failure = RefreshFailureSpec::new(kind, retry);
    match RefreshDiagnosticCode::parse(diagnostic_code) {
        Ok(code) => failure.with_diagnostic_code(code),
        // A constant that stops parsing must cost the diagnostic, not the proof.
        Err(_) => failure,
    }
}
