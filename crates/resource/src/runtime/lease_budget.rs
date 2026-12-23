//! The lease budget of one row identity.
//!
//! A same-identity replacement (a credential refresh, a new stored version, a
//! reload) builds a new registration while the displaced one still has leases
//! out. Were each registration to own its semaphore, every replacement would
//! admit a fresh maximum next to the leases the old one still holds. The
//! successor takes this budget over instead
//! ([`Topology::inherit_from`](crate::topology::Topology::inherit_from)), so
//! old and new leases draw from one maximum. A released lease returns its
//! permit once its instance is destroyed or pooled again; an acquire that is
//! cancelled or times out returns it at once, while the instance it left
//! behind may still be closing. The budget bounds leases, not open instances
//! (for that see [`sole_instance`](crate::runtime::sole_instance)).

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use tokio::sync::{AcquireError, OwnedSemaphorePermit, Semaphore, TryAcquireError};

/// How many leases one row identity may have out, shared by its
/// registrations.
///
/// A successor with a smaller maximum cannot take back permits that leases
/// hold. The difference is recorded as debt and paid as those permits come
/// back, so the effective maximum converges to the new size without ever
/// exceeding the larger of the two.
#[derive(Debug)]
pub(crate) struct LeaseBudget {
    permits: Arc<Semaphore>,
    target: AtomicUsize,
    /// Permits still out that a shrink owes; each is forgotten as it returns.
    debt: AtomicUsize,
    resize: std::sync::Mutex<()>,
}

/// A permit [`LeaseBudget::acquire`] waited for.
///
/// It pays a shrink's debt when it is returned. Paid at the next acquire
/// instead, the debt would be charged to the waiter the permit was handed to,
/// who would lose its place in the queue.
#[derive(Debug)]
#[must_use = "dropping the permit returns it to the budget"]
pub(crate) struct QueuedPermit {
    budget: Arc<LeaseBudget>,
    permit: Option<OwnedSemaphorePermit>,
}

impl Drop for QueuedPermit {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take() {
            drop(self.budget.settle_debt(permit));
        }
    }
}

impl LeaseBudget {
    pub(crate) fn new(size: usize) -> Self {
        // An operator-supplied maximum past the semaphore's own limit means
        // "no practical limit", not a panic.
        let size = size.min(Semaphore::MAX_PERMITS);
        Self {
            permits: Arc::new(Semaphore::new(size)),
            target: AtomicUsize::new(size),
            debt: AtomicUsize::new(0),
            resize: std::sync::Mutex::new(()),
        }
    }

    /// The configured maximum the budget converges to.
    pub(crate) fn target(&self) -> usize {
        self.target.load(Ordering::Acquire)
    }

    /// Permits a caller could take now.
    pub(crate) fn available(&self) -> usize {
        self.permits
            .available_permits()
            .saturating_sub(self.debt.load(Ordering::Acquire))
    }

    /// Leases currently holding a permit, across every registration.
    pub(crate) fn in_use(&self) -> usize {
        let total = self.target() + self.debt.load(Ordering::Acquire);
        total.saturating_sub(self.permits.available_permits())
    }

    pub(crate) fn try_acquire(&self) -> Result<OwnedSemaphorePermit, TryAcquireError> {
        loop {
            let permit = Arc::clone(&self.permits).try_acquire_owned()?;
            if let Some(permit) = self.settle_debt(permit) {
                return Ok(permit);
            }
        }
    }

    /// A permit as [`acquire`](Self::acquire) hands it out, if one is free now
    /// (none is while others wait: the semaphore hands it to them first).
    pub(crate) fn try_acquire_queued(self: &Arc<Self>) -> Option<QueuedPermit> {
        let permit = self.try_acquire().ok()?;
        Some(QueuedPermit {
            budget: Arc::clone(self),
            permit: Some(permit),
        })
    }

    /// Waits for a permit, first come first served. Only a waiter that is
    /// handed a permit [`QueuedPermit`] could not settle (it comes back during
    /// a [`resize`](Self::resize), or from a wait dropped after it was served)
    /// may have to queue again.
    ///
    /// Cancel-safe: a dropped wait gives up its place and holds nothing.
    pub(crate) async fn acquire(self: &Arc<Self>) -> Result<QueuedPermit, AcquireError> {
        loop {
            let permit = Arc::clone(&self.permits).acquire_owned().await?;
            if let Some(permit) = self.settle_debt(permit) {
                return Ok(QueuedPermit {
                    budget: Arc::clone(self),
                    permit: Some(permit),
                });
            }
        }
    }

    /// `permit`, unless a shrink is owed it: then it is retired.
    fn settle_debt(&self, permit: OwnedSemaphorePermit) -> Option<OwnedSemaphorePermit> {
        let owed = self
            .debt
            .try_update(Ordering::AcqRel, Ordering::Acquire, |debt| {
                debt.checked_sub(1)
            })
            .is_ok();
        if owed {
            permit.forget();
            return None;
        }
        Some(permit)
    }

    /// Moves the maximum to `size`, growing at once and shrinking as far as
    /// free permits allow, the rest as debt.
    pub(crate) fn resize(&self, size: usize) {
        let _serial = self
            .resize
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let size = size.min(Semaphore::MAX_PERMITS);
        let current = self.target.swap(size, Ordering::AcqRel);
        if size > current {
            let grow = size - current;
            // Owed permits are still out and come back on their own: cancel
            // that debt before adding new permits.
            let owed = self
                .debt
                .try_update(Ordering::AcqRel, Ordering::Acquire, |debt| {
                    Some(debt.saturating_sub(grow))
                })
                .unwrap_or_else(|debt| debt);
            self.permits.add_permits(grow - owed.min(grow));
        } else if size < current {
            let shrink = current - size;
            let forgotten = self.permits.forget_permits(shrink);
            self.debt.fetch_add(shrink - forgotten, Ordering::AcqRel);
        }
    }
}

#[cfg(test)]
#[path = "lease_budget_tests.rs"]
mod tests;
