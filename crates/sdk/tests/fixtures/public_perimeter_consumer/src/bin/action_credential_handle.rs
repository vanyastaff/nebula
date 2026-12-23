//! An SDK-only action whose credential slots are credential handles: a required
//! `#[credential] CredentialHandle<BearerTokenCredential>`, an optional login,
//! and a test context that binds material to a slot.

use nebula_sdk::prelude::{
    Action, ActionContext, ActionError, ActionResult, BasicAuthCredential, BearerTokenCredential,
    CredentialHandle, SecretString, SecretToken, StatelessAction, TestContextBuilder,
};

/// Says who signs the request, without showing the secret.
#[derive(Action)]
#[action(
    key = "example.signer",
    name = "Signer",
    input = String,
    output = String,
    read_only
)]
struct Signer {
    #[credential(purpose = "signs the request")]
    token: CredentialHandle<BearerTokenCredential>,
    #[credential(key = "fallback")]
    login: Option<CredentialHandle<BasicAuthCredential>>,
}

impl StatelessAction for Signer {
    async fn execute(
        &self,
        _input: String,
        _ctx: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<String>, ActionError> {
        let signer = match &self.login {
            Some(login) => login.identity().to_owned(),
            None => format!("token of {}", self.token.token().expose_secret().len()),
        };
        Ok(ActionResult::success(signer))
    }
}

fn main() {
    let slots = Signer::dependencies().slot_fields();
    let declared: Vec<_> = slots
        .iter()
        .map(|slot| (slot.slot_key, slot.required))
        .collect();
    assert_eq!(declared, [("token", true), ("fallback", false)]);

    let _context = TestContextBuilder::new()
        .with_credential::<BearerTokenCredential>(
            "token",
            SecretToken::new(SecretString::new("abc")),
        )
        .build();
}
