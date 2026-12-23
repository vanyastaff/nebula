//! Compile-fail probe: two `#[credential(key = "...")]` slots with the same
//! key on different fields are rejected at macro expansion.

use nebula_action::{Action, CredentialHandle};
use nebula_credential::BearerTokenCredential;

#[derive(Action)]
#[action(
    key = "bad.dup_slot_keys",
    input = serde_json::Value,
    output = serde_json::Value,
)]
struct ConflictingSlotKeys {
    #[credential(key = "shared")]
    cred_a: CredentialHandle<BearerTokenCredential>,
    #[credential(key = "shared")]
    cred_b: CredentialHandle<BearerTokenCredential>,
}

fn main() {}
