//! In-memory `ExecutionStore` + `IdempotencyGuard` over a shared core.
//!
//! The execution store, control queue, and journal reader all wrap the
//! same [`SharedState`] so a `commit`'s outbox + journal rows are
//! observable through the queue / reader (the conformance suite asserts
//! this atomic-triple visibility).

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

// Lease/queue expiry uses `tokio::time::Instant` (not `std::time::Instant`)
// so paused-time integration tests (`tokio::time::pause`/`advance`) drive
// lease TTL and reclaim staleness deterministically with zero wall-clock
// cost — the contract the prior in-memory adapter guaranteed.
use tokio::time::Instant;

use chrono::{DateTime, Utc};
use nebula_storage_port::dto::ResumeTokenRow;
use nebula_storage_port::dto::{ControlMsg, DueTimer, DueTimerCursor, ExecutionRecord};
use nebula_storage_port::store::{ExecutionRetention, ExecutionStore, IdempotencyGuard};
use nebula_storage_port::{
    ExecutionHistoryPage, ExecutionHistoryQuery, ExecutionListing, ExecutionSummary, FencingToken,
    MicrosInstant, Scope, StorageError, TransitionBatch, TransitionOutcome,
};
use parking_lot::Mutex;

impl Row {
    fn record(&self, id: &str) -> ExecutionRecord {
        ExecutionRecord {
            id: id.to_owned(),
            workflow_id: self.workflow_id.clone(),
            scope: self.scope.clone(),
            version: self.version,
            status: self.listing.status(),
            state: self.state.clone(),
            lease_holder: self.lease_holder.clone(),
            fencing: Some(self.fencing_generation),
            created_at: self.created_at.to_datetime(),
            updated_at: self.updated_at.to_datetime(),
        }
    }

    /// When the timer sweep should look at this row: its earliest durable
    /// timer, or its recorded cancel's instant while it is live and that is
    /// earlier. The SQL backends store the same value as `next_wake_at`.
    pub(super) fn due_at(&self) -> Option<MicrosInstant> {
        let cancel = self
            .cancel_requested_at
            .filter(|_| !self.listing.status().is_terminal());
        [self.listing.next_wake_at(), cancel]
            .into_iter()
            .flatten()
            .min()
    }

    fn summary(&self, id: &str) -> ExecutionSummary {
        ExecutionSummary {
            id: id.to_owned(),
            workflow_id: self.workflow_id.clone(),
            status: self.listing.status(),
            created_at: self.created_at,
            started_at: self.listing.started_at(),
            finished_at: self.listing.finished_at(),
            updated_at: self.updated_at,
        }
    }
}

/// One persisted execution row plus its lease bookkeeping.
#[derive(Debug, Clone)]
pub(super) struct Row {
    pub(super) scope: Scope,
    pub(super) workflow_id: String,
    pub(super) version: u64,
    /// Listing projection of `state`, replaced with it on every commit.
    pub(super) listing: ExecutionListing,
    pub(super) state: serde_json::Value,
    /// Creation instant at the precision every backend stores.
    pub(super) created_at: MicrosInstant,
    /// Last state change.
    pub(super) updated_at: MicrosInstant,
    /// Current lease holder, if any (alive only until `lease_expires_at`).
    pub(super) lease_holder: Option<String>,
    /// Deadline in this adapter's clock era (see
    /// [`InMemoryExecutionStore::with_clock`]), not this process's monotonic
    /// one.
    pub(super) lease_expires_at: Option<DateTime<Utc>>,
    /// Monotone fencing generation. Bumped every time the lease is
    /// (re)acquired by a different/expired holder, so a superseded
    /// holder's token no longer matches.
    pub(super) fencing_generation: u64,
    /// Instant of the first [`ExecutionStore::request_cancel`]; never cleared.
    pub(super) cancel_requested_at: Option<MicrosInstant>,
    /// Append-only journal: `(seq, payload)` oldest first.
    pub(super) journal: Vec<(u64, serde_json::Value)>,
}

/// One queued control message plus its processing bookkeeping.
#[derive(Debug, Clone)]
pub(super) struct QueuedMsg {
    pub(super) msg: ControlMsg,
    pub(super) status: String,
    pub(super) processed_by: Option<[u8; 16]>,
    pub(super) processed_at: Option<Instant>,
    pub(super) reclaim_count: u32,
    pub(super) error_message: Option<String>,
    /// Monotonic claim attempt, mirroring the SQL backends' `claim_generation`
    /// column: incremented on every claim, never decremented or reused, and
    /// the sole authority for acknowledging the row.
    pub(super) claim_generation: u64,
}

/// Receipt identity, mirroring the SQL primary key of
/// `execution_control_observation_receipts`: execution, source kind,
/// source row, source generation, decision key and outcome.
pub(super) type ControlReceiptKey = (
    String,
    &'static str,
    [u8; 16],
    u64,
    String,
    nebula_execution::ExecutionControlOutcome,
);

/// Immutable expected/actual flavor snapshot of a flavor-mismatch receipt.
pub(super) type FlavorReceiptSnapshot = Option<(
    nebula_core::WorkerFlavorRevisionId,
    nebula_core::WorkerFlavorRevisionId,
)>;

#[derive(Debug, Default)]
pub(super) struct State {
    pub(super) accepted_turns:
        std::collections::BTreeMap<String, super::turn_recovery::AcceptedTurn>,
    /// Backend-authored control refusal receipts, sharing the journal lock.
    pub(super) control_observation_receipts: HashMap<ControlReceiptKey, FlavorReceiptSnapshot>,
    pub(super) operation_ledger: super::operation_ledger::LedgerState,
    /// Fenced iteration checkpoints of journaled stateful actions. Shares the
    /// aggregate lock so a save's lease check and write are one critical
    /// section, mirroring the SQL backends' fenced transaction.
    pub(super) iteration_checkpoints: HashMap<
        super::iteration_checkpoint::CheckpointRowKey,
        nebula_storage_port::IterationCheckpoint,
    >,
    pub(super) materialized_starts: HashMap<String, crate::start_materialization::StoredStart>,
    pub(super) materialized_bundle_owners: HashMap<nebula_core::ExecutionContractBundleId, String>,
    pub(super) rows: HashMap<String, Row>,
    /// Control-queue rows keyed by the message's 16-byte id.
    pub(super) queue: HashMap<[u8; 16], QueuedMsg>,
    /// Per-execution next journal sequence number.
    pub(super) next_seq: HashMap<String, u64>,
    /// Dedup guard set: `(workspace_id, org_id, trigger_id, event_id)` →
    /// winner execution_id.  The value enables Duplicate read-back without a
    /// separate store lookup.
    pub(super) dedup: HashMap<(String, String, String, String), String>,
    /// Resume-token store keyed by raw 32-byte hash.
    /// Held in the same `State` so `commit` can INSERT token rows
    /// atomically with the state snapshot under one lock.
    pub(super) resume_tokens: HashMap<Vec<u8>, ResumeTokenRow>,
    /// Questions of waiting runs. Here, so that a commit writes them with its
    /// state and an answer queues its command under one lock.
    pub(super) questions:
        HashMap<nebula_core::id::QuestionId, nebula_storage_port::dto::QuestionRecord>,
    /// Exact plan/flavor records and authoritative execution references.
    ///
    /// This shares the execution aggregate lock so future start and terminal
    /// transitions can compose reference mutations without a split boundary.
    pub(super) revision_catalog: super::plan_flavor_catalog::RevisionCatalogState,
    /// Accepted start keys: `(workspace_id, org_id, start_key)` -> the
    /// reservation that key already owns. Shares the aggregate lock so a
    /// reservation, its execution row, and its Start command are written in
    /// one critical section, mirroring the SQL backends' single transaction.
    pub(super) start_keys: HashMap<(String, String, String), StartKeyReservation>,
}

/// One accepted start key.
#[derive(Clone, Debug)]
pub(super) struct StartKeyReservation {
    pub(super) fingerprint_version: u16,
    pub(super) fingerprint: [u8; 32],
    pub(super) execution_id: String,
    pub(super) created_at: DateTime<Utc>,
}

/// Shared mutable core. One mutex guards the whole store so a `commit`
/// applies its triple atomically and the queue/reader observe a
/// consistent snapshot.
pub(super) type SharedState = Arc<Mutex<State>>;

/// In-memory execution aggregate.
#[derive(Clone)]
pub struct InMemoryExecutionStore {
    pub(super) inner: SharedState,
    /// This adapter's clock, and the **only** place a test clock enters the
    /// lease path.
    ///
    /// A lease is a claim about liveness, so whichever clock decides
    /// live-vs-expired must be one every holder agrees on. The SQL backends
    /// therefore decide in the database and accept no caller reading. This
    /// adapter has no such shared authority to protect — it serves exactly one
    /// process — so it is the correct place to hand time-travelling tests
    /// (`tokio::time::pause`, injected clocks) a lever, without letting a
    /// production worker's skewed clock fence out a healthy peer.
    pub(super) clock: Arc<dyn nebula_core::accessor::Clock>,
    /// Execution-owned rows kept in stores of their own, which a retention
    /// sweep deletes with their execution (see
    /// [`Self::with_retention_companions`]).
    retention_companions: Option<RetentionCompanions>,
}

/// The separate in-memory stores whose rows belong to an execution, as the
/// SQL backends' `ON DELETE CASCADE` children of `executions` do.
#[derive(Debug, Clone)]
struct RetentionCompanions {
    node_results: super::InMemoryNodeResultStore,
    idempotency: InMemoryIdempotencyGuard,
}

impl std::fmt::Debug for InMemoryExecutionStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InMemoryExecutionStore")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl Default for InMemoryExecutionStore {
    fn default() -> Self {
        Self {
            inner: SharedState::default(),
            clock: Arc::new(nebula_core::accessor::SystemClock),
            retention_companions: None,
        }
    }
}

impl InMemoryExecutionStore {
    /// Create an empty store driven by the system clock.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create an empty store driven by `clock`.
    ///
    /// For tests that need to make a lease expire without sleeping.
    #[must_use]
    pub fn with_clock(clock: Arc<dyn nebula_core::accessor::Clock>) -> Self {
        Self {
            inner: SharedState::default(),
            clock,
            retention_companions: None,
        }
    }

    /// Attach the node-result store and idempotency guard composed beside
    /// this store, so [`ExecutionRetention::delete_finished_executions`]
    /// also deletes a swept execution's node outputs, node results, workflow
    /// input and idempotency marks, as the SQL backends' cascades do.
    ///
    /// Without it a sweep removes only what this store holds. Clones made
    /// after this call share the attachment.
    #[must_use]
    pub fn with_retention_companions(
        mut self,
        node_results: super::InMemoryNodeResultStore,
        idempotency: InMemoryIdempotencyGuard,
    ) -> Self {
        self.retention_companions = Some(RetentionCompanions {
            node_results,
            idempotency,
        });
        self
    }

    /// Borrow the shared core so sibling stores (control queue, journal
    /// reader) can be built over the same data.
    #[must_use]
    pub(super) fn shared(&self) -> SharedState {
        Arc::clone(&self.inner)
    }

    /// Build an exact plan/flavor catalog over this execution store's shared
    /// atomicity boundary.
    #[must_use]
    pub fn plan_flavor_catalog(&self) -> super::InMemoryPlanFlavorCatalog {
        super::InMemoryPlanFlavorCatalog::new(self)
    }

    /// Build a [`super::resume_token::InMemoryResumeTokenStore`] backed by
    /// this store's shared state so `commit` and `consume` operate on the
    /// same mutex-guarded map to preserve atomicity.
    #[must_use]
    pub fn resume_token_store(&self) -> super::resume_token::InMemoryResumeTokenStore {
        super::resume_token::InMemoryResumeTokenStore::new(Arc::clone(&self.inner))
    }

    /// The questions of the runs in this store, on the same clock.
    #[must_use]
    pub fn question_store(&self) -> super::InMemoryQuestionStore {
        super::InMemoryQuestionStore::new(Arc::clone(&self.inner), Arc::clone(&self.clock))
    }

    /// Build a [`super::resume_producer::InMemoryResumeProducer`] backed by
    /// this store's shared state so the token DELETE and the control-queue
    /// INSERT in `consume_and_enqueue_resume` happen under the same mutex
    /// (W-S3d single-lock atomicity invariant).
    #[must_use]
    pub fn resume_producer(&self) -> super::resume_producer::InMemoryResumeProducer {
        super::resume_producer::InMemoryResumeProducer::new(Arc::clone(&self.inner))
    }
}

/// Clamp the lease TTL to a sane range (mirrors the legacy repo: ≥1s,
/// ≤24h) so a zero / absurd TTL cannot make a lease instantly dead or
/// effectively eternal.
fn normalized_ttl(ttl: Duration) -> Duration {
    Duration::from_secs_f64(ttl.as_secs_f64().clamp(1.0, 86_400.0))
}

/// Insert a `Created` execution row into `st` without taking the lock.
///
/// Called by `ExecutionStore::create` so the row shape is defined exactly
/// once. Returns `Err(Duplicate)` when `id` is already present.
pub(super) fn insert_created_row(
    st: &mut State,
    scope: &Scope,
    id: &str,
    workflow_id: &str,
    initial_state: &serde_json::Value,
) -> Result<(), StorageError> {
    crate::execution_state::ensure_execution_state_size(initial_state)?;
    if st.rows.contains_key(id) {
        return Err(StorageError::Duplicate {
            entity: "execution",
            detail: format!("execution {id} already exists"),
        });
    }
    let now = MicrosInstant::now();
    st.rows.insert(
        id.to_owned(),
        Row {
            scope: scope.clone(),
            workflow_id: workflow_id.to_owned(),
            version: 0,
            listing: ExecutionListing::CREATED,
            state: initial_state.clone(),
            created_at: now,
            updated_at: now,
            lease_holder: None,
            lease_expires_at: None,
            fencing_generation: 0,
            cancel_requested_at: None,
            journal: Vec::new(),
        },
    );
    Ok(())
}

#[async_trait::async_trait]
impl ExecutionStore for InMemoryExecutionStore {
    async fn record_execution_admission_refusal(
        &self,
        refusal: &nebula_storage_port::store::ExecutionAdmissionRefusal<'_>,
    ) -> Result<nebula_storage_port::store::ExecutionAdmissionRefusalOutcome, StorageError> {
        super::control_turn::record_admission(&self.inner, self.clock.as_ref(), refusal)
    }

    fn backend_kind(&self) -> nebula_storage_port::StorageBackendKind {
        nebula_storage_port::StorageBackendKind::InMemory
    }

    async fn create(
        &self,
        scope: &Scope,
        id: &str,
        workflow_id: &str,
        initial_state: serde_json::Value,
    ) -> Result<(), StorageError> {
        let mut st = self.inner.lock();
        insert_created_row(&mut st, scope, id, workflow_id, &initial_state)?;
        tracing::debug!(
            target: "nebula_storage::inmem",
            execution_id = id,
            workflow_id,
            "execution created"
        );
        Ok(())
    }

    async fn get(&self, scope: &Scope, id: &str) -> Result<Option<ExecutionRecord>, StorageError> {
        let st = self.inner.lock();
        match st.rows.get(id) {
            // Scope mismatch is an existence-preserving miss: never leak
            // another tenant's row.
            Some(row) if &row.scope == scope => Ok(Some(row.record(id))),
            _ => Ok(None),
        }
    }

    async fn commit(&self, batch: TransitionBatch) -> Result<TransitionOutcome, StorageError> {
        commit_locked(&mut self.inner.lock(), &batch)
    }

    async fn acquire_lease(
        &self,
        scope: &Scope,
        id: &str,
        holder: &str,
        ttl: Duration,
    ) -> Result<Option<FencingToken>, StorageError> {
        let ttl = normalized_ttl(ttl);
        let now = self.clock.now();
        let mut st = self.inner.lock();
        let Some(row) = st.rows.get_mut(id) else {
            return Err(StorageError::not_found("execution", id));
        };
        if &row.scope != scope {
            return Err(StorageError::not_found("execution", id));
        }
        let live = matches!(row.lease_expires_at, Some(exp) if exp >= now);
        if live {
            // A live lease blocks acquisition outright — including a
            // second acquire by the *same* holder. Renewal is the
            // dedicated `renew_lease` op (fencing-token gated); a second
            // `acquire_lease` while the lease is live is contention, not
            // a silent renew (zombie-runner closure — two concurrent
            // runners must see exactly one winner).
            return Ok(None);
        }
        // No live lease: acquire it. Every successful acquire bumps the
        // fencing generation, so every previously issued token is dead
        // — including one held by the *same* holder string (a
        // crashed-then-restarted runner reusing its `instance_id` is a
        // zombie w.r.t. its pre-crash token). Generation 0 therefore
        // universally means "no lease ever issued / stale"
        // (zombie-runner closure).
        row.fencing_generation += 1;
        row.lease_holder = Some(holder.to_string());
        row.lease_expires_at = Some(
            chrono::Duration::from_std(ttl)
                .ok()
                .and_then(|ttl| now.checked_add_signed(ttl))
                .unwrap_or(now),
        );
        let token = FencingToken::from_generation(row.fencing_generation);
        tracing::debug!(
            target: "nebula_storage::inmem",
            execution_id = id,
            holder,
            generation = row.fencing_generation,
            "lease acquired"
        );
        Ok(Some(token))
    }

    async fn renew_lease(
        &self,
        scope: &Scope,
        id: &str,
        token: FencingToken,
        ttl: Duration,
    ) -> Result<bool, StorageError> {
        let ttl = normalized_ttl(ttl);
        let now = self.clock.now();
        let mut st = self.inner.lock();
        let Some(row) = st.rows.get_mut(id) else {
            return Ok(false);
        };
        if &row.scope != scope || token.generation() != row.fencing_generation {
            return Ok(false);
        }
        row.lease_expires_at = Some(
            chrono::Duration::from_std(ttl)
                .ok()
                .and_then(|ttl| now.checked_add_signed(ttl))
                .unwrap_or(now),
        );
        Ok(true)
    }

    async fn release_lease(
        &self,
        scope: &Scope,
        id: &str,
        token: FencingToken,
    ) -> Result<bool, StorageError> {
        let mut st = self.inner.lock();
        let Some(row) = st.rows.get_mut(id) else {
            return Ok(false);
        };
        if &row.scope != scope || token.generation() != row.fencing_generation {
            return Ok(false);
        }
        row.lease_holder = None;
        // A deadline in the past keeps when the lease was released. It is a
        // millisecond back, the precision of an acceptance, so that the next
        // owner need not wait.
        row.lease_expires_at = Some(self.clock.now() - chrono::Duration::milliseconds(1));
        Ok(true)
    }

    async fn request_cancel(&self, scope: &Scope, id: &str) -> Result<bool, StorageError> {
        let mut st = self.inner.lock();
        match st.rows.get_mut(id) {
            Some(row) if &row.scope == scope => {
                row.cancel_requested_at
                    .get_or_insert_with(|| MicrosInstant::floor(self.clock.now()));
                Ok(true)
            },
            _ => Ok(false),
        }
    }

    async fn cancel_requested(&self, scope: &Scope, id: &str) -> Result<bool, StorageError> {
        let st = self.inner.lock();
        Ok(st
            .rows
            .get(id)
            .is_some_and(|row| &row.scope == scope && row.cancel_requested_at.is_some()))
    }

    async fn list_due_timers(
        &self,
        due_at: DateTime<Utc>,
        after: Option<&DueTimerCursor>,
        limit: u32,
    ) -> Result<Vec<DueTimer>, StorageError> {
        let due_at = MicrosInstant::floor(due_at);
        let after = after.map(|cursor| (cursor.next_wake_at(), cursor.id()));
        let st = self.inner.lock();
        let mut due: Vec<(MicrosInstant, &String, &Row)> = st
            .rows
            .iter()
            .filter_map(|(id, row)| {
                let wake = row.due_at()?;
                (wake <= due_at && after.is_none_or(|key| (wake, id.as_str()) > key))
                    .then_some((wake, id, row))
            })
            .collect();
        due.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        Ok(due
            .into_iter()
            .take(usize::try_from(limit).unwrap_or(usize::MAX))
            .map(|(next_wake_at, id, row)| DueTimer {
                next_wake_at,
                record: row.record(id),
            })
            .collect())
    }

    async fn list_history(
        &self,
        scope: &Scope,
        query: &ExecutionHistoryQuery,
    ) -> Result<ExecutionHistoryPage, StorageError> {
        let mut rows: Vec<ExecutionSummary> = {
            let st = self.inner.lock();
            st.rows
                .iter()
                .filter(|(_, row)| &row.scope == scope)
                .map(|(id, row)| row.summary(id))
                .filter(|summary| query.admits(summary))
                .collect()
        };
        rows.sort_by(|a, b| b.key().cmp(&a.key()));
        rows.truncate(usize::from(query.fetch_limit()));
        Ok(ExecutionHistoryPage::from_overfetched(rows, query))
    }

    async fn count(&self, scope: &Scope, workflow_id: Option<&str>) -> Result<u64, StorageError> {
        let st = self.inner.lock();
        let n = st
            .rows
            .values()
            .filter(|r| &r.scope == scope && workflow_id.is_none_or(|w| r.workflow_id == w))
            .count();
        Ok(n as u64)
    }
}

#[async_trait::async_trait]
impl ExecutionRetention for InMemoryExecutionStore {
    async fn delete_finished_executions(
        &self,
        retention: Duration,
        limit: u32,
    ) -> Result<u64, StorageError> {
        let now = self.clock.now();
        // A retention past the representable range keeps everything.
        let Some(cutoff) = chrono::Duration::from_std(retention)
            .ok()
            .and_then(|retention| now.checked_sub_signed(retention))
            .map(MicrosInstant::floor)
        else {
            return Ok(0);
        };
        let mut st = self.inner.lock();
        let mut expired: Vec<(MicrosInstant, String, Scope)> = st
            .rows
            .iter()
            .filter(|(_, row)| row.listing.status().is_terminal())
            .filter_map(|(id, row)| {
                let finished = row.listing.finished_at()?;
                (finished < cutoff).then(|| (finished, id.clone(), row.scope.clone()))
            })
            .filter(|(_, id, _)| {
                id.parse::<nebula_core::id::ExecutionId>()
                    .map_or(true, |execution_id| {
                        !super::plan_flavor_catalog::holds_unexpired_rollback(
                            &st.revision_catalog,
                            execution_id,
                            now,
                        )
                    })
            })
            .collect();
        expired.sort_by(|left, right| (left.0, &left.1).cmp(&(right.0, &right.1)));
        expired.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        // Lock order: execution state, then node results, then marks. The
        // companions never take the execution lock, so the whole delete is
        // one critical section, like the SQL backends' cascading `DELETE`.
        let mut companions = self.retention_companions.as_ref().map(|companions| {
            (
                companions.node_results.lock_for_purge(),
                companions.idempotency.marked.lock(),
            )
        });
        for (_, id, scope) in &expired {
            forget_execution_locked(&mut st, id);
            if let Some((node_results, marks)) = companions.as_mut() {
                super::node_result::forget_execution_locked(node_results, scope, id);
                marks.retain(|(workspace_id, org_id, execution_id, _, _)| {
                    !(execution_id == id
                        && *workspace_id == scope.workspace_id
                        && *org_id == scope.org_id)
                });
            }
        }
        drop(companions);
        Ok(u64::try_from(expired.len()).unwrap_or(u64::MAX))
    }
}

/// Remove `id` and everything recorded beneath it in this store, mirroring
/// the SQL backends' `ON DELETE CASCADE` children. Node results and
/// idempotency marks live in their own stores; a sweep reaches them through
/// [`InMemoryExecutionStore::with_retention_companions`].
fn forget_execution_locked(st: &mut State, id: &str) {
    st.rows.remove(id);
    st.next_seq.remove(id);
    st.accepted_turns.remove(id);
    st.materialized_starts.remove(id);
    st.queue.retain(|_, queued| queued.msg.execution_id != id);
    st.dedup.retain(|_, owner| owner != id);
    st.start_keys
        .retain(|_, reservation| reservation.execution_id != id);
    st.resume_tokens.retain(|_, token| token.execution_id != id);
    st.questions
        .retain(|_, question| question.execution_id != id);
    st.iteration_checkpoints
        .retain(|key, _| key.execution_id() != id);
    st.control_observation_receipts.retain(|key, _| key.0 != id);
    st.materialized_bundle_owners.retain(|_, owner| owner != id);
    st.operation_ledger.forget_execution(id);
    if let Ok(execution_id) = id.parse::<nebula_core::id::ExecutionId>() {
        super::plan_flavor_catalog::forget_execution_reference(
            &mut st.revision_catalog,
            execution_id,
        );
    }
}

/// In-memory idempotency guard. Keys are `(workspace_id, org_id,
/// execution_id, node_id, attempt)` so a cross-tenant probe cannot collide
/// with another tenant's dedup entry (the decorator namespaces by scope; we
/// fold scope into the key directly here for the raw-adapter conformance
/// case).
#[derive(Debug, Default, Clone)]
pub struct InMemoryIdempotencyGuard {
    // `Arc` so clones share the mark set — repeated guard handles for the
    // same store observe each other's marks (first-writer-wins is global).
    marked: Arc<Mutex<HashSet<MarkKey>>>,
}

/// `(workspace_id, org_id, execution_id, node_id, attempt)`, the SQL
/// backends' `idempotency_marks` primary key.
type MarkKey = (String, String, String, String, u32);

fn mark_key(scope: &Scope, execution_id: &str, node_id: &str, attempt: u32) -> MarkKey {
    (
        scope.workspace_id.clone(),
        scope.org_id.clone(),
        execution_id.to_owned(),
        node_id.to_owned(),
        attempt,
    )
}

impl InMemoryIdempotencyGuard {
    /// Create an empty guard.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Non-mutating introspection: report whether
    /// `(scope, execution_id, node_id, attempt)` is already marked,
    /// without marking it. Mirrors the key derivation of
    /// [`IdempotencyGuard::check_and_mark`] so callers can assert
    /// dedup state without perturbing it.
    #[must_use]
    pub fn is_marked(
        &self,
        scope: &Scope,
        execution_id: &str,
        node_id: &str,
        attempt: u32,
    ) -> bool {
        self.marked
            .lock()
            .contains(&mark_key(scope, execution_id, node_id, attempt))
    }
}

pub(super) fn commit_locked(
    st: &mut State,
    batch: &TransitionBatch,
) -> Result<TransitionOutcome, StorageError> {
    crate::execution_state::ensure_execution_state_size(batch.new_state())?;
    let id = batch.execution_id().to_string();
    let Some(row) = st.rows.get(&id) else {
        // Unknown id (or invisible cross-tenant): treat as a CAS miss
        // — never Apply.
        return Ok(TransitionOutcome::VersionConflict { actual: 0 });
    };
    let row_scope = row.scope.clone();
    let workflow_id = row.workflow_id.clone();
    let current_version = row.version;
    let current_generation = row.fencing_generation;
    let _ = row;
    // Cross-scope commit: the row is invisible to this tenant. Surface
    // it exactly like the unknown-id path above (`actual: 0`), never
    // an Apply. Echoing the real `row.version` here would be a
    // cross-tenant version oracle — a caller in scope B could probe
    // scope A's row by observing the conflict's `actual` counter. A
    // cross-tenant row must be indistinguishable from a missing one.
    if &row_scope != batch.scope() {
        return Ok(TransitionOutcome::VersionConflict { actual: 0 });
    }
    // Fencing gate: a superseded/older generation is rejected even if
    // the version matches (closes the zombie-runner hole, spec §4.1).
    if batch.fencing().generation() != current_generation {
        tracing::warn!(
            target: "nebula_storage::inmem",
            execution_id = %id,
            caller_generation = batch.fencing().generation(),
            current_generation,
            "commit fenced out: caller token superseded"
        );
        return Ok(TransitionOutcome::FencedOut);
    }
    if current_version != batch.expected_version() {
        return Ok(TransitionOutcome::VersionConflict {
            actual: current_version,
        });
    }
    if batch.contract().is_some() && super::left_behind::is_command_claimed(st, batch) {
        return Ok(TransitionOutcome::FencedOut);
    }
    let new_version = current_version
        .checked_add(1)
        .filter(|value| i64::try_from(*value).is_ok())
        .ok_or_else(|| StorageError::Internal("execution version exhausted".into()))?;
    super::question::check_commit(st, batch)?;
    // CAS + fencing held — apply the fallible contract and reference changes
    // before mutating any aggregate state. The in-memory adapter has no
    // rollback, so either must fail before any durable in-memory write lands.
    // A batch with both is refused by the first.
    if let Some(contract) = batch.contract() {
        super::start_acceptance::replace_contract_locked(st, batch, contract)?;
    }
    if let Some(transition) = batch.reference_transition()
        && let Ok(execution_id) = id.parse::<nebula_core::id::ExecutionId>()
    {
        super::plan_flavor_catalog::apply_reference_transition_locked(
            st,
            execution_id,
            transition,
        )?;
    }

    // CAS + fencing held — apply state, outbox, journal atomically
    // under the single lock.
    let new_state = batch.new_state().clone();
    let outbox: Vec<ControlMsg> = batch.outbox().to_vec();
    let journal_payloads: Vec<serde_json::Value> =
        batch.journal().iter().map(|j| j.payload.clone()).collect();

    let mut seq = st.next_seq.get(&id).copied().unwrap_or(1);
    {
        let row = st.rows.get_mut(&id).ok_or_else(|| {
            StorageError::Internal("execution disappeared during atomic commit".into())
        })?;
        row.version = new_version;
        row.state = new_state;
        row.listing = batch.listing();
        row.updated_at = MicrosInstant::now();
        for payload in journal_payloads {
            row.journal.push((seq, payload));
            seq += 1;
        }
    }
    st.next_seq.insert(id.clone(), seq);
    for msg in outbox {
        st.queue.insert(
            msg.id,
            QueuedMsg {
                msg,
                status: "Pending".to_string(),
                processed_by: None,
                processed_at: None,
                reclaim_count: 0,
                error_message: None,
                claim_generation: 0,
            },
        );
    }
    // Insert resume-token rows atomically in the same lock scope
    // as the state/outbox/journal writes above.  ON CONFLICT DO NOTHING
    // semantics: if a row with the same (execution_id, node_key) already
    // exists, the new row is silently discarded (crash-re-drive safety).
    for token_row in batch.resume_tokens() {
        // Mirror the SQL schema: PRIMARY KEY (token_hash) and
        // UNIQUE (execution_id, node_key) are both first-writer-wins.
        // Check both invariants: skip the insert if the PK hash is already
        // present (idempotent re-park with a different bearer) OR if the
        // (execution_id, node_key) pair is already live (crash re-drive).
        let hash_key = token_row.token_hash.as_bytes().to_vec();
        let hash_already_present = st.resume_tokens.contains_key(&hash_key);
        let node_already_present = st.resume_tokens.values().any(|existing| {
            existing.execution_id == token_row.execution_id
                && existing.node_key == token_row.node_key
        });
        if !hash_already_present && !node_already_present {
            st.resume_tokens.insert(hash_key, token_row.clone());
        }
    }
    super::question::apply_commit(st, batch, &workflow_id);
    tracing::debug!(
        target: "nebula_storage::inmem",
        execution_id = %id,
        new_version,
        "commit applied (state + outbox + journal + resume_tokens + questions + reference_transition)"
    );
    Ok(TransitionOutcome::Applied { new_version })
}

#[async_trait::async_trait]
impl IdempotencyGuard for InMemoryIdempotencyGuard {
    async fn check_and_mark(
        &self,
        scope: &Scope,
        execution_id: &str,
        node_id: &str,
        attempt: u32,
    ) -> Result<bool, StorageError> {
        Ok(self
            .marked
            .lock()
            .insert(mark_key(scope, execution_id, node_id, attempt)))
    }
}
