//! The OAuth2 protocol: one way to compose a token request and one way to read
//! its answer, for a login and for every later renewal.
//!
//! `request` builds the authorization URL and the token request of each
//! grant and refuses fields that cannot be sent. `answer` turns a complete
//! token-endpoint response into issued tokens, a refusal, or neither.
//! `state` holds what is stored: the pending login and the issued tokens
//! with what renews them.
//!
//! Nothing here does I/O or decides who may call a provider. A credential type
//! hands the request to the transport of its phase and maps the answer to a
//! result; `OAuth2Credential` is the first one.
//!
//! Providers bend RFC 6749 in known ways: GitHub joins scopes with commas and
//! reports a refusal with status 200, Slack names its bearer tokens `bot` and
//! `user`, Atlassian refuses a dead refresh token with status 403. The bends are
//! read here, in one place, so that no credential type repeats them.

pub(crate) mod answer;
pub(crate) mod request;
mod state;

pub(crate) use state::Renewal;
pub use state::{OAuth2Pending, OAuth2State};
