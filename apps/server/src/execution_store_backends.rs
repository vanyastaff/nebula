//! Backend-specific construction for the server execution authority.

use std::sync::Arc;

use nebula_api::ApiConfig;
use nebula_metrics::MetricsRegistry;
use nebula_storage_port::store::RequestVault;

#[cfg(feature = "runtime-repair-red")]
use crate::compose::ProfileBackendLifecycle;
use crate::compose::WorkerStoreProjection;
use crate::compose::{ExecutionStoreBundle, TransportInitError};
use crate::deployment_database::DeploymentDatabase;

pub(crate) async fn build_execution_stores(
    api_config: &ApiConfig,
    explicit_postgres_dsn: Option<&str>,
    metrics: &MetricsRegistry,
    request_vault: Arc<dyn RequestVault>,
) -> Result<ExecutionStoreBundle, TransportInitError> {
    let database = DeploymentDatabase::open(&api_config.execution, explicit_postgres_dsn).await?;
    Ok(match database {
        DeploymentDatabase::Memory(pool) => {
            build_memory_execution_stores(pool, metrics, request_vault)
        },
        DeploymentDatabase::Sqlite(deployment) => {
            build_sqlite_execution_stores(deployment, metrics, request_vault)
        },
        #[cfg(feature = "postgres")]
        DeploymentDatabase::Postgres(pool) => {
            build_postgres_execution_stores(pool, metrics, request_vault)
        },
    })
}

fn build_memory_execution_stores(
    deployment_database: sqlx::SqlitePool,
    metrics: &MetricsRegistry,
    request_vault: Arc<dyn RequestVault>,
) -> ExecutionStoreBundle {
    use nebula_storage::inmem::{
        InMemoryCheckpointStore, InMemoryIdempotencyGuard, InMemoryOperationLedger,
    };
    use nebula_storage::inmem::{
        InMemoryControlQueue, InMemoryExecutionStore, InMemoryJournalReader,
        InMemoryNodeResultStore, InMemoryResourceStore, InMemoryStartAcceptanceStore,
        InMemoryWorkflowStore, InMemoryWorkflowVersionStore,
    };

    let node_results = InMemoryNodeResultStore::new();
    let idempotency = InMemoryIdempotencyGuard::new();
    // The retention sweep deletes a finished execution's node rows and
    // idempotency marks with it, as the SQL backends' cascades do.
    let execution_store = InMemoryExecutionStore::new()
        .with_retention_companions(node_results.clone(), idempotency.clone());
    let control_queue = InMemoryControlQueue::new(&execution_store);
    let journal = InMemoryJournalReader::new(&execution_store);
    let start_acceptance = Arc::new(InMemoryStartAcceptanceStore::new(&execution_store));
    let resume_token_store = execution_store.resume_token_store();
    let question_store = execution_store.question_store();
    let resume_producer = execution_store.resume_producer();
    let workflow_versions = InMemoryWorkflowVersionStore::new();
    let workflow_store =
        InMemoryWorkflowStore::new_with_versions(&workflow_versions, &execution_store);
    // One row store: rows the API writes are the rows the worker activates.
    let resource_store = InMemoryResourceStore::new();
    // One status store: what the worker projection publishes, the API reads.
    let resource_status_store: Arc<dyn nebula_storage_port::store::ResourceStatusStore> =
        Arc::new(nebula_storage::inmem::InMemoryResourceStatusStore::new());
    let shared_control_queue: Arc<dyn nebula_storage_port::store::ControlQueue> =
        Arc::new(control_queue);
    let turn_handoff: Arc<dyn nebula_storage_port::store::ExecutionTurnHandoff> = Arc::new(
        nebula_storage::inmem::InMemoryTurnHandoff::new(&execution_store),
    );

    let worker_projection = {
        let projected_execution: Arc<dyn nebula_storage_port::store::ExecutionStore> =
            Arc::new(execution_store.clone());
        let projected_journal: Arc<dyn nebula_storage_port::store::ExecutionJournalReader> =
            Arc::new(journal.clone());
        let projected_node_results: Arc<dyn nebula_storage_port::store::NodeResultStore> =
            Arc::new(node_results.clone());
        let projected_resume_tokens: Arc<dyn nebula_storage_port::store::ResumeTokenStore> =
            Arc::new(resume_token_store.clone());
        let revision_catalog = Arc::new(nebula_storage::InMemoryPlanFlavorCatalog::new(
            &execution_store,
        ));
        WorkerStoreProjection {
            bundles: Arc::new(InMemoryStartAcceptanceStore::new(&execution_store)),
            metrics: metrics.clone(),
            revision_catalog: revision_catalog.clone(),
            revision_installer: revision_catalog,
            execution_stores: nebula_engine::ExecutionStores {
                execution: projected_execution,
                journal: projected_journal,
                node_results: projected_node_results,
                checkpoints: Arc::new(InMemoryCheckpointStore::new(&execution_store)),
                idempotency: Arc::new(idempotency),
                resume_tokens: projected_resume_tokens,
                questions: Arc::new(question_store.clone()),
                operation_ledger: Arc::new(InMemoryOperationLedger::new(&execution_store)),
                request_vault,
            },
            control_queue: Arc::clone(&shared_control_queue),
            turn_handoff: Arc::clone(&turn_handoff),
            turn_recovery: Arc::new(nebula_storage::inmem::InMemoryTurnHandoff::new(
                &execution_store,
            )),
            resource_fanout: nebula_deployment::worker::ResourceFanoutInputs::from_runtime(
                nebula_engine::WorkflowStores {
                    workflow: Arc::new(workflow_store.clone()),
                    versions: Arc::new(workflow_versions.clone()),
                },
                Arc::new(nebula_storage::inmem::InMemoryResourceRuntime::new()),
                Arc::new(resource_store.clone()),
                Arc::clone(&resource_status_store),
            ),
        }
    };

    tracing::info!(
        backend = "memory",
        "execution-stores: in-memory adapters wired"
    );
    let revision_catalog = Arc::new(execution_store.plan_flavor_catalog());
    ExecutionStoreBundle {
        tenant_directory: crate::tenant_directory::TenantDirectoryStores::sqlite(
            deployment_database.clone(),
        ),
        deployment_database: DeploymentDatabase::Memory(deployment_database),
        revision_catalog: revision_catalog.clone(),
        revision_installer: revision_catalog,
        workflow_store: Arc::new(workflow_store),
        workflow_version_store: Arc::new(workflow_versions),
        resource_store: Arc::new(resource_store),
        resource_status_store,
        execution_retention: Arc::new(execution_store.clone()),
        execution_store: Arc::new(execution_store),
        node_result_store: Arc::new(node_results),
        trigger_store: Arc::new(nebula_storage::inmem::InMemoryTriggerStore::new()),
        webhook_activation_store: Arc::new(
            nebula_storage::inmem::InMemoryWebhookActivationStore::new(),
        ),
        journal_reader: Arc::new(journal),
        control_queue: Arc::clone(&shared_control_queue),
        start_acceptance: start_acceptance.clone(),
        turn_handoff,
        start_reservation_maintenance: start_acceptance,
        resume_token_store: Arc::new(resume_token_store),
        question_store: Arc::new(question_store),
        resume_producer: Arc::new(resume_producer),
        worker_projection,
        #[cfg(feature = "runtime-repair-red")]
        backend_lifecycle: ProfileBackendLifecycle::Memory,
    }
}

fn build_sqlite_execution_stores(
    deployment: nebula_storage::sqlite::DeploymentPool,
    metrics: &MetricsRegistry,
    request_vault: Arc<dyn RequestVault>,
) -> ExecutionStoreBundle {
    use nebula_storage::sqlite::{
        SqliteControlQueue, SqliteExecutionStore, SqliteJournalReader, SqliteNodeResultStore,
        SqliteQuestionStore, SqliteResourceStore, SqliteResumeProducer, SqliteResumeTokenStore,
        SqliteStartAcceptanceStore, SqliteTurnHandoff, SqliteWorkflowStore,
        SqliteWorkflowVersionStore,
    };
    use nebula_storage::sqlite::{SqliteIdempotencyGuard, SqliteOperationLedger};
    let pool = deployment.pool().clone();
    // Reads outside a write transaction: the read-only pool of a WAL file, or
    // the writer itself. Only execution reads and the journal use it so far;
    // every other store reads through the writer.
    let reads = deployment.read_pool().clone();
    let node_results: Arc<dyn nebula_storage_port::store::NodeResultStore> =
        Arc::new(SqliteNodeResultStore::new(pool.clone()));
    let workflow_store: Arc<dyn nebula_storage_port::store::WorkflowStore> =
        Arc::new(SqliteWorkflowStore::new(pool.clone()));
    let workflow_version_store: Arc<dyn nebula_storage_port::store::WorkflowVersionStore> =
        Arc::new(SqliteWorkflowVersionStore::new(pool.clone()));
    let sqlite_execution_store =
        Arc::new(SqliteExecutionStore::new(pool.clone()).with_read_pool(reads.clone()));
    let execution_retention: Arc<dyn nebula_storage_port::store::ExecutionRetention> =
        sqlite_execution_store.clone();
    let execution_store: Arc<dyn nebula_storage_port::store::ExecutionStore> =
        sqlite_execution_store;
    let journal_reader: Arc<dyn nebula_storage_port::store::ExecutionJournalReader> =
        Arc::new(SqliteJournalReader::new(reads.clone()));
    let resume_token_store: Arc<dyn nebula_storage_port::store::ResumeTokenStore> =
        Arc::new(SqliteResumeTokenStore::new(pool.clone()));
    let question_store: Arc<dyn nebula_storage_port::store::QuestionStore> =
        Arc::new(SqliteQuestionStore::new(pool.clone()).with_read_pool(reads));
    let control_queue: Arc<dyn nebula_storage_port::store::ControlQueue> =
        Arc::new(SqliteControlQueue::new(pool.clone()));
    let turn_handoff: Arc<dyn nebula_storage_port::store::ExecutionTurnHandoff> =
        Arc::new(SqliteTurnHandoff::new(pool.clone()));

    let worker_projection = {
        let worker_metrics = metrics.clone();
        let revision_catalog = Arc::new(nebula_storage::sqlite::SqlitePlanFlavorCatalog::new(
            pool.clone(),
            &worker_metrics,
        ));
        WorkerStoreProjection {
            bundles: Arc::new(SqliteStartAcceptanceStore::new(pool.clone())),
            metrics: worker_metrics,
            revision_catalog: revision_catalog.clone(),
            revision_installer: revision_catalog,
            execution_stores: nebula_engine::ExecutionStores {
                execution: Arc::clone(&execution_store),
                journal: Arc::clone(&journal_reader),
                node_results: Arc::clone(&node_results),
                checkpoints: Arc::new(nebula_storage::sqlite::SqliteCheckpointStore::new(
                    pool.clone(),
                )),
                idempotency: Arc::new(SqliteIdempotencyGuard::new(pool.clone())),
                resume_tokens: Arc::clone(&resume_token_store),
                questions: Arc::clone(&question_store),
                operation_ledger: Arc::new(SqliteOperationLedger::new(pool.clone())),
                request_vault,
            },
            control_queue: Arc::clone(&control_queue),
            turn_handoff: Arc::clone(&turn_handoff),
            turn_recovery: Arc::new(SqliteTurnHandoff::new(pool.clone())),
            resource_fanout: nebula_deployment::worker::ResourceFanoutInputs::from_runtime(
                nebula_engine::WorkflowStores {
                    workflow: Arc::clone(&workflow_store),
                    versions: Arc::clone(&workflow_version_store),
                },
                Arc::new(nebula_storage::sqlite::SqliteResourceRuntime::new(
                    pool.clone(),
                )),
                Arc::new(SqliteResourceStore::new(pool.clone())),
                Arc::new(nebula_storage::sqlite::SqliteResourceStatusStore::new(
                    pool.clone(),
                )),
            ),
        }
    };
    #[cfg(feature = "runtime-repair-red")]
    let backend_lifecycle = ProfileBackendLifecycle::Sqlite(pool.clone());
    let revision_catalog = Arc::new(nebula_storage::sqlite::SqlitePlanFlavorCatalog::new(
        pool.clone(),
        metrics,
    ));
    let start_acceptance = Arc::new(SqliteStartAcceptanceStore::new(pool.clone()));

    ExecutionStoreBundle {
        tenant_directory: crate::tenant_directory::TenantDirectoryStores::sqlite(pool.clone()),
        deployment_database: DeploymentDatabase::Sqlite(deployment),
        revision_catalog: revision_catalog.clone(),
        revision_installer: revision_catalog,
        workflow_store,
        workflow_version_store,
        resource_store: Arc::new(SqliteResourceStore::new(pool.clone())),
        resource_status_store: Arc::new(nebula_storage::sqlite::SqliteResourceStatusStore::new(
            pool.clone(),
        )),
        execution_store,
        execution_retention,
        node_result_store: node_results,
        trigger_store: Arc::new(nebula_storage::sqlite::SqliteTriggerStore::new(
            pool.clone(),
        )),
        webhook_activation_store: Arc::new(
            nebula_storage::sqlite::SqliteWebhookActivationStore::new(pool.clone()),
        ),
        journal_reader,
        control_queue,
        start_acceptance: start_acceptance.clone(),
        turn_handoff,
        start_reservation_maintenance: start_acceptance,
        resume_token_store,
        question_store,
        resume_producer: Arc::new(SqliteResumeProducer::new(pool)),
        worker_projection,
        #[cfg(feature = "runtime-repair-red")]
        backend_lifecycle,
    }
}

#[cfg(feature = "postgres")]
fn build_postgres_execution_stores(
    pool: sqlx::PgPool,
    metrics: &MetricsRegistry,
    request_vault: Arc<dyn RequestVault>,
) -> ExecutionStoreBundle {
    use nebula_storage::postgres::{
        PgControlQueue, PgExecutionStore, PgJournalReader, PgNodeResultStore, PgQuestionStore,
        PgResourceStore, PgResumeProducer, PgResumeTokenStore, PgStartAcceptanceStore,
        PgTurnHandoff, PgWorkflowStore, PgWorkflowVersionStore,
    };
    use nebula_storage::postgres::{PgIdempotencyGuard, PgOperationLedger};
    let workflow_store: Arc<dyn nebula_storage_port::store::WorkflowStore> =
        Arc::new(PgWorkflowStore::new(pool.clone()));
    let workflow_version_store: Arc<dyn nebula_storage_port::store::WorkflowVersionStore> =
        Arc::new(PgWorkflowVersionStore::new(pool.clone()));
    let pg_execution_store = Arc::new(PgExecutionStore::new(pool.clone()));
    let execution_retention: Arc<dyn nebula_storage_port::store::ExecutionRetention> =
        pg_execution_store.clone();
    let execution_store: Arc<dyn nebula_storage_port::store::ExecutionStore> = pg_execution_store;
    let node_result_store: Arc<dyn nebula_storage_port::store::NodeResultStore> =
        Arc::new(PgNodeResultStore::new(pool.clone()));
    let journal_reader: Arc<dyn nebula_storage_port::store::ExecutionJournalReader> =
        Arc::new(PgJournalReader::new(pool.clone()));
    let resume_token_store: Arc<dyn nebula_storage_port::store::ResumeTokenStore> =
        Arc::new(PgResumeTokenStore::new(pool.clone()));
    let question_store: Arc<dyn nebula_storage_port::store::QuestionStore> =
        Arc::new(PgQuestionStore::new(pool.clone()));
    let control_queue: Arc<dyn nebula_storage_port::store::ControlQueue> =
        Arc::new(PgControlQueue::new(pool.clone()));
    let turn_handoff: Arc<dyn nebula_storage_port::store::ExecutionTurnHandoff> =
        Arc::new(PgTurnHandoff::new(pool.clone()));

    let worker_projection = {
        let worker_metrics = metrics.clone();
        let revision_catalog = Arc::new(nebula_storage::postgres::PgPlanFlavorCatalog::new(
            pool.clone(),
            &worker_metrics,
        ));
        WorkerStoreProjection {
            bundles: Arc::new(PgStartAcceptanceStore::new(pool.clone())),
            metrics: worker_metrics,
            revision_catalog: revision_catalog.clone(),
            revision_installer: revision_catalog,
            execution_stores: nebula_engine::ExecutionStores {
                execution: Arc::clone(&execution_store),
                journal: Arc::clone(&journal_reader),
                node_results: Arc::clone(&node_result_store),
                checkpoints: Arc::new(nebula_storage::postgres::PgCheckpointStore::new(
                    pool.clone(),
                )),
                idempotency: Arc::new(PgIdempotencyGuard::new(pool.clone())),
                resume_tokens: Arc::clone(&resume_token_store),
                questions: Arc::clone(&question_store),
                operation_ledger: Arc::new(PgOperationLedger::new(pool.clone())),
                request_vault,
            },
            control_queue: Arc::clone(&control_queue),
            turn_handoff: Arc::clone(&turn_handoff),
            turn_recovery: Arc::new(PgTurnHandoff::new(pool.clone())),
            resource_fanout: nebula_deployment::worker::ResourceFanoutInputs::from_runtime(
                nebula_engine::WorkflowStores {
                    workflow: Arc::clone(&workflow_store),
                    versions: Arc::clone(&workflow_version_store),
                },
                Arc::new(nebula_storage::postgres::PgResourceRuntime::new(
                    pool.clone(),
                )),
                Arc::new(PgResourceStore::new(pool.clone())),
                Arc::new(nebula_storage::postgres::PgResourceStatusStore::new(
                    pool.clone(),
                )),
            )
            // Resource rate limits hold across every worker on this backend.
            .with_shared_limits(Arc::new(nebula_storage::postgres::PgLimitStore::new(
                pool.clone(),
            ))),
        }
    };
    #[cfg(feature = "runtime-repair-red")]
    let backend_lifecycle = ProfileBackendLifecycle::Postgres(pool.clone());
    let revision_catalog = Arc::new(nebula_storage::postgres::PgPlanFlavorCatalog::new(
        pool.clone(),
        metrics,
    ));
    let start_acceptance = Arc::new(PgStartAcceptanceStore::new(pool.clone()));

    ExecutionStoreBundle {
        tenant_directory: crate::tenant_directory::TenantDirectoryStores::postgres(pool.clone()),
        deployment_database: DeploymentDatabase::Postgres(pool.clone()),
        revision_catalog: revision_catalog.clone(),
        revision_installer: revision_catalog,
        workflow_store,
        workflow_version_store,
        resource_store: Arc::new(PgResourceStore::new(pool.clone())),
        resource_status_store: Arc::new(nebula_storage::postgres::PgResourceStatusStore::new(
            pool.clone(),
        )),
        execution_store,
        execution_retention,
        node_result_store,
        trigger_store: Arc::new(nebula_storage::postgres::PgTriggerStore::new(pool.clone())),
        webhook_activation_store: Arc::new(
            nebula_storage::postgres::PgWebhookActivationStore::new(pool.clone()),
        ),
        journal_reader,
        control_queue,
        start_acceptance: start_acceptance.clone(),
        turn_handoff,
        start_reservation_maintenance: start_acceptance,
        resume_token_store,
        question_store,
        resume_producer: Arc::new(PgResumeProducer::new(pool)),
        worker_projection,
        #[cfg(feature = "runtime-repair-red")]
        backend_lifecycle,
    }
}
