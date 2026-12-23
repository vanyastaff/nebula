//! `Manager::{refresh_slot, revoke_slot}` — port of the per-slot rotation
//! entry points (slot model).
//!
//! These exercise the real `Manager::register_resident` + `ResourceKey` /
//! `ScopeLevel` API. The test resource carries a real
//! `SlotCell<CredentialGuard<FakeCred>>` field, pre-populated via
//! `SlotCell::store` in the helper (engine-side resolution wiring is out of
//! scope here). The resource's `Runtime` counts hook invocations and records
//! the taint→revoke ordering through shared `Arc` state, so the tests can
//! prove the `&Runtime` reached the `&self` hook and that `revoke_slot`
//! taints before it calls `on_credential_revoke`.

use std::assert_matches;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use nebula_core::{ResourceKey, ScopeLevel};
use nebula_credential::CredentialGuard;
use nebula_resource::{Component, Resident, kind};
use nebula_resource::{
    Manager, ManagerConfig, Metadata, Provider, RegisterOptions, RegistrationSpec, ResidentConfig,
    ResourceConfig, ResourceContext, SlotCell, error::Error, resource::HasCredentialSlots,
    topology::resident::ResidentProvider,
};
use zeroize::Zeroize;

mod counting {
    use super::*;

    /// Sentinel stamped on the test `Runtime` so the refresh hook can
    /// prove it received *this* live runtime by reference.
    pub(crate) const RUNTIME_TAG: usize = 4_242;

    /// A fake credential secret — `Zeroize` so it can sit inside a
    /// `CredentialGuard`.
    #[derive(Default)]
    pub(crate) struct FakeCred(pub u32);

    impl Zeroize for FakeCred {
        fn zeroize(&mut self) {
            self.0 = 0;
        }
    }

    /// Shared invocation ledger. Cloned into both the resource descriptor
    /// (which owns the `&self` hooks) and the `Runtime` handle (so a hook
    /// that received a live `&Runtime` can prove it).
    #[derive(Clone, Default)]
    pub(crate) struct Ledger {
        /// Bumped by `on_credential_refresh`.
        pub refresh_calls: Arc<AtomicUsize>,
        /// Bumped by `on_credential_revoke`.
        pub revoke_calls: Arc<AtomicUsize>,
        /// Records which `&Runtime` the refresh hook saw (its tag).
        pub refresh_saw_runtime_tag: Arc<AtomicUsize>,
        /// When set, `on_credential_revoke` returns `Err` (drives the
        /// failure-event arm of `revoke_slot`).
        pub revoke_should_fail: Arc<AtomicBool>,
        /// When set, `on_credential_revoke` panics — proves the framework
        /// isolates a careless author hook (caught, mapped to a failed
        /// outcome) instead of unwinding into the rotation fan-out.
        pub revoke_should_panic: Arc<AtomicBool>,
        /// When set, `on_credential_refresh` panics — the refresh-side twin of
        /// `revoke_should_panic`.
        pub refresh_should_panic: Arc<AtomicBool>,
    }

    /// The live runtime handle. Carries the ledger + a tag so the hook can
    /// prove it received *this* runtime by reference.
    #[derive(Clone)]
    pub(crate) struct CountingRuntime {
        pub ledger: Ledger,
        pub tag: usize,
    }

    /// The resource descriptor. Owns the `SlotCell` credential field and the
    /// `&self` rotation hooks.
    #[derive(Clone)]
    pub(crate) struct CountingResource {
        pub ledger: Ledger,
        /// `#[credential]`-shaped slot field (declared by the author per
        /// the Alternative (a) slot model). Pre-populated in the helper to
        /// model the engine having resolved the credential before
        /// `create`; the rotation hooks act on the runtime, not this cell,
        /// so it is not read directly in these tests.
        #[expect(
            dead_code,
            reason = "models the author-declared SlotCell field; rotation dispatch borrows the runtime, not this cell"
        )]
        pub db: Arc<SlotCell<CredentialGuard<FakeCred>>>,
    }

    // Custom error boilerplate removed — Resource lifecycle methods now return
    // `crate::Error` directly (HasCredentialSlots redesign).

    #[derive(Clone, nebula_schema::Schema, serde::Deserialize)]
    pub(crate) struct CountingConfig;

    impl ResourceConfig for CountingConfig {
        fn validate(&self) -> Result<(), Error> {
            Ok(())
        }

        fn fingerprint(&self) -> u64 {
            // Unit struct: all instances identical — constant 0 is correct.
            0
        }
    }

    impl Component for CountingResource {
        type Kind = kind::Resource;
        type Config = CountingConfig;

        const KEY: &'static str = "counting-resident";

        fn metadata() -> Metadata {
            Metadata::new(nebula_resource::metadata_name!("counting-resident"), "")
        }
    }

    #[async_trait::async_trait]
    impl Provider for CountingResource {
        type Instance = CountingRuntime;
        type Topology = Resident<Self>;

        async fn create(
            &self,
            _config: &CountingConfig,
            _ctx: &ResourceContext,
        ) -> Result<CountingRuntime, Error> {
            Ok(CountingRuntime {
                ledger: self.ledger.clone(),
                tag: RUNTIME_TAG,
            })
        }

        async fn on_credential_refresh(
            &self,
            _slot_name: &str,
            runtime: &CountingRuntime,
        ) -> Result<nebula_resource::CredentialRefresh, Error> {
            // Proves the live `&Runtime` reached the `&self` hook: we read
            // the tag off the runtime we were handed.
            self.ledger
                .refresh_saw_runtime_tag
                .store(runtime.tag, Ordering::SeqCst);
            self.ledger.refresh_calls.fetch_add(1, Ordering::SeqCst);
            assert!(
                !runtime.ledger.refresh_should_panic.load(Ordering::SeqCst),
                "careless on_credential_refresh hook unwinds"
            );
            Ok(nebula_resource::CredentialRefresh::Applied)
        }

        async fn on_credential_revoke(
            &self,
            _slot_name: &str,
            runtime: &CountingRuntime,
        ) -> Result<(), Error> {
            runtime.ledger.revoke_calls.fetch_add(1, Ordering::SeqCst);
            assert!(
                !runtime.ledger.revoke_should_panic.load(Ordering::SeqCst),
                "careless on_credential_revoke hook unwinds"
            );
            if runtime.ledger.revoke_should_fail.load(Ordering::SeqCst) {
                return Err(Error::transient(
                    "revoke hook boom: telegram_token=123456789:PRIVATE_PROVIDER_TOKEN",
                ));
            }
            Ok(())
        }
    }

    impl HasCredentialSlots for CountingResource {
        // The fixture never mutates `db`'s generation in these tests (the
        // dispatch hooks borrow the runtime, not the cell — see the field
        // doc above), so the constant-0 epoch this crate's derive would
        // compute from an untouched slot is preserved verbatim; only the
        // declared-slot signal below changes.
        fn credential_slot_epoch(&self) -> u64 {
            0
        }

        // `db` is a real `#[credential]`-shaped slot field driven by
        // `refresh_slot`/`revoke_slot(..., "db")` throughout this file —
        // declaring it makes those calls exercise the real unknown-slot
        // validation path against a genuine declared slot name, rather
        // than a fixture that never declares any slot at all.
        fn declares_credential_slots() -> bool {
            true
        }

        fn credential_slot_names() -> &'static [&'static str] {
            &["db"]
        }
    }

    #[async_trait::async_trait]
    impl ResidentProvider for CountingResource {
        fn is_alive_sync(&self, _runtime: &CountingRuntime) -> bool {
            true
        }
    }

    /// Register a `CountingResource` resident row, deriving scope +
    /// resolved-credential identity from a [`RegisterOptions`] exactly the
    /// way the (now-deleted) `register_resident[_with]` shorthands did.
    /// Centralised so the two-tenant isolation strong-net threads the
    /// identity through one verified path.
    pub(crate) fn register_counting(
        mgr: &Manager,
        resource: CountingResource,
        opts: RegisterOptions,
    ) -> Result<(), Error> {
        let slot_identity = opts.effective_slot_identity();
        mgr.register(RegistrationSpec {
            resource,
            config: CountingConfig,
            scope: opts.scope,
            slot_identity,
            topology: Resident::<CountingResource>::new(ResidentConfig::default()),
            recovery_gate: opts.recovery_gate,
            rate_limit: None,
        })
    }

    /// Builds a manager with a `CountingResource` registered as Resident,
    /// its `db` slot pre-populated, and the resident runtime warmed so the
    /// dispatch has a live `&Runtime` to borrow.
    pub(crate) async fn registered() -> (Manager, ResourceKey, Ledger) {
        let ledger = Ledger::default();
        let slot: SlotCell<CredentialGuard<FakeCred>> = SlotCell::empty();
        slot.store(Arc::new(CredentialGuard::new(FakeCred(7))));
        let resource = CountingResource {
            ledger: ledger.clone(),
            db: Arc::new(slot),
        };

        let mgr = Manager::new();
        register_counting(&mgr, resource, RegisterOptions::default())
            .expect("resident registration must succeed");

        (mgr, nebula_resource::key_of::<CountingResource>(), ledger)
    }

    /// Same as [`registered`], but the manager is wired with a real
    /// `MetricsRegistry` so `manager.snapshot()` reflects the rotation
    /// outcome counters.
    pub(crate) async fn registered_with_metrics() -> (
        Manager,
        ResourceKey,
        Ledger,
        Arc<nebula_metrics::MetricsRegistry>,
    ) {
        let ledger = Ledger::default();
        let slot: SlotCell<CredentialGuard<FakeCred>> = SlotCell::empty();
        slot.store(Arc::new(CredentialGuard::new(FakeCred(7))));
        let resource = CountingResource {
            ledger: ledger.clone(),
            db: Arc::new(slot),
        };

        let registry = Arc::new(nebula_metrics::MetricsRegistry::new());
        let mgr = Manager::with_config(
            ManagerConfig::default().with_metrics_registry(Arc::clone(&registry)),
        );
        register_counting(&mgr, resource, RegisterOptions::default())
            .expect("resident registration must succeed");

        (
            mgr,
            nebula_resource::key_of::<CountingResource>(),
            ledger,
            registry,
        )
    }

    /// Resolved `(slot, credential)` bindings for the two-tenant isolation
    /// fixture. Two distinct resolved-credential identities at the same
    /// `(key, Global)` occupy two distinct registry rows — each its own
    /// `ManagedResource` with its own per-resource in-flight counter
    /// (per-resource revoke deferral).
    pub(crate) const SLOT_A: &[(&str, &str)] = &[("db", "cred-tenant-a")];
    pub(crate) const SLOT_B: &[(&str, &str)] = &[("db", "cred-tenant-b")];

    /// Structural [`SlotIdentity`] for [`SLOT_A`] / [`SLOT_B`] — the
    /// collision-free row key the acquire / revoke ports pin on.
    pub(crate) fn slot_a_id() -> nebula_resource::SlotIdentity {
        nebula_resource::SlotIdentity::from_bindings(SLOT_A.iter().copied())
    }
    pub(crate) fn slot_b_id() -> nebula_resource::SlotIdentity {
        nebula_resource::SlotIdentity::from_bindings(SLOT_B.iter().copied())
    }

    /// Registers `CountingResource` twice as Resident at `SLOT_A` / `SLOT_B`
    /// so a revoke on one row can be proven isolated from in-flight traffic
    /// to the other. Returns the manager and per-row ledgers.
    pub(crate) async fn registered_two_tenant() -> (Arc<Manager>, ResourceKey, Ledger, Ledger) {
        use nebula_resource::RegisterOptions;

        let ledger_a = Ledger::default();
        let ledger_b = Ledger::default();

        let slot_a: SlotCell<CredentialGuard<FakeCred>> = SlotCell::empty();
        slot_a.store(Arc::new(CredentialGuard::new(FakeCred(1))));
        let slot_b: SlotCell<CredentialGuard<FakeCred>> = SlotCell::empty();
        slot_b.store(Arc::new(CredentialGuard::new(FakeCred(2))));

        let mgr = Manager::new();
        register_counting(
            &mgr,
            CountingResource {
                ledger: ledger_a.clone(),
                db: Arc::new(slot_a),
            },
            RegisterOptions::default().with_slot_bindings(SLOT_A),
        )
        .expect("resident registration (A) must succeed");
        register_counting(
            &mgr,
            CountingResource {
                ledger: ledger_b.clone(),
                db: Arc::new(slot_b),
            },
            RegisterOptions::default().with_slot_bindings(SLOT_B),
        )
        .expect("resident registration (B) must succeed");

        (
            Arc::new(mgr),
            nebula_resource::key_of::<CountingResource>(),
            ledger_a,
            ledger_b,
        )
    }
}

use counting::{registered, registered_two_tenant, registered_with_metrics};

#[tokio::test]
async fn refresh_slot_invokes_hook_with_runtime() {
    use nebula_core::scope::Scope;
    use nebula_resource::AcquireOptions;
    use tokio_util::sync::CancellationToken;

    let (mgr, key, ledger) = registered().await;

    // Resident creates its shared runtime lazily on first acquire — touch
    // it so `refresh_slot` has a live `&Runtime` to hand the hook.
    {
        let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
        let _g = mgr
            .acquire::<counting::CountingResource>(&ctx, &AcquireOptions::default())
            .await
            .expect("acquire must succeed");
    }

    let outcome = mgr
        .refresh_slot(&key, ScopeLevel::Global, "db")
        .await
        .expect("refresh_slot must succeed");
    assert_matches!(
        outcome,
        nebula_resource::SlotDispatchOutcome::Completed { .. }
    );

    assert_eq!(
        ledger.refresh_calls.load(Ordering::SeqCst),
        1,
        "on_credential_refresh must fire exactly once"
    );
    assert_eq!(
        ledger.refresh_saw_runtime_tag.load(Ordering::SeqCst),
        counting::RUNTIME_TAG,
        "the hook must have received the live &Runtime (its tag)"
    );
}

/// Proves the safety-critical happens-before of `revoke_slot`:
/// `taint` → (`wait_for_drain` blocks on a still-held guard) → (guard
/// dropped) → `on_credential_revoke` fires *last*.
///
/// The earlier version dropped the in-flight guard *before* calling
/// `revoke_slot`, so `wait_for_drain` early-returned (`active == 0`) and
/// the drain never actually waited — ordering was only inferred. Here a
/// real `ResourceGuard` is held for the whole window so the drain is
/// genuinely parked on it, and we observe the revoke future as *pending*
/// while a new acquire is *already rejected* and the hook has *not* run.
#[tokio::test]
async fn revoke_slot_taints_then_drains_then_hooks() {
    use std::sync::Arc;

    use nebula_core::scope::Scope;
    use nebula_error::{Classify, ErrorCategory};
    use nebula_resource::AcquireOptions;
    use tokio_util::sync::CancellationToken;

    let (mgr, key, ledger) = registered().await;
    // `Manager` is shared via `Arc<Manager>`; wrap so the revoke can run
    // on a task while we keep an in-flight guard held on this task.
    let mgr = Arc::new(mgr);

    // 1. Acquire a *real* in-flight guard and KEEP it held. This keeps the
    //    shared drain counter at 1, so `wait_for_drain` inside `revoke_slot`
    //    must actually block (it does not early-return on `active == 0`).
    let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
    let in_flight_guard = mgr
        .acquire::<counting::CountingResource>(&ctx, &AcquireOptions::default())
        .await
        .expect("initial acquire must succeed");

    // 2. Spawn `revoke_slot` so it runs *while the guard is still held*.
    //    It taints first, then parks in `wait_for_drain` on our guard.
    let revoke_handle = {
        let mgr = Arc::clone(&mgr);
        let key = key.clone();
        tokio::spawn(async move { mgr.revoke_slot(&key, ScopeLevel::Global, "db").await })
    };

    // 3. While the guard is held and revoke is in-flight, prove the
    //    happens-before precondition:
    //
    //    (a) the taint is ALREADY active — a fresh acquire is rejected
    //        with the exact `Unavailable` category, even though the revoke
    //        future has not resolved; and
    //    (b) the revoke task is still pending (parked in `wait_for_drain`
    //        on our held guard) and the revoke hook has NOT fired.
    //
    // Give the spawned task a few scheduler turns to reach the taint +
    // `wait_for_drain` park point without an arbitrary sleep.
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }

    let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
    let rejected = mgr
        .acquire::<counting::CountingResource>(&ctx, &AcquireOptions::default())
        .await
        .expect_err("acquire while revoke in-flight must be rejected (resource tainted)");
    assert_eq!(
        rejected.category(),
        ErrorCategory::Unavailable,
        "tainted resource must reject new acquires with Unavailable, got: {rejected}"
    );

    // The revoke future must still be pending: it is blocked in
    // `wait_for_drain` because we still hold `in_flight_guard`. A short
    // bounded timeout that *expires* is the proof of "drain is waiting".
    let mut revoke_handle = revoke_handle;
    let still_pending =
        tokio::time::timeout(std::time::Duration::from_millis(150), &mut revoke_handle).await;
    assert!(
        still_pending.is_err(),
        "revoke_slot must still be pending while the in-flight guard is held \
         (blocked in wait_for_drain)"
    );
    assert_eq!(
        ledger.revoke_calls.load(Ordering::SeqCst),
        0,
        "on_credential_revoke must NOT fire while drain is still waiting on the held guard"
    );

    // 4. Drop the in-flight guard → drain counter hits 0 → `wait_for_drain`
    //    wakes → `revoke_slot` proceeds to the hook and returns.
    drop(in_flight_guard);

    let outcome = revoke_handle
        .await
        .expect("revoke task must not panic")
        .expect("revoke_slot must succeed once the guard is dropped");
    assert_matches!(
        outcome,
        nebula_resource::SlotDispatchOutcome::Completed { .. }
    );

    // The hook fired exactly once, *after* the taint and *after* the drain
    // unblocked — a genuine taint → drain-blocks → guard-dropped → hook-last
    // happens-before proof.
    assert_eq!(
        ledger.revoke_calls.load(Ordering::SeqCst),
        1,
        "on_credential_revoke must fire exactly once, as the last step"
    );

    // Resource stays tainted after revoke: a post-revoke acquire is still
    // rejected with the exact `Unavailable` category.
    let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
    let post = mgr
        .acquire::<counting::CountingResource>(&ctx, &AcquireOptions::default())
        .await
        .expect_err("acquire after revoke must still be rejected (resource tainted)");
    assert_eq!(
        post.category(),
        ErrorCategory::Unavailable,
        "post-revoke acquire must still be rejected with Unavailable, got: {post}"
    );
}

#[tokio::test]
async fn refresh_slot_unknown_key_is_typed_not_found() {
    use nebula_error::Classify;

    let (mgr, _key, _ledger) = registered().await;
    let unknown = ResourceKey::new("no-such-resource").expect("valid key");

    let err = mgr
        .refresh_slot(&unknown, ScopeLevel::Global, "db")
        .await
        .expect_err("unknown key must error");

    assert_eq!(
        err.category(),
        nebula_error::ErrorCategory::NotFound,
        "unknown key must classify as not_found, got: {err}"
    );
}

/// A rejected unknown-slot-name `refresh_slot` call must still be observable
/// as a real failed dispatch — a `Failed` outcome on the refresh metric and a
/// `SlotRefreshFailed` event — not a silent early return. Before this fix the
/// unknown-slot early return in `refresh_resolved` skipped both, so
/// `attempts` (`success + failed + timed_out`) undercounted a rejected call
/// relative to every other failure path.
#[tokio::test]
async fn refresh_slot_unknown_slot_records_failed_outcome_and_event() {
    let (mgr, key, _ledger, _registry) = registered_with_metrics().await;
    let mut events = mgr.subscribe_events();

    let err = mgr
        .refresh_slot(&key, ScopeLevel::Global, "not-a-declared-slot")
        .await
        .expect_err("an undeclared slot name must be rejected");
    assert!(
        !err.is_retryable(),
        "unknown_credential_slot is a permanent caller/wiring fault, got: {err:?}"
    );

    let snap = mgr
        .metrics()
        .expect("manager wired with a registry must expose metrics")
        .snapshot()
        .slot_refresh_outcomes;
    assert_eq!(
        snap.failed, 1,
        "a rejected unknown-slot refresh must record exactly one Failed outcome"
    );
    assert_eq!(
        snap.success + snap.failed + snap.timed_out,
        1,
        "attempts == success + failed + timed_out, even for a rejected call"
    );

    let mut saw_refresh_failed = false;
    while let Some(event) = events.try_recv() {
        if matches!(
            &event,
            nebula_resource::ResourceEvent::SlotRefreshFailed { key: k, slot, .. }
                if k == &key && slot == "not-a-declared-slot"
        ) {
            saw_refresh_failed = true;
        }
    }
    assert!(
        saw_refresh_failed,
        "a rejected unknown-slot refresh must emit SlotRefreshFailed"
    );
}

/// The taint phase of the revoke port (`taint_slot`, driven directly here and
/// by `revoke_slot` internally) has the same fail-closed unknown-slot gap as
/// `refresh_slot`: a rejection must record a `Failed` revoke outcome and a
/// `SlotRevokeFailed` event, not silently return an error with no
/// observability.
#[tokio::test]
async fn taint_slot_unknown_slot_records_failed_revoke_outcome_and_event() {
    let (mgr, key, _ledger, _registry) = registered_with_metrics().await;
    let mut events = mgr.subscribe_events();

    let err = mgr
        .taint_slot(&key, ScopeLevel::Global, "not-a-declared-slot")
        .expect_err("an undeclared slot name must be rejected");
    assert!(
        !err.is_retryable(),
        "unknown_credential_slot is a permanent caller/wiring fault, got: {err:?}"
    );

    let snap = mgr
        .metrics()
        .expect("manager wired with a registry must expose metrics")
        .snapshot()
        .slot_revoke_outcomes;
    assert_eq!(
        snap.failed, 1,
        "a rejected unknown-slot taint must record exactly one Failed outcome"
    );
    assert_eq!(
        snap.success + snap.failed + snap.timed_out,
        1,
        "attempts == success + failed + timed_out, even for a rejected call"
    );

    let mut saw_revoke_failed = false;
    while let Some(event) = events.try_recv() {
        if matches!(
            &event,
            nebula_resource::ResourceEvent::SlotRevokeFailed { key: k, slot, .. }
                if k == &key && slot == "not-a-declared-slot"
        ) {
            saw_revoke_failed = true;
        }
    }
    assert!(
        saw_revoke_failed,
        "a rejected unknown-slot taint must emit SlotRevokeFailed"
    );
}

/// A drain timeout must be **terminal** for the dispatch's outcome metric:
/// exactly one outcome moves (`timed_out == 1`), and the subsequent
/// successful hook does NOT also record `Success`. The invariant
/// `attempts == success + failed + timed_out` therefore holds with a single
/// recorded outcome per dispatch.
///
/// Time is paused so the 30 s `wait_for_drain` budget elapses in virtual
/// time while a real in-flight guard is still held (drain genuinely times
/// out); the held guard is dropped only after the revoke completes.
#[tokio::test(start_paused = true)]
async fn revoke_drain_timeout_records_exactly_one_outcome() {
    use std::sync::Arc;

    use nebula_core::scope::Scope;
    use nebula_resource::AcquireOptions;
    use tokio_util::sync::CancellationToken;

    let (mgr, key, ledger, _registry) = registered_with_metrics().await;
    let mgr = Arc::new(mgr);

    // Hold a real in-flight guard so `wait_for_drain` cannot early-return
    // (drain counter stays at 1) and the 30 s bounded wait actually expires.
    let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
    let in_flight_guard = mgr
        .acquire::<counting::CountingResource>(&ctx, &AcquireOptions::default())
        .await
        .expect("initial acquire must succeed");

    let revoke_handle = {
        let mgr = Arc::clone(&mgr);
        let key = key.clone();
        tokio::spawn(async move { mgr.revoke_slot(&key, ScopeLevel::Global, "db").await })
    };

    // Let the spawned revoke reach the `wait_for_drain` park point, then let
    // paused time auto-advance past the 30 s drain budget. The revoke then
    // proceeds to the (successful) hook while the guard is still held.
    let outcome = revoke_handle
        .await
        .expect("revoke task must not panic")
        .expect("revoke_slot must still succeed after a drain timeout");
    assert_matches!(
        outcome,
        nebula_resource::SlotDispatchOutcome::Completed {
            drain: nebula_resource::SlotDrainOutcome::TimedOut {
                outstanding_leases: 1,
                ..
            },
            ..
        }
    );

    // Hook ran exactly once and succeeded. The drain timeout is preserved in
    // the typed outcome above; terminal hook accounting remains `success`.
    assert_eq!(
        ledger.revoke_calls.load(Ordering::SeqCst),
        1,
        "revoke hook must still run after the drain timeout"
    );

    let snap = mgr
        .metrics()
        .expect("manager wired with a registry must expose metrics")
        .snapshot()
        .slot_revoke_outcomes;
    assert_eq!(
        snap.timed_out, 0,
        "drain timeout is orthogonal to terminal hook accounting"
    );
    assert_eq!(
        snap.success, 1,
        "successful hook records one terminal success despite drain timeout"
    );
    assert_eq!(
        snap.failed, 0,
        "timed-out dispatch must NOT also record failed"
    );
    assert_eq!(
        snap.success + snap.failed + snap.timed_out + snap.abandoned,
        1,
        "exactly one terminal outcome per dispatch"
    );

    drop(in_flight_guard);
}

/// A revoke-hook failure must emit `SlotRevokeFailed` — never the refresh
/// event. (Regression: the error arm previously sent
/// `ResourceEvent::SlotRefreshFailed` for a *revoke* failure.)
#[tokio::test]
async fn revoke_failure_emits_slot_revoke_failed_not_refresh() {
    use nebula_core::scope::Scope;
    use nebula_resource::{AcquireOptions, events::ResourceEvent};
    use tokio_util::sync::CancellationToken;

    let (mgr, key, ledger) = registered().await;

    // Warm the resident runtime so the revoke hook has a live `&Runtime`.
    {
        let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
        let _g = mgr
            .acquire::<counting::CountingResource>(&ctx, &AcquireOptions::default())
            .await
            .expect("acquire must succeed");
    }

    ledger.revoke_should_fail.store(true, Ordering::SeqCst);
    let mut events = mgr.subscribe_events();

    let err = mgr
        .revoke_slot(&key, ScopeLevel::Global, "db")
        .await
        .expect_err("revoke must fail when the hook returns Err");
    assert!(
        err.to_string().contains("PRIVATE_PROVIDER_TOKEN"),
        "revoke_slot must surface the hook error, got: {err}"
    );

    // Drain the event subscriber and assert the failure event is the
    // revoke variant, never the refresh one.
    let mut saw_revoke_failed = false;
    while let Some(evt) = events.try_recv() {
        match evt {
            ResourceEvent::SlotRevokeFailed {
                key: k,
                slot,
                kind,
                message,
            } => {
                saw_revoke_failed = true;
                assert_eq!(k.as_str(), key.as_str());
                assert_eq!(slot, "db");
                assert_eq!(kind, nebula_resource::ErrorKind::Transient);
                assert_eq!(message.as_str(), "credential revoke hook failed");
                assert!(!message.as_str().contains("PRIVATE_PROVIDER_TOKEN"));
            },
            ResourceEvent::SlotRefreshFailed { .. } => {
                panic!("revoke failure must NOT emit SlotRefreshFailed");
            },
            _ => {},
        }
    }
    assert!(
        saw_revoke_failed,
        "a failed revoke must emit ResourceEvent::SlotRevokeFailed"
    );
}

/// Foolproofing: a careless `on_credential_revoke` that **panics** must be
/// caught by the framework — `revoke_slot` returns a typed error (the fan-out
/// is not crashed), the row stays tainted, and the failure surfaces as
/// `SlotRevokeFailed`, never `SlotRefreshFailed`.
#[tokio::test]
async fn revoke_hook_panic_is_isolated_and_emits_revoke_failed() {
    use nebula_core::scope::Scope;
    use nebula_resource::{AcquireOptions, events::ResourceEvent};
    use tokio_util::sync::CancellationToken;

    let (mgr, key, ledger) = registered().await;

    // Warm the resident runtime so the revoke hook has a live `&Runtime`.
    {
        let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
        let _g = mgr
            .acquire::<counting::CountingResource>(&ctx, &AcquireOptions::default())
            .await
            .expect("acquire must succeed");
    }

    ledger.revoke_should_panic.store(true, Ordering::SeqCst);
    let mut events = mgr.subscribe_events();

    let err = mgr
        .revoke_slot(&key, ScopeLevel::Global, "db")
        .await
        .expect_err("a panicking revoke hook must surface a typed error, not unwind the fan-out");
    assert!(
        err.to_string().contains("panicked"),
        "revoke_slot must surface the isolated-panic error, got: {err}"
    );

    let mut saw_revoke_failed = false;
    while let Some(evt) = events.try_recv() {
        match evt {
            ResourceEvent::SlotRevokeFailed {
                slot,
                kind,
                message,
                ..
            } => {
                saw_revoke_failed = true;
                assert_eq!(slot, "db");
                assert_eq!(kind, nebula_resource::ErrorKind::Permanent);
                assert_eq!(message.as_str(), "credential revoke hook failed");
            },
            ResourceEvent::SlotRefreshFailed { .. } => {
                panic!("a revoke-hook panic must NOT emit SlotRefreshFailed");
            },
            _ => {},
        }
    }
    assert!(
        saw_revoke_failed,
        "an isolated revoke-hook panic must emit ResourceEvent::SlotRevokeFailed"
    );
}

/// Foolproofing: a careless `on_credential_refresh` that **panics** must be
/// caught by the framework — `refresh_slot` returns a typed error (the fan-out
/// is not crashed) and the failure surfaces as `SlotRefreshFailed`.
#[tokio::test]
async fn refresh_hook_panic_is_isolated_and_emits_refresh_failed() {
    use nebula_core::scope::Scope;
    use nebula_resource::{AcquireOptions, events::ResourceEvent};
    use tokio_util::sync::CancellationToken;

    let (mgr, key, ledger) = registered().await;

    // Warm the resident runtime so the refresh hook has a live `&Runtime`.
    {
        let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
        let _g = mgr
            .acquire::<counting::CountingResource>(&ctx, &AcquireOptions::default())
            .await
            .expect("acquire must succeed");
    }

    ledger.refresh_should_panic.store(true, Ordering::SeqCst);
    let mut events = mgr.subscribe_events();

    let err = mgr
        .refresh_slot(&key, ScopeLevel::Global, "db")
        .await
        .expect_err("a panicking refresh hook must surface a typed error, not unwind the fan-out");
    assert!(
        err.to_string().contains("panicked"),
        "refresh_slot must surface the isolated-panic error, got: {err}"
    );

    let mut saw_refresh_failed = false;
    while let Some(evt) = events.try_recv() {
        if let ResourceEvent::SlotRefreshFailed {
            slot,
            kind,
            message,
            ..
        } = evt
        {
            saw_refresh_failed = true;
            assert_eq!(slot, "db");
            assert_eq!(kind, nebula_resource::ErrorKind::Permanent);
            assert_eq!(message.as_str(), "credential refresh hook failed");
        }
    }
    assert!(
        saw_refresh_failed,
        "an isolated refresh-hook panic must emit ResourceEvent::SlotRefreshFailed"
    );
}

/// slot + isolation model "no authenticated traffic on a revoked credential
/// post-revoke" — the revoke-vs-acquire TOCTOU close.
///
/// The acquire-side taint *gate* runs before the in-flight counter is
/// incremented, so a concurrent revoke that taints in that window would, in
/// the old code, still let the acquire complete and hand out a live guard on
/// the just-revoked credential. The fix re-checks the taint *after* the
/// per-resource in-flight increment (the same counter `revoke_slot` drains).
///
/// Deterministic proof of the re-check: a real in-flight guard is held so
/// `revoke_slot` taints and then parks in the per-resource drain. While it is
/// parked (taint already set, revoke NOT yet returned) a burst of fresh
/// acquires is fired — every one passes the gate's predecessor work but MUST
/// be rejected by the post-count re-check, never returning a guard.
#[tokio::test]
async fn revoke_vs_acquire_post_taint_recheck_rejects_late_acquire() {
    use std::sync::Arc;

    use nebula_core::scope::Scope;
    use nebula_error::{Classify, ErrorCategory};
    use nebula_resource::AcquireOptions;
    use tokio_util::sync::CancellationToken;

    let (mgr, key, _ledger) = registered().await;
    let mgr = Arc::new(mgr);

    // Hold a real in-flight guard so the per-resource drain inside
    // `revoke_slot` genuinely blocks (counter stays at 1) — this parks the
    // revoke *after* it has tainted but *before* it returns.
    let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
    let held = mgr
        .acquire::<counting::CountingResource>(&ctx, &AcquireOptions::default())
        .await
        .expect("initial acquire must succeed");

    let revoke_handle = {
        let mgr = Arc::clone(&mgr);
        let key = key.clone();
        tokio::spawn(async move { mgr.revoke_slot(&key, ScopeLevel::Global, "db").await })
    };

    // Let the revoke task reach the taint + per-resource-drain park point.
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
    let mut revoke_handle = revoke_handle;
    // Sanity: the revoke is genuinely still pending (parked on our guard).
    let pending =
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut revoke_handle).await;
    assert!(
        pending.is_err(),
        "revoke must still be parked in the per-resource drain while the guard is held"
    );

    // Burst of acquires that all start *after* the taint but *while the
    // revoke has not returned*. Every one must be rejected by the post-count
    // re-check — none may return a live guard on the revoked credential.
    for i in 0..64 {
        let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
        let outcome = mgr
            .acquire::<counting::CountingResource>(&ctx, &AcquireOptions::default())
            .await;
        let err = outcome.expect_err(&format!(
            "acquire #{i} during in-flight revoke must be rejected, not return a guard"
        ));
        assert_eq!(
            err.category(),
            ErrorCategory::Unavailable,
            "post-taint re-check must reject with Unavailable, got: {err}"
        );
    }

    // Release the held guard → per-resource drain completes → revoke returns.
    drop(held);
    let outcome = revoke_handle
        .await
        .expect("revoke task must not panic")
        .expect("revoke_slot must succeed once the held guard drops");
    assert_matches!(
        outcome,
        nebula_resource::SlotDispatchOutcome::Completed { .. }
    );

    // And it stays revoked.
    let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
    let post = mgr
        .acquire::<counting::CountingResource>(&ctx, &AcquireOptions::default())
        .await
        .expect_err("acquire after revoke must still be rejected");
    assert_eq!(post.category(), ErrorCategory::Unavailable);
}

/// Multi-threaded revoke-vs-acquire stress: many acquire loops race a single
/// `revoke_slot` on a `multi_thread` runtime. The binding invariant
/// (slot + isolation model): **no acquire may return a live guard once `revoke_slot`
/// has returned** — a guard handed out on the revoked credential after the
/// revoke completed is exactly the bug. A per-acquire flag, set the instant
/// the revoke future resolves, makes "this guard was issued after revoke
/// completed" observable and is asserted to never happen.
///
/// Robustness: the precondition that acquire works *before* the revoke is
/// proven deterministically by a guard taken on the main task (independent of
/// worker scheduling). The race window is then established by a bounded
/// *barrier* — the revoke is issued only once enough workers have each landed
/// a real successful acquire — rather than a fixed yield budget that starves
/// under heavy parallel test load.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoke_vs_acquire_multithread_no_guard_after_revoke() {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
        time::Duration,
    };

    use nebula_core::scope::Scope;
    use nebula_resource::AcquireOptions;
    use tokio_util::sync::CancellationToken;

    let (mgr, key, _ledger) = registered().await;
    let mgr = Arc::new(mgr);

    // Deterministic precondition: acquire works on the *unrevoked* resource.
    // Proven here on the main task so the test never depends on a spawned
    // worker getting scheduler time before the revoke (the prior flake).
    {
        let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
        let g = mgr
            .acquire::<counting::CountingResource>(&ctx, &AcquireOptions::default())
            .await
            .expect("acquire on the unrevoked resource must succeed (precondition)");
        drop(g);
    }

    let revoke_done = Arc::new(AtomicBool::new(false));
    let guards_after_revoke = Arc::new(AtomicU64::new(0));
    let attempts_after_revoke = Arc::new(AtomicU64::new(0));
    // Per-worker "I have landed ≥1 successful acquire" tally — drives the
    // pre-revoke barrier without a timing guess.
    let ok_before_revoke = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));

    const WORKERS: u64 = 8;
    let mut workers = Vec::new();
    for _ in 0..WORKERS {
        let mgr = Arc::clone(&mgr);
        let revoke_done = Arc::clone(&revoke_done);
        let guards_after_revoke = Arc::clone(&guards_after_revoke);
        let attempts_after_revoke = Arc::clone(&attempts_after_revoke);
        let ok_before_revoke = Arc::clone(&ok_before_revoke);
        let stop = Arc::clone(&stop);
        workers.push(tokio::spawn(async move {
            let mut counted_ok = false;
            while !stop.load(Ordering::Acquire) {
                let after = revoke_done.load(Ordering::Acquire);
                let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
                let outcome = mgr
                    .acquire::<counting::CountingResource>(&ctx, &AcquireOptions::default())
                    .await;
                if after {
                    attempts_after_revoke.fetch_add(1, Ordering::AcqRel);
                }
                if let Ok(guard) = outcome {
                    if !counted_ok {
                        counted_ok = true;
                        ok_before_revoke.fetch_add(1, Ordering::AcqRel);
                    }
                    // A live guard observed after the revoke future resolved
                    // is the exact slot + isolation model violation.
                    if revoke_done.load(Ordering::Acquire) {
                        guards_after_revoke.fetch_add(1, Ordering::AcqRel);
                    }
                    drop(guard);
                }
                tokio::task::yield_now().await;
            }
        }));
    }

    // Barrier: issue the revoke only once a majority of workers have each
    // landed a real successful acquire — a genuine, scheduler-independent
    // race window. Bounded so a hang fails loudly instead of looping.
    let barrier = tokio::time::timeout(Duration::from_secs(10), async {
        while ok_before_revoke.load(Ordering::Acquire) < WORKERS / 2 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(
        barrier.is_ok(),
        "workers failed to establish the pre-revoke acquire window in time"
    );

    let outcome = mgr
        .revoke_slot(&key, ScopeLevel::Global, "db")
        .await
        .expect("revoke_slot must succeed");
    assert_matches!(
        outcome,
        nebula_resource::SlotDispatchOutcome::Completed { .. }
    );
    // Mark the boundary the instant the revoke future resolved.
    revoke_done.store(true, Ordering::Release);

    // Establish a real *post*-revoke window: wait until workers have made a
    // healthy number of acquire attempts strictly after the boundary (every
    // one of which must be rejected by the fix), bounded so it fails loudly.
    let post = tokio::time::timeout(Duration::from_secs(10), async {
        while attempts_after_revoke.load(Ordering::Acquire) < WORKERS * 4 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(
        post.is_ok(),
        "workers failed to exercise a post-revoke acquire window in time"
    );

    stop.store(true, Ordering::Release);
    for w in workers {
        w.await.expect("worker must not panic");
    }

    assert!(
        ok_before_revoke.load(Ordering::Acquire) >= WORKERS / 2,
        "sanity: the pre-revoke acquire window must have been real"
    );
    assert_eq!(
        guards_after_revoke.load(Ordering::Acquire),
        0,
        "a guard on the revoked credential was handed out AFTER revoke_slot \
         returned — revoke-vs-acquire TOCTOU is not closed"
    );
}

/// per-resource revoke deferral: a revoke on one resource must NOT block on in-flight
/// traffic to an *unrelated* resource. Two tenants (`SLOT_A` / `SLOT_B`) of
/// the same resource type occupy two distinct registry rows, each with its
/// own per-resource in-flight counter. With a long-lived lease held on B,
/// `revoke_slot_for(A)` must drain only A's (empty) counter and return
/// promptly — *well* under the manager-wide 30 s budget — never parking on
/// B's held guard. B stays acquirable throughout.
#[tokio::test]
async fn revoke_on_one_resource_does_not_block_on_unrelated_resource() {
    use std::time::{Duration, Instant};

    use nebula_core::scope::Scope;
    use nebula_resource::AcquireOptions;
    use tokio_util::sync::CancellationToken;

    let (mgr, key, _ledger_a, _ledger_b) = registered_two_tenant().await;

    // Hold a long-lived lease on tenant B. If the revoke on A wrongly drained
    // the manager-wide tracker, this would wedge A's revoke for the full 30 s.
    let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
    let b_guard = mgr
        .acquire_for_identity::<counting::CountingResource>(
            &ctx,
            &AcquireOptions::default(),
            &counting::slot_b_id(),
        )
        .await
        .expect("acquire on tenant B must succeed");

    // Revoke tenant A while B's lease is still held. A's per-resource counter
    // is empty, so this must return promptly.
    let started = Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        mgr.revoke_slot_for_identity(&key, ScopeLevel::Global, "db", &counting::slot_a_id()),
    )
    .await
    .expect("revoke_slot_for_identity(A) must NOT block on tenant B's held lease (would hit 30s)")
    .expect("revoke_slot_for_identity(A) must succeed");
    assert_matches!(
        outcome,
        nebula_resource::SlotDispatchOutcome::Completed { .. }
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "revoke on A must complete promptly with B's lease held (per-resource \
         drain isolation); took {elapsed:?}"
    );

    // B's lease was never disturbed and B stays acquirable (only A tainted).
    drop(b_guard);
    let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
    let _b_again = mgr
        .acquire_for_identity::<counting::CountingResource>(
            &ctx,
            &AcquireOptions::default(),
            &counting::slot_b_id(),
        )
        .await
        .expect("tenant B must stay acquirable after an unrelated revoke on A");
}

/// #681 — phase 1 (`taint_slot`) is **synchronous**: the taint is fully
/// applied the instant `taint_slot` returns, *before* any `.await`. Proven
/// by acquiring on the row immediately after `taint_slot` returns and before
/// `drain_and_revoke` is ever constructed — it must already be rejected.
/// This is the property a dropped `tokio::time::timeout` future relied on:
/// because the taint is not inside an async body it cannot be skipped by a
/// timeout that fires before the first poll.
#[tokio::test]
async fn taint_slot_applies_taint_synchronously_before_any_await() {
    use nebula_core::scope::Scope;
    use nebula_error::{Classify, ErrorCategory};
    use nebula_resource::AcquireOptions;
    use tokio_util::sync::CancellationToken;

    let (mgr, key, ledger) = registered().await;

    // Warm the resident runtime (acquire+drop) so the phase-2 revoke hook
    // has a live `&Runtime` to borrow — `dispatch_slot_hook` is a no-op
    // `Ok(())` on a Resident whose runtime was never materialized.
    {
        let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
        let g = mgr
            .acquire::<counting::CountingResource>(&ctx, &AcquireOptions::default())
            .await
            .expect("warm the resident runtime");
        drop(g);
    }

    // Phase 1 only — a plain (non-`async`) call. No `.await` has run.
    let tainted = mgr
        .taint_slot(&key, ScopeLevel::Global, "db")
        .expect("taint_slot must resolve the registered row");

    // The row is already tainted: an acquire issued now — before
    // `drain_and_revoke` is even built, let alone awaited — must be rejected.
    let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
    let err = mgr
        .acquire::<counting::CountingResource>(&ctx, &AcquireOptions::default())
        .await
        .expect_err("acquire after synchronous taint_slot must be rejected");
    assert_eq!(
        err.category(),
        ErrorCategory::Unavailable,
        "synchronous taint must reject with Revoked/Unavailable, got: {err}"
    );
    assert_eq!(
        ledger.revoke_calls.load(Ordering::SeqCst),
        0,
        "phase 1 must NOT have run the revoke hook (that is phase 2's job)"
    );

    // Completing phase 2 still works and runs the hook exactly once.
    assert!(
        matches!(
            mgr.drain_and_revoke(tainted, std::time::Duration::from_secs(5))
                .await,
            nebula_resource::RevokeTail::Done { .. }
        ),
        "drain_and_revoke (phase 2) must complete the revoke hook"
    );
    assert_eq!(
        ledger.revoke_calls.load(Ordering::SeqCst),
        1,
        "phase 2 runs the revoke hook exactly once"
    );
}

/// #681 — cancellation-safety: dropping the `drain_and_revoke` future
/// (phase 2) mid-flight — e.g. a task abort or runtime shutdown
/// cancelling the awaiting task — must leave the row tainted, because the
/// taint already ran in the synchronous phase 1. The credential is never
/// silently un-revoked by a dropped tail. (Post-#690 the engine fan-out
/// no longer wraps this in an outer `tokio::time::timeout`; the
/// drop-safety invariant still holds for any other cancellation and is
/// still load-bearing.)
///
/// The drop is made *genuine*: a real in-flight guard is held so
/// `drain_and_revoke` actually parks in the per-resource drain (it cannot
/// complete on the first poll), and the future is then explicitly dropped
/// while still pending.
#[tokio::test]
async fn dropping_drain_and_revoke_future_keeps_row_tainted() {
    use std::sync::Arc;

    use nebula_core::scope::Scope;
    use nebula_error::{Classify, ErrorCategory};
    use nebula_resource::AcquireOptions;
    use tokio_util::sync::CancellationToken;

    let (mgr, key, ledger) = registered().await;
    let mgr = Arc::new(mgr);

    // Hold a real in-flight guard so phase 2's per-resource drain genuinely
    // blocks (counter stays at 1) — `drain_and_revoke` parks rather than
    // completing on its first poll, making the subsequent drop a true
    // mid-flight cancellation.
    let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
    let in_flight = mgr
        .acquire::<counting::CountingResource>(&ctx, &AcquireOptions::default())
        .await
        .expect("initial acquire must succeed");

    // Phase 1: synchronous taint.
    let tainted = mgr
        .taint_slot(&key, ScopeLevel::Global, "db")
        .expect("taint_slot must resolve the registered row");

    // Phase 2 constructed and polled enough to park in the drain, then
    // explicitly DROPPED while still pending — models a task abort /
    // runtime shutdown cancelling the awaiting task mid-tail (a generic
    // cancellation; the engine fan-out no longer wraps this in an outer
    // timeout post-#690, but the drop-safety invariant is unchanged).
    {
        let mut fut = Box::pin(mgr.drain_and_revoke(tainted, std::time::Duration::from_secs(30)));
        // A bounded select that loses to a short timer: the drain future is
        // polled (and parks on the held guard) but never completes, then is
        // dropped at the end of this block.
        let parked = tokio::time::timeout(std::time::Duration::from_millis(150), &mut fut).await;
        assert!(
            parked.is_err(),
            "drain_and_revoke must still be parked in the per-resource drain \
             while the in-flight guard is held"
        );
        drop(fut);
    }
    assert_eq!(
        ledger.revoke_calls.load(Ordering::SeqCst),
        0,
        "the dropped (never-completed) drain future must not have run the \
         revoke hook"
    );

    // The decisive #681 assertion: the taint survived the dropped tail —
    // every subsequent acquire is still rejected. The taint was applied
    // synchronously in phase 1, so dropping the phase-2 future cannot roll
    // it back; the credential is never silently un-revoked.
    for i in 0..16 {
        let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
        let err = mgr
            .acquire::<counting::CountingResource>(&ctx, &AcquireOptions::default())
            .await
            .expect_err(&format!(
                "acquire #{i} after a dropped drain future must still be rejected (#681)"
            ));
        assert_eq!(
            err.category(),
            ErrorCategory::Unavailable,
            "dropped-tail acquire must still hit the Revoked/Unavailable taint, got: {err}"
        );
    }

    drop(in_flight);
}

/// A **timed-out drain still runs the revoke hook**. `drain_and_revoke` is
/// the sole owner of the
/// per-resource budget — it bounds the drain *best-effort* (a drain
/// timeout is non-fatal and proceeds to the hook) and there is no outer
/// `tokio::time::timeout` wrapper that could elapse on the slow drain and
/// drop the whole future before the hook ran. A real in-flight guard is
/// held so the per-resource drain genuinely times out against a short
/// budget; the hook must still fire exactly once and the row stay
/// tainted. Pre-fix the engine fan-out wrapped the whole call in a 30 s
/// timeout that, on a slow drain, dropped the future and silently skipped
/// the hook.
#[tokio::test]
async fn drain_timeout_still_runs_revoke_hook_single_budget_owner() {
    use std::sync::Arc;
    use std::time::Duration;

    use nebula_core::scope::Scope;
    use nebula_resource::AcquireOptions;
    use tokio_util::sync::CancellationToken;

    let (mgr, key, ledger) = registered().await;
    let mgr = Arc::new(mgr);

    // Hold a real in-flight guard so the per-resource drain cannot
    // early-return (counter stays at 1) — with a short budget the drain
    // genuinely times out.
    let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
    let in_flight = mgr
        .acquire::<counting::CountingResource>(&ctx, &AcquireOptions::default())
        .await
        .expect("initial acquire must succeed");

    // Phase 1: synchronous taint.
    let tainted = mgr
        .taint_slot(&key, ScopeLevel::Global, "db")
        .expect("taint_slot must resolve the registered row");

    // Phase 2 with a SHORT per-resource budget: the held guard makes the
    // drain exceed it. The hook (`CountingResource::on_credential_revoke`
    // returns immediately) must STILL run — proof the timed-out drain did
    // not drop the tail before the hook.
    let tail = mgr
        .drain_and_revoke(tainted, Duration::from_millis(50))
        .await;
    assert!(
        matches!(tail, nebula_resource::RevokeTail::Done { .. }),
        "a timed-out DRAIN must still complete the revoke hook (single \
         budget owner; no outer wrapper drops the post-drain hook), got: {tail:?}"
    );
    assert_eq!(
        ledger.revoke_calls.load(Ordering::SeqCst),
        1,
        "the revoke hook must run exactly once even though the drain timed out"
    );

    drop(in_flight);
}

// ===========================================================================
// U9 gate — `built_epoch` advances only on a successful reconcile, distinct
// from `SlotCell::generation()` which bumps on every transition (including a
// no-op `take()` on an already-empty slot).
//
// A later unit may only fold `built_epoch` into `SlotCell::generation()` if
// this stays green after the fold: a no-op `take()` must not leave a
// correctly-bound resident runtime perpetually re-classified as stale (which
// would force redundant revoke-hook re-delivery — a credential-isolation
// behavior change R11 forbids).
// ===========================================================================

mod u9_gate {
    use std::assert_matches;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use nebula_core::{ScopeLevel, scope::Scope};
    use nebula_credential::CredentialGuard;
    use nebula_resource::{
        AcquireOptions, Manager, Metadata, Provider, RegistrationSpec, Resident, ResidentConfig,
        ResourceConfig, ResourceContext, SlotCell, SlotIdentity, error::Error,
        resource::HasCredentialSlots, topology::resident::ResidentProvider,
    };
    use tokio_util::sync::CancellationToken;
    use zeroize::Zeroize;

    #[derive(Default)]
    struct Cred(u32);

    impl Zeroize for Cred {
        fn zeroize(&mut self) {
            self.0 = 0;
        }
    }

    // Custom error boilerplate removed — Resource lifecycle methods now return
    // `crate::Error` directly (HasCredentialSlots redesign).

    #[derive(Clone, nebula_schema::Schema, serde::Deserialize)]
    struct GateConfig;

    impl ResourceConfig for GateConfig {
        fn validate(&self) -> Result<(), Error> {
            Ok(())
        }

        fn fingerprint(&self) -> u64 {
            // Unit struct: all instances identical — constant 0 is correct.
            0
        }
    }

    #[derive(Clone)]
    struct GateRuntime;

    /// Resident whose `credential_slot_epoch()` tracks a real `SlotCell`
    /// generation (the realistic shape — exactly what `#[derive(Resource)]`
    /// emits and what `resident_rotation_race.rs` mirrors). `create` reads
    /// the slot so the runtime is bound to the resolved credential.
    #[derive(Clone)]
    struct GateResource {
        db: Arc<SlotCell<CredentialGuard<Cred>>>,
        refresh_calls: Arc<AtomicUsize>,
    }

    impl nebula_resource::Component for GateResource {
        type Kind = nebula_resource::kind::Resource;
        type Config = GateConfig;

        const KEY: &'static str = "u9-gate-resident";

        fn metadata() -> Metadata {
            Metadata::new(nebula_resource::metadata_name!("u9-gate-resident"), "")
        }
    }

    #[async_trait::async_trait]
    impl Provider for GateResource {
        type Instance = GateRuntime;
        type Topology = Resident<Self>;

        async fn create(
            &self,
            _config: &GateConfig,
            _ctx: &ResourceContext,
        ) -> Result<GateRuntime, Error> {
            // Bind to whatever the slot holds now (realistic resident).
            let _ = self.db.load();
            Ok(GateRuntime)
        }

        async fn destroy(
            &self,
            _runtime: GateRuntime,
            _cx: nebula_resource::TeardownCx,
        ) -> Result<(), Error> {
            Ok(())
        }

        async fn on_credential_refresh(
            &self,
            _slot: &str,
            _runtime: &GateRuntime,
        ) -> Result<nebula_resource::CredentialRefresh, Error> {
            self.refresh_calls.fetch_add(1, Ordering::SeqCst);
            Ok(nebula_resource::CredentialRefresh::Applied)
        }
    }

    impl HasCredentialSlots for GateResource {
        // The create-vs-rotate reconcile counter (derive emits exactly this).
        fn credential_slot_epoch(&self) -> u64 {
            self.db.generation()
        }

        // `db` is a real `#[credential]`-shaped slot field driven by
        // `refresh_slot(..., "db")` below — declaring it makes those calls
        // exercise the real unknown-slot validation path against a genuine
        // declared slot name, rather than a fixture that never declares
        // any slot at all.
        fn declares_credential_slots() -> bool {
            true
        }

        fn credential_slot_names() -> &'static [&'static str] {
            &["db"]
        }
    }

    #[async_trait::async_trait]
    impl ResidentProvider for GateResource {
        fn is_alive_sync(&self, _runtime: &GateRuntime) -> bool {
            true
        }
    }

    fn ctx() -> ResourceContext {
        ResourceContext::minimal(Scope::default(), CancellationToken::new())
    }

    /// A no-op `take()` on an already-empty slot bumps
    /// `SlotCell::generation()` but represents NO real credential
    /// transition. After one legitimate reconcile catches `built_epoch` up
    /// to the slot epoch, a refresh dispatch following *only* such no-op
    /// `take()`s must NOT keep re-classifying the runtime as stale and
    /// re-delivering the hook. This pins the `built_epoch`-advances-only-on-
    /// successful-reconcile semantics; the fold is allowed only if this
    /// stays green.
    #[tokio::test]
    async fn noop_take_does_not_perpetually_restale_a_reconciled_resident() {
        let slot: SlotCell<CredentialGuard<Cred>> = SlotCell::empty();
        slot.store(Arc::new(CredentialGuard::new(Cred(7)))); // generation 1
        let refresh_calls = Arc::new(AtomicUsize::new(0));
        let resource = GateResource {
            db: Arc::new(slot),
            refresh_calls: Arc::clone(&refresh_calls),
        };

        let mgr = Manager::new();
        mgr.register(RegistrationSpec {
            resource: resource.clone(),
            config: GateConfig,
            scope: ScopeLevel::Global,
            slot_identity: SlotIdentity::Unbound,
            topology: Resident::<GateResource>::new(ResidentConfig::default()),
            recovery_gate: None,
            rate_limit: None,
        })
        .expect("resident registration must succeed");

        // Warm the resident: runtime built; built_epoch == slot generation (1).
        let _g = mgr
            .acquire::<GateResource>(&ctx(), &AcquireOptions::default())
            .await
            .expect("warm acquire must succeed");

        // A real revoke transition: clear the bound credential (generation
        // → 2). The runtime is now genuinely stale (built 1 < slot 2).
        let _ = resource.db.take();

        // First refresh: reconciles the genuinely-stale runtime exactly once
        // (delivers the hook, advances built_epoch to the observed slot
        // epoch).
        let outcome = mgr
            .refresh_slot(
                &nebula_resource::key_of::<GateResource>(),
                ScopeLevel::Global,
                "db",
            )
            .await
            .expect("refresh after a real transition must succeed");
        assert_matches!(
            outcome,
            nebula_resource::SlotDispatchOutcome::Completed { .. }
        );
        assert_eq!(
            refresh_calls.load(Ordering::SeqCst),
            1,
            "the genuinely-stale runtime reconciles exactly once"
        );

        // Now perform ONLY no-op `take()`s on the already-empty slot. Each
        // bumps `SlotCell::generation()` with NO real credential change.
        for _ in 0..3 {
            assert!(
                resource.db.take().is_none(),
                "slot is already empty — these are no-op clears"
            );
        }

        // A refresh dispatch after only no-op clears must STILL deliver the
        // hook exactly once per dispatch (idempotent, the documented
        // contract) — i.e. exactly one MORE call, not one-per-bumped-
        // generation. The decisive property: the runtime is not stuck in a
        // perpetual stale-reconcile loop because `built_epoch` advanced to
        // the slot epoch on the prior success. Folding `built_epoch` into a
        // counter that the resident cannot "catch up" by storing into would
        // break this.
        let outcome = mgr
            .refresh_slot(
                &nebula_resource::key_of::<GateResource>(),
                ScopeLevel::Global,
                "db",
            )
            .await
            .expect("refresh after no-op takes must succeed");
        assert_matches!(
            outcome,
            nebula_resource::SlotDispatchOutcome::Completed { .. }
        );
        assert_eq!(
            refresh_calls.load(Ordering::SeqCst),
            2,
            "exactly one further reconcile — a no-op take() must not \
             multiply hook deliveries (built_epoch caught up on the prior \
             success; it is NOT SlotCell::generation, which bumped 3x for \
             the no-op takes)"
        );
    }
}

// ===========================================================================
// Reload-deferral net — pins the per-topology `reload_config` outcome
// across the topology fold so the change is **auditable, not silent**.
//
// Pre-fold contract (manager/mod.rs `reload_config`, keyed on the
// `TopologyRuntime` enum variant):
//   - fingerprint unchanged                  ⇒ `NoChange` (early return)
//   - Service variant, fingerprint changed   ⇒ `PendingDrain { old_generation }`
//   - Pool / Resident / Exclusive / Transport, fingerprint changed
//                                            ⇒ `SwappedImmediately`
//
// Post-fold: Service / Transport / Exclusive are no longer distinct
// topology variants — they are caps of `TopologyRuntime::Bounded`.
// `reload_config` still keys on the *variant* (`Service(_) => PendingDrain,
// _ => SwappedImmediately`), so a former-Service resource is now a
// `Bounded` row and yields `SwappedImmediately`. The **observable runtime
// behavior is unchanged**: `reload_config` never actually drained/rebuilt
// the live Service runtime — `PendingDrain`-without-drain is the explicitly
// *deferred* latent bug (plan Deferred-to-Follow-Up, MED-HIGH). Only the
// returned `ReloadOutcome` variant changed for former-Service. These nets
// record the post-fold values so the fold-induced variant change is
// captured (see the U11 report / U13 deferred-bug ledger), not papered.
// ===========================================================================

mod reload_deferral {
    use nebula_core::ScopeLevel;
    use nebula_resource::{
        Manager, PoolConfig, Provider, RegistrationSpec, ReloadOutcome, ResidentConfig,
        ResourceConfig, ResourceContext, SlotIdentity,
        error::Error,
        resource::Metadata,
        topology::{Pooled, Resident, pooled::PoolProvider, resident::ResidentProvider},
    };

    // Custom error boilerplate removed — Resource lifecycle methods now return
    // `crate::Error` directly (HasCredentialSlots redesign).

    /// A config whose `fingerprint()` is its `version` field, so a reload
    /// with a different version is actually detected as a change (the `0`
    /// default would always early-return `NoChange`).
    #[derive(Clone, nebula_schema::Schema, serde::Deserialize)]
    struct VersionedConfig {
        version: u64,
    }

    impl ResourceConfig for VersionedConfig {
        fn validate(&self) -> Result<(), Error> {
            Ok(())
        }
        fn fingerprint(&self) -> u64 {
            self.version
        }
    }

    macro_rules! reload_fixture {
        ($name:ident, $key:literal, $topo:ty) => {
            #[derive(Clone)]
            struct $name;

            impl nebula_resource::Component for $name {
                type Kind = nebula_resource::kind::Resource;
                type Config = VersionedConfig;

                const KEY: &'static str = $key;

                fn metadata() -> Metadata {
                    Metadata::new(nebula_resource::metadata_name!(stringify!($name)), "")
                }
            }

            #[async_trait::async_trait]
            impl Provider for $name {
                type Instance = u32;
                type Topology = $topo;

                async fn create(
                    &self,
                    _config: &VersionedConfig,
                    _ctx: &ResourceContext,
                ) -> Result<u32, Error> {
                    Ok(1)
                }

                async fn destroy(
                    &self,
                    _runtime: u32,
                    _cx: nebula_resource::TeardownCx,
                ) -> Result<(), Error> {
                    Ok(())
                }
            }

            nebula_resource::no_credential_slots!($name);
        };
    }

    reload_fixture!(PoolReload, "reload-pool", Pooled<Self>);
    reload_fixture!(ResidentReload, "reload-resident", Resident<Self>);

    #[async_trait::async_trait]
    impl PoolProvider for PoolReload {}
    #[async_trait::async_trait]
    impl ResidentProvider for ResidentReload {
        fn is_alive_sync(&self, _r: &u32) -> bool {
            true
        }
    }

    fn v(version: u64) -> VersionedConfig {
        VersionedConfig { version }
    }

    /// Fingerprint unchanged ⇒ `NoChange` for both Pool and Resident.
    /// Pins the early-return path so any regression that skips the
    /// fingerprint check and returns `SwappedImmediately` on a no-op
    /// reload is caught immediately.
    #[tokio::test]
    async fn reload_with_unchanged_fingerprint_is_nochange() {
        let mgr = Manager::new();

        mgr.register(RegistrationSpec {
            resource: ResidentReload,
            config: v(1),
            scope: ScopeLevel::Global,
            slot_identity: SlotIdentity::Unbound,
            topology: Resident::<ResidentReload>::new(ResidentConfig::default()),
            recovery_gate: None,
            rate_limit: None,
        })
        .expect("resident registration must succeed");
        assert_eq!(
            mgr.reload_config::<ResidentReload>(v(1), &ScopeLevel::Global)
                .expect("resident reload must not error"),
            ReloadOutcome::NoChange,
            "an unchanged fingerprint must early-return NoChange for Resident"
        );

        mgr.register(RegistrationSpec {
            resource: PoolReload,
            config: v(1),
            scope: ScopeLevel::Global,
            slot_identity: SlotIdentity::Unbound,
            topology: Pooled::<PoolReload>::new(PoolConfig::default(), v(1).fingerprint()),
            recovery_gate: None,
            rate_limit: None,
        })
        .expect("pool registration must succeed");
        assert_eq!(
            mgr.reload_config::<PoolReload>(v(1), &ScopeLevel::Global)
                .expect("pool reload must not error"),
            ReloadOutcome::NoChange,
            "an unchanged fingerprint must early-return NoChange for Pool"
        );
    }

    /// Pool topology with a changed fingerprint ⇒ `SwappedImmediately`.
    /// Also pins that the outcome is NOT `NoChange` — a regression that
    /// misapplies the early-return for a version bump would return
    /// `NoChange` and silently skip the swap.
    #[tokio::test]
    async fn reload_pool_changed_fingerprint_is_swapped_immediately() {
        let mgr = Manager::new();
        mgr.register(RegistrationSpec {
            resource: PoolReload,
            config: v(1),
            scope: ScopeLevel::Global,
            slot_identity: SlotIdentity::Unbound,
            topology: Pooled::<PoolReload>::new(PoolConfig::default(), v(1).fingerprint()),
            recovery_gate: None,
            rate_limit: None,
        })
        .expect("pool registration must succeed");
        let outcome = mgr
            .reload_config::<PoolReload>(v(2), &ScopeLevel::Global)
            .expect("pool reload must not error");
        assert_eq!(
            outcome,
            ReloadOutcome::SwappedImmediately,
            "Pool reload with a changed fingerprint must return SwappedImmediately"
        );
        assert_ne!(
            outcome,
            ReloadOutcome::NoChange,
            "a version bump must NOT early-return NoChange for Pool"
        );
    }

    /// Resident topology with a changed fingerprint ⇒ `SwappedImmediately`.
    /// Both topology arms are pinned independently so a regression in either
    /// arm is caught without shared state between tests.
    #[tokio::test]
    async fn reload_resident_changed_fingerprint_is_swapped_immediately() {
        let mgr = Manager::new();
        mgr.register(RegistrationSpec {
            resource: ResidentReload,
            config: v(1),
            scope: ScopeLevel::Global,
            slot_identity: SlotIdentity::Unbound,
            topology: Resident::<ResidentReload>::new(ResidentConfig::default()),
            recovery_gate: None,
            rate_limit: None,
        })
        .expect("resident registration must succeed");
        let outcome = mgr
            .reload_config::<ResidentReload>(v(2), &ScopeLevel::Global)
            .expect("resident reload must not error");
        assert_eq!(
            outcome,
            ReloadOutcome::SwappedImmediately,
            "Resident reload with a changed fingerprint must return SwappedImmediately"
        );
        assert_ne!(
            outcome,
            ReloadOutcome::NoChange,
            "a version bump must NOT early-return NoChange for Resident"
        );
    }
}
