//! One credential refresh reaches many rows. A row whose refresh hook is slow
//! or fails must not keep the other rows waiting, nor stay out of service
//! itself once its hook ended.
#![cfg(feature = "rotation")]

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nebula_core::{CredentialKey, ScopeLevel, credential_key, scope::Scope};
use nebula_credential::{
    Capabilities, CredentialEvent, CredentialGuard, CredentialGuardMetadata, CredentialId,
    CredentialSlotResolveError, CredentialSlotResolver, ErasedCredentialGuard, TenantScope,
};
use nebula_eventbus::EventBus;
use nebula_resource::{
    AcquireOptions, Bind, Component, CredentialRefresh, Error, ErrorKind, Manager, Metadata,
    Provider, RegistrationSpec, Resident, ResidentConfig, Resource, ResourceConfig,
    ResourceContext, ResourceFanoutDriver, ResourceFanoutIndex, ResourceGuard, SlotCell,
    SlotIdentity, kind, topology::resident::ResidentProvider,
};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// Longer than anything here should take, far shorter than a hook's budget.
const SOON: Duration = Duration::from_secs(5);

#[derive(Clone, nebula_schema::Schema, serde::Deserialize)]
struct NoConfig;

impl ResourceConfig for NoConfig {
    fn fingerprint(&self) -> u64 {
        0
    }
}

struct Login(u64);

impl zeroize::Zeroize for Login {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

impl Component for Login {
    type Kind = kind::Credential;
    type Config = ();

    const KEY: &'static str = "fanout.login";

    fn metadata() -> Metadata {
        Metadata::new(nebula_credential::metadata_name!("fanout.login"), "")
    }
}

/// How a row's refresh hook behaves.
#[derive(Clone)]
enum Hook {
    Prompt,
    /// Parks until a permit is released.
    Slow(Arc<Semaphore>),
    Failing,
}

/// Its master remembers the secret it was built from.
#[derive(Resource)]
struct Backend {
    #[credential(key = "db")]
    db: SlotCell<CredentialGuard<Login>>,
    hook: Hook,
    hooks: Arc<AtomicUsize>,
}

impl Backend {
    fn secret(&self) -> u64 {
        self.db.load().map_or(0, |login| login.0)
    }
}

impl Component for Backend {
    type Kind = kind::Resource;
    type Config = NoConfig;

    const KEY: &'static str = "fanout.rows";

    fn metadata() -> Metadata {
        Metadata::new(nebula_resource::metadata_name!("fanout.rows"), "")
    }
}

#[async_trait::async_trait]
impl Provider for Backend {
    type Instance = AtomicU64;
    type Topology = Resident<Self>;

    async fn create(&self, _: &NoConfig, _: &ResourceContext) -> Result<AtomicU64, Error> {
        Ok(self.secret().into())
    }

    async fn on_credential_refresh(
        &self,
        _: &str,
        master: &AtomicU64,
    ) -> Result<CredentialRefresh, Error> {
        self.hooks.fetch_add(1, Ordering::SeqCst);
        match &self.hook {
            Hook::Prompt => {},
            Hook::Slow(release) => release.acquire().await.expect("open").forget(),
            Hook::Failing => return Err(Error::transient("the backend did not answer")),
        }
        master.store(self.secret(), Ordering::SeqCst);
        Ok(CredentialRefresh::Applied)
    }
}

impl ResidentProvider for Backend {}

/// A credential store that answers every credential with the live epoch, the
/// secret being that epoch.
struct Store(AtomicU64);

type ResolveFuture<'a> = Pin<
    Box<dyn Future<Output = Result<ErasedCredentialGuard, CredentialSlotResolveError>> + Send + 'a>,
>;

impl CredentialSlotResolver for Store {
    fn resolve_slot<'a>(
        &'a self,
        scope: &'a TenantScope,
        credential_id: CredentialId,
        expected_key: CredentialKey,
        _required_capabilities: Capabilities,
        _cancel: CancellationToken,
    ) -> ResolveFuture<'a> {
        let epoch = self.0.load(Ordering::SeqCst);
        let guard = ErasedCredentialGuard::from_typed(
            CredentialGuard::new(Login(epoch)),
            CredentialGuardMetadata::new(credential_id, expected_key, epoch, epoch)
                .with_scope(scope.clone()),
        );
        Box::pin(async move { Ok(guard) })
    }
}

/// Rows of [`Backend`] behind a running fan-out driver.
struct Rows {
    manager: Arc<Manager>,
    index: Arc<ResourceFanoutIndex>,
    store: Arc<Store>,
    bus: Arc<EventBus<CredentialEvent>>,
    driver: Mutex<Option<ResourceFanoutDriver>>,
}

fn owner() -> TenantScope {
    TenantScope::new("org", "workspace")
}

fn identity(row: &str) -> SlotIdentity {
    SlotIdentity::from_bindings([("db", row)])
}

impl Rows {
    fn new() -> Self {
        Self {
            manager: Arc::new(Manager::new()),
            index: Arc::new(ResourceFanoutIndex::new()),
            store: Arc::new(Store(AtomicU64::new(1))),
            bus: Arc::new(EventBus::new(16)),
            driver: Mutex::new(None),
        }
    }

    /// Registers a row on the current secret, binds it to `credential` and
    /// builds its master. Returns the row's hook counter.
    async fn add(&self, row: &str, credential: CredentialId, hook: Hook) -> Arc<AtomicUsize> {
        let hooks = Arc::new(AtomicUsize::new(0));
        let key = credential_key!("oauth");
        let resource = Backend {
            db: SlotCell::empty(),
            hook,
            hooks: Arc::clone(&hooks),
        };
        let guard = self
            .store
            .resolve_slot(
                &owner(),
                credential,
                key.clone(),
                Capabilities::empty(),
                CancellationToken::new(),
            )
            .await
            .expect("resolve");
        let metadata = guard.metadata().clone();
        let guard = guard.into_typed::<Login>().expect("typed guard");
        let _installed = resource
            .db
            .install_projected(metadata, Arc::new(guard))
            .expect("install");
        self.manager
            .register(RegistrationSpec {
                resource,
                config: NoConfig,
                scope: ScopeLevel::Global,
                slot_identity: identity(row),
                topology: Resident::new(ResidentConfig::default()),
                recovery_gate: None,
                rate_limit: None,
            })
            .expect("register");
        self.index.bind_with_context(
            credential,
            Bind {
                resource_key: nebula_resource::key_of::<Backend>(),
                scope: ScopeLevel::Global,
                slot_name: "db".to_owned(),
                slot_identity: identity(row),
            },
            owner(),
            key,
        );
        drop(self.acquire(row).await.expect("build the master"));
        hooks
    }

    /// Starts the driver and waits until its startup scan has nothing to do.
    async fn start(&self) {
        let driver = ResourceFanoutDriver::try_spawn(
            Arc::clone(&self.index),
            Arc::clone(&self.manager),
            Some(Arc::clone(&self.store) as Arc<dyn CredentialSlotResolver>),
            Some(Arc::clone(&self.bus)),
            None,
            Arc::new(|| {}),
        )
        .expect("the driver starts");
        *self.driver.lock().expect("driver") = Some(driver);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    /// Rotates `credential` to `epoch`.
    fn rotate(&self, credential: CredentialId, epoch: u64) {
        self.store.0.store(epoch, Ordering::SeqCst);
        self.announce(credential);
    }

    fn announce(&self, credential: CredentialId) {
        self.bus.emit(CredentialEvent::MaterialReplaced {
            credential_id: credential,
            scope: owner(),
            credential_key: credential_key!("oauth"),
        });
    }

    async fn acquire(&self, row: &str) -> Result<ResourceGuard<Backend>, Error> {
        let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
        self.manager
            .acquire_for_identity::<Backend>(&ctx, &AcquireOptions::default(), &identity(row))
            .await
    }

    /// Waits until the row serves a master logged in with `secret`. A master
    /// on any other secret than the row's live one fails the test.
    async fn serves(&self, row: &str, secret: u64) {
        tokio::time::timeout(SOON, async {
            loop {
                match self.acquire(row).await {
                    Ok(guard) if guard.load(Ordering::SeqCst) == secret => return,
                    Ok(_) => {},
                    Err(error) => assert_eq!(error.kind(), &ErrorKind::Backpressure, "{error}"),
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("row {row} does not serve secret {secret}"));
    }
}

async fn wait_for_hook(hooks: &AtomicUsize) {
    tokio::time::timeout(SOON, async {
        while hooks.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the hook starts");
}

#[tokio::test(start_paused = true)]
async fn a_slow_hook_holds_up_neither_its_siblings_nor_other_credentials() {
    let rows = Rows::new();
    let (shared, other) = (CredentialId::new(), CredentialId::new());
    let release = Arc::new(Semaphore::new(0));
    let slow_hooks = rows
        .add("slow", shared, Hook::Slow(Arc::clone(&release)))
        .await;
    rows.add("sibling", shared, Hook::Prompt).await;
    rows.add("failing", shared, Hook::Failing).await;
    rows.add("stranger", other, Hook::Prompt).await;
    rows.start().await;

    rows.rotate(shared, 2);
    wait_for_hook(&slow_hooks).await;
    rows.serves("sibling", 2).await;
    rows.serves("failing", 2).await;

    rows.rotate(other, 3);
    rows.serves("stranger", 3).await;
    assert_eq!(slow_hooks.load(Ordering::SeqCst), 1, "still in its hook");

    // The hook ends long after the driver stopped watching it; its row then
    // serves without waiting for the next periodic scan.
    release.add_permits(8);
    rows.serves("slow", 3).await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_hook_keeps_no_row_of_the_credential_out_of_service() {
    let rows = Rows::new();
    let credential = CredentialId::new();
    let failing_hooks = rows.add("failing", credential, Hook::Failing).await;
    rows.add("sibling", credential, Hook::Prompt).await;
    rows.start().await;

    rows.rotate(credential, 2);
    wait_for_hook(&failing_hooks).await;
    rows.serves("sibling", 2).await;
    // The hook could not move the old master, so a new one is built.
    rows.serves("failing", 2).await;

    // The same material again, as after a reconnect of the event stream.
    let ended = failing_hooks.load(Ordering::SeqCst);
    rows.announce(credential);
    tokio::time::sleep(Duration::from_millis(50)).await;
    rows.serves("failing", 2).await;
    rows.serves("sibling", 2).await;
    assert_eq!(
        failing_hooks.load(Ordering::SeqCst),
        ended,
        "a hook that ended is not run again for the same material"
    );
}
