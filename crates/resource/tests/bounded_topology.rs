//! End-to-end proof that the built-in [`Bounded`] topology works through the
//! real `Manager::register()` → `Manager::acquire_any` → guard-drop release
//! pipeline (not just the standalone topology-surface unit tests).
//!
//! Three modes, one runtime-valued cap (no const generic):
//! - `Capped(n)` gates concurrency at `n` and builds a fresh instance per lease
//!   (destroyed on release — no idle reuse);
//! - `Exclusive` serialises to one reused instance, reset between leases;
//! - `Unbounded` never rejects.
//!
//! [`Bounded`]: nebula_resource::Bounded

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use nebula_core::{ResourceKey, ScopeLevel, scope::Scope};
use nebula_resource::{
    AcquireOptions, Bounded, Manager, Metadata, RegistrationSpec, ResourceContext, SlotIdentity,
    TopologyTag,
    error::Error,
    resource::{Provider, ResourceConfig},
    topology::bounded::BoundedProvider,
};
use tokio_util::sync::CancellationToken;

// ─── The resource ──────────────────────────────────────────────────────────

#[derive(Clone, Default, nebula_schema::Schema, serde::Deserialize)]
struct SeatCfg;
impl ResourceConfig for SeatCfg {
    fn fingerprint(&self) -> u64 {
        0
    }
}

/// A leased "seat" carrying a unique id.
#[derive(Clone)]
struct Seat(
    #[expect(
        dead_code,
        reason = "id carried by the handle; counters are the observable"
    )]
    u64,
);

#[derive(Clone)]
struct Seats {
    create_count: Arc<AtomicU64>,
    destroy_count: Arc<AtomicU64>,
    reset_count: Arc<AtomicU64>,
    reset_ok: Arc<AtomicBool>,
    /// When set, `reset` parks on `reset_gate` after counting — lets a test
    /// hold a reset mid-flight and observe that the Exclusive permit is NOT
    /// freed while the reset is still running.
    reset_block: Arc<AtomicBool>,
    reset_gate: Arc<tokio::sync::Notify>,
}

impl Seats {
    fn new() -> Self {
        Self {
            create_count: Arc::new(AtomicU64::new(0)),
            destroy_count: Arc::new(AtomicU64::new(0)),
            reset_count: Arc::new(AtomicU64::new(0)),
            reset_ok: Arc::new(AtomicBool::new(true)),
            reset_block: Arc::new(AtomicBool::new(false)),
            reset_gate: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

impl nebula_resource::Component for Seats {
    type Kind = nebula_resource::kind::Resource;
    type Config = SeatCfg;

    const KEY: &'static str = "bounded.seats";

    fn metadata() -> Metadata {
        Metadata::new(nebula_resource::metadata_name!("bounded.seats"), "")
    }
}

#[async_trait::async_trait]
impl Provider for Seats {
    type Instance = Seat;
    type Topology = Bounded<Seats>;

    async fn create(&self, _config: &SeatCfg, _ctx: &ResourceContext) -> Result<Seat, Error> {
        let id = self.create_count.fetch_add(1, Ordering::SeqCst);
        Ok(Seat(id))
    }

    async fn destroy(
        &self,
        _instance: Seat,
        _cx: nebula_resource::TeardownCx,
    ) -> Result<(), Error> {
        self.destroy_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

nebula_resource::no_credential_slots!(Seats);

impl BoundedProvider for Seats {
    async fn reset(&self, _instance: &mut Seat) -> Result<(), Error> {
        self.reset_count.fetch_add(1, Ordering::SeqCst);
        if self.reset_block.load(Ordering::SeqCst) {
            self.reset_gate.notified().await;
        }
        self.reset_ok
            .load(Ordering::SeqCst)
            .ok_or_else(|| Error::transient("seat reset failed"))
    }
}

// ─── Harness ────────────────────────────────────────────────────────────────

fn ctx() -> ResourceContext {
    ResourceContext::minimal(Scope::default(), CancellationToken::new())
}

fn register(manager: &Manager, seats: Seats, topology: Bounded<Seats>) {
    let spec = RegistrationSpec {
        resource: seats,
        config: SeatCfg,
        scope: ScopeLevel::Global,
        slot_identity: SlotIdentity::Unbound,
        topology,
        recovery_gate: None,
        rate_limit: None,
    };
    manager
        .register(spec)
        .expect("a bounded resource must register through Manager::register");
}

/// Typed acquire path — `Manager::acquire`. This is the path
/// every test but one exercises; a real caller with `Seats` known at compile
/// time never goes through the erased downcast below.
async fn acquire(
    manager: &Arc<Manager>,
    _key: &ResourceKey,
    ctx: &ResourceContext,
) -> Result<nebula_resource::guard::ResourceGuard<Seats>, Error> {
    manager
        .acquire::<Seats>(ctx, &AcquireOptions::default())
        .await
}

/// Erased acquire path — `Manager::acquire_any` + downcast. Kept as the one
/// coverage test for the object-safe engine/action-accessor entry point
/// (used when the concrete resource type is not known at compile time); see
/// `unbounded_never_rejects_through_manager`.
async fn acquire_erased(
    manager: &Arc<Manager>,
    key: &ResourceKey,
    ctx: &ResourceContext,
) -> Result<nebula_resource::guard::ResourceGuard<Seats>, Error> {
    let boxed = Manager::acquire_any(
        Arc::clone(manager),
        key,
        ctx,
        &AcquireOptions::default(),
        &SlotIdentity::Unbound,
    )
    .await?;
    Ok(*boxed
        .downcast::<nebula_resource::guard::ResourceGuard<Seats>>()
        .expect("downcast to the typed guard"))
}

async fn poll_until(deadline: std::time::Duration, mut cond: impl FnMut() -> bool) -> bool {
    let start = std::time::Instant::now();
    loop {
        if cond() {
            return true;
        }
        if start.elapsed() >= deadline {
            return cond();
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────

/// `Capped(2)` admits two concurrent leases and rejects the third with
/// backpressure; releasing one re-admits. The cap is read from a runtime value.
#[tokio::test]
async fn capped_gates_concurrency_through_manager() {
    let manager = Arc::new(Manager::new());
    let seats = Seats::new();
    register(&manager, seats, Bounded::capped(2).expect("cap >= 1"));
    let key = nebula_resource::key_of::<Seats>();
    let ctx = ctx();

    let g1 = acquire(&manager, &key, &ctx).await.expect("first lease");
    let g2 = acquire(&manager, &key, &ctx).await.expect("second lease");
    assert_eq!(g1.topology_tag(), TopologyTag::Bounded);

    // The third lease exceeds the cap of 2 — rejected, not blocked forever.
    assert!(
        acquire(&manager, &key, &ctx).await.is_err(),
        "a third concurrent lease exceeds Capped(2) and must be rejected"
    );

    // Release one. The Drop path holds the permit across the queued teardown
    // (true cap — no transient over-allocation), so the permit frees once g1's
    // teardown completes and the next lease admits after a brief wait.
    drop(g1);
    let mut g3 = None;
    for _ in 0..400 {
        match acquire(&manager, &key, &ctx).await {
            Ok(g) => {
                g3 = Some(g);
                break;
            },
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(5)).await,
        }
    }
    assert!(
        g3.is_some(),
        "a freed permit re-admits once the prior lease has torn down"
    );
    drop((g2, g3));
}

/// `Exclusive` serialises to one lease and reuses its single instance, resetting
/// it between leases — sequential acquires create the instance once and reset on
/// each release.
#[tokio::test]
async fn exclusive_reuses_one_instance_and_resets() {
    let manager = Arc::new(Manager::new());
    let seats = Seats::new();
    let create_count = Arc::clone(&seats.create_count);
    let reset_count = Arc::clone(&seats.reset_count);
    register(&manager, seats, Bounded::exclusive());
    let key = nebula_resource::key_of::<Seats>();
    let ctx = ctx();

    // Lease, release (resets + returns the one instance to the store), lease
    // again (reuses it). Each release must run reset and return the slot before
    // the next lease can reuse it, so wait for the recycle between acquires.
    for round in 0..3u64 {
        let g = acquire(&manager, &key, &ctx)
            .await
            .expect("exclusive lease");
        assert_eq!(g.topology_tag(), TopologyTag::Bounded);
        drop(g);
        let reset_landed = poll_until(std::time::Duration::from_secs(2), || {
            reset_count.load(Ordering::SeqCst) > round
        })
        .await;
        assert!(reset_landed, "release {round} must run reset before reuse");
    }

    assert_eq!(
        create_count.load(Ordering::SeqCst),
        1,
        "exclusive reuses its one instance across leases — created exactly once"
    );
    assert_eq!(
        reset_count.load(Ordering::SeqCst),
        3,
        "each of the three releases reset the reused instance"
    );
}

/// A failed `reset` on `Exclusive` destroys the instance instead of reusing it
/// (the S4 invariant); the next acquire builds a fresh one.
#[tokio::test]
async fn exclusive_failed_reset_destroys_then_recreates() {
    let manager = Arc::new(Manager::new());
    let seats = Seats::new();
    let create_count = Arc::clone(&seats.create_count);
    let destroy_count = Arc::clone(&seats.destroy_count);
    seats.reset_ok.store(false, Ordering::SeqCst);
    register(&manager, seats, Bounded::exclusive());
    let key = nebula_resource::key_of::<Seats>();
    let ctx = ctx();

    let g = acquire(&manager, &key, &ctx).await.expect("first lease");
    drop(g);
    // The failed reset must destroy the one instance (never reissue a half-reset
    // one). The next acquire then builds a fresh instance.
    let destroyed = poll_until(std::time::Duration::from_secs(2), || {
        destroy_count.load(Ordering::SeqCst) >= 1
    })
    .await;
    assert!(destroyed, "a failed reset destroys the instance (S4)");

    let g2 = acquire(&manager, &key, &ctx)
        .await
        .expect("a fresh instance is built after the poisoned one was destroyed");
    drop(g2);
    assert_eq!(
        create_count.load(Ordering::SeqCst),
        2,
        "the poisoned instance was not reused — a second was created"
    );
}

/// `Unbounded` never rejects an acquire. Also the one test on the erased
/// `Manager::acquire_any` + downcast path: every other test in this file
/// exercises the typed `Manager::acquire`.
#[tokio::test]
async fn unbounded_never_rejects_through_manager() {
    let manager = Arc::new(Manager::new());
    let seats = Seats::new();
    register(&manager, seats, Bounded::unbounded());
    let key = nebula_resource::key_of::<Seats>();
    let ctx = ctx();

    let mut guards = Vec::new();
    for _ in 0..8 {
        guards.push(
            acquire_erased(&manager, &key, &ctx)
                .await
                .expect("unbounded admits"),
        );
    }
    assert_eq!(guards.len(), 8);
    assert_eq!(guards[0].topology_tag(), TopologyTag::Bounded);
}

/// Regression: on the default `Drop` release path (not `release().await`), an
/// Exclusive lease's permit must stay held until its `reset` completes — else a
/// second acquirer could mint a second live instance during the reset window,
/// breaking the serial guarantee. Park a reset mid-flight, prove a concurrent
/// acquire is rejected (permit held), then reuses the one instance once reset
/// ends. Without the fix the permit freed synchronously at drop and the
/// concurrent acquire would create a second instance (create_count == 2).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exclusive_permit_held_until_reset_completes_on_drop() -> Result<(), Error> {
    let manager = Arc::new(Manager::new());
    let seats = Seats::new();
    seats.reset_block.store(true, Ordering::SeqCst);
    let create_count = Arc::clone(&seats.create_count);
    let reset_count = Arc::clone(&seats.reset_count);
    let reset_gate = Arc::clone(&seats.reset_gate);
    register(&manager, seats, Bounded::exclusive());
    let key = nebula_resource::key_of::<Seats>();
    let ctx = ctx();

    let a = acquire(&manager, &key, &ctx).await?;
    drop(a); // Drop path — queues the (blocking) reset; the permit must stay held.

    // Wait for the queued reset to start running (it then parks on the gate).
    let reset_started = poll_until(std::time::Duration::from_secs(2), || {
        reset_count.load(Ordering::SeqCst) >= 1
    })
    .await;
    assert!(
        reset_started,
        "the queued Exclusive reset must run on the Drop path"
    );

    // The reset is mid-flight and still holds the permit → a concurrent acquire
    // is rejected. With the bug the permit freed at drop and this acquire would
    // succeed, minting a SECOND live Exclusive instance.
    assert!(
        acquire(&manager, &key, &ctx).await.is_err(),
        "a second Exclusive lease must be rejected while the reset still holds the permit"
    );

    // Let the reset finish → permit freed + the one instance returned to the store.
    reset_gate.notify_one();
    let mut reused = None;
    for _ in 0..400 {
        match acquire(&manager, &key, &ctx).await {
            Ok(g) => {
                reused = Some(g);
                break;
            },
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(5)).await,
        }
    }
    assert!(
        reused.is_some(),
        "the lease re-admits once the reset releases the permit"
    );
    assert_eq!(
        create_count.load(Ordering::SeqCst),
        1,
        "the one Exclusive instance was reused — never a second live instance"
    );
    Ok(())
}

/// Re-registering the same row (a new stored version, a refreshed credential)
/// must not hand out fresh seats next to the ones the old registration's
/// leases still hold: a license would be oversubscribed and an exclusive
/// device opened twice.
#[tokio::test]
async fn a_replacement_counts_the_seats_the_displaced_row_still_holds() -> Result<(), Error> {
    for topology in [
        || Bounded::capped(1).expect("cap >= 1"),
        Bounded::<Seats>::exclusive,
    ] {
        let manager = Arc::new(Manager::new());
        let seats = Seats::new();
        register(&manager, seats.clone(), topology());
        let key = nebula_resource::key_of::<Seats>();
        let ctx = ctx();
        let held = acquire(&manager, &key, &ctx).await?;

        register(&manager, seats.clone(), topology());
        let refused = acquire(&manager, &key, &ctx).await;
        assert_eq!(
            *refused
                .map(drop)
                .expect_err("the only seat is taken")
                .kind(),
            nebula_resource::ErrorKind::Backpressure
        );
        assert_eq!(seats.create_count.load(Ordering::SeqCst), 1);

        assert_eq!(
            held.release().await?,
            nebula_resource::ReleaseOutcome::Completed
        );
        let next = acquire(&manager, &key, &ctx)
            .await
            .expect("the seat is free once the displaced lease settled");
        drop(next);
    }
    Ok(())
}

#[test]
fn bounded_settings_build_each_mode_and_reject_mismatched_caps() {
    use nebula_resource::topology::{BoundedModeSetting, BoundedSettings, ConfigurableTopology};

    let build = |value: serde_json::Value| Bounded::<Seats>::from_settings_value(Some(&value), 0);
    assert!(build(serde_json::json!({ "mode": "capped", "max_concurrent": 2 })).is_ok());
    assert!(build(serde_json::json!({ "mode": "exclusive" })).is_ok());
    assert!(build(serde_json::json!({ "mode": "unbounded" })).is_ok());

    for invalid in [
        serde_json::json!({ "mode": "capped" }),
        serde_json::json!({ "mode": "capped", "max_concurrent": 0 }),
        serde_json::json!({ "mode": "exclusive", "max_concurrent": 4 }),
    ] {
        assert!(
            build(invalid.clone()).is_err(),
            "{invalid} must be rejected"
        );
    }
    assert!(
        Bounded::<Seats>::from_settings(None, 0).is_err(),
        "a bounded kind has no default concurrency policy"
    );
    assert!(
        Bounded::<Seats>::from_settings(
            Some(BoundedSettings::uncapped(BoundedModeSetting::Unbounded)),
            0
        )
        .is_ok()
    );
}
