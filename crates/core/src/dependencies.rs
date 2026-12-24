//! Dependency declaration types (spec 23).

use std::any::TypeId;

use crate::{CredentialKey, ResourceKey};

/// Container for declared dependencies.
#[derive(Debug, Clone, Default)]
pub struct Dependencies {
    credentials: Vec<CredentialRequirement>,
    resources: Vec<ResourceRequirement>,
    slot_fields: Vec<SlotField>,
}

impl Dependencies {
    /// Create empty dependencies.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a credential requirement.
    pub fn credential(mut self, req: CredentialRequirement) -> Self {
        self.credentials.push(req);
        self
    }

    /// Add a resource requirement.
    pub fn resource(mut self, req: ResourceRequirement) -> Self {
        self.resources.push(req);
        self
    }

    /// Declare a slot-binding field (`#[resource]` / `#[credential]`).
    ///
    /// The default id (the slot key) supplies the binding when
    /// the workflow node does not override it via `slot_bindings`.
    pub fn slot_field(mut self, field: SlotField) -> Self {
        self.slot_fields.push(field);
        self
    }

    /// Get credential requirements.
    pub fn credentials(&self) -> &[CredentialRequirement] {
        &self.credentials
    }

    /// Get resource requirements.
    pub fn resources(&self) -> &[ResourceRequirement] {
        &self.resources
    }

    /// Get declared slot-binding fields.
    pub fn slot_fields(&self) -> &[SlotField] {
        &self.slot_fields
    }

    /// The declared credential slots, each with the key of the credential type
    /// it takes.
    pub fn credential_slots(&self) -> impl Iterator<Item = (&SlotField, &CredentialKey)> {
        self.slot_fields
            .iter()
            .filter_map(|field| match &field.kind {
                SlotKind::Credential { key, .. } => Some((field, key)),
                SlotKind::Resource { .. } => None,
            })
    }

    /// The declared resource slots, each with the key of the resource type it
    /// takes. Two slots may take the same type.
    pub fn resource_slots(&self) -> impl Iterator<Item = (&SlotField, &ResourceKey)> {
        self.slot_fields
            .iter()
            .filter_map(|field| match &field.kind {
                SlotKind::Resource { key, .. } => Some((field, key)),
                SlotKind::Credential { .. } => None,
            })
    }
}

/// A single slot-binding field declared by an action.
///
/// Slot fields capture the `(slot_key, default_id, kind, required, lazy)`
/// tuple that `#[derive(Action)]` reads off `#[resource(...)]` /
/// `#[credential(...)]` field-level attributes. The engine uses this
/// declaration to resolve the slot at dispatch time, applying the
/// workflow's `slot_bindings` override when one is supplied for
/// `slot_key`, falling back to `default_id` otherwise.
#[derive(Debug, Clone)]
pub struct SlotField {
    /// The struct-field name (also used as the default binding key).
    pub slot_key: &'static str,
    /// Default id used when the workflow node does not override.
    /// By convention this is `slot_key` itself.
    pub default_id: &'static str,
    /// Kind of slot — resource or credential — with attached type information.
    pub kind: SlotKind,
    /// Whether the slot must resolve successfully (required vs optional).
    pub required: bool,
    /// Whether the slot is lazy (resolution deferred until use).
    pub lazy: bool,
    /// Human-readable purpose description (catalog / UI). `None` when the
    /// author did not supply a `purpose = "..."` on the `#[credential]` field.
    pub purpose: Option<&'static str>,
}

/// The kind of slot a [`SlotField`] declares.
#[derive(Debug, Clone)]
pub enum SlotKind {
    /// A resource slot — type erased to `TypeId` for runtime lookup.
    Resource {
        /// `TypeId` of the concrete `Resource` impl.
        type_id: TypeId,
        /// `type_name` of the concrete resource type — diagnostics only.
        type_name: &'static str,
        /// Default key for the slot binding.
        key: ResourceKey,
    },
    /// A credential slot — type erased to `TypeId` for runtime lookup.
    Credential {
        /// `TypeId` of the concrete `Credential` impl.
        type_id: TypeId,
        /// `type_name` of the concrete credential type — diagnostics only.
        type_name: &'static str,
        /// Default key for the slot binding.
        key: CredentialKey,
    },
}

/// Single method dependency declaration trait.
pub trait DeclaresDependencies {
    /// Declare dependencies for this type.
    fn dependencies() -> Dependencies
    where
        Self: Sized,
    {
        Dependencies::new()
    }
}

/// A required or optional credential dependency.
#[derive(Debug, Clone)]
pub struct CredentialRequirement {
    /// The credential key.
    pub key: CredentialKey,
    /// The type ID of the expected credential type.
    pub type_id: TypeId,
    /// The type name (for diagnostics).
    pub type_name: &'static str,
    /// Whether this credential is required.
    pub required: bool,
    /// Purpose description.
    pub purpose: Option<&'static str>,
}

/// A required or optional resource dependency.
#[derive(Debug, Clone)]
pub struct ResourceRequirement {
    /// The resource key.
    pub key: ResourceKey,
    /// The type ID of the expected resource type.
    pub type_id: TypeId,
    /// The type name (for diagnostics).
    pub type_name: &'static str,
    /// Whether this resource is required.
    pub required: bool,
    /// Purpose description.
    pub purpose: Option<&'static str>,
}

impl ResourceRequirement {
    /// Create a required resource requirement from a pre-validated [`ResourceKey`].
    ///
    /// Prefer the compile-time [`resource_key!`](crate::resource_key) macro to
    /// construct the key argument — that rejects invalid literals at compile time
    /// and makes this constructor infallible.
    pub fn new(key: ResourceKey, type_id: TypeId, type_name: &'static str) -> Self {
        Self {
            key,
            type_id,
            type_name,
            required: true,
            purpose: None,
        }
    }

    /// Create a required resource requirement, validating `key` at runtime.
    ///
    /// # Errors
    ///
    /// Returns [`crate::CoreError::InvalidKey`] when `key` fails [`ResourceKey`]
    /// validation (not lowercase-underscore-alphanumeric).  Prefer the compile-time
    /// [`resource_key!`](crate::resource_key) macro + [`Self::new`] when the key
    /// is a string literal.
    pub fn try_from_str(
        key: &str,
        type_id: TypeId,
        type_name: &'static str,
    ) -> Result<Self, crate::CoreError> {
        let validated_key =
            ResourceKey::new(key).map_err(|_| crate::CoreError::invalid_key(key, "resource"))?;
        Ok(Self::new(validated_key, type_id, type_name))
    }

    /// Set the purpose description (builder-style).
    pub fn purpose(mut self, purpose: &'static str) -> Self {
        self.purpose = Some(purpose);
        self
    }

    /// Mark this requirement as optional (builder-style).
    pub fn optional(mut self) -> Self {
        self.required = false;
        self
    }
}

impl CredentialRequirement {
    /// Create a required credential requirement from a pre-validated [`CredentialKey`].
    ///
    /// Prefer the compile-time [`credential_key!`](crate::credential_key) macro to
    /// construct the key argument — that rejects invalid literals at compile time
    /// and makes this constructor infallible.
    pub fn new(key: CredentialKey, type_id: TypeId, type_name: &'static str) -> Self {
        Self {
            key,
            type_id,
            type_name,
            required: true,
            purpose: None,
        }
    }

    /// Create a required credential requirement, validating `key` at runtime.
    ///
    /// # Errors
    ///
    /// Returns [`crate::CoreError::InvalidKey`] when `key` fails [`CredentialKey`]
    /// validation (not lowercase-underscore-alphanumeric).  Prefer the compile-time
    /// [`credential_key!`](crate::credential_key) macro + [`Self::new`] when the
    /// key is a string literal.
    pub fn try_from_str(
        key: &str,
        type_id: TypeId,
        type_name: &'static str,
    ) -> Result<Self, crate::CoreError> {
        let validated_key = CredentialKey::new(key)
            .map_err(|_| crate::CoreError::invalid_key(key, "credential"))?;
        Ok(Self::new(validated_key, type_id, type_name))
    }

    /// Set the purpose description (builder-style).
    pub fn purpose(mut self, purpose: &'static str) -> Self {
        self.purpose = Some(purpose);
        self
    }

    /// Mark this requirement as optional (builder-style).
    pub fn optional(mut self) -> Self {
        self.required = false;
        self
    }
}

/// Errors from dependency validation (registration-time).
///
/// Note: `CoreError::DependencyCycle` / `DependencyMissing` exist for the
/// public API boundary. This error type is used internally by registry
/// validation code. The overlap is intentional — `DependencyError` is
/// converted to `CoreError` at the API boundary via `From` impl.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DependencyError {
    /// A required dependency was not registered.
    #[error("missing dependency: `{required_by}` requires `{name}`")]
    Missing {
        /// Name of the missing dependency.
        name: &'static str,
        /// Name of the component that declared the dependency.
        required_by: &'static str,
    },

    /// A cycle was detected in the dependency graph.
    #[error("dependency cycle: {}", path.join(" -> "))]
    Cycle {
        /// Component names participating in the cycle.
        path: Vec<&'static str>,
    },

    /// Invariant in the backing registry was violated.
    #[error("registry invariant violated: {0}")]
    RegistryInvariant(&'static str),
}

impl From<DependencyError> for crate::CoreError {
    fn from(err: DependencyError) -> Self {
        match err {
            DependencyError::Missing { name, required_by } => {
                crate::CoreError::DependencyMissing { name, required_by }
            },
            DependencyError::Cycle { path } => crate::CoreError::DependencyCycle { path },
            DependencyError::RegistryInvariant(msg) => crate::CoreError::RegistryInvariant(msg),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource_key;

    struct FakeResource;

    #[test]
    fn resource_requirement_try_from_str_rejects_invalid_key() {
        // Headline acceptance test — must be red before try_from_str exists.
        let result = ResourceRequirement::try_from_str("bad key!", TypeId::of::<()>(), "X");
        assert!(
            result.is_err(),
            "try_from_str must reject keys with spaces/special chars"
        );
        let err = result.unwrap_err();
        assert!(
            matches!(err, crate::CoreError::InvalidKey { .. }),
            "expected InvalidKey, got: {err:?}"
        );
    }

    #[test]
    fn resource_requirement_builder() {
        let req = ResourceRequirement::new(
            resource_key!("fake_resource"),
            TypeId::of::<FakeResource>(),
            "FakeResource",
        )
        .purpose("testing")
        .optional();

        assert_eq!(req.type_name, "FakeResource");
        assert_eq!(req.purpose, Some("testing"));
        assert!(!req.required);
        assert_eq!(req.type_id, TypeId::of::<FakeResource>());
    }

    #[test]
    fn resource_requirement_defaults() {
        let req = ResourceRequirement::new(
            resource_key!("test_res"),
            TypeId::of::<FakeResource>(),
            "FakeResource",
        );

        assert!(req.required);
        assert_eq!(req.purpose, None);
    }

    #[test]
    fn dependencies_builder() {
        let deps = Dependencies::new().resource(
            ResourceRequirement::new(
                resource_key!("http_resource"),
                TypeId::of::<FakeResource>(),
                "HttpResource",
            )
            .purpose("API calls"),
        );

        assert_eq!(deps.resources().len(), 1);
        assert_eq!(deps.resources()[0].type_name, "HttpResource");
        assert!(deps.credentials().is_empty());
    }

    #[test]
    fn credential_requirement_try_from_str_rejects_invalid_key() {
        let result = CredentialRequirement::try_from_str("bad key!", TypeId::of::<()>(), "X");
        assert!(
            result.is_err(),
            "try_from_str must reject keys with spaces/special chars"
        );
        let err = result.unwrap_err();
        assert!(
            matches!(err, crate::CoreError::InvalidKey { domain, .. } if domain == "credential"),
            "expected InvalidKey with domain=credential, got: {err:?}"
        );
    }

    #[test]
    fn slots_are_listed_by_what_they_take() {
        let slot = |slot_key, kind| SlotField {
            slot_key,
            default_id: slot_key,
            kind,
            required: true,
            lazy: false,
            purpose: None,
        };
        let deps = Dependencies::new()
            .slot_field(slot(
                "pool",
                SlotKind::Resource {
                    type_id: TypeId::of::<FakeResource>(),
                    type_name: "FakeResource",
                    key: resource_key!("fake_resource"),
                },
            ))
            .slot_field(slot(
                "login",
                SlotKind::Credential {
                    type_id: TypeId::of::<()>(),
                    type_name: "Login",
                    key: crate::credential_key!("basic_auth"),
                },
            ));

        let slots: Vec<_> = deps
            .credential_slots()
            .map(|(field, key)| (field.slot_key, key.as_str()))
            .collect();
        assert_eq!(slots, [("login", "basic_auth")]);
        let slots: Vec<_> = deps
            .resource_slots()
            .map(|(field, key)| (field.slot_key, key.as_str()))
            .collect();
        assert_eq!(slots, [("pool", "fake_resource")]);
    }

    #[test]
    fn declares_dependencies_default_impl() {
        struct NoDeps;
        impl DeclaresDependencies for NoDeps {}

        let deps = NoDeps::dependencies();
        assert!(deps.resources().is_empty());
        assert!(deps.credentials().is_empty());
    }
}
