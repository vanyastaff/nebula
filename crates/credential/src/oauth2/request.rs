//! Composition of OAuth2 requests.

use zeroize::Zeroizing;

use super::service::ScopeSeparator;
use crate::{
    AuthStyle, SecretString,
    runtime::{OAUTH_ENDPOINT_MAX_BYTES, OAuthServerEndpoint, TokenPostRequest},
};

const MAX_CLIENT_ID_BYTES: usize = 4096;
const MAX_CLIENT_SECRET_BYTES: usize = 16 * 1024;
const MAX_SCOPE_COUNT: usize = 64;
const MAX_SCOPE_BYTES: usize = 256;
const MAX_TOTAL_SCOPE_BYTES: usize = 4 * 1024;

/// Parameters of an authorization URL that this module writes. An endpoint that
/// already carries one of them is refused, so that it cannot override ours.
const OWNED_AUTHORIZATION_PARAMETERS: [&str; 7] = [
    "response_type",
    "client_id",
    "redirect_uri",
    "scope",
    "state",
    "code_challenge",
    "code_challenge_method",
];

/// The application's identity at the provider and where it goes in a token
/// request.
#[derive(Clone, Copy)]
pub(crate) struct Client<'a> {
    pub(crate) id: &'a str,
    pub(crate) secret: &'a SecretString,
    pub(crate) auth_style: AuthStyle,
}

impl Client<'_> {
    pub(crate) fn validate(&self) -> Result<(), InvalidRequest> {
        let valid = !self.id.is_empty()
            && self.id.len() <= MAX_CLIENT_ID_BYTES
            && !self.secret.is_empty()
            && self.secret.expose_secret().len() <= MAX_CLIENT_SECRET_BYTES;
        if valid {
            Ok(())
        } else {
            Err(InvalidRequest::Client)
        }
    }
}

/// What a token request asks for.
#[derive(Clone, Copy)]
pub(crate) enum Grant<'a> {
    /// Exchange the code of a finished browser login.
    AuthorizationCode {
        code: &'a str,
        redirect_uri: &'a str,
        pkce_verifier: Option<&'a SecretString>,
    },
    /// Ask for a token of the application itself.
    ClientCredentials { scopes: &'a [String] },
    /// Renew the tokens of a login.
    ///
    /// No `scope` is sent: RFC 6749 §6 reads that as the scopes granted before,
    /// while the names a provider reports need not be names it accepts.
    RefreshToken(&'a SecretString),
}

/// A request that cannot be sent as configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InvalidRequest {
    /// The client ID or secret is empty or too long.
    Client,
    /// An endpoint is not a public HTTPS URL, or the finished URL is too long.
    Endpoint,
    /// A scope is empty, repeated, too long, or has a character no scope has.
    Scopes,
    /// The stored refresh token has characters no token has.
    RefreshToken,
}

impl InvalidRequest {
    /// Fixed code for diagnostics and API answers.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Client => "oauth.invalid_client",
            Self::Endpoint => "oauth.invalid_endpoint",
            Self::Scopes => "oauth.invalid_scopes",
            Self::RefreshToken => "oauth.invalid_refresh_token",
        }
    }
}

/// Compose the token request of one grant.
///
/// The endpoint is validated against the SSRF policy before anything is built
/// (SEC-10), and secrets are only copied from one [`SecretString`] to another.
pub(crate) fn token_request(
    token_url: &str,
    client: Client<'_>,
    grant: Grant<'_>,
) -> Result<TokenPostRequest, InvalidRequest> {
    client.validate()?;
    let mut form = grant_form(grant)?;
    let endpoint = token_endpoint(token_url)?;
    let basic_auth = match client.auth_style {
        // RFC 6749 §2.3.1: each component is form-encoded before the two are
        // joined with a colon and base64-encoded.
        AuthStyle::Header => Some((
            form_encoded(client.id),
            form_encoded(client.secret.expose_secret()),
        )),
        AuthStyle::PostBody => {
            form.push(("client_id".to_owned(), SecretString::new(client.id)));
            form.push(("client_secret".to_owned(), client.secret.clone()));
            None
        },
    };
    Ok(TokenPostRequest::new(endpoint, form, basic_auth))
}

fn grant_form(grant: Grant<'_>) -> Result<Vec<(String, SecretString)>, InvalidRequest> {
    let mut form = Vec::new();
    let mut field = |name: &str, value: SecretString| form.push((name.to_owned(), value));
    match grant {
        Grant::AuthorizationCode {
            code,
            redirect_uri,
            pkce_verifier,
        } => {
            field("grant_type", SecretString::new("authorization_code"));
            field("code", SecretString::new(code));
            field("redirect_uri", SecretString::new(redirect_uri));
            if let Some(verifier) = pkce_verifier {
                field("code_verifier", verifier.clone());
            }
        },
        Grant::ClientCredentials { scopes } => {
            validate_scopes(scopes)?;
            field("grant_type", SecretString::new("client_credentials"));
            if !scopes.is_empty() {
                field("scope", SecretString::new(scopes.join(" ")));
            }
        },
        Grant::RefreshToken(token) => {
            if !is_token(token.expose_secret()) {
                return Err(InvalidRequest::RefreshToken);
            }
            field("grant_type", SecretString::new("refresh_token"));
            field("refresh_token", token.clone());
        },
    }
    Ok(form)
}

/// Check a token endpoint without building a request.
pub(crate) fn token_endpoint(token_url: &str) -> Result<OAuthServerEndpoint, InvalidRequest> {
    OAuthServerEndpoint::parse(token_url).map_err(|_| InvalidRequest::Endpoint)
}

/// Everything the browser needs to start a login.
#[derive(Clone, Copy)]
pub(crate) struct Authorization<'a> {
    pub(crate) auth_url: &'a str,
    pub(crate) client_id: &'a str,
    pub(crate) redirect_uri: &'a str,
    pub(crate) scopes: &'a [String],
    pub(crate) scope_separator: ScopeSeparator,
    pub(crate) state: &'a str,
    pub(crate) code_challenge: Option<&'a str>,
}

impl Authorization<'_> {
    /// The address to open: RFC 6749 §4.1.1, with PKCE `S256` (RFC 7636) if there
    /// is a challenge.
    ///
    /// Other parameters of `auth_url` stay, which is how a provider's own ones
    /// are set, for example Google's `access_type=offline`.
    pub(crate) fn url(self) -> Result<String, InvalidRequest> {
        validate_scopes(self.scopes)?;
        let endpoint =
            OAuthServerEndpoint::parse(self.auth_url).map_err(|_| InvalidRequest::Endpoint)?;
        let mut url = endpoint.expose_url().clone();
        if url
            .query_pairs()
            .any(|(name, _)| OWNED_AUTHORIZATION_PARAMETERS.contains(&name.as_ref()))
        {
            return Err(InvalidRequest::Endpoint);
        }
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("response_type", "code")
                .append_pair("client_id", self.client_id)
                .append_pair("redirect_uri", self.redirect_uri);
            if !self.scopes.is_empty() {
                let scopes = self.scopes.join(self.scope_separator.as_str());
                query.append_pair("scope", &scopes);
            }
            query.append_pair("state", self.state);
            if let Some(challenge) = self.code_challenge {
                query
                    .append_pair("code_challenge", challenge)
                    .append_pair("code_challenge_method", "S256");
            }
        }
        let url = String::from(url);
        if url.len() > OAUTH_ENDPOINT_MAX_BYTES {
            return Err(InvalidRequest::Endpoint);
        }
        Ok(url)
    }
}

/// Check the scopes a request asks for.
fn validate_scopes(scopes: &[String]) -> Result<(), InvalidRequest> {
    let total: usize = scopes
        .iter()
        .fold(0, |total, scope| total.saturating_add(scope.len() + 1));
    let valid = scopes.len() <= MAX_SCOPE_COUNT
        && total <= MAX_TOTAL_SCOPE_BYTES
        && scopes.iter().enumerate().all(|(index, scope)| {
            scope.len() <= MAX_SCOPE_BYTES && is_scope(scope) && !scopes[..index].contains(scope)
        });
    if valid {
        Ok(())
    } else {
        Err(InvalidRequest::Scopes)
    }
}

/// `scope-token` of RFC 6749 §3.3.
pub(super) fn is_scope(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| matches!(byte, 0x21 | 0x23..=0x5b | 0x5d..=0x7e))
}

/// Visible characters without a space: what RFC 6749 allows in a token.
pub(crate) fn is_token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| matches!(byte, 0x21..=0x7e))
}

fn form_encoded(raw: &str) -> SecretString {
    let mut encoded = Zeroizing::new(String::with_capacity(raw.len()));
    for part in url::form_urlencoded::byte_serialize(raw.as_bytes()) {
        encoded.push_str(part);
    }
    SecretString::new(std::mem::take(&mut *encoded))
}

#[cfg(test)]
#[path = "request_tests.rs"]
mod tests;
