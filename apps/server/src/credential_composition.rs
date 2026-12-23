//! First-party credential runtime composition.
//!
//! Concrete adapters, key policy, registry selection, encryption, audit, and
//! process lifecycle belong to the deployment application. `nebula-api`
//! receives only its object-safe command gateway and catalog read model.

use std::sync::Arc;

use nebula_api::ports::credential_schema::CredentialSchemaPort;
use nebula_credential::{
    ApiKeyCredential, BasicAuthCredential, BearerTokenCredential, Capabilities, CredentialObserver,
    CredentialRegistry, CredentialService, CredentialServiceError, DispatchError, DispatchOps,
    ErasedPendingStore, EventMetricObserver, OAuth2Credential, SigningKeyCredential, StateSource,
    register_interactive_ops, register_refreshable_ops, register_runtime_ops,
    runtime::{
        CredentialLifecycleRuntime, CredentialRefreshSchedulerConfig,
        CredentialRefreshSchedulerConfigError, LeaseLifecycleConfig, ReclaimSweepHandle,
        RefreshCoordConfig, RefreshCoordMetrics, RefreshCoordinator, SentinelEscalationPolicy,
    },
};
use nebula_crypto::EncryptionKey;
use nebula_metrics::MetricsRegistry;
#[cfg(feature = "postgres")]
use nebula_storage::credential::PgCredentialPersistence;
use nebula_storage::credential::{
    AuditEvent, AuditLayer, AuditSink, CredentialKeyring, CredentialKeyringError,
    CredentialStoreStartupError, EncryptionLayer, EnvKeyProvider, KeyProvider,
    SqliteCredentialPersistence,
};
use nebula_storage_port::{
    CredentialPersistence, CredentialPersistenceError, CredentialRefreshSchedule,
    store::{RefreshClaimAdjudicator, RefreshClaimReclaimer, RefreshClaimStore, ReplicaId},
};
use thiserror::Error;
use uuid::Uuid;

use crate::credential_adapters::{RegistryCredentialSchema, ReqwestOAuthTransport};
use crate::deployment_database::DeploymentDatabase;

const DEVELOPMENT_KEY_BASE64: &str = "QkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkI=";
const CREDENTIAL_EVENT_BUFFER: usize = 256;

/// Fully composed first-party credential runtime parts.
pub(crate) struct CredentialRuntime {
    lifecycle: CredentialLifecycleRuntime,
    pub(crate) catalog: Arc<dyn CredentialSchemaPort>,
    /// Privileged reconciliation seam, sharing this runtime's claim storage so
    /// the adjudicator clears the same poison row `try_claim` reads.
    pub(crate) adjudicator: Arc<dyn RefreshClaimAdjudicator>,
    /// The runtime's audit sink, so `AuditOperation::Reconcile` reaches the same
    /// sink as every other credential operation rather than a second one.
    pub(crate) audit_sink: Arc<dyn AuditSink>,
}

impl CredentialRuntime {
    pub(crate) fn service(&self) -> Arc<CredentialService> {
        self.lifecycle.service()
    }

    pub(crate) async fn shutdown(&mut self) {
        self.lifecycle.shutdown().await;
    }

    #[cfg(test)]
    fn reclaim_sweep_is_finished(&self) -> bool {
        self.lifecycle.reclaim_sweep_is_finished()
    }
}

/// Failure to compose the first-party credential runtime.
#[derive(Debug, Error)]
pub(crate) enum CredentialCompositionError {
    #[error("credential registry registration failed")]
    Registry(#[from] nebula_credential::RegisterError),
    #[error("credential catalog schema export failed")]
    Catalog(#[from] nebula_schema::JsonSchemaExportError),
    #[error("credential dispatch registration failed")]
    Dispatch(#[from] DispatchError),
    #[error("credential service composition failed")]
    Service(#[from] CredentialServiceError),
    #[error("credential key provider initialization failed: {0}")]
    KeyProvider(String),
    #[error(
        "NEBULA_CRED_DEV_KEY=1 is refused outside development (NEBULA_ENV={0:?}); \
         set NEBULA_CRED_MASTER_KEY"
    )]
    DevelopmentKeyOutsideDevelopment(String),
    #[error("credential legacy master-key configuration is invalid")]
    InvalidLegacyKeyring(#[source] CredentialKeyringError),
    #[error("credential store initialization failed")]
    Store(#[source] CredentialStoreStartupError),
    #[error("credential refresh transport initialization failed: {0}")]
    RefreshTransport(String),
    #[error("credential refresh coordinator initialization failed: {0}")]
    RefreshCoordinator(String),
    #[error("credential refresh scheduler configuration is invalid")]
    RefreshScheduler(#[from] CredentialRefreshSchedulerConfigError),
}

/// Whether `NEBULA_CRED_DEV_KEY=1` selects the fixed development key.
///
/// The key is public, so it is honoured only when `NEBULA_ENV` names a
/// development mode (`development`, `dev`, `local`) — the rule the API applies
/// to a missing JWT secret. Anywhere else, including an unset `NEBULA_ENV`,
/// the request is refused with the mode as `Err`, rather than silently storing
/// production secrets under a known key.
fn development_key_requested() -> Result<bool, String> {
    if std::env::var("NEBULA_CRED_DEV_KEY").as_deref() != Ok("1") {
        return Ok(false);
    }
    let mode = std::env::var("NEBULA_ENV").unwrap_or_default();
    if matches!(mode.as_str(), "development" | "dev" | "local") {
        Ok(true)
    } else {
        Err(mode)
    }
}

/// Resolve the process-wide credential/identity encryption keyring.
pub(crate) fn resolve_first_party_keyring() -> Result<CredentialKeyring, CredentialCompositionError>
{
    let span = tracing::info_span!("credential_keyring_resolution");
    let _guard = span.enter();
    let current: Arc<dyn KeyProvider> = if development_key_requested()
        .map_err(CredentialCompositionError::DevelopmentKeyOutsideDevelopment)?
    {
        tracing::warn!(
            "security: NEBULA_CRED_DEV_KEY=1 — using a fixed development key; \
             credential and Plane-A identity secrets are not securely encrypted"
        );
        Arc::new(
            EnvKeyProvider::from_base64(DEVELOPMENT_KEY_BASE64)
                .map_err(|error| CredentialCompositionError::KeyProvider(error.to_string()))?,
        )
    } else {
        Arc::new(
            EnvKeyProvider::from_env()
                .map_err(|error| CredentialCompositionError::KeyProvider(error.to_string()))?,
        )
    };
    CredentialKeyring::from_env(current).map_err(|error| {
        tracing::error!(
            reason = error.category(),
            "credential keyring configuration rejected"
        );
        CredentialCompositionError::InvalidLegacyKeyring(error)
    })
}

/// Compose the durable first-party runtime and its shared catalog projection
/// on the deployment database the execution backend selected.
pub(crate) async fn compose_first_party_runtime(
    database: &DeploymentDatabase,
    key_provider: Arc<dyn KeyProvider>,
    legacy_keys: Vec<(String, Arc<EncryptionKey>)>,
    metrics_registry: Arc<MetricsRegistry>,
) -> Result<CredentialRuntime, CredentialCompositionError> {
    compose_first_party_runtime_for_database(database, key_provider, legacy_keys, metrics_registry)
        .await
}

#[cfg(test)]
pub(crate) async fn compose_memory_service(
    key_provider: Arc<dyn KeyProvider>,
) -> Result<Arc<CredentialService>, CredentialCompositionError> {
    // The isolated database holds no tenants: the fixture store provisions
    // the workspace each create names, and pending flows stay in memory.
    let store = nebula_api::ports::credential_service_factory::TenantProvisionedStore::memory()
        .await
        .map_err(|_| CredentialCompositionError::Store(CredentialStoreStartupError::Unavailable))?;
    let refresh_ports = refresh_runtime_ports(
        store.inner().refresh_schedule(),
        store.inner().refresh_claim_repo(),
    );
    let pending = ErasedPendingStore::new(Arc::new(
        nebula_storage::credential::InMemoryPendingStore::new(),
    ));
    let runtime = compose_runtime(
        store,
        refresh_ports,
        pending,
        key_provider,
        Vec::new(),
        Arc::new(MetricsRegistry::new()),
    )?;
    let service = runtime.service();
    // Isolated tests do not exercise periodic maintenance. Production keeps
    // the complete runtime guard until `app::serve` exits.
    drop(runtime);
    Ok(service)
}

async fn compose_first_party_runtime_for_database(
    database: &DeploymentDatabase,
    key_provider: Arc<dyn KeyProvider>,
    legacy_keys: Vec<(String, Arc<EncryptionKey>)>,
    metrics_registry: Arc<MetricsRegistry>,
) -> Result<CredentialRuntime, CredentialCompositionError> {
    let pool = match database {
        DeploymentDatabase::Memory(pool) => pool,
        DeploymentDatabase::Sqlite(deployment) => deployment.pool(),
        #[cfg(feature = "postgres")]
        DeploymentDatabase::Postgres(pool) => {
            return compose_postgres_runtime(pool, key_provider, legacy_keys, metrics_registry)
                .await;
        },
    };
    let store = SqliteCredentialPersistence::connect_pool(pool.clone())
        .await
        .map_err(CredentialCompositionError::Store)?;
    let refresh_ports = refresh_runtime_ports(store.refresh_schedule(), store.refresh_claim_repo());
    let pending = sqlite_pending_store(&store, Arc::clone(&key_provider), legacy_keys.clone());
    // Database locators can carry credentials or tenant-specific filesystem
    // paths. Record only the closed backend class.
    tracing::info!(
        backend = database.backend(),
        "credential store opened on the deployment database"
    );
    compose_runtime(
        store,
        refresh_ports,
        pending,
        key_provider,
        legacy_keys,
        metrics_registry,
    )
}

#[cfg(feature = "postgres")]
async fn compose_postgres_runtime(
    pool: &sqlx::PgPool,
    key_provider: Arc<dyn KeyProvider>,
    legacy_keys: Vec<(String, Arc<EncryptionKey>)>,
    metrics_registry: Arc<MetricsRegistry>,
) -> Result<CredentialRuntime, CredentialCompositionError> {
    let store = PgCredentialPersistence::connect_pool(pool.clone())
        .await
        .map_err(CredentialCompositionError::Store)?;
    let refresh_ports = refresh_runtime_ports(store.refresh_schedule(), store.refresh_claim_repo());
    let pending = postgres_pending_store(&store, Arc::clone(&key_provider), legacy_keys.clone());
    tracing::info!(
        backend = "postgres",
        "credential store opened on the deployment database"
    );
    compose_runtime(
        store,
        refresh_ports,
        pending,
        key_provider,
        legacy_keys,
        metrics_registry,
    )
}

fn compose_runtime<P>(
    raw_store: P,
    refresh_ports: CredentialRefreshRuntimePorts,
    pending: ErasedPendingStore,
    key_provider: Arc<dyn KeyProvider>,
    legacy_keys: Vec<(String, Arc<EncryptionKey>)>,
    metrics_registry: Arc<MetricsRegistry>,
) -> Result<CredentialRuntime, CredentialCompositionError>
where
    P: CredentialPersistence + 'static,
{
    let oauth_transport = Arc::new(
        ReqwestOAuthTransport::new()
            .map_err(|error| CredentialCompositionError::RefreshTransport(error.to_string()))?,
    );
    compose_runtime_with_transport(
        raw_store,
        refresh_ports,
        pending,
        key_provider,
        legacy_keys,
        metrics_registry,
        oauth_transport,
    )
}

// The concrete transport retains first-party egress policy. Tests supply its
// existing TLS/DNS fixture constructor; production always enters above.
fn compose_runtime_with_transport<P>(
    raw_store: P,
    refresh_ports: CredentialRefreshRuntimePorts,
    pending: ErasedPendingStore,
    key_provider: Arc<dyn KeyProvider>,
    legacy_keys: Vec<(String, Arc<EncryptionKey>)>,
    metrics_registry: Arc<MetricsRegistry>,
    oauth_transport: Arc<ReqwestOAuthTransport>,
) -> Result<CredentialRuntime, CredentialCompositionError>
where
    P: CredentialPersistence + 'static,
{
    compose_runtime_with_policy_and_transport(
        raw_store,
        refresh_ports,
        pending,
        CredentialEncryptionConfig {
            key_provider,
            legacy_keys,
        },
        metrics_registry,
        oauth_transport,
        CredentialLifecyclePolicy::default(),
    )
}

struct CredentialEncryptionConfig {
    key_provider: Arc<dyn KeyProvider>,
    legacy_keys: Vec<(String, Arc<EncryptionKey>)>,
}

#[derive(Default)]
struct CredentialLifecyclePolicy {
    refresh: RefreshCoordConfig,
    scheduler: CredentialRefreshSchedulerConfig,
}

#[cfg(test)]
fn compose_runtime_with_test_policy<P>(
    raw_store: P,
    refresh_ports: CredentialRefreshRuntimePorts,
    pending: ErasedPendingStore,
    key_provider: Arc<dyn KeyProvider>,
    metrics_registry: Arc<MetricsRegistry>,
    oauth_transport: Arc<ReqwestOAuthTransport>,
    policy: CredentialLifecyclePolicy,
) -> Result<CredentialRuntime, CredentialCompositionError>
where
    P: CredentialPersistence + 'static,
{
    compose_runtime_with_policy_and_transport(
        raw_store,
        refresh_ports,
        pending,
        CredentialEncryptionConfig {
            key_provider,
            legacy_keys: Vec::new(),
        },
        metrics_registry,
        oauth_transport,
        policy,
    )
}

fn compose_runtime_with_policy_and_transport<P>(
    raw_store: P,
    refresh_ports: CredentialRefreshRuntimePorts,
    pending: ErasedPendingStore,
    encryption: CredentialEncryptionConfig,
    metrics_registry: Arc<MetricsRegistry>,
    oauth_transport: Arc<ReqwestOAuthTransport>,
    policy: CredentialLifecyclePolicy,
) -> Result<CredentialRuntime, CredentialCompositionError>
where
    P: CredentialPersistence + 'static,
{
    let CredentialEncryptionConfig {
        key_provider,
        legacy_keys,
    } = encryption;
    let CredentialLifecyclePolicy {
        refresh: refresh_config,
        scheduler: scheduler_config,
    } = policy;
    let CredentialRefreshRuntimePorts {
        schedule: refresh_schedule,
        claims: claim_repo,
        reclaimer,
        adjudicator,
    } = refresh_ports;
    let registry = Arc::new(first_party_registry()?);
    let catalog: Arc<dyn CredentialSchemaPort> =
        Arc::new(RegistryCredentialSchema::new(Arc::clone(&registry))?);
    let ops = Arc::new(first_party_ops()?);
    validate_capability_dispatch(&registry, &ops)?;

    tracing::warn!(
        "credential audit sink is trace-only; durable audit persistence is scheduled for K3"
    );
    let encrypted: Arc<dyn CredentialPersistence> = Arc::new(EncryptionLayer::with_legacy_keys(
        raw_store,
        key_provider,
        legacy_keys,
    ));
    let audit_sink: Arc<dyn AuditSink> = Arc::new(TracingAuditSink);
    let store: Arc<dyn CredentialPersistence> =
        Arc::new(AuditLayer::new(encrypted, Arc::clone(&audit_sink)));
    let refresh_metrics = RefreshCoordMetrics::with_registry(&metrics_registry)
        .map_err(|error| CredentialCompositionError::RefreshCoordinator(error.to_string()))?;
    let refresh_coordinator = Arc::new(
        RefreshCoordinator::new_with(
            Arc::clone(&claim_repo),
            server_replica_id(),
            refresh_config.clone(),
        )
        .map_err(|error| CredentialCompositionError::RefreshCoordinator(error.to_string()))?
        .with_metrics(refresh_metrics)
        .with_audit_sink(Arc::clone(&audit_sink)),
    );
    let observer: Arc<dyn CredentialObserver> =
        Arc::new(EventMetricObserver::new(CREDENTIAL_EVENT_BUFFER));
    let credential_events = observer.event_bus();
    let escalation_policy = SentinelEscalationPolicy::new(
        refresh_config.sentinel_threshold,
        refresh_config.sentinel_window,
    )
    .map_err(|error| CredentialCompositionError::RefreshCoordinator(error.to_string()))?;
    let reclaim_sweep = ReclaimSweepHandle::spawn(
        Arc::clone(&refresh_coordinator),
        reclaimer,
        escalation_policy,
        Some(credential_events),
    );
    let lifecycle = CredentialLifecycleRuntime::compose_with_refresh_schedule(
        refresh_schedule,
        scheduler_config,
        reclaim_sweep,
        LeaseLifecycleConfig::default(),
        observer.lease_bus(),
        observer.metrics(),
        |lease| {
            Arc::new(CredentialService::from_secure_parts(
                store,
                refresh_coordinator,
                oauth_transport.clone(),
                lease,
                pending,
                registry,
                ops,
                observer,
                oauth_transport,
                StateSource::LocalEncrypted,
            ))
        },
    )?;

    Ok(CredentialRuntime {
        lifecycle,
        catalog,
        adjudicator,
        audit_sink,
    })
}

fn sqlite_pending_store(
    store: &SqliteCredentialPersistence,
    key_provider: Arc<dyn KeyProvider>,
    legacy_keys: Vec<(String, Arc<EncryptionKey>)>,
) -> ErasedPendingStore {
    ErasedPendingStore::new(Arc::new(
        store.pending_state_store(key_provider, legacy_keys),
    ))
}

#[cfg(feature = "postgres")]
fn postgres_pending_store(
    store: &PgCredentialPersistence,
    key_provider: Arc<dyn KeyProvider>,
    legacy_keys: Vec<(String, Arc<EncryptionKey>)>,
) -> ErasedPendingStore {
    ErasedPendingStore::new(Arc::new(
        store.pending_state_store(key_provider, legacy_keys),
    ))
}

/// Group due-scan, request, reclaim, and adjudication capabilities for one
/// durable credential backend.
///
/// `refresh_claim_repo()` clones a pool handle, so two calls are two handles
/// onto one store rather than two stores. All three trait objects below are
/// unsizing coercions of one `Arc`, which guarantees reclaim and adjudication
/// operate on the very row `try_claim` reads. Every backend supplies its own repo
/// here from the deployment pool: sqlite and postgres from the execution
/// backend's pool, and the `memory` execution backend from its process-local
/// SQLite **in-memory database** (`SqliteRefreshClaimRepo`). The test-only
/// `compose_memory_service` uses an isolated in-memory deployment database.
/// `InMemoryRefreshClaimRepo` exists, but this path does not build it.
struct CredentialRefreshRuntimePorts {
    schedule: Arc<dyn CredentialRefreshSchedule>,
    claims: Arc<dyn RefreshClaimStore>,
    reclaimer: Arc<dyn RefreshClaimReclaimer>,
    adjudicator: Arc<dyn RefreshClaimAdjudicator>,
}

fn refresh_runtime_ports<S, R>(schedule: S, repo: R) -> CredentialRefreshRuntimePorts
where
    S: CredentialRefreshSchedule,
    R: RefreshClaimStore + RefreshClaimReclaimer + RefreshClaimAdjudicator + 'static,
{
    let repo = Arc::new(repo);
    CredentialRefreshRuntimePorts {
        schedule: Arc::new(schedule),
        claims: Arc::clone(&repo) as Arc<dyn RefreshClaimStore>,
        reclaimer: Arc::clone(&repo) as Arc<dyn RefreshClaimReclaimer>,
        adjudicator: repo as Arc<dyn RefreshClaimAdjudicator>,
    }
}

fn server_replica_id() -> ReplicaId {
    ReplicaId::new(format!("nebula-server:{}", Uuid::new_v4()))
}

fn first_party_registry() -> Result<CredentialRegistry, nebula_credential::RegisterError> {
    let mut registry = CredentialRegistry::new();
    registry.register(ApiKeyCredential, "nebula-credential")?;
    registry.register(BasicAuthCredential, "nebula-credential")?;
    registry.register(BearerTokenCredential, "nebula-credential")?;
    registry.register(OAuth2Credential, "nebula-credential")?;
    registry.register(SigningKeyCredential, "nebula-credential")?;
    Ok(registry)
}

fn first_party_ops() -> Result<DispatchOps<ErasedPendingStore>, DispatchError> {
    let mut ops = DispatchOps::new();
    register_runtime_ops::<ApiKeyCredential, ErasedPendingStore>(&mut ops)?;
    register_runtime_ops::<BasicAuthCredential, ErasedPendingStore>(&mut ops)?;
    register_runtime_ops::<BearerTokenCredential, ErasedPendingStore>(&mut ops)?;
    register_runtime_ops::<OAuth2Credential, ErasedPendingStore>(&mut ops)?;
    register_interactive_ops::<OAuth2Credential, ErasedPendingStore>(&mut ops)?;
    register_refreshable_ops::<OAuth2Credential, ErasedPendingStore>(&mut ops)?;
    register_runtime_ops::<SigningKeyCredential, ErasedPendingStore>(&mut ops)?;
    Ok(ops)
}

fn validate_capability_dispatch(
    registry: &CredentialRegistry,
    ops: &DispatchOps<ErasedPendingStore>,
) -> Result<(), CredentialServiceError> {
    let modeled = Capabilities::REFRESHABLE
        | Capabilities::TESTABLE
        | Capabilities::REVOCABLE
        | Capabilities::INTERACTIVE;
    for key in registry.iter_keys() {
        let advertised = registry
            .capabilities_of(key)
            .unwrap_or_default()
            .intersection(modeled);
        let missing = advertised.difference(ops.capabilities_of(key));
        if !missing.is_empty() {
            return Err(CredentialServiceError::CapabilityWithoutOps {
                capability: first_missing_capability(missing).to_owned(),
                key: key.to_owned(),
            });
        }
    }
    Ok(())
}

fn first_missing_capability(missing: Capabilities) -> &'static str {
    if missing.contains(Capabilities::REFRESHABLE) {
        "refresh"
    } else if missing.contains(Capabilities::TESTABLE) {
        "test"
    } else if missing.contains(Capabilities::REVOCABLE) {
        "revoke"
    } else if missing.contains(Capabilities::INTERACTIVE) {
        "interactive"
    } else {
        "unknown"
    }
}

struct TracingAuditSink;

impl AuditSink for TracingAuditSink {
    fn record(&self, event: &AuditEvent) -> Result<(), CredentialPersistenceError> {
        tracing::info!(
            target: "nebula.credential.audit",
            credential_id = %event.credential_id,
            operation = ?event.operation,
            result = ?event.result,
            "credential audit event"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use nebula_credential::{
        AuthStyle, OAuth2Pending, PendingState, PendingStateStore, PendingStoreError, SecretString,
        credentials::OAuth2Config,
    };

    const TEST_KEY_BASE64: &str = "QkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkI=";

    fn encoded_key(byte: u8) -> String {
        base64::engine::general_purpose::STANDARD.encode([byte; 32])
    }

    fn test_provider(byte: u8) -> Arc<dyn KeyProvider> {
        Arc::new(EnvKeyProvider::from_base64(&encoded_key(byte)).expect("valid fixed test key"))
    }

    #[test]
    fn keyring_accepts_bounded_distinct_decrypt_only_keys() {
        let configured = format!("{},{}", encoded_key(2), encoded_key(3));
        let keyring =
            CredentialKeyring::from_config(test_provider(1), Some(configured.as_str()), None)
                .expect("distinct legacy keys compose");

        assert_eq!(keyring.identity_legacy().len(), 2);
        let current_id = keyring
            .current()
            .current()
            .expect("current key")
            .key_id()
            .to_owned();
        assert!(
            keyring
                .identity_legacy()
                .iter()
                .all(|(key_id, _)| key_id != &current_id)
        );
    }

    #[test]
    fn keyring_rejects_duplicate_current_and_malformed_entries_without_echoing_secrets() {
        let duplicate = encoded_key(2);
        let cases = [
            format!("{duplicate},{duplicate}"),
            encoded_key(1),
            format!("{},,{}", encoded_key(2), encoded_key(3)),
            "not-base64-secret".to_owned(),
        ];

        for configured in cases {
            let error = match CredentialKeyring::from_config(
                test_provider(1),
                Some(configured.as_str()),
                None,
            ) {
                Err(error) => error,
                Ok(_) => panic!("unsafe keyring configuration must fail closed"),
            };
            let diagnostic = format!("{error:?}: {error}");
            assert!(!diagnostic.contains(&configured));
        }
    }

    #[test]
    fn keyring_rejects_more_than_eight_legacy_keys() {
        let configured = (2..=10).map(encoded_key).collect::<Vec<_>>().join(",");

        assert!(matches!(
            CredentialKeyring::from_config(test_provider(1), Some(configured.as_str()), None,),
            Err(CredentialKeyringError::TooManyLegacyKeys)
        ));
    }

    #[test]
    fn empty_id_alias_is_credential_only() {
        let empty_id_key = encoded_key(1);
        let keyring =
            CredentialKeyring::from_config(test_provider(1), None, Some(empty_id_key.as_str()))
                .expect("explicit empty-id alias composes");

        assert!(keyring.identity_legacy().is_empty());
        assert_eq!(keyring.credential_legacy().len(), 1);
        assert!(keyring.credential_legacy()[0].0.is_empty());
    }

    #[test]
    fn process_replica_ids_are_unique_and_diagnostic() {
        let first = server_replica_id();
        let second = server_replica_id();

        assert_ne!(first, second);
        assert!(first.as_str().starts_with("nebula-server:"));
        assert!(second.as_str().starts_with("nebula-server:"));
    }

    /// A plan may name any credential type the linked plugins contribute, so
    /// this process has to know every one of them.
    #[test]
    fn the_plugin_set_contributes_exactly_the_registered_credential_types() {
        let registry = first_party_registry().expect("first-party registry composes");
        let release = nebula_deployment::CoreRelease::new(
            nebula_core::ArtifactSetDigest::from_bytes([0; 32]),
        )
        .expect("the linked plugins are admitted")
        .into_registry();
        let contributed: std::collections::BTreeSet<String> = release
            .all_credentials()
            .map(|(_, credential)| credential.key().to_string())
            .collect();
        assert_eq!(
            contributed,
            registry.iter_keys().map(str::to_owned).collect()
        );
    }

    #[test]
    fn first_party_composition_admits_universal_oauth2_capabilities() {
        let registry = first_party_registry().expect("first-party registry composes");
        let ops = first_party_ops().expect("first-party dispatch composes");

        assert_eq!(
            registry.capabilities_of("oauth2"),
            Some(Capabilities::INTERACTIVE | Capabilities::REFRESHABLE)
        );
        assert_eq!(
            ops.capabilities_of("oauth2"),
            Capabilities::INTERACTIVE | Capabilities::REFRESHABLE
        );
        validate_capability_dispatch(&registry, &ops)
            .expect("every advertised OAuth2 capability has runtime dispatch");
    }

    #[tokio::test]
    async fn composed_runtime_retains_reclaim_sweep_until_shutdown() {
        let pool = nebula_storage::sqlite::open_memory_deployment()
            .await
            .expect("in-memory deployment database");
        let store = SqliteCredentialPersistence::connect_pool(pool)
            .await
            .expect("ready in-memory credential store");
        let refresh_ports =
            refresh_runtime_ports(store.refresh_schedule(), store.refresh_claim_repo());
        let key_provider: Arc<dyn KeyProvider> =
            Arc::new(EnvKeyProvider::from_base64(TEST_KEY_BASE64).expect("valid fixed test key"));
        let pending = sqlite_pending_store(&store, Arc::clone(&key_provider), Vec::new());
        let mut runtime = compose_runtime(
            store,
            refresh_ports,
            pending,
            key_provider,
            Vec::new(),
            Arc::new(MetricsRegistry::new()),
        )
        .expect("credential runtime composes");

        assert!(
            !runtime.reclaim_sweep_is_finished(),
            "composition must retain a live periodic poison-accounting owner"
        );
        runtime.shutdown().await;
        for _ in 0..8 {
            if runtime.reclaim_sweep_is_finished() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            runtime.reclaim_sweep_is_finished(),
            "shutdown must abort the retained reclaim task"
        );
    }

    fn oauth_pending(state: &str) -> OAuth2Pending {
        OAuth2Pending {
            config: OAuth2Config::authorization_code("https://app.example.test/oauth/callback")
                .auth_url("https://provider.example.test/authorize")
                .token_url("https://provider.example.test/token")
                .build(),
            client_id: "client-id".to_owned(),
            client_secret: SecretString::new("client-secret"),
            auth_style: AuthStyle::Header,
            pkce_verifier: SecretString::new("pkce-verifier"),
            state: state.to_owned(),
            redirect_uri: "https://app.example.test/oauth/callback".to_owned(),
        }
    }

    #[tokio::test]
    async fn sqlite_composition_preserves_oauth_pending_state_across_restart() {
        // Pending state is filed under the workspace its owner key names:
        // the canonical key of `ws-restart` in `org-restart`.
        const OWNER: &str = "11\u{1e}org-restart\u{1e}ws-restart";
        const SESSION: &str = "session-restart";
        assert_eq!(
            nebula_storage_port::Scope::new("ws-restart", "org-restart").credential_owner_id(),
            OWNER
        );
        let directory = tempfile::tempdir().expect("temporary credential database directory");
        let database_path = directory.path().join("credentials.db");
        let database_url = database_path
            .to_str()
            .expect("temporary path is valid UTF-8");

        let first_store = SqliteCredentialPersistence::connect(database_url)
            .await
            .expect("first admitted credential store");
        provision_file_owner(
            database_url,
            &nebula_storage_port::CredentialOwner::from_scope(&nebula_storage_port::Scope::new(
                "ws-restart",
                "org-restart",
            )),
        )
        .await;
        let first_key = test_provider(19);
        let first_pending = sqlite_pending_store(&first_store, Arc::clone(&first_key), Vec::new());
        let first_refresh_ports = refresh_runtime_ports(
            first_store.refresh_schedule(),
            first_store.refresh_claim_repo(),
        );
        let mut first_runtime = compose_runtime(
            first_store,
            first_refresh_ports,
            first_pending.clone(),
            first_key,
            Vec::new(),
            Arc::new(MetricsRegistry::new()),
        )
        .expect("first credential runtime composes");
        let token = first_pending
            .put(
                OAuth2Pending::KIND,
                OWNER,
                SESSION,
                oauth_pending("restart-state"),
            )
            .await
            .expect("OAuth pending state is stored");

        first_runtime.shutdown().await;
        drop(first_runtime);
        drop(first_pending);

        let second_store = SqliteCredentialPersistence::connect(database_url)
            .await
            .expect("credential store reopens after restart");
        let second_key = test_provider(19);
        let second_pending =
            sqlite_pending_store(&second_store, Arc::clone(&second_key), Vec::new());
        let second_refresh_ports = refresh_runtime_ports(
            second_store.refresh_schedule(),
            second_store.refresh_claim_repo(),
        );
        let mut second_runtime = compose_runtime(
            second_store,
            second_refresh_ports,
            second_pending.clone(),
            second_key,
            Vec::new(),
            Arc::new(MetricsRegistry::new()),
        )
        .expect("second credential runtime composes");

        let wrong_binding = second_pending
            .consume::<OAuth2Pending>(OAuth2Pending::KIND, &token, OWNER, "wrong-session")
            .await
            .expect_err("wrong session binding must fail closed");
        assert!(matches!(
            wrong_binding,
            PendingStoreError::ValidationFailed { .. }
        ));

        let consumed = second_pending
            .consume::<OAuth2Pending>(OAuth2Pending::KIND, &token, OWNER, SESSION)
            .await
            .expect("matching OAuth pending state survives restart");
        assert_eq!(consumed.state, "restart-state");

        second_runtime.shutdown().await;
    }
}

/// Test fixture: provision the tenant `owner` names on the deployment `pool`.
#[cfg(test)]
pub(crate) async fn provision_owner_on_pool(
    pool: &sqlx::SqlitePool,
    owner: &nebula_storage_port::CredentialOwner,
) {
    nebula_api::ports::credential_service_factory::provision_owner(
        &nebula_storage::sqlite::SqliteTenantProvisioningStore::new(pool.clone()),
        owner,
    )
    .await
    .expect("provision the owner's workspace");
}

/// Test fixture: the production runtime on the deployment `pool`, reaching
/// providers through `transport`, and the encrypted store that can seed rows
/// this runtime reads.
#[cfg(test)]
pub(crate) async fn compose_runtime_on_pool(
    pool: &sqlx::SqlitePool,
    transport: ReqwestOAuthTransport,
) -> (CredentialRuntime, Arc<dyn CredentialPersistence>) {
    let store = SqliteCredentialPersistence::connect_pool(pool.clone())
        .await
        .expect("credential store on the deployment database");
    let key: Arc<dyn KeyProvider> =
        Arc::new(EnvKeyProvider::from_base64(DEVELOPMENT_KEY_BASE64).expect("fixed fixture key"));
    let runtime = compose_runtime_with_transport(
        store.clone(),
        refresh_runtime_ports(store.refresh_schedule(), store.refresh_claim_repo()),
        sqlite_pending_store(&store, Arc::clone(&key), Vec::new()),
        Arc::clone(&key),
        Vec::new(),
        Arc::new(MetricsRegistry::new()),
        Arc::new(transport),
    )
    .expect("first-party runtime composes");
    (runtime, Arc::new(EncryptionLayer::new(store, key)))
}

/// Test fixture: provision the tenant `owner` names in the admitted SQLite
/// deployment database at `path`, through a tenancy pool onto that file.
#[cfg(test)]
pub(crate) async fn provision_file_owner(path: &str, owner: &nebula_storage_port::CredentialOwner) {
    let options = <sqlx::sqlite::SqliteConnectOptions as std::str::FromStr>::from_str(path)
        .expect("SQLite database path")
        .busy_timeout(std::time::Duration::from_secs(5));
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("a tenancy pool on the deployment database");
    provision_owner_on_pool(&pool, owner).await;
    pool.close().await;
}

#[cfg(test)]
#[path = "credential_acquisition_restart_tests.rs"]
mod acquisition_restart_tests;

#[cfg(test)]
#[path = "credential_refresh_restart_tests.rs"]
mod refresh_restart_tests;
