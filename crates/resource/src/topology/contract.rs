//! Open [`Topology`] trait — the entry-centric, framework-driven lease contract.
//!
//! A [`Topology<R>`] describes how [`Instance`](crate::resource::Provider::Instance)s
//! are *leased* to callers, but it does **not** own the acquire loop. The
//! framework owns the loop: it runs `try_reserve` (the sync concurrency gate),
//! the fenced [`InstanceStore::checkout`](crate::topology::store::InstanceStore::checkout),
//! the stale-entry destroy, the create-or-accept decision, the cancel-safe
//! guard-wrap, and the on-release return-or-destroy. The topology supplies only
//! thin, R-aware policy hooks (`create_entry` / `entry_instance` / `into_owned_instance`
//! / `accept` / `prepare` / `on_release` / …). The built-in implementations
//! leave checkout, fencing, and destruction to the framework path.
//!
//! This is the inversion the open trait exists for: a custom topology author
//! normally writes zero `store.checkout()` / `resource.destroy()` / stale-loop /
//! epoch-compare code — and for idle entries it *cannot*: hooks receive a
//! read-only [`StoreView`] of the framework store, which exposes no checkout,
//! return, eviction, drain or revoke-fence operation. Custom topology code is
//! still a trusted in-process plugin for long-lived roots, which it manages
//! through the borrowed [`RetainedStore`]; the type system cannot stop it from
//! hiding an alias of a retained lease.
//!
//! # Storage safety
//!
//! Store-bearing hooks receive the framework-owned store. Its clone shares
//! the same terminal and revoke fences; it is not tenant authorization.
//! Trusted topology authors must not cache entries across registration scopes,
//! drain the store outside the documented lifecycle, or retain untracked aliases.
//! Framework abandonment accounting observes only work submitted through
//! framework-owned cleanup paths; it cannot observe ownership discarded inside
//! plugin code.

use std::{future::Future, time::Duration};

use tokio::sync::OwnedSemaphorePermit;

use crate::topology::store::StoreView;
use crate::{
    RetainedStore,
    context::ResourceContext,
    error::{Error, ErrorKind},
    resource::Provider,
    topology::store::PoolStrategy,
    topology_tag::TopologyTag,
};

/// Ownership transferred from topology creation to the framework.
///
/// Retained roots and displaced owners stay in the framework's [`RetainedStore`].
#[derive(Debug)]
#[must_use = "the framework must assume ownership of the created entry"]
pub struct CreatedEntry<E> {
    entry: E,
}

/// Typed failure of a topology-driven credential hook dispatch.
///
/// This boundary preserves framework timeout semantics without inferring them
/// from an [`Error`] message or retry category. Custom topologies return
/// [`Failed`](Self::Failed) for provider/topology errors and
/// [`TimedOut`](Self::TimedOut) only when their bounded hook execution elapsed.
#[derive(Debug, thiserror::Error)]
#[must_use = "credential hook faults must be settled as failure or timeout"]
#[non_exhaustive]
pub enum HookFault {
    /// Provider or topology hook returned an error.
    #[error(transparent)]
    Failed(#[from] Error),
    /// The topology's bounded credential hook execution elapsed.
    #[error("credential topology hook timed out")]
    TimedOut,
}

impl<E> CreatedEntry<E> {
    /// Wraps a freshly created topology entry for transfer to the framework.
    ///
    /// Any retained-root publication or displacement is performed separately
    /// through the framework-owned [`RetainedStore`].
    pub fn new(entry: E) -> Self {
        Self { entry }
    }

    /// Borrows the newly leased entry.
    pub fn entry(&self) -> &E {
        &self.entry
    }

    /// Transfers the fresh lease to its framework owner.
    pub fn into_entry(self) -> E {
        self.entry
    }
}

// ─── AdmissionPhase ──────────────────────────────────────────────────────────

/// Admission phase snapshot for a topology's resource instances.
///
/// Orthogonal to the lifecycle [`ResourcePhase`](crate::state::ResourcePhase):
/// a resource can be `Active` (lifecycle) while `Warming` (admission) until
/// its first connection completes. The authoritative admission gate is always
/// [`Topology::try_reserve`] — this value is advisory only (diagnostics,
/// load-balancer hints, backoff scheduling).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AdmissionPhase {
    /// Instances are available for leasing.
    Ready,
    /// All capacity is in use. `try_reserve` returns
    /// [`Unavailable::Saturated`].
    ///
    /// Advisory only: do not gate admission on this value. The authoritative
    /// gate is `try_reserve`.
    Saturated,
    /// The topology is warming up (cold-start, index build, not yet ready to
    /// serve). `try_reserve` returns [`Unavailable::Warming`].
    Warming,
    /// The topology is mid-reconnect / mid-reset / rebalancing.
    /// `try_reserve` returns [`Unavailable::Recovering`].
    Recovering,
    /// Credentials revoked or instances poisoned.
    /// `try_reserve` returns [`Unavailable::Tainted`].
    Tainted,
}

impl std::fmt::Display for AdmissionPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ready => f.write_str("ready"),
            Self::Saturated => f.write_str("saturated"),
            Self::Warming => f.write_str("warming"),
            Self::Recovering => f.write_str("recovering"),
            Self::Tainted => f.write_str("tainted"),
        }
    }
}

// ─── Load ─────────────────────────────────────────────────────────────────────

/// Optional load snapshot from a topology.
///
/// Minimal placeholder; a future release replaces this with a richer
/// `Load { saturation: f32, est_wait: Option<Duration>, detail: LoadDetail }`
/// shaped after tower `Load`.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct Load {
    /// Saturation in `0.0..=1.0`. `1.0` = fully saturated.
    pub saturation: f32,
}

impl Load {
    /// Constructs a `Load` from a `(used, total)` permit count.
    pub fn permits(used: usize, total: usize) -> Self {
        let saturation = if total == 0 {
            0.0
        } else {
            (used as f32) / (total as f32)
        };
        Self { saturation }
    }
}

// ─── AdmissionStatus ────────────────────────────────────────────────────────

/// Diagnostic admission snapshot for a registered resource: its advisory
/// [`AdmissionPhase`] plus an optional [`Load`]. Returned by
/// [`Manager::admission_status`](crate::Manager::admission_status).
///
/// Advisory only — the authoritative admission gate is always
/// [`Topology::try_reserve`]. Use this for admin APIs, dashboards, and
/// load-balancer hints, never to gate admission.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct AdmissionStatus {
    /// Advisory admission phase.
    pub phase: AdmissionPhase,
    /// Optional load snapshot — `None` for topologies that do not report load
    /// (e.g. resident / permit-less).
    pub load: Option<Load>,
}

// ─── Unavailable ──────────────────────────────────────────────────────────────

/// Typed reason a [`Topology`]'s `try_reserve` could not grant a ticket.
///
/// The variant drives the engine's park/reschedule/fail decision:
/// - [`Saturated`]: capacity full now — park and reschedule after `retry_after`.
/// - [`Warming`]: not yet query-ready (cold-start, index build) — park until
///   next phase-change event.
/// - [`Recovering`]: mid-reconnect / mid-reset / rebalancing.
/// - [`Tainted`]: credentials revoked or instance poisoned — fail or route to
///   recovery-gate.
///
/// [`Saturated`]: Unavailable::Saturated
/// [`Warming`]: Unavailable::Warming
/// [`Recovering`]: Unavailable::Recovering
/// [`Tainted`]: Unavailable::Tainted
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Unavailable {
    /// All capacity is in use right now. Park and retry after `retry_after`
    /// if specified, or on the next `try_reserve` cycle if `None`.
    Saturated {
        /// Suggested delay before retrying, if known.
        retry_after: Option<Duration>,
    },
    /// The topology's instances are not yet ready to serve requests
    /// (cold start, warmup, index build). Retry when the resource moves
    /// to [`AdmissionPhase::Ready`].
    Warming,
    /// The topology is mid-reconnect / mid-reset / rebalancing. Retry when
    /// the resource moves to [`AdmissionPhase::Ready`].
    Recovering,
    /// Credentials revoked or instances poisoned. Route to recovery or fail.
    Tainted,
}

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Saturated { retry_after } => {
                if let Some(after) = retry_after {
                    write!(f, "saturated (retry after {after:?})")
                } else {
                    f.write_str("saturated")
                }
            },
            Self::Warming => f.write_str("warming"),
            Self::Recovering => f.write_str("recovering"),
            Self::Tainted => f.write_str("tainted"),
        }
    }
}

impl Unavailable {
    /// Maps this [`Unavailable`] variant onto the resource [`Error`] the
    /// manager returns to callers when `try_reserve` rejects an acquire.
    ///
    /// Mapping:
    /// - [`Saturated`](Self::Saturated) → `Error::backpressure` (`Backpressure` — retryable with a
    ///   short delay; `retry_after` is passed through when present).
    /// - [`Warming`](Self::Warming) → `Error::transient` (Transient — retry on next
    ///   phase-change event).
    /// - [`Recovering`](Self::Recovering) → `Error::transient` (Transient — retry after
    ///   reconnect).
    /// - [`Tainted`](Self::Tainted) → `Error::revoked` (Revoked/Unavailable — route to
    ///   recovery or fail with a short backoff).
    pub fn into_error(self, context: impl std::fmt::Display) -> Error {
        match self {
            Self::Saturated { retry_after } => {
                if let Some(after) = retry_after {
                    // Topology supplied an explicit retry hint — use Exhausted
                    // so the hint is preserved verbatim rather than overridden
                    // by Backpressure's fixed 50 ms default.
                    Error::new(
                        ErrorKind::Exhausted {
                            retry_after: Some(after),
                        },
                        format!("{context}: topology saturated — retry after {after:?}"),
                    )
                } else {
                    Error::backpressure(format!(
                        "{context}: topology saturated — all capacity in use"
                    ))
                }
            },
            Self::Warming => Error::transient(format!(
                "{context}: topology warming up — not yet ready to serve"
            )),
            Self::Recovering => Error::transient(format!(
                "{context}: topology recovering — mid-reconnect or rebalancing"
            )),
            Self::Tainted => Error::revoked(format!(
                "{context}: topology tainted — credentials revoked or instances poisoned"
            )),
        }
    }
}

// ─── Ticket ───────────────────────────────────────────────────────────────────

/// A held concurrency reservation returned by [`Topology::try_reserve`].
///
/// A `Ticket` IS the reservation: holding it guarantees a concurrency slot is
/// available for the acquire the framework is about to run. Dropping a `Ticket`
/// without leasing releases the reservation (returns the permit). The framework
/// holds the ticket's permit (if any) in the resulting
/// [`ResourceGuard`](crate::guard::ResourceGuard) for the whole lease, so the
/// permit is returned to the topology's semaphore when the guard drops.
///
/// Variants:
/// - **Permit-bearing**: carries an [`OwnedSemaphorePermit`] from a
///   `tokio::Semaphore`. The permit IS the capacity gate — dropping it returns
///   one permit to the pool.
/// - **Infallible**: zero-cost (no capacity constraint, e.g. Resident).
///   Dropping it is a no-op.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
///
/// use nebula_resource::Ticket;
/// use tokio::sync::Semaphore;
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() {
/// // Capacity-gated topology (Pooled, Bounded::Capped): the permit IS the gate.
/// let semaphore = Arc::new(Semaphore::new(1));
/// let permit = semaphore.acquire_owned().await.expect("semaphore is open");
/// let ticket = Ticket::permit(permit);
/// assert!(ticket.into_permit().is_some());
///
/// // Unconstrained topology (Resident, Unbounded): zero-cost, no permit.
/// let ticket = Ticket::infallible();
/// assert!(ticket.into_permit().is_none());
/// # }
/// ```
#[must_use = "dropping a Ticket releases the held permit — use it or explicitly drop"]
pub struct Ticket {
    /// The held permit, or `None` for an infallible (permit-less) ticket.
    permit: Option<OwnedSemaphorePermit>,
}

impl std::fmt::Debug for Ticket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ticket")
            .field("has_permit", &self.permit.is_some())
            .finish()
    }
}

impl Ticket {
    /// Creates a permit-bearing ticket (capacity-gated topologies).
    pub fn permit(permit: OwnedSemaphorePermit) -> Self {
        Self {
            permit: Some(permit),
        }
    }

    /// Creates a zero-cost ticket (Resident / unbounded).
    pub fn infallible() -> Self {
        Self { permit: None }
    }

    /// Consumes the ticket, returning the held capacity permit (if any).
    ///
    /// The framework calls this to move the permit into the
    /// [`ResourceGuard`](crate::guard::ResourceGuard) so it is held for the
    /// whole lease and returned on guard drop.
    #[must_use]
    pub fn into_permit(self) -> Option<OwnedSemaphorePermit> {
        self.permit
    }
}

// ─── MaintenanceSchedule ──────────────────────────────────────────────────────

/// Ceiling on [`MaintenanceSchedule::maintenance_interval`].
///
/// The framework clamps a sweep cadence to `1s..=MAX_MAINTENANCE_INTERVAL`
/// before it arms the reaper's timer: a period too large to add to an
/// `Instant` would otherwise panic inside the ticker the first time a tick
/// is missed, and a sweep rarer than once a day makes every TTL meaningless.
/// Operator settings ([`PoolSettings`](crate::topology::PoolSettings)) and
/// [`Pooled::try_new`](crate::Pooled::try_new) reject a longer interval up
/// front, so for a built-in topology the clamp is never silent.
pub const MAX_MAINTENANCE_INTERVAL: Duration = Duration::from_hours(24);

/// Background-maintenance cadence + TTLs for a topology that runs a reaper.
///
/// Returned by [`Topology::maintenance_schedule`]: the framework spawns a
/// maintenance reaper task only when a topology returns `Some` here and at
/// least one TTL is configured. The reaper runs the framework store's
/// [`evict_stale`](crate::topology::store::InstanceStore::evict_stale) (revoke
/// fence) plus the per-entry [`Topology::idle_evictable`] predicate
/// (fingerprint / max-lifetime / idle-timeout), destroying evicted entries via
/// [`Topology::into_owned_instance`] → [`Provider::destroy`].
#[derive(Debug, Clone, Copy)]
pub struct MaintenanceSchedule {
    /// Idle-timeout TTL, if configured.
    pub idle_timeout: Option<Duration>,
    /// Max-lifetime TTL, if configured.
    pub max_lifetime: Option<Duration>,
    /// Interval between maintenance sweeps; the framework clamps it between
    /// one second and [`MAX_MAINTENANCE_INTERVAL`].
    pub maintenance_interval: Duration,
}

// ─── Topology trait ───────────────────────────────────────────────────────────

/// Author-facing, framework-driven lease policy for a resource's instances.
///
/// A `Topology<R>` describes *how* already-built, already-authorized instances
/// are leased to callers under concurrency — but the **framework owns the
/// acquire loop and the credential-revoke fence**. The topology supplies thin
/// R-aware hooks the framework calls *inside* its own loop. Topology policy
/// must not implement a competing store or destruction path.
///
/// # Entry-centric
///
/// [`Entry`](Topology::Entry) is the leasable unit the framework stores in its
/// [`InstanceStore<Self::Entry>`](crate::topology::store::InstanceStore). The guard holds the same `Entry` for the
/// whole lease, so per-entry metadata (`created_at` for max-lifetime,
/// `fingerprint`, `checkout_count`) survives the checkout → lease → return
/// round-trip:
///
/// - **Pooled**: `Entry = PoolEntry<R>` (instance + metrics + fingerprint).
/// - **Resident**: `Entry = Arc<R::Instance>`; a retained master and its leases
///   share ownership. Final-owner extraction alone yields a destroyable instance.
/// - **Permit-only**: a thin id/handle entry, or `()`-shaped.
///
/// # The framework acquire loop (what the topology does NOT write)
///
/// The framework reserves capacity, snapshots the credential epoch, and
/// checks out a fenced entry or calls `create_entry`. It immediately arms the
/// active entry and transfers all stale/displaced entries to cleanup ownership
/// before any subsequent await. After `accept` and `prepare`, a guard owns
/// that same entry. Release runs policy then either returns it through the
/// terminal/revoke fence or extracts its final owner for destruction.
///
/// A topology that writes `resource.destroy`, a competing checkout loop, or
/// a revoke epoch-compare is doing the framework's job.
///
/// # Storage and trust
///
/// Hooks see the idle store only through a read-only [`StoreView`], so they
/// cannot take or re-fence idle entries. The store and `SlotIdentity` are not
/// tenant authority.
/// Trusted custom topologies must preserve registration scope and transfer
/// retained owners in [`RetainedStore`]; they must not hide lifecycle owners
/// inside topology fields. Terminal `quiesce` receives no entry ownership.
/// Accounting covers only owners published into the framework stores. Cloning
/// strong aliases out of retained leases or forgetting those aliases/leases
/// violates this mandatory lifecycle contract; the type system cannot prevent
/// such escapes by trusted in-process plugins. Built-in Resident keeps its
/// current master in the store, but every guard owns an `Arc` alias of it, so a
/// master displaced by a reload or recreate lives, untracked by the store,
/// until its last guard is released; Resident counts and bounds those
/// generations itself.
///
/// # Not a trait object
///
/// `Topology<R>` is reached monomorphically through
/// [`ManagedResource<R>`](crate::ManagedResource) — do not attempt
/// `Box<dyn Topology<R>>`. The trait is intentionally not object-safe.
///
/// # Async dispatch
///
/// The async hooks are plain `async fn` in trait (RPITIT), **not**
/// `#[async_trait]`: topologies are reached monomorphically inside
/// `ManagedResource<R>`, so the boxed future `#[async_trait]` allocates per
/// call bought nothing. A cache-hit acquire+release round trip previously paid
/// 3 heap allocations on the default hook path (`accept` and `prepare` on
/// acquire, `on_release` on release) that `#[async_trait]` inserted at the
/// trait level — see `benches/acquire.rs` for the wall-clock regression guard.
/// An implementor writes plain `async fn` bodies; only the returned future must
/// be `Send`.
///
/// Sync hooks (`try_reserve`, `entry_instance`, `into_owned_instance`, `phase`,
/// `load`, `pools`, …) stay plain sync.
pub trait Topology<R: Provider>: Send + Sync + 'static {
    /// The leasable unit the framework stores and the guard holds.
    ///
    /// - Pooled: `PoolEntry<R>` (one connection handle + metrics).
    /// - Resident: `Arc<R::Instance>` (a shared owning lease).
    /// - Permit-only: a thin id/handle, or `()`-shaped.
    type Entry: Send + Sync + 'static;

    // ── concurrency gate ────────────────────────────────────────────────────

    /// Non-blocking concurrency gate. Returns a permit-bearing [`Ticket`] or a
    /// typed [`Unavailable`].
    ///
    /// The `Ticket` IS the reservation — holding it guarantees a concurrency
    /// entry is available for the acquire the framework runs next; the framework
    /// moves the ticket's permit into the resulting guard so it is held for the
    /// whole lease. This resolves the check-then-acquire TOCTOU: success hands
    /// back a held capacity token, not a readiness boolean.
    ///
    /// # Errors
    ///
    /// Returns [`Unavailable`] with the typed reason (`Saturated` / `Warming`
    /// / `Recovering` / `Tainted`) when the topology cannot admit another
    /// lease right now. The caller maps this onto a resource [`Error`] via
    /// [`Unavailable::into_error`] — `Saturated` (no `retry_after`) becomes
    /// typed [`Backpressure`](crate::error::ErrorKind::Backpressure), never a
    /// bare timeout; see [`into_error`](Unavailable::into_error) for the full
    /// per-variant mapping.
    fn try_reserve(&self, store: StoreView<'_, Self::Entry>) -> Result<Ticket, Unavailable>;

    // ── entry lifecycle (framework-driven) ───────────────────────────────────

    /// Make one fresh, credential-resolved leasable entry.
    ///
    /// Pooled builds `PoolEntry { instance: <R::create>, metrics: now,
    /// fingerprint }`; Resident shares its master via `Arc<R::Instance>`;
    /// a permit pool stores an id/handle. Credentials
    /// are resolved into the resource's slot cells before this runs. The
    /// framework drives it on an idle-miss (during acquire) and during
    /// warmup.
    ///
    /// Store strong retained roots in `retained`; keep only [`crate::RetainedId`],
    /// metadata, or weak references in topology fields. Publication rejected by
    /// the terminal fence still transfers the supplied entry to framework cleanup.
    ///
    /// # Errors
    ///
    /// Returns the entry creation or sharing error; the framework fails the acquire and
    /// drops the held permit, releasing capacity.
    fn create_entry(
        &self,
        resource: &R,
        config: &R::Config,
        ctx: &ResourceContext,
        retained: &RetainedStore<Self::Entry>,
    ) -> impl Future<Output = Result<CreatedEntry<Self::Entry>, Error>> + Send;

    /// Project a held entry to its leasable instance — the guard's `Deref`
    /// target. Pooled: `&entry.instance`; Resident: the entry itself.
    fn entry_instance<'s>(&self, entry: &'s Self::Entry) -> &'s R::Instance;

    /// Consumes an entry and yields its instance only when this owner may destroy it.
    ///
    /// Exclusive entries return `Some(instance)`. Shared entries return `None`
    /// while a retained master or another lease owns the instance; the final
    /// owner returns `Some`. All lifecycle owners must use this conversion.
    // guard-justified: `&self` borrows the framework-owned topology while the
    // `entry` argument is consumed — `into_*` names the entry→instance
    // conversion, not a `self`-consuming builder, so wrong_self_convention is a
    // false match here.
    #[expect(
        clippy::wrong_self_convention,
        reason = "topology is borrowed, the entry argument is consumed; the conversion is entry→instance"
    )]
    fn into_owned_instance(&self, entry: Self::Entry) -> Option<R::Instance>;

    /// Quiesces policy-owned background state after the framework closes stores.
    ///
    /// This hook never receives entry ownership. Even if it fails, panics, or
    /// hangs, the framework drains retained roots and tears them down separately.
    /// It runs while issued guards may still be live: it must neither invalidate
    /// their instances nor wait for those guards to release. Stop only policy-owned
    /// background work here. Physical shutdown belongs exclusively to
    /// [`Provider::destroy`] after [`Self::into_owned_instance`] yields the final owner.
    /// Relinquishing a retained root does not physically destroy a shared instance.
    fn quiesce(&self) -> impl Future<Output = Result<(), Error>> + Send {
        async { Ok(()) }
    }

    /// Validate a checked-out idle entry **in place** before it is leased
    /// (Pooled: stale-fingerprint / max-lifetime / `is_broken` /
    /// `test_on_checkout`).
    ///
    /// `false` ⇒ the framework destroys the entry
    /// ([`into_owned_instance`](Topology::into_owned_instance) → [`Provider::destroy`]) and
    /// loops to the next idle entry, then `create_entry`. Default `true` (no
    /// post-checkout policy).
    ///
    /// For a resource with credential slots this is also where a topology that
    /// reuses instances refuses one built with an older credential: the refresh
    /// dispatch reaches only the instances idle at that moment, so compare the
    /// entry's own
    /// [`credential_slot_epoch`](crate::HasCredentialSlots::credential_slot_epoch)
    /// with the live one, and bring it up to date with
    /// [`Provider::on_credential_refresh`] or return `false`. The built-in
    /// topologies do this. For the same reason the framework asks about an
    /// entry it has just created when a slot changed during
    /// [`create_entry`](Topology::create_entry), which may have used either
    /// credential; also on a topology that does not [pool](Topology::pools).
    fn accept(
        &self,
        _entry: &mut Self::Entry,
        _resource: &R,
        _ctx: &ResourceContext,
    ) -> impl Future<Output = bool> + Send {
        async { true }
    }

    /// Per-acquire session-init on the entry about to be leased (Pooled
    /// `PoolProvider::prepare`, `SET search_path`, …).
    ///
    /// # Errors
    ///
    /// `Err` ⇒ the framework destroys the entry and fails the acquire.
    fn prepare(
        &self,
        _entry: &mut Self::Entry,
        _resource: &R,
        _ctx: &ResourceContext,
    ) -> impl Future<Output = Result<(), Error>> + Send {
        async { Ok(()) }
    }

    /// Reset / recycle a released entry before the framework returns it (rollback
    /// txn, reset PRAGMAs, UNSUBSCRIBE, `PoolProvider::recycle`). Runs on the
    /// release path, **before** the framework's revoke-epoch fence.
    ///
    /// - `Ok(true)` → the framework keeps the entry: if [`pools`](Topology::pools)
    ///   it runs the store's revoke-epoch fence and recycles, else it destroys.
    /// - `Ok(false)` → the framework destroys the entry (do not recycle).
    /// - `Err(_)` → the framework destroys the entry.
    ///
    /// The `resource` handle is supplied so a pooling topology can run the
    /// `PoolProvider::recycle` / `is_broken` policy here. The framework already
    /// destroys a *tainted* lease before calling this, so taint is not a case
    /// the hook handles.
    ///
    /// Default `Ok(true)` (no reset; recycle if the topology pools).
    fn on_release(
        &self,
        _entry: &mut Self::Entry,
        _resource: &R,
    ) -> impl Future<Output = Result<bool, Error>> + Send {
        async { Ok(true) }
    }

    /// Whether a released, kept entry returns to the framework idle store.
    ///
    /// Pooled: `true`; Resident / pure-permit: `false` (a released entry is
    /// dropped via `into_owned_instance` → destroy, never pooled). Default `false`.
    fn pools(&self) -> bool {
        false
    }

    /// Whether at most one instance may exist at a time: a serial port, a
    /// device that accepts one session.
    ///
    /// When `true`, the framework creates an instance only after `destroy` of
    /// the previous one ended, on every path that creates one: acquire, warmup
    /// and refill, also after a config reload and for a same-identity
    /// replacement. An acquire that passed
    /// [`try_reserve`](Topology::try_reserve) in between waits for it, up to
    /// its deadline. An instance whose `destroy` failed or ran out of time
    /// counts as gone. When `false` (the default), a stale instance is closed in the
    /// background while its successor already serves.
    ///
    /// The rule covers instances created while it is `true`: a row that was
    /// registered with a topology returning `false` before is not waited for,
    /// and neither is one that was removed before the identity was registered
    /// again.
    /// It does not limit leases; a topology with one instance to hand out
    /// admits one lease in [`try_reserve`](Topology::try_reserve). Not for a
    /// topology whose leases share an instance the
    /// [`RetainedStore`] keeps.
    fn single_instance(&self) -> bool {
        false
    }

    /// Whether this **non-pooling** topology tears down its own
    /// credential-bound instances on revoke (instead of relying on the
    /// framework store's revoke-epoch fence, which only reaches *pooled* idle
    /// entries).
    ///
    /// A shared/multiplexed instance (a gRPC channel, a WebSocket, the
    /// `Resident` cell) is held continuously and never enters the idle store,
    /// so the store fence cannot evict it; its revoke teardown must run through
    /// [`dispatch_credential_hook`](Topology::dispatch_credential_hook). A
    /// topology that holds credential-bound state on `pools() == false` MUST
    /// override both this (to `true`) and the hook, or a revoked credential
    /// keeps serving. Typed and resolved registration return a permanent
    /// error when the resource declares credential slots and this stays
    /// `false` on a non-pooling topology, even before any slot is bound.
    ///
    /// Ignored when [`pools`](Topology::pools) is `true` (the store fence
    /// covers pooled entries). Default `false` — a non-pooling topology opts in
    /// only when it genuinely handles its own revoke.
    fn handles_own_revoke(&self) -> bool {
        false
    }

    /// The idle capacity cap the framework applies to this topology's store.
    ///
    /// `Some(n)` caps the framework idle queue at `n` entries (Pooled: `max_size`
    /// — an idle entry beyond the concurrency cap can never be leased, so it is
    /// pure waste); `None` is unbounded (Resident / permit-only topologies whose
    /// store stays empty). Read once at registration to build
    /// `ManagedResource::store`. Default `None`.
    fn store_capacity(&self) -> Option<usize> {
        None
    }

    /// How many leases this topology admits at once, `None` for no limit.
    ///
    /// Managed attempts queue for this many places with nothing checked out,
    /// so an attempt past the limit waits its turn instead of being refused by
    /// [`try_reserve`](Topology::try_reserve). Default: the
    /// [`store_capacity`](Topology::store_capacity), which is the same number
    /// for a pool. Override it when the two differ: a topology that caps
    /// leases but pools nothing.
    fn lease_capacity(&self) -> Option<usize> {
        self.store_capacity()
    }

    /// The idle-queue ordering the framework applies to this topology's store
    /// (see [`PoolStrategy`]): checkout always pops the front; the strategy
    /// chooses the push side on return. Read once at registration alongside
    /// [`store_capacity`](Topology::store_capacity).
    ///
    /// Only meaningful for topologies whose store can hold more than one idle
    /// entry (Pooled overrides this with its configured strategy); single-entry
    /// and permit-only topologies are unaffected by either choice. Default
    /// [`PoolStrategy::Fifo`] — even wear, the least surprising order for a
    /// custom topology that never opted in.
    fn queue_strategy(&self) -> PoolStrategy {
        PoolStrategy::Fifo
    }

    // ── warmup / maintenance (framework-driven over the store) ──────────────

    /// Idle count the framework pre-warms by calling
    /// [`create_entry`](Topology::create_entry) + depositing into the store
    /// (fenced) at registration. `0` = no warmup. Default `0`.
    fn warmup_target(&self, _config: &R::Config) -> usize {
        0
    }

    /// How the framework creates the [`warmup_target`](Topology::warmup_target)
    /// entries: not at all, one at a time, concurrently, or one at a time with
    /// a delay between creates. Default
    /// [`Sequential`](crate::topology::pooled::config::WarmupStrategy::Sequential).
    /// It governs the eager warmup only; the maintenance refill that keeps
    /// the idle floor is the floor itself and runs regardless.
    fn warmup_strategy(&self) -> crate::topology::pooled::config::WarmupStrategy {
        crate::topology::pooled::config::WarmupStrategy::Sequential
    }

    /// Predicate for the framework maintenance reaper: should this idle entry be
    /// evicted now (Pooled: stale-fingerprint / max-lifetime / idle-timeout)?
    ///
    /// The framework already evicts revoke-stale entries via the store's
    /// [`evict_stale`](crate::topology::store::InstanceStore::evict_stale); this
    /// predicate covers only the non-revoke arms. Default `false`.
    fn idle_evictable(&self, _entry: &Self::Entry) -> bool {
        false
    }

    /// `Some(schedule)` if the framework should spawn a maintenance reaper for
    /// this topology, `None` = none. Default `None`.
    fn maintenance_schedule(&self) -> Option<MaintenanceSchedule> {
        None
    }

    // ── credential rotation / revoke fence ──────────────────────────────────

    /// Per-slot credential rotation hook, framework-driven over the live store.
    ///
    /// The framework passes a read-only [`StoreView`] so a pooling topology
    /// can walk its idle entries through
    /// [`read_idle`](StoreView::read_idle), which holds the same lock
    /// `checkout` / `return_entry` take, so no checkout can interleave
    /// mid-rotation. The view cannot take or retain idle entries.
    ///
    /// `refresh = true` selects `Provider::on_credential_refresh`, `false`
    /// `Provider::on_credential_revoke`. Default no-op: a topology with no
    /// pooled instances has nothing to rotate over the store.
    ///
    /// Honour the refresh hook's answer: an instance it answered
    /// [`CredentialRefresh::Replace`](crate::CredentialRefresh::Replace) for,
    /// or failed on, must not be handed out as it is
    /// ([`accept`](Topology::accept) is the place to refuse it).
    ///
    /// A multiplexed / shared topology (`pools() == false` holding a
    /// credential-bearing singleton — a gRPC channel, a WebSocket) that is
    /// **not** in the framework store cannot be reached by the store's
    /// revoke-epoch fence, so its revoke teardown MUST run here. The default
    /// no-op leaks streams on revoke for such a topology; registration rejects
    /// a credential-bearing non-pooling topology unless it declares
    /// [`handles_own_revoke`](Topology::handles_own_revoke).
    ///
    /// # Errors
    ///
    /// Returns the first typed hook fault; the framework preserves timeout as
    /// terminal timeout accounting instead of collapsing it into an error.
    ///
    /// # Panics
    ///
    /// Custom topologies are trusted in-process plugins. Under
    /// `panic = "unwind"`, the framework boundary converts a panic into a
    /// terminal failed observation. Under `panic = "abort"`, Rust terminates
    /// the process before any framework settlement can run; no API can
    /// provide in-process recovery in that build mode.
    fn dispatch_credential_hook(
        &self,
        _resource: &R,
        _store: StoreView<'_, Self::Entry>,
        _retained: &RetainedStore<Self::Entry>,
        _slot: &str,
        _refresh: bool,
    ) -> impl Future<Output = Result<(), HookFault>> + Send {
        async { Ok(()) }
    }

    /// Sets the live config fingerprint, so entries built from another config
    /// evict on the next sweep / acquire.
    ///
    /// Called with the admitted config's fingerprint once at registration,
    /// before any other hook can create an entry, and again at every config
    /// reload. Default no-op (topologies that track no fingerprint).
    fn set_fingerprint(&self, _fingerprint: u64) {}

    /// Takes over the identity-scoped state of `previous`, the registration of
    /// the same row identity this one is about to replace.
    ///
    /// Called once, before this registration is published and while no
    /// caller can reach it, so the successor never serves under state of its
    /// own that the identity already spent. `Pooled` and `Bounded` share their
    /// lease budget this way: leases the displaced registration still holds
    /// keep counting against `max_size` or the cap. Default no-op.
    fn inherit_from(&self, _previous: &Self) {}

    /// Leases holding this topology's checkout budget right now, across every
    /// registration sharing it; `None` for a topology with no such budget.
    ///
    /// Idle refill and warmup count these next to their own in-flight work, so
    /// a successor does not create instances the displaced registration's
    /// leases already account for.
    fn leases_out(&self) -> Option<usize> {
        None
    }

    /// Instances this topology built that are still alive, when it tracks them
    /// (`Resident`: the current master plus displaced ones leases hold).
    /// Reported in [`ResourceHealthSnapshot::live_instances`](crate::ResourceHealthSnapshot::live_instances).
    fn live_instances(&self) -> Option<usize> {
        None
    }

    // ── availability surface ────────────────────────────────────────────────

    /// Returns the current admission phase.
    ///
    /// Advisory only — do not gate admission on this value. The authoritative
    /// gate is [`try_reserve`](Topology::try_reserve).
    fn phase(&self, _store: StoreView<'_, Self::Entry>) -> AdmissionPhase {
        AdmissionPhase::Ready
    }

    /// Returns an optional load snapshot.
    fn load(&self, _store: StoreView<'_, Self::Entry>) -> Option<Load> {
        None
    }

    /// Topology identifier tag for rotation / diagnostic spans.
    ///
    /// The built-in [`Pooled`](crate::topology::Pooled) /
    /// [`Resident`](crate::topology::Resident) topologies override this with
    /// [`TopologyTag::Pool`] / [`TopologyTag::Resident`]; the default
    /// [`TopologyTag::Custom`] labels an author-supplied open topology.
    fn tag(&self) -> TopologyTag {
        TopologyTag::Custom
    }
}

// ─── NoTopology ─────────────────────────────────────────────────────────────

/// A zero-cost no-op topology for resources whose lifecycle is **not** managed
/// by the resource [`Manager`](crate::Manager).
///
/// Some `Provider` types (e.g. engine daemon sources) implement the
/// [`Provider`] trait for its metadata / lifecycle
/// hooks but are never acquired through the resource Manager's lease pipeline —
/// they are owned by a different runtime. Such a resource still has to name a
/// [`Provider::Topology`]; `NoTopology`
/// is the marker that says "this resource is not leased here". Its
/// [`try_reserve`](Topology::try_reserve) always grants an infallible ticket and
/// its `create_entry` always errors, so a `NoTopology` resource is never actually
/// acquired through the lease pipeline — by construction, not by convention.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoTopology;

impl<R: Provider> Topology<R> for NoTopology {
    type Entry = R::Instance;

    fn try_reserve(&self, _store: StoreView<'_, R::Instance>) -> Result<Ticket, Unavailable> {
        Ok(Ticket::infallible())
    }

    async fn create_entry(
        &self,
        _resource: &R,
        _config: &R::Config,
        _ctx: &ResourceContext,
        _retained: &RetainedStore<Self::Entry>,
    ) -> Result<CreatedEntry<R::Instance>, Error> {
        Err(Error::permanent(
            "NoTopology: this resource is not leased through the resource Manager",
        ))
    }

    fn entry_instance<'s>(&self, entry: &'s R::Instance) -> &'s R::Instance {
        entry
    }

    fn into_owned_instance(&self, entry: R::Instance) -> Option<R::Instance> {
        Some(entry)
    }
}
