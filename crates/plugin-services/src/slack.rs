//! `slack.oauth2`.
//!
//! Facts: <https://docs.slack.dev/authentication/installing-with-oauth/>,
//! <https://docs.slack.dev/authentication/using-pkce/>,
//! <https://docs.slack.dev/reference/methods/auth.test/>.

use nebula_credential::{
    CredentialContext, CredentialError, Metadata, OAuth2Pending, OAuth2Service, OAuth2State,
    OAuth2Token, OAuth2Whoami, RefreshAttempt, RefreshReport, ResolveResult, SecretString,
    StaticResolveResult, TestResult, UserInput, metadata_name,
};
use nebula_schema::Schema;
use serde::Deserialize;

/// Slack asks to keep the client out of the parameters where possible, so it goes
/// into the `Authorization` header.
///
/// PKCE is for an app that turned it on. That cannot be undone and makes a public
/// client of the app, whose refresh tokens end after 30 days, so an app with a
/// client secret goes without.
const SLACK: OAuth2Service<'static> = OAuth2Service::new(
    "https://slack.com/oauth/v2/authorize",
    "https://slack.com/api/oauth.v2.access",
)
.with_comma_separated_scopes()
.without_pkce();

/// The method needs no scope. A bot belongs to one workspace, so the name of the
/// workspace tells two of them apart.
const WHOAMI: OAuth2Whoami<'static> = OAuth2Whoami::post("https://slack.com/api/auth.test", "team");

/// Setup form of `slack.oauth2`: the app created at Slack.
#[derive(Schema, Deserialize)]
pub struct SlackOAuth2Properties {
    /// Client ID of the app.
    #[property(
        display(label = "Client ID"),
        input(required),
        validate(length(max = 4096))
    )]
    pub client_id: String,
    /// Client secret of the app.
    #[property(display(label = "Client secret"), input(secret, required))]
    pub client_secret: SecretString,
    /// What the bot of the app may do.
    #[property(
        display(
            label = "Bot scopes",
            description = "What the bot of the app may do, for example chat:write."
        ),
        input(required),
        validate(items(min = 1, max = 64), unique, each(length(min = 1, max = 256)))
    )]
    pub scopes: Vec<String>,
}

/// The bot of a Slack app in one workspace.
///
/// The token is the bot's. Slack can also issue one for the user who installs the
/// app, in another field of its answer; this type asks for none.
///
/// Without token rotation the token does not expire, and there is nothing to
/// renew.
pub struct SlackOAuth2Credential;

#[nebula_credential::credential(key = "slack.oauth2")]
impl SlackOAuth2Credential {
    type Config = SlackOAuth2Properties;
    type Scheme = OAuth2Token;
    type State = OAuth2State;
    type Pending = OAuth2Pending;

    fn metadata() -> Metadata {
        Metadata::new(
            metadata_name!("Slack"),
            "The bot of your own Slack app in one workspace.",
        )
        .with_inline_icon("slack")
        .with_documentation_url("https://docs.slack.dev/authentication/installing-with-oauth/")
    }

    fn project(state: &OAuth2State) -> OAuth2Token {
        state.token()
    }

    async fn resolve(
        _properties: &SlackOAuth2Properties,
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<OAuth2State>, CredentialError> {
        Err(CredentialError::InteractiveRequired)
    }

    async fn begin(
        properties: &SlackOAuth2Properties,
        ctx: &CredentialContext,
    ) -> Result<ResolveResult<OAuth2State, OAuth2Pending>, CredentialError> {
        SLACK.begin_login(
            &properties.client_id,
            &properties.client_secret,
            &properties.scopes,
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
