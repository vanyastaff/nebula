//! OAuth2 initial-acquisition transport boundary.
//!
//! This port is intentionally distinct from refresh transport authority.
//! Initial token exchange can consume one-time authorization codes or create
//! provider grants, while refresh is dispatched only inside the refresh
//! coordinator's provider/persistence critical section. Sharing request and
//! response envelopes does not share authority: each operation receives only
//! its own trait object through [`crate::CredentialContext`].
//!
//! The port also asks a provider whose account a token is. That request changes
//! nothing at the provider, so it may be sent at any time.

use std::{fmt, future::Future, pin::Pin};

use super::{
    OAuthResponse, OAuthServerEndpoint, TokenPostRequest,
    refresh::OAUTH_TOKEN_HTTP_MAX_RESPONSE_BYTES,
};
use crate::SecretString;

/// Payload-free failure of an acquisition transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum AcquisitionTransportError {
    /// Connecting to or sending the request failed.
    #[error("credential acquisition request failed")]
    Send,
    /// Reading or structurally bounding the response failed.
    #[error("credential acquisition response read failed")]
    ReadBody,
}

/// A fully-composed request for the account behind a token.
///
/// Built by `nebula-credential` under the same rules as [`TokenPostRequest`]:
/// the endpoint is validated, and the answer is read there and not in the
/// transport.
pub struct AccountRequest {
    endpoint: OAuthServerEndpoint,
    posts: bool,
    access_token: SecretString,
}

impl AccountRequest {
    pub(crate) fn new(
        endpoint: OAuthServerEndpoint,
        posts: bool,
        access_token: SecretString,
    ) -> Self {
        Self {
            endpoint,
            posts,
            access_token,
        }
    }

    /// Borrow the validated endpoint.
    #[must_use]
    pub fn endpoint(&self) -> &OAuthServerEndpoint {
        &self.endpoint
    }

    /// Whether this is a `POST` without a body; a `GET` otherwise.
    #[must_use]
    pub fn posts(&self) -> bool {
        self.posts
    }

    /// Borrow the token for `Authorization: Bearer`.
    #[must_use]
    pub fn access_token(&self) -> &SecretString {
        &self.access_token
    }

    /// Return the mandatory response-body cap.
    #[must_use]
    pub fn max_response_bytes(&self) -> usize {
        OAUTH_TOKEN_HTTP_MAX_RESPONSE_BYTES
    }
}

impl fmt::Debug for AccountRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AccountRequest(<redacted>)")
    }
}

/// Narrow transport port for OAuth2 initial token acquisition.
///
/// Implementations must apply the same DNS rebinding, TLS, timeout, and body
/// bounds documented by [`TokenPostRequest`]. Provider response semantics stay
/// in `nebula-credential`; the adapter is only a hardened byte transport.
pub trait AcquisitionTransport: Send + Sync {
    /// POST one fully composed token request and return its bounded response.
    fn post_token<'a>(
        &'a self,
        request: TokenPostRequest,
    ) -> Pin<Box<dyn Future<Output = Result<OAuthResponse, AcquisitionTransportError>> + Send + 'a>>;

    /// Send one request for the account behind a token and return its bounded
    /// response. The provider gets `Accept: application/json` and a
    /// `User-Agent`, which GitHub requires.
    fn ask_account<'a>(
        &'a self,
        request: AccountRequest,
    ) -> Pin<Box<dyn Future<Output = Result<OAuthResponse, AcquisitionTransportError>> + Send + 'a>>;
}
