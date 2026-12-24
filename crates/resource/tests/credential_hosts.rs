//! A credential with a list of hosts goes only to resources that send it to one
//! of them, whichever of the two changes last.

use std::sync::Arc;

use nebula_core::{CredentialKey, ScopeLevel, credential_key, scope::Scope};
use nebula_credential::{
    AllowedHosts, CredentialGuard, CredentialGuardMetadata, CredentialId, ErasedCredentialGuard,
    TenantScope,
};
use nebula_expression::ExpressionEngine;
use nebula_resource::{
    AcquireOptions, Component, CredentialSlotInstall, CredentialUnavailableReason, Error,
    ErrorKind, KindActivator, Manager, Metadata, Provider, RegisterRequest, Resident,
    ResidentConfig, Resource, ResourceConfig, ResourceConfigInput, ResourceContext,
    ResourceFactory, ResourceGuard, SlotBinding, SlotCell, SlotIdentity, SlotInstallError,
    SlotUpdate, kind,
    resource::HasCredentialSlots,
    topology::{self, resident::ResidentProvider},
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

/// Where the settings of a [`Mailbox`] send its credential.
#[derive(Clone, nebula_schema::Schema, serde::Deserialize)]
struct MailConfig {
    /// `None` when the settings do not say.
    hosts: Option<Vec<String>>,
}

impl ResourceConfig for MailConfig {
    fn fingerprint(&self) -> u64 {
        nebula_resource::ConfigFingerprint::new()
            .field("hosts", &self.hosts)
            .finish()
    }

    fn credential_hosts(&self, slot: &str) -> Option<Vec<String>> {
        assert_eq!(slot, "login");
        self.hosts.clone()
    }
}

fn sends_to<const N: usize>(hosts: [&str; N]) -> MailConfig {
    MailConfig {
        hosts: Some(hosts.map(str::to_owned).into()),
    }
}

const DOES_NOT_SAY: MailConfig = MailConfig { hosts: None };

struct Login(u64);

impl zeroize::Zeroize for Login {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

impl Component for Login {
    type Kind = kind::Credential;
    type Config = ();

    const KEY: &'static str = "mail.login";

    fn metadata() -> Metadata {
        Metadata::new(nebula_credential::metadata_name!("mail.login"), "")
    }
}

#[derive(Resource)]
struct Mailbox {
    #[credential(key = "login")]
    login: SlotCell<CredentialGuard<Login>>,
}

impl Component for Mailbox {
    type Kind = kind::Resource;
    type Config = MailConfig;

    const KEY: &'static str = "mail.box";

    fn metadata() -> Metadata {
        Metadata::new(nebula_resource::metadata_name!("mail.box"), "")
    }
}

#[async_trait::async_trait]
impl Provider for Mailbox {
    /// The epoch of the login it was opened with.
    type Instance = u64;
    type Topology = Resident<Self>;

    async fn create(&self, _: &MailConfig, _: &ResourceContext) -> Result<u64, Error> {
        Ok(self.login.load().map_or(0, |login| login.0))
    }
}

impl ResidentProvider for Mailbox {}

/// A [`Mailbox`] whose author wrote the slots by hand and shows nothing of what
/// they hold.
struct Opaque {
    login: SlotCell<CredentialGuard<Login>>,
}

impl HasCredentialSlots for Opaque {
    fn credential_slot_epoch(&self) -> u64 {
        self.login.generation()
    }

    fn declares_credential_slots() -> bool {
        true
    }

    fn credential_slot_names() -> &'static [&'static str] {
        &["login"]
    }

    fn install_credential_slot(
        &self,
        _: &str,
        guard: ErasedCredentialGuard,
    ) -> Result<SlotUpdate, SlotInstallError> {
        let metadata = guard.metadata().clone();
        let guard = guard
            .into_typed::<Login>()
            .map_err(|_| SlotInstallError::CredentialTypeMismatch)?;
        self.login.install_projected(metadata, Arc::new(guard))
    }
}

impl nebula_core::DeclaresDependencies for Opaque {
    fn dependencies() -> nebula_core::Dependencies {
        <Mailbox as nebula_core::DeclaresDependencies>::dependencies()
    }
}

impl Component for Opaque {
    type Kind = kind::Resource;
    type Config = MailConfig;

    const KEY: &'static str = "mail.opaque";

    fn metadata() -> Metadata {
        Metadata::new(nebula_resource::metadata_name!("mail.opaque"), "")
    }
}

#[async_trait::async_trait]
impl Provider for Opaque {
    type Instance = u64;
    type Topology = Resident<Self>;

    async fn create(&self, _: &MailConfig, _: &ResourceContext) -> Result<u64, Error> {
        Ok(0)
    }
}

impl ResidentProvider for Opaque {}

fn key() -> CredentialKey {
    credential_key!("mail.login")
}

fn owner() -> TenantScope {
    TenantScope::new("org", "workspace")
}

fn identity() -> SlotIdentity {
    SlotIdentity::from_bindings([("login", key().as_str())])
}

/// The material of `credential` at `epoch`, limited to `hosts` unless that is
/// empty.
fn material(credential: CredentialId, epoch: u64, hosts: &[&str]) -> ErasedCredentialGuard {
    let mut metadata =
        CredentialGuardMetadata::new(credential, key(), epoch, epoch).with_scope(owner());
    if !hosts.is_empty() {
        metadata = metadata.with_allowed_hosts(AllowedHosts::parse(hosts).expect("hosts"));
    }
    ErasedCredentialGuard::from_typed(CredentialGuard::new(Login(epoch)), metadata)
}

/// The slot a refusal names, or the error if it is another one.
fn refused_slot(error: Error) -> Result<String, Error> {
    let reason = CredentialUnavailableReason::HostNotAllowed;
    match error.credential_slot() {
        Some(slot) if *error.kind() == (ErrorKind::CredentialUnavailable { reason }) => {
            Ok(slot.to_owned())
        },
        _ => Err(error),
    }
}

/// Registers a stored row of the kind of `factory`, as the engine does.
async fn register(
    factory: impl ResourceFactory,
    manager: &Manager,
    config: &MailConfig,
    guard: ErasedCredentialGuard,
) -> Result<(), Error> {
    let expr_engine = ExpressionEngine::new();
    let request = RegisterRequest {
        config: ResourceConfigInput::data(match &config.hosts {
            Some(hosts) => json!({ "hosts": hosts }),
            None => json!({}),
        }),
        expr_engine: &expr_engine,
        slot_bindings: vec![SlotBinding {
            slot_name: "login".to_owned(),
            credential_key: key(),
            credential_id: None,
            credential_scope: None,
        }],
        slot_installs: vec![CredentialSlotInstall {
            slot_name: "login".to_owned(),
            guard,
        }],
        scope: ScopeLevel::Global,
        recovery_gate: None,
        topology: None,
        resilience_override: None,
        row_id: None,
        limit_key: None,
    };
    factory
        .register(manager, request, &identity())
        .await
        .map(drop)
}

fn mailbox() -> impl ResourceFactory {
    KindActivator::<Mailbox, _, _>::new(
        || Mailbox {
            login: SlotCell::empty(),
        },
        topology::fixed(|| Resident::new(ResidentConfig::default())),
    )
}

fn opaque() -> impl ResourceFactory {
    KindActivator::<Opaque, _, _>::new(
        || Opaque {
            login: SlotCell::empty(),
        },
        topology::fixed(|| Resident::new(ResidentConfig::default())),
    )
}

/// A registered row of [`Mailbox`].
struct Row {
    manager: Arc<Manager>,
    credential: CredentialId,
}

impl Row {
    async fn new(config: &MailConfig, hosts: &[&str]) -> Self {
        let (manager, credential) = (Arc::new(Manager::new()), CredentialId::new());
        register(mailbox(), &manager, config, material(credential, 1, hosts))
            .await
            .expect("register");
        Self {
            manager,
            credential,
        }
    }

    /// Puts the material of `epoch`, limited to `hosts`, into the row.
    fn install(&self, epoch: u64, hosts: &[&str]) -> Result<SlotUpdate, Error> {
        let (resource, scope) = (nebula_resource::key_of::<Mailbox>(), ScopeLevel::Global);
        let ticket = self
            .manager
            .credential_gate_ticket(&resource, &scope, &identity())
            .expect("the row is registered");
        self.manager.install_credential_row(
            &resource,
            &scope,
            &identity(),
            "login",
            ticket,
            material(self.credential, epoch, hosts),
        )
    }

    fn reload(&self, config: MailConfig) -> Result<(), Error> {
        self.manager
            .reload_config::<Mailbox>(config, &ScopeLevel::Global)
            .map(drop)
    }

    async fn acquire(&self) -> Result<ResourceGuard<Mailbox>, Error> {
        let ctx = ResourceContext::minimal(Scope::default(), CancellationToken::new());
        self.manager
            .acquire_for_identity::<Mailbox>(&ctx, &AcquireOptions::default(), &identity())
            .await
    }

    /// The epoch of the login the row serves, or why it serves none.
    async fn serves(&self) -> Result<u64, CredentialUnavailableReason> {
        match self.acquire().await {
            Ok(mailbox) => Ok(*mailbox),
            Err(error) => match error.kind() {
                ErrorKind::CredentialUnavailable { reason } => Err(*reason),
                _ => panic!("{error}"),
            },
        }
    }
}

fn installed(update: Result<SlotUpdate, Error>) {
    assert_eq!(update.expect("on the list"), SlotUpdate::Installed);
}

const HOST_NOT_ALLOWED: Result<u64, CredentialUnavailableReason> =
    Err(CredentialUnavailableReason::HostNotAllowed);

#[tokio::test]
async fn a_row_registers_only_if_the_credential_may_go_where_it_sends_it() {
    let limited: &[&str] = &["imap.example.com", "*.example.org"];
    for (hosts, config, registers) in [
        (limited, sends_to(["imap.example.com"]), true),
        (
            limited,
            sends_to(["IMAP.example.com", "a.example.org"]),
            true,
        ),
        (limited, sends_to(["evil.example"]), false),
        (
            limited,
            sends_to(["imap.example.com", "evil.example"]),
            false,
        ),
        (limited, sends_to(["example.org"]), false),
        // A host is a name or an address, nothing around it.
        (limited, sends_to(["imap.example.com:993"]), false),
        (limited, sends_to([]), true),
        (limited, DOES_NOT_SAY, false),
        (&[], DOES_NOT_SAY, true),
        (&[], sends_to(["evil.example"]), true),
    ] {
        let manager = Manager::new();
        let guard = material(CredentialId::new(), 1, hosts);
        let registered = register(mailbox(), &manager, &config, guard).await;
        assert_eq!(
            registered.is_ok(),
            registers,
            "{hosts:?} {:?}",
            config.hosts
        );
        assert_eq!(
            manager.contains(&nebula_resource::key_of::<Mailbox>()),
            registers
        );
        if let Err(error) = registered {
            let detail = error.detail().expect("the record of a node says why");
            assert!(!detail.contains("example"), "{detail}");
            assert_eq!(refused_slot(error).expect("the refusal"), "login");
        }
    }
}

/// Nothing tells the manager later what such a slot holds, so a limited
/// credential does not get in.
#[tokio::test]
async fn a_resource_that_does_not_show_its_slots_takes_no_limited_credential() {
    let config = sends_to(["imap.example.com"]);
    let register_with = async |hosts: &[&str]| {
        let guard = material(CredentialId::new(), 1, hosts);
        register(opaque(), &Manager::new(), &config, guard).await
    };
    register_with(&[]).await.expect("no list");
    let refused = register_with(&["imap.example.com"])
        .await
        .expect_err("limited");
    assert_eq!(refused_slot(refused).expect("the refusal"), "login");
}

#[tokio::test]
async fn new_settings_do_not_take_a_credential_elsewhere() {
    let row = Row::new(&sends_to(["imap.example.com"]), &["*.example.com"]).await;
    for config in [sends_to(["evil.example"]), DOES_NOT_SAY] {
        let refused = row.reload(config).expect_err("not on the list");
        assert_eq!(refused_slot(refused).expect("the refusal"), "login");
    }
    assert_eq!(row.serves().await, Ok(1), "on its old settings");
    row.reload(sends_to(["mail.example.com"]))
        .expect("on the list");
    assert_eq!(row.serves().await, Ok(1));
}

#[tokio::test]
async fn a_new_list_stops_a_running_row_and_a_wider_one_starts_it_again() {
    let row = Row::new(&sends_to(["imap.example.com"]), &[]).await;
    let lease = row.acquire().await.expect("a lease");

    let refused = row
        .install(2, &["other.example.com"])
        .expect_err("not on the list");
    assert_eq!(refused_slot(refused).expect("the refusal"), "login");
    assert!(lease.is_closing(), "work that runs is told to stop");
    assert_eq!(row.serves().await, HOST_NOT_ALLOWED);
    // The same answer again changes nothing.
    row.install(2, &["other.example.com"])
        .expect_err("still not on the list");
    assert_eq!(row.serves().await, HOST_NOT_ALLOWED);

    installed(row.install(3, &["*.example.com"]));
    assert_eq!(row.serves().await, Ok(3));
}

/// The credential did not change, the settings did: its material is still the
/// one that was refused.
#[tokio::test]
async fn a_stopped_row_starts_again_when_its_settings_change() {
    let row = Row::new(&sends_to(["imap.example.com"]), &[]).await;
    row.install(2, &["mail.example.com"])
        .expect_err("not on the list");

    row.reload(sends_to(["mail.example.com"]))
        .expect("the material the row holds has no list");
    assert_eq!(
        row.serves().await,
        HOST_NOT_ALLOWED,
        "still the old material"
    );
    installed(row.install(2, &["mail.example.com"]));
    assert_eq!(row.serves().await, Ok(2));
}

/// A slow reader of the credential comes with a list its owner has replaced.
#[tokio::test]
async fn an_outdated_list_does_not_stop_a_row() {
    let row = Row::new(&sends_to(["imap.example.com"]), &[]).await;
    installed(row.install(3, &["imap.example.com"]));
    assert_eq!(
        row.install(2, &["other.example.com"]).expect("ignored"),
        SlotUpdate::Stale {
            current_material_epoch: 3
        }
    );
    assert_eq!(row.serves().await, Ok(3));
}

#[cfg(feature = "rotation")]
mod fan_out {
    use std::{future::Future, pin::Pin, sync::Mutex, time::Duration};

    use nebula_credential::{
        Capabilities, CredentialEvent, CredentialSlotResolveError, CredentialSlotResolver,
    };
    use nebula_eventbus::EventBus;
    use nebula_resource::{Bind, ResourceFanoutDriver, ResourceFanoutIndex};

    use super::*;

    /// What the credential store holds: the epoch and the list.
    struct Store(Mutex<(u64, Vec<&'static str>)>);

    impl CredentialSlotResolver for Store {
        fn resolve_slot<'a>(
            &'a self,
            _: &'a TenantScope,
            credential_id: CredentialId,
            _: CredentialKey,
            _: Capabilities,
            _: CancellationToken,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<ErasedCredentialGuard, CredentialSlotResolveError>>
                    + Send
                    + 'a,
            >,
        > {
            let (epoch, hosts) = self.0.lock().expect("store").clone();
            Box::pin(async move { Ok(material(credential_id, epoch, &hosts)) })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_list_that_changes_in_the_store_reaches_a_running_row() {
        let row = Row::new(&sends_to(["imap.example.com"]), &[]).await;
        assert_eq!(row.serves().await, Ok(1));
        let index = Arc::new(ResourceFanoutIndex::new());
        index.bind_with_context(
            row.credential,
            Bind {
                resource_key: nebula_resource::key_of::<Mailbox>(),
                scope: ScopeLevel::Global,
                slot_name: "login".to_owned(),
                slot_identity: identity(),
            },
            owner(),
            key(),
        );
        let store = Arc::new(Store(Mutex::new((1, Vec::new()))));
        let bus = Arc::new(EventBus::new(16));
        let _driver = ResourceFanoutDriver::try_spawn(
            index,
            Arc::clone(&row.manager),
            Some(Arc::clone(&store) as Arc<dyn CredentialSlotResolver>),
            Some(Arc::clone(&bus)),
            Arc::new(|| {}),
        )
        .expect("the driver starts");
        tokio::time::sleep(Duration::from_millis(50)).await;

        for (epoch, hosts, expected) in [
            (2, vec!["other.example.com"], HOST_NOT_ALLOWED),
            (3, vec!["imap.example.com"], Ok(3)),
        ] {
            *store.0.lock().expect("store") = (epoch, hosts);
            bus.emit(CredentialEvent::MaterialReplaced {
                credential_id: row.credential,
                scope: owner(),
                credential_key: key(),
            });
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(row.serves().await, expected);
        }
    }

    /// The row is suspended and stays so until a person acts. A scan that finds
    /// it like this, every half minute, has nothing to complain about.
    #[tokio::test]
    async fn a_row_that_refuses_the_list_is_settled() {
        let row = Row::new(&sends_to(["imap.example.com"]), &[]).await;
        let index = ResourceFanoutIndex::new();
        index.bind_with_context(
            row.credential,
            Bind {
                resource_key: nebula_resource::key_of::<Mailbox>(),
                scope: ScopeLevel::Global,
                slot_name: "login".to_owned(),
                slot_identity: identity(),
            },
            owner(),
            key(),
        );
        let store = Store(Mutex::new((2, vec!["other.example.com"])));
        for _ in 0..2 {
            let outcome = index
                .dispatch_material_replacement(
                    row.credential,
                    &owner(),
                    &key(),
                    &store,
                    &row.manager,
                )
                .await;
            assert_eq!((outcome.success(), outcome.dispatched()), (1, 1));
            assert_eq!(row.serves().await, HOST_NOT_ALLOWED);
        }
    }
}
