//! Listing projection of an execution snapshot.
//!
//! Every `TransitionBatch` carries the snapshot together with this
//! projection, so storage can filter and order history without parsing the
//! opaque state. The projection is computed from the very `ExecutionState`
//! being serialized, so the two cannot disagree.

use chrono::{DateTime, Utc};
use nebula_execution::{ExecutionState, ExecutionStatus};
use nebula_storage_port::{ExecutionListing, ExecutionListingStatus};
use nebula_workflow::NodeState;

/// Project `state` onto its queryable listing — what every snapshot write
/// (engine commits and test fixtures alike) hands storage alongside the state.
pub fn execution_listing(state: &ExecutionState) -> ExecutionListing {
    ExecutionListing::new(
        listing_status(state.status),
        state.started_at,
        state.completed_at,
    )
    .with_next_wake_at(next_wake_at(state))
}

/// When the next turn of an execution that only waits has to start: at the
/// earliest timer of its nodes, or when its limit of time runs out. Everything
/// that looks for due executions, in storage or in a decoded state, goes by
/// this instant. `None` if only a signal goes on with it, or if it is over.
pub(crate) fn next_wake_at(state: &ExecutionState) -> Option<DateTime<Utc>> {
    if state.status.is_terminal() {
        return None;
    }
    let limit = state.budget.as_ref().and_then(|budget| {
        let max_duration = chrono::Duration::from_std(budget.max_duration?).ok()?;
        state.started_at?.checked_add_signed(max_duration)
    });
    node_timers(state).chain(limit).min()
}

/// The end of each wait, and the next attempt of each node that failed.
pub(super) fn node_timers(state: &ExecutionState) -> impl Iterator<Item = DateTime<Utc>> + '_ {
    state
        .node_states
        .values()
        .filter(|node| matches!(node.state, NodeState::Waiting | NodeState::WaitingRetry))
        .filter_map(|node| node.next_attempt_at)
}

/// Whether an execution that only waits has something to do at `now`.
pub(super) fn is_due(state: &ExecutionState, now: DateTime<Utc>) -> bool {
    next_wake_at(state).is_some_and(|wake| wake <= now)
}

/// Exhaustive by design: a new execution status must be mapped here before
/// it can reach storage.
const fn listing_status(status: ExecutionStatus) -> ExecutionListingStatus {
    match status {
        ExecutionStatus::Created => ExecutionListingStatus::Created,
        ExecutionStatus::Running => ExecutionListingStatus::Running,
        ExecutionStatus::Paused => ExecutionListingStatus::Paused,
        ExecutionStatus::Cancelling => ExecutionListingStatus::Cancelling,
        ExecutionStatus::Completed => ExecutionListingStatus::Completed,
        ExecutionStatus::Failed => ExecutionListingStatus::Failed,
        ExecutionStatus::Cancelled => ExecutionListingStatus::Cancelled,
        ExecutionStatus::TimedOut => ExecutionListingStatus::TimedOut,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [ExecutionStatus; 8] = [
        ExecutionStatus::Created,
        ExecutionStatus::Running,
        ExecutionStatus::Paused,
        ExecutionStatus::Cancelling,
        ExecutionStatus::Completed,
        ExecutionStatus::Failed,
        ExecutionStatus::Cancelled,
        ExecutionStatus::TimedOut,
    ];

    /// The stored listing name is the execution status's own serde name, so
    /// the migration backfill (which reads `state.status`) and live commits
    /// write the same value.
    #[test]
    fn listing_status_names_match_execution_serde_names() {
        for status in ALL {
            let serde_name = serde_json::to_value(status).expect("status serializes");
            assert_eq!(
                serde_name,
                serde_json::json!(listing_status(status).as_str())
            );
            assert_eq!(status.is_terminal(), listing_status(status).is_terminal());
        }
    }

    #[test]
    fn the_next_wake_is_the_earliest_thing_to_do() {
        use nebula_core::{ExecutionId, NodeKey, id::WorkflowId, node_key};
        use nebula_execution::context::ExecutionBudget;
        use std::time::Duration;

        let nodes = [node_key!("a"), node_key!("b"), node_key!("c")];
        let mut state = ExecutionState::new(ExecutionId::new(), WorkflowId::new(), &nodes);
        let start = Utc::now();
        let after = |minutes| Some(start + chrono::Duration::minutes(minutes));
        assert_eq!(next_wake_at(&state), None, "nothing has a time");

        let set = |state: &mut ExecutionState, key: &NodeKey, to, at| {
            let node = state.node_states.get_mut(key).expect("a node of the state");
            node.state = to;
            node.next_attempt_at = at;
        };
        set(&mut state, &nodes[0], NodeState::Waiting, after(30));
        set(&mut state, &nodes[1], NodeState::WaitingRetry, after(20));
        set(&mut state, &nodes[2], NodeState::Waiting, None);
        assert_eq!(next_wake_at(&state), after(20), "a retry is a timer too");

        // The instant of an attempt that runs is over.
        set(&mut state, &nodes[1], NodeState::Running, after(20));
        assert_eq!(next_wake_at(&state), after(30));

        state.started_at = Some(start);
        for (limit, expected) in [(10, after(10)), (40, after(30))] {
            state.budget =
                Some(ExecutionBudget::default().with_max_duration(Duration::from_mins(limit)));
            assert_eq!(next_wake_at(&state), expected, "limit of {limit} minutes");
        }

        for status in ALL.into_iter().filter(ExecutionStatus::is_terminal) {
            state.status = status;
            assert_eq!(next_wake_at(&state), None, "{status:?} is over");
        }
    }
}
