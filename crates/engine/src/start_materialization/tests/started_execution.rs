//! Going on with an execution on a build that did not start it.

use std::time::Duration;

use chrono::{DateTime, Utc};
use nebula_core::{ExecutionId, NodeKey};
use nebula_error::ActivationDiagnostic;
use nebula_execution::{ExecutionStatus, NodeExecutionState};
use nebula_storage::inmem::{
    InMemoryCheckpointStore, InMemoryJournalReader, InMemoryOperationLedger,
};
use nebula_storage_port::{
    AttemptGeneration, DestinationCapability, EffectSlotBinding, FencingToken, RequestFingerprint,
    RevisionCatalogError, TransitionBatch, TransitionOutcome,
    dto::{
        ExecutionRecord, IterationCheckpoint, IterationCheckpointKey, PreparedEffectContract,
        PreparedEffectPolicy,
    },
    store::{ControlQueue, ExecutionJournalReader, ExecutionStore, LeftBehindExecution},
};
use nebula_workflow::NodeState;

use super::{
    another_build::{SharedCatalog, build, service, start},
    *,
};
use crate::{
    ExecutionCarryOver, ExecutionCarryOverError, ExecutionCarryOverService, ExecutionRecords,
    engine::execution_listing, recorded_contract::checked_bundle,
};

const TTL: Duration = Duration::from_secs(30);

/// One execution of the fixture's workflow, and the builds that look at it.
struct Run<'a> {
    fixture: &'a Fixture,
    catalog: Arc<SharedCatalog>,
    id: ExecutionId,
}

impl<'a> Run<'a> {
    /// Started by the build that activated the workflow.
    async fn start(fixture: &'a Fixture) -> Self {
        let catalog = Arc::new(SharedCatalog::of(fixture));
        let service = service(fixture, &fixture.registry, &catalog);
        Self::start_with(fixture, catalog, service).await
    }

    async fn start_with(
        fixture: &'a Fixture,
        catalog: Arc<SharedCatalog>,
        service: WorkflowStartService,
    ) -> Self {
        let receipt = start(fixture, &service).await.unwrap();
        Self {
            fixture,
            catalog,
            id: receipt.state().execution_id,
        }
    }

    fn records(&self) -> ExecutionRecords {
        ExecutionRecords {
            versions: self.fixture.versions.clone(),
            executions: self.fixture.executions.clone(),
            contracts: self.fixture.starts.clone(),
            operations: Arc::new(InMemoryOperationLedger::new(&self.fixture.executions)),
            checkpoints: Arc::new(InMemoryCheckpointStore::new(&self.fixture.executions)),
        }
    }

    fn on(&self, registry: &Arc<FrozenPluginRegistry>) -> ExecutionCarryOverService {
        self.on_with(registry, self.records())
    }

    fn on_with(
        &self,
        registry: &Arc<FrozenPluginRegistry>,
        records: ExecutionRecords,
    ) -> ExecutionCarryOverService {
        ExecutionCarryOverService::new(
            records,
            PlanFlavorRevisionLoader::new(self.catalog.clone()),
            PlanFlavorRevisionInstaller::new(self.catalog.clone()),
            registry.clone(),
            Arc::new(FixedClock),
        )
    }

    async fn carry_over(
        &self,
        registry: &Arc<FrozenPluginRegistry>,
    ) -> Result<ExecutionCarryOver, ExecutionCarryOverError> {
        self.carry_over_with(&self.on(registry), true, FixedClock.now())
            .await
    }

    /// As a worker does that found the execution. `is_due` if a command or a
    /// timer waits for it, and otherwise a worker has given it up.
    async fn carry_over_with(
        &self,
        service: &ExecutionCarryOverService,
        is_due: bool,
        idle_since: DateTime<Utc>,
    ) -> Result<ExecutionCarryOver, ExecutionCarryOverError> {
        let left =
            LeftBehindExecution::new(self.fixture.scope.clone(), self.id.to_string(), is_due);
        service
            .carry_over(&left, idle_since, "carry:test", TTL)
            .await
    }

    /// What the check says, and that the attempt says the same and leaves the
    /// execution as it was.
    async fn obstacles(&self, registry: &Arc<FrozenPluginRegistry>) -> Box<[ActivationDiagnostic]> {
        let before = (self.row().await, self.contract().await);
        let service = self.on(registry);
        let places = service.obstacles(&before.0).await;
        let places = places.unwrap();
        if !places.is_empty() {
            let Err(ExecutionCarryOverError::Refused(again)) = self.carry_over(registry).await
            else {
                panic!("an execution with obstacles does not move");
            };
            assert_eq!(places, again);
            for place in &places {
                assert!(place.remediation().contains("cancel the execution"));
            }
        }
        let after = (self.row().await, self.contract().await);
        assert_eq!(before.0.version, after.0.version);
        assert_eq!(before.0.state, after.0.state);
        assert_eq!(before.1, after.1);
        assert!(self.lease().await.is_some(), "the lease is given back");
        places
    }

    async fn row(&self) -> ExecutionRecord {
        let id = self.id.to_string();
        let row = self.fixture.executions.get(&self.fixture.scope, &id).await;
        row.unwrap().unwrap()
    }

    async fn contract(&self) -> CheckedExecutionContract {
        let (scope, id) = (&self.fixture.scope, self.id.to_string());
        let stored = self.fixture.starts.read_contract_bundle(scope, &id).await;
        checked_bundle(scope, &id, &stored.unwrap().unwrap()).unwrap()
    }

    /// Take the lease and give it back.
    async fn lease(&self) -> Option<()> {
        let lease = self.hold("probe").await?;
        self.release(lease).await;
        Some(())
    }

    async fn hold(&self, holder: &str) -> Option<FencingToken> {
        let (scope, id) = (&self.fixture.scope, self.id.to_string());
        let lease = self
            .fixture
            .executions
            .acquire_lease(scope, &id, holder, TTL);
        lease.await.unwrap()
    }

    async fn release(&self, lease: FencingToken) {
        let (scope, id) = (&self.fixture.scope, self.id.to_string());
        let released = self.fixture.executions.release_lease(scope, &id, lease);
        assert!(released.await.unwrap());
    }

    /// Save the state as a worker of its build would, after `change`.
    async fn save(&self, change: impl FnOnce(&mut ExecutionState)) {
        let mut state = self.state().await;
        change(&mut state);
        let json = serde_json::to_value(&state).unwrap();
        self.save_json(json, &state).await;
    }

    async fn save_json(&self, json: Value, state: &ExecutionState) {
        let row = self.row().await;
        let lease = self.hold("worker").await.unwrap();
        let batch = TransitionBatch::new(
            self.fixture.scope.clone(),
            row.id,
            row.version,
            lease,
            json,
            execution_listing(state),
        );
        std::assert_matches!(
            self.fixture.executions.commit(batch).await.unwrap(),
            TransitionOutcome::Applied { .. }
        );
        self.release(lease).await;
    }

    async fn state(&self) -> ExecutionState {
        serde_json::from_str(&self.row().await.state.to_string()).unwrap()
    }

    /// Put `node` into `state` without the steps in between.
    async fn node(&self, node: NodeKey, state: NodeState) {
        self.save(|execution| {
            let mut record = NodeExecutionState::new();
            record.state = state;
            execution.set_node_state(node, record);
        })
        .await;
    }

    /// Record a call of `run` as its worker would before it asks a provider.
    async fn record_call(&self) {
        let policy = PreparedEffectPolicy::builder(DestinationCapability::Opaque)
            .maximum_invocations(1)
            .maximum_queries(0)
            .recovery_window(Duration::from_mins(1))
            .build()
            .unwrap();
        let contract =
            PreparedEffectContract::new(RequestFingerprint::new(1, [1; 32]), policy).unwrap();
        let lease = self.hold("worker").await.unwrap();
        let id = self.id.to_string();
        let binding = EffectSlotBinding {
            scope: &self.fixture.scope,
            execution_id: &id,
            node_key: "run",
            occurrence: "once",
            attempt_generation: AttemptGeneration::new(1),
            fingerprint: RequestFingerprint::new(1, [2; 32]),
            destination: DestinationCapability::Opaque,
            contract: &contract,
            provider_key: None,
            concurrent_with: None,
            observation: false,
            effect: None,
        };
        let ledger = self.records().operations;
        ledger.prepare(&binding, lease).await.unwrap();
        self.release(lease).await;
    }

    /// Record that `run` in version 1.0.0 has finished its first step.
    async fn record_step(&self) {
        let lease = self.hold("worker").await.unwrap();
        let id = self.id.to_string();
        let key =
            IterationCheckpointKey::new(&self.fixture.scope, &id, "run", "start.run", "1.0.0")
                .unwrap();
        let step = IterationCheckpoint::new(1, b"{}".to_vec(), [3; 32], None, 0, 1).unwrap();
        let steps = self.records().checkpoints;
        steps
            .save_iteration_checkpoint(&key, &step, lease)
            .await
            .unwrap();
        self.release(lease).await;
    }
}

fn revisions(contract: &CheckedExecutionContract) -> PlanFlavorRevisionIds {
    PlanFlavorRevisionIds::new(
        contract.executable_plan_revision_id(),
        contract.worker_flavor_revision_id(),
    )
}

fn found(places: &[ActivationDiagnostic]) -> Vec<(&str, &str)> {
    places.iter().map(|it| (it.code(), it.path())).collect()
}

const NODE_IN_PROGRESS: (&str, &str) = (
    "PLUGIN_PLAN_SUCCESSION:NODE_IN_PROGRESS",
    "/nodes/run/action_key",
);

#[tokio::test]
async fn an_execution_moves_to_a_build_that_can_go_on_with_it_and_back() {
    let fixture = Fixture::new().await;
    let run = Run::start(&fixture).await;
    let old = fixture.registry.clone();
    let new = build(0x58, "1.3.0");
    let (row, contract) = (run.row().await, run.contract().await);

    assert_eq!(found(&run.obstacles(&new).await), []);
    assert_eq!(run.catalog.inserts(), 0, "a check stores nothing");
    let moved = run.carry_over(&new).await.unwrap();

    let (row_now, contract_now) = (run.row().await, run.contract().await);
    let (from, to) = (revisions(&contract), revisions(&contract_now));
    assert_eq!(moved, ExecutionCarryOver::Moved { from, to });
    assert_eq!(to.worker_flavor(), new.revision().id());
    assert_ne!(from.plan(), to.plan());
    assert_eq!(
        contract.workflow_version_id(),
        contract_now.workflow_version_id()
    );
    // Nothing but the pins is another in the state.
    let mut expected = row.state;
    expected["executable_plan_revision_id"] = serde_json::to_value(to.plan()).unwrap();
    expected["worker_flavor_revision_id"] = serde_json::to_value(to.worker_flavor()).unwrap();
    expected["updated_at"] = serde_json::to_value(FixedClock.now()).unwrap();
    assert_eq!(row_now.state, expected);
    assert_eq!(
        (row_now.version, row_now.status),
        (row.version + 1, row.status)
    );

    let journal = InMemoryJournalReader::new(&fixture.executions);
    let entries = journal
        .get_journal(&fixture.scope, &run.id.to_string())
        .await
        .unwrap();
    let last = entries.last().unwrap().payload.to_string();
    let last: nebula_execution::JournalEntry = serde_json::from_str(&last).unwrap();
    std::assert_matches!(
        last,
        nebula_execution::JournalEntry::BuildChanged {
            previous_worker_flavor_revision_id,
            worker_flavor_revision_id,
            ..
        } if previous_worker_flavor_revision_id == from.worker_flavor()
            && worker_flavor_revision_id == to.worker_flavor()
    );

    // The new build has nothing more to do, and a rollback takes it back.
    assert_eq!(
        run.carry_over(&new).await.unwrap(),
        ExecutionCarryOver::NotNeeded
    );
    assert_eq!(
        run.carry_over(&old).await.unwrap(),
        ExecutionCarryOver::Moved { from: to, to: from }
    );
    assert_eq!(
        run.contract().await.worker_flavor_revision_id(),
        old.revision().id()
    );
}

#[tokio::test]
async fn a_changed_component_keeps_an_execution_with_its_build() {
    let fixture = Fixture::new().await;
    let run = Run::start(&fixture).await;
    assert_eq!(
        found(&run.obstacles(&build(0x58, "2.0.0")).await),
        [(
            "PLUGIN_PLAN_SUCCESSION:ACTION_CHANGED",
            "/nodes/run/action_key"
        )]
    );
    assert_eq!(run.catalog.inserts(), 0);
}

#[tokio::test]
async fn a_node_goes_on_in_the_version_that_has_recorded_its_work() {
    for by_call in [true, false] {
        // The build of the fixture has the version that was set last.
        let same = build(0x58, "1.0.0");
        let fixture = Fixture::new().await;
        let newer = build(0x59, "1.0.1");
        let run = Run::start(&fixture).await;
        assert_eq!(found(&run.obstacles(&newer).await), []);
        if by_call {
            run.record_call().await;
        } else {
            run.record_step().await;
        }
        for state in [
            None,
            Some(NodeState::Pending),
            Some(NodeState::Running),
            Some(NodeState::WaitingRetry),
        ] {
            if let Some(state) = state {
                run.node(node_key!("run"), state).await;
            }
            assert_eq!(found(&run.obstacles(&same).await), []);
            assert_eq!(found(&run.obstacles(&newer).await), [NODE_IN_PROGRESS]);
        }
        // What waits has made its calls, and what is finished makes no more.
        for state in [NodeState::Waiting, NodeState::Completed, NodeState::Failed] {
            run.node(node_key!("run"), state).await;
            assert_eq!(found(&run.obstacles(&newer).await), []);
        }
    }
}

#[tokio::test]
async fn nobody_takes_an_execution_that_has_an_owner_or_an_end() {
    let fixture = Fixture::new().await;
    let run = Run::start(&fixture).await;
    let new = build(0x58, "1.0.0");
    let lease = run.hold("worker").await.unwrap();
    assert_eq!(
        run.carry_over(&new).await.unwrap(),
        ExecutionCarryOver::NotNeeded
    );
    run.release(lease).await;
    let a_second_ago = FixedClock.now() - Duration::from_secs(1);
    let just_saved = run.carry_over_with(&run.on(&new), true, a_second_ago).await;
    assert_eq!(just_saved.unwrap(), ExecutionCarryOver::NotNeeded);

    run.save(|state| {
        state.transition_status(ExecutionStatus::Running).unwrap();
        state.transition_status(ExecutionStatus::Completed).unwrap();
    })
    .await;
    assert_eq!(found(&run.obstacles(&new).await), []);
    assert_eq!(
        run.carry_over(&new).await.unwrap(),
        ExecutionCarryOver::NotNeeded
    );

    let elsewhere = Run {
        id: ExecutionId::new(),
        catalog: run.catalog.clone(),
        fixture: &fixture,
    };
    assert_eq!(
        elsewhere.carry_over(&new).await.unwrap(),
        ExecutionCarryOver::NotNeeded
    );
}

#[tokio::test]
async fn an_execution_keeps_the_resources_that_it_was_started_with() {
    let definition = WorkflowBuilder::new("Bound")
        .add_node(
            NodeDefinition::new(
                node_key!("resource_run"),
                "Resource Run",
                "start",
                "resource_bound",
            )
            .unwrap()
            .with_resource_binding("client", "primary"),
        )
        .build()
        .unwrap();
    let fixture = Fixture::new_with(frozen_with_resource_bound_action(), definition).await;
    let catalog = Arc::new(SharedCatalog::of(&fixture));
    let row = nebula_core::ResourceId::new();
    let on_old = service(&fixture, &fixture.registry, &catalog)
        .with_binding_resolver(Arc::new(ClientResolver(row)));
    let run = Run::start_with(&fixture, catalog, on_old).await;

    std::assert_matches!(
        run.carry_over(&frozen_from(0x58, true)).await.unwrap(),
        ExecutionCarryOver::Moved { .. }
    );
    let contract = run.contract().await;
    let bound: Vec<_> = contract
        .binding_manifest()
        .unwrap()
        .entries()
        .iter()
        .collect();
    assert_eq!(bound.len(), 1);
    assert_eq!(bound[0].slot_key(), "client");
    std::assert_matches!(
        bound[0].target(),
        ExecutionBindingTargetV2::Resource { resource_id, .. } if *resource_id == row
    );
}

#[tokio::test]
async fn an_execution_that_only_waits_stays_with_its_build() {
    let fixture = Fixture::new().await;
    let run = Run::start(&fixture).await;
    let new = build(0x58, "1.0.0");
    let service = run.on(&new);
    let now = FixedClock.now();
    let tomorrow = now + Duration::from_hours(24);
    for (state, wake, until) in [
        (NodeState::Waiting, Some(tomorrow), Some(tomorrow)),
        (NodeState::WaitingRetry, Some(tomorrow), Some(tomorrow)),
        (NodeState::Waiting, None, None),
    ] {
        run.save(|execution| {
            let mut record = NodeExecutionState::new();
            record.state = state;
            record.next_attempt_at = wake;
            execution.set_node_state(node_key!("run"), record);
        })
        .await;
        let before = run.row().await;
        assert_eq!(
            run.carry_over_with(&service, false, now).await.unwrap(),
            ExecutionCarryOver::NotDue { until }
        );
        assert_eq!(run.row().await, before);
    }
    assert_eq!(run.catalog.inserts(), 0);

    // Its time has come, or the node was running when its worker stopped.
    for (state, wake) in [
        (NodeState::Waiting, Some(now)),
        (NodeState::Running, None),
        (NodeState::Pending, None),
    ] {
        let fixture = Fixture::new().await;
        let run = Run::start(&fixture).await;
        run.save(|execution| {
            let mut record = NodeExecutionState::new();
            record.state = state;
            record.next_attempt_at = wake;
            execution.set_node_state(node_key!("run"), record);
        })
        .await;
        std::assert_matches!(
            run.carry_over_with(&run.on(&new), false, now).await,
            Ok(ExecutionCarryOver::Moved { .. })
        );
    }
    // An answer has come for an execution that waits for nothing else.
    std::assert_matches!(
        run.carry_over_with(&service, true, now).await,
        Ok(ExecutionCarryOver::Moved { .. })
    );
}

#[tokio::test]
async fn an_execution_stays_while_a_worker_has_its_command() {
    let fixture = Fixture::new().await;
    let run = Run::start(&fixture).await;
    let new = build(0x58, "1.0.0");
    let queue = InMemoryControlQueue::new(&fixture.executions);
    let own = fixture.registry.revision().id();
    let claims = queue.claim_pending_for_flavor(&[1; 16], 8, own).await;
    let claims = claims.unwrap();
    assert_eq!(claims.len(), 1);
    assert_eq!(
        run.carry_over(&new).await.unwrap(),
        ExecutionCarryOver::NotNeeded
    );
    assert_eq!(run.contract().await.worker_flavor_revision_id(), own);
    queue.release_claim(&claims[0].token).await.unwrap();
    std::assert_matches!(
        run.carry_over(&new).await.unwrap(),
        ExecutionCarryOver::Moved { .. }
    );
}

/// Contracts, with something that happens elsewhere just before the first read.
struct Meanwhile {
    contracts: Arc<dyn StartAcceptanceStore>,
    happens: tokio::sync::Mutex<Option<futures::future::BoxFuture<'static, ()>>>,
}

impl fmt::Debug for Meanwhile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Meanwhile").finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl StartAcceptanceStore for Meanwhile {
    async fn lookup_trigger_start(
        &self,
        scope: &Scope,
        key: &TriggerStartKey<'_>,
    ) -> Result<Option<String>, nebula_storage_port::StorageError> {
        self.contracts.lookup_trigger_start(scope, key).await
    }

    async fn materialize_start(
        &self,
        start: &MaterializedStart<'_>,
    ) -> Result<StartMaterialization, StartMaterializationError> {
        self.contracts.materialize_start(start).await
    }

    async fn lookup_start(
        &self,
        scope: &Scope,
        key: &str,
    ) -> Result<Option<nebula_storage_port::dto::StartReservation>, nebula_storage_port::StorageError>
    {
        self.contracts.lookup_start(scope, key).await
    }

    async fn read_contract_bundle(
        &self,
        scope: &Scope,
        execution_id: &str,
    ) -> Result<
        Option<nebula_storage_port::dto::StoredContractBundle>,
        nebula_storage_port::StorageError,
    > {
        if let Some(happens) = self.happens.lock().await.take() {
            happens.await;
        }
        self.contracts
            .read_contract_bundle(scope, execution_id)
            .await
    }
}

#[tokio::test]
async fn what_happens_during_the_check_is_not_a_reason_to_stay() {
    let fixture = Fixture::new().await;
    let run = Run::start(&fixture).await;
    run.record_call().await;
    let id = run.id.to_string();
    let same = build(0x58, "1.0.0");
    let newer = build(0x59, "1.0.1");
    let during = |happens| ExecutionRecords {
        contracts: Arc::new(Meanwhile {
            contracts: fixture.starts.clone(),
            happens: tokio::sync::Mutex::new(Some(happens)),
        }),
        ..run.records()
    };
    let refused = |outcome: Result<_, _>| {
        let Err(ExecutionCarryOverError::Refused(places)) = outcome else {
            panic!("expected a refusal, not {outcome:?}");
        };
        assert_eq!(found(&places), [NODE_IN_PROGRESS]);
    };
    let now = FixedClock.now();

    // A worker of its own build comes for the node that it has begun.
    let (executions, scope) = (fixture.executions.clone(), fixture.scope.clone());
    let comes = during(Box::pin(async move {
        // The shortest lease that there is.
        let ttl = Duration::from_secs(1);
        let lease = executions.acquire_lease(&scope, &id, "its-own", ttl).await;
        assert!(lease.unwrap().is_some());
    }));
    let service = run.on_with(&newer, comes);
    assert_eq!(
        run.carry_over_with(&service, true, now).await.unwrap(),
        ExecutionCarryOver::NotNeeded
    );
    // It stopped without a word. Its name on the lease means nothing.
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    assert!(run.row().await.lease_holder.is_some());
    refused(run.carry_over_with(&service, true, now).await);

    // Another worker of this build is faster.
    let faster = run.on(&same);
    let left = LeftBehindExecution::new(fixture.scope.clone(), run.id.to_string(), true);
    let moves = during(Box::pin(async move {
        let moved = faster.carry_over(&left, now, "carry:faster", TTL).await;
        std::assert_matches!(moved, Ok(ExecutionCarryOver::Moved { .. }));
    }));
    let service = run.on_with(&same, moves);
    assert_eq!(
        run.carry_over_with(&service, true, now).await.unwrap(),
        ExecutionCarryOver::NotNeeded
    );
}

fn is_unknown_format(places: &[ActivationDiagnostic]) -> bool {
    found(places) == [("EXECUTION_CARRY_OVER:UNSUPPORTED_FORMAT", "/workflow")]
}

#[tokio::test]
async fn records_that_a_later_build_wrote_keep_an_execution_with_it() {
    let new = build(0x58, "1.0.0");
    let fixture = Fixture::new().await;
    let mut run = Run::start(&fixture).await;
    run.catalog = Arc::new(SharedCatalog::rewritten(&fixture, |plan| {
        plan["compiler_version"] = u16::MAX.into();
    }));
    assert!(is_unknown_format(&run.obstacles(&new).await));

    run.catalog = Arc::new(SharedCatalog::of(&fixture));
    assert_eq!(found(&run.obstacles(&new).await), []);
    let state = run.state().await;
    let mut json = run.row().await.state;
    json["node_states"] = serde_json::json!({ "run": { "state": "daydreaming" } });
    run.save_json(json, &state).await;
    assert!(is_unknown_format(&run.obstacles(&new).await));
}

#[tokio::test]
async fn what_this_build_cannot_know_moves_nothing() {
    let fixture = Fixture::new().await;
    let run = Run::start(&fixture).await;
    let new = build(0x58, "1.0.0");
    let version = run.row().await.version;

    // The versions of the workflow are gone.
    let empty = ExecutionRecords {
        versions: Arc::new(InMemoryWorkflowVersionStore::new()),
        ..run.records()
    };
    let service = run.on_with(&new, empty);
    let places = service.obstacles(&run.row().await).await.unwrap();
    assert_eq!(
        found(&places),
        [("EXECUTION_CARRY_OVER:WORKFLOW_GONE", "/workflow")]
    );

    // The catalog does not take the plan now, or never.
    *run.catalog.refusal.lock() = Some(RevisionCatalogError::Unavailable);
    let error = run.carry_over(&new).await.unwrap_err();
    std::assert_matches!(error, ExecutionCarryOverError::RevisionUnavailable(_));
    *run.catalog.refusal.lock() = Some(RevisionCatalogError::RecordTooLarge {
        max_bytes: 1,
        actual_bytes: 2,
    });
    let error = run.carry_over(&new).await.unwrap_err();
    std::assert_matches!(
        &error,
        ExecutionCarryOverError::Refused(places)
            if found(places) == [("WORKFLOW_START:PLAN_TOO_LARGE", "/workflow")]
    );
    assert_eq!(error.code(), "EXECUTION_CARRY_OVER:REFUSED");

    // The contract is missing.
    let faulty = ExecutionRecords {
        contracts: Arc::new(FaultStartStore::new(
            fixture.starts.clone(),
            CommitFault::None,
            BundleFault::Missing,
        )),
        ..run.records()
    };
    let service = run.on_with(&new, faulty);
    std::assert_matches!(
        run.carry_over_with(&service, true, FixedClock.now()).await,
        Err(ExecutionCarryOverError::InvalidExecution)
    );
    assert_eq!(run.row().await.version, version);
    assert!(run.lease().await.is_some());

    *run.catalog.refusal.lock() = None;
    std::assert_matches!(
        run.carry_over(&new).await.unwrap(),
        ExecutionCarryOver::Moved { .. }
    );
}
