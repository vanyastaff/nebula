//! Explicit frozen action contracts for the HTTP workflow fixtures.

use std::sync::Arc;

use nebula_action::{Action, ActionMetadata, ActionResult, InstanceFactory, StatelessAction};
use nebula_engine::{
    PlanFlavorRevisionInstaller, PlanFlavorRevisionLoader, WorkflowActivationService,
    WorkflowStartService, WorkflowStores,
};
use nebula_plugin::{Plugin, PluginManifest, PluginRegistry, ResolvedPlugin};
use nebula_storage::{InMemoryExecutionStore, InMemoryWorkflowStore};
use nebula_storage_port::store::WorkflowVersionStore;

thread_local! {
    /// The version of `core.echo` in the build that a test puts together.
    static ECHO_VERSION: std::cell::Cell<&'static str> = const { std::cell::Cell::new("1.0.0") };
}

#[derive(Debug)]
struct Echo;

impl Action for Echo {
    const KEY: &'static str = "core.echo";
    type Input = serde_json::Value;
    type Output = serde_json::Value;

    fn metadata() -> ActionMetadata {
        ActionMetadata::new(nebula_action::metadata_name!("Echo"), "HTTP fixture echo")
            .with_version(ECHO_VERSION.get().parse().unwrap())
            .with_effect_contract(nebula_action::effect::ActionEffectContract::ReadOnly)
    }

    fn dependencies() -> &'static nebula_core::Dependencies {
        static DEPENDENCIES: std::sync::OnceLock<nebula_core::Dependencies> =
            std::sync::OnceLock::new();
        DEPENDENCIES.get_or_init(nebula_core::Dependencies::new)
    }
}

impl StatelessAction for Echo {
    async fn execute(
        &self,
        input: Self::Input,
        _context: &(impl nebula_action::ActionContext + ?Sized),
    ) -> Result<ActionResult<Self::Output>, nebula_action::ActionError> {
        Ok(ActionResult::success(input))
    }
}

/// The settings of an action with a secret field.
#[derive(serde::Deserialize, nebula_schema::Schema)]
#[expect(dead_code, reason = "only the schema of the settings is read")]
struct LoginInput {
    user: String,
    #[property(input(secret))]
    password: Option<nebula_credential::SecretString>,
}

#[derive(Debug)]
struct Login;

impl Action for Login {
    const KEY: &'static str = "core.login";
    type Input = LoginInput;
    type Output = ();

    fn metadata() -> ActionMetadata {
        ActionMetadata::new(nebula_action::metadata_name!("Login"), "HTTP fixture login")
            .with_effect_contract(nebula_action::effect::ActionEffectContract::ReadOnly)
    }

    fn dependencies() -> &'static nebula_core::Dependencies {
        Echo::dependencies()
    }
}

impl StatelessAction for Login {
    async fn execute(
        &self,
        _input: Self::Input,
        _context: &(impl nebula_action::ActionContext + ?Sized),
    ) -> Result<ActionResult<Self::Output>, nebula_action::ActionError> {
        Ok(ActionResult::success(()))
    }
}

#[derive(Debug)]
struct FixturePlugin {
    manifest: PluginManifest,
    slow_started: Arc<tokio::sync::Notify>,
}

impl Plugin for FixturePlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn actions(&self) -> Vec<Arc<dyn nebula_action::ActionFactory>> {
        vec![
            Arc::new(InstanceFactory::new(Echo).expect("valid test catalog definition")),
            Arc::new(InstanceFactory::new(Login).expect("valid test catalog definition")),
            Arc::new(
                InstanceFactory::new(super::engine_seam::SlowAction {
                    started: Arc::clone(&self.slow_started),
                })
                .expect("valid test catalog definition"),
            ),
        ]
    }
}

pub(crate) struct RuntimeFixture {
    pub(crate) registry: Arc<nebula_plugin::FrozenPluginRegistry>,
    pub(crate) loader: Arc<PlanFlavorRevisionLoader>,
    pub(crate) slow_started: Arc<tokio::sync::Notify>,
}

pub(super) fn services(
    workflows: &InMemoryWorkflowStore,
    versions: Arc<dyn WorkflowVersionStore>,
    executions: &InMemoryExecutionStore,
) -> (
    Arc<WorkflowActivationService>,
    Arc<WorkflowStartService>,
    RuntimeFixture,
) {
    let slow_started = Arc::new(tokio::sync::Notify::new());
    let frozen = build(0x63, Arc::clone(&slow_started));
    let (activation, start) = services_of(Arc::clone(&frozen), workflows, versions, executions);
    (
        Arc::new(activation),
        Arc::new(start),
        RuntimeFixture {
            registry: frozen,
            loader: Arc::new(PlanFlavorRevisionLoader::new(Arc::new(
                executions.plan_flavor_catalog(),
            ))),
            slow_started,
        },
    )
}

/// Activation and start of a build of the test's own, on the stores of a harness.
pub(super) fn services_of(
    registry: Arc<nebula_plugin::FrozenPluginRegistry>,
    workflows: &InMemoryWorkflowStore,
    versions: Arc<dyn WorkflowVersionStore>,
    executions: &InMemoryExecutionStore,
) -> (WorkflowActivationService, WorkflowStartService) {
    let activation = WorkflowActivationService::new(
        Arc::new(workflows.clone()),
        Arc::clone(&versions),
        Arc::clone(&registry),
        PlanFlavorRevisionInstaller::new(Arc::new(executions.plan_flavor_catalog())),
        Arc::new(nebula_core::accessor::SystemClock),
    );
    let start = start_service(workflows, versions, executions, registry);
    (activation, start)
}

/// Starts workflows on the same stores as [`services`], from a build that has
/// `core.echo` in another version.
pub(super) fn start_on_another_build(
    workflows: &InMemoryWorkflowStore,
    versions: Arc<dyn WorkflowVersionStore>,
    executions: &InMemoryExecutionStore,
    echo_version: &'static str,
) -> Arc<WorkflowStartService> {
    ECHO_VERSION.set(echo_version);
    let registry = build(0x64, Arc::new(tokio::sync::Notify::new()));
    Arc::new(start_service(workflows, versions, executions, registry))
}

/// Says what a build that has `core.echo` in another version thinks of the
/// executions of [`services`].
pub(super) fn carry_over_on_another_build(
    versions: Arc<dyn WorkflowVersionStore>,
    executions: &InMemoryExecutionStore,
    echo_version: &'static str,
) -> Arc<nebula_engine::ExecutionCarryOverService> {
    ECHO_VERSION.set(echo_version);
    let catalog = Arc::new(executions.plan_flavor_catalog());
    Arc::new(nebula_engine::ExecutionCarryOverService::new(
        nebula_engine::ExecutionRecords {
            versions,
            executions: Arc::new(executions.clone()),
            contracts: Arc::new(nebula_storage::inmem::InMemoryStartAcceptanceStore::new(
                executions,
            )),
            operations: Arc::new(nebula_storage::inmem::InMemoryOperationLedger::new(
                executions,
            )),
            checkpoints: Arc::new(nebula_storage::inmem::InMemoryCheckpointStore::new(
                executions,
            )),
        },
        PlanFlavorRevisionLoader::new(catalog.clone()),
        PlanFlavorRevisionInstaller::new(catalog),
        build(0x64, Arc::new(tokio::sync::Notify::new())),
        Arc::new(nebula_core::accessor::SystemClock),
    ))
}

fn build(
    digest: u8,
    slow_started: Arc<tokio::sync::Notify>,
) -> Arc<nebula_plugin::FrozenPluginRegistry> {
    let mut registry = PluginRegistry::new();
    registry
        .register(Arc::new(
            ResolvedPlugin::from(FixturePlugin {
                manifest: PluginManifest::builder("core", "HTTP fixture")
                    .build()
                    .unwrap(),
                slow_started,
            })
            .unwrap(),
        ))
        .unwrap();
    Arc::new(
        registry
            .freeze(
                nebula_core::ArtifactSetDigest::from_bytes([digest; 32]),
                "1.0.0".parse().unwrap(),
            )
            .unwrap(),
    )
}

fn start_service(
    workflows: &InMemoryWorkflowStore,
    versions: Arc<dyn WorkflowVersionStore>,
    executions: &InMemoryExecutionStore,
    registry: Arc<nebula_plugin::FrozenPluginRegistry>,
) -> WorkflowStartService {
    WorkflowStartService::new(
        WorkflowStores {
            workflow: Arc::new(workflows.clone()),
            versions,
        },
        Arc::new(executions.clone()),
        Arc::new(nebula_storage::inmem::InMemoryStartAcceptanceStore::new(
            executions,
        )),
        PlanFlavorRevisionLoader::new(Arc::new(executions.plan_flavor_catalog())),
        PlanFlavorRevisionInstaller::new(Arc::new(executions.plan_flavor_catalog())),
        registry,
        Arc::new(nebula_core::accessor::SystemClock),
        Default::default(),
    )
    .unwrap()
}

/// Action and plugin catalogs holding the same frozen fixture contracts, for
/// the `/actions` and `/plugins` read models.
pub(super) fn catalog() -> (
    Arc<nebula_engine::ActionRegistry>,
    Arc<tokio::sync::RwLock<PluginRegistry>>,
) {
    let actions = nebula_engine::ActionRegistry::new();
    actions.register_factory(Arc::new(
        InstanceFactory::new(Echo).expect("valid test catalog definition"),
    ));
    let mut plugins = PluginRegistry::new();
    plugins
        .register(Arc::new(
            ResolvedPlugin::from(FixturePlugin {
                manifest: PluginManifest::builder("core", "HTTP fixture")
                    .build()
                    .unwrap(),
                slow_started: Arc::new(tokio::sync::Notify::new()),
            })
            .unwrap(),
        ))
        .unwrap();
    (
        Arc::new(actions),
        Arc::new(tokio::sync::RwLock::new(plugins)),
    )
}
