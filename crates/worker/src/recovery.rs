//! Bounded discovery of accepted turns that nobody drives: the runtime owner of
//! an execution disappeared, or a paused execution is due for its next turn.

use std::{
    collections::{HashSet, VecDeque},
    num::NonZeroUsize,
    sync::Arc,
    time::Duration,
};

use nebula_core::WorkerFlavorRevisionId;
use nebula_engine::{EngineError, RecoveryTurnOutcome, RecoveryTurnRequest, WorkflowEngine};
use nebula_storage_port::store::TurnRecovery;
use tokio::{task::JoinSet, time::Instant};
use tokio_util::sync::CancellationToken;

use crate::WorkerRuntimeError;

const PAGE_SIZE: u32 = 32;
const SCAN_INTERVAL: Duration = Duration::from_secs(1);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
const MAX_DISCOVERY_FAILURES: u32 = 5;

/// Who takes the turns over, and for how long at a time.
pub(crate) struct Takeover {
    pub(crate) holder: String,
    pub(crate) lease_ttl: Duration,
    /// Turns driven at once. A turn holds its place until it ends, so fewer
    /// than the control consumer dispatches would let a few long ones keep the
    /// others waiting, and more would exceed what the operator allows.
    pub(crate) max_active: NonZeroUsize,
}

/// Drive the turns that discovery finds until `shutdown`.
///
/// # Errors
///
/// Discovery that keeps failing, or a turn that panicked. The runtime cannot go
/// on without this loop, so `shutdown` is cancelled then: the other turns end
/// in order and give their leases back.
pub(crate) async fn run(
    engine: Arc<WorkflowEngine>,
    owner: Arc<dyn TurnRecovery>,
    flavor: WorkerFlavorRevisionId,
    takeover: Takeover,
    shutdown: CancellationToken,
) -> Result<(), WorkerRuntimeError> {
    let mut active = JoinSet::new();
    let discovered = discover(&mut active, engine, owner, flavor, takeover, &shutdown).await;
    if discovered.is_err() {
        shutdown.cancel();
    }
    discovered.and(drain(active).await)
}

async fn discover(
    active: &mut JoinSet<String>,
    engine: Arc<WorkflowEngine>,
    owner: Arc<dyn TurnRecovery>,
    flavor: WorkerFlavorRevisionId,
    takeover: Takeover,
    shutdown: &CancellationToken,
) -> Result<(), WorkerRuntimeError> {
    let Takeover {
        holder,
        lease_ttl,
        max_active,
    } = takeover;
    let holder: Arc<str> = holder.into();
    let mut active_ids = HashSet::new();
    let mut pending = VecDeque::new();
    let mut cursor: Option<String> = None;
    let mut next_scan = Instant::now();
    let mut failures = 0u32;
    loop {
        if shutdown.is_cancelled() {
            return Ok(());
        }
        // Discovery can advance through many empty pages. Reap children before
        // fetching another page so cursor progress cannot hide a failed task
        // or keep a completed execution occupying a recovery slot.
        while let Some(joined) = active.try_join_next() {
            active_ids.remove(&joined.map_err(recovery_task_failure)?);
        }
        while active.len() < max_active.get() {
            let Some(turn): Option<nebula_storage_port::store::RecoverableTurn> =
                pending.pop_front()
            else {
                break;
            };
            let Ok(execution_id) = turn.execution_id().parse::<nebula_core::ExecutionId>() else {
                tracing::error!("recovery discovery returned an invalid execution identity");
                continue;
            };
            if !active_ids.insert(turn.execution_id().to_owned()) {
                continue;
            }
            let engine = Arc::clone(&engine);
            let owner = Arc::clone(&owner);
            let holder = Arc::clone(&holder);
            active.spawn(async move {
                let outcome = engine.resume_recoverable_turn(
                    turn.scope(),
                    execution_id,
                    RecoveryTurnRequest {
                        handoff: owner.as_ref(),
                        holder: holder.as_ref(),
                        lease_ttl,
                        accepted_fencing_generation: turn.accepted_fencing_generation(),
                    },
                ).await;
                match outcome {
                    RecoveryTurnOutcome::NotReady | RecoveryTurnOutcome::CandidateSuperseded => {},
                    // Every worker of the build finds the same due executions.
                    RecoveryTurnOutcome::NotAccepted(
                        EngineError::Leased { .. } | EngineError::RecoveryVersionConflict { .. },
                    ) => {
                        tracing::debug!(%execution_id, "another worker took the turn first");
                    },
                    RecoveryTurnOutcome::NotAccepted(error) => {
                        tracing::warn!(%execution_id, %error, "recovery preflight did not acquire ownership");
                    },
                    RecoveryTurnOutcome::AcceptanceUnknown(error) => {
                        tracing::warn!(%execution_id, %error, "recovery ownership acknowledgement unknown");
                    },
                    RecoveryTurnOutcome::Accepted(Ok(_)) => {
                        tracing::debug!(%execution_id, "accepted execution recovery completed its turn");
                    },
                    RecoveryTurnOutcome::Accepted(Err(error)) => {
                        tracing::warn!(%execution_id, %error, "accepted execution recovery stopped before completion");
                    },
                }
                turn.execution_id().to_owned()
            });
        }
        if pending.is_empty() && Instant::now() >= next_scan {
            let page = tokio::select! {
                biased;
                () = shutdown.cancelled() => return Ok(()),
                page = owner.list_recoverable_turns(flavor, cursor.as_deref(), PAGE_SIZE) => page,
            };
            match page {
                Ok(page) => {
                    let advances = page.next_cursor().is_none_or(|next| {
                        !next.is_empty()
                            && next.len() <= 128
                            && cursor
                                .as_ref()
                                .is_none_or(|previous| next > previous.as_str())
                    });
                    if page.turns().len() > PAGE_SIZE as usize || !advances {
                        tracing::error!("recovery discovery returned an invalid bounded page");
                        cursor = None;
                        next_scan = Instant::now() + SCAN_INTERVAL;
                        continue;
                    }
                    failures = 0;
                    let (turns, next_cursor) = page.into_parts();
                    cursor = next_cursor;
                    retain_inactive_candidates(&mut pending, &active_ids, turns);
                    next_scan = if cursor.is_none() {
                        Instant::now() + SCAN_INTERVAL
                    } else {
                        Instant::now()
                    };
                    // Even empty pages of live owners must advance. Yield so a
                    // large reference population cannot monopolize an in-memory runner.
                    tokio::task::yield_now().await;
                    continue;
                },
                Err(error) => {
                    failures = failures.saturating_add(1);
                    if failures >= MAX_DISCOVERY_FAILURES {
                        tracing::error!(
                            attempts = failures,
                            %error,
                            "accepted-turn discovery exhausted its retry budget"
                        );
                        return Err(WorkerRuntimeError::AcceptedTurnRecovery {
                            attempts: failures,
                            source: error,
                        });
                    }
                    next_scan = Instant::now() + Duration::from_secs(1u64 << failures);
                    tracing::warn!(
                        attempt = failures,
                        maximum_attempts = MAX_DISCOVERY_FAILURES,
                        %error,
                        "accepted-turn discovery failed; retrying with bounded backoff"
                    );
                },
            }
        }
        tokio::select! {
            biased;
            () = shutdown.cancelled() => return Ok(()),
            joined = active.join_next(), if !active.is_empty() => {
                if let Some(joined) = joined {
                    active_ids.remove(&joined.map_err(recovery_task_failure)?);
                }
            },
            () = tokio::time::sleep_until(next_scan), if pending.is_empty() => {},
        }
    }
}

/// Let the turns end. The engine ends them itself once it shuts down, within
/// its own, shorter grace.
async fn drain(mut active: JoinSet<String>) -> Result<(), WorkerRuntimeError> {
    if let Ok(result) = tokio::time::timeout(SHUTDOWN_GRACE, async {
        while let Some(joined) = active.join_next().await {
            joined.map_err(recovery_task_failure)?;
        }
        Ok::<(), WorkerRuntimeError>(())
    })
    .await
    {
        return result;
    }
    active.abort_all();
    while let Some(joined) = active.join_next().await {
        if let Err(error) = joined
            && !error.is_cancelled()
        {
            return Err(recovery_task_failure(error));
        }
    }
    Ok(())
}

fn recovery_task_failure(source: tokio::task::JoinError) -> WorkerRuntimeError {
    WorkerRuntimeError::ComponentJoin {
        component: "accepted-turn-recovery-task",
        source,
    }
}

fn retain_inactive_candidates(
    pending: &mut VecDeque<nebula_storage_port::store::RecoverableTurn>,
    active_ids: &HashSet<String>,
    discovered: Vec<nebula_storage_port::store::RecoverableTurn>,
) {
    let mut retained_ids = HashSet::with_capacity(discovered.len());
    pending.extend(discovered.into_iter().filter(|turn| {
        !active_ids.contains(turn.execution_id())
            && retained_ids.insert(turn.execution_id().to_owned())
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use nebula_storage_port::{Scope, store::RecoverableTurn};

    fn candidate(execution_id: &str) -> RecoverableTurn {
        RecoverableTurn::new(
            Scope::new("workspace", "organization"),
            execution_id.to_owned(),
            1,
        )
    }

    #[test]
    fn active_page_prefix_cannot_starve_later_recovery_candidates() {
        let active_ids = ["active-a", "active-b", "active-c"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut pending = VecDeque::new();

        retain_inactive_candidates(
            &mut pending,
            &active_ids,
            vec![
                candidate("active-a"),
                candidate("active-b"),
                candidate("active-c"),
                candidate("waiting-a"),
                candidate("waiting-b"),
            ],
        );

        assert_eq!(
            pending
                .into_iter()
                .map(|turn| turn.execution_id().to_owned())
                .collect::<Vec<_>>(),
            ["waiting-a", "waiting-b"]
        );
    }
}
