//! The credential that an option source of a form works with.

use std::ops::Deref;

use nebula_schema::{SourceAccess, SourceGrant};

use crate::{Credential, CredentialGuard, ErasedCredentialGuard};

/// What an option or field source gets when it lists the data of an account: the
/// credential of type `C` that the node or the resource was given.
///
/// ```
/// use nebula_credential::{BearerTokenCredential, WithCredential};
/// use nebula_schema::{LoaderContext, LoaderResult, OptionSource, SelectOption, ValidationError};
///
/// struct Channels;
///
/// impl OptionSource for Channels {
///     type Access = WithCredential<BearerTokenCredential>;
///     const KEY: &'static str = "chat.channels";
///
///     async fn load(
///         context: LoaderContext<Self::Access>,
///     ) -> Result<LoaderResult<SelectOption>, ValidationError> {
///         let token = context.access.token();
///         // Ask the service for the channels that `token` can see.
///         # let _ = token;
///         Ok(vec![SelectOption::new("C1", "general")].into())
///     }
/// }
/// ```
///
/// It reads as the credential's [`Scheme`](Credential::Scheme) and is erased from
/// memory when it is dropped. The form and the browser never get it. Admission
/// refuses an action or a resource without a slot for a `C`, and one with several.
/// A credential that has a list of [`AllowedHosts`](crate::AllowedHosts) is not given
/// to a source, because nothing says where a source sends it.
pub struct WithCredential<C: Credential>(CredentialGuard<C::Scheme>);

impl<C: Credential> Deref for WithCredential<C> {
    type Target = C::Scheme;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<C: Credential> std::fmt::Debug for WithCredential<C> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WithCredential")
            .field("type", &C::KEY)
            .finish_non_exhaustive()
    }
}

impl<C: Credential> SourceAccess for WithCredential<C> {
    const CREDENTIAL: Option<&'static str> = Some(C::KEY);

    fn from_grant(grant: SourceGrant) -> Option<Self> {
        let guard = grant.take::<ErasedCredentialGuard>()?;
        guard.into_typed().ok().map(Self)
    }
}
