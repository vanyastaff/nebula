//! The engine's bundled view of the segregated storage port.
//!
//! The storage port splits execution state CAS, the journal,
//! leases, node outputs/results, idempotency, and stateful checkpoints
//! into ISP-segregated object-safe traits. The engine legitimately needs
//! several of them together for one execution, so it holds them as a
//! single bundle — [`ExecutionStores`]. Every field is a port trait the
//! engine consumes directly; the bundle only spares every call site from
//! threading five `Arc`s.
//!
//! ## Tenancy
//!
//! The engine is tenant-agnostic. Every port call takes a `&Scope`, which
//! is threaded in from the per-message scope on the production path
//! (control-queue row). On the worker path there is no
//! tenancy decorator, so the scope the engine passes is the real tenant
//! scope from the message DTO, preserving tenant isolation.
//!
//! Tests use raw in-memory adapters (no decorator) and call
//! [`single_tenant_scope`] explicitly so every engine call observes one coherent fake tenant.
//!
//! ## Fencing
//!
//! `acquire_lease` returns a `FencingToken`. The engine threads that token
//! into every `TransitionBatch` it commits, so a superseded holder is
//! rejected by the store even if its CAS version still matches — the
//! zombie-runner hole stays closed end-to-end.

use std::sync::Arc;

use nebula_storage_port::dto::NodeResultRecord;
use nebula_storage_port::store::{
    CheckpointStore, ExecutionJournalReader, ExecutionStore, IdempotencyGuard, NodeResultStore,
    OperationLedger, QuestionStore, RequestVault, ResumeTokenStore, WorkflowStore,
    WorkflowVersionStore,
};
use nebula_storage_port::{FencingToken, Scope, StorageError};

/// Wrap a raw node-output payload in the port's [`NodeResultRecord`].
///
/// Raw outputs carry no `ActionResult` variant, so the kind tag is the
/// fixed `"Output"` marker; the schema version is the engine's current
/// node-result schema.
#[must_use]
pub fn node_output_record(json: serde_json::Value) -> NodeResultRecord {
    NodeResultRecord {
        kind_tag: "Output".to_owned(),
        json,
        schema_version: nebula_storage_port::dto::MAX_SUPPORTED_RESULT_SCHEMA_VERSION,
    }
}

/// Wrap a serialized `ActionResult<Value>` in the port's
/// [`NodeResultRecord`], stamping the variant discriminant as the kind tag
/// so idempotent replay can reconstruct exact routing semantics.
pub fn node_result_record(json: serde_json::Value) -> Result<NodeResultRecord, StoreSeamError> {
    let Some(kind_tag) = json.get("type").and_then(serde_json::Value::as_str) else {
        return Err(StoreSeamError::MissingActionResultDiscriminant);
    };
    Ok(NodeResultRecord {
        kind_tag: kind_tag.to_owned(),
        json,
        schema_version: nebula_storage_port::dto::MAX_SUPPORTED_RESULT_SCHEMA_VERSION,
    })
}

/// Errors raised while translating engine values into storage-port DTOs.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StoreSeamError {
    /// Serialized `ActionResult<T>` values must carry their serde tag.
    #[error("serialized ActionResult JSON missing `type` discriminant")]
    MissingActionResultDiscriminant,
}

/// Wrap the workflow trigger input in a [`NodeResultRecord`] for the
/// resume seam (`set_workflow_input` / `get_workflow_input`).
#[must_use]
pub fn workflow_input_record(json: serde_json::Value) -> NodeResultRecord {
    NodeResultRecord {
        kind_tag: "WorkflowInput".to_owned(),
        json,
        schema_version: nebula_storage_port::dto::MAX_SUPPORTED_RESULT_SCHEMA_VERSION,
    }
}

/// Deterministic typed tenant identities for technical tests and examples.
/// This helper grants no tenant authority and is not a deployment default.
///
/// Callers pass it **explicitly** — no engine method manufactures a scope
/// internally. This keeps the contract honest: any future multi-tenant caller
/// of `execute_workflow` / `replay_execution` must supply its own real scope
/// without needing a signature change.
///
/// ## When to use this
///
/// - `execute_workflow` / `execute_workflow_with_acquire_scope` / `replay_execution`
///   in tests and library mode (pass as the `scope` argument).
/// - Test wiring that bypasses the control queue (control-consumer mock impls,
///   `DispatchStores`, etc.) where a real per-message scope is unavailable.
///
/// ## Why `pub`
///
/// Integration tests compile as separate crates and access this via
/// `nebula_engine::store_seam::single_tenant_scope()`. `nebula-engine` is a
/// private impl-detail crate (not re-exported by `nebula-sdk`), so this is not
/// a public semver surface — it is test wiring internal to the engine workspace
/// member.
#[must_use]
pub fn single_tenant_scope() -> Scope {
    Scope::new(
        nebula_core::WorkspaceId::from_bytes([0x11; 16]).to_string(),
        nebula_core::OrgId::from_bytes([0x12; 16]).to_string(),
    )
}

/// The engine's bundle of the storage-port traits it consumes for execution
/// state, leases, the journal, node results, idempotency, checkpoints, resume
/// tokens, and questions.
///
/// Constructed at the composition root from already-scoped (decorated)
/// handles. Every field is an independent port trait; the engine calls them
/// directly.
#[derive(Clone)]
pub struct ExecutionStores {
    /// State CAS + lease lifecycle + the atomic transition batch.
    pub execution: Arc<dyn ExecutionStore>,
    /// Append-only journal read side (appends go through the batch).
    pub journal: Arc<dyn ExecutionJournalReader>,
    /// Per-node output + typed result persistence.
    pub node_results: Arc<dyn NodeResultStore>,
    /// Fenced iteration checkpoints of journaled stateful actions: where a
    /// node attempt's effect journal resumes the loop and records it.
    /// Fenced by the same execution lease as `execution`, so it must share
    /// its backend.
    pub checkpoints: Arc<dyn CheckpointStore>,
    /// Per-attempt idempotency guard.
    pub idempotency: Arc<dyn IdempotencyGuard>,
    /// Mint-on-park resume tokens: atomic insert at park time,
    /// consume at resume time (W-S3d), revoke on terminal (W-S3e).
    pub resume_tokens: Arc<dyn ResumeTokenStore>,
    /// Questions that runs ask people. A commit of `execution` writes and
    /// closes them, so it must share its backend.
    pub questions: Arc<dyn QuestionStore>,
    /// Durable effect-slot authority used for preparation, invocation grants,
    /// reconciliation, and terminal outcome commits.
    pub operation_ledger: Arc<dyn OperationLedger>,
    /// Encrypts the request of an effect before the ledger keeps it, until
    /// the answer is known. Every process that shares the ledger needs the
    /// same keys to open what another one sealed.
    pub request_vault: Arc<dyn RequestVault>,
}

impl std::fmt::Debug for ExecutionStores {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionStores").finish_non_exhaustive()
    }
}

/// Workflow-definition ports used while materializing a new execution.
#[derive(Clone)]
pub struct WorkflowStores {
    /// Workflow aggregate containing publication state.
    pub workflow: Arc<dyn WorkflowStore>,
    /// Immutable workflow-version definitions.
    pub versions: Arc<dyn WorkflowVersionStore>,
}

impl std::fmt::Debug for WorkflowStores {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkflowStores")
            .finish_non_exhaustive()
    }
}

/// Typed lease-backend failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub(crate) enum LeaseBackendError {
    /// The storage port rejected or failed the lease operation.
    #[error(transparent)]
    Storage(#[from] StorageError),
}

/// The engine's held execution lease, backed by the storage port.
///
/// A [`FencingToken`] is threaded into every committed transition batch
/// so a superseded holder is rejected even on a matching CAS version
/// (the zombie-runner closure stays sound end-to-end).
#[derive(Clone)]
pub(crate) struct LeaseBackend {
    /// The scoped execution store used for renew / release.
    store: Arc<dyn ExecutionStore>,
    /// Bound scope (the tenancy decorator substitutes its own).
    scope: Scope,
    /// Fencing generation proving this runner currently owns the lease;
    /// threaded into every committed transition batch.
    token: FencingToken,
}

impl LeaseBackend {
    /// Build a port-backed lease handle.
    #[must_use]
    pub(crate) fn new(store: Arc<dyn ExecutionStore>, scope: Scope, token: FencingToken) -> Self {
        Self {
            store,
            scope,
            token,
        }
    }

    /// The fencing token gating every committed batch for this lease.
    /// Returned as `Option` so call sites that thread it through an
    /// already-optional lease (`Option<LeaseGuard>`) stay uniform.
    #[must_use]
    pub(crate) fn fencing_token(&self) -> Option<FencingToken> {
        Some(self.token)
    }

    /// Renew the lease. Returns `Ok(true)` when still held, `Ok(false)`
    /// when superseded/expired (the caller treats either non-true as
    /// loss).
    pub(crate) async fn renew(
        &self,
        execution_id: nebula_core::id::ExecutionId,
        ttl: std::time::Duration,
    ) -> Result<bool, LeaseBackendError> {
        Ok(self
            .store
            .renew_lease(&self.scope, &execution_id.to_string(), self.token, ttl)
            .await?)
    }

    /// Whether a cancel was recorded for this execution while another worker
    /// could not reach this runner's cancel registry.
    pub(crate) async fn cancel_requested(
        &self,
        execution_id: nebula_core::id::ExecutionId,
    ) -> Result<bool, LeaseBackendError> {
        Ok(self
            .store
            .cancel_requested(&self.scope, &execution_id.to_string())
            .await?)
    }

    /// Release the lease (best-effort). Returns `Ok(true)` when released,
    /// `Ok(false)` when it was no longer owned.
    pub(crate) async fn release(
        &self,
        execution_id: nebula_core::id::ExecutionId,
    ) -> Result<bool, LeaseBackendError> {
        Ok(self
            .store
            .release_lease(&self.scope, &execution_id.to_string(), self.token)
            .await?)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn node_result_record_uses_action_result_type_tag() {
        let record = node_result_record(json!({
            "type": "Success",
            "value": 42
        }))
        .expect("record");

        assert_eq!(record.kind_tag, "Success");
    }

    #[test]
    fn node_result_record_rejects_missing_type_tag() {
        let err = node_result_record(json!({
            "value": 42
        }))
        .expect_err("missing type must be rejected");

        assert!(matches!(
            err,
            StoreSeamError::MissingActionResultDiscriminant
        ));
    }
}
