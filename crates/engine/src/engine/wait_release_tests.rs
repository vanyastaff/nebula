//! A turn ends when its execution only waits, and a later one goes on.
//!
//! The clock of a scenario stands wherever the test puts it, so an hour of
//! waiting takes no time.

use std::num::NonZeroUsize;
use std::sync::atomic::AtomicI64;

use nebula_action::result::WaitCondition;
use nebula_eventbus::{EventBus, Subscriber};
use nebula_metrics::naming::NEBULA_WORKFLOW_EXECUTIONS_PAUSED_TOTAL;
use nebula_storage_port::{ExecutionListingStatus, dto::ExecutionRecord};

use super::*;

const HOUR: Duration = Duration::from_hours(1);
const MIN_WAIT: Duration = Duration::from_secs(5);

/// The clock of the engines and of the store of one scenario.
#[derive(Debug, Clone, Default)]
pub(super) struct ShiftedClock(Arc<AtomicI64>);

impl ShiftedClock {
    pub(super) fn advance(&self, by: Duration) {
        let millis = i64::try_from(by.as_millis()).expect("a test advances by hours");
        self.0.fetch_add(millis, Ordering::SeqCst);
    }
}

impl Clock for ShiftedClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now() + chrono::Duration::milliseconds(self.0.load(Ordering::SeqCst))
    }

    fn monotonic(&self) -> Instant {
        Instant::now()
    }
}

/// What the first call of [`Napping`] does.
#[derive(Debug, Clone)]
enum FirstCall {
    WaitFor(Duration),
    /// Waits for a webhook until a deadline.
    WaitForSignal(Duration),
    Fail,
    /// Like `Fail`, and the second call takes until the gate opens.
    FailThenHold(Arc<Notify>),
}

/// Waits, or fails and succeeds at its second attempt.
struct Napping {
    first: FirstCall,
    calls: Arc<AtomicU32>,
}

impl Action for Napping {
    const KEY: &'static str = "test.napping";
    type Input = serde_json::Value;
    type Output = serde_json::Value;

    fn metadata() -> ActionMetadata {
        ActionMetadata::new(nebula_action::metadata_name!("Napping"), "waits")
            .with_effect_contract(nebula_action::effect::ActionEffectContract::ReadOnly)
    }

    fn dependencies() -> &'static Dependencies {
        EchoHandler::dependencies()
    }
}

impl StatelessAction for Napping {
    async fn execute(
        &self,
        input: Self::Input,
        _: &(impl nebula_action::ActionContext + ?Sized),
    ) -> Result<ActionResult<Self::Output>, ActionError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        match &self.first {
            FirstCall::WaitFor(duration) => Ok(ActionResult::Wait {
                condition: WaitCondition::Duration {
                    duration: *duration,
                },
                timeout: None,
                partial_output: None,
            }),
            FirstCall::WaitForSignal(deadline) => Ok(ActionResult::Wait {
                condition: WaitCondition::Webhook {
                    callback_id: "nap".to_owned(),
                },
                timeout: Some(*deadline),
                partial_output: None,
            }),
            FirstCall::Fail | FirstCall::FailThenHold(_) if call == 0 => {
                Err(ActionError::retryable("not yet"))
            },
            FirstCall::FailThenHold(gate) if call == 1 => {
                gate.notified().await;
                Ok(ActionResult::success(input))
            },
            FirstCall::Fail | FirstCall::FailThenHold(_) => Ok(ActionResult::success(input)),
        }
    }
}

/// Runs after [`Napping`]. Its first call takes until the gate opens, if there
/// is one.
struct AfterNap {
    calls: Arc<AtomicU32>,
    gate: Option<Arc<Notify>>,
}

impl Action for AfterNap {
    const KEY: &'static str = "test.after_nap";
    type Input = serde_json::Value;
    type Output = serde_json::Value;

    fn metadata() -> ActionMetadata {
        ActionMetadata::new(nebula_action::metadata_name!("After nap"), "runs later")
            .with_effect_contract(nebula_action::effect::ActionEffectContract::ReadOnly)
    }

    fn dependencies() -> &'static Dependencies {
        EchoHandler::dependencies()
    }
}

impl StatelessAction for AfterNap {
    async fn execute(
        &self,
        input: Self::Input,
        _: &(impl nebula_action::ActionContext + ?Sized),
    ) -> Result<ActionResult<Self::Output>, ActionError> {
        let is_first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
        if let Some(gate) = self.gate.as_ref().filter(|_| is_first) {
            gate.notified().await;
        }
        Ok(ActionResult::success(input))
    }
}

/// One store, one clock, and the workflow `nap -> after`.
struct Scenario {
    stores: TestStores,
    clock: ShiftedClock,
    registry: Arc<ActionRegistry>,
    workflow: WorkflowDefinition,
    naps: Arc<AtomicU32>,
    after: Arc<AtomicU32>,
}

/// An engine of a [`Scenario`] with what it reports.
struct Driver {
    engine: Arc<WorkflowEngine>,
    metrics: MetricsRegistry,
    events: Subscriber<ExecutionEvent>,
}

impl Scenario {
    fn new(first: FirstCall, gate: Option<Arc<Notify>>) -> Self {
        let clock = ShiftedClock::default();
        let store = nebula_storage::InMemoryExecutionStore::with_clock(Arc::new(clock.clone()));
        let registry = Arc::new(ActionRegistry::new());
        let naps = Arc::new(AtomicU32::new(0));
        let after = Arc::new(AtomicU32::new(0));
        registry
            .register_stateless_instance(Napping {
                first,
                calls: Arc::clone(&naps),
            })
            .unwrap();
        registry
            .register_stateless_instance(AfterNap {
                calls: Arc::clone(&after),
                gate,
            })
            .unwrap();
        let hourly = u64::try_from(HOUR.as_millis()).unwrap();
        Self {
            stores: TestStores::with_execution(Arc::new(store)),
            clock,
            registry,
            workflow: make_workflow(
                vec![
                    NodeDefinition::new(node_key!("nap"), "Nap", "test", "test.napping")
                        .unwrap()
                        .with_retry(nebula_workflow::RetryConfig::fixed(2, hourly)),
                    NodeDefinition::new(node_key!("after"), "After", "test", "test.after_nap")
                        .unwrap(),
                ],
                vec![Connection::new(node_key!("nap"), node_key!("after"))],
            ),
            naps,
            after,
        }
    }

    /// Accept one more execution, and return an engine for all of them.
    async fn admit(&self, wait_release: Option<Duration>) -> (Driver, ExecutionId) {
        let (engine, metrics) = make_engine(Arc::clone(&self.registry));
        let bus = EventBus::new(64);
        let events = bus.subscribe();
        let mut engine = engine
            .with_clock(Arc::new(self.clock.clone()))
            .with_event_bus(bus);
        if let Some(min_wait) = wait_release {
            engine = engine.with_wait_release(min_wait);
        }
        let (engine, execution_id) = self
            .stores
            .accepted_engine_fixture(
                engine,
                &self.workflow,
                serde_json::json!(null),
                ExecutionBudget::default(),
            )
            .await;
        let driver = Driver {
            engine: Arc::new(engine),
            metrics,
            events,
        };
        (driver, execution_id)
    }

    async fn row(&self, execution_id: ExecutionId) -> ExecutionRecord {
        let scope = crate::store_seam::single_tenant_scope();
        self.stores
            .execution
            .get(&scope, &execution_id.to_string())
            .await
            .unwrap()
            .unwrap()
    }

    async fn state(&self, execution_id: ExecutionId) -> ExecutionState {
        serde_json::from_str(&self.row(execution_id).await.state.to_string()).unwrap()
    }

    /// Wait until the stored row of `execution_id` is as `is_there` wants it.
    async fn reach(&self, execution_id: ExecutionId, is_there: impl Fn(&ExecutionRecord) -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !is_there(&self.row(execution_id).await) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the execution gets there");
    }

    /// Whether somebody could start the next turn right now.
    async fn is_free(&self, execution_id: ExecutionId) -> bool {
        let scope = crate::store_seam::single_tenant_scope();
        let id = execution_id.to_string();
        let lease = self
            .stores
            .execution
            .acquire_lease(&scope, &id, "probe", Duration::from_secs(30))
            .await
            .unwrap();
        let Some(fence) = lease else { return false };
        self.stores
            .execution
            .release_lease(&scope, &id, fence)
            .await
            .unwrap()
    }
}

/// The whole hours that an execution took, and why it ended.
type Finish = (u64, Option<ExecutionTerminationReason>);

impl Driver {
    async fn drive(&self, execution_id: ExecutionId) -> ExecutionStatus {
        let scope = crate::store_seam::single_tenant_scope();
        let turn = self.engine.resume_execution(&scope, execution_id);
        tokio::time::timeout(Duration::from_secs(10), turn)
            .await
            .expect("the turn ends")
            .unwrap()
            .status
    }

    /// How many executions were started, paused and completed.
    fn counted(&self) -> [u64; 3] {
        [
            NEBULA_WORKFLOW_EXECUTIONS_STARTED_TOTAL,
            NEBULA_WORKFLOW_EXECUTIONS_PAUSED_TOTAL,
            NEBULA_WORKFLOW_EXECUTIONS_COMPLETED_TOTAL,
        ]
        .map(|name| self.metrics.counter(name).unwrap().get())
    }

    /// The instants of the pauses, and the hours that each end reports with its
    /// reason, since the last call.
    fn ends(&mut self) -> (Vec<Option<DateTime<Utc>>>, Vec<Finish>) {
        let mut pauses = Vec::new();
        let mut finishes = Vec::new();
        while let Some(event) = self.events.try_recv() {
            match event {
                ExecutionEvent::ExecutionPaused { wake_at, .. } => pauses.push(wake_at),
                ExecutionEvent::ExecutionFinished {
                    elapsed,
                    termination_reason,
                    ..
                } => finishes.push((elapsed.as_secs() / 3600, termination_reason)),
                _ => {},
            }
        }
        (pauses, finishes)
    }

    /// How many durations were measured, and their sum in whole hours.
    fn measured(&self) -> (usize, u64) {
        let durations = self
            .metrics
            .histogram(NEBULA_WORKFLOW_EXECUTION_DURATION_SECONDS)
            .unwrap();
        (durations.count(), (durations.sum() / 3600.0) as u64)
    }
}

#[rstest::rstest]
#[case::wait(FirstCall::WaitFor(HOUR), NodeState::Waiting, 1)]
#[case::retry(FirstCall::Fail, NodeState::WaitingRetry, 2)]
#[tokio::test]
async fn a_long_wait_takes_two_turns(
    #[case] first: FirstCall,
    #[case] waits_as: NodeState,
    #[case] naps: u32,
) {
    let scenario = Scenario::new(first, None);
    let (mut driver, id) = scenario.admit(Some(MIN_WAIT)).await;

    let started = scenario.clock.now();
    assert_eq!(driver.drive(id).await, ExecutionStatus::Paused);

    let row = scenario.row(id).await;
    assert_eq!(row.status, ExecutionListingStatus::Paused);
    let state = scenario.state(id).await;
    let nap = &state.node_states[&node_key!("nap")];
    assert_eq!(nap.state, waits_as);
    let wake = nap.next_attempt_at.expect("a timer is stored");
    assert!(wake >= started + chrono::Duration::hours(1));
    assert_eq!(listing::next_wake_at(&state), Some(wake));
    assert!(scenario.is_free(id).await);
    assert_eq!(driver.counted(), [1, 1, 0]);
    assert_eq!(driver.ends(), (vec![Some(wake)], vec![]));

    // Too early there is nothing to do, and the next turn does not begin.
    assert_eq!(driver.engine.sweep_overdue_timers().await.unwrap(), 0);
    scenario.clock.advance(HOUR);
    assert_eq!(driver.engine.sweep_overdue_timers().await.unwrap(), 1);
    assert_eq!(
        scenario.row(id).await.status,
        ExecutionListingStatus::Completed
    );
    assert_eq!(scenario.naps.load(Ordering::SeqCst), naps);
    assert_eq!(scenario.after.load(Ordering::SeqCst), 1);
    assert_eq!(driver.counted(), [1, 1, 1], "it started and ended once");
    let natural = Some(ExecutionTerminationReason::NaturalCompletion);
    assert_eq!(driver.ends(), (vec![], vec![(1, natural)]));
    assert_eq!(driver.measured(), (1, 1), "the wait counts");
}

#[tokio::test]
async fn a_short_wait_stays_with_its_turn() {
    let nap = Duration::from_millis(50);
    let scenario = Scenario::new(FirstCall::WaitFor(nap), None);
    let (mut driver, id) = scenario.admit(Some(MIN_WAIT)).await;

    assert_eq!(driver.drive(id).await, ExecutionStatus::Completed);
    assert_eq!(driver.counted(), [1, 0, 1]);
    assert_eq!(driver.ends().0, vec![]);
}

/// A server that ends while an execution waits leaves it `running`. The next
/// owner pauses it, or the wait would take its place again.
#[tokio::test]
async fn a_waiting_execution_without_an_owner_is_paused() {
    let scenario = Scenario::new(FirstCall::WaitFor(HOUR), None);
    let (holder, id) = scenario.admit(None).await;
    let (mut next, _) = scenario.admit(Some(MIN_WAIT)).await;
    let turn = tokio::spawn(async move { holder.drive(id).await });
    let nap = node_key!("nap");
    scenario
        .reach(id, |row| {
            row.state["node_states"][nap.as_str()]["state"] == "waiting"
        })
        .await;
    turn.abort();
    assert!(turn.await.unwrap_err().is_cancelled());
    assert_eq!(
        scenario.row(id).await.status,
        ExecutionListingStatus::Running
    );
    scenario
        .clock
        .advance(DEFAULT_EXECUTION_LEASE_TTL + Duration::from_secs(1));

    assert_eq!(next.drive(id).await, ExecutionStatus::Paused);
    assert_eq!(scenario.naps.load(Ordering::SeqCst), 1);
    assert_eq!(next.counted(), [0, 1, 0], "somebody else has started it");
    let wake = listing::next_wake_at(&scenario.state(id).await);
    assert_eq!(next.ends(), (vec![wake], vec![]));
}

/// The turn of one due execution takes as long as its actions do. It holds up
/// neither the timers nor the cancels of the others.
#[tokio::test]
async fn a_long_turn_does_not_stop_the_scanner() {
    let gate = Arc::new(Notify::new());
    let scenario = Scenario::new(FirstCall::WaitFor(HOUR), Some(Arc::clone(&gate)));
    let (_, one) = scenario.admit(Some(MIN_WAIT)).await;
    let (_, two) = scenario.admit(Some(MIN_WAIT)).await;
    let (driver, _) = scenario.admit(Some(MIN_WAIT)).await;
    for id in [one, two] {
        assert_eq!(driver.drive(id).await, ExecutionStatus::Paused);
    }
    scenario.clock.advance(HOUR);
    let (_, cancelled) = scenario.admit(Some(MIN_WAIT)).await;
    assert_eq!(driver.drive(cancelled).await, ExecutionStatus::Paused);

    let shutdown = CancellationToken::new();
    let scanner = Arc::clone(&driver.engine).spawn_timer_scanner(
        Duration::from_millis(10),
        NonZeroUsize::new(2).unwrap(),
        shutdown.clone(),
    );
    let is_completed = |row: &ExecutionRecord| row.status == ExecutionListingStatus::Completed;
    // The first of the two that gets there holds its turn at the gate.
    let (quick, slow) = tokio::select! {
        () = scenario.reach(one, is_completed) => (one, two),
        () = scenario.reach(two, is_completed) => (two, one),
    };
    assert_ne!(quick, slow);
    let scope = crate::store_seam::single_tenant_scope();
    assert!(
        scenario
            .stores
            .execution
            .request_cancel(&scope, &cancelled.to_string())
            .await
            .unwrap()
    );
    scenario
        .reach(cancelled, |row| {
            row.status == ExecutionListingStatus::Cancelled
        })
        .await;
    assert_eq!(
        scenario.row(slow).await.status,
        ExecutionListingStatus::Running
    );

    gate.notify_one();
    scenario.reach(slow, is_completed).await;
    assert_eq!(
        scenario.after.load(Ordering::SeqCst),
        2,
        "no sweep has driven the slow execution a second time"
    );
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(10), scanner)
        .await
        .expect("the scanner ends")
        .unwrap();
}

/// While the second attempt of a node runs, the stored row says so. It is not
/// due, and nobody takes the execution for one that only waits.
#[tokio::test]
async fn a_second_attempt_is_running() {
    let gate = Arc::new(Notify::new());
    let scenario = Scenario::new(FirstCall::FailThenHold(Arc::clone(&gate)), None);
    let (driver, id) = scenario.admit(Some(MIN_WAIT)).await;
    let (other, _) = scenario.admit(Some(MIN_WAIT)).await;
    assert_eq!(driver.drive(id).await, ExecutionStatus::Paused);
    scenario.clock.advance(HOUR);

    let turn = tokio::spawn(async move { driver.drive(id).await });
    scenario
        .reach(id, |row| row.status == ExecutionListingStatus::Running)
        .await;
    assert_eq!(listing::next_wake_at(&scenario.state(id).await), None);
    assert_eq!(other.engine.sweep_overdue_timers().await.unwrap(), 0);

    gate.notify_one();
    assert_eq!(turn.await.unwrap(), ExecutionStatus::Completed);
    assert_eq!(scenario.naps.load(Ordering::SeqCst), 2);
}

/// A due execution that somebody else holds gives its place to the next one,
/// in the same sweep.
#[tokio::test]
async fn a_held_execution_does_not_take_the_place_of_another() {
    let scenario = Scenario::new(FirstCall::WaitFor(HOUR), None);
    let (_, held) = scenario.admit(Some(MIN_WAIT)).await;
    let (driver, next) = scenario.admit(Some(MIN_WAIT)).await;
    for id in [held, next] {
        assert_eq!(driver.drive(id).await, ExecutionStatus::Paused);
    }
    scenario.clock.advance(HOUR);
    let scope = crate::store_seam::single_tenant_scope();
    scenario
        .stores
        .execution
        .acquire_lease(&scope, &held.to_string(), "other", HOUR)
        .await
        .unwrap()
        .expect("nobody holds it");

    let shutdown = CancellationToken::new();
    let scanner =
        Arc::clone(&driver.engine).spawn_timer_scanner(HOUR, NonZeroUsize::MIN, shutdown.clone());
    scenario
        .reach(next, |row| row.status == ExecutionListingStatus::Completed)
        .await;

    assert_eq!(
        scenario.row(held).await.status,
        ExecutionListingStatus::Paused
    );
    shutdown.cancel();
    scanner.await.unwrap();
}

/// Nobody drives an execution that waits, so the cancel itself reports its end.
#[tokio::test]
async fn a_cancelled_wait_reports_its_time_and_reason() {
    let scenario = Scenario::new(FirstCall::WaitFor(3 * HOUR), None);
    let (mut driver, id) = scenario.admit(Some(MIN_WAIT)).await;
    assert_eq!(driver.drive(id).await, ExecutionStatus::Paused);
    driver.ends();
    scenario.clock.advance(HOUR);

    let scope = crate::store_seam::single_tenant_scope();
    let outcome = driver.engine.cancel_dangling_nodes(&scope, id).await;

    assert_eq!(outcome.unwrap(), CancelDanglingOutcome::Cancelled(2));
    let cancelled = Some(ExecutionTerminationReason::Cancelled);
    assert_eq!(driver.ends(), (vec![], vec![(1, cancelled)]));
    assert_eq!(driver.measured(), (1, 1));
}

/// A cancel can come after the turn has decided to pause.
#[tokio::test]
async fn a_late_cancel_leaves_no_node_waiting() {
    let scenario = Scenario::new(FirstCall::WaitFor(HOUR), None);
    let (driver, id) = scenario.admit(Some(MIN_WAIT)).await;
    assert_eq!(driver.drive(id).await, ExecutionStatus::Paused);
    let mut state = scenario.state(id).await;
    let token = CancellationToken::new();
    token.cancel();

    let decision = settle_final_status(&None, &token, &mut state);

    assert_eq!(decision.status, ExecutionStatus::Cancelled);
    assert_eq!(state.status, ExecutionStatus::Cancelled);
    assert!(state.all_nodes_terminal());
    assert_eq!(listing::next_wake_at(&state), None);
}

/// A signal that comes in time completes the wait. The deadline that passes
/// fails it, although nobody held the execution meanwhile.
#[rstest::rstest]
#[case::signal(true, ExecutionStatus::Completed, 1)]
#[case::deadline(false, ExecutionStatus::Failed, 0)]
#[tokio::test]
async fn a_signal_wait_with_a_deadline_is_paused(
    #[case] is_signalled: bool,
    #[case] ends_as: ExecutionStatus,
    #[case] after: u32,
) {
    let scenario = Scenario::new(FirstCall::WaitForSignal(HOUR), None);
    let (driver, id) = scenario.admit(Some(MIN_WAIT)).await;
    assert_eq!(driver.drive(id).await, ExecutionStatus::Paused);
    assert!(listing::next_wake_at(&scenario.state(id).await).is_some());

    if is_signalled {
        let scope = crate::store_seam::single_tenant_scope();
        driver
            .engine
            .satisfy_signal_waits(&scope, id, None)
            .await
            .unwrap();
    } else {
        scenario.clock.advance(HOUR);
    }

    assert_eq!(driver.drive(id).await, ends_as);
    assert_eq!(scenario.naps.load(Ordering::SeqCst), 1);
    assert_eq!(scenario.after.load(Ordering::SeqCst), after);
}

/// A command that reaches a turn while it ends has changed nothing, so its
/// sender may deliver it again at once.
#[tokio::test]
async fn a_command_for_a_turn_that_ends_is_given_back() {
    use nebula_storage_port::store::{ClaimGeneration, ControlClaimToken, ControlTurnCommand};

    let (engine, _) = make_engine(Arc::new(ActionRegistry::new()));
    let engine = Arc::new(engine);
    let execution_id = ExecutionId::new();
    let (mut mailbox, _registration) = publish_running_entry(&engine, execution_id);
    let request = ClaimedControlTurnRequest {
        claim: ControlClaimToken::new(
            [8; 16],
            ClaimGeneration::new(1),
            Scope::new("workspace", "organization"),
        ),
        handoff: Arc::new(OneShotControlHandoff::default()),
        command: ControlTurnCommand::Resume { target: None },
    };
    let sender = tokio::spawn({
        let engine = Arc::clone(&engine);
        async move { engine.deliver_claimed_control(execution_id, &request).await }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while mailbox.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the command arrives");

    engine
        .refuse_late_commands(execution_id, &mut mailbox)
        .await;

    let outcome = sender.await.unwrap();
    assert!(
        matches!(
            outcome,
            Some(ClaimedControlTurnOutcome::NotAccepted(
                EngineError::Leased { .. }
            ))
        ),
        "{outcome:?}"
    );
}
