//! Transport-oriented server runners.
//!
//! This module provides a small composition root that keeps shared startup
//! logic in one place while allowing different ingress transports (REST API,
//! webhook-only, realtime placeholder) to boot as separate binaries.

use std::{future::Future, net::SocketAddr, sync::Arc, time::Duration};

use axum::Router;
use thiserror::Error;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use nebula_api::{
    ApiConfig, ApiConfigError, AppState, OAuthIdentityRuntime, OAuthRuntimeBuildError,
    TelemetryGuard, TelemetryInitError,
    config::{IdempotencyBackend, OAuthProvidersConfig, SmtpTlsMode},
    domain::auth::backend::{AuthBackend, InMemoryAuthBackend},
    middleware::{IdempotencyStore, InMemoryIdempotencyStore},
    ports::email::{EchoSink, EmailPort},
};
use nebula_credential::{CredentialController, CredentialTenantAuthority};
use nebula_metrics::{MetricsRegistry, OtlpInitError};
use nebula_storage::credential::KeyProvider;
use nebula_storage::request_vault::KeyringRequestVault;

use crate::{
    credential_composition::{compose_first_party_runtime, resolve_first_party_keyring},
    credential_runtime::{ServerCredentialAuthority, ServerCredentialGateway},
    deployment_database::{DeploymentDatabase, validate_idempotency_backend},
    email::{SmtpEmailPort, SmtpEmailPortBuildError},
    execution_binding_resolver::ServerExecutionBindingResolver,
    transport::ServerTransport,
};

/// Runtime errors for transport binaries.
#[derive(Debug, Error)]
pub(crate) enum ServerRunError {
    /// API configuration cannot be loaded from environment.
    #[error("failed to load API config")]
    Config(#[from] ApiConfigError),
    #[error("separate workers require PostgreSQL deployment storage")]
    SeparateWorkersRequirePostgres,
    /// The network policy of a resource kind is not one of its two values.
    #[error(transparent)]
    PrivateNetwork(#[from] nebula_deployment::InvalidPrivateNetwork),
    #[error("in-process worker assembly failed")]
    WorkerComposition(#[source] Box<nebula_deployment::worker::ComposeError>),
    #[error("in-process worker construction failed")]
    WorkerBuild(#[from] nebula_worker::WorkerBuildError),
    #[error("in-process worker failed")]
    Worker(#[from] nebula_worker::WorkerRuntimeError),
    #[error("in-process worker task failed")]
    WorkerTask(#[source] tokio::task::JoinError),
    #[error("in-process worker shutdown timed out")]
    WorkerDrainTimedOut,
    #[error(transparent)]
    DatabaseClose(#[from] crate::deployment_database::DatabaseCloseTimedOut),
    /// Address override is present but invalid.
    #[error("{var_name} invalid")]
    InvalidBindAddress {
        /// Environment variable name.
        var_name: &'static str,
        /// Parse error.
        source: std::net::AddrParseError,
    },
    /// Current transport cannot be started with available state/config.
    #[error("{0}")]
    Transport(#[from] TransportInitError),
    /// Listener/runtime error from axum server.
    #[error("server failed")]
    Io(#[from] std::io::Error),
    /// HTTP connections or requests did not drain before the HTTP deadline.
    #[error(
        "HTTP shutdown did not finish within {budget:?}; {active_requests} handlers remain active"
    )]
    HttpDrainTimedOut {
        budget: Duration,
        active_requests: u32,
    },
    /// OTLP metrics pipeline failed to attach to the telemetry guard.
    ///
    /// Surfacing this as a hard error matches the fail-closed policy of the other OTLP
    /// install sites — silent fallback would mean operators who set
    /// `OTEL_EXPORTER_OTLP_ENDPOINT` see no metrics in the collector and no diagnostic in the
    /// startup log.
    #[error("OTLP metrics exporter failed to attach")]
    MetricsExporter(#[source] OtlpInitError),
    /// The panic counter could not be registered, so the panic hook was not
    /// installed and panics would reach stderr with their payload.
    #[error("panic hook could not be installed")]
    PanicHook(#[source] nebula_metrics::MetricsError),
    /// Telemetry bootstrap (`init_api_telemetry`) failed. Most likely cause is an
    /// unreachable / malformed `OTEL_EXPORTER_OTLP_ENDPOINT` that breaks the OTLP
    /// `SpanExporter` build. Same fail-closed reasoning as [`Self::MetricsExporter`]:
    /// operators who set the env var explicitly want OTLP, so we refuse to silently fall
    /// back to an exporter-less tracer. Carries the typed [`TelemetryInitError`] as the
    /// `source` so the error chain reaches the startup-log formatter intact.
    #[error("telemetry bootstrap failed")]
    Telemetry(#[source] TelemetryInitError),
}

/// Transport-specific initialization failure.
#[derive(Debug, Error)]
pub(crate) enum TransportInitError {
    /// The selected worker release cannot establish an exact dispatch flavor.
    #[error("worker flavor activation failed")]
    WorkerFlavor(#[from] crate::transport::WorkerFlavorActivationError),
    /// Webhook dispatch requires the composed runtime start authority.
    #[error("workflow start is not configured")]
    MissingWorkflowStart,
    /// Runtime start admission rejected its deployment budget.
    #[error("workflow start admission configuration is invalid")]
    WorkflowStart(#[from] nebula_engine::WorkflowStartBuildError),
    /// The plugin set's resource factories cannot form a closed allowlist.
    #[error("resource wiring failed")]
    ResourceWiring(#[from] nebula_engine::ResourceWiringError),
    /// Webhook transport was not attached to `AppState`.
    #[error(
        "webhook transport is not configured; attach it with AppState::with_webhook_transport before running nebula-webhook"
    )]
    MissingWebhookTransport,
    /// `WEBHOOK_BASE_URL` failed to parse.
    #[error("WEBHOOK_BASE_URL invalid")]
    InvalidWebhookBaseUrl {
        /// Parse error from `url`.
        source: url::ParseError,
    },
    /// Failed to construct a transport app context.
    #[error("{0}")]
    ContextFactory(String),
    /// `API_IDEMPOTENCY_BACKEND` selects a backend that the current build
    /// cannot satisfy.
    ///
    /// This fires when an operator selects a backend that the current build
    /// cannot provide. Per ADR-0048 fail-closed contract, the binary
    /// refuses to boot rather than silently fall back to in-memory dedup.
    #[error("API_IDEMPOTENCY_BACKEND={requested} requires {requirement}")]
    IdempotencyBackendUnavailable {
        /// Backend the operator requested.
        requested: &'static str,
        /// What is missing for that backend to work.
        requirement: &'static str,
    },
    /// `API_EXECUTION_RETENTION` is malformed or shorter than one hour.
    #[error("{0}")]
    ExecutionRetention(#[from] crate::execution_retention::RetentionConfigError),
    /// Explicit tenant bootstrap was incomplete, invalid, or could not be
    /// reconciled with the selected identity and storage authorities.
    #[error("{0}")]
    TenantBootstrap(#[from] crate::tenant_bootstrap::TenantBootstrapError),
    /// The `CredentialService` facade could not be composed (registry
    /// registration, encryption key provider init, dispatch-ops
    /// registration, or the final secure-store build failed). Most common
    /// in production: `NEBULA_CRED_MASTER_KEY` is unset or malformed —
    /// fail closed rather than boot with a weak/absent key. Carried as a
    /// `String` to keep the process-level startup error stable while the
    /// detailed composition error remains apps-owned.
    #[error("credential service init failed: {0}")]
    CredentialServiceInit(String),
    /// `NEBULA_CRED_CALLBACK_URL` is not an address a browser can come back to.
    #[error("{0}")]
    CredentialCallbackUrl(#[from] crate::credential_callback::InvalidCallbackUrl),
    /// An OAuth identity-provider config entry failed boot-time
    /// validation per ADR-0085 REQ-compose-001 Invariant 1.
    ///
    /// Failure cases are empty `client_id` / `client_secret` and a missing or
    /// invalid `ApiConfig::public_url` when any OAuth provider is declared.
    /// Provider endpoints, scopes, and token authentication are fixed runtime
    /// policy rather than operator configuration; runtime-policy construction
    /// failures surface through [`Self::OAuthRuntimeInit`].
    /// `provider` is the snake-case enum string (`"google"` /
    /// `"github"`); `reason` is a short stable
    /// keyword the operator can grep for in the docs.
    #[error(
        "OAuth provider `{provider}` config invalid: {reason}; fix the API_AUTH_OAUTH_<UPPERCASE_PROVIDER>_* env vars (e.g. API_AUTH_OAUTH_GOOGLE_CLIENT_ID) or remove the provider"
    )]
    OAuthProviderConfigInvalid {
        /// Provider name (snake_case OAuthProvider enum variant).
        provider: String,
        /// Stable reason keyword (`client_id_required`,
        /// `client_secret_required`, or `public_url_required`).
        reason: &'static str,
    },
    /// The fixed Plane-A OAuth egress/runtime policy could not be built.
    #[error("OAuth identity runtime initialization failed")]
    OAuthRuntimeInit {
        /// Secret-free fixed constructor failure.
        #[source]
        source: OAuthRuntimeBuildError,
    },
    /// `API_SMTP_HOST` is set but the `SmtpEmailPort` constructor
    /// rejected the resolved config (invalid `from_address` mailbox,
    /// lettre TLS-parameter construction error, etc.).
    ///
    /// Per the fail-closed contract in [`nebula_api::ApiConfig::smtp`]:
    /// silently falling back to `EchoSink` when an operator explicitly
    /// asked for SMTP would swallow verification mails in production
    /// with no diagnostic. We refuse to boot instead.
    #[error("SMTP email transport init failed: {source}")]
    SmtpEmailPortInit {
        /// Underlying `SmtpEmailPortBuildError` from the constructor.
        #[source]
        source: SmtpEmailPortBuildError,
    },
    /// `API_EXECUTION_BACKEND` selects a backend that the current build
    /// cannot satisfy (e.g. `postgres` without the `postgres` feature).
    ///
    /// Mirrors the fail-closed posture of
    /// [`Self::IdempotencyBackendUnavailable`]: silently falling back to
    /// in-memory when the operator asked for durable execution state would
    /// mean execution rows vanish on restart with no diagnostic.
    #[error(
        "API_EXECUTION_BACKEND={requested} requires {requirement}; \
         set API_EXECUTION_BACKEND=memory or land the missing wiring"
    )]
    ExecutionBackendUnavailable {
        /// Backend the operator requested.
        requested: &'static str,
        /// What is missing for that backend to work.
        requirement: &'static str,
    },
    /// The execution-store database (SQLite file or Postgres pool) could
    /// not be opened or the schema DDL failed. Carried as a `String` so the
    /// typed `sqlx::Error` does not escape this crate boundary.
    #[error("execution-store database init failed: {0}")]
    ExecutionDatabase(String),
}

/// The execution, workflow, and control handles wired into `AppState::new`.
///
/// Produced by [`build_execution_stores`] and consumed immediately by
/// [`default_state`]. The three-backend shape (Memory / SQLite / Postgres)
/// is resolved once at startup; downstream code sees only the trait objects.
///
/// Webhook dispatch uses the composed `WorkflowStartService` and its shared
/// start-acceptance port on every backend.
pub(crate) struct ExecutionStoreBundle {
    /// The deployment database behind the tenant directory. Credentials are
    /// opened on it: a credential belongs to a live workspace there.
    pub(super) deployment_database: DeploymentDatabase,
    /// Tenant-directory projections created from one backend authority.
    pub(super) tenant_directory: crate::tenant_directory::TenantDirectoryStores,
    pub(super) revision_catalog: Arc<dyn nebula_storage_port::PlanFlavorCatalog>,
    pub(super) revision_installer: Arc<dyn nebula_storage_port::PlanFlavorCatalogWriter>,
    pub(super) workflow_store: Arc<dyn nebula_storage_port::store::WorkflowStore>,
    pub(super) workflow_version_store: Arc<dyn nebula_storage_port::store::WorkflowVersionStore>,
    /// Resource catalog selected with the deployment's execution backend.
    pub(super) resource_store: Arc<dyn nebula_storage_port::store::ResourceStore>,
    /// Runtime status the workers publish for activated resource rows.
    pub(super) resource_status_store: Arc<dyn nebula_storage_port::store::ResourceStatusStore>,
    pub(super) execution_store: Arc<dyn nebula_storage_port::store::ExecutionStore>,
    /// Deployment-wide deletion of finished executions over the same backend
    /// as `execution_store`. Held only here, never by a tenant-bound handle.
    pub(super) execution_retention: Arc<dyn nebula_storage_port::store::ExecutionRetention>,
    /// Node outputs, typed results and workflow inputs, on the same
    /// deployment database as `execution_store` (their rows reference the
    /// execution); the worker projection shares this handle.
    pub(super) node_result_store: Arc<dyn nebula_storage_port::store::NodeResultStore>,
    /// Trigger configuration rows on the deployment database, shared by every
    /// replica instead of living in one process's memory.
    pub(super) trigger_store: Arc<dyn nebula_storage_port::store::TriggerStore>,
    /// Capability tokens minted at webhook activation, on the same database
    /// as `trigger_store`; the activation endpoint refuses to run without it.
    pub(super) webhook_activation_store:
        Arc<dyn nebula_storage_port::store::WebhookActivationStore>,
    pub(super) journal_reader: Arc<dyn nebula_storage_port::store::ExecutionJournalReader>,
    pub(super) control_queue: Arc<dyn nebula_storage_port::store::ControlQueue>,
    /// Owner of keyed start acceptance — the reservation, the execution
    /// aggregate row, and the Start command in one commit. MUST share the
    /// same backend pool / shared state as `execution_store` and
    /// `control_queue`: split across backends it would commit the
    /// reservation somewhere the execution row is not, which is precisely
    /// the atomicity this seam exists to provide.
    pub(super) start_acceptance: Arc<dyn nebula_storage_port::store::StartAcceptanceStore>,
    /// Atomic accepted-turn authority backed by the same persistence boundary
    /// as the execution row and control queue.
    pub(super) turn_handoff: Arc<dyn nebula_storage_port::store::ExecutionTurnHandoff>,
    /// Process-wide reservation retention authority for the selected backend.
    pub(super) start_reservation_maintenance:
        Arc<dyn nebula_storage_port::store::StartReservationMaintenance>,
    /// Resume-token store — must share the same backend pool as `execution_store`
    /// so that tokens minted by the engine (via `TransitionBatch`) are visible to
    /// the `POST /resume` handler's `consume` call.  Using an independent
    /// in-memory store on a durable backend silently breaks the round-trip:
    /// the engine writes to the pool; the producer reads from a different empty store.
    pub(super) resume_token_store: Arc<dyn nebula_storage_port::store::ResumeTokenStore>,
    /// Resume producer (W-S3d Option B1) — the atomic consume+enqueue seam the
    /// `POST /resume` handler uses. MUST share the SAME backend pool / shared
    /// state as `execution_store` and `control_queue` so the token DELETE and the
    /// `Resume` INSERT commit in one transaction. A mismatched pool would split
    /// the burn and the enqueue across two backends — exactly the durability gap
    /// this seam closes.
    pub(super) resume_producer: Arc<dyn nebula_storage_port::store::ResumeProducer>,
    /// Questions that runs ask people. The commits of `execution_store` write
    /// and close them, so it shares that backend.
    pub(super) question_store: Arc<dyn nebula_storage_port::store::QuestionStore>,
    pub(super) worker_projection: WorkerStoreProjection,
    #[cfg(feature = "runtime-repair-red")]
    pub(super) backend_lifecycle: ProfileBackendLifecycle,
}

#[derive(Clone)]
pub(crate) struct WorkerStoreProjection {
    pub(crate) bundles: Arc<dyn nebula_storage_port::store::StartAcceptanceStore>,
    pub(crate) metrics: MetricsRegistry,
    pub(crate) revision_catalog: Arc<dyn nebula_storage_port::PlanFlavorCatalog>,
    pub(crate) revision_installer: Arc<dyn nebula_storage_port::PlanFlavorCatalogWriter>,
    pub(crate) execution_stores: nebula_engine::ExecutionStores,
    /// The **same** control queue `AppState` enqueues accepted commands onto.
    ///
    /// One backend selected once, handed to both sides: HTTP acceptance writes
    /// here and the worker's `ControlConsumer` drains here. Two handles onto
    /// different backends is exactly the miswiring that leaves an accepted
    /// execution parked forever with every component reporting healthy.
    pub(crate) control_queue: Arc<dyn nebula_storage_port::store::ControlQueue>,
    /// Handoff over the **same** backend the queue and execution store use:
    /// it commits the lease write and the queue acknowledgement in one
    /// transaction, so it must share their boundary.
    pub(crate) turn_handoff: Arc<dyn nebula_storage_port::store::ExecutionTurnHandoff>,
    /// Worker-only global discovery and acceptance of abandoned turns.
    pub(crate) turn_recovery: Arc<dyn nebula_storage_port::store::TurnRecovery>,
    /// Durable resource roles and workflow stores from the selected backend.
    pub(crate) resource_fanout: nebula_deployment::worker::ResourceFanoutInputs,
}

#[cfg(feature = "runtime-repair-red")]
#[derive(Clone)]
pub(crate) enum ProfileBackendLifecycle {
    Memory,
    Sqlite(sqlx::SqlitePool),
    #[cfg(feature = "postgres")]
    Postgres(sqlx::PgPool),
}

#[cfg(feature = "runtime-repair-red")]
impl ProfileBackendLifecycle {
    pub(crate) async fn close(&self) {
        match self {
            Self::Memory => {},
            Self::Sqlite(pool) => pool.close().await,
            #[cfg(feature = "postgres")]
            Self::Postgres(pool) => pool.close().await,
        }
    }
}

#[cfg(feature = "runtime-repair-red")]
impl ExecutionStoreBundle {
    pub(crate) fn worker_projection(&self) -> WorkerStoreProjection {
        self.worker_projection.clone()
    }

    pub(crate) fn backend_lifecycle(&self) -> ProfileBackendLifecycle {
        self.backend_lifecycle.clone()
    }
}

pub(crate) use crate::execution_store_backends::build_execution_stores;
/// Start a server binary for a selected transport profile.
///
/// The caller passes in the [`TelemetryGuard`] returned from `init_api_telemetry`; the
/// runtime attaches the OTLP metrics pipeline against the shared [`MetricsRegistry`] once
/// `AppState` is built and holds the guard until the transport returns so spans and metric
/// batches are flushed deterministically on shutdown.
pub(crate) async fn run_transport<T: ServerTransport>(
    transport: T,
    telemetry_guard: TelemetryGuard,
    execution: crate::execution_runtime::ExecutionTopology,
) -> Result<(), ServerRunError> {
    ServerRuntime::new()
        .run_transport(transport, telemetry_guard, execution)
        .await
}

/// Transport runtime orchestrator for binary composition roots.
pub(crate) struct ServerRuntime;

/// How often a webhook-serving process re-reads active activations, so a
/// webhook registered through another replica answers here within this long.
const WEBHOOK_ROUTE_SYNC_INTERVAL: Duration = Duration::from_secs(30);

/// How long the process waits for in-flight HTTP requests after a shutdown
/// signal before abandoning them.
///
/// Distinct from `nebula_engine::engine::SHUTDOWN_FRONTIER_GRACE` (engine-level, 3 s) and
/// from Kubernetes' default `terminationGracePeriodSeconds` (30 s): the gate
/// budget must leave time for telemetry flush and credential-runtime shutdown
/// inside the operator's overall grace period, so it is deliberately shorter
/// than the container budget rather than equal to it.
const SHUTDOWN_DRAIN_BUDGET: Duration = Duration::from_secs(10);

impl ServerRuntime {
    /// Create a new runtime.
    pub(crate) fn new() -> Self {
        Self
    }

    /// Run a selected transport with this runtime.
    pub(crate) async fn run_transport<T: ServerTransport>(
        &self,
        transport: T,
        mut telemetry_guard: TelemetryGuard,
        execution: crate::execution_runtime::ExecutionTopology,
    ) -> Result<(), ServerRunError> {
        let mut api_config = ApiConfig::from_env()?;
        if matches!(
            execution,
            crate::execution_runtime::ExecutionTopology::SeparateWorkers
        ) && api_config.execution.backend != nebula_api::config::ExecutionBackendKind::Postgres
        {
            return Err(ServerRunError::SeparateWorkersRequirePostgres);
        }
        // Reject startup inputs before opening or migrating deployment storage.
        validate_idempotency_backend(&api_config)?;
        let bind_address =
            resolve_bind_address(transport.bind_override_var(), api_config.bind_address)?;
        let registry =
            crate::transport::worker_registry(std::env::var("NEBULA_WORKER_ARTIFACT_SET_DIGEST"))
                .map_err(TransportInitError::from)?;
        let resource_addresses = nebula_deployment::ResourceAddresses::read(std::env::var)?;
        let credential_callback_url = crate::credential_callback::callback_url(std::env::var(
            crate::credential_callback::CALLBACK_URL_VAR,
        ))
        .map_err(TransportInitError::from)?;
        let keyring = resolve_first_party_keyring()
            .map_err(|error| TransportInitError::CredentialServiceInit(error.to_string()))?;
        let email_port = build_email_port(&api_config)?;
        let execution_retention =
            crate::execution_retention::retention_from_env().map_err(TransportInitError::from)?;
        let tenant_bootstrap = crate::tenant_bootstrap::TenantBootstrapConfig::from_env()
            .map_err(TransportInitError::from)?;
        crate::tenant_bootstrap::validate_deployment_backend(
            tenant_bootstrap.as_ref(),
            &api_config.execution.backend,
        )
        .map_err(TransportInitError::from)?;

        // Acquire ingress before starting aggregate lifecycle tasks. A port
        // conflict must not leave a worker consuming accepted commands.
        let listener = TcpListener::bind(bind_address).await?;
        let metrics_registry = Arc::new(MetricsRegistry::new());
        nebula_deployment::install_panic_hook(&metrics_registry)
            .map_err(ServerRunError::PanicHook)?;
        telemetry_guard
            .attach_metrics_exporter(Arc::clone(&metrics_registry))
            .map_err(ServerRunError::MetricsExporter)?;
        let request_vault = Arc::new(KeyringRequestVault::from(&keyring));
        let execution_bundle =
            build_execution_stores(&api_config, None, &metrics_registry, request_vault).await?;
        let deployment_database = execution_bundle.deployment_database.clone();
        // `None` when `API_EXECUTION_RETENTION` is unset or `0`.
        let retention_sweep = execution_retention.map(|retention| {
            crate::execution_retention::ExecutionRetentionSweeper::new(
                Arc::clone(&execution_bundle.execution_retention),
                retention,
            )
        });
        // Close the admitted pool on every subsequent startup or serving result.
        let result = async {
            // Identity must exist before tenant authority can be granted. The
            // opt-in bootstrap verifies its stable owner against this backend.
            let oauth_config = std::mem::take(&mut api_config.auth.oauth);
            let auth_backend = build_auth_backend(
                &execution_bundle.deployment_database,
                oauth_config,
                Arc::clone(&email_port),
                Some(Arc::clone(&metrics_registry)),
                keyring.current(),
                keyring.legacy(),
            )
            .await?;
            let idempotency_store =
                build_idempotency_store(&api_config, &execution_bundle.deployment_database)?;
            let tenant_provisioner = execution_bundle.tenant_directory.provisioner();
            crate::tenant_bootstrap::bootstrap_tenant(
                tenant_bootstrap,
                &auth_backend,
                &tenant_provisioner,
            )
            .await
            .map_err(TransportInitError::from)?;
            let mut credential_runtime = compose_first_party_runtime(
                &execution_bundle.deployment_database,
                Arc::clone(registry.credential_registry()),
                keyring.current(),
                keyring.credential_legacy(),
                credential_callback_url,
                Arc::clone(&metrics_registry),
            )
            .await
            .map_err(|error| TransportInitError::CredentialServiceInit(error.to_string()))?;
            // Credential composition starts background owners. Every fallible stage
            // below must return through their joined shutdown, including router setup.
            let result = async {
                let credential_service = credential_runtime.service();
                let projection = execution_bundle.worker_projection.clone();
                let artifact_set_digest = registry.revision().artifact_set_digest();
                let binding_resolver: Arc<dyn nebula_engine::ExecutionBindingResolver> =
                    Arc::new(ServerExecutionBindingResolver::new(
                        Arc::clone(&credential_service),
                        Arc::clone(&execution_bundle.resource_store),
                        Arc::clone(&registry),
                    ));
                let mut state = default_state(
                    &api_config,
                    Arc::clone(&metrics_registry),
                    execution_bundle,
                    registry,
                    Some(binding_resolver),
                )?;
                state = transport.prepare_state(state, bind_address)?;
                state = state.with_idempotency_store(idempotency_store);
                // The webhook execution resolver, the form sources and the authenticated
                // command controller share the same service instance. Only the first two
                // open credentials; AppState receives the API-owned gateway.
                let webhook_secret_resolver = Arc::new(
                    crate::webhook_credential_resolver::CredentialBackedWebhookSecretResolver::new(
                        Arc::clone(&credential_service),
                    ),
                );
                state = state
                    .with_credential_schema(Arc::clone(&credential_runtime.catalog))
                    .with_webhook_secret_resolver(webhook_secret_resolver)
                    .with_form_sources(
                        nebula_engine::FormSources::default()
                            .with_credentials(Arc::clone(&credential_service) as _),
                    );
                if state.membership_store.is_some() && state.workspace_resolver.is_some() {
                    let credential_authority: Arc<dyn CredentialTenantAuthority> =
                        Arc::new(ServerCredentialAuthority::new(
                            state.membership_store.clone(),
                            state.workspace_resolver.clone(),
                        ));
                    let credential_controller = Arc::new(CredentialController::new(
                        Arc::clone(&credential_service),
                        credential_authority,
                        Arc::clone(&credential_runtime.adjudicator),
                        Some(Arc::clone(&credential_runtime.audit_sink)),
                    ));
                    let credential_gateway =
                        Arc::new(ServerCredentialGateway::new(credential_controller));
                    state = state.with_credential_gateway(credential_gateway);
                } else {
                    tracing::warn!(
                        "credential management gateway is not mounted because tenant membership \
                 authority is not provisioned"
                    );
                }
                state = state
                    .with_auth_backend(auth_backend)
                    .with_email_port(email_port);
                // Captured before `state` is consumed by the router: the sweep needs
                // the same store the start path writes reservations through.
                let reservation_sweep = state.start_reservation_sweeper(
                    Duration::from_secs(api_config.idempotency.ttl_secs),
                    Duration::from_secs(api_config.idempotency.sweep_interval_secs),
                );
                let auth_sweep = state.auth_expiry_sweeper(Duration::from_secs(
                    api_config.idempotency.sweep_interval_secs,
                ));
                // Route every persisted webhook activation before serving, so a
                // restart never answers 404 for a URL registered earlier; the sync
                // task below then picks up activations other replicas register.
                let route_webhooks = api_config.webhook.bootstrap_from_storage;
                let startup_routes = if route_webhooks {
                    nebula_api::transport::webhook::sync_webhook_routes(&state).await
                } else {
                    Ok(None)
                };
                match startup_routes {
                    Ok(Some(report)) => tracing::info!(
                        loaded = report.loaded,
                        skipped = report.skipped,
                        "webhook routes restored from the activation store"
                    ),
                    Ok(None) => {},
                    Err(error) => tracing::warn!(
                        %error,
                        "webhook routes could not be restored at startup; the sync task retries"
                    ),
                }
                let webhook_route_state = state.clone();
                let app = transport.build_router(state, &api_config)?;
                let worker_runtime = match execution {
                    crate::execution_runtime::ExecutionTopology::InProcess => {
                        let resource_fanout = projection
                            .resource_fanout
                            .with_resource_addresses(resource_addresses);
                        let (builder, _) = nebula_deployment::worker::build_core_flavor_runtime(
                            projection.execution_stores,
                            projection.turn_handoff,
                            projection.turn_recovery,
                            *uuid::Uuid::new_v4().as_bytes(),
                            nebula_deployment::worker::CoreFlavorRevisionInputs {
                                metrics: projection.metrics,
                                artifact_set_digest,
                                catalog: projection.revision_catalog,
                                installer: projection.revision_installer,
                                bundles: projection.bundles,
                                credential_resolver: credential_service.clone(),
                            },
                            resource_fanout,
                        )
                        .map_err(|error| ServerRunError::WorkerComposition(Box::new(error)))?;
                        Some(
                            builder
                                .with_control_queue(projection.control_queue)
                                .build()?,
                        )
                    },
                    crate::execution_runtime::ExecutionTopology::SeparateWorkers => None,
                };
                let shutdown = CancellationToken::new();
                // Expire keyed-start reservations on the same cadence, and with the
                // same retention, as the idempotency cache: a start key is an
                // `Idempotency-Key` for the start endpoint, and two different answers
                // to "how long may this be replayed?" would be a discrepancy no
                // operator could see. Owned here so it lives and dies with the
                // process's serving lifecycle rather than running unsupervised.
                let reservation_sweep = reservation_sweep.map(|sweeper| {
                    let token = shutdown.clone();
                    tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                        sweeper.run(token).await;
                    }))
                });
                // Expired sessions, verification tokens and OAuth states on the
                // same cadence: refused on read already, deleted here so the
                // tables stay bounded.
                let auth_sweep = auth_sweep.map(|sweeper| {
                    let token = shutdown.clone();
                    tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                        sweeper.run(token).await;
                    }))
                });
                // Finished executions past `API_EXECUTION_RETENTION`, with
                // everything recorded beneath them; off unless configured.
                let retention_sweep = retention_sweep.map(|sweeper| {
                    let token = shutdown.clone();
                    tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                        sweeper.run(token).await;
                    }))
                });
                let webhook_route_sync = route_webhooks
                    .then(|| {
                        nebula_api::transport::webhook::spawn_webhook_route_sync(
                            webhook_route_state,
                            WEBHOOK_ROUTE_SYNC_INTERVAL,
                            shutdown.clone(),
                        )
                    })
                    .flatten()
                    .map(tokio_util::task::AbortOnDropHandle::new);
                if reservation_sweep.is_none() {
                    tracing::warn!(
                        "start-key reservation sweep disabled (idempotency sweep interval is 0); \
                 reservations will accumulate for the life of this deployment"
                    );
                }

                let serve_result = crate::execution_runtime::serve(
                    app,
                    listener,
                    worker_runtime,
                    shutdown.clone(),
                    wait_for_shutdown_signal(),
                    SHUTDOWN_DRAIN_BUDGET,
                    transport.name(),
                )
                .await;
                // Stop background owners even when HTTP draining failed. Their cleanup
                // is separate from the HTTP drain budget.
                shutdown.cancel();
                if let Some(handle) = reservation_sweep
                    && let Err(error) = handle.await
                {
                    tracing::warn!(%error, "start-key reservation sweep did not stop cleanly");
                }
                if let Some(handle) = auth_sweep
                    && let Err(error) = handle.await
                {
                    tracing::warn!(%error, "auth expiry sweep did not stop cleanly");
                }
                if let Some(handle) = retention_sweep
                    && let Err(error) = handle.await
                {
                    tracing::warn!(%error, "execution retention sweep did not stop cleanly");
                }
                if let Some(handle) = webhook_route_sync
                    && let Err(error) = handle.await
                {
                    tracing::warn!(%error, "webhook route sync did not stop cleanly");
                }
                serve_result
            }
            .await;
            // This also runs when preparation failed after credential composition.
            credential_runtime.shutdown().await;
            drop(credential_runtime);
            result
        }
        .await;
        let close_result = deployment_database.close().await;
        result?;
        close_result?;
        Ok(())
    }
}

/// Serve until an application shutdown request, then drain on the given budget.
#[tracing::instrument(skip_all)]
pub(crate) async fn serve_until_shutdown(
    app: Router,
    listener: TcpListener,
    shutdown: CancellationToken,
    signal: impl Future<Output = ()>,
    drain_budget: Duration,
) -> Result<(), ServerRunError> {
    let _cancel_on_drop = shutdown.clone().drop_guard();
    let shutdown_gate = nebula_api::middleware::ShutdownGate::new();
    let app = shutdown_gate.install(app);
    let serve_future = serve_prebound(app, listener, shutdown.clone().cancelled_owned());
    tokio::pin!(serve_future);
    let stop = async {
        tokio::select! {
            () = signal => {},
            () = shutdown.cancelled() => {},
        }
    };
    tokio::select! {
        result = &mut serve_future => result.map_err(ServerRunError::from),
        () = stop => {
            let deadline = tokio::time::Instant::now() + drain_budget;
            shutdown.cancel();
            match shutdown_gate.close(drain_budget).await {
                Ok(()) => {
                    // The gate tracks handler completion. Streaming response
                    // bodies and connection shutdown still share the deadline.
                    if let Ok(result) = tokio::time::timeout_at(deadline, serve_future).await {
                        result.map_err(ServerRunError::from)
                    } else {
                        tracing::error!(?drain_budget, "HTTP connections did not drain before shutdown deadline");
                        Err(ServerRunError::HttpDrainTimedOut {
                            budget: drain_budget,
                            active_requests: shutdown_gate.active_requests(),
                        })
                    }
                },
                Err(timeout) => {
                    tracing::error!(
                        active_requests = timeout.active_guards,
                        ?drain_budget,
                        "shutdown drain budget elapsed; abandoning in-flight requests"
                    );
                    Err(ServerRunError::HttpDrainTimedOut {
                        budget: drain_budget,
                        active_requests: timeout.active_guards,
                    })
                },
            }
        },
    }
}

/// Serve a router on a listener already bound by the composition root.
///
/// Both the ordinary binary and the evidence-only runtime-repair profile use
/// this launch seam. Binding before the call makes the published address
/// authoritative and lets the profile use port zero without a readiness race.
pub(crate) async fn serve_prebound<F>(
    app: Router,
    listener: TcpListener,
    shutdown: F,
) -> Result<(), std::io::Error>
where
    F: Future<Output = ()> + Send + 'static,
{
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
}

/// Resolve only once a real shutdown signal arrives.
///
/// This future is raced against the serve future, so it must never become
/// ready for any reason other than an actual signal. Returning a `Result` here
/// made a handler-registration failure ready on the first poll, which won the
/// `select!` and shut the server down before it served a request; degrading is
/// the only safe response, so there is no error to return.
async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        wait_for_unix_shutdown_signal(signal(SignalKind::terminate())).await;
    }
    #[cfg(not(unix))]
    {
        wait_for_ctrl_c().await;
    }
}

/// Await ctrl-c, degrading to a never-ready future if it cannot be registered.
///
/// A registration failure leaves no in-process shutdown source, so the caller
/// must keep serving until the supervisor terminates it — never exit as though
/// shutdown had been requested.
async fn wait_for_ctrl_c() {
    if let Err(error) = tokio::signal::ctrl_c().await {
        tracing::warn!(
            %error,
            "ctrl-c handler unavailable; no in-process shutdown signal remains"
        );
        std::future::pending::<()>().await;
    }
}

/// Unix shutdown wait, split out so the degraded path is directly testable.
#[cfg(unix)]
async fn wait_for_unix_shutdown_signal(
    terminate: Result<tokio::signal::unix::Signal, std::io::Error>,
) {
    match terminate {
        Ok(mut terminate) => {
            tokio::select! {
                () = wait_for_ctrl_c() => {},
                _ = terminate.recv() => {},
            }
        },
        Err(error) => {
            // Restricted seccomp profiles, exhausted handler slots and minimal
            // PID-1 runtimes all land here. Ctrl-c alone is a lesser shutdown
            // story than SIGTERM, but it is not a reason to refuse to serve.
            tracing::warn!(
                %error,
                "SIGTERM handler unavailable; shutting down on ctrl-c only"
            );
            wait_for_ctrl_c().await;
        },
    }
}

/// Build default server `AppState` from a pre-built execution-store bundle.
///
/// The execution / workflow / control-queue handles come from `execution_bundle`,
/// which was constructed asynchronously by [`build_execution_stores`] before
/// this function is called (so the SQLite and Postgres paths can `await` pool
/// construction). This function is sync: it only wires the remaining
/// deployment-specific ports (credential-schema, api keys, OAuth validation,
/// trigger-store) on top of the already-constructed bundle.
///
/// The idempotency store is **not** attached here — it is wired
/// asynchronously by [`ServerRuntime::run_transport`] so the PG-backed
/// path can `await` the sqlx pool construction. The Plane-A auth
/// backend follows the same pattern: [`build_auth_backend`] runs in
/// the async context (so the PG arm can `await` the sqlx pool) and
/// `default_state` no longer wires an unconditional in-memory backend
/// — the conditional builder owns the slot now.
///
/// `binding_resolver` is present in ordinary production composition. The
/// evidence-only runtime-repair profile omits it because that profile drives
/// pre-materialized scenarios rather than authenticated binding selection.
pub(crate) fn default_state(
    api_config: &ApiConfig,
    metrics_registry: Arc<MetricsRegistry>,
    execution_bundle: ExecutionStoreBundle,
    registry: Arc<nebula_plugin::FrozenPluginRegistry>,
    binding_resolver: Option<Arc<dyn nebula_engine::ExecutionBindingResolver>>,
) -> Result<AppState, TransportInitError> {
    // The same closed kind allowlist the engine activates rows through, so a
    // config the API accepts is always one the engine can register. Without
    // it resource create/update fails closed with 422.
    let resource_registrars = Arc::new(nebula_engine::resource_registrars_from(
        registry.all_resources().map(|(_plugin, factory)| factory),
    )?);

    // The catalog describes the same frozen release the workers execute.
    let action_catalog = nebula_engine::ActionRegistry::new();
    for (_plugin, factory) in registry.all_actions() {
        action_catalog.register_factory(Arc::clone(factory));
    }

    // Identity is assembled by `build_auth_backend` on the admitted deployment
    // database before serving; secret admission failure aborts startup.

    // Tenant directory projections are attached below from this same selected
    // backend. Startup deliberately does not seed an owner: authorization
    // remains empty until an operator provisions stable tenant IDs and an
    // owner who already exists in the selected authentication authority.

    // Validate Plane-A OAuth providers at boot per ADR-0085
    // REQ-compose-001 Invariant 1. Empty providers map is
    // a no-op; any declared provider triggers credential and `public_url`
    // validation. Fixed provider endpoint policy is constructed later by the
    // OAuth runtime. Fails closed by mapping the typed validation error to
    // `TransportInitError::OAuthProviderConfigInvalid`.
    api_config
        .auth
        .oauth
        .validate_at_load(&api_config.public_url, !cfg!(debug_assertions))
        .map_err(|e| TransportInitError::OAuthProviderConfigInvalid {
            provider: e.provider,
            reason: e.reason,
        })?;

    // Activation and start admission share these selected backend handles
    // with AppState and the worker projection.
    let ExecutionStoreBundle {
        tenant_directory,
        revision_catalog,
        revision_installer,
        workflow_store,
        workflow_version_store,
        resource_store,
        resource_status_store,
        execution_store,
        node_result_store,
        journal_reader,
        control_queue,
        start_acceptance,
        turn_handoff,
        start_reservation_maintenance,
        resume_token_store,
        resume_producer,
        question_store,
        trigger_store,
        webhook_activation_store,
        worker_projection,
        ..
    } = execution_bundle;

    // Wire the trigger config store (ADR-0096 READ path) from the selected
    // deployment backend. The undecorated store goes in:
    // `TriggerStoreSpecLookup` applies `ScopedTriggerStore` per call, so
    // tenant isolation is structural. The same Arc backs the AppState
    // trigger-store slot and the spec lookup, so they see the same rows.
    let trigger_spec_lookup = Arc::new(
        nebula_api::transport::webhook::TriggerStoreSpecLookup::new(Arc::clone(&trigger_store)),
    );

    let mut activation = nebula_engine::WorkflowActivationService::new(
        Arc::clone(&workflow_store),
        Arc::clone(&workflow_version_store),
        Arc::clone(&registry),
        nebula_engine::PlanFlavorRevisionInstaller::new(Arc::clone(&revision_installer)),
        Arc::new(nebula_core::accessor::SystemClock),
    );
    // The API only asks what is in the way of an execution. A worker moves it.
    let carry_over = Arc::new(nebula_engine::ExecutionCarryOverService::new(
        nebula_engine::ExecutionRecords {
            versions: Arc::clone(&workflow_version_store),
            executions: Arc::clone(&execution_store),
            contracts: Arc::clone(&start_acceptance),
            operations: worker_projection.execution_stores.operation_ledger,
            checkpoints: worker_projection.execution_stores.checkpoints,
        },
        nebula_engine::PlanFlavorRevisionLoader::new(Arc::clone(&revision_catalog)),
        nebula_engine::PlanFlavorRevisionInstaller::new(Arc::clone(&revision_installer)),
        Arc::clone(&registry),
        Arc::new(nebula_core::accessor::SystemClock),
    ));
    let mut start = nebula_engine::WorkflowStartService::new(
        nebula_engine::WorkflowStores {
            workflow: Arc::clone(&workflow_store),
            versions: Arc::clone(&workflow_version_store),
        },
        Arc::clone(&execution_store),
        Arc::clone(&start_acceptance),
        nebula_engine::PlanFlavorRevisionLoader::new(revision_catalog),
        nebula_engine::PlanFlavorRevisionInstaller::new(revision_installer),
        registry,
        Arc::new(nebula_core::accessor::SystemClock),
        Default::default(),
    )?;
    // One resolver for both, so that an activation refuses what its start would.
    if let Some(resolver) = binding_resolver {
        activation = activation.with_binding_resolver(Arc::clone(&resolver));
        start = start.with_binding_resolver(resolver);
    }
    let activation = Arc::new(activation);
    let start = Arc::new(start);
    let mut state = AppState::new(
        workflow_store,
        workflow_version_store,
        execution_store,
        node_result_store,
        journal_reader,
        control_queue,
        start_acceptance,
        turn_handoff,
        start_reservation_maintenance,
        api_config.jwt_secret.clone(),
    )
    .with_workflow_activation(activation)
    .with_workflow_start(start)
    .with_execution_carry_over(carry_over)
    .with_resource_store(Arc::clone(&resource_store))
    // Resources run in worker processes; their status is read back from
    // what those workers publish on the same backend.
    .with_resource_status(Arc::new(nebula_engine::StoredResourceStatus::new(
        resource_status_store,
    )))
    .with_resource_registrars(resource_registrars)
    .with_action_registry(Arc::new(action_catalog))
    .with_api_keys(api_config.api_keys.clone())
    .with_jwt_claims(
        api_config.jwt_issuer.clone(),
        api_config.jwt_audience.clone(),
    )
    .with_metrics_registry(metrics_registry)
    // Public URL is required for Plane-A OAuth `redirect_uri`
    // derivation per ADR-0085 D-3. Boot-time validation above rejects
    // empty or relative values when
    // `auth.oauth.providers` is non-empty.
    .with_public_url(api_config.public_url.clone())
    .with_trigger_store(trigger_store)
    .with_webhook_activation_store(webhook_activation_store)
    .with_webhook_spec_lookup(trigger_spec_lookup);

    // A single adapter instance fronts all tenant reads and membership writes,
    // and all of its storage projections came from the selected execution
    // backend above. Existing durable tenants therefore become usable without
    // inventing an owner or granting privilege during process startup.
    let tenant_directory = Arc::new(crate::tenant_directory::ServerTenantDirectory::new(
        tenant_directory,
    ));
    state = state
        .with_membership_store(Arc::clone(&tenant_directory) as _)
        .with_org_resolver(Arc::clone(&tenant_directory) as _)
        .with_workspace_resolver(tenant_directory);

    // W-S3d: wire the resume-token store and rate-limiter components.
    //
    // The store is taken from `execution_bundle` — constructed from the same backend
    // pool (SQLite/Postgres) or shared in-memory state (Memory) as the execution store.
    // This ensures tokens minted by the engine's TransitionBatch on the durable pool
    // are readable by this process's POST /resume handler.  A standalone in-memory store
    // here would be a silent breakage: the engine writes to the pool, the handler reads
    // from an empty process-local store, and every valid resume 404s.
    //
    // `SystemClock` is the production clock; tests inject a `MockClock` via
    // `with_resume_handler_components`.
    let resume_components =
        nebula_api::transport::webhook::ResumeHandlerComponents::with_defaults();
    state = state
        .with_resume_token_store(resume_token_store)
        .with_resume_producer(resume_producer)
        .with_question_store(question_store)
        .with_resume_handler_components(resume_components);

    Ok(state)
}

/// Build the shared `Arc<dyn EmailPort>` from `api_config.smtp`.
///
/// `None` keeps the dev `EchoSink` (`API_SMTP_HOST` unset). `Some`
/// instantiates an [`SmtpEmailPort`] and fails CLOSED on construction
/// errors (invalid `from_address`, malformed TLS parameters) so an
/// operator who set `API_SMTP_HOST` never silently boots with the
/// in-process echo sink. `SmtpTlsMode::None` emits a startup
/// `tracing::warn!` because plaintext SMTP is a dev-only posture.
pub(crate) fn build_email_port(
    api_config: &ApiConfig,
) -> Result<Arc<dyn EmailPort>, TransportInitError> {
    if let Some(smtp_cfg) = api_config.smtp.as_ref() {
        if matches!(smtp_cfg.tls, SmtpTlsMode::None) {
            tracing::warn!(
                host = %smtp_cfg.host,
                port = smtp_cfg.port,
                "smtp: TLS disabled (API_SMTP_TLS_MODE=none) — credentials and mail bodies travel in plaintext; this is acceptable only for in-cluster dev"
            );
        }
        let port = SmtpEmailPort::new(smtp_cfg)
            .map_err(|source| TransportInitError::SmtpEmailPortInit { source })?;
        tracing::info!(
            host = %smtp_cfg.host,
            port = smtp_cfg.port,
            tls = ?smtp_cfg.tls,
            authenticated = smtp_cfg.username.is_some(),
            "email: SMTP transport wired"
        );
        Ok(Arc::new(port))
    } else {
        tracing::info!("email: EchoSink (dev) wired — set API_SMTP_HOST to enable SMTP");
        Ok(Arc::new(EchoSink::default()))
    }
}

/// Construct identity policy on the already-admitted deployment database.
///
/// SQLite and PostgreSQL share their existing pool with every identity repository.
/// Internal Memory deployments use the reference backend. No independent identity
/// database selection or fallback exists; all adapters share the supplied mail port.
pub(crate) async fn build_auth_backend(
    database: &DeploymentDatabase,
    oauth_config: OAuthProvidersConfig,
    email_port: Arc<dyn EmailPort>,
    metrics_registry: Option<Arc<MetricsRegistry>>,
    key_provider: Arc<dyn KeyProvider>,
    legacy_keys: Vec<(String, Arc<nebula_crypto::EncryptionKey>)>,
) -> Result<Arc<dyn AuthBackend>, TransportInitError> {
    let oauth_runtime = OAuthIdentityRuntime::from_config(oauth_config)
        .map_err(|source| TransportInitError::OAuthRuntimeInit { source })?
        .map(Arc::new);
    tracing::info!(
        backend = database.backend(),
        "auth: deployment identity selected"
    );
    match database {
        DeploymentDatabase::Memory(_) => {
            let backend = InMemoryAuthBackend::new()
                .with_email_port(email_port)
                .with_metrics(metrics_registry);
            let backend = match oauth_runtime {
                Some(runtime) => backend.with_oauth_runtime(runtime),
                None => backend,
            };
            Ok(Arc::new(backend))
        },
        #[cfg(feature = "postgres")]
        DeploymentDatabase::Postgres(pool) => {
            build_pg_auth_backend(
                pool,
                email_port,
                metrics_registry,
                oauth_runtime,
                key_provider,
                legacy_keys,
            )
            .await
        },
        DeploymentDatabase::Sqlite(deployment) => {
            build_sqlite_auth_backend(
                deployment,
                email_port,
                metrics_registry,
                oauth_runtime,
                key_provider,
                legacy_keys,
            )
            .await
        },
    }
}

/// Construct the idempotency store from `api_config.idempotency`.
///
/// `Memory` outside dev mode emits a startup `tracing::warn!` so the
/// "dedup state is lost on restart and across runners" failure mode is
/// visible in operational logs (per ADR-0048).
///
/// `Postgres` uses the admitted deployment pool. An incompatible database
/// fails closed without falling back or opening an independent pool.
pub(crate) fn build_idempotency_store(
    api_config: &ApiConfig,
    database: &DeploymentDatabase,
) -> Result<Arc<dyn IdempotencyStore>, TransportInitError> {
    match api_config.idempotency.backend {
        IdempotencyBackend::Memory => {
            warn_memory_outside_dev();
            warn_short_sweep_interval(api_config.idempotency.sweep_interval_secs);
            let store = InMemoryIdempotencyStore::with_ttl_and_capacity(
                Duration::from_secs(api_config.idempotency.ttl_secs),
                api_config.idempotency.max_entries,
            );
            Ok(Arc::new(store))
        },
        IdempotencyBackend::Postgres => build_pg_idempotency_store(api_config, database),
    }
}

fn warn_memory_outside_dev() {
    let env_mode = std::env::var("NEBULA_ENV").unwrap_or_default();
    let is_dev = matches!(env_mode.as_str(), "development" | "dev" | "local");
    if !is_dev {
        tracing::warn!(
            backend = "memory",
            nebula_env = %env_mode,
            "idempotency: in-memory store selected — dedup state is lost on restart and across runners"
        );
    }
}

fn warn_short_sweep_interval(sweep_interval_secs: u64) {
    if sweep_interval_secs > 0 && sweep_interval_secs < 60 {
        tracing::warn!(
            sweep_interval_secs,
            "idempotency: sweep interval < 60s; consider raising it to avoid hot-loop sweeps"
        );
    }
}

#[cfg(feature = "postgres")]
fn build_pg_idempotency_store(
    api_config: &ApiConfig,
    database: &DeploymentDatabase,
) -> Result<Arc<dyn IdempotencyStore>, TransportInitError> {
    use nebula_storage::http_idempotency::PgHttpIdempotencyStore;

    use nebula_api::middleware::idempotency::StorageBackedIdempotencyStore;

    let DeploymentDatabase::Postgres(pool) = database else {
        return Err(TransportInitError::IdempotencyBackendUnavailable {
            requested: "postgres",
            requirement: "an admitted PostgreSQL deployment pool",
        });
    };
    warn_short_sweep_interval(api_config.idempotency.sweep_interval_secs);
    tracing::info!(backend = "postgres", "idempotency: PG-backed store wired");
    let pg_repo = Arc::new(PgHttpIdempotencyStore::new(pool.clone()));
    let store: Arc<dyn IdempotencyStore> = Arc::new(StorageBackedIdempotencyStore::new(
        pg_repo,
        Duration::from_secs(api_config.idempotency.ttl_secs),
    ));
    Ok(store)
}

#[cfg(not(feature = "postgres"))]
fn build_pg_idempotency_store(
    _api_config: &ApiConfig,
    _database: &DeploymentDatabase,
) -> Result<Arc<dyn IdempotencyStore>, TransportInitError> {
    Err(TransportInitError::IdempotencyBackendUnavailable {
        requested: "postgres",
        requirement: "the nebula-server/postgres cargo feature",
    })
}

async fn build_sqlite_auth_backend(
    deployment: &nebula_storage::sqlite::DeploymentPool,
    email_port: Arc<dyn EmailPort>,
    metrics_registry: Option<Arc<MetricsRegistry>>,
    oauth_runtime: Option<Arc<OAuthIdentityRuntime>>,
    key_provider: Arc<dyn KeyProvider>,
    legacy_keys: Vec<(String, Arc<nebula_crypto::EncryptionKey>)>,
) -> Result<Arc<dyn AuthBackend>, TransportInitError> {
    use nebula_api::domain::auth::backend::DurableAuthBackend;
    use nebula_storage::auth::{
        AuthPersistence, identity_secret::IdentitySecretCodec, sqlite::admit_identity_secrets,
    };
    let identity_secrets = Arc::new(
        IdentitySecretCodec::with_legacy_keys(key_provider, legacy_keys).map_err(|error| {
            TransportInitError::ContextFactory(format!(
                "auth: identity codec initialization failed: {error}"
            ))
        })?,
    );
    admit_identity_secrets(deployment.pool(), &identity_secrets)
        .await
        .map_err(|error| {
            TransportInitError::ContextFactory(format!(
                "auth: identity secret admission failed: {error}"
            ))
        })?;
    let persistence = AuthPersistence::sqlite(deployment, identity_secrets);
    let backend = DurableAuthBackend::new(persistence, email_port, metrics_registry);
    let backend = match oauth_runtime {
        Some(runtime) => backend.with_oauth_runtime(runtime),
        None => backend,
    };
    Ok(Arc::new(backend))
}

#[cfg(feature = "postgres")]
async fn build_pg_auth_backend(
    pool: &sqlx::PgPool,
    email_port: Arc<dyn EmailPort>,
    metrics_registry: Option<Arc<MetricsRegistry>>,
    oauth_runtime: Option<Arc<OAuthIdentityRuntime>>,
    key_provider: Arc<dyn KeyProvider>,
    legacy_keys: Vec<(String, Arc<nebula_crypto::EncryptionKey>)>,
) -> Result<Arc<dyn AuthBackend>, TransportInitError> {
    use nebula_api::domain::auth::backend::DurableAuthBackend;
    use nebula_storage::auth::{
        AuthPersistence, identity_secret::IdentitySecretCodec, postgres::PgIdentitySecretMigrator,
    };
    let identity_secrets = Arc::new(
        IdentitySecretCodec::with_legacy_keys(key_provider, legacy_keys).map_err(|error| {
            TransportInitError::ContextFactory(format!(
                "auth: identity secret codec initialization failed: {error}"
            ))
        })?,
    );
    let _migration_report =
        PgIdentitySecretMigrator::new(pool.clone(), Arc::clone(&identity_secrets))
            .run()
            .await
            .map_err(|error| {
                TransportInitError::ContextFactory(format!(
                    "auth: identity secret migration failed: {error}"
                ))
            })?;
    let persistence = AuthPersistence::postgres(pool.clone(), identity_secrets);
    let backend = DurableAuthBackend::new(persistence, email_port, metrics_registry);
    let backend = match oauth_runtime {
        Some(runtime) => backend.with_oauth_runtime(runtime),
        None => backend,
    };
    let backend: Arc<dyn AuthBackend> = Arc::new(backend);
    Ok(backend)
}

pub(crate) fn resolve_bind_address(
    override_env: Option<&'static str>,
    fallback: SocketAddr,
) -> Result<SocketAddr, ServerRunError> {
    if let Some(var_name) = override_env
        && let Ok(raw) = std::env::var(var_name)
    {
        return parse_bind_address(var_name, &raw);
    }

    Ok(fallback)
}

pub(crate) fn parse_bind_address(
    var_name: &'static str,
    raw: &str,
) -> Result<SocketAddr, ServerRunError> {
    raw.parse::<SocketAddr>()
        .map_err(|source| ServerRunError::InvalidBindAddress { var_name, source })
}

// Used by transport impls (webhook, websocket) for health/ready routes.
pub(crate) async fn health_ok() -> axum::http::StatusCode {
    axum::http::StatusCode::OK
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::{ServerRunError, parse_bind_address, resolve_bind_address};

    fn request_vault() -> std::sync::Arc<nebula_storage::request_vault::KeyringRequestVault> {
        std::sync::Arc::new(nebula_storage::request_vault::KeyringRequestVault::ephemeral())
    }

    #[tokio::test]
    async fn completed_http_request_allows_clean_shutdown() {
        use std::time::Duration;
        use tokio::{net::TcpListener, sync::oneshot};
        use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

        let app = axum::Router::new().route("/", axum::routing::get(|| async { "done" }));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        let (stop, stopped) = oneshot::channel();
        let cancel = CancellationToken::new();
        let server = AbortOnDropHandle::new(tokio::spawn(super::serve_until_shutdown(
            app,
            listener,
            cancel.clone(),
            async {
                let _ = stopped.await;
            },
            Duration::from_secs(1),
        )));
        let response = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .expect("client")
            .get(format!("http://{address}/"))
            .send()
            .await
            .expect("response")
            .text()
            .await
            .expect("body");
        assert_eq!(response, "done");
        stop.send(()).expect("request shutdown");
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("bounded shutdown")
            .expect("server task")
            .expect("clean drain");
        assert!(cancel.is_cancelled());
    }

    #[tokio::test]
    async fn stalled_http_request_makes_shutdown_fail() {
        use std::{sync::Arc, time::Duration};
        use tokio::{
            net::TcpListener,
            sync::{Notify, oneshot},
        };
        use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let app = axum::Router::new().route(
            "/park",
            axum::routing::get({
                let entered = entered.clone();
                let release = release.clone();
                move || {
                    let entered = entered.clone();
                    let release = release.clone();
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        "done"
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        let (stop, stopped) = oneshot::channel();
        let server = AbortOnDropHandle::new(tokio::spawn(super::serve_until_shutdown(
            app,
            listener,
            CancellationToken::new(),
            async {
                let _ = stopped.await;
            },
            Duration::from_millis(20),
        )));
        let request = AbortOnDropHandle::new(tokio::spawn(async move {
            reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(3))
                .build()
                .expect("client")
                .get(format!("http://{address}/park"))
                .send()
                .await
        }));
        tokio::time::timeout(Duration::from_secs(3), entered.notified())
            .await
            .expect("handler entered");
        stop.send(()).expect("request shutdown");
        let result = tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("bounded serving shutdown")
            .expect("server task");
        release.notify_one();
        let _response = request.await;
        assert!(
            matches!(
                result,
                Err(ServerRunError::HttpDrainTimedOut {
                    active_requests: 1,
                    ..
                })
            ),
            "shutdown must report an unfinished HTTP request, got {result:?}"
        );
    }

    #[tokio::test]
    async fn streaming_response_makes_shutdown_fail_at_the_drain_deadline() {
        use futures::StreamExt;
        use std::{convert::Infallible, sync::Arc, time::Duration};
        use tokio::{
            net::TcpListener,
            sync::{Notify, oneshot},
        };
        use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

        let release = Arc::new(Notify::new());
        let app = axum::Router::new().route(
            "/stream",
            axum::routing::get({
                let release = release.clone();
                move || {
                    let release = release.clone();
                    async move {
                        let first = futures::stream::iter([Ok::<_, Infallible>("first")]);
                        let last = futures::stream::once(async move {
                            release.notified().await;
                            Ok::<_, Infallible>("last")
                        });
                        axum::body::Body::from_stream(first.chain(last))
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        let (stop, stopped) = oneshot::channel();
        let mut server = AbortOnDropHandle::new(tokio::spawn(super::serve_until_shutdown(
            app,
            listener,
            CancellationToken::new(),
            async {
                let _ = stopped.await;
            },
            Duration::from_millis(20),
        )));
        let mut response = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .expect("client")
            .get(format!("http://{address}/stream"))
            .send()
            .await
            .expect("streaming response");
        assert_eq!(
            response.chunk().await.expect("first chunk").expect("body"),
            "first"
        );
        stop.send(()).expect("request shutdown");
        let result = tokio::time::timeout(Duration::from_secs(1), &mut server).await;
        // Complete the controlled response even when the old unbounded drain
        // is reproduced, so the regression does not leave a connection alive.
        release.notify_one();
        let _body = response.bytes().await;
        if result.is_err() {
            server
                .await
                .expect("clean up the old unbounded server")
                .expect("released stream");
        }
        assert!(
            matches!(
                result,
                Ok(Ok(Err(ServerRunError::HttpDrainTimedOut {
                    active_requests: 0,
                    ..
                })))
            ),
            "stream body must be bounded after the handler returned: {result:?}"
        );
    }

    /// The production `AppState` must carry the resource allowlist built from
    /// the plugin set; without it resource create/update answered 422
    /// "validation is unavailable" on every deployment.
    #[tokio::test]
    async fn default_state_wires_the_resource_allowlist_from_the_plugin_set() {
        let mut api_config = nebula_api::ApiConfig::for_test();
        api_config.execution = nebula_api::config::ExecutionStoreConfig {
            backend: nebula_api::config::ExecutionBackendKind::Memory,
            ..nebula_api::config::ExecutionStoreConfig::default()
        };
        let metrics = std::sync::Arc::new(nebula_metrics::MetricsRegistry::new());
        let stores = super::build_execution_stores(&api_config, None, &metrics, request_vault())
            .await
            .expect("in-memory execution stores");
        let registry =
            crate::transport::worker_registry(Ok("71".repeat(32))).expect("linked plugin registry");
        let expected: Vec<String> = registry
            .all_resources()
            .map(|(_plugin, factory)| factory.key().as_str().to_owned())
            .collect();

        let state = super::default_state(&api_config, metrics, stores, registry, None)
            .expect("default state composes");

        let registrars = state
            .resource_registrars
            .as_ref()
            .expect("resource config validation is wired");
        assert_eq!(registrars.len(), expected.len());
        for kind in &expected {
            assert!(registrars.contains(kind), "`{kind}` must be registrable");
        }
    }

    /// `/actions` answered 503 on every deployment because nothing filled the
    /// catalog, and an editor cannot draw a node without its input form.
    #[tokio::test]
    async fn default_state_publishes_every_linked_action_with_a_form() {
        let mut api_config = nebula_api::ApiConfig::for_test();
        api_config.execution = nebula_api::config::ExecutionStoreConfig {
            backend: nebula_api::config::ExecutionBackendKind::Memory,
            ..nebula_api::config::ExecutionStoreConfig::default()
        };
        let metrics = std::sync::Arc::new(nebula_metrics::MetricsRegistry::new());
        let stores = super::build_execution_stores(&api_config, None, &metrics, request_vault())
            .await
            .expect("in-memory execution stores");
        let registry =
            crate::transport::worker_registry(Ok("71".repeat(32))).expect("linked plugin registry");
        let state = super::default_state(
            &api_config,
            metrics,
            stores,
            std::sync::Arc::clone(&registry),
            None,
        )
        .expect("default state composes");

        let catalog = state.action_registry.as_ref().expect("action catalog");
        let mut linked = 0;
        for (_plugin, factory) in registry.all_actions() {
            linked += 1;
            let key = factory.definition().base().key();
            let (definition, _) = catalog
                .get_factory(key)
                .unwrap_or_else(|| panic!("`{key}` is missing from the catalog"));
            definition
                .base()
                .schema()
                .form()
                .unwrap_or_else(|error| panic!("`{key}` has no form: {error}"));
        }
        assert!(linked > 0, "the linked release has actions");
    }

    /// Webhook triggers and their capability tokens must live on the selected
    /// deployment database, and the default `all` transport must mount webhook
    /// ingress with what registration needs. Previously triggers sat in an
    /// in-memory store regardless of backend, no activation store, provider
    /// registry or context factory was attached (so registration answered
    /// 503), and `all` served REST only.
    #[tokio::test]
    async fn sqlite_deployment_keeps_webhook_state_on_its_database() {
        use crate::transport::{AllTransport, ApiTransport, ServerTransport};

        let dir = tempfile::tempdir().expect("tempdir");
        let mut api_config = nebula_api::ApiConfig::for_test();
        api_config.execution = nebula_api::config::ExecutionStoreConfig {
            backend: nebula_api::config::ExecutionBackendKind::Sqlite,
            db_path: dir
                .path()
                .join("nebula.db")
                .to_str()
                .expect("utf-8 path")
                .to_owned(),
            ..nebula_api::config::ExecutionStoreConfig::default()
        };
        let metrics = std::sync::Arc::new(nebula_metrics::MetricsRegistry::new());
        let stores = super::build_execution_stores(&api_config, None, &metrics, request_vault())
            .await
            .expect("sqlite execution stores");
        let registry =
            crate::transport::worker_registry(Ok("71".repeat(32))).expect("linked plugin registry");
        let state = super::default_state(&api_config, metrics, stores, registry, None)
            .expect("default state composes");

        let triggers = format!("{:?}", state.trigger_store.as_ref().expect("trigger store"));
        assert!(triggers.contains("SqliteTriggerStore"), "{triggers}");
        let tokens = format!(
            "{:?}",
            state
                .webhook_activation_store
                .as_ref()
                .expect("webhook activation store")
        );
        assert!(tokens.contains("SqliteWebhookActivationStore"), "{tokens}");

        let bind = SocketAddr::from(([127, 0, 0, 1], 8080));
        let api = ApiTransport
            .prepare_state(state.clone(), bind)
            .expect("api state");
        assert!(api.webhook_transport.is_none(), "`api` stays REST-only");
        let all = AllTransport.prepare_state(state, bind).expect("all state");
        assert!(all.webhook_transport.is_some(), "`all` mounts webhooks");
        // Registration and route restoration rebuild handlers from the
        // first-party providers and contexts from the activation row; without
        // them registration answered 503 and no stored route was ever served.
        assert!(
            all.webhook_provider_registry()
                .and_then(|providers| providers.lookup_webhook_factory("generic"))
                .is_some(),
            "`all` resolves first-party webhook providers"
        );
        assert!(
            all.webhook_ctx_factory_b.is_some(),
            "`all` builds trigger contexts from activation rows"
        );
        assert!(
            all.action_registry
                .as_ref()
                .is_some_and(|catalog| catalog.lookup_webhook_factory("generic").is_none()),
            "webhook providers stay out of the action catalog"
        );
        // Merging the webhook router next to the REST routes must not collide.
        let _router = AllTransport
            .build_router(all, &api_config)
            .expect("all router builds");
    }

    /// Red→green proof that a SIGTERM handler that cannot be registered does
    /// not read as "shutdown requested".
    ///
    /// `run_transport` races this future against the serve future. When the
    /// wait propagated the registration error it was ready on its first poll,
    /// so the `select!` always took the signal arm and the process exited at
    /// boot having served nothing. The degraded path must stay pending.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn unregistrable_sigterm_never_reports_shutdown() {
        use std::time::Duration;

        let registration = Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        let outcome = tokio::time::timeout(
            Duration::from_hours(1),
            super::wait_for_unix_shutdown_signal(registration),
        )
        .await;

        assert!(
            outcome.is_err(),
            "a failed SIGTERM registration must degrade to ctrl-c and stay pending, \
             not resolve and cancel the serve future at startup"
        );
    }

    #[test]
    fn parse_bind_address_accepts_valid_socket_address() {
        let value =
            parse_bind_address("REALTIME_BIND_ADDRESS", "127.0.0.1:49999").expect("must parse");
        assert_eq!(value, SocketAddr::from(([127, 0, 0, 1], 49999)));
    }

    #[test]
    fn resolve_bind_address_returns_fallback_without_override() {
        let fallback = SocketAddr::from(([127, 0, 0, 1], 2));
        let value = resolve_bind_address(Some("UNSET_BIND"), fallback).expect("must fallback");
        assert_eq!(value, fallback);
    }

    #[test]
    fn parse_bind_address_rejects_invalid_override() {
        let key = "WEBHOOK_BIND_ADDRESS";
        let error = parse_bind_address(key, "invalid").expect_err("invalid override must fail");
        match error {
            ServerRunError::InvalidBindAddress { var_name, .. } => {
                assert_eq!(var_name, key);
            },
            other => panic!("unexpected error: {other}"),
        }
    }
}
