//! A row stops calling a service that does not answer: enough silent calls in
//! a row close its recovery gate, and then one call at a time tries again.
//!
//! The service is a script: its [`Mode`] says how a call ends, and it counts
//! the calls that reach it.

use std::{
    num::NonZeroU32,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use nebula_core::{ScopeLevel, resource_key, scope::Scope};
use nebula_metrics::{
    MetricsRegistry,
    naming::{
        NEBULA_RESOURCE_CIRCUIT_BREAKER_CLOSED_TOTAL, NEBULA_RESOURCE_CIRCUIT_BREAKER_OPENED_TOTAL,
    },
};
use nebula_resource::{
    AcquireOptions, Error, ErrorKind, GateState, Manager, ManagerConfig, Metadata, PoolConfig,
    Pooled, RecoveryGateConfig, RegistrationSpec, Resident, ResidentConfig, ResourceContext,
    ResourceEvent, SlotIdentity,
    call::{Cost, Effect, Operation, OperationCx, OperationError, ResourceHandle, SentState},
    rate_limit::{Rate, ResiliencePolicy, RowLimit},
    resource::{Provider, ResourceConfig},
    topology::{pooled::PoolProvider, resident::ResidentProvider},
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// The failures that close the gate of a row whose author declared nothing.
const FAILURES: u32 = 5;

// ─── The service ────────────────────────────────────────────────────────────

/// How a call to the service ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Up,
    /// Refuses connections.
    Unreachable,
    /// Loses the connection after the request was sent.
    Interrupted,
    /// Never answers.
    Hangs,
    /// An error of its own, such as an HTTP `500`.
    Broken,
    Throttles,
    Rejects,
    /// Fails in a way the author did not classify.
    Unclassified,
    /// The client refuses the call before sending it.
    NotSent,
}

#[derive(Clone)]
struct Service {
    mode: Arc<Mutex<Mode>>,
    /// Whether it takes new connections; those it has go on working.
    connects: Arc<Mutex<bool>>,
    /// Connections opened before this one are dead.
    first_alive: Arc<AtomicU32>,
    opened: Arc<AtomicU32>,
    calls: Arc<AtomicU32>,
    refused: Arc<AtomicU32>,
}

impl Service {
    fn new() -> Self {
        Self {
            mode: Arc::new(Mutex::new(Mode::Up)),
            connects: Arc::new(Mutex::new(true)),
            first_alive: Arc::default(),
            opened: Arc::default(),
            calls: Arc::default(),
            refused: Arc::default(),
        }
    }

    fn turn(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }

    fn mode(&self) -> Mode {
        *self.mode.lock().unwrap()
    }

    /// Calls that reached the service since the last look.
    fn calls(&self) -> u32 {
        self.calls.swap(0, Ordering::SeqCst)
    }

    /// Connections it refused.
    fn refused(&self) -> u32 {
        self.refused.load(Ordering::SeqCst)
    }

    fn connect(&self) -> Result<u32, Error> {
        if self.mode() == Mode::Unreachable || !*self.connects.lock().unwrap() {
            self.refused.fetch_add(1, Ordering::SeqCst);
            return Err(Error::transient("connection refused"));
        }
        Ok(self.opened.fetch_add(1, Ordering::SeqCst))
    }

    async fn call(&self, connection: u32) -> Result<(), OperationError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if connection < self.first_alive.load(Ordering::SeqCst) {
            return Err(OperationError::interrupted("the connection is dead"));
        }
        match self.mode() {
            Mode::Up => Ok(()),
            Mode::Unreachable => Err(OperationError::unreachable("could not connect")),
            Mode::Interrupted => Err(OperationError::interrupted("connection lost")),
            Mode::Hangs => std::future::pending().await,
            Mode::Broken => Err(OperationError::interrupted("500").answered()),
            Mode::Throttles => Err(OperationError::throttled(Some(Duration::from_millis(1)))),
            Mode::Rejects => Err(OperationError::rejected("404")),
            Mode::Unclassified => Err(OperationError::new(ErrorKind::Transient, "who knows")),
            Mode::NotSent => Err(OperationError::unreachable_as(
                ErrorKind::Backpressure,
                "local buffer full",
            )),
        }
    }
}

#[derive(Clone, Default, nebula_schema::Schema, serde::Deserialize)]
struct Config {
    address: u32,
}

impl ResourceConfig for Config {
    fn fingerprint(&self) -> u64 {
        u64::from(self.address)
    }
}

/// A client, as an HTTP resource is: shared, and built without a connection.
macro_rules! client {
    ($name:ident, $key:literal, $policy:expr) => {
        #[derive(Clone)]
        struct $name(Service);

        impl nebula_resource::Component for $name {
            type Kind = nebula_resource::kind::Resource;
            type Config = Config;

            const KEY: &'static str = $key;

            fn metadata() -> Metadata {
                Metadata::new(nebula_resource::metadata_name!($key), "")
            }
        }

        #[async_trait::async_trait]
        impl Provider for $name {
            type Instance = (Service, u32);
            type Topology = Resident<Self>;

            async fn create(
                &self,
                _config: &Config,
                _ctx: &ResourceContext,
            ) -> Result<(Service, u32), Error> {
                Ok((self.0.clone(), u32::MAX))
            }

            fn resilience() -> ResiliencePolicy {
                $policy
            }
        }

        impl ResidentProvider for $name {}

        nebula_resource::no_credential_slots!($name);
    };
}

client!(Client, "outage.client", ResiliencePolicy::new());
client!(
    ManyServices,
    "outage.many",
    ResiliencePolicy::new().without_recovery_gate()
);
client!(
    Touchy,
    "outage.touchy",
    ResiliencePolicy::new().recovery_gate(RecoveryGateConfig {
        failures: NonZeroU32::MIN,
        ..RecoveryGateConfig::DEFAULT
    })
);

/// A database, whose pool keeps numbered connections.
#[derive(Clone)]
struct Database(Service);

impl nebula_resource::Component for Database {
    type Kind = nebula_resource::kind::Resource;
    type Config = Config;

    const KEY: &'static str = "outage.database";

    fn metadata() -> Metadata {
        Metadata::new(nebula_resource::metadata_name!("outage.database"), "")
    }
}

#[async_trait::async_trait]
impl Provider for Database {
    type Instance = (Service, u32);
    type Topology = Pooled<Self>;

    async fn create(
        &self,
        _config: &Config,
        _ctx: &ResourceContext,
    ) -> Result<(Service, u32), Error> {
        self.0.connect().map(|id| (self.0.clone(), id))
    }
}

impl PoolProvider for Database {}

nebula_resource::no_credential_slots!(Database);

// ─── Units ──────────────────────────────────────────────────────────────────

/// One call of the service.
#[derive(serde::Serialize, serde::Deserialize)]
struct Call<const WRITE: bool>;

const READ: Call<false> = Call;
const WRITE: Call<true> = Call;

impl<R, const WRITE: bool> Operation<R> for Call<WRITE>
where
    R: Provider<Instance = (Service, u32)> + nebula_resource::PinSlots,
{
    type Output = ();
    const KEY: &'static str = "outage.call";
    const EFFECT: Effect = if WRITE { Effect::Write } else { Effect::Read };

    async fn run(self, cx: &mut OperationCx<'_, R>) -> Result<(), OperationError> {
        cx.call(Cost::ONE, async |(service, id), _| service.call(*id).await)
            .await
    }
}

/// A call that tries again by itself, as an HTTP `GET` does.
#[derive(serde::Serialize, serde::Deserialize)]
struct Persistent;

impl Operation<Client> for Persistent {
    type Output = ();
    const KEY: &'static str = "outage.persistent";
    const EFFECT: Effect = Effect::Read;

    fn max_attempts(&self) -> NonZeroU32 {
        NonZeroU32::MAX
    }

    async fn run(self, cx: &mut OperationCx<'_, Client>) -> Result<(), OperationError> {
        cx.call(Cost::ONE, async |(service, id), ()| service.call(*id).await)
            .await
    }
}

/// A call whose client gives up at the unit's deadline by itself, as an HTTP
/// client does.
#[derive(serde::Serialize, serde::Deserialize)]
struct Bounded;

impl Operation<Client> for Bounded {
    type Output = ();
    const KEY: &'static str = "outage.bounded";
    const EFFECT: Effect = Effect::Read;

    async fn run(self, cx: &mut OperationCx<'_, Client>) -> Result<(), OperationError> {
        let deadline = cx.deadline();
        cx.call(Cost::ONE, async move |(service, id), ()| {
            tokio::time::timeout_at(deadline.into(), service.call(*id))
                .await
                .unwrap_or_else(|_| Err(OperationError::interrupted("timed out")))
        })
        .await
    }
}

fn ctx() -> ResourceContext {
    ResourceContext::minimal(Scope::default(), CancellationToken::new())
}

fn spec<R: Provider<Config = Config>>(resource: R, topology: R::Topology) -> RegistrationSpec<R> {
    RegistrationSpec {
        resource,
        config: Config::default(),
        scope: ScopeLevel::Global,
        slot_identity: SlotIdentity::Unbound,
        topology,
        recovery_gate: None,
        rate_limit: None,
    }
}

/// A row of `Client` for `service`, and its handle.
fn client(service: &Service) -> (Manager, ResourceHandle<Client>) {
    let manager = Manager::new();
    let handle = client_in(&manager, service);
    (manager, handle)
}

fn client_in(manager: &Manager, service: &Service) -> ResourceHandle<Client> {
    let topology = Resident::new(ResidentConfig::default());
    manager
        .register(spec(Client(service.clone()), topology))
        .expect("register");
    manager.handle::<Client>(&ctx()).expect("handle")
}

/// A pool of `max_size` connections to `service`, and its handle.
fn database(service: &Service, max_size: u32) -> (Manager, ResourceHandle<Database>) {
    let manager = Manager::new();
    let config = PoolConfig {
        min_size: 0,
        max_size,
        ..PoolConfig::default()
    };
    manager
        .register(spec(Database(service.clone()), Pooled::new(config, 0)))
        .expect("register");
    let handle = manager.handle::<Database>(&ctx()).expect("handle");
    (manager, handle)
}

fn gate<R: Provider>(manager: &Manager) -> GateState {
    manager
        .health_check::<R>(&ScopeLevel::Global)
        .expect("registered")
        .gate_state
        .expect("the row has a gate")
}

fn is_open<R: Provider>(manager: &Manager) -> bool {
    matches!(gate::<R>(manager), GateState::Idle)
}

/// Calls the service until its row stops.
async fn wear_out(service: &Service, handle: &ResourceHandle<Client>) {
    for _ in 0..FAILURES {
        handle.submit(READ).await.expect_err("the service is down");
    }
    assert_eq!(service.calls(), FAILURES);
}

/// The refusal of a call that was never made.
fn assert_paused(error: &OperationError) {
    assert_eq!(error.sent(), SentState::NotSent);
    assert!(
        matches!(error.kind(), ErrorKind::Exhausted { retry_after: Some(after) } if !after.is_zero()),
        "says when to come back: {error:?}"
    );
    assert_eq!(
        error.detail(),
        "the service does not answer; calls to it are paused until it does"
    );
    assert!(error.is_retryable());
}

// ─── What closes the gate ───────────────────────────────────────────────────

/// A dead service hears from one call at a time, further and further apart,
/// and everybody goes on once it answers.
#[tokio::test(start_paused = true)]
async fn silent_calls_pause_the_row_until_one_is_answered() {
    let service = Service::new();
    let (manager, handle) = client(&service);
    service.turn(Mode::Unreachable);
    wear_out(&service, &handle).await;
    assert!(!is_open::<Client>(&manager));

    // Ten minutes of a busy workflow: a call every tenth of a second.
    let began = Instant::now();
    let mut waiting = tokio::task::JoinSet::new();
    while began.elapsed() < Duration::from_mins(10) {
        waiting.spawn(handle.submit(READ));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mut paused = 0;
    while let Some(outcome) = waiting.join_next().await {
        let error = outcome
            .expect("a unit does not panic")
            .expect_err("the service is down");
        if error.detail() == "could not connect" {
            continue;
        }
        assert_paused(&error);
        paused += 1;
    }
    let reached = service.calls();
    // 1 + 2 + 4 + 8 seconds, then every 5 to 10.
    assert!(
        (60..=130).contains(&reached),
        "6000 calls, of which {reached} reached the service"
    );
    assert_eq!(paused + reached, 6000);

    // No call that comes now fails, though the next attempt is a while off.
    service.turn(Mode::Up);
    let back = Instant::now();
    handle.submit(READ).await.expect("the service is back");
    assert!(!back.elapsed().is_zero() && back.elapsed() <= Duration::from_secs(10));
    assert!(is_open::<Client>(&manager));
}

/// A short outage delays the calls that meet it and fails none of them.
#[tokio::test(start_paused = true)]
async fn calls_wait_out_a_short_outage() {
    let service = Service::new();
    let (_manager, handle) = client(&service);
    service.turn(Mode::Interrupted);
    wear_out(&service, &handle).await;

    let mut waiting = tokio::task::JoinSet::new();
    for _ in 0..20 {
        waiting.spawn(handle.submit(READ));
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(service.calls(), 0, "nobody calls it meanwhile");
    service.turn(Mode::Up);
    while let Some(outcome) = waiting.join_next().await {
        outcome.expect("no panic").expect("answered after the wait");
    }
    assert_eq!(service.calls(), 20);
}

/// A call with attempts of its own waits no longer than one without, and says
/// what became of them.
#[tokio::test(start_paused = true)]
async fn the_attempts_of_a_call_share_one_wait() {
    let service = Service::new();
    let (manager, handle) = client(&service);
    service.turn(Mode::Unreachable);
    let began = Instant::now();
    let error = handle.submit(Persistent).await.expect_err("nobody there");
    assert!(began.elapsed() <= Duration::from_secs(10));
    assert_eq!(error.detail(), "could not connect");
    // The five that close the gate, then those after 1, 2, 4 and 8 seconds as
    // far as they fit.
    let calls = service.calls();
    assert!((FAILURES + 2..=FAILURES + 4).contains(&calls), "{calls}");
    assert!(!is_open::<Client>(&manager));
}

/// Whatever the service answers, it is there.
#[tokio::test(start_paused = true)]
async fn an_answer_never_pauses_the_row() {
    for mode in [
        Mode::Up,
        Mode::Broken,
        Mode::Throttles,
        Mode::Rejects,
        // These two say nothing about it.
        Mode::Unclassified,
        Mode::NotSent,
    ] {
        let service = Service::new();
        let (manager, handle) = client(&service);
        service.turn(mode);
        for _ in 0..4 * FAILURES {
            let _outcome = handle.submit(READ).await;
        }
        assert!(is_open::<Client>(&manager), "{mode:?}");
        assert_eq!(service.calls(), 4 * FAILURES, "{mode:?}");
    }
}

/// An answer between two failures starts the count again: a service that
/// loses every other call is no dead one.
#[tokio::test(start_paused = true)]
async fn a_flaky_service_keeps_its_calls() {
    let service = Service::new();
    let (manager, handle) = client(&service);
    for _ in 0..FAILURES {
        service.turn(Mode::Interrupted);
        for _ in 1..FAILURES {
            handle.submit(READ).await.expect_err("lost");
        }
        service.turn(Mode::Rejects);
        handle.submit(READ).await.expect_err("rejected");
    }
    assert!(is_open::<Client>(&manager));
}

/// A call that nobody answered before the unit's deadline is a silent one,
/// unless the deadline was so short that the service may only be slow.
#[tokio::test(start_paused = true)]
async fn a_hanging_service_pauses_the_row() {
    let service = Service::new();
    service.turn(Mode::Hangs);
    for (budget, paused) in [
        (Duration::from_secs(1), false),
        (Duration::from_secs(6), true),
    ] {
        let deadline = || (Instant::now() + budget).into_std();
        let (manager, handle) = client(&service);
        for _ in 0..FAILURES {
            let call = handle.submit(READ).with_deadline(deadline());
            call.await.expect_err("no answer");
        }
        assert_eq!(!is_open::<Client>(&manager), paused, "after {budget:?}");

        let (manager, handle) = client(&service);
        for _ in 0..FAILURES {
            let call = handle.submit(Bounded).with_deadline(deadline());
            let error = call.await.expect_err("no answer");
            assert_eq!(error.detail(), "timed out");
        }
        assert_eq!(!is_open::<Client>(&manager), paused, "after {budget:?}");
    }
}

/// The pause takes nothing from what is known of a call that was sent: a write
/// without an answer keeps its unknown outcome, one that was held back may be
/// sent again.
#[tokio::test(start_paused = true)]
async fn a_write_held_back_was_not_sent() {
    let service = Service::new();
    let (_manager, handle) = client(&service);
    service.turn(Mode::Interrupted);
    for _ in 0..FAILURES {
        let error = handle.submit(WRITE).await.expect_err("lost");
        assert_eq!(error.sent(), SentState::MaybeSent);
        assert!(!error.is_retryable());
    }
    let deadline = (Instant::now() + Duration::from_millis(100)).into_std();
    let error = handle
        .submit(WRITE)
        .with_deadline(deadline)
        .await
        .expect_err("paused");
    assert_paused(&error);
    assert_eq!(service.calls(), FAILURES);
}

// ─── What the author and the operator say ───────────────────────────────────

#[tokio::test(start_paused = true)]
async fn the_author_says_when_the_row_pauses() {
    let service = Service::new();
    service.turn(Mode::Unreachable);
    let manager = Manager::new();
    let config = ResidentConfig::default();
    manager
        .register(spec(Touchy(service.clone()), Resident::new(config.clone())))
        .expect("register");
    manager
        .register(spec(ManyServices(service.clone()), Resident::new(config)))
        .expect("register");

    let touchy = manager.handle::<Touchy>(&ctx()).expect("handle");
    touchy.submit(READ).await.expect_err("down");
    assert!(!is_open::<Touchy>(&manager), "one failure is enough");

    let many = manager.handle::<ManyServices>(&ctx()).expect("handle");
    service.calls();
    for _ in 0..50 {
        many.submit(READ).await.expect_err("down");
    }
    assert_eq!(service.calls(), 50, "a resource without a gate");
    let health = manager
        .health_check::<ManyServices>(&ScopeLevel::Global)
        .expect("registered");
    assert!(health.gate_state.is_none());
}

/// Whoever corrects the address does not wait for the outage of the old one.
#[tokio::test(start_paused = true)]
async fn a_new_configuration_ends_the_pause() {
    let service = Service::new();
    let (manager, handle) = client(&service);
    service.turn(Mode::Unreachable);
    wear_out(&service, &handle).await;
    assert!(!is_open::<Client>(&manager));
    service.turn(Mode::Up);
    manager
        .reload_config::<Client>(Config { address: 2 }, &ScopeLevel::Global)
        .expect("reload");
    assert!(is_open::<Client>(&manager));
    let began = Instant::now();
    handle.submit(READ).await.expect("the new address");
    assert_eq!(began.elapsed(), Duration::ZERO);
}

/// An operator sees the pause and each attempt in the event stream.
#[tokio::test(start_paused = true)]
async fn the_pause_shows_in_the_events() {
    let service = Service::new();
    let (manager, handle) = client(&service);
    let mut events = manager.subscribe_events();
    service.turn(Mode::Unreachable);
    wear_out(&service, &handle).await;
    service.turn(Mode::Up);
    handle.submit(READ).await.expect("back within the wait");

    let mut seen = Vec::new();
    while let Some(event) = events.try_recv() {
        match event {
            ResourceEvent::RecoveryGateChanged { key, state } => {
                assert_eq!(key, resource_key!("outage.client"));
                seen.push(state);
            },
            ResourceEvent::RetryAttempt { attempt, error, .. } => {
                assert_eq!(error, "could not connect");
                seen.push(format!("retry {attempt}"));
            },
            _ => {},
        }
    }
    assert_eq!(
        seen,
        [
            "failed(attempt=1)",
            "in_progress(attempt=2)",
            "retry 2",
            "idle"
        ]
    );
}

/// The counters say how many rows hold their calls back now: each pause ends,
/// by an answer or with its row.
#[tokio::test(start_paused = true)]
async fn the_pauses_are_counted_until_they_end() {
    let registry = Arc::new(MetricsRegistry::new());
    let manager =
        Manager::with_config(ManagerConfig::default().with_metrics_registry(registry.clone()));
    let count = |name| registry.counter(name).expect("a counter").get();
    let pauses = || {
        (
            count(NEBULA_RESOURCE_CIRCUIT_BREAKER_OPENED_TOTAL),
            count(NEBULA_RESOURCE_CIRCUIT_BREAKER_CLOSED_TOTAL),
        )
    };
    let service = Service::new();
    let handle = client_in(&manager, &service);
    service.turn(Mode::Unreachable);
    wear_out(&service, &handle).await;
    assert_eq!(pauses(), (1, 0));
    handle.submit(READ).await.expect_err("still down");
    assert_eq!(pauses(), (1, 0), "a failed attempt goes on with the pause");
    service.turn(Mode::Up);
    tokio::time::sleep(Duration::from_secs(30)).await;
    handle.submit(READ).await.expect("the service is back");
    assert_eq!(pauses(), (1, 1));
    assert_eq!(service.calls(), 2);

    service.turn(Mode::Unreachable);
    wear_out(&service, &handle).await;
    assert_eq!(pauses(), (2, 1));
    drop(handle);
    drop(manager);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(pauses(), (2, 2), "the row is gone");
}

// ─── What a waiting call holds ──────────────────────────────────────────────

/// A call that waits for the service can be called off, and so can the one
/// whose turn it is: the next caller takes its place.
#[tokio::test(start_paused = true)]
async fn a_cancelled_wait_gives_nothing_up() {
    let service = Service::new();
    let (manager, handle) = client(&service);
    service.turn(Mode::Unreachable);
    wear_out(&service, &handle).await;

    let waiting = handle.submit(READ);
    let mut waiting = std::pin::pin!(waiting);
    tokio::time::timeout(Duration::from_millis(1), waiting.as_mut())
        .await
        .expect_err("the gate is closed");
    waiting.cancel();
    let error = waiting.await.expect_err("cancelled");
    assert_eq!(*error.kind(), ErrorKind::Cancelled);
    assert_eq!(error.sent(), SentState::NotSent);

    service.turn(Mode::Up);
    handle.submit(READ).await.expect("the next caller's turn");
    assert!(is_open::<Client>(&manager));
}

/// Calls that queue for a connection when the service dies do not go on to it
/// one after another, and while they wait they keep no connection.
#[tokio::test(start_paused = true)]
async fn calls_queued_for_a_connection_wait_too() {
    let service = Service::new();
    let (manager, handle) = database(&service, 1);
    handle.submit(READ).await.expect("up");
    service.calls();
    service.turn(Mode::Interrupted);
    let mut queued = tokio::task::JoinSet::new();
    for _ in 0..30 {
        queued.spawn(handle.submit(READ));
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(service.calls(), FAILURES, "the others stay where they are");
    let stats = manager
        .pool_stats::<Database>(&ScopeLevel::Global)
        .await
        .expect("a pool");
    assert_eq!(stats.in_use, 0);

    service.turn(Mode::Up);
    let mut answered = 0;
    while let Some(outcome) = queued.join_next().await {
        answered += u32::from(outcome.expect("no panic").is_ok());
    }
    assert_eq!(answered, 30 - FAILURES);
}

/// `spec` with a limit of two calls a second.
fn limited<R: Provider<Config = Config>>(spec: RegistrationSpec<R>) -> RegistrationSpec<R> {
    let rate = Rate::per_second(NonZeroU32::new(2).unwrap());
    RegistrationSpec {
        rate_limit: Some(RowLimit::rate(rate)),
        ..spec
    }
}

/// The same for calls that queue for a slot of the rate limit, on a row that
/// has no connections to wait for. The one that tries the service does not wait
/// behind them.
#[tokio::test(start_paused = true)]
async fn calls_queued_for_the_rate_limit_wait_too() {
    // Two a second for twenty seconds would be all forty.
    let expected = FAILURES + 3..=FAILURES + 6;
    let twenty_seconds = Duration::from_secs(20);

    let service = Service::new();
    let manager = Manager::new();
    let row = spec(
        Client(service.clone()),
        Resident::new(ResidentConfig::default()),
    );
    manager.register(limited(row)).expect("register");
    let handle = manager.handle::<Client>(&ctx()).expect("handle");
    service.turn(Mode::Unreachable);
    let mut queued = tokio::task::JoinSet::new();
    for _ in 0..40 {
        queued.spawn(handle.submit(READ));
    }
    tokio::time::sleep(twenty_seconds).await;
    let calls = service.calls();
    assert!(expected.contains(&calls), "{calls}");

    // A lease is no different.
    let service = Service::new();
    let manager = Arc::new(Manager::new());
    let row = spec(
        Database(service.clone()),
        Pooled::new(PoolConfig::default(), 0),
    );
    manager.register(limited(row)).expect("register");
    service.turn(Mode::Unreachable);
    let mut queued = tokio::task::JoinSet::new();
    for _ in 0..40 {
        let manager = Arc::clone(&manager);
        queued.spawn(async move {
            let options = AcquireOptions::default();
            let lease = manager.acquire::<Database>(&ctx(), &options).await;
            lease.map(drop)
        });
    }
    tokio::time::sleep(twenty_seconds).await;
    let refused = service.refused();
    assert!(expected.contains(&refused), "{refused}");
}

/// A short outage in the middle of a queue takes only the calls that met it.
/// The others go on afterwards, in the pace of the limit.
#[tokio::test(start_paused = true)]
async fn a_queue_goes_on_after_a_short_outage() {
    let service = Service::new();
    let manager = Manager::new();
    let row = spec(
        Client(service.clone()),
        Resident::new(ResidentConfig::default()),
    );
    manager.register(limited(row)).expect("register");
    let handle = manager.handle::<Client>(&ctx()).expect("handle");
    service.turn(Mode::Unreachable);
    let mut queued = tokio::task::JoinSet::new();
    for _ in 0..40 {
        queued.spawn(handle.submit(READ));
    }
    tokio::time::sleep(Duration::from_secs(4)).await;
    let lost = service.calls();
    assert!((FAILURES..=FAILURES + 2).contains(&lost), "{lost}");
    service.turn(Mode::Up);
    let (back, mut answered) = (Instant::now(), 0);
    while let Some(outcome) = queued.join_next().await {
        answered += u32::from(outcome.expect("no panic").is_ok());
    }
    assert_eq!(answered, 40 - lost);
    assert_eq!(service.calls(), answered);
    // The one that found out had not queued.
    let pace = Duration::from_millis(500) * (answered - 2);
    assert!(back.elapsed() >= pace, "{:?}", back.elapsed());
}

// ─── Pools ──────────────────────────────────────────────────────────────────

/// Fills the pool with `n` idle connections.
async fn fill(service: &Service, manager: &Manager, n: usize) {
    let mut leases = Vec::new();
    for _ in 0..n {
        leases.push(
            manager
                .acquire::<Database>(&ctx(), &AcquireOptions::default())
                .await
                .expect("up"),
        );
    }
    for lease in leases {
        let _outcome = lease.release().await.expect("released");
    }
    let stats = manager
        .pool_stats::<Database>(&ScopeLevel::Global)
        .await
        .expect("a pool");
    assert_eq!(stats.idle, n);
    service.calls();
}

/// A restart kills every idle connection. The attempt that opens the gate gets
/// a new one: a dead one would say that the service is still down.
#[tokio::test(start_paused = true)]
async fn the_first_attempt_after_an_outage_opens_a_connection() {
    let service = Service::new();
    let (manager, handle) = database(&service, 20);
    fill(&service, &manager, 20).await;
    service.first_alive.store(20, Ordering::SeqCst);

    let mut failed = 0;
    while is_open::<Database>(&manager) {
        handle.submit(READ).await.expect_err("a dead connection");
        failed += 1;
    }
    assert_eq!(failed, FAILURES);
    let began = Instant::now();
    handle.submit(READ).await.expect("on a new connection");
    assert!(began.elapsed() <= Duration::from_secs(1), "one short pause");
    assert!(is_open::<Database>(&manager));
}

/// A service that takes no new connections may still serve those it has. The
/// attempt after a failed connect tries one of them.
#[tokio::test(start_paused = true)]
async fn the_second_attempt_takes_a_connection_that_is_there() {
    let service = Service::new();
    let (manager, handle) = database(&service, 20);
    fill(&service, &manager, 1).await;
    *service.connects.lock().unwrap() = false;

    // Its one connection is taken: everybody else has to open one.
    let lease = manager
        .acquire::<Database>(&ctx(), &AcquireOptions::default())
        .await
        .expect("the idle one");
    for _ in 0..FAILURES {
        let error = handle.submit(READ).await.expect_err("no connection");
        assert_eq!(*error.kind(), ErrorKind::Transient);
    }
    let _outcome = lease.release().await.expect("released");
    assert!(!is_open::<Database>(&manager));

    handle.submit(READ).await.expect_err("one more connect");
    handle
        .submit(READ)
        .await
        .expect("the connection that works");
    assert!(is_open::<Database>(&manager));
}
