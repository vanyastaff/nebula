//! API-owned credential catalog/form read-model port.
//!
//! `nebula-api` never imports `nebula-schema`/`nebula-validator` types into
//! its DTOs; this object-safe port carries only api-safe values. The
//! concrete impl projects the credential registry's `json_schema()` output.
//! It is deliberately not a mutation validator: authenticated commands are
//! authorized and validated once inside the credential controller/service.
//! When this port is absent, only catalog/form discovery returns an honest
//! 503; credential mutations remain governed by their command gateway.

use serde::Serialize;
use utoipa::ToSchema;

/// Where a credential was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CredentialValidationLocation {
    /// The registered credential type key.
    CredentialKey,
    /// The credential data as a whole.
    Data,
    /// A field of the credential data, as an RFC 6901 pointer into it.
    ///
    /// It may name only what the published form of the type declares. A key
    /// that the form does not have is submitted text, which may be a secret in
    /// the wrong place; `nebula_credential` cuts it off.
    Field(String),
    /// Interactive continuation input.
    UserInput,
}

impl CredentialValidationLocation {
    /// RFC 6901 pointer into the request body.
    #[must_use]
    pub fn pointer(&self) -> String {
        match self {
            Self::CredentialKey => "/credential_key".to_owned(),
            Self::Data => "/data".to_owned(),
            Self::Field(place) => format!("/data{place}"),
            Self::UserInput => "/user_input".to_owned(),
        }
    }
}

/// API-safe capability flags for a credential type (no lower-layer
/// `Capabilities` type crosses the seam).
#[derive(Debug, Clone, Copy, Default, Serialize, ToSchema)]
pub struct CredentialCapabilityFlags {
    /// Multi-step user interaction (for example, an OAuth redirect).
    pub interactive: bool,
    /// Token refresh (OAuth2 `refresh_token`).
    pub refreshable: bool,
    /// Connection testing.
    pub testable: bool,
    /// Explicit revocation.
    pub revocable: bool,
}

/// Catalog descriptor for one credential type. `schema_json` is the raw
/// `ValidSchema::json_schema()` export; the api applies the public
/// projection (strips `x-nebula-root-rules` + predicate operands) before
/// it reaches the wire.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CredentialTypeDescriptor {
    /// Stable type key (e.g. `api_key`, `oauth2`).
    pub key: String,
    /// Human-readable name.
    pub name: String,
    /// Description.
    pub description: String,
    /// Authentication-pattern classification (stringified).
    pub auth_pattern: String,
    /// Capability flags.
    pub capabilities: CredentialCapabilityFlags,
    /// Optional icon identifier or URL.
    pub icon: Option<String>,
    /// Optional documentation link.
    pub documentation_url: Option<String>,
    /// JSON Schema describing the credential's input fields. Raw export
    /// from `ValidSchema::json_schema()`; the api projects it before the
    /// wire (strips `x-nebula-root-rules` + predicate operands).
    pub schema_json: serde_json::Value,
    /// `ValidSchema::form()` of the credential's input. It carries the field
    /// conditions a form needs; whole-value rules appear only as a flag. It is
    /// `literal_only()`, because credentials never evaluate expressions.
    /// Absent when the schema has no form description; the type stays usable
    /// through `schema_json`.
    pub form_json: Option<serde_json::Value>,
}

/// Read a complete credential catalog admitted by the composition root.
///
/// Implementations must propagate definition/export failures during construction,
/// never drop entries or substitute permissive schemas. Mutation validation is
/// owned by the credential service, not this read model.
pub trait CredentialSchemaPort: Send + Sync + 'static {
    /// All known credential types (raw `json_schema()` in `schema_json`;
    /// the api applies the public projection before serializing).
    fn list_types(&self) -> Vec<CredentialTypeDescriptor>;

    /// One credential type by key, if known.
    fn get_type(&self, credential_key: &str) -> Option<CredentialTypeDescriptor>;
}
