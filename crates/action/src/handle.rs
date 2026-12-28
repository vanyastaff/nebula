//! `ActionHandle` enum + object-safe per-variant sub-traits.
//!
//! The engine cannot dispatch on the
//! `Sized` [`Action`](crate::Action) trait directly because Variant A makes
//! it object-unsafe. Instead, the engine works against an enum
//! [`ActionHandle`] whose variants wrap `Box<dyn XxxHandle>` trait objects
//! — one per execution-shape kind:
//!
//! - [`StatelessHandle`] — one-shot JSON in / JSON out.
//! - [`StatefulHandle`] — iterative with mutable JSON state.
//! - [`TriggerHandle`] — start/stop trigger lifecycle.
//! - [`ResourceActionHandle`] — graph-scoped resource configure/cleanup.
//! - [`ControlHandle`] — flow-control nodes desugared to a stateless surface.
//! - [`AgentHandle`] — multi-turn reasoning loop with budget and per-turn timeout.
//!
//! The engine produces an `ActionHandle` per execution via
//! [`ActionFactory::instantiate`](crate::ActionFactory::instantiate).

use std::{any::Any, fmt, sync::Arc};

use async_trait::async_trait;
use serde_json::Value;

use crate::{
    ActionInput,
    context::{ActionContext, TriggerContext},
    error::ActionError,
    input::PreparedActionInput,
    metadata::{ActionDefinition, ActionKind},
    result::ActionResult,
    trigger::{TriggerEvent, TriggerEventOutcome},
};

// `AgentHandle` is defined in the `agent` module alongside `AgentAction` and
// `AgentActionAdapter`. Re-exported here so the engine and callers reach it
// via `crate::handle::AgentHandle`, consistent with the other XxxHandle types.
pub use crate::agent::AgentHandle;

pub(crate) mod sealed {
    pub trait Stateless {}
    pub trait Stateful {}
    pub trait Trigger {}
    pub trait Resource {}
    pub trait Stream {}
    pub trait Control {}
    pub trait Agent {}
}

// ── Sub-traits ──────────────────────────────────────────────────────────────

/// Object-safe stateless dispatch surface.
///
/// Mirrors the typed [`StatelessAction`](crate::StatelessAction) but works
/// on [`ActionInput`] and JSON output for engine erasure. Implementors are typically
/// generic wrappers produced by an [`ActionFactory`](crate::ActionFactory).
#[async_trait]
pub trait StatelessHandle: sealed::Stateless + Send + Sync + 'static {
    /// Action metadata (key, version, ports, schemas).
    fn definition(&self) -> &Arc<ActionDefinition>;

    /// Admit erased ingress against this handle's complete typed contract.
    fn prepare_input(&self, input: ActionInput) -> Result<PreparedActionInput, ActionError>;

    /// Execute one-shot with input prepared by this handle's adapter.
    ///
    /// # Errors
    ///
    /// Returns [`ActionError`] on validation, retryable, or fatal failure.
    async fn dispatch(
        &self,
        input: PreparedActionInput,
        ctx: &dyn ActionContext,
    ) -> Result<ActionResult<Value>, ActionError>;
}

/// Object-safe stateful dispatch surface.
#[async_trait]
pub trait StatefulHandle: sealed::Stateful + Send + Sync + 'static {
    /// Action metadata.
    fn definition(&self) -> &Arc<ActionDefinition>;

    /// Build initial state as JSON.
    ///
    /// # Errors
    ///
    /// Returns [`ActionError::Fatal`] if state initialization fails (e.g.,
    /// serialization error in the underlying typed action).
    fn init_state(&self) -> Result<Value, ActionError>;

    /// Attempt to migrate state from a previous version.
    fn migrate_state(&self, _old: Value) -> Option<Value> {
        None
    }

    /// Validates and deserializes input once for the complete iteration loop.
    ///
    /// # Errors
    ///
    /// Returns [`ActionError`] when input does not satisfy the action schema or
    /// cannot be deserialized into its declared input type.
    fn prepare_input(&self, input: ActionInput) -> Result<PreparedActionInput, ActionError>;

    /// Execute one iteration with mutable JSON state.
    ///
    /// Reuse a matching resolved input across iterations to avoid preparing raw
    /// data again. The proof retains its complete declared schema.
    ///
    /// # Errors
    ///
    /// Returns [`ActionError`] on validation, retryable, or fatal failure.
    async fn dispatch(
        &self,
        input: &PreparedActionInput,
        state: &mut Value,
        ctx: &dyn ActionContext,
    ) -> Result<ActionResult<Value>, ActionError>;
}

/// Object-safe trigger dispatch surface (start / stop / handle_event).
#[async_trait]
pub trait TriggerHandle: sealed::Trigger + Send + Sync + 'static {
    /// Action metadata.
    fn definition(&self) -> &Arc<ActionDefinition>;

    /// Start the trigger.
    ///
    /// # Errors
    ///
    /// Returns [`ActionError`] if trigger cannot be started.
    async fn start(&self, ctx: &dyn TriggerContext) -> Result<(), ActionError>;

    /// Stop the trigger.
    ///
    /// # Errors
    ///
    /// Returns [`ActionError`] if trigger cannot be stopped cleanly.
    async fn stop(&self, ctx: &dyn TriggerContext) -> Result<(), ActionError>;

    /// Whether this trigger accepts externally pushed events.
    fn accepts_events(&self) -> bool {
        false
    }

    /// Handle an external event pushed to this trigger.
    ///
    /// # Errors
    ///
    /// Returns [`ActionError::Fatal`] by default — triggers that don't accept
    /// external events should never have this called.
    async fn handle_event(
        &self,
        event: TriggerEvent,
        ctx: &dyn TriggerContext,
    ) -> Result<TriggerEventOutcome, ActionError> {
        let _ = (event, ctx);
        Err(ActionError::fatal(
            "trigger does not accept external events",
        ))
    }
}

/// Object-safe resource dispatch surface (configure/cleanup lifecycle).
#[async_trait]
pub trait ResourceActionHandle: sealed::Resource + Send + Sync + 'static {
    /// Action metadata.
    fn definition(&self) -> &Arc<ActionDefinition>;

    /// Configure the resource for this scope.
    ///
    /// # Errors
    ///
    /// Returns [`ActionError`] if the resource cannot be configured.
    async fn configure(
        &self,
        config: Value,
        ctx: &dyn ActionContext,
    ) -> Result<Box<dyn Any + Send + Sync>, ActionError>;

    /// Clean up the resource instance when the scope ends.
    ///
    /// # Errors
    ///
    /// Returns [`ActionError`] if cleanup fails.
    async fn cleanup(
        &self,
        instance: Box<dyn Any + Send + Sync>,
        ctx: &dyn ActionContext,
    ) -> Result<(), ActionError>;
}

/// Object-safe stream dispatch surface.
///
/// Mirrors [`StatelessHandle`] but is a **separate** trait so the streaming
/// surface can later grow chunk-observing and persistence hooks (cursor-replay
/// durability, live egress; see ADR-0102) without touching stateless dispatch.
/// Today the engine sees only the folded [`ActionResult<Value>`] the adapter
/// produces once the in-process stream completes.
///
/// Implementors are produced by [`GenericStreamFactory`](crate::factory::GenericStreamFactory).
///
/// # Errors
///
/// Returns [`ActionError`] on validation, retryable, or fatal failure. A chunk
/// `Err` short-circuits without emitting partial output.
#[async_trait]
pub trait StreamHandle: sealed::Stream + Send + Sync + 'static {
    /// Action metadata (key, version, ports, schemas), with `ActionKind::Stream` stamped.
    fn definition(&self) -> &Arc<ActionDefinition>;

    /// Admit erased ingress against this handle's complete typed contract.
    fn prepare_input(&self, input: ActionInput) -> Result<PreparedActionInput, ActionError>;

    /// Drive the chunk stream to completion and return the folded value.
    ///
    /// # Errors
    ///
    /// Returns [`ActionError`] if input deserialization fails, a chunk errors
    /// out, or output serialization fails.
    async fn dispatch(
        &self,
        input: PreparedActionInput,
        ctx: &dyn ActionContext,
    ) -> Result<ActionResult<Value>, ActionError>;
}

/// Object-safe control dispatch surface (flow-control desugared to stateless).
#[async_trait]
pub trait ControlHandle: sealed::Control + Send + Sync + 'static {
    /// Action metadata (with `ActionKind::Control` stamped).
    fn definition(&self) -> &Arc<ActionDefinition>;

    /// Admit erased ingress against this handle's complete typed contract.
    fn prepare_input(&self, input: ActionInput) -> Result<PreparedActionInput, ActionError>;

    /// Evaluate the control decision and emit an [`ActionResult<Value>`].
    ///
    /// # Errors
    ///
    /// Returns [`ActionError`] on validation or fatal failure.
    async fn dispatch(
        &self,
        input: PreparedActionInput,
        ctx: &dyn ActionContext,
    ) -> Result<ActionResult<Value>, ActionError>;
}

// ── Top-level enum ──────────────────────────────────────────────────────────

/// Top-level action-handle enum — engine dispatches on the variant.
///
/// Each variant wraps a `Box<dyn XxxHandle>`. The engine produces these
/// per-execution via [`ActionFactory::instantiate`](crate::ActionFactory::instantiate).
#[non_exhaustive]
pub enum ActionHandle {
    /// One-shot stateless execution.
    Stateless(Box<dyn StatelessHandle>),
    /// Iterative execution with mutable JSON state.
    Stateful(Box<dyn StatefulHandle>),
    /// Async chunk stream, folded in-process to a single output value.
    Stream(Box<dyn StreamHandle>),
    /// Workflow trigger (start/stop lifecycle).
    Trigger(Box<dyn TriggerHandle>),
    /// Graph-scoped resource (configure/cleanup).
    Resource(Box<dyn ResourceActionHandle>),
    /// Flow-control node (If / Switch / Router / Filter / NoOp / Stop / Fail).
    Control(Box<dyn ControlHandle>),
    /// Multi-turn reasoning loop with a per-budget and per-turn wall-clock timeout.
    Agent(Box<dyn AgentHandle>),
}

impl ActionHandle {
    /// Get metadata regardless of variant.
    #[must_use]
    pub fn definition(&self) -> &Arc<ActionDefinition> {
        match self {
            Self::Stateless(h) => h.definition(),
            Self::Stateful(h) => h.definition(),
            Self::Stream(h) => h.definition(),
            Self::Trigger(h) => h.definition(),
            Self::Resource(h) => h.definition(),
            Self::Control(h) => h.definition(),
            Self::Agent(h) => h.definition(),
        }
    }

    /// Structural kind represented by this erased handle variant.
    #[must_use]
    pub const fn kind(&self) -> ActionKind {
        match self {
            Self::Stateless(_) => ActionKind::Stateless,
            Self::Stateful(_) => ActionKind::Stateful,
            Self::Stream(_) => ActionKind::Stream,
            Self::Trigger(_) => ActionKind::Trigger,
            Self::Resource(_) => ActionKind::Resource,
            Self::Control(_) => ActionKind::Control,
            Self::Agent(_) => ActionKind::Agent,
        }
    }

    /// Whether this is a stateless action handle.
    #[must_use]
    pub fn is_stateless(&self) -> bool {
        matches!(self, Self::Stateless(_))
    }

    /// Whether this is a stateful action handle.
    #[must_use]
    pub fn is_stateful(&self) -> bool {
        matches!(self, Self::Stateful(_))
    }

    /// Whether this is a stream action handle.
    #[must_use]
    pub fn is_stream(&self) -> bool {
        matches!(self, Self::Stream(_))
    }

    /// Whether this is a trigger action handle.
    #[must_use]
    pub fn is_trigger(&self) -> bool {
        matches!(self, Self::Trigger(_))
    }

    /// Whether this is a resource action handle.
    #[must_use]
    pub fn is_resource(&self) -> bool {
        matches!(self, Self::Resource(_))
    }

    /// Whether this is a control action handle.
    #[must_use]
    pub fn is_control(&self) -> bool {
        matches!(self, Self::Control(_))
    }

    /// Whether this is an agent action handle.
    #[must_use]
    pub fn is_agent(&self) -> bool {
        matches!(self, Self::Agent(_))
    }
}

impl fmt::Debug for ActionHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (tag, key) = match self {
            Self::Stateless(h) => ("Stateless", h.definition().base().key().as_str()),
            Self::Stateful(h) => ("Stateful", h.definition().base().key().as_str()),
            Self::Stream(h) => ("Stream", h.definition().base().key().as_str()),
            Self::Trigger(h) => ("Trigger", h.definition().base().key().as_str()),
            Self::Resource(h) => ("Resource", h.definition().base().key().as_str()),
            Self::Control(h) => ("Control", h.definition().base().key().as_str()),
            Self::Agent(h) => ("Agent", h.definition().base().key().as_str()),
        };
        f.debug_tuple(tag).field(&key).finish()
    }
}
