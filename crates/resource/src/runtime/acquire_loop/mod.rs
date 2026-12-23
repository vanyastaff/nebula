//! Framework-owned acquire loop and cancel-safety guard for [`ManagedResource`].
//!
//! This module holds the `impl` block that requires the full
//! `R: Provider, R::Topology:
//! Topology<R>` bound — everything that reaches into the topology:
//!
//! - [`run_acquire_loop`](ManagedResource::run_acquire_loop) — the fenced
//!   acquire: reserve → checkout → destroy stale → accept-or-create → prepare
//!   → build guard.
//! - [`checkout_or_create`](ManagedResource::checkout_or_create) — inner loop factored out for future keyed variants.
//! - [`build_guard`](ManagedResource::build_guard) — assembles the [`ResourceGuard`] with its release closure.
//! - [`bump_revoke_epoch`](ManagedResource::bump_revoke_epoch) /
//!   [`submit_slot_hook`](ManagedResource::submit_slot_hook) — credential
//!   rotation hooks that need topology dispatch.
//! - [`warmup`](ManagedResource::warmup) / [`run_maintenance`](ManagedResource::run_maintenance) /
//!   [`probe_idle_entries`](ManagedResource::probe_idle_entries) — lifecycle maintenance driven by the registry reaper.
//! - [`release_entry`] — the async release teardown future the guard's drop schedules.
//! - [`EntryCreateGuard`] — cancel-safety RAII guard for the create-then-prepare window.
//!
//! The weak `impl<R: Provider>` block (status / phase / taint / drain) stays in
//! [`managed`](super::managed) so code that never touches the topology can import
//! a lighter set of bounds.

use std::sync::Arc;

use futures::stream::{self, StreamExt};
use tokio::sync::OwnedSemaphorePermit;

use crate::{
    context::ResourceContext,
    error::Error,
    guard::ResourceGuard,
    metrics::{RecycleOutcome, ResourceOpsMetrics},
    options::AcquireOptions,
    release_queue::{ReleaseQueue, ReleaseSubmission, SubmissionOutcome},
    resource::{Provider, TeardownReason},
    runtime::{managed::ManagedResource, sole_instance::InstanceClaim, teardown::destroy_within},
    topology::{
        Topology,
        store::{Checkout, ReturnOutcome},
    },
};

use super::managed::{AdmittedConfig, EntryOf};

mod credential_hook;

pub(crate) use credential_hook::{
    AcceptedSlotHook, RetiredCleanupObservation, SlotHookAdmission, SlotHookDeferral,
    SlotHookObservation, SlotHookSettlement, SlotHookWaitOutcome,
};
#[cfg(test)]
use credential_hook::{RetiredCleanupSettlement, SlotHookReceipt};

/// An entry outside the idle store and, on a single-instance row, the claim
/// that must live as long as it does.
pub(crate) type OwnedEntry<R> = (EntryOf<R>, InstanceClaim);

pub(crate) type RetiredCleanupObserver = Box<dyn FnOnce(RetiredCleanupObservation) + Send>;

/// Publishes displaced retained owners after every author-held lease is dropped.
///
/// The guard is created before each topology future that receives the retained
/// store. Rust drops that future (and therefore its [`crate::RetainedLease`]s)
/// before this earlier local. Its `Drop` is the guaranteed edge-triggered retry:
/// a last lease release cannot leave the framework-owned retained backlog waiting for an
/// unrelated acquire or maintenance sweep.
struct RetiredEntriesGuard<R: Provider>(Arc<ManagedResource<R>>);

impl<R: Provider> Drop for RetiredEntriesGuard<R> {
    fn drop(&mut self) {
        match self.0.queue_retired_entries() {
            Some(Ok(submission)) => submission.detach(),
            Some(Err(error)) => tracing::warn!(
                error.kind = ?error.kind(),
                resource.key = %crate::key_of::<R>(),
                "retired-entry cleanup submission was rejected"
            ),
            None => {},
        }
    }
}

// ── The framework acquire loop + topology-driven lifecycle.
//
// Everything that reaches into the topology — the acquire loop, the revoke
// fence, rotation dispatch, warmup, maintenance — lives here behind the
// `R::Topology: Topology<R>` bound. The weak `R: Provider` block in managed.rs
// stays usable by code that never touches the topology (status / phase / taint /
// drain).

impl<R> ManagedResource<R>
where
    R: Provider,
    R::Topology: Topology<R>,
{
    async fn observe_cleanup_submission(submission: Result<ReleaseSubmission, Error>) {
        match submission {
            Ok(submission) => match submission.wait().await {
                Ok(SubmissionOutcome::Completed) => {},
                Ok(SubmissionOutcome::Deferred) => tracing::debug!(
                    resource.key = %crate::key_of::<R>(),
                    "background resource cleanup remains queue-owned"
                ),
                Err(error) => tracing::warn!(
                    error.kind = ?error.kind(),
                    resource.key = %crate::key_of::<R>(),
                    "background resource cleanup did not complete successfully"
                ),
            },
            Err(error) => tracing::warn!(
                error.kind = ?error.kind(),
                resource.key = %crate::key_of::<R>(),
                "background resource cleanup submission was rejected"
            ),
        }
    }

    fn detach_cleanup_submission(submission: Result<ReleaseSubmission, Error>) {
        match submission {
            Ok(submission) => submission.detach(),
            Err(error) => tracing::warn!(
                error.kind = ?error.kind(),
                resource.key = %crate::key_of::<R>(),
                "background resource cleanup submission was rejected"
            ),
        }
    }

    /// **The framework acquire loop.** Runs the full fenced acquire over the
    /// framework-owned [`store`](ManagedResource::store) and the topology's R-aware hooks,
    /// producing a typed [`ResourceGuard<R>`].
    ///
    /// The loop the framework owns (not the topology):
    /// 1. `topology.try_reserve(&store)` — the sync concurrency gate; the
    ///    returned permit is held by the guard for the whole lease.
    /// 2. `store.checkout()` — the **framework** revoke-epoch fence on pop.
    /// 3. destroy every `checkout.stale` entry via
    ///    `destroy(into_owned_instance(stale))` — the **framework** tears down
    ///    since-revoked idle entries; a topology author can never skip this.
    /// 4. `accept(&mut entry)` a fresh idle entry, or `create_entry(…)` on a miss.
    /// 5. wrap the entry in an [`EntryCreateGuard`] (cancel-safety: a drop here
    ///    schedules an async `destroy` via the [`ReleaseQueue`]).
    /// 6. `prepare(&mut entry)` — per-acquire session init; `Err` ⇒ destroy +
    ///    fail.
    /// 7. build the guard whose `Deref` is `topology.entry_instance(&entry)` and
    ///    whose drop runs `on_release(&mut entry)` then either
    ///    `store.return_entry(entry, epoch)` (if `pools()` and kept) or
    ///    `destroy(into_owned_instance(entry))`.
    ///
    /// # Atomicity (revoke fence)
    ///
    /// The fence is the store's: `checkout` pops under the idle lock and
    /// collects stale entries; `return_entry` re-reads the live revoke epoch under
    /// the idle lock before pushing. The on-release closure runs `on_release`
    /// (recycle/reset) *first* and hands the entry to `return_entry` *last*, so a
    /// revoke landing during a parking `on_release` still evicts on return. A
    /// fresh-create that straddles a revoke is fenced by `return_entry`'s
    /// under-lock epoch re-read.
    ///
    /// # Errors
    ///
    /// - [`Unavailable`](crate::topology::Unavailable) from `try_reserve` is mapped to the caller error.
    /// - Propagates `create_entry` / `prepare` failures.
    ///
    /// # Cancel safety
    ///
    /// A drop between checkout/create and the built guard schedules an async
    /// `destroy(into_owned_instance(entry))` via the [`ReleaseQueue`] — see
    /// [`EntryCreateGuard`].
    pub(crate) async fn run_acquire_loop(
        self: &Arc<Self>,
        ctx: &ResourceContext,
        options: &AcquireOptions,
        metrics: Option<ResourceOpsMetrics>,
    ) -> Result<ResourceGuard<R>, Error> {
        let _ = options;
        // Every author hook below sees the row's limit through the context,
        // and the topology the fingerprint stored with this config snapshot.
        let admitted = self.admitted_config();
        let ctx = &ctx.for_row(&self.rate_limiter, admitted.fingerprint());
        let config = Arc::clone(admitted.config());
        let generation = self.generation();

        // 1. Sync concurrency gate. The permit (if any) is held by the guard
        //    for the whole lease and returned to the topology's semaphore on
        //    guard drop.
        let permit = self
            .topology
            .try_reserve(crate::topology::store::StoreView::new(&self.store))
            .map_err(|u| u.into_error(crate::key_of::<R>()))?
            .into_permit();

        // 2-5. Fenced checkout → destroy stale → accept-or-create. The whole
        //      idle-then-create decision is the framework's; the topology only
        //      validates (`accept`) or makes (`create_entry`). The entry comes
        //      back already armed in its cancel guard — `checkout_or_create`
        //      wraps it the moment it leaves the store / creation call, so a
        //      drop at ANY await from the pop onward (stale destroys, the
        //      `accept` hook, `prepare` below) schedules an async
        //      `destroy(into_owned_instance(entry))` via the ReleaseQueue instead of
        //      leaking the instance through a plain `Drop`.
        let (mut cancel_guard, checkout_epoch, created) =
            self.checkout_or_create(ctx, &config).await?;

        // 6. Per-acquire session init. `prepare` borrows the entry mutably from
        //    the cancel guard (a distinct object from `self`), so the topology
        //    `&self` hook and the `&mut entry` borrow do not alias.
        if let Err(e) = self
            .topology
            .prepare(cancel_guard.entry_mut(), &self.resource, ctx)
            .await
        {
            let owned = cancel_guard.defuse();
            Self::observe_cleanup_submission(self.queue_destroy(owned, TeardownReason::Released))
                .await;
            return Err(e);
        }

        if self.store.is_closed() {
            Self::observe_cleanup_submission(
                self.queue_destroy(cancel_guard.defuse(), TeardownReason::Shutdown),
            )
            .await;
            return Err(Error::cancelled().with_resource_key(crate::key_of::<R>()));
        }

        // 7. Snapshot author metadata while the entry remains armed, then
        // synchronously transfer ownership into the completed lease guard.
        Ok(self
            .build_guard(cancel_guard, checkout_epoch, permit, generation, metrics)
            .with_created(created))
    }

    /// Framework checkout-then-create: pop the first fresh idle entry (destroying
    /// every since-revoked stale entry the fence discards), validate it via
    /// `accept`, and on an idle-miss / accept-reject create a fresh entry.
    ///
    /// This is the inner half of the acquire loop; factored out so a future
    /// `checkout_keyed` (affinity) variant entries in beside it without reshaping
    /// the loop. Returns the chosen entry — already armed in its
    /// [`EntryCreateGuard`] — its checkout epoch (the create path stamps
    /// the current epoch), and whether it was created for this checkout
    /// rather than taken from the idle store.
    ///
    /// # Cancel safety
    ///
    /// A popped or freshly-created entry is wrapped in an [`EntryCreateGuard`]
    /// **before** any subsequent await, so a caller cancellation — a
    /// `tokio::select!` branch or `tokio::time::timeout` dropping the acquire
    /// future — never discards a live instance through a plain `Drop`.
    /// Rejected and stale idle entries transfer to the [`ReleaseQueue`]
    /// synchronously; the acquire loop does not wait for their physical
    /// teardown, except on a
    /// [single-instance](Topology::single_instance) topology, where a create
    /// waits until the previous instance is gone (see
    /// [`sole_instance`](crate::runtime::sole_instance)).
    ///
    /// An acquire that spent [`IDLE_REJECTION_BUDGET`] on idle entries it
    /// rejected creates instead of trying the next one: when one connection of
    /// a pool does not answer, its idle siblings rarely do.
    ///
    /// Complexity: O(stale + 1) idle pops per call (average and worst case);
    /// bounded by the store's idle capacity.
    async fn checkout_or_create(
        self: &Arc<Self>,
        ctx: &ResourceContext,
        config: &R::Config,
    ) -> Result<(EntryCreateGuard<R>, u64, bool), Error> {
        let mut spent_on_rejected = std::time::Duration::ZERO;
        loop {
            // Taken before the row and its idle store are read, so a change
            // that lands right after is not missed by the wait for the claim
            // below.
            let woken = self
                .topology
                .single_instance()
                .then(|| self.sole_instance.woken());
            if let Some(refusal) = self.serving_refusal() {
                return Err(refusal);
            }
            let checkout = if spent_on_rejected < IDLE_REJECTION_BUDGET || woken.is_some() {
                self.store.checkout().await
            } else {
                tracing::warn!(
                    resource.key = %crate::key_of::<R>(),
                    spent = ?spent_on_rejected,
                    "idle instances do not answer; creating a new one for this acquire"
                );
                Checkout::empty()
            };
            let mut claim = if checkout.fresh.is_some() || !checkout.stale.is_empty() {
                self.unpark_claim()
            } else {
                InstanceClaim::default()
            };
            // Cancel-safety: arm the fresh entry's guard NOW, before the stale
            // destroys and the `accept` hook below get a chance to park this
            // future — a drop while suspended there must schedule an async
            // destroy, not leak the popped instance.
            let fresh = checkout.fresh.map(|co| {
                let (entry, epoch) = co.into_parts();
                (
                    EntryCreateGuard::new(
                        entry,
                        std::mem::take(&mut claim),
                        Arc::clone(self),
                        Arc::clone(&self.release_queue),
                    ),
                    epoch,
                )
            });
            // FRAMEWORK destroys since-revoked stale entries — the author can
            // never skip this fence.
            if let Some(submission) =
                self.queue_destroy_batch(checkout.stale, claim, TeardownReason::Revoked)
            {
                Self::detach_cleanup_submission(submission);
            }
            let Some((mut cancel_guard, epoch)) = fresh else {
                // A single-instance row creates once the previous instance is
                // gone, unless that one turns up in the idle store meanwhile
                // (a health probe or a warmup had it).
                let claim = match woken {
                    None => InstanceClaim::default(),
                    Some(woken) => tokio::select! {
                        biased;
                        claim = self.sole_instance.claim() => claim,
                        () = woken => continue,
                    },
                };
                // Idle-miss — create a fresh entry. Snapshot the revoke epoch
                // BEFORE create so a revoke that lands *during* `create_entry` is
                // detectable (HikariCP #1836): stamping after the await would
                // read the post-revoke counter and silently admit a
                // since-revoked instance.
                let create_epoch = self.store.current_revoke_epoch();
                // The admission may be long past: the claim or a rejected idle
                // entry can take as long as a teardown or a hook. A credential
                // revoked or suspended since then opens nothing new. Checked
                // after the snapshot, so a revoke that lands in between is
                // caught by one or the other.
                if let Some(refusal) = self.serving_refusal() {
                    return Err(refusal);
                }
                let slot_epoch = self.resource.credential_slot_epoch();
                let _retirement = RetiredEntriesGuard(Arc::clone(self));
                let created = self
                    .topology
                    .create_entry(&self.resource, config, ctx, &self.retained)
                    .await?;
                let (mut cancel_guard, retirement) = self.arm_created(created, claim);
                if let Some(retirement) = retirement {
                    Self::observe_cleanup_submission(retirement).await;
                }
                if self.store.is_closed() {
                    Self::observe_cleanup_submission(
                        self.queue_destroy(cancel_guard.defuse(), TeardownReason::Shutdown),
                    )
                    .await;
                    return Err(Error::cancelled().with_resource_key(crate::key_of::<R>()));
                }
                // Fresh-create fence (HikariCP #1836) — POOLED topologies only.
                // A pooled instance created against a credential revoked while
                // the create was in flight must NOT be admitted to the idle pool
                // or handed onward: destroy it and fail the acquire closed.
                // Non-pooling topologies (Resident / permit-only) never enter
                // the idle store, so they must NOT fail-closed here: the built
                // instance stays with the topology (the rotation hook clears a
                // resident master's binding), while the lease itself is refused
                // by `Manager::run_acquire`'s hand-out check, because the taint
                // closed the admission generation this acquire captured. See
                // the `manager` module docs, "Admission generations".
                if self.topology.pools() && self.store.current_revoke_epoch() != create_epoch {
                    Self::observe_cleanup_submission(
                        self.queue_destroy(cancel_guard.defuse(), TeardownReason::Revoked),
                    )
                    .await;
                    return Err(Error::revoked(format!(
                        "{}: credential revoked while the instance was being \
                         created — fenced before admission (HikariCP #1836)",
                        crate::key_of::<R>()
                    )));
                }
                // A refresh landed while the instance was being created, which
                // may have read the credential before it: the entry passes the
                // check of a reused one, or the next instance is created with
                // the new credential.
                if self.resource.credential_slot_epoch() != slot_epoch
                    && !self
                        .topology
                        .accept(cancel_guard.entry_mut(), &self.resource, ctx)
                        .await
                {
                    Self::detach_cleanup_submission(
                        self.queue_destroy(cancel_guard.defuse(), TeardownReason::Evicted),
                    );
                    continue;
                }
                return Ok((cancel_guard, create_epoch, true));
            };
            let asked = tokio::time::Instant::now();
            if self
                .topology
                .accept(cancel_guard.entry_mut(), &self.resource, ctx)
                .await
            {
                return Ok((cancel_guard, epoch, false));
            }
            spent_on_rejected += asked.elapsed();
            // Rejected (stale fingerprint / max-lifetime / broken) — destroy and
            // loop to the next idle entry, then create. Queue admission, not
            // physical teardown, is the ownership-transfer boundary.
            Self::detach_cleanup_submission(
                self.queue_destroy(cancel_guard.defuse(), TeardownReason::Evicted),
            );
        }
    }

    /// The claim of an entry that just left the idle store. Only the owner of
    /// that entry may call this.
    pub(crate) fn unpark_claim(&self) -> InstanceClaim {
        if self.topology.single_instance() {
            self.sole_instance.unpark()
        } else {
            InstanceClaim::default()
        }
    }

    /// Offers an entry to the idle store under the idle lock the caller
    /// holds; its claim stays with it if the store takes it, and comes back
    /// with it otherwise. After the lock is released the caller tells
    /// [`announce_idle`](Self::announce_idle).
    fn offer_idle(
        &self,
        (entry, claim): OwnedEntry<R>,
        offer: impl FnOnce(EntryOf<R>) -> ReturnOutcome<EntryOf<R>>,
    ) -> Result<(), OwnedEntry<R>> {
        if self.topology.single_instance() {
            self.sole_instance.park(claim);
        }
        match offer(entry) {
            ReturnOutcome::Recycled => Ok(()),
            ReturnOutcome::Evict(entry) => Err((entry, self.unpark_claim())),
        }
    }

    /// Wakes the acquires of a single-instance row that wait for its instance.
    fn announce_idle(&self) {
        if self.topology.single_instance() {
            self.sole_instance.wake_waiting();
        }
    }

    /// Transfers one entry before an acquire's cancellation-sensitive await.
    fn queue_destroy(
        self: &Arc<Self>,
        owned: OwnedEntry<R>,
        reason: TeardownReason,
    ) -> Result<ReleaseSubmission, Error> {
        let managed = Arc::clone(self);
        self.release_queue
            .submit_release(move || Box::pin(managed.destroy_owned(owned, reason)))
    }

    /// Destroys an entry and lets go of its claim once that ended.
    ///
    /// Takes the two as one value: a job the queue refuses or abandons then
    /// drops the instance before its claim. Captured one by one, they would be
    /// dropped in no defined order.
    async fn destroy_owned(
        self: Arc<Self>,
        owned: OwnedEntry<R>,
        reason: TeardownReason,
    ) -> Result<(), Error> {
        let (entry, claim) = owned;
        let outcome = self.destroy_entry(entry, reason).await;
        drop(claim);
        outcome
    }

    fn queue_destroy_batch(
        self: &Arc<Self>,
        entries: Vec<EntryOf<R>>,
        claim: InstanceClaim,
        reason: TeardownReason,
    ) -> Option<Result<ReleaseSubmission, Error>> {
        if entries.is_empty() {
            return None;
        }
        let mut batch = super::destroy_batch::DestroyBatch::new(Arc::clone(self), entries, reason);
        batch.hold(claim);
        Some(
            self.release_queue
                .submit_coordinator(move || Box::pin(batch.run())),
        )
    }

    /// Extracts only the final lifecycle owner; shared leases do not destroy a master.
    pub(crate) async fn destroy_entry(
        &self,
        entry: EntryOf<R>,
        reason: TeardownReason,
    ) -> Result<(), Error> {
        match self.topology.into_owned_instance(entry) {
            Some(instance) => destroy_within(&self.resource, instance, reason).await,
            None => Ok(()),
        }
    }

    /// Arms every ownership transfer synchronously before the caller may await.
    fn arm_created(
        self: &Arc<Self>,
        created: crate::topology::CreatedEntry<EntryOf<R>>,
        claim: InstanceClaim,
    ) -> (
        EntryCreateGuard<R>,
        Option<Result<ReleaseSubmission, Error>>,
    ) {
        let entry = created.into_entry();
        let active = EntryCreateGuard::new(
            entry,
            claim,
            Arc::clone(self),
            Arc::clone(&self.release_queue),
        );
        let receipt = self.queue_retired_entries();
        (active, receipt)
    }

    fn queue_retired_entries(self: &Arc<Self>) -> Option<Result<ReleaseSubmission, Error>> {
        let (entries, blocked) = self.retained.drain_retired().into_parts();
        if let Some(blocked) = blocked {
            tracing::debug!(
                resource.key = %crate::key_of::<R>(),
                reason = ?blocked.reason(),
                "retained cleanup left fenced generations in the backlog"
            );
        }
        if entries.is_empty() {
            return None;
        }
        let mut batch = super::destroy_batch::DestroyBatch::new(
            Arc::clone(self),
            Vec::new(),
            TeardownReason::Evicted,
        );
        batch.extend_retained(entries);
        Some(
            self.release_queue
                .submit_coordinator(move || Box::pin(batch.run())),
        )
    }

    /// Builds a guard owning the exact entry checked out by this acquire.
    fn build_guard(
        self: &Arc<Self>,
        entry: EntryCreateGuard<R>,
        checkout_epoch: u64,
        permit: Option<OwnedSemaphorePermit>,
        generation: u64,
        metrics: Option<ResourceOpsMetrics>,
    ) -> ResourceGuard<R> {
        let identity = crate::guard::GuardIdentity {
            resource_key: crate::key_of::<R>(),
            topology_tag: self.topology.tag(),
        };
        ResourceGuard::new(
            Arc::clone(self),
            entry.defuse(),
            checkout_epoch,
            permit,
            generation,
            metrics,
            identity,
        )
    }

    /// Advances the credential-revoke fence so every return-to-idle path
    /// destroys (never recycles or admits) an instance authenticated with the
    /// now-revoked credential.
    ///
    /// Called synchronously by `Manager::revoke_slot` in phase 1, before the
    /// revoke hook is dispatched — the same pre-`.await` discipline as
    /// [`taint`](ManagedResource::taint). The fence lives on the framework store, so this
    /// is store-owned for every topology (a no-op for topologies whose store
    /// stays empty, e.g. Resident).
    pub(crate) fn bump_revoke_epoch(&self) {
        self.store.bump_revoke_epoch();
    }

    /// Creates one fresh entry and cancel-safely deposits it into the
    /// framework store — the shared create→guard→deposit-fence step
    /// [`warmup`](Self::warmup) and [`refill_min_idle`](Self::refill_min_idle)
    /// (both headroom-rechecking) drive per attempt, so the cancel-safety
    /// and revoke-fence contract is written and tested once.
    ///
    /// The revoke epoch is snapshotted *before* `create_entry` even runs
    /// (`created_epoch`, outside any lock), then compared against the
    /// **live** epoch under the idle lock at deposit time via
    /// `InstanceStore::deposit_fresh_locked` — so a revoke that lands
    /// mid-create (after the snapshot, before the deposit) is detected as a
    /// stale `created_epoch` and the entry is destroyed instead of admitted.
    ///
    /// Returns `Ok(true)` if the entry was admitted to the idle store,
    /// `Ok(false)` if the deposit-time epoch fence evicted it instead (a
    /// revoke raced this create — a legitimate, retry-worthy outcome, not a
    /// failure) or the one instance of a single-instance row is still open,
    /// or `Err(_)` if `Provider::create` itself failed (the
    /// caller should stop attempting further creates this pass rather than
    /// hammer a backend that just started failing).
    ///
    /// # Cancel safety
    ///
    /// The created-but-not-yet-deposited entry is armed in an
    /// [`EntryCreateGuard`] before the idle-lock await, so a drop of this
    /// future — including the author-hook ceiling timeout
    /// `Manager::warmup_pool` wraps `warmup` in, or the reaper task being
    /// cancelled mid-refill on shutdown — schedules an async
    /// `Provider::destroy` via the [`ReleaseQueue`] instead of leaking the
    /// instance. The guard is defused only once the lock is held and the
    /// fenced deposit runs synchronously to completion.
    async fn create_and_deposit_one(
        self: &Arc<Self>,
        ctx: &ResourceContext,
        admitted: &AdmittedConfig<R::Config>,
    ) -> Result<bool, Error> {
        if self.store.is_closed() {
            return Ok(false);
        }
        // Never waits: the instance in the way may be one this very sweep is
        // about to close, or one in use for hours.
        let claim = if self.topology.single_instance() {
            let Some(claim) = self.sole_instance.try_claim() else {
                return Ok(false);
            };
            claim
        } else {
            InstanceClaim::default()
        };
        let created_epoch = self.store.stamp_epoch();
        let _retirement = RetiredEntriesGuard(Arc::clone(self));
        // Warmup and refill create through here: the instance gets the
        // row's limit (and the topology the stored config fingerprint)
        // exactly as one created on acquire does.
        let ctx = ctx.for_row(&self.rate_limiter, admitted.fingerprint());
        let created = self
            .topology
            .create_entry(&self.resource, admitted.config(), &ctx, &self.retained)
            .await?;
        // Cancel-safety: arm the guard before the idle-lock await below — a
        // cancellation landing there must destroy the just-created instance,
        // not drop it silently.
        let (cancel_guard, retirement) = self.arm_created(created, claim);
        // Maintenance must never await a job on its own cleanup queue:
        // terminal row cleanup may be waiting for this sweep to finish.
        if let Some(retirement) = retirement {
            Self::detach_cleanup_submission(retirement);
        }
        let mut idle = self.store.lock_idle().await;
        let outcome = self.offer_idle(cancel_guard.defuse(), |entry| {
            self.store
                .deposit_fresh_locked(&mut idle, entry, created_epoch)
        });
        // Release the idle lock before any teardown await — the evict
        // destroy must not block checkout/return.
        drop(idle);
        self.announce_idle();
        match outcome {
            Ok(()) => Ok(true),
            Err(owned) => {
                Self::detach_cleanup_submission(self.queue_destroy(owned, TeardownReason::Evicted));
                Ok(false)
            },
        }
    }

    /// Pre-warms the store by creating + depositing `warmup_target` entries
    /// (fenced) at registration, as the topology's
    /// [`warmup_strategy`](Topology::warmup_strategy) says: not at all, one
    /// at a time, concurrently, or one at a time with a delay between
    /// creates. Returns the number admitted.
    ///
    /// Every create first checks live-instance headroom, as
    /// [`refill_min_idle`](Self::refill_min_idle) does: idle entries,
    /// in-flight acquires and leases, and warmup creates still running
    /// together never exceed the store's capacity, so a warmup racing
    /// acquires cannot push the pool past its hard cap. The caller holds one
    /// in-flight count for the warmup itself ([`Manager::warmup_pool`] and
    /// the background warmup on resolved registration both do), which is
    /// not counted against the headroom. Each create also holds one of the
    /// topology's checkout permits ([`try_reserve`](Topology::try_reserve)),
    /// exactly as an acquire does, until its entry is deposited: an acquire
    /// cannot take that capacity meanwhile and create beside it, so the cap
    /// holds against acquires too, not only against a count read earlier.
    /// With no permit free the warmup stops, as the pool is at capacity. The
    /// check and the reservation happen together under one lock, so
    /// concurrent warmup creates never pass on the same stale count. `Parallel` runs at most
    /// [`MAX_PARALLEL_WARMUP`] creates at once.
    ///
    /// Each create is bounded and isolated by the author-hook ceiling on
    /// its own; the stagger interval between creates is not part of that
    /// budget. The first hook that panics or overruns stops the warmup with
    /// its [`HookFault`](crate::hook_guard::HookFault); entries already
    /// deposited stay.
    ///
    /// Every create is a unit of work of its own: a strict row reads its
    /// bound credentials immediately before each create
    /// ([`credentials_admit_creation`](Self::credentials_admit_creation)),
    /// after the stagger pause and the capacity reservation, and the first
    /// refusal stops the warmup.
    ///
    /// [`Manager::warmup_pool`]: crate::Manager::warmup_pool
    ///
    /// # Cancel safety
    ///
    /// See [`create_and_deposit_one`](Self::create_and_deposit_one);
    /// every concurrent create is its own cancel-safe create→deposit step.
    pub(crate) async fn warmup(
        self: &Arc<Self>,
        ctx: &ResourceContext,
    ) -> Result<usize, crate::hook_guard::HookFault> {
        self.warmup_admitted(ctx, move || self.credentials_admit_creation())
            .await
    }

    /// [`warmup`](Self::warmup) with the per-create credential admission
    /// supplied by the caller: `admit` runs immediately before each create
    /// and `false` stops the warmup without creating. An explicit
    /// [`Manager::warmup_pool`] applies what each read sees to the row's
    /// credential gate; the background warmup does not.
    ///
    /// [`Manager::warmup_pool`]: crate::Manager::warmup_pool
    pub(crate) async fn warmup_admitted<A, AFut>(
        self: &Arc<Self>,
        ctx: &ResourceContext,
        admit: A,
    ) -> Result<usize, crate::hook_guard::HookFault>
    where
        A: Fn() -> AFut,
        AFut: Future<Output = bool>,
    {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::topology::pooled::config::WarmupStrategy;

        let admitted = self.admitted_config();
        let mut target = self.topology.warmup_target(admitted.config());
        if let Some(capacity) = self.store.capacity() {
            target = target.min(capacity);
        }
        if target == 0 {
            return Ok(0);
        }
        // One warmup of this row at a time: the running-create count below
        // is this warmup's own, so a second one must not count beside it.
        let _one_warmup = self.maintenance.warmup.lock().await;
        // Creates started and not yet deposited, so concurrent creates count
        // against the headroom before their entries reach the store; the
        // lock makes checking and reserving one step.
        let running = AtomicUsize::new(0);
        let deciding = tokio::sync::Mutex::new(());
        // A failed create stops the warmup: attempts not yet started give
        // up, so a backend that is down is not asked `target` times.
        let failed = std::sync::atomic::AtomicBool::new(false);
        let attempt = |pause: Option<std::time::Duration>| {
            let (running, deciding, failed, config, admit) =
                (&running, &deciding, &failed, &*admitted, &admit);
            async move {
                if let Some(pause) = pause {
                    self.pause_warmup(pause).await;
                }
                // A revoke taints the row: its credential is going, so no
                // instance is created with it, and the revoke's drain does
                // not wait on this warmup. A row that does not accept
                // acquires yet (its credentials are still being reread) or
                // any more (it is draining) builds nothing either; the
                // maintenance refill fills its floor once it is ready. A
                // credential-suspended row is left to `admit` below: an
                // explicit warmup's read may reopen it.
                if failed.load(Ordering::Acquire)
                    || self.is_tainted()
                    || !self.status().phase.is_accepting()
                    || self.store.is_closed()
                {
                    return Ok(None);
                }
                // The create holds a checkout permit, as an acquire's does,
                // until its entry is deposited: an acquire racing it cannot
                // take that capacity and create beside it.
                let _permit = {
                    let _deciding = deciding.lock().await;
                    let Ok(ticket) = self
                        .topology
                        .try_reserve(crate::topology::store::StoreView::new(&self.store))
                    else {
                        return Ok(None);
                    };
                    if self.warmup_headroom(running.load(Ordering::Acquire)).await == 0 {
                        return Ok(None);
                    }
                    running.fetch_add(1, Ordering::AcqRel);
                    ticket.into_permit()
                };
                // Creating is a unit of work of its own: the credential
                // read comes last before the create, so a block committed
                // after an earlier create's read still stops this one.
                if !admit().await || !self.accepts_new_instances() {
                    running.fetch_sub(1, Ordering::AcqRel);
                    failed.store(true, Ordering::Release);
                    return Ok(None);
                }
                // SAFETY (unwind): an entry being built is held by its
                // `EntryCreateGuard` (destroyed on unwind) and is deposited
                // into the fenced store before this step returns, so a
                // caught panic leaves no torn state.
                let outcome = crate::hook_guard::guard_author_hook(
                    crate::hook_guard::DEFAULT_AUTHOR_HOOK_CEILING,
                    self.create_and_deposit_one(ctx, config),
                )
                .await;
                running.fetch_sub(1, Ordering::AcqRel);
                if matches!(outcome, Ok(Err(_))) {
                    failed.store(true, Ordering::Release);
                }
                outcome.map(Some)
            }
        };
        let mut created = 0usize;
        match self.topology.warmup_strategy() {
            WarmupStrategy::None => return Ok(0),
            WarmupStrategy::Parallel => {
                let mut creates = stream::iter(0..target)
                    .map(|_| attempt(None))
                    .buffer_unordered(MAX_PARALLEL_WARMUP);
                while let Some(outcome) = creates.next().await {
                    match outcome? {
                        Some(Ok(true)) => created += 1,
                        Some(Err(error)) => tracing::warn!(
                            key = %crate::key_of::<R>(),
                            error.kind = ?error.kind(),
                            "parallel warmup: create_entry failed"
                        ),
                        Some(Ok(false)) | None => {},
                    }
                }
            },
            strategy @ (WarmupStrategy::Sequential | WarmupStrategy::Staggered { .. }) => {
                let interval = match strategy {
                    WarmupStrategy::Staggered { interval } => Some(interval),
                    _ => None,
                };
                for index in 0..target {
                    let pause = interval.filter(|_| index > 0);
                    match attempt(pause).await? {
                        Some(Ok(true)) => created += 1,
                        Some(Ok(false)) => {},
                        Some(Err(error)) => {
                            tracing::warn!(
                                key = %crate::key_of::<R>(),
                                error.kind = ?error.kind(),
                                created,
                                "warmup: create_entry failed, stopping early"
                            );
                            break;
                        },
                        // No headroom: acquires hold the rest of the pool.
                        None => break,
                    }
                }
            },
        }
        if created > 0 {
            tracing::info!(key = %crate::key_of::<R>(), created, target, "resource warmup complete");
        }
        Ok(created)
    }

    /// Sleeps `pause` between staggered creates, cut short once the row is
    /// tainted or closed, so a revoke never waits out a stagger interval.
    async fn pause_warmup(self: &Arc<Self>, pause: std::time::Duration) {
        const STEP: std::time::Duration = std::time::Duration::from_millis(50);
        let until = tokio::time::Instant::now() + pause.min(crate::deadline::UNBOUNDED_HORIZON);
        while !self.is_tainted() && !self.store.is_closed() {
            let now = tokio::time::Instant::now();
            if now >= until {
                return;
            }
            tokio::time::sleep((until - now).min(STEP)).await;
        }
    }

    /// Instances the store can still take: capacity minus idle entries,
    /// in-flight work other than the caller's own warmup, and `running`
    /// creates. Unbounded for a topology with no capacity.
    async fn warmup_headroom(self: &Arc<Self>, running: usize) -> usize {
        let Some(capacity) = self.store.capacity() else {
            return usize::MAX;
        };
        let idle = self.store.len().await;
        let in_flight = self.outstanding(1);
        capacity.saturating_sub(idle + in_flight + running)
    }

    /// Reaper-tick min-idle floor refill (HikariCP `minimumIdle`
    /// topping-off). After [`run_maintenance`](Self::run_maintenance) evicts
    /// TTL/idle-expired/stale-fingerprint entries, the idle queue can sit
    /// below `warmup_target` until the next caller-driven acquire creates
    /// one on demand. This closes that gap proactively from the maintenance
    /// side, reusing [`create_and_deposit_one`](Self::create_and_deposit_one)
    /// — the exact cancel-safe create→deposit step [`warmup`](Self::warmup)
    /// drives in a fixed-count batch — one attempt at a time instead.
    ///
    /// **Bounded by live-instance headroom, not just the idle floor,
    /// rechecked before every attempt.** The naive `warmup_target -
    /// idle_len` deficit ignores currently checked-out leases; under
    /// sustained full load (idle empty, every permit leased) that would
    /// create `min_size` extra instances on top of the `max_size` already
    /// checked out. The refill instead loops **at most `deficit` times**
    /// (`deficit` sampled once at tick start — a fixed attempt cap, never a
    /// retry-until-filled loop that could spin against a revoke-racing
    /// backend), and **before every one of those attempts** re-reads
    /// `idle_len` + `in_flight` and re-derives headroom
    /// (`store.capacity() - (idle_len + in_flight)`) fresh, stopping the
    /// moment headroom hits zero. This shrinks the overshoot window from
    /// "the whole batch's worth of concurrent-acquire races" (checked once,
    /// then blindly creating `bounded_deficit` entries) down to "one
    /// create's worth" (rechecked immediately before each one) — still not a
    /// hard, race-free guarantee (a concurrent acquire can still land in the
    /// gap between *this* attempt's headroom read and its own deposit), but
    /// bounded to a single in-flight create rather than the full batch.
    ///
    /// **Gated on the recovery gate.** When a [`RecoveryGate`](crate::recovery::gate::RecoveryGate)
    /// is attached and its state is anything other than
    /// [`GateState::Idle`](crate::recovery::gate::GateState::Idle) (a
    /// recovery attempt is in progress, backed off, or permanently failed),
    /// this is a no-op for the tick: creating replacement entries against a
    /// backend the gate itself has already flagged unhealthy would recreate
    /// the exact thundering-herd the gate exists to prevent, just from the
    /// maintenance side instead of the acquire side. A resource with no gate
    /// attached always refills. This check is a plain non-blocking read
    /// ([`RecoveryGate::state`](crate::recovery::gate::RecoveryGate::state)
    /// loads an `ArcSwap`) — no ticket is taken, so a healthy refill never
    /// contends with an in-flight acquire's own gate admission.
    ///
    /// # Cancel safety
    ///
    /// Identical to [`warmup`](Self::warmup) — see
    /// [`create_and_deposit_one`](Self::create_and_deposit_one). The reaper
    /// task being cancelled mid-refill (e.g. `graceful_shutdown`) destroys
    /// any in-flight entry via the [`ReleaseQueue`] instead of leaking it;
    /// entries already deposited stay in the store.
    pub(crate) async fn refill_min_idle(self: &Arc<Self>, ctx: &ResourceContext) -> usize {
        // A revoked (tainted) row creates nothing more with its credential,
        // and a row that does not accept acquires builds nothing they could
        // take.
        if !self.accepts_new_instances() {
            return 0;
        }
        if let Some(gate) = &self.recovery_gate
            && !matches!(gate.state(), crate::recovery::gate::GateState::Idle)
        {
            return 0;
        }
        let admitted = self.admitted_config();
        let target = self.topology.warmup_target(admitted.config());
        if target == 0 {
            return 0;
        }
        let idle_before = self.store.len().await;
        let deficit = target.saturating_sub(idle_before);
        if deficit == 0 {
            return 0;
        }
        let mut created = 0usize;
        for _ in 0..deficit {
            // Recompute headroom fresh before every attempt — see the doc
            // above for why this is bounded to `deficit` attempts total
            // rather than looping until `target` is actually reached.
            let idle_now = self.store.len().await;
            let in_flight = self.outstanding(0);
            let headroom = match self.store.capacity() {
                Some(cap) => cap.saturating_sub(idle_now + in_flight),
                // Unbounded topology: the outer `deficit`-attempt cap is the
                // only limit that applies.
                None => usize::MAX,
            };
            if headroom == 0 || !self.accepts_new_instances() {
                break;
            }
            // Creating is a unit of work of its own: a strict row reads its
            // bound credentials before every create and stops at the first
            // refusal, so a block committed mid-pass stops the next create.
            if !self.credentials_admit_creation().await {
                break;
            }
            // SAFETY (unwind): as in `warmup_admitted` — an entry being built
            // is held by its `EntryCreateGuard`, so a caught panic leaves no
            // torn state.
            let outcome = crate::hook_guard::guard_author_hook(
                REFILL_CREATE_CEILING,
                self.create_and_deposit_one(ctx, &admitted),
            )
            .await;
            match outcome {
                Ok(Ok(true)) => created += 1,
                Ok(Ok(false)) => {}, // deposit-time eviction (revoke race) — this attempt is spent
                Err(fault) => {
                    fault.observe(&crate::key_of::<R>(), "refill");
                    break;
                },
                Ok(Err(e)) => {
                    tracing::warn!(
                        key = %crate::key_of::<R>(),
                        error.kind = ?e.kind(),
                        created,
                        target,
                        "refill_min_idle: create_entry failed, stopping early"
                    );
                    break;
                },
            }
        }
        if created > 0 {
            tracing::debug!(
                key = %crate::key_of::<R>(),
                created,
                deficit,
                idle_before,
                target,
                "resource maintenance: refilled min-idle floor"
            );
        }
        created
    }

    /// Runs one background maintenance sweep over the framework store.
    ///
    /// Three arms, all under the idle lock (atomic against checkout/return):
    /// - the **revoke** arm — [`crate::topology::store::InstanceStore::evict_stale`] evicts entries whose
    ///   checkout epoch is behind the live counter (framework-owned fence);
    /// - the **non-revoke** arm — [`crate::topology::store::InstanceStore::retain`] over the topology's
    ///   [`idle_evictable`](Topology::idle_evictable) predicate
    ///   (fingerprint / max-lifetime / idle-timeout);
    /// - the **health-probe** arm — [`probe_idle_entries`](Self::probe_idle_entries)
    ///   runs [`Provider::check`] over idle entries, but **only on sweeps where
    ///   the resource's [`CheckCost`](crate::CheckCost) cadence is due**, so an
    ///   expensive check is not run every sweep.
    ///
    /// Transfers evicted entries to one owned teardown batch without awaiting
    /// its receipt. The manager joins maintenance before publishing terminal
    /// queue work. Returns the number evicted, not completed teardowns.
    ///
    /// Complexity: O(n) over the idle queue (average and worst case), bounded
    /// by the store's configured idle capacity; the probe arm adds at most one
    /// `check` per idle entry on a due sweep.
    pub(crate) async fn run_maintenance(self: &Arc<Self>) -> usize {
        use std::sync::atomic::Ordering;

        let stale = self.store.evict_stale().await;
        let mut to_destroy = super::destroy_batch::DestroyBatch::new(
            Arc::clone(self),
            stale,
            TeardownReason::Evicted,
        );
        let nonrevoke = self
            .store
            .retain(|entry, _epoch| {
                if let Ok(evict) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.topology.idle_evictable(entry)
                })) {
                    evict
                } else {
                    crate::hook_guard::HookFault::Panicked
                        .observe(&crate::key_of::<R>(), "idle_evictable");
                    true
                }
            })
            .await;
        to_destroy.extend(nonrevoke);
        if !to_destroy.is_empty() {
            to_destroy.hold(self.unpark_claim());
        }

        // Cost-aware health probe: only run `check` over idle entries on sweeps
        // where the resource's check cost says it is due (Cheap every sweep,
        // Expensive every 16th), so a network-round-trip check is not run on
        // every sweep over a pool of idle connections.
        let sweep = self.maintenance_sweeps.fetch_add(1, Ordering::Relaxed) + 1;
        let cadence = self.resource.check_cost().probe_every_n_sweeps();
        let mut probe_evicted = 0;
        // A credential-suspended row keeps its idle entries for reuse on
        // reopen but never probes them: a health check authenticates, and
        // nothing may run on the row outside a current admission generation.
        // Stale and lifetime eviction above still apply.
        if cadence != 0 && sweep.is_multiple_of(cadence) && !self.admission.is_suspended() {
            let failed = self.probe_idle_entries().await;
            probe_evicted = failed.len();
            to_destroy.append(failed);
        }

        let evicted = to_destroy.len();
        if evicted > 0 {
            Self::detach_cleanup_submission(
                self.release_queue
                    .submit_coordinator(move || Box::pin(to_destroy.run())),
            );
            tracing::debug!(
                evicted,
                probe_evicted,
                "resource maintenance: evicted idle/expired/unhealthy entries"
            );
        }
        evicted
    }

    /// Health-probes every idle entry via [`Provider::check`], removing and
    /// returning the entries that fail so the caller destroys them.
    ///
    /// # Fence-preserving, non-blocking probe
    ///
    /// The idle lock is taken repeatedly, but only ever briefly, and never
    /// across a `check` await:
    ///
    /// 1. **Drain a batch** — take at most [`PROBE_CONCURRENCY`] idle entries
    ///    this sweep has not visited, coldest first, under the lock, then
    ///    release it. Bounding the drain to one batch
    ///    (rather than the whole idle queue in one shot) bounds the transient
    ///    "outside the idle store" overshoot to [`PROBE_CONCURRENCY`]
    ///    entries: a concurrent acquire during this window may create a
    ///    fresh instance instead of reusing one of the drained ones, so the
    ///    live-instance count can transiently exceed the topology's cap by up
    ///    to [`PROBE_CONCURRENCY`] — never by the whole idle queue (which, at
    ///    a large `max_size`, would otherwise let one sweep drive the pool to
    ///    roughly 2x its configured cap against the backend). Holding the
    ///    lock across every check instead would remove the overshoot but
    ///    reintroduce the head-of-line-blocking bug this probe design avoids:
    ///    a single slow/expensive `check` blocking every concurrent
    ///    checkout/return for the sweep's duration.
    /// 2. **Check the batch outside the lock**, then **return** each entry
    ///    whose check passed to its place in the queue through
    ///    [`InstanceStore::return_probed_locked`](crate::topology::store::InstanceStore::return_probed_locked),
    ///    which shares the epoch fence of every other return: it re-reads the
    ///    live revoke epoch under the *re-taken* lock and evicts (never
    ///    re-queues) an entry whose checkout epoch has fallen behind — i.e. an
    ///    entry revoked *while the probe was running*. A plain
    ///    `*idle = survivors` write-back is **forbidden**: it would bypass the
    ///    fence and resurrect a since-revoked entry into the idle queue.
    /// 3. **Repeat** for the next batch, until this sweep's target count (the
    ///    idle-queue length sampled once at sweep start — see below) has been
    ///    drained or the queue empties early.
    ///
    /// Checks within a batch run **outside** the lock, with bounded
    /// concurrency ([`PROBE_CONCURRENCY`]) — checkout/return proceed freely
    /// against the (temporarily probe-owned) batch while its author `check`
    /// calls, each individually bound + panic-isolated through
    /// [`hook_guard::guard_author_hook`](crate::hook_guard::guard_author_hook),
    /// are in flight. The cost-aware cadence in
    /// [`run_maintenance`](Self::run_maintenance) is what bounds how often this
    /// runs, so an expensive `check` does not block the pool every sweep.
    ///
    /// The sweep probes exactly the entries present when it started (sampled
    /// once via `store.len()`), not however many keep cycling through the
    /// idle queue while it runs — an entry returned mid-sweep waits for the
    /// next maintenance tick. This bounds the number of batches to
    /// `ceil(initial_len / PROBE_CONCURRENCY)` regardless of concurrent
    /// churn, instead of the loop chasing a moving target.
    ///
    /// Complexity: O(n) checks over the sampled idle-queue length (average
    /// and worst case), bounded by the store's configured idle capacity; at
    /// most [`PROBE_CONCURRENCY`] run concurrently within a batch, and at
    /// most [`PROBE_CONCURRENCY`] entries sit outside the idle store at once
    /// across the whole sweep.
    ///
    /// # Cancel safety
    ///
    /// Every drained entry is armed in an [`EntryCreateGuard`] the instant it
    /// leaves the idle lock — the same guard [`create_and_deposit_one`](Self::create_and_deposit_one)
    /// uses for a freshly created entry — and stays armed for the whole
    /// batch of concurrent `check` awaits, defusing only once its outcome is
    /// classified. A reaper task aborted mid-probe (`graceful_shutdown`
    /// racing the background maintenance task) therefore destroys every
    /// still-in-flight entry via the [`ReleaseQueue`] instead of dropping it
    /// silently — this closes the batch-wide exposure the plain-local shape
    /// had before the drain became fenced per batch.
    async fn probe_idle_entries(self: &Arc<Self>) -> super::destroy_batch::DestroyBatch<R> {
        let key = crate::key_of::<R>();
        let mut failed = super::destroy_batch::DestroyBatch::new(
            Arc::clone(self),
            Vec::new(),
            TeardownReason::Evicted,
        );

        // Sample the sweep's target count once — see the "Fence-preserving"
        // doc above for why this bounds the loop to a fixed number of
        // batches instead of chasing entries returned mid-sweep.
        let mut remaining = self.store.len().await;
        // Survivors this sweep already put back; the store uses it to find
        // the entries the sweep has not visited yet.
        let mut probed = 0;

        while remaining > 0 {
            let batch_size = remaining.min(PROBE_CONCURRENCY);

            // 1. Drain at most `batch_size` entries under a brief lock — see
            //    the "Fence-preserving" doc above. Arm each entry in an
            //    `EntryCreateGuard` immediately (see "Cancel safety" above)
            //    — never a plain local across the check awaits below.
            let batch: Vec<(EntryCreateGuard<R>, u64)> = {
                let mut idle = self.store.lock_idle().await;
                self.store
                    .take_unprobed_locked(&mut idle, batch_size, probed)
                    .into_iter()
                    .map(|stored| {
                        let guard = EntryCreateGuard::new(
                            stored.entry,
                            self.unpark_claim(),
                            Arc::clone(self),
                            Arc::clone(&self.release_queue),
                        );
                        (guard, stored.checkout_epoch)
                    })
                    .collect()
            };

            let drained = batch.len();
            if drained == 0 {
                // The queue emptied early (concurrent checkouts raced ahead
                // of this sweep) — nothing left to probe this tick.
                break;
            }
            remaining -= drained;

            // 2. Run every check in this batch OUTSIDE the lock, bounded
            //    concurrency. `buffered` keeps the queue order for the return.
            let checked = stream::iter(batch)
                .map(|(mut guard, checkout_epoch)| async move {
                    // Route the author's `check` through the bound+isolate
                    // chokepoint like every other author hook: a probe that
                    // hangs is cut at the ceiling and a panicking probe is
                    // caught, never wedging or crashing the reaper.
                    //
                    // SAFETY (unwind): the only state alive across the
                    // guarded await is `guard` (owned, already popped off
                    // the queue, not shared with any other task); a caught
                    // panic leaves it intact and this closure returns it to
                    // the caller for classification, so no partial/torn
                    // state survives.
                    let outcome = crate::hook_guard::guard_author_hook(
                        crate::hook_guard::DEFAULT_AUTHOR_HOOK_CEILING,
                        self.resource
                            .check(self.topology.entry_instance(guard.entry_mut())),
                    )
                    .await;
                    (guard, checkout_epoch, outcome)
                })
                .buffered(PROBE_CONCURRENCY)
                .collect::<Vec<_>>()
                .await;

            // 3. Classify: a survivor goes back through the epoch-fenced
            //    return path (never a direct write-back); everything else is
            //    collected for the caller to destroy. `defuse` disarms the
            //    cancel-safety guard only once the entry is handed to one of
            //    those two framework-owned paths, so survivors stay armed
            //    while this waits for the idle lock.
            let mut survivors = Vec::with_capacity(checked.len());
            for (guard, checkout_epoch, outcome) in checked {
                match outcome {
                    Ok(Ok(())) => survivors.push((guard, checkout_epoch)),
                    // The check ran and reported the instance unhealthy — evict.
                    Ok(Err(_)) => failed.push_owned(guard.defuse()),
                    // The check hung past the ceiling or panicked —
                    // bounded/caught by the framework; treat as unhealthy
                    // and evict.
                    Err(fault) => {
                        fault.observe(&key, "probe");
                        failed.push_owned(guard.defuse());
                    },
                }
            }
            if survivors.is_empty() {
                continue;
            }
            let mut idle = self.store.lock_idle().await;
            let mut returned = 0;
            for (guard, checkout_epoch) in survivors {
                // `Evict` here means a revoke landed while this entry was
                // mid-probe (or the store's capacity was reached by concurrent
                // returns while the batch sat drained): destroy it, never
                // re-admit.
                match self.offer_idle(guard.defuse(), |entry| {
                    self.store
                        .return_probed_locked(&mut idle, entry, checkout_epoch, probed)
                }) {
                    Ok(()) => returned += 1,
                    Err(owned) => failed.push_owned(owned),
                }
            }
            drop(idle);
            self.announce_idle();
            probed += returned;
        }
        failed
    }
}

/// Once an acquire spent this long on idle entries it rejected, it tries no
/// further one and creates. The entry that crosses the line is still judged to
/// its end, so the total can reach this plus one more health check, or plus a
/// credential refresh hook, which has a longer limit of its own.
const IDLE_REJECTION_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// Backstop for one create of the maintenance refill.
///
/// The topology's own create timeout is the real bound, and refill is where a
/// pool whose instances take longer to open than
/// [`DEFAULT_AUTHOR_HOOK_CEILING`](crate::hook_guard::DEFAULT_AUTHOR_HOOK_CEILING)
/// gets filled, since nobody waits for it. This only frees the sweep of a
/// custom topology that has no timeout.
const REFILL_CREATE_CEILING: std::time::Duration = std::time::Duration::from_mins(10);

/// Upper bound on concurrently in-flight [`Provider::check`] calls during a
/// single [`ManagedResource::probe_idle_entries`] sweep, and also the size of
/// each batch [`probe_idle_entries`](ManagedResource::probe_idle_entries)
/// drains from the idle store at a time.
///
/// A fixed, modest cap rather than "all idle entries at once": the idle
/// queue size tracks the topology's capacity (e.g. `PoolConfig::max_size`),
/// which can be large, and an unbounded fan-out would let one maintenance
/// sweep open that many concurrent `check` calls against the backend (a
/// connection-storming health-check burst) *and* pull that many entries out
/// of the idle store at once, letting concurrent acquires create up to that
/// many extra instances against the topology's cap. Probing is a background,
/// off-hot-path sweep, so trading a little probe latency for both a bounded
/// backend load and a bounded live-instance overshoot is the right default.
const PROBE_CONCURRENCY: usize = 8;

/// Most warmup creates [`ManagedResource::warmup`] runs at once for
/// [`Parallel`](crate::topology::pooled::config::WarmupStrategy::Parallel):
/// the target comes from operator configuration, and a large one must not
/// materialize one pending create per requested entry.
pub(crate) const MAX_PARALLEL_WARMUP: usize = 16;

/// The release teardown future a guard's drop schedules: run the topology's
/// `on_release` reset, then either return the entry to the framework store
/// (under the revoke-epoch fence) or destroy it.
///
/// # Atomicity (revoke fence)
///
/// `on_release` (reset / recycle) runs **first**; the entry is handed to
/// [`crate::topology::store::InstanceStore::return_entry`] **last**, which re-reads the live revoke epoch
/// under the idle lock before pushing. So a revoke landing during a parking
/// `on_release` still evicts on return — the under-lock compare-then-push is the
/// fence, identical to the historical pool recycle `Keep` arm.
///
/// Every arm that destroys holds the entry's claim until the destroy ended.
/// While an `on_release` runs, entry and claim are armed in an
/// [`EntryCreateGuard`]: a hook that panics or hangs past the queue's limit
/// drops this future, and the instance is still destroyed.
pub(crate) async fn release_entry<R>(
    managed: Arc<ManagedResource<R>>,
    (entry, claim): OwnedEntry<R>,
    checkout_epoch: u64,
    tainted: bool,
    metrics: Option<ResourceOpsMetrics>,
) -> Result<(), Error>
where
    R: Provider,
    R::Topology: Topology<R>,
{
    // Recycle-vs-discard observability (ADR-0093 Tier-4): exactly one
    // outcome is recorded per release — `Recycled` only on the clean
    // return-to-store arm, `Discarded` on every teardown path (tainted,
    // reset error, evict-on-return, non-pooling / `Drop` decision). The
    // `record` helper makes the `Option<metrics>` no-op explicit and keeps
    // the no-double-count discipline local to one call per arm.
    let record = |outcome: RecycleOutcome| {
        if let Some(m) = &metrics {
            m.record_recycle_outcome(outcome);
        }
    };

    if managed.store.is_closed() {
        record(RecycleOutcome::Discarded);
        return managed.destroy_entry(entry, TeardownReason::Shutdown).await;
    }

    // Tainted lease — destroy immediately, never recycle. Taint is set by the
    // credential-revoke fan-out, so this is the revoke teardown path.
    if tainted {
        record(RecycleOutcome::Discarded);
        return managed.destroy_entry(entry, TeardownReason::Revoked).await;
    }

    // Topology reset / recycle decision (runs before the store fence).
    let mut armed = EntryCreateGuard::new(
        entry,
        claim,
        Arc::clone(&managed),
        Arc::clone(&managed.release_queue),
    );
    let keep = match managed
        .topology
        .on_release(armed.entry_mut(), &managed.resource)
        .await
    {
        Ok(keep) => keep,
        Err(e) => {
            // Reset failed — destroy. Surface the reset error (so an awaited
            // `release()` sees the failed teardown) once the entry is torn down.
            record(RecycleOutcome::Discarded);
            let (entry, _claim) = armed.defuse();
            let destroy = managed.destroy_entry(entry, TeardownReason::Released).await;
            return destroy.and(Err(e));
        },
    };

    if keep && managed.topology.pools() {
        // FENCE: the return re-reads the revoke epoch under the idle lock.
        let mut idle = managed.store.lock_idle().await;
        let outcome = managed.offer_idle(armed.defuse(), |entry| {
            managed
                .store
                .return_entry_locked(&mut idle, entry, checkout_epoch)
        });
        drop(idle);
        managed.announce_idle();
        match outcome {
            Ok(()) => {
                record(RecycleOutcome::Recycled);
                Ok(())
            },
            Err((entry, _claim)) => {
                record(RecycleOutcome::Discarded);
                managed.destroy_entry(entry, TeardownReason::Evicted).await
            },
        }
    } else {
        // Non-pooling topology (Resident / permit-only) or a `Drop` decision:
        // the released entry is destroyed, never pooled.
        record(RecycleOutcome::Discarded);
        let (entry, _claim) = armed.defuse();
        managed.destroy_entry(entry, TeardownReason::Released).await
    }
}

/// Cancel-safety guard for the framework acquire loop's create-then-prepare
/// window, generalized over the topology's [`Entry`](Topology::Entry).
///
/// Wraps a freshly checked-out / created entry from the moment it leaves the
/// store/`create_entry` until the [`ResourceGuard`] is built. If the acquire
/// future is cancelled in that window (`tokio::select!` / timeout), `Drop`
/// schedules an async `destroy(into_owned_instance(entry))` on the [`ReleaseQueue`] —
/// without this, only the instance's *sync* `Drop` runs and the server-side
/// resource (DB session, OS handle) leaks. The `cancel-drop` regression test
/// guards this.
///
/// Call [`defuse`](Self::defuse) once the guard is safely built; it consumes
/// the guard by value, so the borrow checker forbids any use after `defuse` and
/// the `Drop` never runs against a defused entry.
pub(super) struct EntryCreateGuard<R>
where
    R: Provider,
    R::Topology: Topology<R>,
{
    /// `None` after [`defuse`](Self::defuse) took it out; `Some(_)` for any
    /// guard a caller can still observe. `Drop` short-circuits on `None`.
    entry: Option<EntryOf<R>>,
    /// Goes wherever the entry goes.
    claim: InstanceClaim,
    /// The managed resource (store + topology + resource) so `Drop` can
    /// `destroy(into_owned_instance(entry))` from the [`ReleaseQueue`].
    managed: Arc<ManagedResource<R>>,
    /// The framework release queue so `Drop` submits the async destroy with the
    /// queue's bounded backpressure + shutdown drain (not an orphan spawn).
    release_queue: Arc<ReleaseQueue>,
}

impl<R> EntryCreateGuard<R>
where
    R: Provider,
    R::Topology: Topology<R>,
{
    /// Creates a new guard wrapping the chosen entry.
    pub(super) fn new(
        entry: EntryOf<R>,
        claim: InstanceClaim,
        managed: Arc<ManagedResource<R>>,
        release_queue: Arc<ReleaseQueue>,
    ) -> Self {
        Self {
            entry: Some(entry),
            claim,
            managed,
            release_queue,
        }
    }

    /// Returns a mutable reference to the wrapped entry for `prepare`.
    ///
    /// `&mut self` keeps this a plain safe borrow: the acquire loop owns the
    /// cancel guard by value and only borrows it mutably here, so the topology
    /// `&self` hook (a distinct object) and this `&mut entry` never alias.
    pub(super) fn entry_mut(&mut self) -> &mut EntryOf<R> {
        // guard-justified: `entry` is `Some(_)` for the guard's whole observable
        // lifetime — it is set in `new` and only taken in `defuse`/`Drop`, both
        // of which consume the guard by value. Reaching `None` here would mean
        // a borrow after `defuse`, which the borrow checker already forbids, so
        // this `unreachable!` documents an unrepresentable state rather than a
        // runtime path.
        self.entry
            .as_mut()
            .unwrap_or_else(|| unreachable!("EntryCreateGuard::entry_mut after defuse"))
    }

    /// Consumes the guard and returns the wrapped entry with its claim.
    ///
    /// After this call the guard is gone; its `Drop` runs against `entry: None`
    /// and short-circuits without scheduling a destroy.
    pub(super) fn defuse(mut self) -> OwnedEntry<R> {
        // guard-justified: `defuse` consumes `self` by value, so the borrow
        // checker forbids calling it twice. `entry` is `Some(_)` for the guard's
        // whole observable lifetime (set in `new`, only taken here or in
        // `Drop`, both consuming), so `take()` cannot be `None` on this path.
        let entry = self
            .entry
            .take()
            .unwrap_or_else(|| unreachable!("EntryCreateGuard defused twice"));
        (entry, std::mem::take(&mut self.claim))
    }
}

impl<R> Drop for EntryCreateGuard<R>
where
    R: Provider,
    R::Topology: Topology<R>,
{
    fn drop(&mut self) {
        let Some(entry) = self.entry.take() else {
            return; // defused — nothing to clean up
        };
        let owned = (entry, std::mem::take(&mut self.claim));
        let managed = Arc::clone(&self.managed);
        tracing::warn!(
            resource_type = std::any::type_name::<R>(),
            "cancel-safety: the owner of an instance was cancelled or \
             panicked — scheduling async destroy via ReleaseQueue"
        );
        // Whatever its owner was doing with the entry did not end, so nobody can
        // vouch for it; the only correct cleanup is destroy.
        let submission = self.release_queue.submit_release(move || {
            Box::pin(managed.destroy_owned(owned, TeardownReason::Evicted))
        });
        match submission {
            Ok(submission) => submission.detach(),
            Err(error) => tracing::warn!(
                error.kind = ?error.kind(),
                resource.key = %crate::key_of::<R>(),
                "cancel-safety destroy submission was rejected after ownership settlement"
            ),
        }
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
