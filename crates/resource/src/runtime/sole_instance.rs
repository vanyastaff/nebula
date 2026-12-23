//! The one instance of a single-instance row identity.
//!
//! A [single-instance](crate::topology::Topology::single_instance) topology
//! may never have two instances open: a serial port, a device that accepts one
//! session. A lease permit cannot promise that. An idle instance holds none, a
//! caller that gives up frees its own while the instance it left behind is
//! still closing, and a same-identity replacement starts with an empty store
//! while the displaced row's instance is being torn down.
//!
//! So the instance carries its own token, the [`InstanceClaim`]. It is taken
//! before `create_entry`, moves with the entry from owner to owner (acquire,
//! lease, idle store, teardown job) and is dropped with it, once `destroy`
//! ended, whether it succeeded, failed, panicked or ran out of time. A teardown
//! the saturated or closed release queue refuses never starts: the instance is
//! dropped then, and the claim right after it. Nobody is left who could close
//! that instance, so a claim kept for it would shut the row for good. There is
//! one token per row identity, handed on from a registration to the one that
//! replaces it, and a create waits for it. Nobody keeps it for an identity that
//! has no registered row: after a removal the next registration starts anew.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, futures::Notified};

/// The right to have the one instance of a row identity open.
///
/// Empty for a topology that may have several.
#[derive(Debug, Default)]
#[must_use = "dropping the claim lets the next instance be created"]
pub(crate) struct InstanceClaim(Option<OwnedSemaphorePermit>);

impl InstanceClaim {
    /// Takes `other` over. A row identity has one token, so at most one of
    /// the two holds it.
    pub(crate) fn join(&mut self, other: Self) {
        if other.0.is_some() {
            *self = other;
        }
    }
}

/// A row's side of the token.
#[derive(Debug, Default)]
pub(crate) struct SoleInstance {
    /// One permit, shared by every registration of the row identity.
    turn: OnceLock<Arc<Semaphore>>,
    /// The claim of the instance in this row's idle store.
    ///
    /// Written and taken together with the entry: whoever puts the entry in
    /// parks the claim, whoever takes the entry out unparks it.
    idle: Mutex<InstanceClaim>,
    /// Woken when waiting for the claim may be pointless: the instance is back
    /// in the idle store, or the row stopped serving.
    look_again: Notify,
}

impl SoleInstance {
    fn turn(&self) -> &Arc<Semaphore> {
        self.turn.get_or_init(|| Arc::new(Semaphore::new(1)))
    }

    /// Shares the token of `previous`, the registration this one replaces.
    ///
    /// Also when neither may need it: a row that is single-instance again two
    /// replacements later still waits for the instance of the first.
    pub(crate) fn inherit_from(&self, previous: &Self) {
        let _already_set = self.turn.set(Arc::clone(previous.turn()));
    }

    /// Waits until no instance of the row identity is open.
    ///
    /// Cancel-safe: a dropped wait holds nothing.
    pub(crate) async fn claim(&self) -> InstanceClaim {
        // The semaphore is never closed, so the wait cannot fail.
        InstanceClaim(Arc::clone(self.turn()).acquire_owned().await.ok())
    }

    /// The claim, if no instance of the row identity is open now.
    pub(crate) fn try_claim(&self) -> Option<InstanceClaim> {
        let permit = Arc::clone(self.turn()).try_acquire_owned().ok()?;
        Some(InstanceClaim(Some(permit)))
    }

    /// Leaves the claim with an entry that is about to enter the idle store.
    ///
    /// Call it under the idle lock, right before the entry is offered.
    pub(crate) fn park(&self, claim: InstanceClaim) {
        *self.idle.lock().unwrap_or_else(PoisonError::into_inner) = claim;
    }

    /// Completes once [`wake_waiting`](Self::wake_waiting) is called after
    /// this call, polled or not.
    pub(crate) fn woken(&self) -> Notified<'_> {
        self.look_again.notified()
    }

    /// Makes every create that waits for the claim look at the row again.
    ///
    /// Call it after the change it announces is visible: the idle lock
    /// released, the row closed or tainted.
    pub(crate) fn wake_waiting(&self) {
        self.look_again.notify_waiters();
    }

    /// Takes the claim along with an entry that left the idle store, or that
    /// the store refused after [`park`](Self::park).
    pub(crate) fn unpark(&self) -> InstanceClaim {
        std::mem::take(&mut *self.idle.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[cfg(test)]
#[path = "sole_instance_tests.rs"]
mod tests;
