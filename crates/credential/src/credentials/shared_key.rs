//! Pre-shared symmetric-key credential — static, non-interactive.
//!
//! Resolves a single secret key into [`SharedKey`]. `State = Scheme`
//! (identity projection).

use nebula_schema::Schema;
use serde::Deserialize;

use crate::{
    CredentialContext, CredentialError, Metadata, SecretString, resolve::StaticResolveResult,
    scheme::SharedKey,
};

/// Setup-form shape for the `shared_key` credential.
#[derive(Schema, Deserialize)]
pub struct SharedKeyProperties {
    /// The pre-shared symmetric key material.
    #[property(display(label = "Pre-shared key"), input(secret, required))]
    pub key: SecretString,
}

/// Static pre-shared-key credential. Projects stored state (the key)
/// directly as the auth scheme.
pub struct SharedKeyCredential;

#[nebula_credential::credential(key = "shared_key")]
impl SharedKeyCredential {
    type Config = SharedKeyProperties;
    type Scheme = SharedKey;
    type State = SharedKey;

    fn metadata() -> Metadata {
        Metadata::new(
            crate::metadata_name!("Pre-shared Key"),
            "Pre-shared symmetric key (TLS-PSK, WireGuard, IoT).",
        )
        .with_icon(nebula_metadata::Icon::inline("key"))
    }

    fn project(state: &SharedKey) -> SharedKey {
        state.clone()
    }

    async fn resolve(
        properties: &SharedKeyProperties,
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<SharedKey>, CredentialError> {
        Ok(StaticResolveResult::Complete(SharedKey::new(
            properties.key.clone(),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Component, Credential, CredentialContext, credentials::resolve_properties};

    #[test]
    fn key_is_shared_key() {
        assert_eq!(SharedKeyCredential::KEY, "shared_key");
    }

    #[tokio::test]
    async fn resolve_wraps_key_into_shared_key() {
        let properties = resolve_properties::<SharedKeyCredential>(serde_json::json!({
            "key": "psk-xyz"
        }))
        .unwrap();
        assert_eq!(properties.key.expose_secret(), "psk-xyz");
        let ctx = CredentialContext::for_owner("u");
        let r = SharedKeyCredential::resolve(&properties, &ctx)
            .await
            .expect("ok");
        match r {
            StaticResolveResult::Complete(s) => {
                assert_eq!(s.key().expose_secret(), "psk-xyz");
            },
            _ => panic!("expected Complete"),
        }
    }

    #[test]
    fn schema_rejects_missing_key_before_resolve() {
        let Err(report) = resolve_properties::<SharedKeyCredential>(serde_json::json!({})) else {
            panic!("missing shared key must fail schema validation");
        };
        assert!(
            report
                .errors()
                .any(|error| { error.code() == "required" && error.path().to_string() == "/key" })
        );
    }
}
