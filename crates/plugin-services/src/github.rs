//! `github.oauth2`.
//!
//! Facts: <https://docs.github.com/en/apps/oauth-apps/building-oauth-apps/authorizing-oauth-apps>,
//! <https://docs.github.com/en/rest/users/users>.

use nebula_credential::{
    AuthStyle, CredentialContext, CredentialError, Metadata, OAuth2Pending, OAuth2Service,
    OAuth2State, OAuth2Token, OAuth2Whoami, RefreshAttempt, RefreshReport, ResolveResult,
    SecretString, StaticResolveResult, TestResult, UserInput, metadata_name,
};
use nebula_schema::Schema;
use serde::Deserialize;

const GITHUB: OAuth2Service<'static> = OAuth2Service::new(
    "https://github.com/login/oauth/authorize",
    "https://github.com/login/oauth/access_token",
)
// The documentation names the two only as parameters of the request.
.with_auth_style(AuthStyle::PostBody);

/// The endpoint serves a token without any scope or permission.
const WHOAMI: OAuth2Whoami<'static> = OAuth2Whoami::get("https://api.github.com/user", "login");

/// Setup form of `github.oauth2`: the application registered at GitHub.
#[derive(Schema, Deserialize)]
pub struct GitHubOAuth2Properties {
    /// Client ID of the OAuth app or the GitHub App.
    #[property(
        display(label = "Client ID"),
        input(required),
        validate(length(max = 4096))
    )]
    pub client_id: String,
    /// Client secret of the same application.
    #[property(display(label = "Client secret"), input(secret, required))]
    pub client_secret: SecretString,
    /// What the token may do. A GitHub App has its permissions instead.
    #[property(
        display(
            label = "Scopes",
            description = "What the token may do, for example repo or read:user. Leave empty for a GitHub App: it has its own permissions."
        ),
        validate(items(max = 64), unique, each(length(min = 1, max = 256)))
    )]
    pub scopes: Option<Vec<String>>,
}

/// A GitHub account, signed in through an application of the user.
///
/// The token of an OAuth app may never expire; then there is nothing to renew.
/// An application whose tokens expire gets a refresh token as well.
pub struct GitHubOAuth2Credential;

#[nebula_credential::credential(key = "github.oauth2")]
impl GitHubOAuth2Credential {
    type Config = GitHubOAuth2Properties;
    type Scheme = OAuth2Token;
    type State = OAuth2State;
    type Pending = OAuth2Pending;

    fn metadata() -> Metadata {
        Metadata::new(
            metadata_name!("GitHub"),
            "A GitHub account, signed in through an OAuth app or a GitHub App.",
        )
        .with_inline_icon("github")
        .with_documentation_url(
            "https://docs.github.com/en/apps/oauth-apps/building-oauth-apps/creating-an-oauth-app",
        )
    }

    fn project(state: &OAuth2State) -> OAuth2Token {
        state.token()
    }

    async fn resolve(
        _properties: &GitHubOAuth2Properties,
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<OAuth2State>, CredentialError> {
        Err(CredentialError::InteractiveRequired)
    }

    async fn begin(
        properties: &GitHubOAuth2Properties,
        ctx: &CredentialContext,
    ) -> Result<ResolveResult<OAuth2State, OAuth2Pending>, CredentialError> {
        let scopes = properties.scopes.as_deref().unwrap_or_default();
        GITHUB.begin_login(
            &properties.client_id,
            &properties.client_secret,
            scopes,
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

    async fn test(
        token: &OAuth2Token,
        ctx: &CredentialContext,
    ) -> Result<TestResult, CredentialError> {
        WHOAMI.test(token, ctx).await
    }

    async fn refresh(state: &mut OAuth2State, attempt: RefreshAttempt<'_>) -> RefreshReport {
        state.refresh(attempt).await
    }
}
