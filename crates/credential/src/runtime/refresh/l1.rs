//! L1 in-process refresh coalescing — prevents thundering herd within a
//! single replica.
//!
//! When multiple callers in the same process need a refreshed credential
//! simultaneously, only one performs the actual refresh while others wait.
//! This avoids redundant network calls and token invalidation races
//! **inside one replica**. Cross-replica safety is the responsibility of
//! the outer two-tier coordinator (`super::coordinator::RefreshCoordinator`),
//! which acquires this L1 coalescer first, then a durable L2 claim via
//! `RefreshClaimStore`.
//!
//! # Design
//!
//! Per-credential refresh state is tracked in a `HashMap` behind a `Mutex`.
//! The first caller to request a refresh for a given credential ID becomes
//! the "winner" and performs the refresh. Subsequent callers receive a
//! [`tokio::sync::oneshot::Receiver`] and wait until the winner completes.
//!
//! # Lost-wakeup safety
//!
//! Waiters register a `oneshot::Sender` into the in-flight entry **under
//! the same mutex** that the winner holds when inserting or removing the
//! entry. A winner cannot `complete()` past a waiter's registration — the
//! race window that existed with `tokio::sync::Notify::notify_waiters`
//! (where the waiter had to `enable()` its `Notified` future after the
//! lock was released) is closed by construction. See GitHub issue #268.
//!
//! The winner **must** call `L1RefreshCoalescer::complete()` when done
//! (success or failure) to wake waiters and remove the in-flight entry.
//! The outer coordinator's owned RAII lease performs this completion so the
//! guarantee survives cancellation, panics, and error paths.
//!
//! # Why not `OnceCell` per credential
//!
//! A `DashMap<String, OnceCell<_>>` would cover winner election and wakeup,
//! but not the two properties the coordinator relies on: the payload-free
//! [`L1Completion`] that tells waiters *how* the winner ended without sharing
//! its error, and the global semaphore that caps concurrent provider calls
//! when many credentials expire at once.
//!
//! Holding a failing provider back is not this layer's job. The durable retry
//! gate in the credential row does that for every replica; a process-local
//! breaker next to it would only disagree with it.

use std::{collections::HashMap, fmt, sync::Arc};

use tokio::sync::oneshot;

/// In-flight refresh entry.
///
/// Holds the pending `oneshot::Sender`s of every waiter registered for this
/// credential. Waiters push a sender under the coordinator's map lock; the
/// winner drains and fires every sender on completion.
struct InFlightEntry {
    /// Senders to wake on completion. `parking_lot::Mutex` because the list
    /// is touched only while holding (or having just released) the outer
    /// map lock, with no `.await` in between.
    senders: parking_lot::Mutex<Vec<oneshot::Sender<L1Completion>>>,
}

/// Payload-free completion policy delivered from one L1 winner to its waiters.
///
/// The signal deliberately carries no integration result or error details.
/// Waiters combine it with a fresh authoritative state read in the outer
/// coordinator before deciding what may happen next.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum L1Completion {
    /// The winner durably advanced the authoritative operation state.
    ///
    /// If a fresh predicate still requires work, it represents a later epoch
    /// and one waiter may safely enter a new winner election.
    StateAdvanced,
    /// The winner reached an exact, replay-safe outcome without advancing
    /// authoritative state.
    ///
    /// Waiters must not form an immediate retry herd. They return a typed
    /// no-progress coordination error and leave retry policy to their caller.
    NoStateChange,
    /// The winner reached an exact refresh-finalization failure that cannot
    /// safely be replayed without reconciliation.
    ///
    /// A still-true authoritative predicate is fail-closed, but callers retain
    /// the proof that the outcome itself is known.
    RetryUnsafe,
    /// Provider dispatch or persistence may have changed external state, but
    /// no exact outcome is known.
    ///
    /// This is also the RAII fallback for abnormal winner termination after
    /// the provider boundary. A still-true authoritative predicate is
    /// fail-closed.
    OutcomeUnknown,
}

/// Coalesces credential refresh attempts inside a single replica process.
///
/// Thread-safe: all operations acquire the inner `Mutex`.
///
/// This is the **L1** layer — a process-local coalescer. The outer two-tier
/// `RefreshCoordinator` composes this with an L2 `RefreshClaimStore` for
/// cross-replica coordination.
pub(crate) struct L1RefreshCoalescer {
    /// In-flight refresh entries. Uses `parking_lot::Mutex` (not `tokio::sync::Mutex`)
    /// because the lock is held only for brief `HashMap` insert/remove/get operations
    /// with no `.await` while locked. This allows `complete()` to run from the
    /// outer coordinator's RAII lease drop (B8 fix).
    in_flight: parking_lot::Mutex<HashMap<String, Arc<InFlightEntry>>>,
    /// Global concurrency limiter for refresh operations.
    ///
    /// Prevents cascading failures when many credentials expire simultaneously
    /// and the provider rate-limits (429). Default: 32 concurrent refreshes.
    ///
    /// Consumed by `RefreshCoordinator::refresh_coalesced`, winner-only after
    /// the L1 in-flight check. The owned lease holds it for the L2 acquisition
    /// and provider/persistence window, then releases it through RAII.
    ///
    /// The Winner-only acquisition pattern matches the per-credential
    /// coalescing model: Waiters already park on the in-flight oneshot
    /// receiver and never issue an IdP POST themselves.
    refresh_semaphore: Arc<tokio::sync::Semaphore>,
}

impl fmt::Debug for L1RefreshCoalescer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("L1RefreshCoalescer")
            .field(
                "available_permits",
                &self.refresh_semaphore.available_permits(),
            )
            .finish_non_exhaustive()
    }
}

/// Result of attempting to begin a refresh for a credential.
///
/// Variants are intentionally **not** `#[non_exhaustive]` — the enum has
/// exactly two cases by construction (either you're the first caller or
/// you're not) and the caller must pattern-match both.
#[derive(Debug)]
pub(crate) enum RefreshAttempt {
    /// This caller won the race -- should perform the refresh, then call
    /// `L1RefreshCoalescer::complete()` to wake waiters and release the
    /// in-flight entry. The outer coordinator binds this to its owned RAII
    /// lease so the guarantee survives panics and error paths.
    Winner,
    /// Another caller is already refreshing. Await the receiver; it
    /// resolves to `Ok(L1Completion)` as soon as the winner calls
    /// `L1RefreshCoalescer::complete()`.
    ///
    /// `Err(oneshot::error::RecvError)` means the sender was dropped
    /// **without being fired** — only reachable on abnormal paths
    /// (coordinator teardown, or a bug that removes the in-flight entry
    /// without draining its senders). It is *not* the signal for a normal
    /// winner completion. A winner that forgets `complete()` leaves the
    /// sender alive in the map: the receiver hangs until the caller-side
    /// timeout rather than erroring.
    ///
    /// No lost-wakeup race: the sender was pushed into the in-flight entry
    /// while holding the map mutex — the same mutex the winner holds when
    /// it removes the entry — so a waiter's registration and a winner's
    /// `complete()` are strictly ordered (GitHub issue #268).
    Waiter(oneshot::Receiver<L1Completion>),
}

/// Default maximum number of concurrent refresh operations.
const DEFAULT_MAX_CONCURRENT_REFRESHES: usize = 32;

impl L1RefreshCoalescer {
    /// Creates a new coalescer with no in-flight refreshes and a default
    /// concurrency limit of 32.
    pub(crate) fn new() -> Self {
        // DEFAULT_MAX_CONCURRENT_REFRESHES is a compile-time const > 0, so
        // this construction is statically valid.
        Self::with_max_concurrent_unchecked(DEFAULT_MAX_CONCURRENT_REFRESHES)
    }

    /// Infallible constructor. `max` must be >= 1; enforced by the const
    /// default path and by `RefreshCoordinator` config validation.
    fn with_max_concurrent_unchecked(max: usize) -> Self {
        debug_assert!(max > 0, "with_max_concurrent_unchecked requires max >= 1");
        Self {
            in_flight: parking_lot::Mutex::new(HashMap::new()),
            refresh_semaphore: Arc::new(tokio::sync::Semaphore::new(max)),
        }
    }

    /// Attempts to begin a refresh for the given credential.
    ///
    /// Returns `RefreshAttempt::Winner` if this is the first caller
    /// (should perform the refresh), or `RefreshAttempt::Waiter` with a
    /// `oneshot::Receiver` if another refresh is already in progress.
    ///
    /// The waiter's sender is pushed into the in-flight entry while the
    /// map mutex is still held. This closes the lost-wakeup race present
    /// when the coordination primitive was `tokio::sync::Notify`: see
    /// GitHub issue #268 and the module-level docs.
    pub(crate) fn try_refresh(&self, credential_id: &str) -> RefreshAttempt {
        let mut map = self.in_flight.lock();
        if let Some(entry) = map.get(credential_id) {
            let (tx, rx) = oneshot::channel();
            entry.senders.lock().push(tx);
            RefreshAttempt::Waiter(rx)
        } else {
            let entry = Arc::new(InFlightEntry {
                senders: parking_lot::Mutex::new(Vec::new()),
            });
            map.insert(credential_id.to_string(), entry);
            RefreshAttempt::Winner
        }
    }

    /// Removes the in-flight entry for the given credential and wakes
    /// every waiter registered against it.
    ///
    /// Called by the winner after refresh completes (success or failure).
    /// Sync so it can be called from an RAII lease drop to prevent
    /// permanent in-flight map poisoning on panic.
    ///
    /// A `oneshot::Sender::send` that fails (receiver dropped by a
    /// cancelled waiter) is silently ignored — the cancelled task does
    /// not need to be woken.
    pub(crate) fn complete(&self, credential_id: &str, completion: L1Completion) {
        let entry = self.in_flight.lock().remove(credential_id);
        if let Some(entry) = entry {
            let senders = std::mem::take(&mut *entry.senders.lock());
            for tx in senders {
                let _ = tx.send(completion);
            }
        }
    }

    /// Remove waiter senders whose receivers were cancelled or timed out.
    ///
    /// The in-flight winner entry intentionally remains: only its owned lease
    /// may call [`Self::complete`]. Pruning bounds memory when a critical
    /// provider task hangs and repeated callers stop waiting.
    pub(crate) fn prune_closed_waiters(&self, credential_id: &str) {
        let entry = self.in_flight.lock().get(credential_id).cloned();
        if let Some(entry) = entry {
            entry.senders.lock().retain(|sender| !sender.is_closed());
        }
    }

    /// Returns the number of credentials currently being refreshed.
    ///
    /// Primarily useful for testing and diagnostics.
    #[cfg(test)]
    pub(crate) fn in_flight_count(&self) -> usize {
        self.in_flight.lock().len()
    }

    /// Acquires a permit from the global refresh concurrency limiter.
    ///
    /// The returned permit must be held for the entire duration of the
    /// refresh HTTP call. It is released automatically on drop (including
    /// when the owner unwinds or is cancelled).
    ///
    /// # Cancel safety
    ///
    /// This method is cancel-safe: dropping the future before completion
    /// does not consume a permit.
    pub(crate) async fn acquire_permit(&self) -> tokio::sync::OwnedSemaphorePermit {
        self.refresh_semaphore
            .clone()
            .acquire_owned()
            .await
            // The semaphore is never explicitly closed — it lives for the
            // coordinator's lifetime and is only closed when the coordinator
            // is dropped, at which point no new `acquire_permit` callers exist.
            .unwrap_or_else(|_| {
                unreachable!(
                    "refresh semaphore closed while coordinator is still live — \
                     the semaphore must not be closed while in use"
                )
            })
    }

    /// Returns the number of available permits in the concurrency limiter.
    ///
    /// Primarily useful for testing and diagnostics.
    #[cfg(test)]
    pub(crate) fn available_permits(&self) -> usize {
        self.refresh_semaphore.available_permits()
    }
}

impl Default for L1RefreshCoalescer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
impl L1RefreshCoalescer {
    pub(crate) fn waiter_count_for_test(&self, credential_id: &str) -> usize {
        self.in_flight
            .lock()
            .get(credential_id)
            .map_or(0, |entry| entry.senders.lock().len())
    }
}

#[cfg(test)]
#[path = "l1_tests.rs"]
mod tests;
