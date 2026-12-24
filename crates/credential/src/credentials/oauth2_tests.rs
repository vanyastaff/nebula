use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::{DateTime, Utc};
use nebula_storage_port::SecretBytes;

use super::*;
use crate::{
    RefreshDiagnosticCode, RetryAdvice,
    error::{ProviderErrorKind, RefreshErrorKind},
    oauth2::{MAX_AUTHORIZATION_CODE_BYTES, MAX_CALLBACK_BYTES, MAX_CALLBACK_PARAMETERS},
    resolve::InteractionRequest,
    runtime::TokenPostRequest,
};
// Only the tests name these traits: `#[credential]` generates the impls via
// absolute paths.
use crate::{
    AuthPattern, Component, Credential, Interactive, RefreshExecutionMode, RefreshNotAppliedPhase,
    Refreshable,
    contract::{RefreshReauthPhase, RefreshReportKind},
    resolve::ReauthReason,
    runtime::{
        AccountRequest, AcquisitionTransport, AcquisitionTransportError, OAuthResponse,
        RefreshTransport, RefreshTransportError,
    },
};

const CALLBACK: &str = "https://app.example.com/oauth2/callback";
const TOKEN_URL: &str = "https://idp.example.com/token";
const PENDING_STATE: &str = "expected-state-of-this-login";

/// A token endpoint with one scripted answer that remembers what it was asked.
struct TokenEndpoint {
    status: u16,
    body: &'static str,
    seen: Mutex<Vec<Vec<(String, String)>>>,
    answered_at: Mutex<Option<DateTime<Utc>>>,
}

type Answer<'a, E> = Pin<Box<dyn Future<Output = Result<OAuthResponse, E>> + Send + 'a>>;

impl TokenEndpoint {
    fn answers(status: u16, body: &'static str) -> Arc<Self> {
        Arc::new(Self {
            status,
            body,
            seen: Mutex::default(),
            answered_at: Mutex::default(),
        })
    }

    /// The form of the only request, with the Basic client in front.
    fn request(&self) -> Vec<(String, String)> {
        let mut seen = self.seen.lock().expect("no test panics with this lock");
        assert_eq!(seen.len(), 1, "exactly one request is expected");
        seen.remove(0)
    }

    fn assert_not_asked(&self) {
        let seen = self.seen.lock().expect("no test panics with this lock");
        assert!(seen.is_empty(), "the provider must not have been asked");
    }

    async fn answer(&self, request: TokenPostRequest) -> OAuthResponse {
        assert_eq!(request.endpoint().expose_url().as_str(), TOKEN_URL);
        let client = request.basic_auth().map(|(id, secret)| {
            let client = format!("{}:{}", id.expose_secret(), secret.expose_secret());
            ("basic".to_owned(), client)
        });
        let form = request
            .form()
            .iter()
            .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()));
        self.seen
            .lock()
            .expect("no test panics with this lock")
            .push(client.into_iter().chain(form).collect());
        tokio::time::sleep(Duration::from_millis(5)).await;
        *self
            .answered_at
            .lock()
            .expect("no test panics with this lock") = Some(Utc::now());
        OAuthResponse::try_new(self.status, SecretBytes::new(self.body.as_bytes().to_vec()))
            .expect("a scripted answer is within the bounds")
    }
}

impl AcquisitionTransport for TokenEndpoint {
    fn post_token(&self, request: TokenPostRequest) -> Answer<'_, AcquisitionTransportError> {
        Box::pin(async move { Ok(self.answer(request).await) })
    }

    fn ask_account(&self, _request: AccountRequest) -> Answer<'_, AcquisitionTransportError> {
        Box::pin(async { Err(AcquisitionTransportError::Send) })
    }
}

impl RefreshTransport for TokenEndpoint {
    fn post_token(&self, request: TokenPostRequest) -> Answer<'_, RefreshTransportError> {
        Box::pin(async move { Ok(self.answer(request).await) })
    }
}

fn context() -> CredentialContext {
    CredentialContext::for_owner("test-user")
}

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

fn client() -> OAuth2ClientProperties {
    OAuth2ClientProperties {
        client_id: "cid".to_owned(),
        client_secret: SecretString::new("client-secret-canary"),
    }
}

fn login_properties() -> OAuth2AuthorizationCodeProperties {
    OAuth2AuthorizationCodeProperties {
        client: client(),
        auth_url: "https://idp.example.com/authorize".to_owned(),
        token_url: TOKEN_URL.to_owned(),
        scopes: Some(vec!["read".to_owned(), "write".to_owned()]),
        redirect_uri: CALLBACK.to_owned(),
        auth_style: AuthStyle::Header,
    }
}

fn machine_properties() -> OAuth2Properties {
    OAuth2Properties::ClientCredentials(OAuth2ClientCredentialsProperties {
        client: client(),
        token_url: TOKEN_URL.to_owned(),
        scopes: Some(vec!["read".to_owned(), "write".to_owned()]),
        auth_style: AuthStyle::Header,
    })
}

fn pending() -> OAuth2Pending {
    OAuth2Pending {
        token_url: TOKEN_URL.to_owned(),
        scopes: vec!["read".to_owned()],
        client_id: "cid".to_owned(),
        client_secret: SecretString::new("client-secret-canary"),
        auth_style: AuthStyle::Header,
        pkce_verifier: Some(SecretString::new("verifier")),
        state: PENDING_STATE.to_owned(),
        redirect_uri: CALLBACK.to_owned(),
    }
}

fn callback(params: &[(&str, &str)]) -> UserInput {
    UserInput::Callback {
        params: pairs(params).into_iter().collect::<HashMap<_, _>>(),
    }
}

fn valid_callback() -> UserInput {
    callback(&[("code", "the-code"), ("state", PENDING_STATE)])
}

fn stored(refresh_token: Option<&str>) -> OAuth2State {
    OAuth2State {
        access_token: SecretString::new("old-access"),
        token_type: "Bearer".to_owned(),
        refresh_token: refresh_token.map(SecretString::new),
        expires_at: Some(Utc::now()),
        scopes: vec!["read".to_owned()],
        client_id: SecretString::new("cid"),
        client_secret: SecretString::new("client-secret-canary"),
        token_url: TOKEN_URL.to_owned(),
        auth_style: AuthStyle::Header,
    }
}

async fn acquire(status: u16, body: &'static str) -> Result<OAuth2State, CredentialError> {
    let context = context().for_acquisition(TokenEndpoint::answers(status, body));
    match OAuth2Credential::resolve(&machine_properties(), &context).await? {
        StaticResolveResult::Complete(state) => Ok(state),
        _ => panic!("client credentials complete in one exchange"),
    }
}

async fn finish_login(input: &UserInput, provider: Arc<TokenEndpoint>) -> ResolveOutcome {
    OAuth2Credential::continue_resolve(&pending(), input, &context().for_acquisition(provider))
        .await
}

type ResolveOutcome = Result<ResolveResult<OAuth2State, OAuth2Pending>, CredentialError>;

fn completed(outcome: ResolveOutcome) -> OAuth2State {
    match outcome {
        Ok(ResolveResult::Complete { state, .. }) => state,
        Ok(_) => panic!("the login must be complete"),
        Err(error) => panic!("the login must succeed: {error}"),
    }
}

async fn refresh(state: &mut OAuth2State, context: &CredentialContext) -> RefreshReportKind {
    OAuth2Credential::refresh(
        state,
        RefreshAttempt::new(context, RefreshExecutionMode::Provider),
    )
    .await
    .into_kind()
}

async fn refresh_with(state: &mut OAuth2State, provider: Arc<TokenEndpoint>) -> RefreshReportKind {
    refresh(state, &context().for_refresh_critical_section(provider)).await
}

#[track_caller]
fn assert_code(error: &CredentialError, expected: &str) {
    let CredentialError::Provider(context) = error else {
        panic!("{expected} must be a provider error, got {error:?}");
    };
    assert_eq!(context.code(), Some(expected));
}

// ── Contract ───────────────────────────────────────────────────────────

// Capability membership names only the implemented provider paths.
#[expect(dead_code, reason = "the bound is the test")]
fn assert_oauth2_capabilities()
where
    OAuth2Credential: Credential + Interactive + Refreshable,
{
}

#[test]
fn the_type_registers_with_a_usable_form() {
    let mut registry = crate::CredentialRegistry::new();
    registry
        .register(&OAuth2Credential)
        .expect("valid OAuth2 definition");
    let metadata = registry
        .definition("oauth2")
        .expect("registered OAuth2 metadata");
    assert_eq!(metadata.pattern(), AuthPattern::OAuth2);

    let form = nebula_schema::schema_of::<<OAuth2Credential as Component>::Config>()
        .expect("valid OAuth2 schema");
    assert!(!form.properties().is_empty());
}

#[test]
fn an_action_gets_the_token_and_nothing_that_renews_it() {
    let token = OAuth2Credential::project(&stored(Some("refresh-canary")));

    assert_eq!(token.bearer_header().expose_secret(), "Bearer old-access");
    assert_eq!(token.scopes, ["read"]);
    assert!(token.expires_at.is_some());
    let serialized = serde_json::to_value(&token).expect("the token serializes");
    for internal in ["refresh_token", "client_id", "client_secret", "token_url"] {
        assert!(serialized.get(internal).is_none(), "{internal}");
    }
}

// ── Start of a login ───────────────────────────────────────────────────

async fn begin(
    form: OAuth2AuthorizationCodeProperties,
) -> Result<(OAuth2Pending, String), CredentialError> {
    let form = OAuth2Properties::AuthorizationCode(form);
    match OAuth2Credential::begin(&form, &context()).await? {
        ResolveResult::Pending {
            state,
            interaction: InteractionRequest::Redirect { url },
        } => Ok((state, url)),
        _ => panic!("a login must wait for the browser"),
    }
}

#[tokio::test]
async fn a_login_starts_with_an_address_and_what_finishes_it() {
    let (pending, url) = begin(login_properties())
        .await
        .expect("a valid form starts a login");

    let url = url::Url::parse(&url).expect("an absolute URL");
    let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(query["response_type"], "code");
    assert_eq!(query["client_id"], "cid");
    assert_eq!(query["redirect_uri"], CALLBACK);
    assert_eq!(query["scope"], "read write");
    assert_eq!(query["state"], pending.state);
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(
        query["code_challenge"],
        crate::generate_code_challenge(verifier(&pending))
    );
    assert!(!url.as_str().contains("client-secret-canary"));
    assert_eq!(pending.redirect_uri, CALLBACK);
    assert_eq!(pending.token_url, TOKEN_URL);
    // 128 bits in base64 take 22 characters.
    assert!(pending.state.len() >= 22);

    let (again, _) = begin(login_properties())
        .await
        .expect("a second login starts");
    assert_ne!(pending.state, again.state);
    assert_ne!(verifier(&pending), verifier(&again));
}

fn verifier(pending: &OAuth2Pending) -> &str {
    let verifier = pending.pkce_verifier.as_ref();
    verifier
        .expect("this type always uses PKCE")
        .expose_secret()
}

/// The user must not learn about these after they came back from the provider.
#[tokio::test]
async fn a_login_that_cannot_finish_does_not_start() {
    let valid = login_properties;
    let no_secret = OAuth2ClientProperties {
        client_secret: SecretString::new(""),
        ..client()
    };
    for (properties, code) in [
        (
            OAuth2AuthorizationCodeProperties {
                client: no_secret,
                ..valid()
            },
            "oauth.invalid_client",
        ),
        (
            OAuth2AuthorizationCodeProperties {
                token_url: "https://127.0.0.1/token".to_owned(),
                ..valid()
            },
            "oauth.invalid_endpoint",
        ),
        (
            OAuth2AuthorizationCodeProperties {
                auth_url: "http://idp.example.com/authorize".to_owned(),
                ..valid()
            },
            "oauth.invalid_endpoint",
        ),
        (
            OAuth2AuthorizationCodeProperties {
                scopes: Some(vec!["read write".to_owned()]),
                ..valid()
            },
            "oauth.invalid_scopes",
        ),
    ] {
        let Err(error) = begin(properties).await else {
            panic!("{code} must stop the login");
        };
        assert_code(&error, code);
    }
}

// ── End of a login ─────────────────────────────────────────────────────

#[tokio::test]
async fn a_callback_is_exchanged_for_tokens() {
    let provider = TokenEndpoint::answers(
        200,
        r#"{"access_token":"new-access","token_type":"bearer","refresh_token":"new-refresh","scope":"read,extra"}"#,
    );
    let state = completed(finish_login(&valid_callback(), Arc::clone(&provider)).await);

    assert_eq!(
        provider.request(),
        pairs(&[
            ("basic", "cid:client-secret-canary"),
            ("grant_type", "authorization_code"),
            ("code", "the-code"),
            ("redirect_uri", CALLBACK),
            ("code_verifier", "verifier"),
        ])
    );
    assert_eq!(state.access_token.expose_secret(), "new-access");
    assert_eq!(
        state
            .refresh_token
            .as_ref()
            .expect("the provider sent a refresh token")
            .expose_secret(),
        "new-refresh"
    );
    assert_eq!(state.scopes, ["read", "extra"]);
    assert_eq!(state.token_url, TOKEN_URL);
}

#[tokio::test]
async fn a_callback_of_another_login_is_refused_unasked() {
    let too_long = "A".repeat(MAX_AUTHORIZATION_CODE_BYTES + 1);
    let padding = "A".repeat(MAX_CALLBACK_BYTES);
    let names: Vec<String> = (0..MAX_CALLBACK_PARAMETERS)
        .map(|n| format!("p{n}"))
        .collect();
    let mut crowded = vec![("code", "the-code"), ("state", PENDING_STATE)];
    crowded.extend(names.iter().map(|name| (name.as_str(), "")));

    for input in [
        UserInput::Poll,
        callback(&[]),
        callback(&[("code", "the-code")]),
        callback(&[("state", PENDING_STATE)]),
        callback(&[("code", "the-code"), ("state", "another-login")]),
        callback(&[
            ("code", "the-code"),
            ("state", "expected-state-of-this-logi"),
        ]),
        callback(&[("code", ""), ("state", PENDING_STATE)]),
        callback(&[("code", "has space"), ("state", PENDING_STATE)]),
        callback(&[("code", &too_long), ("state", PENDING_STATE)]),
        callback(&[
            ("code", "the-code"),
            ("state", PENDING_STATE),
            ("padding", &padding),
        ]),
        callback(&crowded),
        // An error is only believed with the state of this login.
        callback(&[("error", "access_denied"), ("state", "another-login")]),
        callback(&[("error", "access_denied")]),
    ] {
        let provider = TokenEndpoint::answers(200, r#"{"access_token":"at"}"#);
        let outcome = finish_login(&input, Arc::clone(&provider)).await;
        assert!(matches!(outcome, Err(CredentialError::InvalidInput)));
        provider.assert_not_asked();
    }

    // An empty stored state would match an empty parameter.
    let mut empty = pending();
    empty.state.clear();
    let input = callback(&[("code", "the-code"), ("state", "")]);
    let provider = TokenEndpoint::answers(200, r#"{"access_token":"at"}"#);
    let context = context().for_acquisition(Arc::clone(&provider) as Arc<dyn AcquisitionTransport>);
    assert!(matches!(
        OAuth2Credential::continue_resolve(&empty, &input, &context).await,
        Err(CredentialError::InvalidInput)
    ));
    provider.assert_not_asked();
}

#[tokio::test]
async fn a_user_who_declines_is_told_so() {
    for (error, code) in [
        ("access_denied", "oauth.access_denied"),
        ("redirect_uri_mismatch", "oauth.redirect_uri_mismatch"),
        ("something-canary", "oauth.refused"),
    ] {
        let provider = TokenEndpoint::answers(200, r#"{"access_token":"at"}"#);
        let input = callback(&[
            ("error", error),
            ("error_description", "text-canary"),
            ("state", PENDING_STATE),
        ]);
        let Err(failure) = finish_login(&input, Arc::clone(&provider)).await else {
            panic!("{error} must end the login");
        };
        assert_code(&failure, code);
        assert!(!format!("{failure:?} {failure}").contains("canary"));
        provider.assert_not_asked();
    }
}

// ── Exchange ───────────────────────────────────────────────────────────

#[tokio::test]
async fn client_credentials_take_one_request() {
    let provider = TokenEndpoint::answers(
        200,
        r#"{"access_token":"access-canary","token_type":"Bearer","expires_in":3600,"scope":"read write"}"#,
    );
    let context = context().for_acquisition(Arc::clone(&provider) as Arc<dyn AcquisitionTransport>);
    let StaticResolveResult::Complete(state) =
        OAuth2Credential::resolve(&machine_properties(), &context)
            .await
            .expect("the grant succeeds")
    else {
        panic!("client credentials complete in one exchange");
    };
    assert_eq!(
        provider.request(),
        pairs(&[
            ("basic", "cid:client-secret-canary"),
            ("grant_type", "client_credentials"),
            ("scope", "read write"),
        ])
    );
    assert_eq!(state.access_token.expose_secret(), "access-canary");
    assert_eq!(state.scopes, ["read", "write"]);
    assert!(state.expires_at.is_some());
    assert!(!format!("{state:?}").contains("canary"));
}

#[tokio::test]
async fn a_login_in_the_browser_cannot_be_resolved_at_once() {
    let properties = OAuth2Properties::AuthorizationCode(login_properties());
    assert!(matches!(
        OAuth2Credential::resolve(&properties, &context()).await,
        Err(CredentialError::InteractiveRequired)
    ));
}

#[tokio::test]
async fn acquisition_without_a_transport_says_so() {
    assert!(matches!(
        OAuth2Credential::resolve(&machine_properties(), &context()).await,
        Err(CredentialError::AcquisitionTransportUnavailable)
    ));
}

#[tokio::test]
async fn a_refused_exchange_names_what_to_change() {
    for (status, body, code) in [
        (
            200,
            r#"{"error":"incorrect_client_credentials","error_description":"canary"}"#,
            "oauth.invalid_client",
        ),
        (401, r#"{"error":"invalid_client"}"#, "oauth.invalid_client"),
        (400, r#"{"error":"invalid_grant"}"#, "oauth.invalid_grant"),
        (400, r#"{"error":"invalid_scope"}"#, "oauth.invalid_scopes"),
        (403, r#"{"error":"access_denied"}"#, "oauth.access_denied"),
        (
            400,
            r#"{"error":"redirect_uri_mismatch"}"#,
            "oauth.redirect_uri_mismatch",
        ),
        (
            400,
            r#"{"error":"unauthorized_client"}"#,
            "oauth.grant_not_allowed",
        ),
        (
            400,
            r#"{"error":"unsupported_grant_type"}"#,
            "oauth.grant_not_allowed",
        ),
        (400, r#"{"error":"invalid_request"}"#, "oauth.refused"),
        (400, r#"{"error":"code-canary"}"#, "oauth.refused"),
        (401, "body-canary", "oauth.refused"),
        (404, "body-canary", "oauth.refused"),
        (302, "body-canary", "oauth.refused"),
    ] {
        let error = acquire(status, body)
            .await
            .expect_err("a refusal is a failure");
        assert_code(&error, code);
        assert!(!format!("{error:?} {error}").contains("canary"));
    }
}

#[tokio::test]
async fn an_exchange_without_a_clear_answer_is_not_a_refusal() {
    // A success that cannot be read may have issued tokens.
    for body in ["body-canary", r#"{"access_token":"at","token_type":"mac"}"#] {
        let error = acquire(200, body).await.expect_err("no token can be read");
        assert!(matches!(error, CredentialError::OutcomeUnknown));
    }
    for status in [429, 500, 503] {
        let error = acquire(status, r#"{"error":"invalid_client"}"#)
            .await
            .expect_err("the provider cannot answer now");
        let CredentialError::Provider(context) = &error else {
            panic!("{status} is an error of the provider, got {error:?}");
        };
        assert_eq!(
            (context.kind(), context.code()),
            (ProviderErrorKind::ServerError, None),
            "{status}"
        );
    }
}

// ── Renewal ────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_login_is_renewed_with_its_refresh_token() {
    let provider = TokenEndpoint::answers(
        200,
        r#"{"access_token":"renewed","expires_in":3600,"refresh_token":"refresh-2"}"#,
    );
    let mut state = stored(Some("refresh-1"));
    let report = refresh_with(&mut state, Arc::clone(&provider)).await;

    assert!(matches!(report, RefreshReportKind::ProviderRefreshed));
    assert_eq!(
        provider.request(),
        pairs(&[
            ("basic", "cid:client-secret-canary"),
            ("grant_type", "refresh_token"),
            ("refresh_token", "refresh-1"),
        ])
    );
    assert_eq!(state.access_token.expose_secret(), "renewed");
    assert_eq!(
        state
            .refresh_token
            .as_ref()
            .expect("a renewed login keeps a refresh token")
            .expose_secret(),
        "refresh-2"
    );
}

#[tokio::test]
async fn client_credentials_are_renewed_by_the_same_grant() {
    let mut state = acquire(
        200,
        r#"{"access_token":"first","refresh_token":"provider-extension","expires_in":1}"#,
    )
    .await
    .expect("the grant succeeds");
    for access_token in ["second", "third"] {
        let provider = TokenEndpoint::answers(
            200,
            if access_token == "second" {
                r#"{"access_token":"second","refresh_token":"provider-extension"}"#
            } else {
                r#"{"access_token":"third"}"#
            },
        );
        let report = refresh_with(&mut state, Arc::clone(&provider)).await;
        assert!(matches!(report, RefreshReportKind::ProviderRefreshed));
        assert_eq!(
            provider.request(),
            pairs(&[
                ("basic", "cid:client-secret-canary"),
                ("grant_type", "client_credentials"),
                ("scope", "read write"),
            ])
        );
        assert_eq!(state.access_token.expose_secret(), access_token);
    }
}

#[tokio::test]
async fn a_lifetime_starts_when_the_answer_is_complete() {
    let provider = TokenEndpoint::answers(200, r#"{"access_token":"renewed","expires_in":0}"#);
    let mut state = stored(Some("refresh-1"));
    refresh_with(&mut state, Arc::clone(&provider)).await;
    let answered_at = provider
        .answered_at
        .lock()
        .expect("no test panics with this lock")
        .expect("the provider answered");
    assert!(state.expires_at.expect("the answer has a lifetime") >= answered_at);
}

#[tokio::test]
async fn a_dead_grant_needs_a_new_login() {
    // Atlassian answers 403, GitHub 200 with its own code.
    for (status, body) in [
        (400, r#"{"error":"invalid_grant"}"#),
        (403, r#"{"error":"invalid_grant"}"#),
        (200, r#"{"error":"bad_refresh_token"}"#),
    ] {
        let mut state = stored(Some("refresh-1"));
        let report = refresh_with(&mut state, TokenEndpoint::answers(status, body)).await;
        assert!(
            matches!(
                report,
                RefreshReportKind::ReauthRequired {
                    reason: ReauthReason::ProviderRejected,
                    phase: RefreshReauthPhase::ProviderConfirmed,
                }
            ),
            "{status} {body}"
        );
        assert_eq!(state.access_token.expose_secret(), "old-access");
    }
}

/// The refresh token of a login survives a wrong client, client credentials are
/// nothing else.
#[tokio::test]
async fn a_wrong_client_ends_only_client_credentials() {
    let refused = || TokenEndpoint::answers(401, r#"{"error":"invalid_client"}"#);

    let mut machine = acquire(200, r#"{"access_token":"first"}"#)
        .await
        .expect("the grant succeeds");
    assert!(matches!(
        refresh_with(&mut machine, refused()).await,
        RefreshReportKind::ReauthRequired {
            reason: ReauthReason::ProviderRejected,
            phase: RefreshReauthPhase::ProviderConfirmed,
        }
    ));

    let report = refresh_with(&mut stored(Some("refresh-1")), refused()).await;
    let RefreshReportKind::NotApplied(failure) = report else {
        panic!("the provider refused, so nothing was applied");
    };
    assert_eq!(
        failure.phase(),
        RefreshNotAppliedPhase::ProviderConfirmedNotApplied
    );
    assert_eq!(failure.kind(), RefreshErrorKind::ProtocolError);
    assert_eq!(failure.retry(), RetryAdvice::Never);
    assert_eq!(
        failure.diagnostic_code().map(RefreshDiagnosticCode::as_str),
        Some("invalid_client")
    );
}

/// The claim is released and the next renewal waits or stops, but nobody has to
/// find out what the provider did.
#[tokio::test]
async fn a_refusal_without_a_known_reason_changed_nothing() {
    for (status, body, code, waits) in [
        (429, "", "temporarily_unavailable", true),
        (
            400,
            r#"{"error":"server_error"}"#,
            "temporarily_unavailable",
            true,
        ),
        (403, "<html>a gateway</html>", "no_reason", true),
        (400, r#"{"error":"code-canary"}"#, "unknown_reason", false),
    ] {
        let mut state = stored(Some("refresh-1"));
        let RefreshReportKind::NotApplied(failure) =
            refresh_with(&mut state, TokenEndpoint::answers(status, body)).await
        else {
            panic!("{status} {body} is a refusal");
        };
        assert_eq!(
            failure.phase(),
            RefreshNotAppliedPhase::ProviderConfirmedNotApplied
        );
        assert_eq!(
            failure.diagnostic_code().map(RefreshDiagnosticCode::as_str),
            Some(code)
        );
        assert_eq!(matches!(failure.retry(), RetryAdvice::After(_)), waits);
        assert_eq!(state.access_token.expose_secret(), "old-access");
    }
}

#[tokio::test]
async fn an_unclear_answer_leaves_the_outcome_unknown() {
    for (status, body) in [
        (302, ""),
        (500, r#"{"error":"invalid_grant"}"#),
        (200, r#"{"access_token":"renewed","token_type":"mac"}"#),
    ] {
        for refresh_token in ["refresh-1", "\0nebula.oauth2.client_credentials.v1"] {
            let mut state = stored(Some(refresh_token));
            let report = refresh_with(&mut state, TokenEndpoint::answers(status, body)).await;
            assert!(
                matches!(report, RefreshReportKind::OutcomeUnknown),
                "{status} {body}"
            );
            assert_eq!(state.access_token.expose_secret(), "old-access");
        }
    }
}

#[tokio::test]
async fn a_renewal_that_cannot_be_sent_is_not_sent() {
    let mut without_token = stored(None);
    assert!(matches!(
        refresh(&mut without_token, &context()).await,
        RefreshReportKind::ReauthRequired {
            reason: ReauthReason::MissingRefreshMaterial,
            phase: RefreshReauthPhase::BeforeDispatch,
        }
    ));

    let mut private = stored(Some("refresh-1"));
    "https://127.0.0.1/token".clone_into(&mut private.token_url);
    for (mut state, code) in [
        (private, "oauth.invalid_endpoint"),
        (stored(Some("has space")), "oauth.invalid_refresh_token"),
    ] {
        let provider = TokenEndpoint::answers(200, r#"{"access_token":"renewed"}"#);
        let RefreshReportKind::NotApplied(failure) =
            refresh_with(&mut state, Arc::clone(&provider)).await
        else {
            panic!("{code} must be found before the provider is asked");
        };
        assert_eq!(failure.phase(), RefreshNotAppliedPhase::BeforeDispatch);
        assert_eq!(failure.retry(), RetryAdvice::Never);
        assert_eq!(
            failure.diagnostic_code().map(RefreshDiagnosticCode::as_str),
            Some(code)
        );
        provider.assert_not_asked();
    }
}

#[tokio::test]
async fn a_renewal_without_a_transport_can_be_tried_again() {
    let report = refresh(&mut stored(Some("refresh-1")), &context()).await;
    let RefreshReportKind::NotApplied(failure) = report else {
        panic!("without a transport nothing was applied");
    };
    assert_eq!(failure.phase(), RefreshNotAppliedPhase::BeforeDispatch);
    assert_eq!(failure.kind(), RefreshErrorKind::ProviderUnavailable);
    let RetryAdvice::After(delay) = failure.retry() else {
        panic!("a runtime with a transport can renew the same credential");
    };
    assert_eq!(delay.get(), Duration::from_mins(1));
}
