//! Real owner adapters and pure action fixtures for worker restart tests.
use nebula_action::{
    Action, ActionError, ActionFactory, ActionOutput, ActionResult, RemoteEffectInstanceFactory,
    StatelessAction, WaitCondition,
    effect::{
        ActionEffectContract, EffectFailureCode, EffectInvocationContext, EffectInvocationOutcome,
        EffectPreparationContext, EffectPreparationError, PreparedEffectAdapter,
        PreparedRemoteEffect, RemoteDestinationGuarantee, RemoteEffectAction,
        RemoteEffectDeclarationError, RemoteEffectDescriptor, RemoteEffectPolicy,
    },
};
use nebula_core::{Dependencies, ExecutionId, OperationId, WorkflowId, action_key, node_key};
use nebula_engine::{
    ActionRegistry, ActionRuntime, DataPassingPolicy, ExecutionCarryOverService, ExecutionRecords,
    ExecutionStores, InProcessRunner, PlanFlavorRevisionInstaller, PlanFlavorRevisionLoader,
    ResourceFanoutCoordinator, WorkflowEngine, WorkflowStartService,
};
use nebula_execution::{
    ExecutionBudget, ExecutionContractBundle, ExecutionRevisions, ExecutionState,
};
use nebula_metrics::MetricsRegistry;
use nebula_plugin::{FrozenPluginRegistry, Plugin, PluginManifest, PluginRegistry, ResolvedPlugin};
use nebula_storage_port::{
    FencingToken, Scope, StorageError,
    dto::{
        ClaimResourceRuntimeWorkRequest, ContractBundleRecord, ControlCommand, ControlMsg,
        MaterializedStart, NewExecution, ResourceLeaseHolder, ResourceLeaseTtl, ResourcePageSize,
        WorkflowActivation, WorkflowVersionRecord,
    },
    store::{
        ControlQueue, PlanFlavorCatalog, PlanFlavorCatalogWriter, StartAcceptanceStore,
        StartContractIdentity, StartMaterialization, WorkflowVersionStore,
    },
};
use nebula_workflow::{Connection, NodeDefinition, WorkflowDefinition};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

#[derive(Debug, Default)]
pub(super) struct EffectObservations {
    operation_ids: Mutex<Vec<OperationId>>,
    applied_requests: Mutex<HashSet<Vec<u8>>>,
    business_effects: AtomicU32,
}

impl EffectObservations {
    pub(super) fn operation_ids(&self) -> Vec<OperationId> {
        self.operation_ids.lock().unwrap().clone()
    }

    pub(super) fn business_effects(&self) -> u32 {
        self.business_effects.load(Ordering::SeqCst)
    }
}

struct RecoveryEffectAction {
    observations: Arc<EffectObservations>,
}

impl Action for RecoveryEffectAction {
    const KEY: &'static str = "recovery.send";
    type Input = serde_json::Value;
    type Output = serde_json::Value;

    fn metadata() -> nebula_action::ActionMetadata {
        nebula_action::ActionMetadata::new(
            nebula_action::metadata_name!("Send"),
            "durable recovery effect fixture",
        )
    }

    fn dependencies() -> &'static Dependencies {
        static DEPENDENCIES: OnceLock<Dependencies> = OnceLock::new();
        DEPENDENCIES.get_or_init(Dependencies::new)
    }
}

impl RemoteEffectAction for RecoveryEffectAction {
    fn descriptor() -> Result<RemoteEffectDescriptor, RemoteEffectDeclarationError> {
        let policy = RemoteEffectPolicy::builder(RemoteDestinationGuarantee::stable_key(60_000)?)
            .maximum_invocations(2)
            .maximum_queries(0)
            .recovery_window(Duration::from_mins(1))
            .build()?;
        Ok(RemoteEffectDescriptor::new(
            "worker.recovery/v1",
            1,
            policy,
        )?)
    }

    async fn prepare(
        &self,
        input: serde_json::Value,
        _: &EffectPreparationContext,
    ) -> Result<PreparedRemoteEffect, EffectPreparationError> {
        let canonical_request =
            serde_json::to_vec(&input).map_err(|_| EffectPreparationError::InvalidRequest)?;
        PreparedRemoteEffect::new(
            canonical_request.clone().into_boxed_slice(),
            b"worker-recovery-provider/account-a"
                .to_vec()
                .into_boxed_slice(),
            Box::new(RecoveryEffectAdapter {
                canonical_request,
                observations: self.observations.clone(),
            }),
        )
    }
}

struct RecoveryEffectAdapter {
    canonical_request: Vec<u8>,
    observations: Arc<EffectObservations>,
}

#[async_trait::async_trait]
impl PreparedEffectAdapter for RecoveryEffectAdapter {
    async fn invoke(&self, context: &dyn EffectInvocationContext) -> EffectInvocationOutcome {
        let invocation_count = {
            let mut operation_ids = self.observations.operation_ids.lock().unwrap();
            operation_ids.push(context.operation_id());
            operation_ids.len()
        };
        if invocation_count == 1 {
            return EffectInvocationOutcome::BeforeBoundary(
                EffectFailureCode::UnavailableBeforeBoundary,
            );
        }

        if self
            .observations
            .applied_requests
            .lock()
            .unwrap()
            .insert(self.canonical_request.clone())
        {
            self.observations
                .business_effects
                .fetch_add(1, Ordering::SeqCst);
        }
        EffectInvocationOutcome::Applied(Box::new(ActionResult::success(
            serde_json::json!({"receipt":"worker-recovery-provider"}),
        )))
    }
}

#[derive(Default)]
pub(super) struct Calls {
    pub predecessor: AtomicU32,
    pub successor: AtomicU32,
    pub entered: tokio::sync::Notify,
    /// What the predecessor of an execution does instead of passing its input
    /// on, the first time that it is called.
    pub first: Mutex<HashMap<ExecutionId, FirstCall>>,
}

#[derive(Clone, Copy)]
pub(super) enum FirstCall {
    WaitFor(Duration),
    WaitForSignal,
    /// Fails, and is tried again after this time.
    Fail(Duration),
}
struct Echo {
    calls: Arc<Calls>,
    block_successor: bool,
}
impl Action for Echo {
    const KEY: &'static str = "recovery.echo";
    type Input = serde_json::Value;
    type Output = serde_json::Value;
    fn metadata() -> nebula_action::ActionMetadata {
        nebula_action::ActionMetadata::new(
            nebula_action::metadata_name!("Echo"),
            "pure recovery fixture",
        )
        .with_effect_contract(ActionEffectContract::ReadOnly)
    }
    fn dependencies() -> &'static Dependencies {
        static DEPENDENCIES: OnceLock<Dependencies> = OnceLock::new();
        DEPENDENCIES.get_or_init(Dependencies::new)
    }
}
impl StatelessAction for Echo {
    async fn execute(
        &self,
        input: serde_json::Value,
        context: &(impl nebula_action::ActionContext + ?Sized),
    ) -> Result<ActionResult<serde_json::Value>, ActionError> {
        if context.node_key() == &node_key!("predecessor") {
            self.calls.predecessor.fetch_add(1, Ordering::SeqCst);
            let execution_id = context.scope().execution_id.unwrap();
            let first = self.calls.first.lock().unwrap().remove(&execution_id);
            let condition = match first {
                None => return Ok(ActionResult::success(input)),
                Some(FirstCall::Fail(_)) => {
                    return Err(ActionError::retryable("not yet"));
                },
                Some(FirstCall::WaitFor(duration)) => WaitCondition::Duration { duration },
                Some(FirstCall::WaitForSignal) => WaitCondition::Webhook {
                    callback_id: "never".to_owned(),
                },
            };
            return Ok(ActionResult::Wait {
                condition,
                timeout: None,
                partial_output: Some(ActionOutput::Value(input)),
            });
        }
        self.calls.successor.fetch_add(1, Ordering::SeqCst);
        if self.block_successor {
            self.calls.entered.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(ActionResult::success(input))
    }
}
struct FixturePlugin {
    manifest: PluginManifest,
    factory: Arc<dyn ActionFactory>,
}
impl std::fmt::Debug for FixturePlugin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RecoveryFixturePlugin")
    }
}
impl Plugin for FixturePlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }
    fn actions(&self) -> Vec<Arc<dyn ActionFactory>> {
        vec![self.factory.clone()]
    }
}
/// The builds that the tests start their workers of.
const BUILD: u8 = 0x79;
const ANOTHER_BUILD: u8 = 0x7A;

fn registry(
    calls: &Arc<Calls>,
    block_successor: bool,
    build: u8,
) -> (Arc<ActionRegistry>, Arc<FrozenPluginRegistry>) {
    let actions = Arc::new(ActionRegistry::new());
    actions
        .register_stateless_instance(Echo {
            calls: calls.clone(),
            block_successor,
        })
        .expect("valid test catalog definition");
    let plugin = FixturePlugin {
        manifest: PluginManifest::builder("recovery", "Recovery")
            .build()
            .unwrap(),
        factory: actions
            .get_factory(&action_key!("recovery.echo"))
            .unwrap()
            .1,
    };
    let mut plugins = PluginRegistry::new();
    plugins
        .register(Arc::new(ResolvedPlugin::from(plugin).unwrap()))
        .unwrap();
    let frozen = plugins
        .freeze(
            nebula_core::ArtifactSetDigest::from_bytes([build; 32]),
            "1.0.0".parse().unwrap(),
        )
        .unwrap();
    (actions, Arc::new(frozen))
}

fn effect_registry(
    observations: &Arc<EffectObservations>,
) -> (Arc<ActionRegistry>, Arc<FrozenPluginRegistry>) {
    let factory = Arc::new(
        RemoteEffectInstanceFactory::new(RecoveryEffectAction {
            observations: observations.clone(),
        })
        .expect("coherent recovery effect factory"),
    );
    let plugin = FixturePlugin {
        manifest: PluginManifest::builder("recovery", "Recovery")
            .build()
            .unwrap(),
        factory,
    };
    let mut plugins = PluginRegistry::new();
    plugins
        .register(Arc::new(ResolvedPlugin::from(plugin).unwrap()))
        .unwrap();
    let frozen = plugins
        .freeze(
            nebula_core::ArtifactSetDigest::from_bytes([0x79; 32]),
            "1.0.0".parse().unwrap(),
        )
        .unwrap();
    (Arc::new(ActionRegistry::new()), Arc::new(frozen))
}

pub(super) struct Ports {
    pub stores: ExecutionStores,
    pub control: Arc<dyn ControlQueue>,
    pub handoff: Arc<dyn nebula_storage_port::ExecutionTurnHandoff>,
    pub recovery: Arc<dyn nebula_storage_port::TurnRecovery>,
    pub bundles: Arc<dyn StartAcceptanceStore>,
    pub catalog: Arc<dyn PlanFlavorCatalog>,
    pub writer: Arc<dyn PlanFlavorCatalogWriter>,
    pub parents: Parents,
}

/// The pool whose tenant and workflow rows an execution references; the
/// in-memory backend does not check references between aggregates.
pub(super) enum Parents {
    Unchecked,
    Sqlite(sqlx::SqlitePool),
    Postgres(sqlx::PgPool),
}

impl Parents {
    /// Provision `scope` and the live workflow `workflow_id` in it.
    async fn seed(&self, scope: &Scope, workflow_id: &str) {
        use super::execution_parents::SeedExecutionParents as _;
        match self {
            Self::Unchecked => {},
            Self::Sqlite(pool) => pool.seed_execution_parents(scope, workflow_id).await,
            Self::Postgres(pool) => pool.seed_execution_parents(scope, workflow_id).await,
        }
    }
}

pub(super) enum Backend {
    Memory(Arc<nebula_storage::InMemoryExecutionStore>),
    Sqlite {
        pool: sqlx::SqlitePool,
        options: sqlx::sqlite::SqliteConnectOptions,
        _directory: tempfile::TempDir,
    },
    Postgres {
        pool: sqlx::PgPool,
        options: sqlx::postgres::PgConnectOptions,
    },
}
impl Backend {
    /// Make the abandoned execution immediately recoverable through the
    /// storage-owned, fence-checked lease operation. Waiting for a database
    /// wall clock would make this restart test depend on scheduler load.
    pub(super) async fn release_abandoned_lease(&self, admitted: &Admitted) {
        let execution = self
            .ports()
            .stores
            .execution
            .get(&admitted.scope, &admitted.id.to_string())
            .await
            .unwrap()
            .unwrap();
        assert!(
            execution.lease_holder.is_some(),
            "the stopped runtime must leave an owned execution lease"
        );
        let fencing = FencingToken::from_generation(
            execution
                .fencing
                .expect("an owned execution lease must carry a fencing generation"),
        );
        assert!(
            self.ports()
                .stores
                .execution
                .release_lease(&admitted.scope, &admitted.id.to_string(), fencing)
                .await
                .unwrap(),
            "the abandoned owner must still hold the recorded fencing generation"
        );
    }

    /// SQL retention fault injection. The public cleanup port is currently a
    /// no-op, so deleting the completed row explicitly avoids fictitious proof.
    pub(super) async fn delete_completed_delivery(&self) {
        let deleted = match self {
            Self::Memory(_) => return,
            Self::Sqlite { pool, .. } => {
                sqlx::query("DELETE FROM execution_control_queue WHERE status = 'Completed'")
                    .execute(pool)
                    .await
                    .unwrap()
                    .rows_affected()
            },
            Self::Postgres { pool, .. } => {
                sqlx::query("DELETE FROM execution_control_queue WHERE status = 'Completed'")
                    .execute(pool)
                    .await
                    .unwrap()
                    .rows_affected()
            },
        };
        assert!(deleted > 0, "the actual accepted queue row must be deleted");
    }
    pub(super) async fn new(kind: &str) -> Option<Self> {
        match kind {
            "memory" => Some(Self::Memory(Arc::new(
                nebula_storage::InMemoryExecutionStore::new(),
            ))),
            "sqlite" => {
                let directory = tempfile::tempdir().unwrap();
                let options = sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(directory.path().join("worker.db"))
                    .create_if_missing(true)
                    .busy_timeout(Duration::from_secs(10));
                let pool = sqlx::sqlite::SqlitePoolOptions::new()
                    .max_connections(8)
                    .connect_with(options.clone())
                    .await
                    .unwrap();
                nebula_storage::sqlite::init_schema(&pool).await.unwrap();
                Some(Self::Sqlite {
                    pool,
                    options,
                    _directory: directory,
                })
            },
            "postgres" => {
                let Ok(url) = std::env::var("DATABASE_URL") else {
                    assert!(std::env::var_os("NEBULA_REQUIRE_POSTGRES").is_none());
                    return None;
                };
                let admin = sqlx::postgres::PgPoolOptions::new()
                    .max_connections(1)
                    .connect(&url)
                    .await
                    .unwrap();
                let schema = format!(
                    "worker_recovery_{}",
                    ulid::Ulid::generate().to_string().to_lowercase()
                );
                sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
                    .execute(&admin)
                    .await
                    .unwrap();
                admin.close().await;
                let options = url
                    .parse::<sqlx::postgres::PgConnectOptions>()
                    .unwrap()
                    .options([("search_path", schema)]);
                let pool = sqlx::postgres::PgPoolOptions::new()
                    .max_connections(8)
                    .connect_with(options.clone())
                    .await
                    .unwrap();
                nebula_storage::postgres::init_schema(&pool).await.unwrap();
                Some(Self::Postgres { pool, options })
            },
            _ => panic!("unknown backend"),
        }
    }
    pub(super) async fn reconnect(&mut self) {
        match self {
            Self::Memory(_) => {},
            Self::Sqlite { pool, options, .. } => {
                pool.close().await;
                *pool = sqlx::sqlite::SqlitePoolOptions::new()
                    .max_connections(8)
                    .connect_with(options.clone())
                    .await
                    .unwrap();
            },
            Self::Postgres { pool, options } => {
                pool.close().await;
                *pool = sqlx::postgres::PgPoolOptions::new()
                    .max_connections(8)
                    .connect_with(options.clone())
                    .await
                    .unwrap();
            },
        }
    }
    pub(super) fn ports(&self) -> Ports {
        let node_results = Arc::new(nebula_storage::InMemoryNodeResultStore::new());
        match self {
            Self::Memory(core) => {
                use nebula_storage::inmem::*;
                let catalog = Arc::new(core.plan_flavor_catalog());
                Ports {
                    stores: ExecutionStores {
                        execution: core.clone(),
                        journal: Arc::new(InMemoryJournalReader::new(core)),
                        node_results,
                        checkpoints: Arc::new(InMemoryCheckpointStore::new(core)),
                        idempotency: Arc::new(InMemoryIdempotencyGuard::new()),
                        resume_tokens: Arc::new(core.resume_token_store()),
                        questions: Arc::new(core.question_store()),
                        operation_ledger: Arc::new(InMemoryOperationLedger::new(core)),
                        request_vault: Arc::new(
                            nebula_storage::request_vault::KeyringRequestVault::ephemeral(),
                        ),
                    },
                    control: Arc::new(InMemoryControlQueue::new(core)),
                    handoff: Arc::new(InMemoryTurnHandoff::new(core)),
                    recovery: Arc::new(InMemoryTurnHandoff::new(core)),
                    bundles: Arc::new(InMemoryStartAcceptanceStore::new(core)),
                    catalog: catalog.clone(),
                    writer: catalog,
                    parents: Parents::Unchecked,
                }
            },
            Self::Sqlite { pool, .. } => {
                use nebula_storage::sqlite::*;
                let catalog = Arc::new(SqlitePlanFlavorCatalog::new(
                    pool.clone(),
                    &MetricsRegistry::new(),
                ));
                Ports {
                    stores: ExecutionStores {
                        execution: Arc::new(SqliteExecutionStore::new(pool.clone())),
                        journal: Arc::new(SqliteJournalReader::new(pool.clone())),
                        node_results,
                        checkpoints: Arc::new(SqliteCheckpointStore::new(pool.clone())),
                        idempotency: Arc::new(SqliteIdempotencyGuard::new(pool.clone())),
                        resume_tokens: Arc::new(SqliteResumeTokenStore::new(pool.clone())),
                        questions: Arc::new(SqliteQuestionStore::new(pool.clone())),
                        operation_ledger: Arc::new(SqliteOperationLedger::new(pool.clone())),
                        request_vault: Arc::new(
                            nebula_storage::request_vault::KeyringRequestVault::ephemeral(),
                        ),
                    },
                    control: Arc::new(SqliteControlQueue::new(pool.clone())),
                    handoff: Arc::new(SqliteTurnHandoff::new(pool.clone())),
                    recovery: Arc::new(SqliteTurnHandoff::new(pool.clone())),
                    bundles: Arc::new(SqliteStartAcceptanceStore::new(pool.clone())),
                    catalog: catalog.clone(),
                    writer: catalog,
                    parents: Parents::Sqlite(pool.clone()),
                }
            },
            Self::Postgres { pool, .. } => {
                use nebula_storage::postgres::*;
                let catalog = Arc::new(PgPlanFlavorCatalog::new(
                    pool.clone(),
                    &MetricsRegistry::new(),
                ));
                Ports {
                    stores: ExecutionStores {
                        execution: Arc::new(PgExecutionStore::new(pool.clone())),
                        journal: Arc::new(PgJournalReader::new(pool.clone())),
                        node_results,
                        checkpoints: Arc::new(PgCheckpointStore::new(pool.clone())),
                        idempotency: Arc::new(PgIdempotencyGuard::new(pool.clone())),
                        resume_tokens: Arc::new(PgResumeTokenStore::new(pool.clone())),
                        questions: Arc::new(PgQuestionStore::new(pool.clone())),
                        operation_ledger: Arc::new(PgOperationLedger::new(pool.clone())),
                        request_vault: Arc::new(
                            nebula_storage::request_vault::KeyringRequestVault::ephemeral(),
                        ),
                    },
                    control: Arc::new(PgControlQueue::new(pool.clone())),
                    handoff: Arc::new(PgTurnHandoff::new(pool.clone())),
                    recovery: Arc::new(PgTurnHandoff::new(pool.clone())),
                    bundles: Arc::new(PgStartAcceptanceStore::new(pool.clone())),
                    catalog: catalog.clone(),
                    writer: catalog,
                    parents: Parents::Postgres(pool.clone()),
                }
            },
        }
    }
}

pub(super) struct Admitted {
    pub scope: Scope,
    pub id: ExecutionId,
    pub input: serde_json::Value,
    pub version: WorkflowVersionRecord,
}

async fn materialize(
    ports: Ports,
    frozen: Arc<FrozenPluginRegistry>,
    workflow: WorkflowDefinition,
) -> Admitted {
    materialize_within(ports, frozen, workflow, ExecutionBudget::default()).await
}

async fn materialize_within(
    ports: Ports,
    frozen: Arc<FrozenPluginRegistry>,
    workflow: WorkflowDefinition,
    budget: ExecutionBudget,
) -> Admitted {
    let plan = frozen
        .compile_graph_v1(nebula_core::WorkflowVersionId::new(), &workflow)
        .unwrap();
    PlanFlavorRevisionInstaller::new(ports.writer)
        .install(&frozen, &plan)
        .await
        .unwrap();
    let scope = Scope::new(
        nebula_core::WorkspaceId::new().to_string(),
        nebula_core::OrgId::new().to_string(),
    );
    ports.parents.seed(&scope, &workflow.id.to_string()).await;
    let id = ExecutionId::new();
    let input =
        serde_json::json!({"accepted_input": id.to_string(), "payload":"predecessor persisted"});
    let mut state = ExecutionState::new(id, workflow.id, &[]);
    state.set_revision_ids(plan.id(), frozen.revision().id());
    state.set_workflow_version_number(1);
    state.set_budget(budget);
    state.set_workflow_input(input.clone());
    let bundle = ExecutionContractBundle::new_graph_v1(
        nebula_core::ExecutionContractBundleId::new(),
        scope.org_id.parse().unwrap(),
        scope.workspace_id.parse().unwrap(),
        plan.id(),
        plan.plugin_set_id(),
        ExecutionRevisions::new(plan.workflow_version_id(), frozen.revision().id()),
        [],
    );
    let record = ContractBundleRecord::v1_json(
        StartContractIdentity::new(
            bundle.bundle_id(),
            nebula_storage_port::PlanFlavorRevisionIds::new(plan.id(), frozen.revision().id()),
        ),
        serde_json::to_vec(&bundle).unwrap(),
    )
    .unwrap();
    let command = ControlMsg {
        id: ulid::Ulid::generate().to_bytes(),
        execution_id: id.to_string(),
        command: ControlCommand::Start,
        scope: scope.clone(),
        w3c_traceparent: None,
        reclaim_count: 0,
        resume_target: None,
    };
    std::assert_matches!(
        ports
            .bundles
            .materialize_start(&MaterializedStart::new(
                &scope,
                None,
                &id.to_string(),
                NewExecution::new(
                    &workflow.id.to_string(),
                    &serde_json::to_value(state).unwrap()
                ),
                &command,
                &record
            ))
            .await
            .unwrap(),
        StartMaterialization::Accepted { .. }
    );
    let version = WorkflowVersionRecord {
        workflow_id: workflow.id.to_string(),
        number: 1,
        published: true,
        pinned: false,
        definition: serde_json::to_value(&workflow).unwrap(),
        activation: Some(WorkflowActivation::new(
            plan.workflow_version_id(),
            nebula_storage_port::PlanFlavorRevisionIds::new(plan.id(), frozen.revision().id()),
        )),
    };
    Admitted {
        scope,
        id,
        input,
        version,
    }
}

pub(super) async fn admit(ports: Ports, calls: &Arc<Calls>) -> Admitted {
    let (_, frozen) = registry(calls, false, BUILD);
    materialize(ports, frozen, two_echoes()).await
}

/// An execution whose predecessor does `first`, and that may take `limit`.
pub(super) async fn admit_with(
    ports: Ports,
    calls: &Arc<Calls>,
    first: Option<FirstCall>,
    limit: Option<Duration>,
) -> Admitted {
    let (_, frozen) = registry(calls, false, BUILD);
    let mut workflow = two_echoes();
    if let Some(FirstCall::Fail(delay)) = first {
        let delay = u64::try_from(delay.as_millis()).unwrap();
        workflow.nodes[0].retry_policy = Some(nebula_workflow::RetryConfig::fixed(2, delay));
    }
    let budget = ExecutionBudget {
        max_duration: limit,
        ..ExecutionBudget::default()
    };
    let admitted = materialize_within(ports, frozen, workflow, budget).await;
    if let Some(first) = first {
        calls.first.lock().unwrap().insert(admitted.id, first);
    }
    admitted
}

fn two_echoes() -> WorkflowDefinition {
    WorkflowDefinition {
        id: WorkflowId::new(),
        name: "Worker recovery".to_owned(),
        description: None,
        version: nebula_workflow::Version::new(0, 1, 0),
        nodes: vec![
            NodeDefinition::new(node_key!("predecessor"), "Predecessor", "recovery", "echo")
                .unwrap(),
            NodeDefinition::new(node_key!("successor"), "Successor", "recovery", "echo").unwrap(),
        ],
        connections: vec![Connection::new(
            node_key!("predecessor"),
            node_key!("successor"),
        )],
        variables: HashMap::new(),
        config: nebula_workflow::WorkflowConfig::default(),
        trigger_bindings: vec![],
        tags: vec![],
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        owner_id: None,
        ui_metadata: None,
        schema_version: nebula_workflow::CURRENT_SCHEMA_VERSION,
    }
}

pub(super) async fn admit_remote_effect(
    ports: Ports,
    observations: &Arc<EffectObservations>,
) -> Admitted {
    let (_, frozen) = effect_registry(observations);
    let workflow = WorkflowDefinition {
        id: WorkflowId::new(),
        name: "Worker effect recovery".to_owned(),
        description: None,
        version: nebula_workflow::Version::new(0, 1, 0),
        nodes: vec![
            NodeDefinition::new(node_key!("effect"), "Effect", "recovery", "send").unwrap(),
        ],
        connections: vec![],
        variables: HashMap::new(),
        config: nebula_workflow::WorkflowConfig::default(),
        trigger_bindings: vec![],
        tags: vec![],
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        owner_id: None,
        ui_metadata: None,
        schema_version: nebula_workflow::CURRENT_SCHEMA_VERSION,
    };
    materialize(ports, frozen, workflow).await
}

pub(super) fn worker(
    ports: Ports,
    calls: &Arc<Calls>,
    blocked: bool,
) -> (
    nebula_worker::WorkerRuntime,
    std::sync::Weak<WorkflowEngine>,
) {
    let (registry, frozen) = registry(calls, blocked, BUILD);
    build_worker(ports, registry, frozen, None)
}

/// How many executions a [`small_worker`] starts at the same time.
pub(super) const SMALL_WORKER_SLOTS: u32 = 2;

/// The shortest wait for which an execution of a [`small_worker`] gives its
/// slot back.
pub(super) const SMALL_WORKER_LONG_WAIT: Duration = Duration::from_millis(300);

/// A worker with two slots, whose executions give them back when they have
/// nothing to do for a while.
pub(super) fn small_worker(ports: Ports, calls: &Arc<Calls>) -> nebula_worker::WorkerRuntime {
    let (registry, frozen) = registry(calls, false, BUILD);
    let (engine, builder) = wire_worker(ports, registry, frozen, |engine| {
        engine.with_wait_release(SMALL_WORKER_LONG_WAIT)
    });
    drop(engine);
    builder
        .with_control_batch_size(SMALL_WORKER_SLOTS)
        .build()
        .unwrap()
}

/// The one version that the executions of a test were started from. They are
/// written without an activation, which a real store asks for.
#[derive(Debug)]
struct ActivatedVersion(WorkflowVersionRecord);

#[async_trait::async_trait]
impl WorkflowVersionStore for ActivatedVersion {
    async fn create(&self, _: &Scope, _: WorkflowVersionRecord) -> Result<(), StorageError> {
        unreachable!("a worker saves no version")
    }
    async fn get(
        &self,
        _: &Scope,
        workflow_id: &str,
        number: u32,
    ) -> Result<Option<WorkflowVersionRecord>, StorageError> {
        let found = self.0.workflow_id == workflow_id && self.0.number == number;
        Ok(found.then(|| self.0.clone()))
    }
    async fn get_published(
        &self,
        _: &Scope,
        _: &str,
    ) -> Result<Option<WorkflowVersionRecord>, StorageError> {
        unreachable!("an execution keeps its version, not the published one")
    }
    async fn get_latest(
        &self,
        _: &Scope,
        _: &str,
    ) -> Result<Option<WorkflowVersionRecord>, StorageError> {
        unreachable!("an execution keeps its version, not the latest one")
    }
    async fn list(&self, _: &Scope, _: &str) -> Result<Vec<WorkflowVersionRecord>, StorageError> {
        unreachable!("an execution names its version")
    }
}

/// A worker of a build that did not start `admitted` and takes it over as soon
/// as nobody works on it.
pub(super) fn worker_of_another_build(
    ports: Ports,
    calls: &Arc<Calls>,
    admitted: &Admitted,
) -> (
    nebula_worker::WorkerRuntime,
    std::sync::Weak<WorkflowEngine>,
) {
    let (registry, frozen) = registry(calls, false, ANOTHER_BUILD);
    let service = ExecutionCarryOverService::new(
        ExecutionRecords {
            versions: Arc::new(ActivatedVersion(admitted.version.clone())),
            executions: ports.stores.execution.clone(),
            contracts: ports.bundles.clone(),
            operations: ports.stores.operation_ledger.clone(),
            checkpoints: ports.stores.checkpoints.clone(),
        },
        PlanFlavorRevisionLoader::new(ports.catalog.clone()),
        PlanFlavorRevisionInstaller::new(ports.writer.clone()),
        frozen.clone(),
        Arc::new(nebula_core::accessor::SystemClock),
    );
    build_worker(ports, registry, frozen, Some(Arc::new(service)))
}

pub(super) fn effect_worker(
    ports: Ports,
    observations: &Arc<EffectObservations>,
) -> (
    nebula_worker::WorkerRuntime,
    std::sync::Weak<WorkflowEngine>,
) {
    let (registry, frozen) = effect_registry(observations);
    build_worker(ports, registry, frozen, None)
}

fn build_worker(
    ports: Ports,
    registry: Arc<ActionRegistry>,
    frozen: Arc<FrozenPluginRegistry>,
    carry_over: Option<Arc<ExecutionCarryOverService>>,
) -> (
    nebula_worker::WorkerRuntime,
    std::sync::Weak<WorkflowEngine>,
) {
    let (weak, worker) = wire_worker(ports, registry, frozen, |engine| engine);
    let worker = match carry_over {
        Some(service) => worker.with_execution_carry_over(service, Duration::ZERO),
        None => worker,
    };
    (worker.build().unwrap(), weak)
}

fn wire_worker(
    ports: Ports,
    registry: Arc<ActionRegistry>,
    frozen: Arc<FrozenPluginRegistry>,
    configure: impl FnOnce(WorkflowEngine) -> WorkflowEngine,
) -> (
    std::sync::Weak<WorkflowEngine>,
    nebula_worker::WorkerRuntimeBuilder,
) {
    let resource_fanout = test_resource_fanout(Arc::clone(&frozen));
    let metrics = MetricsRegistry::new();
    let runtime = Arc::new(
        ActionRuntime::try_new(
            registry,
            Arc::new(InProcessRunner::new()),
            DataPassingPolicy::default(),
            metrics.clone(),
        )
        .unwrap(),
    );
    let engine = Arc::new(configure(
        WorkflowEngine::new(runtime, metrics)
            .unwrap()
            .with_lease_ttl(Duration::from_secs(1))
            .with_execution_stores(ports.stores.clone())
            .with_plan_flavor_runtime(
                Arc::new(PlanFlavorRevisionLoader::new(ports.catalog)),
                frozen,
                ports.bundles,
            ),
    ));
    let weak = Arc::downgrade(&engine);
    let worker =
        nebula_worker::WorkerRuntimeBuilder::from_wired_engine(engine, ports.stores, [0x79; 16])
            .with_control_queue(ports.control)
            .with_turn_handoff(ports.handoff)
            .with_turn_recovery(ports.recovery)
            .with_resource_fanout(resource_fanout)
            .with_handoff_lease_ttl(Duration::from_secs(1));
    (weak, worker)
}

fn test_resource_fanout(frozen: Arc<FrozenPluginRegistry>) -> Arc<ResourceFanoutCoordinator> {
    let execution = Arc::new(nebula_storage::InMemoryExecutionStore::new());
    let versions = nebula_storage::InMemoryWorkflowVersionStore::new();
    let workflows = Arc::new(nebula_storage::InMemoryWorkflowStore::new_with_versions(
        &versions, &execution,
    ));
    let runtime = Arc::new(nebula_storage::inmem::InMemoryResourceRuntime::new());
    let starts = Arc::new(
        WorkflowStartService::new(
            nebula_engine::WorkflowStores {
                workflow: workflows,
                versions: Arc::new(versions),
            },
            execution.clone(),
            Arc::new(nebula_storage::inmem::InMemoryStartAcceptanceStore::new(
                &execution,
            )),
            PlanFlavorRevisionLoader::new(Arc::new(
                nebula_storage::InMemoryPlanFlavorCatalog::new(&execution),
            )),
            PlanFlavorRevisionInstaller::new(Arc::new(
                nebula_storage::InMemoryPlanFlavorCatalog::new(&execution),
            )),
            frozen,
            Arc::new(nebula_core::accessor::SystemClock),
            ExecutionBudget::default(),
        )
        .expect("test resource workflow-start service accepts the default budget"),
    );
    let claim = ClaimResourceRuntimeWorkRequest::new(
        ResourceLeaseHolder::new("accepted-turn-resource-fanout")
            .expect("test resource holder is bounded"),
        ResourceLeaseTtl::new(Duration::from_secs(30)).expect("test resource claim TTL is bounded"),
        ResourcePageSize::new(32).expect("test resource batch is bounded"),
    );
    Arc::new(
        ResourceFanoutCoordinator::new(
            runtime.clone(),
            runtime.clone(),
            runtime.clone(),
            runtime,
            starts,
            claim,
            Duration::from_millis(100),
            3,
        )
        .expect("test resource fanout configuration is valid"),
    )
}
