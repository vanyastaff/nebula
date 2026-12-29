//! A command or a second owner that arrives while a turn starts or ends.
//!
//! A `Cancel` is neither lost nor left to the next lease heartbeat, a `Resume`
//! is given back at once, and nobody goes on from a state that another turn has
//! left behind.
//!
//! The worker that drains a `Cancel` and the turn it is meant for usually
//! share a process, and the consumer finds the turn in the engine's registry
//! of live runs. A turn is not in that registry for its whole life: it owns
//! the execution lease a little before it registers and a little after it has
//! stopped looking at its cancel token. Each test stops the store or the
//! handoff inside one of those windows, so the order of the race is fixed and
//! not left to the scheduler.

use std::{
    collections::HashMap,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nebula_action::{
    ActionError, ActionMetadata,
    action::Action,
    result::{ActionResult, WaitCondition},
    stateless::StatelessAction,
};
use nebula_core::{Dependencies, ExecutionId, id::WorkflowId, node_key};
use nebula_engine::{
    ActionRegistry, ActionRuntime, ClaimedControlDispatchOutcome, ControlDispatch,
    ControlDispatchError, DataPassingPolicy, EngineControlDispatch, EngineError, InProcessRunner,
    WorkflowEngine, store_seam::single_tenant_scope,
};
use nebula_metrics::{MetricsRegistry, naming::NEBULA_WORKFLOW_EXECUTIONS_FAILED_TOTAL};
use nebula_storage::{
    InMemoryControlQueue, InMemoryExecutionStore,
    inmem::{InMemoryStartAcceptanceStore, InMemoryTurnHandoff},
};
use nebula_storage_port::{
    ExecutionListingStatus, FencingToken, Scope, StorageError, TransitionBatch, TransitionOutcome,
    dto::{ControlCommand, ControlMsg, ExecutionRecord},
    store::{
        ControlClaimToken, ControlFlavorRefusal, ControlFlavorRefusalOutcome, ControlQueue,
        ControlStartAcceptance, ControlStartHandoff, ControlTurnCommit, ControlTurnCommitOutcome,
        ExecutionStore, ExecutionTurnHandoff,
    },
};
use nebula_workflow::{
    CURRENT_SCHEMA_VERSION, Connection, NodeDefinition, Version, WorkflowConfig, WorkflowDefinition,
};
use tokio::sync::Notify;

mod exact_fixture;

/// Well under the engine's default lease heartbeat (10 s): a cancel that is
/// only noticed by the heartbeat misses it.
const PROMPTLY: Duration = Duration::from_secs(5);

// ── Stops ─────────────────────────────────────────────────────────────────────

/// A point one caller waits at until the test lets it go on.
#[derive(Debug, Default)]
struct Stop {
    /// Which of the next callers waits: the first is 1, nobody is 0.
    waits: AtomicUsize,
    reached: Notify,
    released: Notify,
}

impl Stop {
    fn arm(&self) {
        self.arm_nth(1);
    }

    fn arm_nth(&self, nth: usize) {
        self.waits.store(nth, Ordering::SeqCst);
    }

    async fn pass(&self) {
        let before = self
            .waits
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |waits| {
                waits.checked_sub(1)
            });
        if before == Ok(1) {
            self.reached.notify_one();
            self.released.notified().await;
        }
    }

    async fn wait_until_reached(&self) {
        tokio::time::timeout(PROMPTLY, self.reached.notified())
            .await
            .expect("the run must reach this stop");
    }

    fn release(&self) {
        self.released.notify_one();
    }
}

/// The first commit of a parking turn as `Paused`: the checkpoint of the node
/// that waits. The turn looks at its cancel token once more after it.
const PARK_CHECKPOINT: usize = 1;

/// The second one: the final write of the turn, which has decided how it ends.
const FINAL_WRITE: usize = 2;

/// The in-memory execution store with stops where a turn and a `Cancel` meet.
#[derive(Debug)]
struct StoppableStore {
    inner: Arc<InMemoryExecutionStore>,
    /// After an execution was read, before the reader learns the answer.
    loaded: Stop,
    /// After a lease was granted, before the turn learns of it.
    lease_granted: Stop,
    /// Before a cancel request is recorded.
    cancel_recorded: Stop,
    /// After a turn committed the execution as `Paused`. A turn that parks
    /// does so twice: [`PARK_CHECKPOINT`], then [`FINAL_WRITE`].
    paused: Stop,
    /// Fails the commit of the execution as `Paused` that has this number,
    /// counted like the stops of `paused`.
    refuse_pause: AtomicUsize,
    /// Fails the next attempt to take a lease.
    refuse_lease: AtomicBool,
    /// Signalled once a turn has read whether a cancel was recorded.
    cancel_read: Notify,
    /// After that read, before the turn learns the answer.
    cancel_answered: Stop,
    /// Fails the next attempt to record a cancel request.
    refuse_record: AtomicBool,
}

impl StoppableStore {
    fn new(inner: Arc<InMemoryExecutionStore>) -> Self {
        Self {
            inner,
            loaded: Stop::default(),
            lease_granted: Stop::default(),
            cancel_recorded: Stop::default(),
            paused: Stop::default(),
            refuse_pause: AtomicUsize::new(0),
            refuse_lease: AtomicBool::new(false),
            cancel_read: Notify::new(),
            cancel_answered: Stop::default(),
            refuse_record: AtomicBool::new(false),
        }
    }
}

#[async_trait::async_trait]
impl ExecutionStore for StoppableStore {
    async fn record_execution_admission_refusal(
        &self,
        refusal: &nebula_storage_port::store::ExecutionAdmissionRefusal<'_>,
    ) -> Result<nebula_storage_port::store::ExecutionAdmissionRefusalOutcome, StorageError> {
        self.inner.record_execution_admission_refusal(refusal).await
    }

    fn backend_kind(&self) -> nebula_storage_port::StorageBackendKind {
        self.inner.backend_kind()
    }

    async fn create(
        &self,
        scope: &Scope,
        id: &str,
        workflow_id: &str,
        initial_state: serde_json::Value,
    ) -> Result<(), StorageError> {
        self.inner
            .create(scope, id, workflow_id, initial_state)
            .await
    }

    async fn get(&self, scope: &Scope, id: &str) -> Result<Option<ExecutionRecord>, StorageError> {
        let record = self.inner.get(scope, id).await;
        self.loaded.pass().await;
        record
    }

    async fn commit(&self, batch: TransitionBatch) -> Result<TransitionOutcome, StorageError> {
        let pauses = batch.new_state()["status"] == "paused";
        if pauses
            && self
                .refuse_pause
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |nth| nth.checked_sub(1))
                == Ok(1)
        {
            return Err(StorageError::Connection("injected failure".to_owned()));
        }
        let outcome = self.inner.commit(batch).await?;
        if pauses {
            self.paused.pass().await;
        }
        Ok(outcome)
    }

    async fn acquire_lease(
        &self,
        scope: &Scope,
        id: &str,
        holder: &str,
        ttl: Duration,
    ) -> Result<Option<FencingToken>, StorageError> {
        if self.refuse_lease.swap(false, Ordering::SeqCst) {
            return Err(StorageError::Connection("the database restarts".to_owned()));
        }
        let token = self.inner.acquire_lease(scope, id, holder, ttl).await?;
        if token.is_some() {
            self.lease_granted.pass().await;
        }
        Ok(token)
    }

    async fn renew_lease(
        &self,
        scope: &Scope,
        id: &str,
        token: FencingToken,
        ttl: Duration,
    ) -> Result<bool, StorageError> {
        self.inner.renew_lease(scope, id, token, ttl).await
    }

    async fn release_lease(
        &self,
        scope: &Scope,
        id: &str,
        token: FencingToken,
    ) -> Result<bool, StorageError> {
        self.inner.release_lease(scope, id, token).await
    }

    async fn request_cancel(&self, scope: &Scope, id: &str) -> Result<bool, StorageError> {
        self.cancel_recorded.pass().await;
        if self.refuse_record.swap(false, Ordering::SeqCst) {
            return Err(StorageError::Connection("injected failure".to_owned()));
        }
        self.inner.request_cancel(scope, id).await
    }

    async fn cancel_requested(&self, scope: &Scope, id: &str) -> Result<bool, StorageError> {
        let requested = self.inner.cancel_requested(scope, id).await;
        self.cancel_read.notify_one();
        self.cancel_answered.pass().await;
        requested
    }

    async fn list_due_timers(
        &self,
        due_at: chrono::DateTime<chrono::Utc>,
        after: Option<&nebula_storage_port::dto::DueTimerCursor>,
        limit: u32,
    ) -> Result<Vec<nebula_storage_port::dto::DueTimer>, StorageError> {
        self.inner.list_due_timers(due_at, after, limit).await
    }

    async fn list_history(
        &self,
        scope: &Scope,
        query: &nebula_storage_port::ExecutionHistoryQuery,
    ) -> Result<nebula_storage_port::ExecutionHistoryPage, StorageError> {
        self.inner.list_history(scope, query).await
    }

    async fn count(&self, scope: &Scope, workflow_id: Option<&str>) -> Result<u64, StorageError> {
        self.inner.count(scope, workflow_id).await
    }
}

/// The in-memory turn handoff with a stop before a command is committed.
#[derive(Debug)]
struct StoppableHandoff {
    inner: InMemoryTurnHandoff,
    command_commit: Stop,
}

#[async_trait::async_trait]
impl ExecutionTurnHandoff for StoppableHandoff {
    fn backend_kind(&self) -> nebula_storage_port::StorageBackendKind {
        self.inner.backend_kind()
    }

    async fn record_control_flavor_refusal(
        &self,
        request: &ControlFlavorRefusal<'_>,
    ) -> Result<ControlFlavorRefusalOutcome, StorageError> {
        self.inner.record_control_flavor_refusal(request).await
    }

    async fn commit_control_turn(
        &self,
        commit: &ControlTurnCommit<'_>,
    ) -> Result<ControlTurnCommitOutcome, StorageError> {
        self.command_commit.pass().await;
        self.inner.commit_control_turn(commit).await
    }

    async fn accept_control_start(
        &self,
        handoff: &ControlStartHandoff<'_>,
    ) -> Result<ControlStartAcceptance, StorageError> {
        self.inner.accept_control_start(handoff).await
    }
}

// ── Actions ───────────────────────────────────────────────────────────────────

macro_rules! fixture_action {
    ($ty:ident, $key:expr) => {
        struct $ty;

        impl Action for $ty {
            const KEY: &'static str = $key;
            type Input = serde_json::Value;
            type Output = serde_json::Value;

            fn metadata() -> ActionMetadata {
                ActionMetadata::try_new($key, "cancel race fixture")
                    .expect("fixture display name")
                    .with_effect_contract(nebula_action::effect::ActionEffectContract::ReadOnly)
            }

            fn dependencies() -> &'static Dependencies {
                static D: OnceLock<Dependencies> = OnceLock::new();
                D.get_or_init(Dependencies::new)
            }
        }
    };
}

fixture_action!(AwaitWebhook, "core.await_webhook");
fixture_action!(RunUntilCancelled, "core.run_until_cancelled");

/// Parks its node on a signal, so the turn commits `Paused` and ends.
impl StatelessAction for AwaitWebhook {
    async fn execute(
        &self,
        _input: <Self as Action>::Input,
        _ctx: &(impl nebula_action::ActionContext + ?Sized),
    ) -> Result<ActionResult<<Self as Action>::Output>, ActionError> {
        Ok(ActionResult::Wait {
            condition: WaitCondition::Webhook {
                callback_id: "cancel-race".to_owned(),
            },
            timeout: None,
            partial_output: None,
        })
    }
}

/// Keeps its turn alive until the turn is cancelled.
impl StatelessAction for RunUntilCancelled {
    async fn execute(
        &self,
        _input: <Self as Action>::Input,
        ctx: &(impl nebula_action::ActionContext + ?Sized),
    ) -> Result<ActionResult<<Self as Action>::Output>, ActionError> {
        ctx.cancellation().cancelled().await;
        Err(ActionError::Cancelled)
    }
}

// ── Harness ───────────────────────────────────────────────────────────────────

/// One worker: the engine that drives turns and the dispatch that applies
/// commands share a process, so they share the registry of live runs.
struct Worker {
    backing: Arc<InMemoryExecutionStore>,
    store: Arc<StoppableStore>,
    handoff: Arc<StoppableHandoff>,
    frozen: Arc<nebula_plugin::FrozenPluginRegistry>,
    engine: Arc<WorkflowEngine>,
    metrics: MetricsRegistry,
    dispatch: Arc<EngineControlDispatch>,
    scope: Scope,
}

impl Worker {
    fn new() -> Self {
        let backing = Arc::new(InMemoryExecutionStore::new());
        let store = Arc::new(StoppableStore::new(Arc::clone(&backing)));
        let handoff = Arc::new(StoppableHandoff {
            inner: InMemoryTurnHandoff::new(&backing),
            command_commit: Stop::default(),
        });

        let registry = Arc::new(ActionRegistry::new());
        registry
            .register_stateless_instance(AwaitWebhook)
            .expect("valid test catalog definition");
        registry
            .register_stateless_instance(RunUntilCancelled)
            .expect("valid test catalog definition");
        let frozen = exact_fixture::freeze_registry(
            &registry,
            &[
                ("core", "core.await_webhook"),
                ("core", "core.run_until_cancelled"),
            ],
        );

        let metrics = MetricsRegistry::new();
        let runtime = ActionRuntime::try_new(
            registry,
            Arc::new(InProcessRunner::new()),
            DataPassingPolicy::default(),
            metrics.clone(),
        )
        .expect("action runtime");
        let engine = WorkflowEngine::new(Arc::new(runtime), metrics.clone())
            .expect("engine")
            .with_execution_stores(nebula_engine::ExecutionStores {
                execution: Arc::clone(&store) as _,
                journal: Arc::new(nebula_storage::InMemoryJournalReader::new(&backing)),
                node_results: Arc::new(nebula_storage::InMemoryNodeResultStore::new()),
                checkpoints: Arc::new(nebula_storage::InMemoryCheckpointStore::new(&backing)),
                idempotency: Arc::new(nebula_storage::InMemoryIdempotencyGuard::new()),
                resume_tokens: Arc::new(backing.resume_token_store()),
                questions: Arc::new(backing.question_store()),
                operation_ledger: Arc::new(nebula_storage::inmem::InMemoryOperationLedger::new(
                    &backing,
                )),
                request_vault: Arc::new(
                    nebula_storage::request_vault::KeyringRequestVault::ephemeral(),
                ),
            })
            .with_plan_flavor_runtime(
                Arc::new(nebula_engine::PlanFlavorRevisionLoader::new(Arc::new(
                    backing.plan_flavor_catalog(),
                ))),
                Arc::clone(&frozen),
                Arc::new(InMemoryStartAcceptanceStore::new(&backing)),
            );
        let engine = Arc::new(engine);
        let dispatch = EngineControlDispatch::new(
            Arc::clone(&engine),
            Arc::clone(&store) as _,
            Arc::clone(&handoff) as _,
            "cancel-race-control".to_owned(),
            Duration::from_secs(30),
        );

        Self {
            backing,
            store,
            handoff,
            frozen,
            engine,
            metrics,
            dispatch: Arc::new(dispatch),
            scope: single_tenant_scope(),
        }
    }

    /// Admit an execution of `actions` run one after another.
    async fn admit(&self, actions: &[&str]) -> ExecutionId {
        let now = chrono::Utc::now();
        let keys = [node_key!("first"), node_key!("second")];
        let nodes: Vec<_> = keys
            .iter()
            .zip(actions)
            .map(|(key, action)| {
                NodeDefinition::new(key.clone(), key.as_str(), "core", action).unwrap()
            })
            .collect();
        let connections = nodes
            .windows(2)
            .map(|pair| Connection::new(pair[0].id.clone(), pair[1].id.clone()))
            .collect();
        let workflow = WorkflowDefinition {
            id: WorkflowId::new(),
            name: "cancel-race-test".into(),
            description: None,
            version: Version::new(0, 1, 0),
            nodes,
            connections,
            variables: HashMap::new(),
            config: WorkflowConfig::default(),
            trigger_bindings: Vec::new(),
            tags: Vec::new(),
            created_at: now,
            updated_at: now,
            owner_id: None,
            ui_metadata: None,
            schema_version: CURRENT_SCHEMA_VERSION,
        };
        let execution_id = ExecutionId::new();
        let mut state = nebula_execution::ExecutionState::new(execution_id, workflow.id, &[]);
        state.set_workflow_input(serde_json::json!(null));
        exact_fixture::materialize_state(
            &self.backing,
            &self.scope,
            &self.frozen,
            &workflow,
            &mut state,
        )
        .await;
        execution_id
    }

    fn spawn_start(&self, execution_id: ExecutionId) -> tokio::task::JoinHandle<()> {
        let (dispatch, scope) = (Arc::clone(&self.dispatch), self.scope.clone());
        tokio::spawn(async move {
            dispatch
                .dispatch_start(&scope, execution_id)
                .await
                .expect("the start is dispatched");
        })
    }

    /// Start the execution and stop its turn right after the `nth` commit that
    /// stores it as `Paused`.
    async fn spawn_start_until_paused(
        &self,
        execution_id: ExecutionId,
        nth: usize,
    ) -> tokio::task::JoinHandle<()> {
        self.store.paused.arm_nth(nth);
        let turn = self.spawn_start(execution_id);
        self.store.paused.wait_until_reached().await;
        turn
    }

    /// Send a `Resume` and let this worker claim it, as its consumer does.
    async fn claim_resume(&self, execution_id: ExecutionId) -> ControlClaimToken {
        let queue = InMemoryControlQueue::new(&self.backing);
        queue
            .enqueue(&ControlMsg {
                id: ExecutionId::new().as_bytes(),
                execution_id: execution_id.to_string(),
                scope: self.scope.clone(),
                command: ControlCommand::Resume,
                resume_target: None,
                w3c_traceparent: None,
                reclaim_count: 0,
            })
            .await
            .unwrap();
        queue
            .claim_pending_for_flavor(&[7; 16], 1, self.frozen.revision().id())
            .await
            .unwrap()
            .remove(0)
            .token
    }

    fn spawn_resume(
        &self,
        execution_id: ExecutionId,
        claim: ControlClaimToken,
    ) -> tokio::task::JoinHandle<ClaimedControlDispatchOutcome> {
        let (dispatch, scope) = (Arc::clone(&self.dispatch), self.scope.clone());
        tokio::spawn(async move {
            dispatch
                .dispatch_claimed_resume(&scope, execution_id, None, claim)
                .await
        })
    }

    async fn row(&self, execution_id: ExecutionId) -> ExecutionRecord {
        self.backing
            .get(&self.scope, &execution_id.to_string())
            .await
            .unwrap()
            .expect("the execution exists")
    }

    async fn status(&self, execution_id: ExecutionId) -> ExecutionListingStatus {
        self.row(execution_id).await.status
    }

    async fn state(&self, execution_id: ExecutionId) -> serde_json::Value {
        self.row(execution_id).await.state
    }
}

async fn ends_promptly<T>(turn: tokio::task::JoinHandle<T>, why: &str) -> T {
    tokio::time::timeout(PROMPTLY, turn)
        .await
        .expect(why)
        .expect("the turn does not panic")
}

// ── Tests ─────────────────────────────────────────────────────────────────────

/// The consumer looks at the registry while the turn owns the lease and has
/// not registered yet, and records the request after the turn has looked for
/// one.
///
/// **Falsifiability**: record the request after the registry lookup in
/// `dispatch_cancel` → the lookup misses, the turn has already read "no
/// cancel", and nothing tells it before the next heartbeat → RED.
#[tokio::test]
async fn a_cancel_that_races_a_starting_turn_reaches_it_at_once() {
    let worker = Worker::new();
    let execution_id = worker.admit(&["core.run_until_cancelled"]).await;

    worker.store.lease_granted.arm();
    let turn = worker.spawn_start(execution_id);
    worker.store.lease_granted.wait_until_reached().await;

    worker.store.cancel_recorded.arm();
    let cancel = {
        let (dispatch, scope) = (Arc::clone(&worker.dispatch), worker.scope.clone());
        tokio::spawn(async move { dispatch.dispatch_cancel(&scope, execution_id).await })
    };
    worker.store.cancel_recorded.wait_until_reached().await;
    worker.store.lease_granted.release();
    tokio::time::timeout(PROMPTLY, worker.store.cancel_read.notified())
        .await
        .expect("a starting turn must look for a recorded cancel");
    worker.store.cancel_recorded.release();

    cancel
        .await
        .unwrap()
        .expect("a cancel that reached the turn is acked");
    ends_promptly(turn, "the cancel must not wait for a lease heartbeat").await;
    assert_eq!(
        worker.status(execution_id).await,
        ExecutionListingStatus::Cancelled
    );
}

/// A resumed turn commits its command between taking the lease and
/// registering, so a whole `Cancel` fits in between.
///
/// **Falsifiability**: look for a recorded cancel when the lease is taken
/// instead of after the turn has registered → the turn reads "no cancel"
/// first, the consumer then finds no live run, and nothing tells the turn
/// before the next heartbeat → RED.
#[tokio::test]
async fn a_cancel_that_races_the_commit_of_a_resume_reaches_the_turn_at_once() {
    let worker = Worker::new();
    let execution_id = worker
        .admit(&["core.await_webhook", "core.run_until_cancelled"])
        .await;
    ends_promptly(worker.spawn_start(execution_id), "the start must pause").await;
    assert_eq!(
        worker.status(execution_id).await,
        ExecutionListingStatus::Paused
    );

    let claim = worker.claim_resume(execution_id).await;
    worker.handoff.command_commit.arm();
    let turn = worker.spawn_resume(execution_id, claim);
    worker.handoff.command_commit.wait_until_reached().await;
    // Let a heartbeat that looks for a cancel as soon as it starts do so.
    tokio::time::sleep(Duration::from_millis(50)).await;
    worker
        .dispatch
        .dispatch_cancel(&worker.scope, execution_id)
        .await
        .expect("a cancel recorded for the lease holder is acked");
    worker.handoff.command_commit.release();

    let outcome = ends_promptly(turn, "the cancel must not wait for a lease heartbeat").await;
    assert!(
        matches!(outcome, ClaimedControlDispatchOutcome::Accepted(Ok(()))),
        "the resume must be accepted, got {outcome:?}"
    );
    assert_eq!(
        worker.status(execution_id).await,
        ExecutionListingStatus::Cancelled
    );
}

/// The execution is stored as `Paused` with its waiting node, and the turn
/// sees the cancel on its last look at the token.
///
/// **Falsifiability**: move only a `Running` execution to `Cancelling` when a
/// turn ends cancelled → the state machine refuses `Paused → Cancelled`, and
/// the row stays `Paused` with a cancelled node that no signal can wake → RED.
#[tokio::test]
async fn a_cancel_that_lands_on_the_park_checkpoint_cancels_the_execution() {
    let worker = Worker::new();
    let execution_id = worker.admit(&["core.await_webhook"]).await;

    let turn = worker
        .spawn_start_until_paused(execution_id, PARK_CHECKPOINT)
        .await;
    worker
        .dispatch
        .dispatch_cancel(&worker.scope, execution_id)
        .await
        .expect("a cancel that found a live run is acked");
    worker.store.paused.release();

    ends_promptly(turn, "the turn must end").await;
    assert_eq!(
        worker.status(execution_id).await,
        ExecutionListingStatus::Cancelled
    );
}

/// The consumer still finds the turn in the registry although it has already
/// decided to park, so tripping its cancel token changes nothing.
///
/// **Falsifiability**: acknowledge a `Cancel` that found a live run without
/// recording it, or do not look for a recorded cancel once the lease is free →
/// the execution stays `Paused`, with no timer that would ever wake it → RED.
#[tokio::test]
async fn a_cancel_that_lands_after_the_turn_decided_to_park_is_not_lost() {
    let worker = Worker::new();
    let execution_id = worker.admit(&["core.await_webhook"]).await;

    let turn = worker
        .spawn_start_until_paused(execution_id, FINAL_WRITE)
        .await;
    worker
        .dispatch
        .dispatch_cancel(&worker.scope, execution_id)
        .await
        .expect("a cancel that found a live run is acked");
    worker.store.paused.release();

    ends_promptly(turn, "the turn must end").await;
    assert_eq!(
        worker.status(execution_id).await,
        ExecutionListingStatus::Cancelled,
        "an acknowledged cancel must not leave the execution waiting"
    );
}

/// The turn has looked for a recorded cancel for the last time and found none.
/// A `Cancel` that comes now must not take the turn for a live run.
///
/// **Falsifiability**: keep the registration, or the lease, past that last
/// look → the consumer leaves the cancel to a turn that no longer acts on it,
/// and the execution stays `Paused` → RED.
#[tokio::test]
async fn a_cancel_that_lands_after_the_last_look_is_applied_by_the_consumer() {
    let worker = Worker::new();
    let execution_id = worker.admit(&["core.await_webhook"]).await;

    let turn = worker
        .spawn_start_until_paused(execution_id, FINAL_WRITE)
        .await;
    tokio::time::timeout(PROMPTLY, worker.store.cancel_read.notified())
        .await
        .expect("a starting turn must look for a recorded cancel");
    worker.store.cancel_answered.arm();
    worker.store.paused.release();
    worker.store.cancel_answered.wait_until_reached().await;
    worker
        .dispatch
        .dispatch_cancel(&worker.scope, execution_id)
        .await
        .expect("the consumer cancels the parked execution");
    worker.store.cancel_answered.release();

    ends_promptly(turn, "the turn must end").await;
    assert_eq!(
        worker.status(execution_id).await,
        ExecutionListingStatus::Cancelled
    );
}

/// The same parking turn, and the request cannot be recorded: the signal alone
/// is not proof that anyone will act on it, so the command stays in the queue
/// and its redelivery cancels the execution.
///
/// **Falsifiability**: acknowledge a signalled `Cancel` whose request was not
/// recorded → the first dispatch reports success and the execution stays
/// `Paused` → RED.
#[tokio::test]
async fn a_cancel_that_was_signalled_but_not_recorded_is_redelivered() {
    let worker = Worker::new();
    let execution_id = worker.admit(&["core.await_webhook"]).await;

    let turn = worker
        .spawn_start_until_paused(execution_id, FINAL_WRITE)
        .await;
    worker.store.refuse_record.store(true, Ordering::SeqCst);
    let first = worker
        .dispatch
        .dispatch_cancel(&worker.scope, execution_id)
        .await;
    assert!(
        matches!(first, Err(ControlDispatchError::Deferred(_))),
        "an unrecorded cancel must stay in the queue, got {first:?}"
    );
    worker.store.paused.release();
    ends_promptly(turn, "the turn must end").await;

    worker
        .dispatch
        .dispatch_cancel(&worker.scope, execution_id)
        .await
        .expect("the redelivered cancel is applied");
    assert_eq!(
        worker.status(execution_id).await,
        ExecutionListingStatus::Cancelled
    );
}

/// The consumer finds the turn in the registry, and the turn does not look at
/// its commands any more. The sender has to learn that nothing was done.
///
/// **Falsifiability**: drop the commands with the turn instead of refusing them
/// → the outcome is unknown, and the command waits minutes until its claim is
/// taken back → RED.
#[rstest::rstest]
#[case::before_the_decision(PARK_CHECKPOINT)]
#[case::after_the_decision(FINAL_WRITE)]
#[tokio::test]
async fn a_resume_that_lands_while_the_turn_parks_is_given_back(#[case] commit: usize) {
    let worker = Worker::new();
    let execution_id = worker.admit(&["core.await_webhook"]).await;
    let turn = worker.spawn_start_until_paused(execution_id, commit).await;

    let claim = worker.claim_resume(execution_id).await;
    let resume = worker.spawn_resume(execution_id, claim);
    // Let the command reach the turn. One that comes later finds no turn, and
    // drives the execution itself.
    tokio::time::sleep(Duration::from_millis(50)).await;
    worker.store.paused.release();

    ends_promptly(turn, "the turn must end").await;
    let outcome = ends_promptly(resume, "the resume must be answered").await;
    assert!(
        matches!(
            outcome,
            ClaimedControlDispatchOutcome::NotAccepted(Err(ControlDispatchError::Deferred(_)))
                | ClaimedControlDispatchOutcome::Accepted(Ok(()))
        ),
        "the sender must know what became of its command, got {outcome:?}"
    );
}

/// A command that nobody could carry out just now is delivered again. The
/// answer of a person is sent only once, and nothing else wakes its node.
///
/// **Falsifiability**: count a store that is away as a fault of the execution →
/// the command is refused for good, and the execution waits for ever → RED.
#[tokio::test]
async fn a_resume_that_cannot_take_the_lease_is_given_back() {
    let worker = Worker::new();
    let execution_id = worker.admit(&["core.await_webhook"]).await;
    ends_promptly(worker.spawn_start(execution_id), "the start must pause").await;

    worker.store.refuse_lease.store(true, Ordering::SeqCst);
    let claim = worker.claim_resume(execution_id).await;
    let refused = ends_promptly(
        worker.spawn_resume(execution_id, claim.clone()),
        "the resume must be answered",
    )
    .await;
    assert!(
        matches!(
            refused,
            ClaimedControlDispatchOutcome::NotAccepted(Err(ControlDispatchError::Deferred(_)))
        ),
        "a store that is away says nothing about the execution, got {refused:?}"
    );

    let again = ends_promptly(
        worker.spawn_resume(execution_id, claim),
        "the resume must be answered",
    )
    .await;
    assert!(matches!(
        again,
        ClaimedControlDispatchOutcome::Accepted(Ok(()))
    ));
    assert_eq!(
        worker.status(execution_id).await,
        ExecutionListingStatus::Completed
    );
}

/// A turn that cannot store its pause has not ended the execution.
///
/// **Falsifiability**: report the turn as `Failed` like one whose final status
/// was not stored → the execution counts as failed, and completes later → RED.
#[tokio::test]
async fn a_pause_that_is_not_stored_is_no_failure() {
    let worker = Worker::new();
    let execution_id = worker.admit(&["core.await_webhook"]).await;
    worker
        .store
        .refuse_pause
        .store(FINAL_WRITE, Ordering::SeqCst);

    let started = worker
        .dispatch
        .dispatch_start(&worker.scope, execution_id)
        .await;

    assert!(started.is_err(), "the turn has not stored how it ended");
    let failed = worker
        .metrics
        .counter(NEBULA_WORKFLOW_EXECUTIONS_FAILED_TOTAL)
        .unwrap();
    assert_eq!(failed.get(), 0);
    let claim = worker.claim_resume(execution_id).await;
    let outcome = ends_promptly(
        worker.spawn_resume(execution_id, claim),
        "the lease must be free",
    )
    .await;
    assert!(matches!(
        outcome,
        ClaimedControlDispatchOutcome::Accepted(Ok(()))
    ));
    assert_eq!(
        worker.status(execution_id).await,
        ExecutionListingStatus::Completed
    );
}

/// Between the read of an execution and its lease, a whole turn of somebody
/// else fits in.
///
/// **Falsifiability**: drive the state that was read before the lease → the
/// first node waits again, and its completed wait is overwritten → RED.
#[tokio::test]
async fn a_state_read_before_another_turn_is_not_driven() {
    let worker = Worker::new();
    let execution_id = worker
        .admit(&["core.await_webhook", "core.await_webhook"])
        .await;
    ends_promptly(worker.spawn_start(execution_id), "the start must pause").await;

    worker.store.loaded.arm();
    let late = {
        let (engine, scope) = (Arc::clone(&worker.engine), worker.scope.clone());
        tokio::spawn(async move { engine.resume_execution(&scope, execution_id).await })
    };
    worker.store.loaded.wait_until_reached().await;
    let claim = worker.claim_resume(execution_id).await;
    let resumed = worker.spawn_resume(execution_id, claim);
    ends_promptly(resumed, "the resume must pause again").await;
    let progress = worker.state(execution_id).await;
    assert_eq!(progress["node_states"]["first"]["state"], "completed");
    worker.store.loaded.release();

    let late = ends_promptly(late, "the late turn must end").await;
    assert!(
        matches!(late, Err(EngineError::Leased { .. })),
        "somebody else has driven the execution, got {late:?}"
    );
    assert_eq!(worker.state(execution_id).await, progress);
}
