//! Proc-macro crate for credential authoring: the `#[credential]` attribute
//! macro (canonical one-impl-block authoring), the `#[derive(AuthScheme)]`
//! derive, and the `#[derive(StateWireFingerprint)]` wire-shape fingerprint
//! derive.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

extern crate proc_macro;

use proc_macro::TokenStream;

mod auth_scheme;
mod credential_attr;
mod state_wire_fingerprint;

/// Attribute macro for declaring a credential as a single `impl` block
/// (ADR-0088 D1 — the canonical authoring path, superseding
/// `#[derive(Credential)]`).
///
/// Applied to an inherent `impl Type { … }`, it reads the associated types
/// and the methods present and emits the base `Credential` impl, one
/// capability sub-trait impl per capability **method** supplied (`refresh` ⇒
/// `Refreshable`, `revoke` ⇒ `Revocable`, `test` ⇒ `Testable`,
/// `continue_resolve` ⇒ `Interactive`), and the list of
/// operations from which `CredentialRegistry` runs the type.
///
/// Capability is **inferred from method presence**, never declared: a type
/// reports exactly the capabilities it implements.
///
/// # Arguments
///
/// - `key = "…"` — stable credential type key (required).
/// - `name = "…"` — required only when no `fn metadata` is supplied.
/// - `description = "…"`, `icon = "…"`, `doc_url = "…"` — optional metadata;
///   `icon` constructs the shared catalog `Icon::Inline` variant.
///
/// # Example
///
/// The block below is attribute-syntax illustration. Because this `proc-macro`
/// crate cannot depend on `nebula_credential`, it is not standalone-runnable;
/// see `nebula_credential::Credential` in the parent crate for a complete
/// runnable example.
///
/// ```text
/// use nebula_credential::credential;
///
/// #[credential(key = "api_key", name = "API Key", icon = "key")]
/// impl ApiKeyCredential {
///     type Config = ApiKeyProperties;
///     type Scheme = SecretToken;
///     type State = SecretToken;
///
///     fn project(state: &SecretToken) -> SecretToken { state.clone() }
///
///     async fn resolve(config: &ApiKeyProperties, _ctx: &CredentialContext)
///         -> Result<StaticResolveResult<SecretToken>, CredentialError> { /* … */ }
/// }
/// ```
///
/// # Errors
///
/// Emits a compile error when applied to a trait impl, when a required item
/// (`type Config`/`Scheme`/`State`, `fn project`/`resolve`) is missing,
/// when `continue_resolve` and `type Pending` are not supplied as a pair, or
/// when an unrecognized item appears (a typo cannot silently drop a
/// capability — move inherent helpers to a separate `impl` block).
#[proc_macro_attribute]
pub fn credential(args: TokenStream, input: TokenStream) -> TokenStream {
    nebula_macro_support::paths::resolve_generated_crate_paths(
        credential_attr::expand(args, input).into(),
    )
    .into()
}

/// Derive macro for the `AuthScheme` trait.
///
/// Generates an `impl AuthScheme` that returns the specified
/// `AuthPattern` variant. Types with custom `expires_at()` logic
/// (e.g., `OAuth2Token`, `Certificate`) should keep a manual impl.
///
/// # Errors
///
/// Emits a compile error when `#[auth_scheme(pattern = ...)]` is
/// missing or the pattern variant is not a valid `AuthPattern` identifier.
///
/// # Attributes
///
/// ## Container attributes (`#[auth_scheme(...)]` on the struct)
///
/// - `pattern = Variant` - the `AuthPattern` variant (required)
///
/// # Example
///
/// The block below is derive-syntax illustration. Because this `proc-macro`
/// crate cannot depend on `nebula_credential`, it is not standalone-runnable;
/// see `nebula_credential::Credential` in the parent crate for a complete
/// runnable example.
///
/// ```text
/// use nebula_credential::AuthScheme;
///
/// #[derive(Clone, Serialize, Deserialize, AuthScheme)]
/// #[auth_scheme(pattern = SecretToken)]
/// pub struct MyToken {
///     token: String,
/// }
/// ```
#[proc_macro_derive(AuthScheme, attributes(auth_scheme))]
pub fn derive_auth_scheme(input: TokenStream) -> TokenStream {
    nebula_macro_support::paths::resolve_generated_crate_paths(auth_scheme::derive(input).into())
        .into()
}

/// Derive macro for the `StateWireFingerprint` trait.
///
/// Emits an `impl StateWireFingerprint` whose `SCHEMA_FINGERPRINT` const is an
/// FNV-1a 64 hash over the type's serde wire-shape projection: per field, in
/// declaration order, the field name as authored, its Option-ness (`req` /
/// `opt`), and its type tokens as written. Never authored annotations,
/// labels, descriptions, or values — a doc edit must not flip the
/// fingerprint, a field rename/type/order/Option-ness change must.
///
/// Supports named-field structs (unit structs hash the empty projection).
/// Tuple structs, enums, and unions are compile errors. The emitted impl
/// requires `CredentialState` (the trait's supertrait), which the type's own
/// `CredentialState` impl satisfies.
///
/// # Example
///
/// The block below is derive-syntax illustration. Because this `proc-macro`
/// crate cannot depend on `nebula_credential`, it is not standalone-runnable.
///
/// ```text
/// use nebula_credential::{CredentialState, StateWireFingerprint};
///
/// #[derive(Serialize, Deserialize, ZeroizeOnDrop, StateWireFingerprint)]
/// struct MyState {
///     token: SecretString,
/// }
/// impl CredentialState for MyState {
///     const KIND: &'static str = "my_state";
///     const VERSION: u32 = 1;
/// }
/// ```
#[proc_macro_derive(StateWireFingerprint)]
pub fn derive_state_wire_fingerprint(input: TokenStream) -> TokenStream {
    nebula_macro_support::paths::resolve_generated_crate_paths(
        state_wire_fingerprint::derive(input).into(),
    )
    .into()
}
