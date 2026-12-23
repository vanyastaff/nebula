//! What a credential refresh does to instances that already exist: none is
//! handed out while it still works with the old credential, whichever
//! topology keeps it and whatever became of the hook.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};

use nebula_core::{ScopeLevel, scope::Scope};
use nebula_credential::CredentialGuard;
use nebula_resource::{
    AcquireOptions, Bounded, Component, CredentialRefresh, Error, ErrorKind, HasCredentialSlots,
    InstanceMetrics, Manager, Metadata, PoolConfig, Pooled, Provider, RecycleDecision,
    RegistrationSpec, ReleaseOutcome, Resident, ResidentConfig, ResourceConfig, ResourceContext,
    ResourceGuard, SlotCell, SlotIdentity, TeardownCx, kind,
    topology::{
        Topology, bounded::BoundedProvider, pooled::PoolProvider, resident::ResidentProvider,
    },
};
use tokio_util::sync::CancellationToken;

const OLD: u32 = 1;
const NEW: u32 = 2;

#[derive(Clone, nebula_schema::Schema, serde::Deserialize)]
struct NoConfig;

impl ResourceConfig for NoConfig {
    fn fingerprint(&self) -> u64 {
        0
    }
}

/// A session with the backend, logged in with the secret it was built from.
struct Session {
    id: u32,
    secrets: [AtomicU32; 2],
}

impl Session {
    fn secret(&self) -> u32 {
        self.secrets[0].load(Ordering::SeqCst)
    }
}

/// What the refresh hook does next.
#[derive(Clone, Copy)]
enum Answer {
    Applied,
    Replace,
    Fail,
    Panic,
    Hang,
}

/// The credential slots of a resource and a log of what the framework asked.
#[derive(Clone, Default)]
struct Backend {
    slots: Arc<[SlotCell<CredentialGuard<u32>>; 2]>,
    /// Consumed one per hook; `Applied` once empty.
    answers: Arc<Mutex<VecDeque<Answer>>>,
    /// The slot and the instance of every hook.
    hooks: Arc<Mutex<Vec<(String, u32)>>>,
    opened: Arc<AtomicU32>,
    closed: Arc<Mutex<Vec<u32>>>,
    is_down: Arc<AtomicBool>,
    /// A secret that lands in the first slot while the next session is being
    /// opened, after the login has read the one before it.
    landing: Arc<Mutex<Option<u32>>>,
}

impl Backend {
    fn new() -> Self {
        let backend = Self::default();
        backend.put(0, OLD);
        backend.put(1, OLD);
        backend
    }

    /// Puts `secret` into a slot, as the framework does before the hook.
    fn put(&self, slot: usize, secret: u32) {
        self.slots[slot].store(Arc::new(CredentialGuard::new(secret)));
    }

    fn secret(&self, slot: usize) -> u32 {
        **self.slots[slot].load().expect("a bound slot")
    }

    fn answer_with(&self, answers: &[Answer]) {
        self.answers.lock().expect("answers").extend(answers);
    }

    fn hooks(&self) -> Vec<(String, u32)> {
        self.hooks.lock().expect("hooks").clone()
    }

    fn open(&self) -> Result<Session, Error> {
        if self.is_down.load(Ordering::SeqCst) {
            return Err(Error::transient("connection refused"));
        }
        let session = Session {
            id: self.opened.fetch_add(1, Ordering::SeqCst),
            secrets: [self.secret(0).into(), self.secret(1).into()],
        };
        if let Some(secret) = self.landing.lock().expect("landing").take() {
            self.put(0, secret);
        }
        Ok(session)
    }

    async fn refresh(&self, slot: &str, session: &Session) -> Result<CredentialRefresh, Error> {
        self.hooks
            .lock()
            .expect("hooks")
            .push((slot.to_owned(), session.id));
        let answer = self.answers.lock().expect("answers").pop_front();
        match answer.unwrap_or(Answer::Applied) {
            Answer::Applied => {
                let slot = usize::from(slot == "cache");
                session.secrets[slot].store(self.secret(slot), Ordering::SeqCst);
                Ok(CredentialRefresh::Applied)
            },
            Answer::Replace => Ok(CredentialRefresh::Replace),
            Answer::Fail => Err(Error::transient("the backend did not answer")),
            Answer::Panic => panic!("a careless hook"),
            Answer::Hang => std::future::pending().await,
        }
    }

    fn close(&self, session: &Session) {
        self.closed.lock().expect("closed").push(session.id);
    }
}

/// A provider over a [`Backend`] and the topology it is tested on.
trait Tested: Provider<Instance = Session> + Clone {
    fn over(backend: Backend) -> Self;
    fn topology() -> Self::Topology;
}

macro_rules! provider {
    ($ty:ident, $key:literal, $topology:ty, $build:expr, [$($slot:literal),+]) => {
        #[derive(Clone)]
        struct $ty(Backend);

        impl Component for $ty {
            type Kind = kind::Resource;
            type Config = NoConfig;

            const KEY: &'static str = $key;

            fn metadata() -> Metadata {
                Metadata::new(nebula_resource::metadata_name!($key), "")
            }
        }

        #[async_trait::async_trait]
        impl Provider for $ty {
            type Instance = Session;
            type Topology = $topology;

            async fn create(&self, _: &NoConfig, _: &ResourceContext) -> Result<Session, Error> {
                self.0.open()
            }

            async fn on_credential_refresh(
                &self,
                slot: &str,
                session: &Session,
            ) -> Result<CredentialRefresh, Error> {
                self.0.refresh(slot, session).await
            }

            async fn destroy(&self, session: Session, _: TeardownCx) -> Result<(), Error> {
                self.0.close(&session);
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
                self.0.slots.iter().map(SlotCell::generation).sum()
            }
        }

        impl Tested for $ty {
            fn over(backend: Backend) -> Self {
                Self(backend)
            }

            fn topology() -> $topology {
                $build
            }
        }
    };
}

fn pool_of_one() -> PoolConfig {
    PoolConfig {
        max_size: 1,
        ..PoolConfig::default()
    }
}

provider!(
    Shared,
    "refresh.shared",
    Resident<Self>,
    Resident::new(ResidentConfig::default()),
    ["db"]
);
provider!(
    Pool,
    "refresh.pool",
    Pooled<Self>,
    Pooled::new(pool_of_one(), 0),
    ["db"]
);
provider!(
    Device,
    "refresh.device",
    Bounded<Self>,
    Bounded::exclusive(),
    ["db"]
);
provider!(
    TwoLogins,
    "refresh.two-logins",
    Pooled<Self>,
    Pooled::new(pool_of_one(), 0),
    ["db", "cache"]
);
provider!(
    TwoLoginsShared,
    "refresh.two-logins-shared",
    Resident<Self>,
    Resident::new(ResidentConfig::default()),
    ["db", "cache"]
);

provider!(
    Seats,
    "refresh.seats",
    Bounded<Self>,
    Bounded::capped(2).expect("a cap"),
    ["db"]
);

impl ResidentProvider for Shared {}
impl ResidentProvider for TwoLoginsShared {}

impl PoolProvider for Pool {
    async fn recycle(&self, _: &Session, _: &InstanceMetrics) -> Result<RecycleDecision, Error> {
        Ok(RecycleDecision::Keep)
    }
}

impl PoolProvider for TwoLogins {
    async fn recycle(&self, _: &Session, _: &InstanceMetrics) -> Result<RecycleDecision, Error> {
        Ok(RecycleDecision::Keep)
    }
}

impl BoundedProvider for Device {}
impl BoundedProvider for Seats {}

/// Returns a lease and waits until its instance is back in its place.
async fn give_back<R: Provider>(guard: ResourceGuard<R>) {
    let outcome = guard.release().await.expect("release");
    assert_eq!(outcome, ReleaseOutcome::Completed);
}

/// One registered row of `R`.
struct Row<R: Tested> {
    manager: Manager,
    backend: Backend,
    _provider: std::marker::PhantomData<fn() -> R>,
}

impl<R> Row<R>
where
    R: Tested + Component<Config = NoConfig>,
    R::Topology: Topology<R>,
{
    fn new() -> Self {
        let (manager, backend) = (Manager::new(), Backend::new());
        manager
            .register(RegistrationSpec {
                resource: R::over(backend.clone()),
                config: NoConfig,
                scope: ScopeLevel::Global,
                slot_identity: SlotIdentity::Unbound,
                topology: R::topology(),
                recovery_gate: None,
                rate_limit: None,
            })
            .expect("register");
        Self {
            manager,
            backend,
            _provider: std::marker::PhantomData,
        }
    }

    async fn try_acquire(&self) -> Result<ResourceGuard<R>, Error> {
        let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
        self.manager
            .acquire::<R>(&ctx, &AcquireOptions::default())
            .await
    }

    async fn acquire(&self) -> ResourceGuard<R> {
        self.try_acquire().await.expect("acquire")
    }

    /// Takes a lease and returns it, so the instance is there and idle.
    async fn use_once(&self) -> u32 {
        let guard = self.acquire().await;
        let id = guard.id;
        give_back(guard).await;
        id
    }

    /// Delivers the refresh hook for `slot`, as the fan-out does.
    async fn deliver(&self, slot: &str) -> Result<(), Error> {
        self.manager
            .refresh_slot(&nebula_resource::key_of::<R>(), ScopeLevel::Global, slot)
            .await
            .map(|_outcome| ())
    }
}

/// The hook cannot move the login: the instance is closed and the next acquire
/// gets one on the new credential.
async fn replaces_an_instance_that_stays_on_the_old_credential<R>()
where
    R: Tested + Component<Config = NoConfig>,
    R::Topology: Topology<R>,
{
    let row = Row::<R>::new();
    assert_eq!(row.use_once().await, 0);
    row.backend.put(0, NEW);
    row.backend.answer_with(&[Answer::Replace]);
    row.deliver("db").await.expect("the hook answered");

    let guard = row.acquire().await;
    assert_eq!((guard.id, guard.secret()), (1, NEW));
    assert_eq!(row.backend.hooks(), [("db".to_owned(), 0)], "asked once");
    drop(guard);
    row.manager
        .graceful_shutdown(nebula_resource::ShutdownConfig::default())
        .await
        .expect("shutdown");
    let mut closed = row.backend.closed.lock().expect("closed").clone();
    closed.sort_unstable();
    assert_eq!(closed, [0, 1], "the replaced instance was closed too");
}

#[tokio::test]
async fn an_instance_that_stays_on_the_old_credential_is_replaced() {
    replaces_an_instance_that_stays_on_the_old_credential::<Shared>().await;
    replaces_an_instance_that_stays_on_the_old_credential::<Pool>().await;
    replaces_an_instance_that_stays_on_the_old_credential::<Device>().await;
}

async fn keeps_an_instance_the_hook_moved<R>()
where
    R: Tested + Component<Config = NoConfig>,
    R::Topology: Topology<R>,
{
    let row = Row::<R>::new();
    row.use_once().await;
    row.backend.put(0, NEW);
    row.deliver("db").await.expect("the hook answered");

    let guard = row.acquire().await;
    assert_eq!((guard.id, guard.secret()), (0, NEW));
    assert_eq!(row.backend.hooks().len(), 1);
}

#[tokio::test]
async fn an_instance_that_took_the_new_credential_is_kept() {
    keeps_an_instance_the_hook_moved::<Shared>().await;
    keeps_an_instance_the_hook_moved::<Pool>().await;
    keeps_an_instance_the_hook_moved::<Device>().await;
}

/// `fault` is what the delivered hook does; the acquire after it asks once
/// more and goes by that answer.
async fn asks_once_more_after<R>(fault: Answer)
where
    R: Tested + Component<Config = NoConfig>,
    R::Topology: Topology<R>,
{
    let row = Row::<R>::new();
    row.use_once().await;
    row.backend.put(0, NEW);
    row.backend.answer_with(&[fault]);
    let _ = row.deliver("db").await;
    let recovered = row.acquire().await;
    assert_eq!((recovered.id, recovered.secret()), (0, NEW));
    give_back(recovered).await;
    assert_eq!(row.backend.hooks().len(), 2);

    row.backend.put(0, NEW + 1);
    row.backend.answer_with(&[fault, Answer::Fail]);
    let _ = row.deliver("db").await;
    let replaced = row.acquire().await;
    assert_eq!((replaced.id, replaced.secret()), (1, NEW + 1));
    assert_eq!(row.backend.hooks().len(), 4);
}

#[tokio::test(start_paused = true)]
async fn an_instance_whose_hook_failed_is_asked_once_more_and_then_replaced() {
    for fault in [Answer::Fail, Answer::Panic, Answer::Hang] {
        asks_once_more_after::<Shared>(fault).await;
        asks_once_more_after::<Pool>(fault).await;
        asks_once_more_after::<Device>(fault).await;
    }
}

/// The new credential is in the slot and nobody delivered the hook: a queue
/// refused it, or the delivery has not started yet.
async fn catches_up_without_a_delivery<R>()
where
    R: Tested + Component<Config = NoConfig>,
    R::Topology: Topology<R>,
{
    let row = Row::<R>::new();
    row.use_once().await;
    row.backend.put(0, NEW);
    let moved = row.acquire().await;
    assert_eq!((moved.id, moved.secret()), (0, NEW));
    give_back(moved).await;

    row.backend.put(0, NEW + 1);
    row.backend.answer_with(&[Answer::Replace]);
    let replaced = row.acquire().await;
    assert_eq!((replaced.id, replaced.secret()), (1, NEW + 1));
}

#[tokio::test]
async fn an_acquire_never_gets_the_old_credential_when_the_hook_was_not_delivered() {
    catches_up_without_a_delivery::<Shared>().await;
    catches_up_without_a_delivery::<Pool>().await;
    catches_up_without_a_delivery::<Device>().await;
}

/// One slot's delivery says nothing about the other: the second refresh was
/// never delivered, and the first one's success must not hide that.
async fn follows_every_slot<R>()
where
    R: Tested + Component<Config = NoConfig>,
    R::Topology: Topology<R>,
{
    let row = Row::<R>::new();
    row.use_once().await;
    row.backend.put(0, NEW);
    row.backend.put(1, NEW);
    row.deliver("db").await.expect("the hook answered");

    let guard = row.acquire().await;
    assert_eq!(guard.id, 0);
    let secrets = guard
        .secrets
        .each_ref()
        .map(|secret| secret.load(Ordering::SeqCst));
    assert_eq!(secrets, [NEW, NEW]);
}

#[tokio::test]
async fn a_hook_for_one_slot_does_not_hide_a_refresh_of_another() {
    follows_every_slot::<TwoLogins>().await;
    follows_every_slot::<TwoLoginsShared>().await;
}

/// While the successor cannot be built, an acquire fails; it does not fall
/// back to the instance on the old credential.
async fn never_falls_back<R>()
where
    R: Tested + Component<Config = NoConfig>,
    R::Topology: Topology<R>,
{
    let row = Row::<R>::new();
    row.use_once().await;
    row.backend.put(0, NEW);
    row.backend.answer_with(&[Answer::Replace]);
    row.deliver("db").await.expect("the hook answered");
    row.backend.is_down.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        let error = row.try_acquire().await.map(|guard| guard.id);
        assert_eq!(
            error.expect_err("the backend is down").kind(),
            &ErrorKind::Transient
        );
    }
    row.backend.is_down.store(false, Ordering::SeqCst);
    let guard = row.acquire().await;
    assert_eq!((guard.id, guard.secret()), (1, NEW));
    assert_eq!(
        row.backend.hooks().len(),
        1,
        "the old instance is not asked again"
    );
}

/// A refresh lands while the instance is being created, after it logged in
/// with the credential before: not even its first lease may get it like that.
async fn never_leases_a_login_a_refresh_overtook<R>()
where
    R: Tested + Component<Config = NoConfig>,
    R::Topology: Topology<R>,
{
    // The hook moves the new instance.
    let row = Row::<R>::new();
    *row.backend.landing.lock().expect("landing") = Some(NEW);
    let guard = row.acquire().await;
    assert_eq!((guard.id, guard.secret()), (0, NEW), "{}", R::KEY);
    give_back(guard).await;
    // The fan-out comes last: the hook has already run for this refresh.
    row.deliver("db").await.expect("deliver");
    assert_eq!(row.backend.hooks(), [("db".to_owned(), 0)], "{}", R::KEY);

    // The hook cannot: the next one logs in with the new credential.
    let row = Row::<R>::new();
    row.backend.answer_with(&[Answer::Replace]);
    *row.backend.landing.lock().expect("landing") = Some(NEW);
    let guard = row.acquire().await;
    assert_eq!((guard.id, guard.secret()), (1, NEW), "{}", R::KEY);
    give_back(guard).await;
    assert!(
        row.backend.closed.lock().expect("closed").contains(&0),
        "{}: the overtaken instance is closed",
        R::KEY
    );
}

#[tokio::test(start_paused = true)]
async fn an_instance_created_during_a_refresh_is_not_leased_on_the_old_credential() {
    never_leases_a_login_a_refresh_overtook::<Shared>().await;
    never_leases_a_login_a_refresh_overtook::<Pool>().await;
    never_leases_a_login_a_refresh_overtook::<Device>().await;
    never_leases_a_login_a_refresh_overtook::<Seats>().await;
}

#[tokio::test]
async fn a_failed_replacement_does_not_bring_the_old_instance_back() {
    never_falls_back::<Shared>().await;
    never_falls_back::<Pool>().await;
    never_falls_back::<Device>().await;
}

/// Leases hold as many old masters as a resident may keep. A reload can wait
/// for them on the current master; a refresh cannot.
#[tokio::test]
async fn a_resident_at_its_generation_limit_refuses_rather_than_share_the_old_credential() {
    let row = Row::<Shared>::new();
    let mut leases = vec![row.acquire().await];
    for generation in 1..4 {
        row.backend.put(0, NEW + generation);
        row.backend.answer_with(&[Answer::Replace]);
        row.deliver("db").await.expect("the hook answered");
        leases.push(row.acquire().await);
        assert_eq!(leases.last().map(|lease| lease.id), Some(generation));
    }

    row.backend.put(0, 100);
    row.backend.answer_with(&[Answer::Replace]);
    row.deliver("db").await.expect("the hook answered");
    let error = row.try_acquire().await.map(|guard| guard.id);
    assert_eq!(
        error.expect_err("no room for a successor").kind(),
        &ErrorKind::Backpressure
    );

    drop(leases.remove(0));
    let guard = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(guard) = row.try_acquire().await {
                break guard;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a released master makes room");
    assert_eq!((guard.id, guard.secret()), (4, 100));
}

/// The trait's own hook knows nothing about the instance, so it asks for a
/// replacement.
#[tokio::test]
async fn the_default_hook_replaces_the_instance() {
    #[derive(Clone)]
    struct Plain;

    impl Component for Plain {
        type Kind = kind::Resource;
        type Config = NoConfig;

        const KEY: &'static str = "refresh.plain";

        fn metadata() -> Metadata {
            Metadata::new(nebula_resource::metadata_name!("refresh.plain"), "")
        }
    }

    #[async_trait::async_trait]
    impl Provider for Plain {
        type Instance = ();
        type Topology = Resident<Self>;

        async fn create(&self, _: &NoConfig, _: &ResourceContext) -> Result<(), Error> {
            Ok(())
        }
    }

    nebula_resource::no_credential_slots!(Plain);
    impl ResidentProvider for Plain {}

    assert_eq!(
        Plain
            .on_credential_refresh("db", &())
            .await
            .expect("the default never fails"),
        CredentialRefresh::Replace
    );
}
