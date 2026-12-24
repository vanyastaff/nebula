//! # nebula-action
//!
//! **Role:** Action Trait Family + Execution Policy Metadata (Ports & Adapters).
//!
//! Defines what actions are and how they communicate with the engine. Core types
//! live here; the engine dispatches actions in-process (`InProcessRunner`).
//! Process/WASM isolation is a non-goal (ADR-0091, canon §12.6).
//! WASM is an explicit non-goal for the action execution surface.
//!
//! ## Trait family
//!
//! - `Action` — base trait providing identity and metadata.
//! - `StatelessAction` — pure, stateless single-execution.
//! - `StatefulAction` — iterative with persistent state (Continue/Break).
//! - `TriggerAction` — workflow starter (start/stop); outside the execution graph.
//! - `ResourceAction` — graph-level DI; configures/cleans up scoped resource.
//! - `PaginatedAction`, `BatchAction` — DX over `StatefulAction`.
//! - `WebhookAction`, `PollAction` — DX over `TriggerAction`.
//! - `ControlAction` — flow-control nodes (If, Switch, Router, NoOp, Stop, Fail).
//!
//! ## Key metadata and result types
//!
//! - `ActionMetadata` — author-owned metadata intent without schemas or kind.
//! - `ActionDefinition` — immutable factory-admitted metadata with typed schemas and kind.
//! - `ActionResult` — execution result with flow-control intent.
//! - `ActionError` — typed error distinguishing retryable from fatal.
//!
//! See `crates/action/README.md` for the full contract and canon invariants.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![warn(unreachable_pub)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

/// Base action trait defining identity and metadata.
pub mod action;
/// [`AgentAction`] author trait, [`AgentHandle`] dyn contract, and
/// [`AgentActionAdapter`] bridging to the engine's turn loop. The
/// public contract for autonomous multi-turn reasoning nodes.
pub mod agent;
pub(crate) mod branch_key;
/// Capability interfaces injected into contexts (resources, logger, trigger).
pub mod capability;
/// Runtime context provided to actions during execution.
pub mod context;
/// [`ControlAction`] DX trait and typed [`ControlOutcome`] decisions,
/// and [`ControlActionAdapter`] bridging to [`StatelessHandle`]. The
/// public contract for flow-control nodes (If, Switch, Router, Filter,
/// NoOp, Stop, Fail).
pub mod control;
/// Trusted remote-effect preparation and invocation contracts.
pub mod effect;
/// Error types distinguishing retryable from fatal failures.
pub mod error;
/// `ActionFactory` — engine-side per-execution factory that produces an
/// `ActionHandle` from a workflow node + context.
pub mod factory;
/// `FromWorkflowNode` async factory trait — resolves slot bindings against
/// a workflow node + action context (Phase 3 / Session 2).
pub mod from_workflow_node;
/// `ActionHandle` enum + per-variant object-safe `XxxHandle` sub-traits —
/// the engine-side dynamic dispatch surface produced by `ActionFactory`.
pub mod handle;
/// [`IdempotencyKey`] — transport-level dedup identifier returned by triggers.
pub mod idempotency;
mod input;
/// Assertion macros for testing action results (`assert_success!`, etc.).
mod macros;
/// Static metadata, versioning, and execution mode descriptors.
pub mod metadata;
/// Output data representations (inline JSON and blob references).
pub mod output;
/// [`PollAction`] DX trait, [`PollTriggerAdapter`], and poll-specific
/// infrastructure (interval floor, warn throttle, started guard).
pub mod poll;
/// Port definitions describing action input/output connection points.
pub mod port;
pub(crate) mod port_key;
/// Convenience re-exports for action authors.
pub mod prelude;
pub mod question;
/// [`ResourceAction`] DX trait, [`ResourceHandler`] dyn contract, and adapter.
pub mod resource;
/// `ResourceProduces<R>` — Output marker for `ResourceAction`.
pub mod resource_produces;
/// Execution result types carrying data and flow-control intent.
pub mod result;
/// [`StatefulAction`] DX trait, [`StatefulActionAdapter`], and DX patterns
/// (paginated, batch).
pub mod stateful;
/// [`StatelessAction`] DX trait, [`StatelessHandle`] dyn contract, adapter,
/// and function-backed DX adapters.
pub mod stateless;
/// [`StreamAction`] author trait — opens an async chunk stream and folds it
/// into a single output value in-process.
pub mod stream;
/// Test utilities for action authors.
pub mod testing;
/// Base [`TriggerAction`] trait, [`TriggerHandler`] dyn contract, the
/// transport-agnostic [`TriggerEvent`] envelope, [`TriggerEventOutcome`],
/// and [`TriggerActionAdapter`]. Webhook and poll specializations (each
/// with their own typed request type) live in [`crate::webhook`] and
/// [`crate::poll`].
pub mod trigger;
pub mod upgrade;
/// Action package validation utilities.
pub mod validation;
/// Webhook trigger domain — [`WebhookAction`] DX trait, adapter, and
/// HMAC signature verification primitives.
pub mod webhook;

// ── Public re-exports ───────────────────────────────────────────────────────

pub use action::{Action, key_of};
pub use agent::{AgentAction, AgentActionAdapter};
pub use capability::{ExecutionEmitter, TriggerHealth, TriggerHealthSnapshot, TriggerScheduler};
pub use context::{
    ActionContext, ActionContextExt, ActionRuntimeContext, CredentialHandle, HasNodeIdentity,
    HasSupportInputs, HasTriggerScheduling, HasWebhookEndpoint, SupportInputs, TriggerContext,
    TriggerRuntimeContext,
};
pub use control::{ControlAction, ControlActionAdapter, ControlOutcome};
pub use effect::{
    ActionEffectContract, EffectContractError, EffectFailureCode, EffectInvocationContext,
    EffectInvocationOutcome, EffectPreparationContext, EffectPreparationError, EffectQueryContext,
    EffectReconciliationOutcome, JournalProtocol, PreparedEffectAdapter, PreparedRemoteEffect,
    ReadOnlyEffectQuery, RemoteDestinationGuarantee, RemoteEffectAction,
    RemoteEffectDeclarationError, RemoteEffectDescriptor, RemoteEffectFactory, RemoteEffectPolicy,
    RemoteEffectPolicyBuilder, RemoteEffectPolicyError, StableKeyGuarantee,
};
pub use error::{
    ActionError, ActionErrorExt, CredentialSlotError, MAX_VALIDATION_DETAIL, RetryHintCode,
    ValidationReason,
};
pub use factory::{
    ActionFactory, GenericAgentFactory, GenericControlFactory, GenericResourceFactory,
    GenericStatefulFactory, GenericStatelessFactory, GenericStreamFactory, GenericTriggerFactory,
    InstanceFactory, RemoteEffectInstanceFactory,
};
pub use from_workflow_node::FromWorkflowNode;
pub use handle::{
    ActionHandle, AgentHandle, ControlHandle, ResourceActionHandle, StatefulHandle,
    StatelessHandle, StreamHandle, TriggerHandle,
};
pub use idempotency::IdempotencyKey;
pub use input::{ActionInput, PreparedActionInput};
pub use metadata::{
    ActionAdmissionError, ActionCompatibilityError, ActionDefinition, ActionKind, ActionMetadata,
    ActionReadmissionError, IsolationLevel, RecordedActionDefinition,
};
pub use nebula_action_macros::Action;
pub use nebula_core::{BranchKey, KeyValidationError, KeyValidationErrorKind, PortKey};
pub use nebula_core::{
    Context, Dependencies,
    accessor::{EventEmitter, LogLevel, Logger, MetricsEmitter, ResourceAccessor},
    context::{HasCredentials, HasEventBus, HasLogger, HasMetrics, HasResources},
};
pub use nebula_core::{OperationCallId, OperationId};
pub use nebula_credential::CredentialGuard;
pub use nebula_metadata::{
    Icon, MetadataBuildError, MetadataError, MetadataName, MetadataVersion, metadata_name,
};
pub use nebula_schema::{Property, Schema, ValidSchema, field_key};
pub use output::{
    ActionOutput, BinaryData, BinaryStorage, CacheInfo, Cost, DataReference, DeferredOutput,
    DeferredRetryConfig, ExpectedOutput, OutputEnvelope, OutputMeta, OutputOrigin, PollTarget,
    Producer, ProducerKind, Progress, Resolution, Timing, TokenUsage,
};
pub use poll::{
    DeduplicatingCursor, EmitFailurePolicy, POLL_INTERVAL_FLOOR, PollAction, PollConfig,
    PollCursor, PollOutcome, PollResult, PollSource, PollTriggerAdapter,
};
pub use port::{ConnectionFilter, DynamicPort, FlowKind, InputPort, OutputPort, SupportPort};
pub use question::{
    Assignee, AssigneeError, NO_ANSWER_PORT, Question, QuestionChoice, QuestionError,
};
pub use resource::{ResourceAction, ResourceActionAdapter, ResourceHandler};
pub use resource_produces::ResourceProduces;
pub use result::{ActionResult, BreakReason, TerminationCode, TerminationReason, WaitCondition};
pub use stateful::{
    BatchAction, BatchItemResult, BatchState, PageResult, PaginatedAction, PaginationState,
    StatefulAction, StatefulActionAdapter,
};
pub use stateless::{StatelessAction, StatelessActionAdapter};
pub use stream::StreamAction;
pub use testing::{
    SpyEmission, SpyEmitter, SpyLogger, SpyScheduler, StatefulTestHarness, TestActionContext,
    TestContextBuilder, TestTriggerContext, TriggerTestHarness, upgrade_parameters,
};
pub use trigger::{
    TriggerAction, TriggerActionAdapter, TriggerEvent, TriggerEventOutcome, TriggerHandler,
    TriggerSource,
};
pub use upgrade::{ActionUpgrade, UpgradeFault};
pub use validation::{ActionPackageValidationError, ActionPackageValidationErrors};
pub use webhook::{
    BuiltWebhookHandler, Clock, DEFAULT_MAX_BODY_BYTES, FactoryError, HmacSecret, MAX_HEADER_COUNT,
    MockClock, PreHandleOutcome, RequiredPolicy, SignatureError, SignatureOutcome, SignaturePolicy,
    SignatureScheme, SystemClock, TimestampFormat, WebhookAction, WebhookActionFactory,
    WebhookActivationSpec, WebhookConfig, WebhookEndpointProvider, WebhookHttpResponse,
    WebhookProvider, WebhookRequest, WebhookResponse, WebhookSource, WebhookTriggerAdapter,
    hmac_sha256_compute, validate_timestamp, verify_hmac_sha256, verify_hmac_sha256_base64,
    verify_hmac_sha256_with_timestamp, verify_tag_constant_time,
};

// ── Compile-time key macros ─────────────────────────────────────────────────

/// Constructs a [`PortKey`] from a string literal, validated at **compile time**.
///
/// Invalid literals cause a compile error, not a runtime panic.
///
/// # Example
///
/// ```
/// use nebula_action::port_key;
/// let k = port_key!("out");
/// assert_eq!(k.as_str(), "out");
/// ```
#[macro_export]
macro_rules! port_key {
    ($s:literal) => {{
        const _: () = assert!(
            $crate::PortKey::is_valid_key_const($s),
            "invalid port key literal"
        );
        $crate::PortKey::new($s).unwrap()
    }};
}

/// Constructs a [`BranchKey`] from a string literal, validated at **compile time**.
///
/// Invalid literals cause a compile error, not a runtime panic.
///
/// # Example
///
/// ```
/// use nebula_action::branch_key;
/// let k = branch_key!("true");
/// assert_eq!(k.as_str(), "true");
/// ```
#[macro_export]
macro_rules! branch_key {
    ($s:literal) => {{
        const _: () = assert!(
            $crate::BranchKey::is_valid_key_const($s),
            "invalid branch key literal"
        );
        $crate::BranchKey::new($s).unwrap()
    }};
}
