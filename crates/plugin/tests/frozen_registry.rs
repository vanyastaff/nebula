use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicUsize, Ordering},
};

use nebula_action::{
    Action, ActionContext, ActionError, ActionFactory, ActionMetadata, ActionResult,
    InstanceFactory, StatelessAction,
};
use nebula_core::{
    ActionKey, ArtifactSetDigest, CredentialKey, Dependencies, PluginKey, ResourceKey, WorkflowId,
    WorkflowVersionId, node_key,
};
use nebula_credential::{
    AnyCredential, Component, CredentialContext, Metadata, RefreshAttempt, RefreshReport,
    RegisterError, SecretString, SecretToken, error::CredentialError, kind,
    resolve::StaticResolveResult,
};
use nebula_error::Classify;
use nebula_metadata::{PluginDependency, PluginManifest};
use nebula_plugin::{
    Plugin, PluginManifestBuilder, PluginRegistry, RegistryFreezeError, ResolvedPlugin,
    RuntimeContractVersion, WorkerFlavorContext,
};
use nebula_resource::{KindActivator, Provider, Resident, ResidentConfig, ResourceFactory};
use nebula_workflow::{NodeDefinition, WorkflowBuilder};
use semver::{Version, VersionReq};

#[derive(Clone)]
struct MetadataFixture<const INDEX: usize>;

impl<const INDEX: usize> nebula_resource::HasCredentialSlots for MetadataFixture<INDEX> {
    fn credential_slot_epoch(&self) -> u64 {
        0
    }

    fn declares_credential_slots() -> bool {
        false
    }
}

impl<const INDEX: usize> nebula_core::DeclaresDependencies for MetadataFixture<INDEX> {}

impl<const INDEX: usize> Component for MetadataFixture<INDEX> {
    type Kind = kind::Resource;
    type Config = ();

    const KEY: &'static str = match INDEX {
        0 => "alpha.db",
        1 => "alpha.internal_resource",
        2 => "acme.storage.db",
        _ => panic!("resource metadata fixture index is not declared"),
    };

    fn metadata() -> Metadata {
        Metadata::new(nebula_resource::metadata_name!("Metadata fixture"), "")
    }
}

#[async_trait::async_trait]
impl<const INDEX: usize> Provider for MetadataFixture<INDEX> {
    type Instance = ();
    type Topology = Resident<Self>;

    async fn create(
        &self,
        _config: &(),
        _context: &nebula_resource::ResourceContext,
    ) -> Result<(), nebula_resource::Error> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl<const INDEX: usize> nebula_resource::ResidentProvider for MetadataFixture<INDEX> {}

fn resource_factory_at<const INDEX: usize>() -> Arc<dyn ResourceFactory> {
    let factory = KindActivator::<MetadataFixture<INDEX>, _, _>::new(
        || MetadataFixture,
        nebula_resource::topology::fixed(|| Resident::new(ResidentConfig::default())),
    );
    Arc::new(factory)
}

fn resource_factory(key: &str) -> Arc<dyn ResourceFactory> {
    match key {
        "alpha.db" => resource_factory_at::<0>(),
        "alpha.internal_resource" => resource_factory_at::<1>(),
        "acme.storage.db" => resource_factory_at::<2>(),
        _ => panic!("resource factory fixture key `{key}` is not declared"),
    }
}

/// One fixture action type per key: a key is its type's `KEY`.
fn action_factory_at<const INDEX: usize>() -> Arc<dyn ActionFactory> {
    Arc::new(
        InstanceFactory::new(MetadataAction::<INDEX>)
            .expect("test action metadata admits through its structural factory"),
    )
}

fn action_factory(key: &str) -> Arc<dyn ActionFactory> {
    match key {
        "alpha.run" => action_factory_at::<0>(),
        "alpha.execute" => action_factory_at::<1>(),
        "alpha.internal_action" => action_factory_at::<2>(),
        "acme.storage.run" => action_factory_at::<3>(),
        "acme.storage.copy" => action_factory_at::<4>(),
        "acme.storage.move" => action_factory_at::<5>(),
        _ => panic!("action factory fixture key `{key}` is not declared"),
    }
}

struct MetadataAction<const INDEX: usize>;

impl<const INDEX: usize> Action for MetadataAction<INDEX> {
    const KEY: &'static str = match INDEX {
        0 => "alpha.run",
        1 => "alpha.execute",
        2 => "alpha.internal_action",
        3 => "acme.storage.run",
        4 => "acme.storage.copy",
        5 => "acme.storage.move",
        _ => panic!("action metadata fixture index is not declared"),
    };
    type Input = serde_json::Value;
    type Output = serde_json::Value;

    fn metadata() -> ActionMetadata {
        ActionMetadata::new(
            nebula_action::MetadataName::try_from(Self::KEY).expect("fixture display name"),
            "test action",
        )
        .with_effect_contract(nebula_action::effect::ActionEffectContract::ReadOnly)
    }

    fn dependencies() -> &'static Dependencies {
        static DEPENDENCIES: OnceLock<Dependencies> = OnceLock::new();
        DEPENDENCIES.get_or_init(Dependencies::new)
    }
}

impl<const INDEX: usize> StatelessAction for MetadataAction<INDEX> {
    async fn execute(
        &self,
        input: serde_json::Value,
        _context: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<serde_json::Value>, ActionError> {
        Ok(ActionResult::success(input))
    }
}

static OBSERVED_ACTION_METADATA_READS: AtomicUsize = AtomicUsize::new(0);
static OBSERVED_ACTION_DEPENDENCY_READS: AtomicUsize = AtomicUsize::new(0);

struct ObservedAction;

impl Action for ObservedAction {
    const KEY: &'static str = "alpha.run";
    type Input = serde_json::Value;
    type Output = serde_json::Value;

    fn metadata() -> ActionMetadata {
        OBSERVED_ACTION_METADATA_READS.fetch_add(1, Ordering::Relaxed);
        ActionMetadata::new(
            nebula_action::metadata_name!("Run"),
            "Observed action admission fixture",
        )
        .with_effect_contract(nebula_action::effect::ActionEffectContract::ReadOnly)
    }

    fn dependencies() -> &'static Dependencies {
        OBSERVED_ACTION_DEPENDENCY_READS.fetch_add(1, Ordering::Relaxed);
        static DEPENDENCIES: OnceLock<Dependencies> = OnceLock::new();
        DEPENDENCIES.get_or_init(Dependencies::new)
    }
}

impl StatelessAction for ObservedAction {
    async fn execute(
        &self,
        input: serde_json::Value,
        _context: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<serde_json::Value>, ActionError> {
        Ok(ActionResult::success(input))
    }
}

fn observed_action_factory() -> Arc<dyn ActionFactory> {
    OBSERVED_ACTION_METADATA_READS.store(0, Ordering::Relaxed);
    OBSERVED_ACTION_DEPENDENCY_READS.store(0, Ordering::Relaxed);
    Arc::new(
        InstanceFactory::new(ObservedAction)
            .expect("observed action metadata admits through its structural factory"),
    )
}

macro_rules! credential_fixture {
    ($type:ident, $key:literal) => {
        struct $type;

        #[nebula_credential::credential(key = $key, name = "Test credential", description = "test credential")]
        impl $type {
            type Config = ();
            type Scheme = SecretToken;
            type State = SecretToken;

            fn project(state: &SecretToken) -> SecretToken {
                state.clone()
            }

            async fn resolve(
                _properties: &(),
                _context: &CredentialContext,
            ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
                Ok(StaticResolveResult::Complete(SecretToken::new(
                    SecretString::new("fixture"),
                )))
            }
        }
    };
}

credential_fixture!(AlphaAuthCredential, "alpha.auth");
credential_fixture!(AlphaInternalCredential, "alpha.internal_credential");
credential_fixture!(AcmeStorageCredential, "acme.storage.auth");

fn test_credential(key: &str) -> Arc<dyn AnyCredential> {
    match key {
        "alpha.auth" => Arc::new(AlphaAuthCredential),
        "alpha.internal_credential" => Arc::new(AlphaInternalCredential),
        "acme.storage.auth" => Arc::new(AcmeStorageCredential),
        _ => panic!("credential metadata fixture key `{key}` is not declared"),
    }
}

struct TestPlugin {
    manifest: PluginManifest,
    actions: Vec<Arc<dyn ActionFactory>>,
    credentials: Vec<Arc<dyn AnyCredential>>,
    resources: Vec<Arc<dyn ResourceFactory>>,
}

impl std::fmt::Debug for TestPlugin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TestPlugin")
            .field("key", self.manifest.key())
            .finish()
    }
}

impl TestPlugin {
    fn empty(builder: PluginManifestBuilder) -> Self {
        Self {
            manifest: builder.build().expect("test manifest must be valid"),
            actions: Vec::new(),
            credentials: Vec::new(),
            resources: Vec::new(),
        }
    }

    fn with_components(
        builder: PluginManifestBuilder,
        action_key: &str,
        credential_key: &str,
        resource_key: &str,
    ) -> Self {
        Self {
            manifest: builder.build().expect("test manifest must be valid"),
            actions: vec![action_factory(action_key)],
            credentials: vec![test_credential(credential_key)],
            resources: vec![resource_factory(resource_key)],
        }
    }
}

impl Plugin for TestPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn actions(&self) -> Vec<Arc<dyn ActionFactory>> {
        self.actions.clone()
    }

    fn credentials(&self) -> Vec<Arc<dyn AnyCredential>> {
        self.credentials.clone()
    }

    fn resources(&self) -> Vec<Arc<dyn ResourceFactory>> {
        self.resources.clone()
    }
}

fn resolved(plugin: TestPlugin) -> Arc<ResolvedPlugin> {
    Arc::new(ResolvedPlugin::from(plugin).expect("test plugin must resolve"))
}

fn register(registry: &mut PluginRegistry, plugin: TestPlugin) {
    registry
        .register(resolved(plugin))
        .expect("test plugin registration must succeed");
}

fn dependency(key: &str, requirement: &str) -> PluginDependency {
    PluginDependency::new(
        key.parse().expect("test dependency key must be valid"),
        VersionReq::parse(requirement).expect("test dependency requirement must be valid"),
    )
}

fn empty_plugin(key: &str, version: &str) -> TestPlugin {
    TestPlugin::empty(
        PluginManifest::builder(key, key)
            .version(Version::parse(version).expect("test plugin version must be valid")),
    )
}

fn component_plugin(
    key: &str,
    version: &str,
    action_key: &str,
    credential_key: &str,
    resource_key: &str,
) -> TestPlugin {
    TestPlugin::with_components(
        PluginManifest::builder(key, key)
            .version(Version::parse(version).expect("test plugin version must be valid")),
        action_key,
        credential_key,
        resource_key,
    )
}

fn freeze(
    registry: PluginRegistry,
    artifact_byte: u8,
    runtime_version: &str,
) -> nebula_plugin::FrozenPluginRegistry {
    registry
        .freeze(
            ArtifactSetDigest::from_bytes([artifact_byte; 32]),
            runtime_version
                .parse::<RuntimeContractVersion>()
                .expect("test runtime version must be valid"),
        )
        .expect("test registry must freeze")
}

/// Admission reads both, to check the form against the slots, and the resolved
/// plugin takes its snapshot of the dependencies. Nobody asks the action again.
fn assert_action_projection_is_a_snapshot() {
    assert_eq!(OBSERVED_ACTION_METADATA_READS.load(Ordering::Relaxed), 1);
    assert_eq!(OBSERVED_ACTION_DEPENDENCY_READS.load(Ordering::Relaxed), 2);
}

#[test]
fn resolved_plugin_snapshots_contracts_for_frozen_use() {
    let plugin = TestPlugin {
        manifest: PluginManifest::builder("alpha", "alpha")
            .build()
            .expect("test manifest must be valid"),
        actions: vec![observed_action_factory()],
        credentials: vec![Arc::new(AlphaAuthCredential)],
        resources: vec![resource_factory("alpha.db")],
    };
    let resolved = Arc::new(ResolvedPlugin::from(plugin).expect("test plugin must resolve"));

    assert_action_projection_is_a_snapshot();

    assert_eq!(resolved.actions().count(), 1);
    assert_eq!(resolved.credentials().count(), 1);
    assert_eq!(resolved.resources().count(), 1);
    let mut registry = PluginRegistry::new();
    registry
        .register(resolved)
        .expect("test plugin registration must succeed");
    let frozen = freeze(registry, 0x33, "1.0.0");
    assert_eq!(frozen.all_actions().count(), 1);
    assert_eq!(frozen.all_credentials().count(), 1);
    assert_eq!(frozen.all_resources().count(), 1);

    let workflow = WorkflowBuilder::new("snapshot proof")
        .id(WorkflowId::from_bytes([0x34; 16]))
        .add_node(
            NodeDefinition::new(node_key!("run"), "Run", "alpha", "run")
                .expect("test node is valid"),
        )
        .build()
        .expect("test workflow is valid");
    let plan = frozen
        .compile_graph_v1(WorkflowVersionId::from_bytes([0x35; 16]), &workflow)
        .expect("the snapshot-backed workflow compiles");
    plan.validate_against(&frozen)
        .expect("compatibility consumes the same snapshots");

    assert_action_projection_is_a_snapshot();
}

#[test]
fn canonical_descriptor_and_worker_revision_match_golden_vectors() {
    let mut registry = PluginRegistry::new();
    register(&mut registry, empty_plugin("base", "1.4.0+linux.x86-64"));
    register(
        &mut registry,
        TestPlugin::with_components(
            PluginManifest::builder("alpha", "alpha")
                .version(Version::parse("2.0.0-rc.1+build.7").unwrap())
                .dependency(dependency("base", ">=1.0.0-alpha.1, <2, >=1.0.0-alpha.1")),
            "alpha.run",
            "alpha.auth",
            "alpha.db",
        ),
    );

    let frozen = freeze(registry, 0x11, "1.0.0+runtime.9");

    assert_eq!(
        frozen.plugin_set().id().to_string(),
        "896bebef54fd67cb6493735e6159a6ba11fbff685025eff9627e32322b5af492"
    );
    assert_eq!(
        frozen.revision().id().to_string(),
        "db6e79172ed7b278b14ee234b94f827b80aa9fc5dda8b1f606ee5267bfcf5dd6"
    );

    let alpha = &frozen.plugin_set().plugins()[0];
    assert_eq!(alpha.key().as_str(), "alpha");
    assert_eq!(alpha.version().to_string(), "2.0.0-rc.1");
    assert_eq!(alpha.action_keys()[0].as_str(), "alpha.run");
    assert_eq!(alpha.credential_keys()[0].as_str(), "alpha.auth");
    assert_eq!(alpha.resource_keys()[0].as_str(), "alpha.db");
    assert_eq!(alpha.dependencies()[0].key().as_str(), "base");
    assert_eq!(
        alpha.dependencies()[0].req().to_string(),
        ">=1.0.0-alpha.1, <2"
    );
}

fn dependency_registry(
    dependency_order: &[(&str, &str)],
    registration_order: &[&str],
) -> PluginRegistry {
    let mut registry = PluginRegistry::new();
    for key in registration_order {
        match *key {
            "application" => {
                let mut application = PluginManifest::builder("application", "application");
                for (key, requirement) in dependency_order {
                    application = application.dependency(dependency(key, requirement));
                }
                register(&mut registry, TestPlugin::empty(application));
            },
            "auxiliary" => register(&mut registry, empty_plugin("auxiliary", "3.2.0")),
            "base" => register(&mut registry, empty_plugin("base", "1.5.0")),
            unexpected => panic!("unexpected test plugin key: {unexpected}"),
        }
    }
    registry
}

#[test]
fn identity_is_invariant_to_registration_dependency_and_comparator_order() {
    let first = freeze(
        dependency_registry(
            &[
                ("base", ">= 1.0.0, < 2.0.0, >=1.0.0"),
                ("auxiliary", "^3.0.0"),
                ("base", "<2.0.0, >=1.0.0"),
            ],
            &["application", "base", "auxiliary"],
        ),
        1,
        "1.0.0",
    );
    let second = freeze(
        dependency_registry(
            &[("auxiliary", "^3.0.0"), ("base", "<2.0.0, >=1.0.0")],
            &["auxiliary", "base", "application"],
        ),
        1,
        "1.0.0",
    );

    assert_eq!(first.plugin_set().id(), second.plugin_set().id());
    assert_eq!(first.revision().id(), second.revision().id());
    assert_eq!(first.load_order(), second.load_order());
    assert_eq!(
        first
            .load_order()
            .iter()
            .map(PluginKey::as_str)
            .collect::<Vec<_>>(),
        vec!["auxiliary", "base", "application"]
    );
    assert_eq!(
        first
            .plugin_set()
            .plugins()
            .iter()
            .find(|descriptor| descriptor.key().as_str() == "application")
            .unwrap()
            .dependencies()
            .iter()
            .map(|dependency| { (dependency.key().as_str(), dependency.req().to_string(),) })
            .collect::<Vec<_>>(),
        vec![
            ("auxiliary", "^3.0.0".to_owned()),
            ("base", ">=1.0.0, <2.0.0".to_owned()),
        ]
    );
}

fn changed_dependency_registry(dependency_key: &str, requirement: &str) -> PluginRegistry {
    let mut registry = PluginRegistry::new();
    register(&mut registry, empty_plugin("base", "1.5.0"));
    register(&mut registry, empty_plugin("replacement", "1.5.0"));
    register(
        &mut registry,
        TestPlugin::empty(
            PluginManifest::builder("application", "application")
                .dependency(dependency(dependency_key, requirement)),
        ),
    );
    registry
}

#[test]
fn dependency_key_and_requirement_each_change_plugin_set_identity() {
    let baseline = freeze(changed_dependency_registry("base", "^1.0.0"), 1, "1.0.0");
    let key_changed = freeze(
        changed_dependency_registry("replacement", "^1.0.0"),
        1,
        "1.0.0",
    );
    let requirement_changed = freeze(
        changed_dependency_registry("base", ">=1.4.0, <2.0.0"),
        1,
        "1.0.0",
    );

    assert_ne!(baseline.plugin_set().id(), key_changed.plugin_set().id());
    assert_ne!(
        baseline.plugin_set().id(),
        requirement_changed.plugin_set().id()
    );
}

#[test]
fn component_keys_and_prerelease_are_logical_but_build_metadata_is_not() {
    let mut plain = PluginRegistry::new();
    register(
        &mut plain,
        component_plugin("alpha", "1.2.3", "alpha.run", "alpha.auth", "alpha.db"),
    );
    let mut build = PluginRegistry::new();
    register(
        &mut build,
        component_plugin(
            "alpha",
            "1.2.3+linux.x86-64",
            "alpha.run",
            "alpha.auth",
            "alpha.db",
        ),
    );
    let mut prerelease = PluginRegistry::new();
    register(
        &mut prerelease,
        component_plugin("alpha", "1.2.3-rc.1", "alpha.run", "alpha.auth", "alpha.db"),
    );
    let mut component_changed = PluginRegistry::new();
    register(
        &mut component_changed,
        component_plugin("alpha", "1.2.3", "alpha.execute", "alpha.auth", "alpha.db"),
    );

    let plain = freeze(plain, 1, "1.0.0");
    let build = freeze(build, 1, "1.0.0");
    let prerelease = freeze(prerelease, 1, "1.0.0");
    let component_changed = freeze(component_changed, 1, "1.0.0");

    assert_eq!(plain.plugin_set().id(), build.plugin_set().id());
    assert_ne!(plain.plugin_set().id(), prerelease.plugin_set().id());
    assert_ne!(plain.plugin_set().id(), component_changed.plugin_set().id());
}

#[test]
fn trusted_artifact_and_runtime_inputs_each_change_worker_revision() {
    let registry = || {
        let mut registry = PluginRegistry::new();
        register(&mut registry, empty_plugin("alpha", "1.0.0"));
        registry
    };

    let baseline = freeze(registry(), 1, "1.0.0");
    let artifact_changed = freeze(registry(), 2, "1.0.0");
    let runtime_changed = freeze(registry(), 1, "2.0.0");
    let runtime_build = freeze(registry(), 1, "1.0.0+build.7");

    assert_ne!(baseline.revision().id(), artifact_changed.revision().id());
    assert_ne!(baseline.revision().id(), runtime_changed.revision().id());
    assert_eq!(baseline.revision().id(), runtime_build.revision().id());
    assert_eq!(
        runtime_build
            .revision()
            .runtime_contract_version()
            .to_string(),
        "1.0.0"
    );
}

#[test]
fn freeze_preserves_dependency_validation_failures() {
    let empty = PluginRegistry::new()
        .freeze(
            ArtifactSetDigest::from_bytes([0; 32]),
            "1.0.0".parse().unwrap(),
        )
        .unwrap_err();
    assert!(matches!(empty, RegistryFreezeError::EmptyRegistry));
    assert_eq!(empty.code().as_str(), "PLUGIN_FREEZE:EMPTY_REGISTRY");

    let mut missing = PluginRegistry::new();
    register(
        &mut missing,
        TestPlugin::empty(
            PluginManifest::builder("application", "application")
                .dependency(dependency("missing", "^1.0.0")),
        ),
    );
    assert!(matches!(
        missing
            .freeze(
                ArtifactSetDigest::from_bytes([0; 32]),
                "1.0.0".parse().unwrap(),
            )
            .unwrap_err(),
        RegistryFreezeError::Dependency(
            nebula_plugin::PluginDependencyError::MissingDependency { .. }
        )
    ));

    let mut mismatch = PluginRegistry::new();
    register(&mut mismatch, empty_plugin("base", "1.0.0"));
    register(
        &mut mismatch,
        TestPlugin::empty(
            PluginManifest::builder("application", "application")
                .dependency(dependency("base", "^2.0.0")),
        ),
    );
    assert!(matches!(
        mismatch
            .freeze(
                ArtifactSetDigest::from_bytes([0; 32]),
                "1.0.0".parse().unwrap(),
            )
            .unwrap_err(),
        RegistryFreezeError::Dependency(nebula_plugin::PluginDependencyError::VersionMismatch(_))
    ));

    let mut cycle = PluginRegistry::new();
    register(
        &mut cycle,
        TestPlugin::empty(
            PluginManifest::builder("alpha", "alpha").dependency(dependency("beta", "*")),
        ),
    );
    register(
        &mut cycle,
        TestPlugin::empty(
            PluginManifest::builder("beta", "beta").dependency(dependency("alpha", "*")),
        ),
    );
    assert!(matches!(
        cycle
            .freeze(
                ArtifactSetDigest::from_bytes([0; 32]),
                "1.0.0".parse().unwrap(),
            )
            .unwrap_err(),
        RegistryFreezeError::Dependency(nebula_plugin::PluginDependencyError::Cycle { .. })
    ));
}

#[test]
fn unsupported_fingerprint_operator_error_is_stable_and_classified() {
    let error = RegistryFreezeError::UnsupportedVersionRequirement {
        plugin: "application".parse().unwrap(),
        dependency: "base".parse().unwrap(),
    };

    assert_eq!(error.category(), nebula_error::ErrorCategory::Validation);
    assert_eq!(
        error.code().as_str(),
        "PLUGIN_FREEZE:UNSUPPORTED_VERSION_REQUIREMENT"
    );
    assert_eq!(
        error.to_string(),
        "plugin `application` dependency `base` uses an unsupported version requirement"
    );
}

#[test]
fn frozen_registry_matches_mutable_read_surface_for_every_component_kind() {
    let mut registry = PluginRegistry::new();
    register(
        &mut registry,
        component_plugin("alpha", "1.0.0", "alpha.run", "alpha.auth", "alpha.db"),
    );

    let plugin_key: PluginKey = "alpha".parse().unwrap();
    let action_key: ActionKey = "alpha.run".parse().unwrap();
    let credential_key: CredentialKey = "alpha.auth".parse().unwrap();
    let resource_key: ResourceKey = "alpha.db".parse().unwrap();
    let mutable_action = registry.resolve_action(&action_key).unwrap();
    let mutable_credential = registry.resolve_credential(&credential_key).unwrap();
    let mutable_resource = registry.resolve_resource(&resource_key).unwrap();
    assert!(registry.contains(&plugin_key));
    assert_eq!(registry.all_actions().count(), 1);
    assert_eq!(registry.all_credentials().count(), 1);
    assert_eq!(registry.all_resources().count(), 1);

    let frozen = freeze(registry, 1, "1.0.0");

    assert!(frozen.contains(&plugin_key));
    assert_eq!(frozen.get(&plugin_key).unwrap().key(), &plugin_key);
    assert_eq!(frozen.iter().count(), 1);
    assert_eq!(frozen.len(), 1);
    assert!(!frozen.is_empty());
    assert_eq!(frozen.all_actions().count(), 1);
    assert_eq!(frozen.all_credentials().count(), 1);
    assert_eq!(frozen.all_resources().count(), 1);
    assert!(Arc::ptr_eq(
        &mutable_action,
        &frozen.resolve_action(&action_key).unwrap()
    ));
    assert!(Arc::ptr_eq(
        &mutable_credential,
        &frozen.resolve_credential(&credential_key).unwrap()
    ));
    assert!(Arc::ptr_eq(
        &mutable_resource,
        &frozen.resolve_resource(&resource_key).unwrap()
    ));
    assert_eq!(frozen.revision().plugin_set_id(), frozen.plugin_set().id());
}

/// Says it can be refreshed, though its scheme is a static secret.
struct UnsoundCredential;

#[nebula_credential::credential(key = "alpha.unsound", name = "Unsound")]
impl UnsoundCredential {
    type Config = ();
    type Scheme = SecretToken;
    type State = SecretToken;

    fn project(state: &SecretToken) -> SecretToken {
        state.clone()
    }

    async fn resolve(
        _properties: &(),
        _context: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(SecretToken::new(
            SecretString::new("fixture"),
        )))
    }

    async fn refresh(_state: &mut SecretToken, attempt: RefreshAttempt<'_>) -> RefreshReport {
        attempt.local_refresh_completed()
    }
}

#[test]
fn a_frozen_registry_holds_every_contributed_credential_type_ready_to_run() {
    let mut registry = PluginRegistry::new();
    for (plugin, credential) in [
        ("alpha", "alpha.auth"),
        ("acme.storage", "acme.storage.auth"),
    ] {
        let mut plugin = empty_plugin(plugin, "1.0.0");
        plugin.credentials.push(test_credential(credential));
        register(&mut registry, plugin);
    }

    let frozen = freeze(registry, 1, "1.0.0");

    let mut keys: Vec<_> = frozen.credential_registry().iter_keys().collect();
    keys.sort_unstable();
    assert_eq!(keys, ["acme.storage.auth", "alpha.auth"]);
}

#[test]
fn a_credential_type_that_cannot_run_stops_the_freeze() {
    let mut plugin = empty_plugin("alpha", "1.0.0");
    plugin.credentials = vec![test_credential("alpha.auth"), Arc::new(UnsoundCredential)];
    let mut registry = PluginRegistry::new();
    register(&mut registry, plugin);

    let error = registry
        .freeze(
            ArtifactSetDigest::from_bytes([0x71; 32]),
            "1.0.0".parse().unwrap(),
        )
        .expect_err("a refresh the scheme cannot have must not reach a running process");

    std::assert_matches!(
        &error,
        RegistryFreezeError::Credential {
            plugin,
            source: RegisterError::UnsoundFamily { key, .. },
        } if plugin.as_str() == "alpha" && key.as_str() == "alpha.unsound"
    );
    assert_eq!(error.code().as_str(), "PLUGIN_FREEZE:CREDENTIAL_ADMISSION");
    assert_eq!(error.category(), nebula_error::ErrorCategory::Validation);
}

#[test]
fn frozen_registry_debug_is_stable_and_omits_registry_contents() {
    let mut registry = PluginRegistry::new();
    register(
        &mut registry,
        component_plugin(
            "alpha",
            "1.0.0",
            "alpha.internal_action",
            "alpha.internal_credential",
            "alpha.internal_resource",
        ),
    );
    let frozen = freeze(registry, 1, "1.0.0");

    let debug = format!("{frozen:?}");

    assert_eq!(
        debug,
        format!(
            "FrozenPluginRegistry {{ count: 1, plugin_set_id: {:?}, revision_id: {:?} }}",
            frozen.plugin_set().id(),
            frozen.revision().id()
        )
    );
    assert!(!debug.contains("alpha"));
    assert!(!debug.contains("internal_action"));
    assert!(!debug.contains("internal_credential"));
    assert!(!debug.contains("internal_resource"));
}

#[test]
fn worker_flavor_context_is_derived_from_the_frozen_registry() {
    let mut registry = PluginRegistry::new();
    register(&mut registry, empty_plugin("beta", "1.0.0"));
    register(&mut registry, empty_plugin("alpha", "1.0.0"));
    let frozen = freeze(registry, 7, "1.0.0");

    let context = WorkerFlavorContext::from_registry(&frozen);

    assert_eq!(context.revision_id(), frozen.revision().id());
    assert_eq!(
        context
            .plugin_keys()
            .iter()
            .map(PluginKey::as_str)
            .collect::<Vec<_>>(),
        vec!["alpha", "beta"]
    );
}

#[test]
fn runtime_contract_parse_error_is_stable_and_classified() {
    let error = "not-semver"
        .parse::<RuntimeContractVersion>()
        .expect_err("invalid semantic version must fail");

    assert_eq!(error.category(), nebula_error::ErrorCategory::Validation);
    assert_eq!(
        error.code().as_str(),
        "PLUGIN_FLAVOR:INVALID_RUNTIME_CONTRACT_VERSION"
    );
    assert!(!error.source_error().to_string().is_empty());
    assert_eq!(error.to_string(), "invalid runtime contract version");
}

#[test]
fn freeze_refuses_component_key_owned_by_overlapping_plugin_namespaces() {
    for (kind, key) in [
        ("action", "acme.storage.run"),
        ("credential", "acme.storage.auth"),
        ("resource", "acme.storage.db"),
    ] {
        let mut registry = PluginRegistry::new();
        for owner in ["acme", "acme.storage"] {
            let mut plugin = empty_plugin(owner, "1.0.0");
            match kind {
                "action" => plugin.actions.push(action_factory(key)),
                "credential" => plugin.credentials.push(test_credential(key)),
                "resource" => plugin.resources.push(resource_factory(key)),
                _ => unreachable!("test enumerates supported component kinds"),
            }
            // Both namespace checks admit the key, so mutable registration
            // succeeds. Frozen lookup by full key must have one owner.
            register(&mut registry, plugin);
        }
        let error = registry
            .freeze(
                ArtifactSetDigest::from_bytes([0x71; 32]),
                "1.0.0".parse().unwrap(),
            )
            .expect_err("ambiguous component ownership must refuse freeze");
        match &error {
            RegistryFreezeError::DuplicateComponentKey {
                kind: actual_kind,
                key: actual_key,
                first,
                second,
            } => {
                assert_eq!(actual_kind.to_string(), kind);
                assert_eq!(actual_key, key);
                assert_eq!((first.as_str(), second.as_str()), ("acme", "acme.storage"));
            },
            other => panic!("expected DuplicateComponentKey for {kind}, got {other:?}"),
        }
        assert_eq!(
            error.code().as_str(),
            "PLUGIN_FREEZE:DUPLICATE_COMPONENT_KEY"
        );
        assert_eq!(error.category(), nebula_error::ErrorCategory::Validation);
    }
}

#[test]
fn freeze_reports_the_smallest_of_several_ambiguous_keys() {
    // Each plugin's actions sit in a per-process randomly seeded map, so the
    // reported key must come from an explicit order, not iteration order.
    for _ in 0..16 {
        let mut registry = PluginRegistry::new();
        for owner in ["acme", "acme.storage"] {
            let mut plugin = empty_plugin(owner, "1.0.0");
            for key in ["acme.storage.run", "acme.storage.copy", "acme.storage.move"] {
                plugin.actions.push(action_factory(key));
            }
            register(&mut registry, plugin);
        }
        let error = registry
            .freeze(
                ArtifactSetDigest::from_bytes([0x72; 32]),
                "1.0.0".parse().unwrap(),
            )
            .expect_err("ambiguous component ownership must refuse freeze");
        assert_eq!(
            error.to_string(),
            "action key `acme.storage.copy` is exposed by both plugin `acme` and plugin `acme.storage`"
        );
    }
}

#[test]
fn freeze_admits_overlapping_plugin_namespaces_with_distinct_keys() {
    let mut outer = empty_plugin("acme", "1.0.0");
    outer.actions.push(action_factory("acme.storage.run"));
    outer.credentials.push(test_credential("acme.storage.auth"));
    let mut inner = empty_plugin("acme.storage", "1.0.0");
    inner.resources.push(resource_factory("acme.storage.db"));
    let mut registry = PluginRegistry::new();
    register(&mut registry, outer);
    register(&mut registry, inner);

    let frozen = freeze(registry, 0x72, "1.0.0");
    let owner = |key: &str| {
        frozen
            .all_actions()
            .map(|(plugin, action)| (plugin, action.definition().base().key().to_string()))
            .chain(
                frozen
                    .all_credentials()
                    .map(|(plugin, credential)| (plugin, credential.key().to_string())),
            )
            .chain(
                frozen
                    .all_resources()
                    .map(|(plugin, resource)| (plugin, resource.key().to_string())),
            )
            .find(|(_, component)| component == key)
            .map(|(plugin, _)| plugin.to_string())
    };
    assert_eq!(owner("acme.storage.run").as_deref(), Some("acme"));
    assert_eq!(owner("acme.storage.auth").as_deref(), Some("acme"));
    assert_eq!(owner("acme.storage.db").as_deref(), Some("acme.storage"));
}
