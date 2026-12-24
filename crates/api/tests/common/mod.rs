//! Shared test helpers for `crates/api` integration tests.
//!
//! Each file under `tests/` is a separate Cargo compilation unit, so helpers
//! that are only used by one file look "dead" to the other. The `#[allow(dead_code)]`
//! attribute below suppresses those false-positive warnings.

#![allow(dead_code)]

mod exact_runtime;
pub(crate) mod form_fixture;

use std::sync::Arc;

use nebula_api::{
    ApiConfig, AppState,
    error::ApiError,
    state::{OrgResolver, WorkspaceResolver},
};
use nebula_core::{OrgId, WorkspaceId};
use nebula_storage::inmem::{
    InMemoryControlQueue, InMemoryExecutionStore, InMemoryStartAcceptanceStore,
};
use nebula_storage_port::Scope;
use nebula_storage_port::{
    StorageError as PortStorageError, dto::WorkflowVersionRecord as StoredWorkflowVersion,
    store::WorkflowVersionStore,
};

// ── Shared constants ─────────────────────────────────────────────────────────

pub(crate) const TEST_JWT_SECRET: &str = "test-secret-for-integration-tests-0123456789";

/// Fixed test org ID — use this in all test URLs.
pub(crate) const TEST_ORG: &str = "org_00000000000000000000000001";
/// Fixed test workspace ID — use this in all test URLs.
pub(crate) const TEST_WS: &str = "ws_00000000000000000000000001";

/// CSRF token value used by tests for state-changing requests.
pub(crate) const TEST_CSRF_TOKEN: &str = "test-csrf-token";
/// Pre-formatted cookie header value for CSRF.
pub(crate) const TEST_CSRF_COOKIE: &str = "__Host-nebula-csrf=test-csrf-token";

/// Helper to build a tenant-scoped workspace API path.
/// Example: `ws_path("/workflows")` → `/api/v1/orgs/org_.../workspaces/ws_.../workflows`
pub(crate) fn ws_path(suffix: &str) -> String {
    format!("/api/v1/orgs/{TEST_ORG}/workspaces/{TEST_WS}{suffix}")
}

/// Helper to build an org-scoped API path.
#[expect(dead_code)]
pub(crate) fn org_path(suffix: &str) -> String {
    format!("/api/v1/orgs/{TEST_ORG}{suffix}")
}

// ── Shared HTTP request / response helpers ───────────────────────────────────
//
// Each file under `tests/` is a separate Cargo compilation unit, so duplicating
// small builder functions is easy. Centralizing the common shapes keeps the
// test files focused on the scenario under test and avoids half a dozen nearly
// identical copies of `auth_get` / `body_string`.

pub(crate) mod http_helpers {
    use axum::{body::Body, http::Request};
    use nebula_api::middleware::idempotency::IDEMPOTENCY_KEY_HEADER;
    use serde_json::Value;

    use super::{TEST_CSRF_COOKIE, TEST_CSRF_TOKEN};

    /// Read a response body into a `String`, converting lossily if it is not
    /// valid UTF-8. Panics only on stream failure; invalid UTF-8 is preserved
    /// as replacement characters rather than failing the test.
    pub(crate) async fn body_string(resp: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body readable");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Read a response body and parse it as JSON.
    pub(crate) async fn body_json(resp: axum::response::Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body readable");
        serde_json::from_slice(&bytes).expect("body is JSON")
    }

    /// `GET` with a bearer token and no CSRF pair (read-only request).
    pub(crate) fn auth_get(uri: &str, token: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap()
    }

    /// `GET` with a bearer token plus the double-submit CSRF pair. Some
    /// fixtures attach the pair to reads too, so one shape covers both.
    pub(crate) fn auth_get_csrf(uri: &str, token: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .header("x-csrf-token", TEST_CSRF_TOKEN)
            .header("cookie", TEST_CSRF_COOKIE)
            .body(Body::empty())
            .unwrap()
    }

    /// Mutating request (PATCH/POST/PUT/DELETE) with bearer auth and CSRF.
    /// `json_body` selects between an empty body and a JSON payload with the
    /// correct `content-type`.
    pub(crate) fn mutating(
        method: &str,
        uri: &str,
        token: &str,
        json_body: Option<&str>,
    ) -> Request<Body> {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .header("x-csrf-token", TEST_CSRF_TOKEN)
            .header("cookie", TEST_CSRF_COOKIE);
        let body = match json_body {
            Some(j) => {
                b = b.header("content-type", "application/json");
                Body::from(j.to_owned())
            },
            None => Body::empty(),
        };
        b.body(body).unwrap()
    }

    /// JSON request with bearer auth and CSRF.
    pub(crate) fn auth_json(method: &str, uri: &str, token: &str, body: &Value) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token}"))
            .header("x-csrf-token", TEST_CSRF_TOKEN)
            .header("cookie", TEST_CSRF_COOKIE)
            .body(Body::from(serde_json::to_vec(body).unwrap()))
            .unwrap()
    }

    /// `POST` carrying an idempotency key.
    pub(crate) fn post_with_key(uri: &str, key: &str, body: &'static str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "text/plain")
            .header(IDEMPOTENCY_KEY_HEADER, key)
            .body(Body::from(body))
            .unwrap()
    }

    /// `POST` without an idempotency key.
    pub(crate) fn post_without_key(uri: &str, body: &'static str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "text/plain")
            .body(Body::from(body))
            .unwrap()
    }
}

/// Stub OrgResolver that accepts any slug and returns a fixed OrgId.
pub(crate) struct TestOrgResolver;

#[async_trait::async_trait]
impl OrgResolver for TestOrgResolver {
    async fn resolve_by_slug(&self, _slug: &str) -> Result<OrgId, ApiError> {
        Ok(TEST_ORG.parse().expect("valid test org ID"))
    }
}

/// Stub WorkspaceResolver that accepts any slug and returns a fixed WorkspaceId.
pub(crate) struct TestWorkspaceResolver;

#[async_trait::async_trait]
impl WorkspaceResolver for TestWorkspaceResolver {
    async fn resolve_by_slug(&self, _org_id: OrgId, _slug: &str) -> Result<WorkspaceId, ApiError> {
        Ok(TEST_WS.parse().expect("valid test ws ID"))
    }

    async fn resolve_by_id(
        &self,
        org_id: OrgId,
        workspace_id: WorkspaceId,
    ) -> Result<WorkspaceId, ApiError> {
        let expected_org: OrgId = TEST_ORG.parse().expect("valid test org ID");
        let expected_workspace: WorkspaceId = TEST_WS.parse().expect("valid test ws ID");
        if org_id == expected_org && workspace_id == expected_workspace {
            Ok(workspace_id)
        } else {
            Err(ApiError::NotFound("workspace not found".to_owned()))
        }
    }
}

// ── Workflow definition builders ──────────────────────────────────────────────

/// Build a minimal, structurally valid `WorkflowDefinition` JSON that passes
/// `nebula_workflow::validate_workflow` (single node, no cycles, current schema).
pub(crate) fn make_valid_workflow_definition(
    workflow_id: &nebula_core::WorkflowId,
) -> serde_json::Value {
    serde_json::json!({
        "id": workflow_id.to_string(),
        "name": "Valid Workflow",
        "version": { "major": 0, "minor": 1, "patch": 0 },
        "nodes": [
            { "id": "step_a", "name": "Step A", "plugin_key": "core", "action_key": "echo" }
        ],
        "connections": [],
        "created_at": "2024-01-01T00:00:00Z",
        "updated_at": "2024-01-01T00:00:00Z",
        "schema_version": nebula_workflow::CURRENT_SCHEMA_VERSION
    })
}

/// Build a `WorkflowDefinition` JSON that parses correctly but fails
/// `validate_workflow` due to a cycle (A → B, B → A) and therefore also
/// fails entry-node detection.
pub(crate) fn make_cyclic_workflow_definition(
    workflow_id: &nebula_core::WorkflowId,
) -> serde_json::Value {
    serde_json::json!({
        "id": workflow_id.to_string(),
        "name": "Cyclic Workflow",
        "version": { "major": 0, "minor": 1, "patch": 0 },
        "nodes": [
            { "id": "step_a", "name": "A", "plugin_key": "core", "action_key": "echo" },
            { "id": "step_b", "name": "B", "plugin_key": "core", "action_key": "echo" }
        ],
        "connections": [
            { "from_node": "step_a", "to_node": "step_b" },
            { "from_node": "step_b", "to_node": "step_a" }
        ],
        "created_at": "2024-01-01T00:00:00Z",
        "updated_at": "2024-01-01T00:00:00Z",
        "schema_version": nebula_workflow::CURRENT_SCHEMA_VERSION
    })
}

/// Build a stored definition blob that is a valid JSON object but does NOT
/// deserialize as a `WorkflowDefinition` (every required field absent), to
/// exercise the parse-failure → 400 branch of the dispatch gate
/// (`validate_for_dispatch`), distinct from the structural-validation → 422
/// branch that [`make_cyclic_workflow_definition`] covers.
pub(crate) fn make_malformed_workflow_definition(
    workflow_id: &nebula_core::WorkflowId,
) -> serde_json::Value {
    serde_json::json!({
        "id": workflow_id.to_string(),
        "this_is_not": "a parseable WorkflowDefinition"
    })
}

// ── JWT helper ────────────────────────────────────────────────────────────────

/// Build a valid JWT token signed with [`TEST_JWT_SECRET`].
pub(crate) fn create_test_jwt() -> String {
    use jsonwebtoken::{EncodingKey, Header, encode};
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Serialize, Deserialize)]
    struct Claims {
        sub: String,
        exp: u64,
        iat: u64,
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    encode(
        &Header::default(),
        &Claims {
            sub: nebula_core::UserId::new().to_string(),
            exp: now + 3600,
            iat: now,
        },
        &EncodingKey::from_secret(TEST_JWT_SECRET.as_bytes()).expect("non-empty HMAC secret"),
    )
    .unwrap()
}

// ── AppState builders ─────────────────────────────────────────────────────────

/// Build an `AppState` whose execution / workflow / control-queue
/// surface is the scoped storage port, wired exactly as the composition
/// root does: the in-memory port adapters wrapped in the
/// `nebula-tenancy` scoping decorators (bound to the placeholder scope)
/// and passed straight to [`AppState::new`].
///
/// Returns the state plus the raw (undecorated) `InMemoryControlQueue`
/// and `InMemoryExecutionStore` handles. Both port stores are `Clone`
/// over an `Arc<Mutex<…>>`, so the returned handles share state with the
/// decorated ones inside `AppState`: a test can seed an execution row
/// directly through the returned `InMemoryExecutionStore` and observe
/// the durable outbox through the returned `InMemoryControlQueue`'s
/// non-consuming `snapshot()`. One shared execution-store core backs the
/// control queue and journal so a `commit`/`enqueue` is visible through
/// every reader; one workflow-version store instance is shared between
/// the workflow-CRUD path and the resume/definition path so a version
/// published via the workflow handlers is readable through the
/// execution accessor.
/// Raw (undecorated) in-memory port store handles that share state with
/// the scoping-decorated stores inside the returned [`AppState`].
///
/// Every port store is `Clone` over an `Arc<Mutex<…>>`, so these handles
/// observe (and can seed) exactly the rows the API sees through the
/// tenancy decorators. The seed/read helpers below wrap the port-store
/// API with the ergonomics the pre-port `state.execution_repo` /
/// `state.workflow_repo` calls had, so a test body is a one-line change.
#[derive(Debug, Clone)]
struct CorruptibleWorkflowVersionStore {
    inner: nebula_storage::inmem::InMemoryWorkflowVersionStore,
    replacement_definition: Arc<parking_lot::RwLock<Option<serde_json::Value>>>,
}

impl CorruptibleWorkflowVersionStore {
    fn new(inner: nebula_storage::inmem::InMemoryWorkflowVersionStore) -> Self {
        Self {
            inner,
            replacement_definition: Arc::new(parking_lot::RwLock::new(None)),
        }
    }

    fn replace_activated_definition(&self, definition: Option<serde_json::Value>) {
        *self.replacement_definition.write() = definition;
    }

    fn replace_definition_if_activated(
        &self,
        mut record: StoredWorkflowVersion,
    ) -> StoredWorkflowVersion {
        if record.activation.is_some()
            && let Some(definition) = self.replacement_definition.read().as_ref()
        {
            record.definition = definition.clone();
        }
        record
    }
}

#[async_trait::async_trait]
impl WorkflowVersionStore for CorruptibleWorkflowVersionStore {
    async fn create(
        &self,
        scope: &Scope,
        record: StoredWorkflowVersion,
    ) -> Result<(), PortStorageError> {
        self.inner.create(scope, record).await
    }

    async fn get(
        &self,
        scope: &Scope,
        workflow_id: &str,
        number: u32,
    ) -> Result<Option<StoredWorkflowVersion>, PortStorageError> {
        Ok(self
            .inner
            .get(scope, workflow_id, number)
            .await?
            .map(|record| self.replace_definition_if_activated(record)))
    }

    async fn get_published(
        &self,
        scope: &Scope,
        workflow_id: &str,
    ) -> Result<Option<StoredWorkflowVersion>, PortStorageError> {
        Ok(self
            .inner
            .get_published(scope, workflow_id)
            .await?
            .map(|record| self.replace_definition_if_activated(record)))
    }

    async fn get_latest(
        &self,
        scope: &Scope,
        workflow_id: &str,
    ) -> Result<Option<StoredWorkflowVersion>, PortStorageError> {
        Ok(self
            .inner
            .get_latest(scope, workflow_id)
            .await?
            .map(|record| self.replace_definition_if_activated(record)))
    }

    async fn list(
        &self,
        scope: &Scope,
        workflow_id: &str,
    ) -> Result<Vec<StoredWorkflowVersion>, PortStorageError> {
        Ok(self
            .inner
            .list(scope, workflow_id)
            .await?
            .into_iter()
            .map(|record| self.replace_definition_if_activated(record))
            .collect())
    }
}

pub(crate) struct PortHandles {
    pub(crate) runtime: exact_runtime::RuntimeFixture,
    /// Durable control-queue outbox (non-consuming `snapshot()` for
    /// asserting enqueued Start/Cancel rows).
    pub control_queue: InMemoryControlQueue,
    exec_store: InMemoryExecutionStore,
    journal: nebula_storage::inmem::InMemoryJournalReader,
    workflow_store: nebula_storage::inmem::InMemoryWorkflowStore,
    workflow_versions: CorruptibleWorkflowVersionStore,
}

impl PortHandles {
    pub(crate) fn operation_ledger(&self) -> Arc<dyn nebula_storage_port::store::OperationLedger> {
        Arc::new(nebula_storage::inmem::InMemoryOperationLedger::new(
            &self.exec_store,
        ))
    }

    /// Iteration checkpoints fenced by this harness's execution leases.
    pub(crate) fn checkpoint_store(&self) -> Arc<dyn nebula_storage_port::store::CheckpointStore> {
        Arc::new(nebula_storage::inmem::InMemoryCheckpointStore::new(
            &self.exec_store,
        ))
    }

    /// Questions that the runs of this harness ask.
    pub(crate) fn question_store(&self) -> Arc<dyn nebula_storage_port::store::QuestionStore> {
        Arc::new(self.exec_store.question_store())
    }

    /// Workflow starts of a build that has `core.echo` in `echo_version` and
    /// shares the stores with the build of this harness.
    pub(crate) fn start_on_another_build(
        &self,
        echo_version: &'static str,
    ) -> Arc<nebula_engine::WorkflowStartService> {
        exact_runtime::start_on_another_build(
            &self.workflow_store,
            Arc::new(self.workflow_versions.clone()),
            &self.exec_store,
            echo_version,
        )
    }

    /// Update the server behind `state`: from now on it is a build that has
    /// `core.echo` and `core.letter` in `version`, on the same stores.
    pub(crate) fn update_server(&self, state: &mut AppState, version: &'static str) {
        let (activation, start) = exact_runtime::another_build(
            &self.workflow_store,
            Arc::new(self.workflow_versions.clone()),
            &self.exec_store,
            version,
        );
        state.workflow_activation = Some(activation);
        state.workflow_start = Some(start);
    }

    /// What a build that has `core.echo` in `echo_version` says about the
    /// executions of this harness.
    pub(crate) fn carry_over_on_another_build(
        &self,
        echo_version: &'static str,
    ) -> Arc<nebula_engine::ExecutionCarryOverService> {
        exact_runtime::carry_over_on_another_build(
            Arc::new(self.workflow_versions.clone()),
            &self.exec_store,
            echo_version,
        )
    }

    /// `state` with the workflows of a build of the test's own, on the stores of
    /// this harness.
    pub(crate) fn with_build(
        &self,
        state: AppState,
        registry: Arc<nebula_plugin::FrozenPluginRegistry>,
        resolver: Arc<dyn nebula_engine::ExecutionBindingResolver>,
    ) -> AppState {
        let (activation, start) = exact_runtime::services_of(
            registry,
            &self.workflow_store,
            Arc::new(self.workflow_versions.clone()),
            &self.exec_store,
        );
        state
            .with_workflow_activation(Arc::new(
                activation.with_binding_resolver(Arc::clone(&resolver)),
            ))
            .with_workflow_start(Arc::new(start.with_binding_resolver(resolver)))
    }

    pub(crate) fn replace_activated_definition(&self, definition: serde_json::Value) {
        self.workflow_versions
            .replace_activated_definition(Some(definition));
    }

    /// Read what an activation stored after
    /// [`replace_activated_definition`](Self::replace_activated_definition).
    pub(crate) fn keep_activated_definition(&self) {
        self.workflow_versions.replace_activated_definition(None);
    }
}

/// The single tenant scope this harness operates under — exactly the
/// scope the API derives from a request to `/orgs/{TEST_ORG}/
/// workspaces/{TEST_WS}/…`.
///
/// `AppState` stores raw, undecorated port handles and each accessor
/// applies the per-request `&Scope` that `request_scope(&TenantContext)`
/// projects, i.e. `Scope::new(workspace_id, org_id)`. Tests seed rows
/// directly under this scope (`seed_*`) and the engine seam binds its
/// store handles to it (see `engine_seam`), so harness writes, engine
/// writes, and API reads all key on the same `(TEST_WS, TEST_ORG)`
/// tuple. The engine threads the real per-message tenant scope through
/// `resume_execution`; the request-scope-bound decorator the seam wraps
/// the stores in binds those calls to the request scope.
pub(crate) fn port_scope() -> Scope {
    Scope::new(TEST_WS, TEST_ORG)
}

/// Populated action and plugin catalogs (`core.echo` in plugin `core`) for
/// `AppState::with_action_registry` / `with_plugin_registry`.
pub(crate) fn catalog_registries() -> (
    Arc<nebula_engine::ActionRegistry>,
    Arc<tokio::sync::RwLock<nebula_plugin::PluginRegistry>>,
) {
    exact_runtime::catalog()
}

pub(crate) async fn activate_workflow_for_start(state: &AppState, workflow_id: &str) {
    let scope = port_scope();
    let version = state
        .workflow_version_store
        .get_published(&scope, workflow_id)
        .await
        .unwrap()
        .unwrap();
    let definition = serde_json::from_str(&version.definition.to_string()).unwrap();
    let row = state
        .workflow_store
        .get(&scope, workflow_id)
        .await
        .unwrap()
        .unwrap();
    state
        .workflow_activation
        .as_ref()
        .unwrap()
        .activate(
            &scope,
            workflow_id.parse().unwrap(),
            row.version,
            definition,
        )
        .await
        .unwrap();
}

/// Widen a short test label into the fixed 16-byte `ControlConsumer`
/// processor id. Explicit padding at the test boundary — the production
/// type is `[u8; 16]` so distinct workers can no longer silently
/// fence-collapse.
pub(crate) fn proc16(label: &[u8]) -> [u8; 16] {
    let mut id = [0u8; 16];
    let n = label.len().min(16);
    id[..n].copy_from_slice(&label[..n]);
    id
}

impl PortHandles {
    pub(crate) async fn assert_no_materialized_starts(&self) {
        use nebula_storage_port::store::ExecutionStore;
        assert_eq!(self.exec_store.count(&port_scope(), None).await.unwrap(), 0);
        assert!(self.control_queue.snapshot().is_empty());
    }
    /// Seed an execution row directly (port equivalent of the old
    /// `state.execution_repo.create(id, workflow_id, state_json)`).
    pub(crate) async fn seed_execution(
        &self,
        execution_id: nebula_core::ExecutionId,
        workflow_id: nebula_core::WorkflowId,
        state_json: serde_json::Value,
    ) {
        use nebula_storage_port::store::ExecutionStore;
        ExecutionStore::create(
            &self.exec_store,
            &port_scope(),
            &execution_id.to_string(),
            &workflow_id.to_string(),
            state_json,
        )
        .await
        .expect("seed_execution: port create must succeed");
    }

    /// Seed a workflow definition directly (port equivalent of the old
    /// `state.workflow_repo.save(id, 0, definition)`): a workflow row at
    /// version 1 plus a published version record #1 — exactly what
    /// `AppState::workflow_save(version == 0)` performs, so the activate
    /// / get-by-id handlers resolve the definition identically.
    pub(crate) async fn seed_workflow(
        &self,
        workflow_id: nebula_core::WorkflowId,
        definition: serde_json::Value,
    ) {
        use nebula_storage_port::store::{WorkflowStore, WorkflowVersionStore};
        let scope = port_scope();
        let id_str = workflow_id.to_string();
        WorkflowStore::create(
            &self.workflow_store,
            &scope,
            nebula_storage_port::dto::WorkflowRecord {
                id: id_str.clone(),
                scope: scope.clone(),
                version: 1,
                slug: id_str.clone(),
            },
        )
        .await
        .expect("seed_workflow: port workflow create must succeed");
        WorkflowVersionStore::create(
            &self.workflow_versions,
            &scope,
            nebula_storage_port::dto::WorkflowVersionRecord {
                activation: None,
                workflow_id: id_str,
                number: 1,
                published: true,
                pinned: false,
                definition,
            },
        )
        .await
        .expect("seed_workflow: port version create must succeed");
    }

    /// Read the persisted `(version, state_json)` for an execution (port
    /// equivalent of the old `state.execution_repo.get_state(id)`).
    pub(crate) async fn execution_state(
        &self,
        execution_id: nebula_core::ExecutionId,
    ) -> Option<(u64, serde_json::Value)> {
        use nebula_storage_port::store::ExecutionStore;
        ExecutionStore::get(&self.exec_store, &port_scope(), &execution_id.to_string())
            .await
            .expect("execution_state: port get must not error")
            .map(|r| (r.version, r.state))
    }

    /// Ids of every execution in the placeholder scope, any status (the port
    /// id form is the canonical string, not a typed `ExecutionId`). Fixtures
    /// stay far below one history page.
    pub(crate) async fn executions_in_scope(&self) -> Vec<String> {
        self.executions_with(nebula_storage_port::ExecutionHistoryQuery::new())
            .await
    }

    /// Ids of the non-terminal executions in the placeholder scope, through
    /// the storage status filter.
    pub(crate) async fn active_executions(&self) -> Vec<String> {
        self.executions_with(
            nebula_storage_port::ExecutionHistoryQuery::new()
                .with_statuses(nebula_storage_port::ExecutionStatusSet::ACTIVE),
        )
        .await
    }

    async fn executions_with(
        &self,
        query: nebula_storage_port::ExecutionHistoryQuery,
    ) -> Vec<String> {
        use nebula_storage_port::store::ExecutionStore;
        let query = query.with_page_size(nebula_storage_port::ExecutionHistoryPageSize::MAX);
        let page = ExecutionStore::list_history(&self.exec_store, &port_scope(), &query)
            .await
            .expect("executions_in_scope: port list_history must not error");
        assert!(page.next_cursor.is_none(), "fixture exceeds one page");
        page.items.into_iter().map(|summary| summary.id).collect()
    }
}

/// Build an `AppState` whose execution / workflow / control-queue
/// surface is the scoped storage port, wired exactly as the composition
/// root does: the in-memory port adapters wrapped in the
/// `nebula-tenancy` scoping decorators (bound to the placeholder scope)
/// and passed straight to [`AppState::new`].
///
/// Returns the state plus a [`PortHandles`] bundle of raw (undecorated)
/// store handles that share state with the decorated ones inside
/// `AppState`. One shared execution-store core backs the control queue
/// and journal so a `commit`/`enqueue` is visible through every reader;
/// one workflow-version store instance is shared between the
/// workflow-CRUD path and the resume/definition path so a version
/// published via the workflow handlers is readable through the
/// execution accessor.
///
/// When `with_credential_port` is `true`, the credential catalog/form
/// read-model is wired; when `false`, type discovery remains unavailable.
/// Mutation validation always belongs to the credential controller/service
/// and is independent of this read-model capability.
/// 32 `0x42` bytes, base64 — a valid AES-256 key fixture (mirrors the
/// factory dev key). Not a secret: a fixed test constant.
pub(crate) const TEST_CRED_KEY_B64: &str = "QkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkI=";

async fn build_port_state_with(with_credential_port: bool) -> (AppState, PortHandles) {
    use nebula_storage::inmem::{
        InMemoryJournalReader, InMemoryNodeResultStore, InMemoryWorkflowStore,
        InMemoryWorkflowVersionStore,
    };
    let exec_store = InMemoryExecutionStore::new();
    let control_queue = InMemoryControlQueue::new(&exec_store);
    let journal = InMemoryJournalReader::new(&exec_store);
    let node_results = InMemoryNodeResultStore::new();
    let stored_workflow_versions = InMemoryWorkflowVersionStore::new();
    let workflow_store =
        InMemoryWorkflowStore::new_with_versions(&stored_workflow_versions, &exec_store);
    let workflow_versions = CorruptibleWorkflowVersionStore::new(stored_workflow_versions);

    let api_config = ApiConfig::for_test();

    let (activation, start, runtime) = exact_runtime::services(
        &workflow_store,
        Arc::new(workflow_versions.clone()),
        &exec_store,
    );

    // Raw (undecorated) port handles: the `AppState` accessors apply the
    // per-request tenant scope at call time. `PortHandles` keeps clones of
    // the same raw stores so `seed_*` writes are visible through the
    // accessors (the engine seam + direct seeds all use `port_scope()`).
    let state = AppState::new(
        Arc::new(workflow_store.clone()),
        Arc::new(workflow_versions.clone()),
        Arc::new(exec_store.clone()),
        Arc::new(node_results),
        Arc::new(journal.clone()),
        Arc::new(control_queue.clone()),
        Arc::new(InMemoryStartAcceptanceStore::new(&exec_store)),
        Arc::new(nebula_storage::inmem::InMemoryTurnHandoff::new(&exec_store)),
        Arc::new(InMemoryStartAcceptanceStore::new(&exec_store)),
        api_config.jwt_secret,
    )
    .with_workflow_activation(activation)
    .with_workflow_start(start)
    .with_question_store(Arc::new(exec_store.question_store()))
    .with_org_resolver(Arc::new(TestOrgResolver))
    .with_workspace_resolver(Arc::new(TestWorkspaceResolver))
    .with_insecure_tenant_rbac_bypass_for_tests();

    // A composed CredentialService is always wired with the first-party type
    // set. The schema port is conditional because catalog availability is an
    // independent read-model capability, not mutation authority.
    let state = state.with_credential_gateway(
        nebula_api::ports::credential_command::test_gateway_from_service(
            memory_credential_service().await,
        ),
    );
    let state = if with_credential_port {
        let port = nebula_api::ports::credential_schema_registry::try_default_registry_port()
            .expect("first-party registry composes");
        state.with_credential_schema(port)
    } else {
        state
    };

    (
        state,
        PortHandles {
            runtime,
            control_queue,
            exec_store,
            journal,
            workflow_store,
            workflow_versions,
        },
    )
}

/// A credential service over a store of its own.
pub(crate) async fn memory_credential_service() -> Arc<nebula_credential::CredentialService> {
    let key = nebula_storage::credential::EnvKeyProvider::from_base64(TEST_CRED_KEY_B64)
        .expect("valid 32-byte AES key fixture");
    nebula_api::ports::credential_service_factory::with_memory_store(Arc::new(key))
        .await
        .expect("credential service composes")
}

/// Build a port-wired `AppState` with the credential catalog read-model.
async fn build_port_state() -> (AppState, PortHandles) {
    build_port_state_with(true).await
}

/// Build a port-wired `AppState` for harnesses whose focus is auth /
/// membership / control-plane wiring rather than storage rows: every
/// store is an in-memory port adapter wrapped in the `nebula-tenancy`
/// scoping decorator (bound to [`port_scope`]) and passed to
/// [`AppState::new`], plus the slug resolvers (`TestOrgResolver` /
/// `TestWorkspaceResolver`) every harness needs. **No** credential-schema
/// port and no auth/membership store are wired — the caller layers the
/// `.with_*` it needs (`me_support` adds the auth backend; `org_support`
/// adds the membership store). Synchronous: port-store construction has
/// no `.await`, so the sync `create_*_without_*` harnesses can call this
/// directly.
pub(crate) fn build_me_state() -> AppState {
    use nebula_storage::inmem::{
        InMemoryJournalReader, InMemoryNodeResultStore, InMemoryWorkflowStore,
        InMemoryWorkflowVersionStore,
    };
    let exec_store = InMemoryExecutionStore::new();
    let control_queue = InMemoryControlQueue::new(&exec_store);
    let journal = InMemoryJournalReader::new(&exec_store);
    let node_results = InMemoryNodeResultStore::new();
    let workflow_versions = InMemoryWorkflowVersionStore::new();
    let workflow_store = InMemoryWorkflowStore::new_with_versions(&workflow_versions, &exec_store);

    let api_config = ApiConfig::for_test();

    // Raw (undecorated) port handles — the `AppState` accessors apply the
    // per-request tenant scope at call time.
    AppState::new(
        Arc::new(workflow_store),
        Arc::new(workflow_versions),
        Arc::new(exec_store.clone()),
        Arc::new(node_results),
        Arc::new(journal),
        Arc::new(control_queue),
        Arc::new(InMemoryStartAcceptanceStore::new(&exec_store)),
        Arc::new(nebula_storage::inmem::InMemoryTurnHandoff::new(&exec_store)),
        Arc::new(InMemoryStartAcceptanceStore::new(&exec_store)),
        api_config.jwt_secret,
    )
    .with_org_resolver(Arc::new(TestOrgResolver))
    .with_workspace_resolver(Arc::new(TestWorkspaceResolver))
}

/// Create an `AppState` plus a handle to the durable control queue so
/// tests can inspect the outbox via its non-consuming `snapshot()`.
pub(crate) async fn create_state_with_queue() -> (AppState, InMemoryControlQueue) {
    let (state, handles) = build_port_state().await;
    (state, handles.control_queue)
}

/// Alias for [`create_state_with_queue`], preserving the name used by
/// `integration_tests.rs` callers so no test body needs to change.
pub(crate) async fn create_test_state_with_queue() -> (AppState, InMemoryControlQueue) {
    create_state_with_queue().await
}

/// Like [`create_state_with_queue`] but also returns the [`PortHandles`]
/// bundle so a test can seed execution / workflow rows directly (the
/// port equivalent of the old `state.execution_repo` /
/// `state.workflow_repo` direct access).
pub(crate) async fn create_state_with_port_handles() -> (AppState, PortHandles) {
    build_port_state().await
}

/// Persist a canonical snapshot and its matching listing projection under a lease.
pub(crate) async fn persist_execution_snapshot(
    store: &dyn nebula_storage_port::store::ExecutionStore,
    snapshot: &nebula_execution::ExecutionState,
) {
    use nebula_storage_port::{ExecutionListing, TransitionBatch, TransitionOutcome};
    let scope = port_scope();
    let id = snapshot.execution_id.to_string();
    let initial =
        nebula_execution::ExecutionState::new(snapshot.execution_id, snapshot.workflow_id, &[]);
    store
        .create(
            &scope,
            &id,
            &snapshot.workflow_id.to_string(),
            serde_json::to_value(initial).unwrap(),
        )
        .await
        .unwrap();
    let record = store.get(&scope, &id).await.unwrap().unwrap();
    let token = store
        .acquire_lease(
            &scope,
            &id,
            "inspection-test",
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    let listing = ExecutionListing::new(
        snapshot.status.to_string().parse().unwrap(),
        snapshot.started_at,
        snapshot.completed_at,
    );
    let outcome = store
        .commit(TransitionBatch::new(
            scope.clone(),
            &id,
            record.version,
            token,
            serde_json::to_value(snapshot).unwrap(),
            listing,
        ))
        .await
        .unwrap();
    assert!(matches!(outcome, TransitionOutcome::Applied { .. }));
    assert!(store.release_lease(&scope, &id, token).await.unwrap());
}

/// A question that a run asks and waits for.
pub(crate) struct AskedQuestion {
    pub(crate) id: nebula_core::QuestionId,
    pub(crate) execution_id: nebula_core::ExecutionId,
    pub(crate) workflow_id: nebula_core::WorkflowId,
}

/// Leave a run waiting for the answer to `Pay?`. Its node `ask` asked `age`
/// ago, and the question is open for an hour.
pub(crate) async fn ask_question(
    store: &dyn nebula_storage_port::store::ExecutionStore,
    audience: nebula_storage_port::dto::QuestionAudience,
    age: std::time::Duration,
) -> AskedQuestion {
    let body = serde_json::json!({
        "text": "Pay?",
        "details": "Invoice 17\nACME",
        "choices": [
            {"port": "yes", "label": "Pay"},
            {"port": "no", "label": "Do not pay", "needs_comment": true},
        ],
    });
    ask_question_with(store, audience, age, body).await
}

/// [`ask_question`] with a question of one's own.
pub(crate) async fn ask_question_with(
    store: &dyn nebula_storage_port::store::ExecutionStore,
    audience: nebula_storage_port::dto::QuestionAudience,
    age: std::time::Duration,
    body: serde_json::Value,
) -> AskedQuestion {
    use nebula_storage_port::{
        ExecutionListing, ExecutionListingStatus, MicrosInstant, TransitionBatch,
        TransitionOutcome, dto::NewQuestion,
    };
    const HOUR: std::time::Duration = std::time::Duration::from_hours(1);
    let scope = port_scope();
    let asked = AskedQuestion {
        id: nebula_core::QuestionId::new(),
        execution_id: nebula_core::ExecutionId::new(),
        workflow_id: nebula_core::WorkflowId::new(),
    };
    let run = asked.execution_id.to_string();
    store
        .create(
            &scope,
            &run,
            &asked.workflow_id.to_string(),
            serde_json::json!({}),
        )
        .await
        .unwrap();
    let lease = store
        .acquire_lease(&scope, &run, "question-test", HOUR)
        .await
        .unwrap()
        .unwrap();
    let asked_at = chrono::Utc::now() - age;
    let question = NewQuestion::new(
        asked.id,
        "ask",
        body,
        audience,
        MicrosInstant::floor(asked_at),
        Some(MicrosInstant::floor(asked_at + HOUR)),
    )
    .unwrap();
    let batch = TransitionBatch::new(
        scope.clone(),
        &run,
        0,
        lease,
        serde_json::json!({"status": "paused"}),
        ExecutionListing::new(
            ExecutionListingStatus::Paused,
            Some(chrono::Utc::now()),
            None,
        ),
    )
    .with_questions(vec![question]);
    let outcome = store.commit(batch).await.unwrap();
    assert!(matches!(outcome, TransitionOutcome::Applied { .. }));
    assert!(store.release_lease(&scope, &run, lease).await.unwrap());
    asked
}

/// Create an `AppState` wired through the scoped storage port, returning
/// the state and the raw `InMemoryControlQueue` handle. This is the
/// canonical integration seam-knife wiring; the asserted invariants are unchanged
/// from the pre-port path (see this file's header).
pub(crate) async fn create_state_with_port_queue() -> (AppState, InMemoryControlQueue) {
    create_state_with_queue().await
}

/// Same as [`create_state_with_queue`] but with **no** credential catalog
/// port wired. Authenticated mutations remain available through their
/// controller; catalog endpoints return an honest 503.
pub(crate) async fn create_state_with_queue_no_credential_port() -> (AppState, InMemoryControlQueue)
{
    let (state, handles) = build_port_state_with(false).await;
    (state, handles.control_queue)
}

// ── `me/*` end-to-end harness (Phase 2) ──────────────────────────────────────
//
// Builds an `AppState` wired with a real `InMemoryAuthBackend` (the
// honest capability-honest production-quality Plane-A backend — Argon2id / RFC 6238
// TOTP / SHA-256 PAT lookup), registers one user, and hands back a JWT
// whose `sub` is that user's real `UserId`. The auth middleware's JWT
// path parses `sub` via `UserId::from_str` → `Principal::User`, so the
// full middleware → handler → `AuthBackend` port path is exercised
// end-to-end against a real backend (not a mock).

pub(crate) mod me_support {
    use std::{str::FromStr, sync::Arc};

    use nebula_api::{
        AppState,
        domain::{
            auth::backend::{AuthBackend, InMemoryAuthBackend, SignupRequest, dto::SecretString},
            org::InMemoryMembershipStore,
        },
    };
    use nebula_core::{OrgRole, Principal, UserId};

    use super::{TEST_JWT_SECRET, TEST_ORG, build_me_state};

    /// A registered user plus a JWT that authenticates *as that user*.
    pub(crate) struct MeUser {
        /// `user_<ULID>` string form (the JWT `sub`).
        pub(crate) user_id: String,
        /// Lowercased email used at registration.
        pub(crate) email: String,
        /// Bearer JWT whose `sub` is [`Self::user_id`].
        pub(crate) jwt: String,
    }

    /// Mint a JWT signed with [`TEST_JWT_SECRET`] for an explicit subject.
    pub(crate) fn jwt_for(subject: &str) -> String {
        use jsonwebtoken::{EncodingKey, Header, encode};
        use serde::{Deserialize, Serialize};

        #[derive(Debug, Serialize, Deserialize)]
        struct Claims {
            sub: String,
            exp: u64,
            iat: u64,
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        encode(
            &Header::default(),
            &Claims {
                sub: subject.to_owned(),
                exp: now + 3600,
                iat: now,
            },
            &EncodingKey::from_secret(TEST_JWT_SECRET.as_bytes()).expect("non-empty HMAC secret"),
        )
        .unwrap()
    }

    /// Build an `AppState` wired with a real `InMemoryAuthBackend` **and**
    /// a real shared `InMemoryMembershipStore` seeded so the registered
    /// user is an `OrgMember` of exactly **one** org (`TEST_ORG`). Returns
    /// the state, the typed backend handle (for white-box assertions), and
    /// the user.
    ///
    /// The membership store is wired so the Phase-3 `orgs_count` /
    /// `list_my_orgs` graduations are exercised against a *real* count
    /// (not the honest-absent degradation). `/me/*` routes are **not**
    /// behind `rbac_middleware` (only auth + csrf — see `domain/mod.rs`),
    /// so seeding a membership store does not change any other `me/*`
    /// behaviour; it only feeds the two membership-backed reads.
    pub(crate) async fn create_me_state() -> (AppState, Arc<InMemoryAuthBackend>, MeUser) {
        let backend = Arc::new(InMemoryAuthBackend::new());
        let email = "me-e2e@nebula.dev".to_owned();
        let profile = backend
            .register_user(SignupRequest {
                email: email.clone(),
                password: SecretString::new("hunter22".to_owned()),
                display_name: "Me E2E".to_owned(),
            })
            .await
            .expect("register seed user");

        // Seed the registered user as a member of one org so the
        // membership-backed `me` reads return a real value.
        let seed_uid = UserId::from_str(&profile.user_id).expect("registered user id parses");
        let membership = InMemoryMembershipStore::seeded(
            TEST_ORG.parse().expect("valid test org id"),
            Principal::User(seed_uid),
            OrgRole::OrgMember,
        )
        .into_arc();

        let backend_dyn: Arc<dyn AuthBackend> = Arc::clone(&backend) as _;
        let membership_dyn: Arc<dyn nebula_api::state::MembershipStore> =
            Arc::clone(&membership) as _;
        let state = build_me_state()
            .with_auth_backend(backend_dyn)
            .with_membership_store(membership_dyn);

        let jwt = jwt_for(&profile.user_id);
        let user = MeUser {
            user_id: profile.user_id,
            email,
            jwt,
        };
        (state, backend, user)
    }

    /// Build an `AppState` whose `auth_backend` port is **absent** (for the
    /// honest 503 port-absent path). The JWT still parses to a `User`
    /// principal so the request reaches the handler, where the missing
    /// port is detected.
    pub(crate) fn create_me_state_without_backend() -> (AppState, String) {
        // `auth_backend` deliberately left unset (the honest 503
        // port-absent path). `build_me_state` already wires the slug
        // resolvers.
        let state = build_me_state();
        // A syntactically valid UserId so the JWT path yields
        // `Principal::User` and the request reaches the handler body.
        let jwt = jwt_for(&UserId::new().to_string());
        (state, jwt)
    }
}

// ── `org/*` member-management end-to-end harness (Phase 3) ───────────────────
//
// Builds an `AppState` whose `membership_store` is the real shared
// `InMemoryMembershipStore` (the SAME `Arc` `rbac_middleware` consults).
// Wiring a membership store ACTIVATES RBAC enforcement, so this builder is
// used ONLY by `org_e2e.rs` — it MUST NOT be added to
// `create_state_with_queue` / `create_me_state` (those power knife / me /
// idempotency / etc. and would regress to RBAC-404 with no seeded role).
//
// The org routes' JWT auth path turns the JWT `sub` into
// `Principal::User(UserId::from_str(sub))` *without* consulting any auth
// backend, so this harness needs no `AuthBackend` — only the seeded
// membership store + the slug resolvers (`TestOrgResolver` maps every
// slug to `TEST_ORG`).

pub(crate) mod org_support {
    use std::sync::Arc;

    use nebula_api::{AppState, domain::org::InMemoryMembershipStore};
    use nebula_core::{OrgRole, Principal, UserId};

    use super::{TEST_ORG, build_me_state, me_support::jwt_for};

    /// A principal with a known org role plus a JWT authenticating as it.
    pub(crate) struct OrgActor {
        /// `usr_<ULID>` string form (the JWT `sub`).
        pub(crate) user_id: String,
        /// The resolved principal (what RBAC + handlers see).
        pub(crate) principal: Principal,
        /// Bearer JWT whose `sub` is [`Self::user_id`].
        pub(crate) jwt: String,
    }

    impl OrgActor {
        /// Mint a fresh user principal (not yet a member of any org).
        pub(crate) fn new_user() -> Self {
            let uid = UserId::new();
            let user_id = uid.to_string();
            let jwt = jwt_for(&user_id);
            Self {
                user_id,
                principal: Principal::User(uid),
                jwt,
            }
        }
    }

    /// Build an `AppState` whose shared `InMemoryMembershipStore` is seeded
    /// with one **org admin** on `TEST_ORG`, plus the typed store handle
    /// (for white-box assertions) and the seeded-admin actor.
    ///
    /// `OrgAdmin` (not `OrgOwner`) is the default seed so the abuse tests
    /// can exercise both "admin cannot grant owner" (role-clamp) and the
    /// admin-level happy paths; tests that need an owner seed explicitly
    /// via [`seed_member`].
    pub(crate) fn create_org_state() -> (AppState, Arc<InMemoryMembershipStore>, OrgActor) {
        create_org_state_with_role(OrgRole::OrgAdmin)
    }

    /// Like [`create_org_state`] but the seeded actor gets `role`.
    pub(crate) fn create_org_state_with_role(
        role: OrgRole,
    ) -> (AppState, Arc<InMemoryMembershipStore>, OrgActor) {
        let admin = OrgActor::new_user();
        let org_id = TEST_ORG.parse().expect("valid test org id");
        let store =
            InMemoryMembershipStore::seeded(org_id, admin.principal.clone(), role).into_arc();
        let store_dyn: Arc<dyn nebula_api::state::MembershipStore> = Arc::clone(&store) as _;

        // `build_me_state` already wires the slug resolvers; this harness
        // adds the seeded membership store (which activates RBAC).
        let state = build_me_state().with_membership_store(store_dyn);

        (state, store, admin)
    }

    /// Seed an additional member directly into the shared store (bypasses
    /// the handler authz gate — fixture setup, not a request path).
    pub(crate) async fn seed_member(
        store: &InMemoryMembershipStore,
        principal: Principal,
        role: OrgRole,
    ) {
        let org_id = TEST_ORG.parse().expect("valid test org id");
        store.seed_for_test(org_id, principal, role).await;
    }

    /// Build an `AppState` whose `membership_store` is **absent** (`None`)
    /// — the exact shape `apps/server::compose::default_state` produces
    /// for org routes in the un-provisioned default binary (PR #671 P1
    /// fix: no auto-seed → no RBAC deadlock).
    ///
    /// With no store wired, `rbac_middleware`'s `is_some()` guard stays
    /// inert (the request is NOT 404'd — it reaches the handler), and the
    /// org member handler's port-absent path returns an honest 503
    /// (mirrors `me_support::create_me_state_without_backend` for the
    /// `auth_backend`-absent case). Returns the state plus a JWT whose
    /// `sub` resolves to a `Principal::User` so the request body is
    /// actually exercised.
    pub(crate) fn create_org_state_without_store() -> (AppState, String) {
        // No `.with_membership_store(...)` — exactly the default binary.
        // `build_me_state` already wires the slug resolvers.
        let state = build_me_state();
        let jwt = jwt_for(&UserId::new().to_string());
        (state, jwt)
    }
}

// ── Orchestration-absent control queue (integration seam step 6) ─────────────────────

/// A scoped control-queue port whose `enqueue` always fails — simulates
/// the "orchestration backend unavailable" scenario (integration seam step 6).
/// `StorageError::Internal` is the sentinel `cancel_execution` /
/// `terminate_execution` map to `ApiError::ServiceUnavailable` → HTTP 503.
#[derive(Debug)]
pub(crate) struct AlwaysFailControlQueue;

#[async_trait::async_trait]
impl nebula_storage_port::store::ControlQueue for AlwaysFailControlQueue {
    async fn claim_pending_for_flavor(
        &self,
        processor: &[u8; 16],
        batch_size: u32,
        _: nebula_core::WorkerFlavorRevisionId,
    ) -> Result<Vec<nebula_storage_port::store::ControlClaim>, nebula_storage_port::StorageError>
    {
        self.claim_pending(processor, batch_size).await
    }
    async fn claim_pending_interrupts_for_flavor(
        &self,
        processor: &[u8; 16],
        batch_size: u32,
        _: nebula_core::WorkerFlavorRevisionId,
    ) -> Result<Vec<nebula_storage_port::store::ControlClaim>, nebula_storage_port::StorageError>
    {
        self.claim_pending(processor, batch_size).await
    }
    async fn enqueue(
        &self,
        _msg: &nebula_storage_port::dto::ControlMsg,
    ) -> Result<(), nebula_storage_port::StorageError> {
        Err(nebula_storage_port::StorageError::Internal(
            "control queue backend unavailable (simulated)".to_string(),
        ))
    }

    async fn claim_pending(
        &self,
        _processor: &[u8; 16],
        _batch_size: u32,
    ) -> Result<Vec<nebula_storage_port::store::ControlClaim>, nebula_storage_port::StorageError>
    {
        Ok(vec![])
    }

    async fn mark_completed(
        &self,
        _claim: &nebula_storage_port::store::ControlClaimToken,
    ) -> Result<(), nebula_storage_port::StorageError> {
        Ok(())
    }

    async fn mark_failed(
        &self,
        _claim: &nebula_storage_port::store::ControlClaimToken,
        _error: &str,
    ) -> Result<(), nebula_storage_port::StorageError> {
        Ok(())
    }

    async fn release_claim(
        &self,
        _claim: &nebula_storage_port::store::ControlClaimToken,
    ) -> Result<(), nebula_storage_port::StorageError> {
        Ok(())
    }

    async fn reclaim_stuck(
        &self,
        _reclaim_after: std::time::Duration,
        _max_reclaim_count: u32,
    ) -> Result<nebula_storage_port::store::ReclaimOutcome, nebula_storage_port::StorageError> {
        Ok(nebula_storage_port::store::ReclaimOutcome::default())
    }

    async fn cleanup(
        &self,
        _retention: std::time::Duration,
    ) -> Result<u64, nebula_storage_port::StorageError> {
        Ok(0)
    }
}

/// Create an `AppState` wired through the storage port whose **control
/// queue** always fails on `enqueue` (integration seam step 6). Every other
/// store is the normal in-memory port adapter behind its `nebula-tenancy`
/// scoping decorator — only the control queue is the always-fail double.
///
/// Returns the state plus the raw (undecorated) [`InMemoryExecutionStore`]
/// so the integration seam step-6 test can seed a running execution row directly under
/// [`port_scope`] before asserting the enqueue-fails-503 path. The store is
/// `Clone` over an `Arc<Mutex<…>>`, so the returned handle shares state
/// with the scoping-decorated one inside `AppState`.
pub(crate) async fn create_state_with_failing_queue() -> (AppState, InMemoryExecutionStore) {
    use nebula_storage::inmem::{
        InMemoryJournalReader, InMemoryNodeResultStore, InMemoryWorkflowStore,
        InMemoryWorkflowVersionStore,
    };
    let exec_store = InMemoryExecutionStore::new();
    let journal = InMemoryJournalReader::new(&exec_store);
    let node_results = InMemoryNodeResultStore::new();
    let workflow_versions = InMemoryWorkflowVersionStore::new();
    let workflow_store = InMemoryWorkflowStore::new_with_versions(&workflow_versions, &exec_store);

    let api_config = ApiConfig::for_test();

    // Raw (undecorated) port handles; the always-failing control queue is
    // wired directly so the enqueue-fails-503 path is asserted regardless
    // of the per-request scope the `AppState` accessors apply.
    let state = AppState::new(
        Arc::new(workflow_store),
        Arc::new(workflow_versions),
        Arc::new(exec_store.clone()),
        Arc::new(node_results),
        Arc::new(journal),
        Arc::new(AlwaysFailControlQueue),
        Arc::new(InMemoryStartAcceptanceStore::new(&exec_store)),
        Arc::new(nebula_storage::inmem::InMemoryTurnHandoff::new(&exec_store)),
        Arc::new(InMemoryStartAcceptanceStore::new(&exec_store)),
        api_config.jwt_secret,
    )
    .with_org_resolver(Arc::new(TestOrgResolver))
    .with_workspace_resolver(Arc::new(TestWorkspaceResolver))
    .with_insecure_tenant_rbac_bypass_for_tests();

    (state, exec_store)
}

// ── Engine seam harness for a control request racing a running handler ───────
//
// Shared manually composed engine-consumer wiring for the durable-control-plane seam
// tests. The producer half (API enqueues `Cancel` / `Terminate`) is
// asserted per-test. This harness starts a long-running, cooperatively
// cancellable node through a real `WorkflowEngine` + `ControlConsumer` +
// `EngineControlDispatch` over the same in-memory repos the API writes to.
// It exposes a handler-start signal only. It deliberately has no handler-exit
// oracle, so a terminal row written by the API cannot prove downstream
// interruption.
//
// `knife.rs::knife_step5_api_persists_terminal_cancel_control_intent_while_handler_runs`
// and
// `execution_terminate_e2e.rs::terminate_persists_terminal_state_and_control_intent_while_handler_runs`
// both source the wiring here so they differ ONLY in the final HTTP call
// (DELETE-cancel vs POST-terminate) and the command/terminal assertion.
// The wiring (action key `"slow"`, `InProcessRunner`, `ActionRuntime`,
// `EngineControlDispatch`, `ControlConsumer` with a 10ms poll interval and
// the `b"knife-a3"` processor id) matches the engine-consumer harness shape
// expected by the seam tests.

pub(crate) mod engine_seam {
    use std::{sync::Arc, time::Duration};

    use nebula_api::AppState;
    use nebula_engine::{
        ActionRegistry, ActionRuntime, ControlConsumer, DataPassingPolicy, EngineControlDispatch,
        InProcessRunner, WorkflowEngine,
    };
    use nebula_tenancy::{
        ScopedExecutionJournalReader, ScopedExecutionStore, ScopedNodeResultStore,
    };
    use nebula_workflow::{
        CURRENT_SCHEMA_VERSION, Connection, NodeDefinition, Version, WorkflowConfig,
        WorkflowDefinition,
    };
    use tokio::task::JoinHandle;
    use tokio_util::sync::CancellationToken;

    /// A `slow` action with a cooperative cancellation branch.
    ///
    /// The shared harness exposes only the `started` notification. Its API
    /// tests do not observe which branch exits, so their terminal-row
    /// assertions prove producer persistence rather than handler interruption.
    #[derive(Debug)]
    pub(crate) struct SlowAction {
        pub(crate) started: Arc<tokio::sync::Notify>,
    }

    impl nebula_action::action::Action for SlowAction {
        const KEY: &'static str = "core.slow";
        type Input = serde_json::Value;
        type Output = serde_json::Value;

        fn metadata() -> nebula_action::metadata::ActionMetadata {
            nebula_action::metadata::ActionMetadata::new(
                nebula_action::metadata_name!("SlowAction"),
                "static",
            )
            .with_effect_contract(nebula_action::effect::ActionEffectContract::ReadOnly)
        }
        fn dependencies() -> &'static nebula_core::Dependencies {
            static D: std::sync::OnceLock<nebula_core::Dependencies> = std::sync::OnceLock::new();
            D.get_or_init(nebula_core::Dependencies::new)
        }
    }
    impl nebula_action::stateless::StatelessAction for SlowAction {
        async fn execute(
            &self,
            input: <Self as nebula_action::action::Action>::Input,
            ctx: &(impl nebula_action::ActionContext + ?Sized),
        ) -> Result<
            nebula_action::result::ActionResult<<Self as nebula_action::action::Action>::Output>,
            nebula_action::ActionError,
        > {
            self.started.notify_one();
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(30)) => {
                    Ok(nebula_action::result::ActionResult::success(input))
                }
                () = ctx.cancellation().cancelled() => {
                    Err(nebula_action::ActionError::Cancelled)
                }
            }
        }
    }

    /// Persist a single-node workflow whose only node uses the `slow`
    /// action, returning its id. Mirrors the workflow the inline knife
    /// step-5 / terminate-e2e tests built by hand.
    pub(crate) async fn persist_slow_workflow(state: &AppState) -> nebula_core::WorkflowId {
        let workflow_id = nebula_core::WorkflowId::new();
        let now = chrono::Utc::now();
        let wf = WorkflowDefinition {
            id: workflow_id,
            name: "seam-slow".into(),
            description: None,
            version: Version::new(0, 1, 0),
            nodes: vec![
                NodeDefinition::new(nebula_core::node_key!("step"), "Step", "core", "slow")
                    .unwrap(),
            ],
            connections: Vec::<Connection>::new(),
            variables: std::collections::HashMap::new(),
            config: WorkflowConfig::default(),
            trigger_bindings: Vec::new(),
            tags: Vec::new(),
            created_at: now,
            updated_at: now,
            owner_id: None,
            ui_metadata: None,
            schema_version: CURRENT_SCHEMA_VERSION,
        };
        // Port equivalent of the old `state.workflow_repo.save(id, 0, def)`:
        // a workflow row at version 1 plus a published version record #1
        // through the scoped port handles on `AppState` (the tenancy
        // decorators substitute their bound scope, so the `port_scope()`
        // argument is immaterial — it only needs to be a valid `Scope`).
        let scope = super::port_scope();
        let id_str = workflow_id.to_string();
        state
            .workflow_store
            .create(
                &scope,
                nebula_storage_port::dto::WorkflowRecord {
                    id: id_str.clone(),
                    scope: scope.clone(),
                    version: 1,
                    slug: id_str.clone(),
                },
            )
            .await
            .unwrap();
        state
            .workflow_version_store
            .create(
                &scope,
                nebula_storage_port::dto::WorkflowVersionRecord {
                    activation: None,
                    workflow_id: id_str,
                    number: 1,
                    published: true,
                    pinned: false,
                    definition: serde_json::to_value(&wf).unwrap(),
                },
            )
            .await
            .unwrap();
        state
            .workflow_activation
            .as_ref()
            .unwrap()
            .activate(&scope, workflow_id, 1, wf)
            .await
            .unwrap();
        workflow_id
    }

    /// Handle to the spawned engine-consumer harness.
    ///
    /// Call [`EngineSeam::abort_unobserved_consumer`] after the producer
    /// assertions so the unobserved consumer task cannot leak across tests.
    pub(crate) struct EngineSeam {
        /// Notified the moment the `slow` node enters its `select {}` —
        /// proof that the consumer drained `Start` and the handler began, but
        /// not that a later control command interrupted it.
        pub(crate) slow_started: Arc<tokio::sync::Notify>,
        shutdown: CancellationToken,
        consumer_handle: JoinHandle<()>,
    }

    impl EngineSeam {
        /// Stop the test-only consumer without treating handler exit as evidence.
        pub(crate) async fn abort_unobserved_consumer(self) {
            self.shutdown.cancel();
            self.consumer_handle.abort();
            let _ = self.consumer_handle.await;
        }
    }

    /// Build the real `WorkflowEngine` + `ControlConsumer` +
    /// `EngineControlDispatch` over the shared in-memory repos and spawn the
    /// consumer so the slow handler can be observed as started before the
    /// control request. No completion signal is exposed for the later
    /// `Cancel` / `Terminate` command.
    ///
    /// Shared engine-consumer wiring for the seam tests: same action key
    /// (`"slow"`), `InProcessRunner`, `ActionRuntime`, 10ms poll interval,
    /// and the `b"knife-a3"` processor id.
    pub(crate) fn spawn_engine_consumer(
        state: &AppState,
        handles: &super::PortHandles,
    ) -> EngineSeam {
        let slow_started = Arc::clone(&handles.runtime.slow_started);
        let registry = Arc::new(ActionRegistry::new());

        let runner = Arc::new(InProcessRunner::new());
        let metrics = nebula_metrics::MetricsRegistry::new();
        let runtime = Arc::new(
            ActionRuntime::try_new(
                registry,
                runner,
                DataPassingPolicy::default(),
                metrics.clone(),
            )
            .unwrap(),
        );

        // `AppState` now stores **raw** port handles and applies the
        // per-request tenant scope in its accessors; the engine now
        // threads the real per-message tenant `Scope` through
        // `resume_execution` (the `engine_scope()` placeholder was
        // deleted). To keep the seam coherent the engine-side handles
        // are wrapped here in `nebula-tenancy` decorators bound to
        // `port_scope()` — the request scope the API derives and the
        // tests seed under. The decorator binds whatever the engine
        // passes to that scope, so engine writes, harness
        // `seed_*` writes, and API reads all key on the same tenant.
        // This is the decorator's intended composition-seam use (the
        // security primitive, bound correctly), not a shim. The
        // slow-node seam never checkpoints or replays, so a fresh
        // in-memory idempotency guard suffices for that `ExecutionStores`
        // field `AppState` does not expose; checkpoints share the
        // harness's execution store, whose leases fence them.
        let s = super::port_scope();
        let scoped_exec: Arc<dyn nebula_storage_port::store::ExecutionStore> = Arc::new(
            ScopedExecutionStore::new(Arc::clone(&state.execution_store), s.clone()),
        );
        let engine = Arc::new(
            WorkflowEngine::new(runtime, metrics)
                .unwrap()
                .with_plan_flavor_runtime(
                    Arc::clone(&handles.runtime.loader),
                    Arc::clone(&handles.runtime.registry),
                    state.start_acceptance_scoped(&s),
                )
                .with_execution_stores(nebula_engine::ExecutionStores {
                    execution: Arc::clone(&scoped_exec),
                    journal: Arc::new(ScopedExecutionJournalReader::new(
                        Arc::clone(&state.journal_reader),
                        s.clone(),
                    )),
                    node_results: Arc::new(ScopedNodeResultStore::new(
                        Arc::clone(&state.node_result_store),
                        s.clone(),
                    )),
                    checkpoints: handles.checkpoint_store(),
                    idempotency: Arc::new(nebula_storage::inmem::InMemoryIdempotencyGuard::new()),
                    resume_tokens: Arc::new(nebula_storage::InMemoryResumeTokenStore::standalone()),
                    questions: handles.question_store(),
                    operation_ledger: handles.operation_ledger(),
                    request_vault: Arc::new(
                        nebula_storage::request_vault::KeyringRequestVault::ephemeral(),
                    ),
                }),
        );

        let dispatch = Arc::new(EngineControlDispatch::new(
            Arc::clone(&engine),
            Arc::clone(&scoped_exec),
            state.turn_handoff_scoped(&s),
            "api-test-control".to_owned(),
            Duration::from_secs(30),
        ));
        let consumer = ControlConsumer::for_flavor(
            // Claiming is worker-global: the consumer holds the raw queue.
            Arc::clone(&state.control_queue),
            dispatch,
            super::proc16(b"knife-a3"),
            handles.runtime.registry.revision().id(),
        )
        .with_poll_interval(Duration::from_millis(10));
        let shutdown = CancellationToken::new();
        let consumer_handle = consumer.spawn(shutdown.clone());

        EngineSeam {
            slow_started,
            shutdown,
            consumer_handle,
        }
    }
}
