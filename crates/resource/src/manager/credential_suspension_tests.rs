//! Credential suspension: a bound credential denying use at its current
//! material stops a row admitting work, closes every lease admitted before,
//! and keeps the row's physical owners for reuse when it reopens.
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nebula_core::{CredentialId, ScopeLevel, scope::Scope};
use nebula_credential::{CredentialGuard, CredentialGuardMetadata, ErasedCredentialGuard};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::{
    CredentialGateTicket, CredentialObservedAt, CredentialReopenOutcome, CredentialSuspendOutcome,
    Manager, RegistrationSpec,
};
use crate::{
    AcquireOptions, Bounded, Component, CredentialUnavailableReason, Error, ErrorKind, Metadata,
    PoolConfig, Pooled, Provider, Resident, ResidentConfig, ResourceConfig, ResourceContext,
    ResourceEvent, ResourceGuard, SlotCell, SlotIdentity, SlotInstallError, SlotUpdate, kind,
    recovery::{GateState, RecoveryGate, RecoveryGateConfig},
    resource::HasCredentialSlots,
    runtime::managed::ManagedResource,
    topology::{
        BoundedProvider, PoolProvider, ResidentProvider,
        pooled::{RecycleDecision, config::WarmupStrategy},
    },
};

const REAUTH: CredentialUnavailableReason = CredentialUnavailableReason::ReauthRequired;
const BLOCKED: CredentialUnavailableReason = CredentialUnavailableReason::OperationBlocked;
const WAKE: Duration = Duration::from_secs(5);

#[derive(Clone, nebula_schema::Schema, serde::Deserialize)]
struct Config {
    version: u64,
}

impl ResourceConfig for Config {
    fn fingerprint(&self) -> u64 {
        self.version
    }
}

/// Counts provider calls and can park the next `create`.
#[derive(Default)]
struct Probe {
    creates: AtomicUsize,
    checks: AtomicUsize,
    park_create: AtomicBool,
    create_entered: Notify,
    release_create: Notify,
}

impl Probe {
    fn creates(&self) -> usize {
        self.creates.load(Ordering::SeqCst)
    }

    fn checks(&self) -> usize {
        self.checks.load(Ordering::SeqCst)
    }

    async fn create(&self) -> Result<u64, Error> {
        if self.park_create.swap(false, Ordering::SeqCst) {
            self.create_entered.notify_one();
            self.release_create.notified().await;
        }
        Ok(self.creates.fetch_add(1, Ordering::SeqCst) as u64)
    }
}

/// One provider per topology, each with a declared `db` credential slot.
macro_rules! credential_bound_provider {
    ($ty:ident, $key:literal, $topology:ty) => {
        credential_bound_provider!($ty, $key, $topology, ["db"]);
    };
    ($ty:ident, $key:literal, $topology:ty, [$($slot:literal),+]) => {
        #[derive(Clone)]
        struct $ty {
            probe: Arc<Probe>,
            slot: Arc<SlotCell<CredentialGuard<u64>>>,
        }

        impl $ty {
            fn new() -> Self {
                Self {
                    probe: Arc::default(),
                    slot: Arc::new(SlotCell::empty()),
                }
            }
        }

        impl Component for $ty {
            type Kind = kind::Resource;
            type Config = Config;

            const KEY: &'static str = $key;

            fn metadata() -> Metadata {
                Metadata::new(crate::metadata_name!($key), "")
            }
        }

        #[async_trait::async_trait]
        impl Provider for $ty {
            type Instance = u64;
            type Topology = $topology;

            async fn create(&self, _: &Config, _: &ResourceContext) -> Result<u64, Error> {
                self.probe.create().await
            }

            async fn check(&self, _: &u64) -> Result<(), Error> {
                self.probe.checks.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        impl HasCredentialSlots for $ty {
            fn declares_credential_slots() -> bool {
                true
            }

            fn credential_slot_names() -> &'static [&'static str] {
                &[$($slot),+]
            }

            fn credential_slot_epoch(&self) -> u64 {
                self.slot.generation()
            }

            fn credential_slot_projection(
                &self,
                slot: &str,
            ) -> Option<(u64, Option<CredentialGuardMetadata>)> {
                (slot == "db").then(|| self.slot.projection_snapshot())
            }

            fn fence_credential_slot_at_generation(
                &self,
                slot: &str,
                expected_generation: u64,
                fence: &mut dyn FnMut(),
            ) -> Result<(), SlotInstallError> {
                if slot != "db" {
                    return Err(SlotInstallError::UnknownSlot);
                }
                self.slot
                    .fence_projection_at_generation(expected_generation, fence)
            }

            fn install_credential_slot(
                &self,
                slot: &str,
                guard: ErasedCredentialGuard,
            ) -> Result<SlotUpdate, SlotInstallError> {
                if slot != "db" {
                    return Err(SlotInstallError::UnknownSlot);
                }
                let metadata = guard.metadata().clone();
                let guard = guard
                    .into_typed::<u64>()
                    .map_err(|_| SlotInstallError::CredentialTypeMismatch)?;
                self.slot.install_projected(metadata, Arc::new(guard))
            }

            fn revoke_credential_slot(&self, slot: &str) -> Result<SlotUpdate, SlotInstallError> {
                if slot != "db" {
                    return Err(SlotInstallError::UnknownSlot);
                }
                Ok(self.slot.revoke())
            }
        }
    };
}

credential_bound_provider!(ResidentRow, "suspension-resident", Resident<Self>);
credential_bound_provider!(PooledRow, "suspension-pooled", Pooled<Self>);
credential_bound_provider!(BoundedRow, "suspension-bounded", Bounded<Self>);
// Only `db` carries material; `cache` exists to be suspended beside it.
credential_bound_provider!(
    TwoSlotRow,
    "suspension-two-slot",
    Resident<Self>,
    ["db", "cache"]
);

impl ResidentProvider for ResidentRow {}
impl ResidentProvider for TwoSlotRow {}

impl PoolProvider for PooledRow {
    async fn recycle(&self, _: &u64, _: &crate::InstanceMetrics) -> Result<RecycleDecision, Error> {
        Ok(RecycleDecision::Keep)
    }
}

impl BoundedProvider for BoundedRow {}

/// A row with no credential slots at all.
#[derive(Clone)]
struct Unbound;

impl Component for Unbound {
    type Kind = kind::Resource;
    type Config = Config;

    const KEY: &'static str = "suspension-unbound";

    fn metadata() -> Metadata {
        Metadata::new(crate::metadata_name!("suspension-unbound"), "")
    }
}

#[async_trait::async_trait]
impl Provider for Unbound {
    type Instance = ();
    type Topology = Resident<Self>;

    async fn create(&self, _: &Config, _: &ResourceContext) -> Result<(), Error> {
        Ok(())
    }
}

crate::no_credential_slots!(Unbound);

impl ResidentProvider for Unbound {}

fn tenant() -> SlotIdentity {
    SlotIdentity::from_bindings([("db", "tenant-a")])
}

fn context() -> ResourceContext {
    ResourceContext::minimal(Scope::default(), CancellationToken::new())
}

fn register<R>(manager: &Manager, resource: R, topology: R::Topology) -> R
where
    R: Provider<Config = Config> + Clone,
{
    manager
        .register(RegistrationSpec {
            resource: resource.clone(),
            config: Config { version: 1 },
            scope: ScopeLevel::Global,
            slot_identity: tenant(),
            topology,
            recovery_gate: None,
            rate_limit: None,
        })
        .expect("register");
    resource
}

fn resident(manager: &Manager) -> ResidentRow {
    register(
        manager,
        ResidentRow::new(),
        Resident::new(ResidentConfig::default()),
    )
}

fn pool_config() -> PoolConfig {
    PoolConfig {
        min_size: 1,
        max_size: 4,
        idle_timeout: None,
        max_lifetime: None,
        warmup: WarmupStrategy::None,
        maintenance_interval: Duration::from_hours(1),
        ..PoolConfig::default()
    }
}

fn pooled(manager: &Manager) -> PooledRow {
    register(
        manager,
        PooledRow::new(),
        Pooled::new(pool_config(), Config { version: 1 }.fingerprint()),
    )
}

fn bounded(manager: &Manager) -> BoundedRow {
    register(manager, BoundedRow::new(), Bounded::capped(2).expect("cap"))
}

fn row<R: Provider>(manager: &Manager) -> Arc<ManagedResource<R>> {
    manager
        .lookup_any_for_slot_identity_structural(
            &crate::key_of::<R>(),
            &ScopeLevel::Global,
            &tenant(),
        )
        .expect("row is registered")
        .as_any_arc()
        .downcast::<ManagedResource<R>>()
        .expect("row type")
}

async fn acquire<R: Provider>(manager: &Manager) -> Result<ResourceGuard<R>, Error> {
    manager
        .acquire_for_identity::<R>(&context(), &AcquireOptions::default(), &tenant())
        .await
}

fn suspend<R: Provider>(
    manager: &Manager,
    reason: CredentialUnavailableReason,
) -> CredentialSuspendOutcome {
    manager
        .suspend_credential_row(
            &crate::key_of::<R>(),
            &ScopeLevel::Global,
            &tenant(),
            "db",
            reason,
            None,
        )
        .expect("suspend")
}

fn ticket<R: Provider>(manager: &Manager) -> CredentialGateTicket {
    manager
        .credential_gate_ticket(&crate::key_of::<R>(), &ScopeLevel::Global, &tenant())
        .expect("ticket")
}

/// Reopens without a use revision (the ticket-only rule).
fn reopen<R: Provider>(manager: &Manager, ticket: CredentialGateTicket) -> CredentialReopenOutcome {
    reopen_at::<R>(manager, ticket, CredentialObservedAt::new(1))
}

fn reopen_at<R: Provider>(
    manager: &Manager,
    ticket: CredentialGateTicket,
    observed: CredentialObservedAt,
) -> CredentialReopenOutcome {
    manager
        .reopen_credential_row(
            &crate::key_of::<R>(),
            &ScopeLevel::Global,
            &tenant(),
            "db",
            ticket,
            observed,
        )
        .expect("reopen")
}

fn suspend_at<R: Provider>(
    manager: &Manager,
    reason: CredentialUnavailableReason,
    observed: CredentialObservedAt,
) -> CredentialSuspendOutcome {
    manager
        .suspend_credential_row(
            &crate::key_of::<R>(),
            &ScopeLevel::Global,
            &tenant(),
            "db",
            reason,
            Some(observed),
        )
        .expect("suspend")
}

/// Material `material_epoch` read at use revision `admission_epoch`.
const fn at(material_epoch: u64, admission_epoch: u64) -> CredentialObservedAt {
    CredentialObservedAt::new(material_epoch).with_admission_epoch(admission_epoch)
}

fn assert_credential_unavailable(error: &Error, reason: CredentialUnavailableReason) {
    assert!(
        matches!(
            error.kind(),
            ErrorKind::CredentialUnavailable { reason: got, .. } if *got == reason
        ),
        "expected CredentialUnavailable({reason:?}), got {error:?}"
    );
}

/// Every install in this file projects the same credential.
fn credential_id() -> CredentialId {
    static ID: std::sync::OnceLock<CredentialId> = std::sync::OnceLock::new();
    *ID.get_or_init(CredentialId::new)
}

fn material(epoch: u64) -> ErasedCredentialGuard {
    ErasedCredentialGuard::from_typed(
        CredentialGuard::new(epoch),
        CredentialGuardMetadata::new(
            credential_id(),
            "oauth".parse().expect("credential key"),
            epoch,
            epoch,
        ),
    )
}

/// Material `epoch` projected at use revision `admission_epoch`.
fn material_at(epoch: u64, admission_epoch: u64) -> ErasedCredentialGuard {
    ErasedCredentialGuard::from_typed(
        CredentialGuard::new(epoch),
        CredentialGuardMetadata::new(
            credential_id(),
            "oauth".parse().expect("credential key"),
            epoch,
            epoch,
        )
        .with_admission_epoch(admission_epoch),
    )
}

/// Installs the first projection into an empty slot (public path).
async fn seed<R: Provider>(manager: &Manager, guard: ErasedCredentialGuard) {
    assert!(matches!(
        install_public::<R>(manager, guard).await,
        super::EpochRefreshOutcome::Applied(_)
    ));
}

/// Installs `guard` through the public path, which never reopens.
async fn install_public<R: Provider>(
    manager: &Manager,
    guard: ErasedCredentialGuard,
) -> super::EpochRefreshOutcome {
    manager
        .install_and_refresh_slot_for_identity(
            &crate::key_of::<R>(),
            ScopeLevel::Global,
            "db",
            &tenant(),
            guard,
        )
        .await
        .expect("install")
}

/// Installs through the public path, which never reopens a suspension.
async fn install_material(manager: &Manager, epoch: u64) -> super::EpochRefreshOutcome {
    manager
        .install_and_refresh_slot_for_identity(
            &crate::key_of::<ResidentRow>(),
            ScopeLevel::Global,
            "db",
            &tenant(),
            material(epoch),
        )
        .await
        .expect("install")
}

/// Installs as the rotation fan-out does, with the ticket it captured
/// before resolving the material.
async fn install_resolved<R: Provider>(
    manager: &Manager,
    epoch: u64,
    reopen: Option<CredentialGateTicket>,
) -> super::EpochRefreshOutcome {
    install_guard_resolved::<R>(manager, material(epoch), reopen).await
}

async fn install_guard_resolved<R: Provider>(
    manager: &Manager,
    guard: ErasedCredentialGuard,
    reopen: Option<CredentialGateTicket>,
) -> super::EpochRefreshOutcome {
    let managed = manager
        .lookup_any_for_slot_identity_structural(
            &crate::key_of::<R>(),
            &ScopeLevel::Global,
            &tenant(),
        )
        .expect("row");
    manager
        .install_and_refresh_resolved(
            &crate::key_of::<R>(),
            "db",
            managed,
            guard,
            super::rotation::ResolvedAt {
                slot_generation: None,
                gate_ticket: reopen,
            },
            (|| Ok(()), || {}, || {}),
        )
        .await
        .expect("install")
}

fn is_suspended<R: Provider>(manager: &Manager) -> bool {
    manager
        .get_row(&crate::key_of::<R>(), &ScopeLevel::Global, &tenant())
        .expect("row")
        .credential_suspension()
        .is_some()
}

// ---------------------------------------------------------------------------
// Acquire refusal and closing notices.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_suspended_row_refuses_acquires_for_every_topology() {
    let manager = Manager::new();
    resident(&manager);
    pooled(&manager);
    bounded(&manager);

    assert_eq!(
        suspend::<ResidentRow>(&manager, REAUTH),
        CredentialSuspendOutcome::Suspended
    );
    suspend::<PooledRow>(&manager, BLOCKED);
    suspend::<BoundedRow>(&manager, REAUTH);

    let error = acquire::<ResidentRow>(&manager).await.expect_err("refused");
    assert_credential_unavailable(&error, REAUTH);
    assert_eq!(error.resource_key(), Some(&crate::key_of::<ResidentRow>()));
    assert_credential_unavailable(
        &acquire::<PooledRow>(&manager).await.expect_err("refused"),
        BLOCKED,
    );
    assert_credential_unavailable(
        &acquire::<BoundedRow>(&manager).await.expect_err("refused"),
        REAUTH,
    );
}

/// A lease admitted before the suspension may keep the row full for long. The
/// credential is what the caller has to know about, not the pressure.
#[tokio::test]
async fn a_full_suspended_row_refuses_for_its_credential() {
    let manager = Arc::new(Manager::new());
    bounded(&manager);
    let _held = [
        acquire::<BoundedRow>(&manager).await.expect("acquire"),
        acquire::<BoundedRow>(&manager).await.expect("acquire"),
    ];
    suspend::<BoundedRow>(&manager, REAUTH);
    let mut events = manager.subscribe_events();

    let error = Manager::acquire_any(
        Arc::clone(&manager),
        &crate::key_of::<BoundedRow>(),
        &context(),
        &AcquireOptions::default(),
        &tenant(),
    )
    .await
    .expect_err("refused");

    assert_credential_unavailable(&error, REAUTH);
    while let Some(event) = events.try_recv() {
        assert!(
            !matches!(event, ResourceEvent::BackpressureDetected { .. }),
            "a suspended row is not under pressure"
        );
    }
}

/// The previous instance of an exclusive row may take its whole teardown
/// budget to close. A caller waiting for it learns of the suspension at once.
#[tokio::test(start_paused = true)]
async fn suspension_refuses_an_acquire_that_waits_for_the_previous_instance() {
    let manager = Manager::new();
    register(&manager, BoundedRow::new(), Bounded::exclusive());
    let _closing = row::<BoundedRow>(&manager)
        .sole_instance
        .try_claim()
        .expect("nothing is open");
    let mut waiting = std::pin::pin!(acquire::<BoundedRow>(&manager));
    assert!(futures::poll!(&mut waiting).is_pending());

    suspend::<BoundedRow>(&manager, REAUTH);

    let error = tokio::time::timeout(Duration::from_millis(1), waiting)
        .await
        .expect("a suspension wakes the waiting acquire")
        .expect_err("refused");
    assert_credential_unavailable(&error, REAUTH);
}

#[tokio::test]
async fn suspension_closes_the_held_lease_and_older_benign_generations() {
    let manager = Manager::new();
    resident(&manager);
    let first = acquire::<ResidentRow>(&manager).await.expect("acquire");
    manager
        .reload_config::<ResidentRow>(Config { version: 2 }, &ScopeLevel::Global)
        .expect("reload publishes a benign successor");
    let second = acquire::<ResidentRow>(&manager).await.expect("acquire");
    assert!(second.admission().seq() > first.admission().seq());
    let waiter = tokio::spawn(first.closing().into_closed());

    suspend::<ResidentRow>(&manager, REAUTH);

    tokio::time::timeout(WAKE, waiter)
        .await
        .expect("closing wakes a parked waiter")
        .expect("waiter task");
    assert!(first.is_closing(), "an older benign generation closes too");
    assert!(second.is_closing());
}

#[tokio::test]
async fn a_suspension_denial_does_not_trip_the_recovery_gate() {
    let manager = Manager::new();
    let gate = Arc::new(RecoveryGate::new(RecoveryGateConfig {
        failures: std::num::NonZeroU32::MIN,
        ..RecoveryGateConfig::DEFAULT
    }));
    manager
        .register(RegistrationSpec {
            resource: ResidentRow::new(),
            config: Config { version: 1 },
            scope: ScopeLevel::Global,
            slot_identity: tenant(),
            topology: Resident::new(ResidentConfig::default()),
            recovery_gate: Some(Arc::clone(&gate)),
            rate_limit: None,
        })
        .expect("register");
    suspend::<ResidentRow>(&manager, REAUTH);
    for _ in 0..5 {
        acquire::<ResidentRow>(&manager).await.expect_err("refused");
    }
    assert!(matches!(gate.state(), GateState::Idle));
}

// ---------------------------------------------------------------------------
// Physical owners: no build, no probe, reuse on reopen.
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn a_suspended_pool_neither_builds_nor_probes_and_reuses_its_idle_entry() {
    let manager = Manager::new();
    let resource = pooled(&manager);
    let row = row::<PooledRow>(&manager);
    let lease = acquire::<PooledRow>(&manager).await.expect("acquire");
    assert_eq!(
        lease.release().await.expect("release returns the entry"),
        crate::ReleaseOutcome::Completed
    );
    assert_eq!(resource.probe.creates(), 1);
    assert_eq!(row.store.len().await, 1, "the entry is idle");

    suspend::<PooledRow>(&manager, BLOCKED);
    assert_eq!(row.refill_min_idle(&context()).await, 0);
    assert_eq!(
        manager
            .warmup_pool::<PooledRow>(&context())
            .await
            .expect("warmup of a suspended pool is a no-op"),
        0
    );
    let checks_before = resource.probe.checks();
    row.run_maintenance().await;
    assert_eq!(
        resource.probe.checks(),
        checks_before,
        "a suspended row is never health-probed"
    );
    assert_eq!(row.store.len().await, 1, "the idle entry is kept");
    assert_eq!(resource.probe.creates(), 1, "nothing was built");

    assert_eq!(
        reopen::<PooledRow>(&manager, ticket::<PooledRow>(&manager)),
        CredentialReopenOutcome::Reopened
    );
    let reused = acquire::<PooledRow>(&manager).await.expect("acquire");
    assert_eq!(*reused, 0, "the idle entry is reused");
    assert_eq!(resource.probe.creates(), 1, "reopen rebuilds nothing");
    assert!(!reused.is_closing());
}

#[tokio::test(start_paused = true)]
async fn a_suspended_pool_with_an_empty_floor_refills_nothing() {
    let manager = Manager::new();
    let resource = pooled(&manager);
    let row = row::<PooledRow>(&manager);
    suspend::<PooledRow>(&manager, REAUTH);
    assert_eq!(row.refill_min_idle(&context()).await, 0);
    assert_eq!(resource.probe.creates(), 0);
    reopen::<PooledRow>(&manager, ticket::<PooledRow>(&manager));
    assert_eq!(
        row.refill_min_idle(&context()).await,
        1,
        "the floor refills once the row admits again"
    );
}

#[tokio::test]
async fn reopen_reuses_the_resident_master_under_a_fresh_generation() {
    let manager = Manager::new();
    let resource = resident(&manager);
    let old = acquire::<ResidentRow>(&manager).await.expect("acquire");
    let stale = ticket::<ResidentRow>(&manager);
    suspend::<ResidentRow>(&manager, REAUTH);
    assert_eq!(
        reopen::<ResidentRow>(&manager, stale),
        CredentialReopenOutcome::Superseded,
        "a ticket captured before the suspension cannot reopen it"
    );
    assert_eq!(
        reopen::<ResidentRow>(&manager, ticket::<ResidentRow>(&manager)),
        CredentialReopenOutcome::Reopened
    );
    let new = acquire::<ResidentRow>(&manager).await.expect("acquire");
    assert_eq!(resource.probe.creates(), 1, "the master is reused");
    assert!(!new.is_closing());
    assert!(old.is_closing(), "the pre-suspension lease stays closed");
    assert!(new.admission().seq() > old.admission().seq());
}

// ---------------------------------------------------------------------------
// Straddling creates, reload, taint.
// ---------------------------------------------------------------------------

async fn parked_acquire(
    manager: &Arc<Manager>,
    resource: &ResidentRow,
) -> tokio::task::JoinHandle<Result<ResourceGuard<ResidentRow>, Error>> {
    resource.probe.park_create.store(true, Ordering::SeqCst);
    let task = tokio::spawn({
        let manager = Arc::clone(manager);
        async move { acquire::<ResidentRow>(&manager).await }
    });
    tokio::time::timeout(WAKE, resource.probe.create_entered.notified())
        .await
        .expect("create parks");
    task
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_create_straddling_a_suspension_is_refused_as_credential_unavailable() {
    let manager = Arc::new(Manager::new());
    let resource = resident(&manager);
    let parked = parked_acquire(&manager, &resource).await;
    suspend::<ResidentRow>(&manager, BLOCKED);
    resource.probe.release_create.notify_one();
    let refused = tokio::time::timeout(WAKE, parked)
        .await
        .expect("acquire completes")
        .expect("acquire task")
        .expect_err("a lease admitted before the suspension is not handed out");
    assert_credential_unavailable(&refused, BLOCKED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_create_straddling_suspend_and_reopen_is_still_refused() {
    let manager = Arc::new(Manager::new());
    let resource = resident(&manager);
    let parked = parked_acquire(&manager, &resource).await;
    suspend::<ResidentRow>(&manager, REAUTH);
    reopen::<ResidentRow>(&manager, ticket::<ResidentRow>(&manager));
    resource.probe.release_create.notify_one();
    let refused = tokio::time::timeout(WAKE, parked)
        .await
        .expect("acquire completes")
        .expect("acquire task")
        .expect_err("its generation closed while it was in flight");
    assert_credential_unavailable(&refused, REAUTH);
    let served = acquire::<ResidentRow>(&manager)
        .await
        .expect("the reopened row serves");
    assert!(!served.is_closing());
}

#[tokio::test]
async fn a_reload_while_suspended_does_not_reopen() {
    let manager = Manager::new();
    resident(&manager);
    suspend::<ResidentRow>(&manager, REAUTH);
    manager
        .reload_config::<ResidentRow>(Config { version: 2 }, &ScopeLevel::Global)
        .expect("reload swaps the config");
    assert_credential_unavailable(
        &acquire::<ResidentRow>(&manager).await.expect_err("refused"),
        REAUTH,
    );
    assert!(
        manager
            .get_row(
                &crate::key_of::<ResidentRow>(),
                &ScopeLevel::Global,
                &tenant()
            )
            .expect("row")
            .credential_suspension()
            .is_some()
    );
}

#[tokio::test]
async fn taint_wins_over_suspension() {
    let manager = Manager::new();
    resident(&manager);
    let held = ticket::<ResidentRow>(&manager);
    suspend::<ResidentRow>(&manager, REAUTH);
    let current = ticket::<ResidentRow>(&manager);
    let _tainted = manager
        .taint_slot_for_identity(
            &crate::key_of::<ResidentRow>(),
            ScopeLevel::Global,
            "db",
            &tenant(),
        )
        .expect("taint");
    let error = acquire::<ResidentRow>(&manager).await.expect_err("refused");
    assert_eq!(*error.kind(), ErrorKind::Revoked);
    assert_eq!(
        reopen::<ResidentRow>(&manager, current),
        CredentialReopenOutcome::Tainted
    );
    assert_eq!(
        reopen::<ResidentRow>(&manager, held),
        CredentialReopenOutcome::Tainted
    );
    assert_eq!(
        suspend::<ResidentRow>(&manager, BLOCKED),
        CredentialSuspendOutcome::Tainted
    );
}

// ---------------------------------------------------------------------------
// Waiting, status, events, validation.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn until_accepting_fails_fast_on_a_suspended_row() {
    let manager = Manager::new();
    resident(&manager);
    suspend::<ResidentRow>(&manager, REAUTH);
    let error = tokio::time::timeout(
        WAKE,
        manager.until_accepting(
            &crate::key_of::<ResidentRow>(),
            &ScopeLevel::Global,
            &tenant(),
            None,
        ),
    )
    .await
    .expect("returns without waiting")
    .expect_err("suspended");
    assert_credential_unavailable(&error, REAUTH);
}

#[tokio::test]
async fn status_view_and_events_report_the_suspension() {
    let manager = Manager::new();
    resident(&manager);
    let mut events = manager.subscribe_events();

    suspend::<ResidentRow>(&manager, REAUTH);
    assert_eq!(
        suspend::<ResidentRow>(&manager, REAUTH),
        CredentialSuspendOutcome::AlreadySuspended
    );
    let snapshot = manager
        .health_check::<ResidentRow>(&ScopeLevel::Global)
        .expect("snapshot");
    let suspension = snapshot.credential_suspension.expect("suspended");
    assert_eq!(suspension.reason_for("db"), Some(REAUTH));
    assert!(
        snapshot.phase.is_accepting(),
        "a suspended row keeps its phase; the suspension is reported separately"
    );

    reopen::<ResidentRow>(&manager, ticket::<ResidentRow>(&manager));
    assert!(
        manager
            .get_row(
                &crate::key_of::<ResidentRow>(),
                &ScopeLevel::Global,
                &tenant()
            )
            .expect("row")
            .credential_suspension()
            .is_none()
    );

    let mut seen = Vec::new();
    while let Some(event) = events.try_recv() {
        seen.push(event);
    }
    let suspended = seen
        .iter()
        .filter(|event| matches!(event, ResourceEvent::CredentialSuspended { .. }))
        .count();
    assert_eq!(
        suspended, 1,
        "a repeated identical denial publishes nothing"
    );
    assert!(seen.iter().any(|event| matches!(
        event,
        ResourceEvent::CredentialReopened { key } if *key == crate::key_of::<ResidentRow>()
    )));
}

#[tokio::test]
async fn unknown_slots_are_rejected_and_slotless_rows_are_unaffected() {
    let manager = Manager::new();
    resident(&manager);
    let error = manager
        .suspend_credential_row(
            &crate::key_of::<ResidentRow>(),
            &ScopeLevel::Global,
            &tenant(),
            "nope",
            REAUTH,
            None,
        )
        .expect_err("unknown slot");
    assert_eq!(*error.kind(), ErrorKind::Permanent);
    drop(
        acquire::<ResidentRow>(&manager)
            .await
            .expect("a rejected suspension changes nothing"),
    );

    manager
        .register(RegistrationSpec {
            resource: Unbound,
            config: Config { version: 1 },
            scope: ScopeLevel::Global,
            slot_identity: SlotIdentity::Unbound,
            topology: Resident::new(ResidentConfig::default()),
            recovery_gate: None,
            rate_limit: None,
        })
        .expect("register");
    let error = manager
        .suspend_credential_row(
            &crate::key_of::<Unbound>(),
            &ScopeLevel::Global,
            &SlotIdentity::Unbound,
            "db",
            REAUTH,
            None,
        )
        .expect_err("a slot-less row has no slot to suspend");
    assert_eq!(*error.kind(), ErrorKind::Permanent);
    drop(
        manager
            .acquire::<Unbound>(&context(), &AcquireOptions::default())
            .await
            .expect("a slot-less row keeps serving"),
    );
}

#[tokio::test]
async fn an_observation_older_than_the_installed_material_is_ignored() {
    let manager = Manager::new();
    resident(&manager);
    drop(acquire::<ResidentRow>(&manager).await.expect("warm"));
    assert!(matches!(
        install_material(&manager, 5).await,
        super::EpochRefreshOutcome::Applied(_)
    ));
    let stale = manager
        .suspend_credential_row(
            &crate::key_of::<ResidentRow>(),
            &ScopeLevel::Global,
            &tenant(),
            "db",
            REAUTH,
            Some(CredentialObservedAt::new(4)),
        )
        .expect("suspend");
    assert_eq!(stale, CredentialSuspendOutcome::StaleObservation);
    drop(
        acquire::<ResidentRow>(&manager)
            .await
            .expect("a stale denial changes nothing"),
    );
    let current = manager
        .suspend_credential_row(
            &crate::key_of::<ResidentRow>(),
            &ScopeLevel::Global,
            &tenant(),
            "db",
            REAUTH,
            Some(CredentialObservedAt::new(5)),
        )
        .expect("suspend");
    assert_eq!(current, CredentialSuspendOutcome::Suspended);
}

// ---------------------------------------------------------------------------
// Credential installs and suspension.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_install_with_a_current_ticket_reopens_the_row() {
    let manager = Manager::new();
    resident(&manager);
    let old = acquire::<ResidentRow>(&manager).await.expect("warm");
    suspend::<ResidentRow>(&manager, REAUTH);
    let ticket = ticket::<ResidentRow>(&manager);
    assert!(matches!(
        install_resolved::<ResidentRow>(&manager, 2, Some(ticket)).await,
        super::EpochRefreshOutcome::Applied(_)
    ));
    assert!(!is_suspended::<ResidentRow>(&manager));
    let new = acquire::<ResidentRow>(&manager)
        .await
        .expect("the install proved the credential usable");
    assert!(!new.is_closing());
    assert!(old.is_closing(), "the pre-suspension lease stays closed");
}

#[tokio::test]
async fn an_install_with_a_superseded_ticket_installs_but_stays_suspended() {
    let manager = Manager::new();
    resident(&manager);
    drop(acquire::<ResidentRow>(&manager).await.expect("warm"));
    let ticket = ticket::<ResidentRow>(&manager);
    suspend::<ResidentRow>(&manager, REAUTH);
    assert!(matches!(
        install_resolved::<ResidentRow>(&manager, 2, Some(ticket)).await,
        super::EpochRefreshOutcome::Applied(_)
    ));
    assert!(
        is_suspended::<ResidentRow>(&manager),
        "a denial recorded after the ticket wins"
    );
    assert_credential_unavailable(
        &acquire::<ResidentRow>(&manager).await.expect_err("refused"),
        REAUTH,
    );
}

#[tokio::test]
async fn an_install_into_one_slot_leaves_another_slots_suspension() {
    let manager = Manager::new();
    register(
        &manager,
        TwoSlotRow::new(),
        Resident::new(ResidentConfig::default()),
    );
    drop(acquire::<TwoSlotRow>(&manager).await.expect("warm"));
    manager
        .suspend_credential_row(
            &crate::key_of::<TwoSlotRow>(),
            &ScopeLevel::Global,
            &tenant(),
            "cache",
            BLOCKED,
            None,
        )
        .expect("suspend cache");
    let ticket = ticket::<TwoSlotRow>(&manager);
    assert!(matches!(
        install_resolved::<TwoSlotRow>(&manager, 2, Some(ticket)).await,
        super::EpochRefreshOutcome::Applied(_)
    ));
    let suspension = manager
        .get_row(
            &crate::key_of::<TwoSlotRow>(),
            &ScopeLevel::Global,
            &tenant(),
        )
        .expect("row")
        .credential_suspension()
        .expect("cache still denies use");
    assert_eq!(suspension.reason_for("cache"), Some(BLOCKED));
    assert_eq!(suspension.reason_for("db"), None);
}

#[tokio::test]
async fn a_stale_install_at_the_installed_material_reopens_the_row() {
    let manager = Manager::new();
    resident(&manager);
    drop(acquire::<ResidentRow>(&manager).await.expect("warm"));
    assert!(matches!(
        install_resolved::<ResidentRow>(&manager, 3, None).await,
        super::EpochRefreshOutcome::Applied(_)
    ));
    suspend::<ResidentRow>(&manager, BLOCKED);

    let older = ticket::<ResidentRow>(&manager);
    assert!(matches!(
        install_resolved::<ResidentRow>(&manager, 2, Some(older)).await,
        super::EpochRefreshOutcome::Stale { .. }
    ));
    assert!(
        is_suspended::<ResidentRow>(&manager),
        "an older material proves nothing about the installed one"
    );

    let same = ticket::<ResidentRow>(&manager);
    assert!(matches!(
        install_resolved::<ResidentRow>(&manager, 3, Some(same)).await,
        super::EpochRefreshOutcome::Stale { .. }
    ));
    assert!(!is_suspended::<ResidentRow>(&manager));
    drop(acquire::<ResidentRow>(&manager).await.expect("reopened"));
}

#[tokio::test]
async fn the_public_install_never_reopens() {
    let manager = Manager::new();
    resident(&manager);
    drop(acquire::<ResidentRow>(&manager).await.expect("warm"));
    suspend::<ResidentRow>(&manager, REAUTH);
    assert!(matches!(
        install_material(&manager, 2).await,
        super::EpochRefreshOutcome::Applied(_)
    ));
    assert!(is_suspended::<ResidentRow>(&manager));
}

// ---------------------------------------------------------------------------
// Use revisions: missed intervals, witnessed floors, stale reads.
// ---------------------------------------------------------------------------

fn current_seq<R: Provider>(manager: &Manager) -> u64 {
    row::<R>(manager)
        .admission
        .current()
        .expect("the row admits")
        .seq()
}

fn assert_no_credential_event(events: &mut crate::Subscriber<ResourceEvent>) {
    while let Some(event) = events.try_recv() {
        assert!(
            !matches!(
                event,
                ResourceEvent::CredentialSuspended { .. }
                    | ResourceEvent::CredentialReopened { .. }
            ),
            "a readmission publishes no credential event: {event:?}"
        );
    }
}

#[tokio::test]
async fn a_missed_denial_interval_readmits_a_resident_row_without_closing_or_rebuilding() {
    let manager = Manager::new();
    let resource = resident(&manager);
    seed::<ResidentRow>(&manager, material_at(1, 5)).await;
    let held = acquire::<ResidentRow>(&manager).await.expect("acquire");
    let before = current_seq::<ResidentRow>(&manager);
    let mut events = manager.subscribe_events();

    // Use was closed and reopened (revision 5 to 7) while nothing observed it.
    let ticket = ticket::<ResidentRow>(&manager);
    assert_eq!(
        reopen_at::<ResidentRow>(&manager, ticket, at(1, 7)),
        CredentialReopenOutcome::Readmitted
    );
    assert_eq!(current_seq::<ResidentRow>(&manager), before + 1);
    assert!(!held.is_closing(), "only an observed block closes a lease");
    assert_eq!(
        manager
            .credential_gate_ticket(
                &crate::key_of::<ResidentRow>(),
                &ScopeLevel::Global,
                &tenant()
            )
            .expect("ticket"),
        ticket,
        "readmission is not a suspension"
    );
    let fresh = acquire::<ResidentRow>(&manager).await.expect("acquire");
    assert_eq!(fresh.admission().seq(), before + 1);
    assert_eq!(resource.probe.creates(), 1, "the master is reused");
    assert_no_credential_event(&mut events);

    // Seen once, the revision readmits nothing more; an older one is stale.
    assert_eq!(
        reopen_at::<ResidentRow>(&manager, ticket, at(1, 7)),
        CredentialReopenOutcome::NotSuspended
    );
    assert_eq!(
        reopen_at::<ResidentRow>(&manager, ticket, at(1, 6)),
        CredentialReopenOutcome::StaleObservation
    );
    assert_eq!(current_seq::<ResidentRow>(&manager), before + 1);
}

#[tokio::test(start_paused = true)]
async fn a_missed_denial_interval_readmits_a_pool_and_reuses_its_idle_entry() {
    let manager = Manager::new();
    let resource = pooled(&manager);
    seed::<PooledRow>(&manager, material_at(1, 5)).await;
    let held = acquire::<PooledRow>(&manager).await.expect("acquire");
    let returned = acquire::<PooledRow>(&manager).await.expect("acquire");
    assert_eq!(
        returned.release().await.expect("release"),
        crate::ReleaseOutcome::Completed
    );
    assert_eq!(resource.probe.creates(), 2);

    assert_eq!(
        reopen_at::<PooledRow>(&manager, ticket::<PooledRow>(&manager), at(1, 6)),
        CredentialReopenOutcome::Readmitted
    );
    let reused = acquire::<PooledRow>(&manager).await.expect("acquire");
    assert_eq!(resource.probe.creates(), 2, "the idle entry is reused");
    assert!(reused.admission().seq() > held.admission().seq());
    assert!(!held.is_closing());
    assert!(!reused.is_closing());
}

#[tokio::test]
async fn a_reauth_read_at_a_revision_ignores_available_at_that_revision() {
    let manager = Manager::new();
    resident(&manager);
    seed::<ResidentRow>(&manager, material_at(1, 5)).await;
    let held = acquire::<ResidentRow>(&manager).await.expect("acquire");
    // The reauthentication flag was written at revision 6.
    assert_eq!(
        suspend_at::<ResidentRow>(&manager, REAUTH, at(1, 6)),
        CredentialSuspendOutcome::Suspended
    );
    assert!(held.is_closing());
    let ticket = ticket::<ResidentRow>(&manager);
    // An `Available` read at revision 6 predates the flag's clearing.
    assert_eq!(
        reopen_at::<ResidentRow>(&manager, ticket, at(1, 6)),
        CredentialReopenOutcome::StaleObservation
    );
    assert!(is_suspended::<ResidentRow>(&manager));
    assert_eq!(
        manager
            .credential_gate_ticket(
                &crate::key_of::<ResidentRow>(),
                &ScopeLevel::Global,
                &tenant()
            )
            .expect("ticket"),
        ticket,
        "a refusal mutates nothing"
    );
    assert_eq!(
        reopen_at::<ResidentRow>(&manager, ticket, at(1, 7)),
        CredentialReopenOutcome::Reopened
    );
    drop(acquire::<ResidentRow>(&manager).await.expect("reopened"));
}

#[tokio::test]
async fn an_operation_block_without_a_revision_reopens_at_the_admitted_revision() {
    let manager = Manager::new();
    resident(&manager);
    seed::<ResidentRow>(&manager, material_at(1, 5)).await;
    // A revoke in flight carries no revision.
    assert_eq!(
        suspend_at::<ResidentRow>(&manager, BLOCKED, CredentialObservedAt::new(1)),
        CredentialSuspendOutcome::Suspended
    );
    let ticket = ticket::<ResidentRow>(&manager);
    assert_eq!(
        reopen_at::<ResidentRow>(&manager, ticket, at(1, 4)),
        CredentialReopenOutcome::StaleObservation
    );
    assert_eq!(
        reopen_at::<ResidentRow>(&manager, ticket, at(1, 5)),
        CredentialReopenOutcome::Reopened
    );
}

#[tokio::test]
async fn a_late_reauth_read_older_than_the_admitted_revision_is_ignored() {
    let manager = Manager::new();
    resident(&manager);
    seed::<ResidentRow>(&manager, material_at(1, 5)).await;
    assert_eq!(
        reopen_at::<ResidentRow>(&manager, ticket::<ResidentRow>(&manager), at(1, 7)),
        CredentialReopenOutcome::Readmitted
    );
    let held = acquire::<ResidentRow>(&manager).await.expect("acquire");
    assert_eq!(
        suspend_at::<ResidentRow>(&manager, REAUTH, at(1, 6)),
        CredentialSuspendOutcome::StaleObservation
    );
    assert!(!is_suspended::<ResidentRow>(&manager));
    assert!(!held.is_closing());
}

#[tokio::test]
async fn a_stale_install_at_the_installed_material_does_not_clear_a_witnessed_floor() {
    let manager = Manager::new();
    resident(&manager);
    seed::<ResidentRow>(&manager, material_at(1, 5)).await;
    suspend_at::<ResidentRow>(&manager, REAUTH, at(1, 6));
    let ticket = ticket::<ResidentRow>(&manager);
    for revision in [5, 6] {
        let outcome =
            install_guard_resolved::<ResidentRow>(&manager, material_at(1, revision), Some(ticket))
                .await;
        assert!(
            !matches!(outcome, super::EpochRefreshOutcome::Applied(_)),
            "the installed material is kept: {outcome:?}"
        );
        assert!(
            is_suspended::<ResidentRow>(&manager),
            "a projection at revision {revision} proves nothing past the denial"
        );
    }
    let _ = install_guard_resolved::<ResidentRow>(&manager, material_at(1, 7), Some(ticket)).await;
    assert!(!is_suspended::<ResidentRow>(&manager));
}

#[tokio::test]
async fn a_newer_material_install_clears_a_witnessed_floor() {
    let manager = Manager::new();
    resident(&manager);
    seed::<ResidentRow>(&manager, material_at(1, 5)).await;
    suspend_at::<ResidentRow>(&manager, REAUTH, at(1, 9));
    let ticket = ticket::<ResidentRow>(&manager);
    assert!(matches!(
        install_guard_resolved::<ResidentRow>(&manager, material_at(2, 1), Some(ticket)).await,
        super::EpochRefreshOutcome::Applied(_)
    ));
    assert!(!is_suspended::<ResidentRow>(&manager));
    drop(acquire::<ResidentRow>(&manager).await.expect("reopened"));
}

#[tokio::test]
async fn an_install_with_a_ticket_publishes_exactly_once() {
    let manager = Manager::new();
    resident(&manager);
    seed::<ResidentRow>(&manager, material_at(1, 5)).await;
    let before = current_seq::<ResidentRow>(&manager);
    let ticket = ticket::<ResidentRow>(&manager);
    assert!(matches!(
        install_guard_resolved::<ResidentRow>(&manager, material_at(2, 6), Some(ticket)).await,
        super::EpochRefreshOutcome::Applied(_)
    ));
    assert_eq!(
        current_seq::<ResidentRow>(&manager),
        before + 1,
        "the install publishes; its own revision readmits nothing more"
    );
}

#[tokio::test]
async fn a_stale_install_at_a_newer_revision_readmits_without_closing() {
    let manager = Manager::new();
    resident(&manager);
    seed::<ResidentRow>(&manager, material_at(1, 5)).await;
    let held = acquire::<ResidentRow>(&manager).await.expect("acquire");
    let before = current_seq::<ResidentRow>(&manager);
    let ticket = ticket::<ResidentRow>(&manager);
    let _ = install_guard_resolved::<ResidentRow>(&manager, material_at(1, 6), Some(ticket)).await;
    assert_eq!(current_seq::<ResidentRow>(&manager), before + 1);
    assert!(!held.is_closing());
    // Without a ticket (the public install) the gate is left alone.
    let _ = install_public::<ResidentRow>(&manager, material_at(1, 8)).await;
    assert_eq!(current_seq::<ResidentRow>(&manager), before + 1);
}

#[tokio::test]
async fn a_readmit_on_a_tainted_row_is_tainted() {
    let manager = Manager::new();
    resident(&manager);
    seed::<ResidentRow>(&manager, material_at(1, 5)).await;
    let ticket = ticket::<ResidentRow>(&manager);
    let _tainted = manager
        .taint_slot_for_identity(
            &crate::key_of::<ResidentRow>(),
            ScopeLevel::Global,
            "db",
            &tenant(),
        )
        .expect("taint");
    assert_eq!(
        reopen_at::<ResidentRow>(&manager, ticket, at(1, 6)),
        CredentialReopenOutcome::Tainted
    );
}

// ---------------------------------------------------------------------------
// Installing a refreshed credential into a registered row in place.
// ---------------------------------------------------------------------------

/// Installs `guard` as the activation of a stored row does.
fn install_in_place<R: Provider>(
    manager: &Manager,
    ticket: CredentialGateTicket,
    guard: ErasedCredentialGuard,
) -> Result<SlotUpdate, Error> {
    manager.install_credential_row(
        &crate::key_of::<R>(),
        &ScopeLevel::Global,
        &tenant(),
        "db",
        ticket,
        guard,
    )
}

fn installed<R: Provider>(manager: &Manager) -> Option<CredentialObservedAt> {
    manager
        .get_row(&crate::key_of::<R>(), &ScopeLevel::Global, &tenant())
        .expect("row")
        .installed_credential("db")
}

#[tokio::test]
async fn an_install_in_place_keeps_the_row_and_its_leases() {
    let manager = Manager::new();
    resident(&manager);
    assert_eq!(installed::<ResidentRow>(&manager), None, "nothing is bound");
    seed::<ResidentRow>(&manager, material_at(1, 5)).await;
    let registered = row::<ResidentRow>(&manager);
    let held = acquire::<ResidentRow>(&manager).await.expect("acquire");

    let ticket = ticket::<ResidentRow>(&manager);
    let update = install_in_place::<ResidentRow>(&manager, ticket, material_at(2, 6));
    assert_eq!(update.expect("install"), SlotUpdate::Installed);
    assert_eq!(installed::<ResidentRow>(&manager), Some(at(2, 6)));
    assert!(Arc::ptr_eq(&registered, &row::<ResidentRow>(&manager)));
    assert!(!held.is_closing(), "a refresh ends no admitted work");
    drop(
        acquire::<ResidentRow>(&manager)
            .await
            .expect("new work is admitted"),
    );

    // Whoever comes second, or late, changes nothing.
    for late in [2, 1] {
        let update = install_in_place::<ResidentRow>(&manager, ticket, material(late));
        assert_eq!(
            update.expect("install"),
            SlotUpdate::Stale {
                current_material_epoch: 2
            }
        );
    }
    assert_eq!(installed::<ResidentRow>(&manager), Some(at(2, 6)));
}

/// Also with the material the row held already: the caller must not take the
/// row for one that serves.
#[tokio::test]
async fn an_install_in_place_into_a_revoked_row_is_an_error() {
    let manager = Manager::new();
    resident(&manager);
    seed::<ResidentRow>(&manager, material(1)).await;
    let ticket = ticket::<ResidentRow>(&manager);
    let _tainted = manager
        .taint_slot_for_identity(
            &crate::key_of::<ResidentRow>(),
            ScopeLevel::Global,
            "db",
            &tenant(),
        )
        .expect("taint");
    for epoch in [1, 2] {
        let error = install_in_place::<ResidentRow>(&manager, ticket, material(epoch))
            .expect_err("a revoked row takes no material");
        assert_eq!(error.kind(), &ErrorKind::Revoked, "{error:?}");
    }
}

#[tokio::test]
async fn an_install_in_place_reopens_only_what_its_ticket_saw() {
    let manager = Manager::new();
    resident(&manager);
    seed::<ResidentRow>(&manager, material(1)).await;
    suspend::<ResidentRow>(&manager, REAUTH);
    let current = ticket::<ResidentRow>(&manager);
    let _ = install_in_place::<ResidentRow>(&manager, current, material(2)).expect("install");
    assert!(!is_suspended::<ResidentRow>(&manager));

    let superseded = ticket::<ResidentRow>(&manager);
    suspend::<ResidentRow>(&manager, BLOCKED);
    let _ = install_in_place::<ResidentRow>(&manager, superseded, material(3)).expect("install");
    assert!(
        is_suspended::<ResidentRow>(&manager),
        "a denial recorded after the ticket stands"
    );
}

#[tokio::test]
async fn a_row_that_takes_no_material_says_so() {
    let manager = Manager::new();
    let elsewhere = {
        let other = Manager::new();
        resident(&other);
        ticket::<ResidentRow>(&other)
    };
    let missing =
        install_in_place::<ResidentRow>(&manager, elsewhere, material(1)).expect_err("no such row");
    assert_eq!(missing.kind(), &ErrorKind::NotFound);

    resident(&manager);
    seed::<ResidentRow>(&manager, material(1)).await;
    let ticket = ticket::<ResidentRow>(&manager);
    let _tainted = manager
        .taint_slot_for_identity(
            &crate::key_of::<ResidentRow>(),
            ScopeLevel::Global,
            "db",
            &tenant(),
        )
        .expect("taint");
    install_in_place::<ResidentRow>(&manager, ticket, material(2))
        .expect_err("a revoked row takes no material");
    assert_eq!(installed::<ResidentRow>(&manager), Some(at(1, 1)));
}

/// The hook only spares an instance its replacement; the material counts.
#[tokio::test]
async fn material_is_in_even_when_the_queue_refuses_the_refresh_hook() {
    let manager = Manager::new();
    resident(&manager);
    seed::<ResidentRow>(&manager, material(1)).await;
    let ticket = ticket::<ResidentRow>(&manager);
    row::<ResidentRow>(&manager).release_queue.close();

    let update = install_in_place::<ResidentRow>(&manager, ticket, material(2));
    assert_eq!(update.expect("install"), SlotUpdate::Installed);
    assert_eq!(
        installed::<ResidentRow>(&manager).map(CredentialObservedAt::material_epoch),
        Some(2)
    );
}
