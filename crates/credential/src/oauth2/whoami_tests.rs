use std::{future::Future, pin::Pin, sync::Arc};

use nebula_storage_port::SecretBytes;

use super::*;
use crate::{
    SecretString,
    runtime::{AcquisitionTransport, AcquisitionTransportError, TokenPostRequest},
};

const GITHUB: OAuth2Whoami<'static> =
    OAuth2Whoami::get("https://api.acme.example/user?key=url-canary", "login");

fn response(status: u16, body: &str) -> OAuthResponse {
    OAuthResponse::try_new(status, SecretBytes::new(body.as_bytes().to_vec()))
        .expect("a short answer")
}

fn read(status: u16, body: &str) -> Result<TestResult, CredentialError> {
    read_answer(&response(status, body), "login")
}

/// The name in the answer to a check that passed.
#[track_caller]
fn name(outcome: Result<TestResult, CredentialError>) -> Option<String> {
    match outcome {
        Ok(TestResult::Success { account }) => account.map(String::from),
        other => panic!("the token works, got {other:?}"),
    }
}

/// Answers one kind of request, and only if it carries the token.
struct Service {
    posts: bool,
    answer: Option<(u16, &'static str)>,
}

type Answer<'a> =
    Pin<Box<dyn Future<Output = Result<OAuthResponse, AcquisitionTransportError>> + Send + 'a>>;

impl AcquisitionTransport for Service {
    fn post_token(&self, _request: TokenPostRequest) -> Answer<'_> {
        panic!("a check asks for no token");
    }

    fn ask_account(&self, request: AccountRequest) -> Answer<'_> {
        assert_eq!(request.posts(), self.posts);
        assert_eq!(request.access_token().expose_secret(), "token-canary");
        assert_eq!(
            request.endpoint().expose_url().as_str(),
            "https://api.acme.example/user?key=url-canary"
        );
        assert!(!format!("{request:?}").contains("canary"));
        let answer = self
            .answer
            .map(|(status, body)| response(status, body))
            .ok_or(AcquisitionTransportError::Send);
        Box::pin(async move { answer })
    }
}

fn token() -> OAuth2Token {
    OAuth2Token::new(SecretString::new("token-canary"))
}

fn context(service: Service) -> CredentialContext {
    CredentialContext::for_owner("owner").for_acquisition(Arc::new(service))
}

#[tokio::test]
async fn the_service_is_asked_with_the_token() {
    let answer = Some((200, r#"{"login":"octocat","id":1}"#));
    let service = Service {
        posts: false,
        answer,
    };
    let outcome = GITHUB.test(&token(), &context(service)).await;
    assert_eq!(name(outcome).as_deref(), Some("octocat"));

    let service = Service {
        posts: true,
        answer,
    };
    let whoami = OAuth2Whoami::post(GITHUB.url, "login");
    let outcome = whoami.test(&token(), &context(service)).await;
    assert_eq!(name(outcome).as_deref(), Some("octocat"));
    assert!(!format!("{whoami:?}").contains("canary"));
}

#[tokio::test]
async fn a_check_without_an_answer_says_nothing_about_the_token() {
    let service = Service {
        posts: false,
        answer: None,
    };
    let Err(CredentialError::Provider(error)) = GITHUB.test(&token(), &context(service)).await
    else {
        panic!("no answer is no verdict");
    };
    assert_eq!(error.kind(), ProviderErrorKind::Network);

    let ctx = CredentialContext::for_owner("owner");
    assert!(matches!(
        GITHUB.test(&token(), &ctx).await,
        Err(CredentialError::AcquisitionTransportUnavailable)
    ));
}

#[test]
fn an_answer_without_a_usable_name_still_proves_the_token() {
    for body in [
        "{}",
        r#"{"login":null}"#,
        r#"{"login":7}"#,
        r#"{"login":""}"#,
        r#"{"login":"a\u202eb"}"#,
    ] {
        assert_eq!(name(read(200, body)), None, "{body}");
    }
    assert_eq!(
        name(read(200, r#"{"ok":true,"login":"Acme"}"#)).as_deref(),
        Some("Acme")
    );
}

#[test]
fn a_refusal_names_its_reason() {
    for (status, body, code) in [
        (
            401,
            "Bad credentials",
            TestFailureCode::AuthenticationRejected,
        ),
        (403, "{}", TestFailureCode::PermissionDenied),
        (
            200,
            r#"{"ok":false,"error":"invalid_auth"}"#,
            TestFailureCode::AuthenticationRejected,
        ),
        (
            200,
            r#"{"ok":false,"error":"token_revoked"}"#,
            TestFailureCode::AuthenticationRejected,
        ),
        (
            200,
            r#"{"ok":false,"error":"account_inactive"}"#,
            TestFailureCode::AccountRestricted,
        ),
        (
            200,
            r#"{"ok":false,"error":"missing_scope"}"#,
            TestFailureCode::PermissionDenied,
        ),
    ] {
        match read(status, body) {
            Ok(TestResult::Failed { code: actual }) => assert_eq!(actual, code, "{status} {body}"),
            other => panic!("{status} {body} is a refusal, got {other:?}"),
        }
    }
}

#[test]
fn an_answer_about_the_service_says_nothing_about_the_token() {
    for (status, body, kind) in [
        (200, "<html>canary</html>", ProviderErrorKind::Schema),
        (200, r#"["canary"]"#, ProviderErrorKind::Schema),
        (302, "", ProviderErrorKind::ServerError),
        (
            403,
            r#"{"message":"API rate limit exceeded for user ID canary."}"#,
            ProviderErrorKind::RateLimit,
        ),
        (404, "canary", ProviderErrorKind::ServerError),
        (429, "canary", ProviderErrorKind::RateLimit),
        (503, "canary", ProviderErrorKind::ServerError),
        (
            200,
            r#"{"ok":false,"error":"ratelimited"}"#,
            ProviderErrorKind::ServerError,
        ),
        (
            200,
            r#"{"ok":false,"error":"canary"}"#,
            ProviderErrorKind::ServerError,
        ),
        (200, r#"{"ok":false}"#, ProviderErrorKind::ServerError),
    ] {
        let Err(error) = read(status, body) else {
            panic!("{status} {body} is no verdict");
        };
        assert!(!format!("{error} {error:?}").contains("canary"));
        let CredentialError::Provider(error) = error else {
            panic!("the provider is at fault, got {error:?}");
        };
        assert_eq!(error.kind(), kind, "{status} {body}");
    }
}
