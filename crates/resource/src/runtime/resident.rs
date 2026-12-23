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
    runtime::credential_sync::CredentialSync,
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
    /// How far the master follows the resource's credential slots.
    credentials: CredentialSync,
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
                credentials: CredentialSync::new(0),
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
        self.state.read().await.credentials.epoch()
    }

    /// Delivers the fan-out's credential hook for `slot` to the current master:
    /// `on_credential_refresh`, or `on_credential_revoke` when `refresh` is
    /// `false`.
    ///
    /// Holds the state exclusively, so it never overlaps a create or an
    /// acquire: a master built while the slot changed is there to be hooked,
    /// and an acquire that waits for the hook sees its outcome. A resident
    /// without a master has nothing bound to a credential; the next create
    /// reads the slot itself.
    ///
    /// A failed or dropped refresh hook leaves the master unconfirmed, and one
    /// answered [`Replace`](crate::CredentialRefresh::Replace) leaves it to be
    /// replaced; the next acquire settles either
    /// ([`clone_or_create`](Self::clone_or_create)).
    ///
    /// # Errors
    ///
    /// The hook's own error, panic or timeout. The ceiling on the hook starts
    /// once the state is held; the wait before it counts only against the
    /// looser bound on the whole dispatch.
    pub(crate) async fn dispatch_resident_hook(
        &self,
        resource: &R,
        retained: &crate::RetainedStore<Arc<R::Instance>>,
        slot: &str,
        refresh: bool,
    ) -> Result<(), crate::topology::HookFault> {
        let state = self.state.write().await;
        let Some(master) = state.master.and_then(|id| retained.lease(id)) else {
            tracing::debug!(
                resource = %crate::key_of::<R>(),
                slot,
                refresh,
                "resident has no master; no credential hook to deliver"
            );
            return Ok(());
        };
        state
            .credentials
            .deliver(resource, &master, slot, refresh)
            .await
    }
}

impl<R> Resident<R>
where
    R: crate::topology::resident::ResidentProvider + Send + Sync + 'static,
{
    /// Another lease entry on the current master, when it is open, alive,
    /// built from the config with `config_fingerprint` and in step with the
    /// credential slots.
    ///
    /// Reads `state` only; the caller holds it at least shared. `None` sends
    /// the caller to the exclusive path, which decides everything else.
    fn share_current(
        state: &ResidentState,
        resource: &R,
        config_fingerprint: u64,
        retained: &crate::RetainedStore<Arc<R::Instance>>,
    ) -> Option<CreatedEntry<Arc<R::Instance>>> {
        if state.closed
            || state.built_fingerprint != config_fingerprint
            || !state
                .credentials
                .is_current(resource.credential_slot_epoch())
        {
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
        // The steady state: the master is alive, built from this config, and
        // works with the current credentials.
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
        loop {
            let entry = self
                .keep_or_create(
                    &mut state,
                    resource,
                    resource_config,
                    ctx,
                    retained,
                    (config_fingerprint, failures_seen),
                )
                .await?;
            if let Some(entry) = entry {
                return Ok(entry);
            }
        }
    }

    /// Keeps the master in `state` if it may serve this acquire, or creates
    /// the next one. `None` when a refresh landed during that create: the new
    /// master may be on either credential and has to pass the same check.
    async fn keep_or_create(
        &self,
        state: &mut ResidentState,
        resource: &R,
        resource_config: &R::Config,
        ctx: &ResourceContext,
        retained: &crate::RetainedStore<Arc<R::Instance>>,
        (config_fingerprint, failures_seen): (u64, u64),
    ) -> Result<Option<CreatedEntry<Arc<R::Instance>>>, Error> {
        if let Some(existing) = state.master.and_then(|id| retained.lease(id)) {
            let config_unchanged = state.built_fingerprint == config_fingerprint;
            let alive = resource.is_alive_sync(&existing);
            if config_unchanged && !alive && !self.config.recreate_on_failure {
                return Err(Error::transient("resident runtime is not alive"));
            }
            // Past the bound on live generations a successor cannot be built
            // yet, so a live master may have to serve its old config.
            let may_replace = self.live_generations() < MAX_LIVE_GENERATIONS;
            // Never behind on credentials, though: a master the refresh hook
            // cannot bring up to date is not handed out again.
            if alive
                && (config_unchanged || !may_replace)
                && state.credentials.catch_up(resource, &existing).await
            {
                if !config_unchanged {
                    tracing::warn!(
                        resource.key = %crate::key_of::<R>(),
                        limit = MAX_LIVE_GENERATIONS,
                        "resident: displaced masters are still leased; serving the current master until they are released"
                    );
                }
                return Ok(Some(CreatedEntry::new(Arc::clone(&existing))));
            }
            if !may_replace {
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
        state.built_fingerprint = config_fingerprint;
        let built_epoch = resource.credential_slot_epoch();
        if built_epoch != slot_epoch {
            state.credentials = CredentialSync::unconfirmed(built_epoch);
            return Ok(None);
        }
        state.credentials = CredentialSync::new(built_epoch);
        Ok(Some(CreatedEntry::new(entry)))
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

    /// Resident tears down its credential-bound master handle on revoke in
    /// [`dispatch_credential_hook`](Self::dispatch_credential_hook)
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
        // The master is not in the framework store, so the store's fence
        // cannot reach it.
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
