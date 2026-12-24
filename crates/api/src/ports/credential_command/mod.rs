//! API-owned credential command port.
//!
//! HTTP handlers submit authenticated intent through this object-safe seam.
//! The port deliberately exposes no storage selector, owner key, repository,
//! credential service, or authority proof. First-party deployment adapters
//! live in `apps/` and translate this contract into the credential-owned
//! authority/controller boundary.

use std::{collections::BTreeMap, fmt, num::NonZeroU64};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use nebula_credential::{
    AccountName, AllowedHosts, CredentialProperties, CredentialValidationIssue,
    CredentialValidationReport,
};
use nebula_storage_port::{
    Scope,
    store::{
        CredentialIncidentRef, CredentialOperationDecision, CredentialOperationKind,
        RefreshClaimAdjudicationError,
    },
};
use thiserror::Error;

use crate::{
    domain::credential::dto::{
        AcquisitionInteraction, ContinueResolveRequest, CreateCredentialRequest,
        ReauthorizeCredentialRequest, ResolveCredentialRequest, UpdateCredentialRequest,
    },
    error::ValidationCode,
    middleware::auth::AuthenticatedPrincipal,
    ports::credential_schema::CredentialValidationLocation,
};

/// Authenticated public credential intent.
#[non_exhaustive]
pub enum CredentialGatewayCommand {
    /// Create a credential.
    Create(CreateCredentialRequest),
    /// Read one credential.
    Get {
        /// Credential identifier.
        credential_id: String,
    },
    /// Enumerate the caller's workspace credentials.
    List,
    /// Update one credential.
    Update {
        /// Credential identifier.
        credential_id: String,
        /// Partial update request.
        request: UpdateCredentialRequest,
    },
    /// Tombstone one credential and remove its live material.
    Delete {
        /// Credential identifier.
        credential_id: String,
    },
    /// Test provider connectivity.
    Test {
        /// Credential identifier.
        credential_id: String,
    },
    /// Refresh provider material.
    Refresh {
        /// Credential identifier.
        credential_id: String,
    },
    /// Revoke provider material.
    Revoke {
        /// Credential identifier.
        credential_id: String,
    },
    /// Begin credential acquisition.
    Resolve(ResolveCredentialRequest),
    /// Begin new authorization while retaining the credential's identity.
    Reauthorize {
        /// Existing credential identifier.
        credential_id: String,
        /// New authorization properties; no caller-supplied type or revision.
        request: ReauthorizeCredentialRequest,
    },
    /// Continue credential acquisition.
    ContinueResolve(ContinueResolveRequest),
    /// Resolve an ambiguous provider outcome on a poisoned refresh claim.
    ///
    /// Names the incident the decision was established for. A retry after a
    /// lost acknowledgement names the same incident and is answered from its
    /// record; a newer incident on the same credential is refused as stale
    /// rather than resolved by a decision that never described it.
    Reconcile {
        /// Credential whose poisoned refresh claim is being adjudicated.
        credential_id: String,
        /// The incident published in `ReconciliationRequired`.
        incident: CredentialIncidentRef,
        /// The provider outcome the caller asserts it observed.
        decision: CredentialOperationDecision,
        /// Operator prose describing what was observed. The adjudicator bounds
        /// its length and digests it, and records both: the note is stored
        /// verbatim alongside the digest, so the digest anchors the exact
        /// bytes rather than replacing the prose. The byte bound limits length,
        /// not sensitivity.
        evidence: String,
    },
    /// Read the properties a credential was made from, without its secrets.
    GetProperties {
        /// Credential identifier.
        credential_id: String,
    },
    /// Read the hosts a credential may be sent to.
    GetHosts {
        /// Credential identifier.
        credential_id: String,
    },
    /// Limit a credential to some of the hosts it may be sent to now.
    LimitHosts {
        /// Credential identifier.
        credential_id: String,
        /// The hosts to leave.
        hosts: AllowedHosts,
        /// Expected version, when the caller names one.
        version: Option<u64>,
    },
    /// Say anew where a credential may be sent.
    SetHosts {
        /// Credential identifier.
        credential_id: String,
        /// The hosts, or `None` for any host.
        hosts: Option<AllowedHosts>,
        /// Expected version, when the caller names one.
        version: Option<u64>,
    },
}

impl CredentialGatewayCommand {
    /// Stable operation label for traces and diagnostics.
    #[must_use]
    pub const fn operation(&self) -> &'static str {
        match self {
            Self::Create(_) => "create",
            Self::Get { .. } => "get",
            Self::List => "list",
            Self::Update { .. } => "update",
            Self::Delete { .. } => "delete",
            Self::Test { .. } => "test",
            Self::Refresh { .. } => "refresh",
            Self::Revoke { .. } => "revoke",
            Self::Resolve(_) => "resolve",
            Self::Reauthorize { .. } => "reauthorize",
            Self::ContinueResolve(_) => "continue_resolve",
            Self::Reconcile { .. } => "reconcile",
            Self::GetProperties { .. } => "get_properties",
            Self::GetHosts { .. } => "get_hosts",
            Self::LimitHosts { .. } => "limit_hosts",
            Self::SetHosts { .. } => "set_hosts",
        }
    }
}

impl fmt::Debug for CredentialGatewayCommand {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CredentialGatewayCommand")
            .field("operation", &self.operation())
            .finish_non_exhaustive()
    }
}

/// Secret-free management projection returned by the gateway.
///
/// Display fields are deliberately present on the wire but omitted from
/// `Debug`, because they are user controlled even though the contract marks
/// them as non-secret metadata.
#[derive(Clone, PartialEq, Eq)]
pub struct CredentialGatewayRecord {
    /// Credential identifier.
    pub id: String,
    /// Registered credential type key.
    pub credential_key: String,
    /// Optimistic-concurrency version.
    pub version: u64,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last-write timestamp.
    pub updated_at: DateTime<Utc>,
    /// Material expiry, when applicable.
    pub expires_at: Option<DateTime<Utc>>,
    /// Durable, secret-free credential availability state.
    pub lifecycle: CredentialGatewayLifecycleState,
    /// Optional human-facing name.
    pub display_name: Option<String>,
    /// Optional human-facing description.
    pub description: Option<String>,
    /// Deterministically ordered user tags.
    pub tags: BTreeMap<String, String>,
    /// Whose account at the provider it is, when the provider said so.
    pub account: Option<AccountName>,
}

impl fmt::Debug for CredentialGatewayRecord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CredentialGatewayRecord")
            .field("id", &self.id)
            .field("credential_key", &self.credential_key)
            .field("version", &self.version)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .field("expires_at", &self.expires_at)
            .field("lifecycle", &self.lifecycle)
            .field("display_name_present", &self.display_name.is_some())
            .field("description_present", &self.description.is_some())
            .field("tag_count", &self.tags.len())
            .field("account_present", &self.account.is_some())
            .finish()
    }
}

/// Durable credential availability projected across the API composition seam.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialGatewayLifecycleState {
    /// No durable retry or authorization gate prevents use.
    Ready,
    /// Automatic refresh is deferred until the backend-authored instant.
    RefreshDeferred {
        /// Backend-authored instant after which refresh may resume.
        retry_at: DateTime<Utc>,
    },
    /// Automatic refresh is durably blocked until material changes.
    RefreshBlocked,
    /// Interactive authorization must complete before the credential is usable.
    ReauthRequired,
    /// A provider operation currently owns the durable operation gate.
    OperationInFlight {
        /// Secret-free operation category.
        operation: CredentialOperationKind,
    },
    /// An expired provider operation requires explicit reconciliation.
    ReconciliationRequired {
        /// Typed category or the legacy-unclassified upgrade state.
        operation: CredentialOperationKind,
        /// The incident a reconciliation must name. `None` only while a legacy
        /// unclassified operation is still in flight.
        incident: Option<CredentialIncidentRef>,
    },
}

/// Secret-free provider-test classification crossing the API port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CredentialGatewayTestFailure {
    /// Provider rejected the authentication material.
    AuthenticationRejected,
    /// Authentication succeeded but permission was insufficient.
    PermissionDenied,
    /// Provider account is disabled, locked, or restricted.
    AccountRestricted,
    /// Credential or provider configuration is invalid.
    InvalidConfiguration,
    /// Another safely classified failure.
    Other,
}

/// Provider connectivity result.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CredentialGatewayTestResult {
    /// Provider accepted the credential.
    Success {
        /// Whose account it is, when the provider said so.
        account: Option<AccountName>,
    },
    /// Provider rejected the credential with a payload-free classification.
    Failed(CredentialGatewayTestFailure),
}

/// Credential acquisition result.
#[non_exhaustive]
pub enum CredentialGatewayAcquisition {
    /// Acquisition completed and the credential was persisted.
    Complete {
        /// Persisted credential identifier.
        credential_id: String,
    },
    /// Further interaction is required.
    Pending {
        /// Opaque short-lived continuation token.
        pending_token: String,
        /// API-owned interaction description.
        interaction: AcquisitionInteraction,
    },
    /// The caller should poll again after this delay.
    Retry {
        /// Delay in seconds.
        retry_after_secs: u64,
    },
}

impl fmt::Debug for CredentialGatewayAcquisition {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Complete { credential_id } => formatter
                .debug_struct("Complete")
                .field("credential_id", credential_id)
                .finish(),
            Self::Pending { interaction, .. } => formatter
                .debug_struct("Pending")
                .field("pending_token", &"[REDACTED]")
                .field("interaction", interaction)
                .finish(),
            Self::Retry { retry_after_secs } => formatter
                .debug_struct("Retry")
                .field("retry_after_secs", retry_after_secs)
                .finish(),
        }
    }
}

/// Result of one gateway command.
#[non_exhaustive]
pub enum CredentialGatewayResult {
    /// One secret-free credential record.
    Record(CredentialGatewayRecord),
    /// Secret-free records in the authorized workspace.
    Records(Vec<CredentialGatewayRecord>),
    /// Credential was deleted.
    Deleted,
    /// Provider connectivity result.
    Tested(CredentialGatewayTestResult),
    /// Provider refresh result.
    Refreshed {
        /// Secret-free post-call record.
        record: CredentialGatewayRecord,
        /// Whether this caller persisted refreshed material.
        refreshed: bool,
    },
    /// Credential was revoked.
    Revoked,
    /// Credential acquisition result.
    Acquisition(CredentialGatewayAcquisition),
    /// A poisoned refresh claim was adjudicated.
    Reconciled {
        /// The provider outcome now durably on record for the claim.
        decision: CredentialOperationDecision,
        /// Whether this call changed the record. `false` means the identical
        /// `(evidence digest, decision)` pair was already on record — a
        /// superseded replay, which is a success, not a conflict.
        changed: bool,
        /// SHA-256 of the evidence whose resolution is on record — the durable
        /// half of the reconciliation retry identity, secret-free, so a client
        /// that lost an acknowledgement can confirm what is on record.
        evidence_digest: [u8; 32],
    },
    /// The open properties a credential was made from.
    Properties(CredentialProperties),
    /// The hosts a credential may be sent to.
    Hosts {
        /// The list, or `None` for any host.
        hosts: Option<AllowedHosts>,
        /// Version of the credential the list belongs to.
        version: u64,
    },
}

impl fmt::Debug for CredentialGatewayResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Record(record) => formatter.debug_tuple("Record").field(record).finish(),
            Self::Records(records) => formatter
                .debug_struct("Records")
                .field("count", &records.len())
                .finish(),
            Self::Deleted => formatter.write_str("Deleted"),
            Self::Tested(result) => formatter.debug_tuple("Tested").field(result).finish(),
            Self::Refreshed { record, refreshed } => formatter
                .debug_struct("Refreshed")
                .field("record", record)
                .field("refreshed", refreshed)
                .finish(),
            Self::Revoked => formatter.write_str("Revoked"),
            Self::Acquisition(acquisition) => formatter
                .debug_tuple("Acquisition")
                .field(acquisition)
                .finish(),
            Self::Properties(properties) => formatter
                .debug_tuple("Properties")
                .field(properties)
                .finish(),
            Self::Hosts { hosts, version } => formatter
                .debug_struct("Hosts")
                .field("hosts", hosts)
                .field("version", version)
                .finish(),
            Self::Reconciled {
                decision,
                changed,
                evidence_digest,
            } => formatter
                .debug_struct("Reconciled")
                .field("decision", decision)
                .field("changed", changed)
                .field("evidence_digest", evidence_digest)
                .finish(),
        }
    }
}

/// One structural, secret-safe validation issue crossing the command port.
///
/// The gateway deliberately carries no validator message, parameters, source
/// error, or submitted value. The API owns the user-facing copy for each
/// stable machine code, and the place names only declared fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialGatewayValidationIssue {
    location: CredentialValidationLocation,
    code: ValidationCode,
}

impl CredentialGatewayValidationIssue {
    /// Construct a value-free validation issue in a first-party gateway
    /// adapter.
    #[must_use]
    pub const fn new(location: CredentialValidationLocation, code: ValidationCode) -> Self {
        Self { location, code }
    }

    /// RFC 6901 pointer into the request body.
    #[must_use]
    pub fn path(&self) -> String {
        self.location.pointer()
    }

    /// Stable machine-readable validation code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        self.code.as_str()
    }

    /// API-owned value-free message.
    #[must_use]
    pub const fn message(&self) -> &'static str {
        self.code.message()
    }
}

/// Non-empty validation report crossing the API command port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialGatewayValidationReport {
    first: CredentialGatewayValidationIssue,
    related: Vec<CredentialGatewayValidationIssue>,
}

impl CredentialGatewayValidationReport {
    /// Construct a report from its mandatory primary issue and any related
    /// issues in deterministic order.
    #[must_use]
    pub fn new(
        first: CredentialGatewayValidationIssue,
        related: Vec<CredentialGatewayValidationIssue>,
    ) -> Self {
        Self { first, related }
    }

    /// Construct a one-issue report.
    #[must_use]
    pub fn single(location: CredentialValidationLocation, code: ValidationCode) -> Self {
        Self::new(
            CredentialGatewayValidationIssue::new(location, code),
            Vec::new(),
        )
    }

    /// Iterate over every issue in report order.
    pub fn issues(&self) -> impl Iterator<Item = &CredentialGatewayValidationIssue> {
        std::iter::once(&self.first).chain(self.related.iter())
    }
}

impl From<&CredentialValidationIssue> for CredentialGatewayValidationIssue {
    fn from(issue: &CredentialValidationIssue) -> Self {
        let location = match issue.field() {
            Some(field) => CredentialValidationLocation::Field(field.to_owned()),
            None => CredentialValidationLocation::Data,
        };
        let code = ValidationCode::find(issue.code()).unwrap_or(ValidationCode::INVALID_CREDENTIAL);
        Self::new(location, code)
    }
}

impl From<&CredentialValidationReport> for CredentialGatewayValidationReport {
    fn from(report: &CredentialValidationReport) -> Self {
        Self {
            first: report.primary().into(),
            related: report.issues().skip(1).map(Into::into).collect(),
        }
    }
}

/// Closed retry policy for a refresh proven not to have changed provider state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CredentialGatewayRefreshRetry {
    /// The current credential state must not be retried automatically.
    Never,
    /// Retry after a non-zero whole-second delay.
    After {
        /// Validated non-zero delay exposed through HTTP `Retry-After`.
        seconds: NonZeroU64,
    },
}

/// Stable failure taxonomy at the API/composition boundary.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CredentialGatewayError {
    /// Credential is absent in the authorized owner partition.
    #[error("credential not found")]
    NotFound,
    /// Compare-and-swap precondition failed.
    #[error("credential version conflict: expected {expected}, found {actual}")]
    VersionConflict {
        /// Requested version.
        expected: u64,
        /// Stored version.
        actual: u64,
    },
    /// A generated credential id is already reserved.
    #[error("credential id is already reserved")]
    IdAlreadyExists,
    /// A live credential already owns the requested display name.
    #[error("credential display name is already in use")]
    NameAlreadyExists,
    /// The bounded structural version cannot advance.
    #[error("credential version is exhausted")]
    VersionExhausted,
    /// Type-specific properties were rejected.
    #[error("credential properties were rejected")]
    ValidationFailed {
        /// Non-empty structural report safe to return to the authenticated
        /// client.
        report: CredentialGatewayValidationReport,
    },
    /// The requested credential type is unknown.
    #[error("unknown credential type: {key}")]
    TypeUnknown {
        /// Requested type key.
        key: String,
    },
    /// The credential type does not implement an operation.
    #[error("credential type '{key}' does not support '{capability}'")]
    CapabilityUnsupported {
        /// Capability name.
        capability: String,
        /// Credential type key.
        key: String,
    },
    /// Pending acquisition authority expired or was consumed.
    #[error("pending credential acquisition expired")]
    PendingExpired,
    /// Credential must be connected again.
    #[error("credential requires re-authentication")]
    ReauthRequired,
    /// Refresh was proven not to have changed provider state.
    ///
    /// Retry policy is closed and structurally excludes a zero-second delay.
    #[error("credential refresh was not applied")]
    RefreshNotApplied {
        /// Exact retry policy retained from the credential integration.
        retry: CredentialGatewayRefreshRetry,
    },
    /// The provider answered a refresh with a server error, or not at all.
    ///
    /// The credential is unchanged, and the same refresh is sent again by
    /// itself after the delay.
    #[error("the provider did not confirm the credential refresh")]
    RefreshUnconfirmed {
        /// Whole seconds until the next attempt may go out.
        retry_after_secs: NonZeroU64,
    },
    /// The refresh outcome is known, but durable local refresh finalization
    /// definitely failed.
    ///
    /// Automatic replay is unsafe. The caller must reconcile or reconnect the
    /// integration credential before issuing another refresh.
    #[error("credential refresh requires reconciliation")]
    RefreshReconciliationRequired,
    /// Acquisition completed but its durable create/replacement finalization
    /// definitely failed. Replaying may repeat provider work or a one-time
    /// authorization grant.
    #[error("credential acquisition requires reconciliation")]
    AcquisitionReconciliationRequired,
    /// The revoke outcome is known, but durable local finalization definitely
    /// failed.
    ///
    /// Automatic replay is unsafe. The caller must reconcile credential state
    /// before issuing another revoke.
    #[error("credential revoke requires reconciliation")]
    RevokeReconciliationRequired,
    /// Authenticated actor is not authorized for the tenant operation.
    #[error("credential command forbidden")]
    Forbidden,
    /// A required provider, authority, or persistence service is unavailable.
    #[error("credential command service unavailable")]
    Unavailable,
    /// A provider side effect or durable mutation may have completed without
    /// exact acknowledgement.
    ///
    /// The caller must reconcile the owner-qualified credential state before
    /// deciding whether replaying either operation is safe.
    #[error("credential mutation outcome is unknown; reconcile before retrying")]
    OutcomeUnknown,
    /// Internal invariant or composition failure.
    #[error("credential command failed internally")]
    Internal,
    /// The credential has no poisoned refresh claim to adjudicate, and no
    /// recorded resolution for it at all.
    ///
    /// Distinct from [`Self::Forbidden`]: the caller is authorized, and the
    /// credential is not in the state the command names. The trigger is that
    /// it was never poisoned, not that a reconciliation already succeeded: a
    /// caller that repeats a reconciliation already on record is answered by
    /// the no-op success path that [`Self::ReconciliationConflict`] describes.
    #[error("credential has no refresh claim requiring reconciliation")]
    ReconciliationNotRequired,
    /// The credential is poisoned by a different incident than the one the
    /// command names, so the decision is refused rather than applied to an
    /// incident it never described.
    #[error("credential reconciliation names a stale incident")]
    ReconciliationStaleIncident,
    /// The poisoning claim already records a different `(evidence, decision)`
    /// pair, so this request contradicts durable state.
    ///
    /// A caller that repeats its *own* request does not get this: an identical
    /// pair is a no-op reported as success. This error means two different
    /// operator observations disagree about the same claim. The recorded pair
    /// rides along so a client can confirm what is on record against its own
    /// evidence; the digest is the conflict identity and is not secret.
    #[error("credential refresh claim already records a different reconciliation decision")]
    ReconciliationConflict {
        /// SHA-256 of the recorded evidence this request conflicted with.
        recorded_digest: [u8; 32],
        /// The recorded decision this request conflicted with.
        recorded_decision: CredentialOperationDecision,
    },
    /// The supplied evidence was rejected — empty, or beyond the adjudicator's
    /// byte bound.
    #[error("reconciliation evidence was rejected")]
    ReconciliationEvidenceInvalid,
    /// Persisted credential state uses a shape this runtime refuses to read.
    ///
    /// This is a permanent, fail-closed compatibility refusal rather than a
    /// request validation failure or an internal fault. No stored values or
    /// envelope details cross the gateway boundary.
    #[error("stored credential state is not compatible with this runtime")]
    StateEnvelopeRefused,
    /// Another provider operation holds a durable in-flight or reconciliation gate.
    #[error("credential operation is blocked")]
    OperationBlocked {
        /// Secret-free operation category holding the gate.
        operation: CredentialOperationKind,
    },
    /// The new list has a host the credential may not be sent to now, and the
    /// caller may only take hosts away.
    #[error("the credential may not be sent to a host of the new list yet")]
    HostsWidened,
}

/// Classification of an adjudication failure into this port's taxonomy.
///
/// Defined once, in the crate that owns [`CredentialGatewayError`]: the
/// mapping's only safety property is that its arms stay in step with
/// [`RefreshClaimAdjudicationError`]'s variants, and until now two
/// content-identical copies carried it, with nothing to enforce that they
/// agreed.
///
/// The wildcard is forced, and is the residue of this shape rather than an
/// oversight: `RefreshClaimAdjudicationError` is `#[non_exhaustive]`, so a
/// cross-crate match cannot be exhaustive. The backstop is
/// `nebula-storage-port`'s own in-crate
/// `every_adjudication_error_variant_renders_its_message`, which holds an
/// exhaustive match over the same five variants and so breaks that crate's
/// test-target build on a sixth — forcing the author of a new variant into the
/// owning crate rather than into this crate's arms. It is not a guarantee
/// about this wildcard: that test is `#[cfg(test)]`, so `cargo check -p
/// nebula-storage-port` compiles a sixth variant unmapped, and the variant would
/// land here as [`CredentialGatewayError::Internal`]. Closing that properly
/// needs a total, non-`Option` classification defined in the defining crate,
/// the shape `CredentialOperation::rbac_permission` uses; it is not available
/// here without adding a public classification type to `nebula-storage-port`.
///
/// Fail-closed either way: an unrecognised adjudication failure never reads as
/// a success.
impl From<RefreshClaimAdjudicationError> for CredentialGatewayError {
    fn from(error: RefreshClaimAdjudicationError) -> Self {
        match error {
            // Retryable: the commit may or may not have landed, and a recommit
            // of the same pair is idempotent, so `OutcomeUnknown` is exact.
            RefreshClaimAdjudicationError::AcknowledgementUnknown => Self::OutcomeUnknown,
            RefreshClaimAdjudicationError::Storage => Self::Unavailable,
            RefreshClaimAdjudicationError::InvalidEvidence => Self::ReconciliationEvidenceInvalid,
            RefreshClaimAdjudicationError::NotPoisoned => Self::ReconciliationNotRequired,
            RefreshClaimAdjudicationError::StaleIncident => Self::ReconciliationStaleIncident,
            // An archived credential is gone to every caller.
            RefreshClaimAdjudicationError::AggregateUnavailable => Self::NotFound,
            RefreshClaimAdjudicationError::EvidenceConflict {
                recorded_digest,
                recorded_decision,
            } => Self::ReconciliationConflict {
                recorded_digest,
                recorded_decision,
            },
            RefreshClaimAdjudicationError::OperationMismatch { recorded_operation } => {
                Self::OperationBlocked {
                    operation: recorded_operation,
                }
            },
            _ => Self::Internal,
        }
    }
}

/// Object-safe authenticated credential command seam.
#[async_trait]
pub trait CredentialCommandGateway: fmt::Debug + Send + Sync {
    /// Execute one public intent for one middleware-authenticated principal and
    /// one already-resolved tenant scope.
    async fn execute(
        &self,
        principal: &AuthenticatedPrincipal,
        scope: &Scope,
        command: CredentialGatewayCommand,
    ) -> Result<CredentialGatewayResult, CredentialGatewayError>;
}

#[cfg(feature = "test-util")]
mod testkit;
#[cfg(feature = "test-util")]
pub use testkit::{
    test_controller_from_service, test_gateway_from_service,
    test_gateway_from_service_with_reconciliation,
};

#[cfg(test)]
mod tests {
    use super::*;
    use nebula_storage_port::store::RefreshOutcomeDecision;

    #[test]
    fn command_debug_redacts_request_payload() {
        const CANARY: &str = "api-gateway-secret-never-debug";
        let command = CredentialGatewayCommand::Create(CreateCredentialRequest {
            credential_key: "api_key".to_owned(),
            name: CANARY.to_owned(),
            description: Some(CANARY.to_owned()),
            data: serde_json::json!({ "api_key": CANARY }),
            tags: None,
        });
        assert!(!format!("{command:?}").contains(CANARY));
    }

    #[test]
    fn reconcile_command_debug_redacts_operator_evidence() {
        // Evidence is operator prose and may quote a provider ticket, so it is
        // payload: the command's `Debug` renders the operation label only.
        const CANARY: &str = "api-gateway-evidence-never-debug";
        let command = CredentialGatewayCommand::Reconcile {
            credential_id: "cred_safe".to_owned(),
            incident: CredentialIncidentRef::from_uuid(uuid::Uuid::nil()),
            decision: CredentialOperationDecision::Refresh(RefreshOutcomeDecision::ProviderApplied),
            evidence: CANARY.to_owned(),
        };
        let debug = format!("{command:?}");
        assert!(!debug.contains(CANARY));
        assert!(debug.contains("reconcile"));
    }

    #[test]
    fn reconcile_command_carries_an_incident_evidence_and_a_decision() {
        // The field set is the contract: the incident anchors which ambiguous
        // operation the decision resolves, and the evidence digest anchors
        // what was decided within it.
        const EVIDENCE: &str = "provider support ticket 4417: the call never reached the API";
        let command = CredentialGatewayCommand::Reconcile {
            credential_id: "cred_safe".to_owned(),
            incident: CredentialIncidentRef::from_uuid(uuid::Uuid::nil()),
            decision: CredentialOperationDecision::Refresh(
                RefreshOutcomeDecision::ProviderNotApplied,
            ),
            evidence: EVIDENCE.to_owned(),
        };
        assert_eq!(command.operation(), "reconcile");
        let CredentialGatewayCommand::Reconcile {
            credential_id,
            incident,
            decision,
            evidence,
        } = command
        else {
            panic!("constructed as Reconcile above");
        };
        assert_eq!(credential_id, "cred_safe");
        assert_eq!(
            incident,
            CredentialIncidentRef::from_uuid(uuid::Uuid::nil())
        );
        assert_eq!(
            decision,
            CredentialOperationDecision::Refresh(RefreshOutcomeDecision::ProviderNotApplied)
        );
        assert_eq!(evidence, EVIDENCE);
    }

    #[test]
    fn record_debug_redacts_user_controlled_display_values() {
        const CANARY: &str = "api-gateway-display-never-debug";
        let now = Utc::now();
        let record = CredentialGatewayRecord {
            id: "cred_safe".to_owned(),
            credential_key: "api_key".to_owned(),
            version: 1,
            created_at: now,
            updated_at: now,
            expires_at: None,
            lifecycle: CredentialGatewayLifecycleState::Ready,
            display_name: Some(CANARY.to_owned()),
            description: Some(CANARY.to_owned()),
            tags: BTreeMap::from([(CANARY.to_owned(), CANARY.to_owned())]),
            account: AccountName::new(CANARY),
        };

        let debug = format!("{record:?}");
        assert!(!debug.contains(CANARY));
        assert!(debug.contains("tag_count: 1"));
    }

    #[test]
    fn refresh_not_applied_preserves_never_and_after_without_dynamic_text() {
        let never = CredentialGatewayError::RefreshNotApplied {
            retry: CredentialGatewayRefreshRetry::Never,
        };
        let after = CredentialGatewayError::RefreshNotApplied {
            retry: CredentialGatewayRefreshRetry::After {
                seconds: NonZeroU64::new(17).expect("test delay is non-zero"),
            },
        };

        assert_eq!(never.clone(), never);
        assert_eq!(after.clone(), after);
        assert_ne!(never, after);
    }

    #[test]
    fn adjudication_failures_keep_their_own_gateway_error() {
        // Every known variant, with its exact mapping. The point is that no two
        // of the three reconcile-specific failures collapse into one another or
        // into `Internal`: a caller that cannot tell "nothing to reconcile"
        // from "your evidence contradicts the record" cannot act on either.
        // The conflict row also pins that the recorded pair is carried across,
        // not stripped by the mapping.
        for (error, expected) in [
            (
                RefreshClaimAdjudicationError::NotPoisoned,
                CredentialGatewayError::ReconciliationNotRequired,
            ),
            (
                RefreshClaimAdjudicationError::StaleIncident,
                CredentialGatewayError::ReconciliationStaleIncident,
            ),
            (
                RefreshClaimAdjudicationError::AggregateUnavailable,
                CredentialGatewayError::NotFound,
            ),
            (
                RefreshClaimAdjudicationError::EvidenceConflict {
                    recorded_digest: [7u8; 32],
                    recorded_decision: CredentialOperationDecision::Refresh(
                        RefreshOutcomeDecision::ProviderApplied,
                    ),
                },
                CredentialGatewayError::ReconciliationConflict {
                    recorded_digest: [7u8; 32],
                    recorded_decision: CredentialOperationDecision::Refresh(
                        RefreshOutcomeDecision::ProviderApplied,
                    ),
                },
            ),
            (
                RefreshClaimAdjudicationError::InvalidEvidence,
                CredentialGatewayError::ReconciliationEvidenceInvalid,
            ),
            (
                RefreshClaimAdjudicationError::Storage,
                CredentialGatewayError::Unavailable,
            ),
            (
                RefreshClaimAdjudicationError::AcknowledgementUnknown,
                CredentialGatewayError::OutcomeUnknown,
            ),
            (
                RefreshClaimAdjudicationError::OperationMismatch {
                    recorded_operation: CredentialOperationKind::Revoke,
                },
                CredentialGatewayError::OperationBlocked {
                    operation: CredentialOperationKind::Revoke,
                },
            ),
        ] {
            let rendered = format!("{error:?}");
            assert_eq!(
                CredentialGatewayError::from(error),
                expected,
                "wrong gateway error for {rendered}"
            );
        }
    }

    #[test]
    fn operation_reconciliation_variants_are_distinct_from_each_other_and_lost_acknowledgement() {
        assert_ne!(
            CredentialGatewayError::RefreshReconciliationRequired,
            CredentialGatewayError::OutcomeUnknown
        );
        assert_ne!(
            CredentialGatewayError::RevokeReconciliationRequired,
            CredentialGatewayError::OutcomeUnknown
        );
        assert_ne!(
            CredentialGatewayError::AcquisitionReconciliationRequired,
            CredentialGatewayError::OutcomeUnknown
        );
        assert_ne!(
            CredentialGatewayError::RefreshReconciliationRequired,
            CredentialGatewayError::RevokeReconciliationRequired
        );
        assert_ne!(
            CredentialGatewayError::AcquisitionReconciliationRequired,
            CredentialGatewayError::RefreshReconciliationRequired
        );
    }
}
