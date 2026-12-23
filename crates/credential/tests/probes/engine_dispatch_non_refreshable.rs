//! A static credential has no refresh operation to register: the production
//! dispatcher is bound on `Refreshable`.

use nebula_credential::{
    DispatchOps, ErasedPendingStore, credentials::ApiKeyCredential, register_refreshable_ops,
};

fn main() {
    let mut ops = DispatchOps::<ErasedPendingStore>::new();
    // E0277 — `ApiKeyCredential` does not implement `Refreshable`.
    let _ = register_refreshable_ops::<ApiKeyCredential, ErasedPendingStore>(&mut ops);
}
