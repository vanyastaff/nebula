//! Compile-fail probe: `#[credential]` on a field type other than
//! `CredentialHandle<C>`. A guard over an auth scheme gets a hint of its own.

use nebula_action::{Action, CredentialGuard};
use nebula_credential::SecretToken;

#[derive(Action)]
#[action(
    key = "bad.credential_wrong_type",
    input = serde_json::Value,
    output = serde_json::Value,
)]
struct CredentialWrongType {
    #[credential]
    not_a_handle: u32,
}

#[derive(Action)]
#[action(
    key = "bad.credential_scheme",
    input = serde_json::Value,
    output = serde_json::Value,
)]
struct CredentialScheme {
    #[credential]
    token: CredentialGuard<SecretToken>,
}

fn main() {}
