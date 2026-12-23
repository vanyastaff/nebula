//! Credential-owned execution and lifecycle machinery.
//!
//! Projection is read-only and shared by management and worker runtimes.
//! Acquisition and refresh coordination belong to the management runtime. Provider transport implementations and persistence
//! backends are injected by the application composition roots.

pub mod acquisition;
/// Read-only projection shared by management and execution-worker runtimes.
pub(crate) mod availability;
pub mod dispatchers;
pub mod executor;
mod lifecycle;
pub mod oauth_egress;
pub(crate) mod projection;
pub mod refresh;

pub use acquisition::{AccountRequest, AcquisitionTransport, AcquisitionTransportError};
pub use dispatchers::{dispatch_revoke, dispatch_test};
pub use executor::{
    ExecutorError, ResolveResponse, execute_begin, execute_continue, execute_resolve,
};
pub use lifecycle::CredentialLifecycleRuntime;
pub use oauth_egress::{
    OAUTH_DNS_MAX_ANSWERS, OAUTH_ENDPOINT_MAX_BYTES, OAuthDnsAnswerError, OAuthEndpointError,
    OAuthServerEndpoint, oauth_egress_ip_is_globally_routable, validate_oauth_dns_answers,
};
pub use refresh::{
    ConfigError, CredentialRefreshSchedulerConfig, CredentialRefreshSchedulerConfigError,
    OAuthResponse, OAuthResponseError, ReclaimSweepHandle, RefreshCoordConfig, RefreshCoordMetrics,
    RefreshCoordinator, RefreshDisposition, RefreshError, RefreshRecheck, RefreshRecheckError,
    RefreshTransport, RefreshTransportError, SentinelEscalationPolicy,
    SentinelEscalationPolicyError, TokenPostRequest,
};
