#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

//! # nebula-engine — Composition Root
//!
//! Workflow execution orchestrator. Builds an `ExecutionPlan` from a workflow
//! DAG, resolves node inputs from predecessor outputs, transitions execution
//! state through `ExecutionStore` (CAS on `version` plus the lease
//! `FencingToken` on every commit), and delegates action dispatch to
//! `nebula-runtime`.
//!
//! Canon names this crate as the location of the `execution_control_queue`
//! consumer (`ControlConsumer`, see [`control_consumer`]). Implementation status:
//!
//! - **implemented** — consumer skeleton: construction, polling loop with graceful shutdown,
//!   `claim_pending` / `mark_completed` / `mark_failed` plumbing, command observation with typed
//!   `ExecutionId` decoding.
//! - **implemented** — `Start` / `Resume` / `Restart` dispatch into the engine start / resume path
//!   (closes #332 / #327). The engine-owned implementation lives in
//!   [`control_dispatch::EngineControlDispatch`].
//! - **implemented** — `Cancel` / `Terminate` dispatch into the engine cancel path (closes #330).
//!   `Cancel` signals the live frontier loop via [`WorkflowEngine::cancel_execution`]; `Terminate`
//!   shares the cooperative-cancel body until a distinct forced-shutdown path is wired.
//! - **implemented** — M3.5: [`control_consumer::ControlConsumer`] restores W3C trace parents from
//!   queue rows onto the per-dispatch span (`control_trace` + `tracing_opentelemetry`).
//!
//! See `crates/engine/README.md` for control-queue wiring and cancel-registry behavior.
//!
//! ## Key types
//!
//! - `WorkflowEngine` — entry point; level-by-level DAG execution with bounded concurrency.
//! - `ControlConsumer` / `ControlDispatch` — durable control-queue consumer.
//! - `EngineControlDispatch` — canonical engine-side `ControlDispatch` implementation.
//! - `ExecutionResult` — post-run summary returned to the API layer.
//! - `EngineError` — typed engine-layer error.
//! - `ExecutionEvent` — broadcast event type for `nebula-eventbus`.
//! - `EngineCredentialAccessor` / `EngineResourceAccessor` — scoped accessors injected into action
//!   contexts.
//! - `LayeredResourceAccessor` / `ScopedResourceMap` — Phase 6 (M6.1) precedence wiring. `scoped →
//!   global` lookup; closest-ancestor wins.
//! - `DashScopedResourceMap` / `BranchId` / `ScopedResourceGuard` — Phase 7 (M6.2) per-branch
//!   storage, RAII cleanup, and inner-to-outer + LIFO destroy ordering with 30s timeout per
//!   resource. Engine wiring of `ResourceAction::configure`/`cleanup` per branch is deferred;
//!   the API surface is in place.
//!
//! ## Metrics registry wiring
//!
//! [`WorkflowEngine::new`] and [`runtime::ActionRuntime::try_new`] return [`Result`] if the shared
//! `MetricsRegistry` rejects registration for a canonical metric identity (same name bound to
//! incompatible primitive kinds, histogram bucket-layout conflict, etc.). Composition roots
//! should treat that like any other startup failure: log and abort or surface
//! [`error::EngineError::Telemetry`] / `nebula_metrics::MetricsError` to the caller.
//!
//! ## Canon
//!
//! - golden path (orchestrator schedules activated workflows).
//! - execution authority via `ExecutionStore`.
//! - durable control plane; engine owns the `execution_control_queue` consumer.
//!
//! See `crates/engine/README.md` for known open debts (budget ephemerality,
//! edge-gate narrowness).

pub mod binding_resolver;
pub mod command_service;
pub mod control_consumer;
pub mod control_dispatch;
mod control_metrics;
mod control_trace;
pub mod credential_accessor;
pub mod daemon;
mod effect_driver;
pub mod engine;
pub use effect_driver::EffectExecutionError;
pub mod error;
pub mod event;
mod execution_carry_over;
pub mod form_sources;
pub mod node_output;
pub(crate) mod plugin_wiring;
mod question;
mod question_service;
mod recorded_contract;
mod recorded_graph;
pub(crate) mod resolver;
pub mod resource;
pub mod resource_accessor;
mod resource_fanout;
pub mod resource_status;
pub mod result;
pub mod revision_catalog;
pub mod runtime;
pub mod scoped_resources;
pub mod start_materialization;
pub mod store_seam;
pub mod workflow_activation;

// Re-export the absorbed `nebula-runtime` public surface at the crate root so
// every downstream caller can migrate `use crate::runtime::X` → `use
// nebula_engine::X` without path adjustments deeper than the crate name.
pub use binding_resolver::{
    BindingResolutionError, BindingResolutionFuture, ExecutionBindingResolver, SlotFault,
    UnfilledSlot, UnfilledSlots,
};
pub use command_service::{CommandReceipt, ExecutionCommandError, ExecutionCommandService, Signal};
pub use control_consumer::{
    ClaimedControlDispatchOutcome, ControlConsumer, ControlDispatch, ControlDispatchError,
    DEFAULT_BATCH_SIZE, DEFAULT_IDLE_POLL_FACTOR, DEFAULT_POLL_INTERVAL, MAX_CLAIM_ERROR_BACKOFF,
};
pub use control_dispatch::EngineControlDispatch;
// Credential runtime types (`RefreshCoordinator`, `ResolveResponse`, …) live in
// `nebula_credential::runtime` (ADR-0092); consumers import them from there.
// The engine holds no credential module and no claim-store constructor:
// `CredentialController` is the sole management writer of refresh-claim state,
// and test/desktop composition builds its `InMemoryRefreshClaimRepo` +
// `RefreshCoordinator` where it is used.
pub use credential_accessor::EngineCredentialAccessor;
pub use daemon::{
    AnyDaemonHandle, Daemon, DaemonConfig, DaemonError, DaemonRegistry, DaemonRuntime,
    DurableExecutionEmitter, EventSource, EventSourceAdapter, EventSourceRuntime, RestartPolicy,
};
#[cfg(feature = "rotation")]
pub use engine::ResourceReconciliationStartupError;
pub use engine::inspect_execution_outputs;
pub use engine::{
    ClaimedControlTurnOutcome, ClaimedControlTurnRequest, ClaimedStartOutcome, ClaimedStartRequest,
    DEFAULT_EVENT_CHANNEL_CAPACITY, DEFAULT_TIMER_SCAN_INTERVAL, RecoveryTurnOutcome,
    RecoveryTurnRequest, WorkflowEngine, execution_listing,
};
pub use error::EngineError;
pub use event::{ExecutionEvent, NodeFailedDetails};
pub use execution_carry_over::{
    ExecutionCarryOver, ExecutionCarryOverError, ExecutionCarryOverService, ExecutionRecords,
};
pub use form_sources::{ChosenCredentials, FormSourceError, FormSources};
// What `FormSources` and `ResourceActivatorRegistry` take and return, for callers
// without a schema dependency.
pub use nebula_schema::{
    DisclosedData, FormField, LoaderResult, SelectOption, SourceRequest, WithheldData,
    WithheldReason,
};
pub use nebula_storage_port::dto::ResumeTarget;
pub use plugin_wiring::PluginWiringError;
// Re-export plugin types for convenience.
pub use nebula_plugin::{Plugin, PluginKey, PluginManifest, PluginRegistry, ResolvedPlugin};
pub use node_output::NodeOutput;
pub use question::AnswerVia;
pub use question_service::{
    Answer, GivenAnswer, InvalidAnswer, InvalidValue, MAX_ANSWER_COMMENT_BYTES, Person,
    QuestionCaller, QuestionList, QuestionService, QuestionServiceError, QuestionView,
};
pub use recorded_contract::CheckedExecutionContract;
pub use resource::{
    KindActivator, RegisterRequest, RegistrarError, ResourceActivatorRegistry, ResourceConfigInput,
    ResourceFactory, ResourceRegistrationOutcome, ResourceWiringError, SlotBinding,
    StoredResourceActivationError, StoredResourceActivator, resource_registrars_from,
};
pub use resource_accessor::EngineResourceAccessor;
pub use resource_fanout::{
    ResourceFanoutCoordinator, ResourceFanoutCoordinatorBuildError, ResourceFanoutCoordinatorError,
    ResourceFanoutDrainOutcome, ResourceFanoutFailureKind, WorkflowTriggerConsumerCodec,
    WorkflowTriggerConsumerCodecError, WorkflowTriggerTarget,
};
pub use resource_status::{
    DEFAULT_STATUS_PUBLISH_INTERVAL, EngineResourceStatus, ResourceRuntimeFailure,
    ResourceRuntimeStatus, ResourceStatusError, ResourceStatusPublisher, StoredResourceStatus,
};
pub use result::ExecutionResult;
pub use revision_catalog::{
    LoadedPlanFlavorRevision, PlanFlavorRevisionBridgeError, PlanFlavorRevisionInstaller,
    PlanFlavorRevisionLoader,
};
pub use runtime::{
    ActionRegistry, ActionRunContext, ActionRunner, ActionRuntime, BlobRef, BlobStorage,
    BoundedStreamBuffer, DataPassingPolicy, InProcessRunner, LargeDataStrategy, MemoryQueue,
    PushOutcome, QueueError, RuntimeError, StatefulCheckpoint, StatefulCheckpointSink, TaskQueue,
};
pub use scoped_resources::{
    BranchId, CleanupOutcome, DEFAULT_CLEANUP_TIMEOUT, DashScopedResourceMap,
    EmptyScopedResourceMap, LayeredResourceAccessor, MAX_ANCESTOR_DEPTH, PoppedEntry, ScopedLookup,
    ScopedResourceGuard, ScopedResourceMap, run_cleanup, run_cleanup_with_timeout,
};
pub use start_materialization::{
    BuildIncompatibility, IndeterminateWorkflowStart, NodeUpgradeFailure, WorkflowStartBuildError,
    WorkflowStartDisposition, WorkflowStartError, WorkflowStartReceipt, WorkflowStartService,
};
pub use store_seam::{ExecutionStores, WorkflowStores};
pub use workflow_activation::{
    IndeterminateWorkflowPublication, WorkflowActivationError, WorkflowActivationReceipt,
    WorkflowActivationService, WorkflowFaults,
};
