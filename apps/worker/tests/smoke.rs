//! Smoke test for a manually assembled core-flavor runtime over in-memory
//! stores.
//!
//! Proves this explicit test assembly:
//!   `nebula_deployment::worker::build_core_flavor_runtime` (core plugin + test stores)
//!   → owner materializes the execution and exact contract with a `Start` command
//!   → `WorkerRuntime::spawn` → control consumer → `WorkflowEngine::resume_execution`
//!   → execution reaches `Completed`.
//!
//! The test uses seeded in-memory adapters, so it does not boot the worker
//! binary or exercise its default SQLite composition.
//!
//! Red-ability: without `with_plugin` the engine cannot dispatch `core.set_fields`
//! and the execution never reaches `Completed`. The assertion on `completed` will
//! fire, producing a distinct failure message naming the missing plugin wire.

#[cfg(feature = "runtime-repair-red")]
use std::time::Instant;
use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use chrono::Utc;
#[cfg(feature = "runtime-repair-red")]
use nebula_core::accessor::Clock;
use nebula_core::{WorkflowId, id::ExecutionId, node_key, port_key};
use nebula_engine::{Answer, AnswerVia, Person, QuestionCaller, QuestionService};
use nebula_execution::{
    BindingContractVersion, ExecutionBindingEntryV2, ExecutionBindingManifestV2,
    ExecutionBindingSiteV2, ExecutionBindingTargetV2, ExecutionStatus, ResourceBindingContractV2,
};
use nebula_storage::{
    InMemoryControlQueue, InMemoryExecutionStore, InMemoryWorkflowStore,
    InMemoryWorkflowVersionStore,
};
use nebula_storage_port::{
    Scope,
    dto::OpenQuestionQuery,
    store::{ExecutionStore, NodeResultStore, ResourceStore, StartAcceptanceStore, WorkflowStore},
};
use nebula_workflow::{
    CURRENT_SCHEMA_VERSION, Connection, NodeDefinition, TriggerBinding, Version, WorkflowConfig,
    WorkflowDefinition,
};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

#[cfg(feature = "runtime-repair-red")]
use nebula_deployment::worker::build_core_flavor_runtime_for_runtime_repair_red;
use nebula_deployment::{AddressPolicy, ResourceAddresses, worker::build_core_flavor_runtime};

#[derive(Debug)]
struct UnavailableCredentialResolver {
    observes_availability: bool,
}

impl nebula_credential::CredentialSlotResolver for UnavailableCredentialResolver {
    fn as_availability_observer(
        &self,
    ) -> Option<&dyn nebula_credential::CredentialAvailabilityObserver> {
        self.observes_availability.then_some(self as &_)
    }

    fn resolve_slot<'a>(
        &'a self,
        _scope: &'a nebula_credential::TenantScope,
        _credential_id: nebula_credential::CredentialId,
        _expected_key: nebula_credential::CredentialKey,
        _required_capabilities: nebula_credential::Capabilities,
        _cancel: CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        nebula_credential::ErasedCredentialGuard,
                        nebula_credential::CredentialSlotResolveError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async { Err(nebula_credential::CredentialSlotResolveError::Unavailable) })
    }

    fn into_availability_observer(
        self: Arc<Self>,
    ) -> Option<Arc<dyn nebula_credential::CredentialAvailabilityObserver>> {
        self.observes_availability.then_some(self as Arc<_>)
    }
}

impl nebula_credential::CredentialAvailabilityObserver for UnavailableCredentialResolver {
    fn observe_availability<'a>(
        &'a self,
        _scope: &'a nebula_credential::TenantScope,
        _credential_id: nebula_credential::CredentialId,
        _expected_key: nebula_credential::CredentialKey,
        _cancel: CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        nebula_credential::CredentialAvailabilityObservation,
                        nebula_credential::CredentialObserveError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async { Err(nebula_credential::CredentialObserveError::Unavailable) })
    }
}

#[cfg(feature = "runtime-repair-red")]
#[derive(Debug)]
struct FixedEvidenceClock {
    wall_time: chrono::DateTime<Utc>,
    monotonic: Instant,
}

#[cfg(feature = "runtime-repair-red")]
impl Clock for FixedEvidenceClock {
    fn now(&self) -> chrono::DateTime<Utc> {
        self.wall_time
    }

    fn monotonic(&self) -> Instant {
        self.monotonic
    }
}

// ── Scope used across these tests ─────────────────────────────────────────────

const ARTIFACT_SET: nebula_core::ArtifactSetDigest =
    nebula_core::ArtifactSetDigest::from_bytes([0x71; 32]);

fn scope() -> Scope {
    Scope::new(
        nebula_core::WorkspaceId::from_bytes([0x22; 16]).to_string(),
        nebula_core::OrgId::from_bytes([0x11; 16]).to_string(),
    )
}

// ── In-memory store bundle ────────────────────────────────────────────────────

#[derive(Clone)]
struct TestStores {
    execution: Arc<InMemoryExecutionStore>,
    journal: Arc<nebula_storage::InMemoryJournalReader>,
    node_results: Arc<nebula_storage::InMemoryNodeResultStore>,
    checkpoints: Arc<nebula_storage::InMemoryCheckpointStore>,
    idempotency: Arc<nebula_storage::InMemoryIdempotencyGuard>,
    versions: Arc<InMemoryWorkflowVersionStore>,
    workflows: Arc<InMemoryWorkflowStore>,
    resource_runtime: Arc<nebula_storage::inmem::InMemoryResourceRuntime>,
    resources: Arc<nebula_storage::inmem::InMemoryResourceStore>,
    credential_resolver: Arc<UnavailableCredentialResolver>,
}

impl TestStores {
    fn revision_inputs(&self) -> nebula_deployment::worker::CoreFlavorRevisionInputs {
        nebula_deployment::worker::CoreFlavorRevisionInputs {
            metrics: nebula_metrics::MetricsRegistry::new(),
            artifact_set_digest: ARTIFACT_SET,
            catalog: Arc::new(nebula_storage::InMemoryPlanFlavorCatalog::new(
                &self.execution,
            )),
            installer: Arc::new(nebula_storage::InMemoryPlanFlavorCatalog::new(
                &self.execution,
            )),
            bundles: Arc::new(nebula_storage::inmem::InMemoryStartAcceptanceStore::new(
                &self.execution,
            )),
            credential_resolver: self.credential_resolver.clone(),
        }
    }

    fn new() -> Self {
        let execution = Arc::new(InMemoryExecutionStore::new());
        let journal = Arc::new(nebula_storage::InMemoryJournalReader::new(&execution));
        let versions = InMemoryWorkflowVersionStore::new();
        let workflows = InMemoryWorkflowStore::new_with_versions(&versions, &execution);
        Self {
            checkpoints: Arc::new(nebula_storage::InMemoryCheckpointStore::new(&execution)),
            execution,
            journal,
            node_results: Arc::new(nebula_storage::InMemoryNodeResultStore::new()),
            idempotency: Arc::new(nebula_storage::InMemoryIdempotencyGuard::new()),
            versions: Arc::new(versions),
            workflows: Arc::new(workflows),
            resource_runtime: Arc::new(nebula_storage::inmem::InMemoryResourceRuntime::new()),
            resources: Arc::new(nebula_storage::inmem::InMemoryResourceStore::new()),
            credential_resolver: Arc::new(UnavailableCredentialResolver {
                observes_availability: true,
            }),
        }
    }

    fn execution_stores(&self) -> nebula_engine::ExecutionStores {
        nebula_engine::ExecutionStores {
            execution: self.execution.clone(),
            journal: self.journal.clone(),
            node_results: self.node_results.clone(),
            checkpoints: self.checkpoints.clone(),
            idempotency: self.idempotency.clone(),
            resume_tokens: Arc::new(self.execution.resume_token_store()),
            questions: Arc::new(self.execution.question_store()),
            operation_ledger: Arc::new(nebula_storage::inmem::InMemoryOperationLedger::new(
                &self.execution,
            )),
            request_vault: Arc::new(
                nebula_storage::request_vault::KeyringRequestVault::ephemeral(),
            ),
        }
    }

    fn workflow_stores(&self) -> nebula_engine::WorkflowStores {
        nebula_engine::WorkflowStores {
            workflow: self.workflows.clone(),
            versions: self.versions.clone(),
        }
    }

    fn resource_fanout_inputs(&self) -> nebula_deployment::worker::ResourceFanoutInputs {
        nebula_deployment::worker::ResourceFanoutInputs::from_runtime(
            self.workflow_stores(),
            Arc::clone(&self.resource_runtime),
            Arc::clone(&self.resources) as _,
            Arc::new(nebula_storage::inmem::InMemoryResourceStatusStore::new()),
        )
    }

    /// Build a handoff over the same shared core used by the queue and execution store.
    ///
    /// The lease write and queue acknowledgement must commit atomically.
    fn turn_handoff(&self) -> Arc<nebula_storage::inmem::InMemoryTurnHandoff> {
        Arc::new(nebula_storage::inmem::InMemoryTurnHandoff::new(
            &self.execution,
        ))
    }
}

// ── Workflow helpers ──────────────────────────────────────────────────────────

/// Plugin key for the first-party core plugin.
const CORE_PLUGIN_KEY: &str = "core";

fn core_node(id: nebula_core::NodeKey, action: &str) -> NodeDefinition {
    NodeDefinition::new(id, "Step", CORE_PLUGIN_KEY, action)
        .expect("NodeDefinition must build for a valid action key")
}

fn set_fields_node(id: nebula_core::NodeKey) -> NodeDefinition {
    core_node(id, "core.set_fields")
}

/// A `core.set_fields` that adds `name: true` to what it receives.
fn mark_node(id: nebula_core::NodeKey, name: &str) -> NodeDefinition {
    set_fields_node(id)
        .with_expression("data", "$input")
        .with_parameter("assignments", json!([{"name": name, "value": true}]))
}

async fn activate_workflow(
    stores: &TestStores,
    nodes: Vec<NodeDefinition>,
    connections: Vec<Connection>,
) -> WorkflowId {
    let workflow_id = WorkflowId::new();
    let now = Utc::now();
    // This fixture submits Start directly; it declares no trigger adapter.
    let def = WorkflowDefinition {
        id: workflow_id,
        name: "smoke".into(),
        description: None,
        version: Version::new(0, 1, 0),
        nodes,
        connections,
        variables: HashMap::new(),
        config: WorkflowConfig::default(),
        trigger_bindings: Vec::<TriggerBinding>::new(),
        tags: Vec::new(),
        created_at: now,
        updated_at: now,
        owner_id: None,
        ui_metadata: None,
        schema_version: CURRENT_SCHEMA_VERSION,
    };
    stores
        .workflows
        .create(
            &scope(),
            nebula_storage_port::dto::WorkflowRecord {
                id: workflow_id.to_string(),
                scope: scope(),
                version: 0,
                slug: "smoke".into(),
            },
        )
        .await
        .expect("create workflow must succeed");
    nebula_engine::WorkflowActivationService::new(
        stores.workflows.clone(),
        stores.versions.clone(),
        release_registry(),
        nebula_engine::PlanFlavorRevisionInstaller::new(Arc::new(
            stores.execution.plan_flavor_catalog(),
        )),
        Arc::new(nebula_core::accessor::SystemClock),
    )
    .activate(&scope(), workflow_id, 0, def)
    .await
    .expect("activation must compile, install and publish the exact core contract");
    workflow_id
}

/// Binds each resource slot to the id its node names, as the server does once
/// it has found the row.
struct ResourceIdResolver;

impl nebula_engine::ExecutionBindingResolver for ResourceIdResolver {
    fn resolve<'a>(
        &'a self,
        _scope: &'a Scope,
        requirements: &'a [nebula_plugin::PlanBindingRequirement],
    ) -> nebula_engine::BindingResolutionFuture<'a> {
        let entries = requirements.iter().map(|requirement| {
            let nebula_plugin::PlanBindingSite::Node(node) = requirement.site() else {
                panic!("only nodes bind here");
            };
            let nebula_plugin::PlanBindingContract::Resource { key, version, .. } =
                requirement.contract()
            else {
                panic!("only resources are bound here");
            };
            ExecutionBindingEntryV2::new(
                ExecutionBindingSiteV2::Node(node.clone()),
                requirement.slot_key(),
                ExecutionBindingTargetV2::Resource {
                    resource_id: requirement.selector().parse().expect("resource id"),
                    contract: ResourceBindingContractV2::new(
                        key.clone(),
                        BindingContractVersion::parse(&version.to_string()).expect("version"),
                    ),
                },
            )
            .expect("binding entry")
        });
        let manifest = ExecutionBindingManifestV2::new(entries).expect("manifest");
        Box::pin(std::future::ready(Ok(manifest)))
    }
}

async fn materialize_start(stores: &TestStores, workflow_id: WorkflowId) -> ExecutionId {
    let starts = Arc::new(nebula_storage::inmem::InMemoryStartAcceptanceStore::new(
        &stores.execution,
    ));
    let service = nebula_engine::WorkflowStartService::new(
        stores.workflow_stores(),
        stores.execution.clone(),
        starts.clone(),
        nebula_engine::PlanFlavorRevisionLoader::new(Arc::new(
            stores.execution.plan_flavor_catalog(),
        )),
        nebula_engine::PlanFlavorRevisionInstaller::new(Arc::new(
            stores.execution.plan_flavor_catalog(),
        )),
        release_registry(),
        Arc::new(nebula_core::accessor::SystemClock),
        nebula_execution::ExecutionBudget::default(),
    )
    .expect("start owner must accept the deployment budget")
    .with_binding_resolver(Arc::new(ResourceIdResolver));
    let receipt = service
        .start(
            &scope(),
            workflow_id,
            Some(json!({"fields": [{"name": "greeting", "value": "hello"}]})),
            None,
            None,
        )
        .await
        .expect("start owner must atomically persist the execution and contract");
    let execution_id = receipt.state().execution_id;
    assert_eq!(receipt.state().status, ExecutionStatus::Created);
    let persisted = starts
        .read_contract_bundle(&scope(), &execution_id.to_string())
        .await
        .expect("read persisted bundle")
        .expect("start must retain its exact bundle");
    assert_eq!(
        persisted.record().identity().bundle_id(),
        receipt.bundle().bundle_id()
    );
    let controls = InMemoryControlQueue::new(&stores.execution).snapshot();
    assert_eq!(controls.len(), 1);
    assert_eq!(controls[0].0.execution_id, execution_id.to_string());
    assert_eq!(
        controls[0].0.command,
        nebula_storage_port::dto::ControlCommand::Start
    );
    execution_id
}

async fn read_status(stores: &TestStores, execution_id: ExecutionId) -> Option<ExecutionStatus> {
    stores
        .execution
        .get(&scope(), &execution_id.to_string())
        .await
        .expect("get execution must succeed")
        .and_then(|r| {
            r.state
                .get("status")
                .and_then(|s| serde_json::from_value::<ExecutionStatus>(s.clone()).ok())
        })
}

/// The registry the API validates workflows with: the same release, built
/// without the worker's own settings.
fn release_registry() -> Arc<nebula_plugin::FrozenPluginRegistry> {
    nebula_deployment::CoreRelease::new(ARTIFACT_SET)
        .expect("release admits")
        .into_registry()
}

/// Start `workflow_id` through its owner and let a core-flavor worker drive the
/// execution to `Completed`.
async fn run_to_completion(stores: &TestStores, workflow_id: WorkflowId) -> ExecutionId {
    run_until(stores, workflow_id, ExecutionStatus::Completed).await
}

/// Start `workflow_id` through its owner and let a core-flavor worker drive the
/// execution to `expected`.
async fn run_until(
    stores: &TestStores,
    workflow_id: WorkflowId,
    expected: ExecutionStatus,
) -> ExecutionId {
    let execution_id = materialize_start(stores, workflow_id).await;
    work_until(stores, execution_id, expected).await;
    execution_id
}

/// Let a core-flavor worker work on what is in the stores until the execution
/// is `expected`.
async fn work_until(stores: &TestStores, execution_id: ExecutionId, expected: ExecutionStatus) {
    // Build the core-flavor runtime builder. `build_core_flavor_runtime` wires
    // every plugin of the release via `engine.with_plugin` and returns a
    // pre-configured `WorkerRuntimeBuilder` and the shared `MetricsRegistry`.
    let (builder, _metrics) = build_core_flavor_runtime(
        stores.execution_stores(),
        stores.turn_handoff(),
        stores.turn_handoff(),
        [0xCCu8; 16],
        stores.revision_inputs(),
        stores.resource_fanout_inputs(),
    )
    .expect("build_core_flavor_runtime must succeed");
    let runtime = builder
        // The same shared core the execution store uses, so the consumer drains
        // the queue this test's API-side writes land in.
        .with_control_queue(Arc::new(InMemoryControlQueue::new(&stores.execution)))
        .build()
        .expect("WorkerRuntimeBuilder::build must succeed with core plugin");

    // Spawn the runtime and advance virtual time while the control consumer runs.
    let cancel = CancellationToken::new();
    let handle = runtime.spawn(cancel.clone());

    // Bounded poll loop: 200 iterations × 10 ms virtual = 2 s virtual time. A worker that never
    // ticks fails here. The paused clock moves a sleep forward only once every task is idle, and
    // that includes the threads that evaluate expressions; advancing it by hand would use the
    // budget up while such a thread still waits for a CPU.
    let mut status = None;
    for _ in 0..200 {
        status = read_status(stores, execution_id).await;
        if status == Some(expected) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    cancel.cancel();
    handle
        .await
        .expect("worker task must not panic")
        .expect("every supervised worker component must stop cleanly");

    assert_eq!(
        status,
        Some(expected),
        "core-flavor worker did not drive the execution there within the poll budget; \
         ensure build_core_flavor_runtime calls engine.with_plugin(core_plugin)"
    );
}

/// The stored result of `node`. Only a node that succeeded has one.
async fn node_result(
    stores: &TestStores,
    execution_id: ExecutionId,
    node: &str,
) -> Option<nebula_storage_port::dto::NodeResultRecord> {
    stores
        .node_results
        .load_node_result(&scope(), &execution_id.to_string(), node)
        .await
        .expect("load_node_result must not fail")
}

/// The code of the error that failed `node`.
async fn node_error_code(stores: &TestStores, execution_id: ExecutionId, node: &str) -> String {
    let record = stores
        .execution
        .get(&scope(), &execution_id.to_string())
        .await
        .expect("get execution must succeed")
        .expect("the execution must exist");
    record.state["node_states"][node]["error_message"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("`{node}` must have failed: {}", record.state))
        .to_owned()
}

/// The value `node` returned.
///
/// `ActionResult` is tagged with `#[serde(tag = "type")]` and `ActionOutput`
/// with `#[serde(tag = "type", content = "data")]`, so a persisted success is
/// `{ "type": "success", "output": { "type": "value", "data": <value> } }`.
async fn node_output(
    stores: &TestStores,
    execution_id: ExecutionId,
    node: &str,
) -> serde_json::Value {
    node_result(stores, execution_id, node)
        .await
        .unwrap_or_else(|| panic!("node result for `{node}` must be present after Completed"))
        .json
        .get("output")
        .and_then(|output| output.get("data"))
        .cloned()
        .unwrap_or(serde_json::Value::Null)
}

// ── End-to-end smoke test ─────────────────────────────────────────────────────

/// Proves that the in-memory runtime built by `build_core_flavor_runtime`
/// wires the CorePlugin and processes an owner-materialized Start to `Completed`.
///
/// # Red-ability
///
/// Without the admitted core factory snapshot or persisted bundle, the worker
/// cannot execute the exact plan. Completion and the persisted action output
/// independently prove the owner-created Start reaches the intended action.
#[tokio::test(start_paused = true)]
async fn core_flavor_runtime_processes_materialized_start() {
    let stores = TestStores::new();

    let workflow_id = activate_workflow(
        &stores,
        vec![set_fields_node(node_key!("step"))],
        Vec::new(),
    )
    .await;
    let execution_id = run_to_completion(&stores, workflow_id).await;

    // Assert the action's actual output — proves core.set_fields ran its merge,
    // not just that routing reached a terminal state.
    //
    // The node definition has no parameters, so SetFieldsInput is
    // { data: None, assignments: [] } and the action returns `{}` (empty object).
    // This assertion is the oracle: any silent divergence in action execution
    // (wrong action dispatched, result not persisted) would produce a different
    // value or None here.
    let output_value = node_output(&stores, execution_id, "step").await;

    assert_eq!(
        output_value,
        json!({}),
        "core.set_fields with no assignments must output an empty object `{{}}`; \
         got `{output_value}` — this proves the action actually executed its merge, \
         not just that the execution reached a terminal state"
    );
}

/// A worker has a few dozen slots, and an execution may wait for days.
#[tokio::test(start_paused = true)]
async fn an_execution_that_waits_holds_no_worker_slot() {
    let stores = TestStores::new();
    let delay = core_node(node_key!("wait"), "core.delay")
        .with_parameter("mode", "for")
        .with_parameter("amount", json!(1))
        .with_parameter("unit", "hours");
    let workflow_id = activate_workflow(&stores, vec![delay], Vec::new()).await;

    let execution_id = run_until(&stores, workflow_id, ExecutionStatus::Paused).await;

    let row = stores
        .execution
        .get(&scope(), &execution_id.to_string())
        .await
        .expect("read the execution")
        .expect("the execution exists");
    assert_eq!(row.lease_holder, None);
}

/// A person decides in the middle of a run. The payment takes the invoice from
/// a node before the question, so it is connected past the question too, and is
/// not made when the person declines.
#[tokio::test(start_paused = true)]
async fn the_answer_of_a_person_leads_the_execution_on() {
    for (choice, ran, skipped) in [("approved", "pay", "tell"), ("declined", "tell", "pay")] {
        let stores = TestStores::new();
        let load = set_fields_node(node_key!("load")).with_parameter(
            "assignments",
            json!([{"name": "supplier", "value": "ACME"}]),
        );
        let ask = core_node(node_key!("ask"), "core.ask")
            .with_template("question", "Pay {{ $input.supplier }}?")
            .with_parameter(
                "choices",
                json!([
                    {"port": "approved", "label": "Pay"},
                    {"port": "declined", "label": "Do not pay"},
                ]),
            )
            .with_parameter("open_for", json!({"amount": 2, "unit": "days"}))
            .with_expression("data", "$input");
        let from_load = json!({
            "data": {"data": null, "assignments": [{"name": "paid", "value": true}]},
            "sources": [{"kind": "reference", "path": "/data", "node": "load", "output": ""}],
        });
        let pay = set_fields_node(node_key!("pay"))
            .with_parameters(serde_json::from_value(from_load).unwrap());
        let tell = mark_node(node_key!("tell"), "told");
        let on = |port, target| Connection::new(node_key!("ask"), target).with_from_port(port);
        let workflow_id = activate_workflow(
            &stores,
            vec![load, ask, pay, tell],
            vec![
                Connection::new(node_key!("load"), node_key!("ask")),
                Connection::new(node_key!("load"), node_key!("pay")),
                on(port_key!("approved"), node_key!("pay")),
                on(port_key!("declined"), node_key!("tell")),
            ],
        )
        .await;

        let execution_id = run_until(&stores, workflow_id, ExecutionStatus::Paused).await;

        let questions = QuestionService::new(Arc::new(stores.execution.question_store()));
        let person = QuestionCaller {
            can_decide: true,
            person: Some(Person::new(
                nebula_core::UserId::new(),
                None,
                AnswerVia::Session,
            )),
            role: nebula_core::WorkspaceRole::WorkspaceRunner,
        };
        let list = questions
            .list(&scope(), &person, OpenQuestionQuery::new(), true)
            .await
            .expect("list the open questions");
        assert_eq!(list.items.len(), 1);
        let asked = &list.items[0];
        assert_eq!(asked.execution_id, execution_id.to_string());
        assert_eq!(asked.question.text, "Pay ACME?");
        let answer = Answer {
            choice: choice.to_owned(),
            values: serde_json::Map::new(),
            comment: None,
        };
        questions
            .answer(&scope(), &person, asked.id, answer, None)
            .await
            .expect("the person may answer");

        work_until(&stores, execution_id, ExecutionStatus::Completed).await;

        assert!(node_result(&stores, execution_id, ran).await.is_some());
        assert!(
            node_result(&stores, execution_id, skipped).await.is_none(),
            "{choice} does not lead to `{skipped}`"
        );
        if choice == "approved" {
            assert_eq!(
                node_output(&stores, execution_id, "pay").await,
                json!({"supplier": "ACME", "paid": true})
            );
        }
    }
}

/// Two connected nodes with parameters go through activation and run: the
/// second reads the output of the first in an expression.
///
/// The output of `core.set_fields` is any JSON, which does not fit the input
/// schema of `core.set_fields` as a whole. It does not have to: the second node
/// has parameters, so they are its input and the output is only `$input`.
#[tokio::test(start_paused = true)]
async fn connected_nodes_activate_and_pass_the_output_on() {
    let stores = TestStores::new();
    let first = set_fields_node(node_key!("first")).with_parameter(
        "assignments",
        json!([{"name": "greeting", "value": "hello"}]),
    );
    let second = set_fields_node(node_key!("second"))
        .with_expression("data", "$input")
        .with_parameter("assignments", json!([{"name": "seen", "value": true}]));
    let workflow_id = activate_workflow(
        &stores,
        vec![first, second],
        vec![Connection::new(node_key!("first"), node_key!("second"))],
    )
    .await;
    let execution_id = run_to_completion(&stores, workflow_id).await;

    assert_eq!(
        node_output(&stores, execution_id, "second").await,
        json!({"greeting": "hello", "seen": true}),
        "the second node must read the output of the first as `$input`"
    );
}

/// The nodes behind `core.switch` run only on the port it takes, and behind
/// `core.if` two branches may meet again. One condition is a plain
/// literal, the other has a computed number inside.
#[tokio::test(start_paused = true)]
async fn branches_run_only_on_the_port_their_source_takes() {
    let stores = TestStores::new();
    let order = set_fields_node(node_key!("order")).with_parameter(
        "assignments",
        json!([
            {"name": "total", "value": 40},
            {"name": "limit", "value": 100},
            {"name": "kind", "value": "book"},
        ]),
    );
    let by_kind = core_node(node_key!("by_kind"), "core.switch")
        .with_expression("data", "$input")
        .with_parameter(
            "cases",
            json!([
                {"condition": {"field": "kind", "op": "eq", "value": "film"}, "port": "film"},
                {"condition": {"field": "kind", "op": "eq", "value": "book"}, "port": "book"},
            ]),
        );
    // The number to compare with is computed inside the literal condition.
    let parameters = json!({
        "data": {
            "data": null,
            "condition": {"field": "total", "op": "gte", "value": null},
        },
        "sources": [
            {"kind": "expression", "path": "/data", "text": "$input"},
            {"kind": "expression", "path": "/condition/value", "text": "$input.limit"},
        ],
    });
    let is_large = core_node(node_key!("is_large"), "core.if")
        .with_parameters(serde_json::from_value(parameters).unwrap());
    let from = |source: nebula_core::NodeKey, port, target| {
        Connection::new(source, target).with_from_port(port)
    };
    let workflow_id = activate_workflow(
        &stores,
        vec![
            order,
            by_kind,
            mark_node(node_key!("film"), "film"),
            mark_node(node_key!("other"), "other"),
            is_large,
            mark_node(node_key!("review"), "reviewed"),
            mark_node(node_key!("ship"), "shipped"),
        ],
        vec![
            Connection::new(node_key!("order"), node_key!("by_kind")),
            from(node_key!("by_kind"), port_key!("film"), node_key!("film")),
            from(
                node_key!("by_kind"),
                port_key!("default"),
                node_key!("other"),
            ),
            from(
                node_key!("by_kind"),
                port_key!("book"),
                node_key!("is_large"),
            ),
            from(
                node_key!("is_large"),
                port_key!("true"),
                node_key!("review"),
            ),
            Connection::new(node_key!("review"), node_key!("ship")),
            from(node_key!("is_large"), port_key!("false"), node_key!("ship")),
        ],
    )
    .await;
    let execution_id = run_to_completion(&stores, workflow_id).await;

    assert_eq!(
        node_output(&stores, execution_id, "ship").await["shipped"],
        json!(true)
    );
    for skipped in ["film", "other", "review"] {
        assert!(
            node_result(&stores, execution_id, skipped).await.is_none(),
            "`{skipped}` is behind a port that was not taken"
        );
    }
}

/// `core.sort` requires a list. Nobody knows before the run what an expression
/// gives, so the workflow is activated and the engine checks the list.
#[tokio::test(start_paused = true)]
async fn a_node_that_needs_a_list_takes_it_from_the_node_before() {
    for (name, rows, expected) in [
        (
            "list",
            json!([{"n": 1}, {"n": 3}, {"n": 2}]),
            ExecutionStatus::Completed,
        ),
        ("object", json!({"n": 1}), ExecutionStatus::Failed),
        ("null", json!(null), ExecutionStatus::Failed),
    ] {
        let stores = TestStores::new();
        let source = set_fields_node(node_key!("source"))
            .with_parameter("assignments", json!([{"name": "rows", "value": rows}]));
        let sort = core_node(node_key!("sort"), "core.sort")
            .with_expression("data", "$input.rows")
            .with_parameter("keys", json!([{"field": "n", "order": "desc"}]));
        let workflow_id = activate_workflow(
            &stores,
            vec![source, sort],
            vec![Connection::new(node_key!("source"), node_key!("sort"))],
        )
        .await;
        let execution_id = run_until(&stores, workflow_id, expected).await;
        if expected == ExecutionStatus::Completed {
            assert_eq!(
                node_output(&stores, execution_id, "sort").await,
                json!([{"n": 3}, {"n": 2}, {"n": 1}]),
                "{name}"
            );
        } else {
            assert_eq!(
                node_error_code(&stores, execution_id, "sort").await,
                "ENGINE:PARAM_RESOLUTION",
                "{name}: the engine must refuse the input before the action runs"
            );
        }
    }
}

#[tokio::test]
async fn core_flavor_refuses_a_resolver_without_availability_observation() {
    let stores = TestStores::new();
    let mut revisions = stores.revision_inputs();
    revisions.credential_resolver = Arc::new(UnavailableCredentialResolver {
        observes_availability: false,
    });
    let result = build_core_flavor_runtime(
        stores.execution_stores(),
        stores.turn_handoff(),
        stores.turn_handoff(),
        [0x01u8; 16],
        revisions,
        stores.resource_fanout_inputs(),
    );
    assert!(
        matches!(
            result,
            Err(nebula_deployment::worker::ComposeError::MissingCredentialObserver)
        ),
        "a production worker must not admit resources without availability observation"
    );
}

/// A stored `http.api` resource and a workflow that sends a request to it,
/// through everything a deployed worker runs: plan, start, activation of the
/// row, the action and its persisted answer. Whether the request may go to
/// this machine is the worker's own setting.
#[tokio::test]
async fn a_workflow_sends_a_request_to_a_stored_api() {
    let api = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds");
    let base_url = format!("http://{}/v1", api.local_addr().expect("address"));
    let provider = tokio::spawn(answer_once(api, r#"{"id":42}"#));

    let answer = send_request(&base_url, AddressPolicy::Any)
        .await
        .expect("the execution completes");
    let answer = &answer["output"]["data"];
    assert_eq!(answer["status"], 201);
    assert_eq!(answer["body"], json!({"id": 42}));
    let request = provider.await.expect("provider");
    assert!(
        request.starts_with("POST /v1/orders?dry=1 HTTP/1.1\r\n"),
        "{request}"
    );
    assert!(request.ends_with(r#"{"name":"tea"}"#), "{request}");

    let unreached = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds");
    let base_url = format!("http://{}", unreached.local_addr().expect("address"));
    let reason = send_request(&base_url, AddressPolicy::PublicOnly)
        .await
        .expect_err("the execution fails");
    assert!(
        reason.contains("http base_url names an address this deployment may not connect to"),
        "the record says why: {reason}"
    );
    tokio::time::timeout(Duration::from_millis(50), unreached.accept())
        .await
        .expect_err("nothing connected");
}

/// Reads one request and answers it with `201` and `body`.
async fn answer_once(listener: tokio::net::TcpListener, body: &str) -> String {
    let (mut stream, _) = listener.accept().await.expect("accepts");
    let mut request = Vec::new();
    while !request.ends_with(b"}") {
        let read = stream.read_buf(&mut request).await.expect("reads");
        assert_ne!(read, 0, "the request is complete");
    }
    let answer = format!(
        "HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(answer.as_bytes()).await.expect("answers");
    String::from_utf8(request).expect("text")
}

/// Runs a workflow of one `http.request` node on an `http.api` row at
/// `base_url`, by a worker with this address policy. Returns the node's stored
/// result, or what its record says when the execution failed.
async fn send_request(
    base_url: &str,
    addresses: AddressPolicy,
) -> Result<serde_json::Value, String> {
    let stores = TestStores::new();
    let resource_id = nebula_core::ResourceId::new().to_string();
    stores
        .resources
        .create(
            &scope(),
            nebula_storage_port::dto::ResourceRow {
                id: resource_id.clone(),
                workspace_id: scope().workspace_id,
                slug: "orders".to_owned(),
                display_name: "Orders".to_owned(),
                kind: "http.api".to_owned(),
                config: json!({"base_url": base_url}),
                credential_bindings: BTreeMap::new(),
                topology: None,
                resilience_override: None,
                created_at: "2026-09-23T00:00:00Z".to_owned(),
                created_by: "test".to_owned(),
                version: 0,
                deleted_at: None,
            },
        )
        .await
        .expect("row stored");
    let node = NodeDefinition::new(node_key!("step"), "Send", "http", "http.request")
        .expect("node")
        .with_resource_binding("api", resource_id)
        .with_parameter("method", "POST")
        .with_parameter("path", "/orders")
        .with_parameter("query", json!([{"name": "dry", "value": "1"}]))
        .with_parameter(
            "body",
            json!({"mode": "json", "value": {"json": {"name": "tea"}}}),
        );
    let (builder, _) = build_core_flavor_runtime(
        stores.execution_stores(),
        stores.turn_handoff(),
        stores.turn_handoff(),
        [0x03; 16],
        stores.revision_inputs(),
        stores
            .resource_fanout_inputs()
            .with_resource_addresses(ResourceAddresses {
                http: addresses,
                ..ResourceAddresses::default()
            }),
    )
    .expect("worker composes");
    let runtime = builder
        .with_control_queue(Arc::new(InMemoryControlQueue::new(&stores.execution)))
        .build()
        .expect("worker builds");
    let workflow_id = activate_workflow(&stores, vec![node], Vec::new()).await;
    let execution_id = materialize_start(&stores, workflow_id).await;
    let cancel = CancellationToken::new();
    let worker = runtime.spawn(cancel.clone());

    let finished = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match read_status(&stores, execution_id).await {
                Some(status) if status.is_terminal() => break status,
                _ => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await;
    cancel.cancel();
    worker
        .await
        .expect("worker task must not panic")
        .expect("every supervised worker component must stop cleanly");
    let id = execution_id.to_string();
    if finished.expect("the execution finishes") == ExecutionStatus::Completed {
        let result = stores
            .node_results
            .load_node_result(&scope(), &id, "step")
            .await
            .expect("node result loads")
            .expect("the node has a result");
        return Ok(result.json);
    }
    let execution = stores
        .execution
        .get(&scope(), &id)
        .await
        .expect("execution loads")
        .expect("execution exists");
    Err(execution.state["node_states"]["step"]["error_message"].to_string())
}

/// The evidence-only builder must retain the exact supplied clock and event
/// bus inside the sealed engine while delegating ordinary composition.
#[cfg(feature = "runtime-repair-red")]
#[tokio::test]
async fn runtime_repair_builder_seals_exact_clock_and_event_bus() {
    let stores = TestStores::new();
    let clock = Arc::new(FixedEvidenceClock {
        wall_time: Utc::now(),
        monotonic: Instant::now(),
    });
    let clock_lifecycle = Arc::downgrade(&clock);
    let clock: Arc<dyn Clock> = clock;
    let event_bus = nebula_eventbus::EventBus::<nebula_engine::ExecutionEvent>::new(8);
    let event_subscriber = event_bus.subscribe();

    let (builder, _) = build_core_flavor_runtime_for_runtime_repair_red(
        stores.execution_stores(),
        stores.turn_handoff(),
        stores.turn_handoff(),
        [0xEEu8; 16],
        stores.revision_inputs(),
        stores.resource_fanout_inputs(),
        nebula_deployment::worker::RuntimeRepairEvidenceInputs { clock, event_bus },
    )
    .expect("evidence-specific core flavor builds");
    assert!(
        clock_lifecycle.upgrade().is_some(),
        "sealed engine must retain the exact supplied clock"
    );
    assert!(
        !event_subscriber.is_closed(),
        "sealed engine must retain the supplied event bus"
    );

    let runtime = builder
        .with_control_queue(Arc::new(InMemoryControlQueue::new(&stores.execution)))
        .build()
        .expect("evidence-specific worker builder materializes");
    drop(runtime);
    assert!(
        clock_lifecycle.upgrade().is_none(),
        "clock ownership must end with the sealed runtime"
    );
    assert!(
        event_subscriber.is_closed(),
        "event bus ownership must end with the sealed runtime"
    );
}

#[tokio::test]
async fn core_flavor_builder_owns_resource_runtime_and_credential_resolver() {
    let stores = TestStores::new();
    let resource_runtime = Arc::downgrade(&stores.resource_runtime);
    let credential_resolver = Arc::downgrade(&stores.credential_resolver);
    let (builder, _) = build_core_flavor_runtime(
        stores.execution_stores(),
        stores.turn_handoff(),
        stores.turn_handoff(),
        [0x02; 16],
        stores.revision_inputs(),
        stores.resource_fanout_inputs(),
    )
    .expect("core flavor composition must accept the concrete resource runtime");

    drop(stores);
    assert!(
        resource_runtime.upgrade().is_some(),
        "worker builder must retain the concrete resource runtime through its coordinator"
    );
    assert!(
        credential_resolver.upgrade().is_some(),
        "worker builder must retain the credential resolver through its sealed engine"
    );
    drop(builder);
    assert!(
        resource_runtime.upgrade().is_none(),
        "resource runtime ownership must end with the worker builder"
    );
    assert!(
        credential_resolver.upgrade().is_none(),
        "credential resolver ownership must end with the worker builder"
    );
}
