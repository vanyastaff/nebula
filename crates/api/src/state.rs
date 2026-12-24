//! Application State
//!
//! Shared state for all handlers via Arc.
//! Contains only ports (traits) — independent of concrete implementations.

use std::sync::Arc;

use async_trait::async_trait;
use nebula_core::{OrgId, OrgRole, WorkspaceId, WorkspaceRole, id::ExecutionId, scope::Principal};
use nebula_engine::ActionRegistry;
use nebula_metrics::MetricsRegistry;
use nebula_plugin::PluginRegistry;
use nebula_storage_port::Scope;
use nebula_storage_port::dto::WorkflowVersionRecord;
use nebula_storage_port::store::{
    ControlQueue, ExecutionJournalReader, ExecutionStore, ExecutionTurnHandoff, NodeResultStore,
    ResourceStore, StartAcceptanceStore, StartReservationMaintenance, TriggerStore,
    WebhookActivationStore, WorkflowStore, WorkflowVersionStore,
};
use nebula_tenancy::{
    ScopedExecutionJournalReader, ScopedExecutionStore, ScopedExecutionTurnHandoff,
    ScopedStartAcceptanceStore, ScopedWorkflowStore, ScopedWorkflowVersionStore,
};
use tokio::sync::RwLock;

use crate::{
    config::JwtSecret, domain::auth::backend::AuthBackend, error::ApiError,
    middleware::IdempotencyStore, transport::webhook::WebhookTransport,
};

fn classify_workflow_read_error(error: nebula_storage_port::StorageError) -> ApiError {
    tracing::error!(%error, "workflow storage read failed");
    match error {
        nebula_storage_port::StorageError::Connection(_)
        | nebula_storage_port::StorageError::Internal(_) => {
            ApiError::ServiceUnavailable("Workflow storage is unavailable".into())
        },
        _ => ApiError::Internal("Workflow storage read failed".into()),
    }
}

// ── Port traits ──────────────────────────────────────────────────────────────

/// Resolves org identifiers (slug or ULID) to [`OrgId`].
#[async_trait]
pub trait OrgResolver: Send + Sync {
    /// Look up an org by its human-readable slug.
    async fn resolve_by_slug(&self, slug: &str) -> Result<OrgId, ApiError>;
}

/// Resolves workspace identifiers (slug or ULID) within an org to [`WorkspaceId`].
#[async_trait]
pub trait WorkspaceResolver: Send + Sync {
    /// Look up a workspace by its slug within the given org.
    async fn resolve_by_slug(&self, org_id: OrgId, slug: &str) -> Result<WorkspaceId, ApiError>;

    /// Verify that a typed workspace id exists and belongs to the requested
    /// organization. Parsing an id is not existence or parentage proof. A
    /// successful implementation must return the same `workspace_id`; callers
    /// reject substitution as a failed lookup.
    async fn resolve_by_id(
        &self,
        org_id: OrgId,
        workspace_id: WorkspaceId,
    ) -> Result<WorkspaceId, ApiError>;
}

/// One organisation membership row, as seen by the org/* handlers.
///
/// **Port-level type — deliberately decoupled from the wire DTO**
/// ([`crate::domain::org::dto::MemberSummary`]) per 3. It carries
/// only what the RBAC store actually knows: *who* (the resolved
/// [`Principal`]) and *what role*. There is intentionally **no** `email`
/// or `joined_at` — the membership store is the RBAC role index, not a
/// user-identity directory, so synthesizing those fields would be a
/// honest capability contract false capability (the Phase-3 "Option 1" honest contract:
/// see the module docs of [`crate::domain::org::handler`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgMember {
    /// The member's resolved principal identity.
    pub principal: Principal,
    /// The member's org-level role.
    pub role: OrgRole,
}

/// One explicit workspace membership row exposed to workspace member handlers.
///
/// This remains distinct from [`OrgMember`]: workspace grants never imply
/// organization membership, and the wire layer must not blur those scopes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceMember {
    /// The member's resolved principal identity.
    pub principal: Principal,
    /// The member's explicit workspace role.
    pub role: WorkspaceRole,
}

/// Consistent membership-role snapshot for one principal and tenant binding.
///
/// Implementations must obtain both roles from one logical snapshot (one lock
/// guard or one database transaction/read snapshot). RBAC and bounded-context
/// authorities use this method so a concurrent membership change cannot splice
/// together roles observed at different instants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TenantMembershipSnapshot {
    /// Organization role, or `None` when the principal is not a member.
    pub org_role: Option<OrgRole>,
    /// Explicit workspace role, or `None` when no explicit grant exists.
    pub workspace_role: Option<WorkspaceRole>,
}

/// Outcome of [`MembershipStore::add_member_guarded`].
///
/// The membership store enforces the **org-lockout invariant** ("an org
/// always retains ≥ 1 `OrgOwner`/`OrgAdmin`") atomically under its own
/// write lock, so a privilege-*reducing* upsert that would zero the
/// privileged set is refused at the seam — there is no check-then-act
/// window the handler could lose a race on. The handler maps each variant
/// to an HTTP status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddMemberOutcome {
    /// The member was added or their role upserted.
    Added,
    /// Refused: the write would have dropped the org's privileged
    /// (`OrgOwner | OrgAdmin`) set below one — permanent-lockout
    /// prevention. Maps to HTTP 409.
    WouldLockOut,
}

/// Outcome of [`MembershipStore::remove_member_guarded`].
///
/// Same atomic-seam contract as [`AddMemberOutcome`]: membership check,
/// lockout check, and the delete all happen under one write lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveMemberOutcome {
    /// The member row was removed.
    Removed,
    /// The principal was not a member of the org (handler maps to 404 —
    /// member existence is never disclosed cross-tenant).
    NotFound,
    /// Refused: removing this member would have dropped the org's
    /// privileged set below one. Maps to HTTP 409.
    WouldLockOut,
}

/// Membership role index for RBAC middleware **and** the org member-management
/// handlers.
///
/// This is the single contract that [`crate::middleware::rbac`] consults to
/// authorize every org/workspace request *and* that the
/// organization and workspace membership handlers read/write. A production
/// composition wires exactly one shared `Arc<dyn MembershipStore>` so a
/// membership added via [`Self::add_member_guarded`] is immediately visible
/// to the next RBAC check on the same process (no eventual-consistency
/// window — proven by
/// `tests/org_e2e.rs::added_member_is_immediately_rbac_authorized`).
/// `get_tenant_membership` is the consistent hot-path authorization read;
/// point lookups and enumeration/mutation methods back member-management
/// endpoints and focused queries. Every implementation must provide both org
/// and workspace operations; partial authorities are not representable. An
/// unwired or failed source is unavailable;
/// a successful snapshot with no organization role is an authorization denial.
/// Organization mutations are available only through the guarded operations.
/// Workspace authorization reads require an organization-bound snapshot;
/// there is no workspace-only role lookup or unguarded mutation primitive.
#[async_trait]
pub trait MembershipStore: Send + Sync {
    /// Resolve org and optional workspace roles from one logical snapshot.
    async fn get_tenant_membership(
        &self,
        org_id: OrgId,
        workspace_id: Option<WorkspaceId>,
        principal: &Principal,
    ) -> Result<TenantMembershipSnapshot, ApiError>;

    /// Return the caller's org-level role, if they are an org member.
    async fn get_org_role(
        &self,
        org_id: OrgId,
        principal: &Principal,
    ) -> Result<Option<OrgRole>, ApiError>;

    /// List every member of an org (`GET /orgs/{org}/members`).
    ///
    /// Returns role-index rows only — no user-directory fields (see
    /// [`OrgMember`]). Order is unspecified; the handler does not paginate
    /// (membership sets are bounded per org).
    async fn list_members(&self, org_id: OrgId) -> Result<Vec<OrgMember>, ApiError>;

    /// List explicit memberships for a workspace proven to belong to `org_id`.
    async fn list_workspace_members(
        &self,
        org_id: OrgId,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<WorkspaceMember>, ApiError>;

    /// Insert or replace one explicit workspace grant under its parent org.
    async fn upsert_workspace_member(
        &self,
        org_id: OrgId,
        workspace_id: WorkspaceId,
        principal: &Principal,
        role: WorkspaceRole,
    ) -> Result<(), ApiError>;

    /// Remove one explicit workspace grant under its parent org.
    ///
    /// Returns `false` when that exact parent-qualified membership is absent.
    async fn remove_workspace_member(
        &self,
        org_id: OrgId,
        workspace_id: WorkspaceId,
        principal: &Principal,
    ) -> Result<bool, ApiError>;

    /// Upsert a member **with the org-lockout invariant enforced
    /// atomically** (`POST /orgs/{org}/members`).
    ///
    /// The implementation MUST, under a single exclusive critical section
    /// (the in-memory impl: one write-guard; a storage impl: one
    /// transaction), compute the post-write privileged
    /// (`OrgOwner | OrgAdmin`) count and refuse with
    /// [`AddMemberOutcome::WouldLockOut`] if the upsert would drop it
    /// below one — covering a privilege-*reducing* upsert of the **last**
    /// privileged principal whether that is the caller themselves or a
    /// cross-target. Otherwise it upserts and returns
    /// [`AddMemberOutcome::Added`]. All *policy* checks (admin gate,
    /// role-clamp, role-precedence) remain the handler's job; only the
    /// **lockout invariant** lives here, at the lock, so no check-then-act
    /// race can bypass it.
    async fn add_member_guarded(
        &self,
        org_id: OrgId,
        principal: &Principal,
        role: OrgRole,
    ) -> Result<AddMemberOutcome, ApiError>;

    /// Remove a member **with the org-lockout invariant enforced
    /// atomically** (`DELETE /orgs/{org}/members/{principal}`).
    ///
    /// Under one exclusive critical section: if the principal is not a
    /// member → [`RemoveMemberOutcome::NotFound`]; if removing them would
    /// drop the org's privileged set below one →
    /// [`RemoveMemberOutcome::WouldLockOut`]; otherwise remove and return
    /// [`RemoveMemberOutcome::Removed`]. The membership re-check inside
    /// the critical section collapses an existence TOCTOU to a clean
    /// `NotFound`; the lockout count is consistent with the delete because
    /// both happen under the same lock.
    async fn remove_member_guarded(
        &self,
        org_id: OrgId,
        principal: &Principal,
    ) -> Result<RemoveMemberOutcome, ApiError>;

    /// Enumerate every `(org, role)` the principal is a member of
    /// (`GET /me/orgs`, and the `MeResponse.orgs_count` source). Backs the
    /// Phase-2 carry-over: this is the principal→orgs enumeration that was
    /// structurally absent when `me/list_my_orgs` was first stubbed.
    async fn list_orgs_for_principal(
        &self,
        principal: &Principal,
    ) -> Result<Vec<(OrgId, OrgRole)>, ApiError>;
}

/// Application state passed through `Router::with_state`.
#[derive(Clone)]
pub struct AppState {
    /// JWT secret used to validate Bearer tokens.
    ///
    /// Wrapped in [`JwtSecret`] so construction enforces a
    /// 32-byte minimum length and rejects the well-known development
    /// placeholder. The middleware calls `as_bytes()` — same call
    /// shape as the previous `Arc<str>`.
    pub jwt_secret: JwtSecret,

    /// Issuer and audience a bearer JWT must carry, when configured
    /// (`API_JWT_ISSUER`, `API_JWT_AUDIENCE`). `None` leaves that claim
    /// unchecked.
    pub jwt_issuer: Option<Arc<str>>,

    /// See [`Self::jwt_issuer`].
    pub jwt_audience: Option<Arc<str>>,

    /// Static API keys accepted via `X-API-Key` header.
    ///
    /// Each key must use the `nbl_sk_` prefix. Compared in constant time.
    /// An empty `Vec` means API key auth is disabled for this route group.
    pub api_keys: Arc<Vec<String>>,

    /// Optional metrics registry for Prometheus export.
    /// When `None`, the `GET /metrics` endpoint returns 503.
    pub metrics_registry: Option<Arc<MetricsRegistry>>,

    /// Optional action registry for the action catalog endpoints.
    /// When `None`, the `GET /actions` endpoints return 503.
    pub action_registry: Option<Arc<ActionRegistry>>,

    /// Webhook provider factories for webhook registration and route
    /// restoration, kept apart from [`Self::action_registry`] so a deployment
    /// can serve webhooks without claiming an action catalog. When `None`,
    /// [`Self::webhook_provider_registry`] falls back to `action_registry`.
    pub webhook_providers: Option<Arc<ActionRegistry>>,

    /// Optional plugin registry for the plugin catalog endpoints.
    /// When `None`, the `GET /plugins` endpoints return 503.
    pub plugin_registry: Option<Arc<RwLock<PluginRegistry>>>,

    /// Optional credential catalog/form read-model port. When `None`, type
    /// discovery returns 503; mutation validation remains available through
    /// the authenticated command gateway.
    pub credential_schema: Option<Arc<dyn crate::ports::credential_schema::CredentialSchemaPort>>,

    /// Optional authenticated credential command gateway. All credential CRUD,
    /// lifecycle, and acquisition operations route through this API-owned port.
    ///
    /// When `None`, every credential management/acquisition endpoint returns
    /// an honest 503 — there is no raw-store fallback path.
    ///
    /// The concrete authority/controller adapter is chosen by the deployment
    /// composition root; handlers cannot reach a raw service or store.
    pub(crate) credential_gateway:
        Option<Arc<dyn crate::ports::credential_command::CredentialCommandGateway>>,

    /// Optional webhook HTTP transport. When `None`, no `/webhooks/*`
    /// routes are mounted on the app; webhook-style `WebhookAction`
    /// triggers registered via `ActionRegistry::register_webhook`
    /// will never fire until the transport is attached.
    pub webhook_transport: Option<WebhookTransport>,

    /// Optional org-slug → [`OrgId`] resolver.
    pub org_resolver: Option<Arc<dyn OrgResolver>>,

    /// Optional workspace-slug → [`WorkspaceId`] resolver.
    pub workspace_resolver: Option<Arc<dyn WorkspaceResolver>>,

    /// Optional Plane-A authentication backend.
    ///
    /// When `Some`, the auth middleware resolves session cookies and PATs
    /// through this single contract. When `None`, only JWT and `X-API-Key`
    /// authentication paths are available.
    ///
    /// See [`crate::domain::auth::backend::AuthBackend`] for the trait
    /// surface and [`crate::domain::auth::backend::InMemoryAuthBackend`] for
    /// the default impl.
    pub auth_backend: Option<Arc<dyn AuthBackend>>,

    /// Optional outbound-email port for verification / password-reset
    /// flows. Composition roots wire a real transport here; the in-memory
    /// `InMemoryAuthBackend` keeps its own default
    /// [`crate::ports::email::EchoSink`] inbox when no port is provided,
    /// so leaving this `None` preserves legacy behaviour for callers that
    /// only build the dev backend.
    pub email_port: Option<Arc<dyn crate::ports::email::EmailPort>>,

    /// Publicly-reachable base URL for this Nebula instance, sourced
    /// from `ApiConfig::public_url` (`API_PUBLIC_URL` env). Required by
    /// the Plane-A OAuth handler to derive the canonical
    /// `redirect_uri` per ADR-0085 D-3 (recon-4) —
    /// `format!("{}/api/v1/auth/oauth/{}/callback", public_url, provider)`.
    ///
    /// Defaults to an empty string when constructed via
    /// [`Self::new`]; the composition root (`build_state`) sets
    /// it from the parsed `ApiConfig`. Empty / relative values are
    /// rejected at boot when `auth.oauth.providers` is non-empty (T2.8
    /// REQ-compose-001 Invariant 1).
    pub public_url: Arc<str>,

    /// Optional membership store for RBAC role lookups.
    pub membership_store: Option<Arc<dyn MembershipStore>>,

    /// Test-only escape hatch for harnesses that exercise tenant routes
    /// without modeling memberships. Production composition leaves this
    /// false so missing RBAC state disables tenant routes fail-closed.
    allow_insecure_tenant_rbac_bypass: bool,

    /// Optional idempotency store backing [`crate::middleware::IdempotencyLayer`].
    ///
    /// When `Some`, `build_app` mounts the layer on `api_routes` (NOT on the
    /// merged webhook transport). First-party composition currently allow-lists
    /// only internal test fixtures: product mutations require a durable atomic
    /// operation ledger before they may advertise retry safety. When `None`,
    /// completed-response caching is disabled.
    ///
    /// See idempotency backend for the backend selection contract; the composition root
    /// chooses between [`crate::middleware::InMemoryIdempotencyStore`] and a
    /// PG-backed bridge (`StorageBackedIdempotencyStore<PgHttpIdempotencyStore>`)
    /// based on `ApiConfig.idempotency.backend`.
    pub idempotency_store: Option<Arc<dyn IdempotencyStore>>,

    /// Optional trigger config store (ADR-0096 — spec-16 `triggers`).
    ///
    /// The **undecorated** base store. Per-request / per-tenant code wraps it
    /// in `nebula_tenancy::ScopedTriggerStore::new(store, scope)` at the call
    /// site; the bootstrap pathway calls through it via `TriggerStoreSpecLookup`
    /// which always supplies the activation row's own `scope`.
    ///
    /// Required for the webhook-bootstrap READ path: each `webhook_activations`
    /// row carries only routing/token/scope/workflow/mode data; the handler-build
    /// inputs (`provider`, `secret_id`, replay knobs) live in
    /// `triggers.config.webhook_activation`. Wire this alongside
    /// `webhook_activation_store` so `bootstrap_webhook_activations` can
    /// reconstruct a handler after a restart.
    ///
    /// When `None`, `bootstrap_webhook_activations` skips every row (spec lookup
    /// returns `None` for the absent store path) and `/internal/v1/webhooks/reload`
    /// returns 503.
    pub trigger_store: Option<Arc<dyn TriggerStore>>,

    /// Optional webhook-activation port store (ADR-0096 — B-world, spec-16 aligned).
    ///
    /// The undecorated base store; per-request code builds
    /// `ScopedWebhookActivationStore::new(store, scope)` where a tenant-scoped
    /// operation is needed. System-surface calls (`resolve_by_token`,
    /// `list_all_active`) go directly through the undecorated store.
    ///
    /// When `Some`, the mint-persist wrapper persists capability tokens at
    /// activation time and `resolve_by_token` is real (not conformance-only).
    /// When `None`, the fallback is the in-memory routing map only (tokens lost
    /// on restart — pre-ADR-0096 behaviour).
    pub webhook_activation_store: Option<Arc<dyn WebhookActivationStore>>,

    /// Optional lifecycle event bus (webhook activation — E2).
    ///
    /// Producers (storage CRUD callsites) emit
    /// `TriggerLifecycleEvent`s on this bus; future subscribers reapply
    /// the change without a full reload. Producer wiring is deferred.
    pub trigger_lifecycle_bus: Option<crate::transport::webhook::TriggerLifecycleBus>,

    /// Webhook credential resolver (webhook activation — E1+E3).
    ///
    /// Required for storage-driven slug bootstrap and admin reload.
    pub webhook_secret_resolver: Option<Arc<dyn crate::transport::webhook::WebhookSecretResolver>>,

    /// B-world webhook ctx-template factory (ADR-0096 — E1+E3).
    ///
    /// Builds [`nebula_action::TriggerRuntimeContext`] from a B-world
    /// `WebhookActivationRecord` (carries `scope`, `trigger_id`, `workflow_id`).
    pub webhook_ctx_factory_b:
        Option<Arc<dyn crate::transport::webhook::WebhookActivationContextFactory>>,

    /// B-world trigger-config spec lookup (ADR-0096 — E1+E3).
    ///
    /// Resolves the `WebhookActivationSpec` stored in `triggers.config` for a
    /// given `trigger_id`. Required for bootstrap and admin reload — the B-world
    /// row is lean (routing + token only); handler-build inputs live in the trigger config.
    pub webhook_spec_lookup: Option<Arc<dyn crate::transport::webhook::TriggerSpecLookup>>,

    /// Internal-routes shared token (webhook activation — E3).
    ///
    /// Required for `POST /internal/v1/webhooks/reload`. When `None`,
    /// every request to `/internal/v1/...` returns 503.
    pub internal_shared_token: Option<Arc<str>>,

    /// Spec-16 scoped execution-store port handle.
    ///
    /// Handlers read / transition execution state through this
    /// already-scoped port. The composition root wraps the raw adapter
    /// in the `nebula-tenancy` decorator so the handle is tenant-bound
    /// before it reaches `AppState`.
    pub execution_store: Arc<dyn ExecutionStore>,

    /// Spec-16 scoped workflow-version port handle (resume / definition
    /// lookup — the split model stores the definition here).
    pub workflow_version_store: Arc<dyn WorkflowVersionStore>,

    /// Spec-16 scoped workflow-row port handle. Workflow CRUD reads /
    /// mutates the workflow row + its versions through this scoped port
    /// pair; the spec-16 split stores the definition on version records,
    /// so this is always wired with [`Self::workflow_version_store`].
    pub workflow_store: Arc<dyn WorkflowStore>,

    /// Spec-16 scoped control-queue port handle (the cancel / start
    /// enqueue durable outbox — durable control queue). Every control signal is
    /// enqueued here; the engine dispatcher drains it.
    pub control_queue: Arc<dyn ControlQueue>,

    /// Owner of keyed start acceptance.
    ///
    /// Start acceptance does **not** go through [`Self::execution_store`] plus
    /// [`Self::control_queue`]: those are two writes on two connections, which
    /// cannot reserve a start key, cannot make the execution row and its Start
    /// command atomic, and leave a retry free to mint a second execution. This
    /// handle owns all three writes in one commit. It must be backed by the
    /// same backend as `execution_store` and `control_queue`.
    pub(crate) start_acceptance: Arc<dyn StartAcceptanceStore>,
    /// Atomic control-turn owner, always rebound to the authenticated tenant.
    turn_handoff: Arc<dyn ExecutionTurnHandoff>,
    /// Process-wide retention authority, kept separate from tenant-scoped start access.
    start_reservation_maintenance: Arc<dyn StartReservationMaintenance>,

    /// Runtime-owned compilation, exact catalog installation and atomic publication.
    /// Activation is unavailable until the composition root supplies this capability.
    pub workflow_activation: Option<Arc<nebula_engine::WorkflowActivationService>>,
    /// Runtime-owned atomic start admission and original-command replay.
    pub workflow_start: Option<Arc<nebula_engine::WorkflowStartService>>,
    /// Says what keeps an execution of another build from going on under this
    /// one. Without it the read of an execution does not tell.
    pub execution_carry_over: Option<Arc<nebula_engine::ExecutionCarryOverService>>,

    /// Spec-16 scoped node-result port handle (per-node output reads on
    /// the outputs endpoint).
    pub node_result_store: Arc<dyn NodeResultStore>,

    /// Spec-16 scoped journal-reader port handle (execution log reads).
    pub journal_reader: Arc<dyn ExecutionJournalReader>,

    /// Optional scoped resource store for the resource catalog endpoints.
    ///
    /// When `None`, the resource catalog endpoints report `503 Service
    /// Unavailable`. Set via [`AppState::with_resource_store`].
    pub resource_store: Option<Arc<dyn ResourceStore>>,

    /// Optional closed `kind → registrar` allowlist used to **validate**
    /// a resource config before it is persisted (`POST .../resources`).
    ///
    /// This is the config-CRUD validation seam, not engine activation:
    /// [`ResourceActivatorRegistry::validate`](nebula_engine::ResourceActivatorRegistry::validate)
    /// runs the kind's `R::Config` schema + closed-set guard with **no**
    /// `nebula_resource::Manager` mutation — live registration stays an
    /// engine-activation concern (INTEGRATION_MODEL integration seam.1). When `None`,
    /// `create_resource` fails closed (422) rather than persist an
    /// unvalidated config. Set via
    /// [`AppState::with_resource_registrars`].
    pub resource_registrars: Option<Arc<nebula_engine::ResourceActivatorRegistry>>,

    /// Loads what forms offer within limits shared by all requests.
    pub(crate) form_sources: nebula_engine::FormSources,

    /// Optional **read-only** resource runtime-status port.
    ///
    /// Projects a live resource's lifecycle phase in api-safe types
    /// ([`EngineResourceStatus`](nebula_engine::EngineResourceStatus) →
    /// [`ResourceRuntimeStatus`](nebula_engine::ResourceRuntimeStatus)) so
    /// the resource-status endpoint never imports `nebula-resource`
    /// (deny.toml `[[wrappers]]`: no upward deps from API). This is the
    /// status counterpart of the engine's resource accessor: it observes
    /// a phase and **cannot** mutate a resource — there is no
    /// acquire/release/drain seam here (resource lifecycle is
    /// engine-owned, INTEGRATION_MODEL integration seam.1). When `None`, the
    /// `GET .../resources/{res}/status` endpoint reports `503 Service
    /// Unavailable` (the catalog None-convention — never a fabricated
    /// status). Set via [`AppState::with_resource_status`]; compose in
    /// production as `nebula_engine::StoredResourceStatus` over the status
    /// store the workers publish into.
    pub resource_status: Option<Arc<dyn nebula_engine::EngineResourceStatus>>,

    /// Resume-token store for the W-S3d webhook→Resume producer
    /// (`POST /resume`).
    ///
    /// The **undecorated** (global) store — `consume` is a hash-keyed
    /// atomic delete with no tenant parameter; scope is read FROM the
    /// returned row (confused-deputy boundary is the absence of any
    /// tenant extractor on the resume handler).  Setting a
    /// `ScopedResumeTokenStore` here would be incorrect: the decorator
    /// adds per-scope filtering that the consume primitive intentionally
    /// lacks (`ResumeTokenStore` doc: "no `scope` parameter by design").
    ///
    /// When `None`, `POST /resume` returns `503 Service Unavailable`.
    /// Set via [`AppState::with_resume_token_store`].
    pub resume_token_store: Option<Arc<dyn nebula_storage_port::store::ResumeTokenStore>>,

    /// Resume producer for the W-S3d webhook→Resume path (`POST /resume`).
    ///
    /// `peek` is a read-only lookup (reject wrong-kind / expired tokens, surface
    /// storage faults as `503`); `consume_and_enqueue_resume` burns the token
    /// and enqueues the `Resume` in ONE transaction, closing the consume-then-
    /// enqueue durability gap (a failed enqueue rolls back, leaving the token
    /// live for retry).
    ///
    /// Like `resume_token_store`, this is the **undecorated** (global) store —
    /// the lookup is hash-keyed with no tenant parameter; scope is read FROM the
    /// row (confused-deputy boundary = the absence of any tenant extractor on
    /// the resume handler).
    ///
    /// When `None`, `POST /resume` returns `503 Service Unavailable`.
    /// Set via [`AppState::with_resume_producer`].
    pub resume_producer: Option<Arc<dyn nebula_storage_port::store::ResumeProducer>>,

    /// Rate limiters + clock for the W-S3d `POST /resume` handler.
    ///
    /// Bundled as [`crate::transport::webhook::resume::ResumeHandlerComponents`]
    /// so the three `WebhookRateLimiter` instances (IP / global / tenant)
    /// and the injectable clock are wired at the composition root rather
    /// than constructed per-request.  When `None`, `POST /resume` returns
    /// `503 Service Unavailable` (same fail-closed convention as
    /// `resume_token_store`).  Set via
    /// [`AppState::with_resume_handler_components`].
    pub resume_handler_components:
        Option<crate::transport::webhook::resume::ResumeHandlerComponents>,
}

impl AppState {
    /// Bind start acceptance to one authenticated tenant.
    #[must_use]
    pub fn start_acceptance_scoped(&self, scope: &Scope) -> Arc<dyn StartAcceptanceStore> {
        Arc::new(ScopedStartAcceptanceStore::new(
            Arc::clone(&self.start_acceptance),
            scope.clone(),
        ))
    }

    /// Bind atomic control-turn acceptance to one authenticated tenant.
    #[must_use]
    pub fn turn_handoff_scoped(&self, scope: &Scope) -> Arc<dyn ExecutionTurnHandoff> {
        Arc::new(ScopedExecutionTurnHandoff::new(
            Arc::clone(&self.turn_handoff),
            scope.clone(),
        ))
    }

    /// Build the process-wide expired-authentication sweep, or `None` when no
    /// auth backend is mounted or `interval` is zero.
    #[must_use]
    pub fn auth_expiry_sweeper(
        &self,
        interval: std::time::Duration,
    ) -> Option<crate::auth_expiry_sweep::AuthExpirySweeper> {
        crate::auth_expiry_sweep::AuthExpirySweeper::new(
            Arc::clone(self.auth_backend.as_ref()?),
            interval,
        )
    }

    /// Build the process-wide reservation retention task without exposing the
    /// raw storage capability to request handlers.
    #[must_use]
    pub fn start_reservation_sweeper(
        &self,
        retention: std::time::Duration,
        interval: std::time::Duration,
    ) -> Option<crate::start_reservation_sweep::StartReservationSweeper> {
        crate::start_reservation_sweep::StartReservationSweeper::new(
            Arc::clone(&self.start_reservation_maintenance),
            retention,
            interval,
        )
    }

    /// Create new AppState with provided dependencies.
    ///
    /// `jwt_secret` is a validated [`JwtSecret`]. Obtain one from
    /// [`crate::config::ApiConfig::from_env`] (production) or
    /// `ApiConfig::for_test` (tests with the `test-util` feature).
    /// The six handles are the **raw, undecorated** port adapters: the
    /// per-request tenant `Scope` is applied by the `AppState` accessors
    /// at call time (a fresh request-scoped `nebula-tenancy` decorator
    /// per call), not baked in once here — binding a fixed scope at
    /// construction is exactly what collapsed every tenant into one
    /// shared bucket. The spec-16 split stores a workflow's definition on
    /// its version records, so `workflow_store` and
    /// `workflow_version_store` are always wired together.
    // guard-justified: one positional handle per storage port. Bundling them
    // into a params struct just moves the arity to that struct's literal at
    // every composition root, and loses the compiler's "you forgot to wire a
    // port" error when a new port is added.
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        workflow_store: Arc<dyn WorkflowStore>,
        workflow_version_store: Arc<dyn WorkflowVersionStore>,
        execution_store: Arc<dyn ExecutionStore>,
        node_result_store: Arc<dyn NodeResultStore>,
        journal_reader: Arc<dyn ExecutionJournalReader>,
        control_queue: Arc<dyn ControlQueue>,
        start_acceptance: Arc<dyn StartAcceptanceStore>,
        turn_handoff: Arc<dyn ExecutionTurnHandoff>,
        start_reservation_maintenance: Arc<dyn StartReservationMaintenance>,
        jwt_secret: JwtSecret,
    ) -> Self {
        Self {
            jwt_secret,
            jwt_issuer: None,
            jwt_audience: None,
            api_keys: Arc::new(Vec::new()),
            metrics_registry: None,
            action_registry: None,
            webhook_providers: None,
            plugin_registry: None,
            credential_schema: None,
            credential_gateway: None,
            webhook_transport: None,
            org_resolver: None,
            workspace_resolver: None,
            auth_backend: None,
            email_port: None,
            public_url: Arc::from(""),
            membership_store: None,
            allow_insecure_tenant_rbac_bypass: false,
            idempotency_store: None,
            trigger_store: None,
            webhook_activation_store: None,
            trigger_lifecycle_bus: None,
            webhook_secret_resolver: None,
            webhook_ctx_factory_b: None,
            webhook_spec_lookup: None,
            internal_shared_token: None,
            execution_store,
            workflow_version_store,
            workflow_store,
            control_queue,
            start_acceptance,
            turn_handoff,
            start_reservation_maintenance,
            workflow_activation: None,
            workflow_start: None,
            execution_carry_over: None,
            node_result_store,
            journal_reader,
            resource_store: None,
            resource_registrars: None,
            form_sources: nebula_engine::FormSources::default(),
            resource_status: None,
            resume_token_store: None,
            resume_producer: None,
            resume_handler_components: None,
        }
    }

    /// Read a workflow's stored definition for the caller's tenant, or
    /// `None` if absent. The spec-16 split stores the definition on the
    /// highest-numbered published version record, read through a freshly
    /// bound decorator pair keyed by `scope`.
    pub(crate) async fn workflow_definition_scoped(
        &self,
        scope: &Scope,
        id: nebula_core::id::WorkflowId,
    ) -> Result<Option<serde_json::Value>, ApiError> {
        Ok(self
            .workflow_published_version_scoped(scope, id)
            .await?
            .map(|version| version.definition))
    }

    /// Read the published workflow-version row for the caller's tenant, its
    /// definition in the current document format. A definition that cannot be
    /// moved to that format is returned as it is stored, so that its author can
    /// see and repair it.
    pub(crate) async fn workflow_published_version_scoped(
        &self,
        scope: &Scope,
        id: nebula_core::id::WorkflowId,
    ) -> Result<Option<WorkflowVersionRecord>, ApiError> {
        let rows = ScopedWorkflowStore::new(Arc::clone(&self.workflow_store), scope.clone());
        let versions = ScopedWorkflowVersionStore::new(
            Arc::clone(&self.workflow_version_store),
            scope.clone(),
        );
        let id_str = id.to_string();
        let Some(_row) = rows
            .get(scope, &id_str)
            .await
            .map_err(classify_workflow_read_error)?
        else {
            return Ok(None);
        };
        let mut published = versions
            .get_published(scope, &id_str)
            .await
            .map_err(classify_workflow_read_error)?;
        if let Some(version) = &mut published
            && let Err(error) = nebula_workflow::upgrade_document(&mut version.definition)
        {
            tracing::warn!(workflow_id = %id, %error, "stored workflow keeps its old format");
        }
        Ok(published)
    }

    /// Read a workflow's revision and published version, or `None` if absent,
    /// scoped to the caller's tenant. The workflow row + its published
    /// version's definition are read through a freshly bound
    /// `nebula-tenancy` decorator pair keyed by `scope` (the
    /// confused-deputy boundary is the decorator, bound per request). The
    /// row carries no definition (spec-16 split), so a row with no
    /// published version is treated as absent — preserving the
    /// caller-visible "exists ⇒ has a definition" invariant.
    pub(crate) async fn workflow_with_version_scoped(
        &self,
        scope: &Scope,
        id: nebula_core::id::WorkflowId,
    ) -> Result<Option<(u64, WorkflowVersionRecord)>, ApiError> {
        let rows = ScopedWorkflowStore::new(Arc::clone(&self.workflow_store), scope.clone());
        let id_str = id.to_string();
        let Some(row) = rows
            .get(scope, &id_str)
            .await
            .map_err(classify_workflow_read_error)?
        else {
            return Ok(None);
        };
        Ok(self
            .workflow_published_version_scoped(scope, id)
            .await?
            .map(|published| (row.version, published)))
    }

    /// Persist a workflow definition with optimistic concurrency, as a
    /// **single atomic unit of work** via
    /// [`WorkflowStore::save_with_published_version`], scoped to the
    /// caller's tenant.
    ///
    /// Spec-16 splits the workflow row from its version records and a
    /// row's definition lives on its published version — so a row without
    /// a published version is invisible to every reader ("the workflow
    /// vanished"). This commits the row and its published version
    /// together (one DB transaction per SQL backend, one mutex-guarded
    /// section in-memory) — both land or neither does. The atomic unit
    /// runs through a freshly bound `ScopedWorkflowStore`, so it commits
    /// into the caller's real tenant `scope` and the decorator rebinds
    /// the embedded record scope to it (a forged cross-tenant record
    /// cannot escape the bound tenant).
    ///
    /// `version == 0` creates the workflow row at version 1 plus version
    /// record #1; otherwise it CAS-bumps the row counter to `version + 1`
    /// and appends the new published version record. A CAS miss maps to
    /// [`ApiError::Conflict`] with the exact message the legacy handler
    /// produced, so callers stay byte-identical.
    pub(crate) async fn workflow_save_scoped(
        &self,
        scope: &Scope,
        id: nebula_core::id::WorkflowId,
        version: u64,
        definition: serde_json::Value,
    ) -> Result<(), ApiError> {
        let rows = ScopedWorkflowStore::new(Arc::clone(&self.workflow_store), scope.clone());
        let id_str = id.to_string();
        let conflict =
            || ApiError::Conflict("Workflow was modified by another request".to_string());

        // `version == 0` → create (row v1 + version #1); else CAS the row
        // to `version + 1` and append version `version + 1`. The slug is
        // the workflow id string — unique per tenant among active rows,
        // all the partial-unique index requires (this REST surface has no
        // author-facing slug concept).
        let (row_version, ver_number, expected) = if version == 0 {
            (1u64, 1u32, None)
        } else {
            let next = version + 1;
            (next, u32::try_from(next).unwrap_or(u32::MAX), Some(version))
        };

        rows.save_with_published_version(
            scope,
            nebula_storage_port::dto::WorkflowRecord {
                id: id_str.clone(),
                scope: scope.clone(),
                version: row_version,
                slug: id_str.clone(),
            },
            WorkflowVersionRecord {
                activation: None,
                workflow_id: id_str,
                number: ver_number,
                published: true,
                pinned: false,
                definition,
            },
            expected,
        )
        .await
        .map_err(|e| match e {
            // The tenant resolved by the middleware vanished before the
            // write: the workspace is gone, not concurrently modified.
            nebula_storage_port::StorageError::NotFound {
                entity: "workspace",
                ..
            } => ApiError::NotFound("workspace not found".to_string()),
            // A row/version conflict, a missing row on CAS, or a
            // duplicate (create raced, or the version slot is taken)
            // all mean "modified by another request" — the exact
            // legacy message, byte-identical for callers.
            nebula_storage_port::StorageError::Conflict { .. }
            | nebula_storage_port::StorageError::NotFound { .. }
            | nebula_storage_port::StorageError::Duplicate { .. } => conflict(),
            other => ApiError::Internal(format!("Failed to save workflow: {other}")),
        })
    }

    /// Soft-delete a workflow scoped to the caller's tenant via
    /// `WorkflowStore::soft_delete` (a missing row ⇒ `false`). Returns
    /// `true` iff a row existed in the tenant and was removed.
    pub(crate) async fn workflow_delete_scoped(
        &self,
        scope: &Scope,
        id: nebula_core::id::WorkflowId,
    ) -> Result<bool, ApiError> {
        let rows = ScopedWorkflowStore::new(Arc::clone(&self.workflow_store), scope.clone());
        match rows.soft_delete(scope, &id.to_string()).await {
            Ok(()) => Ok(true),
            Err(nebula_storage_port::StorageError::NotFound { .. }) => Ok(false),
            Err(e) => Err(ApiError::Internal(format!(
                "Failed to delete workflow: {e}"
            ))),
        }
    }

    /// List workflows for the caller's tenant with pagination, ordered
    /// by `(created_at, id)`. Rows + each row's published definition are
    /// read through a freshly bound decorator pair, so the listing is the
    /// caller's tenant only. The spec-16 split has no `created_at` column,
    /// so the ordering is reconstructed from the definition JSON's
    /// `created_at` via the dual-format [`extract_timestamp`] helper
    /// (RFC3339 string or legacy i64), falling back to id order when
    /// absent or unparseable.
    ///
    /// [`extract_timestamp`]: crate::domain::workflow::handler::extract_timestamp
    pub(crate) async fn workflow_list_scoped(
        &self,
        scope: &Scope,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<(nebula_core::id::WorkflowId, WorkflowVersionRecord)>, ApiError> {
        let rows_store = ScopedWorkflowStore::new(Arc::clone(&self.workflow_store), scope.clone());
        let versions = ScopedWorkflowVersionStore::new(
            Arc::clone(&self.workflow_version_store),
            scope.clone(),
        );
        let listed = rows_store
            .list(scope)
            .await
            .map_err(|e| ApiError::Internal(format!("Failed to list workflows: {e}")))?;
        let mut out: Vec<(nebula_core::id::WorkflowId, i64, WorkflowVersionRecord)> =
            Vec::with_capacity(listed.len());
        for row in listed {
            let Some(published) = versions
                .get_published(scope, &row.id)
                .await
                .map_err(|e| ApiError::Internal(format!("Failed to list workflows: {e}")))?
            else {
                // A row with no published version has no definition to
                // surface (mirrors `workflow_with_version`).
                continue;
            };
            let wid = nebula_core::id::WorkflowId::parse(&row.id).map_err(|e| {
                ApiError::Internal(format!("stored workflow id {:?} invalid: {e}", row.id))
            })?;
            // The definition JSON stores `created_at` as an RFC3339 string
            // (canonical `DateTime<Utc>` serialization), while the legacy
            // write path used a raw i64. `extract_timestamp` accepts both,
            // so the `(created_at, id)` ordering stays stable across either
            // shape — a plain `as_i64` would coerce every RFC3339 row to 0
            // and collapse the sort to id-only.
            let created = crate::domain::workflow::handler::extract_timestamp(
                &published.definition,
                "created_at",
            )
            .unwrap_or(0);
            out.push((wid, created, published));
        }
        // Contract: ORDER BY created_at, id.
        out.sort_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| a.0.to_string().cmp(&b.0.to_string()))
        });
        Ok(out
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(id, _, published)| (id, published))
            .collect())
    }

    /// Total workflow count for the caller's tenant (matches
    /// [`Self::workflow_list_scoped`]'s filter scope) via the
    /// `WorkflowStore::count` port — a `SELECT COUNT(*)` through a
    /// freshly bound decorator on the SQL backends, not an `O(n)`
    /// `list().len()` (pagination totals are on the hot path).
    pub(crate) async fn workflow_count_scoped(&self, scope: &Scope) -> Result<usize, ApiError> {
        let rows = ScopedWorkflowStore::new(Arc::clone(&self.workflow_store), scope.clone());
        rows.count(scope)
            .await
            .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
            .map_err(|e| ApiError::Internal(format!("Failed to count workflows: {e}")))
    }

    /// One page of the caller's execution history — read through a freshly
    /// bound `ScopedExecutionStore`, so the page is that tenant only.
    pub(crate) async fn execution_history_scoped(
        &self,
        scope: &Scope,
        query: &nebula_storage_port::ExecutionHistoryQuery,
    ) -> Result<nebula_storage_port::ExecutionHistoryPage, ApiError> {
        let store = ScopedExecutionStore::new(Arc::clone(&self.execution_store), scope.clone());
        store
            .list_history(scope, query)
            .await
            .map_err(|e| ApiError::Internal(format!("Failed to list executions: {e}")))
    }

    /// Read an execution's persisted `(version, state-json)` for the
    /// caller's tenant, or `None` if absent. Read through a freshly bound
    /// `ScopedExecutionStore`, so a cross-tenant id resolves to `None`
    /// (never another tenant's state). `context` labels the error.
    pub(crate) async fn execution_state_scoped(
        &self,
        scope: &Scope,
        execution_id: ExecutionId,
        context: &str,
    ) -> Result<Option<(u64, serde_json::Value)>, ApiError> {
        let store = ScopedExecutionStore::new(Arc::clone(&self.execution_store), scope.clone());
        store
            .get(scope, &execution_id.to_string())
            .await
            .map(|opt| opt.map(|r| (r.version, r.state)))
            .map_err(|e| ApiError::Internal(format!("Failed to {context} execution: {e}")))
    }

    /// The shared execution control-command service over this state's stores
    /// (and the resume producer, when one is wired).
    pub(crate) fn execution_commands(&self) -> nebula_engine::ExecutionCommandService {
        let mut service = nebula_engine::ExecutionCommandService::new(
            Arc::clone(&self.execution_store),
            Arc::clone(&self.control_queue),
        );
        if let Some(producer) = &self.resume_producer {
            service = service.with_resume_producer(Arc::clone(producer));
        }
        match &self.metrics_registry {
            Some(registry) => service.with_metrics((**registry).clone()),
            None => service,
        }
    }

    /// Read one authoritative snapshot through the caller's tenant decorator.
    pub(crate) async fn execution_record_scoped(
        &self,
        scope: &Scope,
        execution_id: ExecutionId,
    ) -> Result<Option<nebula_storage_port::dto::ExecutionRecord>, ApiError> {
        let store = ScopedExecutionStore::new(Arc::clone(&self.execution_store), scope.clone());
        store
            .get(scope, &execution_id.to_string())
            .await
            .map_err(|_| ApiError::Internal("Failed to read execution snapshot".into()))
    }

    /// Load an execution's journal entries for the caller's tenant —
    /// read through a freshly bound `ScopedExecutionJournalReader`,
    /// confined to that tenant.
    pub(crate) async fn execution_journal_scoped(
        &self,
        scope: &Scope,
        execution_id: ExecutionId,
    ) -> Result<Vec<serde_json::Value>, ApiError> {
        let reader =
            ScopedExecutionJournalReader::new(Arc::clone(&self.journal_reader), scope.clone());
        reader
            .get_journal(scope, &execution_id.to_string())
            .await
            .map(|entries| entries.into_iter().map(|e| e.payload).collect())
            .map_err(|e| ApiError::Internal(format!("Failed to load logs: {e}")))
    }

    /// Set the static API keys accepted via `X-API-Key` header.
    ///
    /// Each key should use the `nbl_sk_` prefix. Keys are compared in constant
    /// time inside the auth middleware.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_api_keys(mut self, keys: Vec<String>) -> Self {
        self.api_keys = Arc::new(keys);
        self
    }

    /// Require bearer JWTs to name this issuer and audience. `None` leaves
    /// the claim unchecked.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_jwt_claims(mut self, issuer: Option<String>, audience: Option<String>) -> Self {
        self.jwt_issuer = issuer.map(Arc::from);
        self.jwt_audience = audience.map(Arc::from);
        self
    }

    /// Attach a metrics registry for Prometheus export via `GET /metrics`.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_metrics_registry(mut self, registry: Arc<MetricsRegistry>) -> Self {
        self.metrics_registry = Some(registry);
        self
    }

    /// Attach an action registry for the action catalog endpoints.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_action_registry(mut self, registry: Arc<ActionRegistry>) -> Self {
        self.action_registry = Some(registry);
        self
    }

    /// Install the runtime-owned workflow activation capability.
    #[must_use]
    pub fn with_workflow_activation(
        mut self,
        service: Arc<nebula_engine::WorkflowActivationService>,
    ) -> Self {
        self.workflow_activation = Some(service);
        self
    }

    /// Install the runtime owner of keyed and unkeyed starts.
    #[must_use]
    pub fn with_workflow_start(
        mut self,
        service: Arc<nebula_engine::WorkflowStartService>,
    ) -> Self {
        self.workflow_start = Some(service);
        self
    }

    /// Let the read of an execution say what keeps it from going on under this
    /// build.
    #[must_use]
    pub fn with_execution_carry_over(
        mut self,
        service: Arc<nebula_engine::ExecutionCarryOverService>,
    ) -> Self {
        self.execution_carry_over = Some(service);
        self
    }

    /// Set how forms load what they offer. Without it, a source that works with a
    /// credential reports `503 Service Unavailable`.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_form_sources(mut self, sources: nebula_engine::FormSources) -> Self {
        self.form_sources = sources;
        self
    }

    /// Attach a plugin registry for the plugin catalog endpoints.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_plugin_registry(mut self, registry: Arc<RwLock<PluginRegistry>>) -> Self {
        self.plugin_registry = Some(registry);
        self
    }

    /// Attach the credential catalog/form read model. It never validates
    /// mutation payloads; when absent, only type-discovery endpoints return
    /// an honest 503.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_credential_schema(
        mut self,
        port: Arc<dyn crate::ports::credential_schema::CredentialSchemaPort>,
    ) -> Self {
        self.credential_schema = Some(port);
        self
    }

    /// Attach the authenticated credential command gateway. Without it every
    /// credential management/acquisition endpoint returns an honest 503.
    #[must_use = "builder methods must be chained or built"]
    #[cfg(any(test, feature = "test-util", feature = "first-party-composition"))]
    #[doc(hidden)]
    pub fn with_credential_gateway(
        mut self,
        gateway: Arc<dyn crate::ports::credential_command::CredentialCommandGateway>,
    ) -> Self {
        self.credential_gateway = Some(gateway);
        self
    }

    /// Attach a webhook HTTP transport. The router the transport
    /// exposes gets merged into the main app router in `build_app`.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_webhook_transport(mut self, transport: WebhookTransport) -> Self {
        self.webhook_transport = Some(transport);
        self
    }

    /// Attach an org resolver for slug-to-ID lookups.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_org_resolver(mut self, resolver: Arc<dyn OrgResolver>) -> Self {
        self.org_resolver = Some(resolver);
        self
    }

    /// Attach a workspace resolver for slug-to-ID lookups.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_workspace_resolver(mut self, resolver: Arc<dyn WorkspaceResolver>) -> Self {
        self.workspace_resolver = Some(resolver);
        self
    }

    /// Attach a Plane-A authentication backend.
    ///
    /// Replaces the older `with_session_store` builder; the same slot now
    /// drives session resolution, password login, MFA, PATs, and Plane-A
    /// OAuth via [`crate::domain::auth::backend::AuthBackend`].
    #[must_use = "builder methods must be chained or built"]
    pub fn with_auth_backend(mut self, backend: Arc<dyn AuthBackend>) -> Self {
        self.auth_backend = Some(backend);
        self
    }

    /// Attach an outbound-email port for verification / password-reset
    /// flows.
    ///
    /// The default in-memory `AuthBackend` owns its own dev
    /// [`crate::ports::email::EchoSink`] inbox when this slot is `None`;
    /// production composition roots wire a real transport here so a
    /// storage-backed `AuthBackend` impl can delegate delivery to it.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_email_port(mut self, port: Arc<dyn crate::ports::email::EmailPort>) -> Self {
        self.email_port = Some(port);
        self
    }

    /// Set the publicly-reachable base URL for this Nebula instance.
    /// Required for Plane-A OAuth `redirect_uri` derivation per
    /// ADR-0085 D-3. Composition roots call this with
    /// `ApiConfig::public_url`. Tests can pass any absolute URL.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_public_url(mut self, public_url: impl Into<Arc<str>>) -> Self {
        self.public_url = public_url.into();
        self
    }

    /// Attach a membership store for RBAC role lookups.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_membership_store(mut self, store: Arc<dyn MembershipStore>) -> Self {
        self.membership_store = Some(store);
        self
    }

    /// Whether tenant RBAC is explicitly bypassed for test harnesses.
    pub(crate) const fn allow_insecure_tenant_rbac_bypass(&self) -> bool {
        self.allow_insecure_tenant_rbac_bypass
    }

    /// Allow tenant routes to pass RBAC without a membership store.
    ///
    /// This builder exists only for integration tests compiled with
    /// `feature = "test-util"`; production callers cannot opt into it.
    #[cfg(any(test, feature = "test-util"))]
    #[must_use = "builder methods must be chained or built"]
    pub fn with_insecure_tenant_rbac_bypass_for_tests(mut self) -> Self {
        self.allow_insecure_tenant_rbac_bypass = true;
        self
    }

    /// Attach an idempotency store; `build_app` mounts
    /// [`crate::middleware::IdempotencyLayer`] on the API router when this is
    /// `Some`.
    ///
    /// See idempotency backend for the backend selection contract.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_idempotency_store(mut self, store: Arc<dyn IdempotencyStore>) -> Self {
        self.idempotency_store = Some(store);
        self
    }

    /// Attach the trigger config store (ADR-0096 — `triggers`).
    ///
    /// The **undecorated** base store. The bootstrap pathway wraps it in a
    /// `TriggerStoreSpecLookup` (see
    /// [`crate::transport::webhook::TriggerStoreSpecLookup`]) that enforces
    /// per-call scope binding via `nebula_tenancy::ScopedTriggerStore`, so
    /// the raw store passed here is never queried cross-tenant.
    ///
    /// In production: wire the same `TriggerStore` adapter as the trigger-
    /// CRUD endpoints. In tests: `nebula_storage::inmem::InMemoryTriggerStore`
    /// is the correct backing implementation (durable-enough for test fixtures,
    /// no bespoke double needed).
    #[must_use = "builder methods must be chained or built"]
    pub fn with_trigger_store(mut self, store: Arc<dyn TriggerStore>) -> Self {
        self.trigger_store = Some(store);
        self
    }

    /// The store is the **undecorated** base implementation.  Per-request
    /// tenant-scoped operations build `ScopedWebhookActivationStore::new(store,
    /// scope)` at the call site; system-surface calls (`resolve_by_token`,
    /// `list_all_active`) call through the store directly.
    ///
    /// When wired, the mint-persist wrapper in
    /// [`crate::transport::webhook::activate_and_persist`] persists
    /// capability-token hashes at activation time and dispatch can resolve
    /// incoming tokens durably via `resolve_by_token`.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_webhook_activation_store(mut self, store: Arc<dyn WebhookActivationStore>) -> Self {
        self.webhook_activation_store = Some(store);
        self
    }

    /// Attach a [`crate::transport::webhook::TriggerLifecycleBus`]
    /// for slug-routed activation lifecycle events (webhook activation).
    #[must_use = "builder methods must be chained or built"]
    pub fn with_trigger_lifecycle_bus(
        mut self,
        bus: crate::transport::webhook::TriggerLifecycleBus,
    ) -> Self {
        self.trigger_lifecycle_bus = Some(bus);
        self
    }

    /// Attach a webhook secret resolver (webhook activation — E1+E3).
    #[must_use = "builder methods must be chained or built"]
    pub fn with_webhook_secret_resolver(
        mut self,
        resolver: Arc<dyn crate::transport::webhook::WebhookSecretResolver>,
    ) -> Self {
        self.webhook_secret_resolver = Some(resolver);
        self
    }

    /// Attach the webhook provider factories used by webhook registration and
    /// route restoration.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_webhook_providers(mut self, providers: Arc<ActionRegistry>) -> Self {
        self.webhook_providers = Some(providers);
        self
    }

    /// The registry webhook provider factories are looked up in: the
    /// dedicated [`Self::webhook_providers`], else the action catalog.
    #[must_use]
    pub fn webhook_provider_registry(&self) -> Option<&Arc<ActionRegistry>> {
        self.webhook_providers
            .as_ref()
            .or(self.action_registry.as_ref())
    }

    /// Attach the B-world webhook ctx-template factory (ADR-0096 — E1+E3).
    ///
    /// Builds a [`nebula_action::TriggerRuntimeContext`] from a
    /// `WebhookActivationRecord` (carries `scope`, `trigger_id`, `workflow_id`).
    #[must_use = "builder methods must be chained or built"]
    pub fn with_webhook_ctx_factory_b(
        mut self,
        factory: Arc<dyn crate::transport::webhook::WebhookActivationContextFactory>,
    ) -> Self {
        self.webhook_ctx_factory_b = Some(factory);
        self
    }

    /// Attach the trigger-config spec lookup (ADR-0096 — E1+E3).
    ///
    /// Resolves the `WebhookActivationSpec` from `triggers.config` for a given
    /// `trigger_id`. Required for bootstrap and admin reload.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_webhook_spec_lookup(
        mut self,
        lookup: Arc<dyn crate::transport::webhook::TriggerSpecLookup>,
    ) -> Self {
        self.webhook_spec_lookup = Some(lookup);
        self
    }

    /// Attach the internal-routes shared token. Required for
    /// `POST /internal/v1/webhooks/reload`.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_internal_shared_token(mut self, token: impl Into<Arc<str>>) -> Self {
        self.internal_shared_token = Some(token.into());
        self
    }

    /// Attach a scoped resource store for the resource catalog endpoints.
    ///
    /// When `None`, the resource catalog endpoints report `503 Service
    /// Unavailable`. Compose this in production with the Postgres-backed
    /// implementation; leave `None` in tests that exercise unrelated
    /// routes.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_resource_store(mut self, store: Arc<dyn ResourceStore>) -> Self {
        self.resource_store = Some(store);
        self
    }

    /// Attach the closed `kind → registrar` allowlist used to validate a
    /// resource config before persistence.
    ///
    /// This is the config-CRUD validation seam (schema + closed-kind),
    /// **not** engine activation: it never live-registers into a
    /// `nebula_resource::Manager` (INTEGRATION_MODEL integration seam.1). Compose this
    /// in production from the same registry the engine is built with
    /// ([`WorkflowEngine::resource_registrars`](nebula_engine::WorkflowEngine::resource_registrars));
    /// when left `None`, `create_resource` fails closed (422) rather than
    /// persist an unvalidated config.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_resource_registrars(
        mut self,
        registrars: Arc<nebula_engine::ResourceActivatorRegistry>,
    ) -> Self {
        self.resource_registrars = Some(registrars);
        self
    }

    /// Attach the **read-only** resource runtime-status port backing
    /// `GET .../resources/{res}/status` and `.../status/failures`.
    ///
    /// Projects a live resource's lifecycle phase in api-safe types — it
    /// observes a phase and cannot mutate a resource (no
    /// acquire/release/drain; resource lifecycle is engine-owned,
    /// INTEGRATION_MODEL integration seam.1). Compose this in production as
    /// `nebula_engine::StoredResourceStatus` over the status store the
    /// workers publish into: resources run in worker processes, not here.
    /// When left `None` the status endpoint reports `503` rather than
    /// fabricate a status.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_resource_status(
        mut self,
        status: Arc<dyn nebula_engine::EngineResourceStatus>,
    ) -> Self {
        self.resource_status = Some(status);
        self
    }

    /// Attach the resume-token store for the W-S3d webhook→Resume
    /// producer (`POST /resume`).
    ///
    /// Must be the **undecorated** (global) store — consume is
    /// hash-keyed with no tenant parameter; scope comes FROM the row.
    /// When `None`, `POST /resume` returns `503 Service Unavailable`.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_resume_token_store(
        mut self,
        store: Arc<dyn nebula_storage_port::store::ResumeTokenStore>,
    ) -> Self {
        self.resume_token_store = Some(store);
        self
    }

    /// Attach the resume producer for the W-S3d webhook→Resume path
    /// (`POST /resume`) — the atomic consume+enqueue seam (ADR-0099 Option B1).
    ///
    /// Must be the **undecorated** (global) producer backed by the SAME pool /
    /// shared state as the execution store and control queue, so the token
    /// DELETE and the `Resume` INSERT commit in one transaction. When `None`,
    /// `POST /resume` returns `503 Service Unavailable`.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_resume_producer(
        mut self,
        producer: Arc<dyn nebula_storage_port::store::ResumeProducer>,
    ) -> Self {
        self.resume_producer = Some(producer);
        self
    }

    /// Attach rate-limiters + clock for the W-S3d `POST /resume` handler.
    ///
    /// When `None`, `POST /resume` returns `503 Service Unavailable`.
    /// Wire at the composition root alongside `with_resume_token_store`.
    #[must_use = "builder methods must be chained or built"]
    pub fn with_resume_handler_components(
        mut self,
        components: crate::transport::webhook::resume::ResumeHandlerComponents,
    ) -> Self {
        self.resume_handler_components = Some(components);
        self
    }
}

#[cfg(test)]
pub(crate) fn test_state_with_in_memory_stores() -> AppState {
    use nebula_storage::inmem::{
        InMemoryControlQueue, InMemoryExecutionStore, InMemoryJournalReader,
        InMemoryNodeResultStore, InMemoryStartAcceptanceStore, InMemoryTurnHandoff,
        InMemoryWorkflowStore, InMemoryWorkflowVersionStore,
    };

    let execution_store = InMemoryExecutionStore::new();
    let control_queue = InMemoryControlQueue::new(&execution_store);
    let journal_reader = InMemoryJournalReader::new(&execution_store);
    let workflow_versions = InMemoryWorkflowVersionStore::new();
    let workflow_store =
        InMemoryWorkflowStore::new_with_versions(&workflow_versions, &execution_store);

    AppState::new(
        Arc::new(workflow_store),
        Arc::new(workflow_versions),
        Arc::new(execution_store.clone()),
        Arc::new(InMemoryNodeResultStore::new()),
        Arc::new(journal_reader),
        Arc::new(control_queue),
        Arc::new(InMemoryStartAcceptanceStore::new(&execution_store)),
        Arc::new(InMemoryTurnHandoff::new(&execution_store)),
        Arc::new(InMemoryStartAcceptanceStore::new(&execution_store)),
        crate::ApiConfig::for_test().jwt_secret,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal fake that satisfies `Arc<dyn ResourceStore>` inside the test module.
    /// Production code never touches this; it only proves the builder slot is wired.
    #[derive(Debug)]
    struct FakeResourceStore;

    #[async_trait::async_trait]
    impl ResourceStore for FakeResourceStore {
        async fn create(
            &self,
            _scope: &Scope,
            _resource: nebula_storage_port::dto::ResourceRow,
        ) -> Result<(), nebula_storage_port::StorageError> {
            Ok(())
        }

        async fn get(
            &self,
            _scope: &Scope,
            _id: &str,
        ) -> Result<Option<nebula_storage_port::dto::ResourceRow>, nebula_storage_port::StorageError>
        {
            Ok(None)
        }

        async fn list(
            &self,
            _scope: &Scope,
        ) -> Result<Vec<nebula_storage_port::dto::ResourceRow>, nebula_storage_port::StorageError>
        {
            Ok(vec![])
        }

        async fn update(
            &self,
            _scope: &Scope,
            _resource: nebula_storage_port::dto::ResourceRow,
            _expected_version: u64,
        ) -> Result<(), nebula_storage_port::StorageError> {
            Ok(())
        }

        async fn soft_delete(
            &self,
            _scope: &Scope,
            _id: &str,
        ) -> Result<(), nebula_storage_port::StorageError> {
            Ok(())
        }
    }

    fn base_state() -> AppState {
        test_state_with_in_memory_stores()
    }

    #[test]
    fn with_resource_store_sets_field() {
        let store: Arc<dyn ResourceStore> = Arc::new(FakeResourceStore);
        let st = base_state().with_resource_store(Arc::clone(&store));
        assert!(
            st.resource_store.is_some(),
            "resource_store must be Some after with_resource_store"
        );
    }

    #[test]
    fn resource_store_defaults_to_none() {
        let st = base_state();
        assert!(
            st.resource_store.is_none(),
            "resource_store must default to None"
        );
    }

    #[test]
    fn workflow_read_errors_preserve_retryability() {
        assert!(matches!(
            classify_workflow_read_error(nebula_storage_port::StorageError::Connection(
                "offline".into()
            )),
            ApiError::ServiceUnavailable(_)
        ));
        assert!(matches!(
            classify_workflow_read_error(nebula_storage_port::StorageError::Serialization(
                "malformed row".into()
            )),
            ApiError::Internal(message) if message == "Workflow storage read failed"
        ));
    }
}
