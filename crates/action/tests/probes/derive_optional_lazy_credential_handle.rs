//! Compile-fail probe: a credential slot is read before the action runs, so
//! there is nothing to defer: the derive rejects the `Lazy` wrapper.
use nebula_action::{Action, CredentialHandle};
use nebula_credential::BearerTokenCredential;

struct Lazy<T>(T);

#[derive(Action)]
#[action(key = "bad.lazy_credential", input = serde_json::Value, output = serde_json::Value)]
struct LazyCredential {
    #[credential]
    auth: Option<Lazy<CredentialHandle<BearerTokenCredential>>>,
}

fn main() {}
