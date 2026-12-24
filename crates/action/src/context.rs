//! Execution context contracts and runtime implementations.
//!
//! Spec 23/27 make [`ActionContext`] and [`TriggerContext`] **umbrella marker
//! traits**: any type satisfying [`nebula_core::Context`] plus the capability
//! supertraits is an action/trigger context. The concrete runtime types live
//! in this module as [`ActionRuntimeContext`] / [`TriggerRuntimeContext`] —
//! they embed [`nebula_core::BaseContext`] for identity and compose
//! capability accessors as `Arc<dyn...>` fields.
//!
//! Action authors never write `ActionRuntimeContext` in their code — they
//! write `fn execute(ctx: &(impl ActionContext + ?Sized))` and receive any
//! type the runtime chooses to supply (engine runtime, test harness,
//! runner context wrapper,...).

use std::{collections::HashMap, fmt, future::Future, pin::Pin, sync::Arc};

use nebula_core::{
    AttemptId, BaseContext, CoreError, CredentialKey, NodeKey, PortKey, ResourceKey,
    accessor::{Clock, CredentialAccessor, EventEmitter, Logger, MetricsEmitter, ResourceAccessor},
    context::{
        Context as CoreContext, HasCredentials, HasEventBus, HasLogger, HasMetrics, HasResources,
    },
    id::{ExecutionId, WorkflowId},
    obs::{SpanId, TraceId},
    scope::{Principal, Scope},
};
use nebula_credential::{CredentialGuard, ErasedCredentialGuard};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::{
    capability::{
        ExecutionEmitter, TriggerHealth, TriggerScheduler, default_action_logger,
        default_credential_accessor, default_event_emitter, default_execution_emitter,
        default_metrics_emitter, default_resource_accessor, default_trigger_scheduler,
    },
    error::{ActionError, CredentialSlotError},
};

// ── Action-specific capability traits ──────────────────────────────────────

/// Values delivered through named support input ports for one dispatch.
///
/// Payloads are deliberately absent from [`Debug`]. Port declarations constrain
/// cardinality during engine preflight; the runtime context only exposes the
/// already-admitted values to action code.
#[derive(Clone, Default)]
pub struct SupportInputs {
    ports: Arc<HashMap<PortKey, Vec<serde_json::Value>>>,
}

impl SupportInputs {
    /// Construct a support-input snapshot from values grouped by port.
    #[must_use]
    pub fn new(ports: HashMap<PortKey, Vec<serde_json::Value>>) -> Self {
        Self {
            ports: Arc::new(ports),
        }
    }

    /// Values delivered to `port`, in deterministic connection order.
    #[must_use]
    pub fn values(&self, port: &PortKey) -> &[serde_json::Value] {
        self.ports.get(port).map_or(&[], Vec::as_slice)
    }

    /// The sole value delivered to `port`, or `None` when absent or multi-valued.
    #[must_use]
    pub fn single(&self, port: &PortKey) -> Option<&serde_json::Value> {
        let values = self.values(port);
        (values.len() == 1).then(|| &values[0])
    }

    /// Whether this dispatch has no named support values.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ports.is_empty()
    }

    /// Number of support ports carrying at least one value.
    #[must_use]
    pub fn port_count(&self) -> usize {
        self.ports.len()
    }
}

impl fmt::Debug for SupportInputs {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value_count = self.ports.values().map(Vec::len).sum::<usize>();
        formatter
            .debug_struct("SupportInputs")
            .field("port_count", &self.ports.len())
            .field("value_count", &value_count)
            .finish_non_exhaustive()
    }
}

/// Capability: named support inputs admitted for the current node dispatch.
pub trait HasSupportInputs: CoreContext {
    /// Immutable support-input snapshot for this dispatch.
    fn support_inputs(&self) -> &SupportInputs;
}

/// Capability: node identity within a workflow graph.
///
/// Action-specific — triggers live outside an execution and use
/// [`HasTriggerScheduling`] instead. The concrete identity surface is the
/// pair `(node_key, attempt_id)`; execution id and workflow id live on the
/// context [`Scope`] and are reached via `Context::scope()`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` does not expose action node identity",
    note = "provide node_key / attempt_id via HasNodeIdentity — the runtime \
            populates these per dispatch; tests use TestContextBuilder"
)]
pub trait HasNodeIdentity: CoreContext {
    /// Node key currently executing.
    fn node_key(&self) -> &NodeKey;
    /// Current execution attempt identifier.
    fn attempt_id(&self) -> &AttemptId;
}

/// Capability: trigger scheduling + execution emission.
pub trait HasTriggerScheduling: CoreContext {
    /// Scheduler used by triggers for delayed re-runs.
    fn scheduler(&self) -> &dyn TriggerScheduler;
    /// Emitter used to start workflow executions from trigger events.
    fn emitter(&self) -> &dyn ExecutionEmitter;
    /// Shared trigger health state.
    fn health(&self) -> &TriggerHealth;
}

/// Optional webhook endpoint capability for trigger contexts.
pub trait HasWebhookEndpoint: CoreContext {
    /// Endpoint provider when present (webhook triggers), otherwise `None`.
    fn webhook_endpoint(&self) -> Option<&Arc<dyn crate::webhook::WebhookEndpointProvider>>;
}

/// Umbrella trait for execution-time action contexts.
#[diagnostic::on_unimplemented(
    message = "`{Self}` does not implement ActionContext",
    note = "ActionContext requires core::Context + resources + credentials + logger + metrics + event bus + node identity"
)]
pub trait ActionContext:
    CoreContext
    + HasResources
    + HasCredentials
    + HasLogger
    + HasMetrics
    + HasEventBus
    + HasNodeIdentity
    + HasSupportInputs
{
}

impl<T> ActionContext for T where
    T: CoreContext
        + HasResources
        + HasCredentials
        + HasLogger
        + HasMetrics
        + HasEventBus
        + HasNodeIdentity
        + HasSupportInputs
        + ?Sized
{
}

/// Umbrella trait for trigger-dispatch contexts.
///
/// `HasWebhookEndpoint` is a supertrait so webhook-specific trigger actions
/// can pull the endpoint URL off any `TriggerContext` without having to
/// thread an extra bound through every `on_activate` impl. Non-webhook
/// trigger shapes return `None` from `webhook_endpoint()`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` does not implement TriggerContext",
    note = "TriggerContext requires core::Context + credentials + logger + metrics + event bus + trigger scheduling + webhook endpoint (may be None)"
)]
pub trait TriggerContext:
    CoreContext
    + HasCredentials
    + HasLogger
    + HasMetrics
    + HasEventBus
    + HasTriggerScheduling
    + HasWebhookEndpoint
{
}

impl<T> TriggerContext for T where
    T: CoreContext
        + HasCredentials
        + HasLogger
        + HasMetrics
        + HasEventBus
        + HasTriggerScheduling
        + HasWebhookEndpoint
        + ?Sized
{
}

// ── Concrete runtime contexts ──────────────────────────────────────────────

/// Concrete context supplied to actions at dispatch time.
///
/// Implements [`ActionContext`] via the blanket impl. The runtime constructs
/// one per dispatch, wiring real resource/credential/logger/metrics/eventbus
/// accessors; tests go through [`TestContextBuilder`](crate::testing::TestContextBuilder).
///
/// Lives in `nebula-action` as the canonical runtime context. Spec 28
/// schedules a physical relocation to `nebula-engine::context` once the
/// engine surface is stable — the umbrella [`ActionContext`] trait makes
/// that move non-breaking for action authors.
#[derive(Clone)]
pub struct ActionRuntimeContext {
    base: Arc<BaseContext>,
    scope: Scope,
    node_key: NodeKey,
    attempt_id: AttemptId,
    resources: Arc<dyn ResourceAccessor>,
    credentials: Arc<dyn CredentialAccessor>,
    logger: Arc<dyn Logger>,
    metrics: Arc<dyn MetricsEmitter>,
    eventbus: Arc<dyn EventEmitter>,
    support_inputs: SupportInputs,
}

impl ActionRuntimeContext {
    /// Build a runtime context from a shared [`BaseContext`] plus action identity.
    ///
    /// The incoming `base` provides cancellation/clock/observability; the
    /// identity fields (`execution_id`, `node_key`, `workflow_id`,
    /// `attempt_id`) are written into the returned context's [`Scope`] so
    /// `Context::scope()` exposes the complete identity tuple.
    #[must_use]
    pub fn new(
        base: Arc<BaseContext>,
        execution_id: ExecutionId,
        node_key: NodeKey,
        workflow_id: WorkflowId,
    ) -> Self {
        let attempt_id = AttemptId::new();
        let scope = Scope {
            execution_id: Some(execution_id),
            node_key: Some(node_key.clone()),
            workflow_id: Some(workflow_id),
            attempt_id: Some(attempt_id),
            ..base.scope().clone()
        };
        Self {
            base,
            scope,
            node_key,
            attempt_id,
            resources: default_resource_accessor(),
            credentials: default_credential_accessor(),
            logger: default_action_logger(),
            metrics: default_metrics_emitter(),
            eventbus: default_event_emitter(),
            support_inputs: SupportInputs::default(),
        }
    }

    /// Inject a resource accessor capability.
    #[must_use]
    pub fn with_resources(mut self, resources: Arc<dyn ResourceAccessor>) -> Self {
        self.resources = resources;
        self
    }

    /// Inject a credential accessor capability.
    #[must_use]
    pub fn with_credentials(mut self, credentials: Arc<dyn CredentialAccessor>) -> Self {
        self.credentials = credentials;
        self
    }

    /// Inject a logger capability.
    #[must_use]
    pub fn with_logger(mut self, logger: Arc<dyn Logger>) -> Self {
        self.logger = logger;
        self
    }

    /// Inject a metrics emitter capability.
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<dyn MetricsEmitter>) -> Self {
        self.metrics = metrics;
        self
    }

    /// Inject an event emitter capability.
    #[must_use]
    pub fn with_eventbus(mut self, eventbus: Arc<dyn EventEmitter>) -> Self {
        self.eventbus = eventbus;
        self
    }

    /// Inject the immutable named support inputs for this dispatch.
    #[must_use]
    pub fn with_support_inputs(mut self, support_inputs: SupportInputs) -> Self {
        self.support_inputs = support_inputs;
        self
    }

    /// Check whether a resource exists under the given string key.
    pub async fn has_resource(&self, key: &str) -> bool {
        let Ok(rk) = ResourceKey::new(key) else {
            return false;
        };
        self.resources.has(&rk)
    }

    /// Stable child span for outbound **resource-scoped HTTP** wrapped in
    /// `nebula-resilience` (or similar) so traces stay attached under the
    /// action's current span.
    ///
    /// Records `resource_id` plus **host-level** URL parts only (`scheme`,
    /// `host`, `port`). Path, query, fragment, and userinfo are never
    /// attached — avoid leaking secrets or PII in trace backends.
    #[must_use]
    pub fn resource_http_request_span(
        &self,
        resource_id: &str,
        request_endpoint: &url::Url,
    ) -> tracing::Span {
        let scheme = request_endpoint.scheme();
        let host = request_endpoint.host_str().unwrap_or("");
        let port = request_endpoint.port_or_known_default();
        tracing::debug_span!(
            "nebula.action.resource_http.request",
            resource_id = resource_id,
            http.scheme = %scheme,
            http.host = %host,
            http.port = port,
            execution_id = ?self.scope().execution_id,
            workflow_id = ?self.scope().workflow_id,
            node_key = %self.node_key,
            attempt_id = %self.attempt_id,
        )
    }

    /// Run an async operation (typically `nebula_resilience::retry_with` or
    /// `nebula_resilience::ResiliencePipeline::call`) under
    /// [`Self::resource_http_request_span`], with `DEBUG` enter/exit logs.
    ///
    /// `nebula-resilience` is **not** a direct dependency of `nebula-action`, so the references
    /// above are typed as plain code rather than intra-doc links — rustdoc `-D warnings` would
    /// otherwise fail with `unresolved link to nebula_resilience::...`.
    pub async fn instrument_resource_http_request<F, Fut, T>(
        &self,
        resource_id: &str,
        request_endpoint: &url::Url,
        operation: F,
    ) -> T
    where
        F: FnOnce() -> Fut + Send,
        Fut: Future<Output = T> + Send,
        T: Send,
    {
        let span = self.resource_http_request_span(resource_id, request_endpoint);
        let resource_id = resource_id.to_string();
        async move {
            tracing::debug!(
                resource_id = %resource_id,
                "resource_http: enter outbound request span"
            );
            let out = operation().await;
            tracing::debug!(
                resource_id = %resource_id,
                "resource_http: exit outbound request span"
            );
            out
        }
        .instrument(span)
        .await
    }
}

impl CoreContext for ActionRuntimeContext {
    fn scope(&self) -> &Scope {
        &self.scope
    }

    fn principal(&self) -> &Principal {
        self.base.principal()
    }

    fn cancellation(&self) -> &CancellationToken {
        self.base.cancellation()
    }

    fn clock(&self) -> &dyn Clock {
        self.base.clock()
    }

    fn trace_id(&self) -> Option<TraceId> {
        self.base.trace_id()
    }

    fn span_id(&self) -> Option<SpanId> {
        self.base.span_id()
    }
}

impl HasResources for ActionRuntimeContext {
    fn resources(&self) -> &dyn ResourceAccessor {
        &*self.resources
    }
}

impl HasCredentials for ActionRuntimeContext {
    fn credentials(&self) -> &dyn CredentialAccessor {
        &*self.credentials
    }
}

impl HasLogger for ActionRuntimeContext {
    fn logger(&self) -> &dyn Logger {
        &*self.logger
    }
}

impl HasMetrics for ActionRuntimeContext {
    fn metrics(&self) -> &dyn MetricsEmitter {
        &*self.metrics
    }
}

impl HasEventBus for ActionRuntimeContext {
    fn eventbus(&self) -> &dyn EventEmitter {
        &*self.eventbus
    }
}

impl HasNodeIdentity for ActionRuntimeContext {
    fn node_key(&self) -> &NodeKey {
        &self.node_key
    }

    fn attempt_id(&self) -> &AttemptId {
        &self.attempt_id
    }
}

impl HasSupportInputs for ActionRuntimeContext {
    fn support_inputs(&self) -> &SupportInputs {
        &self.support_inputs
    }
}

impl fmt::Debug for ActionRuntimeContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActionRuntimeContext")
            .field("node_key", &self.node_key)
            .field("attempt_id", &self.attempt_id)
            .field("resources", &"<dyn ResourceAccessor>")
            .field("credentials", &"<dyn CredentialAccessor>")
            .field("logger", &"<dyn Logger>")
            .field("metrics", &"<dyn MetricsEmitter>")
            .field("eventbus", &"<dyn EventEmitter>")
            .field("support_inputs", &self.support_inputs)
            .finish()
    }
}

/// Concrete context supplied to triggers at activation / loop time.
///
/// Implements [`TriggerContext`] via the blanket impl. Same migration note
/// as [`ActionRuntimeContext`] — relocates to `nebula-engine` per spec 28.
#[derive(Clone)]
pub struct TriggerRuntimeContext {
    base: Arc<BaseContext>,
    scope: Scope,
    trigger_id: NodeKey,
    resources: Arc<dyn ResourceAccessor>,
    credentials: Arc<dyn CredentialAccessor>,
    logger: Arc<dyn Logger>,
    metrics: Arc<dyn MetricsEmitter>,
    eventbus: Arc<dyn EventEmitter>,
    scheduler: Arc<dyn TriggerScheduler>,
    emitter: Arc<dyn ExecutionEmitter>,
    health: Arc<TriggerHealth>,
    /// Webhook endpoint capability — populated by the HTTP transport at
    /// activation time so `WebhookAction::on_activate` can read the public
    /// URL and register it with the external provider. `None` for poll
    /// triggers and any shape that does not own an HTTP endpoint.
    pub webhook: Option<Arc<dyn crate::webhook::WebhookEndpointProvider>>,
}

impl TriggerRuntimeContext {
    /// Build a trigger runtime context from a shared [`BaseContext`] plus
    /// trigger identity.
    #[must_use]
    pub fn new(base: Arc<BaseContext>, workflow_id: WorkflowId, trigger_id: NodeKey) -> Self {
        let scope = Scope {
            workflow_id: Some(workflow_id),
            node_key: Some(trigger_id.clone()),
            ..base.scope().clone()
        };
        Self {
            base,
            scope,
            trigger_id,
            resources: default_resource_accessor(),
            credentials: default_credential_accessor(),
            logger: default_action_logger(),
            metrics: default_metrics_emitter(),
            eventbus: default_event_emitter(),
            scheduler: default_trigger_scheduler(),
            emitter: default_execution_emitter(),
            health: Arc::new(TriggerHealth::new()),
            webhook: None,
        }
    }

    /// Inject a trigger scheduler capability.
    #[must_use]
    pub fn with_scheduler(mut self, scheduler: Arc<dyn TriggerScheduler>) -> Self {
        self.scheduler = scheduler;
        self
    }

    /// Inject an execution emitter capability.
    #[must_use]
    pub fn with_emitter(mut self, emitter: Arc<dyn ExecutionEmitter>) -> Self {
        self.emitter = emitter;
        self
    }

    /// Inject a resource accessor capability.
    #[must_use]
    pub fn with_resources(mut self, resources: Arc<dyn ResourceAccessor>) -> Self {
        self.resources = resources;
        self
    }

    /// Inject a credential accessor capability.
    #[must_use]
    pub fn with_credentials(mut self, credentials: Arc<dyn CredentialAccessor>) -> Self {
        self.credentials = credentials;
        self
    }

    /// Inject a logger capability.
    #[must_use]
    pub fn with_logger(mut self, logger: Arc<dyn Logger>) -> Self {
        self.logger = logger;
        self
    }

    /// Inject a metrics emitter capability.
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<dyn MetricsEmitter>) -> Self {
        self.metrics = metrics;
        self
    }

    /// Inject an event emitter capability.
    #[must_use]
    pub fn with_eventbus(mut self, eventbus: Arc<dyn EventEmitter>) -> Self {
        self.eventbus = eventbus;
        self
    }

    /// Inject a shared health state (runtime keeps its own Arc clone).
    #[must_use]
    pub fn with_health(mut self, health: Arc<TriggerHealth>) -> Self {
        self.health = health;
        self
    }

    /// Inject a webhook endpoint provider (webhook triggers only).
    ///
    /// The HTTP transport layer calls this at trigger activation time,
    /// after it has generated the `(trigger_uuid, nonce)` path and built
    /// the full public URL.
    #[must_use]
    pub fn with_webhook_endpoint(
        mut self,
        provider: Arc<dyn crate::webhook::WebhookEndpointProvider>,
    ) -> Self {
        self.webhook = Some(provider);
        self
    }

    /// Schedule the next trigger run after `delay`.
    pub async fn schedule_after(&self, delay: std::time::Duration) -> Result<(), ActionError> {
        self.scheduler.schedule_after(delay).await
    }

    /// Emit a new execution request for the trigger's workflow.
    ///
    /// `event_id` is the source-natural idempotency key for the triggering
    /// event.  `Some` enables trigger-dedup exactly-once fan-out; `None`
    /// emits unconditionally.
    pub async fn emit_execution(
        &self,
        input: serde_json::Value,
        event_id: Option<crate::IdempotencyKey>,
    ) -> Result<ExecutionId, ActionError> {
        self.emitter.emit(input, event_id).await
    }

    /// Trigger (node) identity.
    #[must_use]
    pub fn trigger_id(&self) -> &NodeKey {
        &self.trigger_id
    }
}

impl CoreContext for TriggerRuntimeContext {
    fn scope(&self) -> &Scope {
        &self.scope
    }

    fn principal(&self) -> &Principal {
        self.base.principal()
    }

    fn cancellation(&self) -> &CancellationToken {
        self.base.cancellation()
    }

    fn clock(&self) -> &dyn Clock {
        self.base.clock()
    }

    fn trace_id(&self) -> Option<TraceId> {
        self.base.trace_id()
    }

    fn span_id(&self) -> Option<SpanId> {
        self.base.span_id()
    }
}

impl HasResources for TriggerRuntimeContext {
    fn resources(&self) -> &dyn ResourceAccessor {
        &*self.resources
    }
}

impl HasCredentials for TriggerRuntimeContext {
    fn credentials(&self) -> &dyn CredentialAccessor {
        &*self.credentials
    }
}

impl HasLogger for TriggerRuntimeContext {
    fn logger(&self) -> &dyn Logger {
        &*self.logger
    }
}

impl HasMetrics for TriggerRuntimeContext {
    fn metrics(&self) -> &dyn MetricsEmitter {
        &*self.metrics
    }
}

impl HasEventBus for TriggerRuntimeContext {
    fn eventbus(&self) -> &dyn EventEmitter {
        &*self.eventbus
    }
}

impl HasTriggerScheduling for TriggerRuntimeContext {
    fn scheduler(&self) -> &dyn TriggerScheduler {
        &*self.scheduler
    }

    fn emitter(&self) -> &dyn ExecutionEmitter {
        &*self.emitter
    }

    fn health(&self) -> &TriggerHealth {
        &self.health
    }
}

impl HasWebhookEndpoint for TriggerRuntimeContext {
    fn webhook_endpoint(&self) -> Option<&Arc<dyn crate::webhook::WebhookEndpointProvider>> {
        self.webhook.as_ref()
    }
}

impl fmt::Debug for TriggerRuntimeContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TriggerRuntimeContext")
            .field("trigger_id", &self.trigger_id)
            .field("scheduler", &"<dyn TriggerScheduler>")
            .field("emitter", &"<dyn ExecutionEmitter>")
            .field("credentials", &"<dyn CredentialAccessor>")
            .field("logger", &"<dyn Logger>")
            .field("metrics", &"<dyn MetricsEmitter>")
            .field("eventbus", &"<dyn EventEmitter>")
            .field("health", &self.health)
            .finish()
    }
}

// ── ActionContextExt — typed slot acquisition (Phase 3 / Session 2) ────────

/// Typed slot-acquisition helpers used by `#[derive(Action)]` factories.
///
/// `FromWorkflowNode::from_workflow_node` (the auto-generated factory)
/// resolves each `#[resource]` / `#[credential]` field by calling these
/// methods with the field's slot key. Selectors are resolved during start
/// admission; dispatch looks up the checked durable manifest by slot key.
///
/// Plugin authors normally do not call these methods directly; the
/// derive macro emits the call sites. They are public so authors who
/// hand-roll a factory (advanced cases) can use the same pipeline.
pub trait ActionContextExt: HasResources + HasCredentials {
    /// The per-unit checkout facade ([`nebula_resource::call::ResourceHandle<R>`])
    /// of the resource bound to `id`.
    ///
    /// The derive-generated factory calls this for a `#[resource]` field
    /// whose node still names its resource, which is so without a durable
    /// store; otherwise it asks [by slot](Self::resource_handle_by_slot).
    /// Such a facade is the only resource capability an action can name.
    /// Nothing is checked out at resolution: each unit submitted on the row checks
    /// out an instance per attempt, after its quota and row-gate waits. The facade
    /// is bound to this context: its units are cancelled with the execution until
    /// their first grant (`Cancelled`, `NotSent`) and bounded by the execution
    /// deadline; a granted unit runs on to its deadline.
    ///
    /// # Errors
    ///
    /// [`ActionError::Fatal`] for an invalid id (not echoed) or when the
    /// accessor serves something other than a `ResourceHandle<R>` (the error
    /// names the expected type only). The accessor's own refusal converts
    /// through `From<CoreError>`: a missing row is fatal, a revoked or
    /// suspended one retryable with its hint.
    fn resource_handle_by_id<R>(
        &self,
        id: &str,
    ) -> Result<nebula_resource::call::ResourceHandle<R>, ActionError>
    where
        R: nebula_resource::resource::Provider,
    {
        let key = ResourceKey::new(id).map_err(|_| ActionError::fatal("invalid resource id"))?;
        typed_handle(self.resources().resource_handle_any(&key)?)
    }

    /// Tries to resolve the per-unit checkout facade of the resource bound
    /// to `id`.
    ///
    /// This is the optional-slot counterpart of
    /// [`resource_handle_by_id`](Self::resource_handle_by_id): only a genuinely
    /// absent row becomes `Ok(None)`. Lifecycle refusal and type mismatch
    /// remain classified errors.
    ///
    /// # Errors
    ///
    /// [`ActionError::Fatal`] for an invalid id or a facade of the wrong
    /// provider type. Accessor refusals preserve their fatal or retryable
    /// classification through `From<CoreError>`.
    fn try_resource_handle_by_id<R>(
        &self,
        id: &str,
    ) -> Result<Option<nebula_resource::call::ResourceHandle<R>>, ActionError>
    where
        R: nebula_resource::resource::Provider,
    {
        let key = ResourceKey::new(id).map_err(|_| ActionError::fatal("invalid resource id"))?;
        self.resources()
            .try_resource_handle_any(&key)?
            .map(typed_handle)
            .transpose()
    }

    /// The per-unit checkout facade of the resource bound to the slot `slot`,
    /// as [`resource_handle_by_id`](Self::resource_handle_by_id) gives it.
    ///
    /// The derive-generated factory calls this for a `#[resource]` field. The
    /// slot key names the slot of this node, never a resource: which resource it
    /// is was decided when the execution was admitted. A node may therefore hold
    /// two resources of one kind, for example the database to read from and the
    /// one to write to. The errors of the facade's units name the slot.
    ///
    /// # Errors
    ///
    /// [`ActionError::Fatal`] when the accessor serves something other than a
    /// `ResourceHandle<R>` (the error names the expected type only). The
    /// accessor's own refusal converts through `From<CoreError>`: a missing
    /// resource is fatal, a revoked or suspended one retryable with its hint.
    fn resource_handle_by_slot<R>(
        &self,
        slot: &'static str,
    ) -> Result<nebula_resource::call::ResourceHandle<R>, ActionError>
    where
        R: nebula_resource::resource::Provider,
    {
        let key = nebula_resource::key_of::<R>();
        typed_handle::<R>(self.resources().resource_slot_any(slot, &key)?)
            .map(|row| row.for_slot(slot))
    }

    /// The per-unit checkout facade of the resource bound to the slot `slot`,
    /// or `None` when nothing is bound.
    ///
    /// The optional-slot counterpart of
    /// [`resource_handle_by_slot`](Self::resource_handle_by_slot): only an
    /// unbound slot becomes `Ok(None)`, also when another slot of the node holds
    /// a resource of this kind.
    ///
    /// # Errors
    ///
    /// As [`resource_handle_by_slot`](Self::resource_handle_by_slot).
    fn try_resource_handle_by_slot<R>(
        &self,
        slot: &'static str,
    ) -> Result<Option<nebula_resource::call::ResourceHandle<R>>, ActionError>
    where
        R: nebula_resource::resource::Provider,
    {
        let key = nebula_resource::key_of::<R>();
        self.resources()
            .try_resource_slot_any(slot, &key)?
            .map(|boxed| typed_handle::<R>(boxed).map(|row| row.for_slot(slot)))
            .transpose()
    }

    /// The material of the credential bound to the slot `slot`.
    ///
    /// The derive-generated factory calls this for a `#[credential]` field of
    /// type [`CredentialHandle<C>`]. The slot key names the slot of this node,
    /// never a credential: which credential it is was decided when the
    /// execution was admitted.
    ///
    /// # Errors
    ///
    /// - [`ActionError::Retryable`] when waiting can cure it: the credential
    ///   store is unavailable, a refresh is in flight, the account owner has to
    ///   log in again.
    /// - [`ActionError::CapabilityViolation`] when this node has no such slot.
    /// - [`ActionError::Fatal`] otherwise: the credential is gone or revoked, or
    ///   it is not a `C`.
    fn credential_by_slot<'a, C>(
        &'a self,
        slot: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<CredentialHandle<C>, ActionError>> + Send + 'a>>
    where
        C: nebula_credential::Credential + 'a,
        Self: Sync,
    {
        Box::pin(async move {
            let key = credential_slot_key(slot)?;
            let boxed = self
                .credentials()
                .resolve_any(&key)
                .await
                .map_err(|error| CredentialSlotError::fail(key.clone(), error))?;
            typed_credential::<C>(key, boxed)
        })
    }

    /// The material of the credential bound to the slot `slot`, or `None` when
    /// nothing is bound.
    ///
    /// The optional-slot counterpart of
    /// [`credential_by_slot`](Self::credential_by_slot): only an unbound slot
    /// becomes `Ok(None)`. A bound credential that cannot be used stays an
    /// error, so an action never runs unauthenticated because a login expired.
    ///
    /// # Errors
    ///
    /// As [`credential_by_slot`](Self::credential_by_slot).
    #[expect(
        clippy::type_complexity,
        reason = "object-safe Pin<Box<dyn Future>> is required so derive-emitted call sites can dispatch through &dyn ActionContext"
    )]
    fn try_credential_by_slot<'a, C>(
        &'a self,
        slot: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<CredentialHandle<C>>, ActionError>> + Send + 'a>>
    where
        C: nebula_credential::Credential + 'a,
        Self: Sync,
    {
        Box::pin(async move {
            let key = credential_slot_key(slot)?;
            self.credentials()
                .try_resolve_any(&key)
                .await
                .map_err(|error| CredentialSlotError::fail(key.clone(), error))?
                .map(|boxed| typed_credential::<C>(key, boxed))
                .transpose()
        })
    }
}

/// The facade a resource accessor answered with, which it hands out erased.
fn typed_handle<R>(
    boxed: Box<dyn std::any::Any + Send + Sync>,
) -> Result<nebula_resource::call::ResourceHandle<R>, ActionError>
where
    R: nebula_resource::resource::Provider,
{
    boxed
        .downcast::<nebula_resource::call::ResourceHandle<R>>()
        .map(|row| *row)
        .map_err(|_| {
            ActionError::fatal(format!(
                "resource type mismatch (expected ResourceHandle<{ty}>)",
                ty = std::any::type_name::<R>(),
            ))
        })
}

/// What a `#[credential]` slot of type `C` holds: the ready-to-use material of
/// the bound credential, wiped from memory when the node ends.
///
/// It dereferences to `C::Scheme`, for example a
/// [`SecretToken`](nebula_credential::scheme::SecretToken).
pub type CredentialHandle<C> = CredentialGuard<<C as nebula_credential::Credential>::Scheme>;

fn credential_slot_key(slot: &str) -> Result<CredentialKey, ActionError> {
    CredentialKey::new(slot).map_err(|_| ActionError::fatal("invalid credential slot key"))
}

fn typed_credential<C: nebula_credential::Credential>(
    slot: CredentialKey,
    boxed: Box<dyn std::any::Any + Send + Sync>,
) -> Result<CredentialHandle<C>, ActionError> {
    let wanted = nebula_credential::key_of::<C>();
    boxed
        .downcast::<ErasedCredentialGuard>()
        .ok()
        .filter(|guard| *guard.metadata().credential_key() == wanted)
        .and_then(|guard| guard.into_typed::<C::Scheme>().ok())
        .ok_or_else(|| {
            CredentialSlotError::fail(
                slot,
                CoreError::credential_unusable(wanted, "the credential is of another type"),
            )
        })
}

/// Blanket impl — any type with both `HasResources` and `HasCredentials` gets the helpers.
impl<T: ?Sized + HasResources + HasCredentials> ActionContextExt for T {}

#[cfg(test)]
mod tests {
    use std::{any::Any, time::Duration};

    use super::*;
    use crate::testing::TestContextBuilder;
    use nebula_credential::{
        ApiKeyCredential, BasicAuthCredential, BearerTokenCredential, SecretString, SecretToken,
    };

    const SECRET_CANARY: &str = "credential-material-NEVER-DEBUG-994";

    /// Answers every slot with the same outcome.
    struct StubCredentialAccessor(fn(&CredentialKey) -> Result<(), CoreError>);

    impl CredentialAccessor for StubCredentialAccessor {
        fn has(&self, _slot: &CredentialKey) -> bool {
            true
        }

        fn resolve_any(
            &self,
            slot: &CredentialKey,
        ) -> Pin<Box<dyn Future<Output = Result<Box<dyn Any + Send + Sync>, CoreError>> + Send + '_>>
        {
            let outcome = (self.0)(slot).map(|()| Box::new(()) as Box<dyn Any + Send + Sync>);
            Box::pin(async move { outcome })
        }

        fn try_resolve_any(
            &self,
            slot: &CredentialKey,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Option<Box<dyn Any + Send + Sync>>, CoreError>>
                    + Send
                    + '_,
            >,
        > {
            let outcome = (self.0)(slot).map(|()| Some(Box::new(()) as Box<dyn Any + Send + Sync>));
            Box::pin(async move { outcome })
        }
    }

    /// The error of a required and of an optional slot; both must agree.
    async fn slot_failure(answer: fn(&CredentialKey) -> Result<(), CoreError>) -> ActionError {
        let context = TestContextBuilder::new()
            .build()
            .with_credentials(Arc::new(StubCredentialAccessor(answer)));
        let required = context
            .credential_by_slot::<BearerTokenCredential>("token")
            .await
            .expect_err("a required slot fails");
        let optional = context
            .try_credential_by_slot::<BearerTokenCredential>("token")
            .await
            .expect_err("a bound optional slot fails the same way");
        assert_eq!(reason(&required), reason(&optional));
        assert_eq!(required.is_retryable(), optional.is_retryable());
        required
    }

    /// What the engine puts on the record of the failed node.
    fn reason(error: &ActionError) -> String {
        std::error::Error::source(error)
            .and_then(|source| source.downcast_ref::<CredentialSlotError>())
            .unwrap_or_else(|| panic!("the slot must be named: {error:?}"))
            .to_string()
    }

    fn token(text: &str) -> SecretToken {
        SecretToken::new(SecretString::new(text))
    }

    #[tokio::test]
    async fn a_slot_serves_the_material_bound_to_it() {
        let context = TestContextBuilder::new()
            .with_credential::<BearerTokenCredential>("reader", token("one"))
            .with_credential::<BearerTokenCredential>("writer", token("two"))
            .build();

        for (slot, expected) in [("reader", "one"), ("writer", "two"), ("reader", "one")] {
            let handle = context
                .credential_by_slot::<BearerTokenCredential>(slot)
                .await
                .expect("the slot is bound");
            assert_eq!(handle.token().expose_secret(), expected);
        }
    }

    #[tokio::test]
    async fn an_unbound_slot_is_empty_when_optional_and_denied_when_required() {
        let context = TestContextBuilder::new().build();

        let optional = context
            .try_credential_by_slot::<BearerTokenCredential>("token")
            .await
            .expect("nothing is bound, and that is allowed");
        assert!(optional.is_none());

        let required = context
            .credential_by_slot::<BearerTokenCredential>("token")
            .await
            .expect_err("a required slot must be bound");
        std::assert_matches!(required, ActionError::CapabilityViolation { .. });
    }

    #[tokio::test]
    async fn a_slot_refuses_a_credential_of_another_type() {
        let context = TestContextBuilder::new()
            .with_credential::<BearerTokenCredential>("token", token(SECRET_CANARY))
            .build();

        let login = context
            .credential_by_slot::<BasicAuthCredential>("token")
            .await
            .expect_err("a token is not a login and a password");
        // The same material as a bearer token, and still another credential.
        let api_key = context
            .credential_by_slot::<ApiKeyCredential>("token")
            .await
            .expect_err("a bearer token is not an API key");

        for error in [login, api_key] {
            assert_eq!(
                reason(&error),
                "credential slot `token`: the credential is of another type"
            );
            assert!(!format!("{error:?}").contains(SECRET_CANARY), "{error:?}");
        }
    }

    /// The retry policy of the node reads these: a refresh in flight must not
    /// look like a missing credential.
    #[tokio::test]
    async fn a_failure_that_passes_stays_retryable() {
        let error = slot_failure(|key| {
            Err(CoreError::credential_retry_later(
                key.clone(),
                "the credential is being refreshed",
                Some(Duration::from_secs(7)),
            ))
        })
        .await;

        std::assert_matches!(error, ActionError::Retryable { .. });
        assert_eq!(error.backoff_hint(), Some(Duration::from_secs(7)));
        assert!(
            reason(&error).contains("credential slot `token`: the credential is being refreshed"),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_failure_that_stays_is_fatal_and_says_why() {
        let unusable = slot_failure(|key| {
            Err(CoreError::credential_unusable(
                key.clone(),
                "the credential is revoked",
            ))
        })
        .await;
        std::assert_matches!(unusable, ActionError::Fatal { .. });
        assert_eq!(
            reason(&unusable),
            "credential slot `token`: the credential is revoked"
        );

        let missing = slot_failure(|key| Err(CoreError::credential_not_found(key.clone()))).await;
        std::assert_matches!(missing, ActionError::Fatal { .. });
        assert_eq!(
            reason(&missing),
            "credential slot `token`: the bound credential does not exist"
        );
    }

    /// Text an accessor wrote freely may hold anything, so it is dropped.
    #[tokio::test]
    async fn free_text_of_an_accessor_never_reaches_the_action() {
        let error = slot_failure(|_| {
            Err(CoreError::CredentialNotConfigured(format!(
                "could not use {SECRET_CANARY}"
            )))
        })
        .await;

        std::assert_matches!(error, ActionError::Fatal { .. });
        assert_eq!(
            reason(&error),
            "credential slot `token`: it could not be read"
        );
        assert!(!format!("{error:?}").contains(SECRET_CANARY), "{error:?}");
    }

    #[tokio::test]
    async fn a_value_that_is_no_guard_is_refused() {
        let error = slot_failure(|_| Ok(())).await;
        std::assert_matches!(error, ActionError::Fatal { .. });
    }

    #[tokio::test]
    async fn an_invalid_slot_key_is_refused_without_echoing_it() {
        let context = TestContextBuilder::new().build();

        let error = context
            .credential_by_slot::<BearerTokenCredential>(&format!("{SECRET_CANARY} invalid"))
            .await
            .expect_err("a slot key has no spaces");

        std::assert_matches!(error, ActionError::Fatal { .. });
        assert!(!format!("{error}\n{error:?}").contains(SECRET_CANARY));
    }

    // ── resource handles ─────────────────────────────────────────────────

    mod resource_handle {
        use nebula_core::ScopeLevel;
        use nebula_resource::{
            ErrorKind, Manager, RegistrationSpec, Resident, ResidentConfig, ResourceConfig,
            ResourceContext, SlotIdentity,
            call::ResourceHandle,
            resource::{Metadata, Provider},
            topology::ResidentProvider,
        };

        use super::*;

        const RESOURCE_ID_CANARY: &str = "opaque_resource_canary_207";

        #[derive(Clone, nebula_schema::Schema, serde::Deserialize)]
        struct Config;

        impl ResourceConfig for Config {
            fn fingerprint(&self) -> u64 {
                0
            }
        }

        #[derive(Clone)]
        struct Ledger;

        impl nebula_resource::Component for Ledger {
            type Kind = nebula_resource::kind::Resource;
            type Config = Config;

            const KEY: &'static str = "action.context.ledger";

            fn metadata() -> Metadata {
                Metadata::new(nebula_resource::metadata_name!("ledger"), "")
            }
        }

        #[async_trait::async_trait]
        impl Provider for Ledger {
            type Instance = ();
            type Topology = Resident<Self>;

            async fn create(
                &self,
                _: &Config,
                _: &ResourceContext,
            ) -> Result<(), nebula_resource::Error> {
                Ok(())
            }
        }

        nebula_resource::no_credential_slots!(Ledger);

        impl ResidentProvider for Ledger {}

        enum RowResponse {
            /// The manager's own erased facade.
            Manager(Arc<Manager>),
            /// A value that is no row facade.
            UnexpectedType,
            /// The manager's refusal of a revoked row.
            Revoked,
        }

        struct StubResourceAccessor {
            response: RowResponse,
        }

        impl ResourceAccessor for StubResourceAccessor {
            fn has(&self, _key: &ResourceKey) -> bool {
                true
            }

            fn resource_handle_any(
                &self,
                key: &ResourceKey,
            ) -> Result<Box<dyn Any + Send + Sync>, CoreError> {
                match &self.response {
                    RowResponse::Manager(manager) => manager
                        .handle_any(
                            key,
                            &ResourceContext::minimal(Scope::default(), CancellationToken::new()),
                            &nebula_resource::AcquireOptions::default(),
                            &SlotIdentity::Unbound,
                        )
                        .map_err(|error| error.to_core_error()),
                    RowResponse::UnexpectedType => Ok(Box::new(()) as Box<dyn Any + Send + Sync>),
                    RowResponse::Revoked => Err(nebula_resource::Error::revoked(
                        "resource tainted by a credential revoke",
                    )
                    .with_resource_key(key.clone())
                    .to_core_error()),
                }
            }

            fn try_resource_handle_any(
                &self,
                key: &ResourceKey,
            ) -> Result<Option<Box<dyn Any + Send + Sync>>, CoreError> {
                match &self.response {
                    RowResponse::Manager(manager) => match manager.handle_any(
                        key,
                        &ResourceContext::minimal(Scope::default(), CancellationToken::new()),
                        &nebula_resource::AcquireOptions::default(),
                        &SlotIdentity::Unbound,
                    ) {
                        Ok(row) => Ok(Some(row)),
                        Err(error) if matches!(error.kind(), ErrorKind::NotFound) => Ok(None),
                        Err(error) => Err(error.to_core_error()),
                    },
                    RowResponse::UnexpectedType => {
                        Ok(Some(Box::new(()) as Box<dyn Any + Send + Sync>))
                    },
                    RowResponse::Revoked => Err(nebula_resource::Error::revoked(
                        "resource tainted by a credential revoke",
                    )
                    .with_resource_key(key.clone())
                    .to_core_error()),
                }
            }
        }

        fn context_with(response: RowResponse) -> ActionRuntimeContext {
            TestContextBuilder::new()
                .build()
                .with_resources(Arc::new(StubResourceAccessor { response }))
        }

        #[tokio::test]
        async fn a_registered_row_is_served_typed() {
            let manager = Arc::new(Manager::new());
            manager
                .register(RegistrationSpec {
                    resource: Ledger,
                    config: Config,
                    scope: ScopeLevel::Global,
                    slot_identity: SlotIdentity::Unbound,
                    topology: Resident::new(ResidentConfig::default()),
                    recovery_gate: None,
                    rate_limit: None,
                })
                .expect("register");
            let context = context_with(RowResponse::Manager(manager));

            let row: ResourceHandle<Ledger> = context
                .resource_handle_by_id::<Ledger>(nebula_resource::key_of::<Ledger>().as_str())
                .expect("row facade");
            assert_eq!(row.resource_key(), &nebula_resource::key_of::<Ledger>());
        }

        #[test]
        fn a_type_mismatch_is_fatal_and_names_only_the_type() {
            let context = context_with(RowResponse::UnexpectedType);
            let error = context
                .resource_handle_by_id::<Ledger>(RESOURCE_ID_CANARY)
                .expect_err("() is no ResourceHandle");
            std::assert_matches!(error, ActionError::Fatal { .. });
            let rendered = format!("{error:?}\n{error}");
            assert!(!rendered.contains(RESOURCE_ID_CANARY), "{rendered}");
            assert!(rendered.contains("ResourceHandle<"), "{rendered}");
        }

        #[test]
        fn an_invalid_id_is_fatal_and_not_echoed() {
            let context = context_with(RowResponse::UnexpectedType);
            let invalid_id = format!("{RESOURCE_ID_CANARY} invalid");
            let error = context
                .resource_handle_by_id::<Ledger>(&invalid_id)
                .expect_err("invalid ids fail before accessor dispatch");
            std::assert_matches!(error, ActionError::Fatal { .. });
            let rendered = format!("{error:?}\n{error}");
            assert!(!rendered.contains(RESOURCE_ID_CANARY), "{rendered}");
        }

        #[test]
        fn a_revoked_row_is_retryable() {
            let context = context_with(RowResponse::Revoked);
            let error = context
                .resource_handle_by_id::<Ledger>("action.context.ledger")
                .expect_err("revoked");
            std::assert_matches!(error, ActionError::Retryable { .. });

            let error = context
                .try_resource_handle_by_id::<Ledger>("action.context.ledger")
                .expect_err("revoked optional row is not absent");
            std::assert_matches!(error, ActionError::Retryable { .. });
        }

        #[test]
        fn an_optional_type_mismatch_is_fatal() {
            let context = context_with(RowResponse::UnexpectedType);
            let error = context
                .try_resource_handle_by_id::<Ledger>(RESOURCE_ID_CANARY)
                .expect_err("() is no optional ResourceHandle");
            std::assert_matches!(error, ActionError::Fatal { .. });
        }

        #[test]
        fn the_default_accessor_serves_no_rows() {
            let error = TestContextBuilder::new()
                .build()
                .resource_handle_by_id::<Ledger>("action.context.ledger")
                .expect_err("no managed rows");
            std::assert_matches!(error, ActionError::Fatal { .. });
            assert!(
                TestContextBuilder::new()
                    .build()
                    .try_resource_handle_by_id::<Ledger>("action.context.ledger")
                    .expect("the default optional lookup is infallible")
                    .is_none()
            );
        }
    }
}
