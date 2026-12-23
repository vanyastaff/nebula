//! Compile-fail probe: same field cannot have both `#[resource]` and `#[credential]`.

use nebula_action::{Action, CredentialHandle};
use nebula_credential::BearerTokenCredential;

#[derive(Action)]
#[action(
    key = "bad.both_slots",
    input = serde_json::Value,
    output = serde_json::Value,
)]
struct BothSlots {
    #[resource]
    #[credential]
    overloaded: CredentialHandle<BearerTokenCredential>,
}

fn main() {}
