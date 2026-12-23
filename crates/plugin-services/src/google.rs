//! `google.oauth2`.
//!
//! Facts: <https://developers.google.com/identity/protocols/oauth2/web-server>,
//! <https://developers.google.com/identity/openid-connect/openid-connect>.

use nebula_credential::{
    AuthStyle, CredentialContext, CredentialError, Metadata, OAuth2Pending, OAuth2Service,
    OAuth2State, OAuth2Token, RefreshAttempt, RefreshReport, ResolveResult, SecretString,
    StaticResolveResult, UserInput, metadata_name,
};
use nebula_schema::Schema;
use serde::Deserialize;

use crate::scopes::with_scopes;

/// Google issues a refresh token for `access_type=offline`, and to a user who
/// agreed before only if they are asked again, which `prompt=consent` does.
const GOOGLE: OAuth2Service<'static> = OAuth2Service::new(
    "https://accounts.google.com/o/oauth2/v2/auth?access_type=offline&prompt=consent",
    "https://oauth2.googleapis.com/token",
)
// The only place the documentation names for the two.
.with_auth_style(AuthStyle::PostBody);

/// With these Google adds an ID token that has the address of the account.
const IDENTITY: [&str; 2] = ["openid", "email"];

/// Setup form of `google.oauth2`: the client registered in a Google Cloud
/// project.
#[derive(Schema, Deserialize)]
pub struct GoogleOAuth2Properties {
    /// Client ID of a client of the type "Web application".
    #[property(
        display(label = "Client ID"),
        input(required),
        validate(length(max = 4096))
    )]
    pub client_id: String,
    /// Client secret of the same client.
    #[property(display(label = "Client secret"), input(secret, required))]
    pub client_secret: SecretString,
    /// What the token may do.
    #[property(
        display(
            label = "Scopes",
            description = "What the token may do, for example https://www.googleapis.com/auth/drive.readonly. Nebula adds openid and email, so that it can show whose account it is."
        ),
        input(required),
        validate(items(min = 1, max = 62), unique, each(length(min = 1, max = 256)))
    )]
    pub scopes: Vec<String>,
}

/// A Google account, signed in through a client of the user's own project.
pub struct GoogleOAuth2Credential;

#[nebula_credential::credential(key = "google.oauth2")]
impl GoogleOAuth2Credential {
    type Config = GoogleOAuth2Properties;
    type Scheme = OAuth2Token;
    type State = OAuth2State;
    type Pending = OAuth2Pending;

    fn metadata() -> Metadata {
        Metadata::new(
            metadata_name!("Google"),
            "A Google account, signed in through your own Google Cloud project.",
        )
        .with_inline_icon("google")
        .with_documentation_url(
            "https://developers.google.com/identity/protocols/oauth2/web-server",
        )
    }

    fn project(state: &OAuth2State) -> OAuth2Token {
        state.token()
    }

    async fn resolve(
        _properties: &GoogleOAuth2Properties,
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<OAuth2State>, CredentialError> {
        Err(CredentialError::InteractiveRequired)
    }

    async fn begin(
        properties: &GoogleOAuth2Properties,
        ctx: &CredentialContext,
    ) -> Result<ResolveResult<OAuth2State, OAuth2Pending>, CredentialError> {
        GOOGLE.begin_login(
            &properties.client_id,
            &properties.client_secret,
            &with_scopes(&properties.scopes, &IDENTITY),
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
