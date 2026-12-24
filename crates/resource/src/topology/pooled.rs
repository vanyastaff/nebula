//! Pool topology — N interchangeable stateful instances with checkout/recycle/destroy.

use std::future::Future;

use crate::{context::ResourceContext, resource::Provider};

/// Synchronous broken-check result.
///
/// Used in the `Drop` path to decide whether an instance should be returned
/// to the idle pool or destroyed immediately. Because it runs in `Drop`,
/// this check must be synchronous and O(1) — no I/O, no async.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub enum BrokenCheck {
    /// Instance is healthy and can be returned to the pool.
    Healthy,
    /// Instance is broken with the given reason and should be destroyed.
    Broken(String),
}

impl BrokenCheck {
    /// Returns `true` if the instance is broken.
    pub fn is_broken(&self) -> bool {
        matches!(self, Self::Broken(_))
    }
}

/// Decision after an async recycle check.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecycleDecision {
    /// Return the instance to the idle pool.
    Keep,
    /// Destroy the instance instead of recycling it.
    Drop,
}

/// Metrics available during the recycle check.
///
/// These are maintained by the pool manager and passed to
/// [`PoolProvider::recycle`] so the implementation can make informed
/// keep-or-drop decisions.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct InstanceMetrics {
    /// Number of times this instance has been checked out.
    pub checkout_count: u64,
    /// When this instance was created.
    pub created_at: std::time::Instant,
}

impl InstanceMetrics {
    /// Returns the age of this instance.
    pub fn age(&self) -> std::time::Duration {
        self.created_at.elapsed()
    }
}

/// Pool provider hooks — N interchangeable stateful instances with
/// checkout/recycle/destroy.
///
/// Implementors extend [`Provider`] with pool-aware lifecycle hooks:
/// a sync broken check (for the `Drop` path), an async recycle step,
/// and an optional per-checkout prepare step. A resource that declares
/// `type Topology = Pooled<Self>` implements this trait so the framework
/// [`Pooled`](crate::topology::Pooled) topology can drive its pool policy.
///
/// # Safe-default recycling (ADR-0093)
///
/// [`recycle`](Self::recycle)'s default is *safe by construction*: a resource
/// that declares `#[credential]` slots holds per-lease/session state, so the
/// framework DISCARDS it on release rather than re-pool a dirty instance
/// (cross-lease state bleed). Stateless (slot-less) resources still recycle.
/// Override [`recycle`](Self::recycle) to wipe session state and return
/// [`RecycleDecision::Keep`] to enable pooling of a stateful resource.
///
/// # Acquire bounds
///
/// Using [`Manager::acquire`](crate::Manager::acquire) with `Pooled<R>` requires:
/// - `R: Send + Sync + 'static`
/// - `R::Instance: Send + Sync + 'static`
///
/// Neither is cloned, so `R` may hold `#[credential]` slots, which are not
/// `Clone`.
///
/// # Object safety
///
/// `PoolProvider` is **not** object-safe: [`recycle`](Self::recycle) and
/// [`prepare`](Self::prepare) return `impl Future` (RPITIT), and it inherits
/// [`Provider`]'s associated `KEY` constant. The framework reaches these hooks
/// monomorphically inside [`Pooled<R>`](crate::topology::Pooled), never through
/// a trait object — do not attempt `Box<dyn PoolProvider<…>>`.
pub trait PoolProvider: Provider {
    /// The pool of a row whose operator set nothing, and the base of what an
    /// operator did set
    /// ([`PoolSettings`](crate::topology::settings::PoolSettings)).
    ///
    /// Override it when the kind knows better than [`config::Config`]'s own
    /// defaults: a server that drops idle connections wants
    /// [`test_on_checkout`](config::Config::test_on_checkout).
    #[must_use]
    fn pool_defaults() -> config::Config {
        config::Config::default()
    }

    /// Sync O(1) broken check. Called in the `Drop` path — NO async, NO I/O.
    ///
    /// The default implementation reports all instances as healthy.
    fn is_broken(&self, _instance: &Self::Instance) -> BrokenCheck {
        BrokenCheck::Healthy
    }

    /// Async recycle check performed when an instance is returned to the pool.
    ///
    /// Implementations can inspect [`InstanceMetrics`] to decide whether to
    /// keep or drop the instance.
    ///
    /// The default is *safe by construction* (ADR-0093): a resource that
    /// declares `#[credential]` slots is treated as session-stateful and
    /// DISCARDED on release ([`RecycleDecision::Drop`]) so a dirty instance is
    /// never re-pooled; a slot-less resource is kept ([`RecycleDecision::Keep`]).
    /// Override this hook to wipe per-lease session state and return
    /// [`RecycleDecision::Keep`] to enable pooling of a stateful resource.
    fn recycle(
        &self,
        _instance: &Self::Instance,
        _metrics: &InstanceMetrics,
    ) -> impl Future<Output = Result<RecycleDecision, crate::Error>> + Send {
        // Safe by default: a resource that declares `#[credential]` slots holds
        // per-lease/session state, so the framework DISCARDS it on release rather
        // than re-pool a dirty instance (cross-lease bleed). Override this hook to
        // wipe session state and return `Keep` to enable pooling. See ADR-0093.
        let keep = !Self::declares_credential_slots();
        async move {
            Ok(if keep {
                RecycleDecision::Keep
            } else {
                tracing::debug!(
                    resource.key = Self::KEY,
                    "the default `PoolProvider::recycle` discards an instance that logged in; \
                     override it to reset the instance and return Keep"
                );
                RecycleDecision::Drop
            })
        }
    }

    /// Prepares an instance for a specific execution context.
    ///
    /// Called after checkout, before the caller receives the instance.
    /// Use this for operations like `SET search_path` or `USE database`.
    ///
    /// # Errors
    ///
    /// Returns `crate::Error` if preparation fails. The framework destroys
    /// the instance and the acquire fails with this error; it does not try
    /// another instance.
    fn prepare(
        &self,
        _instance: &Self::Instance,
        _ctx: &ResourceContext,
    ) -> impl Future<Output = Result<(), crate::Error>> + Send {
        async { Ok(()) }
    }
}

/// Configuration types for pool topology.
pub mod config {
    use std::time::Duration;

    /// Idle-queue ordering strategy — canonical definition lives on the
    /// framework store whose queue it governs
    /// ([`InstanceStore`](crate::topology::store::InstanceStore));
    /// re-exported here because pool authors configure it through
    /// [`Config::strategy`].
    pub use crate::topology::store::PoolStrategy;

    /// Strategy for pre-warming the pool at startup.
    ///
    /// Governs the eager warmup only; the maintenance refill that keeps the
    /// `min_size` idle floor runs regardless.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum WarmupStrategy {
        /// No warmup — instances created on demand.
        None,
        /// Create `min_size` instances one at a time (the default).
        #[default]
        Sequential,
        /// Create `min_size` instances concurrently.
        Parallel,
        /// Create instances with a delay between each.
        Staggered {
            /// Delay between successive instance creations.
            interval: Duration,
        },
    }

    /// Pool configuration.
    #[derive(Debug, Clone)]
    pub struct Config {
        /// Minimum number of idle instances to maintain.
        pub min_size: u32,
        /// Maximum number of leases at once, and of idle instances kept.
        ///
        /// While an evicted instance is still closing, its successor may
        /// already be open.
        pub max_size: u32,
        /// How long an idle instance can sit before eviction.
        pub idle_timeout: Option<Duration>,
        /// Maximum total lifetime of an instance.
        pub max_lifetime: Option<Duration>,
        /// Timeout for creating a new instance.
        pub create_timeout: Duration,
        /// Idle-queue ordering strategy: LIFO reuses the hottest instance
        /// (lets the tail age out so `idle_timeout` can shrink the pool);
        /// FIFO rotates through every instance for even wear. Read once at
        /// registration to build the framework store.
        pub strategy: PoolStrategy,
        /// Warmup strategy at pool startup.
        pub warmup: WarmupStrategy,
        /// Whether to run a health check on every checkout. A check gets
        /// five seconds, or `create_timeout` when that is shorter; an
        /// instance that does not answer in time is discarded.
        pub test_on_checkout: bool,
        /// Interval between background maintenance sweeps.
        pub maintenance_interval: Duration,
        /// Maximum number of concurrent instance creations.
        pub max_concurrent_creates: u32,
    }

    impl Default for Config {
        fn default() -> Self {
            Self {
                min_size: 1,
                max_size: 10,
                idle_timeout: Some(Duration::from_mins(5)),
                max_lifetime: Some(Duration::from_mins(30)),
                create_timeout: Duration::from_secs(30),
                strategy: PoolStrategy::default(),
                warmup: WarmupStrategy::default(),
                test_on_checkout: false,
                maintenance_interval: Duration::from_secs(30),
                max_concurrent_creates: 3,
            }
        }
    }
}
