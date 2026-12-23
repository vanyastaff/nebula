//! The OAuth2 credential: a login in the browser (authorization code with PKCE)
//! or a token of the application itself (client credentials).
//!
//! The user fills in the provider's addresses. What goes to those addresses and
//! what comes back is the business of the crate's `oauth2` protocol module; this
//! one holds the setup form and maps each answer to a result of the credential
//! contract.

use std::time::Duration;

use nebula_core::Context as _;
use nebula_schema::Schema;
use serde::Deserialize;
use subtle::ConstantTimeEq as _;

use crate::{
    AuthStyle, CredentialContext, Metadata, OAuth2Token, RefreshAttempt, RefreshReport,
    SecretString,
    error::{
        CredentialError, ProviderErrorContext, ProviderErrorKind, RefreshDiagnosticCode,
        RefreshErrorKind, RefreshFailureSpec, RetryAdvice, SecretFreeMessage,
    },
    oauth2::{
        OAuth2Pending, OAuth2State, Renewal,
        answer::{IssuedTokens, Refusal, TokenAnswer, UnclearAnswer, read_token_answer},
        request::{
            Authorization, Client, Grant, InvalidRequest, is_token, token_endpoint, token_request,
        },
    },
    resolve::{InteractionRequest, ResolveResult, StaticResolveResult, UserInput},
    runtime::TokenPostRequest,
};

/// Bounds on what a callback may carry.
const MAX_CALLBACK_PARAMETERS: usize = 16;
const MAX_CALLBACK_BYTES: usize = 64 * 1024;
const MAX_AUTHORIZATION_CODE_BYTES: usize = 16 * 1024;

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
        let mut token =
            OAuth2Token::new(state.access_token.clone()).with_scopes(state.scopes.clone());

        if let Some(at) = state.expires_at {
            token = token.with_expires_at(at);
        }

        token
    }

    async fn resolve(
        properties: &OAuth2Properties,
        ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<OAuth2State>, CredentialError> {
        let OAuth2Properties::ClientCredentials(properties) = properties else {
            return Err(CredentialError::InteractiveRequired);
        };
        acquire_client_credentials(properties, ctx)
            .await
            .map(StaticResolveResult::Complete)
    }

    type Pending = OAuth2Pending;

    async fn begin(
        properties: &OAuth2Properties,
        ctx: &CredentialContext,
    ) -> Result<ResolveResult<OAuth2State, OAuth2Pending>, CredentialError> {
        match properties {
            OAuth2Properties::AuthorizationCode(properties) => {
                let (state, interaction) = begin_login(properties)?;
                Ok(ResolveResult::Pending { state, interaction })
            },
            OAuth2Properties::ClientCredentials(properties) => {
                acquire_client_credentials(properties, ctx)
                    .await
                    .map(ResolveResult::Complete)
            },
        }
    }

    async fn continue_resolve(
        pending: &OAuth2Pending,
        input: &UserInput,
        ctx: &CredentialContext,
    ) -> Result<ResolveResult<OAuth2State, OAuth2Pending>, CredentialError> {
        let code = callback_code(pending, input)?;
        let request = token_request(
            &pending.token_url,
            pending.client(),
            Grant::AuthorizationCode {
                code,
                redirect_uri: &pending.redirect_uri,
                pkce_verifier: &pending.pkce_verifier,
            },
        )
        .map_err(invalid_request)?;
        let tokens = acquire_tokens(request, ctx).await?;
        Ok(ResolveResult::Complete(OAuth2State::from_login(
            pending.client(),
            &pending.token_url,
            &pending.scopes,
            tokens,
        )))
    }

    async fn refresh(state: &mut OAuth2State, attempt: RefreshAttempt<'_>) -> RefreshReport {
        let Some(renewal) = state.renewal() else {
            return attempt.missing_refresh_material();
        };
        let repeats_grant = matches!(renewal, Renewal::ClientCredentials);
        let grant = match renewal {
            Renewal::RefreshToken(token) => Grant::RefreshToken(token),
            Renewal::ClientCredentials => Grant::ClientCredentials {
                scopes: &state.scopes,
            },
        };
        let request = match token_request(&state.token_url, state.client(), grant) {
            Ok(request) => request,
            Err(invalid) => {
                return attempt.not_dispatched(refresh_failure(
                    RefreshErrorKind::ProtocolError,
                    RetryAdvice::Never,
                    invalid.code(),
                ));
            },
        };
        let Some(transport) = attempt.context().refresh_transport() else {
            return attempt.not_dispatched(refresh_failure(
                RefreshErrorKind::ProviderUnavailable,
                retry_later(),
                "oauth.transport_not_configured",
            ));
        };
        let clock = attempt.context().clock();
        let completed = match attempt.dispatch(|| transport.post_token(request)).await {
            Ok(completed) => completed,
            Err(unknown) => return unknown.into_report(),
        };
        let (response, proof) = completed.into_parts();
        match read_token_answer(&response, clock.now()) {
            TokenAnswer::Issued(tokens) => {
                state.renew(tokens);
                proof.refreshed()
            },
            TokenAnswer::Refused(Refusal::InvalidGrant) => proof.provider_rejected(),
            // This grant is nothing but the client, so only new values help.
            TokenAnswer::Refused(Refusal::InvalidClient) if repeats_grant => {
                proof.provider_rejected()
            },
            TokenAnswer::Refused(refusal) => {
                log_refusal(refusal, response.status());
                let (kind, retry) = match refusal {
                    // Nothing says that the same request will not do later.
                    Refusal::TemporarilyUnavailable | Refusal::NoReason => {
                        (RefreshErrorKind::ProviderUnavailable, retry_later())
                    },
                    _ => (RefreshErrorKind::ProtocolError, RetryAdvice::Never),
                };
                proof.confirmed_not_applied(refresh_failure(kind, retry, refusal.as_str()))
            },
            TokenAnswer::Unclear(answer) => {
                log_unclear(answer);
                proof.outcome_unknown()
            },
        }
    }
}

// ── Login ──────────────────────────────────────────────────────────────

impl OAuth2ClientProperties {
    fn client(&self, auth_style: AuthStyle) -> Client<'_> {
        Client {
            id: &self.client_id,
            secret: &self.client_secret,
            auth_style,
        }
    }
}

/// Start a login. Everything the later exchange needs is checked here, so that a
/// typing mistake shows before the user goes to the provider.
fn begin_login(
    properties: &OAuth2AuthorizationCodeProperties,
) -> Result<(OAuth2Pending, InteractionRequest), CredentialError> {
    let client = properties.client.client(properties.auth_style);
    client.validate().map_err(invalid_request)?;
    token_endpoint(&properties.token_url).map_err(invalid_request)?;

    let scopes = properties.scopes.as_deref().unwrap_or_default();
    let verifier = crate::generate_pkce_verifier();
    let state = crate::generate_random_state();
    let url = Authorization {
        auth_url: &properties.auth_url,
        client_id: client.id,
        redirect_uri: &properties.redirect_uri,
        scopes,
        state: &state,
        code_challenge: &crate::generate_code_challenge(&verifier),
    }
    .url()
    .map_err(invalid_request)?;

    let pending = OAuth2Pending {
        token_url: properties.token_url.clone(),
        scopes: scopes.to_vec(),
        client_id: client.id.to_owned(),
        client_secret: client.secret.clone(),
        auth_style: client.auth_style,
        pkce_verifier: SecretString::new(verifier),
        state,
        redirect_uri: properties.redirect_uri.clone(),
    };
    Ok((pending, InteractionRequest::Redirect { url }))
}

/// The authorization code of a callback that belongs to this login.
fn callback_code<'a>(
    pending: &OAuth2Pending,
    input: &'a UserInput,
) -> Result<&'a str, CredentialError> {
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
    let state_matches: bool = state.as_bytes().ct_eq(pending.state.as_bytes()).into();
    if pending.state.is_empty() || !state_matches {
        return Err(CredentialError::InvalidInput);
    }
    // RFC 6749 §4.1.2.1: the provider comes back with an error instead of a code
    // when the user declines, or when it does not accept the request.
    if let Some(error) = params.get("error") {
        return Err(refused(Refusal::from_code(error)));
    }
    params
        .get("code")
        .map(String::as_str)
        .filter(|code| code.len() <= MAX_AUTHORIZATION_CODE_BYTES && is_token(code))
        .ok_or(CredentialError::InvalidInput)
}

async fn acquire_client_credentials(
    properties: &OAuth2ClientCredentialsProperties,
    ctx: &CredentialContext,
) -> Result<OAuth2State, CredentialError> {
    let client = properties.client.client(properties.auth_style);
    let scopes = properties.scopes.as_deref().unwrap_or_default();
    let request = token_request(
        &properties.token_url,
        client,
        Grant::ClientCredentials { scopes },
    )
    .map_err(invalid_request)?;
    let tokens = acquire_tokens(request, ctx).await?;
    Ok(OAuth2State::from_client_credentials(
        client,
        &properties.token_url,
        scopes,
        tokens,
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

// ── Failures ───────────────────────────────────────────────────────────

fn log_unclear(answer: UnclearAnswer) {
    tracing::warn!(
        http.status = answer.status,
        problem = answer.problem,
        "OAuth2 token endpoint answered neither a token nor a known refusal"
    );
}

fn log_refusal(refusal: Refusal, status: u16) {
    tracing::warn!(
        http.status = status,
        refusal = refusal.as_str(),
        "OAuth2 token endpoint refused the request"
    );
}

/// The login may work later, as it is.
fn unavailable() -> CredentialError {
    CredentialError::Provider(Box::new(ProviderErrorContext::new(
        ProviderErrorKind::ServerError,
        SecretFreeMessage::new("the provider cannot answer the OAuth2 request now"),
    )))
}

fn invalid_request(invalid: InvalidRequest) -> CredentialError {
    CredentialError::Provider(Box::new(
        ProviderErrorContext::new(
            ProviderErrorKind::Schema,
            SecretFreeMessage::new(match invalid {
                InvalidRequest::Client => "the OAuth2 client ID or secret is empty or too long",
                InvalidRequest::Endpoint => "an OAuth2 endpoint cannot be used",
                InvalidRequest::Scopes => "an OAuth2 scope cannot be used",
                InvalidRequest::RefreshToken => "the OAuth2 refresh token cannot be used",
            }),
        )
        .with_code(invalid.code()),
    ))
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
    CredentialError::Provider(Box::new(
        ProviderErrorContext::new(
            kind,
            SecretFreeMessage::new("the provider refused the OAuth2 request"),
        )
        .with_code(code),
    ))
}

fn retry_later() -> RetryAdvice {
    crate::RetryDelay::new(Duration::from_mins(1)).map_or(RetryAdvice::Never, RetryAdvice::After)
}

fn refresh_failure(
    kind: RefreshErrorKind,
    retry: RetryAdvice,
    diagnostic_code: &str,
) -> RefreshFailureSpec {
    let failure = RefreshFailureSpec::new(kind, retry);
    match RefreshDiagnosticCode::parse(diagnostic_code) {
        Ok(code) => failure.with_diagnostic_code(code),
        // A constant that stops parsing must cost the diagnostic, not the proof.
        Err(_) => failure,
    }
}

#[cfg(test)]
#[path = "oauth2_tests.rs"]
mod tests;
