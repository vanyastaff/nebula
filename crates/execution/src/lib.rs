#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

//! # nebula-execution
//!
//! Execution state machine, journal, idempotency, and planning types for the Nebula engine.
//! Models execution-time concepts; does NOT contain the orchestrator or the storage implementation.
//!
//! **Role:** Execution State Machine + Journal + Idempotency Types.
//! See `crates/execution/README.md`.
//!
//! **Maturity:** `stable` — state machine, journal, plan, and retry-state shapes in active use.
//! The engine owns operator-declared node retry; `nebula-resilience` remains the in-action
//! outbound-call retry surface.
//!
//! ## Core Types
//!
//! - [`ExecutionStatus`] — 8-state machine; transitions validated by [`transition`] module.
//! - [`ExecutionState`], [`NodeExecutionState`] — persistent state tracking.
//! - [`ExecutionPlan`] — pre-computed parallel schedule derived from the workflow DAG.
//! - [`ExecutionContext`] — lightweight runtime context (`execution_id`, [`ExecutionBudget`],
//!   optional [`W3cTraceContext`] for M3.5 trace propagation).
//! - [`ExecutionResult`] — post-execution summary.
//! - [`JournalEntry`] — audit log entry shape. It has no production writer yet: the
//!   `execution_journal` rows are persisted through `nebula_storage_port::dto::JournalEntry`
//!   as an opaque `payload`, so this type's shape is a contract no live path constructs
//!   (DESIGN §6.10). Its `error` field is a typed [`ErrorEnvelope`], not free text.
//! - [`NodeOutput`], [`ExecutionOutput`] — node output data with metadata.
//! - [`NodeAttempt`] — attempt-keyed shape used by `save_node_output`; operator-declared
//!   engine retry advances the attempt number on re-dispatch.
//! - [`IdempotencyKey`] — deterministic key `{execution_id}:{node_id}:{attempt}`; dedup enforcement
//!   lives behind the storage port's idempotency guard.
//! - [`ExecutionRevisions`] — immutable workflow and worker-flavor revision pins. Operational
//!   consumption remains partial until the admission/runtime path adopts the complete contract.
//! - [`ExecutionContractBundle`] — immutable Graph-v1 plan/plugin/revision/credential contract
//!   with canonical structural fingerprint validation. Its vocabulary is default-public, while
//!   production consumption remains partial until compiler, admission, persisted routing, and
//!   exact-flavor dispatch adopt it end to end.
//! - [`ExecutionError`] — typed error for state machine violations.
//! - [`ErrorEnvelope`] — the record every durable failure carrier stores. Typed, bounded, and
//!   versioned; a durable row that does not match this build's envelope fails to decode rather
//!   than being read as a plausible-looking record.
//!
//! ## Non-goals
//!
//! Not the orchestrator (`nebula-engine`), not the storage implementation (`nebula-storage`),
//! not a retry scheduler (the engine drives operator-declared retry; `nebula-resilience` covers
//! in-action outbound calls).

pub mod attempt;
pub mod bundle;
pub mod bundle_v2;
pub mod checkpoint;
pub mod context;
pub mod control_observation;
pub mod error;
pub mod error_envelope;
pub mod idempotency;
pub mod journal;
pub mod output;
pub mod plan;
pub mod replay;
pub mod result;
pub mod revision;
pub mod state;
pub mod status;
pub mod transition;

pub use attempt::NodeAttempt;
pub use bundle::{
    ExecutionContractBundle, ExecutionContractBundleIntegrityError, ExecutionProfile,
    RecordedExecutionContractBundleV1,
};
pub use bundle_v2::{
    BindingContractVersion, BindingManifestError, CredentialBindingContractV2,
    CredentialCapability, ExecutionBindingEntryV2, ExecutionBindingManifestV2,
    ExecutionBindingSiteV2, ExecutionBindingTargetV2, ExecutionContractBundleIntegrityErrorV2,
    ExecutionContractBundleV2, RecordedExecutionContractBundleV2, ResourceBindingContractV2,
};
pub use checkpoint::{ExecutionCheckpoint, NodeCheckpoint, OutputWithheld};
pub use context::{ExecutionBudget, ExecutionContext};
pub use control_observation::{
    EXECUTION_CONTROL_OBSERVATION_VERSION, ExecutionControlAttempt, ExecutionControlObservationV1,
    ExecutionControlOutcome, ExecutionControlQueueKind, ExecutionControlReason,
    ExecutionControlSource,
};
pub use error::ExecutionError;
pub use error_envelope::{
    ERROR_ENVELOPE_VERSION, ErrorEnvelope, MAX_REDACTED_MESSAGE_BYTES, TRUNCATION_MARKER,
};
pub use idempotency::IdempotencyKey;
pub use journal::JournalEntry;
pub use nebula_core::W3cTraceContext;
/// Re-export the shared serde helper so internal `crate::serde_duration_opt` still resolves.
pub(crate) use nebula_core::serde_helpers::duration_opt_ms as serde_duration_opt;
pub use output::{ExecutionOutput, NodeOutput};
pub use plan::ExecutionPlan;
pub use replay::ReplayPlan;
pub use result::ExecutionResult;
pub use revision::ExecutionRevisions;
pub use state::{ExecutionState, NodeExecutionState};
pub use status::ExecutionStatus;
