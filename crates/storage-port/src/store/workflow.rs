//! Workflow + workflow-version store traits (spec-16 split).
use crate::dto::{WorkflowRecord, WorkflowVersionRecord};
use crate::error::StorageError;
use crate::scope::Scope;

/// Failure or indeterminate outcome of workflow activation publication.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WorkflowPublicationError {
    /// A storage operation failed before the commit was submitted.
    #[error("workflow publication storage operation failed")]
    Storage(#[from] StorageError),
    /// Commit was submitted but its acknowledgement was unavailable.
    /// Read the exact attempted workflow version and activation identity before retrying.
    #[error("workflow publication commit outcome is unknown")]
    OutcomeUnknown,
    /// The requested exact catalog pair is unavailable or no longer active.
    #[error("workflow publication revisions are not admitted")]
    RevisionNotAdmitted,
    /// Publication identities or version progression disagree.
    #[error("workflow publication identities do not agree")]
    InvalidPublication,
}

/// Workflow aggregate (the workflow row, not its versions).
///
/// A workflow lives in a live workspace: a write under a missing or deleted
/// workspace is `NotFound { entity: "workspace" }`. A soft-deleted workflow is
/// invisible to every read and write, its versions included.
#[async_trait::async_trait]
pub trait WorkflowStore: Send + Sync + std::fmt::Debug {
    /// CAS-publish a new immutable version and its complete activation identity.
    ///
    /// The exact catalog pair must be Active and its recorded workflow identities
    /// must match. Admission and publication are one backend transaction. Missing
    /// activation, a wrong tenant/identity, or a CAS miss publishes nothing.
    /// An unavailable commit acknowledgement returns [`WorkflowPublicationError::OutcomeUnknown`];
    /// callers must reconcile the original version and identity, never invent a fresh retry identity.
    ///
    /// # Errors
    ///
    /// Returns [`WorkflowPublicationError`] when storage fails, acknowledgement
    /// is unknown, the exact revisions are not admitted, or identities disagree.
    async fn publish_activated_version(
        &self,
        scope: &Scope,
        row: WorkflowRecord,
        version: WorkflowVersionRecord,
        expected_version: u64,
    ) -> Result<(), WorkflowPublicationError>;
    /// Create a workflow row in `scope`.
    async fn create(&self, scope: &Scope, record: WorkflowRecord) -> Result<(), StorageError>;

    /// Read a workflow row. Scope mismatch yields `Ok(None)`.
    async fn get(&self, scope: &Scope, id: &str) -> Result<Option<WorkflowRecord>, StorageError>;

    /// Resolve an active workflow by slug within `scope`.
    async fn get_by_slug(
        &self,
        scope: &Scope,
        slug: &str,
    ) -> Result<Option<WorkflowRecord>, StorageError>;

    /// CAS-update a workflow row; `expected_version` must match.
    async fn update(
        &self,
        scope: &Scope,
        record: WorkflowRecord,
        expected_version: u64,
    ) -> Result<(), StorageError>;

    /// Atomically persist a workflow row **and** a version of it as one unit
    /// of work (spec-16: a workflow's definition lives on its version records,
    /// so a row without a version is invisible to every reader — "the workflow
    /// vanished"). Splitting the row write and the version write into two
    /// awaits leaves that orphan window on any partial failure; this method
    /// closes it.
    ///
    /// A version that is not published is a draft beside the published one. It
    /// changes nothing for starts.
    ///
    /// - `expected_version == None` — **create**: insert `row` and
    ///   `version` together. Either both land or neither does.
    /// - `expected_version == Some(v)` — **CAS update**: the row is
    ///   rewritten only if its stored version equals `v`, and the new
    ///   `version` record is appended in the same unit. A version miss
    ///   (`Conflict`) or missing row (`NotFound`) leaves both untouched.
    ///
    /// Atomicity is per backend: one SQL transaction for SQLite/Postgres,
    /// one mutex-guarded critical section for the in-memory store. This is
    /// a real unit of work, not a best-effort/compensation sequence.
    async fn save_with_version(
        &self,
        scope: &Scope,
        row: WorkflowRecord,
        version: WorkflowVersionRecord,
        expected_version: Option<u64>,
    ) -> Result<(), StorageError>;

    /// Soft-delete a workflow row.
    async fn soft_delete(&self, scope: &Scope, id: &str) -> Result<(), StorageError>;

    /// List active workflows in `scope`.
    async fn list(&self, scope: &Scope) -> Result<Vec<WorkflowRecord>, StorageError>;

    /// Count active (non-soft-deleted) workflows in `scope`.
    ///
    /// Semantically equivalent to `list(scope).await?.len()` but the SQL
    /// backends answer it with a `SELECT COUNT(*)` rather than
    /// materializing every row — pagination totals call it on the hot
    /// path, so it must not be `O(n)` in the row count.
    async fn count(&self, scope: &Scope) -> Result<u64, StorageError>;

    /// Tenant-agnostic backend-reachability probe for the readiness
    /// endpoint.
    ///
    /// This is **infrastructure liveness only**, not a tenant data read:
    /// it answers "can the workflow store be reached?" with the cheapest
    /// possible round-trip (`SELECT 1` on the SQL backends, an
    /// always-`Ok` acknowledgement for the in-memory store) and
    /// deliberately takes **no [`Scope`]** — the readiness probe is
    /// unauthenticated infrastructure and has no tenant. A scoping
    /// decorator forwards it unchanged (there is nothing to scope), so
    /// `is_reachable` can never observe or leak tenant rows. `Ok(())`
    /// means the store responded; any `Err` means "not ready".
    async fn is_reachable(&self) -> Result<(), StorageError>;
}

/// Versions of the workflow aggregate.
///
/// A version belongs to a live workflow: appending to a missing or deleted
/// workflow is `NotFound { entity: "workflow" }`, and every read sees only the
/// versions of live workflows.
#[async_trait::async_trait]
pub trait WorkflowVersionStore: Send + Sync + std::fmt::Debug {
    /// Create a new, unactivated workflow version (an activation identity is
    /// `InvalidInput`: only publication admission installs one).
    async fn create(
        &self,
        scope: &Scope,
        record: WorkflowVersionRecord,
    ) -> Result<(), StorageError>;

    /// Read one version by workflow id + version number.
    async fn get(
        &self,
        scope: &Scope,
        workflow_id: &str,
        number: u32,
    ) -> Result<Option<WorkflowVersionRecord>, StorageError>;

    /// Read the published version with the highest number, if one is
    /// published. It is the one that starts look at.
    async fn get_published(
        &self,
        scope: &Scope,
        workflow_id: &str,
    ) -> Result<Option<WorkflowVersionRecord>, StorageError>;

    /// Read the version with the highest number, if there is one: what was
    /// saved last, a draft or not.
    async fn get_latest(
        &self,
        scope: &Scope,
        workflow_id: &str,
    ) -> Result<Option<WorkflowVersionRecord>, StorageError>;

    /// List all versions for a workflow, newest first.
    async fn list(
        &self,
        scope: &Scope,
        workflow_id: &str,
    ) -> Result<Vec<WorkflowVersionRecord>, StorageError>;
}
