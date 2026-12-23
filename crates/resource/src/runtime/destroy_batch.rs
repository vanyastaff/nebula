//! Queue-owned, constant-message teardown of an owned collection of entries.

use std::{collections::VecDeque, sync::Arc};

use futures::{StreamExt as _, stream::FuturesUnordered};

use crate::{
    Error, Provider, TeardownReason,
    release_queue::{ReleaseQueue, TaskLoss},
};

use super::acquire_loop::OwnedEntry;
use super::managed::{EntryOf, ManagedResource};
use super::retained_store::TrackedRetained;
use super::sole_instance::InstanceClaim;

/// Entries of one batch torn down at once.
///
/// An instance whose backend does not answer holds its place for the whole
/// teardown budget, so closing one at a time would multiply that budget by the
/// size of the pool. Bounded so that retiring a large pool does not send the
/// backend every close at once.
pub(crate) const DESTROY_CONCURRENCY: usize = 8;

enum BatchEntry<E> {
    Fresh(E),
    Retained(TrackedRetained<E>),
}

/// Untouched entries remain accounted for even when the coordinator is never
/// polled or is aborted between members. Each running member gets its own
/// budget, and up to [`DESTROY_CONCURRENCY`] of them run at once.
pub(crate) struct DestroyBatch<R: Provider> {
    managed: Arc<ManagedResource<R>>,
    entries: VecDeque<BatchEntry<EntryOf<R>>>,
    losses: TaskLoss,
    reason: TeardownReason,
    /// The claim of a single-instance row's entry, if it is in this batch;
    /// dropped with the batch, after its last destroy.
    claim: InstanceClaim,
}

impl<R: Provider> DestroyBatch<R> {
    pub(crate) fn new(
        managed: Arc<ManagedResource<R>>,
        entries: Vec<EntryOf<R>>,
        reason: TeardownReason,
    ) -> Self {
        let losses = managed.release_queue.entry_losses(entries.len());
        Self {
            managed,
            entries: entries.into_iter().map(BatchEntry::Fresh).collect(),
            losses,
            reason,
            claim: InstanceClaim::default(),
        }
    }

    pub(crate) fn extend(&mut self, entries: Vec<EntryOf<R>>) {
        self.losses.add(entries.len());
        self.entries
            .extend(entries.into_iter().map(BatchEntry::Fresh));
    }

    pub(crate) fn extend_retained(&mut self, entries: Vec<TrackedRetained<EntryOf<R>>>) {
        self.entries
            .extend(entries.into_iter().map(BatchEntry::Retained));
    }

    pub(crate) fn push_owned(&mut self, (entry, claim): OwnedEntry<R>) {
        self.losses.add(1);
        self.entries.push_back(BatchEntry::Fresh(entry));
        self.hold(claim);
    }

    /// Keeps `claim` until the batch is done.
    pub(crate) fn hold(&mut self, claim: InstanceClaim) {
        self.claim.join(claim);
    }

    pub(crate) fn append(&mut self, mut other: Self) {
        self.entries.append(&mut other.entries);
        self.losses.absorb(other.losses);
        self.claim.join(other.claim);
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) async fn run(mut self) -> Result<(), Error> {
        let mut outcome = Ok(());
        let mut failed_entries = 0usize;
        let mut active = FuturesUnordered::new();
        loop {
            while active.len() < DESTROY_CONCURRENCY
                && let Some(entry) = self.entries.pop_front()
            {
                let (entry, loss) = match entry {
                    BatchEntry::Fresh(entry) => (entry, self.losses.transfer_one()),
                    BatchEntry::Retained(tracked) => tracked.into_parts(),
                };
                let managed = Arc::clone(&self.managed);
                let reason = self.reason;
                active.push(async move {
                    ReleaseQueue::run_entry(managed.destroy_entry(entry, reason), loss).await
                });
            }
            let Some(result) = active.next().await else {
                break;
            };
            if result.is_err() {
                failed_entries += 1;
            }
            if outcome.is_ok() && result.is_err() {
                outcome = result;
            }
            tokio::task::consume_budget().await;
        }
        if failed_entries != 0 {
            tracing::warn!(resource.key = %crate::key_of::<R>(), failed_entries, "resource teardown batch completed with failures");
        }
        outcome
    }
}
