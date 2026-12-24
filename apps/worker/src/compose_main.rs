//! Async startup logic for the core-flavor worker binary.
//!
//! Separated from `main.rs` so the shutdown path and store wiring are testable
//! without starting the full `#[tokio::main]` harness. The `run` function is the
//! single entry point called by `main`.

use std::sync::Arc;
use std::time::Duration;

use nebula_storage::sqlite::{
    SqliteCheckpointStore, SqliteControlQueue, SqliteExecutionStore, SqliteIdempotencyGuard,
    SqliteJournalReader, SqliteNodeResultStore, SqliteOperationLedger, SqliteQuestionStore,
    SqliteResourceRuntime, SqliteResumeTokenStore, SqliteTurnHandoff, SqliteWorkflowStore,
    SqliteWorkflowVersionStore, init_schema,
};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::{EnvFilter, fmt};

use nebula_deployment::{
    CoreRelease,
    worker::{ComposeError, ResourceFanoutInputs, build_core_flavor_runtime},
};
use nebula_engine::ExecutionStores;
use nebula_storage_port::store::{ControlQueue, ExecutionTurnHandoff, RequestVault, TurnRecovery};
use nebula_worker_bin::config::{WorkerConfig, WorkerConfigError};
use nebula_worker_bin::credential_projection::{
    CredentialProjectionCompositionError, CredentialProjectionConfig, DeploymentDatabase,
};

/// Top-level error union for the worker binary startup.
///
/// Each variant carries a user-readable [`Display`](std::fmt::Display) message
/// that explains what failed and what to check. `main` walks the source chain
/// via `std::error::Error::source` to surface nested causes.
#[derive(Debug, Error)]
#[non_exhaustive]
pub(crate) enum WorkerRunError {
    /// Environment config is invalid (bad env var format).
    #[error("configuration error — check NEBULA_WORKER_* env vars: {0}")]
    Config(#[from] WorkerConfigError),

    /// A supervised worker component ended abnormally.
    ///
    /// Surfaced as a non-zero exit rather than logged and swallowed: a worker
    /// whose control consumer died is no longer draining work.
    #[error("worker runtime ended abnormally: {0}")]
    RuntimeStopped(#[from] nebula_worker::WorkerRuntimeError),

    /// The panic counter could not be registered, so the panic hook was not
    /// installed and panics would reach stderr with their payload.
    #[error("panic hook could not be installed: {0}")]
    PanicHook(#[source] nebula_metrics::MetricsError),

    /// The Tokio task hosting the supervised runtime panicked or was cancelled.
    #[error("worker runtime task ended abnormally: {0}")]
    RuntimeTask(#[source] tokio::task::JoinError),

    /// The runtime stopped without a shutdown request or a reported failure.
    #[error("worker runtime stopped before a shutdown signal")]
    RuntimeExited,

    /// The runtime did not exit within the shutdown budget after its
    /// cancellation token fired.
    ///
    /// The process exits non-zero instead of waiting indefinitely on a
    /// component that is wedged; work it was still draining is left to lease
    /// expiry and the next replica, which is the same recovery path a crash
    /// takes.
    #[error(
        "worker runtime did not exit within {budget_secs}s of shutdown; \
         runtime task aborted (accepted work recovers via lease expiry)"
    )]
    ShutdownTimedOut {
        /// The elapsed shutdown budget in seconds.
        budget_secs: u64,
    },

    /// SQLite pool construction or `connect()` failed.
    ///
    /// Uses an explicit `.map_err(WorkerRunError::SqliteDatabase)` at the pool
    /// build site rather than `#[from]` so the Postgres variant can reuse the
    /// same `sqlx::Error` without a type-level conflict.
    #[error(
        "SQLite connection failed — check NEBULA_WORKER_DB_PATH and directory permissions: {0}"
    )]
    SqliteDatabase(sqlx::Error),

    /// Postgres pool construction or `connect()` failed.
    ///
    /// Only compiled when the `postgres` cargo feature is enabled.
    #[cfg(feature = "postgres")]
    #[error(
        "Postgres connection failed — check NEBULA_WORKER_DATABASE_URL and network/TLS settings: {0}"
    )]
    PostgresDatabase(sqlx::Error),

    /// `NEBULA_WORKER_DATABASE_URL` is set but this binary was compiled without
    /// the `postgres` cargo feature.
    ///
    /// Gated to `#[cfg(not(feature = "postgres"))]` so it only EXISTS when its
    /// sole constructor — the `#[cfg(not(feature = "postgres"))]` twin of
    /// `build_pg_stores` — is also compiled in. When `--features postgres` is
    /// enabled both are absent and operators hitting the Postgres path get
    /// `PostgresDatabase` instead.
    #[cfg(not(feature = "postgres"))]
    #[error(
        "NEBULA_WORKER_DATABASE_URL is set but this binary was not compiled with the `postgres` \
         feature — rebuild with `--features postgres` or unset the variable to use SQLite"
    )]
    PostgresFeatureNotEnabled,

    /// Canonical schema admission or ordered migration failed.
    #[error("schema setup failed — the database may be unsupported or unavailable: {0}")]
    Schema(#[from] nebula_storage_port::StorageError),

    /// Plugin wiring or worker runtime assembly failed.
    #[error("composition failed — this is likely a build or config bug: {0}")]
    Compose(Box<ComposeError>),

    /// Read/project-only credential runtime startup failed.
    #[error("credential projection composition failed: {0}")]
    CredentialProjection(#[from] CredentialProjectionCompositionError),

    /// `WorkerRuntimeBuilder::build` failed (e.g. empty plugin set).
    #[error("runtime build failed: {0}")]
    Runtime(#[from] nebula_worker::WorkerBuildError),

    /// Signal listener setup failed (OS-level error).
    #[error("signal handler setup failed: {0}")]
    Signal(#[from] std::io::Error),
}

impl From<ComposeError> for WorkerRunError {
    fn from(error: ComposeError) -> Self {
        // Boxed: `ComposeError` is large and every worker entry point returns
        // `Result<_, WorkerRunError>`.
        Self::Compose(Box::new(error))
    }
}

/// The durable store bundle, plus the deployment pool the credential
/// projection shares with it.
type WorkerStores = (
    ExecutionStores,
    Arc<dyn ControlQueue>,
    Arc<dyn ExecutionTurnHandoff>,
    Arc<dyn TurnRecovery>,
    Arc<dyn nebula_storage_port::PlanFlavorCatalog>,
    Arc<dyn nebula_storage_port::PlanFlavorCatalogWriter>,
    Arc<dyn nebula_storage_port::store::StartAcceptanceStore>,
    ResourceFanoutInputs,
    DeploymentDatabase,
);

/// Build the durable store bundle for the configured backend.
///
/// When `config.database_url` is `None`, the SQLite path is used (WAL +
/// NORMAL synchronous; single connection; `init_schema` applied). This is the
/// default.
///
/// When `config.database_url` is `Some`, the Postgres path is used — but
/// only when the binary is compiled with `--features postgres`. Without that
/// feature the call returns [`WorkerRunError::PostgresFeatureNotEnabled`]
/// immediately, never silently falling back to SQLite.
///
/// Pull-request CI exercises the SQLite path. The Postgres path runs nightly in
/// `tests/postgres_multiprocess.rs`, where several worker processes share one
/// PostgreSQL database.
async fn build_stores(
    config: &WorkerConfig,
    metrics: &nebula_metrics::MetricsRegistry,
    request_vault: Arc<dyn RequestVault>,
) -> Result<WorkerStores, WorkerRunError> {
    if let Some(dsn) = config.database_url.as_deref() {
        return build_pg_stores(dsn, config.db_max_connections, metrics, request_vault).await;
    }

    // SQLite is the single-process default. One connection serializes writes;
    // multi-process deployments select Postgres above.
    let options = SqliteConnectOptions::new()
        .filename(&config.db_path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(WorkerRunError::SqliteDatabase)?;
    init_schema(&pool).await?;
    tracing::info!(db_path = %config.db_path, "SQLite migrations ready");

    let execution_store = Arc::new(SqliteExecutionStore::new(pool.clone()));
    let journal_reader = Arc::new(SqliteJournalReader::new(pool.clone()));
    // Node results reference their execution row, so they share its pool.
    let node_results = Arc::new(SqliteNodeResultStore::new(pool.clone()));
    // Iteration checkpoints are fenced by the execution lease, so they share
    // the execution store's pool.
    let checkpoints = Arc::new(SqliteCheckpointStore::new(pool.clone()));
    let idempotency = Arc::new(SqliteIdempotencyGuard::new(pool.clone()));
    let resume_tokens = Arc::new(SqliteResumeTokenStore::new(pool.clone()));
    let turn_handoff = Arc::new(SqliteTurnHandoff::new(pool.clone()));
    let catalog = Arc::new(nebula_storage::sqlite::SqlitePlanFlavorCatalog::new(
        pool.clone(),
        metrics,
    ));
    let bundles = Arc::new(nebula_storage::sqlite::SqliteStartAcceptanceStore::new(
        pool.clone(),
    ));
    let control_queue = Arc::new(SqliteControlQueue::new(pool.clone()));
    let resource_runtime = Arc::new(SqliteResourceRuntime::new(pool.clone()));
    let resource_fanout = ResourceFanoutInputs::from_runtime(
        nebula_engine::WorkflowStores {
            workflow: Arc::new(SqliteWorkflowStore::new(pool.clone())),
            versions: Arc::new(SqliteWorkflowVersionStore::new(pool.clone())),
        },
        resource_runtime,
        Arc::new(nebula_storage::sqlite::SqliteResourceStore::new(
            pool.clone(),
        )),
        Arc::new(nebula_storage::sqlite::SqliteResourceStatusStore::new(
            pool.clone(),
        )),
    );
    let execution_stores = ExecutionStores {
        execution: execution_store,
        journal: journal_reader,
        node_results,
        checkpoints,
        idempotency,
        resume_tokens,
        questions: Arc::new(SqliteQuestionStore::new(pool.clone())),
        operation_ledger: Arc::new(SqliteOperationLedger::new(pool.clone())),
        request_vault,
    };
    Ok((
        execution_stores,
        control_queue,
        turn_handoff.clone(),
        turn_handoff,
        catalog.clone(),
        catalog,
        bundles,
        resource_fanout,
        DeploymentDatabase::Sqlite(pool),
    ))
}

/// Postgres store assembly — compiled only when `--features postgres` is
/// present, and called only when `NEBULA_WORKER_DATABASE_URL` is set.
///
/// `dsn` is the already-extracted connection string. `build_stores` owns the
/// `Option` unwrap and passes the inner `&str` here, so this function never
/// touches `Option` and carries no panic path.
///
/// The `#[cfg(not(feature = "postgres"))]` twin always returns
/// `WorkerRunError::PostgresFeatureNotEnabled` so the fail-closed invariant
/// holds regardless of which binary was deployed.
#[cfg(feature = "postgres")]
async fn build_pg_stores(
    dsn: &str,
    max_connections: u32,
    metrics: &nebula_metrics::MetricsRegistry,
    request_vault: Arc<dyn RequestVault>,
) -> Result<WorkerStores, WorkerRunError> {
    use nebula_storage::postgres::{
        PgCheckpointStore, PgControlQueue, PgExecutionStore, PgIdempotencyGuard, PgJournalReader,
        PgNodeResultStore, PgOperationLedger, PgQuestionStore, PgResourceRuntime,
        PgResumeTokenStore, PgTurnHandoff, PgWorkflowStore, PgWorkflowVersionStore,
        init_schema as pg_init_schema,
    };
    use sqlx::postgres::PgPoolOptions;

    let pool = PgPoolOptions::new()
        .max_connections(max_connections)
        .connect(dsn)
        .await
        .map_err(WorkerRunError::PostgresDatabase)?;

    // Admit the canonical prefix and apply the ordered PostgreSQL migrations.
    pg_init_schema(&pool).await?;

    tracing::info!("Postgres migrations ready");

    // Every store clone shares the same `PgPool` `Arc`; the pool manages
    // connections internally, up to `max_connections`.
    let execution_store = Arc::new(PgExecutionStore::new(pool.clone()));
    let journal_reader = Arc::new(PgJournalReader::new(pool.clone()));
    // Node results reference their execution row, so they share its pool —
    // and every worker and server replica on this database sees them.
    let node_results = Arc::new(PgNodeResultStore::new(pool.clone()));
    // Iteration checkpoints are fenced by the execution lease, so they share
    // the execution store's pool.
    let checkpoints = Arc::new(PgCheckpointStore::new(pool.clone()));
    let idempotency = Arc::new(PgIdempotencyGuard::new(pool.clone()));
    let resume_tokens = Arc::new(PgResumeTokenStore::new(pool.clone()));
    // Same pool as the execution store and control queue — see the SQLite arm.
    let turn_handoff = Arc::new(PgTurnHandoff::new(pool.clone()));
    // Same pool as the execution store — see the SQLite arm.
    let catalog = Arc::new(nebula_storage::postgres::PgPlanFlavorCatalog::new(
        pool.clone(),
        metrics,
    ));
    let bundles = Arc::new(nebula_storage::postgres::PgStartAcceptanceStore::new(
        pool.clone(),
    ));
    let control_queue = Arc::new(PgControlQueue::new(pool.clone()));
    let resource_runtime = Arc::new(PgResourceRuntime::new(pool.clone()));
    let resource_fanout = ResourceFanoutInputs::from_runtime(
        nebula_engine::WorkflowStores {
            workflow: Arc::new(PgWorkflowStore::new(pool.clone())),
            versions: Arc::new(PgWorkflowVersionStore::new(pool.clone())),
        },
        resource_runtime,
        Arc::new(nebula_storage::postgres::PgResourceStore::new(pool.clone())),
        Arc::new(nebula_storage::postgres::PgResourceStatusStore::new(
            pool.clone(),
        )),
    )
    // Several workers share one PostgreSQL: a provider account's quota and
    // its "slow down" must hold across all of them, not per process.
    .with_shared_limits(Arc::new(nebula_storage::postgres::PgLimitStore::new(
        pool.clone(),
    )));

    let execution_stores = ExecutionStores {
        execution: execution_store,
        journal: journal_reader,
        node_results,
        checkpoints,
        idempotency,
        resume_tokens,
        questions: Arc::new(PgQuestionStore::new(pool.clone())),
        operation_ledger: Arc::new(PgOperationLedger::new(pool.clone())),
        request_vault,
    };
    Ok((
        execution_stores,
        control_queue,
        turn_handoff.clone(),
        turn_handoff,
        catalog.clone(),
        catalog,
        bundles,
        resource_fanout,
        DeploymentDatabase::Postgres(pool),
    ))
}

/// Fail-closed twin compiled when the `postgres` feature is absent.
///
/// Returns [`WorkerRunError::PostgresFeatureNotEnabled`] so the binary never
/// silently falls back to SQLite when the operator explicitly set
/// `NEBULA_WORKER_DATABASE_URL`. The `_dsn` parameter mirrors the postgres
/// twin's signature so the call site in `build_stores` compiles under both
/// feature states.
#[cfg(not(feature = "postgres"))]
async fn build_pg_stores(
    _dsn: &str,
    _max_connections: u32,
    _metrics: &nebula_metrics::MetricsRegistry,
    _request_vault: Arc<dyn RequestVault>,
) -> Result<WorkerStores, WorkerRunError> {
    Err(WorkerRunError::PostgresFeatureNotEnabled)
}

/// Start forwarding PostgreSQL control-queue notifications into a wake hint
/// for the control consumer, until `cancel`. Returns the hint and the
/// forwarding task. `None` on SQLite, and when `LISTEN` fails: the hint is an
/// optimisation, so the worker then relies on its poll alone.
#[cfg_attr(
    not(feature = "postgres"),
    expect(clippy::unused_async, reason = "only the PostgreSQL arm awaits")
)]
async fn spawn_control_wakeup(
    database: &DeploymentDatabase,
    #[cfg_attr(
        not(feature = "postgres"),
        expect(
            unused_variables,
            reason = "only the PostgreSQL arm forwards until cancel"
        )
    )]
    cancel: &CancellationToken,
) -> Option<(Arc<tokio::sync::Notify>, tokio::task::JoinHandle<()>)> {
    match database {
        DeploymentDatabase::Sqlite(_) => None,
        #[cfg(feature = "postgres")]
        DeploymentDatabase::Postgres(pool) => {
            let listener =
                match nebula_storage::postgres::PgControlQueueListener::connect(pool).await {
                    Ok(listener) => listener,
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            "control-queue LISTEN failed; the worker polls without wake hints"
                        );
                        return None;
                    },
                };
            let wakeup = Arc::new(tokio::sync::Notify::new());
            let forwarded = Arc::clone(&wakeup);
            let cancel = cancel.clone();
            let task = tokio::spawn(async move {
                tokio::select! {
                    () = cancel.cancelled() => {},
                    () = listener.forward(&forwarded) => {},
                }
            });
            Some((wakeup, task))
        },
    }
}

/// Async startup, durable worker processing, and graceful shutdown.
///
/// All errors are returned as [`WorkerRunError`]; `main` converts them to
/// stderr lines + `process::exit(1)`.
pub(crate) async fn run() -> Result<(), WorkerRunError> {
    // Install tracing subscriber first so every subsequent step emits logs.
    // `RUST_LOG` drives the filter; `info` is the implied default.
    fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr) // logs → stderr; stdout stays clean for data
        .init();

    tracing::info!("nebula-worker (core flavor) starting");

    let config = WorkerConfig::from_env()?;
    let credential_config = CredentialProjectionConfig::from_env()?;
    let plugins = CoreRelease::new(config.artifact_set_digest)
        .map_err(ComposeError::from)?
        .into_registry();

    // Log the active backend. Only emit `db_path` on the SQLite path — on the
    // Postgres path it is the ignored default "nebula-worker.db" and emitting
    // it would mislead operators into thinking the file is in use.
    if config.database_url.is_some() {
        tracing::info!(backend = "postgres", "worker config loaded");
    } else {
        tracing::info!(
            backend = "sqlite",
            db_path = %config.db_path,
            "worker config loaded"
        );
    }

    // Build the store bundle — SQLite or Postgres depending on config.
    let metrics = nebula_metrics::MetricsRegistry::new();
    nebula_deployment::install_panic_hook(&metrics).map_err(WorkerRunError::PanicHook)?;
    let (
        execution_stores,
        control_queue,
        turn_handoff,
        turn_recovery,
        catalog,
        installer,
        bundles,
        resource_fanout,
        deployment_database,
    ) = build_stores(&config, &metrics, credential_config.request_vault()).await?;
    // Credentials live in the deployment database beside executions and
    // share its pool.
    let credential_resolver = credential_config
        .compose(
            &deployment_database,
            Arc::clone(plugins.credential_registry()),
        )
        .await?;

    // Assemble the core-flavor builder (wires the linked plugins into the engine).
    let (builder, _metrics) = build_core_flavor_runtime(
        execution_stores,
        turn_handoff,
        turn_recovery,
        config.processor_id,
        nebula_deployment::worker::CoreFlavorRevisionInputs {
            metrics,
            artifact_set_digest: config.artifact_set_digest,
            catalog,
            installer,
            bundles,
            credential_resolver,
        },
        resource_fanout.with_resource_addresses(config.resource_addresses),
    )?;

    let polling = config.control_polling;
    let mut builder = builder
        .with_control_queue(control_queue)
        .with_control_poll_interval(polling.poll_interval)
        .with_control_batch_size(polling.batch_size);
    if let Some(idle_poll_max) = polling.idle_poll_max {
        builder = builder.with_control_idle_poll_max(idle_poll_max);
    }
    // PostgreSQL enqueues notify; claim on the hint instead of the next poll.
    let cancel = CancellationToken::new();
    let control_listener = match spawn_control_wakeup(&deployment_database, &cancel).await {
        Some((wakeup, listener)) => {
            builder = builder.with_control_wakeup(wakeup);
            Some(listener)
        },
        None => None,
    };
    let runtime = builder.build()?;

    tracing::info!("core-flavor runtime ready");

    // Wire graceful shutdown: SIGINT (Ctrl-C) and SIGTERM on Unix.
    let handle = runtime.spawn(cancel.clone());
    let supervised = supervise_runtime(
        handle,
        cancel,
        wait_for_shutdown_signal(),
        SHUTDOWN_DRAIN_BUDGET,
    )
    .await;
    if let Some(listener) = control_listener {
        listener.abort();
    }
    supervised?;
    tracing::info!("nebula-worker (core flavor) stopped cleanly");

    Ok(())
}

/// Own the runtime until it stops or the process receives a shutdown request.
/// Dropping this supervisor cancels and aborts as a fail-safe; normal returns
/// always join the owned task, including after a drain timeout.
#[tracing::instrument(skip_all)]
async fn supervise_runtime(
    handle: tokio::task::JoinHandle<Result<(), nebula_worker::WorkerRuntimeError>>,
    cancel: CancellationToken,
    signal: impl Future<Output = Result<(), std::io::Error>>,
    drain_budget: Duration,
) -> Result<(), WorkerRunError> {
    let _cancel_on_drop = cancel.clone().drop_guard();
    let mut handle = tokio_util::task::AbortOnDropHandle::new(handle);
    let signal_result = tokio::select! {
        signal = signal => signal,
        runtime_result = &mut handle => {
            cancel.cancel();
            runtime_result.map_err(WorkerRunError::RuntimeTask)??;
            return Err(WorkerRunError::RuntimeExited);
        },
    };
    cancel.cancel();
    if signal_result.is_err() {
        tracing::error!("shutdown signal listener failed; stopping the worker runtime");
    } else {
        tracing::info!("shutdown signal received; waiting for the worker runtime to exit");
    }
    match tokio::time::timeout(drain_budget, &mut handle).await {
        Ok(runtime_result) => {
            runtime_result.map_err(WorkerRunError::RuntimeTask)??;
        },
        Err(_elapsed) => {
            tracing::error!(
                budget_secs = drain_budget.as_secs(),
                "worker drain timed out; aborting and joining its runtime task"
            );
            handle.abort();
            // Abort is a request. Awaiting the handle observes task destruction
            // before returning ownership to the application caller.
            let _joined = handle.await;
            return Err(WorkerRunError::ShutdownTimedOut {
                budget_secs: drain_budget.as_secs(),
            });
        },
    }
    signal_result?;
    Ok(())
}

/// How long the worker waits for its supervised components to drain after a
/// shutdown signal before aborting and joining the runtime task, then exiting
/// non-zero. Async cancellation cannot preempt blocking or non-yielding code;
/// the process supervisor still owns its final termination deadline.
///
/// Longer than the server's HTTP drain budget because worker components finish
/// in-flight node turns rather than whole requests, and shorter than the
/// orchestrator's typical grace period so lease expiry — not SIGKILL — is the
/// recovery path for work that cannot finish.
const SHUTDOWN_DRAIN_BUDGET: Duration = Duration::from_secs(20);

/// Wait for SIGINT (Ctrl-C) or SIGTERM.
async fn wait_for_shutdown_signal() -> Result<(), std::io::Error> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = sigterm.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await?;
    }
    Ok(())
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    const TEST_KEY_BASE64: &str = "QkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkI=";

    #[tokio::test(start_paused = true)]
    async fn shutdown_timeout_releases_the_owned_runtime_before_returning() {
        let cancel = tokio_util::sync::CancellationToken::new();
        let (released, mut release_observed) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _owned = released;
            std::future::pending::<()>().await;
            Ok(())
        });
        let cleanup = handle.abort_handle();
        let result = super::supervise_runtime(
            handle,
            cancel.clone(),
            std::future::ready(Ok(())),
            std::time::Duration::from_secs(1),
        )
        .await;
        let released = matches!(
            release_observed.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        );
        cleanup.abort();
        assert!(matches!(
            result,
            Err(super::WorkerRunError::ShutdownTimedOut { .. })
        ));
        assert!(cancel.is_cancelled());
        assert!(
            released,
            "shutdown returned while its owned runtime was still alive"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn signal_failure_stops_the_owned_runtime_before_returning() {
        let cancel = tokio_util::sync::CancellationToken::new();
        let runtime_cancel = cancel.clone();
        let (released, mut release_observed) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _owned = released;
            runtime_cancel.cancelled().await;
            Ok(())
        });
        let cleanup = handle.abort_handle();
        let result = super::supervise_runtime(
            handle,
            cancel.clone(),
            std::future::ready(Err(std::io::Error::other("signal unavailable"))),
            std::time::Duration::from_secs(1),
        )
        .await;
        let released = matches!(
            release_observed.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        );
        cleanup.abort();
        assert!(matches!(result, Err(super::WorkerRunError::Signal(_))));
        assert!(
            cancel.is_cancelled(),
            "signal failure left the runtime uncancelled"
        );
        assert!(
            released,
            "signal failure returned while its owned runtime was still alive"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_joins_a_cooperative_runtime() {
        let cancel = tokio_util::sync::CancellationToken::new();
        let runtime_cancel = cancel.clone();
        let (released, mut release_observed) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _owned = released;
            runtime_cancel.cancelled().await;
            Ok(())
        });
        super::supervise_runtime(
            handle,
            cancel,
            std::future::ready(Ok(())),
            std::time::Duration::from_secs(1),
        )
        .await
        .expect("graceful shutdown");
        assert!(matches!(
            release_observed.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
    }

    #[tokio::test]
    async fn premature_runtime_exit_is_a_failure_and_cancels_its_siblings() {
        let cancel = tokio_util::sync::CancellationToken::new();
        let handle = tokio::spawn(async { Ok(()) });
        let result = super::supervise_runtime(
            handle,
            cancel.clone(),
            std::future::pending(),
            std::time::Duration::from_secs(1),
        )
        .await;
        assert!(matches!(result, Err(super::WorkerRunError::RuntimeExited)));
        assert!(cancel.is_cancelled());
    }

    #[tokio::test]
    async fn runtime_panic_is_a_failure_and_cancels_its_siblings() {
        let cancel = tokio_util::sync::CancellationToken::new();
        let handle = tokio::spawn(async { panic!("runtime panic fixture") });
        let result = super::supervise_runtime(
            handle,
            cancel.clone(),
            std::future::pending(),
            std::time::Duration::from_secs(1),
        )
        .await;
        assert!(
            matches!(result, Err(super::WorkerRunError::RuntimeTask(error)) if error.is_panic())
        );
        assert!(cancel.is_cancelled());
    }

    #[tokio::test]
    async fn dropping_supervisor_cancels_and_aborts_its_runtime() {
        let cancel = tokio_util::sync::CancellationToken::new();
        let (released, release_observed) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _owned = released;
            std::future::pending::<()>().await;
            Ok(())
        });
        let (polling, polled) = tokio::sync::oneshot::channel();
        let supervisor = tokio::spawn(super::supervise_runtime(
            handle,
            cancel.clone(),
            async {
                polling.send(()).expect("supervisor polled");
                std::future::pending().await
            },
            std::time::Duration::from_secs(1),
        ));
        polled.await.expect("supervisor owns the runtime");
        supervisor.abort();
        assert!(
            supervisor
                .await
                .expect_err("cancelled supervisor")
                .is_cancelled()
        );
        assert!(cancel.is_cancelled());
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), release_observed)
                .await
                .expect("runtime aborted")
                .is_err()
        );
    }

    // ── Fail-closed routing test ──────────────────────────────────────────────
    //
    // Runs under the DEFAULT (no-postgres) feature set — the same path CI uses.
    // Proves two routing invariants in one shot:
    //
    //   1. `database_url = Some(dsn)` routes to the Postgres arm (not SQLite).
    //   2. Without `--features postgres`, that arm returns
    //      `WorkerRunError::PostgresFeatureNotEnabled` — never falls back to
    //      SQLite silently.
    //
    // Red-able: if `build_stores` ignored `database_url` and fell through to the
    // SQLite arm, it would attempt to open
    // "nebula-worker-MUST-NOT-BE-OPENED.db" and return `Ok(...)` or
    // `Err(SqliteDatabase(_))` — not `PostgresFeatureNotEnabled` — causing the
    // `matches!` assertion to fail.

    /// DSN set on a no-postgres binary must fail closed, never silently open SQLite.
    #[cfg(not(feature = "postgres"))]
    #[tokio::test]
    async fn database_url_set_without_postgres_feature_is_fail_closed() {
        use super::{WorkerConfig, WorkerRunError, build_stores};

        let config = WorkerConfig {
            artifact_set_digest: nebula_core::ArtifactSetDigest::from_bytes([0x71; 32]),
            database_url: Some("postgres://localhost/nebula_test".to_owned()),
            // A file name that would be obviously wrong if SQLite opened it.
            db_path: "nebula-worker-MUST-NOT-BE-OPENED.db".to_owned(),
            db_max_connections: nebula_worker_bin::config::DEFAULT_DB_MAX_CONNECTIONS,
            control_polling: nebula_worker_bin::config::ControlPollingConfig::default(),
            resource_addresses: nebula_deployment::ResourceAddresses::default(),
            processor_id: [0u8; 16],
        };

        let result = build_stores(
            &config,
            &nebula_metrics::MetricsRegistry::new(),
            std::sync::Arc::new(nebula_storage::request_vault::KeyringRequestVault::ephemeral()),
        )
        .await;

        assert!(
            matches!(result, Err(WorkerRunError::PostgresFeatureNotEnabled)),
            "expected WorkerRunError::PostgresFeatureNotEnabled, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn sqlite_backend_bootstrap_wires_concrete_resource_runtime() {
        use super::{WorkerConfig, build_stores};

        let directory = tempfile::tempdir().expect("temporary SQLite directory must be created");
        let database_path = directory.path().join("worker.sqlite3");
        let config = WorkerConfig {
            artifact_set_digest: nebula_core::ArtifactSetDigest::from_bytes([0x72; 32]),
            database_url: None,
            db_path: database_path.to_string_lossy().into_owned(),
            db_max_connections: nebula_worker_bin::config::DEFAULT_DB_MAX_CONNECTIONS,
            control_polling: nebula_worker_bin::config::ControlPollingConfig::default(),
            resource_addresses: nebula_deployment::ResourceAddresses::default(),
            processor_id: [0x24; 16],
        };
        let metrics = nebula_metrics::MetricsRegistry::new();
        let (
            execution_stores,
            control_queue,
            turn_handoff,
            turn_recovery,
            catalog,
            installer,
            bundles,
            resource_fanout,
            deployment_database,
        ) = build_stores(
            &config,
            &metrics,
            std::sync::Arc::new(nebula_storage::request_vault::KeyringRequestVault::ephemeral()),
        )
        .await
        .expect("SQLite backend bootstrap must succeed");
        // The SQLite backend hands its own pool to the credential projection.
        #[cfg_attr(
            not(feature = "postgres"),
            expect(
                clippy::infallible_destructuring_match,
                reason = "without postgres the deployment database has only the SQLite variant"
            )
        )]
        let pool = match deployment_database {
            nebula_worker_bin::credential_projection::DeploymentDatabase::Sqlite(pool) => pool,
            #[cfg(feature = "postgres")]
            other => panic!("expected the SQLite deployment pool, got {other:?}"),
        };
        let (builder, _) = nebula_deployment::worker::build_core_flavor_runtime(
            execution_stores,
            turn_handoff,
            turn_recovery,
            config.processor_id,
            nebula_deployment::worker::CoreFlavorRevisionInputs {
                metrics,
                artifact_set_digest: config.artifact_set_digest,
                catalog,
                installer,
                bundles,
                credential_resolver: {
                    let store =
                        nebula_storage::credential::SqliteCredentialPersistence::connect_pool(pool)
                            .await
                            .expect("credential store on the deployment pool");
                    let key_provider: std::sync::Arc<dyn nebula_storage::credential::KeyProvider> =
                        std::sync::Arc::new(
                            nebula_storage::credential::EnvKeyProvider::from_base64(
                                TEST_KEY_BASE64,
                            )
                            .expect("valid fixed test key"),
                        );
                    let plugins = nebula_deployment::CoreRelease::new(config.artifact_set_digest)
                        .expect("the linked plugins are admitted")
                        .into_registry();
                    nebula_worker_bin::credential_projection::build_first_party_projection(
                        store,
                        std::sync::Arc::clone(plugins.credential_registry()),
                        key_provider,
                    )
                    .expect("credential projection runtime composes")
                },
            },
            resource_fanout,
        )
        .expect("SQLite resource runtime must compose with the worker");

        let runtime = builder
            .with_control_queue(control_queue)
            .build()
            .expect("SQLite worker must include the mandatory resource coordinator");
        drop(runtime);
    }
}
