use std::{
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::Duration,
};

use nebula_core::ExecutionId;

use super::*;
use crate::{
    Metadata, context::ResourceContext, resource::ResourceConfig,
    topology::resident::ResidentProvider,
};

#[derive(Clone)]
struct MockResident {
    alive: Arc<AtomicBool>,
    create_count: Arc<AtomicU32>,
}

impl MockResident {
    fn new() -> Self {
        Self {
            alive: Arc::new(AtomicBool::new(true)),
            create_count: Arc::new(AtomicU32::new(0)),
        }
    }
}

impl ResourceConfig for bool {
    fn validate(&self) -> Result<(), Error> {
        Ok(())
    }

    fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.hash(&mut h);
        h.finish()
    }
}

impl crate::Component for MockResident {
    type Kind = crate::kind::Resource;
    type Config = bool;

    const KEY: &'static str = "mock-resident";

    fn metadata() -> Metadata {
        Metadata::new(crate::metadata_name!("mock-resident"), "")
    }
}

#[async_trait::async_trait]
impl Provider for MockResident {
    type Instance = u32;
    type Topology = Resident<Self>;

    async fn create(&self, _config: &bool, _ctx: &ResourceContext) -> Result<u32, Error> {
        let count = self.create_count.fetch_add(1, Ordering::Relaxed);
        tokio::task::yield_now().await;
        Ok(count + 100)
    }

    async fn destroy(&self, _runtime: u32, _cx: crate::TeardownCx) -> Result<(), Error> {
        Ok(())
    }
}

crate::no_credential_slots!(MockResident);

impl ResidentProvider for MockResident {
    fn is_alive_sync(&self, _runtime: &u32) -> bool {
        self.alive.load(Ordering::Relaxed)
    }
}

fn test_ctx() -> ResourceContext {
    use nebula_core::scope::Scope;
    use tokio_util::sync::CancellationToken;
    let scope = Scope {
        execution_id: Some(ExecutionId::new()),
        ..Default::default()
    };
    ResourceContext::minimal(scope, CancellationToken::new())
}

#[tokio::test]
async fn create_entry_creates_on_first_call() {
    let resource = MockResident::new();
    let rt = Resident::<MockResident>::new(Config::default());
    let ctx = test_ctx();
    let retained = Arc::new(crate::RetainedStore::for_test());

    let inst = rt
        .clone_or_create(&resource, &true, &ctx, &retained)
        .await
        .expect("first create");
    assert_eq!(**inst.entry(), 100);
    assert_eq!(resource.create_count.load(Ordering::Relaxed), 1);
    assert!(rt.is_initialized().await);
}

#[tokio::test]
async fn create_entry_reuses_existing_instance() {
    let resource = MockResident::new();
    let rt = Resident::<MockResident>::new(Config::default());
    let ctx = test_ctx();
    let retained = Arc::new(crate::RetainedStore::for_test());

    let a = rt
        .clone_or_create(&resource, &true, &ctx, &retained)
        .await
        .unwrap();
    let b = rt
        .clone_or_create(&resource, &true, &ctx, &retained)
        .await
        .unwrap();
    assert!(
        Arc::ptr_eq(a.entry(), b.entry()),
        "both entries own the same retained master"
    );
    assert_eq!(
        resource.create_count.load(Ordering::Relaxed),
        1,
        "the second clone reuses the master — only one create"
    );
}

#[tokio::test]
async fn concurrent_create_entry_creates_only_once() {
    let resource = MockResident::new();
    let rt = Arc::new(Resident::<MockResident>::new(Config::default()));
    let ctx = Arc::new(test_ctx());
    let retained = Arc::new(crate::RetainedStore::for_test());

    let mut handles = Vec::new();
    for _ in 0..10 {
        let r = resource.clone();
        let runtime = Arc::clone(&rt);
        let c = Arc::clone(&ctx);
        let retained = Arc::clone(&retained);
        handles.push(tokio::spawn(async move {
            runtime
                .clone_or_create(&r, &true, c.as_ref(), &retained)
                .await
                .unwrap()
        }));
    }
    for h in handles {
        let _ = h.await.unwrap();
    }
    assert_eq!(
        resource.create_count.load(Ordering::Relaxed),
        1,
        "concurrent clone-or-create on an empty cell creates exactly once"
    );
}

#[tokio::test]
async fn recreates_when_not_alive_and_configured() {
    let resource = MockResident::new();
    let config = Config {
        recreate_on_failure: true,
        ..Default::default()
    };
    let rt = Resident::<MockResident>::new(config);
    let ctx = test_ctx();
    let retained = Arc::new(crate::RetainedStore::for_test());

    let a = rt
        .clone_or_create(&resource, &true, &ctx, &retained)
        .await
        .unwrap();
    assert_eq!(**a.entry(), 100);
    resource.alive.store(false, Ordering::Relaxed);
    let b = rt
        .clone_or_create(&resource, &true, &ctx, &retained)
        .await
        .unwrap();
    assert_eq!(
        **b.entry(),
        101,
        "a fresh master was built after liveness failed"
    );
    assert_eq!(resource.create_count.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn fails_when_not_alive_and_no_recreate() {
    let resource = MockResident::new();
    let config = Config {
        recreate_on_failure: false,
        ..Default::default()
    };
    let rt = Resident::<MockResident>::new(config);
    let ctx = test_ctx();
    let retained = Arc::new(crate::RetainedStore::for_test());

    let _a = rt
        .clone_or_create(&resource, &true, &ctx, &retained)
        .await
        .unwrap();
    resource.alive.store(false, Ordering::Relaxed);
    assert!(
        rt.clone_or_create(&resource, &true, &ctx, &retained)
            .await
            .is_err(),
        "a dead master with recreate disabled must fail"
    );
}

#[tokio::test]
async fn topology_does_not_pool() {
    let rt = Resident::<MockResident>::new(Config::default());
    assert!(
        !Topology::<MockResident>::pools(&rt),
        "resident does not pool — released clones are dropped"
    );
    assert_eq!(Topology::<MockResident>::tag(&rt), TopologyTag::Resident);
}

// A resource whose `create()` never returns — for timeout tests.
#[derive(Clone)]
struct HangingResident;

impl crate::Component for HangingResident {
    type Kind = crate::kind::Resource;
    type Config = bool;

    const KEY: &'static str = "hanging-resident";

    fn metadata() -> Metadata {
        Metadata::new(crate::metadata_name!("hanging-resident"), "")
    }
}

#[async_trait::async_trait]
impl Provider for HangingResident {
    type Instance = u32;
    type Topology = Resident<Self>;

    async fn create(&self, _config: &bool, _ctx: &ResourceContext) -> Result<u32, Error> {
        tokio::time::sleep(Duration::from_hours(1)).await;
        Ok(0)
    }

    async fn destroy(&self, _runtime: u32, _cx: crate::TeardownCx) -> Result<(), Error> {
        Ok(())
    }
}

crate::no_credential_slots!(HangingResident);

impl ResidentProvider for HangingResident {}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_timeout_does_not_deadlock() {
    let resource = HangingResident;
    let config = Config {
        create_timeout: Duration::from_millis(50),
        ..Default::default()
    };
    let rt = Arc::new(Resident::<HangingResident>::new(config));
    let ctx = Arc::new(test_ctx());
    let retained = Arc::new(crate::RetainedStore::for_test());

    assert!(
        rt.clone_or_create(&resource, &true, ctx.as_ref(), &retained)
            .await
            .is_err(),
        "first create should time out"
    );
    assert!(
        rt.clone_or_create(&resource, &true, ctx.as_ref(), &retained)
            .await
            .is_err(),
        "second create should time out (lock released)"
    );
}

// ---------------------------------------------------------------------
// `built_epoch` sampled AFTER `create()` reads the slot (not before).
// ---------------------------------------------------------------------

use std::sync::Arc as StdArc;

use tokio::sync::Notify;

use crate::slot::SlotCell;

#[derive(Default)]
struct FakeCred(u32);

impl zeroize::Zeroize for FakeCred {
    fn zeroize(&mut self) {
        self.0 = 0;
    }
}

#[derive(Clone)]
struct SlotReadResident {
    slot: StdArc<SlotCell<FakeCred>>,
    entered_before_read: StdArc<Notify>,
    release_read: StdArc<Notify>,
    park_before_read: StdArc<AtomicBool>,
}

impl crate::Component for SlotReadResident {
    type Kind = crate::kind::Resource;
    type Config = bool;

    const KEY: &'static str = "slot-read-resident";

    fn metadata() -> Metadata {
        Metadata::new(crate::metadata_name!("slot-read-resident"), "")
    }
}

#[async_trait::async_trait]
impl Provider for SlotReadResident {
    type Instance = u32;
    type Topology = Resident<Self>;

    async fn create(&self, _config: &bool, _ctx: &ResourceContext) -> Result<u32, Error> {
        self.entered_before_read.notify_one();
        if self.park_before_read.load(Ordering::SeqCst) {
            self.release_read.notified().await;
        }
        let cred = self
            .slot
            .load()
            .map(|g| g.0)
            .ok_or_else(|| Error::permanent("slot unbound at create"))?;
        Ok(cred)
    }

    async fn destroy(&self, _runtime: u32, _cx: crate::TeardownCx) -> Result<(), Error> {
        Ok(())
    }
}

impl crate::resource::HasCredentialSlots for SlotReadResident {
    fn credential_slot_epoch(&self) -> u64 {
        self.slot.generation()
    }

    // `slot` is a real `#[credential]`-shaped field — declaring it
    // (final-review item 4) is the honest signal `#[derive(Resource)]`
    // would emit for a struct with a `#[credential]` field, even though
    // this fixture drives it directly via `clone_or_create` rather than
    // through `Manager::refresh_slot`.
    fn declares_credential_slots() -> bool {
        true
    }

    fn credential_slot_names() -> &'static [&'static str] {
        &["slot"]
    }
}

impl ResidentProvider for SlotReadResident {
    fn is_alive_sync(&self, _runtime: &u32) -> bool {
        true
    }
}

const CRED_OLD: u32 = 7;
const CRED_NEW: u32 = 99;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn built_epoch_records_post_create_slot_epoch_not_presample() {
    let slot: SlotCell<FakeCred> = SlotCell::empty();
    slot.store(StdArc::new(FakeCred(CRED_OLD)));
    let slot = StdArc::new(slot);
    let gen_old = slot.generation();

    let resource = SlotReadResident {
        slot: StdArc::clone(&slot),
        entered_before_read: StdArc::new(Notify::new()),
        release_read: StdArc::new(Notify::new()),
        park_before_read: StdArc::new(AtomicBool::new(true)),
    };
    let rt = Arc::new(Resident::<SlotReadResident>::new(Config::default()));
    let ctx = Arc::new(test_ctx());
    let retained = Arc::new(crate::RetainedStore::for_test());

    let acquire_task = {
        let rt = Arc::clone(&rt);
        let resource = resource.clone();
        let ctx = Arc::clone(&ctx);
        let retained = Arc::clone(&retained);
        tokio::spawn(async move {
            rt.clone_or_create(&resource, &true, ctx.as_ref(), &retained)
                .await
        })
    };

    resource.entered_before_read.notified().await;
    slot.store(StdArc::new(FakeCred(CRED_NEW)));
    let gen_new = slot.generation();
    assert!(
        gen_new > gen_old,
        "store must strictly advance the generation"
    );
    resource.release_read.notify_one();

    let inst = acquire_task
        .await
        .expect("task must not panic")
        .expect("first create must succeed");
    assert_eq!(
        **inst.entry(),
        CRED_NEW,
        "create read the slot after the store"
    );
    assert_eq!(
        rt.built_epoch_for_test().await,
        gen_new,
        "built_epoch must be the epoch the instance actually bound \
         (post-create slot read), not the pre-create sample"
    );
    assert!(
        rt.built_epoch_for_test().await >= slot.generation(),
        "an instance built reading the current slot must not be older \
         than the live slot epoch (no spurious stale reconcile)"
    );
}

/// The create read one of two credentials and nobody can tell which, so the
/// master is asked before a second caller gets it.
#[tokio::test]
async fn a_master_created_while_the_slot_changed_is_not_shared_unasked() {
    let slot: SlotCell<FakeCred> = SlotCell::empty();
    slot.store(StdArc::new(FakeCred(CRED_OLD)));
    let resource = SlotReadResident {
        slot: StdArc::new(slot),
        entered_before_read: StdArc::new(Notify::new()),
        release_read: StdArc::new(Notify::new()),
        park_before_read: StdArc::new(AtomicBool::new(true)),
    };
    let rt = Resident::<SlotReadResident>::new(Config::default());
    let ctx = test_ctx();
    let retained = crate::RetainedStore::for_test();

    let (first, ()) = tokio::join!(
        rt.clone_or_create(&resource, &true, &ctx, &retained),
        async {
            resource.entered_before_read.notified().await;
            resource.slot.store(StdArc::new(FakeCred(CRED_NEW)));
            resource.release_read.notify_one();
        }
    );
    let first = first.expect("create");
    resource.park_before_read.store(false, Ordering::SeqCst);

    // Its hook is the default one, so asking means replacing.
    let second = rt
        .clone_or_create(&resource, &true, &ctx, &retained)
        .await
        .expect("create again");
    assert!(!Arc::ptr_eq(first.entry(), second.entry()));
    let third = rt
        .clone_or_create(&resource, &true, &ctx, &retained)
        .await
        .expect("share");
    assert!(Arc::ptr_eq(second.entry(), third.entry()));
}

#[tokio::test]
async fn built_epoch_matches_slot_epoch_with_no_race() {
    let slot: SlotCell<FakeCred> = SlotCell::empty();
    slot.store(StdArc::new(FakeCred(CRED_OLD)));
    let slot = StdArc::new(slot);

    let resource = SlotReadResident {
        slot: StdArc::clone(&slot),
        entered_before_read: StdArc::new(Notify::new()),
        release_read: StdArc::new(Notify::new()),
        park_before_read: StdArc::new(AtomicBool::new(false)),
    };
    let rt = Resident::<SlotReadResident>::new(Config::default());
    let ctx = test_ctx();
    let retained = Arc::new(crate::RetainedStore::for_test());

    let inst = rt
        .clone_or_create(&resource, &true, &ctx, &retained)
        .await
        .expect("create must succeed");
    assert_eq!(**inst.entry(), CRED_OLD);
    assert!(rt.is_initialized().await);
    assert_eq!(
        rt.built_epoch_for_test().await,
        slot.generation(),
        "with no racing store, built_epoch is exactly the live slot epoch"
    );
}

// ---------------------------------------------------------------------
// The state lock: shared between acquires of a live master, exclusive for
// everything that builds, rotates or closes.
// ---------------------------------------------------------------------

/// Counts the callers inside `is_alive_sync` at once, holding each one there
/// until a second arrives or `MEET_WINDOW` runs out.
#[derive(Default)]
struct Meeting {
    inside: std::sync::Mutex<(usize, usize)>,
    arrived: std::sync::Condvar,
}

/// Long enough for the second acquire to reach the check on a loaded CI
/// machine; only a regression ever waits it out.
const MEET_WINDOW: Duration = Duration::from_secs(5);

impl Meeting {
    fn attend(&self) {
        let mut inside = self
            .inside
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inside.0 += 1;
        inside.1 = inside.1.max(inside.0);
        self.arrived.notify_all();
        let (mut inside, _timed_out) = self
            .arrived
            .wait_timeout_while(inside, MEET_WINDOW, |inside| inside.1 < 2)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inside.0 -= 1;
    }

    fn most_at_once(&self) -> usize {
        self.inside
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .1
    }
}

#[derive(Clone)]
struct MeetingResident {
    /// Where concurrent liveness checks meet; `None` checks without waiting.
    meeting: Option<Arc<Meeting>>,
    /// Parks `on_credential_refresh` until released.
    hook_entered: Arc<Notify>,
    hook_release: Arc<Notify>,
}

impl MeetingResident {
    fn new(meeting: Option<Arc<Meeting>>) -> Self {
        Self {
            meeting,
            hook_entered: Arc::default(),
            hook_release: Arc::default(),
        }
    }
}

impl crate::Component for MeetingResident {
    type Kind = crate::kind::Resource;
    type Config = bool;

    const KEY: &'static str = "meeting-resident";

    fn metadata() -> Metadata {
        Metadata::new(crate::metadata_name!("meeting-resident"), "")
    }
}

#[async_trait::async_trait]
impl Provider for MeetingResident {
    type Instance = u32;
    type Topology = Resident<Self>;

    async fn create(&self, _config: &bool, _ctx: &ResourceContext) -> Result<u32, Error> {
        Ok(1)
    }

    async fn on_credential_refresh(
        &self,
        _slot: &str,
        _instance: &u32,
    ) -> Result<crate::CredentialRefresh, Error> {
        self.hook_entered.notify_one();
        self.hook_release.notified().await;
        Ok(crate::CredentialRefresh::Applied)
    }
}

crate::no_credential_slots!(MeetingResident);

impl ResidentProvider for MeetingResident {
    fn is_alive_sync(&self, _runtime: &u32) -> bool {
        if let Some(meeting) = &self.meeting {
            meeting.attend();
        }
        true
    }
}

/// Two acquires of a live master are inside the liveness check together. An
/// exclusive hold on the hit path admits them one at a time, so each acquire
/// of a busy resident parks behind the previous one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acquires_of_a_live_master_do_not_queue_behind_each_other() {
    let meeting = Arc::new(Meeting::default());
    let resource = MeetingResident::new(Some(Arc::clone(&meeting)));
    let rt = Arc::new(Resident::<MeetingResident>::new(Config::default()));
    let ctx = Arc::new(test_ctx());
    let retained = Arc::new(crate::RetainedStore::for_test());
    // The first acquire builds the master and checks nothing.
    let first = rt
        .clone_or_create(&resource, &true, ctx.as_ref(), &retained)
        .await
        .expect("create the master");

    let acquires: Vec<_> = (0..2)
        .map(|_| {
            let (resource, rt, ctx, retained) = (
                resource.clone(),
                Arc::clone(&rt),
                Arc::clone(&ctx),
                Arc::clone(&retained),
            );
            tokio::spawn(async move {
                rt.clone_or_create(&resource, &true, ctx.as_ref(), &retained)
                    .await
                    .expect("share the master")
            })
        })
        .collect();
    for acquire in acquires {
        let shared = acquire.await.expect("acquire task");
        assert!(Arc::ptr_eq(shared.entry(), first.entry()));
    }

    assert_eq!(
        meeting.most_at_once(),
        2,
        "both acquires checked the live master at the same time"
    );
}

/// The shared hold is still a hold: an acquire that arrives while a rotation
/// hook runs waits for the hook, as it did under the exclusive lock.
#[tokio::test]
async fn a_rotation_hook_in_progress_holds_back_an_acquire() {
    let resource = MeetingResident::new(None);
    let rt = Arc::new(Resident::<MeetingResident>::new(Config::default()));
    let ctx = Arc::new(test_ctx());
    let retained = Arc::new(crate::RetainedStore::for_test());
    let master = rt
        .clone_or_create(&resource, &true, ctx.as_ref(), &retained)
        .await
        .expect("create the master");

    let hook = tokio::spawn({
        let (resource, rt, retained) = (resource.clone(), Arc::clone(&rt), Arc::clone(&retained));
        async move {
            rt.dispatch_resident_hook(&resource, &retained, "slot", true)
                .await
        }
    });
    resource.hook_entered.notified().await;

    let mut acquire = tokio::spawn({
        let (resource, rt, ctx, retained) = (
            resource.clone(),
            Arc::clone(&rt),
            Arc::clone(&ctx),
            Arc::clone(&retained),
        );
        async move {
            rt.clone_or_create(&resource, &true, ctx.as_ref(), &retained)
                .await
        }
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut acquire)
            .await
            .is_err(),
        "the acquire waits while the hook holds the state exclusively"
    );

    resource.hook_release.notify_one();
    assert!(hook.await.expect("hook task").is_ok());
    let shared = acquire
        .await
        .expect("acquire task")
        .expect("the acquire proceeds once the hook returns");
    assert!(Arc::ptr_eq(shared.entry(), master.entry()));
}

// ── A failed create and the acquires waiting for it ─────────────────────────

/// A backend that refuses after `REFUSES_AFTER` until `is_up`.
#[derive(Clone, Default)]
struct RefusingResident {
    is_up: Arc<AtomicBool>,
    is_permanent: Arc<AtomicBool>,
    create_count: Arc<AtomicU32>,
}

const REFUSES_AFTER: Duration = Duration::from_secs(2);

impl crate::Component for RefusingResident {
    type Kind = crate::kind::Resource;
    type Config = bool;

    const KEY: &'static str = "refusing-resident";

    fn metadata() -> Metadata {
        Metadata::new(crate::metadata_name!("refusing-resident"), "")
    }
}

#[async_trait::async_trait]
impl Provider for RefusingResident {
    type Instance = u32;
    type Topology = Resident<Self>;

    async fn create(&self, _config: &bool, _ctx: &ResourceContext) -> Result<u32, Error> {
        let count = self.create_count.fetch_add(1, Ordering::SeqCst);
        if self.is_up.load(Ordering::SeqCst) {
            return Ok(count);
        }
        tokio::time::sleep(REFUSES_AFTER).await;
        if self.is_permanent.load(Ordering::SeqCst) {
            return Err(Error::permanent("this caller may not"));
        }
        Err(Error::exhausted("no route to host", Some(REFUSES_AFTER)))
    }

    async fn destroy(&self, _runtime: u32, _cx: crate::TeardownCx) -> Result<(), Error> {
        Ok(())
    }
}

crate::no_credential_slots!(RefusingResident);

impl ResidentProvider for RefusingResident {}

/// Every acquire that waited for a create gets its outcome. Letting each of
/// them ask the same dead backend again makes the last one wait for all of
/// the others.
#[tokio::test(start_paused = true)]
async fn acquires_waiting_for_a_failed_create_share_its_error() {
    let resource = RefusingResident::default();
    let runtime = Arc::new(Resident::<RefusingResident>::new(Config::default()));
    let retained = Arc::new(crate::RetainedStore::for_test());
    let started = tokio::time::Instant::now();

    let waiting: Vec<_> = (0..5)
        .map(|_| {
            let (resource, runtime) = (resource.clone(), Arc::clone(&runtime));
            let retained = Arc::clone(&retained);
            tokio::spawn(async move {
                runtime
                    .clone_or_create(&resource, &true, &test_ctx(), &retained)
                    .await
                    .map(drop)
            })
        })
        .collect();
    for task in waiting {
        let error = task.await.unwrap().expect_err("the backend refuses");
        assert_eq!(
            *error.kind(),
            ErrorKind::Exhausted {
                retry_after: Some(REFUSES_AFTER)
            }
        );
        assert_eq!(error.to_string(), "no route to host");
    }
    assert_eq!(started.elapsed(), REFUSES_AFTER);
    assert_eq!(resource.create_count.load(Ordering::SeqCst), 1);

    // A later acquire asks the backend again.
    resource.is_up.store(true, Ordering::SeqCst);
    let entry = runtime
        .clone_or_create(&resource, &true, &test_ctx(), &retained)
        .await
        .expect("the backend is back");
    assert_eq!(**entry.entry(), 1);
}

/// A permanent error may be about the caller that got it, so the next one asks
/// for itself.
#[tokio::test(start_paused = true)]
async fn a_permanent_create_error_is_not_shared() {
    let resource = RefusingResident::default();
    resource.is_permanent.store(true, Ordering::SeqCst);
    let runtime = Resident::<RefusingResident>::new(Config::default());
    let retained = crate::RetainedStore::for_test();
    let ctx = test_ctx();
    let outcomes: [_; 2] = tokio::join!(
        runtime.clone_or_create(&resource, &true, &ctx, &retained),
        runtime.clone_or_create(&resource, &true, &ctx, &retained),
    )
    .into();
    for outcome in outcomes {
        let error = outcome.map(drop).expect_err("refused for good");
        assert_eq!(*error.kind(), ErrorKind::Permanent);
    }
    assert_eq!(resource.create_count.load(Ordering::SeqCst), 2);
}

/// The failure belongs to the config it was built from.
#[tokio::test(start_paused = true)]
async fn an_acquire_under_another_config_does_not_share_the_failure() {
    let resource = RefusingResident::default();
    let runtime = Arc::new(Resident::<RefusingResident>::new(Config::default()));
    let retained = Arc::new(crate::RetainedStore::for_test());
    let spawn = |config: bool| {
        let (resource, runtime) = (resource.clone(), Arc::clone(&runtime));
        let retained = Arc::clone(&retained);
        tokio::spawn(async move {
            runtime
                .clone_or_create(&resource, &config, &test_ctx(), &retained)
                .await
                .map(drop)
        })
    };
    let first = spawn(false);
    tokio::time::sleep(Duration::from_millis(1)).await;
    let second = spawn(true);
    tokio::time::sleep(Duration::from_millis(1)).await;
    resource.is_up.store(true, Ordering::SeqCst);

    first
        .await
        .unwrap()
        .expect_err("asked while the backend was down");
    second.await.unwrap().expect("its own create succeeds");
    assert_eq!(resource.create_count.load(Ordering::SeqCst), 2);
}
