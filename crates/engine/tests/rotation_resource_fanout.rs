#![cfg(feature = "rotation")]

//! Integration: the engine credential-rotation fan-out drives the typed
//! `nebula_resource::Manager` slot ports per resolved registry row, with
//! per-resource timeout isolation.
//!
//! Exercises the public resource fan-out surface
//! (`nebula_resource::{ResourceFanoutIndex, RotationOutcome}`) against a real
//! `nebula_resource::Manager` holding
//! multiple resolved-credential registrations under one `(key, scope)`. The
//! invariant under test: one slow/wedged resource MUST NOT abort or fail its
//! siblings — every row's outcome is independent.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use nebula_core::{OrgId, ScopeLevel, scope::Scope};
use nebula_credential::CredentialId;
use nebula_resource::Resident;
use nebula_resource::{
    AcquireOptions, Component, Manager, Provider, RegistrationSpec, ResidentConfig, ResourceConfig,
    ResourceContext, SlotIdentity,
    error::Error as ResourceError,
    kind,
    resource::{HasCredentialSlots, Metadata},
    topology::resident::ResidentProvider,
};
use nebula_resource::{ResourceFanoutIndex, RotationOutcome};
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
struct HookError(&'static str);
impl std::fmt::Display for HookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for HookError {}
impl From<HookError> for ResourceError {
    fn from(e: HookError) -> Self {
        ResourceError::transient(e.0)
    }
}

#[derive(Clone, nebula_schema::Schema, serde::Deserialize)]
struct Cfg;
impl ResourceConfig for Cfg {
    fn validate(&self) -> Result<(), ResourceError> {
        Ok(())
    }

    fn fingerprint(&self) -> u64 {
        // Unit struct: all instances identical — constant 0 is correct.
        0
    }
}

/// `Err` is intentionally absent here — the mixed ok/err/timeout case is
/// covered by the `resource_fanout` lib unit tests. This integration test
/// proves only the cross-`Manager` timeout-isolation path end-to-end.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Behaviour {
    Ok,
    Hang,
}

/// Resident resource whose refresh hook behaviour is selected by the
/// resolved slot identity it was registered under (shared map). Resident so
/// its runtime persists in `rt.current()` after one acquire (no pool
/// idle-queue release race).
#[derive(Clone)]
struct Ctl {
    identity: SlotIdentity,
    behaviour: Arc<std::sync::Mutex<std::collections::HashMap<SlotIdentity, Behaviour>>>,
    refresh_entered: Arc<AtomicUsize>,
}

impl Component for Ctl {
    type Kind = kind::Resource;
    type Config = Cfg;

    const KEY: &'static str = "it-fanout-ctl";

    fn metadata() -> Metadata {
        Metadata::new(nebula_resource::metadata_name!("it-fanout-ctl"), "")
    }
}

#[async_trait::async_trait]
impl Provider for Ctl {
    type Instance = ();
    type Topology = Resident<Self>;

    async fn create(&self, _c: &Cfg, _x: &ResourceContext) -> Result<(), ResourceError> {
        Ok(())
    }

    async fn on_credential_refresh(
        &self,
        _s: &str,
        _r: &(),
    ) -> Result<nebula_resource::CredentialRefresh, ResourceError> {
        self.refresh_entered.fetch_add(1, Ordering::SeqCst);
        let b = *self
            .behaviour
            .lock()
            .expect("behaviour map lock poisoned")
            .get(&self.identity)
            .unwrap_or(&Behaviour::Ok);
        match b {
            Behaviour::Ok => Ok(nebula_resource::CredentialRefresh::Applied),
            Behaviour::Hang => {
                std::future::pending::<()>().await;
                // guard-justified: `std::future::pending()` never resolves,
                // so control cannot reach here — the wedged-resource arm.
                unreachable!()
            },
        }
    }
}

// A real declared "db" credential slot — every fan-out scenario in this
// file resolves rows under `SlotIdentity::from_bindings([("db", ..)])` and
// drives the rotation fan-out's refresh dispatch against it, so
// `no_credential_slots!` would misrepresent this fixture as slot-less and
// (fail-closed) reject every one of those dispatches.
impl HasCredentialSlots for Ctl {
    fn credential_slot_epoch(&self) -> u64 {
        // This file's fan-out isolation is proven via the `refresh_entered`
        // counter and the behaviour map, not the epoch fold.
        0
    }

    fn declares_credential_slots() -> bool {
        true
    }

    fn credential_slot_names() -> &'static [&'static str] {
        &["db"]
    }
}

#[async_trait::async_trait]
impl ResidentProvider for Ctl {
    fn is_alive_sync(&self, _r: &()) -> bool {
        true
    }
}

/// The headline invariant proven through the public engine API:
/// a wedged resource times out in isolation; both healthy siblings still
/// refresh, and the aggregate accounts for every bound row.
#[tokio::test]
async fn engine_fanout_reports_terminal_timeout_for_wedged_resource() {
    let behaviour = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let refresh_entered = Arc::new(AtomicUsize::new(0));
    let org = OrgId::new();
    let scope = ScopeLevel::Organization(org);
    let mgr = Manager::new();
    let idx = ResourceFanoutIndex::new();
    let cid = CredentialId::new();

    // Three distinct resolved-credential rows under one cid — distinct
    // collision-free structural identities so the fan-out routes each to
    // its own registry row.
    let a = SlotIdentity::from_bindings([("db", "cred-a")]);
    let b = SlotIdentity::from_bindings([("db", "cred-b")]);
    let c = SlotIdentity::from_bindings([("db", "cred-c")]);
    behaviour.lock().unwrap().insert(a.clone(), Behaviour::Ok);
    behaviour.lock().unwrap().insert(b.clone(), Behaviour::Hang);
    behaviour.lock().unwrap().insert(c.clone(), Behaviour::Ok);

    for id in [a.clone(), b.clone(), c.clone()] {
        mgr.register(RegistrationSpec {
            resource: Ctl {
                identity: id.clone(),
                behaviour: Arc::clone(&behaviour),
                refresh_entered: Arc::clone(&refresh_entered),
            },
            config: Cfg,
            scope: scope.clone(),
            slot_identity: id.clone(),
            topology: Resident::<Ctl>::new(ResidentConfig::default()),
            recovery_gate: None,
            rate_limit: None,
        })
        .expect("register resolved-credential row");

        // Warm each tenant's resident runtime so the rotation hook has a
        // live `&Runtime` (resident keeps it in `rt.current()`).
        let ctx = ResourceContext::minimal(
            Scope {
                org_id: Some(org),
                ..Default::default()
            },
            CancellationToken::new(),
        );
        let _g = mgr
            .acquire_for_identity::<Ctl>(&ctx, &AcquireOptions::default(), &id)
            .await
            .expect("warm tenant runtime");

        idx.bind(
            cid,
            nebula_resource::key_of::<Ctl>(),
            scope.clone(),
            "db",
            id,
        );
    }

    // Per-resource hook budget: the wedged row becomes a terminal timeout;
    // the two OK rows complete within it. The whole dispatch is additionally bounded
    // by a generous outer timeout so an isolation regression (the wedged
    // hang leaking past its per-resource budget to stall the dispatch)
    // fails this test loudly instead of hanging the test runner.
    let out: RotationOutcome = tokio::time::timeout(
        Duration::from_secs(2),
        idx.dispatch_refresh(cid, &mgr, Duration::from_millis(150)),
    )
    .await
    .expect("dispatch_refresh must complete under timeout isolation");

    assert_eq!(out.success(), 2);
    assert_eq!(out.failed(), 0);
    assert_eq!(out.timed_out(), 1);
    assert_eq!(out.deferred(), 0);
    assert_eq!(out.abandoned(), 0);
    assert_eq!(out.drain_timed_out(), 0);
    assert_eq!(out.observation_timed_out(), 0);
    assert_eq!(
        out.dispatched(),
        3,
        "every bound resolved row is accounted for"
    );
    assert_eq!(
        refresh_entered.load(Ordering::SeqCst),
        3,
        "every resource's hook ran — timeout isolation did not cancel siblings"
    );
}

/// No bound row → a no-op fan-out (not an error), through the public API.
#[tokio::test]
async fn engine_fanout_unbound_credential_is_noop() {
    let idx = ResourceFanoutIndex::new();
    let mgr = Manager::new();
    let out = idx
        .dispatch_revoke(CredentialId::new(), &mgr, Duration::from_secs(1))
        .await;
    assert_eq!(out, RotationOutcome::default());
}
