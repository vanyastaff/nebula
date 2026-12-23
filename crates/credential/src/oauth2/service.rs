//! What differs from one service to the next.

use crate::AuthStyle;

/// A service that signs users in with OAuth2: its addresses, and where it
/// departs from RFC 6749.
///
/// A credential type of one service keeps this as a constant, so the user fills
/// in nothing but the application they registered there:
///
/// ```
/// use nebula_credential::{AuthStyle, OAuth2Service};
///
/// const ACME: OAuth2Service<'static> = OAuth2Service::new(
///     "https://acme.example/oauth/authorize",
///     "https://acme.example/oauth/token",
/// )
/// .with_auth_style(AuthStyle::PostBody);
/// # let _ = ACME;
/// ```
///
/// [`begin_login`](Self::begin_login) starts the login,
/// [`OAuth2Pending::finish_login`](crate::OAuth2Pending::finish_login) ends it,
/// and [`OAuth2State::refresh`](crate::OAuth2State::refresh) renews what it
/// issued. They are the bodies of `begin`, `continue_resolve` and `refresh` of
/// the type.
#[derive(Clone, Copy)]
pub struct OAuth2Service<'a> {
    pub(super) auth_url: &'a str,
    pub(super) token_url: &'a str,
    pub(super) auth_style: AuthStyle,
    pub(super) scope_separator: ScopeSeparator,
    pub(super) uses_pkce: bool,
}

/// What stands between two scopes of an authorization URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScopeSeparator {
    /// RFC 6749 §3.3.
    Space,
    /// Slack.
    Comma,
}

impl ScopeSeparator {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Space => " ",
            Self::Comma => ",",
        }
    }
}

impl<'a> OAuth2Service<'a> {
    /// A service that follows the RFC: the client in the `Authorization` header,
    /// scopes joined by spaces, PKCE with `S256`.
    ///
    /// Parameters that only this service knows go into `auth_url`, such as
    /// Google's `access_type=offline`.
    #[must_use]
    pub const fn new(auth_url: &'a str, token_url: &'a str) -> Self {
        Self {
            auth_url,
            token_url,
            auth_style: AuthStyle::Header,
            scope_separator: ScopeSeparator::Space,
            uses_pkce: true,
        }
    }

    /// Say where the client ID and secret go in a token request.
    #[must_use]
    pub const fn with_auth_style(mut self, auth_style: AuthStyle) -> Self {
        self.auth_style = auth_style;
        self
    }

    /// Join the requested scopes with commas.
    #[must_use]
    pub const fn with_comma_separated_scopes(mut self) -> Self {
        self.scope_separator = ScopeSeparator::Comma;
        self
    }

    /// Send no PKCE parameters, for a service that takes them only from some of
    /// its applications.
    ///
    /// The login is still bound to its browser by `state`, and the code is worth
    /// nothing without the client secret. PKCE adds a check on the service's
    /// side that the code belongs to this very login, so leave it out only where
    /// the service would refuse it.
    #[must_use]
    pub const fn without_pkce(mut self) -> Self {
        self.uses_pkce = false;
        self
    }
}

// The addresses can carry a tenant.
impl std::fmt::Debug for OAuth2Service<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OAuth2Service")
            .field("auth_style", &self.auth_style)
            .field("scope_separator", &self.scope_separator)
            .field("uses_pkce", &self.uses_pkce)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;
