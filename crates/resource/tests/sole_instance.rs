//! A custom topology that declares `single_instance` gets the rule from the
//! framework: it shares nothing across registrations and has a background
//! sweep, and still never has two instances open.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use nebula_core::{ScopeLevel, scope::Scope};
use nebula_resource::{
    AcquireOptions, CheckCost, Error, ErrorKind, MaintenanceSchedule, Manager, Metadata, Provider,
    RegistrationSpec, ResourceConfig, ResourceContext, ResourceGuard, SlotIdentity, TeardownCx,
    topology::{CreatedEntry, RetainedStore, StoreView, Ticket, Topology, Unavailable},
};
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

#[derive(Clone, nebula_schema::Schema, serde::Deserialize)]
struct DeskCfg;

impl ResourceConfig for DeskCfg {
    fn fingerprint(&self) -> u64 {
        0
    }
}

/// A device that accepts one session. Opening a second one fails.
#[derive(Clone, Default)]
struct Desk {
    open: Arc<AtomicBool>,
    opened: Arc<AtomicU64>,
    /// While set, a check waits for `check_gate` and then answers.
    slow_check: Arc<AtomicBool>,
    checking: Arc<Notify>,
    check_gate: Arc<Notify>,
    is_broken: Arc<AtomicBool>,
    /// While set, a close waits for `close_gate`.
    slow_close: Arc<AtomicBool>,
    closing: Arc<Notify>,
    close_gate: Arc<Notify>,
}

impl nebula_resource::Component for Desk {
    type Kind = nebula_resource::kind::Resource;
    type Config = DeskCfg;

    const KEY: &'static str = "sole.desk";

    fn metadata() -> Metadata {
        Metadata::new(nebula_resource::metadata_name!("sole.desk"), "")
    }
}

#[async_trait::async_trait]
impl Provider for Desk {
    type Instance = u64;
    type Topology = OneDesk;

    async fn create(&self, _config: &DeskCfg, _ctx: &ResourceContext) -> Result<u64, Error> {
        if self.open.swap(true, Ordering::SeqCst) {
            return Err(Error::permanent("the desk already has a session"));
        }
        Ok(self.opened.fetch_add(1, Ordering::SeqCst))
    }

    async fn check(&self, _instance: &u64) -> Result<(), Error> {
        self.checking.notify_one();
        if self.slow_check.load(Ordering::SeqCst) {
            self.check_gate.notified().await;
        }
        if self.is_broken.load(Ordering::SeqCst) {
            return Err(Error::transient("no answer"));
        }
        Ok(())
    }

    fn check_cost(&self) -> CheckCost {
        CheckCost::Cheap
    }

    async fn destroy(&self, _instance: u64, _cx: TeardownCx) -> Result<(), Error> {
        self.closing.notify_one();
        if self.slow_close.load(Ordering::SeqCst) {
            self.close_gate.notified().await;
        }
        self.open.store(false, Ordering::SeqCst);
        Ok(())
    }
}

nebula_resource::no_credential_slots!(Desk);

/// Its semaphore is its own: a replacement does not inherit it.
struct OneDesk {
    seat: Arc<Semaphore>,
    sweep: bool,
}

impl OneDesk {
    fn new(sweep: bool) -> Self {
        Self {
            seat: Arc::new(Semaphore::new(1)),
            sweep,
        }
    }
}

impl Topology<Desk> for OneDesk {
    type Entry = u64;

    fn try_reserve(&self, _store: StoreView<'_, u64>) -> Result<Ticket, Unavailable> {
        Arc::clone(&self.seat)
            .try_acquire_owned()
            .map(Ticket::permit)
            .map_err(|_| Unavailable::Saturated { retry_after: None })
    }

    async fn create_entry(
        &self,
        resource: &Desk,
        config: &DeskCfg,
        ctx: &ResourceContext,
        _retained: &RetainedStore<u64>,
    ) -> Result<CreatedEntry<u64>, Error> {
        resource.create(config, ctx).await.map(CreatedEntry::new)
    }

    fn entry_instance<'s>(&self, entry: &'s u64) -> &'s u64 {
        entry
    }

    fn into_owned_instance(&self, entry: u64) -> Option<u64> {
        Some(entry)
    }

    fn pools(&self) -> bool {
        true
    }

    fn single_instance(&self) -> bool {
        true
    }

    fn store_capacity(&self) -> Option<usize> {
        Some(1)
    }

    fn maintenance_schedule(&self) -> Option<MaintenanceSchedule> {
        self.sweep.then_some(MaintenanceSchedule {
            // The sweep, and the health check it makes, runs only on a row
            // that has something to evict.
            idle_timeout: Some(Duration::from_hours(1)),
            max_lifetime: None,
            maintenance_interval: Duration::from_secs(1),
        })
    }
}

fn register(manager: &Manager, desk: &Desk, sweep: bool) {
    manager
        .register(RegistrationSpec {
            resource: desk.clone(),
            config: DeskCfg,
            scope: ScopeLevel::Global,
            slot_identity: SlotIdentity::Unbound,
            topology: OneDesk::new(sweep),
            recovery_gate: None,
            rate_limit: None,
        })
        .expect("register the desk");
}

async fn acquire(manager: &Manager, limit: Duration) -> Result<ResourceGuard<Desk>, Error> {
    let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
    let options = AcquireOptions::default().with_deadline(std::time::Instant::now() + limit);
    manager.acquire::<Desk>(&ctx, &options).await
}

/// Leaves session 0 idle in the row.
async fn open_desk(manager: &Manager) {
    let lease = acquire(manager, Duration::from_secs(5))
        .await
        .expect("open");
    assert_eq!(*lease, 0);
    let _released = lease.release().await.expect("release");
}

async fn assert_occupied(manager: &Manager) {
    let refused = acquire(manager, Duration::from_millis(50)).await;
    assert_eq!(
        *refused
            .map(drop)
            .expect_err("the desk is still occupied")
            .kind(),
        ErrorKind::Backpressure
    );
}

#[tokio::test]
async fn a_replacement_waits_although_the_topology_shares_no_permit() {
    let manager = Manager::new();
    let desk = Desk::default();
    register(&manager, &desk, false);
    open_desk(&manager).await;
    desk.slow_close.store(true, Ordering::SeqCst);

    register(&manager, &desk, false);
    assert_occupied(&manager).await;
    desk.slow_close.store(false, Ordering::SeqCst);
    desk.close_gate.notify_one();
    let lease = acquire(&manager, Duration::from_secs(5))
        .await
        .expect("the desk is free");
    assert_eq!(*lease, 1);
}

/// A leased session of the displaced row counts too.
#[tokio::test]
async fn a_replacement_waits_for_a_leased_session() {
    let manager = Manager::new();
    let desk = Desk::default();
    register(&manager, &desk, false);
    let held = acquire(&manager, Duration::from_secs(5))
        .await
        .expect("open");

    register(&manager, &desk, false);
    assert_occupied(&manager).await;
    let _released = held.release().await.expect("release");
    let lease = acquire(&manager, Duration::from_secs(5))
        .await
        .expect("the desk is free");
    assert_eq!(*lease, 1);
}

/// The health probe takes the session out of the idle store. An acquire that
/// comes meanwhile gets that session back, not a second one.
#[tokio::test]
async fn an_acquire_during_a_health_check_gets_the_checked_session() {
    let manager = Arc::new(Manager::new());
    let desk = Desk::default();
    register(&manager, &desk, true);
    desk.slow_check.store(true, Ordering::SeqCst);
    open_desk(&manager).await;
    desk.checking.notified().await;

    let waiting = {
        let manager = Arc::clone(&manager);
        tokio::spawn(async move { acquire(&manager, Duration::from_secs(10)).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiting.is_finished(), "the desk is occupied by the check");
    desk.slow_check.store(false, Ordering::SeqCst);
    desk.check_gate.notify_one();
    let lease = waiting.await.expect("task").expect("the checked session");
    assert_eq!(*lease, 0);
    assert_eq!(desk.opened.load(Ordering::SeqCst), 1);
}

/// The sweep closes a session that fails its check in the background.
#[tokio::test]
async fn an_acquire_waits_for_a_session_the_sweep_evicted() {
    let manager = Manager::new();
    let desk = Desk::default();
    register(&manager, &desk, true);
    desk.is_broken.store(true, Ordering::SeqCst);
    desk.slow_close.store(true, Ordering::SeqCst);
    open_desk(&manager).await;
    desk.closing.notified().await;

    assert_occupied(&manager).await;
    desk.slow_close.store(false, Ordering::SeqCst);
    desk.close_gate.notify_one();
    let lease = acquire(&manager, Duration::from_secs(5))
        .await
        .expect("the desk is free");
    assert_eq!(*lease, 1);
}
