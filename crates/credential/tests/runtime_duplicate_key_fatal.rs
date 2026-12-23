//! A second registration of a credential key is an error, and the first stays.
//!
//! Two crates can pick the same key without rustc noticing: a key is data, not a
//! type. If the second registration replaced the first, a plugin with a colliding
//! key would take over every credential stored under it. Both hold in debug and
//! release builds alike.

use nebula_credential::{
    CredentialContext, CredentialRegistry, RegisterError, SecretString, error::CredentialError,
    resolve::StaticResolveResult, scheme::SecretToken,
};

const SHARED_KEY: &str = "shared.duplicate";

/// Registered first, expected to stay.
pub struct CredA;

#[nebula_credential::credential(key = "shared.duplicate", name = "CredA")]
impl CredA {
    type Config = ();
    type Scheme = SecretToken;
    type State = SecretToken;

    fn project(state: &SecretToken) -> SecretToken {
        state.clone()
    }

    async fn resolve(
        _properties: &(),
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(SecretToken::new(
            SecretString::new("cred-a-token"),
        )))
    }
}

/// Registered second, expected to be rejected.
pub struct CredB;

#[nebula_credential::credential(key = "shared.duplicate", name = "CredB")]
impl CredB {
    type Config = ();
    type Scheme = SecretToken;
    type State = SecretToken;

    fn project(state: &SecretToken) -> SecretToken {
        state.clone()
    }

    async fn resolve(
        _properties: &(),
        _ctx: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(SecretToken::new(
            SecretString::new("cred-b-token"),
        )))
    }
}

#[test]
fn a_duplicate_key_is_an_error_and_the_first_type_stays() {
    let mut registry = CredentialRegistry::new();
    registry
        .register(&CredA)
        .expect("first registration must succeed");

    let error = registry
        .register(&CredB)
        .expect_err("second registration must error, not overwrite");

    assert!(
        matches!(&error, RegisterError::DuplicateKey { key } if key.as_str() == SHARED_KEY),
        "{error:?}"
    );
    assert_eq!(registry.len(), 1);
    assert_eq!(
        registry
            .definition(SHARED_KEY)
            .expect("the first registration stays")
            .base()
            .name(),
        "CredA"
    );
}

#[test]
fn the_duplicate_error_says_what_to_do() {
    let mut registry = CredentialRegistry::new();
    registry
        .register(&CredA)
        .expect("first registration must succeed");
    let message = registry
        .register(&CredB)
        .expect_err("second registration must error")
        .to_string();

    assert!(message.contains("duplicate credential key"), "{message}");
    assert!(message.contains(SHARED_KEY), "{message}");
    assert!(message.contains("rename the key"), "{message}");
}
