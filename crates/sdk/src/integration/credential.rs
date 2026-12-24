//! Credential contracts used by integration authors.
//!
//! [`BearerTokenCredential`] is the built-in bearer token a resource declares
//! as `CredentialSlot<BearerTokenCredential>`; its guard projects a
//! `SecretToken`.
//!
//! # The account of a service
//!
//! A service that signs users in with OAuth2 gets a type of its own: a form with
//! the application the user registered there, and an [`OAuth2Service`] with the
//! service's addresses. A plugin contributes it from `Plugin::credentials`. The
//! service sends the browser back to the callback address of the deployment.
//!
//! ```
//! use nebula_sdk::integration::credential::{
//!     OAuth2Pending, OAuth2Service, OAuth2State, RefreshAttempt, RefreshReport,
//!     ResolveResult, StaticResolveResult, UserInput,
//! };
//! use nebula_sdk::prelude::*;
//!
//! const ACME: OAuth2Service<'static> = OAuth2Service::new(
//!     "https://acme.example/oauth/authorize",
//!     "https://acme.example/oauth/token",
//! );
//!
//! #[derive(Schema, serde::Deserialize)]
//! pub struct AcmeProperties {
//!     #[property(display(label = "Client ID"), input(required))]
//!     pub client_id: String,
//!     #[property(display(label = "Client secret"), input(secret, required))]
//!     pub client_secret: SecretString,
//!     #[property(display(label = "Scopes"))]
//!     pub scopes: Option<Vec<String>>,
//! }
//!
//! pub struct AcmeCredential;
//!
//! #[credential(key = "acme.oauth2")]
//! impl AcmeCredential {
//!     type Config = AcmeProperties;
//!     type Scheme = OAuth2Token;
//!     type State = OAuth2State;
//!     type Pending = OAuth2Pending;
//!
//!     fn metadata() -> Metadata {
//!         Metadata::new(metadata_name!("Acme"), "An Acme account.")
//!     }
//!
//!     fn project(state: &OAuth2State) -> OAuth2Token {
//!         state.token()
//!     }
//!
//!     async fn resolve(
//!         _properties: &AcmeProperties,
//!         _ctx: &CredentialContext,
//!     ) -> Result<StaticResolveResult<OAuth2State>, CredentialError> {
//!         Err(CredentialError::InteractiveRequired)
//!     }
//!
//!     async fn begin(
//!         properties: &AcmeProperties,
//!         ctx: &CredentialContext,
//!     ) -> Result<ResolveResult<OAuth2State, OAuth2Pending>, CredentialError> {
//!         let scopes = properties.scopes.as_deref().unwrap_or_default();
//!         ACME.begin_login(&properties.client_id, &properties.client_secret, scopes, ctx)
//!     }
//!
//!     async fn continue_resolve(
//!         pending: &OAuth2Pending,
//!         input: &UserInput,
//!         ctx: &CredentialContext,
//!     ) -> Result<ResolveResult<OAuth2State, OAuth2Pending>, CredentialError> {
//!         pending.finish_login(input, ctx).await
//!     }
//!
//!     async fn refresh(state: &mut OAuth2State, attempt: RefreshAttempt<'_>) -> RefreshReport {
//!         state.refresh(attempt).await
//!     }
//! }
//! ```

pub use nebula_credential::{
    AuthStyle, BearerTokenCredential, Component, Credential, Metadata, OAuth2Pending,
    OAuth2Service, OAuth2State, RefreshAttempt, RefreshReport, ResolveResult, StaticResolveResult,
    TestFailureCode, TestResult, UserInput,
};
