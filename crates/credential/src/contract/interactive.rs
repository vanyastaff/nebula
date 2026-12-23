//! `Interactive` sub-trait — credentials with multi-step resolve flows.
//!
//! Per Tech Spec §15.4 capability sub-trait split — closes
//! security-lead findings N1 + N3 + N5 by eliminating the
//! silent-downgrade vector at the type level.
//!
//! In the pre-§15.4 shape `Credential` carried a `const INTERACTIVE: bool
//! = false` flag plus a defaulted [`continue_resolve`] body that returned
//! `Err(CredentialError::NotInteractive)`. A plugin author setting
//! `const INTERACTIVE = true` while forgetting to override
//! `continue_resolve` produced a credential that *declared* interactive
//! capability but silently rejected callbacks at runtime — the engine
//! treated the failure as an ordinary error, no diagnostic surfaced the
//! authoring mistake. The sub-trait variant in this module makes the
//! mistake structurally impossible: only credentials that explicitly
//! `impl Interactive` can route through interactive dispatch, and the
//! [`Interactive::Pending`] associated type, [`Interactive::begin`], and
//! [`Interactive::continue_resolve`] are all required (no defaulted bodies).
//!
//! The `Pending` associated type lives here, *not* on the base
//! [`Credential`] trait — non-interactive credentials need no `Pending`
//! companion type. Interactive credentials begin through [`Interactive::begin`]
//! and continue through [`Interactive::continue_resolve`], both returning
//! `ResolveResult<Self::State, Self::Pending>` with the typed pending
//! state.
//!
//! [`continue_resolve`]: Interactive::continue_resolve
//! [`Credential`]: crate::Credential
//! [`Credential::resolve`]: crate::Credential::resolve

use std::future::Future;

use crate::{
    Credential, CredentialContext, PendingState,
    error::CredentialError,
    resolve::{ResolveResult, UserInput},
};

/// Credentials that require multi-step interactive resolution
/// (OAuth2 authorize-to-callback, out-of-band challenge, multi-step chain).
///
/// Static credentials (API keys, basic auth) do **not** implement this
/// trait. Interactive variants enter through [`Self::begin`] and continue
/// through [`Self::continue_resolve`] with a typed [`Self::Pending`]
/// companion. The framework persists typed pending state via
/// [`PendingStateStore`](crate::pending_store::PendingStateStore)
/// (encrypted, TTL-bounded, single-use) and surfaces it on subsequent
/// continuation calls.
///
/// # Examples
///
/// ```
/// use nebula_credential::{
///     Component, Credential, CredentialContext, Metadata, kind, Interactive,
///     OAuth2Pending, SecretString, scheme::SecretToken,
/// };
/// use nebula_credential::error::CredentialError;
/// use nebula_credential::resolve::{ResolveResult, StaticResolveResult, UserInput};
/// use nebula_core::credential_key;
///
/// struct OAuth2Cred;
///
/// # impl Component for OAuth2Cred {
/// #     type Kind = kind::Credential;
/// #     type Config = serde_json::Value;
/// #
/// #     const KEY: &'static str = "oauth2_cred";
/// #
/// #     fn metadata() -> Metadata {
/// #         Metadata::new(nebula_credential::metadata_name!("OAuth2"), "demo",
/// #         )
/// #     }
/// # }
/// #
/// # impl Credential for OAuth2Cred {
/// #     type Scheme = SecretToken;
/// #     type State = SecretToken;
/// #     fn project(state: &SecretToken) -> SecretToken { state.clone() }
/// #     async fn resolve(
/// #         _properties: &Self::Config,
/// #         _ctx: &CredentialContext,
/// #     ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
/// #         Ok(StaticResolveResult::Complete(SecretToken::new(SecretString::new(""))))
/// #     }
/// # }
/// impl Interactive for OAuth2Cred {
///     // Typed pending state retained with TTL/single-use semantics between
///     // `resolve()` and `continue_resolve()`. The current first-party adapter
///     // is ephemeral memory; a durable adapter must encrypt at rest.
///     type Pending = OAuth2Pending;
///
///     async fn begin(
///         _properties: &Self::Config,
///         _ctx: &CredentialContext,
///     ) -> Result<ResolveResult<SecretToken, OAuth2Pending>, CredentialError> {
///         Ok(ResolveResult::Complete {
///             state: SecretToken::new(SecretString::new("access-token")),
///             account: None,
///         })
///     }
///
///     async fn continue_resolve(
///         pending: &OAuth2Pending,
///         input: &UserInput,
///         _ctx: &CredentialContext,
///     ) -> Result<ResolveResult<SecretToken, OAuth2Pending>, CredentialError> {
///         // Validate the callback against the stored anti-CSRF state, then
///         // exchange the authorization code for an access token.
///         let _ = (pending, input);
///         Ok(ResolveResult::Complete {
///             state: SecretToken::new(SecretString::new("access-token")),
///             account: None,
///         })
///     }
/// }
///
/// // Interactive capability is encoded by trait membership.
/// fn assert_interactive<C: Interactive>() {}
/// assert_interactive::<OAuth2Cred>();
/// ```
///
/// [`Credential::resolve`]: crate::Credential::resolve
pub trait Interactive: Credential {
    /// Typed pending state for interactive flows.
    ///
    /// Held in encrypted storage between `resolve()` and
    /// `continue_resolve()`; carries flow-specific data (PKCE verifier,
    /// one-time code, anti-CSRF state) that must not leak into URLs or
    /// callback parameters.
    type Pending: PendingState;

    /// Begin interactive acquisition from already validated typed properties.
    ///
    /// This method has no default. Advertising `Interactive` therefore proves
    /// that the credential supplies both a typed kickoff and continuation.
    fn begin(
        properties: &Self::Config,
        ctx: &CredentialContext,
    ) -> impl Future<Output = Result<ResolveResult<Self::State, Self::Pending>, CredentialError>> + Send
    where
        Self: Sized;

    /// Continue interactive resolve after the user completes
    /// interaction.
    ///
    /// The framework loads and consumes the typed
    /// [`PendingState`] before calling this method —
    /// credential authors never call `store_pending()` or
    /// `consume_pending()` directly.
    ///
    /// Returns `Complete(state)` when the flow finishes, `Pending { state,
    /// interaction }` to continue with another interactive step (typed
    /// pending state is re-stored), or `Retry { after }` to ask the
    /// framework to poll again after the given delay.
    fn continue_resolve(
        pending: &Self::Pending,
        input: &UserInput,
        ctx: &CredentialContext,
    ) -> impl Future<Output = Result<ResolveResult<Self::State, Self::Pending>, CredentialError>> + Send
    where
        Self: Sized;
}
