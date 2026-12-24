//! Test utilities for action authors.
#![allow(missing_docs)]

use std::{any::Any, collections::HashMap, future::Future, pin::Pin, sync::Arc, time::Duration};

use nebula_core::{
    CoreError, CredentialId, CredentialKey, ResourceKey,
    accessor::{CredentialAccessor, Logger, ResourceAccessor},
    node_key,
    scope::{Principal, Scope},
};
use nebula_credential::{
    Credential, CredentialGuard, CredentialGuardMetadata, ErasedCredentialGuard, key_of,
};
use nebula_resource::{AcquireOptions, Manager, ResourceContext, SlotIdentity};
use tokio_util::sync::CancellationToken;

use crate::{
    capability::{ExecutionEmitter, TriggerScheduler},
    error::ActionError,
    result::ActionResult,
    stateful::StatefulAction,
    trigger::TriggerAction,
};

/// What the [upgrade](crate::ActionUpgrade) of the action `A` makes of the
/// parameters that a node has for the older version `from`.
///
/// The build does not have the older form any more, so a wrong name of an older
/// field shows only here. `parameters` is what a workflow stores for a node:
/// `{"data": {..}, "sources": [..]}`.
///
/// This runs the steps and nothing else. The server also drops a plain text from
/// a field that holds a secret now, and tells of a node that has no parameters.
///
/// ```
/// # use nebula_action::{Action, ActionMetadata, ActionUpgrade, MetadataVersion, metadata_name};
/// # use nebula_schema::{Property, Schema, field_key};
/// # struct Input;
/// # impl nebula_schema::HasSchema for Input {
/// #     fn schema() -> Result<nebula_schema::ValidSchema, nebula_schema::ValidationReport> {
/// #         Schema::builder().property(Property::string(field_key!("title"))).build()
/// #     }
/// # }
/// # impl<'de> serde::Deserialize<'de> for Input {
/// #     fn deserialize<D: serde::Deserializer<'de>>(_: D) -> Result<Self, D::Error> { Ok(Self) }
/// # }
/// # struct SendMessage;
/// # impl Action for SendMessage {
/// #     const KEY: &'static str = "test.send";
/// #     type Input = Input;
/// #     type Output = serde_json::Value;
/// #     fn metadata() -> ActionMetadata {
/// #         ActionMetadata::new(metadata_name!("Send message"), "Sends a message")
/// #             .with_version(MetadataVersion::new(2, 0, 0))
/// #             .with_upgrade(
/// #                 ActionUpgrade::from_version(&MetadataVersion::new(1, 0, 0))
/// #                     .move_value("/subject", "/title"),
/// #             )
/// #     }
/// #     fn dependencies() -> &'static nebula_action::Dependencies {
/// #         static NONE: std::sync::OnceLock<nebula_action::Dependencies> = std::sync::OnceLock::new();
/// #         NONE.get_or_init(nebula_action::Dependencies::new)
/// #     }
/// # }
/// use nebula_action::testing::upgrade_parameters;
/// use serde_json::json;
///
/// let older = json!({"data": {"subject": "Hi"}});
/// let upgraded = upgrade_parameters::<SendMessage>(&MetadataVersion::new(1, 4, 0), older)?;
/// assert_eq!(serde_json::to_value(&upgraded.parameters)?, json!({"data": {"title": "Hi"}}));
/// # Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
/// ```
///
/// # Errors
///
/// The metadata of the action is refused, it has no upgrade from this version,
/// or `parameters` is not a record of parameters.
pub fn upgrade_parameters<A: crate::Action>(
    from: &nebula_metadata::MetadataVersion,
    parameters: serde_json::Value,
) -> Result<nebula_workflow::UpgradedParameters, Box<dyn std::error::Error + Send + Sync>> {
    let action = A::metadata().admit_for::<A>(crate::ActionKind::Control)?;
    let line = nebula_workflow::VersionLine::of(from);
    let upgrade = action
        .upgrades()
        .iter()
        .find(|upgrade| upgrade.from == line)
        .ok_or_else(|| format!("`{}` has no upgrade from {line}", A::KEY))?;
    let parameters: nebula_workflow::NodeParameters = serde_json::from_value(parameters)?;
    Ok(parameters.upgrade(&upgrade.steps, action.base().schema())?)
}

type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Builds the guard of one slot, once per resolution, as the engine does.
type GuardFactory = Arc<dyn Fn() -> ErasedCredentialGuard + Send + Sync>;

// Test contexts are type aliases over the concrete runtime contexts so action
// authors test against the same `ActionRuntimeContext` / `TriggerRuntimeContext`
// shapes the engine supplies in production. Duplicating a parallel "test"
// concrete type drifts — callers can still set identity, scope, and
// capabilities via `TestContextBuilder` or the `.with_*` builders.
pub type TestActionContext = crate::context::ActionRuntimeContext;
pub type TestTriggerContext = crate::context::TriggerRuntimeContext;

/// Builds a test [`ActionRuntimeContext`](crate::context::ActionRuntimeContext)
/// (or a trigger context) with in-memory capabilities.
///
/// # Credentials
///
/// [`with_credential`](Self::with_credential) binds material to a slot under
/// the slot's key, the way the engine does. The built context then resolves
/// `#[credential]` fields (and
/// [`credential_by_slot`](crate::ActionContextExt::credential_by_slot)): a slot
/// nothing was bound to is an error, or `None` when the slot is optional, and
/// material of another credential type is refused.
///
/// # Resources
///
/// An action reaches a resource only through a
/// [`ResourceHandle<R>`](nebula_resource::call::ResourceHandle) slot, so the
/// harness serves handles from a real [`Manager`]: register the rows the
/// action needs on a manager and pass it to
/// [`with_resource_manager`](Self::with_resource_manager). The built context
/// then resolves `#[resource]` fields (and
/// [`resource_handle_by_slot`](crate::ActionContextExt::resource_handle_by_slot))
/// to the row registered under [`SlotIdentity::Unbound`], bound to the context's
/// cancellation token. Without a manager every lookup fails closed and an
/// optional slot reads as absent.
///
/// An action with two resources of one kind needs a row for each. Register them
/// under identities of their own and say which slot gets which with
/// [`with_resource_slot`](Self::with_resource_slot).
///
/// The test handles carry library effect semantics: every unit runs, with
/// no effect journal. The engine is stricter — it journals the `Idempotent`
/// and `Write` units of a `Journaled` action and refuses them on a
/// `ReadOnly` or `Remote` one — so assert effect routing in an engine test.
pub struct TestContextBuilder {
    credentials: HashMap<String, GuardFactory>,
    resource_manager: Option<Arc<Manager>>,
    resource_slots: HashMap<String, SlotIdentity>,
    input: Option<serde_json::Value>,
    support_inputs: HashMap<nebula_core::PortKey, Vec<serde_json::Value>>,
    logs: Arc<SpyLogger>,
}

impl TestContextBuilder {
    #[must_use]
    pub fn new() -> Self {
        Self {
            credentials: HashMap::new(),
            resource_manager: None,
            resource_slots: HashMap::new(),
            input: None,
            support_inputs: HashMap::new(),
            logs: Arc::new(SpyLogger::new()),
        }
    }

    #[must_use]
    pub fn minimal() -> Self {
        Self::new()
    }

    /// Binds `material` of the credential type `C` to the slot `slot` (see the
    /// [type docs](Self#credentials)).
    #[must_use]
    pub fn with_credential<C>(mut self, slot: impl Into<String>, material: C::Scheme) -> Self
    where
        C: Credential,
        C::Scheme: Clone,
    {
        let id = CredentialId::new();
        let bind = move || {
            ErasedCredentialGuard::from_typed(
                CredentialGuard::new(material.clone()),
                CredentialGuardMetadata::new(id, key_of::<C>(), 1, 1),
            )
        };
        self.credentials.insert(slot.into(), Arc::new(bind));
        self
    }

    /// Serves [`ResourceHandle<R>`](nebula_resource::call::ResourceHandle)s
    /// for the rows registered on `manager` (see the
    /// [type docs](Self#resources)).
    #[must_use]
    pub fn with_resource_manager(mut self, manager: Arc<Manager>) -> Self {
        self.resource_manager = Some(manager);
        self
    }

    /// Binds the slot `slot` to the row registered under `row` on the manager
    /// (see the [type docs](Self#resources)). A row that is not registered is an
    /// error, for an optional slot too.
    #[must_use]
    pub fn with_resource_slot(mut self, slot: impl Into<String>, row: SlotIdentity) -> Self {
        self.resource_slots.insert(slot.into(), row);
        self
    }

    #[must_use]
    pub fn with_input(mut self, input: serde_json::Value) -> Self {
        self.input = Some(input);
        self
    }

    #[must_use]
    pub fn input(&self) -> Option<&serde_json::Value> {
        self.input.as_ref()
    }

    #[must_use]
    pub fn with_support_input(
        mut self,
        port: nebula_core::PortKey,
        value: serde_json::Value,
    ) -> Self {
        self.support_inputs.entry(port).or_default().push(value);
        self
    }

    #[must_use]
    pub fn spy_logger(&self) -> Arc<SpyLogger> {
        Arc::clone(&self.logs)
    }

    #[must_use]
    pub fn build(self) -> crate::context::ActionRuntimeContext {
        use nebula_core::id::{ExecutionId, WorkflowId};
        let cancel = CancellationToken::new();
        let base = Arc::new(
            nebula_core::BaseContext::builder(Scope::default())
                .principal(Principal::System)
                .cancellation(cancel.clone())
                .build()
                .expect("scope + principal must produce a valid BaseContext"),
        );
        crate::context::ActionRuntimeContext::new(
            base,
            ExecutionId::new(),
            node_key!("test"),
            WorkflowId::new(),
        )
        .with_resources(Arc::new(TestResourceAccessor {
            manager: self.resource_manager,
            slots: self.resource_slots,
            cancel,
        }))
        .with_credentials(Arc::new(TestCredentialAccessor {
            credentials: self.credentials,
        }))
        .with_logger(self.logs)
        .with_support_inputs(crate::SupportInputs::new(self.support_inputs))
    }

    #[must_use]
    pub fn build_trigger(
        self,
    ) -> (
        crate::context::TriggerRuntimeContext,
        Arc<SpyEmitter>,
        Arc<SpyScheduler>,
    ) {
        use nebula_core::id::WorkflowId;
        let emitter = Arc::new(SpyEmitter::new());
        let scheduler = Arc::new(SpyScheduler::new());
        let cancel = CancellationToken::new();
        let base = Arc::new(
            nebula_core::BaseContext::builder(Scope::default())
                .principal(Principal::System)
                .cancellation(cancel.clone())
                .build()
                .expect("scope + principal must produce a valid BaseContext"),
        );
        let ctx =
            crate::context::TriggerRuntimeContext::new(base, WorkflowId::new(), node_key!("test"))
                .with_resources(Arc::new(TestResourceAccessor {
                    manager: self.resource_manager,
                    slots: self.resource_slots,
                    cancel,
                }))
                .with_credentials(Arc::new(TestCredentialAccessor {
                    credentials: self.credentials,
                }))
                .with_logger(self.logs)
                .with_scheduler(Arc::clone(&scheduler) as Arc<dyn TriggerScheduler>)
                .with_emitter(Arc::clone(&emitter) as Arc<dyn ExecutionEmitter>);
        (ctx, emitter, scheduler)
    }
}

impl Default for TestContextBuilder {
    fn default() -> Self {
        Self::new()
    }
}

pub struct SpyLogger {
    entries: parking_lot::Mutex<Vec<(nebula_core::accessor::LogLevel, String)>>,
}

impl SpyLogger {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: parking_lot::Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub fn entries(&self) -> Vec<(nebula_core::accessor::LogLevel, String)> {
        self.entries.lock().clone()
    }

    #[must_use]
    pub fn messages(&self) -> Vec<String> {
        self.entries
            .lock()
            .iter()
            .map(|(_, msg)| msg.clone())
            .collect()
    }

    #[must_use]
    pub fn contains(&self, substring: &str) -> bool {
        self.entries
            .lock()
            .iter()
            .any(|(_, message)| message.contains(substring))
    }

    #[must_use]
    pub fn count(&self) -> usize {
        self.entries.lock().len()
    }
}

impl Default for SpyLogger {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for SpyLogger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpyLogger")
            .field("count", &self.count())
            .finish()
    }
}

impl Logger for SpyLogger {
    fn log(&self, level: nebula_core::accessor::LogLevel, message: &str) {
        self.entries.lock().push((level, message.to_owned()));
    }

    fn log_with_fields(
        &self,
        level: nebula_core::accessor::LogLevel,
        message: &str,
        fields: &[(&str, &str)],
    ) {
        if fields.is_empty() {
            self.log(level, message);
            return;
        }
        let suffix = fields
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(" ");
        self.log(level, &format!("{message} {suffix}"));
    }
}

/// Serves the material bound with [`TestContextBuilder::with_credential`].
struct TestCredentialAccessor {
    credentials: HashMap<String, GuardFactory>,
}

impl TestCredentialAccessor {
    fn bound(&self, slot: &CredentialKey) -> Option<Box<dyn Any + Send + Sync>> {
        let bind = self.credentials.get(slot.as_str())?;
        Some(Box::new(bind()))
    }
}

impl CredentialAccessor for TestCredentialAccessor {
    fn has(&self, slot: &CredentialKey) -> bool {
        self.credentials.contains_key(slot.as_str())
    }

    fn resolve_any(
        &self,
        slot: &CredentialKey,
    ) -> BoxFut<'_, Result<Box<dyn Any + Send + Sync>, CoreError>> {
        let bound = self
            .bound(slot)
            .ok_or_else(|| CoreError::CredentialAccessDenied {
                capability: slot.as_str().to_owned(),
                action_id: "test".to_owned(),
            });
        Box::pin(async move { bound })
    }

    fn try_resolve_any(
        &self,
        slot: &CredentialKey,
    ) -> BoxFut<'_, Result<Option<Box<dyn Any + Send + Sync>>, CoreError>> {
        let bound = self.bound(slot);
        Box::pin(async move { Ok(bound) })
    }
}

/// Serves the handles of a test [`Manager`]'s rows (see
/// [`TestContextBuilder#resources`]).
struct TestResourceAccessor {
    manager: Option<Arc<Manager>>,
    slots: HashMap<String, SlotIdentity>,
    cancel: CancellationToken,
}

impl TestResourceAccessor {
    fn handle(
        &self,
        key: &ResourceKey,
        row: &SlotIdentity,
    ) -> Result<Box<dyn Any + Send + Sync>, CoreError> {
        let Some(manager) = &self.manager else {
            return Err(CoreError::resource_unavailable(
                key.as_str(),
                "the test context has no resource manager; use TestContextBuilder::with_resource_manager",
                false,
                None,
            ));
        };
        manager
            .handle_any(
                key,
                &ResourceContext::minimal(Scope::default(), self.cancel.clone()),
                &AcquireOptions::default(),
                row,
            )
            .map_err(|error| error.to_core_error())
    }
}

impl ResourceAccessor for TestResourceAccessor {
    fn has(&self, key: &ResourceKey) -> bool {
        self.manager.as_ref().is_some_and(|manager| {
            manager.has_registered_for_scope_identity(
                key,
                &Scope::default(),
                &SlotIdentity::Unbound,
            )
        })
    }

    fn resource_handle_any(
        &self,
        key: &ResourceKey,
    ) -> Result<Box<dyn Any + Send + Sync>, CoreError> {
        self.handle(key, &SlotIdentity::Unbound)
    }

    fn try_resource_handle_any(
        &self,
        key: &ResourceKey,
    ) -> Result<Option<Box<dyn Any + Send + Sync>>, CoreError> {
        if self.manager.is_none() {
            return Ok(None);
        }
        match self.resource_handle_any(key) {
            Ok(handle) => Ok(Some(handle)),
            Err(CoreError::ResourceNotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn resource_slot_any(
        &self,
        slot: &str,
        key: &ResourceKey,
    ) -> Result<Box<dyn Any + Send + Sync>, CoreError> {
        match self.slots.get(slot) {
            Some(row) => self.handle(key, row),
            None => self.resource_handle_any(key),
        }
    }

    fn try_resource_slot_any(
        &self,
        slot: &str,
        key: &ResourceKey,
    ) -> Result<Option<Box<dyn Any + Send + Sync>>, CoreError> {
        match self.slots.get(slot) {
            Some(row) => self.handle(key, row).map(Some),
            None => self.try_resource_handle_any(key),
        }
    }
}

/// One observation recorded by [`SpyEmitter`].
#[derive(Debug, Clone)]
pub struct SpyEmission {
    /// The serialized workflow input payload.
    pub input: serde_json::Value,
    /// The source-natural idempotency key, if provided.
    pub event_id: Option<crate::IdempotencyKey>,
}

pub struct SpyEmitter {
    emitted: parking_lot::Mutex<Vec<SpyEmission>>,
}

impl SpyEmitter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            emitted: parking_lot::Mutex::new(Vec::new()),
        }
    }
    /// All recorded emissions in order.
    #[must_use]
    pub fn emitted(&self) -> Vec<SpyEmission> {
        self.emitted.lock().clone()
    }
    /// All recorded input payloads (convenience; strips the event_id).
    #[must_use]
    pub fn inputs(&self) -> Vec<serde_json::Value> {
        self.emitted
            .lock()
            .iter()
            .map(|e| e.input.clone())
            .collect()
    }
    #[must_use]
    pub fn count(&self) -> usize {
        self.emitted.lock().len()
    }
}

impl Default for SpyEmitter {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for SpyEmitter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpyEmitter")
            .field("count", &self.count())
            .finish()
    }
}

impl ExecutionEmitter for SpyEmitter {
    fn emit(
        &self,
        input: serde_json::Value,
        event_id: Option<crate::IdempotencyKey>,
    ) -> Pin<Box<dyn Future<Output = Result<nebula_core::ExecutionId, ActionError>> + Send + '_>>
    {
        self.emitted.lock().push(SpyEmission { input, event_id });
        Box::pin(async { Ok(nebula_core::ExecutionId::new()) })
    }
}

pub struct SpyScheduler {
    scheduled: parking_lot::Mutex<Vec<Duration>>,
}

impl SpyScheduler {
    #[must_use]
    pub fn new() -> Self {
        Self {
            scheduled: parking_lot::Mutex::new(Vec::new()),
        }
    }
    #[must_use]
    pub fn scheduled(&self) -> Vec<Duration> {
        self.scheduled.lock().clone()
    }
    #[must_use]
    pub fn count(&self) -> usize {
        self.scheduled.lock().len()
    }
}

impl Default for SpyScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for SpyScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpyScheduler")
            .field("count", &self.count())
            .finish()
    }
}

impl TriggerScheduler for SpyScheduler {
    fn schedule_after(
        &self,
        delay: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<(), ActionError>> + Send + '_>> {
        self.scheduled.lock().push(delay);
        Box::pin(async { Ok(()) })
    }
}

pub struct StatefulTestHarness<A: StatefulAction> {
    action: A,
    state: serde_json::Value,
    ctx: TestActionContext,
    iterations: u32,
}

impl<A> StatefulTestHarness<A>
where
    A: StatefulAction + Send + Sync + 'static,
    A::Input: Send + Sync,
    A::Output: Send + Sync,
    A::State: serde::Serialize + serde::de::DeserializeOwned + Clone + Send + Sync,
{
    pub fn new(action: A, ctx: TestActionContext) -> Result<Self, ActionError> {
        let state = serde_json::to_value(action.init_state())
            .map_err(|e| ActionError::fatal(format!("init_state serialize: {e}")))?;
        Ok(Self {
            action,
            state,
            ctx,
            iterations: 0,
        })
    }

    pub async fn step(&mut self, input: A::Input) -> Result<ActionResult<A::Output>, ActionError> {
        self.iterations = self.iterations.saturating_add(1);
        let mut typed_state: A::State = serde_json::from_value(self.state.clone())
            .map_err(|e| ActionError::fatal(format!("state deserialize: {e}")))?;
        let result = self
            .action
            .execute(&input, &mut typed_state, &self.ctx)
            .await?;
        self.state = serde_json::to_value(&typed_state)
            .map_err(|e| ActionError::fatal(format!("state serialize: {e}")))?;
        Ok(result)
    }

    pub fn state<S: serde::de::DeserializeOwned>(&self) -> Result<S, serde_json::Error> {
        serde_json::from_value(self.state.clone())
    }

    #[must_use]
    pub fn state_json(&self) -> &serde_json::Value {
        &self.state
    }

    #[must_use]
    pub fn iterations(&self) -> u32 {
        self.iterations
    }
}

pub struct TriggerTestHarness<A: TriggerAction> {
    action: A,
    ctx: TestTriggerContext,
    emitter: Arc<SpyEmitter>,
    scheduler: Arc<SpyScheduler>,
}

impl<A> TriggerTestHarness<A>
where
    A: TriggerAction + Send + Sync + 'static,
    A::Error: Into<ActionError>,
{
    #[must_use]
    pub fn new(action: A, builder: TestContextBuilder) -> Self {
        let (ctx, emitter, scheduler) = builder.build_trigger();
        Self {
            action,
            ctx,
            emitter,
            scheduler,
        }
    }

    pub async fn start(&self) -> Result<(), ActionError> {
        self.action.start(&self.ctx).await.map_err(Into::into)
    }

    pub async fn stop(&self) -> Result<(), ActionError> {
        self.action.stop(&self.ctx).await.map_err(Into::into)
    }

    /// All emitted input payloads (convenience wrapper over [`SpyEmitter::inputs`]).
    #[must_use]
    pub fn emitted(&self) -> Vec<serde_json::Value> {
        self.emitter.inputs()
    }

    #[must_use]
    pub fn scheduled(&self) -> Vec<Duration> {
        self.scheduler.scheduled()
    }

    #[must_use]
    pub fn emit_count(&self) -> usize {
        self.emitter.count()
    }

    #[must_use]
    pub fn schedule_count(&self) -> usize {
        self.scheduler.count()
    }

    #[must_use]
    pub fn context(&self) -> &TestTriggerContext {
        &self.ctx
    }
}
