#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

//! # nebula-worker — Durable execution worker runtime
//!
//! A worker is a long-running process that:
//!
//! 1. Boots a flavor's plugins and derives the set of `PluginKey`s it can serve.
//! 2. Derives the exact frozen flavor identity used to claim matching control commands.
//! 3. Drains the durable control queue through [`ControlConsumer`].
//! 4. Recovers accepted turns abandoned by a previous owner and wakes overdue timers.
//! 5. Drains durable resource-event deliveries and execution handoffs.
//! 6. Reconciles live resource credentials against durable credential projection.
//! 7. Retires deleted stored resources independently of diagnostic publication.
//! 8. Takes over executions of another build that no worker of it is left for.
//!
//! ## Wiring honesty
//!
//! Assembly derives its advertised flavor from the engine's exact runtime
//! configuration. The frozen registry used to execute stored plans also
//! supplies the identity and supported plugins used to claim work.
//!
//! ## Construction
//!
//! ```rust,no_run
//! use std::sync::Arc;
//!
//! use nebula_engine::{ExecutionStores, ResourceFanoutCoordinator, WorkflowEngine};
//! use nebula_storage_port::store::{ControlQueue, ExecutionTurnHandoff, TurnRecovery};
//! use nebula_worker::WorkerRuntimeBuilder;
//! use tokio_util::sync::CancellationToken;
//!
//! # fn wire(
//! #     engine: Arc<WorkflowEngine>,
//! #     stores: ExecutionStores,
//! #     control_queue: Arc<dyn ControlQueue>,
//! #     handoff: Arc<dyn ExecutionTurnHandoff>,
//! #     recovery: Arc<dyn TurnRecovery>,
//! #     resource_fanout: Arc<ResourceFanoutCoordinator>,
//! #     proc_id: [u8; 16],
//! #     shutdown_token: CancellationToken,
//! # ) -> Result<(), Box<dyn std::error::Error>> {
//! let runtime = WorkerRuntimeBuilder::from_wired_engine(engine, stores, proc_id)
//!     .with_control_queue(control_queue)
//!     .with_turn_handoff(handoff)
//!     .with_turn_recovery(recovery)
//!     .with_resource_fanout(resource_fanout)
//!     .build()?;
//!
//! runtime.spawn(shutdown_token);
//! # Ok(())
//! # }
//! ```
//!
mod carry_over;
mod recovery;
mod resource_maintenance;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use nebula_engine::{
    ControlConsumer, DEFAULT_TIMER_SCAN_INTERVAL, EngineControlDispatch, ExecutionCarryOverService,
    ExecutionStores, ResourceFanoutCoordinator, ResourceStatusPublisher, WorkflowEngine,
};
use nebula_storage_port::dto::StatusWorkerId;
use nebula_storage_port::store::{
    ControlQueue, ExecutionTurnHandoff, ResourceStatusStore, TurnRecovery,
};
use tokio::sync::Notify;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

/// Upper bound on closing resource instances once every component stopped.
///
/// Kept well inside a host's shutdown drain budget: by then no turn holds a
/// guard, so draining is immediate and the budget only bounds a slow close.
const RESOURCE_SHUTDOWN_BUDGET: Duration = Duration::from_secs(10);

/// Errors that can be produced when building a [`WorkerRuntime`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WorkerBuildError {
    /// The engine has no paired exact revision loader and frozen registry.
    #[error("exact runtime configuration is required")]
    MissingExactRuntime,

    /// No control queue was wired.
    ///
    /// Without one an execution accepted over HTTP is persisted with a
    /// `Start` command no component ever consumes: the run never begins, and
    /// the only symptom is an execution that stays `Created` forever. Requiring
    /// the queue makes that miswiring a build error instead of silence.
    #[error("no control queue wired — accepted Start commands would never be consumed")]
    NoControlQueue,

    /// No turn handoff was wired.
    ///
    /// The control consumer needs this capability to accept a claimed command
    /// and acquire the execution turn atomically.
    #[error("no turn handoff wired — control commands could not acquire durable execution turns")]
    NoTurnHandoff,

    /// No worker-wide abandoned-turn recovery capability was wired.
    #[error("no turn recovery wired — accepted turns could remain abandoned after owner loss")]
    NoTurnRecovery,

    /// No durable resource fanout coordinator was wired.
    #[error("no resource fanout wired — durable resource deliveries would never be consumed")]
    NoResourceFanout,

    /// The timer-scan interval is zero.
    ///
    /// `tokio::time::interval` panics on a zero period, so a zero here does not
    /// mean "scan continuously" — it means the scanner task dies the moment it
    /// starts. Rejecting it at build time keeps a plausible-looking
    /// configuration from turning into a panic inside a supervised task.
    #[error("timer scan interval must be greater than zero")]
    ZeroTimerScanInterval,

    /// The control poll interval or claim batch size is zero.
    ///
    /// A zero interval turns an idle consumer into a busy claim loop, and a
    /// zero batch leaves it no dispatch slot for regular commands.
    #[error("control poll interval and claim batch size must be greater than zero")]
    ZeroControlPolling,

    /// The processor id did not form a valid resource-status worker identity.
    #[error("resource status worker identity is invalid")]
    InvalidStatusWorker(#[source] nebula_storage_port::dto::ResourceStatusValueError),
}

/// Why a supervised worker component stopped.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WorkerRuntimeError {
    /// Shutdown interrupted startup before the supervised loops were installed.
    #[error("worker startup was cancelled")]
    StartupCancelled,
    /// A component returned before the runtime was asked to stop.
    #[error("worker component `{component}` stopped unexpectedly")]
    ComponentStopped {
        /// Which component stopped.
        component: &'static str,
    },

    /// Resource reconciliation could not start; command consumption never began.
    #[error("resource reconciliation could not start: {0}")]
    ResourceReconciliationStartup(#[source] nebula_engine::ResourceReconciliationStartupError),

    /// A supervised component panicked or was cancelled.
    ///
    /// Surfaced rather than swallowed: a worker whose control consumer died is
    /// no longer draining accepted commands, and a silent survivor process is
    /// indistinguishable from a healthy one.
    #[error("worker component `{component}` ended abnormally: {source}")]
    ComponentJoin {
        /// Which component ended.
        component: &'static str,
        /// The join failure.
        #[source]
        source: tokio::task::JoinError,
    },

    /// Accepted-turn discovery could not read durable recovery candidates.
    #[error("accepted-turn recovery failed after {attempts} attempts: {source}")]
    AcceptedTurnRecovery {
        /// Consecutive failed discovery attempts.
        attempts: u32,
        /// The storage failure returned by the durable handoff owner.
        #[source]
        source: nebula_storage_port::StorageError,
    },

    /// Durable resource fanout encountered a permanent failure or exhausted retries.
    #[error("{0}")]
    ResourceFanout(#[source] nebula_engine::ResourceFanoutCoordinatorError),
}

/// What one supervised task reports: which component it was, and — when the
/// failure happened *inside* it — the join failure it carried out.
type ComponentOutcome = Result<Component, (Component, WorkerRuntimeError)>;

/// One supervised top-level worker task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Component {
    ControlConsumer,
    TimerScanner,
    AcceptedTurnRecovery,
    ExecutionCarryOver,
    ResourceFanout,
    ResourceReconciliation,
    ResourceMaintenance,
    ResourceStatus,
    EngineShutdownRelay,
}

impl Component {
    const fn label(self) -> &'static str {
        match self {
            Self::ControlConsumer => "control-consumer",
            Self::TimerScanner => "timer-scanner",
            Self::AcceptedTurnRecovery => "accepted-turn-recovery",
            Self::ExecutionCarryOver => "execution-carry-over",
            Self::ResourceFanout => "resource-fanout",
            Self::ResourceReconciliation => "resource-reconciliation",
            Self::ResourceMaintenance => "resource-maintenance",
            Self::ResourceStatus => "resource-status",
            Self::EngineShutdownRelay => "engine-shutdown-relay",
        }
    }
}

/// An assembled, ready-to-run worker runtime.
///
/// Owns the control consumer, abandoned-turn recovery, durable resource
/// fanout, and durable-timer scanner connected to one exact runtime flavor.
///
/// Obtain via [`WorkerRuntimeBuilder::build`].
#[must_use = "call .run() or .spawn() to start the worker runtime"]
pub struct WorkerRuntime {
    engine: Arc<WorkflowEngine>,
    turn_recovery: Arc<dyn TurnRecovery>,
    handoff_lease_ttl: Duration,
    worker_flavor: nebula_core::WorkerFlavorRevisionId,
    timer_scan_interval: Duration,
    /// Drains the durable control queue the API writes accepted commands to.
    ///
    /// Held by the runtime rather than by the caller so it lives and dies with
    /// the other worker components under one cancellation tree.
    control_consumer: ControlConsumer,
    carry_over: Option<(Arc<ExecutionCarryOverService>, Duration)>,
    resource_fanout: Arc<ResourceFanoutCoordinator>,
    resource_status: Option<ResourceStatusPublisher>,
    processor_id: [u8; 16],
    available_plugins_count: usize,
}

impl std::fmt::Debug for WorkerRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerRuntime")
            .field("processor_id", &hex_id(&self.processor_id))
            .field("available_plugins_count", &self.available_plugins_count)
            .finish_non_exhaustive()
    }
}

impl WorkerRuntime {
    /// Run the durable runtime components on the current task until
    /// `shutdown` is cancelled.
    ///
    /// The timer scanner and resource fanout coordinator run as sibling
    /// background tasks sharing the same shutdown token.
    ///
    /// Prefer [`spawn`](Self::spawn) unless integrating into a custom task structure.
    ///
    /// ## Shutdown contract
    ///
    /// Cancellation stops control polling, accepted-turn recovery, resource
    /// fanout, maintenance, and timer scanning. In-flight engine turns observe
    /// the relayed engine shutdown.
    pub async fn run(self, shutdown: CancellationToken) -> Result<(), WorkerRuntimeError> {
        self.run_with_startup(shutdown, None).await
    }

    /// Start and acknowledge runtime admission before returning its owned task.
    ///
    /// Success means reconciliation was admitted and the supervised loops were
    /// installed. It does not wait for the initial recovery sweep or prove ongoing
    /// backend availability. The caller must continue observing the returned task;
    /// dropping it aborts the runtime and cancels its shared shutdown token.
    ///
    /// # Errors
    /// Returns the startup failure, task failure, or cancellation before admission.
    pub async fn start(
        self,
        shutdown: CancellationToken,
    ) -> Result<
        tokio_util::task::AbortOnDropHandle<Result<(), WorkerRuntimeError>>,
        WorkerRuntimeError,
    > {
        let (started, ready) = tokio::sync::oneshot::channel();
        let runtime_shutdown = shutdown.clone();
        let mut task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            self.run_with_startup(runtime_shutdown, Some(started)).await
        }));
        tokio::select! {
            result = ready => {
                if result.is_ok() && !shutdown.is_cancelled() {
                    Ok(task)
                } else {
                    task.await.map_err(|source| WorkerRuntimeError::ComponentJoin {
                        component: "startup", source,
                    })??;
                    Err(WorkerRuntimeError::StartupCancelled)
                }
            },
            result = &mut task => {
                result.map_err(|source| WorkerRuntimeError::ComponentJoin {
                    component: "startup", source,
                })??;
                Err(WorkerRuntimeError::StartupCancelled)
            },
        }
    }

    async fn run_with_startup(
        self,
        shutdown: CancellationToken,
        started: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<(), WorkerRuntimeError> {
        let _cancel_on_drop = shutdown.clone().drop_guard();
        if shutdown.is_cancelled() {
            return Err(WorkerRuntimeError::StartupCancelled);
        }
        tracing::info!(
            processor = %hex_id(&self.processor_id),
            available_plugins = self.available_plugins_count,
            "worker runtime starting"
        );

        // Every component shares cancellation and is joined. The id map
        // preserves its name when a panic returns only a JoinError.
        let mut components: JoinSet<ComponentOutcome> = JoinSet::new();
        let mut labels: HashMap<tokio::task::Id, Component> = HashMap::new();

        // Claim reconciliation before any command can activate resource rows.
        // Pure-action engines have no resource subsystem and return None.
        if let Some(mut driver) = self
            .engine
            .spawn_resource_rotation_fanout(None)
            .map_err(WorkerRuntimeError::ResourceReconciliationStartup)?
        {
            let reconciliation_shutdown = shutdown.clone();
            let handle = components.spawn(async move {
                let joined = tokio::select! {
                    result = driver.wait() => result,
                    () = reconciliation_shutdown.cancelled() => {
                        driver.abort();
                        driver.wait().await
                    },
                };
                match joined {
                    Ok(()) => Ok(Component::ResourceReconciliation),
                    Err(error)
                        if error.is_cancelled() && reconciliation_shutdown.is_cancelled() =>
                    {
                        Ok(Component::ResourceReconciliation)
                    },
                    Err(source) => Err((
                        Component::ResourceReconciliation,
                        WorkerRuntimeError::ComponentJoin {
                            component: Component::ResourceReconciliation.label(),
                            source,
                        },
                    )),
                }
            });
            labels.insert(handle.id(), Component::ResourceReconciliation);
        }

        // Relay shutdown before starting work so in-flight turns can release
        // their durable leases instead of leaving the next worker to await TTL.
        let engine_shutdown = self.engine.shutdown_token();
        let relay_shutdown = shutdown.clone();
        let handle = components.spawn(async move {
            relay_shutdown.cancelled().await;
            engine_shutdown.cancel();
            Ok(Component::EngineShutdownRelay)
        });
        labels.insert(handle.id(), Component::EngineShutdownRelay);

        let consumer_shutdown = shutdown.clone();
        let control_consumer = self.control_consumer;
        let handle = components.spawn(async move {
            control_consumer.run(consumer_shutdown).await;
            Ok(Component::ControlConsumer)
        });
        labels.insert(handle.id(), Component::ControlConsumer);

        let scanner_shutdown = shutdown.clone();
        let scanner_engine = Arc::clone(&self.engine);
        let scan_interval = self.timer_scan_interval;
        let handle = components.spawn(async move {
            // Run the initial timer sweep as a supervised sibling. A resumed
            // long action must not block control consumption or shutdown setup.
            let startup_sweep = tokio::select! {
                biased;
                () = scanner_shutdown.cancelled() => return Ok(Component::TimerScanner),
                result = scanner_engine.sweep_overdue_timers() => result,
            };
            match startup_sweep {
                Ok(redriven) => tracing::debug!(redriven, "startup timer recovery sweep completed"),
                Err(error) => tracing::error!(%error, "startup timer recovery sweep failed; periodic scanner will retry"),
            }
            // The child must also stop if this supervised parent is aborted.
            // A bare JoinHandle would detach it and retain the old engine.
            let scanner = tokio_util::task::AbortOnDropHandle::new(
                scanner_engine.spawn_timer_scanner(scan_interval, scanner_shutdown),
            );
            // Preserve the child failure for the common supervision loop.
            match scanner.await {
                Ok(()) => Ok(Component::TimerScanner),
                Err(source) => Err((
                    Component::TimerScanner,
                    WorkerRuntimeError::ComponentJoin {
                        component: Component::TimerScanner.label(),
                        source,
                    },
                )),
            }
        });
        labels.insert(handle.id(), Component::TimerScanner);

        if let Some((service, patience)) = self.carry_over {
            let owner = Arc::clone(&self.turn_recovery);
            let holder = format!("carry-over:{}", hex_id(&self.processor_id));
            let carry_over_shutdown = shutdown.clone();
            let handle = components.spawn(async move {
                carry_over::run(
                    service,
                    owner,
                    self.worker_flavor,
                    patience,
                    (holder, self.handoff_lease_ttl),
                    carry_over_shutdown,
                )
                .await;
                Ok(Component::ExecutionCarryOver)
            });
            labels.insert(handle.id(), Component::ExecutionCarryOver);
        }

        let recovery_engine = Arc::clone(&self.engine);
        let recovery_shutdown = shutdown.clone();
        let recovery_holder = format!("recovery:{}", hex_id(&self.processor_id));
        let handle = components.spawn(async move {
            recovery::run(
                recovery_engine,
                self.turn_recovery,
                self.worker_flavor,
                recovery_holder,
                self.handoff_lease_ttl,
                recovery_shutdown,
            )
            .await
            .map(|()| Component::AcceptedTurnRecovery)
            .map_err(|source| (Component::AcceptedTurnRecovery, source))
        });
        labels.insert(handle.id(), Component::AcceptedTurnRecovery);

        let resource_fanout = self.resource_fanout;
        let resource_fanout_shutdown = shutdown.clone();
        let handle = components.spawn(async move {
            resource_fanout
                .run(resource_fanout_shutdown)
                .await
                .map(|()| Component::ResourceFanout)
                .map_err(|source| {
                    (
                        Component::ResourceFanout,
                        WorkerRuntimeError::ResourceFanout(source),
                    )
                })
        });
        labels.insert(handle.id(), Component::ResourceFanout);

        let maintenance_engine = Arc::clone(&self.engine);
        let maintenance_shutdown = shutdown.clone();
        let handle = components.spawn(async move {
            resource_maintenance::run(maintenance_engine, maintenance_shutdown).await;
            Ok(Component::ResourceMaintenance)
        });
        labels.insert(handle.id(), Component::ResourceMaintenance);

        if let Some(publisher) = self.resource_status {
            let status_engine = Arc::clone(&self.engine);
            let status_shutdown = shutdown.clone();
            let handle = components.spawn(async move {
                publisher.run(status_engine, status_shutdown).await;
                Ok(Component::ResourceStatus)
            });
            labels.insert(handle.id(), Component::ResourceStatus);
        }

        if let Some(started) = started {
            let _ = started.send(());
        }
        tracing::info!("worker runtime admitted; supervised loops installed");
        let mut first_failure = None;
        while let Some(joined) = components.join_next().await {
            let failure = match joined {
                Ok(Ok(component)) if shutdown.is_cancelled() => {
                    tracing::debug!(component = component.label(), "worker component stopped");
                    None
                },
                Ok(Ok(component)) => Some((
                    component,
                    WorkerRuntimeError::ComponentStopped {
                        component: component.label(),
                    },
                )),
                // A task this runtime supervises failed inside itself.
                Ok(Err((component, source))) => Some((component, source)),
                // The supervised task itself panicked or was cancelled; the id
                // map says which one.
                Err(source) => {
                    let component = labels
                        .get(&source.id())
                        .copied()
                        .unwrap_or(Component::ControlConsumer);
                    Some((
                        component,
                        WorkerRuntimeError::ComponentJoin {
                            component: component.label(),
                            source,
                        },
                    ))
                },
            };
            if let Some((component, source)) = failure {
                tracing::error!(
                    component = component.label(),
                    error = %source,
                    "worker component ended abnormally; stopping the runtime"
                );
                if first_failure.is_none() {
                    first_failure = Some(source);
                }
                shutdown.cancel();
            }
        }
        // Every component has stopped, so no turn still holds a resource
        // guard: close resource instances before the process goes away
        // instead of dropping their connections mid-protocol.
        self.engine
            .shutdown_resources(RESOURCE_SHUTDOWN_BUDGET)
            .await;
        first_failure.map_or(Ok(()), Err)
    }

    /// Spawn the durable runtime components as a single Tokio task.
    ///
    /// Returns a [`JoinHandle`] that completes when `shutdown` is cancelled.
    /// Every component shares the same shutdown token so they stop together.
    /// The caller owns signal→[`CancellationToken`] wiring;
    /// this crate provides no `tokio::signal` integration so it composes into any
    /// shutdown strategy.
    pub fn spawn(self, shutdown: CancellationToken) -> JoinHandle<Result<(), WorkerRuntimeError>> {
        tracing::info!(
            processor = %hex_id(&self.processor_id),
            available_plugins = self.available_plugins_count,
            "worker runtime spawning"
        );
        tokio::spawn(async move { self.run(shutdown).await })
    }
}

/// Builder for [`WorkerRuntime`].
///
/// Obtained via [`WorkerRuntimeBuilder::from_wired_engine`].
#[must_use = "call .build() to produce a WorkerRuntime"]
pub struct WorkerRuntimeBuilder {
    engine: Arc<WorkflowEngine>,
    stores: ExecutionStores,
    /// Durable control queue the API writes accepted commands to. Required at
    /// `build` time — see [`WorkerBuildError::NoControlQueue`].
    control_queue: Option<Arc<dyn ControlQueue>>,
    /// Durable owner of the control-claim → execution-turn handoff. Required
    /// at `build` time — see [`WorkerBuildError::NoTurnHandoff`].
    turn_handoff: Option<Arc<dyn ExecutionTurnHandoff>>,
    turn_recovery: Option<Arc<dyn TurnRecovery>>,
    carry_over: Option<(Arc<ExecutionCarryOverService>, Duration)>,
    resource_fanout: Option<Arc<ResourceFanoutCoordinator>>,
    resource_status: Option<Arc<dyn ResourceStatusStore>>,
    processor_id: [u8; 16],
    handoff_lease_ttl: Option<Duration>,
    // Optional timer scanner override — None means DEFAULT_TIMER_SCAN_INTERVAL.
    timer_scan_interval: Option<Duration>,
    // Control-consumer overrides — None keeps the consumer's defaults.
    control_poll_interval: Option<Duration>,
    control_idle_poll_max: Option<Duration>,
    control_batch_size: Option<u32>,
    control_wakeup: Option<Arc<Notify>>,
}

impl WorkerRuntimeBuilder {
    /// Create a builder wired to a pre-built engine and its stores.
    ///
    /// ## Construction invariant
    ///
    /// `stores.execution` MUST be the same `Arc<dyn ExecutionStore>` the `engine`
    /// was wired with via `WorkflowEngine::with_execution_stores`. If they differ,
    /// the sink's idempotency read and the engine's internal lease CAS observe
    /// different rows, which breaks the idempotency contract. Passing the
    /// `ExecutionStores` bundle here makes that structurally difficult to get wrong:
    /// the same bundle that was passed to `with_execution_stores` provides the
    /// `execution` field the sink needs.
    ///
    /// Pass the **same `ExecutionStores` bundle** you handed to
    /// `WorkflowEngine::with_execution_stores` — do not construct a second bundle
    /// from a different store clone. The sink's idempotency read and the engine's
    /// lease CAS must observe the identical rows.
    ///
    /// The engine's exact runtime configuration supplies the advertised flavor.
    /// [`Self::build`] rejects an engine without that configuration.
    ///
    /// `processor_id` is a fixed 16-byte fence token recorded on claimed work.
    /// Supply the full 16 bytes — no truncation or padding
    /// is performed, so two distinct workers with different ids cannot collapse
    /// to the same token.
    ///
    /// [`build`]: Self::build
    pub fn from_wired_engine(
        engine: Arc<WorkflowEngine>,
        stores: ExecutionStores,
        processor_id: [u8; 16],
    ) -> Self {
        Self {
            engine,
            stores,
            control_queue: None,
            turn_handoff: None,
            turn_recovery: None,
            carry_over: None,
            resource_fanout: None,
            resource_status: None,
            processor_id,
            handoff_lease_ttl: None,
            timer_scan_interval: None,
            control_poll_interval: None,
            control_idle_poll_max: None,
            control_batch_size: None,
            control_wakeup: None,
        }
    }

    /// Wire the durable control queue this worker drains.
    ///
    /// MUST be the same backend the API enqueues accepted commands onto —
    /// pointing it at a different store leaves the run undriven while every
    /// component reports healthy.
    pub fn with_control_queue(mut self, control_queue: Arc<dyn ControlQueue>) -> Self {
        self.control_queue = Some(control_queue);
        self
    }

    /// Wire the durable owner of the control-claim → execution-turn handoff.
    ///
    /// MUST be constructed over the same backend as the control queue and the
    /// engine's execution store because acceptance is one transaction.
    pub fn with_turn_handoff(mut self, handoff: Arc<dyn ExecutionTurnHandoff>) -> Self {
        self.turn_handoff = Some(handoff);
        self
    }

    /// Wire worker-wide discovery and acceptance of abandoned durable turns.
    ///
    /// This capability spans tenants and must remain in the worker composition
    /// root rather than a tenant-facing request state.
    pub fn with_turn_recovery(mut self, recovery: Arc<dyn TurnRecovery>) -> Self {
        self.turn_recovery = Some(recovery);
        self
    }

    /// Take over executions of other builds that no worker of them is left for,
    /// if they can go on under this one. Without it they wait for a worker of
    /// their own build.
    ///
    /// `service` must use the frozen registry of this worker's engine, and the
    /// backend that the turn recovery lists executions from. An execution is
    /// left to the workers of its own build for `patience`, which has to be
    /// longer than the restart of a worker takes.
    pub fn with_execution_carry_over(
        mut self,
        service: Arc<ExecutionCarryOverService>,
        patience: Duration,
    ) -> Self {
        self.carry_over = Some((service, patience));
        self
    }

    /// Wire the engine-owned durable resource fanout coordinator.
    ///
    /// Its persistence roles and workflow-start service must use the same
    /// deployment backend and frozen registry as this worker's engine.
    pub fn with_resource_fanout(mut self, resource_fanout: Arc<ResourceFanoutCoordinator>) -> Self {
        self.resource_fanout = Some(resource_fanout);
        self
    }

    /// Publish this worker's stored-resource status into `store`, so the API
    /// process can report it. Without it the status endpoint cannot see
    /// resources activated here. Resource maintenance runs independently of
    /// this diagnostic store and continues when its reads or writes stall.
    ///
    /// Use the same backend the API reads status from.
    pub fn with_resource_status_store(mut self, store: Arc<dyn ResourceStatusStore>) -> Self {
        self.resource_status = Some(store);
        self
    }

    /// Override the lease TTL the handoff mints for each accepted turn
    /// (default: 30 s).
    pub fn with_handoff_lease_ttl(mut self, d: Duration) -> Self {
        self.handoff_lease_ttl = Some(d);
        self
    }

    /// Override the durable-timer scanner cadence (default:
    /// [`DEFAULT_TIMER_SCAN_INTERVAL`] = 30 s).
    ///
    /// Shorter intervals reduce recovery latency for stranded timers at the
    /// cost of more storage reads per unit time.
    pub fn with_timer_scan_interval(mut self, d: Duration) -> Self {
        self.timer_scan_interval = Some(d);
        self
    }

    /// Override the control consumer's poll interval after a claim that found
    /// work (default: [`nebula_engine::DEFAULT_POLL_INTERVAL`]).
    pub fn with_control_poll_interval(mut self, d: Duration) -> Self {
        self.control_poll_interval = Some(d);
        self
    }

    /// Override the ceiling an idle control consumer widens its poll delay
    /// to (default: [`nebula_engine::DEFAULT_IDLE_POLL_FACTOR`] poll
    /// intervals).
    pub fn with_control_idle_poll_max(mut self, d: Duration) -> Self {
        self.control_idle_poll_max = Some(d);
        self
    }

    /// Override how many control commands one claim takes, which is also the
    /// consumer's regular dispatch concurrency (default:
    /// [`nebula_engine::DEFAULT_BATCH_SIZE`]).
    pub fn with_control_batch_size(mut self, batch_size: u32) -> Self {
        self.control_batch_size = Some(batch_size);
        self
    }

    /// Claim control commands as soon as `wakeup` is notified rather than at
    /// the next poll. A hint only: the poll still finds a command whose hint
    /// was lost. The PostgreSQL deployment notifies it from
    /// `nebula_storage::postgres::PgControlQueueListener`.
    pub fn with_control_wakeup(mut self, wakeup: Arc<Notify>) -> Self {
        self.control_wakeup = Some(wakeup);
        self
    }

    /// Validate required fields and construct [`WorkerRuntime`].
    ///
    /// # Errors
    ///
    /// Returns [`WorkerBuildError::NoControlQueue`] when no control queue was
    /// wired, and [`WorkerBuildError::NoTurnHandoff`] when no turn handoff
    /// was wired. Returns [`WorkerBuildError::NoTurnRecovery`] when the
    /// worker-wide recovery capability is absent. Returns
    /// [`WorkerBuildError::NoResourceFanout`] when the durable resource
    /// coordinator is absent. Returns
    /// [`WorkerBuildError::MissingExactRuntime`] if the engine has no exact
    /// revision loader and frozen registry, and
    /// [`WorkerBuildError::ZeroControlPolling`] for a zero control poll
    /// interval or claim batch size.
    pub fn build(self) -> Result<WorkerRuntime, WorkerBuildError> {
        let control_queue = self.control_queue.ok_or(WorkerBuildError::NoControlQueue)?;
        let turn_handoff = self.turn_handoff.ok_or(WorkerBuildError::NoTurnHandoff)?;
        let turn_recovery = self.turn_recovery.ok_or(WorkerBuildError::NoTurnRecovery)?;
        let resource_fanout = self
            .resource_fanout
            .ok_or(WorkerBuildError::NoResourceFanout)?;
        let timer_scan_interval = self
            .timer_scan_interval
            .unwrap_or(DEFAULT_TIMER_SCAN_INTERVAL);
        if timer_scan_interval.is_zero() {
            return Err(WorkerBuildError::ZeroTimerScanInterval);
        }
        if self.control_poll_interval.is_some_and(|d| d.is_zero())
            || self.control_batch_size == Some(0)
        {
            return Err(WorkerBuildError::ZeroControlPolling);
        }

        let flavor = self
            .engine
            .worker_flavor_context()
            .ok_or(WorkerBuildError::MissingExactRuntime)?;
        let available_plugins_count = flavor.plugin_keys().len();
        let worker_flavor_revision = flavor.revision_id();

        // Control dispatch reads status through the same execution store the
        // engine commits against, so the consumer's idempotency check and the
        // engine's CAS observe one row.
        let control_consumer = ControlConsumer::for_flavor(
            control_queue,
            Arc::new(EngineControlDispatch::new(
                Arc::clone(&self.engine),
                Arc::clone(&self.stores.execution),
                Arc::clone(&turn_handoff),
                format!("control:{}", hex_id(&self.processor_id)),
                self.handoff_lease_ttl.unwrap_or(Duration::from_secs(30)),
            )),
            self.processor_id,
            worker_flavor_revision,
        );
        let control_consumer = match self.control_poll_interval {
            Some(d) => control_consumer.with_poll_interval(d),
            None => control_consumer,
        };
        let control_consumer = match self.control_idle_poll_max {
            Some(d) => control_consumer.with_idle_poll_max(d),
            None => control_consumer,
        };
        let control_consumer = match self.control_batch_size {
            Some(batch_size) => control_consumer.with_batch_size(batch_size),
            None => control_consumer,
        };
        let control_consumer = match self.control_wakeup {
            Some(wakeup) => control_consumer.with_wakeup(wakeup),
            None => control_consumer,
        };

        // The status identity carries a per-process incarnation: a restarted
        // process that reuses a configured processor id must not renew its
        // predecessor's heartbeat and bring that process's stale snapshots
        // back to life; they expire with the old heartbeat instead.
        let resource_status = self
            .resource_status
            .map(|store| {
                StatusWorkerId::new(format!(
                    "worker:{}:{}",
                    hex_id(&self.processor_id),
                    process_incarnation()
                ))
                .map(|worker| ResourceStatusPublisher::new(store, worker))
            })
            .transpose()
            .map_err(WorkerBuildError::InvalidStatusWorker)?;

        Ok(WorkerRuntime {
            engine: Arc::clone(&self.engine),
            turn_recovery,
            handoff_lease_ttl: self.handoff_lease_ttl.unwrap_or(Duration::from_secs(30)),
            worker_flavor: worker_flavor_revision,
            timer_scan_interval,
            control_consumer,
            carry_over: self.carry_over,
            resource_fanout,
            resource_status,
            processor_id: self.processor_id,
            available_plugins_count,
        })
    }
}

/// Identifies this process among processes sharing one processor id: the OS
/// process id and the start time, which a restart never repeats together.
fn process_incarnation() -> String {
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!("{:x}-{started:x}", std::process::id())
}

/// Hex-encode `processor_id` bytes for structured log fields.
fn hex_id(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}
