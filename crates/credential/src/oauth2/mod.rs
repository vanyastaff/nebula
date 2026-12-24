//! The OAuth2 protocol: one way to compose a token request and one way to read
//! its answer, for a login and for every later renewal.
//!
//! `request` builds the authorization URL and the token request of each
//! grant and refuses fields that cannot be sent. `answer` turns a complete
//! token-endpoint response into issued tokens, a refusal, or neither.
//! `state` holds what is stored: the pending login and the issued tokens
//! with what renews them. `service` says what differs from one service to the
//! next, and `login` and `renewal` put the parts together. `whoami` asks a
//! service whose token it is.
//!
//! A credential type of a service is a form and an [`OAuth2Service`]; the
//! `oauth2` type takes the service's addresses from its form as well. Neither
//! sees the transport, so every request goes through the checks made here.
//!
//! Providers bend RFC 6749 in known ways: GitHub joins scopes with commas and
//! reports a refusal with status 200, Slack names its bearer tokens `bot` and
//! `user`, Atlassian refuses a dead refresh token with status 403. The bends are
//! read here, in one place, so that no credential type repeats them.

mod answer;
mod login;
mod renewal;
mod request;
mod service;
mod state;
mod whoami;

use answer::{Refusal, UnclearAnswer};
pub(crate) use login::client_credentials;
#[cfg(test)]
pub(crate) use login::{MAX_AUTHORIZATION_CODE_BYTES, MAX_CALLBACK_BYTES, MAX_CALLBACK_PARAMETERS};
pub(crate) use request::Client;
pub use service::OAuth2Service;
use state::Renewal;
pub use state::{OAuth2Pending, OAuth2State};
pub use whoami::OAuth2Whoami;

fn log_unclear(answer: UnclearAnswer) {
    tracing::warn!(
        http.status = answer.status,
        problem = answer.problem,
        "OAuth2 token endpoint answered neither a token nor a known refusal"
    );
}

fn log_refusal(refusal: Refusal, status: u16) {
    tracing::warn!(
        http.status = status,
        refusal = refusal.as_str(),
        "OAuth2 token endpoint refused the request"
    );
}
