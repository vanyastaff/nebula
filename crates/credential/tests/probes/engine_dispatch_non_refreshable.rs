//! A credential type cannot declare an operation it does not implement.

use nebula_credential::{contract::CredentialOperations, credentials::ApiKeyCredential};

fn main() {
    // E0277: `ApiKeyCredential` does not implement `Refreshable`.
    let _ = CredentialOperations::<ApiKeyCredential>::new().refreshable();
}
