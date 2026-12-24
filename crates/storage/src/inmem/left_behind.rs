//! Executions that another build left behind.
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;

use nebula_storage_port::{
    ExecutionListingStatus, MicrosInstant, StorageError, TransitionBatch,
    store::LeftBehindExecution,
};

use super::execution::{Row, SharedState, State};
use crate::left_behind::{check_limit, first_message_id_at};

#[tracing::instrument(name = "left_behind.list", skip_all,
    fields(backend = "in_memory", limit, found = tracing::field::Empty))]
pub(super) fn list(
    inner: &SharedState,
    flavor: nebula_core::WorkerFlavorRevisionId,
    due_before: DateTime<Utc>,
    after: Option<&str>,
    limit: u32,
) -> Result<Vec<LeftBehindExecution>, StorageError> {
    check_limit(limit)?;
    let limit = usize::try_from(limit)
        .map_err(|_| StorageError::Internal("left-behind limit is invalid".into()))?;
    let state = inner.lock();
    let first_id = first_message_id_at(due_before);
    let before = MicrosInstant::floor(due_before);
    // Whether something is due for the execution, or its turn was given up.
    let mut due: BTreeMap<&str, bool> = state
        .queue
        .values()
        .filter(|queued| {
            queued.status == "Pending"
                && queued.msg.id < first_id
                && !queued.msg.command.is_interrupt()
        })
        .map(|queued| (queued.msg.execution_id.as_str(), true))
        .collect();
    let was_given_up = |id: &str, row: &Row| {
        matches!(
            row.listing.status(),
            ExecutionListingStatus::Created | ExecutionListingStatus::Running
        ) && row.updated_at < before
            && state.accepted_turns.contains_key(id)
    };
    for (id, row) in &state.rows {
        if row.listing.next_wake_at().is_some_and(|wake| wake < before) {
            due.insert(id, true);
        } else if was_given_up(id, row) {
            due.entry(id).or_insert(false);
        }
    }
    let found: Vec<_> = due
        .into_iter()
        .filter(|(id, _)| after.is_none_or(|after| *id > after))
        .filter_map(|(id, is_due)| {
            let row = state.rows.get(id)?;
            let live =
                super::plan_flavor_catalog::live_flavor(&state.revision_catalog, id.parse().ok()?)?;
            let is_free = row
                .lease_expires_at
                .is_none_or(|expiry| expiry < due_before);
            let may_go_on = matches!(
                row.listing.status(),
                ExecutionListingStatus::Created
                    | ExecutionListingStatus::Running
                    | ExecutionListingStatus::Paused
            ) && row.cancel_requested_at.is_none();
            (live != flavor && is_free && may_go_on)
                .then(|| LeftBehindExecution::new(row.scope.clone(), id.to_owned(), is_due))
        })
        .take(limit)
        .collect();
    tracing::Span::current().record("found", found.len());
    Ok(found)
}

/// Whether a worker has claimed a command of the execution of `batch` and not
/// accepted it yet.
pub(super) fn is_command_claimed(state: &State, batch: &TransitionBatch) -> bool {
    state.queue.values().any(|queued| {
        queued.status == "Processing"
            && !queued.msg.command.is_interrupt()
            && queued.msg.execution_id == batch.execution_id()
            && queued.msg.scope == *batch.scope()
    })
}
