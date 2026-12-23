//! #680 — resident create-vs-rotate lost-update.
//!
//! per-resource revoke deferral. The Resident arm of `dispatch_slot_hook` used to map
//! `current() == None` to `Ok(())` (a silent no-op recorded as a rotation
//! *success*). When a refresh raced the **first** acquire of a Resident
//! resource, the runtime could be built from the pre-rotation credential
//! while the fan-out reported success and the `on_credential_refresh` hook
//! was never delivered — the runtime then served the stale credential
//! indefinitely.
//!
//! These tests drive that exact interleaving deterministically (a gate
//! inside `create()` parks the first build *after* it has read the slot;
//! the credential is then rotated and `refresh_slot` dispatched while the
//! build is parked) and assert the runtime ends up bound to the **new**
//! credential with the hook delivered exactly once — no sleeps, no
//! yield-budget guessing; the ordering is enforced by a barrier and the
//! resident `create_lock`.

use std::assert_matches;
use std::sync::{
    Arc,
    atomic::{AtomicU32, AtomicUsize, Ordering},
};

use nebula_core::{ResourceKey, ScopeLevel, scope::Scope};
use nebula_credential::CredentialGuard;
use nebula_resource::Resident;
use nebula_resource::{
    AcquireOptions, Component, Manager, Metadata, Provider, RegistrationSpec, ResidentConfig,
    ResourceConfig, ResourceContext, SlotCell, SlotIdentity, error::Error, kind,
    resource::HasCredentialSlots, topology::resident::ResidentProvider,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroize;

/// A fake credential secret (`Zeroize` so it can sit inside a
/// `CredentialGuard`). The `u32` is the "which credential" tag the test
/// asserts the runtime is bound to.
#[derive(Default)]
struct FakeCred(u32);

impl Zeroize for FakeCred {
    fn zeroize(&mut self) {
        self.0 = 0;
    }
}

#[derive(Clone, nebula_schema::Schema, serde::Deserialize)]
struct RaceConfig;

impl ResourceConfig for RaceConfig {
    fn validate(&self) -> Result<(), Error> {
        Ok(())
    }

    fn fingerprint(&self) -> u64 {
        // Unit struct: all instances identical — constant 0 is correct.
        0
    }
}

/// Coordinates the deterministic interleaving. Shared between the resource
/// descriptor and the test body.
#[derive(Clone, Default)]
struct RaceGate {
    /// Fired by `create()` the instant it has read the slot — the test
    /// waits on this before rotating, so the rotation strictly follows the
    /// pre-rotation slot read.
    slot_read: Arc<Notify>,
    /// `create()` parks on this *after* the slot read until the test
    /// releases it (the test rotates + dispatches refresh while parked).
    release_create: Arc<Notify>,
    /// When `true`, `create()` performs the park; when `false` it returns
    /// immediately (used for the warm / never-activated fixtures).
    park_in_create: Arc<std::sync::atomic::AtomicBool>,
    /// Two-tier-ceiling regression fixture: when `true`, `on_credential_refresh` parks on
    /// `release_refresh` before doing its work, so a test can hold the
    /// rotation dispatch's per-hook window open independently of
    /// `create_lock` contention (proving the two-tier ceiling times the
    /// hook and the lock-wait separately). `false` for every other test —
    /// `on_credential_refresh` returns immediately.
    park_in_refresh: Arc<std::sync::atomic::AtomicBool>,
    /// `on_credential_refresh` parks on this *when armed* (see
    /// `park_in_refresh`) until the test releases it.
    release_refresh: Arc<Notify>,
}

/// The live runtime. `bound_cred` is the credential tag the runtime is
/// currently bound to; it is an `Arc<AtomicU32>` so the lease handed to the
/// caller and the cell-stored runtime share it — a reconcile that mutates
/// the stored runtime's binding is observable through the caller's guard.
#[derive(Clone)]
struct RaceRuntime {
    bound_cred: Arc<AtomicU32>,
    refresh_calls: Arc<AtomicUsize>,
    revoke_calls: Arc<AtomicUsize>,
}

/// Resident resource whose `create()` *reads its credential slot* (the
/// realistic shape — a connection bound to the resolved credential) and
/// whose `on_credential_refresh` re-reads the slot and rebinds the live
/// runtime via interior mutability (the blue-green `&self` reaction).
#[derive(Clone)]
struct RaceResource {
    db: Arc<SlotCell<CredentialGuard<FakeCred>>>,
    gate: RaceGate,
    refresh_calls: Arc<AtomicUsize>,
    revoke_calls: Arc<AtomicUsize>,
    /// The binding of the most recently built runtime — a resource-side
    /// handle to the master, for tests where no lease is ever handed out.
    last_built: Arc<std::sync::Mutex<Option<Arc<AtomicU32>>>>,
}

impl Component for RaceResource {
    type Kind = kind::Resource;
    type Config = RaceConfig;

    const KEY: &'static str = "race-resident";

    fn metadata() -> Metadata {
        Metadata::new(nebula_resource::metadata_name!("race-resident"), "")
    }
}

#[async_trait::async_trait]
impl Provider for RaceResource {
    type Instance = RaceRuntime;
    type Topology = Resident<Self>;

    async fn create(
        &self,
        _config: &RaceConfig,
        _ctx: &ResourceContext,
    ) -> Result<RaceRuntime, Error> {
        // Read the resolved credential exactly as a real resource would
        // (bind the runtime to whatever the slot holds *now*).
        let cred = self
            .db
            .load()
            .map(|g| g.0)
            .ok_or_else(|| Error::transient("slot unbound at create"))?;
        let runtime = RaceRuntime {
            bound_cred: Arc::new(AtomicU32::new(cred)),
            refresh_calls: self.refresh_calls.clone(),
            revoke_calls: self.revoke_calls.clone(),
        };
        *self.last_built.lock().expect("last_built lock") = Some(Arc::clone(&runtime.bound_cred));

        // Signal "I have read the slot", then park (if armed) so the test
        // can rotate + dispatch refresh while this build is in flight and
        // still holding the resident `create_lock`.
        self.gate.slot_read.notify_one();
        if self.gate.park_in_create.load(Ordering::SeqCst) {
            self.gate.release_create.notified().await;
        }
        Ok(runtime)
    }

    async fn on_credential_refresh(
        &self,
        _slot_name: &str,
        runtime: &RaceRuntime,
    ) -> Result<nebula_resource::CredentialRefresh, Error> {
        // Two-tier-ceiling regression fixture: park before doing any work when armed
        // (see `RaceGate::park_in_refresh`); every other test leaves this
        // false and the hook proceeds immediately.
        if self.gate.park_in_refresh.load(Ordering::SeqCst) {
            self.gate.release_refresh.notified().await;
        }
        // The blue-green `&self` reaction: re-read the (now rotated) slot
        // and rebind the live runtime to it via interior mutability.
        if let Some(g) = self.db.load() {
            runtime.bound_cred.store(g.0, Ordering::SeqCst);
        }
        runtime.refresh_calls.fetch_add(1, Ordering::SeqCst);
        Ok(nebula_resource::CredentialRefresh::Applied)
    }

    async fn on_credential_revoke(
        &self,
        _slot_name: &str,
        runtime: &RaceRuntime,
    ) -> Result<(), Error> {
        // Model "stop serving the revoked credential": clear the binding.
        runtime.bound_cred.store(0, Ordering::SeqCst);
        runtime.revoke_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl HasCredentialSlots for RaceResource {
    // Activate the create-vs-rotate epoch reconcile: a hand-written impl
    // would otherwise inherit the `0` default and never detect staleness.
    // `#[derive(Resource)]` generates this; mirrored here because
    // this fixture is not derived. NOT author discipline for production code.
    fn credential_slot_epoch(&self) -> u64 {
        self.db.generation()
    }

    // `db` is a real `#[credential]`-shaped slot field driven by
    // `refresh_slot`/`taint_slot(..., "db")` throughout this file —
    // declaring it makes those calls exercise the real unknown-slot
    // validation path against a genuine declared slot name, rather than a
    // fixture that never declares any slot at all.
    fn declares_credential_slots() -> bool {
        true
    }

    fn credential_slot_names() -> &'static [&'static str] {
        &["db"]
    }
}

#[async_trait::async_trait]
impl ResidentProvider for RaceResource {
    fn is_alive_sync(&self, _runtime: &RaceRuntime) -> bool {
        true
    }
}

/// Pre-rotation / post-rotation credential tags.
const CRED_OLD: u32 = 7;
const CRED_NEW: u32 = 99;

fn ctx() -> ResourceContext {
    ResourceContext::minimal(Scope::default(), CancellationToken::new())
}

fn build(park: bool) -> (Arc<Manager>, ResourceKey, RaceResource) {
    let slot: SlotCell<CredentialGuard<FakeCred>> = SlotCell::empty();
    slot.store(Arc::new(CredentialGuard::new(FakeCred(CRED_OLD))));
    let resource = RaceResource {
        db: Arc::new(slot),
        gate: RaceGate {
            park_in_create: Arc::new(std::sync::atomic::AtomicBool::new(park)),
            ..RaceGate::default()
        },
        refresh_calls: Arc::new(AtomicUsize::new(0)),
        revoke_calls: Arc::new(AtomicUsize::new(0)),
        last_built: Arc::default(),
    };
    let mgr = Manager::new();
    mgr.register(RegistrationSpec {
        resource: resource.clone(),
        config: RaceConfig,
        scope: ScopeLevel::Global,
        slot_identity: SlotIdentity::Unbound,
        topology: Resident::<RaceResource>::new(ResidentConfig::default()),
        recovery_gate: None,
        rate_limit: None,
    })
    .expect("resident registration must succeed");
    (
        Arc::new(mgr),
        nebula_resource::key_of::<RaceResource>(),
        resource,
    )
}

/// THE #680 regression. The first acquire's `create()` reads the OLD
/// credential and parks (still holding `create_lock`). While parked, the
/// credential is rotated (`slot.store(NEW)`) and `refresh_slot` is
/// dispatched — the dispatch must block on `create_lock`. When the build is
/// released, the acquire observes the freshly-stored runtime as *stale*
/// (built epoch < slot epoch) and delivers `on_credential_refresh` before it
/// hands the runtime out; the dispatch that follows has nothing left to
/// deliver. So the runtime the caller holds is bound to the NEW credential and
/// the hook fired exactly once. Pre-fix the dispatch saw `current() == None`,
/// returned `Ok(())` (false success), and the runtime served `CRED_OLD`
/// forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resident_create_during_rotation_delivers_hook_not_false_success() {
    let (mgr, key, resource) = build(true);

    // Task A: first acquire. Its `create()` will read the slot then park.
    let acquire_task = {
        let mgr = Arc::clone(&mgr);
        tokio::spawn(async move {
            mgr.acquire::<RaceResource>(&ctx(), &AcquireOptions::default())
                .await
        })
    };

    // Wait until `create()` has read the OLD credential (deterministic —
    // the rotation strictly follows the pre-rotation slot read).
    resource.gate.slot_read.notified().await;

    // Rotate the credential underneath the in-flight build (the engine
    // fan-out contract: store the new guard into the slot cell, *then*
    // dispatch the refresh). `store` bumps the slot generation.
    resource
        .db
        .store(Arc::new(CredentialGuard::new(FakeCred(CRED_NEW))));

    // Dispatch the refresh concurrently. It must park on `create_lock`
    // (task A holds it for the whole parked build), so give it a real
    // chance to reach that park point, then release the build.
    let refresh_task = {
        let mgr = Arc::clone(&mgr);
        let key = key.clone();
        tokio::spawn(async move { mgr.refresh_slot(&key, ScopeLevel::Global, "db").await })
    };

    // The refresh future must still be pending while the build is parked
    // (it is blocked on `create_lock`). A short bounded timeout that
    // *expires* is the proof the dispatch is genuinely serialised behind
    // the in-flight create rather than racing it.
    let mut refresh_task = refresh_task;
    let still_pending =
        tokio::time::timeout(std::time::Duration::from_millis(150), &mut refresh_task).await;
    assert!(
        still_pending.is_err(),
        "refresh_slot must be parked on create_lock while the first build \
         is in flight (serialised create-vs-rotate)"
    );

    // Release the parked build → the acquire stores the (OLD-bound) runtime,
    // reconciles it and releases `create_lock`; the refresh dispatch then runs
    // and finds it reconciled.
    resource.gate.release_create.notify_one();

    let guard = acquire_task
        .await
        .expect("acquire task must not panic")
        .expect("first acquire must succeed");
    let outcome = refresh_task
        .await
        .expect("refresh task must not panic")
        .expect("refresh_slot must succeed (the hook ran — a real success)");
    assert_matches!(
        outcome,
        nebula_resource::SlotDispatchOutcome::Completed { .. }
    );

    // The decisive assertions: the runtime the caller holds was reconciled
    // to the NEW credential and the hook fired exactly once. Pre-fix this
    // would be `CRED_OLD` with `refresh_calls == 0`.
    assert_eq!(
        guard.bound_cred.load(Ordering::SeqCst),
        CRED_NEW,
        "the resident runtime must be reconciled to the rotated credential \
         (create-vs-rotate lost-update closed)"
    );
    assert_eq!(
        resource.refresh_calls.load(Ordering::SeqCst),
        1,
        "on_credential_refresh must be delivered exactly once (not skipped \
         with a false success, not double-delivered)"
    );

    // And a subsequent rotation still reconciles (epoch keeps advancing).
    resource
        .db
        .store(Arc::new(CredentialGuard::new(FakeCred(123))));
    let outcome = mgr
        .refresh_slot(&key, ScopeLevel::Global, "db")
        .await
        .expect("second refresh must succeed");
    assert_matches!(
        outcome,
        nebula_resource::SlotDispatchOutcome::Completed { .. }
    );
    assert_eq!(guard.bound_cred.load(Ordering::SeqCst), 123);
    assert_eq!(resource.refresh_calls.load(Ordering::SeqCst), 2);
}

/// Two-tier-ceiling regression: the rotation-dispatch ceiling must not be
/// billed by TOPOLOGY LOCK-WAIT — only by the author's hook body.
///
/// Before the fix, `refresh_resolved` wrapped the WHOLE dispatch
/// (`create_lock` acquisition + the hook itself) in a single fixed 30s
/// `DEFAULT_AUTHOR_HOOK_CEILING`. This test builds a scenario whose total
/// wall-clock time (~40 virtual seconds: ~20s of `create_lock` contention
/// from a concurrent slow build, then ~20s inside the hook itself) exceeds
/// that 30s single-tier budget, but where NEITHER phase alone does — proving
/// the two tiers are billed separately:
///
/// - the *inner* per-hook ceiling (`DEFAULT_AUTHOR_HOOK_CEILING`, 30s) times
///   only the ~20s spent inside `on_credential_refresh` — comfortably under;
/// - the *outer* backstop (`MAX_ROTATION_DISPATCH_CEILING`, 2min) times the
///   whole ~40s dispatch (lock-wait + hook) — also comfortably under.
///
/// Under the old single-tier design this would have failed closed at 30s
/// (a misreport: "the hook timed out" when it had barely started). Under
/// the fix, `refresh_slot` succeeds and the hook is actually delivered.
#[tokio::test(start_paused = true)]
async fn refresh_slot_lock_wait_does_not_consume_the_hook_ceiling() {
    let (mgr, key, resource) = build(true);
    resource.gate.park_in_refresh.store(true, Ordering::SeqCst);
    resource
        .db
        .store(Arc::new(CredentialGuard::new(FakeCred(CRED_NEW))));

    let acquire_task = {
        let mgr = Arc::clone(&mgr);
        tokio::spawn(async move {
            mgr.acquire::<RaceResource>(&ctx(), &AcquireOptions::default())
                .await
        })
    };

    // Deterministic: `create()` has read the credential and is now parked,
    // still holding `create_lock`. It read the NEW one, so the hook is the
    // dispatch's to deliver: a runtime built on the old credential would get it
    // from the acquire (`resident_create_during_rotation_…` covers that).
    resource.gate.slot_read.notified().await;

    let refresh_task = {
        let mgr = Arc::clone(&mgr);
        let key = key.clone();
        tokio::spawn(async move { mgr.refresh_slot(&key, ScopeLevel::Global, "db").await })
    };

    // Phase 1: hold `create_lock` for ~20 VIRTUAL seconds (task A's own
    // `create()` — under its 30s `create_timeout` AND under the acquire
    // path's own 30s dispatch ceiling, so this phase alone never trips
    // anything). `refresh_task` is blocked on `create_lock` the whole time.
    tokio::time::sleep(std::time::Duration::from_secs(20)).await;
    resource.gate.release_create.notify_one();
    let _held_guard = acquire_task
        .await
        .expect("acquire task must not panic")
        .expect("first acquire must succeed (create alone stays under 30s)");

    // Phase 2: `create_lock` is now free, so `refresh_task` proceeds into
    // `dispatch_resident_hook` and parks inside `on_credential_refresh`
    // (armed above). Hold it there for ~20 MORE virtual seconds — under the
    // 30s inner per-hook ceiling on its own, but the CUMULATIVE dispatch
    // time (20s lock-wait + 20s hook = ~40s) exceeds the old single-tier 30s
    // budget, which is exactly what this test proves no longer matters.
    tokio::time::sleep(std::time::Duration::from_secs(20)).await;
    resource.gate.release_refresh.notify_one();

    let outcome = refresh_task
        .await
        .expect("refresh task must not panic")
        .expect(
            "refresh_slot must succeed: ~20s lock-wait + ~20s hook (~40s \
             total) exceeds the old single-tier 30s ceiling, but neither \
             phase alone exceeds its own tier (two-tier ceiling)",
        );
    assert_matches!(
        outcome,
        nebula_resource::SlotDispatchOutcome::Completed { .. }
    );

    assert_eq!(
        resource.refresh_calls.load(Ordering::SeqCst),
        1,
        "on_credential_refresh must have actually been delivered, not \
         short-circuited by a spurious lock-wait-attributed ceiling timeout"
    );
}

/// Revoke inverse: a revoke racing the first resident acquire must not
/// leave the runtime serving the revoked credential. Same interleaving as
/// the refresh test but `revoke_slot` (taint + drain + revoke hook). The
/// acquire straddling the taint is refused (its admission generation closed
/// while it was in flight), and the runtime built mid-revoke must still
/// receive `on_credential_revoke` (here: binding cleared to `0`) rather than
/// continuing to serve `CRED_OLD`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resident_revoke_during_first_acquire_does_not_serve_revoked_credential() {
    let (mgr, key, resource) = build(true);

    let acquire_task = {
        let mgr = Arc::clone(&mgr);
        tokio::spawn(async move {
            mgr.acquire::<RaceResource>(&ctx(), &AcquireOptions::default())
                .await
        })
    };

    resource.gate.slot_read.notified().await;

    // Engine revoke contract: the fan-out runs the *synchronous* taint
    // first (outside any timeout), then the awaited drain+hook tail. Drive
    // the same two phases. `taint_slot` is synchronous and must not block
    // on the in-flight create.
    let tainted = mgr
        .taint_slot(&key, ScopeLevel::Global, "db")
        .expect("taint_slot (phase 1) must resolve the row synchronously");

    // Clear the slot (a revoke is a credential-state transition — bumps the
    // generation just like `store`).
    let _ = resource.db.take();

    let revoke_task = {
        let mgr = Arc::clone(&mgr);
        tokio::spawn(async move {
            mgr.drain_and_revoke(tainted, std::time::Duration::from_secs(30))
                .await
        })
    };

    // The drain+revoke tail must be parked while the first build is in
    // flight: it is blocked both on the per-resource drain (task A is an
    // in-flight acquire) and then on `create_lock`.
    let mut revoke_task = revoke_task;
    let pending =
        tokio::time::timeout(std::time::Duration::from_millis(150), &mut revoke_task).await;
    assert!(
        pending.is_err(),
        "drain_and_revoke must be parked while the first build is in flight \
         (per-resource drain + create_lock serialisation)"
    );

    resource.gate.release_create.notify_one();

    let refused = acquire_task
        .await
        .expect("acquire task must not panic")
        .expect_err("an acquire straddling the taint must not be handed out");
    assert_eq!(
        *refused.kind(),
        nebula_resource::ErrorKind::Revoked,
        "the straddling acquire is refused as revoked, got: {refused:?}"
    );
    // No lease reached the caller; reach the master the revoke hook acts on
    // through the resource-side handle `create()` recorded. The refused
    // lease released its in-flight slot, so the drain completes promptly.
    let bound_cred = resource
        .last_built
        .lock()
        .expect("last_built lock")
        .clone()
        .expect("the parked create built a runtime");

    let tail = revoke_task.await.expect("revoke task must not panic");
    assert!(
        matches!(tail, nebula_resource::RevokeTail::Done { .. }),
        "drain_and_revoke must complete the revoke hook, got: {tail:?}"
    );

    assert_eq!(
        bound_cred.load(Ordering::SeqCst),
        0,
        "the runtime built mid-revoke must NOT keep serving the revoked \
         credential — the revoke hook must have cleared the binding"
    );
    assert_eq!(
        resource.revoke_calls.load(Ordering::SeqCst),
        1,
        "on_credential_revoke must be delivered exactly once to the \
         mid-revoke-built runtime"
    );
}

/// A genuinely never-activated resident (registered, credential bound, but
/// **no acquire ever** so no runtime was created): a refresh dispatch is a
/// *legitimate* no-op success, NOT a false failure and NOT a stale-skip.
/// This proves the "never created" vs "created against a stale epoch"
/// distinction — the former is the runtime-presence check returning `None`.
#[tokio::test]
async fn never_activated_resident_refresh_is_legitimate_noop() {
    let (mgr, key, resource) = build(false);

    // No acquire has ever run → no runtime exists. Rotate then refresh.
    resource
        .db
        .store(Arc::new(CredentialGuard::new(FakeCred(CRED_NEW))));
    let outcome = mgr
        .refresh_slot(&key, ScopeLevel::Global, "db")
        .await
        .expect("refresh on a never-activated resident must be a legitimate Ok no-op");
    assert_matches!(
        outcome,
        nebula_resource::SlotDispatchOutcome::Completed { .. }
    );

    // The hook must NOT have fired (there is no live runtime to refresh) —
    // this is the legitimate-no-op case, distinct from a stale-skip.
    assert_eq!(
        resource.refresh_calls.load(Ordering::SeqCst),
        0,
        "no runtime exists — the hook must not fire (legitimate no-op)"
    );

    // And the first acquire *after* the rotation builds against the NEW
    // credential (it reads the current slot), needing no hook delivery.
    let guard = mgr
        .acquire::<RaceResource>(&ctx(), &AcquireOptions::default())
        .await
        .expect("first acquire after rotation must succeed");
    assert_eq!(
        guard.bound_cred.load(Ordering::SeqCst),
        CRED_NEW,
        "a create that runs strictly after the rotation binds the new \
         credential directly (no reconcile needed)"
    );
    assert_eq!(
        resource.refresh_calls.load(Ordering::SeqCst),
        0,
        "still no hook — the build read the fresh credential itself"
    );
}

/// Sanity: with a runtime already warm and *no* intervening rotation, a
/// refresh still delivers the hook exactly once (idempotent per resource runtime status
/// D1) and never spuriously reports the runtime stale. Guards against the
/// epoch compare mis-classifying an up-to-date runtime.
#[tokio::test]
async fn warm_resident_no_rotation_refresh_delivers_once_not_stale() {
    let (mgr, key, resource) = build(false);

    let guard = mgr
        .acquire::<RaceResource>(&ctx(), &AcquireOptions::default())
        .await
        .expect("warm acquire must succeed");
    assert_eq!(guard.bound_cred.load(Ordering::SeqCst), CRED_OLD);

    // No rotation between build and refresh — built epoch == slot epoch.
    let outcome = mgr
        .refresh_slot(&key, ScopeLevel::Global, "db")
        .await
        .expect("refresh on a warm, un-rotated resident must succeed");
    assert_matches!(
        outcome,
        nebula_resource::SlotDispatchOutcome::Completed { .. }
    );
    assert_eq!(
        resource.refresh_calls.load(Ordering::SeqCst),
        1,
        "the hook is still delivered once (idempotent), not skipped"
    );
    assert_eq!(
        guard.bound_cred.load(Ordering::SeqCst),
        CRED_OLD,
        "no rotation occurred — the binding is unchanged"
    );
}
