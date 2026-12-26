//! Threat-model conformance for the scoping decorators (spec §6.1).
//!
//! Each test wires **two** decorators — tenant A and tenant B — over the
//! *same* in-memory mock store, then drives the documented abuse case and
//! asserts the attacker tenant is denied. The mocks are intentionally
//! trivial `Arc<Mutex<HashMap>>` shims: the decorator is the unit under
//! test, not any real adapter. Cross-tenant denial must hold regardless of
//! the backend because the decorator substitutes the bound scope *before*
//! the backend ever sees the call.
//!
//! Abuse cases covered here (decorator-level):
//!
//! 1. Confused deputy / cross-tenant row access ⇒ `Ok(None)` (never the
//!    row, never an existence-leaking error), and a `commit` carrying the
//!    attacker's scope never Applies cross-tenant.
//! 2. Idempotency replay-oracle ⇒ tenant-namespaced keys; A cannot probe
//!    or poison B's dedup entry.
//! 3. Control-queue confused deputy ⇒ a Cancel enqueued by tenant A is
//!    stamped with A's scope, never B's.
//!
//! Worker-global sweeps through a tenant handle are covered too: scope-free
//! claim, reclaim, cleanup, due-timer and active-webhook listings are refused
//! with `ScopeViolation` before they reach storage.
//!
//! Abuse case 4 (credential scope-layer fail-closed + zeroize + pending
//! single-use cross-tenant replay) is covered by the credential
//! scope-layer coverage suite, where the credential layer lives.

use std::assert_matches;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nebula_core::WorkerFlavorRevisionId;
use nebula_storage_port::dto::{
    AcceptResourceEventRequest, AcquireResourceSourceLeaseRequest, ClaimResourceDeliveriesRequest,
    ClaimResourceHandoffsRequest, CompleteResourceDeliveryRequest, ControlCommand, ControlMsg,
    DescribedEffect, EffectOccurrenceKey, EffectOccurrenceRecord, EffectSlotBinding, EffectSlotId,
    EventEnvelope, EventOccurrenceKey, EventOccurrenceNamespace, ExecutionRecord,
    FrozenOutcomeEvidence, HeartbeatResourceDeliveryRequest, HeartbeatResourceHandoffRequest,
    HeartbeatResourceSourceLeaseRequest, KnownOutcome, MaterializedStart, OperationAdvance,
    OperationCommand, OperationLedgerError, OperationRecord, OutcomeEvidenceSource, PrepareOutcome,
    PutResourceSubscriptionRequest, ReleaseResourceDeliveryRequest,
    ReleaseResourceSourceLeaseRequest, ResolveSharedResourceRequest, ResourceCompatibilityVersion,
    ResourceConfigurationIdentity, ResourceConsumerIdentity, ResourceConsumerKind,
    ResourceDeliveryClaimToken, ResourceDeliveryCompletion, ResourceDeliveryId,
    ResourceHandoffClaimRequest, ResourceHandoffClaimToken, ResourceKind, ResourceLeaseGeneration,
    ResourceLeaseHolder, ResourceLeaseTtl, ResourcePageSize, ResourceRow, ResourceSlotIdentity,
    ResourceSourceLeaseToken, ResourceSubscriptionId, ResourceSubscriptionState,
    ResourceSubscriptionVersion, SharedResourceId, SharedResourceIdentity, StartReservation,
    StoredContractBundle, TransitionResourceSubscriptionRequest, TriggerRow,
    WebhookActivationRecord, WorkflowVersionRecord,
};
use nebula_storage_port::dto::{ResumeTokenRow, ResumeTokenWaitKind, TokenHash};
use nebula_storage_port::store::{
    CheckpointStore, ClaimGeneration, ControlQueue, ControlStartAcceptance, ControlStartHandoff,
    ControlTurnCommit, ControlTurnCommitOutcome, ExecutionStore, ExecutionTurnHandoff,
    OperationLedger, OperationLedgerAdjudicator, ReclaimOutcome, ResourceEventFanoutStore,
    ResourceExecutionHandoffStore, ResourceSourceLeaseStore, ResourceStore,
    ResourceSubscriptionStore, SharedResourceStore, StartAcceptanceStore, StartMaterialization,
    StartMaterializationError, TriggerStore, WebhookActivationStore, WorkflowVersionStore,
};
use nebula_storage_port::{
    CheckpointSaved, FencingToken, IterationCheckpoint, IterationCheckpointError,
    IterationCheckpointKey, OperationCallId, Scope, StorageError, TransitionBatch,
    TransitionOutcome,
};
use nebula_tenancy::{
    ScopedCheckpointStore, ScopedControlQueue, ScopedExecutionStore, ScopedExecutionTurnHandoff,
    ScopedOperationLedger, ScopedOperationLedgerAdjudicator, ScopedResourceEventFanoutStore,
    ScopedResourceExecutionHandoffStore, ScopedResourceSourceLeaseStore, ScopedResourceStore,
    ScopedResourceSubscriptionStore, ScopedSharedResourceStore, ScopedStartAcceptanceStore,
    ScopedTriggerStore, ScopedWebhookActivationStore, ScopedWorkflowVersionStore,
};

fn scope_a() -> Scope {
    Scope::new("ws_a", "org_a")
}

fn scope_b() -> Scope {
    Scope::new("ws_b", "org_b")
}

#[derive(Default)]
struct ScopeRecordingCheckpoints {
    observed: Mutex<Vec<Scope>>,
}

impl std::fmt::Debug for ScopeRecordingCheckpoints {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ScopeRecordingCheckpoints")
    }
}

#[async_trait::async_trait]
impl CheckpointStore for ScopeRecordingCheckpoints {
    async fn load_iteration_checkpoint(
        &self,
        key: &IterationCheckpointKey<'_>,
    ) -> Result<Option<IterationCheckpoint>, IterationCheckpointError> {
        self.observed
            .lock()
            .expect("recording lock")
            .push(key.scope().clone());
        Ok(None)
    }

    async fn save_iteration_checkpoint(
        &self,
        key: &IterationCheckpointKey<'_>,
        _checkpoint: &IterationCheckpoint,
        fencing: FencingToken,
    ) -> Result<CheckpointSaved, IterationCheckpointError> {
        assert_eq!(
            fencing,
            FencingToken::from_generation(7),
            "the fence passes through unchanged"
        );
        self.observed
            .lock()
            .expect("recording lock")
            .push(key.scope().clone());
        Ok(CheckpointSaved::Recorded)
    }
}

#[tokio::test]
async fn checkpoint_store_substitutes_the_bound_scope() {
    let inner = Arc::new(ScopeRecordingCheckpoints::default());
    let scoped = ScopedCheckpointStore::new(inner.clone(), scope_a());
    let foreign = scope_b();
    let key = IterationCheckpointKey::new(&foreign, "execution", "node", "a.stateful", "1.0.0")
        .expect("valid key");
    let checkpoint =
        IterationCheckpoint::new(1, b"{}".to_vec(), [0; 32], None, 0, 1).expect("valid checkpoint");

    scoped
        .save_iteration_checkpoint(&key, &checkpoint, FencingToken::from_generation(7))
        .await
        .unwrap();
    scoped.load_iteration_checkpoint(&key).await.unwrap();

    assert_eq!(
        inner.observed.lock().expect("recording lock").as_slice(),
        &[scope_a(), scope_a()]
    );
}

// ── Mock execution store ──────────────────────────────────────────────────
// Keyed by (workspace_id, org_id, id) so it enforces the same tenant
// predicate a real adapter's `WHERE workspace_id = ? AND org_id = ?`
// would. The decorator substitutes the bound scope before the key is
// formed, so an attacker's foreign scope simply produces a different key
// — a clean miss, never a leak.

type ExecKey = (String, String, String);

#[derive(Default)]
struct MockExecStore {
    rows: Mutex<HashMap<ExecKey, ExecutionRecord>>,
    /// Scopes that admission refusals reached the backend with.
    admission_scopes: Mutex<Vec<Scope>>,
    /// Calls of the scope-free timer sweep that reached the backend.
    due_timer_scans: AtomicUsize,
}

fn exec_key(scope: &Scope, id: &str) -> ExecKey {
    (
        scope.workspace_id.clone(),
        scope.org_id.clone(),
        id.to_string(),
    )
}

impl std::fmt::Debug for MockExecStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MockExecStore")
    }
}

#[async_trait::async_trait]
impl ExecutionStore for MockExecStore {
    async fn record_execution_admission_refusal(
        &self,
        refusal: &nebula_storage_port::store::ExecutionAdmissionRefusal<'_>,
    ) -> Result<nebula_storage_port::store::ExecutionAdmissionRefusalOutcome, StorageError> {
        self.admission_scopes
            .lock()
            .expect("recording lock")
            .push(refusal.scope().clone());
        Ok(nebula_storage_port::store::ExecutionAdmissionRefusalOutcome::FencedOut)
    }

    fn backend_kind(&self) -> nebula_storage_port::StorageBackendKind {
        nebula_storage_port::StorageBackendKind::Sqlite
    }

    async fn create(
        &self,
        scope: &Scope,
        id: &str,
        workflow_id: &str,
        initial_state: serde_json::Value,
    ) -> Result<(), StorageError> {
        let rec = ExecutionRecord {
            id: id.to_string(),
            workflow_id: workflow_id.to_string(),
            scope: scope.clone(),
            version: 0,
            status: nebula_storage_port::ExecutionListingStatus::Created,
            state: initial_state,
            lease_holder: None,
            fencing: None,
            created_at: "2026-01-01T00:00:00Z".parse().unwrap(),
            updated_at: "2026-01-01T00:00:00Z".parse().unwrap(),
        };
        self.rows
            .lock()
            .expect("mock lock")
            .insert(exec_key(scope, id), rec);
        Ok(())
    }

    async fn get(&self, scope: &Scope, id: &str) -> Result<Option<ExecutionRecord>, StorageError> {
        Ok(self
            .rows
            .lock()
            .expect("mock lock")
            .get(&exec_key(scope, id))
            .cloned())
    }

    async fn commit(&self, batch: TransitionBatch) -> Result<TransitionOutcome, StorageError> {
        let key = exec_key(batch.scope(), batch.execution_id());
        let mut rows = self.rows.lock().expect("mock lock");
        match rows.get_mut(&key) {
            Some(row) if row.version == batch.expected_version() => {
                row.version += 1;
                row.state = batch.new_state().clone();
                Ok(TransitionOutcome::Applied {
                    new_version: row.version,
                })
            },
            // No row for this (scope,id) — the CAS simply misses. A
            // cross-tenant commit lands here: NEVER Applied.
            _ => Ok(TransitionOutcome::VersionConflict { actual: 0 }),
        }
    }

    async fn acquire_lease(
        &self,
        _scope: &Scope,
        _id: &str,
        _holder: &str,
        _ttl: Duration,
    ) -> Result<Option<FencingToken>, StorageError> {
        Ok(Some(FencingToken::from_generation(0)))
    }

    async fn renew_lease(
        &self,
        _scope: &Scope,
        _id: &str,
        _token: FencingToken,
        _ttl: Duration,
    ) -> Result<bool, StorageError> {
        Ok(true)
    }

    async fn release_lease(
        &self,
        _scope: &Scope,
        _id: &str,
        _token: FencingToken,
    ) -> Result<bool, StorageError> {
        Ok(true)
    }

    async fn request_cancel(&self, _scope: &Scope, _id: &str) -> Result<bool, StorageError> {
        Ok(false)
    }

    async fn cancel_requested(&self, _scope: &Scope, _id: &str) -> Result<bool, StorageError> {
        Ok(false)
    }

    async fn list_due_timers(
        &self,
        _due_at: chrono::DateTime<chrono::Utc>,
        _after: Option<&nebula_storage_port::dto::DueTimerCursor>,
        _limit: u32,
    ) -> Result<Vec<nebula_storage_port::dto::DueTimer>, StorageError> {
        // Like the real sweep, every tenant's row is due.
        self.due_timer_scans.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .rows
            .lock()
            .expect("mock lock")
            .values()
            .map(|record| nebula_storage_port::dto::DueTimer {
                next_wake_at: nebula_storage_port::MicrosInstant::now(),
                record: record.clone(),
            })
            .collect())
    }

    async fn list_history(
        &self,
        _scope: &Scope,
        _query: &nebula_storage_port::ExecutionHistoryQuery,
    ) -> Result<nebula_storage_port::ExecutionHistoryPage, StorageError> {
        Ok(nebula_storage_port::ExecutionHistoryPage::empty())
    }

    async fn count(&self, _scope: &Scope, _workflow_id: Option<&str>) -> Result<u64, StorageError> {
        Ok(0)
    }
}

// ── Mock control queue ────────────────────────────────────────────────────
// Records every enqueued message verbatim so the test can inspect the
// scope the decorator stamped.

#[derive(Default)]
struct MockControlQueue {
    enqueued: Mutex<Vec<ControlMsg>>,
    exact_claims: Mutex<Vec<([u8; 16], u32, WorkerFlavorRevisionId)>>,
    acknowledged: Mutex<Vec<Scope>>,
    /// Scope-free claim and maintenance calls that reached the backend.
    worker_global_calls: AtomicUsize,
}

impl std::fmt::Debug for MockControlQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MockControlQueue")
    }
}

#[async_trait::async_trait]
impl ControlQueue for MockControlQueue {
    async fn enqueue(&self, msg: &ControlMsg) -> Result<(), StorageError> {
        self.enqueued.lock().expect("mock lock").push(msg.clone());
        Ok(())
    }

    async fn claim_pending(
        &self,
        _processor: &[u8; 16],
        _batch_size: u32,
    ) -> Result<Vec<nebula_storage_port::store::ControlClaim>, StorageError> {
        // The mock records enqueues; it never actually claims, so it mints a
        // placeholder generation. Nothing in this suite acknowledges a claim.
        self.worker_global_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .enqueued
            .lock()
            .expect("mock lock")
            .iter()
            .map(|msg| nebula_storage_port::store::ControlClaim {
                token: nebula_storage_port::store::ControlClaimToken::new(
                    msg.id,
                    ClaimGeneration::new(1),
                    msg.scope.clone(),
                ),
                msg: msg.clone(),
            })
            .collect())
    }

    async fn claim_pending_for_flavor(
        &self,
        processor: &[u8; 16],
        batch_size: u32,
        worker_flavor: WorkerFlavorRevisionId,
    ) -> Result<Vec<nebula_storage_port::store::ControlClaim>, StorageError> {
        // This enqueue-only mock has no persisted execution revision references.
        self.worker_global_calls.fetch_add(1, Ordering::SeqCst);
        self.exact_claims
            .lock()
            .unwrap()
            .push((*processor, batch_size, worker_flavor));
        Ok(Vec::new())
    }

    async fn claim_pending_interrupts_for_flavor(
        &self,
        _processor: &[u8; 16],
        _batch_size: u32,
        _worker_flavor: WorkerFlavorRevisionId,
    ) -> Result<Vec<nebula_storage_port::store::ControlClaim>, StorageError> {
        self.worker_global_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Vec::new())
    }

    async fn mark_completed(
        &self,
        claim: &nebula_storage_port::store::ControlClaimToken,
    ) -> Result<(), StorageError> {
        self.acknowledged
            .lock()
            .expect("mock lock")
            .push(claim.scope().clone());
        Ok(())
    }

    async fn mark_failed(
        &self,
        _claim: &nebula_storage_port::store::ControlClaimToken,
        _error: &str,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    async fn release_claim(
        &self,
        _claim: &nebula_storage_port::store::ControlClaimToken,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    async fn reclaim_stuck(
        &self,
        _reclaim_after: Duration,
        _max_reclaim_count: u32,
    ) -> Result<ReclaimOutcome, StorageError> {
        self.worker_global_calls.fetch_add(1, Ordering::SeqCst);
        Ok(ReclaimOutcome::default())
    }

    async fn cleanup(&self, _retention: Duration) -> Result<u64, StorageError> {
        self.worker_global_calls.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }
}

// ── Abuse case 1: confused deputy / cross-tenant row access ───────────────

#[tokio::test]
async fn cross_tenant_get_yields_none_never_the_row() {
    let mock: Arc<MockExecStore> = Arc::new(MockExecStore::default());
    let tenant_a = ScopedExecutionStore::new(mock.clone(), scope_a());
    let tenant_b = ScopedExecutionStore::new(mock.clone(), scope_b());

    // Tenant A creates an execution. The scope arg passed by the caller is
    // irrelevant — the decorator substitutes A's bound scope.
    tenant_a
        .create(&scope_a(), "exe_x", "wf_1", serde_json::json!({}))
        .await
        .expect("A creates");

    // Tenant B asks for the very same id, even forging A's scope in the
    // argument. The decorator substitutes B's bound scope, so the lookup
    // key is B's — a clean miss.
    let forged = tenant_b
        .get(&scope_a(), "exe_x")
        .await
        .expect("B get must not error");
    assert!(
        forged.is_none(),
        "cross-tenant get must yield None — never the row, never a leaking error"
    );

    // Sanity: A still sees its own row through the decorator.
    let own = tenant_a.get(&scope_b(), "exe_x").await.expect("A get");
    assert!(own.is_some(), "owner must still see its own row");
}

#[tokio::test]
async fn cross_tenant_commit_never_applies() {
    let mock: Arc<MockExecStore> = Arc::new(MockExecStore::default());
    let tenant_a = ScopedExecutionStore::new(mock.clone(), scope_a());
    let tenant_b = ScopedExecutionStore::new(mock.clone(), scope_b());

    tenant_a
        .create(&scope_a(), "exe_y", "wf_1", serde_json::json!({}))
        .await
        .expect("A creates");

    // Tenant B builds a batch *explicitly targeting A's scope* and A's
    // execution id — the confused-deputy attack. The decorator rebinds the
    // batch to B's scope before it reaches the store, so the CAS misses.
    let attack = TransitionBatch::new(
        scope_a(),
        "exe_y",
        0,
        FencingToken::from_generation(0),
        serde_json::json!({"s": "hijacked"}),
        nebula_storage_port::ExecutionListing::CREATED,
    );
    let outcome = tenant_b.commit(attack).await.expect("commit returns");
    assert!(
        !matches!(outcome, TransitionOutcome::Applied { .. }),
        "cross-tenant commit must NEVER Apply (got {outcome:?})"
    );

    // A's row is untouched: still version 0, original state.
    let row = tenant_a
        .get(&scope_a(), "exe_y")
        .await
        .expect("A get")
        .expect("A row present");
    assert_eq!(row.version, 0, "victim row must be unmodified");
    assert_eq!(row.state, serde_json::json!({}), "victim state intact");
}

// ── Abuse case 3: control-queue confused deputy ───────────────────────────

#[tokio::test]
async fn tenant_bound_queue_cannot_claim_or_sweep_another_tenants_commands() {
    let mock = Arc::new(MockControlQueue::default());
    let tenant_a = ScopedControlQueue::new(mock.clone(), scope_a());
    let tenant_b = ScopedControlQueue::new(mock.clone(), scope_b());
    tenant_b
        .enqueue(&ControlMsg {
            id: [9u8; 16],
            execution_id: "exe_b_private".into(),
            command: ControlCommand::Cancel,
            scope: scope_b(),
            w3c_traceparent: None,
            reclaim_count: 0,
            resume_target: None,
        })
        .await
        .expect("B enqueues its own command");

    let flavor = WorkerFlavorRevisionId::from_bytes([91; 32]);
    let refused = |result: Result<usize, StorageError>| {
        assert_matches!(
            result,
            Err(StorageError::ScopeViolation {
                entity: "control_queue"
            })
        );
    };
    refused(tenant_a.claim_pending(&[7; 16], 16).await.map(|c| c.len()));
    refused(
        tenant_a
            .claim_pending_for_flavor(&[7; 16], 16, flavor)
            .await
            .map(|c| c.len()),
    );
    refused(
        tenant_a
            .claim_pending_interrupts_for_flavor(&[7; 16], 16, flavor)
            .await
            .map(|c| c.len()),
    );
    refused(
        tenant_a
            .reclaim_stuck(Duration::ZERO, 3)
            .await
            .map(|o| o.reclaimed as usize),
    );
    refused(tenant_a.cleanup(Duration::ZERO).await.map(|n| n as usize));
    // The own tenant's handle is refused the same way: these are worker-global.
    refused(tenant_b.claim_pending(&[7; 16], 16).await.map(|c| c.len()));

    assert_eq!(
        mock.worker_global_calls.load(Ordering::SeqCst),
        0,
        "no scope-free claim or sweep may reach storage through a tenant-bound handle"
    );
    assert!(mock.exact_claims.lock().unwrap().is_empty());

    // The raw queue the worker holds still claims, exact flavor included.
    let claims = mock.claim_pending(&[7; 16], 16).await.expect("raw claim");
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].msg.scope, scope_b());
    mock.claim_pending_for_flavor(&[7; 16], 3, flavor)
        .await
        .expect("raw flavor claim");
    assert_eq!(
        *mock.exact_claims.lock().unwrap(),
        vec![([7; 16], 3, flavor)]
    );
}

#[tokio::test]
async fn tenant_bound_execution_store_cannot_list_another_tenants_due_timers() {
    let mock = Arc::new(MockExecStore::default());
    let tenant_a = ScopedExecutionStore::new(mock.clone(), scope_a());
    let tenant_b = ScopedExecutionStore::new(mock.clone(), scope_b());
    tenant_b
        .create(
            &scope_b(),
            "exe_b_waiting",
            "wf_b",
            serde_json::json!({"secret": 1}),
        )
        .await
        .expect("B creates");

    assert_matches!(
        tenant_a
            .list_due_timers(chrono::Utc::now(), None, 100)
            .await,
        Err(StorageError::ScopeViolation {
            entity: "execution"
        })
    );
    assert_eq!(
        mock.due_timer_scans.load(Ordering::SeqCst),
        0,
        "the cross-tenant sweep must not reach storage through a tenant-bound handle"
    );

    // The raw store the timer scanner holds does return B's row.
    let due = mock
        .list_due_timers(chrono::Utc::now(), None, 100)
        .await
        .expect("raw sweep");
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].record.scope, scope_b());
}

#[tokio::test]
async fn cross_tenant_control_enqueue_is_stamped_with_bound_scope() {
    let mock: Arc<MockControlQueue> = Arc::new(MockControlQueue::default());
    let tenant_a = ScopedControlQueue::new(mock.clone(), scope_a());

    // Tenant A tries to enqueue a Cancel carrying tenant B's scope and B's
    // execution id — a confused-deputy attempt to cancel B's run.
    let attack = ControlMsg {
        id: [7u8; 16],
        execution_id: "exe_b_victim".into(),
        command: ControlCommand::Cancel,
        scope: scope_b(), // forged target tenant
        w3c_traceparent: None,
        reclaim_count: 0,
        resume_target: None,
    };
    tenant_a.enqueue(&attack).await.expect("A enqueue");

    // The decorator overwrote the scope with A's bound scope before the
    // queue saw it — the Cancel can never be dispatched against B.
    {
        let enqueued = mock.enqueued.lock().expect("mock lock");
        assert_eq!(enqueued.len(), 1);
        assert_eq!(
            enqueued[0].scope,
            scope_a(),
            "enqueued control message must carry the enqueuer's bound scope, never the forged target"
        );
        assert_ne!(
            enqueued[0].scope,
            scope_b(),
            "a low-privilege tenant must not enqueue a Cancel for another tenant"
        );
    }

    let forged = nebula_storage_port::store::ControlClaimToken::new(
        [8; 16],
        ClaimGeneration::new(1),
        scope_b(),
    );
    assert_matches!(
        tenant_a.mark_completed(&forged).await,
        Err(StorageError::NotFound {
            entity: "control_queue",
            ..
        })
    );
    assert!(mock.acknowledged.lock().expect("mock lock").is_empty());
}

/// Counts the scope-free listing; every other method is unused here.
#[derive(Debug, Default)]
struct ListingWebhookStore {
    listed: AtomicUsize,
}

#[async_trait::async_trait]
impl WebhookActivationStore for ListingWebhookStore {
    async fn upsert(
        &self,
        _scope: &Scope,
        _record: WebhookActivationRecord,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    async fn resolve(
        &self,
        _scope: &Scope,
        _slug: &str,
    ) -> Result<Option<WebhookActivationRecord>, StorageError> {
        Ok(None)
    }

    async fn deactivate(&self, _scope: &Scope, _trigger_id: &str) -> Result<(), StorageError> {
        Ok(())
    }

    async fn resolve_by_token(
        &self,
        _token_hash: &[u8; 32],
    ) -> Result<Option<WebhookActivationRecord>, StorageError> {
        Ok(None)
    }

    async fn list_all_active(&self) -> Result<Vec<WebhookActivationRecord>, StorageError> {
        self.listed.fetch_add(1, Ordering::SeqCst);
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn tenant_bound_webhook_store_cannot_list_every_tenants_activations() {
    let mock = Arc::new(ListingWebhookStore::default());
    let tenant_a = ScopedWebhookActivationStore::new(mock.clone(), scope_a());
    assert_matches!(
        tenant_a.list_all_active().await,
        Err(StorageError::ScopeViolation {
            entity: "webhook_activation"
        })
    );
    assert_eq!(mock.listed.load(Ordering::SeqCst), 0);
}

// ── Abuse case 5: ResourceStore / TriggerStore BOLA/IDOR ──────────────────
// `ResourceStore`/`TriggerStore` take a caller-supplied `&Scope` exactly
// like `ExecutionStore`. The real adapters partition `resources` /
// `triggers` solely by that argument's `(org_id, workspace_id)` and
// never read `row.workspace_id` for the key — so the mocks below key the
// same way. Without a `Scoped*` wrapper a non-HTTP consumer could pass an
// arbitrary scope: cross-tenant read on `get`/`list`, cross-tenant write
// on `create`/`update`/`soft_delete`. The decorator substitutes the bound
// scope before the key is formed, so the attack is a clean miss.

type IdentKey = (String, String, String);

fn ident_key(scope: &Scope, id: &str) -> IdentKey {
    (
        scope.workspace_id.clone(),
        scope.org_id.clone(),
        id.to_string(),
    )
}

#[derive(Default)]
struct MockResourceStore {
    rows: Mutex<HashMap<IdentKey, ResourceRow>>,
}

impl std::fmt::Debug for MockResourceStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MockResourceStore")
    }
}

fn resource_row(id: &str, workspace_id: &str) -> ResourceRow {
    ResourceRow {
        id: id.to_string(),
        workspace_id: workspace_id.to_string(),
        slug: format!("slug-{id}"),
        display_name: id.to_string(),
        kind: "http".into(),
        config: serde_json::json!({}),
        credential_bindings: std::collections::BTreeMap::new(),
        topology: None,
        resilience_override: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        created_by: "usr_x".into(),
        version: 0,
        deleted_at: None,
    }
}

#[async_trait::async_trait]
impl ResourceStore for MockResourceStore {
    async fn create(&self, scope: &Scope, row: ResourceRow) -> Result<(), StorageError> {
        // Partition by the `scope` arg only — exactly like the real
        // adapters' `WHERE workspace_id = ? AND org_id = ?`.
        self.rows
            .lock()
            .expect("mock lock")
            .insert(ident_key(scope, &row.id), row);
        Ok(())
    }

    async fn get(&self, scope: &Scope, id: &str) -> Result<Option<ResourceRow>, StorageError> {
        Ok(self
            .rows
            .lock()
            .expect("mock lock")
            .get(&ident_key(scope, id))
            .cloned())
    }

    async fn list(&self, scope: &Scope) -> Result<Vec<ResourceRow>, StorageError> {
        Ok(self
            .rows
            .lock()
            .expect("mock lock")
            .iter()
            .filter(|((ws, org, _), _)| *ws == scope.workspace_id && *org == scope.org_id)
            .map(|(_, r)| r.clone())
            .collect())
    }

    async fn update(
        &self,
        scope: &Scope,
        row: ResourceRow,
        _expected_version: u64,
    ) -> Result<(), StorageError> {
        let mut rows = self.rows.lock().expect("mock lock");
        match rows.get_mut(&ident_key(scope, &row.id)) {
            Some(slot) => {
                *slot = row;
                Ok(())
            },
            // No row for this (scope,id): a cross-tenant update misses.
            None => Err(StorageError::not_found("resource", row.id)),
        }
    }

    async fn soft_delete(&self, scope: &Scope, id: &str) -> Result<(), StorageError> {
        if self
            .rows
            .lock()
            .expect("mock lock")
            .remove(&ident_key(scope, id))
            .is_some()
        {
            Ok(())
        } else {
            Err(StorageError::not_found("resource", id))
        }
    }
}

#[derive(Default)]
struct MockTriggerStore {
    rows: Mutex<HashMap<IdentKey, TriggerRow>>,
}

impl std::fmt::Debug for MockTriggerStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MockTriggerStore")
    }
}

fn trigger_row(id: &str, workspace_id: &str) -> TriggerRow {
    TriggerRow {
        id: id.to_string(),
        workspace_id: workspace_id.to_string(),
        workflow_id: "wf_1".into(),
        slug: format!("slug-{id}"),
        display_name: id.to_string(),
        kind: "manual".into(),
        config: serde_json::json!({}),
        state: "active".into(),
        run_as: None,
        webhook_path: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        created_by: "usr_x".into(),
        version: 0,
        deleted_at: None,
    }
}

#[async_trait::async_trait]
impl TriggerStore for MockTriggerStore {
    async fn create(&self, scope: &Scope, row: TriggerRow) -> Result<(), StorageError> {
        self.rows
            .lock()
            .expect("mock lock")
            .insert(ident_key(scope, &row.id), row);
        Ok(())
    }

    async fn get(&self, scope: &Scope, id: &str) -> Result<Option<TriggerRow>, StorageError> {
        Ok(self
            .rows
            .lock()
            .expect("mock lock")
            .get(&ident_key(scope, id))
            .cloned())
    }

    async fn list(&self, scope: &Scope) -> Result<Vec<TriggerRow>, StorageError> {
        Ok(self
            .rows
            .lock()
            .expect("mock lock")
            .iter()
            .filter(|((ws, org, _), _)| *ws == scope.workspace_id && *org == scope.org_id)
            .map(|(_, t)| t.clone())
            .collect())
    }

    async fn update(
        &self,
        scope: &Scope,
        row: TriggerRow,
        _expected_version: u64,
    ) -> Result<(), StorageError> {
        let mut rows = self.rows.lock().expect("mock lock");
        match rows.get_mut(&ident_key(scope, &row.id)) {
            Some(slot) => {
                *slot = row;
                Ok(())
            },
            None => Err(StorageError::not_found("trigger", row.id)),
        }
    }

    async fn soft_delete(&self, scope: &Scope, id: &str) -> Result<(), StorageError> {
        if self
            .rows
            .lock()
            .expect("mock lock")
            .remove(&ident_key(scope, id))
            .is_some()
        {
            Ok(())
        } else {
            Err(StorageError::not_found("trigger", id))
        }
    }
}

#[tokio::test]
async fn cross_tenant_resource_get_and_list_yield_nothing() {
    let mock: Arc<MockResourceStore> = Arc::new(MockResourceStore::default());
    let tenant_a = ScopedResourceStore::new(mock.clone(), scope_a());
    let tenant_b = ScopedResourceStore::new(mock.clone(), scope_b());

    // A creates a resource. The scope arg is irrelevant — substituted.
    tenant_a
        .create(&scope_a(), resource_row("res_x", "ws_a"))
        .await
        .expect("A creates");

    // B forges A's scope on get + list: must see nothing (no row, no leak).
    let forged = tenant_b
        .get(&scope_a(), "res_x")
        .await
        .expect("B get must not error");
    assert!(
        forged.is_none(),
        "cross-tenant resource get must yield None — BOLA/IDOR closed"
    );
    let listed = tenant_b.list(&scope_a()).await.expect("B list");
    assert!(
        listed.is_empty(),
        "cross-tenant resource list must not enumerate another tenant's rows"
    );

    // Owner still sees its own row through the decorator.
    let own = tenant_a.get(&scope_b(), "res_x").await.expect("A get");
    assert!(own.is_some(), "owner must still see its own resource");
}

#[tokio::test]
async fn cross_tenant_resource_create_is_partitioned_and_owner_rebound() {
    let mock: Arc<MockResourceStore> = Arc::new(MockResourceStore::default());
    let tenant_b = ScopedResourceStore::new(mock.clone(), scope_b());

    // B creates a resource but stamps the row's denormalized owner with
    // tenant A's workspace id — a confused-deputy attempt to plant a row
    // that *claims* to belong to A.
    tenant_b
        .create(&scope_a(), resource_row("res_y", "ws_a"))
        .await
        .expect("B creates");

    // It landed ONLY in B's partition (the substituted bound scope), and
    // its denormalized `workspace_id` was rebound to B's — the persisted
    // owner can never disagree with the partition it lives in.
    let in_a = mock
        .rows
        .lock()
        .expect("mock lock")
        .get(&ident_key(&scope_a(), "res_y"))
        .cloned();
    assert!(
        in_a.is_none(),
        "a forged-owner create must NOT land in the victim tenant's partition"
    );
    let in_b = mock
        .rows
        .lock()
        .expect("mock lock")
        .get(&ident_key(&scope_b(), "res_y"))
        .cloned()
        .expect("row present in attacker's own partition");
    assert_eq!(
        in_b.workspace_id,
        scope_b().workspace_id,
        "denormalized workspace_id must be rebound to the bound tenant, never the forged owner"
    );
}

#[tokio::test]
async fn cross_tenant_resource_update_and_delete_miss() {
    let mock: Arc<MockResourceStore> = Arc::new(MockResourceStore::default());
    let tenant_a = ScopedResourceStore::new(mock.clone(), scope_a());
    let tenant_b = ScopedResourceStore::new(mock.clone(), scope_b());

    tenant_a
        .create(&scope_a(), resource_row("res_z", "ws_a"))
        .await
        .expect("A creates");

    // B tries to mutate / delete A's resource by id, forging A's scope.
    let mut hijack = resource_row("res_z", "ws_a");
    hijack.display_name = "hijacked".into();
    let upd = tenant_b.update(&scope_a(), hijack, 0).await;
    assert!(
        upd.is_err(),
        "cross-tenant resource update must miss (NotFound), not mutate the victim"
    );
    let del = tenant_b.soft_delete(&scope_a(), "res_z").await;
    assert!(
        del.is_err(),
        "cross-tenant resource soft_delete must miss, not delete the victim"
    );

    // A's row is intact and unmodified.
    let row = tenant_a
        .get(&scope_a(), "res_z")
        .await
        .expect("A get")
        .expect("A row present");
    assert_eq!(
        row.display_name, "res_z",
        "victim resource must be untouched"
    );

    // In-tenant update carrying a FORGED denormalized workspace_id must be
    // rebound to the bound tenant before it is persisted — proving
    // `ScopedResourceStore::update` calls `rebind`, not just `create`. (If
    // `update` ever drops `rebind`, a row could claim tenant B while
    // living in tenant A's partition.)
    let mut forged = resource_row("res_z", "ws_FORGED");
    forged.display_name = "renamed-in-tenant".into();
    tenant_a
        .update(&scope_a(), forged, 0)
        .await
        .expect("A in-tenant update succeeds");
    let persisted = mock
        .rows
        .lock()
        .expect("mock lock")
        .get(&ident_key(&scope_a(), "res_z"))
        .cloned()
        .expect("row present in A's own partition after update");
    assert_eq!(
        persisted.workspace_id,
        scope_a().workspace_id,
        "update must rebind the denormalized workspace_id to the bound \
         tenant, not persist the forged value"
    );
    assert_eq!(
        persisted.display_name, "renamed-in-tenant",
        "the in-tenant update payload must otherwise be applied"
    );
}

/// Remembers whose workflow versions it was asked for, and has none.
#[derive(Debug, Default)]
struct AskedVersions(Mutex<Vec<Scope>>);

impl AskedVersions {
    fn asked(&self, scope: &Scope) {
        self.0.lock().expect("mock lock").push(scope.clone());
    }
}

#[async_trait::async_trait]
impl WorkflowVersionStore for AskedVersions {
    async fn create(
        &self,
        scope: &Scope,
        _version: WorkflowVersionRecord,
    ) -> Result<(), StorageError> {
        self.asked(scope);
        Ok(())
    }

    async fn get(
        &self,
        scope: &Scope,
        _workflow_id: &str,
        _number: u32,
    ) -> Result<Option<WorkflowVersionRecord>, StorageError> {
        self.asked(scope);
        Ok(None)
    }

    async fn get_published(
        &self,
        scope: &Scope,
        _workflow_id: &str,
    ) -> Result<Option<WorkflowVersionRecord>, StorageError> {
        self.asked(scope);
        Ok(None)
    }

    async fn get_latest(
        &self,
        scope: &Scope,
        _workflow_id: &str,
    ) -> Result<Option<WorkflowVersionRecord>, StorageError> {
        self.asked(scope);
        Ok(None)
    }

    async fn list(
        &self,
        scope: &Scope,
        _workflow_id: &str,
    ) -> Result<Vec<WorkflowVersionRecord>, StorageError> {
        self.asked(scope);
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn workflow_version_store_substitutes_the_bound_scope() {
    let store = Arc::new(AskedVersions::default());
    let tenant_b = ScopedWorkflowVersionStore::new(store.clone(), scope_b());
    let version = WorkflowVersionRecord {
        activation: None,
        workflow_id: "wf_x".to_owned(),
        number: 1,
        published: false,
        pinned: false,
        definition: serde_json::Value::Null,
    };
    let victim = scope_a();
    tenant_b.create(&victim, version).await.expect("create");
    tenant_b.get(&victim, "wf_x", 1).await.expect("get");
    tenant_b
        .get_published(&victim, "wf_x")
        .await
        .expect("get_published");
    tenant_b
        .get_latest(&victim, "wf_x")
        .await
        .expect("get_latest");
    tenant_b.list(&victim, "wf_x").await.expect("list");
    let asked = store.0.lock().expect("mock lock");
    assert_eq!(*asked, vec![scope_b(); 5]);
}

#[tokio::test]
async fn cross_tenant_trigger_is_fully_isolated() {
    let mock: Arc<MockTriggerStore> = Arc::new(MockTriggerStore::default());
    let tenant_a = ScopedTriggerStore::new(mock.clone(), scope_a());
    let tenant_b = ScopedTriggerStore::new(mock.clone(), scope_b());

    tenant_a
        .create(&scope_a(), trigger_row("trg_x", "ws_a"))
        .await
        .expect("A creates");

    // Read isolation.
    assert!(
        tenant_b
            .get(&scope_a(), "trg_x")
            .await
            .expect("B get")
            .is_none(),
        "cross-tenant trigger get must yield None"
    );
    assert!(
        tenant_b.list(&scope_a()).await.expect("B list").is_empty(),
        "cross-tenant trigger list must not enumerate the victim's rows"
    );

    // Write isolation: forged-owner create is partitioned + rebound.
    tenant_b
        .create(&scope_a(), trigger_row("trg_y", "ws_a"))
        .await
        .expect("B creates");
    assert!(
        mock.rows
            .lock()
            .expect("mock lock")
            .get(&ident_key(&scope_a(), "trg_y"))
            .is_none(),
        "forged-owner trigger create must not land in the victim partition"
    );
    let in_b = mock
        .rows
        .lock()
        .expect("mock lock")
        .get(&ident_key(&scope_b(), "trg_y"))
        .cloned()
        .expect("trigger present in attacker's own partition");
    assert_eq!(
        in_b.workspace_id,
        scope_b().workspace_id,
        "trigger denormalized workspace_id must be rebound to the bound tenant"
    );

    // Mutate/delete miss across tenants.
    assert!(
        tenant_b
            .update(&scope_a(), trigger_row("trg_x", "ws_a"), 0)
            .await
            .is_err(),
        "cross-tenant trigger update must miss"
    );
    assert!(
        tenant_b.soft_delete(&scope_a(), "trg_x").await.is_err(),
        "cross-tenant trigger soft_delete must miss"
    );

    // In-tenant update with a FORGED denormalized workspace_id must be
    // rebound to the bound tenant — proving `ScopedTriggerStore::update`
    // calls `rebind`, not just `create` (trg_x is still A's, untouched by
    // the cross-tenant update above).
    let mut forged = trigger_row("trg_x", "ws_FORGED");
    forged.display_name = "renamed-in-tenant".into();
    tenant_a
        .update(&scope_a(), forged, 0)
        .await
        .expect("A in-tenant trigger update succeeds");
    let persisted = mock
        .rows
        .lock()
        .expect("mock lock")
        .get(&ident_key(&scope_a(), "trg_x"))
        .cloned()
        .expect("trigger present in A's own partition after update");
    assert_eq!(
        persisted.workspace_id,
        scope_a().workspace_id,
        "trigger update must rebind the denormalized workspace_id to the \
         bound tenant, not persist the forged value"
    );
    assert_eq!(
        persisted.display_name, "renamed-in-tenant",
        "the in-tenant trigger update payload must otherwise be applied"
    );
}

// ── Abuse case 6: rebind must carry resume_tokens (W-S3a silent-drop guard) ──
//
// `ScopedExecutionStore::rebind` rebuilds the `TransitionBatch` with the
// bound scope. A missing `.resume_tokens(...)` call in `rebind` silently
// drops every minted resume token before commit — the production park path
// would emit `Waiting` state with no associated token, making resume
// impossible. This test is the static regression guard for that silent-drop
// class (W-S3a lesson).
//
// The mock store below captures the raw `resume_tokens` slice from the
// committed batch so the test can inspect what actually reached the backend.

#[derive(Default)]
struct TokenCapturingExecStore {
    /// `resume_token` rows from the most recent `commit` call.
    committed_tokens: Mutex<Vec<ResumeTokenRow>>,
    /// `version` counter for the single test execution.
    version: Mutex<u64>,
}

impl std::fmt::Debug for TokenCapturingExecStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenCapturingExecStore")
    }
}

#[async_trait::async_trait]
impl ExecutionStore for TokenCapturingExecStore {
    async fn record_execution_admission_refusal(
        &self,
        _: &nebula_storage_port::store::ExecutionAdmissionRefusal<'_>,
    ) -> Result<nebula_storage_port::store::ExecutionAdmissionRefusalOutcome, StorageError> {
        Ok(nebula_storage_port::store::ExecutionAdmissionRefusalOutcome::FencedOut)
    }

    fn backend_kind(&self) -> nebula_storage_port::StorageBackendKind {
        nebula_storage_port::StorageBackendKind::InMemory
    }

    async fn create(
        &self,
        _scope: &Scope,
        _id: &str,
        _workflow_id: &str,
        _initial_state: serde_json::Value,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    async fn get(
        &self,
        _scope: &Scope,
        _id: &str,
    ) -> Result<Option<ExecutionRecord>, StorageError> {
        Ok(None)
    }

    async fn commit(&self, batch: TransitionBatch) -> Result<TransitionOutcome, StorageError> {
        // Record the resume-token rows exactly as the decorator passed them.
        *self.committed_tokens.lock().expect("mock lock") = batch.resume_tokens().to_vec();
        let mut v = self.version.lock().expect("mock lock");
        *v += 1;
        Ok(TransitionOutcome::Applied { new_version: *v })
    }

    async fn acquire_lease(
        &self,
        _scope: &Scope,
        _id: &str,
        _holder: &str,
        _ttl: Duration,
    ) -> Result<Option<FencingToken>, StorageError> {
        Ok(Some(FencingToken::from_generation(1)))
    }

    async fn renew_lease(
        &self,
        _scope: &Scope,
        _id: &str,
        _token: FencingToken,
        _ttl: Duration,
    ) -> Result<bool, StorageError> {
        Ok(true)
    }

    async fn release_lease(
        &self,
        _scope: &Scope,
        _id: &str,
        _token: FencingToken,
    ) -> Result<bool, StorageError> {
        Ok(true)
    }

    async fn request_cancel(&self, _scope: &Scope, _id: &str) -> Result<bool, StorageError> {
        Ok(false)
    }

    async fn cancel_requested(&self, _scope: &Scope, _id: &str) -> Result<bool, StorageError> {
        Ok(false)
    }

    async fn list_due_timers(
        &self,
        _due_at: chrono::DateTime<chrono::Utc>,
        _after: Option<&nebula_storage_port::dto::DueTimerCursor>,
        _limit: u32,
    ) -> Result<Vec<nebula_storage_port::dto::DueTimer>, StorageError> {
        Ok(vec![])
    }

    async fn list_history(
        &self,
        _scope: &Scope,
        _query: &nebula_storage_port::ExecutionHistoryQuery,
    ) -> Result<nebula_storage_port::ExecutionHistoryPage, StorageError> {
        Ok(nebula_storage_port::ExecutionHistoryPage::empty())
    }

    async fn count(&self, _scope: &Scope, _workflow_id: Option<&str>) -> Result<u64, StorageError> {
        Ok(0)
    }
}

/// `ScopedExecutionStore::rebind` must forward `resume_tokens` from the
/// caller's batch to the inner store.  Before the fix, `rebind` rebuilt the
/// `TransitionBatch` without the `resume_tokens` field — the minted token
/// was silently dropped and the execution was left permanently parked with
/// no consumable token (W-S3a silent-drop class).
///
/// **Red → green proof:** remove the `.resume_tokens(resume_tokens)` line
/// from `ScopedExecutionStore::rebind` in
/// `crates/tenancy/src/decorator/execution.rs` — this test fails with
/// `committed_tokens.is_empty()`.  Re-add it — the test passes.
#[tokio::test]
async fn scoped_execution_store_rebind_carries_resume_tokens() {
    let mock = Arc::new(TokenCapturingExecStore::default());
    let scoped = ScopedExecutionStore::new(mock.clone(), scope_a());

    let token_hash = TokenHash::try_from_bytes(vec![0xABu8; 32])
        .expect("32 identical bytes must be a valid hash");
    let token_row = ResumeTokenRow::new(
        token_hash.clone(),
        // Deliberately build with scope_b to prove rebind re-scopes to scope_a.
        scope_b(),
        "exe-rebind-test".to_owned(),
        "node-park".to_owned(),
        ResumeTokenWaitKind::Webhook,
        "cb-rebind".to_owned(),
        "2026-06-21T00:00:00Z".to_owned(),
        None,
    );

    let batch = TransitionBatch::new(
        scope_b(), // caller's scope — ignored by decorator
        "exe-rebind-test",
        0,
        FencingToken::from_generation(1),
        serde_json::json!({"s": "waiting"}),
        nebula_storage_port::ExecutionListing::CREATED,
    )
    .with_resume_tokens(vec![token_row]);

    let outcome = scoped.commit(batch).await.expect("commit must not error");
    assert!(
        matches!(outcome, TransitionOutcome::Applied { .. }),
        "decorated commit must apply; got {outcome:?}"
    );

    let committed_tokens = mock.committed_tokens.lock().expect("mock lock").clone();

    // Primary assertion: the token was NOT silently dropped by rebind.
    assert_eq!(
        committed_tokens.len(),
        1,
        "rebind must carry resume_tokens to the inner store; \
         got {} tokens (W-S3a silent-drop regression)",
        committed_tokens.len()
    );

    // Secondary: rebind re-scoped the token row to the decorator's bound
    // scope (scope_a), not the original scope_b the caller supplied.
    assert_eq!(
        committed_tokens[0].scope,
        scope_a(),
        "rebind must re-scope token rows to the bound tenant, not the caller-supplied scope"
    );
    assert_eq!(
        committed_tokens[0].token_hash, token_hash,
        "rebind must not alter the token hash"
    );
}

#[derive(Default)]
struct ScopeRecordingLedger {
    observed: Mutex<Vec<Scope>>,
    /// The observation flag and concurrency list of every prepare.
    prepared: Mutex<Vec<(bool, Option<Vec<nebula_storage_port::dto::PositionRange>>)>>,
    /// The described effect of every prepare.
    effects: Mutex<Vec<Option<DescribedEffect>>>,
}

impl std::fmt::Debug for ScopeRecordingLedger {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ScopeRecordingLedger")
    }
}

#[async_trait::async_trait]
impl OperationLedger for ScopeRecordingLedger {
    async fn read_occurrence(
        &self,
        key: &EffectOccurrenceKey<'_>,
    ) -> Result<Option<OperationRecord>, OperationLedgerError> {
        self.observed
            .lock()
            .expect("recording lock")
            .push(key.scope().clone());
        Ok(None)
    }

    async fn read_occurrences(
        &self,
        scope: &Scope,
        _execution_id: &str,
        _node_key: &str,
    ) -> Result<Vec<EffectOccurrenceRecord>, OperationLedgerError> {
        self.observed
            .lock()
            .expect("recording lock")
            .push(scope.clone());
        Ok(Vec::new())
    }

    async fn prepare(
        &self,
        binding: &EffectSlotBinding<'_>,
        _fencing: FencingToken,
    ) -> Result<PrepareOutcome, OperationLedgerError> {
        self.observed
            .lock()
            .expect("recording lock")
            .push(binding.scope.clone());
        self.prepared.lock().expect("recording lock").push((
            binding.observation,
            binding.concurrent_with.map(<[_]>::to_vec),
        ));
        self.effects
            .lock()
            .expect("recording lock")
            .push(binding.effect.cloned());
        Err(OperationLedgerError::Unavailable)
    }

    async fn read_exact(
        &self,
        scope: &Scope,
        _slot_id: EffectSlotId,
    ) -> Result<OperationRecord, OperationLedgerError> {
        self.observed
            .lock()
            .expect("recording lock")
            .push(scope.clone());
        Err(OperationLedgerError::Unavailable)
    }

    async fn read_effect(
        &self,
        scope: &Scope,
        _slot_id: EffectSlotId,
    ) -> Result<Option<DescribedEffect>, OperationLedgerError> {
        self.observed
            .lock()
            .expect("recording lock")
            .push(scope.clone());
        Ok(None)
    }

    async fn advance(
        &self,
        scope: &Scope,
        _slot_id: EffectSlotId,
        _fencing: FencingToken,
        _command: &OperationCommand,
    ) -> Result<OperationAdvance, OperationLedgerError> {
        self.observed
            .lock()
            .expect("recording lock")
            .push(scope.clone());
        Err(OperationLedgerError::Unavailable)
    }
}

#[async_trait::async_trait]
impl OperationLedgerAdjudicator for ScopeRecordingLedger {
    async fn adjudicate(
        &self,
        scope: &Scope,
        _slot_id: EffectSlotId,
        _outcome: &FrozenOutcomeEvidence,
        _evidence: &str,
    ) -> Result<(), OperationLedgerError> {
        self.observed
            .lock()
            .expect("recording lock")
            .push(scope.clone());
        Err(OperationLedgerError::Unavailable)
    }
}

#[tokio::test]
async fn operation_ledger_substitutes_the_bound_scope() {
    let inner = Arc::new(ScopeRecordingLedger::default());
    let scoped = ScopedOperationLedger::new(inner.clone(), scope_a());
    let foreign_scope = scope_b();
    let foreign = EffectOccurrenceKey::new(&foreign_scope, "execution", "node", "effect");

    assert!(scoped.read_occurrence(&foreign).await.unwrap().is_none());
    assert!(
        scoped
            .read_occurrences(&foreign_scope, "execution", "node")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        scoped
            .read_effect(&foreign_scope, EffectSlotId::from_storage_bytes([7; 16]))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        inner.observed.lock().expect("recording lock").as_slice(),
        &[scope_a(), scope_a(), scope_a()]
    );
}

#[tokio::test]
async fn operation_ledger_prepare_forwards_the_binding_under_the_bound_scope() {
    use nebula_storage_port::dto::{
        AttemptGeneration, DestinationCapability, EffectDescription, EffectPlace, PositionRange,
        PreparedEffectContract, PreparedEffectPolicy, RequestFingerprint, SealedRequest,
    };
    let inner = Arc::new(ScopeRecordingLedger::default());
    let scoped = ScopedOperationLedger::new(inner.clone(), scope_a());
    let contract = PreparedEffectContract::new(
        RequestFingerprint::new(1, [7; 32]),
        PreparedEffectPolicy::builder(DestinationCapability::StableKey)
            .maximum_invocations(1)
            .maximum_queries(0)
            .recovery_window(Duration::from_mins(1))
            .stable_key_window(Duration::from_mins(1))
            .build()
            .expect("policy"),
    )
    .expect("contract");
    let foreign_scope = scope_b();
    let concurrent = [PositionRange::new(0, 2).expect("run")];
    let place = EffectPlace::new("resource", [], 7).expect("place");
    let effect = DescribedEffect::new(
        EffectDescription::new("charge", 1, place).expect("description"),
        Some(SealedRequest::from_envelope(vec![1]).expect("envelope")),
    );
    let binding = EffectSlotBinding {
        scope: &foreign_scope,
        execution_id: "execution",
        node_key: "node",
        occurrence: "unit/v1/#000003",
        attempt_generation: AttemptGeneration::new(1),
        fingerprint: RequestFingerprint::new(1, [9; 32]),
        destination: DestinationCapability::StableKey,
        contract: &contract,
        provider_key: None,
        concurrent_with: Some(&concurrent),
        observation: true,
        effect: Some(&effect),
    };
    let _ = scoped
        .prepare(&binding, FencingToken::from_generation(1))
        .await;
    assert_eq!(
        inner.observed.lock().expect("recording lock").as_slice(),
        &[scope_a()]
    );
    assert_eq!(
        inner.prepared.lock().expect("recording lock").as_slice(),
        &[(true, Some(concurrent.to_vec()))],
        "the observation flag and the concurrency list reach the backend"
    );
    assert_eq!(
        inner.effects.lock().expect("recording lock").as_slice(),
        &[Some(effect)],
        "and so does the described effect with its request"
    );
}

#[tokio::test]
async fn operation_adjudication_substitutes_the_bound_scope() {
    let inner = Arc::new(ScopeRecordingLedger::default());
    let scoped = ScopedOperationLedgerAdjudicator::new(inner.clone(), scope_a());
    let outcome = FrozenOutcomeEvidence::v1_json(
        OutcomeEvidenceSource::Adjudication(OperationCallId::from_bytes([8; 16])),
        KnownOutcome::Succeeded,
        br#"{"result":true}"#.to_vec(),
    )
    .unwrap();

    std::assert_matches!(
        scoped
            .adjudicate(
                &scope_b(),
                EffectSlotId::from_storage_bytes([7; 16]),
                &outcome,
                "reviewed"
            )
            .await,
        Err(OperationLedgerError::Unavailable)
    );
    assert_eq!(
        inner.observed.lock().expect("recording lock").as_slice(),
        &[scope_a()]
    );
}

#[derive(Default)]
struct ScopeRecordingStarts {
    observed: Mutex<Vec<Scope>>,
}

impl std::fmt::Debug for ScopeRecordingStarts {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ScopeRecordingStarts")
    }
}

#[async_trait::async_trait]
impl StartAcceptanceStore for ScopeRecordingStarts {
    async fn lookup_trigger_start(
        &self,
        scope: &Scope,
        _key: &nebula_storage_port::dto::TriggerStartKey<'_>,
    ) -> Result<Option<String>, StorageError> {
        self.observed
            .lock()
            .expect("recording lock")
            .push(scope.clone());
        Ok(None)
    }

    async fn materialize_start(
        &self,
        start: &MaterializedStart<'_>,
    ) -> Result<StartMaterialization, StartMaterializationError> {
        self.observed
            .lock()
            .expect("recording lock")
            .push(start.scope().clone());
        Err(StartMaterializationError::InvalidEnvelope)
    }

    async fn lookup_start(
        &self,
        scope: &Scope,
        _key: &str,
    ) -> Result<Option<StartReservation>, StorageError> {
        self.observed
            .lock()
            .expect("recording lock")
            .push(scope.clone());
        Ok(None)
    }

    async fn read_contract_bundle(
        &self,
        scope: &Scope,
        _execution_id: &str,
    ) -> Result<Option<StoredContractBundle>, StorageError> {
        self.observed
            .lock()
            .expect("recording lock")
            .push(scope.clone());
        Ok(None)
    }
}

#[tokio::test]
async fn start_acceptance_reads_substitute_the_bound_scope() {
    let inner = Arc::new(ScopeRecordingStarts::default());
    let scoped = ScopedStartAcceptanceStore::new(inner.clone(), scope_a());

    assert!(
        scoped
            .lookup_start(&scope_b(), "start")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        scoped
            .read_contract_bundle(&scope_b(), "execution")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        inner.observed.lock().expect("recording lock").as_slice(),
        &[scope_a(), scope_a()]
    );
}

#[derive(Default)]
struct ScopeRecordingHandoff {
    observed: Mutex<Vec<Scope>>,
}

impl std::fmt::Debug for ScopeRecordingHandoff {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ScopeRecordingHandoff")
    }
}

#[async_trait::async_trait]
impl ExecutionTurnHandoff for ScopeRecordingHandoff {
    async fn record_control_flavor_refusal(
        &self,
        request: &nebula_storage_port::store::ControlFlavorRefusal<'_>,
    ) -> Result<nebula_storage_port::store::ControlFlavorRefusalOutcome, StorageError> {
        self.observed
            .lock()
            .expect("recording lock")
            .push(request.claim().scope().clone());
        Ok(nebula_storage_port::store::ControlFlavorRefusalOutcome::ClaimSuperseded)
    }

    fn backend_kind(&self) -> nebula_storage_port::StorageBackendKind {
        nebula_storage_port::StorageBackendKind::Sqlite
    }

    async fn commit_control_turn(
        &self,
        commit: &ControlTurnCommit<'_>,
    ) -> Result<ControlTurnCommitOutcome, StorageError> {
        self.observed
            .lock()
            .expect("recording lock")
            .push(commit.transition().scope().clone());
        Ok(ControlTurnCommitOutcome::ClaimSuperseded)
    }

    async fn accept_control_start(
        &self,
        handoff: &ControlStartHandoff<'_>,
    ) -> Result<ControlStartAcceptance, StorageError> {
        self.observed
            .lock()
            .expect("recording lock")
            .push(handoff.scope().clone());
        Ok(ControlStartAcceptance::ClaimSuperseded)
    }
}

#[tokio::test]
async fn execution_turn_handoff_substitutes_the_bound_scope() {
    let inner = Arc::new(ScopeRecordingHandoff::default());
    let scoped = ScopedExecutionTurnHandoff::new(inner.clone(), scope_a());
    let foreign_scope = scope_b();
    let request = ControlStartHandoff::for_claim(
        &foreign_scope,
        "execution",
        nebula_storage_port::store::ControlClaimToken::new(
            [7; 16],
            ClaimGeneration::new(1),
            foreign_scope.clone(),
        ),
        WorkerFlavorRevisionId::from_bytes([9; 32]),
    )
    .at_version(0)
    .lease_to("worker", Duration::from_secs(30));

    assert_eq!(
        scoped.accept_control_start(&request).await.unwrap(),
        ControlStartAcceptance::ClaimSuperseded
    );
    assert_eq!(
        inner.observed.lock().expect("recording lock").as_slice(),
        &[scope_a()]
    );
}

#[tokio::test]
async fn execution_store_admission_refusal_substitutes_the_bound_scope() {
    let inner = Arc::new(MockExecStore::default());
    let scoped = ScopedExecutionStore::new(inner.clone(), scope_a());
    let foreign_scope = scope_b();
    let node = nebula_core::NodeKey::new("throttled").expect("node key");
    let refusal = nebula_storage_port::store::ExecutionAdmissionRefusal::new(
        &foreign_scope,
        "execution",
        FencingToken::from_generation(3),
        &node,
        0,
    );

    assert_eq!(
        scoped
            .record_execution_admission_refusal(&refusal)
            .await
            .unwrap(),
        nebula_storage_port::store::ExecutionAdmissionRefusalOutcome::FencedOut
    );
    assert_eq!(
        inner
            .admission_scopes
            .lock()
            .expect("recording lock")
            .as_slice(),
        &[scope_a()],
        "the decorator must bind the refusal to its own tenant"
    );
    assert_eq!(
        scoped.backend_kind(),
        nebula_storage_port::StorageBackendKind::Sqlite,
        "the decorator must report the wrapped backend"
    );
}

#[tokio::test]
async fn execution_turn_handoff_flavor_refusal_substitutes_the_bound_scope() {
    let inner = Arc::new(ScopeRecordingHandoff::default());
    let scoped = ScopedExecutionTurnHandoff::new(inner.clone(), scope_a());
    let foreign_claim = nebula_storage_port::store::ControlClaimToken::new(
        [7; 16],
        ClaimGeneration::new(1),
        scope_b(),
    );
    let request = nebula_storage_port::store::ControlFlavorRefusal::new(
        &foreign_claim,
        "execution",
        WorkerFlavorRevisionId::from_bytes([9; 32]),
    );

    assert_eq!(
        scoped
            .record_control_flavor_refusal(&request)
            .await
            .unwrap(),
        nebula_storage_port::store::ControlFlavorRefusalOutcome::ClaimSuperseded
    );
    assert_eq!(
        inner.observed.lock().expect("recording lock").as_slice(),
        &[scope_a()]
    );
    assert_eq!(
        scoped.backend_kind(),
        nebula_storage_port::StorageBackendKind::Sqlite,
        "the decorator must report the wrapped backend, not a fixed kind"
    );
}

#[derive(Default)]
struct ResourceRuntimeScopeRecorder {
    observations: Mutex<Vec<(&'static str, Scope)>>,
}

impl ResourceRuntimeScopeRecorder {
    fn record(&self, operation: &'static str, scope: &Scope) {
        self.observations
            .lock()
            .expect("resource runtime observation lock")
            .push((operation, scope.clone()));
    }

    fn assert_all_bound_to(&self, expected_scope: &Scope, expected_operations: &[&'static str]) {
        let observations = self
            .observations
            .lock()
            .expect("resource runtime observation lock");
        assert_eq!(
            observations
                .iter()
                .map(|(operation, _)| *operation)
                .collect::<Vec<_>>(),
            expected_operations
        );
        assert!(
            observations
                .iter()
                .all(|(_, observed_scope)| observed_scope == expected_scope),
            "every raw port call must observe only the decorator-bound scope"
        );
    }
}

impl std::fmt::Debug for ResourceRuntimeScopeRecorder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ResourceRuntimeScopeRecorder")
    }
}

#[async_trait::async_trait]
impl SharedResourceStore for ResourceRuntimeScopeRecorder {
    async fn resolve(
        &self,
        request: ResolveSharedResourceRequest,
    ) -> Result<nebula_storage_port::dto::ResolveSharedResourceOutcome, StorageError> {
        self.record("resolve", request.scope());
        Err(StorageError::Internal("recorded resolve".to_owned()))
    }

    async fn get(
        &self,
        scope: &Scope,
        _resource_id: SharedResourceId,
    ) -> Result<Option<nebula_storage_port::dto::SharedResourceRecord>, StorageError> {
        self.record("get", scope);
        Ok(None)
    }

    async fn list_for_reconciliation(
        &self,
        scope: &Scope,
        _after: Option<nebula_storage_port::dto::ReconciliationCursor>,
        _page_size: ResourcePageSize,
    ) -> Result<nebula_storage_port::dto::SharedResourcePage, StorageError> {
        self.record("list_for_reconciliation", scope);
        Ok(nebula_storage_port::dto::SharedResourcePage::new(
            Vec::new(),
            None,
        ))
    }
}

#[async_trait::async_trait]
impl ResourceSubscriptionStore for ResourceRuntimeScopeRecorder {
    async fn put(
        &self,
        request: PutResourceSubscriptionRequest,
    ) -> Result<nebula_storage_port::dto::PutResourceSubscriptionOutcome, StorageError> {
        self.record("put", request.scope());
        Err(StorageError::Internal("recorded put".to_owned()))
    }

    async fn get(
        &self,
        scope: &Scope,
        _subscription_id: ResourceSubscriptionId,
    ) -> Result<Option<nebula_storage_port::dto::ResourceSubscriptionRecord>, StorageError> {
        self.record("get", scope);
        Ok(None)
    }

    async fn list_active_for_resource(
        &self,
        scope: &Scope,
        _resource_id: SharedResourceId,
        _after: Option<nebula_storage_port::dto::ReconciliationCursor>,
        _page_size: ResourcePageSize,
    ) -> Result<nebula_storage_port::dto::ResourceSubscriptionPage, StorageError> {
        self.record("list_active_for_resource", scope);
        Ok(nebula_storage_port::dto::ResourceSubscriptionPage::new(
            Vec::new(),
            None,
        ))
    }

    async fn list_for_reconciliation(
        &self,
        scope: &Scope,
        _after: Option<nebula_storage_port::dto::ReconciliationCursor>,
        _page_size: ResourcePageSize,
    ) -> Result<nebula_storage_port::dto::ResourceSubscriptionPage, StorageError> {
        self.record("list_subscriptions_for_reconciliation", scope);
        Ok(nebula_storage_port::dto::ResourceSubscriptionPage::new(
            Vec::new(),
            None,
        ))
    }

    async fn count_active_for_resource(
        &self,
        scope: &Scope,
        _resource_id: SharedResourceId,
    ) -> Result<u64, StorageError> {
        self.record("count_active_for_resource", scope);
        Ok(0)
    }

    async fn transition(
        &self,
        request: TransitionResourceSubscriptionRequest,
    ) -> Result<nebula_storage_port::dto::ResourceSubscriptionRecord, StorageError> {
        self.record("transition", request.scope());
        Err(StorageError::Internal("recorded transition".to_owned()))
    }
}

#[async_trait::async_trait]
impl ResourceExecutionHandoffStore for ResourceRuntimeScopeRecorder {
    async fn claim_handoffs(
        &self,
        request: ClaimResourceHandoffsRequest,
    ) -> Result<Vec<nebula_storage_port::dto::ClaimedResourceHandoff>, StorageError> {
        self.record("claim_handoffs", request.scope());
        Ok(Vec::new())
    }

    async fn heartbeat_handoff(
        &self,
        request: HeartbeatResourceHandoffRequest,
    ) -> Result<nebula_storage_port::dto::ClaimedResourceHandoff, StorageError> {
        self.record("heartbeat_handoff", request.scope());
        Err(StorageError::Internal(
            "recorded handoff heartbeat".to_owned(),
        ))
    }

    async fn release_handoff(
        &self,
        request: ResourceHandoffClaimRequest,
    ) -> Result<(), StorageError> {
        self.record("release_handoff", request.scope());
        Ok(())
    }

    async fn acknowledge_handoff(
        &self,
        request: ResourceHandoffClaimRequest,
    ) -> Result<nebula_storage_port::dto::AcknowledgeResourceHandoffOutcome, StorageError> {
        self.record("acknowledge_handoff", request.scope());
        Err(StorageError::Internal(
            "recorded handoff acknowledgement".to_owned(),
        ))
    }
}

#[async_trait::async_trait]
impl ResourceSourceLeaseStore for ResourceRuntimeScopeRecorder {
    async fn acquire(
        &self,
        request: AcquireResourceSourceLeaseRequest,
    ) -> Result<nebula_storage_port::dto::AcquireResourceSourceLeaseOutcome, StorageError> {
        self.record("acquire", request.scope());
        Err(StorageError::Internal("recorded acquire".to_owned()))
    }

    async fn heartbeat(
        &self,
        request: HeartbeatResourceSourceLeaseRequest,
    ) -> Result<nebula_storage_port::dto::ResourceSourceLease, StorageError> {
        self.record("heartbeat", request.scope());
        Err(StorageError::Internal("recorded heartbeat".to_owned()))
    }

    async fn release(
        &self,
        request: ReleaseResourceSourceLeaseRequest,
    ) -> Result<(), StorageError> {
        self.record("release", request.scope());
        Ok(())
    }
}

#[async_trait::async_trait]
impl ResourceEventFanoutStore for ResourceRuntimeScopeRecorder {
    async fn accept(
        &self,
        request: AcceptResourceEventRequest,
    ) -> Result<nebula_storage_port::dto::AcceptResourceEventOutcome, StorageError> {
        self.record("accept", request.scope());
        Err(StorageError::Internal("recorded accept".to_owned()))
    }

    async fn get_event(
        &self,
        scope: &Scope,
        _event_id: nebula_storage_port::dto::ResourceEventId,
    ) -> Result<Option<nebula_storage_port::dto::ResourceEventRecord>, StorageError> {
        self.record("get_event", scope);
        Ok(None)
    }

    async fn claim_deliveries(
        &self,
        request: ClaimResourceDeliveriesRequest,
    ) -> Result<Vec<nebula_storage_port::dto::ClaimedResourceDelivery>, StorageError> {
        self.record("claim_deliveries", request.scope());
        Ok(Vec::new())
    }

    async fn heartbeat_delivery(
        &self,
        request: HeartbeatResourceDeliveryRequest,
    ) -> Result<nebula_storage_port::dto::ClaimedResourceDelivery, StorageError> {
        self.record("heartbeat_delivery", request.scope());
        Err(StorageError::Internal(
            "recorded delivery heartbeat".to_owned(),
        ))
    }

    async fn release_delivery(
        &self,
        request: ReleaseResourceDeliveryRequest,
    ) -> Result<(), StorageError> {
        self.record("release_delivery", request.scope());
        Ok(())
    }

    async fn complete_delivery(
        &self,
        request: CompleteResourceDeliveryRequest,
    ) -> Result<nebula_storage_port::dto::CompleteResourceDeliveryOutcome, StorageError> {
        self.record("complete_delivery", request.scope());
        Err(StorageError::Internal(
            "recorded delivery completion".to_owned(),
        ))
    }
}

fn shared_resource_identity() -> SharedResourceIdentity {
    SharedResourceIdentity::new(
        ResourceKind::new("telegram.bot").expect("valid resource kind"),
        ResourceCompatibilityVersion::new(1),
        ResourceConfigurationIdentity::try_from_vec(b"configuration-secret".to_vec())
            .expect("valid configuration identity"),
        ResourceSlotIdentity::try_from_vec(b"credential-slot".to_vec())
            .expect("valid slot identity"),
    )
}

fn resource_lease_holder() -> ResourceLeaseHolder {
    ResourceLeaseHolder::new("worker-a").expect("valid lease holder")
}

fn resource_lease_ttl() -> ResourceLeaseTtl {
    ResourceLeaseTtl::new(Duration::from_secs(30)).expect("valid lease TTL")
}

#[tokio::test]
async fn shared_resource_decorator_substitutes_foreign_scope_for_reads_and_resolve() {
    let inner = Arc::new(ResourceRuntimeScopeRecorder::default());
    let scoped = ScopedSharedResourceStore::new(inner.clone(), scope_a());
    let resource_id = SharedResourceId::from_bytes([1; 16]);

    let resolve_result = scoped
        .resolve(ResolveSharedResourceRequest::new(
            scope_b(),
            shared_resource_identity(),
        ))
        .await;
    assert_matches!(resolve_result, Err(StorageError::Internal(_)));
    assert_eq!(scoped.get(&scope_b(), resource_id).await.unwrap(), None);
    assert!(
        scoped
            .list_for_reconciliation(
                &scope_b(),
                Some(nebula_storage_port::dto::ReconciliationCursor::from_sequence(9)),
                ResourcePageSize::new(10).expect("valid page size"),
            )
            .await
            .unwrap()
            .resources()
            .is_empty()
    );

    inner.assert_all_bound_to(&scope_a(), &["resolve", "get", "list_for_reconciliation"]);
}

#[tokio::test]
async fn resource_subscription_decorator_substitutes_foreign_scope_for_every_operation() {
    let inner = Arc::new(ResourceRuntimeScopeRecorder::default());
    let scoped = ScopedResourceSubscriptionStore::new(inner.clone(), scope_a());
    let resource_id = SharedResourceId::from_bytes([2; 16]);
    let subscription_id = ResourceSubscriptionId::from_bytes([3; 16]);
    let consumer_kind = ResourceConsumerKind::new("workflow-trigger").expect("valid kind");
    let consumer_identity =
        ResourceConsumerIdentity::try_from_vec(b"workflow/version/node".to_vec())
            .expect("valid consumer identity");

    let put_result = scoped
        .put(PutResourceSubscriptionRequest::new(
            scope_b(),
            resource_id,
            consumer_kind,
            consumer_identity,
        ))
        .await;
    assert_matches!(put_result, Err(StorageError::Internal(_)));
    assert_eq!(scoped.get(&scope_b(), subscription_id).await.unwrap(), None);
    assert!(
        scoped
            .list_active_for_resource(
                &scope_b(),
                resource_id,
                None,
                ResourcePageSize::new(10).expect("valid page size"),
            )
            .await
            .unwrap()
            .subscriptions()
            .is_empty()
    );
    assert!(
        scoped
            .list_for_reconciliation(
                &scope_b(),
                None,
                ResourcePageSize::new(10).expect("valid page size")
            )
            .await
            .unwrap()
            .subscriptions()
            .is_empty()
    );
    assert_eq!(
        scoped
            .count_active_for_resource(&scope_b(), resource_id)
            .await
            .unwrap(),
        0
    );
    let transition_result = scoped
        .transition(TransitionResourceSubscriptionRequest::new(
            scope_b(),
            subscription_id,
            ResourceSubscriptionVersion::new(7),
            ResourceSubscriptionState::Disabled,
        ))
        .await;
    assert_matches!(transition_result, Err(StorageError::Internal(_)));

    inner.assert_all_bound_to(
        &scope_a(),
        &[
            "put",
            "get",
            "list_active_for_resource",
            "list_subscriptions_for_reconciliation",
            "count_active_for_resource",
            "transition",
        ],
    );
}

#[tokio::test]
async fn execution_handoff_decorator_rebinds_nested_foreign_scopes() {
    let inner = Arc::new(ResourceRuntimeScopeRecorder::default());
    let scoped = ScopedResourceExecutionHandoffStore::new(inner.clone(), scope_a());
    let delivery_id = ResourceDeliveryId::from_bytes([12; 16]);
    let token =
        ResourceHandoffClaimToken::from_claim_bytes([13; 16], ResourceLeaseGeneration::new(2));
    let claim = ResourceHandoffClaimRequest::new(scope_b(), delivery_id, token.clone());
    assert!(
        scoped
            .claim_handoffs(ClaimResourceHandoffsRequest::new(
                scope_b(),
                resource_lease_holder(),
                resource_lease_ttl(),
                ResourcePageSize::new(1).expect("valid page size")
            ))
            .await
            .unwrap()
            .is_empty()
    );
    assert_matches!(
        scoped
            .heartbeat_handoff(HeartbeatResourceHandoffRequest::new(
                claim.clone(),
                resource_lease_ttl()
            ))
            .await,
        Err(StorageError::Internal(_))
    );
    scoped.release_handoff(claim.clone()).await.unwrap();
    assert_matches!(
        scoped.acknowledge_handoff(claim).await,
        Err(StorageError::Internal(_))
    );
    inner.assert_all_bound_to(
        &scope_a(),
        &[
            "claim_handoffs",
            "heartbeat_handoff",
            "release_handoff",
            "acknowledge_handoff",
        ],
    );
}

#[tokio::test]
async fn source_lease_decorator_rebinds_every_nested_foreign_scope() {
    let inner = Arc::new(ResourceRuntimeScopeRecorder::default());
    let scoped = ScopedResourceSourceLeaseStore::new(inner.clone(), scope_a());
    let resource_id = SharedResourceId::from_bytes([4; 16]);
    let token =
        ResourceSourceLeaseToken::from_claim_bytes([41; 16], ResourceLeaseGeneration::new(3));

    let acquire_result = scoped
        .acquire(AcquireResourceSourceLeaseRequest::new(
            scope_b(),
            resource_id,
            resource_lease_holder(),
            resource_lease_ttl(),
        ))
        .await;
    assert_matches!(acquire_result, Err(StorageError::Internal(_)));
    let heartbeat_result = scoped
        .heartbeat(HeartbeatResourceSourceLeaseRequest::new(
            scope_b(),
            resource_id,
            token.clone(),
            resource_lease_ttl(),
        ))
        .await;
    assert_matches!(heartbeat_result, Err(StorageError::Internal(_)));
    scoped
        .release(ReleaseResourceSourceLeaseRequest::new(
            scope_b(),
            resource_id,
            token,
        ))
        .await
        .unwrap();

    inner.assert_all_bound_to(&scope_a(), &["acquire", "heartbeat", "release"]);
}

#[tokio::test]
async fn event_fanout_decorator_substitutes_foreign_scope_for_every_operation() {
    let inner = Arc::new(ResourceRuntimeScopeRecorder::default());
    let scoped = ScopedResourceEventFanoutStore::new(inner.clone(), scope_a());
    let resource_id = SharedResourceId::from_bytes([5; 16]);
    let event_id = nebula_storage_port::dto::ResourceEventId::from_bytes([6; 16]);
    let delivery_id = ResourceDeliveryId::from_bytes([7; 16]);
    let source_token =
        ResourceSourceLeaseToken::from_claim_bytes([51; 16], ResourceLeaseGeneration::new(4));
    let delivery_token =
        ResourceDeliveryClaimToken::from_claim_bytes([52; 16], ResourceLeaseGeneration::new(5));

    let accept_result = scoped
        .accept(AcceptResourceEventRequest::new(
            scope_b(),
            resource_id,
            source_token,
            EventOccurrenceNamespace::new("telegram.update").expect("valid namespace"),
            EventOccurrenceKey::try_from_vec(b"update-42".to_vec()).expect("valid occurrence key"),
            EventEnvelope::try_from_vec(1, b"canonical-payload-secret".to_vec())
                .expect("valid envelope"),
        ))
        .await;
    assert_matches!(accept_result, Err(StorageError::Internal(_)));
    assert_eq!(scoped.get_event(&scope_b(), event_id).await.unwrap(), None);
    assert!(
        scoped
            .claim_deliveries(ClaimResourceDeliveriesRequest::new(
                scope_b(),
                resource_lease_holder(),
                resource_lease_ttl(),
                ResourcePageSize::new(10).expect("valid batch size"),
            ))
            .await
            .unwrap()
            .is_empty()
    );
    let heartbeat_result = scoped
        .heartbeat_delivery(HeartbeatResourceDeliveryRequest::new(
            scope_b(),
            delivery_id,
            delivery_token.clone(),
            resource_lease_ttl(),
        ))
        .await;
    assert_matches!(heartbeat_result, Err(StorageError::Internal(_)));
    scoped
        .release_delivery(ReleaseResourceDeliveryRequest::new(
            scope_b(),
            delivery_id,
            delivery_token.clone(),
        ))
        .await
        .unwrap();
    let completion_result = scoped
        .complete_delivery(CompleteResourceDeliveryRequest::new(
            scope_b(),
            delivery_id,
            delivery_token,
            ResourceDeliveryCompletion::Delivered,
        ))
        .await;
    assert_matches!(completion_result, Err(StorageError::Internal(_)));

    inner.assert_all_bound_to(
        &scope_a(),
        &[
            "accept",
            "get_event",
            "claim_deliveries",
            "heartbeat_delivery",
            "release_delivery",
            "complete_delivery",
        ],
    );
}
