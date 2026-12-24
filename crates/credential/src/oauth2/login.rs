//! From a form to issued tokens: the login in the browser, and the grant that
//! needs none.

use nebula_core::Context as _;
use subtle::ConstantTimeEq as _;

use super::{
    OAuth2Pending, OAuth2Service, OAuth2State,
    answer::{IssuedTokens, Refusal, TokenAnswer, read_token_answer},
    log_refusal, log_unclear,
    request::{
        Authorization, Client, Grant, InvalidRequest, is_token, token_endpoint, token_request,
    },
};
use crate::{
    CredentialContext, SecretString,
    error::{CredentialError, ProviderErrorContext, ProviderErrorKind, SecretFreeMessage},
    resolve::{InteractionRequest, ResolveResult, UserInput},
    runtime::TokenPostRequest,
};

/// Bounds on what a callback may carry.
pub(crate) const MAX_CALLBACK_PARAMETERS: usize = 16;
pub(crate) const MAX_CALLBACK_BYTES: usize = 64 * 1024;
pub(crate) const MAX_AUTHORIZATION_CODE_BYTES: usize = 16 * 1024;

impl OAuth2Service<'_> {
    /// Start a login of the application `client_id`: the answer is the address
    /// to open in the browser, which comes back to the callback address of this
    /// deployment.
    ///
    /// # Errors
    ///
    /// [`CredentialError::Provider`] with a code that names what to change: a
    /// value of the form, or the callback address the deployment did not set.
    pub fn begin_login(
        self,
        client_id: &str,
        client_secret: &SecretString,
        scopes: &[String],
        ctx: &CredentialContext,
    ) -> Result<ResolveResult<OAuth2State, OAuth2Pending>, CredentialError> {
        let redirect_uri = ctx.callback_url().ok_or_else(|| {
            coded(
                ProviderErrorKind::Other,
                "the deployment has no address for OAuth2 callbacks",
                "oauth.callback_url_not_configured",
            )
        })?;
        self.begin_login_at(redirect_uri, client_id, client_secret, scopes)
    }

    /// As [`begin_login`](Self::begin_login), coming back to `redirect_uri`.
    ///
    /// Everything the later exchange needs is checked here, so that a typing
    /// mistake shows before the user goes to the provider.
    pub(crate) fn begin_login_at(
        self,
        redirect_uri: &str,
        client_id: &str,
        client_secret: &SecretString,
        scopes: &[String],
    ) -> Result<ResolveResult<OAuth2State, OAuth2Pending>, CredentialError> {
        let client = Client {
            id: client_id,
            secret: client_secret,
            auth_style: self.auth_style,
        };
        client.validate().map_err(invalid_request)?;
        token_endpoint(self.token_url).map_err(invalid_request)?;

        let verifier = self.uses_pkce.then(crate::generate_pkce_verifier);
        let code_challenge = verifier.as_deref().map(crate::generate_code_challenge);
        let state = crate::generate_random_state();
        let url = Authorization {
            auth_url: self.auth_url,
            client_id,
            redirect_uri,
            scopes,
            scope_separator: self.scope_separator,
            state: &state,
            code_challenge: code_challenge.as_deref(),
        }
        .url()
        .map_err(invalid_request)?;

        Ok(ResolveResult::Pending {
            state: OAuth2Pending {
                token_url: self.token_url.to_owned(),
                scopes: scopes.to_vec(),
                client_id: client_id.to_owned(),
                client_secret: client_secret.clone(),
                auth_style: self.auth_style,
                pkce_verifier: verifier.map(SecretString::new),
                state,
                redirect_uri: redirect_uri.to_owned(),
            },
            interaction: InteractionRequest::Redirect { url },
        })
    }
}

impl OAuth2Pending {
    /// Exchange the code of the callback for tokens.
    ///
    /// The result names the account if the service sent an ID token, which the
    /// scope `openid` asks for.
    ///
    /// # Errors
    ///
    /// [`CredentialError::InvalidInput`] when the callback does not belong to
    /// this login, [`CredentialError::Provider`] when the service refused it, and
    /// [`CredentialError::OutcomeUnknown`] when the answer says neither.
    pub async fn finish_login(
        &self,
        input: &UserInput,
        ctx: &CredentialContext,
    ) -> Result<ResolveResult<OAuth2State, Self>, CredentialError> {
        let grant = Grant::AuthorizationCode {
            code: self.callback_code(input)?,
            redirect_uri: &self.redirect_uri,
            pkce_verifier: self.pkce_verifier.as_ref(),
        };
        let request =
            token_request(&self.token_url, self.client(), grant).map_err(invalid_request)?;
        let mut tokens = acquire_tokens(request, ctx).await?;
        let account = tokens.account.take();
        Ok(ResolveResult::Complete {
            state: OAuth2State::from_login(self.client(), &self.token_url, &self.scopes, tokens),
            account,
        })
    }

    /// The authorization code of a callback that belongs to this login.
    fn callback_code<'i>(&self, input: &'i UserInput) -> Result<&'i str, CredentialError> {
        let UserInput::Callback { params } = input else {
            return Err(CredentialError::InvalidInput);
        };
        let bytes = params.iter().fold(0_usize, |total, (name, value)| {
            total.saturating_add(name.len()).saturating_add(value.len())
        });
        if params.len() > MAX_CALLBACK_PARAMETERS || bytes > MAX_CALLBACK_BYTES {
            return Err(CredentialError::InvalidInput);
        }
        let state = params.get("state").ok_or(CredentialError::InvalidInput)?;
        let state_matches: bool = state.as_bytes().ct_eq(self.state.as_bytes()).into();
        if self.state.is_empty() || !state_matches {
            return Err(CredentialError::InvalidInput);
        }
        // RFC 6749 §4.1.2.1: the provider comes back with an error instead of a
        // code when the user declines, or when it does not accept the request.
        if let Some(error) = params.get("error") {
            return Err(refused(Refusal::from_code(error)));
        }
        params
            .get("code")
            .map(String::as_str)
            .filter(|code| code.len() <= MAX_AUTHORIZATION_CODE_BYTES && is_token(code))
            .ok_or(CredentialError::InvalidInput)
    }
}

/// Ask for a token of the application itself.
pub(crate) async fn client_credentials(
    token_url: &str,
    client: Client<'_>,
    scopes: &[String],
    ctx: &CredentialContext,
) -> Result<OAuth2State, CredentialError> {
    let request = token_request(token_url, client, Grant::ClientCredentials { scopes })
        .map_err(invalid_request)?;
    let tokens = acquire_tokens(request, ctx).await?;
    Ok(OAuth2State::from_client_credentials(
        client, token_url, scopes, tokens,
    ))
}

async fn acquire_tokens(
    request: TokenPostRequest,
    ctx: &CredentialContext,
) -> Result<IssuedTokens, CredentialError> {
    let transport = ctx
        .acquisition_transport()
        .ok_or(CredentialError::AcquisitionTransportUnavailable)?;
    tracing::debug!("dispatching OAuth2 credential acquisition");
    let response = transport
        .post_token(request)
        .await
        .map_err(|_| CredentialError::OutcomeUnknown)?;
    match read_token_answer(&response, ctx.clock().now()) {
        TokenAnswer::Issued(tokens) => Ok(tokens),
        TokenAnswer::Refused(refusal) => {
            log_refusal(refusal, response.status());
            Err(refused(refusal))
        },
        TokenAnswer::Unclear(answer) => {
            log_unclear(answer);
            Err(match answer.status {
                200..300 => CredentialError::OutcomeUnknown,
                500.. => unavailable(),
                // A redirect, which is never followed: the address is wrong.
                _ => refused(Refusal::NoReason),
            })
        },
    }
}

/// The login may work later, as it is.
fn unavailable() -> CredentialError {
    CredentialError::Provider(Box::new(ProviderErrorContext::new(
        ProviderErrorKind::ServerError,
        SecretFreeMessage::new("the provider cannot answer the OAuth2 request now"),
    )))
}

/// A login that does not work until somebody changes what `code` names.
fn coded(kind: ProviderErrorKind, message: &'static str, code: &'static str) -> CredentialError {
    CredentialError::Provider(Box::new(
        ProviderErrorContext::new(kind, SecretFreeMessage::new(message)).with_code(code),
    ))
}

fn invalid_request(invalid: InvalidRequest) -> CredentialError {
    let message = match invalid {
        InvalidRequest::Client => "the OAuth2 client ID or secret is empty or too long",
        InvalidRequest::Endpoint => "an OAuth2 endpoint cannot be used",
        InvalidRequest::Scopes => "an OAuth2 scope cannot be used",
        InvalidRequest::RefreshToken => "the OAuth2 refresh token cannot be used",
    };
    coded(ProviderErrorKind::Schema, message, invalid.code())
}

/// A login that the provider refused.
fn refused(refusal: Refusal) -> CredentialError {
    let (kind, code) = match refusal {
        Refusal::TemporarilyUnavailable => return unavailable(),
        Refusal::AccessDenied => (ProviderErrorKind::Auth, "oauth.access_denied"),
        Refusal::InvalidClient => (ProviderErrorKind::Auth, "oauth.invalid_client"),
        Refusal::InvalidGrant => (ProviderErrorKind::InvalidGrant, "oauth.invalid_grant"),
        Refusal::InvalidScope => (ProviderErrorKind::Auth, "oauth.invalid_scopes"),
        Refusal::RedirectUriMismatch => (ProviderErrorKind::Auth, "oauth.redirect_uri_mismatch"),
        Refusal::UnauthorizedClient | Refusal::UnsupportedGrantType => {
            (ProviderErrorKind::Auth, "oauth.grant_not_allowed")
        },
        Refusal::InvalidRequest | Refusal::UnknownReason | Refusal::NoReason => {
            (ProviderErrorKind::Auth, "oauth.refused")
        },
    };
    coded(kind, "the provider refused the OAuth2 request", code)
}
