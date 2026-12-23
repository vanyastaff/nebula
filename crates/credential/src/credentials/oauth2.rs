//! The OAuth2 credential: a login in the browser (authorization code with PKCE)
//! or a token of the application itself (client credentials).
//!
//! The user fills in the provider's addresses, so this type serves any provider
//! that has no type of its own. The protocol is in the crate's `oauth2` module;
//! this one holds the setup form.

use nebula_schema::Schema;
use serde::Deserialize;

use crate::{
    AuthStyle, CredentialContext, CredentialError, Metadata, OAuth2Pending, OAuth2Service,
    OAuth2State, OAuth2Token, RefreshAttempt, RefreshReport, SecretString,
    oauth2::{Client, client_credentials},
    resolve::{ResolveResult, StaticResolveResult, UserInput},
};

/// OAuth2 with addresses that the user fills in.
///
/// - **Authorization code** starts in [`Interactive::begin`](crate::Interactive::begin),
///   which stores an [`OAuth2Pending`] and answers the address to open, and ends in
///   [`Interactive::continue_resolve`](crate::Interactive::continue_resolve), which
///   exchanges the code of the callback.
/// - **Client credentials** takes one request, in
///   [`Credential::resolve`](crate::Credential::resolve).
///
/// A renewal repeats the client-credentials grant or uses the refresh token. A
/// login and a renewal get different transports, because only a renewal runs
/// under the claim that keeps other replicas away.
pub struct OAuth2Credential;

/// Typed shape of the `oauth2` credential setup form.
#[derive(Schema, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OAuth2Properties {
    /// Browser authorization-code flow with mandatory PKCE and redirect URI.
    AuthorizationCode(OAuth2AuthorizationCodeProperties),
    /// Server-to-server client-credentials exchange.
    ClientCredentials(OAuth2ClientCredentialsProperties),
}

/// Reusable OAuth2 client identity and secret pair.
#[derive(Schema, Deserialize)]
pub struct OAuth2ClientProperties {
    /// OAuth2 client identifier.
    #[property(
        display(label = "Client ID"),
        input(required),
        validate(length(max = 4096))
    )]
    pub client_id: String,
    /// OAuth2 client secret retained in zeroizing memory.
    #[property(display(label = "Client Secret"), input(secret, required))]
    pub client_secret: SecretString,
}

/// Typed authorization-code setup properties.
#[derive(Schema, Deserialize)]
pub struct OAuth2AuthorizationCodeProperties {
    /// OAuth2 client identity and secret.
    pub client: OAuth2ClientProperties,
    /// Authorization endpoint URL.
    #[property(input(required), validate(url, length(max = 8192)))]
    pub auth_url: String,
    /// Token endpoint URL.
    #[property(input(required), validate(url, length(max = 8192)))]
    pub token_url: String,
    /// Requested scopes.
    pub scopes: Option<Vec<String>>,
    /// Registered callback URI.
    #[property(input(required), validate(url, length(max = 8192)))]
    pub redirect_uri: String,
    /// Explicit client-authentication placement.
    // The property grammar has no enum-select equivalent: `PropertyAttrs::apply_to`
    // never writes `enum_select`, and `#[property(options(...))]` is rejected at
    // apply time, so this site keeps the legacy `#[field(enum_select)]` until the
    // schema-side follow-up grows one.
    #[field(enum_select)]
    pub auth_style: AuthStyle,
}

/// Typed client-credentials setup properties.
#[derive(Schema, Deserialize)]
pub struct OAuth2ClientCredentialsProperties {
    /// OAuth2 client identity and secret.
    pub client: OAuth2ClientProperties,
    /// Token endpoint URL.
    #[property(input(required), validate(url, length(max = 8192)))]
    pub token_url: String,
    /// Requested scopes.
    pub scopes: Option<Vec<String>>,
    /// Explicit client-authentication placement.
    // Same enum-select residue as `OAuth2AuthorizationCodeProperties::auth_style`:
    // the property grammar has no equivalent yet.
    #[field(enum_select)]
    pub auth_style: AuthStyle,
}

#[nebula_credential::credential(key = "oauth2")]
impl OAuth2Credential {
    type Config = OAuth2Properties;
    type Scheme = OAuth2Token;
    type State = OAuth2State;

    fn metadata() -> Metadata {
        Metadata::new(crate::metadata_name!("OAuth2"),
            "OAuth2 authentication supporting Authorization Code and Client Credentials grant types.",
        )
        .with_icon(nebula_metadata::Icon::inline("oauth2"))
    }

    fn project(state: &OAuth2State) -> OAuth2Token {
        state.token()
    }

    async fn resolve(
        properties: &OAuth2Properties,
        ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<OAuth2State>, CredentialError> {
        match properties {
            OAuth2Properties::AuthorizationCode(_) => Err(CredentialError::InteractiveRequired),
            OAuth2Properties::ClientCredentials(form) => {
                form.token(ctx).await.map(StaticResolveResult::Complete)
            },
        }
    }

    type Pending = OAuth2Pending;

    async fn begin(
        properties: &OAuth2Properties,
        ctx: &CredentialContext,
    ) -> Result<ResolveResult<OAuth2State, OAuth2Pending>, CredentialError> {
        match properties {
            OAuth2Properties::AuthorizationCode(form) => form.begin_login(),
            OAuth2Properties::ClientCredentials(form) => {
                form.token(ctx).await.map(|state| ResolveResult::Complete {
                    state,
                    // The token is the application's own.
                    account: None,
                })
            },
        }
    }

    async fn continue_resolve(
        pending: &OAuth2Pending,
        input: &UserInput,
        ctx: &CredentialContext,
    ) -> Result<ResolveResult<OAuth2State, OAuth2Pending>, CredentialError> {
        pending.finish_login(input, ctx).await
    }

    async fn refresh(state: &mut OAuth2State, attempt: RefreshAttempt<'_>) -> RefreshReport {
        state.refresh(attempt).await
    }
}

impl OAuth2AuthorizationCodeProperties {
    fn begin_login(&self) -> Result<ResolveResult<OAuth2State, OAuth2Pending>, CredentialError> {
        OAuth2Service::new(&self.auth_url, &self.token_url)
            .with_auth_style(self.auth_style)
            .begin_login_at(
                &self.redirect_uri,
                &self.client.client_id,
                &self.client.client_secret,
                self.scopes.as_deref().unwrap_or_default(),
            )
    }
}

impl OAuth2ClientCredentialsProperties {
    async fn token(&self, ctx: &CredentialContext) -> Result<OAuth2State, CredentialError> {
        let client = Client {
            id: &self.client.client_id,
            secret: &self.client.client_secret,
            auth_style: self.auth_style,
        };
        let scopes = self.scopes.as_deref().unwrap_or_default();
        client_credentials(&self.token_url, client, scopes, ctx).await
    }
}

#[cfg(test)]
#[path = "oauth2_tests.rs"]
mod tests;
