//! Regression tests for the `graceful_shutdown` race with in-flight acquires.
//!
//! The race:
//!
//! Phase 2 of `graceful_shutdown` watches `drain_tracker`, but if an acquire
//! passes `lookup()` BEFORE the cancel token fires, the acquire can complete
//! AFTER Phase 3 clears the registry — caller ends up with a `ResourceGuard`
//! pointing at cleared state.
//!
//! Fix combines two defenses:
//!
//! - **Defense A** — `lookup<R>()` rejects with `Error::cancelled` once `Manager::shutting_down` is
//!   set, so any post-cancel acquire fails fast.
//! - **Defense B** — `drain_tracker` is incremented BEFORE any acquire `await` point via an
//!   `InFlightCounter` RAII guard; the slot is handed off to the resulting `ResourceGuard` on
//!   success or decremented on failure / cancel. Together they ensure `wait_for_drain()` blocks
//!   until every in-flight acquire either drains into a guard or fails fast.
//!
//! Test invariant: there is no scenario where the caller holds a guard but
//! the registry has been cleared.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nebula_core::{ExecutionId, scope::Scope};
use nebula_resource::ResidentConfig;
use nebula_resource::{
    AcquireOptions, Manager, Metadata, Pooled, RegistrationSpec, Resident, ResourceContext,
    ScopeLevel, ShutdownConfig, SlotIdentity, TopologyTag,
    error::{Error, ErrorKind},
    resource::{Provider, ResourceConfig},
    topology::{
        pooled::{BrokenCheck, PoolProvider},
        resident::ResidentProvider,
    },
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// SlowCreateResource — a resident resource whose `create()` sleeps for a
// configurable duration. Lets the test drive an acquire into a known
// in-flight window before triggering shutdown.
// ---------------------------------------------------------------------------

// Custom error boilerplate removed — Resource lifecycle methods now return
// `crate::Error` directly (HasCredentialSlots redesign).

#[derive(Clone, Debug, Default, nebula_schema::Schema, serde::Deserialize)]
struct SlowConfig;

impl ResourceConfig for SlowConfig {
    fn fingerprint(&self) -> u64 {
        // Unit struct: all instances identical — constant 0 is correct.
        0
    }
}

#[derive(Clone)]
struct SlowCreateResource {
    create_delay: Duration,
    create_count: Arc<AtomicU64>,
}

impl SlowCreateResource {
    fn new(create_delay: Duration) -> Self {
        Self {
            create_delay,
            create_count: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl nebula_resource::Component for SlowCreateResource {
    type Kind = nebula_resource::kind::Resource;
    type Config = SlowConfig;

    const KEY: &'static str = "test.shutdown_race.slow";

    fn metadata() -> Metadata {
        Metadata::new(
            nebula_resource::metadata_name!("test.shutdown_race.slow"),
            "",
        )
    }
}

#[async_trait::async_trait]
impl Provider for SlowCreateResource {
    type Instance = ();
    type Topology = Resident<Self>;

    async fn create(&self, _config: &Self::Config, _ctx: &ResourceContext) -> Result<(), Error> {
        let delay = self.create_delay;
        let counter = Arc::clone(&self.create_count);
        tokio::time::sleep(delay).await;
        counter.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

nebula_resource::no_credential_slots!(SlowCreateResource);

#[async_trait::async_trait]
impl ResidentProvider for SlowCreateResource {
    fn is_alive_sync(&self, _runtime: &()) -> bool {
        true
    }
}

fn test_ctx() -> ResourceContext {
    let scope = Scope {
        execution_id: Some(ExecutionId::new()),
        ..Default::default()
    };
    ResourceContext::minimal(scope, CancellationToken::new())
}

// ---------------------------------------------------------------------------
// Test: graceful_shutdown blocks (or rejects) an in-flight acquire that
// passed `lookup()` before the cancel token fired. The pre-fix code would
// (a) let `wait_for_drain` see `0` because the acquire had not yet built
// the guard, then (b) clear the registry, then (c) hand the caller a guard
// pointing at the cleared registry.
//
// Post-fix: either the acquire is counted in `drain_tracker` (Defense B)
// so `wait_for_drain` blocks for it, or — in the rare case the test
// schedules shutdown before lookup but after the spawn — `lookup()` itself
// rejects via Defense A.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn graceful_shutdown_blocks_in_flight_acquire() {
    // 200ms create delay gives us a wide in-flight window. The drain
    // timeout is set far higher (2s) so a healthy fix waits for the
    // acquire instead of timing out.
    let create_delay = Duration::from_millis(200);
    let resource = SlowCreateResource::new(create_delay);
    let create_counter = Arc::clone(&resource.create_count);

    let manager = Arc::new(Manager::new());
    let resident_rt = Resident::<SlowCreateResource>::new(ResidentConfig::default());

    manager
        .register(RegistrationSpec {
            resource,
            config: SlowConfig,
            scope: ScopeLevel::Global,
            slot_identity: SlotIdentity::Unbound,
            topology: resident_rt,
            recovery_gate: None,
            rate_limit: None,
        })
        .expect("register succeeds");

    // Spawn the acquire — it will spend ~200ms inside `create()`. The task
    // drops the guard immediately on success so `wait_for_drain` can return.
    // Returns the topology tag of the guard (or the error) so the assertion
    // logic stays at the surface of the test.
    let mgr = Arc::clone(&manager);
    let acquire_handle = tokio::spawn(async move {
        let ctx = test_ctx();
        let result = mgr
            .acquire::<SlowCreateResource>(&ctx, &AcquireOptions::default())
            .await;
        // Drop the guard inline so the in-flight slot is released — otherwise
        // `wait_for_drain` would block until `drain_timeout` because the guard
        // stays alive in this test task. The PRE-FIX bug was that the slot
        // wasn't even counted; with the fix, slot is counted AND released
        // when this guard drops.
        result.map(|guard| guard.topology_tag())
    });

    // Yield + small sleep so the acquire enters `create()` (past `lookup()`,
    // before the future resolves). 30ms is well inside the 200ms delay but
    // long enough for `tokio::spawn` to have scheduled the task and for it
    // to have gotten past `lookup()` + `InFlightCounter::new`.
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Trigger graceful shutdown with a generous drain timeout (2s) so the
    // expected behaviour is "wait for the in-flight acquire to drain"
    // rather than "abort with DrainTimeout".
    let shutdown_started = Instant::now();
    let shutdown_result = manager
        .graceful_shutdown(ShutdownConfig::default().with_drain_timeout(Duration::from_secs(2)))
        .await;
    let shutdown_elapsed = shutdown_started.elapsed();

    let acquire_result = acquire_handle.await.expect("acquire task did not panic");

    match acquire_result {
        Ok(tag) => {
            // The acquire's `create()` completed before shutdown finished.
            // Defense B: shutdown must have waited for the in-flight slot,
            // and Defense B again on guard Drop released the slot so the
            // drain finished cleanly.
            assert!(
                shutdown_result.is_ok(),
                "shutdown should have waited for in-flight acquire instead of returning {shutdown_result:?}"
            );
            // The guard was real — registry was NOT cleared while it was in flight.
            assert_eq!(tag, TopologyTag::Resident);
            // `create()` ran exactly once before the registry cleared.
            assert_eq!(
                create_counter.load(Ordering::Relaxed),
                1,
                "create() should have completed exactly once",
            );

            // Critical discriminator: pre-fix, `wait_for_drain` saw `0`
            // because the in-flight acquire was not counted, so shutdown
            // returned in microseconds. Post-fix, `wait_for_drain` blocks
            // for the in-flight slot — by the time we sleep 30ms before
            // calling shutdown, ~170ms of the 200ms create delay remain.
            // We use a conservative 100ms threshold to allow scheduler
            // jitter on slow CI while still catching the race regression
            // (where elapsed would be < 10ms).
            let create_remaining = create_delay
                .saturating_sub(Duration::from_millis(30))
                .saturating_sub(Duration::from_millis(50)); // jitter buffer
            assert!(
                shutdown_elapsed >= create_remaining,
                "shutdown must wait for in-flight acquire to complete; \
                 elapsed={shutdown_elapsed:?} expected_at_least={create_remaining:?} \
                 (a quick return means the in-flight slot was not tracked — race regression)",
            );
        },
        Err(e) if matches!(e.kind(), ErrorKind::Cancelled) => {
            // Either Defense A (shutdown beat us into `lookup()` and the
            // acquire fast-failed via the `shutting_down` check), or the
            // in-flight acquire was counted, waited for by the drain, and
            // refused at hand-out: shutdown closed the store and the
            // admission generation it was admitted under. Every path is
            // race-safe; none hands out a guard for a drained row.
            assert!(
                shutdown_result.is_ok(),
                "shutdown should still succeed when acquire fast-fails, got {shutdown_result:?}"
            );
        },
        Err(other) => panic!("unexpected acquire error: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Test: an acquire that arrives AFTER `graceful_shutdown` has set the flag
// must fast-fail at `lookup()` (Defense A), even if the cancel token has not
// yet propagated through every observer. Order of writes inside Phase 1:
// `shutting_down=true` (CAS line ~115) BEFORE `cancel.cancel()` (line ~128).
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lookup_rejects_acquire_after_shutdown_starts() {
    let manager = Arc::new(Manager::new());
    let resident_rt = Resident::<SlowCreateResource>::new(ResidentConfig::default());

    manager
        .register(RegistrationSpec {
            resource: SlowCreateResource::new(Duration::ZERO),
            config: SlowConfig,
            scope: ScopeLevel::Global,
            slot_identity: SlotIdentity::Unbound,
            topology: resident_rt,
            recovery_gate: None,
            rate_limit: None,
        })
        .expect("register succeeds");

    // Run shutdown to completion first.
    manager
        .graceful_shutdown(ShutdownConfig::default().with_drain_timeout(Duration::from_millis(50)))
        .await
        .expect("shutdown succeeds with no in-flight handles");

    // Subsequent acquire must fast-fail with Cancelled (Defense A: the
    // `shutting_down` flag is observed inside `lookup()` even after the
    // cancel token has fired).
    let ctx = test_ctx();
    let result = manager
        .acquire::<SlowCreateResource>(&ctx, &AcquireOptions::default())
        .await;

    match result {
        Err(e) if matches!(e.kind(), ErrorKind::Cancelled) => {},
        Err(other) => panic!("expected Cancelled, got {other:?}"),
        Ok(_) => panic!("acquire after graceful_shutdown must not succeed"),
    }
}

// ---------------------------------------------------------------------------
// The awaited health check pins the maintenance sweep. Destroy is intentionally
// not a barrier: maintenance publishes cleanup without awaiting queue receipts.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, nebula_schema::Schema, serde::Deserialize)]
struct PausablePoolConfig;

impl ResourceConfig for PausablePoolConfig {
    fn fingerprint(&self) -> u64 {
        // Unit struct: all instances identical — constant 0 is correct.
        0
    }
}

#[derive(Clone)]
struct PausableEvictResource {
    create_count: Arc<AtomicU64>,
    /// While set, `create` announces itself and never ends.
    hang_create: Arc<AtomicBool>,
    create_entered: Arc<Notify>,
    check_entered: Arc<Notify>,
    release_check: Arc<Notify>,
}

impl PausableEvictResource {
    fn new() -> Self {
        Self {
            create_count: Arc::new(AtomicU64::new(0)),
            hang_create: Arc::default(),
            create_entered: Arc::default(),
            check_entered: Arc::new(Notify::new()),
            release_check: Arc::new(Notify::new()),
        }
    }
}

impl nebula_resource::Component for PausableEvictResource {
    type Kind = nebula_resource::kind::Resource;
    type Config = PausablePoolConfig;

    const KEY: &'static str = "test.shutdown_race.pausable_evict";

    fn metadata() -> Metadata {
        Metadata::new(
            nebula_resource::metadata_name!("test.shutdown_race.pausable_evict"),
            "",
        )
    }
}

#[async_trait::async_trait]
impl Provider for PausableEvictResource {
    type Instance = ();
    type Topology = Pooled<Self>;

    async fn create(&self, _config: &Self::Config, _ctx: &ResourceContext) -> Result<(), Error> {
        self.create_count.fetch_add(1, Ordering::SeqCst);
        if self.hang_create.load(Ordering::SeqCst) {
            self.create_entered.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(())
    }

    async fn check(&self, _runtime: &()) -> Result<(), Error> {
        self.check_entered.notify_one();
        self.release_check.notified().await;
        Err(Error::cancelled())
    }
}

nebula_resource::no_credential_slots!(PausableEvictResource);

impl PoolProvider for PausableEvictResource {
    fn is_broken(&self, _runtime: &()) -> BrokenCheck {
        BrokenCheck::Healthy
    }
}

// ---------------------------------------------------------------------------
// Test: the reaper tick used to call `refill_min_idle` unconditionally right
// after `run_maintenance`, even when shutdown landed *during* the sweep.
// Under sustained load that races a fresh `create()` against
// `graceful_shutdown`'s drain for zero benefit — the reaper task is about to
// be cancelled anyway. Fix: check `cancel.is_cancelled()` between
// `run_maintenance` and `refill_min_idle` and skip the refill (and stop the
// loop) once shutdown has landed.
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn reaper_skips_refill_when_shutdown_lands_mid_sweep() {
    let resource = PausableEvictResource::new();
    let create_count = Arc::clone(&resource.create_count);
    let check_entered = Arc::clone(&resource.check_entered);
    let release_check = Arc::clone(&resource.release_check);

    let manager = Manager::new();
    let pool_config = nebula_resource::topology::pooled::config::Config {
        min_size: 1,
        max_size: 4,
        idle_timeout: None,
        max_lifetime: Some(Duration::from_hours(1)),
        maintenance_interval: Duration::from_millis(50),
        ..Default::default()
    };
    let pool_rt = Pooled::<PausableEvictResource>::new(pool_config, 1);

    manager
        .register(RegistrationSpec {
            resource: resource.clone(),
            config: PausablePoolConfig,
            scope: ScopeLevel::Global,
            slot_identity: SlotIdentity::Unbound,
            topology: pool_rt,
            recovery_gate: None,
            rate_limit: None,
        })
        .expect("register succeeds");

    // Seed one idle instance (matches min_size) via acquire + release.
    let ctx = test_ctx();
    let handle = manager
        .acquire::<PausableEvictResource>(&ctx, &AcquireOptions::default())
        .await
        .expect("seed acquire succeeds");
    assert_eq!(
        handle.release().await.expect("seed returns to idle store"),
        nebula_resource::ReleaseOutcome::Completed
    );
    assert_eq!(create_count.load(Ordering::SeqCst), 1);

    // The health probe is awaited by the sweep, unlike its queued teardown.
    tokio::time::timeout(Duration::from_secs(5), check_entered.notified())
        .await
        .expect("background reaper must probe the seed entry within 5s");

    // Fire shutdown NOW, strictly before the tick loop's post-sweep
    // cancellation check runs (that check is what this regression test
    // proves exists) — `check()` is still parked, so `run_maintenance`
    // cannot have returned yet.
    manager.shutdown();
    assert!(manager.is_shutdown());

    release_check.notify_one();
    manager
        .graceful_shutdown(ShutdownConfig::default())
        .await
        .expect("shutdown joins maintenance and its queued cleanup");

    assert_eq!(
        create_count.load(Ordering::SeqCst),
        1,
        "refill must not run once shutdown has landed mid-sweep — no second \
         create() call should follow the eviction"
    );
}

/// A pool may let a create take minutes. Its teardown does not wait for one
/// that only the refill wanted.
#[tokio::test(start_paused = true)]
async fn a_closing_row_gives_up_a_refill_in_progress() {
    let resource = PausableEvictResource::new();
    resource.hang_create.store(true, Ordering::SeqCst);
    let manager = Manager::new();
    let config = nebula_resource::topology::pooled::config::Config {
        min_size: 1,
        create_timeout: Duration::from_mins(5),
        maintenance_interval: Duration::from_secs(1),
        ..Default::default()
    };
    manager
        .register(RegistrationSpec {
            resource: resource.clone(),
            config: PausablePoolConfig,
            scope: ScopeLevel::Global,
            slot_identity: SlotIdentity::Unbound,
            topology: Pooled::<PausableEvictResource>::new(config, 0),
            recovery_gate: None,
            rate_limit: None,
        })
        .expect("register succeeds");
    resource.create_entered.notified().await;

    let started = tokio::time::Instant::now();
    manager
        .graceful_shutdown(ShutdownConfig::default())
        .await
        .expect("nothing is left to close");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the teardown waited {:?} for a create nobody needs",
        started.elapsed()
    );
}
