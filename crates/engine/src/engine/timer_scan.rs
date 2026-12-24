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
//! (`next_wake_at`, projected on every commit) is due, re-checks that a
//! `Waiting` node's persisted `next_attempt_at` is overdue, and re-drives each through
//! [`WorkflowEngine::resume_execution`] — the same path a fresh runner takes,
//! which re-seeds the `wait_heap` from the persisted deadline and fires the
//! overdue wake in the frontier's Phase 0b.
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

use std::sync::Arc;
use std::time::Duration;

use nebula_execution::ExecutionState;
use nebula_storage_port::dto::{DueTimer, DueTimerCursor};
use tokio::task::JoinHandle;

use super::*;

/// Default cadence of the durable-timer wake scanner sweep.
pub const DEFAULT_TIMER_SCAN_INTERVAL: Duration = Duration::from_secs(30);

/// Due executions read per listing call; a sweep pages until a short page.
const TIMER_SCAN_PAGE: u32 = 256;

impl WorkflowEngine {
    /// Re-drive every `Running` execution across ALL tenant scopes that has an
    /// overdue parked timer but no live owner, firing the wake the crashed runner
    /// would have fired, and cancel every listed execution with no overdue timer
    /// whose cancel was recorded while another runner held its lease.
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
        let Some(stores) = self.stores.clone() else {
            // No durable store wired (library mode) — nothing to scan.
            return Ok(0);
        };
        let now = self.clock.now();
        let flavor = self.worker_flavor_context().map(|it| it.revision_id());
        let mut redriven = 0usize;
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
                let has_overdue_timer = state.node_states.values().any(|ns| {
                    ns.state == NodeState::Waiting
                        && ns.next_attempt_at.is_some_and(|when| when <= now)
                });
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
                let redrive = if cancel_due {
                    self.cancel_dangling_nodes(&record.scope, execution_id)
                        .await
                        .map(drop)
                } else {
                    self.resume_execution(&record.scope, execution_id)
                        .await
                        .map(drop)
                };
                match redrive {
                    Ok(()) => {
                        redriven += 1;
                        tracing::debug!(
                            target = "engine::timer_scan",
                            %execution_id,
                            cancel = cancel_due,
                            "re-drove a no-live-owner execution: overdue timer wake or recorded cancel"
                        );
                    },
                    // Live owner holds the lease — it fires the wake in-process,
                    // and its heartbeat observes a recorded cancel.
                    Err(EngineError::Leased { .. }) => {},
                    Err(e) => {
                        tracing::warn!(
                            target = "engine::timer_scan",
                            %execution_id,
                            error = %e,
                            cancel = cancel_due,
                            "re-drive of a due execution failed; will retry next sweep"
                        );
                    },
                }
            }
            if last_page {
                break;
            }
        }
        Ok(redriven)
    }

    /// Spawn the durable-timer wake scanner as a background task.
    ///
    /// Ticks every `interval`, calling [`sweep_overdue_timers`](Self::sweep_overdue_timers)
    /// across ALL tenant scopes, until `shutdown` is cancelled. Mirrors the
    /// control-queue reclaim sweep's plain-task model (a missed tick is delayed,
    /// not bursted). The composition root owns the cadence;
    /// [`DEFAULT_TIMER_SCAN_INTERVAL`] is a sane default.
    #[must_use = "the returned JoinHandle owns the scanner task; dropping it detaches the loop"]
    pub fn spawn_timer_scanner(
        self: Arc<Self>,
        interval: Duration,
        shutdown: CancellationToken,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip the immediate first tick: nothing is overdue the instant we
            // start, and a freshly-restarted process should let live runners
            // re-seed before sweeping.
            let _ = ticker.tick().await;
            loop {
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => {
                        tracing::info!(
                            target = "engine::timer_scan",
                            "durable-timer scanner shutting down"
                        );
                        return;
                    }
                    _ = ticker.tick() => {
                        let sweep = tokio::select! {
                            biased;
                            () = shutdown.cancelled() => {
                                tracing::info!(
                                    target = "engine::timer_scan",
                                    "durable-timer scanner shutting down"
                                );
                                return;
                            }
                            result = self.sweep_overdue_timers() => result,
                        };
                        match sweep {
                            Ok(n) if n > 0 => tracing::info!(
                                target = "engine::timer_scan",
                                redriven = n,
                                "durable-timer scanner re-drove overdue wakes"
                            ),
                            Ok(_) => {},
                            Err(e) => tracing::warn!(
                                target = "engine::timer_scan",
                                error = %e,
                                "durable-timer sweep failed; will retry next tick"
                            ),
                        }
                    }
                }
            }
        })
    }
}
