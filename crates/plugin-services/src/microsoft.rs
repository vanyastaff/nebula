//! `microsoft.oauth2`.
//!
//! Facts: <https://learn.microsoft.com/en-us/entra/identity-platform/v2-oauth2-auth-code-flow>,
//! <https://learn.microsoft.com/en-us/entra/identity-platform/id-token-claims-reference>.

use nebula_credential::{
    AuthStyle, CredentialContext, CredentialError, Metadata, OAuth2Pending, OAuth2Service,
    OAuth2State, OAuth2Token, RefreshAttempt, RefreshReport, ResolveResult, SecretString,
    StaticResolveResult, UserInput, metadata_name,
};
use nebula_schema::Schema;
use serde::Deserialize;

use crate::scopes::with_scopes;

/// Any work, school or personal account.
const ANY_TENANT: &str = "common";

/// Without `offline_access` Microsoft issues no refresh token, and the credential
/// would end after an hour. With the other two it adds an ID token that has the
/// name the account signs in with. All three go with the scopes of any API.
const ADDED_SCOPES: [&str; 3] = ["offline_access", "openid", "profile"];

/// Setup form of `microsoft.oauth2`: the application registered in Microsoft
/// Entra ID.
#[derive(Schema, Deserialize)]
pub struct MicrosoftOAuth2Properties {
    /// Application (client) ID.
    #[property(
        display(label = "Application (client) ID"),
        input(required),
        validate(length(max = 4096))
    )]
    pub client_id: String,
    /// Client secret: its value, not its ID.
    #[property(
        display(
            label = "Client secret",
            description = "The value of the secret, not its ID."
        ),
        input(secret, required)
    )]
    pub client_secret: SecretString,
    /// Tenant whose users sign in; `common` when absent.
    #[property(
        display(
            label = "Directory (tenant) ID",
            description = "The ID or a domain of the directory. Leave empty only if the application is registered for accounts of any directory.",
            placeholder = "common"
        ),
        validate(length(max = 253), pattern = "^[A-Za-z0-9][A-Za-z0-9.-]*$")
    )]
    pub tenant: Option<String>,
    /// What the token may do. All scopes belong to one API.
    #[property(
        display(
            label = "Scopes",
            description = "What the token may do, all at one API, for example Mail.Read of Microsoft Graph. Nebula adds offline_access, so that the token can be renewed, and openid and profile, so that it can show whose account it is."
        ),
        input(required),
        validate(items(min = 1, max = 61), unique, each(length(min = 1, max = 256)))
    )]
    pub scopes: Vec<String>,
}

/// A Microsoft account, signed in through an application of the user.
pub struct MicrosoftOAuth2Credential;

#[nebula_credential::credential(key = "microsoft.oauth2")]
impl MicrosoftOAuth2Credential {
    type Config = MicrosoftOAuth2Properties;
    type Scheme = OAuth2Token;
    type State = OAuth2State;
    type Pending = OAuth2Pending;

    fn metadata() -> Metadata {
        Metadata::new(
            metadata_name!("Microsoft"),
            "A Microsoft work, school or personal account, signed in through your own application in Microsoft Entra ID.",
        )
        .with_inline_icon("microsoft")
        .with_documentation_url("https://learn.microsoft.com/en-us/entra/identity-platform/quickstart-register-app")
    }

    fn project(state: &OAuth2State) -> OAuth2Token {
        state.token()
    }

    async fn resolve(
        _properties: &MicrosoftOAuth2Properties,
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<OAuth2State>, CredentialError> {
        Err(CredentialError::InteractiveRequired)
    }

    async fn begin(
        properties: &MicrosoftOAuth2Properties,
        ctx: &CredentialContext,
    ) -> Result<ResolveResult<OAuth2State, OAuth2Pending>, CredentialError> {
        let tenant = properties.tenant.as_deref().unwrap_or(ANY_TENANT);
        let endpoint = format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0");
        let auth_url = format!("{endpoint}/authorize");
        let token_url = format!("{endpoint}/token");

        OAuth2Service::new(&auth_url, &token_url)
            .with_auth_style(AuthStyle::PostBody)
            .begin_login(
                &properties.client_id,
                &properties.client_secret,
                &with_scopes(&properties.scopes, &ADDED_SCOPES),
                ctx,
            )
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
