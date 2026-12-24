//! Registry CRUD: the single typed `register` funnel, the JSON-driven
//! `register_resolved` entry, the shared config-validation seam, typed
//! lookup, hot config reload, and removal.

use std::sync::{Arc, atomic::AtomicU64};

use nebula_core::{ResourceKey, ScopeLevel};
use tokio::sync::Notify;
use tracing::Instrument as _;

use super::{Manager, RegistrationSpec};
use crate::{
    error::Error,
    events::{ResourceEvent, RetirementOrigin},
    factory::{RegistrationBindings, ResourceConfigInput, ResourceConfigSource},
    recovery::gate::{GateReports, RecoveryGate},
    reload::ReloadOutcome,
    resource::Provider,
    runtime::managed::ManagedResource,
    topology::Topology,
    topology_tag::TopologyTag,
};

impl Manager {
    /// Builds the limit of one row from `R`'s declared policy and the row's
    /// override. A row with no rate still gets a limiter, one that only
    /// honours pauses.
    ///
    /// A row without an explicit quota key is limited on its own, in this
    /// process: its fallback key identifies the registry row, which is only
    /// meaningful locally. Cluster-wide sharing needs an explicit key.
    /// Per-key limits live in the same store, under keys derived from the
    /// quota key, so they are shared exactly as widely as the quota.
    fn row_limiter<R: Provider>(
        &self,
        input: Option<crate::rate_limit::RowLimit>,
        scope: &ScopeLevel,
        slot_identity: &crate::dedup::SlotIdentity,
    ) -> Result<Arc<crate::rate_limit::ResourceLimiter>, Error> {
        use std::hash::{Hash as _, Hasher as _};

        use crate::rate_limit::{
            ErasedLimitStore, KeyedLimits, LimitKey, LimitScope, Quota, ResourceLimiter,
        };

        let policy = R::resilience();
        let input = input.unwrap_or_default();
        let rate = policy
            .effective_rate(input.rate)
            .map_err(|error| error.with_resource_key(crate::key_of::<R>()))?;
        let keyed = policy
            .effective_keyed(&input.keyed)
            .map_err(|error| error.with_resource_key(crate::key_of::<R>()))?;
        if rate.is_none() && keyed.is_empty() {
            return Ok(Arc::new(ResourceLimiter::new(
                None,
                None,
                policy.penalty_cap(),
                crate::key_of::<R>(),
                Arc::clone(&self.event_bus),
            )));
        }
        let local: Arc<dyn ErasedLimitStore> = self.local_limits.clone();
        let (store, key) = match (input.key, policy.limit_scope(), &self.shared_limits) {
            (Some(key), LimitScope::Cluster, Some(shared)) => (Arc::clone(&shared.0), key),
            (Some(key), scope_kind, shared) => {
                if scope_kind == LimitScope::Cluster && shared.is_none() {
                    tracing::warn!(
                        resource.key = %crate::key_of::<R>(),
                        "cluster-wide rate limit enforced per process: no shared limit store configured"
                    );
                }
                (local, key)
            },
            (None, scope_kind, shared) => {
                if scope_kind == LimitScope::Cluster && shared.is_some() {
                    tracing::warn!(
                        resource.key = %crate::key_of::<R>(),
                        "cluster-wide rate limit enforced per process: the row names no limit key"
                    );
                }
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                scope.hash(&mut hasher);
                slot_identity.hash(&mut hasher);
                let key = LimitKey::new(format!(
                    "row:{}:{:016x}",
                    crate::key_of::<R>(),
                    hasher.finish()
                ))
                .map_err(|_| {
                    Error::permanent("resource key does not form a valid rate-limit key")
                        .with_resource_key(crate::key_of::<R>())
                })?;
                (local, key)
            },
        };
        // A dimension whose keys cannot be formed fails the registration,
        // not the first call that names it.
        for (dimension, _) in &keyed {
            LimitKey::new(format!("{}:k:{dimension}:{:032x}", key.as_str(), 0)).map_err(|_| {
                Error::permanent(format!(
                    "per-key limit `{dimension}` does not form a valid rate-limit key"
                ))
                .with_resource_key(crate::key_of::<R>())
            })?;
        }
        let keyed =
            (!keyed.is_empty()).then(|| KeyedLimits::new(Arc::clone(&store), key.clone(), keyed));
        Ok(Arc::new(ResourceLimiter::new(
            rate.map(|rate| Quota::new(store, key, rate)),
            keyed,
            policy.penalty_cap(),
            crate::key_of::<R>(),
            Arc::clone(&self.event_bus),
        )))
    }

    /// Registers a resource from a fully-specified [`RegistrationSpec`].
    ///
    /// This is the **single registration funnel**: the former 3-deep
    /// `register` → `register_with_identity` → `register_with_slot_identity`
    /// → internal-row-builder chain and the ~17 per-topology
    /// `register_<topo>[_with]` shorthands all collapse onto this one
    /// method fed by one struct. Callers that only need the historical
    /// single-row-per-`(key, scope)` behaviour pass
    /// [`RegistrationSpec::slot_identity`] =
    /// [`SlotIdentity::Unbound`](crate::dedup::SlotIdentity).
    ///
    /// Per slot model the `spec.resource` value is expected to have **all
    /// `#[credential]` slot fields already resolved and populated**.
    /// `Manager::register` does not itself resolve credential bindings —
    /// that is the responsibility of the caller (typically the engine
    /// dispatch layer, which holds a per-`R` constructor closure — the
    /// derive emits no constructor).
    ///
    /// `spec.slot_identity` is the structural deduplication and resolution
    /// key. Two registrations of the same resource type at the same `spec.scope`
    /// whose resolved `(slot, credential)` bindings differ occupy
    /// **distinct** registry rows with **distinct** topology runtimes.
    /// Equality is exact and structural (no digest), so two distinct resolved
    /// binding sets can never alias. This key does not authenticate a caller,
    /// authorize a tenant, or prove that equal bindings may be shared across
    /// tenants; the host must enforce tenant authority and admit the scope
    /// before registration.
    ///
    /// The resource is wrapped in a [`ManagedResource`] and stored in the
    /// registry under `key_of::<R>()`. If a resource with the same key, scope,
    /// and slot identity is already registered, its row is replaced. The old
    /// runtime is fenced and queued for cleanup; existing leases retain their
    /// ownership until release. Registration is rejected once shutdown starts.
    /// The manager's internal [`ReleaseQueue`](crate::ReleaseQueue) is automatically shared with
    /// the managed resource — callers never need to create or manage it.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::Permanent`](crate::ErrorKind::Permanent) when the
    /// resource declares credential slots but its non-pooling topology neither
    /// implements its own revoke handling nor opts into framework pool
    /// revocation. This fail-closed check applies even when every declared slot
    /// is currently unbound: declaring a slot is a lifecycle capability, not
    /// evidence that a credential is presently resolved.
    ///
    /// Returns an error if config validation fails on the provided config.
    /// Replacing an existing row also returns
    /// [`ErrorKind::Backpressure`](crate::ErrorKind::Backpressure) when the
    /// bounded retirement queue is saturated; inserting a new identity does not.
    ///
    /// # Examples
    ///
    /// The end-to-end author flow: `#[derive(Resource)]` for slot plumbing
    /// (empty here — no `#[credential]` fields), a hand-written `impl
    /// Provider`, `register`, then [`acquire`](Self::acquire) and release.
    ///
    /// ```
    /// use async_trait::async_trait;
    /// use nebula_core::ScopeLevel;
    /// use nebula_resource::{
    ///     AcquireOptions, Component, Error, Manager, Metadata, PoolConfig, PoolProvider, Pooled,
    ///     Provider, RegistrationSpec, Resource, ResourceContext, SlotIdentity, kind,
    ///     metadata_name,
    /// };
    ///
    /// // `Resource` emits the (here-empty) credential-slot plumbing; the
    /// // lifecycle itself is a hand-written `impl Provider`.
    /// #[derive(Resource)]
    /// struct HttpClient;
    ///
    /// impl Component for HttpClient {
    ///     type Kind = kind::Resource;
    ///     type Config = ();
    ///
    ///     const KEY: &'static str = "doctest.http_client";
    ///
    ///     fn metadata() -> Metadata {
    ///         Metadata::new(metadata_name!("HTTP client"), "")
    ///     }
    /// }
    ///
    /// #[async_trait]
    /// impl Provider for HttpClient {
    ///     type Instance = ();
    ///     type Topology = Pooled<Self>;
    ///
    ///     async fn create(&self, _config: &(), _ctx: &ResourceContext) -> Result<(), Error> {
    ///         Ok(())
    ///     }
    /// }
    ///
    /// // Every method has a default — an empty impl opts `HttpClient` into
    /// // pool topology as-is.
    /// impl PoolProvider for HttpClient {}
    ///
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), Error> {
    /// let manager = Manager::new();
    ///
    /// manager.register(RegistrationSpec {
    ///     resource: HttpClient,
    ///     config: (),
    ///     scope: ScopeLevel::Global,
    ///     slot_identity: SlotIdentity::Unbound,
    ///     topology: Pooled::<HttpClient>::new(PoolConfig::default(), 0),
    ///     recovery_gate: None,
    ///     rate_limit: None,
    /// })?;
    ///
    /// let ctx = ResourceContext::minimal(
    ///     nebula_core::scope::Scope::default(),
    ///     tokio_util::sync::CancellationToken::new(),
    /// );
    /// let guard = manager
    ///     .acquire::<HttpClient>(&ctx, &AcquireOptions::default())
    ///     .await?;
    /// let _instance: &() = &*guard; // guard derefs to `R::Instance`
    /// drop(guard); // release: recycled back into the pool, not destroyed
    /// # Ok(())
    /// # }
    /// ```
    pub fn register<R>(&self, spec: RegistrationSpec<R>) -> Result<(), Error>
    where
        R: Provider,
        R::Topology: Topology<R>,
    {
        self.install(spec, RegistrationBindings::empty()).map(drop)
    }

    /// [`register`](Self::register) with the staged rotation bindings of a
    /// resolved registration, returning the installed row.
    fn install<R>(
        &self,
        spec: RegistrationSpec<R>,
        registration_bindings: RegistrationBindings<'_>,
    ) -> Result<Arc<ManagedResource<R>>, Error>
    where
        R: Provider,
        R::Topology: Topology<R>,
    {
        use crate::resource::ResourceConfig as _;

        #[cfg(not(feature = "rotation"))]
        let _ = registration_bindings;

        self.shutdown_guard()?;

        let RegistrationSpec {
            resource,
            config,
            scope,
            slot_identity,
            topology,
            recovery_gate,
            rate_limit,
        } = spec;

        let credential_slot_names = R::credential_slot_names();
        if (R::declares_credential_slots() || !credential_slot_names.is_empty())
            && !Topology::<R>::pools(&topology)
            && !Topology::<R>::handles_own_revoke(&topology)
        {
            tracing::warn!(
                resource.key = %crate::key_of::<R>(),
                topology = ?Topology::<R>::tag(&topology),
                slot_count = credential_slot_names.len(),
                "registration rejected: credential-bearing non-pooling topology has no revoke policy"
            );
            return Err(Error::permanent(
                "credential-bearing non-pooling topology must handle its own revoke; \
                 implement the topology revoke policy before registration",
            )
            .with_resource_key(crate::key_of::<R>()));
        }

        let credential_reads = self.credential_reads_for::<R>(&resource)?;
        // Validation events (e.g. a field without a stable fingerprint)
        // carry the row's resource key.
        tracing::info_span!("resource.config.validate", resource.key = %crate::key_of::<R>(), op = "register")
            .in_scope(|| config.validate())?;
        crate::credential_hosts::check_bound(&resource, &config)?;
        let rate_limiter = self.row_limiter::<R>(rate_limit, &scope, &slot_identity)?;

        // #390 (pool min/max sanity) is enforced at `Pooled` construction,
        // which the caller has already invoked to build the topology handed
        // in here, so this funnel does not re-check it. A caller building a
        // pool from runtime input must use the fallible `Pooled::try_new`.
        // The plugin path (`KindActivator`) does not take operator input
        // for topology at all: its `Fn() -> R::Topology` factory (and the
        // derive-emitted one, which uses `PoolConfig::default()`) runs with
        // no arguments, so operator JSON configures `R::Config` only.

        let key = crate::key_of::<R>();

        // The host's gate, if it shares one between rows of one backend,
        // otherwise a gate of the row's own, as its author declared it.
        let recovery_gate = recovery_gate.or_else(|| {
            R::resilience()
                .recovery_config()
                .map(|config| Arc::new(RecoveryGate::new(config)))
        });
        // Wire the manager's event bus and counters into the recovery gate, so
        // its state transitions emit `ResourceEvent::RecoveryGateChanged`.
        // Idempotent at the `RecoveryGate` end: a gate handed to a second
        // manager (test composition, scoped registry) keeps its first ones and
        // ignores this call.
        if let Some(gate) = recovery_gate.as_deref() {
            gate.report_to(GateReports {
                bus: Arc::clone(&self.event_bus),
                key: key.clone(),
                metrics: self.metrics.clone(),
            });
        }

        // The framework-owned idle store the acquire loop fences. Its capacity
        // and queue order are the topology's (`Pooled`: `max_size` + the
        // configured LIFO/FIFO strategy; non-pooling topologies: `None`,
        // store stays empty). Read before moving `topology` in.
        let store_capacity = <R::Topology as Topology<R>>::store_capacity(&topology);
        let store_strategy = <R::Topology as Topology<R>>::queue_strategy(&topology);

        // Tier-3 foolproofing (ADR-0093): a credentialed *Pooled* resource is
        // safe by default — `PoolProvider::recycle` DISCARDS on release, so the
        // pool never reuses a session-stateful instance and never bleeds a
        // `SET`/`PRAGMA`/open-txn across leases. The cost is that this pool gets
        // no reuse at all. This dev-time nudge points authors at the override
        // that re-enables pooling once they wipe per-lease state. Keyed on the
        // *type-level* slot signal (`declares_credential_slots`) rather than the
        // runtime epoch, which is `0` for both slot-less and declared-but-unbound
        // resources.
        if Topology::<R>::tag(&topology) == TopologyTag::Pool && R::declares_credential_slots() {
            tracing::warn!(
                resource.key = %crate::key_of::<R>(),
                "credentialed pooled resource: `recycle` DISCARDS by default (safe — no cross-lease state bleed), so this pool never reuses instances. Override `PoolProvider::recycle` to wipe per-lease session state (SET/PRAGMA/txn) and return Keep to enable pooling. See ADR-0093."
            );
        }

        let managed = Arc::new(ManagedResource {
            pending_projection_hooks: Default::default(),
            resource,
            // The fingerprint is computed here, once, with the admission.
            config: arc_swap::ArcSwap::from_pointee(crate::runtime::managed::AdmittedConfig::new(
                config,
            )),
            topology,
            // Framework-owned idle store the acquire loop runs checkout / return
            // / evict against — the real idle queue, not a throwaway sentinel.
            store: crate::topology::store::InstanceStore::with_abandonment_tracker(
                store_capacity,
                self.release_queue.abandonment_tracker(),
            )
            .with_strategy(store_strategy),
            release_queue: Arc::clone(&self.release_queue),
            retained: crate::RetainedStore::new(self.release_queue.abandonment_tracker()),
            generation: AtomicU64::new(0),
            status: arc_swap::ArcSwap::from_pointee(crate::state::ResourceStatus::new()),
            phase_changed: Notify::new(),
            recovery_gate,
            rate_limiter,
            revoked_slot: std::sync::OnceLock::new(),
            admission: Arc::new(crate::runtime::admission::AdmissionCell::new(
                self.cancel.child_token(),
            )),
            in_flight: Arc::new((AtomicU64::new(0), Notify::new())),
            maintenance_sweeps: AtomicU64::new(0),
            credential_reads,
            row_gate: std::sync::OnceLock::new(),
            sole_instance: crate::runtime::sole_instance::SoleInstance::default(),
            maintenance: crate::runtime::managed::Maintenance::new(self.cancel.child_token()),
        });

        // The topology was built before its row had a config: give it the
        // fingerprint its first instances are stamped with, or they would all
        // read as stale. Nothing can reach the row yet.
        managed.set_fingerprint(managed.config_fingerprint());

        // Author policy is evaluated outside the commit lock.
        let schedule = managed.maintenance_schedule();
        let _admission = self
            .admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.shutdown_guard()?;
        #[cfg(feature = "rotation")]
        if let Some(index) = registration_bindings.rotation_index()
            && !registration_bindings.staged_entries().is_empty()
            && !registration_bindings
                .authoritative_proof()
                .is_some_and(|proof| index.validates_authoritative_registration(self, proof))
        {
            return Err(Error::permanent(
                "rotation binding lost authoritative credential reconciliation before publication",
            )
            .with_resource_key(key));
        }
        let type_id = std::any::TypeId::of::<ManagedResource<R>>();
        let maintenance_scope = crate::context::minimal_scope_for_level(&scope);
        #[cfg(feature = "rotation")]
        let rotation_identity = (scope.clone(), slot_identity.clone());
        #[cfg(feature = "rotation")]
        let rotation_indexes = self.attached_rotation_indexes();
        // The row this registration replaces, if any: the exact scope and
        // identity, never a wider-scoped row a lookup would fall back to. The
        // admission lock keeps it the one `register_admitted` displaces.
        let previous = self.registry.exact_handle(&key, &scope, &slot_identity);
        // A new row needs no retirement capacity. A replacement reserves it
        // before anything of the old row changes, so backpressure leaves the
        // old owner installed, unfenced and with the budget it had.
        let mut permit = match &previous {
            Some(_) => Some(self.retirement_supervisor.try_reserve()?),
            None => None,
        };
        // The successor inherits what the identity has already spent (its
        // lease budget, a provider's "slow down") before it is published, so
        // no caller sees it without them.
        if let Some(previous) = previous
            && let Ok(previous) = previous.as_any_arc().downcast::<ManagedResource<R>>()
        {
            managed.inherit_from(&previous);
        }
        let registration = self.registry.register_admitted(
            key.clone(),
            type_id,
            scope,
            slot_identity,
            managed.clone(),
            || {
                permit
                    .take()
                    .map_or_else(|| self.retirement_supervisor.try_reserve(), Ok)
            },
        )?;
        if let crate::registry::RegistrationOutcome::Replaced {
            displaced,
            admission: permit,
        } = registration
        {
            #[cfg(feature = "rotation")]
            for index in &rotation_indexes {
                index.unbind_replaced_resource_identity(
                    &key,
                    &rotation_identity.0,
                    &rotation_identity.1,
                    &displaced,
                );
            }
            self.retire_resource(displaced, permit, RetirementOrigin::Replacement);
        }
        #[cfg(feature = "rotation")]
        let mut material_reconciliation_pending = false;
        #[cfg(feature = "rotation")]
        if let Some(index) = registration_bindings.rotation_index() {
            for (credential_id, bind) in registration_bindings.staged_entries() {
                if index.publish_staged_entry(credential_id, bind) {
                    let managed_handle: Arc<dyn crate::registry::ManagedHandle> = managed.clone();
                    match self.taint_under_admission(&key, &bind.slot_name, managed_handle) {
                        Ok(tainted) => index.remember_pending_revoke(
                            *credential_id,
                            key.clone(),
                            &bind.slot_name,
                            tainted.managed_handle(),
                        ),
                        Err(error) => tracing::warn!(
                            credential_id = %credential_id,
                            resource.key = %key,
                            slot = %bind.slot_name,
                            error.kind = ?error.kind(),
                            "staged credential revoke could not taint the published resource"
                        ),
                    }
                }
                material_reconciliation_pending |=
                    index.material_publication_requires_reconciliation(credential_id);
            }
        }

        // #387: everything below this point is a single funnel. A row whose
        // material changed before its first staged bind stays unavailable in
        // `Initializing`; authoritative reconciliation advances it to Ready
        // only after installing (or proving it already has) current material.
        #[cfg(feature = "rotation")]
        if !material_reconciliation_pending {
            managed.set_phase(crate::state::ResourcePhase::Ready);
        }
        #[cfg(not(feature = "rotation"))]
        managed.set_phase(crate::state::ResourcePhase::Ready);

        // Start the background idle/lifetime reaper for pools that expire
        // instances. No-op for non-pool topologies and for pools with no
        // TTL configured (zero background overhead in that case).
        self.spawn_pool_maintenance(&managed, schedule, maintenance_scope);

        if let Some(m) = &self.metrics {
            m.record_create();
        }
        self.emit(ResourceEvent::Registered { key: key.clone() });

        tracing::debug!(%key, "resource registered");
        Ok(managed)
    }

    /// Spawns the background maintenance reaper for a freshly-registered
    /// pool — the **sole production driver of idle eviction**.
    ///
    /// [`ManagedResource::run_maintenance`](crate::ManagedResource::run_maintenance)
    /// evicts idle-timed-out, max-lifetime-exceeded, stale-fingerprint, and
    /// revoked idle instances, but nothing calls it on its own. The return
    /// path enforces `max_lifetime` opportunistically, yet an instance that
    /// goes idle and simply ages out past `idle_timeout` is never swept
    /// unless this reaper runs — so without it `idle_timeout` is dead config.
    ///
    /// Spawned **only** for topologies whose
    /// [`Topology::maintenance_schedule`]
    /// returns `Some` (the built-in [`Pooled`](crate::topology::Pooled)) and
    /// **only** when a TTL (`idle_timeout` or `max_lifetime`) is configured,
    /// so pools that never expire instances pay zero background cost (bb8's
    /// guard). The task:
    /// - holds only a [`Weak`](std::sync::Weak) to the
    ///   [`ManagedResource`], so it never keeps the resource alive — a
    ///   `remove()` drops the last strong ref and the reaper exits on its
    ///   next tick;
    /// - selects on the row's cancellation token, so retirement / `shutdown` /
    ///   `graceful_shutdown` stops it promptly;
    /// - runs each sweep *outside* the cancel `select!` so a cancellation
    ///   cannot drop a maintenance future mid-eviction.
    ///
    /// Both the tick cadence and the TTL thresholds (`idle_timeout` /
    /// `max_lifetime`) are fixed at registration — they live on the pool's
    /// immutable topology [`Config`](crate::topology::pooled::config::Config),
    /// which [`reload_config`](Self::reload_config) does **not** touch (it
    /// swaps the resource-level `R::Config` and bumps the pool fingerprint,
    /// never the pool topology config). The stale-fingerprint and
    /// credential-revoke eviction arms *are* read live on every sweep (both
    /// consult atomics updated by `reload_config` / `revoke_slot`), so a
    /// reload still evicts stale-fingerprint instances and a revoke still
    /// evicts revoked ones on the next sweep — only the TTL *durations* are
    /// frozen for the pool's lifetime.
    fn spawn_pool_maintenance<R>(
        &self,
        managed: &Arc<ManagedResource<R>>,
        schedule: Option<crate::topology::MaintenanceSchedule>,
        scope: nebula_core::scope::Scope,
    ) where
        R: Provider,
        R::Topology: Topology<R>,
    {
        // Only topologies that run a maintenance reaper return a schedule; a
        // topology with no idle eviction returns `None` and pays zero
        // background cost.
        let Some(schedule) = schedule else {
            return;
        };
        // With no eviction there is nothing to sweep, but a pool with a
        // minimum still needs its floor refilled after an instance is
        // dropped (a failed check, a recycle that discards), so the loop
        // runs for either reason.
        let keeps_a_floor = managed.topology.warmup_target(&managed.config()) > 0;
        if schedule.idle_timeout.is_none() && schedule.max_lifetime.is_none() && !keeps_a_floor {
            return;
        }
        // `tokio::time::interval` panics on a zero period and, on a missed
        // tick, adds the period to an `Instant`, which panics past the
        // representable horizon; a sub-second cadence would also burn CPU for
        // no benefit (eviction is coarse-grained). The built-in topologies
        // reject a period past the ceiling at validation; the clamp here keeps
        // a custom topology's schedule off both panicking paths too.
        let period = schedule.maintenance_interval.clamp(
            std::time::Duration::from_secs(1),
            crate::topology::MAX_MAINTENANCE_INTERVAL,
        );
        let weak = Arc::downgrade(managed);
        let cancel = managed.maintenance.cancellation_token();
        let bus = Arc::clone(&self.event_bus);
        let key = crate::key_of::<R>();
        // The reaper has no caller-supplied context (it runs on a timer, not
        // behind an acquire) — `minimal` is exactly the "daemon loop" case
        // its doc comment names. It carries the row's registration scope, as
        // the warmup does, so a refilled instance is created for the same
        // tenant as one created on acquire. Built once: scope + cancellation
        // are the same across every tick, so there is no reason to rebuild it
        // per sweep.
        let refill_ctx = crate::context::ResourceContext::minimal(scope, cancel.clone());

        let task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(period);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // The first tick fires immediately; consume it so the first real
            // sweep lands one full period after registration.
            ticker.tick().await;
            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    _ = ticker.tick() => {}
                }
                // Upgrade to a strong ref only for the duration of the sweep.
                // If the registry has dropped the row (`remove`), the upgrade
                // fails and the reaper exits — it never extends the resource's
                // lifetime past removal. The sweep runs *after* the `select!`
                // so a cancellation cannot drop it mid-eviction (a finite,
                // bounded operation over the current idle set).
                let Some(managed) = weak.upgrade() else {
                    break;
                };
                let span = tracing::debug_span!("pool_maintenance", %key);
                let evicted = managed.run_maintenance().instrument(span.clone()).await;
                if evicted > 0 {
                    let _ = bus.emit(ResourceEvent::MaintenanceEvicted {
                        key: key.clone(),
                        evicted,
                    });
                }
                // Min-idle refill: top the idle queue back up to `warmup_target` after
                // eviction, gated on the recovery gate being `Idle` (or
                // absent) inside `refill_min_idle` itself. A row that closes
                // needs no more instances, and its teardown waits for this
                // task: drop the refill then, also in the middle of a create
                // (it is cancel-safe).
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    _refilled = managed.refill_min_idle(&refill_ctx).instrument(span) => {}
                }
            }
        });
        managed.maintenance.set_task(task);
    }

    /// Schema-validate an **already-resolved** config JSON tree against an
    /// admitted resource definition *without* registering anything.
    ///
    /// This is the pure validation core shared with `register_resolved`: it runs exactly
    /// the schema pass, the closed-set guard, and the `R::Config`
    /// deserialize step that the live path runs *after* template
    /// resolution — but performs **no** `{{ … }}` resolution, **no**
    /// `Manager` mutation, and constructs **no** `resource: R` /
    /// `R::Topology`. It is the seam a config-CRUD writer uses to
    /// reject a bad `ResourceEntry.config` *before* persistence, keeping
    /// config validation strictly separate from engine-activation live
    /// registration (INTEGRATION_MODEL integration seam.1 — live registration happens
    /// at engine activation, never at config-create time).
    ///
    /// Template resolution is deliberately excluded: `{{ … }}` is resolved
    /// against the engine's expression context at activation, which does
    /// not exist at config-create time. A stored config may legitimately
    /// still carry unresolved templates; validating the *post-resolution*
    /// shape is an activation-time concern.
    ///
    /// On success returns the validated, deserialized `R::Config`: the
    /// closed-set guard and consuming `ResolvedValues::into_typed` run here,
    /// retaining schema preparation without deserializing the original JSON again.
    ///
    /// # Errors
    ///
    /// - [`Error::permanent`] when the JSON is not a field tree, fails the
    ///   `R::Config` schema (missing/invalid declared fields, `validate(..)`
    ///   rules), or fails to deserialize into `R::Config`.
    /// - [`Error::permanent`] when the config carries a top-level field the
    ///   `R::Config` schema does not declare (closed-set guard):
    ///   `ResourceConfig` must carry no secrets, so an inlined
    ///   secret-shaped field is rejected here rather than silently ignored
    ///   (product credential boundary). The error names only the offending key,
    ///   never its value.
    #[tracing::instrument(level = "debug", skip_all, fields(resource_key = %crate::key_of::<R>()))]
    pub(crate) fn validate_config_value_against<R>(
        schema: &nebula_schema::ValidSchema,
        config_json: serde_json::Value,
    ) -> Result<R::Config, Error>
    where
        R: Provider,
        R::Config: serde::de::DeserializeOwned,
    {
        let values = schema.values_from_wire(config_json).map_err(|error| {
            Error::permanent("validate_config_value: invalid field tree").with_source(error)
        })?;
        check_config_fields(schema, &values)?;
        let resolved = schema
            .validate(values)
            .and_then(nebula_schema::ValidValues::resolve_data)
            .map_err(|report| {
                Error::permanent("validate_config_value: schema validation failed")
                    .with_source(report)
            })?;
        decode_config::<R>(resolved)
    }

    /// Configuration registration keyed by the **collision-free structural**
    /// resolved-credential identity.
    ///
    /// [`ResourceConfigInput::data`] normalizes persisted or transport JSON,
    /// validates it, and completes it through the data-only path without
    /// interpreting template-looking strings or objects. Explicitly authored
    /// values admit and resolve only the expression nodes already present in
    /// their typed tree. Closed-set and secret guards run on admitted values
    /// and after completion.
    /// The resulting config enters the single [`register`](Self::register) funnel.
    /// The registry row is keyed by the structural
    /// [`SlotIdentity`](crate::dedup::SlotIdentity) derived from the
    /// resolved `(slot, credential)` bindings via
    /// [`SlotIdentity::from_bindings`](crate::dedup::SlotIdentity::from_bindings)
    /// — collision-free by exact string equality (no digest). Two
    /// registrations whose resolved bindings differ are distinct rows by
    /// construction, eliminating the cross-tenant-bleed failure mode a
    /// digest exposes rather than shrinking it.
    ///
    /// The derived structural identity is **returned** so the caller (the
    /// engine activation loop) records it for the acquire path and the
    /// rotation fan-out reverse index, addressing the *same* registry row
    /// this method created.
    ///
    /// `nebula-resource → nebula-expression` is allowed under deny.toml's
    /// `[[bans]]` `nebula-resource` wrapper allowlist (Business → Core layer
    /// edge per typed ref fields / Phase 9, R-040 R8).
    ///
    /// # Errors
    ///
    /// - [`Error::permanent`] when config ingress, expression resolution, JSON
    ///   deserialization, or schema validation fails.
    /// - [`Error::permanent`] when the config carries a top-level field the
    ///   `R::Config` schema does not declare (closed-set guard):
    ///   `ResourceConfig` must carry no secrets, so an inlined secret-shaped
    ///   field is rejected here rather than silently ignored (product
    ///   credential boundary). The error names only the offending key, never
    ///   its value.
    /// - [`Error::permanent`] when a `slot_bindings` key does not correspond
    ///   to a declared credential slot on `R`.
    /// - [`Error::permanent`] when the caller's canonical slot identity does
    ///   not match the identity derived from the typed registration inputs.
    /// - Any [`Error`] returned by the underlying typed
    ///   [`register`](Self::register).
    // guard-justified: irreducible engine ABI — the engine registrar dispatches
    // positionally with a JSON-driven shape; collapsing to a struct reintroduces
    // the navigation hop the single register funnel removed. See issue #718.
    #[expect(clippy::too_many_arguments)]
    #[tracing::instrument(
        level = "debug",
        target = "nebula_resource::register_resolved",
        skip_all,
        fields(
            resource_key = %crate::key_of::<R>(),
            config_ingress = config.kind(),
            slot_count = slot_bindings.len(),
        )
    )]
    pub(crate) async fn register_resolved<R>(
        &self,
        schema: &nebula_schema::ValidSchema,
        config: ResourceConfigInput,
        expr_engine: &nebula_expression::ExpressionEngine,
        slot_bindings: std::collections::HashMap<String, nebula_core::CredentialKey>,
        resource: R,
        scope: ScopeLevel,
        topology: R::Topology,
        recovery_gate: Option<Arc<RecoveryGate>>,
        rate_limit: Option<crate::rate_limit::RowLimit>,
        row_id: Option<&str>,
        expected_slot_identity: &crate::dedup::SlotIdentity,
        registration_bindings: RegistrationBindings<'_>,
    ) -> Result<crate::dedup::SlotIdentity, Error>
    where
        R: Provider + nebula_core::DeclaresDependencies,
        R::Config: serde::de::DeserializeOwned,
        R::Topology: Topology<R>,
    {
        // -1. Registration consistency check (belt to a future compile-time
        //     fold): `HasCredentialSlots::declares_credential_slots()` and
        //     `DeclaresDependencies::dependencies().slot_fields()` are two
        //     independent self-reports a hand-written `Provider` impl can
        //     drift apart (e.g. override one and forget the other) — the
        //     `#[derive(Resource)]` derive keeps them consistent by
        //     construction, but nothing enforces that for a hand-written
        //     pair. `Manager::refresh_slot` / `taint_slot` key their
        //     unknown-slot validation off exactly this pair via the erased
        //     `ManagedHandle`, so a silent contradiction here would surface
        //     downstream as a confusing false-negative or false-positive at
        //     rotation time instead of a clear registration-time reject.
        let deps = R::dependencies();
        let declares_credential_slot_fields = deps.slot_fields().iter().any(|sf| {
            matches!(
                sf.kind,
                nebula_core::dependencies::SlotKind::Credential { .. }
            )
        });
        if R::declares_credential_slots() != declares_credential_slot_fields {
            return Err(Error::permanent(format!(
                "register_resolved: `{ty}` HasCredentialSlots::declares_credential_slots() \
                 = {epoch_flag} but DeclaresDependencies::dependencies() reports \
                 {has_fields} credential slot field(s) declared — the two self-reported \
                 slot signals have drifted apart; fix whichever implementation is stale",
                ty = std::any::type_name::<R>(),
                epoch_flag = R::declares_credential_slots(),
                has_fields = declares_credential_slot_fields,
            )));
        }

        // -1b. Same-family cross-check against `credential_slot_names()`: a
        //      hand-written impl can override `declares_credential_slots`
        //      without also populating `credential_slot_names` (or vice
        //      versa), and `accepts_credential_slot_name` trusts
        //      `credential_slot_names()` alone (fail-closed: empty names
        //      rejects every slot). A `true`/empty-names or
        //      `false`/non-empty-names pair is exactly the drift that would
        //      make every future rotation call against this resource a
        //      silent false-negative or false-positive, so reject it here
        //      instead of at rotation time.
        let declares_credential_slot_names = !R::credential_slot_names().is_empty();
        if R::declares_credential_slots() != declares_credential_slot_names {
            return Err(Error::permanent(format!(
                "register_resolved: `{ty}` HasCredentialSlots::declares_credential_slots() \
                 = {declares_flag} but credential_slot_names() returned {names_len} name(s) \
                 — the two self-reported slot signals have drifted apart; fix whichever \
                 implementation is stale",
                ty = std::any::type_name::<R>(),
                declares_flag = R::declares_credential_slots(),
                names_len = R::credential_slot_names().len(),
            )));
        }

        // 0. Validate that every binding matches a declared credential slot.
        //    Hard error on unknown slot — refuses to register a resource
        //    whose credential surface diverged from the one the workflow
        //    JSON specified, so misconfiguration surfaces at register time
        //    rather than as a confusing rotation no-op later.
        for slot_name in slot_bindings.keys() {
            let known = deps.slot_fields().iter().any(|sf| {
                sf.slot_key == slot_name.as_str()
                    && matches!(
                        sf.kind,
                        nebula_core::dependencies::SlotKind::Credential { .. }
                    )
            });
            if !known {
                return Err(Error::permanent(format!(
                    "register_resolved: slot binding `{slot_name}` does not match any declared credential slot on `{}`",
                    std::any::type_name::<R>()
                )));
            }
        }

        let resolved = match config.into_source() {
            ResourceConfigSource::Data(config_json) => {
                let values = schema.values_from_wire(config_json).map_err(|error| {
                    Error::permanent("register_resolved: invalid config data").with_source(error)
                })?;
                let prepared = schema.validate(values).map_err(|report| {
                    Error::permanent("register_resolved: schema validation failed")
                        .with_source(report)
                })?;
                check_config_fields(schema, prepared.values())?;
                prepared.resolve_data().map_err(|report| {
                    Error::permanent("register_resolved: data config completion failed")
                        .with_source(report)
                })?
            },
            ResourceConfigSource::Authored(values) => {
                let prepared = schema.validate(values).map_err(|report| {
                    Error::permanent("register_resolved: schema validation failed")
                        .with_source(report)
                })?;
                check_config_fields(schema, prepared.values())?;
                let context = ConfigExpressionContext {
                    engine: expr_engine,
                    context: nebula_expression::EvaluationContext::new(),
                };
                prepared.resolve(&context).await.map_err(|report| {
                    Error::permanent("register_resolved: config resolution failed")
                        .with_source(report)
                })?
            },
        };
        let config = decode_config::<R>(resolved)?;

        // 4. Derive the **collision-free structural** slot identity from the
        //    resolved slot bindings. Equality is exact string equality over
        //    the canonical-sorted `(slot, credential)` pairs, so two
        //    registrations whose resolved credentials differ are distinct
        //    rows by construction (no digest, no collidable space). This is
        //    the structural barrier against cross-tenant runtime bleed
        //    (credential isolation, slot model). It carries no secret bytes
        //    — only a stable identity over the resolved binding *names*.
        let slot_identity = crate::dedup::SlotIdentity::from_row_bindings(
            row_id,
            slot_bindings
                .iter()
                .map(|(slot, cred)| (slot.as_str(), cred.as_str())),
        );
        if &slot_identity != expected_slot_identity {
            tracing::error!(
                target: "nebula_resource::register_resolved",
                error_code = "RESOURCE:FACTORY_IDENTITY_MISMATCH",
                ?expected_slot_identity,
                ?slot_identity,
                "canonical slot identity diverged before resource publication"
            );
            return Err(Error::permanent(
                "register_resolved: canonical slot identity diverged from the factory request",
            )
            .with_resource_key(crate::key_of::<R>()));
        }

        // 5. Dispatch into the single typed register funnel via a
        //    `RegistrationSpec`. ResourceConfig::validate() runs inside
        //    `register`, so domain-level rules (PoolConfig sanity, host
        //    non-empty) are still enforced.
        tracing::debug!(
            target: "nebula_resource::register_resolved",
            ?slot_identity,
            "all pre-register checks passed; dispatching into typed register"
        );
        let warmup_scope = crate::context::minimal_scope_for_level(&scope);
        let managed = self.install(
            RegistrationSpec {
                resource,
                config,
                scope,
                slot_identity: slot_identity.clone(),
                topology,
                recovery_gate,
                rate_limit,
            },
            registration_bindings,
        )?;
        // 6. A row activated from its stored definition warms as its
        //    topology's warmup strategy says, in the background: the
        //    activation that registered it does not wait on `create`s.
        self.spawn_warmup(&managed, warmup_scope);
        Ok(slot_identity)
    }

    /// The credential reads a new row of `R` admits through: the manager's
    /// when `R` declares credential slots and the manager is strict, `None`
    /// otherwise (a slot-less row, or an interim manager — warned once).
    ///
    /// # Errors
    ///
    /// [`Permanent`](crate::ErrorKind::Permanent) when a strict manager
    /// cannot observe one of `R`'s declared slots: without the projection
    /// port the installed material is unknown, so no read could admit.
    fn credential_reads_for<R: Provider>(
        &self,
        resource: &R,
    ) -> Result<Option<Arc<super::CredentialReads>>, Error> {
        if !R::declares_credential_slots() {
            return Ok(None);
        }
        let Some(reads) = &self.credential_reads else {
            if !self
                .interim_credential_warned
                .swap(true, std::sync::atomic::Ordering::AcqRel)
            {
                tracing::warn!(
                    resource.key = %crate::key_of::<R>(),
                    profile = crate::CredentialAdmissionProfile::InterimRowGate.as_str(),
                    "credential-bound row registered on a manager without a credential \
                     availability observer: new work is not checked against the credential \
                     before it runs (interim row gate). Configure \
                     `ManagerConfig::with_credential_observer` for strict per-acquire admission."
                );
            }
            return Ok(None);
        };
        if let Some(slot) = R::credential_slot_names()
            .iter()
            .find(|slot| !resource.supports_credential_slot_projection(slot))
        {
            tracing::warn!(
                resource.key = %crate::key_of::<R>(),
                slot,
                "registration rejected: strict credential admission cannot observe a declared slot"
            );
            return Err(Error::permanent(format!(
                "strict credential admission cannot observe slot `{slot}`: the resource does \
                 not implement the credential slot projection port"
            ))
            .with_resource_key(crate::key_of::<R>()));
        }
        Ok(Some(Arc::clone(reads)))
    }

    /// Runs the row's eager warmup (its topology's
    /// [`warmup_strategy`](Topology::warmup_strategy) over its
    /// [`warmup_target`](Topology::warmup_target)) in a background task.
    ///
    /// The task is counted in-flight like an acquire, so a revoke or a
    /// graceful shutdown drains it, and it stops when the row's maintenance
    /// token is cancelled (retirement, shutdown). Author `create` hooks are
    /// bounded and isolated as in [`warmup_pool`](Self::warmup_pool), and
    /// every create respects the pool's live-instance headroom.
    ///
    /// A row that does not accept acquires yet — a rotation-bound row still
    /// `Initializing` until its credentials are reread — is not warmed with
    /// material that may be stale; the maintenance refill fills its floor
    /// once it is ready.
    ///
    /// The creates see the row's registration scope (`scope`, the bag for
    /// its [`ScopeLevel`]) and the row's limits, as the maintenance refill
    /// does; there is no execution behind a warmup, so execution-bound
    /// context (its principal, resource and credential accessors) is absent.
    /// A provider whose `create` needs that context declares
    /// [`WarmupStrategy::None`] and creates on acquire.
    ///
    /// [`WarmupStrategy::None`]: crate::topology::pooled::config::WarmupStrategy::None
    pub(super) fn spawn_warmup<R>(
        &self,
        managed: &Arc<ManagedResource<R>>,
        scope: nebula_core::scope::Scope,
    ) where
        R: Provider,
        R::Topology: Topology<R>,
    {
        use crate::topology::pooled::config::WarmupStrategy;

        let config = managed.config();
        // A row whose credentials are still being reread builds nothing yet:
        // the maintenance refill fills its floor once it is ready.
        if managed.topology.warmup_target(&config) == 0
            || matches!(managed.topology.warmup_strategy(), WarmupStrategy::None)
            || !managed.accepts_new_instances()
        {
            return;
        }
        let in_flight =
            super::InFlightCounter::new(self.drain_tracker.clone(), managed.in_flight_tracker());
        if self
            .reject_if_tainted_or_shutting_down_post_count::<R>(managed)
            .is_err()
        {
            return;
        }
        let cancel = managed.maintenance.cancellation_token();
        let ctx = crate::context::ResourceContext::minimal(scope, cancel.clone());
        let managed = Arc::clone(managed);
        tokio::spawn(async move {
            let _in_flight = in_flight;
            // A strict row reads its bound credentials before each create;
            // `warmup` bounds and isolates each author `create` hook itself.
            let warmup = managed.warmup(&ctx);
            tokio::select! {
                biased;
                () = cancel.cancelled() => {},
                outcome = warmup => {
                    if let Err(fault) = outcome {
                        fault.observe(&crate::key_of::<R>(), "warmup");
                    }
                },
            }
        });
    }

    /// Looks up a registered `ManagedResource<R>` by type and scope.
    ///
    /// The returned row exposes read-only inspection. Lifecycle operations stay
    /// framework-private; acquire leases through the manager's acquire methods.
    ///
    /// # Errors
    ///
    /// - [`ErrorKind::NotFound`](crate::error::ErrorKind::NotFound) if no resource of type `R` is
    ///   registered for the given scope.
    /// - [`ErrorKind::Cancelled`](crate::error::ErrorKind::Cancelled) if the manager is shutting
    ///   down.
    pub fn lookup<R: Provider>(
        &self,
        scope: &ScopeLevel,
    ) -> Result<Arc<ManagedResource<R>>, Error> {
        self.shutdown_guard()?;
        Self::resolve_typed::<R>(self.registry.get_typed_handle::<R>(scope))
    }

    /// Hot-reloads the configuration for a registered resource.
    ///
    /// Validates the new config, swaps it into the [`ArcSwap`](arc_swap::ArcSwap),
    /// and increments the generation counter. The new config is applied to the
    /// live runtime **lazily, on the next acquire**, per topology:
    ///
    /// - **Pooled** — the fingerprint is updated so idle instances with stale
    ///   configs are evicted on the next acquire / sweep and recreated.
    /// - **Resident** — the shared master is rebuilt on the next acquire when
    ///   its built-against config fingerprint no longer matches (see
    ///   `Resident::clone_or_create`).
    /// - **Bounded (Capped / Unbounded)** — every acquire already creates a
    ///   fresh instance from the current config, so the reload is immediate.
    /// - **Bounded (Exclusive)** — the single reused instance is evicted and
    ///   rebuilt on the next acquire via a fingerprint-aware `accept` (the
    ///   topology tracks the built-against vs live config fingerprint; see
    ///   `Bounded::accept` / `Bounded::set_fingerprint`).
    ///
    /// # Errors
    ///
    /// - [`ErrorKind::NotFound`](crate::error::ErrorKind::NotFound) if no resource of type `R` is
    ///   registered at exactly `scope`. Unlike a lookup for an acquire, a
    ///   reload never falls back to a shared ancestor or Global row.
    /// - [`ErrorKind::Ambiguous`](crate::error::ErrorKind::Ambiguous) if several rows with
    ///   different resolved credentials exist there.
    /// - [`ErrorKind::Permanent`](crate::error::ErrorKind::Permanent) if config validation fails.
    /// - [`ErrorKind::CredentialUnavailable`](crate::error::ErrorKind::CredentialUnavailable) with
    ///   [`HostNotAllowed`](crate::CredentialUnavailableReason::HostNotAllowed) if the new config
    ///   sends a bound credential where it may not go. The row keeps its old config.
    /// - [`ErrorKind::Cancelled`](crate::error::ErrorKind::Cancelled) if the manager is shut down.
    pub fn reload_config<R>(
        &self,
        new_config: R::Config,
        scope: &ScopeLevel,
    ) -> Result<ReloadOutcome, Error>
    where
        R: Provider,
        R::Topology: Topology<R>,
    {
        use crate::resource::ResourceConfig as _;

        tracing::info_span!("resource.config.validate", resource.key = %crate::key_of::<R>(), op = "reload")
            .in_scope(|| new_config.validate())?;

        // The new fingerprint is computed once, here, and stored with the
        // config; the old one was stored at its own admission.
        let new_config = crate::runtime::managed::AdmittedConfig::new(new_config);
        let new_fp = new_config.fingerprint();

        {
            // Serialized with acquire admission, credential admission,
            // registration and retirement: an acquire captures either the old
            // config with the old admission generation or the new config with
            // the new one, and the row found here cannot be displaced or
            // fenced before the swap is published.
            let _admission = self
                .admission
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.shutdown_guard()?;
            let managed = Self::resolve_typed::<R>(self.registry.typed_handle_at::<R>(scope))?;
            if new_fp == managed.config_fingerprint() {
                return Ok(ReloadOutcome::NoChange);
            }
            crate::credential_hosts::check_bound(&managed.resource, new_config.config())?;

            // #387: visible `Reloading` phase for operators polling health
            // mid-swap. It accepts acquires, so a row that is held back never
            // shows it: whoever waits for the row to accept would go on.
            let previous_phase = managed.status().phase;
            if previous_phase.is_accepting() {
                managed.set_phase(crate::state::ResourcePhase::Reloading);
            }

            // Atomically swap the config.
            managed.config.store(Arc::new(new_config));

            // The new configuration may name another address, and nothing is
            // known of that one.
            if let Some(gate) = &managed.recovery_gate {
                gate.reset();
            }

            // Update the topology fingerprint so stale idle instances are
            // evicted on the next acquire / sweep (a no-op for topologies that
            // track no config fingerprint).
            managed.set_fingerprint(new_fp);

            // Bump generation — readers snapshot this to detect changes.
            managed
                .generation
                .fetch_add(1, std::sync::atomic::Ordering::Release);

            // A reload is benign: publish a successor admission generation
            // and leave the predecessor open for leases admitted under it. A
            // retired row publishes nothing.
            let admission = managed
                .admission
                .publish()
                .map(|generation| generation.seq());

            // #387: leave `Reloading` after publishing the new generation, so
            // `status()` snapshots stay self-consistent (`set_phase` refreshes
            // the generation they carry). Back to the phase the row had: one
            // held back for its credentials (`Initializing`) stays held back
            // until the fan-out readmits it.
            managed.set_phase(previous_phase);
            tracing::debug!(key = %crate::key_of::<R>(), ?admission, "admission generation after reload");
        }

        self.emit(ResourceEvent::ConfigReloaded {
            key: crate::key_of::<R>(),
        });

        // Reload outcome. The config `ArcSwap` is swapped immediately; the
        // live runtime is rebuilt LAZILY on the next acquire across every
        // topology (Pooled evicts stale-fingerprint idle instances; Resident
        // rebuilds its master on a changed config fingerprint; Bounded-Exclusive
        // evicts its reused instance via a fingerprint-aware `accept`;
        // Bounded-Capped/Unbounded create fresh per acquire).
        // `SwappedImmediately` is therefore accurate: the config takes effect on
        // the next acquire without an eager drain-then-rebuild ([#712]).
        let outcome = ReloadOutcome::SwappedImmediately;

        tracing::info!(key = %crate::key_of::<R>(), ?outcome, "resource config reloaded");
        Ok(outcome)
    }

    /// Removes a resource from the registry by key.
    ///
    /// # Blast radius
    ///
    /// This removes **every** row registered under `key` — every scope
    /// *and* every resolved [`SlotIdentity`](crate::dedup::SlotIdentity),
    /// including every multi-tenant sibling row a factory registration staged
    /// with a distinct resolved credential. It is an **admin-only, whole-key**
    /// operation, not scoped to one tenant's registration. A caller that
    /// only wants to undo a single factory registration call —
    /// e.g. the engine deactivating one node's resolved resource binding
    /// without disturbing sibling tenants at the same key — must use
    /// [`remove_for`](Self::remove_for) instead.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::NotFound`](crate::error::ErrorKind::NotFound) if
    /// the key is not registered. Successful removal queues terminal cleanup;
    /// it does not wait for provider teardown or outstanding handles. An
    /// existing key returns [`ErrorKind::Backpressure`](crate::ErrorKind::Backpressure)
    /// before mutation when the bounded retirement queue is saturated.
    /// Returns [`ErrorKind::Cancelled`](crate::ErrorKind::Cancelled) after shutdown
    /// admission closes. This prevents removal from duplicating a graceful-shutdown snapshot.
    pub fn remove(&self, key: &ResourceKey) -> Result<(), Error> {
        let _admission = self
            .admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.shutdown_guard()?;
        if !self.registry.contains(key) {
            return Err(Error::not_found(key));
        }
        let retirement_permit = self.retirement_supervisor.try_reserve()?;
        let removed = self.registry.remove(key);
        debug_assert!(
            !removed.is_empty(),
            "admission-locked key disappeared before removal"
        );
        #[cfg(feature = "rotation")]
        for index in self.attached_rotation_indexes() {
            index.unbind_removed_resource_key(key, &removed);
        }
        let retirements = removed
            .into_iter()
            .map(|managed| {
                managed.set_phase(crate::state::ResourcePhase::ShuttingDown);
                self.prepare_retirement(managed, RetirementOrigin::Removal)
            })
            .collect();
        retirement_permit.commit_batch(retirements);

        self.emit(ResourceEvent::Removed { key: key.clone() });
        tracing::debug!(%key, "resource removed");
        Ok(())
    }

    /// Removes the single resolved row `(key, scope, slot_identity)`,
    /// leaving every sibling row under `key` — other scopes, or other
    /// resolved slot identities at the same scope — untouched.
    ///
    /// The narrow, additive counterpart to [`remove`](Self::remove): see
    /// its doc for the full-key blast radius this method avoids. Mirrors
    /// the row identity [`register`](Self::register) itself uses
    /// (`(scope, slot_identity)`, per
    /// `Registry::register`'s internal contract),
    /// and the same pinning discipline the credential-rotation fan-out
    /// index applies via `ResourceFanoutIndex::unbind_resource_identity`
    /// when a single resolved row is torn down without disturbing
    /// multi-tenant siblings.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::NotFound`](crate::error::ErrorKind::NotFound) if
    /// no row matches `(key, scope, slot_identity)` exactly. A matching row
    /// returns [`ErrorKind::Backpressure`](crate::ErrorKind::Backpressure)
    /// before mutation when the bounded retirement queue is saturated.
    /// Returns [`ErrorKind::Cancelled`](crate::ErrorKind::Cancelled) after shutdown
    /// admission closes. This prevents removal from duplicating a graceful-shutdown snapshot.
    pub fn remove_for(
        &self,
        key: &ResourceKey,
        scope: &ScopeLevel,
        slot_identity: &crate::dedup::SlotIdentity,
    ) -> Result<(), Error> {
        let _admission = self
            .admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.shutdown_guard()?;
        if !self.registry.contains_row(key, scope, slot_identity) {
            return Err(Error::not_found(key));
        }
        let retirement_permit = self.retirement_supervisor.try_reserve()?;
        let Some(removed) = self.registry.remove_for(key, scope, slot_identity) else {
            // The outer admission lock makes this unreachable unless the two
            // registry identity predicates diverge.
            drop(retirement_permit);
            return Err(Error::not_found(key));
        };
        #[cfg(feature = "rotation")]
        for index in self.attached_rotation_indexes() {
            index.unbind_removed_resource_identity(key, scope, slot_identity, &removed);
        }
        self.retire_resource(removed, retirement_permit, RetirementOrigin::Removal);

        self.emit(ResourceEvent::Removed { key: key.clone() });
        tracing::debug!(%key, ?scope, "resource removed (single resolved row)");
        Ok(())
    }

    /// Transfers a fenced row into manager-owned retirement before any await.
    /// The caller selects its diagnostic phase: shutdown drains while removal retires.
    pub(super) fn prepare_retirement(
        &self,
        managed: Arc<dyn crate::registry::ManagedHandle>,
        origin: RetirementOrigin,
    ) -> super::retirement::PendingRetirement {
        managed.begin_close();
        // The one funnel of replacement, removal, shutdown and manager drop,
        // reached once per row: retired rows balance registered ones.
        if let Some(metrics) = &self.metrics {
            metrics.record_destroy();
        }
        // Removal, shutdown and manager drop close every lease's admission
        // generation before returning. A same-identity replacement does not:
        // the displaced row's leases stay valid until released (canon §13.2).
        if origin != RetirementOrigin::Replacement {
            managed.retire_admission();
        }
        let key = managed.resource_key();
        tracing::debug!(resource.key = %key, "resource row retired; cleanup scheduled");
        let settlement =
            super::shutdown::RetirementSettlement::new(Arc::clone(&self.retirement_tracker));
        super::retirement::PendingRetirement::new(
            managed,
            settlement,
            Arc::clone(&self.event_bus),
            self.metrics.clone(),
            origin,
        )
    }

    /// Commits a fenced row through capacity reserved before registry mutation.
    pub(super) fn retire_resource(
        &self,
        managed: Arc<dyn crate::registry::ManagedHandle>,
        permit: super::retirement::RetirementPermit,
        origin: RetirementOrigin,
    ) {
        managed.set_phase(crate::state::ResourcePhase::ShuttingDown);
        permit.commit(self.prepare_retirement(managed, origin));
    }
}

fn check_config_fields<E>(
    schema: &nebula_schema::ValidSchema,
    values: &nebula_schema::ValueTree<E>,
) -> Result<(), Error> {
    // Only gradual-typing `Any` opts out of a closed field set. A concrete empty
    // record declares zero keys and therefore rejects every supplied key.
    if schema.kind() != nebula_schema::SchemaKind::Any
        && let Some(unknown) = schema.first_undeclared_path(values)
    {
        return Err(Error::permanent(format!(
            "validate_config_value: config field `{unknown}` is not declared by the schema; \
             secrets must not be inlined into ResourceConfig - bind them through a typed credential slot instead"
        ))
        .with_source(refused_at(unknown, "field.not_found")));
    }
    if let Some(path) = values.first_secret_path() {
        return Err(Error::permanent(format!(
            "validate_config_value: secret at `{path}` must be bound through a typed credential slot"
        ))
        .with_source(refused_at(path, "secret.plain_text")));
    }
    Ok(())
}

fn refused_at(
    place: nebula_schema::ValuePath,
    code: &'static str,
) -> nebula_schema::ValidationError {
    nebula_schema::ValidationError::builder(code)
        .at(place)
        .build()
}

#[tracing::instrument(level = "debug", skip_all, fields(resource_key = %crate::key_of::<R>()), err)]
fn decode_config<R>(resolved: nebula_schema::ResolvedValues) -> Result<R::Config, Error>
where
    R: Provider,
    R::Config: serde::de::DeserializeOwned,
{
    // Resolution can introduce structured results; enforce resource policy again
    // against the very schema snapshot that admitted those results.
    check_config_fields(resolved.schema(), resolved.values())?;
    resolved.into_typed().map_err(|error| {
        Error::permanent("validate_config_value: failed to deserialize prepared config")
            .with_source(error)
    })
}

struct ConfigExpressionContext<'a> {
    engine: &'a nebula_expression::ExpressionEngine,
    context: nebula_expression::EvaluationContext,
}

impl nebula_schema::ExpressionContext for ConfigExpressionContext<'_> {
    fn evaluate<'a>(
        &'a self,
        program: &'a nebula_schema::CompiledProgram,
    ) -> nebula_schema::EvalFuture<'a> {
        Box::pin(async move {
            self.engine
                .evaluate_compiled(program, &self.context)
                .map_err(|error| {
                    nebula_schema::ValidationError::builder("expression.runtime")
                        .message("resource config expression evaluation failed")
                        .source(error)
                        .build()
                })
        })
    }
}
