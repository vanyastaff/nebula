//! Resident topology: one retained master at a time, shared by owning lease
//! entries.
//!
//! Only the framework destroys instances. Retiring a master transfers its Arc
//! to framework cleanup; the final lifecycle owner extracts the instance.
//!
//! A reload or a recreate builds a successor master while leases may still
//! hold the displaced one: each guard owns an `Arc` alias, which the retained
//! store does not track, so a displaced master lives until its last guard is
//! released. Such live generations are counted and bounded by
//! [`MAX_LIVE_GENERATIONS`].

use std::{
    marker::PhantomData,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use tokio::sync::RwLock;

use crate::topology::store::StoreView;
use crate::{
    context::ResourceContext,
    error::{Error, ErrorKind},
    resource::Provider,
    topology::{CreatedEntry, Ticket, Topology, Unavailable, resident::config::Config},
    topology_tag::TopologyTag,
};

/// One retained master shared by leases without requiring instance cloning.
///
/// Creation, rotation, and terminal close serialize on one state lock, held
/// exclusively. This excludes transient Arc owners outside the lock from
/// final-owner extraction.
///
/// An acquire that finds the current master alive under the current config
/// only reads that state, so it holds the lock shared: concurrent acquires of
/// one resident do not queue behind each other, and all of them still wait
/// for a creation, a rotation hook or a close in progress.
pub struct Resident<R: Provider> {
    state: RwLock<ResidentState>,
    config: Config,
    /// Every master this topology built that may still be alive: the current
    /// one and displaced ones guards still hold.
    generations: std::sync::Mutex<Vec<std::sync::Weak<R::Instance>>>,
    /// Creates that failed so far; see [`FailedCreate`]. Outside the lock so
    /// an acquire can note the count before it starts to wait.
    failed_creates: AtomicU64,
    _resource: PhantomData<fn() -> R>,
}

/// Most masters one resident row keeps alive at once: the current one plus
/// displaced ones still held by leases.
///
/// A successor that would exceed it is not built. A master that is still alive
/// keeps serving under its old config (a reload stays pending); a master that
/// died answers `Backpressure` until leases release displaced generations.
pub(crate) const MAX_LIVE_GENERATIONS: usize = 4;

struct ResidentState {
    master: Option<crate::RetainedId>,
    built_epoch: u64,
    built_fingerprint: u64,
    closed: bool,
    last_failure: Option<FailedCreate>,
}

/// The outcome of a failed create, for the acquires that waited for it.
///
/// Without it each of them would ask the same backend again in turn, and the
/// last one would wait for every create before it. An acquire that arrives
/// after the failure makes its own attempt. Only a failure of the backend is
/// kept: `create` sees the caller's context, so any other error may be about
/// the caller alone.
struct FailedCreate {
    /// The value of `failed_creates` this failure brought it to.
    seq: u64,
    fingerprint: u64,
    slot_epoch: u64,
    error: Error,
}

impl FailedCreate {
    /// This failure as the error of an acquire that arrived when `seen`
    /// creates had failed, if it asked for the same instance.
    fn shared_with(&self, seen: u64, fingerprint: u64, slot_epoch: u64) -> Option<Error> {
        (self.seq > seen && self.fingerprint == fingerprint && self.slot_epoch == slot_epoch)
            .then(|| self.error.duplicate())
    }
}

impl<R: Provider> std::fmt::Debug for Resident<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.try_read().ok();
        f.debug_struct("Resident")
            .field("config", &self.config)
            .field(
                "is_initialized",
                &state.as_ref().map(|state| state.master.is_some()),
            )
            .field("closed", &state.as_ref().map(|state| state.closed))
            .finish_non_exhaustive()
    }
}

impl<R: Provider> Resident<R> {
    /// Creates a resident topology without initializing its master.
    pub fn new(config: Config) -> Self {
        Self {
            state: RwLock::new(ResidentState {
                master: None,
                built_epoch: 0,
                built_fingerprint: 0,
                closed: false,
                last_failure: None,
            }),
            config,
            generations: std::sync::Mutex::new(Vec::new()),
            failed_creates: AtomicU64::new(0),
            _resource: PhantomData,
        }
    }

    /// Returns the operational configuration.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Masters built by this topology that are still alive: the current one
    /// and displaced ones outstanding leases hold.
    ///
    /// At most four: a reload or recreate that would exceed it is deferred (a
    /// live master keeps serving) or refused with `Backpressure` (a dead one)
    /// until leases release displaced masters.
    pub fn live_generations(&self) -> usize {
        let mut generations = self
            .generations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        generations.retain(|generation| generation.strong_count() > 0);
        generations.len()
    }

    /// Reports whether a master is currently retained.
    pub async fn is_initialized(&self) -> bool {
        self.state.read().await.master.is_some()
    }

    #[cfg(test)]
    pub(crate) async fn built_epoch_for_test(&self) -> u64 {
        self.state.read().await.built_epoch
    }

    /// Per-slot rotation hook dispatch for the Resident topology, with the
    /// create-vs-rotate reconcile (per-resource revoke deferral / #680).
    ///
    /// Takes `create_lock` so it is **mutually excluded** with the
    /// `create_entry` slow path: a rotation dispatch and a first-acquire create
    /// can never interleave, which is what makes the reconcile exactly-once.
    /// Under the lock:
    ///
    /// - **Instance present, built epoch ≥ slot epoch** — up to date: deliver
    ///   the hook normally.
    /// - **Instance present, built epoch < slot epoch** — the instance was
    ///   bound to a pre-rotation credential (the lost-update): still deliver
    ///   the hook (the resource's `&self` reaction rebinds against the now
    ///   current slot) and, on success, advance the recorded epoch.
    /// - **No instance** — nothing live to refresh. Genuinely a no-op
    ///   `Ok(())`: a never-created resident has no stale instance to leave
    ///   behind, and a create *racing* this dispatch is serialised by
    ///   `create_lock` — it runs strictly before or after.
    ///
    /// `refresh = true` selects `on_credential_refresh`, `false`
    /// `on_credential_revoke`. The revoke direction is symmetric: an instance
    /// built against an older epoch is still delivered the revoke hook (it
    /// must stop emitting on the now-revoked credential); a never-created
    /// resident has nothing emitting, so the no-op is correct there too.
    ///
    /// # Errors
    ///
    /// Propagates the resource's `on_credential_*` error; on a stale-reconcile
    /// failure the recorded epoch is deliberately not advanced so the next
    /// dispatch re-attempts. A hook that hangs or panics is bounded/isolated
    /// and surfaces as a typed [`Error`] the same way.
    ///
    /// # Two-tier hook ceiling
    ///
    /// The hook dispatch below is bounded by
    /// [`DEFAULT_AUTHOR_HOOK_CEILING`](crate::hook_guard::DEFAULT_AUTHOR_HOOK_CEILING)
    /// *after* `create_lock` is already held — the ceiling times only the
    /// author's hook body, never the lock-wait. `Manager::refresh_slot` /
    /// `drain_and_revoke` additionally wrap the *whole* dispatch (lock-wait
    /// included) in a looser framework-owned outer backstop. Deriving the
    /// ceiling from author-set `Config::create_timeout` was rejected
    /// (ADR-0093 Tier-1: the author must never extend the framework's own
    /// budget) — this fixed constant is independent of it.
    pub(crate) async fn dispatch_resident_hook(
        &self,
        resource: &R,
        retained: &crate::RetainedStore<Arc<R::Instance>>,
        slot: &str,
        refresh: bool,
    ) -> Result<(), crate::topology::HookFault> {
        // Serialise against the create slow path: the reconcile must not
        // interleave with an instance being built / its epoch being
        // published, so delivery is exactly-once.
        let mut state = self.state.write().await;

        let Some(runtime) = state.master.and_then(|id| retained.lease(id)) else {
            // No live runtime. Not a stale-skip: nothing is bound to a
            // credential at all, and a concurrent first create is excluded
            // by `create_lock` (it runs strictly before/after this and
            // records its own `built_epoch`). A genuinely never-created,
            // never-bound resident is a legitimate no-op.
            tracing::debug!(
                resource = %crate::key_of::<R>(),
                slot,
                refresh,
                "resident slot hook: no live runtime — legitimate no-op \
                 (never created; not a stale-skip)"
            );
            return Ok(());
        };

        let slot_epoch = resource.credential_slot_epoch();
        let built = state.built_epoch;
        let stale = built < slot_epoch;
        if stale {
            tracing::warn!(
                resource = %crate::key_of::<R>(),
                slot,
                refresh,
                built_epoch = built,
                slot_epoch,
                "resident slot hook: live runtime is stale (built against an \
                 older credential epoch) — reconciling by delivering the hook"
            );
        }

        // Bound + isolate the author hook itself — after `create_lock` is
        // already held, so the ceiling times only the hook body (see the
        // two-tier hook ceiling doc section above).
        //
        // SAFETY (unwind): `_guard` (the `create_lock` `MutexGuard`) is a
        // local of this function, not captured by the wrapped future below,
        // so a caught panic never unwinds past this call — `catch_unwind`
        // stops at its own boundary and control returns here normally. The
        // guard therefore still releases via its ordinary `Drop` at this
        // function's return, never left held or torn.
        let hook_op = if refresh {
            "on_credential_refresh"
        } else {
            "on_credential_revoke"
        };
        let result = match crate::hook_guard::guard_author_hook(
            crate::hook_guard::DEFAULT_AUTHOR_HOOK_CEILING,
            async {
                if refresh {
                    resource.on_credential_refresh(slot, &runtime).await
                } else {
                    resource.on_credential_revoke(slot, &runtime).await
                }
            },
        )
        .await
        {
            Ok(result) => result.map_err(crate::topology::HookFault::Failed),
            Err(fault) => {
                fault.observe(&crate::key_of::<R>(), "rotation");
                Err(match fault {
                    crate::hook_guard::HookFault::Panicked => {
                        crate::topology::HookFault::Failed(Error::permanent(format!(
                            "resident {hook_op} hook panicked — caught and isolated under \
                         panic=unwind (fan-out not crashed); inert under panic=abort"
                        )))
                    },
                    crate::hook_guard::HookFault::TimedOut => crate::topology::HookFault::TimedOut,
                })
            },
        };

        match result {
            Ok(()) => {
                if stale {
                    state.built_epoch = slot_epoch;
                }
                Ok(())
            },
            Err(e) => Err(e),
        }
    }
}

impl<R> Resident<R>
where
    R: crate::topology::resident::ResidentProvider + Send + Sync + 'static,
{
    /// Another lease entry on the current master, when it is open, alive and
    /// built from the config with `config_fingerprint`.
    ///
    /// Reads `state` only; the caller holds it at least shared. `None` sends
    /// the caller to the exclusive path, which decides everything else.
    fn share_current(
        state: &ResidentState,
        resource: &R,
        config_fingerprint: u64,
        retained: &crate::RetainedStore<Arc<R::Instance>>,
    ) -> Option<CreatedEntry<Arc<R::Instance>>> {
        if state.closed || state.built_fingerprint != config_fingerprint {
            return None;
        }
        let master = state.master.and_then(|id| retained.lease(id))?;
        resource
            .is_alive_sync(&master)
            .then(|| CreatedEntry::new(Arc::clone(&master)))
    }

    /// Builds before replacing, preserving the old master on failure.
    async fn clone_or_create(
        &self,
        resource: &R,
        resource_config: &R::Config,
        ctx: &ResourceContext,
        retained: &crate::RetainedStore<Arc<R::Instance>>,
    ) -> Result<CreatedEntry<Arc<R::Instance>>, Error> {
        use crate::resource::ResourceConfig as _;
        // Every acquire reaches here: the manager hands the fingerprint
        // stored with this config at its admission, so none is recomputed;
        // only a hand-built context computes it.
        let config_fingerprint = ctx
            .admitted_config_fingerprint()
            .unwrap_or_else(|| resource_config.fingerprint());
        // Before the first wait: a failure counted later happened while this
        // acquire was waiting for it.
        let failures_seen = self.failed_creates.load(Ordering::Acquire);
        // The steady state: the master is alive and built from this config.
        // Sharing it changes nothing in `state`, so a shared hold is enough,
        // and an exclusive one here would hand the lock from acquire to
        // acquire, parking every caller behind the previous one.
        {
            let state = self.state.read().await;
            if let Some(shared) =
                Self::share_current(&state, resource, config_fingerprint, retained)
            {
                return Ok(shared);
            }
        }
        // Anything else may build, replace or refuse. The exclusive hold
        // starts from scratch: the state may have changed between the two
        // holds, and another acquire may have built the master meanwhile.
        let mut state = self.state.write().await;
        if state.closed {
            return Err(Error::cancelled().with_resource_key(crate::key_of::<R>()));
        }
        if let Some(existing) = state.master.and_then(|id| retained.lease(id)) {
            let config_unchanged = state.built_fingerprint == config_fingerprint;
            if resource.is_alive_sync(&existing) && config_unchanged {
                return Ok(CreatedEntry::new(Arc::clone(&existing)));
            }
            if config_unchanged && !self.config.recreate_on_failure {
                return Err(Error::transient("resident runtime is not alive"));
            }
            // A successor adds one more live generation next to the ones
            // leases still hold. Past the bound, a live master keeps serving
            // its old config; a dead one cannot be replaced yet.
            if self.live_generations() >= MAX_LIVE_GENERATIONS {
                if resource.is_alive_sync(&existing) {
                    tracing::warn!(
                        resource.key = %crate::key_of::<R>(),
                        limit = MAX_LIVE_GENERATIONS,
                        "resident: displaced masters are still leased; serving the current master until they are released"
                    );
                    return Ok(CreatedEntry::new(Arc::clone(&existing)));
                }
                return Err(Error::backpressure(format!(
                    "resident: {MAX_LIVE_GENERATIONS} masters are still leased; release outstanding leases before a successor is built"
                ))
                .with_resource_key(crate::key_of::<R>()));
            }
        }
        let slot_epoch = resource.credential_slot_epoch();
        if let Some(shared) = state
            .last_failure
            .as_ref()
            .and_then(|failure| failure.shared_with(failures_seen, config_fingerprint, slot_epoch))
        {
            return Err(shared);
        }
        let created = tokio::time::timeout(
            self.config.create_timeout,
            resource.create(resource_config, ctx),
        )
        .await
        .unwrap_or_else(|_elapsed| Err(Error::transient("resident: create timed out")));
        let instance = match created {
            Ok(instance) => instance,
            Err(error) => {
                if matches!(
                    error.kind(),
                    ErrorKind::Transient | ErrorKind::Exhausted { .. }
                ) {
                    state.last_failure = Some(FailedCreate {
                        seq: self.failed_creates.fetch_add(1, Ordering::AcqRel) + 1,
                        fingerprint: config_fingerprint,
                        slot_epoch,
                        error: error.duplicate(),
                    });
                }
                return Err(error);
            },
        };
        state.last_failure = None;
        // No await after creation: the store absorbs all retained ownership,
        // including publication rejected by a concurrent terminal fence.
        let entry = Arc::new(instance);
        self.generations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Arc::downgrade(&entry));
        if let Some(id) = state.master {
            if retained.replace(id, Arc::clone(&entry)) != crate::ReplaceStatus::Replaced {
                return Err(Error::cancelled().with_resource_key(crate::key_of::<R>()));
            }
        } else {
            match retained.retain(Arc::clone(&entry)) {
                crate::RetainStatus::Published(id) => state.master = Some(id),
                crate::RetainStatus::Retired(_) => {
                    return Err(Error::cancelled().with_resource_key(crate::key_of::<R>()));
                },
            }
        }
        state.built_epoch = resource.credential_slot_epoch();
        state.built_fingerprint = config_fingerprint;
        Ok(CreatedEntry::new(entry))
    }
}

// ─── Topology impl for Resident ───────────────────────────────────────────────
//
// `Resident<R>` shares its retained master with `Entry = Arc<R::Instance>`;
// `pools() == false`, so the framework store stays empty and every acquire is an
// idle-miss that calls `create_entry` (clone-or-create). The revoke fence cannot
// reach the master (it is not in the store), so revoke policy runs
// through `dispatch_credential_hook`.

impl<R> Topology<R> for Resident<R>
where
    R: Provider<Topology = Resident<R>>
        + crate::topology::resident::ResidentProvider
        + Send
        + Sync
        + 'static,
{
    type Entry = Arc<R::Instance>;

    /// Always succeeds: every lease shares the current master. Successor
    /// masters are bounded in `create_entry`.
    fn try_reserve(&self, _store: StoreView<'_, Self::Entry>) -> Result<Ticket, Unavailable> {
        Ok(Ticket::infallible())
    }

    async fn create_entry(
        &self,
        resource: &R,
        config: &R::Config,
        ctx: &ResourceContext,
        retained: &crate::RetainedStore<Self::Entry>,
    ) -> Result<CreatedEntry<Self::Entry>, Error> {
        self.clone_or_create(resource, config, ctx, retained).await
    }

    fn entry_instance<'s>(&self, entry: &'s Self::Entry) -> &'s R::Instance {
        entry
    }

    fn into_owned_instance(&self, entry: Self::Entry) -> Option<R::Instance> {
        Arc::into_inner(entry)
    }

    fn live_instances(&self) -> Option<usize> {
        Some(self.live_generations())
    }

    async fn quiesce(&self) -> Result<(), Error> {
        let mut state = self.state.write().await;
        state.closed = true;
        state.master = None;
        Ok(())
    }

    /// Resident does not pool: a released clone is dropped, never recycled, so
    /// the framework idle store stays empty.
    fn pools(&self) -> bool {
        false
    }

    /// Resident tears down its credential-bound master handle on revoke via the
    /// cell reconcile in [`dispatch_credential_hook`](Self::dispatch_credential_hook)
    /// (the master handle is never in the framework store, so the store fence
    /// cannot reach it). Declaring this lets the registration footgun-guard
    /// distinguish a correctly-revoke-handling non-pooling topology from an
    /// under-built custom one.
    fn handles_own_revoke(&self) -> bool {
        true
    }

    async fn dispatch_credential_hook(
        &self,
        resource: &R,
        _store: StoreView<'_, Self::Entry>,
        retained: &crate::RetainedStore<Self::Entry>,
        slot: &str,
        refresh: bool,
    ) -> Result<(), crate::topology::HookFault> {
        // The resident's master handle is NOT in the framework store, so the
        // store-fence cannot reach it: revoke / refresh teardown runs the
        // create-vs-rotate reconcile against the master cell instead.
        self.dispatch_resident_hook(resource, retained, slot, refresh)
            .await
    }

    fn tag(&self) -> TopologyTag {
        TopologyTag::Resident
    }
}

#[cfg(test)]
#[path = "resident_tests.rs"]
mod tests;
