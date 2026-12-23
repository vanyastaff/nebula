//! Compile-fail probe: `optional` is a flag. With a value it would have to be
//! read either way, and `optional = false` must not become an optional slot.

use nebula_credential::BearerTokenCredential;
use nebula_resource::{CredentialSlot, Resource};

#[derive(Resource)]
struct Demo {
    #[credential(key = "token", optional = false)]
    token: CredentialSlot<BearerTokenCredential>,
}

fn main() {}
