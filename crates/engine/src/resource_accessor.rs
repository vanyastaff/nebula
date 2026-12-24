//! Engine-side [`ResourceAccessor`] implementation.
//!
//! [`EngineResourceAccessor`] bridges the engine's resource manager to the
//! [`ResourceAccessor`] capability trait consumed by actions. It serves each
//! row's per-unit checkout facade — a boxed
//! [`ResourceHandle<R>`](nebula_resource::call::ResourceHandle) for downcast
//! by action code (slot-identity-pinned, scope-aware) — and nothing else: a
//! raw lease ([`nebula_resource::ResourceGuard`]) bypasses the effect journal,
//! so it stays a host-only capability of the manager and never reaches an
//! action context.

use std::{any::Any, collections::HashMap, fmt, sync::Arc};

use nebula_core::{CoreError, ResourceKey, accessor::ResourceAccessor, scope::Scope};
use nebula_resource::{
    AcquireOptions, ErrorKind, Manager, ResourceContext, SlotIdentity, call::journal::EffectJournal,
};
use tokio_util::sync::CancellationToken;

use crate::resource::{RowRefusal, SlotRows};

/// Engine-side implementation of [`ResourceAccessor`].
///
/// Wraps an [`Arc<nebula_resource::Manager>`] and resolves rows using the
/// execution scope, the stored rows the node's slots bind and optional per-key
/// slot identities recorded at activation. It hands out a row's per-unit
/// checkout facade, by default through
/// [`Manager::handle_any_read_only`](nebula_resource::Manager::handle_any_read_only):
/// its units are cancelled with the node's cancellation token until their
/// first grant and bounded by the execution deadline
/// ([`with_deadline`](Self::with_deadline)).
///
/// The handles it hands out are read-only unless the engine gave a node's
/// accessor that node's effect journal: its handles then drive every
/// `Idempotent` and `Write` unit through the journal
/// ([`Manager::handle_any_journaled`](nebula_resource::Manager::handle_any_journaled)).
#[derive(Clone)]
pub struct EngineResourceAccessor {
    manager: Arc<Manager>,
    scope: Scope,
    cancel: CancellationToken,
    slot_identities: Arc<HashMap<ResourceKey, SlotIdentity>>,
    /// The stored rows the node's slots bind. Asked first: no other row may
    /// stand in for one of them, also when it cannot be had.
    rows: Arc<SlotRows>,
    /// The execution deadline bounding every managed row unit; `None` when
    /// the execution has no wall-clock budget.
    deadline: Option<std::time::Instant>,
    /// What the handed-out handles may do with effects.
    effects: HandleEffects,
}

/// The registry row a lookup means.
struct Row {
    identity: SlotIdentity,
    /// The node binds it: that it is gone is then an error, also for an action
    /// that can do without it.
    bound: bool,
}

/// The effect authority of an engine accessor's resource handles.
#[derive(Clone)]
enum HandleEffects {
    /// Reads only; an effect is refused with the detail, or the resource
    /// runtime's generic one.
    ReadOnly(Option<&'static str>),
    /// Effects are prepared, granted and recorded by the node's journal.
    Journaled(Arc<dyn EffectJournal>),
}

impl EngineResourceAccessor {
    /// Creates a new accessor backed by the given resource manager.
    #[must_use]
    pub fn new(manager: Arc<Manager>, scope: Scope, cancel: CancellationToken) -> Self {
        Self {
            manager,
            scope,
            cancel,
            slot_identities: Arc::new(HashMap::new()),
            rows: Arc::default(),
            deadline: None,
            effects: HandleEffects::ReadOnly(None),
        }
    }

    /// Hands out handles whose `Idempotent` and `Write` units `journal`
    /// prepares, grants and records, instead of read-only handles. The
    /// engine sets it only for a node whose admitted journaled action runs
    /// under that node attempt's journal.
    #[must_use]
    pub(crate) fn with_journal(mut self, journal: Arc<dyn EffectJournal>) -> Self {
        self.effects = HandleEffects::Journaled(journal);
        self
    }

    /// Keeps the handles read-only, refusing an effect with `detail` — why
    /// the node has no effect journal.
    #[must_use]
    pub(crate) fn with_read_only_detail(mut self, detail: &'static str) -> Self {
        self.effects = HandleEffects::ReadOnly(Some(detail));
        self
    }

    /// Bounds the units of every managed row this accessor hands out by
    /// `deadline` — the execution's wall-clock budget.
    #[must_use]
    pub fn with_deadline(mut self, deadline: Option<std::time::Instant>) -> Self {
        self.deadline = deadline;
        self
    }

    /// Overrides the default slot-identity map (key → resolved
    /// **collision-free structural** credential identity).
    #[must_use]
    pub fn with_slot_identities(
        mut self,
        slot_identities: HashMap<ResourceKey, SlotIdentity>,
    ) -> Self {
        self.slot_identities = Arc::new(slot_identities);
        self
    }

    /// Like [`with_slot_identities`](Self::with_slot_identities) but shares an
    /// existing `Arc` (per-execution snapshot on the engine).
    #[must_use]
    pub fn with_slot_identities_arc(
        mut self,
        slot_identities: Arc<HashMap<ResourceKey, SlotIdentity>>,
    ) -> Self {
        self.slot_identities = slot_identities;
        self
    }

    /// Serves the node's slots from the stored `rows` they bind, whatever other
    /// rows the manager has.
    #[must_use]
    pub(crate) fn with_node_rows(mut self, rows: Arc<SlotRows>) -> Self {
        self.rows = rows;
        self
    }

    /// The row a lookup by the kind `key` means.
    fn row_of_kind(&self, key: &ResourceKey) -> Result<Row, CoreError> {
        self.bound_or_host(self.rows.of_kind(key), key)
    }

    /// The row of the node's `slot`, which `key` says the kind of. A slot the
    /// node binds nothing to is left to the host's own rows; a row bound to
    /// another slot of the node never answers for it.
    fn row_of_slot(&self, slot: &str, key: &ResourceKey) -> Result<Row, CoreError> {
        self.bound_or_host(self.rows.of_slot(slot, key), key)
    }

    fn bound_or_host(
        &self,
        bound: Option<Result<&SlotIdentity, RowRefusal>>,
        key: &ResourceKey,
    ) -> Result<Row, CoreError> {
        match bound {
            Some(Ok(identity)) => Ok(Row {
                identity: identity.clone(),
                bound: true,
            }),
            Some(Err(refusal)) => Err(refusal.to_core_error(key)),
            None => Ok(Row {
                identity: self.host_row(key),
                bound: false,
            }),
        }
    }

    /// The row of `key` the host registered: the resolved structural slot
    /// identity recorded for it at activation, or [`SlotIdentity::Unbound`] when
    /// the key resolved no credential slots (the historical
    /// single-row-per-`(key, scope)` behaviour).
    fn host_row(&self, key: &ResourceKey) -> SlotIdentity {
        self.slot_identities
            .get(key)
            .cloned()
            .unwrap_or(SlotIdentity::Unbound)
    }

    fn resource_ctx(&self) -> ResourceContext {
        ResourceContext::minimal(self.scope.clone(), self.cancel.clone())
    }

    /// The resource handle of `row` under the accessor's effect authority.
    fn handle(
        &self,
        key: &ResourceKey,
        row: &Row,
    ) -> Result<Box<dyn Any + Send + Sync>, nebula_resource::Error> {
        let options = match self.deadline {
            Some(deadline) => AcquireOptions::default().with_deadline(deadline),
            None => AcquireOptions::default(),
        };
        let ctx = self.resource_ctx();
        let identity = &row.identity;
        match &self.effects {
            HandleEffects::Journaled(journal) => self.manager.handle_any_journaled(
                key,
                &ctx,
                &options,
                identity,
                Arc::clone(journal),
            ),
            HandleEffects::ReadOnly(Some(detail)) => self
                .manager
                .handle_any_read_only_because(key, &ctx, &options, identity, detail),
            HandleEffects::ReadOnly(None) => self
                .manager
                .handle_any_read_only(key, &ctx, &options, identity),
        }
    }

    /// [`handle`](Self::handle), or `None` when the host has no such row.
    fn try_handle(
        &self,
        key: &ResourceKey,
        row: &Row,
    ) -> Result<Option<Box<dyn Any + Send + Sync>>, CoreError> {
        match self.handle(key, row) {
            Ok(handle) => Ok(Some(handle)),
            Err(error) if !row.bound && matches!(error.kind(), ErrorKind::NotFound) => Ok(None),
            Err(error) => Err(error.to_core_error()),
        }
    }
}

impl fmt::Debug for EngineResourceAccessor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EngineResourceAccessor")
            .field("manager", &"<Manager>")
            .field("scope", &self.scope)
            .field(
                "journaled",
                &matches!(self.effects, HandleEffects::Journaled(_)),
            )
            .finish()
    }
}

impl ResourceAccessor for EngineResourceAccessor {
    fn has(&self, key: &ResourceKey) -> bool {
        self.row_of_kind(key).is_ok_and(|row| {
            self.manager
                .has_registered_for_scope_identity(key, &self.scope, &row.identity)
        })
    }

    fn resource_handle_any(
        &self,
        key: &ResourceKey,
    ) -> Result<Box<dyn Any + Send + Sync>, CoreError> {
        self.handle(key, &self.row_of_kind(key)?)
            .map_err(|error| error.to_core_error())
    }

    fn try_resource_handle_any(
        &self,
        key: &ResourceKey,
    ) -> Result<Option<Box<dyn Any + Send + Sync>>, CoreError> {
        self.try_handle(key, &self.row_of_kind(key)?)
    }

    fn resource_slot_any(
        &self,
        slot: &str,
        key: &ResourceKey,
    ) -> Result<Box<dyn Any + Send + Sync>, CoreError> {
        self.handle(key, &self.row_of_slot(slot, key)?)
            .map_err(|error| error.to_core_error())
    }

    fn try_resource_slot_any(
        &self,
        slot: &str,
        key: &ResourceKey,
    ) -> Result<Option<Box<dyn Any + Send + Sync>>, CoreError> {
        self.try_handle(key, &self.row_of_slot(slot, key)?)
    }
}

/// Build slot identities for activation from resolved `(slot, credential)`
/// pairs, keyed by the **collision-free structural**
/// [`SlotIdentity`].
///
/// This is constructed via
/// [`SlotIdentity::from_bindings`](nebula_resource::SlotIdentity::from_bindings)
/// over the **same** `(slot, credential)` pairs the resource-side register
/// path hashes, so the accessor addresses the *exact* registry row
/// `Manager::register_resolved` created (byte-identical structural key).
#[must_use]
pub fn slot_identities_for_key(
    key: ResourceKey,
    pairs: &[(&str, &str)],
) -> HashMap<ResourceKey, SlotIdentity> {
    let id = SlotIdentity::from_bindings(pairs.iter().copied());
    let mut map = HashMap::new();
    map.insert(key, id);
    map
}

#[cfg(test)]
mod tests {
    use std::{
        fmt,
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        },
    };

    use nebula_core::ResourceId;
    use nebula_resource::{
        Manager, RegistrationSpec, Resident, ResidentConfig, ResourceContext, ScopeLevel,
        SlotIdentity,
        error::Error,
        resource::{Metadata, Provider, ResourceConfig},
        topology::resident::ResidentProvider,
    };

    use super::*;
    use crate::resource::BoundRow;

    #[derive(Debug, Clone)]
    struct AccError(String);

    impl fmt::Display for AccError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(&self.0)
        }
    }

    impl std::error::Error for AccError {}

    impl From<AccError> for Error {
        fn from(e: AccError) -> Self {
            Error::permanent(e.0)
        }
    }

    #[derive(Clone, Debug, Default, nebula_schema::Schema, serde::Deserialize)]
    struct AccConfig;

    impl ResourceConfig for AccConfig {
        fn fingerprint(&self) -> u64 {
            // Unit struct: all instances identical — constant 0 is correct.
            0
        }
    }

    #[derive(Clone)]
    struct AccResource;

    impl nebula_resource::Component for AccResource {
        type Kind = nebula_resource::kind::Resource;
        type Config = AccConfig;

        const KEY: &'static str = "test.engine_accessor.acc";

        fn metadata() -> Metadata {
            Metadata::new(
                nebula_resource::metadata_name!("test.engine_accessor.acc"),
                "",
            )
        }
    }

    #[async_trait::async_trait]
    impl Provider for AccResource {
        type Instance = Arc<AtomicU64>;
        type Topology = Resident<Self>;

        async fn create(
            &self,
            _config: &AccConfig,
            _ctx: &ResourceContext,
        ) -> Result<Arc<AtomicU64>, Error> {
            Ok(Arc::new(AtomicU64::new(42)))
        }
    }

    nebula_resource::no_credential_slots!(AccResource);

    #[async_trait::async_trait]
    impl ResidentProvider for AccResource {
        fn is_alive_sync(&self, _runtime: &Arc<AtomicU64>) -> bool {
            true
        }
    }

    fn make_accessor(manager: Arc<Manager>) -> EngineResourceAccessor {
        EngineResourceAccessor::new(manager, Scope::default(), CancellationToken::new())
    }

    fn rk(key: &str) -> ResourceKey {
        ResourceKey::new(key).expect("valid resource key in test")
    }

    #[tokio::test]
    async fn has_returns_false_for_unregistered_key() {
        let accessor = make_accessor(Arc::new(Manager::new()));
        assert!(!accessor.has(&rk("postgres")));
    }

    #[tokio::test]
    async fn resource_handle_any_refuses_an_unregistered_key() {
        let accessor = make_accessor(Arc::new(Manager::new()));
        let result = accessor.resource_handle_any(&rk("postgres"));
        assert!(
            matches!(result, Err(CoreError::ResourceNotFound { .. })),
            "expected ResourceNotFound, got {result:?}"
        );
    }

    #[tokio::test]
    async fn try_resource_handle_any_returns_none_for_unregistered_key() {
        let accessor = make_accessor(Arc::new(Manager::new()));
        let result = accessor.try_resource_handle_any(&rk("postgres"));
        assert!(matches!(result, Ok(None)));
    }

    #[tokio::test]
    async fn resource_handle_any_serves_a_registered_row() {
        let manager = Arc::new(Manager::new());
        manager
            .register(RegistrationSpec {
                resource: AccResource,
                config: AccConfig,
                scope: ScopeLevel::Global,
                slot_identity: SlotIdentity::Unbound,
                topology: Resident::<AccResource>::new(ResidentConfig::default()),
                recovery_gate: None,
                rate_limit: None,
            })
            .expect("register");

        let accessor = make_accessor(Arc::clone(&manager));
        let row = row_of(&accessor);
        assert_eq!(row.submit(Read).await.expect("a read runs"), 42);
    }

    /// A kind the node binds but cannot get is refused with its reason, also
    /// to an action that can do without it, and although another row of the
    /// kind is right there.
    #[tokio::test]
    async fn a_refused_kind_is_never_absent_nor_served_by_another_row() {
        let manager = Arc::new(Manager::new());
        register_acc(&manager, SlotIdentity::Unbound, None);
        let key = nebula_resource::key_of::<AccResource>();
        assert!(make_accessor(Arc::clone(&manager)).has(&key));

        let mut two = SlotRows::default();
        for slot in ["source", "target"] {
            let row = BoundRow::Refused(RowRefusal::no_activator());
            two.bind(slot, key.clone(), ResourceId::new(), row);
        }
        let accessor = make_accessor(manager).with_node_rows(Arc::new(two));
        assert!(!accessor.has(&key));
        for (error, why) in [
            (
                accessor.resource_handle_any(&key).err(),
                "several stored resources",
            ),
            (
                accessor.try_resource_handle_any(&key).err(),
                "several stored resources",
            ),
            (
                accessor.resource_slot_any("source", &key).err(),
                "slot `source`: this engine is not configured",
            ),
            (
                accessor.try_resource_slot_any("target", &key).err(),
                "slot `target`: this engine is not configured",
            ),
        ] {
            let Some(CoreError::ResourceUnavailable {
                detail, retryable, ..
            }) = error
            else {
                panic!("expected the refusal, got {error:?}");
            };
            assert!(detail.contains(why), "{detail}");
            assert!(!retryable);
        }
    }

    /// The identity of a stored row, as its activation registers it.
    fn stored(row: ResourceId) -> SlotIdentity {
        SlotIdentity::from_row_bindings(Some(&row.to_string()), std::iter::empty())
    }

    /// Two slots of one node bind two rows of one kind, and each gets its own.
    /// A slot nothing is bound to gets neither, but the host's own row if there
    /// is one.
    #[tokio::test]
    async fn each_slot_is_served_by_the_row_it_binds() {
        let manager = Arc::new(Manager::new());
        let key = nebula_resource::key_of::<AccResource>();
        let rows = [ResourceId::new(), ResourceId::new()];
        let mut bound = SlotRows::default();
        for (slot, row) in ["source", "target"].into_iter().zip(rows) {
            register_acc(&manager, stored(row), None);
            bound.bind(slot, key.clone(), row, BoundRow::Registered(stored(row)));
        }
        let accessor = make_accessor(Arc::clone(&manager)).with_node_rows(Arc::new(bound));

        let row_of = |slot| {
            *accessor
                .resource_slot_any(slot, &key)
                .expect("the slot is bound")
                .downcast::<ResourceHandle<AccResource>>()
                .expect("a handle")
        };
        // Each row has an instance of its own.
        row_of("target").submit(Count).await.expect("counted");
        assert_eq!(row_of("target").submit(Read).await.expect("read"), 43);
        assert_eq!(row_of("source").submit(Read).await.expect("read"), 42);

        assert!(
            accessor
                .try_resource_slot_any("cache", &key)
                .expect("nothing failed")
                .is_none(),
            "a row of another slot does not stand in"
        );
        assert!(accessor.resource_slot_any("cache", &key).is_err());
        register_acc(&manager, SlotIdentity::Unbound, None);
        assert!(accessor.resource_slot_any("cache", &key).is_ok());
    }

    /// One row in two slots of a node is still the one a lookup by kind means.
    #[tokio::test]
    async fn a_row_in_two_slots_answers_for_its_kind() {
        let manager = Arc::new(Manager::new());
        let key = nebula_resource::key_of::<AccResource>();
        let row = ResourceId::new();
        register_acc(&manager, stored(row), None);
        let mut bound = SlotRows::default();
        for slot in ["source", "target"] {
            bound.bind(slot, key.clone(), row, BoundRow::Registered(stored(row)));
        }
        let accessor = make_accessor(manager).with_node_rows(Arc::new(bound));
        assert!(accessor.has(&key));
        assert!(accessor.resource_handle_any(&key).is_ok());
    }

    /// The factory asks for another provider than the slot declares: refused,
    /// not served by a host's row of that provider.
    #[tokio::test]
    async fn a_slot_bound_to_another_kind_is_refused() {
        let manager = Arc::new(Manager::new());
        register_acc(&manager, SlotIdentity::Unbound, None);
        let row = ResourceId::new();
        let mut bound = SlotRows::default();
        let other = ResourceKey::new("test.other").expect("key");
        bound.bind("db", other, row, BoundRow::Registered(stored(row)));
        let accessor = make_accessor(manager).with_node_rows(Arc::new(bound));

        let key = nebula_resource::key_of::<AccResource>();
        let error = accessor
            .try_resource_slot_any("db", &key)
            .expect_err("another kind is bound");
        assert!(error.to_string().contains("slot `db`"), "{error}");
        assert!(error.to_string().contains("another kind"), "{error}");
    }

    /// A row the node binds and that is gone is an error, also for an action
    /// that can do without a resource: it was configured.
    #[tokio::test]
    async fn a_bound_row_that_is_gone_is_not_absent() {
        let row = ResourceId::new();
        let key = nebula_resource::key_of::<AccResource>();
        let mut bound = SlotRows::default();
        bound.bind("db", key.clone(), row, BoundRow::Registered(stored(row)));
        let accessor = make_accessor(Arc::new(Manager::new())).with_node_rows(Arc::new(bound));

        assert!(!accessor.has(&key));
        for gone in [
            accessor.try_resource_slot_any("db", &key).err(),
            accessor.try_resource_handle_any(&key).err(),
        ] {
            assert!(
                matches!(gone, Some(CoreError::ResourceNotFound { .. })),
                "{gone:?}"
            );
        }
    }

    #[tokio::test]
    async fn debug_redacts_manager() {
        let accessor = make_accessor(Arc::new(Manager::new()));
        let debug = format!("{accessor:?}");
        assert!(debug.contains("<Manager>"));
    }

    #[tokio::test]
    async fn handles_use_the_recorded_slot_identity_not_unbound() {
        let manager = Arc::new(Manager::new());
        let key = nebula_resource::key_of::<AccResource>();
        let bound = SlotIdentity::from_bindings([("slot", "cred-a")]);

        manager
            .register(RegistrationSpec {
                resource: AccResource,
                config: AccConfig,
                scope: ScopeLevel::Global,
                slot_identity: bound.clone(),
                topology: Resident::<AccResource>::new(ResidentConfig::default()),
                recovery_gate: None,
                rate_limit: None,
            })
            .expect("register cred-bound row");

        let accessor = make_accessor(Arc::clone(&manager))
            .with_slot_identities(HashMap::from([(key.clone(), bound)]));
        assert!(accessor.has(&key));
        let row = accessor
            .try_resource_handle_any(&key)
            .expect("lookup with matching slot identity")
            .expect("the cred-bound row is served");
        let row = row
            .downcast::<ResourceHandle<AccResource>>()
            .expect("ResourceHandle downcast");
        assert_eq!(row.submit(Read).await.expect("a read runs"), 42);

        // The unbound identity never reaches a credential-bound row.
        let unbound = make_accessor(Arc::clone(&manager));
        assert!(!unbound.has(&key));
        assert!(
            unbound
                .try_resource_handle_any(&key)
                .expect("lookup")
                .is_none()
        );

        let wrong = make_accessor(manager).with_slot_identities(HashMap::from([(
            key.clone(),
            SlotIdentity::from_bindings([("slot", "other")]),
        )]));
        assert!(
            !wrong.has(&key),
            "has must not see cred-bound row under a different slot identity"
        );
        let missing = wrong.try_resource_handle_any(&key).expect("try lookup");
        assert!(missing.is_none());
    }

    // ── managed rows ─────────────────────────────────────────────────────

    use nebula_resource::{
        call::{Cost, Effect, Operation, OperationCx, OperationError, ResourceHandle, SentState},
        rate_limit::{Rate, RowLimit},
    };

    /// Registers the fixture under `identity`, limited to `limit`.
    fn register_acc(manager: &Manager, identity: SlotIdentity, limit: Option<RowLimit>) {
        manager
            .register(RegistrationSpec {
                resource: AccResource,
                config: AccConfig,
                scope: ScopeLevel::Global,
                slot_identity: identity,
                topology: Resident::<AccResource>::new(ResidentConfig::default()),
                recovery_gate: None,
                rate_limit: limit,
            })
            .expect("register");
    }

    fn row_of(accessor: &EngineResourceAccessor) -> ResourceHandle<AccResource> {
        *accessor
            .resource_handle_any(&nebula_resource::key_of::<AccResource>())
            .expect("managed row")
            .downcast::<ResourceHandle<AccResource>>()
            .expect("ResourceHandle downcast")
    }

    /// Reads the instance's value in one attempt costing one permit.
    #[derive(serde::Serialize, serde::Deserialize)]
    struct Read;

    impl Operation<AccResource> for Read {
        type Output = u64;
        const KEY: &'static str = "acc.read";
        const EFFECT: Effect = Effect::Read;

        async fn run(self, cx: &mut OperationCx<'_, AccResource>) -> Result<u64, OperationError> {
            cx.call(Cost::ONE, async |value, ()| {
                Ok(value.load(Ordering::Relaxed))
            })
            .await
        }
    }

    /// Counts the instance's value up, in a unit a read-only handle takes.
    #[derive(serde::Serialize, serde::Deserialize)]
    struct Count;

    impl Operation<AccResource> for Count {
        type Output = u64;
        const KEY: &'static str = "acc.count";
        const EFFECT: Effect = Effect::Read;

        async fn run(self, cx: &mut OperationCx<'_, AccResource>) -> Result<u64, OperationError> {
            cx.call(Cost::ONE, async |value, ()| {
                Ok(value.fetch_add(1, Ordering::Relaxed))
            })
            .await
        }
    }

    /// Records the unit's deadline.
    #[derive(Default, serde::Serialize, serde::Deserialize)]
    struct UnitDeadline {
        #[serde(skip)]
        seen: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    }

    impl Operation<AccResource> for UnitDeadline {
        type Output = ();
        const KEY: &'static str = "acc.unit_deadline";
        const EFFECT: Effect = Effect::Read;

        async fn run(self, cx: &mut OperationCx<'_, AccResource>) -> Result<(), OperationError> {
            *self.seen.lock().expect("deadline cell") = Some(cx.deadline());
            Ok(())
        }
    }

    /// The deadline a unit of `row` runs under.
    async fn unit_deadline(row: &ResourceHandle<AccResource>) -> std::time::Instant {
        let probe = UnitDeadline::default();
        let seen = Arc::clone(&probe.seen);
        row.submit(probe).await.expect("deadline");
        seen.lock().expect("deadline cell").expect("the unit ran")
    }

    #[tokio::test]
    async fn resource_handle_any_serves_the_row_of_the_recorded_slot_identity() {
        let manager = Arc::new(Manager::new());
        let key = nebula_resource::key_of::<AccResource>();
        let bound = SlotIdentity::from_bindings([("slot", "cred-a")]);
        register_acc(&manager, bound.clone(), None);

        let accessor = make_accessor(Arc::clone(&manager))
            .with_slot_identities(HashMap::from([(key.clone(), bound)]));
        let row = row_of(&accessor);
        assert_eq!(row.submit(Read).await.expect("granted"), 42);

        let wrong = make_accessor(manager).with_slot_identities(HashMap::from([(
            key.clone(),
            SlotIdentity::from_bindings([("slot", "other")]),
        )]));
        let error = wrong
            .resource_handle_any(&key)
            .expect_err("another identity's row is not served");
        assert!(
            matches!(error, CoreError::ResourceNotFound { .. }),
            "not found, got {error:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_accessor_token_cancels_a_unit_queued_for_quota() {
        let manager = Arc::new(Manager::new());
        // One permit a minute: the second unit's slot lands inside its
        // deadline, so it waits rather than being refused `Exhausted`.
        let per_minute = Rate::new(std::num::NonZeroU32::MIN, std::time::Duration::from_mins(1))
            .expect("valid rate");
        register_acc(
            &manager,
            SlotIdentity::Unbound,
            Some(RowLimit::rate(per_minute)),
        );
        let token = CancellationToken::new();
        let accessor = EngineResourceAccessor::new(manager, Scope::default(), token.clone());
        let row = row_of(&accessor);

        row.submit(Read).await.expect("books the hour's permit");
        let queued = tokio::spawn(row.submit(Read));
        tokio::task::yield_now().await;
        assert!(!queued.is_finished(), "waiting for quota");
        token.cancel();
        let error = queued.await.expect("joined").expect_err("cancelled");
        assert_eq!(*error.kind(), ErrorKind::Cancelled);
        assert_eq!(error.sent(), SentState::NotSent);
    }

    /// A write the provider would apply.
    #[derive(serde::Serialize, serde::Deserialize)]
    struct Bump;

    impl Operation<AccResource> for Bump {
        type Output = u64;
        const KEY: &'static str = "acc.bump";
        const EFFECT: Effect = Effect::Write;

        async fn run(self, cx: &mut OperationCx<'_, AccResource>) -> Result<u64, OperationError> {
            cx.call(Cost::ONE, async |value, ()| {
                Ok(value.fetch_add(1, Ordering::Relaxed))
            })
            .await
        }
    }

    #[tokio::test]
    async fn read_only_handles_refuse_writes_with_the_accessors_detail() {
        let manager = Arc::new(Manager::new());
        register_acc(&manager, SlotIdentity::Unbound, None);

        let plain = row_of(&make_accessor(Arc::clone(&manager)));
        let refused = plain.submit(Bump).await.expect_err("read-only");
        assert_eq!(
            refused.detail(),
            "managed row effect requires execution-owner authority"
        );

        let storeless = row_of(
            &make_accessor(Arc::clone(&manager))
                .with_read_only_detail("journaled effects need execution stores"),
        );
        let refused = storeless.submit(Bump).await.expect_err("read-only");
        assert_eq!(refused.detail(), "journaled effects need execution stores");
        assert_eq!(refused.sent(), SentState::NotSent);
        assert_eq!(storeless.submit(Read).await.expect("a read runs"), 42);
    }

    #[tokio::test(start_paused = true)]
    async fn the_execution_deadline_bounds_every_unit() {
        let manager = Arc::new(Manager::new());
        register_acc(&manager, SlotIdentity::Unbound, None);
        let deadline = tokio::time::Instant::now().into_std() + std::time::Duration::from_secs(40);

        let bounded = make_accessor(Arc::clone(&manager)).with_deadline(Some(deadline));
        assert_eq!(unit_deadline(&row_of(&bounded)).await, deadline);

        let unbounded = make_accessor(manager);
        let capped = unit_deadline(&row_of(&unbounded)).await;
        assert_eq!(
            capped,
            tokio::time::Instant::now().into_std() + nebula_resource::call::OPERATION_DEADLINE_CAP
        );
    }
}
