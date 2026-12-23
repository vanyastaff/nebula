use std::{
    any::TypeId,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

#[cfg(feature = "rotation")]
use nebula_core::ResourceKey;
use nebula_core::{Dependencies, ResourceRequirement, resource_key};
use nebula_error::{Classify, ErrorCategory};
use nebula_expression::ExpressionEngine;

use super::*;
use crate::{
    Manager, Metadata, Resident, ScopeLevel,
    error::Error as ResourceError,
    resource::{Provider, ResourceConfig},
    topology::resident::{self, ResidentProvider},
};

// ── Minimal test resource ────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct TestError(String);

impl std::fmt::Display for TestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TestError {}

impl From<TestError> for ResourceError {
    fn from(e: TestError) -> Self {
        ResourceError::transient(e.0)
    }
}

#[derive(Clone, Debug, serde::Deserialize, nebula_schema::Schema)]
struct TestConfig {
    #[serde(default = "String::new")]
    #[field(default = "")]
    name: String,
}

impl ResourceConfig for TestConfig {
    fn validate(&self) -> Result<(), ResourceError> {
        if self.name.is_empty() {
            return Err(ResourceError::permanent("name must not be empty"));
        }
        if self.name.contains(' ') {
            return Err(ResourceError::permanent("name must not contain spaces"));
        }
        Ok(())
    }

    fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.name.hash(&mut h);
        h.finish()
    }
}

#[derive(Clone)]
struct TestRes {
    create_counter: Arc<AtomicU64>,
}

struct TestResourceDependency;

impl TestRes {
    fn new(create_counter: Arc<AtomicU64>) -> Self {
        Self { create_counter }
    }
}

impl crate::Component for TestRes {
    type Kind = crate::kind::Resource;
    type Config = TestConfig;

    const KEY: &'static str = "test-factory-res";

    fn metadata() -> Metadata {
        Metadata::new(crate::metadata_name!("test-factory-res"), String::new())
    }
}

#[async_trait::async_trait]
impl Provider for TestRes {
    type Instance = Arc<AtomicU64>;
    type Topology = Resident<Self>;

    async fn create(
        &self,
        _config: &TestConfig,
        _ctx: &crate::ResourceContext,
    ) -> Result<Arc<AtomicU64>, ResourceError> {
        let id = self.create_counter.fetch_add(1, Ordering::Relaxed);
        Ok(Arc::new(AtomicU64::new(id)))
    }
}

impl nebula_core::DeclaresDependencies for TestRes {
    fn dependencies() -> Dependencies {
        Dependencies::new().resource(ResourceRequirement::new(
            resource_key!("test-factory-dependency"),
            TypeId::of::<TestResourceDependency>(),
            std::any::type_name::<TestResourceDependency>(),
        ))
    }
}

crate::no_credential_slots!(TestRes);

#[async_trait::async_trait]
impl ResidentProvider for TestRes {
    fn is_alive_sync(&self, runtime: &Arc<AtomicU64>) -> bool {
        runtime.load(Ordering::Relaxed) < u64::MAX
    }
}

fn test_factory(create_counter: Arc<AtomicU64>) -> Arc<dyn ResourceFactory> {
    Arc::new(KindActivator::<TestRes, _, _>::new(
        move || TestRes::new(create_counter.clone()),
        crate::topology::fixed(|| Resident::<TestRes>::new(resident::config::Config::default())),
    ))
}

#[cfg(feature = "rotation")]
#[derive(Clone)]
struct BoundTestRes {
    slot: Arc<crate::SlotCell<nebula_credential::CredentialGuard<u64>>>,
    projection_supported: bool,
}

#[cfg(feature = "rotation")]
impl BoundTestRes {
    fn new() -> Self {
        Self {
            slot: Arc::new(crate::SlotCell::empty()),
            projection_supported: true,
        }
    }

    fn without_projection() -> Self {
        Self {
            slot: Arc::new(crate::SlotCell::empty()),
            projection_supported: false,
        }
    }
}

#[cfg(feature = "rotation")]
impl crate::Component for BoundTestRes {
    type Kind = crate::kind::Resource;
    type Config = TestConfig;

    const KEY: &'static str = "test-factory-bound-res";

    fn metadata() -> Metadata {
        Metadata::new(crate::metadata_name!("BoundTestRes"), "")
    }
}

#[cfg(feature = "rotation")]
#[async_trait::async_trait]
impl Provider for BoundTestRes {
    type Instance = ();
    type Topology = Resident<Self>;

    async fn create(
        &self,
        _config: &TestConfig,
        _ctx: &crate::ResourceContext,
    ) -> Result<(), ResourceError> {
        Ok(())
    }
}

#[cfg(feature = "rotation")]
impl crate::HasCredentialSlots for BoundTestRes {
    fn credential_slot_epoch(&self) -> u64 {
        self.slot.generation()
    }

    fn declares_credential_slots() -> bool {
        true
    }

    fn credential_slot_names() -> &'static [&'static str] {
        &["auth"]
    }

    fn supports_credential_slot_projection(&self, slot: &str) -> bool {
        self.projection_supported && slot == "auth"
    }

    fn credential_slot_projection(
        &self,
        slot: &str,
    ) -> Option<(u64, Option<nebula_credential::CredentialGuardMetadata>)> {
        (self.projection_supported && slot == "auth").then(|| self.slot.projection_snapshot())
    }

    fn install_credential_slot_at_generation(
        &self,
        slot: &str,
        guard: nebula_credential::ErasedCredentialGuard,
        expected_generation: u64,
    ) -> Result<crate::SlotUpdate, crate::SlotInstallError> {
        if !self.projection_supported || slot != "auth" {
            return Err(crate::SlotInstallError::UnknownSlot);
        }
        let metadata = guard.metadata().clone();
        let guard = guard
            .into_typed::<u64>()
            .map_err(|_| crate::SlotInstallError::CredentialTypeMismatch)?;
        self.slot
            .install_projected_at_generation(expected_generation, metadata, Arc::new(guard))
    }

    fn fence_credential_slot_at_generation(
        &self,
        slot: &str,
        expected_generation: u64,
        fence: &mut dyn FnMut(),
    ) -> Result<(), crate::SlotInstallError> {
        if !self.projection_supported || slot != "auth" {
            return Err(crate::SlotInstallError::UnknownSlot);
        }
        self.slot
            .fence_projection_at_generation(expected_generation, fence)
    }

    fn install_credential_slot(
        &self,
        slot: &str,
        guard: nebula_credential::ErasedCredentialGuard,
    ) -> Result<crate::SlotUpdate, crate::SlotInstallError> {
        if !self.projection_supported || slot != "auth" {
            return Err(crate::SlotInstallError::UnknownSlot);
        }
        let metadata = guard.metadata().clone();
        let guard = guard
            .into_typed::<u64>()
            .map_err(|_| crate::SlotInstallError::CredentialTypeMismatch)?;
        self.slot.install_projected(metadata, Arc::new(guard))
    }

    fn revoke_credential_slot(
        &self,
        slot: &str,
    ) -> Result<crate::SlotUpdate, crate::SlotInstallError> {
        if !self.projection_supported || slot != "auth" {
            return Err(crate::SlotInstallError::UnknownSlot);
        }
        Ok(self.slot.revoke())
    }
}

#[cfg(feature = "rotation")]
impl nebula_core::DeclaresDependencies for BoundTestRes {
    fn dependencies() -> Dependencies {
        Dependencies::new().slot_field(nebula_core::SlotField {
            slot_key: "auth",
            default_id: "auth",
            kind: SlotKind::Credential {
                type_id: TypeId::of::<()>(),
                type_name: std::any::type_name::<()>(),
                key: nebula_core::credential_key!("test.factory-credential"),
            },
            required: true,
            lazy: false,
            purpose: None,
        })
    }
}

#[cfg(feature = "rotation")]
#[async_trait::async_trait]
impl ResidentProvider for BoundTestRes {}

#[cfg(feature = "rotation")]
struct DivergentIdentityFactory {
    inner: Arc<dyn ResourceFactory>,
}

#[cfg(feature = "rotation")]
impl private::Sealed for DivergentIdentityFactory {}

#[cfg(feature = "rotation")]
impl ResourceFactory for DivergentIdentityFactory {
    fn key(&self) -> ResourceKey {
        self.inner.key()
    }

    fn dependencies(&self) -> &Dependencies {
        self.inner.dependencies()
    }

    fn resource_type_id(&self) -> TypeId {
        self.inner.resource_type_id()
    }

    fn definition(&self) -> Result<&ResourceDefinition, crate::ResourceAdmissionError> {
        self.inner.definition()
    }

    fn loaders(&self) -> nebula_schema::LoaderRegistry {
        self.inner.loaders()
    }

    fn validate(&self, config_json: serde_json::Value) -> Result<(), ResourceError> {
        self.inner.validate(config_json)
    }

    fn validate_topology(&self, settings: Option<&serde_json::Value>) -> Result<(), ResourceError> {
        self.inner.validate_topology(settings)
    }

    fn resilience_policy(&self) -> crate::rate_limit::ResiliencePolicy {
        self.inner.resilience_policy()
    }

    fn topology_schema(
        &self,
    ) -> Result<Option<nebula_schema::ValidSchema>, crate::ResourceAdmissionError> {
        self.inner.topology_schema()
    }

    fn register<'a>(
        &'a self,
        manager: &'a Manager,
        request: RegisterRequest<'a>,
        expected_slot_identity: &'a SlotIdentity,
    ) -> BoxFut<'a, Result<SlotIdentity, ResourceError>> {
        self.register_with_bindings(
            manager,
            request,
            expected_slot_identity,
            RegistrationBindings::empty(),
        )
    }

    fn register_with_bindings<'a>(
        &'a self,
        manager: &'a Manager,
        request: RegisterRequest<'a>,
        expected_slot_identity: &'a SlotIdentity,
        registration_bindings: RegistrationBindings<'a>,
    ) -> BoxFut<'a, Result<SlotIdentity, ResourceError>> {
        Box::pin(async move {
            self.inner
                .register_with_bindings(
                    manager,
                    request,
                    expected_slot_identity,
                    registration_bindings,
                )
                .await?;
            Ok(SlotIdentity::Unbound)
        })
    }
}

fn request(expr_engine: &ExpressionEngine) -> RegisterRequest<'_> {
    RegisterRequest {
        config: ResourceConfigInput::data(serde_json::json!({ "name": "from-factory" })),
        expr_engine,
        slot_bindings: Vec::new(),
        slot_installs: Vec::new(),
        scope: ScopeLevel::Global,
        recovery_gate: None,
        topology: None,
        resilience_override: None,
        row_id: None,
        limit_key: None,
    }
}

#[test]
fn registration_debug_redacts_opaque_config_and_binding_payloads() {
    let engine = ExpressionEngine::with_cache_size(16);
    let mut request = request(&engine);
    request.config = ResourceConfigInput::data(serde_json::json!({
        "opaque_config_field": ["config_secret_sentinel", {"nested": "nested_secret_sentinel"}]
    }));
    request.slot_bindings.push(SlotBinding {
        slot_name: "slot_name_sentinel".to_owned(),
        credential_key: nebula_core::CredentialKey::new("credential_key_sentinel")
            .expect("valid test key"),
        credential_id: Some(CredentialId::new()),
        credential_scope: Some(nebula_credential::TenantScope::new("org", "workspace")),
    });
    for debug in [format!("{request:?}"), format!("{request:#?}")] {
        for sensitive in [
            "opaque_config_field",
            "config_secret_sentinel",
            "nested_secret_sentinel",
            "slot_name_sentinel",
            "credential_key_sentinel",
        ] {
            assert!(
                !debug.contains(sensitive),
                "opaque registration data must not appear in Debug"
            );
        }
        assert!(debug.contains("RegisterRequest"));
        assert!(debug.contains("slot_binding_count"));
        assert!(debug.contains("Global"));
    }
}

// ── Factory introspection arm ────────────────────────────────────────────

#[test]
fn key_coherence_law() {
    let create_counter = Arc::new(AtomicU64::new(0));
    let factory = test_factory(create_counter);
    assert_eq!(
        factory.key(),
        crate::key_of::<TestRes>(),
        "factory.key() must equal crate::key_of::<R>() (key-coherence law)"
    );
}

#[test]
fn factory_exposes_exact_resource_contract() {
    let factory = test_factory(Arc::new(AtomicU64::new(0)));
    let [resource_requirement] = factory.dependencies().resources() else {
        panic!("factory must expose the resource's one declared dependency");
    };

    assert_eq!(factory.resource_type_id(), TypeId::of::<TestRes>());
    assert_eq!(
        resource_requirement.key,
        resource_key!("test-factory-dependency")
    );
    assert_eq!(
        resource_requirement.type_id,
        TypeId::of::<TestResourceDependency>()
    );
    assert_eq!(
        resource_requirement.type_name,
        std::any::type_name::<TestResourceDependency>()
    );
    assert!(resource_requirement.required);
    assert_eq!(resource_requirement.purpose, None);
    assert!(factory.dependencies().credentials().is_empty());
    assert!(factory.dependencies().slot_fields().is_empty());
}

#[test]
fn metadata_schema_matches_provider_schema() {
    let create_counter = Arc::new(AtomicU64::new(0));
    let factory = test_factory(create_counter);
    let md = factory.definition().expect("valid test catalog definition");
    let expected =
        nebula_schema::schema_of::<TestConfig>().expect("test configuration has a valid schema");
    assert_eq!(
        md.base().schema(),
        &expected,
        "metadata().schema must derive from the same HasSchema as validate/register \
         (schema-single-source law)"
    );
}

// ── Construction arm ─────────────────────────────────────────────────────

#[tokio::test]
async fn known_kind_registers_against_manager() {
    let manager = Manager::new();
    let expr_engine = ExpressionEngine::with_cache_size(16);
    let create_counter = Arc::new(AtomicU64::new(0));

    let mut registry = ResourceActivatorRegistry::new();
    let prev = registry
        .insert("test-kind", test_factory(create_counter))
        .expect("test resource metadata admits");
    assert!(prev.is_none(), "no prior factory for a fresh kind");
    assert!(registry.contains("test-kind"));
    assert_eq!(registry.len(), 1);

    registry
        .register("test-kind", &manager, request(&expr_engine))
        .await
        .expect("known kind registers via the typed manager call");

    assert!(
        manager
            .get_any(&crate::key_of::<TestRes>(), &ScopeLevel::Global)
            .is_some(),
        "registered resource must be resolvable in the manager"
    );
}

/// Two stored rows of one kind in one scope must stay two registry rows.
/// Keyed by bindings alone both would be `Unbound` and the second activation
/// would silently replace the first row's runtime.
#[tokio::test]
async fn stored_rows_of_one_kind_in_one_scope_stay_distinct() {
    let manager = Manager::new();
    let expr_engine = ExpressionEngine::with_cache_size(16);
    let mut registry = ResourceActivatorRegistry::new();
    registry
        .insert("test-kind", test_factory(Arc::new(AtomicU64::new(0))))
        .expect("test resource metadata admits");

    let mut identities = Vec::new();
    for row_id in ["res_first", "res_second"] {
        let outcome = registry
            .register(
                "test-kind",
                &manager,
                RegisterRequest {
                    row_id: Some(row_id.to_owned()),
                    ..request(&expr_engine)
                },
            )
            .await
            .expect("stored row registers");
        identities.push(outcome.slot_identity);
    }

    assert_ne!(identities[0], identities[1]);
    for identity in &identities {
        assert!(
            manager.has_registered_for_identity(
                &crate::key_of::<TestRes>(),
                &ScopeLevel::Global,
                identity
            ),
            "each stored row keeps its own registry row"
        );
    }
    assert_eq!(
        identities[0],
        SlotIdentity::from_row_bindings(Some("res_first"), std::iter::empty()),
        "the recorded identity is the canonical row-bound derivation"
    );
}

#[cfg(feature = "rotation")]
#[tokio::test]
async fn identity_mismatch_is_typed_and_rolls_back_manager_and_fanout_state() {
    let manager = Arc::new(Manager::new());
    let expression_engine = ExpressionEngine::with_cache_size(16);
    let credential_id = CredentialId::new();
    let fanout_index = Arc::new(crate::ResourceFanoutIndex::new());
    let _reconciliation = fanout_index
        .acquire_authoritative_reconciliation_for(&manager)
        .expect("manager affinity");
    let inner: Arc<dyn ResourceFactory> = Arc::new(KindActivator::<BoundTestRes, _, _>::new(
        BoundTestRes::new,
        crate::topology::fixed(|| {
            Resident::<BoundTestRes>::new(resident::config::Config::default())
        }),
    ));
    let mut registry = ResourceActivatorRegistry::new();
    registry
        .insert(
            "test-divergent-identity",
            Arc::new(DivergentIdentityFactory { inner }),
        )
        .expect("typed fixture metadata admits");

    let error = registry
        .register_and_bind(
            "test-divergent-identity",
            &manager,
            RegisterRequest {
                config: ResourceConfigInput::data(serde_json::json!({ "name": "from-factory" })),
                expr_engine: &expression_engine,
                slot_bindings: vec![SlotBinding {
                    slot_name: "auth".to_owned(),
                    credential_key: nebula_core::credential_key!("test.factory-credential"),
                    credential_id: Some(credential_id),
                    credential_scope: Some(nebula_credential::TenantScope::new("org", "workspace")),
                }],
                slot_installs: Vec::new(),
                scope: ScopeLevel::Global,
                recovery_gate: None,
                topology: None,
                resilience_override: None,
                row_id: None,
                limit_key: None,
            },
            Some(&fanout_index),
        )
        .await
        .expect_err("a divergent erased result must fail in release builds");

    assert_eq!(Classify::category(&error), ErrorCategory::Internal);
    assert_eq!(
        Classify::code(&error).as_str(),
        "RESOURCE:FACTORY_IDENTITY_MISMATCH"
    );
    std::assert_matches!(
        error,
        RegistrarError::IdentityMismatch {
            ref kind,
            ref expected,
            actual: SlotIdentity::Unbound,
        } if kind == "test-divergent-identity" && !expected.is_unbound()
    );
    assert!(!manager.contains(&crate::key_of::<BoundTestRes>()));
    assert!(fanout_index.affected(&credential_id).is_empty());
}

#[cfg(feature = "rotation")]
#[tokio::test]
async fn conflicting_duplicate_slot_bindings_fail_before_manager_publication() {
    let manager = Manager::new();
    let expression_engine = ExpressionEngine::with_cache_size(16);
    let first_credential_id = CredentialId::new();
    let second_credential_id = CredentialId::new();
    let fanout_index = Arc::new(crate::ResourceFanoutIndex::new());
    let mut registry = ResourceActivatorRegistry::new();
    registry
        .insert(
            "test-conflicting-bindings",
            Arc::new(KindActivator::<BoundTestRes, _, _>::new(
                BoundTestRes::new,
                crate::topology::fixed(|| {
                    Resident::<BoundTestRes>::new(resident::config::Config::default())
                }),
            )),
        )
        .expect("typed fixture metadata admits");

    let error = registry
        .register_and_bind(
            "test-conflicting-bindings",
            &manager,
            RegisterRequest {
                config: ResourceConfigInput::data(serde_json::json!({ "name": "from-factory" })),
                expr_engine: &expression_engine,
                slot_bindings: vec![
                    SlotBinding {
                        slot_name: "auth".to_owned(),
                        credential_key: nebula_core::credential_key!("test.credential-a"),
                        credential_id: Some(first_credential_id),
                        credential_scope: Some(nebula_credential::TenantScope::new(
                            "org",
                            "workspace",
                        )),
                    },
                    SlotBinding {
                        slot_name: "auth".to_owned(),
                        credential_key: nebula_core::credential_key!("test.credential-b"),
                        credential_id: Some(second_credential_id),
                        credential_scope: Some(nebula_credential::TenantScope::new(
                            "org",
                            "workspace",
                        )),
                    },
                ],
                slot_installs: Vec::new(),
                scope: ScopeLevel::Global,
                recovery_gate: None,
                topology: None,
                resilience_override: None,
                row_id: None,
                limit_key: None,
            },
            Some(&fanout_index),
        )
        .await
        .expect_err("one slot cannot resolve to two credential identities");

    std::assert_matches!(error, RegistrarError::Register { .. });
    assert!(!manager.contains(&crate::key_of::<BoundTestRes>()));
    assert!(fanout_index.affected(&first_credential_id).is_empty());
    assert!(fanout_index.affected(&second_credential_id).is_empty());
}

#[cfg(feature = "rotation")]
#[tokio::test]
async fn rotation_binding_without_owner_scope_fails_before_publication() {
    let manager = Manager::new();
    let expression_engine = ExpressionEngine::with_cache_size(16);
    let valid_credential_id = CredentialId::new();
    let invalid_credential_id = CredentialId::new();
    let fanout_index = Arc::new(crate::ResourceFanoutIndex::new());
    let mut registry = ResourceActivatorRegistry::new();
    registry
        .insert(
            "test-missing-owner-scope",
            Arc::new(KindActivator::<BoundTestRes, _, _>::new(
                BoundTestRes::new,
                crate::topology::fixed(|| {
                    Resident::<BoundTestRes>::new(resident::config::Config::default())
                }),
            )),
        )
        .expect("typed fixture metadata admits");

    let error = registry
        .register_and_bind(
            "test-missing-owner-scope",
            &manager,
            RegisterRequest {
                config: ResourceConfigInput::data(serde_json::json!({ "name": "resource" })),
                expr_engine: &expression_engine,
                slot_bindings: vec![
                    SlotBinding {
                        slot_name: "auth".to_owned(),
                        credential_key: nebula_core::credential_key!("test.factory-credential"),
                        credential_id: Some(valid_credential_id),
                        credential_scope: Some(nebula_credential::TenantScope::new(
                            "org",
                            "workspace",
                        )),
                    },
                    SlotBinding {
                        slot_name: "secondary".to_owned(),
                        credential_key: nebula_core::credential_key!("test.second-credential"),
                        credential_id: Some(invalid_credential_id),
                        credential_scope: None,
                    },
                ],
                slot_installs: Vec::new(),
                scope: ScopeLevel::Global,
                recovery_gate: None,
                topology: None,
                resilience_override: None,
                row_id: None,
                limit_key: None,
            },
            Some(&fanout_index),
        )
        .await
        .expect_err("rotation participation requires durable owner scope");

    std::assert_matches!(error, RegistrarError::Register { .. });
    assert!(!manager.contains(&crate::key_of::<BoundTestRes>()));
    assert!(fanout_index.affected(&valid_credential_id).is_empty());
    assert!(fanout_index.affected(&invalid_credential_id).is_empty());
    assert!(!fanout_index.has_staged_binding(&valid_credential_id));
    assert!(!fanout_index.has_staged_binding(&invalid_credential_id));
}

#[cfg(feature = "rotation")]
#[tokio::test]
async fn rotation_binding_without_projection_ports_fails_before_publication() {
    let manager = Manager::new();
    let expression_engine = ExpressionEngine::with_cache_size(16);
    let credential_id = CredentialId::new();
    let fanout_index = Arc::new(crate::ResourceFanoutIndex::new());
    let mut registry = ResourceActivatorRegistry::new();
    registry
        .insert(
            "test-missing-projection-ports",
            Arc::new(KindActivator::<BoundTestRes, _, _>::new(
                BoundTestRes::without_projection,
                crate::topology::fixed(|| {
                    Resident::<BoundTestRes>::new(resident::config::Config::default())
                }),
            )),
        )
        .expect("typed fixture metadata admits");

    let error = registry
        .register_and_bind(
            "test-missing-projection-ports",
            &manager,
            RegisterRequest {
                config: ResourceConfigInput::data(serde_json::json!({ "name": "resource" })),
                expr_engine: &expression_engine,
                slot_bindings: vec![SlotBinding {
                    slot_name: "auth".to_owned(),
                    credential_key: nebula_core::credential_key!("test.factory-credential"),
                    credential_id: Some(credential_id),
                    credential_scope: Some(nebula_credential::TenantScope::new("org", "workspace")),
                }],
                slot_installs: Vec::new(),
                scope: ScopeLevel::Global,
                recovery_gate: None,
                topology: None,
                resilience_override: None,
                row_id: None,
                limit_key: None,
            },
            Some(&fanout_index),
        )
        .await
        .expect_err("rotation participation requires complete projection ports");

    std::assert_matches!(error, RegistrarError::Register { .. });
    assert!(!manager.contains(&crate::key_of::<BoundTestRes>()));
    assert!(fanout_index.affected(&credential_id).is_empty());
}

#[cfg(feature = "rotation")]
#[tokio::test]
async fn rotation_binding_rejects_unqualified_prepopulated_slot() {
    let manager = Manager::new();
    let expression_engine = ExpressionEngine::with_cache_size(16);
    let credential_id = CredentialId::new();
    let fanout_index = Arc::new(crate::ResourceFanoutIndex::new());
    let mut registry = ResourceActivatorRegistry::new();
    registry
        .insert(
            "test-prepopulated-slot",
            Arc::new(KindActivator::<BoundTestRes, _, _>::new(
                || {
                    let resource = BoundTestRes::new();
                    resource
                        .slot
                        .store(Arc::new(nebula_credential::CredentialGuard::new(7_u64)));
                    resource
                },
                crate::topology::fixed(|| {
                    Resident::<BoundTestRes>::new(resident::config::Config::default())
                }),
            )),
        )
        .expect("typed fixture metadata admits");

    let error = registry
        .register_and_bind(
            "test-prepopulated-slot",
            &manager,
            RegisterRequest {
                config: ResourceConfigInput::data(serde_json::json!({ "name": "resource" })),
                expr_engine: &expression_engine,
                slot_bindings: vec![SlotBinding {
                    slot_name: "auth".to_owned(),
                    credential_key: nebula_core::credential_key!("test.factory-credential"),
                    credential_id: Some(credential_id),
                    credential_scope: Some(nebula_credential::TenantScope::new("org", "workspace")),
                }],
                slot_installs: Vec::new(),
                scope: ScopeLevel::Global,
                recovery_gate: None,
                topology: None,
                resilience_override: None,
                row_id: None,
                limit_key: None,
            },
            Some(&fanout_index),
        )
        .await
        .expect_err("a metadata-free slot transition cannot claim rotation ownership");

    std::assert_matches!(error, RegistrarError::Register { .. });
    assert!(!manager.contains(&crate::key_of::<BoundTestRes>()));
    assert!(fanout_index.affected(&credential_id).is_empty());
}

#[cfg(feature = "rotation")]
#[tokio::test]
async fn rotation_binding_requires_a_fanout_index() {
    let manager = Manager::new();
    let expression_engine = ExpressionEngine::with_cache_size(16);
    let credential_id = CredentialId::new();
    let mut registry = ResourceActivatorRegistry::new();
    registry
        .insert(
            "test-missing-fanout-index",
            Arc::new(KindActivator::<BoundTestRes, _, _>::new(
                BoundTestRes::new,
                crate::topology::fixed(|| {
                    Resident::<BoundTestRes>::new(resident::config::Config::default())
                }),
            )),
        )
        .expect("typed fixture metadata admits");

    let error = registry
        .register_and_bind(
            "test-missing-fanout-index",
            &manager,
            RegisterRequest {
                config: ResourceConfigInput::data(serde_json::json!({ "name": "resource" })),
                expr_engine: &expression_engine,
                slot_bindings: vec![SlotBinding {
                    slot_name: "auth".to_owned(),
                    credential_key: nebula_core::credential_key!("test.factory-credential"),
                    credential_id: Some(credential_id),
                    credential_scope: Some(nebula_credential::TenantScope::new("org", "workspace")),
                }],
                slot_installs: Vec::new(),
                scope: ScopeLevel::Global,
                recovery_gate: None,
                topology: None,
                resilience_override: None,
                row_id: None,
                limit_key: None,
            },
            None,
        )
        .await
        .expect_err("rotation ownership cannot be published without its fan-out index");

    std::assert_matches!(error, RegistrarError::Register { .. });
    assert!(!manager.contains(&crate::key_of::<BoundTestRes>()));
}

#[cfg(feature = "rotation")]
#[tokio::test]
async fn rotation_authority_is_manager_scoped_and_driver_loss_demotes_ready_rows() {
    let authorized_manager = Arc::new(Manager::new());
    let other_manager = Arc::new(Manager::new());
    let expression_engine = ExpressionEngine::with_cache_size(16);
    let credential_id = CredentialId::new();
    let owner = nebula_credential::TenantScope::new("org", "workspace");
    let credential_key = nebula_core::credential_key!("test.factory-credential");
    let fanout_index = Arc::new(crate::ResourceFanoutIndex::new());
    let reconciliation = fanout_index
        .acquire_authoritative_reconciliation_for(&authorized_manager)
        .expect("manager affinity");
    let mut registry = ResourceActivatorRegistry::new();
    registry
        .insert(
            "test-manager-affinity",
            Arc::new(KindActivator::<BoundTestRes, _, _>::new(
                BoundTestRes::new,
                crate::topology::fixed(|| {
                    Resident::<BoundTestRes>::new(resident::config::Config::default())
                }),
            )),
        )
        .expect("typed fixture metadata admits");
    let request = |credential_id| RegisterRequest {
        config: ResourceConfigInput::data(serde_json::json!({ "name": "resource" })),
        expr_engine: &expression_engine,
        slot_bindings: vec![SlotBinding {
            slot_name: "auth".to_owned(),
            credential_key: credential_key.clone(),
            credential_id: Some(credential_id),
            credential_scope: Some(owner.clone()),
        }],
        slot_installs: Vec::new(),
        scope: ScopeLevel::Global,
        recovery_gate: None,
        topology: None,
        resilience_override: None,
        row_id: None,
        limit_key: None,
    };

    registry
        .register_and_bind(
            "test-manager-affinity",
            &other_manager,
            request(credential_id),
            Some(&fanout_index),
        )
        .await
        .expect_err("another manager's driver cannot authorize registration");
    assert!(!other_manager.contains(&crate::key_of::<BoundTestRes>()));

    let outcome = registry
        .register_and_bind(
            "test-manager-affinity",
            &authorized_manager,
            request(credential_id),
            Some(&fanout_index),
        )
        .await
        .expect("the matching manager is authorized");
    let managed = authorized_manager
        .lookup_any_for_slot_identity_structural(
            &outcome.resource_key,
            &ScopeLevel::Global,
            &outcome.slot_identity,
        )
        .expect("published row");
    managed.set_phase(crate::ResourcePhase::Ready);

    drop(reconciliation);

    assert_eq!(managed.phase(), crate::ResourcePhase::Initializing);
    let context = crate::ResourceContext::minimal(
        nebula_core::Scope::default(),
        tokio_util::sync::CancellationToken::new(),
    );
    let error = authorized_manager
        .acquire_for_identity::<BoundTestRes>(
            &context,
            &crate::AcquireOptions::default(),
            &outcome.slot_identity,
        )
        .await
        .expect_err("driver loss must fail closed before a new acquire");
    assert_eq!(error.kind(), &crate::ErrorKind::Backpressure);
}

#[cfg(feature = "rotation")]
#[tokio::test]
async fn terminal_credential_revoke_clears_material_but_lease_revoke_does_not() {
    for terminal in [false, true] {
        let manager = Manager::new();
        let index = crate::ResourceFanoutIndex::new();
        let credential_id = CredentialId::new();
        let identity = SlotIdentity::from_bindings([("auth", "credential")]);
        let resource = BoundTestRes::new();
        assert_eq!(
            resource.slot.install_projected(
                nebula_credential::CredentialGuardMetadata::new(
                    credential_id,
                    nebula_core::credential_key!("test.factory-credential"),
                    1,
                    1,
                ),
                Arc::new(nebula_credential::CredentialGuard::new(7_u64)),
            ),
            Ok(crate::SlotUpdate::Installed)
        );
        let slot = Arc::clone(&resource.slot);
        manager
            .register(crate::RegistrationSpec {
                resource,
                config: TestConfig {
                    name: "resource".to_owned(),
                },
                scope: ScopeLevel::Global,
                slot_identity: identity.clone(),
                topology: Resident::<BoundTestRes>::new(resident::config::Config::default()),
                recovery_gate: None,
                rate_limit: None,
            })
            .expect("resource registers");
        index.bind(
            credential_id,
            crate::key_of::<BoundTestRes>(),
            ScopeLevel::Global,
            "auth",
            identity,
        );

        let outcome = index.prepare_revoke(credential_id, &manager, terminal);

        assert_eq!(outcome.failed(), 0);
        assert_eq!(
            slot.load().is_none(),
            terminal,
            "only credential-level terminal authority may clear projected material"
        );
    }
}

#[cfg(feature = "rotation")]
#[tokio::test]
async fn contextual_binding_stays_unavailable_until_authoritative_reread() {
    let manager = Arc::new(Manager::new());
    let expression_engine = ExpressionEngine::with_cache_size(16);
    let credential_id = CredentialId::new();
    let owner = nebula_credential::TenantScope::new("org", "workspace");
    let credential_key = nebula_core::credential_key!("test.factory-credential");
    let fanout_index = Arc::new(crate::ResourceFanoutIndex::new());
    let mut registry = ResourceActivatorRegistry::new();
    registry
        .insert(
            "test-authoritative-reread",
            Arc::new(KindActivator::<BoundTestRes, _, _>::new(
                BoundTestRes::new,
                crate::topology::fixed(|| {
                    Resident::<BoundTestRes>::new(resident::config::Config::default())
                }),
            )),
        )
        .expect("typed fixture metadata admits");

    let error = registry
        .register_and_bind(
            "test-authoritative-reread",
            &manager,
            RegisterRequest {
                config: ResourceConfigInput::data(serde_json::json!({ "name": "resource" })),
                expr_engine: &expression_engine,
                slot_bindings: vec![SlotBinding {
                    slot_name: "auth".to_owned(),
                    credential_key: credential_key.clone(),
                    credential_id: Some(credential_id),
                    credential_scope: Some(owner.clone()),
                }],
                slot_installs: Vec::new(),
                scope: ScopeLevel::Global,
                recovery_gate: None,
                topology: None,
                resilience_override: None,
                row_id: None,
                limit_key: None,
            },
            Some(&fanout_index),
        )
        .await
        .expect_err("contextual registration requires an authoritative resolver");
    std::assert_matches!(error, RegistrarError::Register { .. });
    assert!(!manager.contains(&crate::key_of::<BoundTestRes>()));

    let _reconciliation = fanout_index
        .acquire_authoritative_reconciliation_for(&manager)
        .expect("manager affinity");

    let outcome = registry
        .register_and_bind(
            "test-authoritative-reread",
            &manager,
            RegisterRequest {
                config: ResourceConfigInput::data(serde_json::json!({ "name": "resource" })),
                expr_engine: &expression_engine,
                slot_bindings: vec![SlotBinding {
                    slot_name: "auth".to_owned(),
                    credential_key,
                    credential_id: Some(credential_id),
                    credential_scope: Some(owner),
                }],
                slot_installs: Vec::new(),
                scope: ScopeLevel::Global,
                recovery_gate: None,
                topology: None,
                resilience_override: None,
                row_id: None,
                limit_key: None,
            },
            Some(&fanout_index),
        )
        .await
        .expect("row publishes for authoritative reconciliation");
    let managed = manager
        .lookup_any_for_slot_identity_structural(
            &outcome.resource_key,
            &ScopeLevel::Global,
            &outcome.slot_identity,
        )
        .expect("published row");

    assert_eq!(
        managed.phase(),
        crate::state::ResourcePhase::Initializing,
        "a possibly stale guard must not become acquirable before authoritative reread"
    );
    assert!(fanout_index.has_material_context(&credential_id));
}

#[cfg(feature = "rotation")]
#[tokio::test]
async fn durable_tombstone_clears_the_live_slot_before_taint() {
    let manager = Manager::new();
    let resource = BoundTestRes::new();
    let slot = Arc::clone(&resource.slot);
    slot.store(Arc::new(nebula_credential::CredentialGuard::new(7_u64)));
    let identity = SlotIdentity::from_bindings([("auth", "credential")]);
    manager
        .register(crate::RegistrationSpec {
            resource,
            config: TestConfig {
                name: "resource".to_owned(),
            },
            scope: ScopeLevel::Global,
            slot_identity: identity.clone(),
            topology: Resident::<BoundTestRes>::new(resident::config::Config::default()),
            recovery_gate: None,
            rate_limit: None,
        })
        .expect("register row with a live unqualified guard");
    let managed = manager
        .lookup_any_for_slot_identity_structural(
            &crate::key_of::<BoundTestRes>(),
            &ScopeLevel::Global,
            &identity,
        )
        .expect("registered row");

    let _tainted = manager
        .revoke_resolved_terminal(&crate::key_of::<BoundTestRes>(), "auth", managed)
        .expect("authoritative tombstone applies");

    assert!(
        !slot.is_some(),
        "terminal revoke must release the live guard"
    );
    assert!(slot.projection_metadata().is_none());
}

#[cfg(feature = "rotation")]
#[tokio::test]
async fn revoke_observed_before_staging_taints_the_row_at_publication() {
    let manager = Arc::new(Manager::new());
    let expression_engine = ExpressionEngine::with_cache_size(16);
    let credential_id = CredentialId::new();
    let fanout_index = Arc::new(crate::ResourceFanoutIndex::new());
    let _reconciliation = fanout_index
        .acquire_authoritative_reconciliation_for(&manager)
        .expect("manager affinity");
    let mut registry = ResourceActivatorRegistry::new();
    registry
        .insert(
            "test-staged-revoke",
            Arc::new(KindActivator::<BoundTestRes, _, _>::new(
                BoundTestRes::new,
                crate::topology::fixed(|| {
                    Resident::<BoundTestRes>::new(resident::config::Config::default())
                }),
            )),
        )
        .expect("typed fixture metadata admits");

    // Models the event arriving after credential resolution but before
    // register_and_bind inserts its staged reverse-index row.
    fanout_index.remember_revocation(credential_id);
    registry
        .register_and_bind(
            "test-staged-revoke",
            &manager,
            RegisterRequest {
                config: ResourceConfigInput::data(serde_json::json!({ "name": "resource" })),
                expr_engine: &expression_engine,
                slot_bindings: vec![SlotBinding {
                    slot_name: "auth".to_owned(),
                    credential_key: nebula_core::credential_key!("test.factory-credential"),
                    credential_id: Some(credential_id),
                    credential_scope: Some(nebula_credential::TenantScope::new("org", "workspace")),
                }],
                slot_installs: Vec::new(),
                scope: ScopeLevel::Global,
                recovery_gate: None,
                topology: None,
                resilience_override: None,
                row_id: None,
                limit_key: None,
            },
            Some(&fanout_index),
        )
        .await
        .expect("registration publishes the staged binding");
    let binding = fanout_index
        .affected(&credential_id)
        .into_iter()
        .next()
        .expect("published binding remains indexed");
    let managed = manager
        .lookup_any_for_slot_identity_structural(
            &binding.resource_key,
            &binding.scope,
            &binding.slot_identity,
        )
        .expect("published row is registered");
    assert!(
        managed.is_tainted(),
        "publication must not make a credential-revoked row acquirable"
    );
}

#[cfg(feature = "rotation")]
#[tokio::test]
async fn exact_replacement_publishes_only_successor_staged_binding() {
    let manager = Arc::new(Manager::new());
    let expression_engine = ExpressionEngine::with_cache_size(16);
    let old_credential_id = CredentialId::new();
    let new_credential_id = CredentialId::new();
    let old_fanout_index = Arc::new(crate::ResourceFanoutIndex::new());
    let new_fanout_index = Arc::new(crate::ResourceFanoutIndex::new());
    let _old_reconciliation = old_fanout_index
        .acquire_authoritative_reconciliation_for(&manager)
        .expect("manager affinity");
    let _new_reconciliation = new_fanout_index
        .acquire_authoritative_reconciliation_for(&manager)
        .expect("manager affinity");
    let mut registry = ResourceActivatorRegistry::new();
    registry
        .insert(
            "test-replacement-bindings",
            Arc::new(KindActivator::<BoundTestRes, _, _>::new(
                BoundTestRes::new,
                crate::topology::fixed(|| {
                    Resident::<BoundTestRes>::new(resident::config::Config::default())
                }),
            )),
        )
        .expect("typed fixture metadata admits");

    for (credential_id, fanout_index) in [
        (old_credential_id, &old_fanout_index),
        (new_credential_id, &new_fanout_index),
    ] {
        registry
            .register_and_bind(
                "test-replacement-bindings",
                &manager,
                RegisterRequest {
                    config: ResourceConfigInput::data(serde_json::json!({
                        "name": "from-factory"
                    })),
                    expr_engine: &expression_engine,
                    slot_bindings: vec![SlotBinding {
                        slot_name: "auth".to_owned(),
                        credential_key: nebula_core::credential_key!("test.shared-key"),
                        credential_id: Some(credential_id),
                        credential_scope: Some(nebula_credential::TenantScope::new(
                            "org",
                            "workspace",
                        )),
                    }],
                    slot_installs: Vec::new(),
                    scope: ScopeLevel::Global,
                    recovery_gate: None,
                    topology: None,
                    resilience_override: None,
                    row_id: None,
                    limit_key: None,
                },
                Some(fanout_index),
            )
            .await
            .expect("exact identity registration");
    }

    assert!(old_fanout_index.affected(&old_credential_id).is_empty());
    assert_eq!(new_fanout_index.affected(&new_credential_id).len(), 1);
    manager
        .remove(&crate::key_of::<BoundTestRes>())
        .expect("registration attached its supplied fan-out index");
    assert!(
        new_fanout_index.affected(&new_credential_id).is_empty(),
        "removal before driver startup must prune the published binding"
    );
}

#[tokio::test]
async fn unknown_kind_is_typed_error_not_panic_not_silent() {
    let manager = Manager::new();
    let expr_engine = ExpressionEngine::with_cache_size(16);
    let create_counter = Arc::new(AtomicU64::new(0));

    let mut registry = ResourceActivatorRegistry::new();
    registry
        .insert("test-kind", test_factory(create_counter))
        .expect("test resource metadata admits");

    let err = registry
        .register("ghost", &manager, request(&expr_engine))
        .await
        .expect_err("unknown kind must NOT register and must NOT panic");

    match &err {
        RegistrarError::UnknownKind(kind) => assert_eq!(kind, "ghost"),
        other => panic!("expected UnknownKind(\"ghost\"), got {other:?}"),
    }

    assert!(
        manager
            .get_any(&crate::key_of::<TestRes>(), &ScopeLevel::Global)
            .is_none(),
        "an unknown kind must never have touched a resource type"
    );
}

#[test]
fn unknown_kind_classifies_as_nonretryable_client_conflict() {
    let err = RegistrarError::UnknownKind("ghost".to_owned());

    assert_eq!(Classify::category(&err), ErrorCategory::Conflict);
    assert_ne!(Classify::category(&err), ErrorCategory::Internal);
    assert!(ErrorCategory::Conflict.is_client_error());
    assert!(!ErrorCategory::Conflict.is_server_error());
    assert!(!Classify::is_retryable(&err));
    assert!(!ErrorCategory::Conflict.is_default_retryable());
    assert!(Classify::retry_hint(&err).is_none());
    assert_eq!(
        Classify::code(&err).as_str(),
        "RESOURCE:FACTORY_UNKNOWN_KIND"
    );
}

#[test]
fn register_error_delegates_classification_to_inner() {
    let err = RegistrarError::Register {
        kind: "test-kind".to_owned(),
        source: ResourceError::permanent("schema validation failed"),
    };
    let inner = ResourceError::permanent("schema validation failed");
    assert_eq!(
        Classify::category(&err),
        Classify::category(&inner),
        "Register must delegate its category to the inner resource error"
    );
    assert_eq!(
        Classify::code(&err).as_str(),
        Classify::code(&inner).as_str()
    );
}

#[tokio::test]
async fn empty_registry_rejects_every_kind() {
    let manager = Manager::new();
    let expr_engine = ExpressionEngine::with_cache_size(16);
    let registry = ResourceActivatorRegistry::new();
    assert!(registry.is_empty());

    let err = registry
        .register("anything", &manager, request(&expr_engine))
        .await
        .expect_err("an empty allowlist is fail-closed");
    assert!(matches!(err, RegistrarError::UnknownKind(k) if k == "anything"));
}

// ── Operator topology settings ───────────────────────────────────────────

fn configurable_factory(create_counter: Arc<AtomicU64>) -> Arc<dyn ResourceFactory> {
    Arc::new(KindActivator::<TestRes, _, _>::configurable(move || {
        TestRes::new(create_counter.clone())
    }))
}

/// What the author refuses is refused when the config is saved, not when the
/// first workflow needs the resource.
#[test]
fn a_config_its_author_refuses_fails_validation_without_registering() {
    let mut registry = ResourceActivatorRegistry::new();
    let factory = test_factory(Arc::new(AtomicU64::new(0)));
    let kind = factory.key().to_string();
    registry.insert(kind.clone(), factory).unwrap();

    let error = registry
        .validate(&kind, serde_json::json!({ "name": "my db" }))
        .expect_err("the name fits the schema, but not the author's check");
    let RegistrarError::Register { source, .. } = &error else {
        panic!("unexpected error: {error:?}");
    };
    assert!(
        source.to_string().contains("name must not contain spaces"),
        "{source}"
    );
    assert_eq!(
        source.resource_key().map(ToString::to_string),
        Some(kind.clone())
    );

    registry
        .validate(&kind, serde_json::json!({ "name": "db" }))
        .expect("a complete config");
}

#[tokio::test]
async fn invalid_topology_settings_fail_before_manager_publication() {
    let manager = Manager::new();
    let expr_engine = ExpressionEngine::with_cache_size(16);
    let mut registry = ResourceActivatorRegistry::new();
    registry
        .insert(
            "configurable",
            configurable_factory(Arc::new(AtomicU64::new(0))),
        )
        .expect("test resource metadata admits");

    let bad = serde_json::json!({ "create_timeout_ms": 0 });
    assert!(
        registry
            .validate_topology("configurable", Some(&bad))
            .is_err()
    );

    let mut bad_request = request(&expr_engine);
    bad_request.topology = Some(bad);
    assert!(
        registry
            .register("configurable", &manager, bad_request)
            .await
            .is_err(),
        "unworkable topology settings must reject the registration"
    );
    assert!(
        manager
            .get_any(&crate::key_of::<TestRes>(), &ScopeLevel::Global)
            .is_none(),
        "a rejected registration must not publish a row"
    );

    let good = serde_json::json!({ "recreate_on_failure": true, "create_timeout_ms": 5_000 });
    registry
        .validate_topology("configurable", Some(&good))
        .expect("valid settings validate");
    let mut good_request = request(&expr_engine);
    good_request.topology = Some(good);
    registry
        .register("configurable", &manager, good_request)
        .await
        .expect("valid topology settings register");
}

#[test]
fn fixed_topology_rejects_operator_settings_instead_of_ignoring_them() {
    let mut registry = ResourceActivatorRegistry::new();
    registry
        .insert("fixed", test_factory(Arc::new(AtomicU64::new(0))))
        .expect("test resource metadata admits");
    registry
        .validate_topology("fixed", None)
        .expect("no settings is fine for a fixed topology");
    assert!(
        registry
            .validate_topology("fixed", Some(&serde_json::json!({ "max_size": 4 })))
            .is_err(),
        "settings sent to a fixed kind must be rejected, not silently dropped"
    );
    assert!(matches!(
        registry.validate_topology("missing", None),
        Err(RegistrarError::UnknownKind(_))
    ));
}

#[test]
fn topology_schema_is_published_only_for_configurable_kinds() {
    let mut registry = ResourceActivatorRegistry::new();
    registry
        .insert(
            "configurable",
            configurable_factory(Arc::new(AtomicU64::new(0))),
        )
        .expect("test resource metadata admits");
    registry
        .insert("fixed", test_factory(Arc::new(AtomicU64::new(0))))
        .expect("test resource metadata admits");

    let schema = registry
        .topology_schema("configurable")
        .expect("schema builds")
        .expect("a configurable kind publishes its settings schema");
    assert!(
        schema
            .properties()
            .iter()
            .any(|property| property.key().as_str() == "create_timeout_ms"),
        "the published schema is the resident settings schema"
    );
    assert!(
        registry
            .topology_schema("fixed")
            .expect("no schema is not an error")
            .is_none()
    );
}

#[test]
fn topology_settings_cannot_take_options_from_a_source() {
    struct Hosts;

    impl nebula_schema::OptionSource for Hosts {
        const KEY: &'static str = "test.hosts";

        async fn load(
            _: nebula_schema::LoaderContext,
        ) -> Result<
            nebula_schema::LoaderResult<nebula_schema::SelectOption>,
            nebula_schema::ValidationError,
        > {
            unreachable!("topology settings never load options")
        }
    }

    #[derive(nebula_schema::Schema)]
    #[expect(dead_code, reason = "only the schema is admitted")]
    struct Settings {
        #[property(options(source = Hosts))]
        host: String,
    }

    let report = settings_schema::<Settings>().expect_err("no request loads these options");

    assert!(
        report
            .errors()
            .any(|error| error.code() == "loader.not_registered")
    );
}

#[tokio::test]
async fn invalid_resilience_overrides_fail_before_manager_publication() {
    let manager = Manager::new();
    let expr_engine = ExpressionEngine::with_cache_size(16);
    let mut registry = ResourceActivatorRegistry::new();
    registry
        .insert("limited", test_factory(Arc::new(AtomicU64::new(0))))
        .expect("test resource metadata admits");

    for invalid in [
        serde_json::json!({ "rate": { "requests": 0, "period_ms": 1000 } }),
        serde_json::json!({ "rate": { "requests": 10 } }),
        serde_json::json!({ "rate": { "requests": 10, "period_ms": 1000, "per_minute": 1 } }),
        // The bare rate of the former `rate_limit` column is not a document.
        serde_json::json!({ "requests": 10, "period_ms": 1000 }),
    ] {
        let error = registry
            .validate_resilience_override("limited", Some(&invalid))
            .expect_err("validation rejects it");
        assert!(
            !error.to_string().contains("per_minute"),
            "messages never restate submitted input: {error}"
        );
        let mut bad_request = request(&expr_engine);
        bad_request.resilience_override = Some(invalid.clone());
        assert!(
            registry
                .register("limited", &manager, bad_request)
                .await
                .is_err(),
            "{invalid} must reject the registration"
        );
    }
    assert!(
        manager
            .get_any(&crate::key_of::<TestRes>(), &ScopeLevel::Global)
            .is_none()
    );

    let valid = serde_json::json!({ "rate": { "requests": 30, "period_ms": 1000 } });
    registry
        .validate_resilience_override("limited", Some(&valid))
        .expect("a kind that declares no rate accepts any");
    let mut good_request = request(&expr_engine);
    good_request.resilience_override = Some(valid);
    registry
        .register("limited", &manager, good_request)
        .await
        .expect("valid override registers");
    assert!(matches!(
        registry.validate_resilience_override("unknown", None),
        Err(RegistrarError::UnknownKind(_))
    ));
}
