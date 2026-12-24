//! What an OAuth2 credential stores: a pending login, then the issued tokens
//! with what renews them.

use std::{fmt, time::Duration};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq as _;
use zeroize::{Zeroize, ZeroizeOnDrop};

use super::{answer::IssuedTokens, request::Client};
use crate::{
    AuthStyle, CredentialState, OAuth2Token, PendingState, SecretString, StateWireFingerprint,
};

/// Stands in `refresh_token` for a credential that renews by repeating its
/// client-credentials grant.
///
/// The stored shape has no field for that, and a new one would make every stored
/// row unreadable. No provider can return this value: a token with a control
/// character is refused when an answer is read. It is encrypted with the rest of
/// the state and never projected or sent.
const REPEATS_CLIENT_CREDENTIALS: &str = "\0nebula.oauth2.client_credentials.v1";

/// The stored state of an OAuth2 credential, encrypted at rest.
///
/// Consumers get an [`OAuth2Token`] from it, never the
/// state. It keeps the client and the token endpoint, so that a renewal needs no
/// setup form.
///
/// Everything but the token type, the expiry, the scopes and the client
/// authentication is scrubbed on drop. The token URL is among the scrubbed
/// fields because its query can carry tenant-specific values.
#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop, StateWireFingerprint)]
pub struct OAuth2State {
    /// Current access token.
    #[serde(with = "crate::serde_secret")]
    pub access_token: SecretString,
    /// Always `"Bearer"`, whatever name the provider uses for it.
    #[zeroize(skip)]
    pub token_type: String,
    /// Refresh token, if the provider granted one.
    #[serde(default, with = "crate::serde_secret::option")]
    pub refresh_token: Option<SecretString>,
    /// When the access token expires, if the provider said so.
    #[zeroize(skip)]
    pub expires_at: Option<DateTime<Utc>>,
    /// Granted scopes, by the names the provider reports, or the requested ones
    /// if it reports none. For client credentials, what the next grant asks for.
    #[zeroize(skip)]
    pub scopes: Vec<String>,
    /// OAuth2 client identifier.
    #[serde(with = "crate::serde_secret")]
    pub client_id: SecretString,
    /// OAuth2 client secret.
    #[serde(with = "crate::serde_secret")]
    pub client_secret: SecretString,
    /// Token endpoint that renews the token.
    pub token_url: String,
    /// Where the client goes in a token request.
    #[zeroize(skip)]
    pub auth_style: AuthStyle,
}

impl fmt::Debug for OAuth2State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuth2State")
            .field("access_token", &"[REDACTED]")
            .field("token_type", &self.token_type)
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expires_at", &self.expires_at)
            .field("scopes", &self.scopes)
            .field("client_id", &"[REDACTED]")
            .field("client_secret", &"[REDACTED]")
            .field("token_url", &"[REDACTED]")
            .field("auth_style", &self.auth_style)
            .finish()
    }
}

/// What renews a stored token.
#[derive(Clone, Copy)]
pub(crate) enum Renewal<'a> {
    /// The refresh token of a login.
    RefreshToken(&'a SecretString),
    /// The same client-credentials grant again.
    ClientCredentials,
}

impl OAuth2State {
    /// What a consumer gets: the token, and nothing that renews it.
    #[must_use]
    pub fn token(&self) -> OAuth2Token {
        let token = OAuth2Token::new(self.access_token.clone()).with_scopes(self.scopes.clone());
        match self.expires_at {
            Some(at) => token.with_expires_at(at),
            None => token,
        }
    }

    /// The state after a login in the browser.
    pub(crate) fn from_login(
        client: Client<'_>,
        token_url: &str,
        requested_scopes: &[String],
        tokens: IssuedTokens,
    ) -> Self {
        Self::issued(client, token_url, None, requested_scopes, tokens)
    }

    /// The state after a client-credentials grant.
    pub(crate) fn from_client_credentials(
        client: Client<'_>,
        token_url: &str,
        requested_scopes: &[String],
        tokens: IssuedTokens,
    ) -> Self {
        let marker = SecretString::new(REPEATS_CLIENT_CREDENTIALS);
        Self::issued(client, token_url, Some(marker), requested_scopes, tokens)
    }

    fn issued(
        client: Client<'_>,
        token_url: &str,
        refresh_token: Option<SecretString>,
        requested_scopes: &[String],
        tokens: IssuedTokens,
    ) -> Self {
        let mut state = Self {
            access_token: SecretString::new(""),
            token_type: String::new(),
            refresh_token,
            expires_at: None,
            scopes: requested_scopes.to_vec(),
            client_id: SecretString::new(client.id),
            client_secret: client.secret.clone(),
            token_url: token_url.to_owned(),
            auth_style: client.auth_style,
        };
        state.renew(tokens);
        state
    }

    /// Put newly issued tokens in the place of the previous ones.
    pub(crate) fn renew(&mut self, tokens: IssuedTokens) {
        let IssuedTokens {
            access_token,
            refresh_token,
            expires_at,
            scopes,
            // A renewal does not change whose account it is.
            account: _,
        } = tokens;
        let repeats_grant = matches!(self.renewal(), Some(Renewal::ClientCredentials));

        self.access_token = access_token;
        "Bearer".clone_into(&mut self.token_type);
        // The new token does not inherit the deadline of the old one: without
        // `expires_in` its lifetime is unknown.
        self.expires_at = expires_at;

        // RFC 6749 §4.4.3 gives this grant no refresh token. Some providers send
        // one anyway; keeping it would switch the next renewal to another grant.
        if !repeats_grant && let Some(refresh_token) = refresh_token {
            self.refresh_token = Some(refresh_token);
        }
        if let Some(granted) = scopes {
            // A repeated grant asks for the stored scopes again, so only names
            // that were asked for before may stay there.
            let can_be_requested =
                !granted.is_empty() && granted.iter().all(|scope| self.scopes.contains(scope));
            if !repeats_grant || can_be_requested {
                self.scopes = granted;
            }
        }
    }

    /// What renews this token, or nothing if only a new login can.
    pub(crate) fn renewal(&self) -> Option<Renewal<'_>> {
        let token = self.refresh_token.as_ref()?;
        let repeats_grant: bool = token
            .expose_secret()
            .as_bytes()
            .ct_eq(REPEATS_CLIENT_CREDENTIALS.as_bytes())
            .into();
        Some(if repeats_grant {
            Renewal::ClientCredentials
        } else {
            Renewal::RefreshToken(token)
        })
    }

    /// The client this token was issued to.
    pub(crate) fn client(&self) -> Client<'_> {
        Client {
            id: self.client_id.expose_secret(),
            secret: &self.client_secret,
            auth_style: self.auth_style,
        }
    }
}

impl CredentialState for OAuth2State {
    const KIND: &'static str = "oauth2";
    const VERSION: u32 = 1;

    fn expires_at(&self) -> Option<DateTime<Utc>> {
        self.expires_at
    }

    fn can_refresh(&self) -> bool {
        self.renewal().is_some()
    }
}

/// A login that waits for the browser to come back.
///
/// Stored encrypted between `begin` and `continue_resolve`, with everything the
/// exchange of the code needs.
#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct OAuth2Pending {
    /// Token endpoint that exchanges the code.
    pub token_url: String,
    /// Requested scopes.
    pub scopes: Vec<String>,
    /// OAuth2 client identifier.
    pub client_id: String,
    /// OAuth2 client secret.
    #[serde(with = "crate::serde_secret")]
    pub client_secret: SecretString,
    /// Where the client goes in the token request.
    #[zeroize(skip)]
    pub auth_style: AuthStyle,
    /// PKCE verifier behind the `code_challenge` of the authorization URL, or
    /// nothing if the URL had none.
    #[serde(default, with = "crate::serde_secret::option")]
    pub pkce_verifier: Option<SecretString>,
    /// Random `state` of this login, compared with the one that comes back.
    pub state: String,
    /// Redirect URI of the authorization URL; the exchange repeats it exactly.
    pub redirect_uri: String,
}

// Constant, so that neither a URL nor the presence or length of a value shows.
impl fmt::Debug for OAuth2Pending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OAuth2Pending(<redacted>)")
    }
}

impl OAuth2Pending {
    /// The client that asked for this login.
    pub(crate) fn client(&self) -> Client<'_> {
        Client {
            id: &self.client_id,
            secret: &self.client_secret,
            auth_style: self.auth_style,
        }
    }
}

impl PendingState for OAuth2Pending {
    const KIND: &'static str = "oauth2_pending";

    fn expires_in(&self) -> Duration {
        Duration::from_mins(10)
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
