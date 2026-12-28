//! Durable-timer wake scanner — the cross-execution liveness safety net for
//! parked timer waits (ADR-0099 pre-1.0 durability requirement).
//!
//! A timer-`Waiting` node fires in-process while its owning runner is alive (the
//! frontier loop blocks in `select!` on the wake deadline). If that runner
//! **crashes**, nothing re-drives the timer: a re-delivered `Start` no-ops on
//! the `Running` status ([`control_dispatch`](crate::control_dispatch)), and
//! `Resume` recovery only arms *signal* waits — so the overdue timer is
//! stranded until this scanner picks it up. The durable-timer guarantee is
//! otherwise *conditional on the parking runner surviving until the deadline*,
//! which is not durable.
//!
//! The sweep pages through executions whose indexed earliest timer
//! (`next_wake_at`, projected on every commit) is due, re-checks the timers of
//! the persisted state, and re-drives each through
//! `WorkflowEngine::resume_due_execution` — the same path a fresh runner takes,
//! which re-seeds the heaps from the persisted deadlines and fires the overdue
//! wake in the frontier's Phase 0b.
//!
//! In a worker the **recovery of accepted turns** finds the same executions
//! within a second and starts the next turn of a paused one. There this scanner
//! is the safety net for executions without an accepted turn, and the only one
//! that applies recorded cancels.
//!
//! The **execution lease is the liveness oracle** (canon: `acquire_lease` is
//! the sole liveness authority — no second liveness store): a live owner still
//! holds the lease, so `resume_execution` returns [`EngineError::Leased`] and
//! the scanner skips (no double-drive); a crashed owner's lease has expired, so
//! `resume_execution` acquires it and drives the wake. The scanner therefore
//! adds no new persisted state and no new claim protocol — it only re-invokes,
//! under the existing lease discipline, the wake path that already works.
//!
//! The sweep is also how a **recorded cancel** reaches a parked execution. A
//! `Cancel` drained while another runner holds the lease is recorded on the row
//! (`ExecutionStore::request_cancel`), which also makes the row due at once.
//! A live holder reads the request from its heartbeat; a dead one never does,
//! and nothing else acquires a parked execution before its own timer, so a row
//! that is due with no overdue timer but a recorded cancel is cancelled here
//! through `cancel_dangling_nodes` once its lease is free.
//!
//! An execution that belongs to **another build** is left alone, except for its
//! recorded cancel: the timer of such a row fires on a worker of its own build,
//! or here once the execution was carried over
//! ([`ExecutionCarryOverService`](crate::ExecutionCarryOverService)).

use std::collections::{HashMap, VecDeque};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use nebula_execution::ExecutionState;
use nebula_storage_port::dto::{DueTimer, DueTimerCursor};
use tokio::task::{Id as TaskId, JoinHandle};

use super::*;

/// Default cadence of the durable-timer wake scanner sweep.
pub const DEFAULT_TIMER_SCAN_INTERVAL: Duration = Duration::from_secs(30);

/// Due executions read per listing call; a sweep pages until a short page.
const TIMER_SCAN_PAGE: u32 = 256;

/// How long the drives of a scanner get to end their turns at shutdown. The
/// engine ends them itself within its own, shorter grace.
const SCANNER_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// An execution that the sweep has something to do for.
#[derive(Debug, Clone)]
struct DueExecution {
    scope: Scope,
    execution_id: ExecutionId,
    /// A recorded cancel to apply, instead of a timer to fire.
    is_cancel: bool,
}

/// The turns that a scanner runs, and the due executions that wait for a place.
struct ScannerDrives {
    max_running: usize,
    running: JoinSet<bool>,
    executions: HashMap<TaskId, ExecutionId>,
    waiting: VecDeque<DueExecution>,
}

impl ScannerDrives {
    fn new(max_running: NonZeroUsize) -> Self {
        Self {
            max_running: max_running.get(),
            running: JoinSet::new(),
            executions: HashMap::new(),
            waiting: VecDeque::new(),
        }
    }

    /// Start turns until all places are taken. An execution that somebody else
    /// owns, or that fails at once, gives its place to the next one.
    fn fill(&mut self, engine: &Arc<WorkflowEngine>) {
        while self.running.len() < self.max_running {
            let Some(due) = self.waiting.pop_front() else {
                return;
            };
            let execution_id = due.execution_id;
            if self.executions.values().any(|id| *id == execution_id) {
                // Still busy with the timer of an earlier sweep.
                continue;
            }
            let engine = Arc::clone(engine);
            let task = self
                .running
                .spawn(async move { engine.redrive(&due).await });
            self.executions.insert(task.id(), execution_id);
        }
    }

    /// Wait for the end of one turn. `None` if none runs. A panic in a turn
    /// ends only that one.
    async fn next_ended(&mut self) -> Option<()> {
        match self.running.join_next_with_id().await? {
            Ok((id, _)) => {
                self.executions.remove(&id);
            },
            Err(e) => {
                let execution_id = self.executions.remove(&e.id());
                tracing::error!(
                    target = "engine::timer_scan",
                    ?execution_id,
                    error = %e,
                    "the drive of a due execution did not end; will retry next sweep"
                );
            },
        }
        Some(())
    }
}

impl WorkflowEngine {
    /// Re-drive every execution across ALL tenant scopes that has an overdue
    /// timer but no live owner, firing the wake that nobody has fired, and
    /// cancel every listed execution with no overdue timer whose cancel was
    /// recorded while another runner held its lease.
    ///
    /// The execution lease is the dead-vs-live oracle: a live owner holds it
    /// (`resume_execution` → [`EngineError::Leased`] → skipped, no double-drive);
    /// a crashed owner's lease has expired (acquired → wake driven). Per-node
    /// signal-only waits (`next_attempt_at == None`) are never touched — they
    /// are not timers. A signal wait parked *with* a timeout (`wait_wake ==
    /// Timeout`) whose deadline is overdue is correctly fired down its timeout
    /// (fail) branch, exactly as a live runner would.
    ///
    /// Each row is re-driven under its OWN persisted scope so multi-tenant
    /// workers need no per-scope wiring — a single sweep covers all tenants.
    /// The rows are driven one after another, each until its turn ends.
    ///
    /// Returns the number of executions re-driven or cancelled. Per-execution
    /// errors are logged and never abort the sweep.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::PlanningFailed`] only if a `list_due_timers`
    /// storage call fails; individual execution failures are absorbed so one
    /// bad row cannot wedge the sweep.
    pub async fn sweep_overdue_timers(&self) -> Result<usize, EngineError> {
        let mut redriven = 0usize;
        for due in self.due_executions().await? {
            if self.redrive(&due).await {
                redriven += 1;
            }
        }
        Ok(redriven)
    }

    /// Every execution that has something to do now, as far as its stored row
    /// says. The lease decides later whether somebody already does it.
    async fn due_executions(&self) -> Result<Vec<DueExecution>, EngineError> {
        let Some(stores) = self.stores.clone() else {
            // No durable store wired (library mode) — nothing to scan.
            return Ok(Vec::new());
        };
        let now = self.clock.now();
        let flavor = self.worker_flavor_context().map(|it| it.revision_id());
        let mut found = Vec::new();
        let mut after: Option<DueTimerCursor> = None;
        loop {
            let page = stores
                .execution
                .list_due_timers(now, after.as_ref(), TIMER_SCAN_PAGE)
                .await
                .map_err(|e| {
                    EngineError::PlanningFailed(format!("timer-scan list_due_timers: {e}"))
                })?;
            let last_page = page.len() < TIMER_SCAN_PAGE as usize;
            after = page.last().map(DueTimer::cursor);
            for due in page {
                let record = due.record;
                // `from_str` (not `from_value`): `ExecutionState` carries a borrowing
                // field that `serde_json::from_value` cannot deserialize from an owned
                // `Value`, so round-trip through the string form (the same convention
                // the engine's own state-load path uses).
                let state = match serde_json::from_str::<ExecutionState>(&record.state.to_string())
                {
                    Ok(state) => state,
                    Err(e) => {
                        // The decode error's own `Display` is deliberately NOT
                        // logged: `serde_json` renders the offending value quoted
                        // and uncapped ("invalid type: string \"…\", expected …"),
                        // and on a row written before the typed failure envelope
                        // that value IS the pre-envelope provider error text.
                        // Interpolating it would re-publish, into a log line,
                        // exactly the text the durable record shape removed. Name
                        // the row and the reason instead, so an operator can still
                        // tell why an overdue execution stopped being re-driven;
                        // `reason` carries the same value-free failure kind and
                        // parser position as a separate field.
                        tracing::warn!(
                            target = "engine::timer_scan",
                            execution_id = %record.id,
                            reason = %nebula_error::decode::value_free_decode_summary(&e),
                            "stored state does not decode as this build's execution-state shape; skipping"
                        );
                        continue;
                    },
                };
                let has_overdue_timer = listing::is_due(&state, now);
                // Only a worker of the build that the execution belongs to can
                // fire its timer. Every build can cancel it.
                let is_of_another_build =
                    flavor.is_some_and(|id| state.worker_flavor_revision_id != Some(id));
                let timer_due = has_overdue_timer && !is_of_another_build;
                // Without a timer to fire the row is listed for a recorded
                // cancel (`request_cancel` makes a live row due at once).
                let cancel_due = !timer_due
                    && match stores
                        .execution
                        .cancel_requested(&record.scope, &record.id)
                        .await
                    {
                        Ok(requested) => requested,
                        Err(e) => {
                            tracing::warn!(
                                target = "engine::timer_scan",
                                execution_id = %record.id,
                                error = %e,
                                "could not read the recorded cancel request; will retry next sweep"
                            );
                            false
                        },
                    };
                if !timer_due && !cancel_due {
                    continue;
                }
                let Ok(execution_id) = record.id.parse::<ExecutionId>() else {
                    tracing::warn!(
                        target = "engine::timer_scan",
                        execution_id = %record.id,
                        "unparseable execution id in running set; skipping"
                    );
                    continue;
                };
                found.push(DueExecution {
                    scope: record.scope,
                    execution_id,
                    is_cancel: cancel_due,
                });
            }
            if last_page {
                break;
            }
        }
        Ok(found)
    }

    /// Fire the overdue timer of `due`, or apply its recorded cancel. `false`
    /// if somebody else owns the execution or it failed.
    async fn redrive(&self, due: &DueExecution) -> bool {
        let DueExecution {
            scope,
            execution_id,
            is_cancel,
        } = due;
        let outcome = if *is_cancel {
            self.cancel_dangling_nodes(scope, *execution_id)
                .await
                .map(drop)
        } else {
            self.resume_due_execution(scope, *execution_id)
                .await
                .map(drop)
        };
        match outcome {
            Ok(()) => {
                tracing::debug!(
                    target = "engine::timer_scan",
                    %execution_id,
                    cancel = is_cancel,
                    "re-drove a no-live-owner execution: overdue timer wake or recorded cancel"
                );
                true
            },
            // Live owner holds the lease — it fires the wake in-process,
            // and its heartbeat observes a recorded cancel. Or somebody drove
            // the execution since it was listed.
            Err(EngineError::Leased { .. }) => false,
            Err(e) => {
                tracing::warn!(
                    target = "engine::timer_scan",
                    %execution_id,
                    error = %e,
                    cancel = is_cancel,
                    "re-drive of a due execution failed; will retry next sweep"
                );
                false
            },
        }
    }

    /// Spawn the durable-timer wake scanner as a background task.
    ///
    /// Sweeps at once and then every `interval`, across ALL tenant scopes, until
    /// `shutdown` is cancelled. Mirrors the control-queue reclaim sweep's
    /// plain-task model (a missed tick is delayed, not bursted). The
    /// composition root owns the cadence; [`DEFAULT_TIMER_SCAN_INTERVAL`] is a
    /// sane default.
    ///
    /// Recorded cancels are applied as they are found. The turns of due
    /// executions run beside each other, at most `max_turns` at a time, and
    /// beside the later sweeps. So one that takes hours holds up neither the
    /// timers nor the cancels of others.
    #[must_use = "the returned JoinHandle owns the scanner task; dropping it detaches the loop"]
    pub fn spawn_timer_scanner(
        self: Arc<Self>,
        interval: Duration,
        max_turns: NonZeroUsize,
        shutdown: CancellationToken,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut drives = ScannerDrives::new(max_turns);
            loop {
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => break,
                    Some(()) = drives.next_ended() => {}
                    _ = ticker.tick() => {
                        let sweep = tokio::select! {
                            biased;
                            () = shutdown.cancelled() => break,
                            sweep = self.apply_cancels() => sweep,
                        };
                        match sweep {
                            Ok(due) => drives.waiting = due,
                            Err(e) => tracing::warn!(
                                target = "engine::timer_scan",
                                error = %e,
                                "durable-timer sweep failed; will retry next tick"
                            ),
                        }
                    }
                }
                drives.fill(&self);
            }
            // The engine ends the turns itself once it shuts down. A turn that
            // is dropped would keep its lease until it runs out.
            let _ = tokio::time::timeout(SCANNER_SHUTDOWN_GRACE, async {
                while drives.next_ended().await.is_some() {}
            })
            .await;
            tracing::info!(
                target = "engine::timer_scan",
                "durable-timer scanner shut down"
            );
        })
    }

    /// One sweep of the scanner: apply the recorded cancels, and return the
    /// other due executions.
    async fn apply_cancels(&self) -> Result<VecDeque<DueExecution>, EngineError> {
        let mut timers = VecDeque::new();
        for due in self.due_executions().await? {
            if due.is_cancel {
                self.redrive(&due).await;
            } else {
                timers.push_back(due);
            }
        }
        Ok(timers)
    }
}
