//! Bounded topology — a runtime concurrency cap over a non-pooled resource.
//!
//! `Bounded<R>` is the built-in framework topology for resources that limit how
//! many leases are live at once without keeping a warm idle pool. The gate is
//! the row identity's [`LeaseBudget`], sized from a runtime value (not a const
//! generic), so a config-driven seat count flows through the same code, and a
//! same-identity replacement draws from the seats its predecessor still holds.
//! See [`crate::topology::bounded`] for the per-mode table (cap gate / instance
//! lifecycle / use case); this module is the framework-owned drive logic behind
//! it, not a second copy of that contract.
//!
//! Because `Capped`/`Unbounded` keep no idle credentialed instance, the store
//! revoke-fence (which only reaches *pooled* idle entries) has nothing to evict
//! and there is no revoke leak to guard against — they report
//! [`handles_own_revoke`](crate::topology::Topology::handles_own_revoke) so the
//! registration footgun-guard stays quiet. `Exclusive` pools its one instance,
//! so the store fence covers its revoke teardown directly.
//!
//! [`Topology<R>`]: crate::topology::Topology

use std::{
    marker::PhantomData,
    num::NonZeroUsize,
    sync::atomic::{AtomicU64, Ordering},
};

use tokio::sync::TryAcquireError;

use crate::topology::store::StoreView;
use crate::{
    context::ResourceContext,
    error::Error,
    resource::Provider,
    runtime::{credential_sync::CredentialSync, lease_budget::LeaseBudget},
    topology::{AdmissionPhase, Load, Ticket, Topology, Unavailable, bounded::BoundedMode},
    topology_tag::TopologyTag,
};

/// Framework bounded topology — a runtime concurrency cap over a non-pooled
/// resource. See [`crate::topology::bounded`] for the mode table.
///
/// [`Topology<R>`]: crate::topology::Topology
pub struct Bounded<R: Provider> {
    mode: BoundedMode,
    /// The concurrency gate, shared with every registration of this row
    /// identity once [`Topology::inherit_from`] ran. `None` for
    /// [`BoundedMode::Unbounded`] (no cap).
    seats: Option<arc_swap::ArcSwap<LeaseBudget>>,
    /// The live `R::Config` fingerprint, updated by
    /// [`set_fingerprint`](Topology::set_fingerprint) on `Manager::reload_config`.
    /// The manager sets it at registration and at each reload;
    /// [`create_entry`](Topology::create_entry) seeds it only for a topology
    /// driven without a manager.
    /// Only consulted for [`BoundedMode::Exclusive`], the one mode that pools
    /// (reuses) its instance; `Capped`/`Unbounded` build fresh per acquire.
    current_fingerprint: AtomicU64,
    /// The `R::Config` fingerprint the currently-stored Exclusive instance was
    /// built against (`0` before the first create). A reload changes
    /// `current_fingerprint`; the next `accept` then evicts the reused instance
    /// so it is rebuilt against the new config — symmetric to the pool's
    /// stale-fingerprint eviction and the resident's master rebuild.
    built_fingerprint: AtomicU64,
    /// How far the reused `Exclusive` instance follows the resource's
    /// credential slots; like `built_fingerprint`, about the one instance in
    /// the store, and unused by the modes that build one per lease.
    credentials: CredentialSync,
    _marker: PhantomData<fn() -> R>,
}

impl<R: Provider> std::fmt::Debug for Bounded<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bounded")
            .field("mode", &self.mode)
            .field("cap", &self.cap())
            .finish_non_exhaustive()
    }
}

impl<R: Provider> Bounded<R> {
    /// Builds a `Capped(n)` topology: at most `n` concurrent leases.
    ///
    /// # Errors
    ///
    /// Returns a permanent [`Error`] if `n == 0` — a zero cap can never admit a
    /// lease, so it is rejected at construction rather than silently dead-locked
    /// every acquire.
    pub fn capped(n: usize) -> Result<Self, Error> {
        let n = NonZeroUsize::new(n)
            .ok_or_else(|| Error::permanent("Bounded::capped requires a cap of at least 1"))?;
        Ok(Self::build(BoundedMode::Capped(n), Some(n.get())))
    }

    /// Builds an `Exclusive` topology: exactly one lease at a time over a single
    /// reused instance, reset between leases.
    #[must_use]
    pub fn exclusive() -> Self {
        Self::build(BoundedMode::Exclusive, Some(1))
    }

    /// Builds an `Unbounded` topology: no concurrency limit, fresh instance per
    /// lease.
    #[must_use]
    pub fn unbounded() -> Self {
        Self::build(BoundedMode::Unbounded, None)
    }

    fn build(mode: BoundedMode, cap: Option<usize>) -> Self {
        Self {
            mode,
            seats: cap.map(|cap| arc_swap::ArcSwap::from_pointee(LeaseBudget::new(cap))),
            current_fingerprint: AtomicU64::new(0),
            built_fingerprint: AtomicU64::new(0),
            credentials: CredentialSync::new(0),
            _marker: PhantomData,
        }
    }

    /// The concurrency cap, `None` for `Unbounded`.
    fn cap(&self) -> Option<usize> {
        self.seats.as_ref().map(|seats| seats.load().target())
    }

    /// Returns the topology's mode.
    #[must_use]
    pub fn mode(&self) -> BoundedMode {
        self.mode
    }

    /// Resizes a `Capped` topology's concurrency limit at runtime.
    ///
    /// Growing admits more leases immediately. Shrinking takes the free seats
    /// immediately and each seat a lease still holds as that lease ends, so
    /// the cap converges to `n` by itself; until then no new lease is admitted
    /// above it.
    ///
    /// # Errors
    ///
    /// Returns a permanent [`Error`] if the topology is not `Capped` (an
    /// `Exclusive` cap is fixed at one and `Unbounded` has no cap) or if `n ==
    /// 0`.
    pub fn set_cap(&self, n: usize) -> Result<(), Error> {
        let (BoundedMode::Capped(_), Some(seats)) = (self.mode, &self.seats) else {
            return Err(Error::permanent(
                "Bounded::set_cap applies only to a Capped topology",
            ));
        };
        if n == 0 {
            return Err(Error::permanent(
                "Bounded::set_cap requires a cap of at least 1",
            ));
        }
        seats.load().resize(n);
        Ok(())
    }
}

// ─── Topology impl for Bounded ────────────────────────────────────────────────
//
// `Bounded<R>` gates concurrency with its lease budget. `Entry = R::Instance`,
// `entry_instance` / `into_owned_instance` are identity. Only `Exclusive` pools (one
// reused instance, reset on release); `Capped` / `Unbounded` destroy every
// instance on release.

impl<R> Topology<R> for Bounded<R>
where
    R: Provider<Topology = Bounded<R>>
        + crate::topology::bounded::BoundedProvider
        + Send
        + Sync
        + 'static,
{
    type Entry = R::Instance;

    fn try_reserve(&self, _store: StoreView<'_, R::Instance>) -> Result<Ticket, Unavailable> {
        let Some(seats) = &self.seats else {
            // Unbounded: no gate.
            return Ok(Ticket::infallible());
        };
        match seats.load().try_acquire() {
            Ok(permit) => Ok(Ticket::permit(permit)),
            Err(TryAcquireError::NoPermits) => Err(Unavailable::Saturated { retry_after: None }),
            // A closed semaphore means the topology is being torn down — no
            // new leases. Surface it as tainted so the acquire fails closed.
            Err(TryAcquireError::Closed) => Err(Unavailable::Tainted),
        }
    }

    async fn create_entry(
        &self,
        resource: &R,
        config: &R::Config,
        ctx: &ResourceContext,
        _retained: &crate::RetainedStore<Self::Entry>,
    ) -> Result<crate::topology::CreatedEntry<R::Instance>, Error> {
        use crate::resource::ResourceConfig as _;
        // No author callback may run after create while the instance is unarmed.
        // The manager hands the fingerprint stored with this config at its
        // admission; only a hand-built context computes it.
        let fp = ctx
            .admitted_config_fingerprint()
            .unwrap_or_else(|| config.fingerprint());
        // Read before the create: an instance built while a refresh landed is
        // stamped older than the slot, so `accept` catches it up.
        let slot_epoch = resource.credential_slot_epoch();
        let instance = resource.create(config, ctx).await?;
        self.credentials.restart(slot_epoch);
        // Stamp the config fingerprint this instance was built against. The
        // live one was set at registration; the `compare_exchange` seeds it
        // only for a topology driven without a manager. Relevant only to
        // `Exclusive` (the reused instance); harmless for
        // `Capped`/`Unbounded`, which never reach `accept`.
        self.built_fingerprint.store(fp, Ordering::Release);
        let _ =
            self.current_fingerprint
                .compare_exchange(0, fp, Ordering::AcqRel, Ordering::Acquire);
        Ok(crate::topology::CreatedEntry::new(instance))
    }

    fn entry_instance<'s>(&self, entry: &'s R::Instance) -> &'s R::Instance {
        entry
    }

    fn into_owned_instance(&self, entry: R::Instance) -> Option<R::Instance> {
        Some(entry)
    }

    /// Decides whether the reused `Exclusive` instance may serve another
    /// lease; `false` makes the framework destroy it and build the next one.
    ///
    /// An `Exclusive` instance is kept when it was built from the live config
    /// (a reload changes the live fingerprint through
    /// [`set_fingerprint`](Self::set_fingerprint)) and works with the live
    /// credentials, or its refresh hook brings it to them now. The other modes
    /// reuse none and remember nothing about each: `accept` is only asked
    /// there when a refresh landed during the create, so the hook decides.
    async fn accept(&self, entry: &mut R::Instance, resource: &R, _ctx: &ResourceContext) -> bool {
        if !matches!(self.mode, BoundedMode::Exclusive) {
            return CredentialSync::unconfirmed(resource.credential_slot_epoch())
                .catch_up(resource, entry)
                .await;
        }
        self.built_fingerprint.load(Ordering::Acquire)
            == self.current_fingerprint.load(Ordering::Acquire)
            && self.credentials.catch_up(resource, entry).await
    }

    /// Hooks the reused `Exclusive` instance while it is idle. A leased one is
    /// caught up at its next checkout, and the other modes build an instance
    /// per lease from the current credentials.
    async fn dispatch_credential_hook(
        &self,
        resource: &R,
        store: StoreView<'_, Self::Entry>,
        _retained: &crate::RetainedStore<Self::Entry>,
        slot: &str,
        refresh: bool,
    ) -> Result<(), crate::topology::HookFault> {
        if !matches!(self.mode, BoundedMode::Exclusive) {
            return Ok(());
        }
        let idle = store.read_idle().await;
        for instance in idle.iter() {
            self.credentials
                .deliver(resource, instance, slot, refresh)
                .await?;
        }
        Ok(())
    }

    fn set_fingerprint(&self, fingerprint: u64) {
        self.current_fingerprint
            .store(fingerprint, Ordering::Release);
    }

    async fn on_release(&self, entry: &mut R::Instance, resource: &R) -> Result<bool, Error> {
        match self.mode {
            // The single instance is reset and reused. A failed reset returns
            // `Err`, so the framework destroys it (never reissues a half-reset
            // instance — S4) and surfaces the error; a fresh one is built next
            // acquire.
            BoundedMode::Exclusive => {
                resource.reset(entry).await?;
                Ok(true)
            },
            // No reuse: every released instance is destroyed.
            BoundedMode::Capped(_) | BoundedMode::Unbounded => Ok(false),
        }
    }

    fn pools(&self) -> bool {
        matches!(self.mode, BoundedMode::Exclusive)
    }

    fn single_instance(&self) -> bool {
        matches!(self.mode, BoundedMode::Exclusive)
    }

    fn handles_own_revoke(&self) -> bool {
        // Capped / Unbounded keep no idle credentialed instance to leak on
        // revoke (every lease is created fresh and destroyed on release), so
        // they legitimately "handle their own revoke" and the footgun-guard
        // stays quiet. Exclusive pools its one instance, so `pools() == true`
        // and this is ignored — the store fence covers it.
        !matches!(self.mode, BoundedMode::Exclusive)
    }

    fn store_capacity(&self) -> Option<usize> {
        match self.mode {
            // The one reused instance lives in the framework store.
            BoundedMode::Exclusive => Some(1),
            // Non-pooling: the store stays empty.
            BoundedMode::Capped(_) | BoundedMode::Unbounded => None,
        }
    }

    fn lease_capacity(&self) -> Option<usize> {
        self.cap()
    }

    fn inherit_from(&self, previous: &Self) {
        // Seats the displaced registration's leases hold stay spent. An
        // unbounded row counts no leases and hands nothing on: its live leases,
        // and those of a capped row before it, are not counted by a successor.
        if let (Some(seats), Some(previous)) = (&self.seats, &previous.seats) {
            let cap = seats.load().target();
            let shared = previous.load_full();
            shared.resize(cap);
            seats.store(shared);
        }
    }

    fn leases_out(&self) -> Option<usize> {
        self.seats.as_ref().map(|seats| seats.load().in_use())
    }

    fn phase(&self, _store: StoreView<'_, R::Instance>) -> AdmissionPhase {
        match &self.seats {
            Some(seats) if seats.load().available() == 0 => AdmissionPhase::Saturated,
            _ => AdmissionPhase::Ready,
        }
    }

    fn load(&self, _store: StoreView<'_, R::Instance>) -> Option<Load> {
        let seats = self.seats.as_ref()?.load();
        let target = seats.target();
        Some(Load::permits(seats.in_use().min(target), target))
    }

    fn tag(&self) -> TopologyTag {
        TopologyTag::Bounded
    }
}

#[cfg(test)]
#[path = "bounded_tests.rs"]
mod tests;
