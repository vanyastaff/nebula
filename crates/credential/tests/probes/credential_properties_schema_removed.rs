//! Probe — schema-of properties: `Credential::properties_schema()` is removed.
//!
//! The `Properties: HasSchema` associated-type bound is the single source of
//! truth; schema is reached via `nebula_schema::schema_of::<C::Config>()`.
//! There is no `properties_schema()` method on the trait, so this
//! fully-qualified call must fail to compile (`E0576` — not found in trait).

// FQS forces resolution on the `Credential` trait itself, so the only
// reason this fails post-P3 is the removed method — not a missing trait
// import or an inherent-method shadow.
use nebula_credential::{BasicAuthCredential, Credential};

fn main() {
    let _ = <BasicAuthCredential as Credential>::properties_schema();
}
