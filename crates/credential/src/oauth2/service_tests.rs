use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};

use nebula_storage_port::SecretBytes;

use super::*;
use crate::{
    CredentialContext, CredentialError, OAuth2Pending, SecretString,
    resolve::{InteractionRequest, ResolveResult, UserInput},
    runtime::{
        AccountRequest, AcquisitionTransport, AcquisitionTransportError, OAuthResponse,
        TokenPostRequest,
    },
};

const SERVICE: OAuth2Service<'static> = OAuth2Service::new(
    "https://acme.example/authorize",
    "https://acme.example/token?tenant=url-canary",
);

fn context() -> CredentialContext {
    CredentialContext::for_owner("owner").with_callback_url("https://nebula.example/callback")
}

fn begin(service: OAuth2Service<'_>) -> (OAuth2Pending, HashMap<String, String>) {
    let scopes = ["read".to_owned(), "write".to_owned()];
    let secret = SecretString::new("secret");
    let Ok(ResolveResult::Pending {
        state,
        interaction: InteractionRequest::Redirect { url },
    }) = service.begin_login("app", &secret, &scopes, &context())
    else {
        panic!("a login waits for the browser");
    };
    let url = url::Url::parse(&url).expect("an absolute URL");
    (state, url.query_pairs().into_owned().collect())
}

/// Issues a token and keeps the names of the fields it was sent.
#[derive(Default)]
struct Issuer(Mutex<Vec<String>>);

impl AcquisitionTransport for Issuer {
    fn post_token(
        &self,
        request: TokenPostRequest,
    ) -> Pin<Box<dyn Future<Output = Result<OAuthResponse, AcquisitionTransportError>> + Send + '_>>
    {
        let names = request.form().iter().map(|(name, _)| name.clone());
        *self.0.lock().expect("no test panics with this lock") = names.collect();
        let body = SecretBytes::new(br#"{"access_token":"issued"}"#.to_vec());
        Box::pin(async move { Ok(OAuthResponse::try_new(200, body).expect("a short answer")) })
    }

    fn ask_account(
        &self,
        _request: AccountRequest,
    ) -> Pin<Box<dyn Future<Output = Result<OAuthResponse, AcquisitionTransportError>> + Send + '_>>
    {
        panic!("a login asks for tokens only");
    }
}

async fn fields_of_the_exchange(pending: &OAuth2Pending) -> Vec<String> {
    let issuer = Arc::new(Issuer::default());
    let ctx = context().for_acquisition(Arc::clone(&issuer) as Arc<dyn AcquisitionTransport>);
    let params = HashMap::from([
        ("code".to_owned(), "code".to_owned()),
        ("state".to_owned(), pending.state.clone()),
    ]);
    let done = pending
        .finish_login(&UserInput::Callback { params }, &ctx)
        .await;
    assert!(matches!(done, Ok(ResolveResult::Complete { .. })));
    issuer
        .0
        .lock()
        .expect("no test panics with this lock")
        .clone()
}

#[tokio::test]
async fn a_login_comes_back_to_the_deployment() {
    let (pending, query) = begin(SERVICE);
    assert_eq!(query["redirect_uri"], "https://nebula.example/callback");
    assert_eq!(query["scope"], "read write");
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(pending.auth_style, AuthStyle::Header);
    assert_eq!(
        fields_of_the_exchange(&pending).await,
        ["grant_type", "code", "redirect_uri", "code_verifier"]
    );
}

#[test]
fn a_deployment_without_a_callback_address_says_so() {
    let ctx = CredentialContext::for_owner("owner");
    let secret = SecretString::new("secret");
    let Err(CredentialError::Provider(error)) = SERVICE.begin_login("app", &secret, &[], &ctx)
    else {
        panic!("there is no address to come back to");
    };
    assert_eq!(error.code(), Some("oauth.callback_url_not_configured"));
}

#[tokio::test]
async fn a_service_without_pkce_gets_none_of_its_parameters() {
    let (pending, query) = begin(SERVICE.without_pkce());
    assert!(!query.contains_key("code_challenge"));
    assert!(!query.contains_key("code_challenge_method"));
    assert!(!query["state"].is_empty());
    assert_eq!(
        fields_of_the_exchange(&pending).await,
        ["grant_type", "code", "redirect_uri"]
    );
}

#[test]
fn the_ways_of_a_service_reach_its_login() {
    let service = SERVICE
        .with_comma_separated_scopes()
        .with_auth_style(AuthStyle::PostBody);
    let (pending, query) = begin(service);
    assert_eq!(query["scope"], "read,write");
    assert_eq!(pending.auth_style, AuthStyle::PostBody);
    assert_eq!(pending.scopes, ["read", "write"]);
    assert!(!format!("{service:?}").contains("canary"));
}
