//! Configuration types for the [`Manager`](super::Manager).
//!
//! - [`ManagerConfig`] — manager construction parameters
//! - [`RegistrationSpec`] — the single parameter aggregate consumed by
//!   [`Manager::register`](super::Manager::register)
//! - [`RegisterOptions`] — scope / recovery / slot-identity knobs
//! - [`ShutdownConfig`] — graceful shutdown tuning
//! - [`DrainTimeoutPolicy`] — what to do on drain timeout (#302)

use std::{sync::Arc, time::Duration};

use nebula_core::ScopeLevel;

use crate::{recovery::gate::RecoveryGate, resource::Provider};

/// Policy that controls what `graceful_shutdown` does when the
/// drain phase expires with handles still outstanding (#302).
///
/// Before this split, `graceful_shutdown` always proceeded to
/// `registry.clear()` even on timeout, dropping live `ManagedResource`s
/// while handles remained outstanding. That turned a cooperative shutdown
/// into a use-after-logical-drop. The policy makes the choice explicit.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DrainTimeoutPolicy {
    /// On drain timeout, return
    /// [`ShutdownError::DrainTimeout`](super::ShutdownError::DrainTimeout)
    /// **without** clearing the registry.
    /// Live handles remain valid and the caller decides what to do next.
    /// This is the default — it preserves the "graceful" guarantee.
    #[default]
    Abort,
    /// On drain timeout, log, clear the registry anyway, and report the
    /// outstanding-handle count in [`ShutdownReport`](super::ShutdownReport).
    /// The report is explicitly incomplete (`release_queue_drained = false`).
    /// Cleanup stays open for late handles while the manager remains alive;
    /// dropping the manager ends that opportunity. This does not revoke
    /// Rust references or prove that external activity has stopped.
    Force,
}

/// Configuration for graceful shutdown.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ShutdownConfig {
    /// How long to wait for in-flight handles from the first shutdown call.
    /// Retained and idle roots retire concurrently so their child guards can release.
    /// Cancellation and retry preserve this original deadline and policy.
    pub drain_timeout: Duration,
    /// What to do on drain timeout. Default: [`DrainTimeoutPolicy::Abort`].
    pub on_drain_timeout: DrainTimeoutPolicy,
    /// Cooperative budget for terminal publication, retirement and release-worker joining.
    /// Finalization gets at most this duration and never extends past the first call's
    /// `drain_timeout + release_queue_timeout` envelope. On expiry owned tasks are
    /// aborted and their termination is awaited. Publication/finalization failure with
    /// live guards retains release workers for late cleanup while the manager lives.
    /// Blocking future polls or destructors cannot be preempted by Tokio, so
    /// abort acknowledgement may exceed this budget. This ownership includes
    /// cooperative nested cleanup and the bounded rescue dispatcher.
    pub release_queue_timeout: Duration,
}

impl Default for ShutdownConfig {
    fn default() -> Self {
        Self {
            drain_timeout: Duration::from_secs(30),
            on_drain_timeout: DrainTimeoutPolicy::Abort,
            release_queue_timeout: Duration::from_secs(10),
        }
    }
}

impl ShutdownConfig {
    /// Override the drain timeout, returning `self` for chaining.
    ///
    /// `#[non_exhaustive]` prevents external crates from using struct
    /// literal construction; this (and the sibling setters) is the
    /// forward-compatible entry point for per-field customization.
    #[must_use]
    pub fn with_drain_timeout(mut self, timeout: Duration) -> Self {
        self.drain_timeout = timeout;
        self
    }

    /// Override the drain-timeout policy.
    #[must_use]
    pub fn with_drain_timeout_policy(mut self, policy: DrainTimeoutPolicy) -> Self {
        self.on_drain_timeout = policy;
        self
    }

    /// Override the release-queue timeout budget.
    #[must_use]
    pub fn with_release_queue_timeout(mut self, timeout: Duration) -> Self {
        self.release_queue_timeout = timeout;
        self
    }
}

/// Configuration for the [`Manager`](super::Manager).
///
/// `#[non_exhaustive]`: like the sibling [`ShutdownConfig`] /
/// [`RegisterOptions`], new tuning fields must be additive without a
/// breaking struct-literal change. Construct via [`ManagerConfig::default`]
/// then the `with_*` setters.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ManagerConfig {
    /// Number of background workers in each cleanup execution lane.
    ///
    /// Entry release and framework coordinator lanes each receive this many
    /// workers so a coordinator waiting for leases cannot starve their return.
    ///
    /// A worker runs many cleanup jobs at once rather than one at a time, so
    /// a teardown that hangs on its backend does not hold up the releases of
    /// other resources (see the [`release_queue`](crate::release_queue) module
    /// docs). The count sets how many tasks share that work, not how many
    /// teardowns can be in flight; raise it for CPU-heavy hooks, not for slow
    /// ones. Zero is raised to one.
    ///
    /// Defaults to 2.
    pub release_queue_workers: usize,
    /// Maximum number of retirement commands waiting for the bounded supervisor.
    ///
    /// One whole-key removal is one command and can own multiple rows. The
    /// supervisor closes up to 32 rows at once, whatever the number of
    /// workers, so a few rows on a dead backend do not hold up the others.
    /// Synchronous replacement and removal return typed
    /// backpressure before mutating the registry when command capacity is
    /// exhausted. Defaults to 256.
    pub retirement_queue_capacity: usize,
    /// Optional shared metrics registry for telemetry counters.
    ///
    /// When `Some`, the manager records resource operation counters
    /// (`acquire_total`, `release_total`, etc.) into the registry.
    /// When `None`, metrics are silently skipped (zero overhead).
    pub metrics_registry: Option<Arc<nebula_metrics::MetricsRegistry>>,
    /// Default acquire-slow-log threshold (sqlx `acquire_slow_threshold`
    /// precedent).
    ///
    /// `knob`: `acquire_slow_threshold` | `default`: `None` (no slow-acquire
    /// logging) | `rationale`: an acquire that takes unexpectedly long is a
    /// backend-health or pool-sizing signal an operator wants surfaced
    /// without wiring a histogram dashboard first. When `Some(threshold)`,
    /// an acquire whose total wall-clock time (lookup through guard mint or
    /// terminal failure) exceeds `threshold` emits one
    /// `tracing::warn!(target: "resource")` naming the resource key, scope,
    /// and elapsed time — **at most once per acquire** (the check runs once,
    /// at completion, not on a timer). This is the manager-wide default;
    /// [`AcquireOptions::with_acquire_slow_threshold`](crate::AcquireOptions::with_acquire_slow_threshold)
    /// overrides it per call. Distinct from
    /// [`AcquireOptions::deadline`](crate::AcquireOptions::deadline): the
    /// deadline is an enforced budget an acquire is cancelled/rejected for
    /// exceeding, while the slow threshold is purely observational — an
    /// acquire that succeeds slowly still succeeds, it is just logged. A
    /// threshold larger than the deadline never fires (the acquire fails
    /// from the deadline first); a threshold smaller than the deadline warns
    /// on a still-successful-but-sluggish acquire before the deadline would
    /// have failed it.
    pub acquire_slow_threshold: Option<Duration>,
    /// Buffer size of the lifecycle [`ResourceEvent`](crate::ResourceEvent)
    /// bus.
    ///
    /// The bus drops the oldest unread event for a subscriber that falls this
    /// far behind, so a burst larger than the buffer loses lifecycle events.
    /// Size it for the peak event rate times the slowest consumer's latency,
    /// and watch [`Manager::event_bus_stats`](super::Manager::event_bus_stats)
    /// for drops. Values below 1 are treated as 1. Defaults to 256.
    pub event_bus_capacity: usize,
    /// Store shared by every worker process for
    /// [`LimitScope::Cluster`](crate::rate_limit::LimitScope::Cluster) rate
    /// limits. `None` (the default) keeps every limit in this process, with a
    /// warning for each row whose policy asks for a cluster-wide limit.
    pub shared_limit_store: Option<crate::rate_limit::SharedLimitStore>,
    /// Secret-free availability observer of bound credentials. `Some` makes
    /// every credential-bound row
    /// [`StrictPerAcquire`](crate::CredentialAdmissionProfile::StrictPerAcquire):
    /// each acquire and create reads its credentials' availability first,
    /// and a credential store outage refuses new credentialed work.
    /// `None` (the default) leaves such rows
    /// [`InterimRowGate`](crate::CredentialAdmissionProfile::InterimRowGate)
    /// with a one-time warning; the default becomes strict before the API
    /// freeze.
    pub credential_observer: Option<CredentialObserverHandle>,
}

/// The credential availability observer a strict [`Manager`](super::Manager)
/// reads through; see [`ManagerConfig::with_credential_observer`].
#[derive(Clone)]
pub struct CredentialObserverHandle(Arc<dyn nebula_credential::CredentialAvailabilityObserver>);

impl CredentialObserverHandle {
    /// Wraps `observer`.
    #[must_use]
    pub fn new(observer: Arc<dyn nebula_credential::CredentialAvailabilityObserver>) -> Self {
        Self(observer)
    }

    pub(crate) fn into_observer(
        self,
    ) -> Arc<dyn nebula_credential::CredentialAvailabilityObserver> {
        self.0
    }
}

impl std::fmt::Debug for CredentialObserverHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CredentialObserverHandle")
    }
}

impl Default for ManagerConfig {
    fn default() -> Self {
        Self {
            release_queue_workers: 2,
            retirement_queue_capacity: 256,
            metrics_registry: None,
            acquire_slow_threshold: None,
            event_bus_capacity: 256,
            shared_limit_store: None,
            credential_observer: None,
        }
    }
}

impl ManagerConfig {
    /// Makes every credential-bound row strict: each acquire and create
    /// reads its bound credentials' availability through `observer` first
    /// (see [`credential_observer`](Self::credential_observer)). Take the
    /// observer from the credential resolver the manager's rows are bound
    /// through (`CredentialSlotResolver::into_availability_observer`).
    #[must_use]
    pub fn with_credential_observer(
        mut self,
        observer: Arc<dyn nebula_credential::CredentialAvailabilityObserver>,
    ) -> Self {
        self.credential_observer = Some(CredentialObserverHandle::new(observer));
        self
    }

    /// Enforces cluster-wide rate limits through `store`.
    #[must_use]
    pub fn with_shared_limit_store(
        mut self,
        store: Arc<dyn crate::rate_limit::ErasedLimitStore>,
    ) -> Self {
        self.shared_limit_store = Some(crate::rate_limit::SharedLimitStore(store));
        self
    }

    /// Override the number of background release-queue workers per lane.
    ///
    /// Zero is raised to one: a queue with no worker would accept cleanup
    /// and never run it.
    #[must_use]
    pub fn with_release_queue_workers(mut self, workers: usize) -> Self {
        self.release_queue_workers = workers;
        self
    }

    /// Sets the bounded retirement-publication capacity.
    #[must_use]
    pub fn with_retirement_queue_capacity(mut self, capacity: usize) -> Self {
        self.retirement_queue_capacity = capacity.max(1);
        self
    }

    /// Attach a shared metrics registry for telemetry counters.
    #[must_use]
    pub fn with_metrics_registry(mut self, registry: Arc<nebula_metrics::MetricsRegistry>) -> Self {
        self.metrics_registry = Some(registry);
        self
    }

    /// Sets the manager-wide default acquire-slow-log threshold. See
    /// [`Self::acquire_slow_threshold`] for the WARN contract and its
    /// interplay with [`AcquireOptions::deadline`](crate::AcquireOptions::deadline).
    #[must_use]
    pub fn with_acquire_slow_threshold(mut self, threshold: Duration) -> Self {
        self.acquire_slow_threshold = Some(threshold);
        self
    }

    /// Sets the lifecycle event bus buffer size (minimum 1). See
    /// [`Self::event_bus_capacity`].
    #[must_use]
    pub fn with_event_bus_capacity(mut self, capacity: usize) -> Self {
        self.event_bus_capacity = capacity.max(1);
        self
    }
}

/// Extended options for resource registration.
///
/// Used with the `register_*_with` convenience methods to configure
/// recovery beyond the simple `register_*` defaults.
///
/// Per slot model, credential bindings are no longer threaded through
/// registration: the `resource: R` value handed to `Manager::register*`
/// already carries resolved credentials in its slot fields. The
/// [`slot_identity`](Self::slot_identity) here is the **collision-free
/// structural identity** over those resolved bindings (per credential
/// isolation / slot model) — it does **not** carry secrets; it only lets
/// the registry keep two resolved-credential registrations on **separate
/// rows** so they cannot share one runtime (cross-tenant bleed). Set it
/// from the resolved `(slot, credential)` pairs via
/// [`with_slot_bindings`](Self::with_slot_bindings).
///
/// `#[non_exhaustive]`: like the sibling [`ShutdownConfig`] /
/// [`DrainTimeoutPolicy`], new tuning fields must be additive without a
/// breaking struct-literal change. Construct via
/// [`RegisterOptions::default`] then the `with_*` setters.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RegisterOptions {
    /// Scope level for the resource (default: `Global`).
    pub scope: ScopeLevel,
    /// A recovery gate shared by the rows of one backend. `None` gives the row
    /// a gate of its own, as [`Provider::resilience`] declares it.
    pub recovery_gate: Option<Arc<RecoveryGate>>,
    /// Collision-free structural slot identity over this registration's
    /// resolved per-slot credential bindings. Defaults to
    /// [`SlotIdentity::Unbound`](crate::dedup::SlotIdentity) — a
    /// registration with no resolved slots keeps the
    /// single-row-per-`(key, scope)` dedup behaviour. Set it (via
    /// [`with_slot_bindings`](Self::with_slot_bindings)) so two different
    /// resolved credentials at the same key+scope get distinct runtimes.
    /// Equality is exact and structural (no digest), so two distinct
    /// resolved binding sets can never alias onto one row.
    pub slot_identity: crate::dedup::SlotIdentity,
}

impl RegisterOptions {
    /// The resolved-credential structural identity for this registration,
    /// for callers that express it through the options struct rather than
    /// building a [`RegistrationSpec`] directly.
    #[must_use]
    pub fn effective_slot_identity(&self) -> crate::dedup::SlotIdentity {
        self.slot_identity.clone()
    }
}

impl Default for RegisterOptions {
    fn default() -> Self {
        Self {
            scope: ScopeLevel::Global,
            recovery_gate: None,
            slot_identity: crate::dedup::SlotIdentity::Unbound,
        }
    }
}

impl RegisterOptions {
    /// Override the scope level for this registration.
    #[must_use]
    pub fn with_scope(mut self, scope: ScopeLevel) -> Self {
        self.scope = scope;
        self
    }

    /// Use `gate`, which other rows of the same backend may share, instead of
    /// a gate of the row's own.
    #[must_use]
    pub fn with_recovery_gate(mut self, gate: Arc<RecoveryGate>) -> Self {
        self.recovery_gate = Some(gate);
        self
    }

    /// Pin this registration to the **collision-free structural identity**
    /// of its resolved `(slot, credential)` bindings.
    ///
    /// Two registrations of the same resource type at the same scope whose
    /// resolved bindings differ occupy distinct registry rows with distinct
    /// runtimes; identical bindings collapse to one shared row. Equality is
    /// *exact and structural* (no digest), so two distinct resolved binding
    /// sets can never alias onto one row — the cross-tenant-bleed failure
    /// mode a collidable digest exposes is eliminated by construction. An
    /// empty binding set keeps the single-row-per-`(key, scope)` behaviour.
    #[must_use]
    pub fn with_slot_bindings(mut self, bindings: &[(&str, &str)]) -> Self {
        self.slot_identity =
            crate::dedup::SlotIdentity::from_bindings(bindings.iter().map(|(s, c)| (*s, *c)));
        self
    }
}

/// The single parameter aggregate consumed by
/// [`Manager::register`](super::Manager::register).
///
/// Collapses what used to be a 3-deep `register` → `register_with_identity`
/// → `register_with_slot_identity` delegation chain plus ~17 per-topology
/// `register_<topo>[_with]` shorthands into one struct fed to one funnel.
/// It is a plain struct with **public fields and no builder**: every field
/// names a registry row exactly, the one genuinely-optional policy
/// (`recovery_gate`) is `Option<Arc<RecoveryGate>>`, and `slot_identity`
/// defaults via [`SlotIdentity::Unbound`](crate::dedup::SlotIdentity) at
/// the construction site (no `Default` impl is possible — `R` / `R::Config`
/// are generic and not `Default`).
///
/// Per slot model the `resource: R` value is expected to have **all
/// `#[credential]` slot fields already resolved and populated** before it
/// reaches here; `Manager::register` does not resolve credential bindings.
///
/// `slot_identity` is the structural anti-bleed seam: two registrations of
/// the same resource type at the same `scope` whose resolved
/// `(slot, credential)` bindings differ occupy **distinct** registry rows
/// with **distinct** topology runtimes.
/// [`SlotIdentity::Unbound`](crate::dedup::SlotIdentity) preserves the
/// historical single-row-per-`(key, scope)` dedup contract. It carries no
/// secret bytes — only a stable identity over the resolved binding *names*.
pub struct RegistrationSpec<R: Provider> {
    /// The fully-constructed resource value, all credential slots resolved.
    pub resource: R,
    /// The validated-on-`register` resource config.
    pub config: R::Config,
    /// Scope level the row is keyed under.
    pub scope: ScopeLevel,
    /// Collision-free structural resolved-credential identity. Use
    /// [`SlotIdentity::Unbound`](crate::dedup::SlotIdentity) for the
    /// historical single-row-per-`(key, scope)` behaviour.
    pub slot_identity: crate::dedup::SlotIdentity,
    /// The resource's lease topology, by value. The topology *kind* is static
    /// per `R` (a Postgres is always `Pooled`); only its config (cap, sizes) is
    /// runtime, so callers construct the concrete
    /// [`Provider::Topology`] — e.g. `Pooled::new(pool_config, fingerprint)`
    /// — and hand it here.
    pub topology: R::Topology,
    /// A recovery gate shared by the rows of one backend. `None` gives the row
    /// a gate of its own, as [`Provider::resilience`] declares it.
    ///
    /// A shared gate's
    /// [`RecoveryGateChanged`](crate::ResourceEvent::RecoveryGateChanged)
    /// events then carry the key registered first.
    pub recovery_gate: Option<Arc<RecoveryGate>>,
    /// Operator input for this row's rate limit: an override of the rate
    /// [`Provider::resilience`] declares (checked
    /// against its [`Override`](crate::rate_limit::Override) rule) and the key
    /// of the quota it draws on. `None` enforces the declared policy on a
    /// quota of this row alone. The limit is consumed on every acquire and
    /// per call through [`ResourceGuard::limits`](crate::ResourceGuard::limits).
    pub rate_limit: Option<crate::rate_limit::RowLimit>,
}

impl<R: Provider> std::fmt::Debug for RegistrationSpec<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `resource: R` and `topology: R::Topology` are unconstrained
        // generics with no `Debug` bound (and may hold a live credential
        // guard behind a slot cell) — identify the spec by its registry
        // coordinates instead of the opaque payload.
        f.debug_struct("RegistrationSpec")
            .field("key", &crate::key_of::<R>())
            .field("scope", &self.scope)
            .field("slot_identity", &self.slot_identity)
            .field("recovery_gate", &self.recovery_gate.is_some())
            .field("rate_limit", &self.rate_limit.is_some())
            .finish_non_exhaustive()
    }
}
