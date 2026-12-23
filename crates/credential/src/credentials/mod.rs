//! Built-in credential type implementations.
//!
//! Each type implements [`Credential`] using
//! the v2 unified trait. Static credentials (API key, basic auth) use
//! [`identity_state!`](crate::identity_state) so that `State = Scheme`.
//!
//! Per Phase 5 of the M6 dependency redesign each credential ships a
//! `<Name>Properties` companion struct (`#[derive(Schema, Deserialize)]`)
//! that owns the setup-form schema; `Component::Config` points at
//! it and the engine reads the schema via
//! `nebula_schema::schema_of::<C::Config>()` (schema-of properties).

pub mod api_key;
pub mod basic_auth;
pub mod bearer_token;
pub mod oauth2;
pub mod oauth2_config;
pub mod shared_key;
pub mod signing_key;

pub use api_key::{ApiKeyCredential, ApiKeyProperties};
pub use basic_auth::{BasicAuthCredential, BasicAuthProperties};
pub use bearer_token::{BearerTokenCredential, BearerTokenProperties};
pub use oauth2::{OAuth2Credential, OAuth2Pending, OAuth2Properties, OAuth2State};
pub use oauth2_config::{
    AuthCodeBuilder, ClientCredentialsBuilder, GrantType, OAuth2Config, PkceMethod,
};
pub use shared_key::{SharedKeyCredential, SharedKeyProperties};
pub use signing_key::{SigningKeyCredential, SigningKeyProperties};

// `AuthStyle` is owned by the scheme contract layer — import it from
// `crate::scheme::oauth2` (or the crate root re-export), not from here.

/// Register the first-party **reference** credentials — `bearer_token`,
/// `shared_key`, and `signing_key` — into `registry`.
///
/// The richer contract types (`api_key`, `basic_auth`, `oauth2`) are not
/// auto-registered here; a composition root opts those in explicitly.
///
/// Fail-closed on duplicate KEY (Tech Spec §15.6): if a KEY is already
/// present the second registration is **rejected** with
/// [`crate::RegisterError::DuplicateKey`], the first registration remains
/// authoritative, and `registry` is left unchanged for the rejected entry.
/// This is not silent "first-wins" — the collision surfaces as an error
/// the caller must handle.
///
/// # Errors
///
/// Returns [`crate::RegisterError::DuplicateKey`] if any reference KEY is
/// already present in `registry` (e.g. a plugin shipped a colliding KEY).
pub fn register_builtins(
    registry: &mut crate::CredentialRegistry,
) -> Result<(), crate::RegisterError> {
    let crate_name = env!("CARGO_CRATE_NAME");
    registry.register(BearerTokenCredential, crate_name)?;
    registry.register(SharedKeyCredential, crate_name)?;
    registry.register(SigningKeyCredential, crate_name)?;
    Ok(())
}

/// Whether `credential` is one of the credential types this crate ships.
///
/// Their keys (`api_key`, `oauth2`, …) carry no plugin namespace, because no
/// plugin owns them. A plugin registry asks this before it lets a plugin
/// contribute such a key, and asks about the type: a credential that only
/// calls itself `api_key` is not one of them.
#[must_use]
pub fn is_builtin(credential: &dyn crate::AnyCredential) -> bool {
    let credential = credential.as_any();
    credential.is::<ApiKeyCredential>()
        || credential.is::<BasicAuthCredential>()
        || credential.is::<BearerTokenCredential>()
        || credential.is::<OAuth2Credential>()
        || credential.is::<SharedKeyCredential>()
        || credential.is::<SigningKeyCredential>()
}

/// Whether `key` is the key of a credential type this crate ships, for a
/// record that holds the key and no longer the type. A live contribution is
/// asked with [`is_builtin`].
#[must_use]
pub fn is_builtin_key(key: &str) -> bool {
    use crate::Component;
    [
        ApiKeyCredential::KEY,
        BasicAuthCredential::KEY,
        BearerTokenCredential::KEY,
        OAuth2Credential::KEY,
        SharedKeyCredential::KEY,
        SigningKeyCredential::KEY,
    ]
    .contains(&key)
}

#[cfg(test)]
pub(crate) fn resolve_properties<C: crate::Credential>(
    data: serde_json::Value,
) -> Result<C::Config, nebula_schema::ValidationReport> {
    nebula_schema::schema_of::<C::Config>()?
        .validate(nebula_schema::AuthoredValue::from_data(data)?)?
        .resolve_data()
        .and_then(|resolved| resolved.into_typed_exposing_secrets().map_err(Into::into))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AnyCredential;

    #[test]
    fn a_built_in_type_is_known_by_its_type_and_by_its_key() {
        let builtin: [&dyn AnyCredential; 6] = [
            &ApiKeyCredential,
            &BasicAuthCredential,
            &BearerTokenCredential,
            &OAuth2Credential,
            &SharedKeyCredential,
            &SigningKeyCredential,
        ];
        for credential in builtin {
            let key = credential.key();
            assert!(is_builtin(credential), "{key}");
            assert!(is_builtin_key(key.as_str()), "{key}");
        }
        assert!(!is_builtin_key("acme.api_key"));
    }
}
