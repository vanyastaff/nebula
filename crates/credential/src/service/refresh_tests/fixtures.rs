//! The service under test, its scripted collaborators, and stored-row builders.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use nebula_core::accessor::MetricsEmitter;
use nebula_error::{Classify, ErrorCategory};
use nebula_eventbus::EventBus;
use nebula_storage_port::store::{
    ClaimAttempt, ClaimToken, CredentialOperationIntent, CredentialOperationKind, HeartbeatError,
    RefreshClaim, RefreshClaimError, RefreshClaimStore, ReplicaId,
};
use nebula_storage_port::{
    CredentialMaterialEpoch, CredentialOwner, CredentialPersistence, CredentialSelector,
    CredentialVersion, SecretBytes, StoredCredential, StoredLiveCredential,
};
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::{CancellationToken, DropGuard};
use zeroize::Zeroizing;

use super::credentials::{RevocableCredential, TestState};
use super::store::ScriptedStore;
use crate::contract::plugin_capability_report;
use crate::provider::LeaseEvent;
use crate::runtime::refresh::{RefreshCoordConfig, RefreshCoordinator};
use crate::runtime::{
    AcquisitionTransport, AcquisitionTransportError, LeaseLifecycle, LeaseLifecycleConfig,
    RefreshTransport, RefreshTransportError, TokenPostRequest, TokenPostResponse,
};
use crate::{
    AuthStyle, Capabilities, Component, Credential, CredentialEvent, CredentialId,
    CredentialObserver, CredentialRegistry, CredentialService, CredentialServiceError,
    CredentialSlotResolveError, CredentialSlotResolver, CredentialState, DispatchOps,
    DynPendingStateStore, ErasedCredentialGuard, ErasedPendingStore, ManagementRefreshReport,
    NoopObserver, OAuth2Credential, OAuth2State, PendingStoreError, PendingToken, Refreshable,
    SecretString, StateSource, StateWireFingerprint, TenantScope, key_of, register_refreshable_ops,
    register_revocable_ops, register_runtime_ops,
};

// ── Service under test ─────────────────────────────────────────────

/// One process running the credential service. Two of them over one store are
/// two replicas.
pub(super) struct Replica {
    pub(super) service: Arc<CredentialService>,
    coordinator: Arc<RefreshCoordinator>,
    announcements: Arc<Announcements>,
    _shutdown: DropGuard,
}

impl Replica {
    pub(super) fn new<C>(
        credential: C,
        store: &Arc<ScriptedStore>,
        claims: &Arc<ScriptedClaims>,
        transport: &Arc<impl RefreshTransport + 'static>,
    ) -> Self
    where
        C: Refreshable
            + plugin_capability_report::IsInteractive
            + plugin_capability_report::IsRefreshable
            + plugin_capability_report::IsRevocable
            + plugin_capability_report::IsTestable
            + plugin_capability_report::IsDynamic,
        C::Scheme: Clone + zeroize::Zeroize,
        C::State: StateWireFingerprint,
    {
        let mut ops = DispatchOps::new();
        register_runtime_ops::<C, ErasedPendingStore>(&mut ops).expect("base ops register");
        register_refreshable_ops::<C, ErasedPendingStore>(&mut ops).expect("refresh ops register");
        let mut registry = CredentialRegistry::new();
        registry
            .register(credential, "nebula-credential-test")
            .expect("the only registry entry is unique");
        Self::assemble(
            registry,
            ops,
            store,
            claims,
            Arc::clone(transport) as Arc<dyn RefreshTransport>,
            Arc::new(UnusedAcquisitionTransport),
        )
    }

    /// A service for [`RevocableCredential`] whose revokes ask `provider`.
    pub(super) fn revocable(
        store: &Arc<ScriptedStore>,
        claims: &Arc<ScriptedClaims>,
        provider: &Arc<ScriptedProvider>,
    ) -> Self {
        let mut ops = DispatchOps::new();
        register_runtime_ops::<RevocableCredential, ErasedPendingStore>(&mut ops)
            .expect("base ops register");
        register_revocable_ops::<RevocableCredential, ErasedPendingStore>(&mut ops)
            .expect("revoke ops register");
        let mut registry = CredentialRegistry::new();
        registry
            .register(RevocableCredential, "nebula-credential-test")
            .expect("the only registry entry is unique");
        Self::assemble(
            registry,
            ops,
            store,
            claims,
            Arc::clone(provider) as Arc<dyn RefreshTransport>,
            Arc::clone(provider) as Arc<dyn AcquisitionTransport>,
        )
    }

    fn assemble(
        registry: CredentialRegistry,
        ops: DispatchOps<ErasedPendingStore>,
        store: &Arc<ScriptedStore>,
        claims: &Arc<ScriptedClaims>,
        refresh_transport: Arc<dyn RefreshTransport>,
        acquisition_transport: Arc<dyn AcquisitionTransport>,
    ) -> Self {
        let coordinator = Arc::new(
            RefreshCoordinator::new_with(
                Arc::clone(claims) as Arc<dyn RefreshClaimStore>,
                ReplicaId::new("test-replica"),
                RefreshCoordConfig::default(),
            )
            .expect("default coordinator config is valid"),
        );
        let store = Arc::clone(store) as Arc<dyn CredentialPersistence>;
        let announcements = Arc::new(Announcements::default());
        let shutdown = CancellationToken::new();
        let service = CredentialService::from_secure_parts(
            store,
            Arc::clone(&coordinator),
            refresh_transport,
            LeaseLifecycle::spawn(
                LeaseLifecycleConfig::default(),
                None,
                None,
                shutdown.clone(),
            ),
            ErasedPendingStore::new(Arc::new(UnusedPendingStore)),
            Arc::new(registry),
            Arc::new(ops),
            Arc::clone(&announcements) as Arc<dyn CredentialObserver>,
            acquisition_transport,
            StateSource::LocalEncrypted,
        );
        Self {
            service: Arc::new(service),
            coordinator,
            announcements,
            _shutdown: shutdown.drop_guard(),
        }
    }

    /// The same service configured to read its material from `source`.
    pub(super) fn with_source(mut self, source: StateSource) -> Self {
        Arc::get_mut(&mut self.service)
            .expect("a service under construction is not shared")
            .source = source;
        self
    }

    pub(super) async fn refresh(&self) -> Result<ManagementRefreshReport, CredentialServiceError> {
        self.service
            .refresh(&test_scope(), &test_id().to_string())
            .await
    }

    pub(super) async fn revoke(&self) -> Result<(), CredentialServiceError> {
        self.service
            .revoke(&test_scope(), &test_id().to_string())
            .await
    }

    /// The same request on its own task, so the caller can be dropped or raced.
    pub(super) fn spawn_refresh(
        &self,
    ) -> JoinHandle<Result<ManagementRefreshReport, CredentialServiceError>> {
        let service = Arc::clone(&self.service);
        tokio::spawn(async move { service.refresh(&test_scope(), &test_id().to_string()).await })
    }

    /// Project the stored material as `C`, the way an action or resource does.
    pub(super) async fn project<C: Credential>(
        &self,
    ) -> Result<ErasedCredentialGuard, CredentialSlotResolveError> {
        self.service
            .resolve_slot(
                &test_scope(),
                test_id(),
                key_of::<C>(),
                Capabilities::empty(),
                CancellationToken::new(),
            )
            .await
    }

    /// Refreshes the service announced to its observer.
    pub(super) fn announced_refreshes(&self) -> usize {
        self.announcements.refreshed.load(Ordering::SeqCst)
    }

    /// Revokes the service announced to its observer.
    pub(super) fn announced_revokes(&self) -> usize {
        self.announcements.revoked.load(Ordering::SeqCst)
    }

    /// Coordinated results recorded so far: success, reauth required, not
    /// applied, outcome unknown, failure.
    pub(super) fn result_counts(&self) -> [u64; 5] {
        let metrics = self.coordinator.metrics();
        [
            metrics.result_success.get(),
            metrics.result_reauth_required.get(),
            metrics.result_not_applied.get(),
            metrics.result_outcome_unknown.get(),
            metrics.result_failure.get(),
        ]
    }
}

/// Assert the stable classification callers route and retry on.
#[track_caller]
pub(super) fn assert_classified(
    error: &CredentialServiceError,
    code: &str,
    category: ErrorCategory,
    retryable: bool,
) {
    assert_eq!(error.code().as_str(), code);
    assert_eq!(error.category(), category, "{code}");
    assert_eq!(error.is_retryable(), retryable, "{code}");
}

// ── Collaborators ──────────────────────────────────────────────────

/// Counts the changes the service announces.
#[derive(Default)]
struct Announcements {
    refreshed: AtomicUsize,
    revoked: AtomicUsize,
    silent: NoopObserver,
}

impl CredentialObserver for Announcements {
    fn event_bus(&self) -> Arc<EventBus<CredentialEvent>> {
        self.silent.event_bus()
    }

    fn lease_bus(&self) -> Option<Arc<EventBus<LeaseEvent>>> {
        None
    }

    fn metrics(&self) -> Option<Arc<dyn MetricsEmitter>> {
        None
    }

    fn on_resolve(&self, _credential_id: &CredentialId) {}

    fn on_refresh(&self, credential_id: &CredentialId) {
        assert_eq!(*credential_id, test_id());
        self.refreshed.fetch_add(1, Ordering::SeqCst);
    }

    fn on_revoke(&self, credential_id: &CredentialId) {
        assert_eq!(*credential_id, test_id());
        self.revoked.fetch_add(1, Ordering::SeqCst);
    }
}

/// Why a claim request gets no claim, other than another replica holding it.
#[derive(Debug, Clone, Copy)]
pub(super) enum ClaimRefusal {
    Unreachable,
    /// An expired claim whose provider outcome nobody has reconciled yet.
    Unreconciled(CredentialOperationKind),
    /// The row no longer carries the material epoch a revoke names.
    MaterialMoved,
    /// The row was revoked or deleted since it was read.
    RowGone,
}

/// Durable claim double. A claim stays held until it is released, so a
/// retained one shows as contention to the next request.
#[derive(Default)]
pub(super) struct ScriptedClaims {
    held: AtomicBool,
    refusal: Option<ClaimRefusal>,
    intents: Mutex<Vec<CredentialOperationIntent>>,
    sentinels: AtomicUsize,
    try_claims: AtomicUsize,
    releases: AtomicUsize,
    try_claim_seen: Notify,
    release_seen: Notify,
}

impl ScriptedClaims {
    /// A claim another replica holds and never releases.
    pub(super) fn held_elsewhere() -> Self {
        Self {
            held: AtomicBool::new(true),
            ..Self::default()
        }
    }

    /// Every claim request is refused.
    pub(super) fn refusing(refusal: ClaimRefusal) -> Self {
        Self {
            refusal: Some(refusal),
            ..Self::default()
        }
    }

    /// The operation each claim request named, in order.
    pub(super) fn intents(&self) -> Vec<CredentialOperationIntent> {
        self.intents.lock().clone()
    }

    /// Claims whose holder went on to the provider boundary.
    pub(super) fn sentinel_count(&self) -> usize {
        self.sentinels.load(Ordering::SeqCst)
    }

    pub(super) fn try_claim_count(&self) -> usize {
        self.try_claims.load(Ordering::SeqCst)
    }

    pub(super) async fn wait_for_try_claims(&self, target: usize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.try_claim_count() < target {
                self.try_claim_seen.notified().await;
            }
        })
        .await
        .expect("the request reaches the durable claim");
    }

    /// The claim is still held, so no replica can repeat the provider call.
    /// Release runs on its own task, so one that was wrongly started gets to
    /// run first.
    pub(super) async fn assert_retained(&self) {
        tokio::task::yield_now().await;
        assert!(self.held.load(Ordering::SeqCst), "the claim must be kept");
        assert_eq!(self.releases.load(Ordering::SeqCst), 0);
    }

    /// The claim was released exactly once.
    pub(super) async fn assert_released(&self) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while self.releases.load(Ordering::SeqCst) == 0 {
                self.release_seen.notified().await;
            }
        })
        .await
        .expect("the claim must be released");
        assert!(!self.held.load(Ordering::SeqCst));
        assert_eq!(self.releases.load(Ordering::SeqCst), 1);
    }
}

#[async_trait::async_trait]
impl RefreshClaimStore for ScriptedClaims {
    async fn try_claim(
        &self,
        selector: &CredentialSelector,
        _holder: &ReplicaId,
        ttl: Duration,
        intent: CredentialOperationIntent,
    ) -> Result<ClaimAttempt, RefreshClaimError> {
        self.intents.lock().push(intent);
        self.try_claims.fetch_add(1, Ordering::SeqCst);
        self.try_claim_seen.notify_one();
        let acquired_at = Utc::now();
        match self.refusal {
            None => {},
            Some(ClaimRefusal::Unreachable) => return Err(RefreshClaimError::Storage),
            Some(ClaimRefusal::Unreconciled(operation)) => {
                return Ok(ClaimAttempt::OutcomeUnknown {
                    expired_at: acquired_at,
                    operation,
                });
            },
            Some(ClaimRefusal::RowGone) => {
                return Err(RefreshClaimError::AggregateUnavailable);
            },
            Some(ClaimRefusal::MaterialMoved) => {
                return Err(RefreshClaimError::MaterialEpochConflict {
                    expected: first_epoch(),
                    actual: second_epoch(),
                });
            },
        }
        let expires_at =
            acquired_at + chrono::Duration::from_std(ttl).expect("test claim TTL is representable");
        if self.held.swap(true, Ordering::SeqCst) {
            return Ok(ClaimAttempt::Contended {
                existing_expires_at: expires_at,
            });
        }
        Ok(ClaimAttempt::Acquired(RefreshClaim {
            selector: selector.clone(),
            token: ClaimToken {
                selector: selector.clone(),
                claim_id: "00000000-0000-0000-0000-000000000001"
                    .parse()
                    .expect("test claim id is a UUID"),
                generation: 1,
            },
            acquired_at,
            expires_at,
        }))
    }

    async fn heartbeat(&self, _token: &ClaimToken, _ttl: Duration) -> Result<(), HeartbeatError> {
        self.held
            .load(Ordering::SeqCst)
            .ok_or(HeartbeatError::ClaimLost)
    }

    async fn release(&self, _token: ClaimToken) -> Result<(), RefreshClaimError> {
        self.held.store(false, Ordering::SeqCst);
        self.releases.fetch_add(1, Ordering::SeqCst);
        self.release_seen.notify_one();
        Ok(())
    }

    async fn mark_sentinel(&self, _token: &ClaimToken) -> Result<(), RefreshClaimError> {
        self.sentinels.fetch_add(1, Ordering::SeqCst);
        self.held
            .load(Ordering::SeqCst)
            .ok_or(RefreshClaimError::InvalidState)
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ProviderAnswer {
    Success,
    /// The request left, but its response never arrived.
    ResponseLost,
    InvalidGrant,
    InvalidClient,
    Throttled,
    ServerError,
    /// A 200 without an access token.
    MalformedSuccess,
}

impl ProviderAnswer {
    fn response(self) -> Result<TokenPostResponse, RefreshTransportError> {
        let (status, body) = match self {
            Self::ResponseLost => return Err(RefreshTransportError::ReadBody),
            Self::Success => (
                200,
                r#"{"access_token":"new-access-token","token_type":"Bearer","refresh_token":"new-refresh-token","expires_in":3600,"scope":"read"}"#,
            ),
            Self::InvalidGrant => (
                400,
                r#"{"error":"invalid_grant","error_description":"grant revoked"}"#,
            ),
            Self::InvalidClient => (401, r#"{"error":"invalid_client"}"#),
            Self::Throttled => (429, r#"{"error":"provider_extension"}"#),
            Self::ServerError => (503, r#"{"error":"server_error"}"#),
            Self::MalformedSuccess => (200, r#"{"token_type":"Bearer"}"#),
        };
        Ok(
            TokenPostResponse::try_new(status, SecretBytes::new(body.as_bytes().to_vec()))
                .expect("scripted response is bounded"),
        )
    }
}

/// Answers every provider request the same way and counts them.
pub(super) struct ScriptedProvider {
    answer: ProviderAnswer,
    calls: AtomicUsize,
}

impl ScriptedProvider {
    pub(super) fn new(answer: ProviderAnswer) -> Self {
        Self {
            answer,
            calls: AtomicUsize::new(0),
        }
    }

    pub(super) fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl RefreshTransport for ScriptedProvider {
    fn post_token<'a>(
        &'a self,
        _request: TokenPostRequest,
    ) -> Pin<Box<dyn Future<Output = Result<TokenPostResponse, RefreshTransportError>> + Send + 'a>>
    {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let response = self.answer.response();
        Box::pin(async move { response })
    }
}

impl AcquisitionTransport for ScriptedProvider {
    fn post_token<'a>(
        &'a self,
        _request: TokenPostRequest,
    ) -> Pin<
        Box<dyn Future<Output = Result<TokenPostResponse, AcquisitionTransportError>> + Send + 'a>,
    > {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let response = self
            .answer
            .response()
            .map_err(|_| AcquisitionTransportError::ReadBody);
        Box::pin(async move { response })
    }
}

/// Accepts one request and keeps it outstanding until the test lets it finish.
#[derive(Default)]
pub(super) struct HeldProvider {
    started: Notify,
    finish: Notify,
}

impl HeldProvider {
    pub(super) async fn wait_until_called(&self) {
        tokio::time::timeout(Duration::from_secs(2), self.started.notified())
            .await
            .expect("the refresh reaches the provider");
    }

    pub(super) fn finish(&self) {
        self.finish.notify_one();
    }
}

impl RefreshTransport for HeldProvider {
    fn post_token<'a>(
        &'a self,
        _request: TokenPostRequest,
    ) -> Pin<Box<dyn Future<Output = Result<TokenPostResponse, RefreshTransportError>> + Send + 'a>>
    {
        self.started.notify_one();
        Box::pin(async {
            self.finish.notified().await;
            ProviderAnswer::Success.response()
        })
    }
}

struct UnusedAcquisitionTransport;

impl AcquisitionTransport for UnusedAcquisitionTransport {
    fn post_token<'a>(
        &'a self,
        _request: TokenPostRequest,
    ) -> Pin<
        Box<dyn Future<Output = Result<TokenPostResponse, AcquisitionTransportError>> + Send + 'a>,
    > {
        Box::pin(async { Err(AcquisitionTransportError::Send) })
    }
}

type PendingFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, PendingStoreError>> + Send + 'a>>;

struct UnusedPendingStore;

impl DynPendingStateStore for UnusedPendingStore {
    fn put_serialized<'a>(
        &'a self,
        _credential_kind: &'a str,
        _owner_id: &'a str,
        _session_id: &'a str,
        _data: Zeroizing<Vec<u8>>,
        _expires_in: Duration,
    ) -> PendingFuture<'a, PendingToken> {
        Box::pin(async { Err(PendingStoreError::NotFound) })
    }

    fn get_serialized<'a>(
        &'a self,
        _token: &'a PendingToken,
    ) -> PendingFuture<'a, Zeroizing<Vec<u8>>> {
        Box::pin(async { Err(PendingStoreError::NotFound) })
    }

    fn get_bound_serialized<'a>(
        &'a self,
        _credential_kind: &'a str,
        _token: &'a PendingToken,
        _owner_id: &'a str,
        _session_id: &'a str,
    ) -> PendingFuture<'a, Zeroizing<Vec<u8>>> {
        Box::pin(async { Err(PendingStoreError::NotFound) })
    }

    fn consume_serialized<'a>(
        &'a self,
        _credential_kind: &'a str,
        _token: &'a PendingToken,
        _owner_id: &'a str,
        _session_id: &'a str,
    ) -> PendingFuture<'a, Zeroizing<Vec<u8>>> {
        Box::pin(async { Err(PendingStoreError::NotFound) })
    }

    fn delete<'a>(&'a self, _token: &'a PendingToken) -> PendingFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

// ── Stored rows ────────────────────────────────────────────────────

pub(super) fn test_id() -> CredentialId {
    static TEST_ID: OnceLock<CredentialId> = OnceLock::new();
    *TEST_ID.get_or_init(CredentialId::new)
}

pub(super) fn test_scope() -> TenantScope {
    TenantScope::new("test-org", "test-workspace")
}

pub(super) fn test_owner() -> CredentialOwner {
    CredentialOwner::from_canonical(test_scope().owner_id())
}

pub(super) fn test_selector() -> CredentialSelector {
    test_scope().selector(test_id())
}

pub(super) fn first_epoch() -> CredentialMaterialEpoch {
    CredentialMaterialEpoch::MIN
}

pub(super) fn second_epoch() -> CredentialMaterialEpoch {
    first_epoch().next().expect("fixture has epoch headroom")
}

/// A stored row as an earlier writer would have left it, never yet refreshed.
pub(super) fn stored_row(
    key: &str,
    state_kind: &str,
    state_version: u32,
    data: Vec<u8>,
    expires_at: Option<DateTime<Utc>>,
    reauth_required: bool,
) -> StoredCredential {
    let now = Utc::now();
    StoredLiveCredential::new(
        test_id(),
        None,
        key.to_owned(),
        data.into(),
        state_kind.to_owned(),
        state_version,
        CredentialVersion::MIN,
        first_epoch(),
        now,
        now,
        expires_at,
        reauth_required,
        serde_json::Map::new(),
        None,
    )
    .expect("fixture is a valid live credential")
    .into()
}

pub(super) fn an_hour_from_now() -> DateTime<Utc> {
    Utc::now() + chrono::Duration::hours(1)
}

pub(super) fn five_minutes_ago() -> DateTime<Utc> {
    Utc::now() - chrono::Duration::minutes(5)
}

/// An expired `C` holding [`TestState`] in the pre-envelope format.
pub(super) fn test_state_row<C: Credential<State = TestState>>(token: &str) -> StoredCredential {
    test_state_row_expiring::<C>(token, five_minutes_ago())
}

pub(super) fn test_state_row_expiring<C: Credential<State = TestState>>(
    token: &str,
    expires_at: DateTime<Utc>,
) -> StoredCredential {
    let data = serde_json::to_vec(&TestState {
        token: token.to_owned(),
    })
    .expect("test state encodes");
    stored_row(
        C::KEY,
        TestState::KIND,
        TestState::VERSION,
        data,
        Some(expires_at),
        false,
    )
}

/// An expired OAuth2 credential with a refresh token.
pub(super) fn oauth2_row() -> StoredCredential {
    oauth2_row_with(
        Some("refresh-grant"),
        "https://provider.example/token",
        five_minutes_ago(),
    )
}

pub(super) fn oauth2_row_with(
    refresh_token: Option<&str>,
    token_url: &str,
    expires_at: DateTime<Utc>,
) -> StoredCredential {
    stored_row(
        OAuth2Credential::KEY,
        OAuth2State::KIND,
        OAuth2State::VERSION,
        oauth2_state_bytes(refresh_token, token_url, expires_at),
        Some(expires_at),
        false,
    )
}

/// An OAuth2 credential that has not expired yet.
pub(super) fn usable_oauth2_row() -> StoredCredential {
    oauth2_row_with(
        Some("refresh-grant"),
        "https://provider.example/token",
        an_hour_from_now(),
    )
}

/// An OAuth2 credential whose user must authorize it again.
pub(super) fn reauth_required_oauth2_row() -> StoredCredential {
    let expires_at = an_hour_from_now();
    stored_row(
        OAuth2Credential::KEY,
        OAuth2State::KIND,
        OAuth2State::VERSION,
        oauth2_state_bytes(
            Some("refresh-grant"),
            "https://provider.example/token",
            expires_at,
        ),
        Some(expires_at),
        true,
    )
}

fn oauth2_state_bytes(
    refresh_token: Option<&str>,
    token_url: &str,
    expires_at: DateTime<Utc>,
) -> Vec<u8> {
    let state = OAuth2State {
        access_token: SecretString::new("old-access-token"),
        token_type: "Bearer".to_owned(),
        refresh_token: refresh_token.map(SecretString::new),
        expires_at: Some(expires_at),
        scopes: vec!["read".to_owned()],
        client_id: SecretString::new("client-id"),
        client_secret: SecretString::new("client-secret"),
        token_url: token_url.to_owned(),
        auth_style: AuthStyle::Header,
    };
    crate::serde_secret::expose_for_serialization(|| serde_json::to_vec(&state))
        .expect("OAuth2 test state encodes")
}

/// Decode a stored row the way every production reader does, so a row that
/// another process would refuse fails here too.
pub(super) fn decode_state<S: CredentialState + StateWireFingerprint>(
    stored: &StoredLiveCredential,
) -> S {
    crate::state_envelope::decode_state_payload::<S>(
        stored.data(),
        stored.state_kind(),
        stored.state_version(),
    )
    .expect("the stored state passes the envelope checks")
    .into_state()
    .expect("the stored state decodes")
}
