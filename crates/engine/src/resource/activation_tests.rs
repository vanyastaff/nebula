use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use nebula_core::{
    CredentialKey, DeclaresDependencies, Dependencies, ResourceKey,
    dependencies::{SlotField, SlotKind},
};
use nebula_resource::{
    KindActivator, Resident, ResourceContext, ResourceEvent,
    error::Error as ResourceError,
    resource::{Metadata, Provider, ResourceConfig},
    topology::resident,
};
use nebula_storage::inmem::InMemoryResourceStore;

use super::*;

// ── Test resources ─────────────────────────────────────────────────────────

#[derive(Clone, Debug, serde::Deserialize, nebula_schema::Schema)]
pub(crate) struct LabelConfig {
    #[serde(default = "String::new")]
    #[property(input(default = ""))]
    label: String,
}

impl ResourceConfig for LabelConfig {
    fn validate(&self) -> Result<(), ResourceError> {
        if self.label.is_empty() {
            return Err(ResourceError::permanent("label must not be empty"));
        }
        Ok(())
    }

    fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.label.hash(&mut hasher);
        hasher.finish()
    }

    /// Every slot is sent to the host named by the label.
    fn credential_hosts(&self, _slot: &str) -> Option<Vec<String>> {
        Some(vec![self.label.clone()])
    }
}

#[derive(Clone)]
pub(crate) struct Plain;

impl nebula_resource::Component for Plain {
    type Kind = nebula_resource::kind::Resource;
    type Config = LabelConfig;

    const KEY: &'static str = "activation.plain";

    fn metadata() -> Metadata {
        Metadata::new(
            nebula_resource::metadata_name!("activation.plain"),
            String::new(),
        )
    }
}

#[async_trait::async_trait]
impl Provider for Plain {
    type Instance = Arc<AtomicU64>;
    type Topology = Resident<Self>;

    async fn create(
        &self,
        _config: &LabelConfig,
        _ctx: &ResourceContext,
    ) -> Result<Arc<AtomicU64>, ResourceError> {
        Ok(Arc::new(AtomicU64::new(1)))
    }
}

nebula_resource::no_credential_slots!(Plain);

impl DeclaresDependencies for Plain {
    fn dependencies() -> Dependencies {
        Dependencies::new()
    }
}

impl resident::ResidentProvider for Plain {
    fn is_alive_sync(&self, _runtime: &Arc<AtomicU64>) -> bool {
        true
    }
}

/// Names an account credential slot (`billing`) it does not declare.
#[derive(Clone)]
struct Misnamed;

impl nebula_resource::Component for Misnamed {
    type Kind = nebula_resource::kind::Resource;
    type Config = LabelConfig;

    const KEY: &'static str = "activation.misnamed";

    fn metadata() -> Metadata {
        Metadata::new(
            nebula_resource::metadata_name!("activation.misnamed"),
            String::new(),
        )
    }
}

#[async_trait::async_trait]
impl Provider for Misnamed {
    type Instance = Arc<AtomicU64>;
    type Topology = Resident<Self>;

    async fn create(
        &self,
        _config: &LabelConfig,
        _ctx: &ResourceContext,
    ) -> Result<Arc<AtomicU64>, ResourceError> {
        Ok(Arc::new(AtomicU64::new(1)))
    }

    fn resilience() -> nebula_resource::rate_limit::ResiliencePolicy {
        nebula_resource::rate_limit::ResiliencePolicy::new().account_credential("billing")
    }
}

nebula_resource::no_credential_slots!(Misnamed);

impl DeclaresDependencies for Misnamed {
    fn dependencies() -> Dependencies {
        Dependencies::new()
    }
}

impl resident::ResidentProvider for Misnamed {
    fn is_alive_sync(&self, _runtime: &Arc<AtomicU64>) -> bool {
        true
    }
}

/// One credential slot a row may leave unbound.
#[derive(nebula_resource::Resource)]
struct OptionalToken {
    #[credential(key = "token", optional)]
    token: nebula_resource::CredentialSlot<nebula_credential::BearerTokenCredential>,
}

impl nebula_resource::Component for OptionalToken {
    type Kind = nebula_resource::kind::Resource;
    type Config = LabelConfig;

    const KEY: &'static str = "activation.optional";

    fn metadata() -> Metadata {
        Metadata::new(
            nebula_resource::metadata_name!("activation.optional"),
            String::new(),
        )
    }
}

#[async_trait::async_trait]
impl Provider for OptionalToken {
    type Instance = ();
    type Topology = Resident<Self>;

    async fn create(
        &self,
        _config: &LabelConfig,
        _ctx: &ResourceContext,
    ) -> Result<(), ResourceError> {
        Ok(())
    }
}

impl resident::ResidentProvider for OptionalToken {}

const AUTH_SLOT: &str = "auth";

/// One credential slot, with the complete projection contract rotation
/// needs (a derived resource gets the same from `#[derive(Resource)]`).
#[derive(Clone)]
struct Slotted {
    auth: Arc<nebula_resource::SlotCell<nebula_credential::CredentialGuard<String>>>,
}

impl Slotted {
    fn new() -> Self {
        Self {
            auth: Arc::new(nebula_resource::SlotCell::empty()),
        }
    }
}

impl nebula_resource::Component for Slotted {
    type Kind = nebula_resource::kind::Resource;
    type Config = LabelConfig;

    const KEY: &'static str = "activation.slotted";

    fn metadata() -> Metadata {
        Metadata::new(
            nebula_resource::metadata_name!("activation.slotted"),
            String::new(),
        )
    }
}

#[async_trait::async_trait]
impl Provider for Slotted {
    type Instance = Arc<AtomicU64>;
    type Topology = Resident<Self>;

    async fn create(
        &self,
        _config: &LabelConfig,
        _ctx: &ResourceContext,
    ) -> Result<Arc<AtomicU64>, ResourceError> {
        Ok(Arc::new(AtomicU64::new(1)))
    }
}

impl DeclaresDependencies for Slotted {
    fn dependencies() -> Dependencies {
        Dependencies::new().slot_field(SlotField {
            slot_key: AUTH_SLOT,
            default_id: AUTH_SLOT,
            kind: SlotKind::Credential {
                type_id: std::any::TypeId::of::<()>(),
                type_name: "test-credential",
                key: CredentialKey::new("auth").expect("valid credential key"),
            },
            required: true,
            lazy: false,
            purpose: None,
        })
    }
}

impl nebula_resource::HasCredentialSlots for Slotted {
    fn credential_slot_epoch(&self) -> u64 {
        self.auth.generation()
    }

    fn declares_credential_slots() -> bool {
        true
    }

    fn credential_slot_names() -> &'static [&'static str] {
        &[AUTH_SLOT]
    }

    fn supports_credential_slot_projection(&self, slot: &str) -> bool {
        slot == AUTH_SLOT
    }

    fn credential_slot_metadata(
        &self,
        slot: &str,
    ) -> Option<nebula_credential::CredentialGuardMetadata> {
        (slot == AUTH_SLOT)
            .then(|| self.auth.projection_metadata())
            .flatten()
    }

    fn credential_slot_projection(
        &self,
        slot: &str,
    ) -> Option<(u64, Option<nebula_credential::CredentialGuardMetadata>)> {
        (slot == AUTH_SLOT).then(|| self.auth.projection_snapshot())
    }

    fn install_credential_slot_at_generation(
        &self,
        slot: &str,
        guard: nebula_credential::ErasedCredentialGuard,
        expected_generation: u64,
    ) -> Result<nebula_resource::SlotUpdate, nebula_resource::SlotInstallError> {
        let (metadata, guard) = typed(slot, guard)?;
        self.auth
            .install_projected_at_generation(expected_generation, metadata, guard)
    }

    fn fence_credential_slot_at_generation(
        &self,
        slot: &str,
        expected_generation: u64,
        fence: &mut dyn FnMut(),
    ) -> Result<(), nebula_resource::SlotInstallError> {
        if slot != AUTH_SLOT {
            return Err(nebula_resource::SlotInstallError::UnknownSlot);
        }
        self.auth
            .fence_projection_at_generation(expected_generation, fence)
    }

    fn install_credential_slot(
        &self,
        slot: &str,
        guard: nebula_credential::ErasedCredentialGuard,
    ) -> Result<nebula_resource::SlotUpdate, nebula_resource::SlotInstallError> {
        let (metadata, guard) = typed(slot, guard)?;
        self.auth.install_projected(metadata, guard)
    }

    fn revoke_credential_slot(
        &self,
        slot: &str,
    ) -> Result<nebula_resource::SlotUpdate, nebula_resource::SlotInstallError> {
        if slot != AUTH_SLOT {
            return Err(nebula_resource::SlotInstallError::UnknownSlot);
        }
        Ok(self.auth.revoke())
    }
}

/// The `auth` slot's guard, typed, with the metadata it was projected with.
fn typed(
    slot: &str,
    guard: nebula_credential::ErasedCredentialGuard,
) -> Result<
    (
        nebula_credential::CredentialGuardMetadata,
        Arc<nebula_credential::CredentialGuard<String>>,
    ),
    nebula_resource::SlotInstallError,
> {
    if slot != AUTH_SLOT {
        return Err(nebula_resource::SlotInstallError::UnknownSlot);
    }
    let metadata = guard.metadata().clone();
    let guard = guard
        .into_typed::<String>()
        .map_err(|_| nebula_resource::SlotInstallError::CredentialTypeMismatch)?;
    Ok((metadata, Arc::new(guard)))
}

impl resident::ResidentProvider for Slotted {
    fn is_alive_sync(&self, _runtime: &Arc<AtomicU64>) -> bool {
        true
    }
}

/// Answers every credential with the scripted outcome (by default a
/// refusal), a `(material_epoch, revision)` for a guard, and counts the
/// attempts.
struct ScriptedResolver {
    calls: AtomicUsize,
    outcome: std::sync::Mutex<Result<(u64, u64), CredentialSlotResolveError>>,
    /// Never answer, as a stalled credential backend.
    stall: std::sync::atomic::AtomicBool,
    /// Answer the calls before this one, then stall.
    stall_from: AtomicUsize,
    /// Lets one stalled call answer after all.
    resume: tokio::sync::Notify,
    /// Also expose the head-only availability observer, answering from the
    /// same script.
    observes: std::sync::atomic::AtomicBool,
    observations: AtomicUsize,
    /// The material a blocked credential is observed at.
    blocked_material: std::sync::Mutex<(u64, u64)>,
    /// The use revision `Open` answers carry (a usable credential, and one
    /// awaiting reauthentication) and guards are projected at; `None` models
    /// an adapter that reports none.
    admission: std::sync::Mutex<Option<u64>>,
    /// Fails every projection, whatever the observer answers.
    projection_failure: std::sync::Mutex<Option<CredentialSlotResolveError>>,
    /// The hosts projected guards may be sent to.
    hosts: std::sync::Mutex<Option<nebula_credential::AllowedHosts>>,
}

impl Default for ScriptedResolver {
    fn default() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            outcome: std::sync::Mutex::new(Err(CredentialSlotResolveError::NotFound)),
            stall: std::sync::atomic::AtomicBool::new(false),
            stall_from: AtomicUsize::new(usize::MAX),
            resume: tokio::sync::Notify::new(),
            observes: std::sync::atomic::AtomicBool::new(false),
            observations: AtomicUsize::new(0),
            blocked_material: std::sync::Mutex::new((1, 1)),
            admission: std::sync::Mutex::new(None),
            projection_failure: std::sync::Mutex::new(None),
            hosts: std::sync::Mutex::new(None),
        }
    }
}

impl CredentialAvailabilityObserver for ScriptedResolver {
    fn observe_availability<'a>(
        &'a self,
        _scope: &'a TenantScope,
        _credential_id: CredentialId,
        _expected_key: CredentialKey,
        _cancel: CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        nebula_credential::CredentialAvailabilityObservation,
                        CredentialObserveError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        use nebula_credential::CredentialAvailabilityObservation;
        self.observations.fetch_add(1, Ordering::SeqCst);
        let (blocked_epoch, blocked_revision) = *self.blocked_material.lock().unwrap();
        let at_block = |availability| {
            Ok(CredentialAvailabilityObservation::new(
                blocked_epoch,
                blocked_revision,
                availability,
            ))
        };
        let admission = *self.admission.lock().unwrap();
        let open = |observation: CredentialAvailabilityObservation| match admission {
            Some(admission_epoch) => observation.with_admission_epoch(admission_epoch),
            None => observation,
        };
        let observation = match *self.outcome.lock().unwrap() {
            Ok((material_epoch, revision)) => Ok(open(CredentialAvailabilityObservation::new(
                material_epoch,
                revision,
                CredentialAvailability::Available,
            ))),
            Err(CredentialSlotResolveError::ReauthRequired) => at_block(
                CredentialAvailability::Blocked(CredentialBlock::ReauthRequired),
            )
            .map(open),
            Err(CredentialSlotResolveError::OperationBlocked { operation }) => at_block(
                CredentialAvailability::Blocked(CredentialBlock::OperationInFlight { operation }),
            ),
            Err(CredentialSlotResolveError::RefreshInFlight { .. }) => {
                at_block(CredentialAvailability::RefreshInFlight)
            },
            Err(CredentialSlotResolveError::NotFound | CredentialSlotResolveError::Revoked) => {
                Err(CredentialObserveError::Absent)
            },
            Err(_) => Err(CredentialObserveError::Unavailable),
        };
        Box::pin(async move { observation })
    }
}

impl ScriptedResolver {
    fn answer(&self, outcome: Result<(u64, u64), CredentialSlotResolveError>) {
        *self.outcome.lock().unwrap() = outcome;
    }

    /// Replaces the material, limited to `hosts`.
    fn limit_to(&self, material_epoch: u64, hosts: &[&str]) {
        *self.hosts.lock().unwrap() =
            Some(nebula_credential::AllowedHosts::parse(hosts).expect("hosts"));
        self.answer(Ok((material_epoch, material_epoch)));
    }

    /// Moves the use revision, as a backend does on every close-use write.
    fn admit_at(&self, admission_epoch: u64) {
        *self.admission.lock().unwrap() = Some(admission_epoch);
    }
}

impl CredentialSlotResolver for ScriptedResolver {
    fn resolve_slot<'a>(
        &'a self,
        scope: &'a TenantScope,
        credential_id: CredentialId,
        expected_key: CredentialKey,
        _required_capabilities: Capabilities,
        _cancel: CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        nebula_credential::ErasedCredentialGuard,
                        CredentialSlotResolveError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let admission = *self.admission.lock().unwrap();
        let hosts = self.hosts.lock().unwrap().clone();
        let answer = match *self.projection_failure.lock().unwrap() {
            Some(failure) => Err(failure),
            None => *self.outcome.lock().unwrap(),
        };
        let outcome = answer.map(|(material_epoch, revision)| {
            let metadata = nebula_credential::CredentialGuardMetadata::new(
                credential_id,
                expected_key,
                material_epoch,
                revision,
            );
            let metadata = match admission {
                Some(admission_epoch) => metadata.with_admission_epoch(admission_epoch),
                None => metadata,
            };
            let metadata = match hosts {
                Some(hosts) => metadata.with_allowed_hosts(hosts),
                None => metadata,
            };
            nebula_credential::ErasedCredentialGuard::from_typed(
                nebula_credential::CredentialGuard::new(String::from("secret")),
                // Owner-qualified, as a production resolver stamps it.
                metadata.with_scope(scope.durable_owner_scope()),
            )
        });
        let stall =
            self.stall.load(Ordering::SeqCst) || call >= self.stall_from.load(Ordering::SeqCst);
        Box::pin(async move {
            if stall {
                self.resume.notified().await;
            }
            outcome
        })
    }

    fn as_availability_observer(&self) -> Option<&dyn CredentialAvailabilityObserver> {
        self.observes
            .load(Ordering::SeqCst)
            .then_some(self as &dyn CredentialAvailabilityObserver)
    }
}

// ── Fixture ────────────────────────────────────────────────────────────────

pub(crate) fn registrars() -> ResourceActivatorRegistry {
    let mut registrars = ResourceActivatorRegistry::new();
    registrars
        .insert(
            "activation.plain",
            Arc::new(KindActivator::<Plain, _, _>::new(
                || Plain,
                nebula_resource::topology::fixed(|| {
                    Resident::<Plain>::new(resident::config::Config::default())
                }),
            )),
        )
        .expect("plain resource admits");
    registrars
        .insert(
            "activation.slotted",
            Arc::new(KindActivator::<Slotted, _, _>::new(
                Slotted::new,
                nebula_resource::topology::fixed(|| {
                    Resident::<Slotted>::new(resident::config::Config::default())
                }),
            )),
        )
        .expect("slotted resource admits");
    registrars
        .insert(
            "activation.optional",
            Arc::new(KindActivator::<OptionalToken, _, _>::new(
                || OptionalToken {
                    token: nebula_resource::SlotCell::empty(),
                },
                nebula_resource::topology::fixed(|| {
                    Resident::<OptionalToken>::new(resident::config::Config::default())
                }),
            )),
        )
        .expect("optional resource admits");
    registrars
        .insert(
            "activation.misnamed",
            Arc::new(KindActivator::<Misnamed, _, _>::new(
                || Misnamed,
                nebula_resource::topology::fixed(|| {
                    Resident::<Misnamed>::new(resident::config::Config::default())
                }),
            )),
        )
        .expect("misnamed resource admits");
    registrars
}

struct Fixture {
    store: Arc<InMemoryResourceStore>,
    activator: StoredResourceActivator,
    registrars: ResourceActivatorRegistry,
    manager: Arc<Manager>,
    expr_engine: ExpressionEngine,
    resolver: Arc<ScriptedResolver>,
    scope: Scope,
    cancel: CancellationToken,
    /// Attached to `manager`, as the engine attaches its index.
    #[cfg(feature = "rotation")]
    fanout: Arc<nebula_resource::ResourceFanoutIndex>,
    /// Activate as the engine does while a fan-out driver reconciles
    /// `fanout`; the test spawns that driver itself.
    #[cfg(feature = "rotation")]
    live_fanout: bool,
    /// The driver's credential bus: it runs while the bus lives.
    #[cfg(feature = "rotation")]
    credential_events: Arc<nebula_eventbus::EventBus<nebula_credential::CredentialEvent>>,
}

impl Fixture {
    fn new() -> Self {
        let store = Arc::new(InMemoryResourceStore::new());
        let manager = Arc::new(Manager::new());
        #[cfg(feature = "rotation")]
        let fanout = Arc::new(nebula_resource::ResourceFanoutIndex::new());
        #[cfg(feature = "rotation")]
        manager.attach_rotation_index(&fanout);
        Self {
            activator: StoredResourceActivator::new(Arc::clone(&store) as Arc<dyn ResourceStore>),
            store,
            registrars: registrars(),
            manager,
            expr_engine: ExpressionEngine::with_cache_size(16),
            resolver: Arc::new(ScriptedResolver::default()),
            scope: Scope::new(
                WorkspaceId::new().to_string(),
                nebula_core::OrgId::new().to_string(),
            ),
            cancel: CancellationToken::new(),
            #[cfg(feature = "rotation")]
            fanout,
            #[cfg(feature = "rotation")]
            live_fanout: false,
            #[cfg(feature = "rotation")]
            credential_events: Arc::new(nebula_eventbus::EventBus::new(8)),
        }
    }

    /// Spawns a fan-out driver rereading credentials through the fixture's
    /// resolver and activates as the engine does while one runs. Dropping
    /// the handle stops the driver.
    #[cfg(feature = "rotation")]
    fn start_fanout(&mut self) -> nebula_resource::ResourceFanoutDriver {
        self.live_fanout = true;
        nebula_resource::ResourceFanoutDriver::try_spawn(
            Arc::clone(&self.fanout),
            Arc::clone(&self.manager),
            Some(Arc::clone(&self.resolver) as Arc<dyn CredentialSlotResolver>),
            Some(Arc::clone(&self.credential_events)),
            Arc::new(|| {}),
        )
        .expect("fan-out starts")
    }

    fn context(&self, with_credentials: bool) -> ActivationContext<'_> {
        ActivationContext {
            registrars: &self.registrars,
            manager: &self.manager,
            credentials: with_credentials
                .then_some(self.resolver.as_ref() as &dyn CredentialSlotResolver),
            expr_engine: &self.expr_engine,
            #[cfg(feature = "rotation")]
            fanout: self.live_fanout.then_some(&self.fanout),
        }
    }

    async fn store_row(
        &self,
        kind: &str,
        label: &str,
        bindings: &[(&str, &str)],
    ) -> (ResourceId, ResourceKey) {
        self.store_row_with_settings(kind, label, bindings, None, None)
            .await
    }

    async fn store_row_with_settings(
        &self,
        kind: &str,
        label: &str,
        bindings: &[(&str, &str)],
        topology: Option<serde_json::Value>,
        resilience_override: Option<serde_json::Value>,
    ) -> (ResourceId, ResourceKey) {
        let resource_id = ResourceId::new();
        self.store
            .create(
                &self.scope,
                ResourceRow {
                    id: resource_id.to_string(),
                    workspace_id: self.scope.workspace_id.clone(),
                    slug: format!("row-{resource_id}"),
                    display_name: "row".to_owned(),
                    kind: kind.to_owned(),
                    config: serde_json::json!({ "label": label }),
                    credential_bindings: bindings
                        .iter()
                        .map(|(slot, selector)| ((*slot).to_owned(), (*selector).to_owned()))
                        .collect::<BTreeMap<_, _>>(),
                    topology,
                    resilience_override,
                    created_at: "2026-09-23T00:00:00Z".to_owned(),
                    created_by: "test".to_owned(),
                    version: 0,
                    deleted_at: None,
                },
            )
            .await
            .expect("row stored");
        let key = ResourceKey::new(kind).expect("valid resource key");
        (resource_id, key)
    }

    async fn activate(
        &self,
        resource_id: ResourceId,
        key: &ResourceKey,
    ) -> Result<ActivatedResource, StoredResourceActivationError> {
        self.activator
            .activate(
                &self.context(true),
                &self.scope,
                resource_id,
                key,
                &self.cancel,
            )
            .await
    }
}

/// Stores an `activation.slotted` row whose credential resolves at material 1.
async fn slotted_row(fixture: &Fixture) -> (ResourceId, ResourceKey) {
    fixture.resolver.answer(Ok((1, 1)));
    let credential = CredentialId::new().to_string();
    fixture
        .store_row(
            "activation.slotted",
            "a",
            &[(AUTH_SLOT, credential.as_str())],
        )
        .await
}

/// The material epoch the registered row works with.
fn installed_material(fixture: &Fixture, activated: &ActivatedResource) -> Option<u64> {
    fixture
        .manager
        .get_row(
            &activated.resource_key,
            &activated.scope,
            &activated.slot_identity,
        )?
        .installed_credential(AUTH_SLOT)
        .map(CredentialObservedAt::material_epoch)
}

/// The first credential the only active row is bound to.
fn bound_credential(fixture: &Fixture) -> BoundCredential {
    fixture
        .activator
        .rows
        .iter()
        .find_map(|entry| {
            let tracked = entry.value().try_lock().ok()?;
            Some(tracked.active.as_ref()?.bindings[0].clone())
        })
        .expect("the row is active")
}

/// Installs the credential as it is now, as the rotation fan-out does.
async fn install_as_fanout(fixture: &Fixture, activated: &ActivatedResource) {
    let bound = bound_credential(fixture);
    let ticket = fixture
        .manager
        .credential_gate_ticket(
            &activated.resource_key,
            &activated.scope,
            &activated.slot_identity,
        )
        .expect("ticket");
    let guard = fixture
        .resolver
        .resolve_slot(
            &TenantScope::from_scope(&fixture.scope),
            bound.credential_id,
            bound.credential_key,
            Capabilities::empty(),
            CancellationToken::new(),
        )
        .await
        .expect("the credential resolves");
    let update = fixture
        .manager
        .install_credential_row(
            &activated.resource_key,
            &activated.scope,
            &activated.slot_identity,
            AUTH_SLOT,
            ticket,
            guard,
        )
        .expect("the row takes the material");
    assert_eq!(update, nebula_resource::SlotUpdate::Installed);
}

fn drain(events: &mut nebula_resource::Subscriber<ResourceEvent>) -> (usize, usize) {
    let (mut registered, mut removed) = (0, 0);
    while let Some(event) = events.try_recv() {
        match event {
            ResourceEvent::Registered { .. } => registered += 1,
            ResourceEvent::Removed { .. } => removed += 1,
            _ => {},
        }
    }
    (registered, removed)
}

// ── Tests ──────────────────────────────────────────────────────────────────

/// Stalls the first row read after arming, until the store recovers.
#[derive(Debug)]
struct StalledResourceRead {
    inner: Arc<InMemoryResourceStore>,
    armed: std::sync::atomic::AtomicBool,
    blocked: std::sync::Mutex<Option<String>>,
}

#[async_trait::async_trait]
impl ResourceStore for StalledResourceRead {
    async fn create(&self, scope: &Scope, row: ResourceRow) -> Result<(), StorageError> {
        self.inner.create(scope, row).await
    }

    async fn get(&self, scope: &Scope, id: &str) -> Result<Option<ResourceRow>, StorageError> {
        let stalled = self.armed.load(Ordering::SeqCst)
            && self
                .blocked
                .lock()
                .unwrap()
                .get_or_insert_with(|| id.to_owned())
                == id;
        if stalled {
            std::future::pending::<()>().await;
        }
        self.inner.get(scope, id).await
    }

    async fn list(&self, scope: &Scope) -> Result<Vec<ResourceRow>, StorageError> {
        self.inner.list(scope).await
    }

    async fn update(
        &self,
        scope: &Scope,
        row: ResourceRow,
        expected_version: u64,
    ) -> Result<(), StorageError> {
        self.inner.update(scope, row, expected_version).await
    }

    async fn soft_delete(&self, scope: &Scope, id: &str) -> Result<(), StorageError> {
        self.inner.soft_delete(scope, id).await
    }
}

#[rstest::rstest]
#[case::sweep_deadline(false)]
#[case::caller_cancellation(true)]
#[tokio::test(start_paused = true)]
async fn a_stalled_retirement_read_does_not_starve_later_rows(#[case] cancel_sweep: bool) {
    let mut fixture = Fixture::new();
    let store = Arc::new(StalledResourceRead {
        inner: Arc::clone(&fixture.store),
        armed: std::sync::atomic::AtomicBool::new(false),
        blocked: std::sync::Mutex::new(None),
    });
    let budget = Duration::from_millis(100);
    fixture.activator = StoredResourceActivator::new(store.clone()).with_activation_timeout(budget);
    let mut events = fixture.manager.subscribe_events();
    for label in ["first", "second"] {
        let (resource_id, key) = fixture.store_row("activation.plain", label, &[]).await;
        fixture.activate(resource_id, &key).await.unwrap();
        fixture
            .store
            .soft_delete(&fixture.scope, &resource_id.to_string())
            .await
            .unwrap();
    }
    assert_eq!(drain(&mut events), (2, 0));
    store.armed.store(true, Ordering::SeqCst);

    let context = fixture.context(false);
    if cancel_sweep {
        tokio::time::timeout(budget / 2, fixture.activator.retire_deleted(&context))
            .await
            .expect_err("the caller cancels before the sweep's own deadline");
    } else {
        tokio::time::timeout(budget * 2, fixture.activator.retire_deleted(&context))
            .await
            .expect("one stuck read must not hold the sweep forever");
    }
    assert_eq!(drain(&mut events), (0, 0), "unknown is not deleted");
    assert_eq!(
        fixture.activator.active_rows().len(),
        2,
        "the timed-out read releases its row lock"
    );

    tokio::time::timeout(budget * 2, fixture.activator.retire_deleted(&context))
        .await
        .expect("the next sweep advances past the stalled row");
    assert_eq!(drain(&mut events), (0, 1), "the other deleted row retires");
    assert_eq!(fixture.activator.active_rows().len(), 1);

    store.armed.store(false, Ordering::SeqCst);
    fixture.activator.retire_deleted(&context).await;
    assert_eq!(drain(&mut events), (0, 1));
    assert!(fixture.activator.active_rows().is_empty());
}

#[tokio::test]
async fn a_row_activates_once_per_version_even_under_concurrency() {
    let fixture = Fixture::new();
    let mut events = fixture.manager.subscribe_events();
    let (resource_id, key) = fixture.store_row("activation.plain", "a", &[]).await;

    let outcomes =
        futures::future::join_all((0..32).map(|_| fixture.activate(resource_id, &key))).await;
    let first = outcomes[0].as_ref().expect("row activates").clone();
    assert!(
        outcomes
            .iter()
            .all(|outcome| outcome.as_ref().ok() == Some(&first))
    );
    assert_eq!(
        first.slot_identity,
        SlotIdentity::from_row_bindings(Some(&resource_id.to_string()), std::iter::empty())
    );
    assert_eq!(
        first.scope,
        ScopeLevel::Workspace(WorkspaceId::parse(&fixture.scope.workspace_id).unwrap())
    );
    assert_eq!(
        drain(&mut events),
        (1, 0),
        "32 concurrent turns, one registration"
    );

    // A new stored version re-registers in place under the same identity.
    let mut row = fixture
        .store
        .get(&fixture.scope, &resource_id.to_string())
        .await
        .unwrap()
        .unwrap();
    row.config = serde_json::json!({ "label": "b" });
    row.version = 1;
    fixture.store.update(&fixture.scope, row, 0).await.unwrap();
    assert_eq!(fixture.activate(resource_id, &key).await.unwrap(), first);
    assert_eq!(
        drain(&mut events),
        (1, 0),
        "a version bump re-registers once"
    );
}

/// Renaming a resource gives it a new stored version, and nothing else about it
/// changed: the calls other turns have open go on.
#[tokio::test]
async fn a_rename_keeps_the_registration() {
    let fixture = Fixture::new();
    let mut events = fixture.manager.subscribe_events();
    let (resource_id, key) = fixture.store_row("activation.plain", "a", &[]).await;
    let first = fixture.activate(resource_id, &key).await.unwrap();
    assert_eq!(drain(&mut events), (1, 0));

    let mut row = fixture
        .store
        .get(&fixture.scope, &resource_id.to_string())
        .await
        .unwrap()
        .unwrap();
    row.display_name = "Production database".to_owned();
    row.version = 1;
    fixture.store.update(&fixture.scope, row, 0).await.unwrap();
    assert_eq!(fixture.activate(resource_id, &key).await.unwrap(), first);
    assert_eq!(drain(&mut events), (0, 0), "nothing registers or closes");
    let active = fixture.activator.active_rows();
    assert_eq!(
        active.iter().map(|row| row.version).collect::<Vec<_>>(),
        [1],
        "the status names the version that is served"
    );
}

/// A retired row leaves the credential-rotation index too — the manager
/// prunes the index attached to it — so a later refresh of its credentials
/// is not dispatched to a row that is gone.
#[cfg(feature = "rotation")]
#[tokio::test]
async fn a_retired_row_leaves_the_rotation_index() {
    let fixture = Fixture::new();
    let (resource_id, key) = fixture.store_row("activation.plain", "a", &[]).await;
    let activated = fixture.activate(resource_id, &key).await.unwrap();
    let credential = CredentialId::new();
    fixture.fanout.bind(
        credential,
        activated.resource_key.clone(),
        activated.scope.clone(),
        "token",
        activated.slot_identity.clone(),
    );
    assert_eq!(fixture.fanout.affected(&credential).len(), 1);

    fixture
        .store
        .soft_delete(&fixture.scope, &resource_id.to_string())
        .await
        .unwrap();
    std::assert_matches!(
        fixture.activate(resource_id, &key).await,
        Err(StoredResourceActivationError::NotFound { .. })
    );
    assert!(
        fixture.fanout.affected(&credential).is_empty(),
        "retiring the row unbinds it from rotation fan-out"
    );
}

/// With a live fan-out driver a credential-bound row registers
/// rotation-bound: activation returns once the fan-out has reread its
/// credentials and the row serves; rebinding the row to another credential
/// moves its rotation binding there; a credential that is gone stops the row
/// and unbinds it.
#[cfg(feature = "rotation")]
#[tokio::test]
async fn with_a_live_fanout_a_row_serves_once_its_credentials_are_reread() {
    let mut fixture = Fixture::new();
    let _driver = fixture.start_fanout();
    let first = CredentialId::new();
    let (resource_id, key) = fixture
        .store_row(
            "activation.slotted",
            "a",
            &[(AUTH_SLOT, first.to_string().as_str())],
        )
        .await;
    fixture.resolver.answer(Ok((1, 1)));
    let activated = fixture.activate(resource_id, &key).await.unwrap();
    let row = fixture
        .manager
        .get_row(
            &activated.resource_key,
            &activated.scope,
            &activated.slot_identity,
        )
        .expect("registered");
    assert_eq!(
        row.phase(),
        nebula_resource::ResourcePhase::Ready,
        "activation hands out a row that serves"
    );
    assert_eq!(fixture.fanout.affected(&first).len(), 1);

    let second = CredentialId::new();
    let mut stored = fixture
        .store
        .get(&fixture.scope, &resource_id.to_string())
        .await
        .unwrap()
        .unwrap();
    stored.credential_bindings = BTreeMap::from([(AUTH_SLOT.to_owned(), second.to_string())]);
    stored.version = 1;
    fixture
        .store
        .update(&fixture.scope, stored, 0)
        .await
        .unwrap();
    assert_eq!(
        fixture.activate(resource_id, &key).await.unwrap(),
        activated,
        "the same identity re-registers in place"
    );
    assert!(
        fixture.fanout.affected(&first).is_empty(),
        "the replaced credential no longer reaches the row"
    );
    assert_eq!(fixture.fanout.affected(&second).len(), 1);

    fixture
        .resolver
        .answer(Err(CredentialSlotResolveError::NotFound));
    std::assert_matches!(
        fixture.activate(resource_id, &key).await,
        Err(StoredResourceActivationError::Credential { .. })
    );
    assert!(
        fixture
            .manager
            .get_row(
                &activated.resource_key,
                &activated.scope,
                &activated.slot_identity
            )
            .is_none(),
        "a credential that is gone stops the row"
    );
    assert!(fixture.fanout.affected(&second).is_empty());
}

/// The fan-out takes a row out of service for the moment it rereads a replaced
/// credential. An activation in that moment waits for the row: registering it
/// again would end the calls it serves.
#[cfg(feature = "rotation")]
#[tokio::test]
async fn an_activation_waits_out_the_fanouts_reread_of_a_row() {
    let mut fixture = Fixture::new();
    fixture.resolver.observes.store(true, Ordering::SeqCst);
    let _driver = fixture.start_fanout();
    let (resource_id, key) = slotted_row(&fixture).await;
    let activated = fixture.activate(resource_id, &key).await.unwrap();
    let mut events = fixture.manager.subscribe_events();

    let bound = bound_credential(&fixture);
    let answered = fixture.resolver.calls.load(Ordering::SeqCst);
    fixture
        .resolver
        .stall_from
        .store(answered, Ordering::SeqCst);
    fixture
        .credential_events
        .emit(nebula_credential::CredentialEvent::MaterialReplaced {
            credential_id: bound.credential_id,
            scope: TenantScope::from_scope(&fixture.scope).durable_owner_scope(),
            credential_key: bound.credential_key,
        });
    tokio::time::timeout(Duration::from_secs(5), async {
        while fixture.resolver.calls.load(Ordering::SeqCst) == answered {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the fan-out rereads the credential");

    let activation = fixture.activate(resource_id, &key);
    tokio::pin!(activation);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut activation)
            .await
            .is_err(),
        "the row is out of service"
    );
    fixture.resolver.resume.notify_one();
    assert_eq!(activation.await.unwrap(), activated);
    assert_eq!(drain(&mut events), (0, 0), "the registration is kept");
}

/// An activation abandoned while its rotation-bound row waits for the
/// fan-out retires the registration it made: no row outlives an activation
/// that never recorded it.
#[cfg(feature = "rotation")]
#[tokio::test]
async fn an_activation_abandoned_in_the_fanout_wait_retires_its_registration() {
    let mut fixture = Fixture::new();
    fixture.activator =
        StoredResourceActivator::new(Arc::clone(&fixture.store) as Arc<dyn ResourceStore>)
            .with_activation_timeout(Duration::from_millis(300));
    let _driver = fixture.start_fanout();
    let credential = CredentialId::new();
    let (resource_id, key) = fixture
        .store_row(
            "activation.slotted",
            "a",
            &[(AUTH_SLOT, credential.to_string().as_str())],
        )
        .await;
    fixture.resolver.answer(Ok((1, 1)));
    // The activation's own resolve answers; the fan-out's reread never does.
    let answered = fixture.resolver.calls.load(Ordering::SeqCst);
    fixture
        .resolver
        .stall_from
        .store(answered + 1, Ordering::SeqCst);
    std::assert_matches!(
        fixture.activate(resource_id, &key).await,
        Err(StoredResourceActivationError::TimedOut(_))
    );
    let scope = ScopeLevel::Workspace(WorkspaceId::parse(&fixture.scope.workspace_id).unwrap());
    assert!(
        fixture.manager.get_any(&key, &scope).is_none(),
        "the abandoned registration is retired"
    );
    assert!(fixture.fanout.affected(&credential).is_empty());
}

/// Without a live fan-out driver nothing would ever reread a rotation-bound
/// row's credentials, so a credential-bound row registers opted out of
/// rotation and serves at once; activation's own re-check keeps it current.
#[cfg(feature = "rotation")]
#[tokio::test]
async fn without_a_live_fanout_a_row_opts_out_of_rotation() {
    let fixture = Fixture::new();
    let credential = CredentialId::new();
    let (resource_id, key) = fixture
        .store_row(
            "activation.slotted",
            "a",
            &[(AUTH_SLOT, credential.to_string().as_str())],
        )
        .await;
    fixture.resolver.answer(Ok((1, 1)));
    let activated = fixture.activate(resource_id, &key).await.unwrap();
    assert_eq!(
        fixture
            .manager
            .get_row(
                &activated.resource_key,
                &activated.scope,
                &activated.slot_identity
            )
            .expect("registered")
            .phase(),
        nebula_resource::ResourcePhase::Ready
    );
    assert!(fixture.fanout.affected(&credential).is_empty());
}

#[tokio::test]
async fn a_deleted_row_is_retired_from_the_manager() {
    let fixture = Fixture::new();
    let mut events = fixture.manager.subscribe_events();
    let (resource_id, key) = fixture.store_row("activation.plain", "a", &[]).await;
    fixture.activate(resource_id, &key).await.unwrap();

    fixture
        .store
        .soft_delete(&fixture.scope, &resource_id.to_string())
        .await
        .unwrap();
    std::assert_matches!(
        fixture.activate(resource_id, &key).await,
        Err(StoredResourceActivationError::NotFound { .. })
    );
    assert_eq!(drain(&mut events), (1, 1));
}

/// One sweep re-reads a bounded batch of rows; successive sweeps reach
/// every row, and retired rows stop being tracked.
#[tokio::test]
async fn the_deletion_sweep_is_bounded_and_rotates() {
    let fixture = Fixture::new();
    let mut events = fixture.manager.subscribe_events();
    let total = RETIRE_SWEEP_BATCH + 5;
    for index in 0..total {
        let (resource_id, key) = fixture
            .store_row("activation.plain", &format!("row-{index}"), &[])
            .await;
        fixture.activate(resource_id, &key).await.unwrap();
        fixture
            .store
            .soft_delete(&fixture.scope, &resource_id.to_string())
            .await
            .unwrap();
    }
    assert_eq!(drain(&mut events), (total, 0));

    fixture
        .activator
        .retire_deleted(&fixture.context(false))
        .await;
    assert_eq!(
        drain(&mut events),
        (0, RETIRE_SWEEP_BATCH),
        "one batch per sweep"
    );
    assert_eq!(fixture.activator.rows.len(), total - RETIRE_SWEEP_BATCH);

    fixture
        .activator
        .retire_deleted(&fixture.context(false))
        .await;
    assert_eq!(drain(&mut events), (0, total - RETIRE_SWEEP_BATCH));
    assert!(
        fixture.activator.rows.is_empty(),
        "retired rows are no longer tracked"
    );
}

/// A row whose stored version failed to register is reported as failed at
/// that version until it registers or is deleted; an activation that failed
/// before reading its row leaves no tracking entry once swept.
#[tokio::test]
async fn a_failed_activation_is_tracked_until_its_row_goes() {
    let fixture = Fixture::new();
    let (resource_id, key) = fixture.store_row("activation.unknown", "a", &[]).await;
    assert!(fixture.activate(resource_id, &key).await.is_err());
    let failed = |fixture: &Fixture| {
        fixture
            .activator
            .row_states()
            .into_iter()
            .any(|state| matches!(state, RowState::Failed { .. }))
    };
    assert!(failed(&fixture), "{:?}", fixture.activator.row_states());

    fixture
        .activator
        .retire_deleted(&fixture.context(false))
        .await;
    assert!(failed(&fixture), "a live row's failure is kept");

    fixture
        .store
        .soft_delete(&fixture.scope, &resource_id.to_string())
        .await
        .unwrap();
    fixture
        .activator
        .retire_deleted(&fixture.context(false))
        .await;
    assert!(fixture.activator.rows.is_empty());

    let missing = ResourceId::new();
    assert!(fixture.activate(missing, &key).await.is_err());
    fixture
        .activator
        .retire_deleted(&fixture.context(false))
        .await;
    assert!(fixture.activator.rows.is_empty());
}

/// A policy naming an account slot the resource does not declare fails
/// activation instead of limiting the row on its own.
#[tokio::test]
async fn an_undeclared_account_slot_fails_activation() {
    let fixture = Fixture::new();
    let (resource_id, key) = fixture.store_row("activation.misnamed", "a", &[]).await;
    let error = fixture.activate(resource_id, &key).await.unwrap_err();
    std::assert_matches!(
        error,
        StoredResourceActivationError::UndeclaredAccountSlot { ref slot } if slot == "billing"
    );
}

/// A retirement the manager pushed back is retried by the next sweep,
/// unless a tracked row serves that identity again.
#[tokio::test]
async fn a_pushed_back_retirement_is_retried_by_the_sweep() {
    let fixture = Fixture::new();
    let mut events = fixture.manager.subscribe_events();
    let (stale_id, key) = fixture.store_row("activation.plain", "a", &[]).await;
    let stale = fixture.activate(stale_id, &key).await.unwrap();
    let (live_id, _) = fixture.store_row("activation.plain", "b", &[]).await;
    let live = fixture.activate(live_id, &key).await.unwrap();
    assert_eq!(drain(&mut events), (2, 0));

    // As if the manager had refused both removals: the stale row is no
    // longer tracked, the live one still is.
    fixture
        .activator
        .rows
        .remove(&(fixture.scope.clone(), stale_id));
    let pending = |row: ResourceId, activated: &ActivatedResource| PendingRetirement {
        row: (fixture.scope.clone(), row),
        stale: activated.clone(),
    };
    fixture
        .activator
        .pending_retirements
        .lock()
        .unwrap()
        .extend([pending(stale_id, &stale), pending(live_id, &live)]);

    fixture
        .activator
        .retire_deleted(&fixture.context(false))
        .await;
    assert_eq!(drain(&mut events), (0, 1), "only the stale row is removed");
    assert!(
        fixture
            .activator
            .pending_retirements
            .lock()
            .unwrap()
            .is_empty()
    );
    assert!(
        fixture
            .manager
            .get_row(&live.resource_key, &live.scope, &live.slot_identity)
            .is_some(),
        "a row served again is not removed"
    );
}

/// Every activation re-checks a credential-bound row's credentials against
/// the credential store: unchanged, the registration is reused; refreshed,
/// the registration gets the new material in place; unreachable for now, it
/// keeps serving; gone, it is retired and fails.
#[tokio::test]
async fn activation_follows_credential_changes_without_a_definition_change() {
    let fixture = Fixture::new();
    let mut events = fixture.manager.subscribe_events();
    let credential = CredentialId::new().to_string();
    let (resource_id, key) = fixture
        .store_row(
            "activation.slotted",
            "a",
            &[(AUTH_SLOT, credential.as_str())],
        )
        .await;
    fixture.resolver.answer(Ok((1, 1)));
    let activated = fixture.activate(resource_id, &key).await.unwrap();
    assert_eq!(drain(&mut events).0, 1);

    fixture.activate(resource_id, &key).await.unwrap();
    assert_eq!(
        drain(&mut events),
        (0, 0),
        "unchanged credentials reuse the row"
    );
    assert_eq!(fixture.resolver.calls.load(Ordering::SeqCst), 2);

    fixture.resolver.answer(Ok((2, 1)));
    assert_eq!(
        fixture.activate(resource_id, &key).await.unwrap(),
        activated
    );
    assert_eq!(
        drain(&mut events),
        (0, 0),
        "a refreshed credential keeps the registration"
    );
    assert_eq!(installed_material(&fixture, &activated), Some(2));

    fixture
        .resolver
        .answer(Err(CredentialSlotResolveError::Unavailable));
    assert_eq!(
        fixture.activate(resource_id, &key).await.unwrap(),
        activated
    );
    assert_eq!(
        drain(&mut events),
        (0, 0),
        "a transient failure keeps the row"
    );

    fixture
        .resolver
        .answer(Err(CredentialSlotResolveError::NotFound));
    std::assert_matches!(
        fixture.activate(resource_id, &key).await,
        Err(StoredResourceActivationError::Credential {
            source: CredentialSlotResolveError::NotFound,
            ..
        })
    );
    assert!(
        fixture
            .manager
            .get_row(
                &activated.resource_key,
                &activated.scope,
                &activated.slot_identity
            )
            .is_none(),
        "a revoked credential's row stops serving"
    );
    assert!(
        fixture
            .activator
            .row_states()
            .iter()
            .any(|state| matches!(state, RowState::Failed { .. }))
    );
}

/// An activation that times out after reading its row records that
/// version as failed, so status reports it failed rather than inactive.
#[tokio::test(start_paused = true)]
async fn a_timed_out_activation_is_recorded_as_failed() {
    let mut fixture = Fixture::new();
    fixture.activator =
        StoredResourceActivator::new(Arc::clone(&fixture.store) as Arc<dyn ResourceStore>)
            .with_activation_timeout(Duration::from_secs(1));
    let credential = CredentialId::new().to_string();
    let (resource_id, key) = fixture
        .store_row(
            "activation.slotted",
            "a",
            &[(AUTH_SLOT, credential.as_str())],
        )
        .await;
    fixture.resolver.stall.store(true, Ordering::SeqCst);
    std::assert_matches!(
        fixture.activate(resource_id, &key).await,
        Err(StoredResourceActivationError::TimedOut(_))
    );
    assert!(
        fixture
            .activator
            .row_states()
            .iter()
            .any(|state| matches!(state, RowState::Failed { .. })),
        "{:?}",
        fixture.activator.row_states()
    );
}

/// With a live rotation fan-out the durable check behaves the same: the row
/// gets a refreshed credential and stops for a revoked one, whether or not the
/// fan-out saw the change.
#[cfg(feature = "rotation")]
#[tokio::test]
async fn with_a_live_fanout_the_durable_check_still_follows_credentials() {
    let mut fixture = Fixture::new();
    let _driver = fixture.start_fanout();
    let mut events = fixture.manager.subscribe_events();
    let credential = CredentialId::new().to_string();
    let (resource_id, key) = fixture
        .store_row(
            "activation.slotted",
            "a",
            &[(AUTH_SLOT, credential.as_str())],
        )
        .await;
    fixture.resolver.answer(Ok((1, 1)));
    let activated = fixture.activate(resource_id, &key).await.unwrap();
    fixture.resolver.answer(Ok((2, 1)));
    fixture.activate(resource_id, &key).await.unwrap();
    assert_eq!(installed_material(&fixture, &activated), Some(2));
    assert_eq!(
        drain(&mut events),
        (1, 0),
        "the refreshed credential keeps the registration"
    );

    fixture
        .resolver
        .answer(Err(CredentialSlotResolveError::NotFound));
    std::assert_matches!(
        fixture.activate(resource_id, &key).await,
        Err(StoredResourceActivationError::Credential { .. })
    );
    assert!(
        fixture
            .manager
            .get_row(
                &activated.resource_key,
                &activated.scope,
                &activated.slot_identity
            )
            .is_none(),
        "a revoke the fan-out missed still stops the row"
    );
}

/// A credential re-check that timed out is not a lasting failure: the
/// next activation that finds the row current reports it active again.
#[tokio::test(start_paused = true)]
async fn a_timed_out_recheck_clears_on_the_next_activation() {
    let mut fixture = Fixture::new();
    fixture.activator =
        StoredResourceActivator::new(Arc::clone(&fixture.store) as Arc<dyn ResourceStore>)
            .with_activation_timeout(Duration::from_secs(1));
    let credential = CredentialId::new().to_string();
    let (resource_id, key) = fixture
        .store_row(
            "activation.slotted",
            "a",
            &[(AUTH_SLOT, credential.as_str())],
        )
        .await;
    fixture.resolver.answer(Ok((1, 1)));
    fixture.activate(resource_id, &key).await.unwrap();

    fixture.resolver.stall.store(true, Ordering::SeqCst);
    std::assert_matches!(
        fixture.activate(resource_id, &key).await,
        Err(StoredResourceActivationError::TimedOut(_))
    );
    fixture.resolver.stall.store(false, Ordering::SeqCst);
    fixture.activate(resource_id, &key).await.unwrap();
    assert!(
        fixture
            .activator
            .row_states()
            .iter()
            .all(|state| matches!(state, RowState::Active(_))),
        "{:?}",
        fixture.activator.row_states()
    );
}

#[tokio::test]
async fn one_broken_row_does_not_affect_another() {
    let fixture = Fixture::new();
    let (unknown, unknown_key) = fixture.store_row("activation.unknown", "a", &[]).await;
    let (invalid, plain_key) = fixture.store_row("activation.plain", "", &[]).await;
    let (good, _) = fixture.store_row("activation.plain", "ok", &[]).await;

    std::assert_matches!(
        fixture.activate(unknown, &unknown_key).await,
        Err(StoredResourceActivationError::UnknownKind { .. })
    );
    std::assert_matches!(
        fixture.activate(invalid, &plain_key).await,
        Err(StoredResourceActivationError::Register(_))
    );
    assert!(fixture.activate(good, &plain_key).await.is_ok());
}

/// The row's operator settings reach the registration: a valid override
/// activates, and settings the kind refuses fail that row closed instead of
/// being silently dropped.
#[tokio::test]
async fn stored_operator_settings_reach_the_registration() {
    let fixture = Fixture::new();
    let (slower, key) = fixture
        .store_row_with_settings(
            "activation.plain",
            "a",
            &[],
            None,
            Some(serde_json::json!({ "rate": { "requests": 1, "period_ms": 1000 } })),
        )
        .await;
    fixture
        .activate(slower, &key)
        .await
        .expect("a valid override activates");

    let (malformed, _) = fixture
        .store_row_with_settings(
            "activation.plain",
            "b",
            &[],
            None,
            Some(serde_json::json!({ "rate": "fast" })),
        )
        .await;
    std::assert_matches!(
        fixture.activate(malformed, &key).await,
        Err(StoredResourceActivationError::Register(_))
    );

    // The test kinds use a fixed topology, which takes no settings.
    let (tuned, _) = fixture
        .store_row_with_settings(
            "activation.plain",
            "c",
            &[],
            Some(serde_json::json!({ "max_size": 4 })),
            None,
        )
        .await;
    std::assert_matches!(
        fixture.activate(tuned, &key).await,
        Err(StoredResourceActivationError::Register(_))
    );
}

#[tokio::test]
async fn a_row_of_another_kind_than_the_binding_is_refused() {
    let fixture = Fixture::new();
    let (resource_id, _) = fixture.store_row("activation.plain", "a", &[]).await;
    std::assert_matches!(
        fixture
            .activate(resource_id, &nebula_resource::key_of::<Slotted>())
            .await,
        Err(StoredResourceActivationError::KindMismatch { .. })
    );
}

#[tokio::test]
async fn credential_bindings_are_checked_against_the_declared_slots() {
    let fixture = Fixture::new();
    let key = nebula_resource::key_of::<Slotted>();
    let credential = CredentialId::new().to_string();

    let (row, _) = fixture
        .store_row(
            "activation.slotted",
            "a",
            &[("auth", &credential), ("other", &credential)],
        )
        .await;
    std::assert_matches!(
        fixture.activate(row, &key).await,
        Err(StoredResourceActivationError::UndeclaredSlot { slot }) if slot == "other"
    );

    let (row, _) = fixture.store_row("activation.slotted", "a", &[]).await;
    std::assert_matches!(
        fixture.activate(row, &key).await,
        Err(StoredResourceActivationError::MissingRequiredSlot { slot }) if slot == AUTH_SLOT
    );

    let (row, _) = fixture
        .store_row("activation.slotted", "a", &[("auth", "Prod Database")])
        .await;
    std::assert_matches!(
        fixture.activate(row, &key).await,
        Err(StoredResourceActivationError::InvalidCredentialSelector { .. })
    );
    assert_eq!(fixture.resolver.calls.load(Ordering::SeqCst), 0);

    let (row, _) = fixture
        .store_row("activation.slotted", "a", &[("auth", &credential)])
        .await;
    std::assert_matches!(
        fixture.activate(row, &key).await,
        Err(StoredResourceActivationError::Credential {
            source: CredentialSlotResolveError::NotFound,
            ..
        })
    );
    assert_eq!(fixture.resolver.calls.load(Ordering::SeqCst), 1);
    std::assert_matches!(
        fixture
            .activator
            .activate(
                &fixture.context(false),
                &fixture.scope,
                row,
                &key,
                &fixture.cancel
            )
            .await,
        Err(StoredResourceActivationError::NoCredentialResolver { .. })
    );
}

/// Whether a unit of the row found a credential in the optional slot.
#[derive(serde::Serialize, serde::Deserialize)]
struct HasToken;

impl nebula_resource::call::Operation<OptionalToken> for HasToken {
    type Output = bool;
    const KEY: &'static str = "activation.has_token";
    const EFFECT: nebula_resource::call::Effect = nebula_resource::call::Effect::Read;

    async fn run(
        self,
        cx: &mut nebula_resource::call::OperationCx<'_, OptionalToken>,
    ) -> Result<bool, nebula_resource::call::OperationError> {
        cx.call(nebula_resource::call::Cost::FREE, async |(), slots| {
            Ok(slots.token().is_some())
        })
        .await
    }
}

#[tokio::test]
async fn a_row_may_leave_an_optional_slot_unbound() {
    let fixture = Fixture::new();
    let (row, key) = fixture.store_row("activation.optional", "a", &[]).await;
    let activated = fixture.activate(row, &key).await.expect("activates");
    assert_eq!(fixture.resolver.calls.load(Ordering::SeqCst), 0);

    let workspace = WorkspaceId::parse(&fixture.scope.workspace_id).expect("workspace id");
    let ctx = ResourceContext::minimal(
        nebula_core::scope::Scope {
            workspace_id: Some(workspace),
            ..Default::default()
        },
        CancellationToken::new(),
    );
    let handle = fixture
        .manager
        .handle_for_identity::<OptionalToken>(&ctx, &activated.slot_identity)
        .expect("row handle");
    assert!(!handle.submit(HasToken).await.expect("the unit runs"));
}

#[tokio::test]
async fn a_cancelled_turn_stops_activation() {
    let fixture = Fixture::new();
    let (resource_id, key) = fixture.store_row("activation.plain", "a", &[]).await;
    fixture.cancel.cancel();
    std::assert_matches!(
        fixture.activate(resource_id, &key).await,
        Err(StoredResourceActivationError::Cancelled)
    );
}

fn binding(slot: &str, credential: CredentialId) -> BoundCredential {
    BoundCredential {
        credential_id: credential,
        slot: slot.to_owned(),
        credential_key: CredentialKey::new("auth").expect("valid credential key"),
        at: (1, 1),
    }
}

/// Rows bound to the same credentials in one tenant share a quota key; any
/// other tenant, credential set or secret gets a different one, and the key
/// never spells the credential ids.
#[test]
fn account_limit_key_is_per_tenant_credential_set_and_secret() {
    let secret = [7_u8; 32];
    let tenant = Scope::new(
        WorkspaceId::new().to_string(),
        nebula_core::OrgId::new().to_string(),
    );
    let other_tenant = Scope::new(
        WorkspaceId::new().to_string(),
        nebula_core::OrgId::new().to_string(),
    );
    let (a, b) = (CredentialId::new(), CredentialId::new());

    let key =
        account_limit_key(&secret, &tenant, &[binding("x", a), binding("y", b)], &[]).unwrap();
    assert_eq!(
        account_limit_key(&secret, &tenant, &[binding("y", b), binding("x", a)], &[]),
        Some(key.clone()),
        "slot order does not matter"
    );
    assert_ne!(
        account_limit_key(
            &secret,
            &other_tenant,
            &[binding("x", a), binding("y", b)],
            &[]
        ),
        Some(key.clone())
    );
    assert_ne!(
        account_limit_key(&secret, &tenant, &[binding("x", a)], &[]),
        Some(key.clone())
    );
    assert_ne!(
        account_limit_key(
            &[8_u8; 32],
            &tenant,
            &[binding("x", a), binding("y", b)],
            &[]
        ),
        Some(key.clone())
    );
    assert!(!key.as_str().contains(&a.to_string()));
    assert_eq!(account_limit_key(&secret, &tenant, &[], &[]), None);

    // With the account slot declared, an auxiliary credential does not
    // split the quota.
    let c = CredentialId::new();
    let account_only = account_limit_key(&secret, &tenant, &[binding("x", a)], &[]);
    assert_eq!(
        account_limit_key(
            &secret,
            &tenant,
            &[binding("x", a), binding("y", b)],
            &["x"]
        ),
        account_only
    );
    assert_eq!(
        account_limit_key(
            &secret,
            &tenant,
            &[binding("x", a), binding("y", c)],
            &["x"]
        ),
        account_only
    );
}

// ── Credential suspension ──────────────────────────────────────────────────

/// Acquires the activated row as a node's turn would.
async fn acquire_row(
    fixture: &Fixture,
    key: &ResourceKey,
    activated: &ActivatedResource,
) -> Result<Box<dyn std::any::Any + Send + Sync>, ResourceError> {
    let workspace = WorkspaceId::parse(&fixture.scope.workspace_id).expect("workspace id");
    let ctx = ResourceContext::minimal(
        nebula_core::scope::Scope {
            workspace_id: Some(workspace),
            ..Default::default()
        },
        CancellationToken::new(),
    );
    Manager::acquire_any(
        Arc::clone(&fixture.manager),
        key,
        &ctx,
        &nebula_resource::AcquireOptions::default(),
        &activated.slot_identity,
    )
    .await
}

fn suspension(
    fixture: &Fixture,
    activated: &ActivatedResource,
) -> Option<nebula_resource::CredentialSuspension> {
    fixture
        .manager
        .get_row(
            &activated.resource_key,
            &activated.scope,
            &activated.slot_identity,
        )
        .expect("the registration is kept")
        .credential_suspension()
}

/// A credential that denies use at the material the row holds suspends the
/// row instead of retiring it; the same material usable again reopens it.
async fn blocked_then_usable_again(
    fixture: &Fixture,
    blocked: CredentialSlotResolveError,
    reason: CredentialUnavailableReason,
) {
    let mut events = fixture.manager.subscribe_events();
    let credential = CredentialId::new().to_string();
    let (resource_id, key) = fixture
        .store_row(
            "activation.slotted",
            "a",
            &[(AUTH_SLOT, credential.as_str())],
        )
        .await;
    fixture.resolver.answer(Ok((1, 1)));
    let activated = fixture.activate(resource_id, &key).await.unwrap();
    let lease = acquire_row(fixture, &key, &activated)
        .await
        .expect("the row serves");
    assert_eq!(drain(&mut events).0, 1);

    fixture.resolver.answer(Err(blocked));
    std::assert_matches!(
        fixture.activate(resource_id, &key).await,
        Err(StoredResourceActivationError::Credential { source, .. }) if source == blocked,
        "the turn cannot use a blocked credential"
    );
    assert_eq!(
        drain(&mut events),
        (0, 0),
        "the row is neither registered again nor removed"
    );
    assert_eq!(
        suspension(fixture, &activated).and_then(|s| s.reason_for(AUTH_SLOT)),
        Some(reason)
    );
    let refused = acquire_row(fixture, &key, &activated)
        .await
        .expect_err("a suspended row refuses acquires");
    assert!(
        matches!(
            refused.kind(),
            nebula_resource::ErrorKind::CredentialUnavailable { reason: got } if *got == reason
        ),
        "got {refused:?}"
    );
    let lease = lease
        .downcast::<nebula_resource::ResourceGuard<Slotted>>()
        .expect("guard type");
    assert!(lease.is_closing(), "the lease admitted before closes");

    fixture.resolver.answer(Ok((1, 1)));
    assert_eq!(
        fixture.activate(resource_id, &key).await.unwrap(),
        activated
    );
    assert_eq!(
        drain(&mut events),
        (0, 0),
        "the same material reopens the kept registration"
    );
    assert!(suspension(fixture, &activated).is_none());
    drop(
        acquire_row(fixture, &key, &activated)
            .await
            .expect("the reopened row serves"),
    );
    assert!(
        fixture
            .activator
            .row_states()
            .iter()
            .all(|state| !matches!(state, RowState::Failed { .. }))
    );
}

#[tokio::test]
async fn a_reauth_block_suspends_the_row_and_the_same_material_reopens_it() {
    let fixture = Fixture::new();
    blocked_then_usable_again(
        &fixture,
        CredentialSlotResolveError::ReauthRequired,
        CredentialUnavailableReason::ReauthRequired,
    )
    .await;
}

#[tokio::test]
async fn an_operation_block_suspends_the_row_and_the_same_material_reopens_it() {
    let fixture = Fixture::new();
    blocked_then_usable_again(
        &fixture,
        CredentialSlotResolveError::OperationBlocked {
            operation: nebula_credential::CredentialOperationKind::Revoke,
        },
        CredentialUnavailableReason::OperationBlocked,
    )
    .await;
}

#[tokio::test]
async fn with_an_observer_a_block_suspends_the_row_the_same_way() {
    let fixture = Fixture::new();
    fixture.resolver.observes.store(true, Ordering::SeqCst);
    blocked_then_usable_again(
        &fixture,
        CredentialSlotResolveError::ReauthRequired,
        CredentialUnavailableReason::ReauthRequired,
    )
    .await;
}

/// The failure recorded for the only row.
fn recorded_failure(fixture: &Fixture) -> Option<ResourceStatusFailure> {
    let view = crate::resource_status::ResourceStatusView::of(&fixture.activator, &fixture.manager);
    view.live.into_iter().next()?.1.failure
}

fn assert_host_refused(result: Result<ActivatedResource, StoredResourceActivationError>) {
    let error = result.expect_err("the credential may not be sent there");
    std::assert_matches!(
        &error,
        StoredResourceActivationError::CredentialHost { slot } if slot == AUTH_SLOT
    );
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn a_row_that_sends_a_credential_elsewhere_does_not_start() {
    let fixture = Fixture::new();
    let (resource_id, key) = slotted_row(&fixture).await;
    fixture.resolver.limit_to(1, &["b"]);
    assert_host_refused(fixture.activate(resource_id, &key).await);
    let failure = recorded_failure(&fixture).expect("the status says why");
    assert_eq!(
        failure.reason(),
        nebula_storage_port::dto::ResourceFailureReason::CredentialUnusable
    );
    assert_eq!(failure.slot(), Some(AUTH_SLOT));
    assert!(failure.message().contains("hosts on its list"));

    fixture.resolver.limit_to(2, &["a", "b"]);
    fixture
        .activate(resource_id, &key)
        .await
        .expect("the list names the host now");
    assert_eq!(recorded_failure(&fixture), None);
}

#[tokio::test]
async fn a_new_list_suspends_a_running_row_and_a_wider_one_reopens_it() {
    for observes in [false, true] {
        let fixture = Fixture::new();
        fixture.resolver.observes.store(observes, Ordering::SeqCst);
        let (resource_id, key) = slotted_row(&fixture).await;
        let activated = fixture.activate(resource_id, &key).await.unwrap();
        let mut events = fixture.manager.subscribe_events();

        fixture.resolver.limit_to(2, &["b"]);
        for _ in 0..2 {
            assert_host_refused(fixture.activate(resource_id, &key).await);
            assert_eq!(
                suspension(&fixture, &activated).and_then(|s| s.reason_for(AUTH_SLOT)),
                Some(CredentialUnavailableReason::HostNotAllowed)
            );
            let failure = recorded_failure(&fixture).expect("the status says why");
            assert_eq!(failure.slot(), Some(AUTH_SLOT));
            assert!(failure.message().contains("hosts on its list"));
        }
        assert_eq!(installed_material(&fixture, &activated), Some(1));

        fixture.resolver.limit_to(3, &["a"]);
        assert_eq!(
            fixture.activate(resource_id, &key).await.unwrap(),
            activated
        );
        assert_eq!(installed_material(&fixture, &activated), Some(3));
        assert!(suspension(&fixture, &activated).is_none());
        assert_eq!(recorded_failure(&fixture), None);
        assert_eq!(
            drain(&mut events),
            (0, 0),
            "the registration was kept all along"
        );
    }
}

#[tokio::test]
async fn a_revoked_or_missing_credential_still_retires_the_row() {
    for terminal in [
        CredentialSlotResolveError::Revoked,
        CredentialSlotResolveError::NotFound,
    ] {
        let fixture = Fixture::new();
        fixture.resolver.observes.store(true, Ordering::SeqCst);
        let credential = CredentialId::new().to_string();
        let (resource_id, key) = fixture
            .store_row(
                "activation.slotted",
                "a",
                &[(AUTH_SLOT, credential.as_str())],
            )
            .await;
        fixture.resolver.answer(Ok((1, 1)));
        let activated = fixture.activate(resource_id, &key).await.unwrap();
        fixture.resolver.answer(Err(terminal));
        std::assert_matches!(
            fixture.activate(resource_id, &key).await,
            Err(StoredResourceActivationError::Credential { source, .. }) if source == terminal
        );
        assert!(
            fixture
                .manager
                .get_row(
                    &activated.resource_key,
                    &activated.scope,
                    &activated.slot_identity
                )
                .is_none(),
            "{terminal:?} retires the row"
        );
    }
}

#[tokio::test]
async fn with_an_observer_unchanged_credentials_are_never_projected() {
    let fixture = Fixture::new();
    fixture.resolver.observes.store(true, Ordering::SeqCst);
    let mut events = fixture.manager.subscribe_events();
    let credential = CredentialId::new().to_string();
    let (resource_id, key) = fixture
        .store_row(
            "activation.slotted",
            "a",
            &[(AUTH_SLOT, credential.as_str())],
        )
        .await;
    fixture.resolver.answer(Ok((1, 1)));
    fixture.activate(resource_id, &key).await.unwrap();
    let projections = fixture.resolver.calls.load(Ordering::SeqCst);
    for _ in 0..5 {
        fixture.activate(resource_id, &key).await.unwrap();
    }
    assert_eq!(
        fixture.resolver.calls.load(Ordering::SeqCst),
        projections,
        "an unchanged credential is checked head-only"
    );
    assert_eq!(fixture.resolver.observations.load(Ordering::SeqCst), 5);
    assert_eq!(drain(&mut events).0, 1);

    fixture.resolver.answer(Ok((2, 1)));
    fixture.activate(resource_id, &key).await.unwrap();
    assert_eq!(
        fixture.resolver.calls.load(Ordering::SeqCst),
        projections + 1,
        "only a changed credential is projected, once"
    );
    assert_eq!(drain(&mut events), (0, 0));
}

/// A turn in progress keeps what it holds while a later turn's activation
/// brings the refreshed credential in.
#[tokio::test]
async fn a_refresh_leaves_the_leases_of_running_turns_open() {
    let fixture = Fixture::new();
    let (resource_id, key) = slotted_row(&fixture).await;
    let activated = fixture.activate(resource_id, &key).await.unwrap();
    let running = acquire_row(&fixture, &key, &activated)
        .await
        .expect("the running turn acquires")
        .downcast::<nebula_resource::ResourceGuard<Slotted>>()
        .expect("typed lease");

    fixture.resolver.answer(Ok((2, 1)));
    fixture.activate(resource_id, &key).await.unwrap();

    assert_eq!(installed_material(&fixture, &activated), Some(2));
    assert!(!running.is_closing(), "a refresh ends no admitted work");
    acquire_row(&fixture, &key, &activated)
        .await
        .expect("new work is admitted under the new material");
}

/// The rotation fan-out usually has the new material in before the next turn
/// starts. Activation compares with the row, so nothing is left to do then.
#[tokio::test]
async fn a_change_the_row_already_got_costs_an_activation_nothing() {
    let fixture = Fixture::new();
    fixture.resolver.observes.store(true, Ordering::SeqCst);
    let (resource_id, key) = slotted_row(&fixture).await;
    let activated = fixture.activate(resource_id, &key).await.unwrap();

    fixture.resolver.answer(Ok((2, 1)));
    install_as_fanout(&fixture, &activated).await;
    let projections = fixture.resolver.calls.load(Ordering::SeqCst);
    let mut events = fixture.manager.subscribe_events();
    fixture.activate(resource_id, &key).await.unwrap();

    assert_eq!(fixture.resolver.calls.load(Ordering::SeqCst), projections);
    assert_eq!(drain(&mut events), (0, 0));
    assert_eq!(installed_material(&fixture, &activated), Some(2));
}

/// An observation made before the fan-out installed something newer says
/// nothing about the row.
#[tokio::test]
async fn an_observation_older_than_the_row_changes_nothing() {
    let fixture = Fixture::new();
    fixture.resolver.observes.store(true, Ordering::SeqCst);
    let (resource_id, key) = slotted_row(&fixture).await;
    let activated = fixture.activate(resource_id, &key).await.unwrap();
    fixture.resolver.answer(Ok((3, 1)));
    install_as_fanout(&fixture, &activated).await;
    let mut events = fixture.manager.subscribe_events();

    fixture.resolver.answer(Ok((2, 1)));
    fixture.activate(resource_id, &key).await.unwrap();

    assert_eq!(installed_material(&fixture, &activated), Some(3));
    assert_eq!(drain(&mut events), (0, 0));
}

/// The new material is known to exist, but resolving it fails: the turn fails
/// with the reason, and the registration follows the same rules as for a
/// credential that fails its check.
#[rstest::rstest]
#[case::for_now(CredentialSlotResolveError::Unavailable, true, false)]
#[case::denied(CredentialSlotResolveError::ReauthRequired, true, true)]
#[case::gone(CredentialSlotResolveError::Revoked, false, false)]
#[tokio::test]
async fn new_material_that_does_not_resolve_fails_the_turn(
    #[case] failure: CredentialSlotResolveError,
    #[case] kept: bool,
    #[case] suspended: bool,
) {
    let fixture = Fixture::new();
    fixture.resolver.observes.store(true, Ordering::SeqCst);
    let (resource_id, key) = slotted_row(&fixture).await;
    let activated = fixture.activate(resource_id, &key).await.unwrap();

    fixture.resolver.answer(Ok((2, 1)));
    *fixture.resolver.projection_failure.lock().unwrap() = Some(failure);
    std::assert_matches!(
        fixture.activate(resource_id, &key).await,
        Err(StoredResourceActivationError::Credential { source, .. }) if source == failure
    );
    let row = fixture.manager.get_row(
        &activated.resource_key,
        &activated.scope,
        &activated.slot_identity,
    );
    assert_eq!(row.is_some(), kept);
    assert_eq!(
        row.is_some_and(|row| row.credential_suspension().is_some()),
        suspended
    );

    *fixture.resolver.projection_failure.lock().unwrap() = None;
    fixture.activate(resource_id, &key).await.unwrap();
    assert_eq!(installed_material(&fixture, &activated), Some(2));
    acquire_row(&fixture, &key, &activated)
        .await
        .expect("the row serves once the material resolves");
}

// ── Reported status ────────────────────────────────────────────────────────

/// One call of the service behind a row, which answers it or not.
#[derive(serde::Serialize, serde::Deserialize)]
struct Call {
    answered: bool,
}

impl nebula_resource::Operation<Plain> for Call {
    type Output = ();
    const KEY: &'static str = "activation.call";
    const EFFECT: nebula_resource::call::Effect = nebula_resource::call::Effect::Read;

    async fn run(
        self,
        cx: &mut nebula_resource::OperationCx<'_, Plain>,
    ) -> Result<(), nebula_resource::OperationError> {
        let answered = self.answered;
        cx.call(nebula_resource::call::Cost::ONE, async move |_, ()| {
            if answered {
                Ok(())
            } else {
                Err(nebula_resource::OperationError::unreachable(
                    "could not connect",
                ))
            }
        })
        .await
    }
}

/// A stored row needs no setting for it: when its service stops answering, it
/// holds its calls back and the status says so, until a call is answered.
#[tokio::test(start_paused = true)]
async fn a_row_whose_service_is_silent_is_reported_failed() {
    let fixture = Fixture::new();
    let (resource_id, key) = fixture.store_row("activation.plain", "a", &[]).await;
    let activated = fixture.activate(resource_id, &key).await.unwrap();
    let workspace = WorkspaceId::parse(&fixture.scope.workspace_id).expect("workspace id");
    let ctx = ResourceContext::minimal(
        nebula_core::scope::Scope {
            workspace_id: Some(workspace),
            ..Default::default()
        },
        CancellationToken::new(),
    );
    let row = fixture
        .manager
        .handle_for_identity::<Plain>(&ctx, &activated.slot_identity)
        .expect("the row is registered");

    for _ in 0..5 {
        assert_eq!(recorded_failure(&fixture), None);
        row.submit(Call { answered: false })
            .await
            .expect_err("nobody answers");
    }
    let failure = recorded_failure(&fixture).expect("the status says why");
    assert_eq!(failure.reason().as_str(), "temporary");
    assert!(failure.message().starts_with("the service did not answer"));

    // Another run that binds the row changes nothing about it.
    fixture.activate(resource_id, &key).await.unwrap();
    assert_eq!(recorded_failure(&fixture), Some(failure));

    row.submit(Call { answered: true })
        .await
        .expect("answered after a short wait");
    assert_eq!(recorded_failure(&fixture), None);
}

/// `(phase, healthy, accepting)` this worker publishes for its only row.
#[cfg(feature = "rotation")]
fn reported(fixture: &Fixture) -> (&'static str, bool, bool) {
    let view = crate::resource_status::ResourceStatusView::of(&fixture.activator, &fixture.manager);
    let [(_, status)] = view.live.as_slice() else {
        panic!("one row is reported: {view:?}");
    };
    (status.phase.as_str(), status.healthy, status.accepting)
}

/// `(reason, slot)` of the failure this worker publishes for its only row.
#[cfg(feature = "rotation")]
fn reported_failure(fixture: &Fixture) -> Option<(&'static str, Option<String>)> {
    let view = crate::resource_status::ResourceStatusView::of(&fixture.activator, &fixture.manager);
    let (_, status) = view.live.into_iter().next().expect("one row is reported");
    let failure = status.failure?;
    Some((failure.reason().as_str(), failure.slot().map(str::to_owned)))
}

#[cfg(feature = "rotation")]
fn auth_slot(reason: &'static str) -> Option<(&'static str, Option<String>)> {
    Some((reason, Some(AUTH_SLOT.to_owned())))
}

/// Lets the fan-out reread every credential once more. Run on a paused clock.
#[cfg(feature = "rotation")]
async fn next_fanout_scan() {
    tokio::time::sleep(Duration::from_secs(31)).await;
}

#[cfg(feature = "rotation")]
const READY: (&str, bool, bool) = ("ready", true, true);
#[cfg(feature = "rotation")]
const FAILED: (&str, bool, bool) = ("failed", false, false);

/// No execution has to run into it: the status of a row stops being ready once
/// the fan-out finds that its credential was deleted or denies use.
#[cfg(feature = "rotation")]
#[rstest::rstest]
#[case::deleted(CredentialSlotResolveError::Revoked, "credential_missing", FAILED)]
#[case::needs_a_new_login(
    CredentialSlotResolveError::ReauthRequired,
    "credential_login_required",
    READY
)]
#[case::operation_unfinished(
    CredentialSlotResolveError::OperationBlocked {
        operation: nebula_credential::CredentialOperationKind::Revoke,
    },
    "credential_busy",
    READY
)]
#[tokio::test(start_paused = true)]
async fn an_idle_row_is_not_ready_while_its_credential_denies_use(
    #[case] denial: CredentialSlotResolveError,
    #[case] reason: &'static str,
    #[case] once_usable_again: (&'static str, bool, bool),
) {
    let mut fixture = Fixture::new();
    let _driver = fixture.start_fanout();
    let (resource_id, key) = slotted_row(&fixture).await;
    fixture.activate(resource_id, &key).await.unwrap();
    assert_eq!(reported(&fixture), READY);

    fixture.resolver.answer(Err(denial));
    next_fanout_scan().await;
    assert_eq!(reported(&fixture), FAILED);
    assert_eq!(reported_failure(&fixture), auth_slot(reason));

    fixture.resolver.answer(Ok((1, 1)));
    next_fanout_scan().await;
    assert_eq!(reported(&fixture), once_usable_again);
    let still_failed = once_usable_again == FAILED;
    assert_eq!(
        reported_failure(&fixture),
        auth_slot(reason).filter(|_| still_failed)
    );
}

/// What an activation recorded and what the registry row says about the same
/// credential are one failure, so two workers that met it differently do not
/// look like two problems.
#[cfg(feature = "rotation")]
#[rstest::rstest]
#[case(CredentialSlotResolveError::Revoked)]
#[case(CredentialSlotResolveError::ReauthRequired)]
#[case(CredentialSlotResolveError::OperationBlocked {
    operation: nebula_credential::CredentialOperationKind::Refresh,
})]
#[tokio::test(start_paused = true)]
async fn a_denial_reads_the_same_whoever_met_it(#[case] denial: CredentialSlotResolveError) {
    let failure = |fixture: &Fixture| {
        let view =
            crate::resource_status::ResourceStatusView::of(&fixture.activator, &fixture.manager);
        view.live.into_iter().next().unwrap().1.failure.unwrap()
    };

    let mut registered = Fixture::new();
    let _driver = registered.start_fanout();
    let (resource_id, key) = slotted_row(&registered).await;
    registered.activate(resource_id, &key).await.unwrap();
    registered.resolver.answer(Err(denial));
    next_fanout_scan().await;

    let never_registered = Fixture::new();
    let (resource_id, key) = slotted_row(&never_registered).await;
    never_registered.resolver.answer(Err(denial));
    assert!(never_registered.activate(resource_id, &key).await.is_err());

    assert_eq!(failure(&registered), failure(&never_registered));
}

/// The turn that met the denial failed, but the registration was kept: once
/// the credential is usable again the row is ready without another turn.
#[cfg(feature = "rotation")]
#[tokio::test(start_paused = true)]
async fn a_denial_an_activation_met_ends_with_the_denial() {
    let mut fixture = Fixture::new();
    let _driver = fixture.start_fanout();
    let (resource_id, key) = slotted_row(&fixture).await;
    fixture.activate(resource_id, &key).await.unwrap();

    fixture
        .resolver
        .answer(Err(CredentialSlotResolveError::ReauthRequired));
    assert!(fixture.activate(resource_id, &key).await.is_err());
    assert_eq!(reported(&fixture), FAILED);
    assert_eq!(
        reported_failure(&fixture),
        auth_slot("credential_login_required")
    );
    next_fanout_scan().await;
    assert_eq!(
        reported(&fixture),
        FAILED,
        "the credential still denies use"
    );

    // Logged in again: new material at the same credential.
    fixture.resolver.answer(Ok((2, 1)));
    next_fanout_scan().await;
    assert_eq!(reported(&fixture), READY);
}

/// A failure of the stored definition itself has no registration that could
/// recover: it is reported until an activation succeeds.
#[cfg(feature = "rotation")]
#[tokio::test(start_paused = true)]
async fn a_version_that_never_registered_stays_failed() {
    let mut fixture = Fixture::new();
    let _driver = fixture.start_fanout();
    let (resource_id, key) = slotted_row(&fixture).await;
    fixture.activate(resource_id, &key).await.unwrap();

    let mut stored = fixture
        .store
        .get(&fixture.scope, &resource_id.to_string())
        .await
        .unwrap()
        .unwrap();
    stored.config = serde_json::json!({ "label": "b" });
    stored.version = 1;
    fixture
        .store
        .update(&fixture.scope, stored, 0)
        .await
        .unwrap();
    fixture
        .resolver
        .answer(Err(CredentialSlotResolveError::ReauthRequired));
    assert!(fixture.activate(resource_id, &key).await.is_err());
    assert_eq!(reported(&fixture), FAILED);

    fixture.resolver.answer(Ok((1, 1)));
    next_fanout_scan().await;
    assert_eq!(
        reported(&fixture),
        FAILED,
        "the older version's registration says nothing about this one"
    );
    fixture.activate(resource_id, &key).await.unwrap();
    assert_eq!(reported(&fixture), READY);
}

// ── New material ───────────────────────────────────────────────────────────

/// A revoked registration takes no material any more; only a new one serves.
#[tokio::test]
async fn new_material_for_a_revoked_registration_registers_the_row_again() {
    let fixture = Fixture::new();
    let (resource_id, key) = slotted_row(&fixture).await;
    let activated = fixture.activate(resource_id, &key).await.unwrap();
    let _tainted = fixture
        .manager
        .taint_slot_for_identity(
            &activated.resource_key,
            activated.scope.clone(),
            AUTH_SLOT,
            &activated.slot_identity,
        )
        .expect("taint");
    let mut events = fixture.manager.subscribe_events();

    fixture.resolver.answer(Ok((2, 1)));
    fixture.activate(resource_id, &key).await.unwrap();

    assert_eq!(drain(&mut events).0, 1);
    acquire_row(&fixture, &key, &activated)
        .await
        .expect("the new registration serves");
}

#[tokio::test]
async fn the_availability_check_precedes_the_material_compare() {
    let fixture = Fixture::new();
    fixture.resolver.observes.store(true, Ordering::SeqCst);
    let mut events = fixture.manager.subscribe_events();
    let credential = CredentialId::new().to_string();
    let (resource_id, key) = fixture
        .store_row(
            "activation.slotted",
            "a",
            &[(AUTH_SLOT, credential.as_str())],
        )
        .await;
    fixture.resolver.answer(Ok((1, 1)));
    let activated = fixture.activate(resource_id, &key).await.unwrap();
    drain(&mut events);

    // Blocked at a material newer than the row's: still a block, not a
    // change to register again.
    *fixture.resolver.blocked_material.lock().unwrap() = (2, 2);
    fixture
        .resolver
        .answer(Err(CredentialSlotResolveError::ReauthRequired));
    let projections = fixture.resolver.calls.load(Ordering::SeqCst);
    std::assert_matches!(
        fixture.activate(resource_id, &key).await,
        Err(StoredResourceActivationError::Credential {
            source: CredentialSlotResolveError::ReauthRequired,
            ..
        })
    );
    assert_eq!(drain(&mut events), (0, 0));
    assert_eq!(fixture.resolver.calls.load(Ordering::SeqCst), projections);
    assert!(suspension(&fixture, &activated).is_some());
}

// ── Use revisions ──────────────────────────────────────────────────────────

/// The `(material_epoch, admission_epoch)` the activator tracks for the
/// row's only binding.
fn tracked_at(fixture: &Fixture, resource_id: ResourceId) -> (u64, u64) {
    let slot = fixture
        .activator
        .rows
        .get(&(fixture.scope.clone(), resource_id))
        .map(|entry| Arc::clone(entry.value()))
        .expect("the row is tracked");
    let tracked = slot.try_lock().expect("no activation holds the row");
    tracked
        .active
        .as_ref()
        .expect("the row is registered")
        .bindings[0]
        .at
}

/// Whether the row's gate already admits `at`: a fresh generation would be
/// published for anything newer.
fn gate_admits(
    fixture: &Fixture,
    activated: &ActivatedResource,
    at: CredentialObservedAt,
) -> nebula_resource::CredentialReopenOutcome {
    let ticket = fixture
        .manager
        .credential_gate_ticket(
            &activated.resource_key,
            &activated.scope,
            &activated.slot_identity,
        )
        .expect("ticket");
    fixture
        .manager
        .reopen_credential_row(
            &activated.resource_key,
            &activated.scope,
            &activated.slot_identity,
            AUTH_SLOT,
            ticket,
            at,
        )
        .expect("reopen")
}

async fn a_rename_does_not_register_again(observes: bool) {
    let fixture = Fixture::new();
    fixture.resolver.observes.store(observes, Ordering::SeqCst);
    fixture.resolver.admit_at(1);
    let mut events = fixture.manager.subscribe_events();
    let credential = CredentialId::new().to_string();
    let (resource_id, key) = fixture
        .store_row(
            "activation.slotted",
            "a",
            &[(AUTH_SLOT, credential.as_str())],
        )
        .await;
    fixture.resolver.answer(Ok((1, 1)));
    let activated = fixture.activate(resource_id, &key).await.unwrap();
    assert_eq!(drain(&mut events).0, 1);
    let projections = fixture.resolver.calls.load(Ordering::SeqCst);

    // A display rename: new aggregate revision, same material and use
    // revision (a `Preserve` write).
    fixture.resolver.answer(Ok((1, 2)));
    assert_eq!(
        fixture.activate(resource_id, &key).await.unwrap(),
        activated
    );
    assert_eq!(drain(&mut events), (0, 0), "observes: {observes}");
    if observes {
        assert_eq!(
            fixture.resolver.calls.load(Ordering::SeqCst),
            projections,
            "a rename is never projected"
        );
    }
}

#[tokio::test]
async fn a_rename_does_not_register_again_with_an_observer() {
    a_rename_does_not_register_again(true).await;
}

#[tokio::test]
async fn a_rename_does_not_register_again_without_an_observer() {
    a_rename_does_not_register_again(false).await;
}

/// A revoke claim acquired and abandoned between two activations: the next
/// activation sees only a higher use revision at the same material. The kept
/// registration admits new work under a fresh generation; the lease already
/// admitted is not closed and nothing registers again.
#[tokio::test]
async fn a_missed_denial_interval_readmits_the_kept_registration() {
    let fixture = Fixture::new();
    fixture.resolver.observes.store(true, Ordering::SeqCst);
    fixture.resolver.admit_at(1);
    let mut events = fixture.manager.subscribe_events();
    let credential = CredentialId::new().to_string();
    let (resource_id, key) = fixture
        .store_row(
            "activation.slotted",
            "a",
            &[(AUTH_SLOT, credential.as_str())],
        )
        .await;
    fixture.resolver.answer(Ok((1, 1)));
    let activated = fixture.activate(resource_id, &key).await.unwrap();
    let lease = acquire_row(&fixture, &key, &activated)
        .await
        .expect("the row serves")
        .downcast::<nebula_resource::ResourceGuard<Slotted>>()
        .expect("guard type");
    drain(&mut events);
    let projections = fixture.resolver.calls.load(Ordering::SeqCst);

    fixture.resolver.admit_at(2);
    assert_eq!(
        fixture.activate(resource_id, &key).await.unwrap(),
        activated
    );
    assert_eq!(drain(&mut events), (0, 0), "nothing registers again");
    assert_eq!(fixture.resolver.calls.load(Ordering::SeqCst), projections);
    assert!(!lease.is_closing(), "a readmission closes no lease");
    assert_eq!(tracked_at(&fixture, resource_id), (1, 2));
    assert_eq!(
        gate_admits(
            &fixture,
            &activated,
            CredentialObservedAt::new(1).with_admission_epoch(2)
        ),
        nebula_resource::CredentialReopenOutcome::NotSuspended,
        "the activation already readmitted revision 2"
    );

    // Steady again: the tracked revision matches, so the gate is not asked.
    fixture.activate(resource_id, &key).await.unwrap();
    assert_eq!(tracked_at(&fixture, resource_id), (1, 2));
    assert_eq!(drain(&mut events), (0, 0));
    drop(
        acquire_row(&fixture, &key, &activated)
            .await
            .expect("the readmitted row serves"),
    );
}

/// A reauthentication flag read at revision N is not cleared by an
/// `Available` read at N (a lagging read); the turn keeps failing with the
/// credential error until the flag's clearing (N+1) is observed.
#[tokio::test]
async fn a_reauth_at_a_revision_stays_suspended_until_a_newer_one() {
    let fixture = Fixture::new();
    fixture.resolver.observes.store(true, Ordering::SeqCst);
    fixture.resolver.admit_at(1);
    let mut events = fixture.manager.subscribe_events();
    let credential = CredentialId::new().to_string();
    let (resource_id, key) = fixture
        .store_row(
            "activation.slotted",
            "a",
            &[(AUTH_SLOT, credential.as_str())],
        )
        .await;
    fixture.resolver.answer(Ok((1, 1)));
    let activated = fixture.activate(resource_id, &key).await.unwrap();
    drain(&mut events);

    fixture.resolver.admit_at(2);
    fixture
        .resolver
        .answer(Err(CredentialSlotResolveError::ReauthRequired));
    std::assert_matches!(
        fixture.activate(resource_id, &key).await,
        Err(StoredResourceActivationError::Credential {
            source: CredentialSlotResolveError::ReauthRequired,
            ..
        })
    );
    assert!(suspension(&fixture, &activated).is_some());

    fixture.resolver.answer(Ok((1, 1)));
    std::assert_matches!(
        fixture.activate(resource_id, &key).await,
        Err(StoredResourceActivationError::Credential {
            source: CredentialSlotResolveError::ReauthRequired,
            ..
        }),
        "an Available read at the denial's revision reopens nothing"
    );
    assert!(suspension(&fixture, &activated).is_some());
    assert!(
        fixture
            .activator
            .row_states()
            .iter()
            .any(|state| matches!(state, RowState::Failed { .. })),
        "the turn's failure is recorded"
    );
    assert_eq!(drain(&mut events), (0, 0), "nothing registers again");

    fixture.resolver.admit_at(3);
    assert_eq!(
        fixture.activate(resource_id, &key).await.unwrap(),
        activated
    );
    assert!(suspension(&fixture, &activated).is_none());
    assert_eq!(drain(&mut events), (0, 0));
    assert!(
        fixture
            .activator
            .row_states()
            .iter()
            .all(|state| !matches!(state, RowState::Failed { .. }))
    );
    drop(
        acquire_row(&fixture, &key, &activated)
            .await
            .expect("the reopened row serves"),
    );
}

#[path = "activation_sqlite_tests.rs"]
mod sqlite_acceptance;
