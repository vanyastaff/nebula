//! First-party credential runtime composition.
//!
//! Concrete adapters, key policy, encryption, audit, and process lifecycle
//! belong to the deployment application. The credential types come from the
//! frozen plugin set the process admitted. `nebula-api` receives only its
//! object-safe command gateway and catalog read model.

use std::sync::Arc;

use nebula_api::ports::credential_schema::CredentialSchemaPort;
use nebula_credential::{
    CredentialObserver, CredentialRegistry, CredentialService, ErasedPendingStore,
    EventMetricObserver,
    runtime::{
        AcquisitionTransport, CredentialLifecycleRuntime, CredentialRefreshSchedulerConfig,
        CredentialRefreshSchedulerConfigError, ReclaimSweepHandle, RefreshCoordConfig,
        RefreshCoordMetrics, RefreshCoordinator, RefreshTransport, SentinelEscalationPolicy,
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
    #[error("credential catalog schema export failed")]
    Catalog(#[from] nebula_schema::JsonSchemaExportError),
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

#[cfg(test)]
pub(crate) async fn compose_memory_service(
    types: Arc<CredentialRegistry>,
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
    let runtime = compose_runtime(CredentialRuntimeParts {
        types,
        store,
        refresh_ports,
        pending,
        encryption: CredentialEncryptionConfig {
            key_provider,
            legacy_keys: Vec::new(),
        },
        callback_url: None,
        metrics: Arc::new(MetricsRegistry::new()),
    })?;
    let service = runtime.service();
    // Isolated tests do not exercise periodic maintenance. Production keeps
    // the complete runtime guard until `app::serve` exits.
    drop(runtime);
    Ok(service)
}

/// Compose the durable first-party runtime and its shared catalog projection
/// on the deployment database the execution backend selected.
///
/// `types` is the credential registry of the process's frozen plugin set, so a
/// type a plugin contributes can be acquired, refreshed, tested and revoked
/// here exactly like a built-in one. `callback_url` is where a login in the
/// browser comes back to.
pub(crate) async fn compose_first_party_runtime(
    database: &DeploymentDatabase,
    types: Arc<CredentialRegistry>,
    key_provider: Arc<dyn KeyProvider>,
    legacy_keys: Vec<(String, Arc<EncryptionKey>)>,
    callback_url: Option<String>,
    metrics: Arc<MetricsRegistry>,
) -> Result<CredentialRuntime, CredentialCompositionError> {
    let encryption = CredentialEncryptionConfig {
        key_provider,
        legacy_keys,
    };
    let pool = match database {
        DeploymentDatabase::Memory(pool) => pool,
        DeploymentDatabase::Sqlite(deployment) => deployment.pool(),
        #[cfg(feature = "postgres")]
        DeploymentDatabase::Postgres(pool) => {
            let store = PgCredentialPersistence::connect_pool(pool.clone())
                .await
                .map_err(CredentialCompositionError::Store)?;
            tracing::info!(
                backend = database.backend(),
                "credential store opened on the deployment database"
            );
            return compose_runtime(CredentialRuntimeParts {
                types,
                refresh_ports: refresh_runtime_ports(
                    store.refresh_schedule(),
                    store.refresh_claim_repo(),
                ),
                pending: postgres_pending_store(&store, &encryption),
                store,
                encryption,
                callback_url,
                metrics,
            });
        },
    };
    let store = SqliteCredentialPersistence::connect_pool(pool.clone())
        .await
        .map_err(CredentialCompositionError::Store)?;
    // Database locators can carry credentials or tenant-specific filesystem
    // paths. Record only the closed backend class.
    tracing::info!(
        backend = database.backend(),
        "credential store opened on the deployment database"
    );
    compose_runtime(CredentialRuntimeParts {
        callback_url,
        ..CredentialRuntimeParts::sqlite(types, store, encryption, metrics)
    })
}

/// What one credential runtime is composed from.
struct CredentialRuntimeParts<P> {
    types: Arc<CredentialRegistry>,
    store: P,
    refresh_ports: CredentialRefreshRuntimePorts,
    pending: ErasedPendingStore,
    encryption: CredentialEncryptionConfig,
    callback_url: Option<String>,
    metrics: Arc<MetricsRegistry>,
}

impl CredentialRuntimeParts<SqliteCredentialPersistence> {
    /// The refresh, reclaim and pending-flow stores `store`'s database also
    /// holds, beside `store` itself.
    fn sqlite(
        types: Arc<CredentialRegistry>,
        store: SqliteCredentialPersistence,
        encryption: CredentialEncryptionConfig,
        metrics: Arc<MetricsRegistry>,
    ) -> Self {
        Self {
            types,
            refresh_ports: refresh_runtime_ports(
                store.refresh_schedule(),
                store.refresh_claim_repo(),
            ),
            pending: sqlite_pending_store(&store, &encryption),
            store,
            encryption,
            callback_url: None,
            metrics,
        }
    }
}

fn compose_runtime<P>(
    parts: CredentialRuntimeParts<P>,
) -> Result<CredentialRuntime, CredentialCompositionError>
where
    P: CredentialPersistence + 'static,
{
    let oauth_transport = Arc::new(
        ReqwestOAuthTransport::new()
            .map_err(|error| CredentialCompositionError::RefreshTransport(error.to_string()))?,
    );
    compose_runtime_with(parts, oauth_transport, CredentialLifecyclePolicy::default())
}

/// Keys that seal stored credentials and pending flows.
struct CredentialEncryptionConfig {
    key_provider: Arc<dyn KeyProvider>,
    legacy_keys: Vec<(String, Arc<EncryptionKey>)>,
}

#[derive(Default)]
struct CredentialLifecyclePolicy {
    refresh: RefreshCoordConfig,
    scheduler: CredentialRefreshSchedulerConfig,
}

// Production always enters through `compose_runtime`, whose transport has the
// first-party egress policy. Tests supply that transport on a TLS/DNS fixture, or
// one that answers for the services, and their own timing.
fn compose_runtime_with<P, T>(
    parts: CredentialRuntimeParts<P>,
    oauth_transport: Arc<T>,
    policy: CredentialLifecyclePolicy,
) -> Result<CredentialRuntime, CredentialCompositionError>
where
    P: CredentialPersistence + 'static,
    T: RefreshTransport + AcquisitionTransport + 'static,
{
    let CredentialRuntimeParts {
        types,
        store: raw_store,
        refresh_ports:
            CredentialRefreshRuntimePorts {
                schedule: refresh_schedule,
                claims: claim_repo,
                reclaimer,
                adjudicator,
            },
        pending,
        encryption:
            CredentialEncryptionConfig {
                key_provider,
                legacy_keys,
            },
        callback_url,
        metrics: metrics_registry,
    } = parts;
    let CredentialLifecyclePolicy {
        refresh: refresh_config,
        scheduler: scheduler_config,
    } = policy;
    let catalog: Arc<dyn CredentialSchemaPort> =
        Arc::new(RegistryCredentialSchema::new(Arc::clone(&types))?);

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
    let mut service = CredentialService::from_secure_parts(
        store,
        refresh_coordinator,
        oauth_transport.clone(),
        pending,
        types,
        observer,
        oauth_transport,
    );
    if let Some(url) = callback_url {
        service = service.with_callback_url(url);
    }
    let lifecycle = CredentialLifecycleRuntime::compose(
        Arc::new(service),
        refresh_schedule,
        scheduler_config,
        reclaim_sweep,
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
    encryption: &CredentialEncryptionConfig,
) -> ErasedPendingStore {
    ErasedPendingStore::new(Arc::new(store.pending_state_store(
        Arc::clone(&encryption.key_provider),
        encryption.legacy_keys.clone(),
    )))
}

#[cfg(feature = "postgres")]
fn postgres_pending_store(
    store: &PgCredentialPersistence,
    encryption: &CredentialEncryptionConfig,
) -> ErasedPendingStore {
    ErasedPendingStore::new(Arc::new(store.pending_state_store(
        Arc::clone(&encryption.key_provider),
        encryption.legacy_keys.clone(),
    )))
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

/// Test fixture: the credential types of the linked plugin set, as the process
/// admits them.
#[cfg(test)]
pub(crate) fn linked_credential_types() -> Arc<CredentialRegistry> {
    let plugins =
        nebula_deployment::CoreRelease::new(nebula_core::ArtifactSetDigest::from_bytes([0; 32]))
            .expect("the linked plugins are admitted")
            .into_registry();
    Arc::clone(plugins.credential_registry())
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

    /// The types a tenant can store without installing anything. Their keys are
    /// in stored rows and workflow plans, so a key that leaves the set strands
    /// both.
    #[test]
    fn the_linked_plugins_contribute_their_credential_types() {
        let types = linked_credential_types();
        let keys: std::collections::BTreeSet<&str> = types.iter_keys().collect();

        assert_eq!(
            keys,
            std::collections::BTreeSet::from([
                "api_key",
                "basic_auth",
                "bearer_token",
                "github.oauth2",
                "google.oauth2",
                "microsoft.oauth2",
                "oauth2",
                "signing_key",
                "slack.oauth2",
            ])
        );
        let renews = nebula_credential::Capabilities::INTERACTIVE
            | nebula_credential::Capabilities::REFRESHABLE;
        let answers = renews | nebula_credential::Capabilities::TESTABLE;
        for (key, expected) in [
            ("oauth2", renews),
            ("google.oauth2", renews),
            ("microsoft.oauth2", renews),
            ("github.oauth2", answers),
            ("slack.oauth2", answers),
        ] {
            assert_eq!(types.capabilities_of(key), Some(expected), "{key}");
        }
    }

    #[tokio::test]
    async fn composed_runtime_retains_reclaim_sweep_until_shutdown() {
        let pool = nebula_storage::sqlite::open_memory_deployment()
            .await
            .expect("in-memory deployment database");
        let store = SqliteCredentialPersistence::connect_pool(pool)
            .await
            .expect("ready in-memory credential store");
        let mut runtime = compose_runtime(CredentialRuntimeParts::sqlite(
            linked_credential_types(),
            store,
            encryption(TEST_KEY_BASE64),
            Arc::new(MetricsRegistry::new()),
        ))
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
            token_url: "https://provider.example.test/token".to_owned(),
            scopes: Vec::new(),
            client_id: "client-id".to_owned(),
            client_secret: SecretString::new("client-secret"),
            auth_style: AuthStyle::Header,
            pkce_verifier: Some(SecretString::new("pkce-verifier")),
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
        let first_parts = CredentialRuntimeParts::sqlite(
            linked_credential_types(),
            first_store,
            encryption(&encoded_key(19)),
            Arc::new(MetricsRegistry::new()),
        );
        let first_pending = first_parts.pending.clone();
        let mut first_runtime =
            compose_runtime(first_parts).expect("first credential runtime composes");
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
        let second_parts = CredentialRuntimeParts::sqlite(
            linked_credential_types(),
            second_store,
            encryption(&encoded_key(19)),
            Arc::new(MetricsRegistry::new()),
        );
        let second_pending = second_parts.pending.clone();
        let mut second_runtime =
            compose_runtime(second_parts).expect("second credential runtime composes");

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

/// Test fixture: one current key and no legacy ones.
#[cfg(test)]
fn encryption(key: &str) -> CredentialEncryptionConfig {
    CredentialEncryptionConfig {
        key_provider: Arc::new(EnvKeyProvider::from_base64(key).expect("valid fixed test key")),
        legacy_keys: Vec::new(),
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
    let runtime = compose_runtime_with(
        CredentialRuntimeParts::sqlite(
            linked_credential_types(),
            store.clone(),
            encryption(DEVELOPMENT_KEY_BASE64),
            Arc::new(MetricsRegistry::new()),
        ),
        Arc::new(transport),
        CredentialLifecyclePolicy::default(),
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
#[path = "credential_account_tests.rs"]
mod account_tests;

#[cfg(test)]
#[path = "credential_plugin_type_tests.rs"]
mod plugin_type_tests;

#[cfg(test)]
#[path = "credential_refresh_restart_tests.rs"]
mod refresh_restart_tests;
