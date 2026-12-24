//! Integration tests for the workspace-scoped resource catalog handlers.
//!
//! `GET /api/v1/orgs/{org}/workspaces/{ws}/resources` and
//! `GET .../resources/{res}` are config-CRUD read endpoints (stub-endpoint policy
//! Stub Endpoint Policy retired for these routes). These tests boot the
//! in-memory app with a fake [`ResourceStore`] and assert the honest
//! `ResourceRow` → `ResourceSummary` mapping: `res_<ULID>` id encoding,
//! `display_name` → `name`, soft-deleted rows excluded, and no raw
//! `config` ever surfaced (no secret echo).
//!
//! The single-resource read additionally enforces tenant isolation: a
//! resource whose `workspace_id` differs from the caller's authorized
//! workspace is **404 Not Found**, indistinguishable from a missing row
//! (no cross-tenant existence or content leak). A soft-deleted row and an
//! unparsable id are likewise 404.

mod common;

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use common::*;
use nebula_api::{ApiConfig, AppState, app};
use nebula_core::ResourceId;
use nebula_engine::{
    EngineResourceStatus, ResourceRuntimeFailure, ResourceRuntimeStatus, ResourceStatusError,
};
use nebula_storage_port::{Scope, StorageError, dto::ResourceRow, store::ResourceStore};
use tower::ServiceExt;

fn test_scope() -> Scope {
    Scope::new(TEST_WS, TEST_ORG)
}

/// Build a `ResourceRow` owned by `workspace_id`.
///
/// Grounding the stored id bytes in a real [`ResourceId`] (rather than
/// arbitrary filler bytes) makes the path-id ↔ stored-id decode round-trip
/// exact: a 404 from the read handlers can then only come from their
/// isolation / soft-delete filters, never an id-encoding mismatch. The
/// `config` is deliberately secret-shaped so every read path is asserted
/// to never echo it (no secret echo).
fn entry(
    id: ResourceId,
    workspace_id: String,
    slug: &str,
    display_name: &str,
    kind: &str,
    version: u64,
    deleted: bool,
) -> ResourceRow {
    ResourceRow {
        id: id.to_string(),
        workspace_id,
        slug: slug.to_owned(),
        display_name: display_name.to_owned(),
        kind: kind.to_owned(),
        // A config value that must NEVER appear in any response body.
        config: serde_json::json!({ "secret_looking_key": "do-not-leak" }),
        credential_bindings: std::collections::BTreeMap::from([(
            "api_token".to_owned(),
            "binding-selector-do-not-leak".to_owned(),
        )]),
        topology: None,
        resilience_override: None,
        created_at: chrono::Utc::now().to_rfc3339(),
        created_by: "system".to_owned(),
        version,
        deleted_at: deleted.then(|| chrono::Utc::now().to_rfc3339()),
    }
}

/// One parametrizable fake [`ResourceStore`] for every resource-handler
/// test.
///
/// - `list` excludes soft-deleted and foreign-workspace rows before the
///   handler applies pagination. The supplied scope is asserted.
/// - `get` returns `get_row` only when id and authenticated scope match.
/// - `create` / `update` / `soft_delete` record their argument into a
///   capture `Mutex` (and `Ok`), so a mutation test can inspect exactly
///   what the handler persisted (e.g. that `workspace_id` is the
///   caller's, never client-supplied).
#[derive(Debug, Default)]
struct FakeResourceStore {
    list_rows: Vec<ResourceRow>,
    get_row: Option<ResourceRow>,
    expect_list_scope: Option<Scope>,
    last_create: Mutex<Option<(Scope, ResourceRow)>>,
    // Populated by `update` / `soft_delete`; read by the mutation tests
    // that exercise those handlers via `updated()` / `soft_deleted()`.
    last_update: Mutex<Option<(Scope, ResourceRow, u64)>>,
    last_soft_delete: Mutex<Option<(Scope, String)>>,
    // When set, `update` returns this CAS conflict instead of `Ok` — so a
    // stale-`expected_version` test can drive the handler's
    // `StorageError::Conflict` → 409 mapping without a stateful store.
    update_conflict: Option<(u64, u64)>,
}

impl FakeResourceStore {
    /// Store that serves `rows` from `list` and asserts `list()` is scoped
    /// to the test workspace.
    fn with_list(rows: Vec<ResourceRow>) -> Self {
        Self {
            list_rows: rows,
            expect_list_scope: Some(test_scope()),
            ..Self::default()
        }
    }

    /// Store whose `get(id)` resolves `row` only under its owning scope.
    fn with_get(row: Option<ResourceRow>) -> Self {
        Self {
            get_row: row,
            ..Self::default()
        }
    }

    /// Store whose `get(id)` resolves `row` and whose `update` rejects
    /// with a CAS [`StorageError::Conflict`] (`expected` vs `actual`)
    /// instead of `Ok`. Drives the handler's stale-version → 409 path
    /// without a stateful store.
    fn with_get_and_update_conflict(row: ResourceRow, expected: u64, actual: u64) -> Self {
        Self {
            get_row: Some(row),
            update_conflict: Some((expected, actual)),
            ..Self::default()
        }
    }

    /// The scoped row the handler passed to `create`, if any.
    fn created(&self) -> Option<(Scope, ResourceRow)> {
        self.last_create
            .lock()
            .expect("create capture mutex not poisoned")
            .clone()
    }

    /// The `(entry, expected_version)` the handler passed to `update`, if
    /// any. `None` proves `update` was never reached (e.g. a foreign-
    /// workspace target must collapse to 404 *before* any mutation).
    fn updated(&self) -> Option<(Scope, ResourceRow, u64)> {
        self.last_update
            .lock()
            .expect("update capture mutex not poisoned")
            .clone()
    }

    /// The scope and id the handler passed to `soft_delete`, if any.
    /// `None` proves `soft_delete` was never reached.
    fn soft_deleted(&self) -> Option<(Scope, String)> {
        self.last_soft_delete
            .lock()
            .expect("soft_delete capture mutex not poisoned")
            .clone()
    }
}

#[async_trait::async_trait]
impl ResourceStore for FakeResourceStore {
    async fn create(&self, scope: &Scope, row: ResourceRow) -> Result<(), StorageError> {
        *self
            .last_create
            .lock()
            .expect("create capture mutex not poisoned") = Some((scope.clone(), row));
        Ok(())
    }

    async fn get(&self, scope: &Scope, id: &str) -> Result<Option<ResourceRow>, StorageError> {
        Ok(self
            .get_row
            .as_ref()
            .filter(|row| {
                row.id == id
                    && row.workspace_id == scope.workspace_id
                    && scope.org_id == TEST_ORG
                    && row.deleted_at.is_none()
            })
            .cloned())
    }

    async fn list(&self, scope: &Scope) -> Result<Vec<ResourceRow>, StorageError> {
        if let Some(expected) = &self.expect_list_scope {
            assert_eq!(scope, expected, "handler must pass authenticated scope");
        }
        Ok(self
            .list_rows
            .iter()
            .filter(|row| {
                row.workspace_id == scope.workspace_id
                    && scope.org_id == TEST_ORG
                    && row.deleted_at.is_none()
            })
            .cloned()
            .collect())
    }

    async fn update(
        &self,
        scope: &Scope,
        row: ResourceRow,
        expected: u64,
    ) -> Result<(), StorageError> {
        // Capture first (even on the conflict path): a CAS-conflict test
        // still asserts the handler reached `update` with the EXISTING
        // row's workspace_id, never a body-supplied one.
        *self
            .last_update
            .lock()
            .expect("update capture mutex not poisoned") = Some((scope.clone(), row, expected));
        if let Some((expected_v, actual_v)) = self.update_conflict {
            return Err(StorageError::Conflict {
                entity: "resource",
                id: "res".to_owned(),
                expected: expected_v,
                actual: actual_v,
            });
        }
        Ok(())
    }

    async fn soft_delete(&self, scope: &Scope, id: &str) -> Result<(), StorageError> {
        *self
            .last_soft_delete
            .lock()
            .expect("soft_delete capture mutex not poisoned") =
            Some((scope.clone(), id.to_owned()));
        Ok(())
    }
}

/// Build a bare port-wired [`AppState`] (every store is an in-memory port
/// adapter behind its `nebula-tenancy` scoping decorator, plus the shared
/// org/workspace resolvers) using the supplied `api_config`'s JWT secret.
/// Callers layer the resource-catalog `.with_*` they need on top.
fn port_resource_state(api_config: &ApiConfig) -> AppState {
    use nebula_storage::inmem::{
        InMemoryExecutionStore, InMemoryJournalReader, InMemoryNodeResultStore,
        InMemoryStartAcceptanceStore, InMemoryWorkflowStore, InMemoryWorkflowVersionStore,
    };
    let exec_store = InMemoryExecutionStore::new();
    let control_queue = nebula_storage::InMemoryControlQueue::new(&exec_store);
    let journal = InMemoryJournalReader::new(&exec_store);
    let node_results = InMemoryNodeResultStore::new();
    let workflow_versions = InMemoryWorkflowVersionStore::new();
    let workflow_store = InMemoryWorkflowStore::new_with_versions(&workflow_versions, &exec_store);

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
        api_config.jwt_secret.clone(),
    )
    .with_org_resolver(Arc::new(TestOrgResolver))
    .with_workspace_resolver(Arc::new(TestWorkspaceResolver))
    .with_insecure_tenant_rbac_bypass_for_tests()
}

/// Build an [`AppState`] wired with `store` as the resource catalog
/// backend (plus the shared org/workspace resolvers).
fn state_with_store(api_config: &ApiConfig, store: Arc<dyn ResourceStore>) -> AppState {
    port_resource_state(api_config).with_resource_store(store)
}

#[tokio::test]
async fn list_resources_returns_200_with_mapped_summaries() {
    let api_config = ApiConfig::for_test();
    // Two live rows plus one soft-deleted one for the test workspace.
    // The store excludes the tombstone before handler pagination, so only
    // the two live rows surface.
    let rows = vec![
        entry(
            ResourceId::new(),
            TEST_WS.to_owned(),
            "http-pool",
            "HTTP Pool",
            "http_pool",
            3,
            false,
        ),
        entry(
            ResourceId::new(),
            TEST_WS.to_owned(),
            "redis",
            "Redis Cache",
            "redis_cache",
            1,
            false,
        ),
        entry(
            ResourceId::new(),
            TEST_WS.to_owned(),
            "old-pool",
            "Deleted Pool",
            "http_pool",
            7,
            true,
        ),
    ];
    let store: Arc<dyn ResourceStore> = Arc::new(FakeResourceStore::with_list(rows));
    let state = state_with_store(&api_config, store);
    let app = app::build_app(state, &api_config);
    let token = create_test_jwt();

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(ws_path("/resources"))
                .header("authorization", format!("Bearer {token}"))
                .header("x-csrf-token", TEST_CSRF_TOKEN)
                .header("cookie", TEST_CSRF_COOKIE)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    // Honesty contract: the route is implemented, NOT a 501 stub.
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "list_resources must be implemented (200), not the stub-endpoint 501"
    );

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let raw = String::from_utf8(body.to_vec()).expect("body is utf-8");

    // Raw, non-secret config must never leak into the summary payload.
    assert!(
        !raw.contains("secret_looking_key")
            && !raw.contains("do-not-leak")
            && !raw.contains("binding-selector-do-not-leak"),
        "response must not surface resource config or credential bindings; body: {raw}"
    );

    let json: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON body");
    let resources = json["resources"]
        .as_array()
        .expect("`resources` must be a JSON array");

    // The store excludes the soft-deleted row before handler pagination →
    // exactly 2 live summaries reach the handler.
    assert_eq!(
        resources.len(),
        2,
        "soft-deleted resources must be excluded by the store; got {resources:?}"
    );

    let first = &resources[0];
    let id = first["id"].as_str().expect("id is a string");
    assert!(
        id.starts_with("res_"),
        "id must be the prefixed `res_<ULID>` encoding, got {id}"
    );
    assert_eq!(first["slug"], "http-pool", "slug must be the stored slug");
    assert_eq!(first["name"], "HTTP Pool", "name must be display_name");
    assert_eq!(first["kind"], "http_pool");
    assert_eq!(
        first["version"], 3,
        "version must render as the raw i64, not a string"
    );
    assert_eq!(
        first["attached_to_workflows"]
            .as_array()
            .expect("attached_to_workflows is an array")
            .len(),
        0,
        "workflow attachment is not tracked yet — must be honestly empty"
    );

    let second = &resources[1];
    assert_eq!(second["slug"], "redis", "slug must be the stored slug");
    assert_eq!(second["name"], "Redis Cache");
    assert_eq!(second["kind"], "redis_cache");
    assert_eq!(second["version"], 1);
}

/// Non-default pagination over the **live** row set. A tombstone is
/// interleaved between the live rows; with `?page=2&page_size=1`
/// (offset=1, limit=1) the handler must return exactly the *second
/// live* row — not the tombstone, and not an empty page. This is the
/// regression guard for the pagination-before-tombstone bug: paginating
/// the raw window then filtering would make this page sparse (it would
/// land on the tombstone and return nothing); the `ResourceStore::list`
/// contract supplies the live set before the handler applies the window.
#[tokio::test]
async fn list_resources_paginates_over_live_rows_honouring_offset_limit() {
    let api_config = ApiConfig::for_test();
    // Live, TOMBSTONE, Live, Live — the tombstone sits at raw index 1,
    // exactly where a naive `skip(1)` of the *raw* window would land.
    let rows = vec![
        entry(
            ResourceId::new(),
            TEST_WS.to_owned(),
            "live-a",
            "Live A",
            "http_pool",
            1,
            false,
        ),
        entry(
            ResourceId::new(),
            TEST_WS.to_owned(),
            "tomb",
            "Tombstone",
            "http_pool",
            2,
            true,
        ),
        entry(
            ResourceId::new(),
            TEST_WS.to_owned(),
            "live-b",
            "Live B",
            "redis_cache",
            3,
            false,
        ),
        entry(
            ResourceId::new(),
            TEST_WS.to_owned(),
            "live-c",
            "Live C",
            "http_pool",
            4,
            false,
        ),
    ];
    let store: Arc<dyn ResourceStore> = Arc::new(FakeResourceStore::with_list(rows));
    let state = state_with_store(&api_config, store);
    let app = app::build_app(state, &api_config);
    let token = create_test_jwt();

    // page=2, page_size=1 ⇒ offset=1, limit=1 over the LIVE set.
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(ws_path("/resources?page=2&page_size=1"))
                .header("authorization", format!("Bearer {token}"))
                .header("x-csrf-token", TEST_CSRF_TOKEN)
                .header("cookie", TEST_CSRF_COOKIE)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).expect("valid JSON body");
    let resources = json["resources"]
        .as_array()
        .expect("`resources` must be a JSON array");

    // Exactly the SECOND LIVE row — the window is over live rows, the
    // tombstone is excluded by the store (never a sparse/empty page).
    assert_eq!(
        resources.len(),
        1,
        "offset=1 limit=1 over the live set must yield exactly one row, \
         not an empty/sparse page; got {resources:?}"
    );
    assert_eq!(
        resources[0]["slug"], "live-b",
        "the window must honour offset/limit over LIVE rows (2nd live row \
         is `live-b`); a tombstone must never occupy a page slot"
    );
}

#[tokio::test]
async fn list_resources_without_store_is_service_unavailable() {
    // No `.with_resource_store(...)` → the optional dependency is None.
    // Mirrors the action/plugin catalog convention: 503, not a 501 stub.
    let api_config = ApiConfig::for_test();
    let state = port_resource_state(&api_config);

    let app = app::build_app(state, &api_config);
    let token = create_test_jwt();

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(ws_path("/resources"))
                .header("authorization", format!("Bearer {token}"))
                .header("x-csrf-token", TEST_CSRF_TOKEN)
                .header("cookie", TEST_CSRF_COOKIE)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "an unconfigured resource store must be 503 (not the retired 501 stub)"
    );
}

// ── create_resource ──────────────────────────────────────────────────────────
//
// The schema/closed-set validation *logic* (schema-valid ⇒ ok,
// schema-invalid ⇒ Register, secret-shaped field ⇒ Register without
// leaking the value, unknown kind ⇒ UnknownKind, NO Manager mutation) is
// pinned at the engine layer in
// `crates/engine/tests/resource_registrar_validate.rs` — that is where
// `ResourceActivatorRegistry::validate` can be driven against a real
// `R::Config` schema. The API layer must not depend on `nebula-resource`
// (deny.toml `[[wrappers]]`: "no upward deps from API"), so it cannot
// build a populated registrar here. These tests therefore pin the
// *handler's HTTP contract and tenant isolation* over every path
// reachable without a concrete resource type: unknown-kind → 409,
// no-validation-backend → 422 (fail closed), no-store → 503, and the
// structural impossibility of a client-supplied owning workspace.

/// POST a create body to the resources collection.
async fn create_resource_request(
    app: axum::Router,
    body: serde_json::Value,
) -> axum::http::Response<Body> {
    let token = create_test_jwt();
    app.oneshot(
        Request::builder()
            .method("POST")
            .uri(ws_path("/resources"))
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .header("x-csrf-token", TEST_CSRF_TOKEN)
            .header("cookie", TEST_CSRF_COOKIE)
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    )
    .await
    .unwrap()
}

/// A well-formed create body for an arbitrary kind.
fn create_body(kind: &str) -> serde_json::Value {
    serde_json::json!({
        "slug": "my-pool",
        "display_name": "My Pool",
        "kind": kind,
        "config": { "base_url": "https://api.example.com" },
    })
}

/// An empty closed allowlist rejects *every* kind as `UnknownKind`,
/// which the handler maps to **409 Conflict** (the codebase's Conflict
/// status — `RegistrarError::UnknownKind` → `ErrorCategory::Conflict`).
/// Crucially the row is NOT persisted: validation gates persistence.
#[tokio::test]
async fn create_resource_unknown_kind_is_409_and_not_persisted() {
    let api_config = ApiConfig::for_test();
    let store = Arc::new(FakeResourceStore::default());
    let registrars = Arc::new(nebula_engine::ResourceActivatorRegistry::new());
    let state = state_with_store(&api_config, Arc::clone(&store) as Arc<dyn ResourceStore>)
        .with_resource_registrars(registrars);
    let app = app::build_app(state, &api_config);

    let response = create_resource_request(app, create_body("never_registered_kind")).await;
    let status = response.status();
    let raw = String::from_utf8(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .expect("body is utf-8");

    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "an unknown resource kind must be 409 (RegistrarError::UnknownKind \
         → Conflict), got {status}, body: {raw}"
    );
    assert!(
        store.created().is_none(),
        "a config whose kind failed validation must NOT be persisted"
    );
}

/// With no validation backend wired, the handler fails **closed**: 422,
/// and nothing is persisted. Persisting an unvalidated config (which
/// could carry an inlined secret) is never acceptable (no secret echo).
#[tokio::test]
async fn create_resource_without_validation_backend_is_422_fail_closed() {
    let api_config = ApiConfig::for_test();
    let store = Arc::new(FakeResourceStore::default());
    // `.with_resource_registrars(...)` deliberately NOT called.
    let state = state_with_store(&api_config, Arc::clone(&store) as Arc<dyn ResourceStore>);
    let app = app::build_app(state, &api_config);

    let response = create_resource_request(app, create_body("http_pool")).await;
    assert_eq!(
        response.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "no validation backend ⇒ fail closed with 422, never persist unvalidated"
    );
    assert!(
        store.created().is_none(),
        "an unvalidated config must NEVER be persisted"
    );
}

/// No resource store configured ⇒ 503 (same convention as the read
/// endpoints), checked before any validation work.
#[tokio::test]
async fn create_resource_without_store_is_503() {
    let api_config = ApiConfig::for_test();
    let state = port_resource_state(&api_config);
    let app = app::build_app(state, &api_config);

    let response = create_resource_request(app, create_body("http_pool")).await;
    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "an unconfigured resource store must be 503"
    );
}

/// SECURITY (tenant isolation / confused-deputy): the create body has
/// **no** workspace/owner field, so a client cannot target another
/// tenant's workspace. A request that *attempts* to smuggle a
/// `workspace_id` (and even a foreign-looking one) is accepted as the
/// `CreateResourceRequest` shape with that extra key ignored — and since
/// the kind here is unknown the request is rejected (409) and nothing is
/// persisted, so no foreign-workspace row can ever be written. The DTO
/// shape itself is the structural guarantee; this pins it cannot
/// regress into honoring a body-supplied tenant.
#[tokio::test]
async fn create_resource_request_body_cannot_set_workspace() {
    use nebula_api::domain::resource::dto::CreateResourceRequest;

    // A body that tries to smuggle a foreign workspace + owner. These
    // extra keys are not part of `CreateResourceRequest`, so serde drops
    // them: the deserialized request carries only slug/display_name/
    // kind/config — there is no field through which a caller could pick
    // the owning workspace.
    let smuggled = serde_json::json!({
        "slug": "evil",
        "display_name": "Evil Pool",
        "kind": "http_pool",
        "config": { "base_url": "https://x.test" },
        "workspace_id": "ws_99999999999999999999999999",
        "created_by": "usr_99999999999999999999999999",
    });
    let parsed: CreateResourceRequest =
        serde_json::from_value(smuggled.clone()).expect("extra keys are ignored by the DTO");
    assert_eq!(parsed.slug, "evil");
    assert_eq!(parsed.kind, "http_pool");
    // (Compile-time guarantee: `CreateResourceRequest` has no
    // `workspace_id` / owner field at all — the only way to express
    // "which workspace" is the authenticated path context.)

    // End to end: even attempting the smuggle cannot persist a foreign
    // row — the (unknown) kind fails validation first (409), so the
    // create never reaches the store regardless of the body.
    let api_config = ApiConfig::for_test();
    let store = Arc::new(FakeResourceStore::default());
    let registrars = Arc::new(nebula_engine::ResourceActivatorRegistry::new());
    let state = state_with_store(&api_config, Arc::clone(&store) as Arc<dyn ResourceStore>)
        .with_resource_registrars(registrars);
    let app = app::build_app(state, &api_config);

    let response = create_resource_request(app, smuggled).await;
    assert_eq!(
        response.status(),
        StatusCode::CONFLICT,
        "unknown kind is still rejected; a smuggled workspace_id changes nothing"
    );
    assert!(
        store.created().is_none(),
        "no row — and therefore no foreign-workspace row — may be persisted"
    );
}

// ── get_resource ─────────────────────────────────────────────────────────────

/// Build a single-row get fixture state: `get(id)` resolves this entry by
/// exact id match (and is *not* workspace-scoped — the handler is the
/// tenant-isolation boundary). A fixed `"the-slug"` keeps the get tests'
/// call sites terse.
fn get_state(api_config: &ApiConfig, row: Option<ResourceRow>) -> AppState {
    let store: Arc<dyn ResourceStore> = Arc::new(FakeResourceStore::with_get(row));
    state_with_store(api_config, store)
}

/// `entry` with the fixed slug the single-resource read tests use.
fn get_entry(
    id: ResourceId,
    workspace_id: String,
    display_name: &str,
    kind: &str,
    version: u64,
    deleted: bool,
) -> ResourceRow {
    entry(
        id,
        workspace_id,
        "the-slug",
        display_name,
        kind,
        version,
        deleted,
    )
}

async fn get_resource_request(app: axum::Router, res_id: &str) -> axum::http::Response<Body> {
    let token = create_test_jwt();
    app.oneshot(
        Request::builder()
            .method("GET")
            .uri(ws_path(&format!("/resources/{res_id}")))
            .header("authorization", format!("Bearer {token}"))
            .header("x-csrf-token", TEST_CSRF_TOKEN)
            .header("cookie", TEST_CSRF_COOKIE)
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn get_resource_returns_200_with_mapped_summary() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();
    let row = get_entry(id, TEST_WS.to_owned(), "HTTP Pool", "http_pool", 3, false);
    let state = get_state(&api_config, Some(row));
    let app = app::build_app(state, &api_config);

    let response = get_resource_request(app, &id.to_string()).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "a live resource in the caller's workspace must be 200"
    );

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let raw = String::from_utf8(body.to_vec()).expect("body is utf-8");

    // Raw config must never leak into the single-resource payload.
    assert!(
        !raw.contains("secret_looking_key")
            && !raw.contains("do-not-leak")
            && !raw.contains("binding-selector-do-not-leak"),
        "response must not surface resource config or credential bindings; body: {raw}"
    );

    let json: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON body");
    let returned_id = json["id"].as_str().expect("id is a string");
    assert_eq!(
        returned_id,
        id.to_string(),
        "id must round-trip to the same `res_<ULID>` string"
    );
    assert!(
        returned_id.starts_with("res_"),
        "id must be the prefixed `res_<ULID>` encoding, got {returned_id}"
    );
    assert_eq!(json["slug"], "the-slug", "slug must be the stored slug");
    assert_eq!(json["name"], "HTTP Pool", "name must be display_name");
    assert_eq!(json["kind"], "http_pool");
    assert_eq!(
        json["version"], 3,
        "version must render as the raw i64, not a string"
    );
    assert_eq!(
        json["attached_to_workflows"]
            .as_array()
            .expect("attached_to_workflows is an array")
            .len(),
        0,
        "workflow attachment is not tracked yet — must be honestly empty"
    );
}

#[tokio::test]
async fn get_resource_unknown_id_is_404() {
    let api_config = ApiConfig::for_test();
    // Store has no entry at all → any well-formed id is unknown.
    let state = get_state(&api_config, None);
    let app = app::build_app(state, &api_config);

    let response = get_resource_request(app, &ResourceId::new().to_string()).await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "an id with no backing row must be 404"
    );
}

/// SECURITY (tenant isolation): a resource that *exists* but whose
/// `workspace_id` is a different workspace than the caller's authorized
/// path workspace MUST be **404** — not 200 (content leak) and not 403
/// (existence leak). The scoped store returns the same miss as an absent
/// row, and the handler preserves that indistinguishable response.
#[tokio::test]
async fn get_resource_cross_workspace_is_404_not_leaked() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();

    // 16 deterministic bytes that are NOT the caller's TEST_WS workspace
    // id — a genuinely different tenant. Sanity-check the premise so the
    // test cannot silently degrade into "same workspace".
    let other_workspace = nebula_core::WorkspaceId::new().to_string();
    assert_ne!(
        other_workspace, TEST_WS,
        "the cross-workspace fixture must differ from the caller's workspace"
    );

    // A live (NOT soft-deleted) resource — so a 404 can only be caused by
    // the workspace mismatch, never by the soft-delete filter.
    let foreign = get_entry(id, other_workspace, "Foreign Pool", "http_pool", 9, false);
    let state = get_state(&api_config, Some(foreign));
    let app = app::build_app(state, &api_config);

    let response = get_resource_request(app, &id.to_string()).await;
    let status = response.status();

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let raw = String::from_utf8(body.to_vec()).expect("body is utf-8");

    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a resource in another workspace must be 404 (no cross-tenant \
         read; no existence leak) — got {status}, body: {raw}"
    );
    // Defense in depth: the foreign row's content must not leak even
    // partially through the error body.
    assert!(
        !raw.contains("Foreign Pool")
            && !raw.contains("secret_looking_key")
            && !raw.contains("do-not-leak"),
        "cross-workspace 404 must not echo the foreign resource's \
         content; body: {raw}"
    );
}

#[tokio::test]
async fn get_resource_soft_deleted_is_404() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();
    // Belongs to the caller's workspace but is a tombstone (deleted_at set).
    let tombstone = get_entry(id, TEST_WS.to_owned(), "Deleted Pool", "http_pool", 7, true);
    let state = get_state(&api_config, Some(tombstone));
    let app = app::build_app(state, &api_config);

    let response = get_resource_request(app, &id.to_string()).await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "a soft-deleted resource is a tombstone, not a resource → 404"
    );
}

#[tokio::test]
async fn get_resource_malformed_id_is_404() {
    let api_config = ApiConfig::for_test();
    let state = get_state(&api_config, None);
    let app = app::build_app(state, &api_config);

    // Not a `res_<ULID>` — an unparsable id is "not found", consistent
    // with the other workspace-scoped get-by-id handlers.
    let response = get_resource_request(app, "not-a-valid-resource-id").await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "an unparsable resource id must be 404, never 500"
    );
}

// ── get_resource_config ──────────────────────────────────────────────────────
//
// A 200 needs a registered kind, which this crate cannot build (see the create
// tests). `examples/tests/sdk_component_forms.rs` reads, changes and writes back
// real settings through the same router; what is left out of them is pinned in
// `crates/schema` and `crates/engine/tests/resource_registrar_validate.rs`.

async fn get_config_request(state: AppState, res_id: &str) -> (StatusCode, String) {
    let app = app::build_app(state, &ApiConfig::for_test());
    let response = get_resource_request(app, &format!("{res_id}/config")).await;
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        String::from_utf8(body.to_vec()).expect("body is utf-8"),
    )
}

/// SECURITY: a resource of another workspace, a deleted one and one that never
/// was are the same 404. It is decided before the registry is looked at, so the
/// 503 of an instance without one does not tell them apart either.
#[tokio::test]
async fn get_resource_config_is_the_same_404_for_every_resource_the_caller_does_not_have() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();
    let elsewhere = nebula_core::WorkspaceId::new().to_string();
    assert_ne!(elsewhere, TEST_WS);

    let mut answers = Vec::new();
    for row in [
        None,
        Some(get_entry(id, elsewhere, "Foreign", "http_pool", 9, false)),
        Some(get_entry(
            id,
            TEST_WS.to_owned(),
            "Gone",
            "http_pool",
            7,
            true,
        )),
    ] {
        answers.push(get_config_request(get_state(&api_config, row), &id.to_string()).await);
    }

    let (status, _) = &answers[0];
    assert_eq!(*status, StatusCode::NOT_FOUND);
    assert_eq!(answers[1], answers[0], "a resource of another workspace");
    assert_eq!(answers[2], answers[0], "a deleted resource");

    let (status, _) = get_config_request(get_state(&api_config, None), "not-a-resource-id").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Without the kind's schema nothing tells which values are secret, so none is
/// returned.
#[tokio::test]
async fn get_resource_config_shows_nothing_of_a_kind_it_does_not_know() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();
    let row = get_entry(id, TEST_WS.to_owned(), "HTTP Pool", "http_pool", 3, false);
    let without_registry = get_state(&api_config, Some(row.clone()));
    let without_kind = get_state(&api_config, Some(row))
        .with_resource_registrars(Arc::new(nebula_engine::ResourceActivatorRegistry::new()));

    for (state, expected) in [
        (without_registry, StatusCode::SERVICE_UNAVAILABLE),
        (without_kind, StatusCode::CONFLICT),
    ] {
        let (status, body) = get_config_request(state, &id.to_string()).await;

        assert_eq!(status, expected, "{body}");
        assert!(
            !body.contains("secret_looking_key") && !body.contains("do-not-leak"),
            "{body}"
        );
    }
}

// ── update_resource (CAS) ────────────────────────────────────────────────────
//
// Same constraint as the create tests: the schema/closed-set validation
// *logic* against a real `R::Config` is pinned at the engine layer
// (`crates/engine/tests/resource_registrar_validate.rs`). The API layer
// must not depend on `nebula-resource` (deny.toml `[[wrappers]]`), so
// these tests pin the *handler's HTTP contract, CAS mapping, and tenant
// isolation* over every path reachable without a concrete resource type:
// re-validation fires before persistence (unknown-kind → 409,
// no-validation-backend → 422 fail closed), the CAS-mismatch
// `StorageError::Conflict` maps to 409, the persisted row keeps the
// EXISTING workspace_id (never body-supplied), a foreign / unknown / soft-
// deleted target collapses to an indistinguishable 404 with NO mutation,
// and no-store → 503.

/// Issue a `PUT .../resources/{res}` with `body`.
async fn update_resource_request(
    app: axum::Router,
    res_id: &str,
    body: serde_json::Value,
) -> axum::http::Response<Body> {
    let token = create_test_jwt();
    app.oneshot(
        Request::builder()
            .method("PUT")
            .uri(ws_path(&format!("/resources/{res_id}")))
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .header("x-csrf-token", TEST_CSRF_TOKEN)
            .header("cookie", TEST_CSRF_COOKIE)
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    )
    .await
    .unwrap()
}

/// A well-formed update body. `config` is deliberately secret-shaped so
/// every rejection path is asserted never to echo it (no secret echo).
fn update_body(kind: &str, expected_version: i64) -> serde_json::Value {
    serde_json::json!({
        "display_name": "Renamed Pool",
        "kind": kind,
        "config": { "rotated_secret_key": "do-not-leak-on-update" },
        "credential_bindings": { "api_token": "binding-update-do-not-leak" },
        "expected_version": expected_version,
    })
}

/// SECURITY (cross-tenant mutation isolation — the severe surface): a
/// resource that exists but is owned by ANOTHER workspace MUST collapse
/// to a 404 *before any mutation*. The scoped store returns the same miss
/// as an absent row. The capture MUST stay `None` — the foreign row is never
/// written, and neither its content nor its existence leaks.
#[tokio::test]
async fn update_resource_cross_workspace_is_404_no_mutation() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();

    let other_workspace = nebula_core::WorkspaceId::new().to_string();
    assert_ne!(
        other_workspace, TEST_WS,
        "the cross-workspace fixture must differ from the caller's workspace"
    );
    let foreign = get_entry(id, other_workspace, "Foreign Pool", "http_pool", 4, false);

    let store = Arc::new(FakeResourceStore::with_get(Some(foreign)));
    let registrars = Arc::new(nebula_engine::ResourceActivatorRegistry::new());
    let state = state_with_store(&api_config, Arc::clone(&store) as Arc<dyn ResourceStore>)
        .with_resource_registrars(registrars);
    let app = app::build_app(state, &api_config);

    let response = update_resource_request(app, &id.to_string(), update_body("http_pool", 4)).await;
    let status = response.status();
    let raw = String::from_utf8(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .expect("body is utf-8");

    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a resource in another workspace must be 404 (no cross-tenant \
         mutation; no existence leak) — got {status}, body: {raw}"
    );
    assert!(
        store.updated().is_none(),
        "the foreign-workspace row must NEVER be passed to update — \
         isolation must short-circuit before any mutation"
    );
    assert!(
        !raw.contains("Foreign Pool")
            && !raw.contains("rotated_secret_key")
            && !raw.contains("do-not-leak"),
        "cross-workspace 404 must not echo the foreign row or the \
         submitted config; body: {raw}"
    );
}

/// An update targeting an id with no backing row is an indistinguishable
/// 404, and nothing is mutated.
#[tokio::test]
async fn update_resource_unknown_id_is_404_no_mutation() {
    let api_config = ApiConfig::for_test();
    let store = Arc::new(FakeResourceStore::with_get(None));
    let registrars = Arc::new(nebula_engine::ResourceActivatorRegistry::new());
    let state = state_with_store(&api_config, Arc::clone(&store) as Arc<dyn ResourceStore>)
        .with_resource_registrars(registrars);
    let app = app::build_app(state, &api_config);

    let response = update_resource_request(
        app,
        &ResourceId::new().to_string(),
        update_body("http_pool", 0),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "an id with no backing row must be 404 on update"
    );
    assert!(
        store.updated().is_none(),
        "an absent target must not reach update"
    );
}

/// A soft-deleted (tombstoned) row is not a resource: an update to it is
/// 404, and the tombstone is never re-written.
#[tokio::test]
async fn update_resource_soft_deleted_is_404_no_mutation() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();
    let tombstone = get_entry(id, TEST_WS.to_owned(), "Deleted Pool", "http_pool", 7, true);

    let store = Arc::new(FakeResourceStore::with_get(Some(tombstone)));
    let registrars = Arc::new(nebula_engine::ResourceActivatorRegistry::new());
    let state = state_with_store(&api_config, Arc::clone(&store) as Arc<dyn ResourceStore>)
        .with_resource_registrars(registrars);
    let app = app::build_app(state, &api_config);

    let response = update_resource_request(app, &id.to_string(), update_body("http_pool", 7)).await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "a soft-deleted resource is a tombstone, not a resource → 404"
    );
    assert!(
        store.updated().is_none(),
        "a tombstone must not be re-written by update"
    );
}

/// An unparsable id cannot name a resource → 404 (indistinguishable from
/// missing/foreign), never 400/500.
#[tokio::test]
async fn update_resource_malformed_id_is_404() {
    let api_config = ApiConfig::for_test();
    let store = Arc::new(FakeResourceStore::with_get(None));
    let registrars = Arc::new(nebula_engine::ResourceActivatorRegistry::new());
    let state = state_with_store(&api_config, Arc::clone(&store) as Arc<dyn ResourceStore>)
        .with_resource_registrars(registrars);
    let app = app::build_app(state, &api_config);

    let response =
        update_resource_request(app, "not-a-valid-resource-id", update_body("http_pool", 0)).await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "an unparsable resource id must be 404 on update, never 500"
    );
}

/// Re-validation fires BEFORE persistence: an unknown `kind` on a row the
/// caller legitimately owns is rejected as 409 (RegistrarError::UnknownKind
/// → Conflict) and the row is NEVER passed to `update`. A PUT must not be
/// a path to persist an unknown-kind config that create would reject.
#[tokio::test]
async fn update_resource_unknown_kind_is_409_no_mutation() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();
    // A live row the caller owns — so a non-200 can only be the
    // re-validation gate, not isolation/soft-delete.
    let row = get_entry(id, TEST_WS.to_owned(), "My Pool", "http_pool", 2, false);

    let store = Arc::new(FakeResourceStore::with_get(Some(row)));
    // Empty registry ⇒ every kind is UnknownKind.
    let registrars = Arc::new(nebula_engine::ResourceActivatorRegistry::new());
    let state = state_with_store(&api_config, Arc::clone(&store) as Arc<dyn ResourceStore>)
        .with_resource_registrars(registrars);
    let app = app::build_app(state, &api_config);

    let response = update_resource_request(
        app,
        &id.to_string(),
        update_body("never_registered_kind", 2),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::CONFLICT,
        "an unknown resource kind on update must be 409 (UnknownKind → \
         Conflict), re-validated before any write"
    );
    assert!(
        store.updated().is_none(),
        "a config whose kind failed re-validation must NOT be persisted"
    );
}

/// With no validation backend wired, update fails **closed**: 422, and
/// nothing is persisted — exactly the create-time fail-closed rule. A PUT
/// must never be a path to persist an unvalidated (possibly secret-
/// carrying) config. The error body must not echo the submitted config.
#[tokio::test]
async fn update_resource_without_validation_backend_is_422_fail_closed_no_secret() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();
    let row = get_entry(id, TEST_WS.to_owned(), "My Pool", "http_pool", 1, false);

    let store = Arc::new(FakeResourceStore::with_get(Some(row)));
    // `.with_resource_registrars(...)` deliberately NOT called.
    let state = state_with_store(&api_config, Arc::clone(&store) as Arc<dyn ResourceStore>);
    let app = app::build_app(state, &api_config);

    let response = update_resource_request(app, &id.to_string(), update_body("http_pool", 1)).await;
    let status = response.status();
    let raw = String::from_utf8(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .expect("body is utf-8");

    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "no validation backend ⇒ fail closed with 422 on update, never \
         persist unvalidated; got {status}, body: {raw}"
    );
    assert!(
        store.updated().is_none(),
        "an unvalidated config must NEVER be persisted on update"
    );
    assert!(
        !raw.contains("rotated_secret_key") && !raw.contains("do-not-leak"),
        "a re-validation rejection must not echo the submitted config / \
         secret values; body: {raw}"
    );
}

/// Gate ordering: re-validation runs BEFORE the CAS write. The store stub
/// is armed to reject the write with a CAS `StorageError::Conflict`, but
/// the validation backend is absent — so the request must fail closed
/// with 422 (an unvalidated config never even reaches the CAS layer)
/// rather than surface the store's 409. The CAS→409 mapping itself is
/// asserted directly at the type level in
/// `storage_cas_conflict_maps_to_409_other_storage_errors_stay_500`
/// (the API crate cannot stand up a real registrar — no `nebula-resource`
/// dependency — so the success/CAS-409 e2e path is not constructible
/// here; the type-level test is the decisive coverage).
#[tokio::test]
async fn update_resource_revalidation_precedes_cas() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();
    let row = get_entry(id, TEST_WS.to_owned(), "My Pool", "http_pool", 5, false);

    // Store would reject with a CAS conflict — but re-validation (absent
    // backend → 422) MUST run first, proving the gate ordering.
    let store = Arc::new(FakeResourceStore::with_get_and_update_conflict(row, 5, 9));
    let state = state_with_store(&api_config, Arc::clone(&store) as Arc<dyn ResourceStore>);
    let app = app::build_app(state, &api_config);

    let response = update_resource_request(app, &id.to_string(), update_body("http_pool", 5)).await;
    assert_eq!(
        response.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "re-validation (no backend → 422) must precede the CAS write — \
         an unvalidated config must never even reach the CAS layer"
    );
    assert!(
        store.updated().is_none(),
        "update must not be reached when re-validation fails closed"
    );
}

/// No resource store configured ⇒ 503 (same convention as the read/create
/// endpoints), checked before any validation or isolation work.
#[tokio::test]
async fn update_resource_without_store_is_503() {
    let api_config = ApiConfig::for_test();
    let state = port_resource_state(&api_config);
    let app = app::build_app(state, &api_config);

    let response = update_resource_request(
        app,
        &ResourceId::new().to_string(),
        update_body("http_pool", 0),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "an unconfigured resource store must be 503 on update"
    );
}

/// SECURITY (no client-controlled workspace_id): `UpdateResourceRequest`
/// has no workspace/owner field, so a body that tries to smuggle one is
/// accepted with the extra key dropped by serde — there is no field
/// through which a caller could re-home the resource. The persisted
/// `workspace_id` is always the existing row's (== caller ws, verified).
#[tokio::test]
async fn update_resource_request_body_cannot_set_workspace() {
    use nebula_api::domain::resource::dto::UpdateResourceRequest;

    let smuggled = serde_json::json!({
        "display_name": "Evil Rename",
        "kind": "http_pool",
        "config": { "k": "v" },
        "expected_version": 3,
        "workspace_id": "ws_99999999999999999999999999",
        "created_by": "usr_99999999999999999999999999",
    });
    let parsed: UpdateResourceRequest =
        serde_json::from_value(smuggled).expect("extra keys are ignored by the DTO");
    assert_eq!(parsed.display_name, "Evil Rename");
    assert_eq!(parsed.kind, "http_pool");
    assert_eq!(parsed.expected_version, 3);
    // (Compile-time guarantee: `UpdateResourceRequest` has no
    // `workspace_id` / owner field at all — the only "which workspace" is
    // the authenticated path context, and on update the persisted row
    // keeps the existing row's workspace_id.)
}

// ── delete_resource (soft) ───────────────────────────────────────────────────

async fn delete_resource_request(app: axum::Router, res_id: &str) -> axum::http::Response<Body> {
    let token = create_test_jwt();
    app.oneshot(
        Request::builder()
            .method("DELETE")
            .uri(ws_path(&format!("/resources/{res_id}")))
            .header("authorization", format!("Bearer {token}"))
            .header("x-csrf-token", TEST_CSRF_TOKEN)
            .header("cookie", TEST_CSRF_COOKIE)
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap()
}

/// A live resource the caller owns is soft-deleted: **204 No Content**,
/// and the handler passed the resolved row's id bytes to `soft_delete`.
#[tokio::test]
async fn delete_resource_valid_is_204_and_soft_deletes() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();
    let row = get_entry(id, TEST_WS.to_owned(), "My Pool", "http_pool", 3, false);

    let store = Arc::new(FakeResourceStore::with_get(Some(row)));
    let state = state_with_store(&api_config, Arc::clone(&store) as Arc<dyn ResourceStore>);
    let app = app::build_app(state, &api_config);

    let response = delete_resource_request(app, &id.to_string()).await;
    assert_eq!(
        response.status(),
        StatusCode::NO_CONTENT,
        "a live resource the caller owns must soft-delete with 204"
    );
    assert_eq!(
        store.soft_deleted(),
        Some((test_scope(), id.to_string())),
        "soft_delete must receive the authenticated scope and exact resource id"
    );
}

/// SECURITY (cross-tenant delete isolation): a resource owned by ANOTHER
/// workspace MUST be 404 with NO mutation — a W1 caller must not be able
/// to soft-delete (or even learn of) a W2 resource. `soft_delete` is id-
/// keyed (not workspace-scoped), so the handler is the isolation
/// boundary; the capture must stay `None`.
#[tokio::test]
async fn delete_resource_cross_workspace_is_404_no_mutation() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();

    let other_workspace = nebula_core::WorkspaceId::new().to_string();
    assert_ne!(
        other_workspace, TEST_WS,
        "the cross-workspace fixture must differ from the caller's workspace"
    );
    let foreign = get_entry(id, other_workspace, "Foreign Pool", "http_pool", 8, false);

    let store = Arc::new(FakeResourceStore::with_get(Some(foreign)));
    let state = state_with_store(&api_config, Arc::clone(&store) as Arc<dyn ResourceStore>);
    let app = app::build_app(state, &api_config);

    let response = delete_resource_request(app, &id.to_string()).await;
    let status = response.status();
    let raw = String::from_utf8(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .expect("body is utf-8");

    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a resource in another workspace must be 404 on delete (no \
         cross-tenant delete; no existence leak) — got {status}"
    );
    assert!(
        store.soft_deleted().is_none(),
        "the foreign-workspace row must NEVER be soft-deleted — \
         isolation must short-circuit before any mutation"
    );
    assert!(
        !raw.contains("Foreign Pool"),
        "cross-workspace 404 must not echo the foreign row; body: {raw}"
    );
}

/// Deleting an id with no backing row is an indistinguishable 404, no
/// mutation.
#[tokio::test]
async fn delete_resource_unknown_id_is_404_no_mutation() {
    let api_config = ApiConfig::for_test();
    let store = Arc::new(FakeResourceStore::with_get(None));
    let state = state_with_store(&api_config, Arc::clone(&store) as Arc<dyn ResourceStore>);
    let app = app::build_app(state, &api_config);

    let response = delete_resource_request(app, &ResourceId::new().to_string()).await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "an id with no backing row must be 404 on delete"
    );
    assert!(
        store.soft_deleted().is_none(),
        "an absent target must not reach soft_delete"
    );
}

/// Deleting an already soft-deleted row is 404 (a tombstone is not a
/// resource) — idempotent-by-absence, no re-mutation.
#[tokio::test]
async fn delete_resource_already_deleted_is_404() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();
    let tombstone = get_entry(id, TEST_WS.to_owned(), "Deleted Pool", "http_pool", 7, true);

    let store = Arc::new(FakeResourceStore::with_get(Some(tombstone)));
    let state = state_with_store(&api_config, Arc::clone(&store) as Arc<dyn ResourceStore>);
    let app = app::build_app(state, &api_config);

    let response = delete_resource_request(app, &id.to_string()).await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "an already soft-deleted resource is a tombstone → 404"
    );
    assert!(
        store.soft_deleted().is_none(),
        "an already-tombstoned row must not be soft-deleted again"
    );
}

/// An unparsable id is 404 on delete (indistinguishable), never 400/500.
#[tokio::test]
async fn delete_resource_malformed_id_is_404() {
    let api_config = ApiConfig::for_test();
    let store = Arc::new(FakeResourceStore::with_get(None));
    let state = state_with_store(&api_config, Arc::clone(&store) as Arc<dyn ResourceStore>);
    let app = app::build_app(state, &api_config);

    let response = delete_resource_request(app, "not-a-valid-resource-id").await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "an unparsable resource id must be 404 on delete, never 500"
    );
}

/// No resource store configured ⇒ 503 on delete (same convention).
#[tokio::test]
async fn delete_resource_without_store_is_503() {
    let api_config = ApiConfig::for_test();
    let state = port_resource_state(&api_config);
    let app = app::build_app(state, &api_config);

    let response = delete_resource_request(app, &ResourceId::new().to_string()).await;
    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "an unconfigured resource store must be 503 on delete"
    );
}

/// The CAS→409 mapping, asserted directly at the type level (no fake
/// `nebula-resource` needed): the handler maps the **specific**
/// `StorageError::Conflict` variant — not a catch-all over every
/// `StorageError` — to `ApiError::Conflict` (409). Any other
/// `StorageError` stays a 500. This pins that a stale `expected_version`
/// cannot be mis-signalled as a 500 and an unrelated storage fault cannot
/// be mis-signalled as a 409.
#[test]
fn storage_cas_conflict_maps_to_409_other_storage_errors_stay_500() {
    use nebula_api::ApiError;

    let cas = nebula_api::map_resource_update_storage_error(StorageError::Conflict {
        entity: "resource",
        id: "res_x".to_owned(),
        expected: 3,
        actual: 7,
    });
    let (status, _) = cas.to_problem_details();
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a CAS StorageError::Conflict must map to 409 Conflict"
    );

    // A non-CAS storage fault must NOT be coerced to 409 — it stays 500.
    let other = nebula_api::map_resource_update_storage_error(StorageError::Connection(
        "db down".to_owned(),
    ));
    let (status, _) = other.to_problem_details();
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "a non-CAS StorageError must stay 500, never be mis-mapped to 409"
    );
    // And it is the generic Storage arm (no internal detail leak).
    assert!(
        matches!(other, ApiError::Storage(_)),
        "non-CAS storage errors must remain the opaque Storage variant"
    );
}

/// The create duplicate-slug → 409 mapping, asserted directly at the
/// type level (the API crate cannot build a populated `nebula-resource`
/// registrar to drive the full handler path — same constraint that makes
/// the CAS mapper a direct test above). A workspace `slug` is
/// workspace-unique, so a colliding create is a **caller** conflict the
/// store surfaces as `StorageError::Duplicate`: the handler must map it
/// to 409, NOT a 500 (which would mislabel a normal name clash as a
/// server fault). Any unrelated `StorageError` stays the opaque 500 — no
/// catch-all "any storage error ⇒ 409".
#[test]
fn create_duplicate_slug_maps_to_409_other_storage_errors_stay_500() {
    use nebula_api::ApiError;

    let dup = nebula_api::map_resource_create_storage_error(StorageError::Duplicate {
        entity: "resource",
        detail: "workspace slug already in use".to_owned(),
    });
    let (status, _) = dup.to_problem_details();
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a duplicate workspace slug (StorageError::Duplicate) must map to 409 Conflict, not 500"
    );

    // A non-duplicate storage fault must NOT be coerced to 409 — 500.
    let other = nebula_api::map_resource_create_storage_error(StorageError::Connection(
        "db down".to_owned(),
    ));
    let (status, _) = other.to_problem_details();
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "a non-duplicate StorageError must stay 500, never be mis-mapped to 409"
    );
    assert!(
        matches!(other, ApiError::Storage(_)),
        "non-duplicate storage errors must remain the opaque Storage variant"
    );
}

/// End-to-end interplay: a successful soft-delete followed by a GET of
/// the same id is 404 — the get-by-id filter already excludes
/// `deleted_at.is_some()`, so a deleted resource is indistinguishable
/// from a missing one. Modelled with two repos (the fake is stateless):
/// delete succeeds (204) on a live row; a GET against a fixture whose row
/// is now a tombstone is 404.
#[tokio::test]
async fn delete_then_get_same_id_is_404() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();

    // 1) DELETE a live row → 204.
    let live = get_entry(id, TEST_WS.to_owned(), "My Pool", "http_pool", 3, false);
    let delete_store = Arc::new(FakeResourceStore::with_get(Some(live)));
    let del_state = state_with_store(
        &api_config,
        Arc::clone(&delete_store) as Arc<dyn ResourceStore>,
    );
    let del_app = app::build_app(del_state, &api_config);
    let del_resp = delete_resource_request(del_app, &id.to_string()).await;
    assert_eq!(
        del_resp.status(),
        StatusCode::NO_CONTENT,
        "the soft-delete itself must be 204"
    );
    assert_eq!(
        delete_store.soft_deleted(),
        Some((test_scope(), id.to_string())),
        "soft_delete must have been issued for that id"
    );

    // 2) Post-delete the row is a tombstone; GET of the same id → 404
    //    (the get-by-id filter excludes `deleted_at.is_some()`).
    let tombstone = get_entry(id, TEST_WS.to_owned(), "My Pool", "http_pool", 3, true);
    let get_app = app::build_app(get_state(&api_config, Some(tombstone)), &api_config);
    let get_resp = get_resource_request(get_app, &id.to_string()).await;
    assert_eq!(
        get_resp.status(),
        StatusCode::NOT_FOUND,
        "a GET after soft-delete must be 404 — a deleted resource is \
         indistinguishable from a missing one"
    );
}

// ── get_resource_status (read-only runtime projection) ───────────────────────
//
// `GET .../resources/{res}/status` is a READ-ONLY runtime-status
// projection. Resource lifecycle (acquire/release/drain/reload) is owned
// by the engine and is NOT exposed over HTTP (INTEGRATION_MODEL integration seam.1):
// there is no `{res}/acquire` (or release/drain) route at all, asserted
// below as the explicit non-lifecycle guarantee.
//
// Tenant isolation composes with the read path: the handler first
// establishes config-row ownership through the SAME audited
// `fetch_owned_resource` boundary (foreign / missing / soft-deleted /
// unparsable ⇒ an indistinguishable 404, no status oracle), and only
// then projects the engine status seam for the confirmed-owned resource.
// The seam is api-safe (`nebula_engine::EngineResourceStatus` →
// `ResourceRuntimeStatus`), so the API crate never depends on
// `nebula-resource` (deny.toml `[[wrappers]]`). The status DTO carries
// phase/health only — never config or credential material (no secret echo).

/// Fake [`EngineResourceStatus`] for the handler tests.
///
/// The read-only status seam is faked at the api-safe boundary:
/// `runtime_status` returns a fixed [`ResourceRuntimeStatus`] for
/// `present_key` and `None` for everything else (the "configured but never
/// activated" path). The looked-up `(workspace, resource id)` is captured so
/// a test can prove the handler queried the seam with the confirmed-owned
/// row, never an attacker-influenced value.
struct FakeResourceStatus {
    present_key: Option<String>,
    status: ResourceRuntimeStatus,
    last_query: Mutex<Option<(String, String)>>,
}

impl FakeResourceStatus {
    /// Seam that resolves resource id `key` to `status`, and `None` for any
    /// other id.
    fn resolving(key: &str, status: ResourceRuntimeStatus) -> Self {
        Self {
            present_key: Some(key.to_owned()),
            status,
            last_query: Mutex::new(None),
        }
    }

    /// Seam that has no live runtime for ANY key (every resource is
    /// "configured but not currently active").
    fn empty() -> Self {
        Self {
            present_key: None,
            status: ResourceRuntimeStatus {
                phase: "ready",
                healthy: true,
                accepting: true,
                instances: 1,
                failures: Vec::new(),
            },
            last_query: Mutex::new(None),
        }
    }

    /// The resource id the seam was queried with, if any.
    fn queried(&self) -> Option<String> {
        self.queried_scoped().map(|(_, resource_id)| resource_id)
    }

    /// The `(workspace, resource id)` the seam was queried with, if any.
    fn queried_scoped(&self) -> Option<(String, String)> {
        self.last_query
            .lock()
            .expect("status query capture mutex not poisoned")
            .clone()
    }
}

impl EngineResourceStatus for FakeResourceStatus {
    fn runtime_status<'a>(
        &'a self,
        scope: &'a Scope,
        resource_id: &'a str,
        _row_version: u64,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Option<ResourceRuntimeStatus>, ResourceStatusError>>
                + Send
                + 'a,
        >,
    > {
        *self
            .last_query
            .lock()
            .expect("status query capture mutex not poisoned") =
            Some((scope.workspace_id.clone(), resource_id.to_owned()));
        let status = match &self.present_key {
            Some(present) if present == resource_id => Some(self.status.clone()),
            _ => None,
        };
        Box::pin(async move { Ok(status) })
    }
}

async fn get_status_request(app: axum::Router, res_id: &str) -> axum::http::Response<Body> {
    get_status_path(app, &format!("/resources/{res_id}/status")).await
}

async fn get_status_path(app: axum::Router, path: &str) -> axum::http::Response<Body> {
    let token = create_test_jwt();
    app.oneshot(
        Request::builder()
            .method("GET")
            .uri(ws_path(path))
            .header("authorization", format!("Bearer {token}"))
            .header("x-csrf-token", TEST_CSRF_TOKEN)
            .header("cookie", TEST_CSRF_COOKIE)
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap()
}

/// A live, owned resource with a live runtime ⇒ **200** + a
/// `ResourceStatusDto` projecting phase/health. The raw config must NOT
/// leak (no secret echo) and no secret/credential field may appear.
#[tokio::test]
async fn get_resource_status_owned_active_is_200_with_dto() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();
    // The stored row's `kind` is what the handler must use to key the
    // engine status seam.
    let row = get_entry(id, TEST_WS.to_owned(), "HTTP Pool", "http_pool", 3, false);
    let store: Arc<dyn ResourceStore> = Arc::new(FakeResourceStore::with_get(Some(row)));
    let status = Arc::new(FakeResourceStatus::resolving(
        &id.to_string(),
        ResourceRuntimeStatus {
            phase: "ready",
            healthy: true,
            accepting: true,
            instances: 2,
            failures: Vec::new(),
        },
    ));
    let state = state_with_store(&api_config, store).with_resource_status(Arc::clone(&status) as _);
    let app = app::build_app(state, &api_config);

    let response = get_status_request(app, &id.to_string()).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "a live owned resource with a live runtime must be 200"
    );

    let raw = String::from_utf8(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .expect("body is utf-8");

    // No secret / config material in a status body (no secret echo): the
    // fixture's config is deliberately secret-shaped.
    assert!(
        !raw.contains("secret_looking_key") && !raw.contains("do-not-leak"),
        "status response must not surface raw resource config; body: {raw}"
    );

    let json: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON body");
    assert_eq!(json["phase"], "ready", "phase must be the projected phase");
    assert_eq!(json["healthy"], true, "healthy must be projected");
    assert_eq!(json["accepting"], true, "accepting must be projected");
    assert_eq!(
        json["instances"], 2,
        "serving worker count must be projected"
    );
    assert_eq!(
        json["id"].as_str().expect("id is a string"),
        id.to_string(),
        "id must round-trip to the same res_<ULID>"
    );

    // The DTO must expose ONLY phase/health/id — never config/secret keys.
    let obj = json.as_object().expect("status body is a JSON object");
    let allowed = ["id", "phase", "healthy", "accepting", "instances"];
    for k in obj.keys() {
        assert!(
            allowed.contains(&k.as_str()),
            "status DTO leaked an unexpected field `{k}` (no config / \
             credential material may appear — no secret echo)"
        );
    }

    // The handler keyed the seam with the CONFIRMED row and its tenant.
    assert_eq!(
        status.queried_scoped(),
        Some((TEST_WS.to_owned(), id.to_string())),
        "the status seam must be queried with the owned row's workspace and id"
    );
}

/// SECURITY (tenant isolation): a resource owned by ANOTHER workspace
/// MUST be **404** — indistinguishable from missing — and the engine
/// status seam must NEVER be consulted (no cross-tenant status oracle).
/// `fetch_owned_resource` short-circuits before the seam.
#[tokio::test]
async fn get_resource_status_cross_workspace_is_404_no_status_oracle() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();

    let other_workspace = nebula_core::WorkspaceId::new().to_string();
    assert_ne!(
        other_workspace, TEST_WS,
        "the cross-workspace fixture must differ from the caller's workspace"
    );
    let foreign = get_entry(id, other_workspace, "Foreign Pool", "http_pool", 9, false);
    let store: Arc<dyn ResourceStore> = Arc::new(FakeResourceStore::with_get(Some(foreign)));
    // The seam would resolve `http_pool` — but isolation must stop the
    // request before it is ever consulted.
    let status = Arc::new(FakeResourceStatus::resolving(
        &id.to_string(),
        ResourceRuntimeStatus {
            phase: "ready",
            healthy: true,
            accepting: true,
            instances: 2,
            failures: Vec::new(),
        },
    ));
    let state = state_with_store(&api_config, store).with_resource_status(Arc::clone(&status) as _);
    let app = app::build_app(state, &api_config);

    let response = get_status_request(app, &id.to_string()).await;
    let st = response.status();
    let raw = String::from_utf8(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .expect("body is utf-8");

    assert_eq!(
        st,
        StatusCode::NOT_FOUND,
        "a resource in another workspace must be 404 (no cross-tenant \
         status; no existence leak) — got {st}, body: {raw}"
    );
    assert!(
        status.queried().is_none(),
        "the engine status seam must NOT be consulted for a \
         foreign-workspace resource — isolation short-circuits first"
    );
    assert!(
        !raw.contains("Foreign Pool")
            && !raw.contains("secret_looking_key")
            && !raw.contains("do-not-leak"),
        "cross-workspace 404 must not echo the foreign resource; body: {raw}"
    );
}

/// A soft-deleted (tombstoned) row owned by the caller's OWN workspace
/// MUST be **404** on status — a tombstone is not a resource — and the
/// engine status seam must NEVER be consulted (a deleted resource is
/// indistinguishable from a missing one; no status oracle for it).
/// `fetch_owned_resource` excludes `deleted_at.is_some()` and
/// short-circuits before the seam.
#[tokio::test]
async fn get_resource_status_soft_deleted_is_404_no_status_oracle() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();

    // Owned by the CALLER's workspace, but soft-deleted (`deleted = true`).
    let tombstone = get_entry(id, TEST_WS.to_owned(), "Deleted Pool", "http_pool", 4, true);
    let store: Arc<dyn ResourceStore> = Arc::new(FakeResourceStore::with_get(Some(tombstone)));
    // The seam would resolve `http_pool` — isolation/tombstone filter
    // must stop the request before it is ever consulted.
    let status = Arc::new(FakeResourceStatus::resolving(
        &id.to_string(),
        ResourceRuntimeStatus {
            phase: "ready",
            healthy: true,
            accepting: true,
            instances: 2,
            failures: Vec::new(),
        },
    ));
    let state = state_with_store(&api_config, store).with_resource_status(Arc::clone(&status) as _);
    let app = app::build_app(state, &api_config);

    let response = get_status_request(app, &id.to_string()).await;
    let st = response.status();
    let raw = String::from_utf8(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .expect("body is utf-8");

    assert_eq!(
        st,
        StatusCode::NOT_FOUND,
        "a soft-deleted resource must be 404 on status — a tombstone is \
         not a resource; got {st}, body: {raw}"
    );
    assert!(
        status.queried().is_none(),
        "the engine status seam must NOT be consulted for a soft-deleted \
         resource — the tombstone filter short-circuits first"
    );
    assert!(
        !raw.contains("Deleted Pool")
            && !raw.contains("secret_looking_key")
            && !raw.contains("do-not-leak"),
        "a tombstone 404 must not echo the deleted resource; body: {raw}"
    );
}

/// An unknown id is an indistinguishable 404, seam never consulted.
#[tokio::test]
async fn get_resource_status_unknown_id_is_404() {
    let api_config = ApiConfig::for_test();
    let store: Arc<dyn ResourceStore> = Arc::new(FakeResourceStore::with_get(None));
    let status = Arc::new(FakeResourceStatus::empty());
    let state = state_with_store(&api_config, store).with_resource_status(Arc::clone(&status) as _);
    let app = app::build_app(state, &api_config);

    let response = get_status_request(app, &ResourceId::new().to_string()).await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "an id with no backing row must be 404 on status"
    );
    assert!(
        status.queried().is_none(),
        "an absent target must not reach the engine status seam"
    );
}

/// An unparsable id is 404 (indistinguishable), never 400/500.
#[tokio::test]
async fn get_resource_status_malformed_id_is_404() {
    let api_config = ApiConfig::for_test();
    let store: Arc<dyn ResourceStore> = Arc::new(FakeResourceStore::with_get(None));
    let status = Arc::new(FakeResourceStatus::empty());
    let state = state_with_store(&api_config, store).with_resource_status(status as _);
    let app = app::build_app(state, &api_config);

    let response = get_status_request(app, "not-a-valid-resource-id").await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "an unparsable resource id must be 404 on status, never 500"
    );
}

/// The resource EXISTS and is owned, but has no live runtime in the
/// engine (never acquired). That is **200** with a well-defined
/// "not currently active" status — NOT 404 (the config row exists; it is
/// merely not running).
#[tokio::test]
async fn get_resource_status_owned_but_not_active_is_200_inactive() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();
    let row = get_entry(id, TEST_WS.to_owned(), "Idle Pool", "http_pool", 1, false);
    let store: Arc<dyn ResourceStore> = Arc::new(FakeResourceStore::with_get(Some(row)));
    // Seam resolves NOTHING → the owned resource is configured but not
    // currently active.
    let status = Arc::new(FakeResourceStatus::empty());
    let state = state_with_store(&api_config, store).with_resource_status(Arc::clone(&status) as _);
    let app = app::build_app(state, &api_config);

    let response = get_status_request(app, &id.to_string()).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "an owned-but-not-activated resource exists as config → 200 with \
         an inactive status, NOT 404"
    );

    let json: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .expect("valid JSON body");
    assert_eq!(
        json["phase"], "inactive",
        "a configured-but-never-activated resource must report a \
         well-defined inactive phase"
    );
    assert_eq!(
        json["healthy"], false,
        "an inactive resource is not healthy"
    );
    assert_eq!(
        json["accepting"], false,
        "an inactive resource is not accepting work"
    );
    assert_eq!(
        json["instances"], 0,
        "no worker serves an inactive resource"
    );
    assert_eq!(
        status.queried(),
        Some(id.to_string()),
        "the seam is still consulted for the owned resource (it just \
         has no live runtime)"
    );
}

/// No status backend configured ⇒ the honest non-faked path: **503**
/// (the absent-optional-backend convention — a missing optional backend
/// is 503, never a fabricated status). Ownership is still verified first (the row is
/// owned), so a 503 here is specifically "status backend missing", not
/// an isolation outcome.
#[tokio::test]
async fn get_resource_status_without_status_backend_is_503() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();
    let row = get_entry(id, TEST_WS.to_owned(), "HTTP Pool", "http_pool", 3, false);
    let store: Arc<dyn ResourceStore> = Arc::new(FakeResourceStore::with_get(Some(row)));
    // `.with_resource_status(...)` deliberately NOT called.
    let state = state_with_store(&api_config, store);
    let app = app::build_app(state, &api_config);

    let response = get_status_request(app, &id.to_string()).await;
    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "no status backend ⇒ 503 (honest None path), never a fabricated \
         status"
    );
}

/// No resource store configured ⇒ 503 (same convention as the other
/// resource endpoints), checked before any isolation/status work.
#[tokio::test]
async fn get_resource_status_without_store_is_503() {
    let api_config = ApiConfig::for_test();
    let state = port_resource_state(&api_config);
    let app = app::build_app(state, &api_config);

    let response = get_status_request(app, &ResourceId::new().to_string()).await;
    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "an unconfigured resource store must be 503 on status"
    );
}

// ── get_resource_failures (why a resource is `failed`) ───────────────────────

/// `(status, body)` of the failures read of `id`, for an app that serves `row`
/// and the runtime status `seam` gives.
async fn get_failures(
    row: Option<ResourceRow>,
    seam: Option<Arc<FakeResourceStatus>>,
    id: &str,
) -> (StatusCode, serde_json::Value) {
    let api_config = ApiConfig::for_test();
    let store: Arc<dyn ResourceStore> = Arc::new(FakeResourceStore::with_get(row));
    let mut state = state_with_store(&api_config, store);
    if let Some(seam) = seam {
        state = state.with_resource_status(seam as _);
    }
    let app = app::build_app(state, &api_config);
    let response = get_status_path(app, &format!("/resources/{id}/status/failures")).await;
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).expect("a JSON body"))
}

/// Each failure the workers report is one entry with its reason, slot, text and
/// number of workers. One without a reason is `unknown`, not left out.
#[tokio::test]
async fn get_resource_failures_says_why_a_resource_failed() {
    use nebula_storage_port::dto::{ResourceFailureReason, ResourceStatusFailure};
    let id = ResourceId::new();
    let failure = |failure, workers| ResourceRuntimeFailure { failure, workers };
    let mut failures: Vec<_> = ResourceFailureReason::ALL
        .into_iter()
        .map(|reason| failure(Some(ResourceStatusFailure::new(reason, "text")), 1))
        .collect();
    failures[0] = failure(
        Some(
            ResourceStatusFailure::new(ResourceFailureReason::CredentialMissing, "it is gone")
                .in_slot("auth"),
        ),
        2,
    );
    failures.push(failure(None, 1));
    let seam = Arc::new(FakeResourceStatus::resolving(
        &id.to_string(),
        ResourceRuntimeStatus {
            phase: "failed",
            healthy: false,
            accepting: false,
            instances: 0,
            failures,
        },
    ));
    let row = get_entry(id, TEST_WS.to_owned(), "HTTP Pool", "http_pool", 3, false);

    let (status, body) = get_failures(Some(row), Some(Arc::clone(&seam)), &id.to_string()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], id.to_string());
    let entries = body["failures"].as_array().expect("a list");
    assert_eq!(
        entries[0],
        serde_json::json!({
            "reason": "credential_missing",
            "slot": "auth",
            "message": "it is gone",
            "workers": 2,
        })
    );
    let reasons: Vec<_> = entries
        .iter()
        .map(|entry| entry["reason"].as_str().expect("a token"))
        .collect();
    let mut expected: Vec<_> = ResourceFailureReason::ALL
        .map(ResourceFailureReason::as_str)
        .to_vec();
    expected.push("unknown");
    assert_eq!(reasons, expected, "the contract names every reason");
    assert_eq!(
        seam.queried_scoped(),
        Some((TEST_WS.to_owned(), id.to_string()))
    );
}

/// A resource that serves, or that no worker runs, has nothing to explain.
#[tokio::test]
async fn get_resource_failures_is_empty_for_a_resource_that_did_not_fail() {
    let id = ResourceId::new();
    let ready = FakeResourceStatus::resolving(&id.to_string(), FakeResourceStatus::empty().status);
    for seam in [ready, FakeResourceStatus::empty()] {
        let row = get_entry(id, TEST_WS.to_owned(), "HTTP Pool", "http_pool", 3, false);
        let (status, body) = get_failures(Some(row), Some(Arc::new(seam)), &id.to_string()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["failures"], serde_json::json!([]));
    }
}

/// SECURITY (tenant isolation): a resource of another workspace, a deleted one,
/// an unknown and an unparsable id are one 404, and the status backend is not
/// asked about any of them.
#[tokio::test]
async fn get_resource_failures_of_a_resource_that_is_not_the_callers_is_404() {
    let id = ResourceId::new();
    let other_workspace = nebula_core::WorkspaceId::new().to_string();
    let foreign = get_entry(id, other_workspace, "Foreign Pool", "http_pool", 9, false);
    let deleted = get_entry(id, TEST_WS.to_owned(), "Deleted Pool", "http_pool", 4, true);
    let id = id.to_string();
    for (row, asked) in [
        (Some(foreign), id.as_str()),
        (Some(deleted), id.as_str()),
        (None, id.as_str()),
        (None, "not-a-valid-resource-id"),
    ] {
        let seam = Arc::new(FakeResourceStatus::resolving(
            &id,
            FakeResourceStatus::empty().status,
        ));
        let (status, body) = get_failures(row, Some(Arc::clone(&seam)), asked).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(seam.queried(), None);
        assert_eq!(
            body["detail"],
            format!("Resource {asked} not found"),
            "the answer tells the caller nothing but their own question"
        );
    }
}

/// Without a status backend the reason is not known: a 503, not an empty list.
#[tokio::test]
async fn get_resource_failures_without_status_backend_is_503() {
    let id = ResourceId::new();
    let row = get_entry(id, TEST_WS.to_owned(), "HTTP Pool", "http_pool", 3, false);
    let (status, _) = get_failures(Some(row), None, &id.to_string()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

/// Resource lifecycle is NOT exposed over HTTP (INTEGRATION_MODEL
/// integration seam.1). There is deliberately **no**
/// `POST .../resources/{res}/acquire` route (nor release/drain): the only
/// `{res}/...` sub-routes are the read-only `{res}/config`, `{res}/status` and
/// `{res}/status/failures` GETs.
///
/// The guarantee under test is *route absence*: a lifecycle POST must be
/// rejected exactly like any path that names no route — it must NEVER be
/// a success and never reach a resource handler. Internal authentication
/// is route-scoped and cannot mask the application's exact 404 fallback.
///
/// So the guarantee is proven structurally: `POST .../{res}/acquire` returns the
/// **same** response as `POST .../{res}/<a definitely-nonexistent
/// sub-segment>` (equivalence-to-nonexistent — there is no special
/// acquire handling), and that response is **not** a 2xx (no lifecycle
/// route handled it). A faked status or a lifecycle mutation over HTTP
/// would both be worse than this honest absence.
#[tokio::test]
async fn post_resource_acquire_route_does_not_exist() {
    let api_config = ApiConfig::for_test();
    let id = ResourceId::new();
    let row = get_entry(id, TEST_WS.to_owned(), "HTTP Pool", "http_pool", 3, false);
    let store: Arc<dyn ResourceStore> = Arc::new(FakeResourceStore::with_get(Some(row)));
    let status = Arc::new(FakeResourceStatus::resolving(
        &id.to_string(),
        ResourceRuntimeStatus {
            phase: "ready",
            healthy: true,
            accepting: true,
            instances: 2,
            failures: Vec::new(),
        },
    ));
    let state = state_with_store(&api_config, store).with_resource_status(status as _);
    let app = app::build_app(state, &api_config);
    let token = create_test_jwt();

    async fn lifecycle_post(app: axum::Router, token: &str, suffix: String) -> StatusCode {
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri(ws_path(&suffix))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .header("x-csrf-token", TEST_CSRF_TOKEN)
                .header("cookie", TEST_CSRF_COOKIE)
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    }

    // The lifecycle verb the engine owns and we deliberately do NOT mount.
    let acquire = lifecycle_post(app.clone(), &token, format!("/resources/{id}/acquire")).await;
    // A control sub-segment that unambiguously names no route.
    let control = lifecycle_post(
        app.clone(),
        &token,
        format!("/resources/{id}/__definitely_no_route__"),
    )
    .await;

    // `acquire` is handled identically to a path that names no route
    // — there is no acquire/release/drain route, so it is rejected purely
    // as "no such route", never specially.
    assert_eq!(
        acquire, control,
        "a lifecycle POST must be rejected exactly like any nonexistent \
         route — there must be NO acquire/release/drain route (resource \
         lifecycle is engine-owned, INTEGRATION_MODEL §13.1)"
    );

    // And it is unambiguously NOT a success: no lifecycle mutation can
    // ever happen over HTTP.
    assert!(
        !acquire.is_success(),
        "a lifecycle POST must NEVER succeed — got {acquire}"
    );
}
