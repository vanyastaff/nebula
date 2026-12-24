//! Port-local row/record DTOs.
//!
//! Every type here depends only on `serde` + `serde_json::Value` (plus the
//! port's own [`crate::Scope`]). None of them reference `ActionResult` or any
//! higher-tier type — that would invert the Core-tier dependency direction.
//! Adapters map their backend rows to/from these DTOs at the port edge.

mod control;
mod credential;
mod credential_refresh_retry;
mod described_effect;
mod execution;
mod execution_history;
mod execution_listing;
mod identity;
mod iteration_checkpoint;
mod journal;
mod membership;
mod node_result;
mod operation_ledger;
mod operation_protocol;
mod question;
mod resource_event;
mod resource_handoff;
mod resource_lease;
mod resource_recovery;
mod resource_status;
mod resource_subscription;
mod resume_token;
mod revision_catalog;
mod shared_resource;
mod start_materialization;
mod tenant_provisioning;
mod webhook;
mod workflow;

pub use control::{ControlCommand, ControlMsg, ResumeTarget};
pub use credential::{
    CredentialAdmissionEpoch, CredentialAdmissionEpochError, CredentialCommit, CredentialCreate,
    CredentialMaterial, CredentialMaterialEpoch, CredentialMaterialEpochError,
    CredentialMaterialTransition, CredentialOwner, CredentialRecordState, CredentialReplacement,
    CredentialReplacementFence, CredentialSelector, CredentialTombstone, CredentialVersion,
    CredentialVersionError, MaterialUpdate, SecretBytes, StoredCredential, StoredCredentialHead,
    StoredLiveCredential, StoredTombstonedCredential,
};
pub use credential_refresh_retry::{
    RefreshRetryAdmission, RefreshRetryBlock, RefreshRetryDelay, RefreshRetryDelayError,
    RefreshRetryDiagnosticCode, RefreshRetryDiagnosticCodeError, RefreshRetryEvidence,
    RefreshRetryGate, RefreshRetryKind, RefreshRetryPhase, RefreshRetryProjection,
    RefreshRetrySnapshot, RefreshRetryTransition,
};
pub use described_effect::{
    DescribedEffect, DescribedEffectViolation, EffectDescription, EffectPlace,
    MAX_EFFECT_OPERATION_BYTES, MAX_EFFECT_PLACE_CREDENTIALS, MAX_EFFECT_PLACE_PART_BYTES,
    MAX_SEALED_REQUEST_BYTES, RequestAddress, SealedRequest,
};
pub use execution::{DueTimer, DueTimerCursor, ExecutionRecord, NewExecution};
pub use execution_history::{
    ExecutionHistoryCursor, ExecutionHistoryPage, ExecutionHistoryPageSize,
    ExecutionHistoryPageSizeError, ExecutionHistoryQuery, ExecutionSummary,
};
pub use execution_listing::{
    ExecutionListing, ExecutionListingStatus, ExecutionStatusSet, MicrosInstant,
    UnknownExecutionStatus,
};
pub use identity::{OrgRow, PrincipalKind, ResourceRow, TriggerRow, WorkspaceRow};
pub use iteration_checkpoint::{
    CheckpointSaved, IterationCheckpoint, IterationCheckpointError, IterationCheckpointKey,
    MAX_CHECKPOINT_ITERATION, MAX_ITERATION_CHECKPOINT_KEY_PART_BYTES,
    MAX_ITERATION_CHECKPOINT_STATE_BYTES,
};
pub use journal::JournalEntry;
pub use membership::{
    MembershipRoleParseError, OrgMemberRemoveOutcome, OrgMemberUpsert, OrgMemberUpsertOutcome,
    OrgMembership, OrgMembershipRole, PrincipalOrgMembership, TenantMembershipSnapshot,
    WorkspaceMemberUpsert, WorkspaceMembership, WorkspaceMembershipRole,
};
pub use node_result::{MAX_SUPPORTED_RESULT_SCHEMA_VERSION, NodeResultRecord};
pub use operation_ledger::{
    AttemptGeneration, DestinationCapability, DestinationCapabilityParseError, EffectOccurrenceKey,
    EffectOccurrenceRecord, EffectSlotBinding, EffectSlotId, KnownOutcome,
    MAX_OCCURRENCE_LABEL_BYTES, MAX_PROVIDER_IDEMPOTENCY_KEY_BYTES, OccurrenceLabelViolation,
    OperationLedgerError, OperationProtocolViolation, OperationRecord, OperationState,
    PrepareOutcome, PreparedOperation, ProviderIdempotencyKey, ProviderIdempotencyKeyError,
    RequestFingerprint,
};
pub use operation_protocol::{
    EffectPhase, FrozenOutcomeEvidence, InvocationDisposition, OperationAdvance, OperationCommand,
    OperationProtocolRecord, OutcomeEvidenceSource, PositionRange, PreparedEffectContract,
    PreparedEffectPolicy, PreparedEffectPolicyBuilder, UnsentFailureCode,
};
pub use question::{
    AnswerOutcome, MAX_QUESTION_ANSWER_BYTES, MAX_QUESTION_ASSIGNEE_BYTES, MAX_QUESTION_ASSIGNEES,
    MAX_QUESTION_BODY_BYTES, NewQuestion, OpenQuestionQuery, QuestionAnswer, QuestionAudience,
    QuestionContentError, QuestionCursor, QuestionPage, QuestionPageSize, QuestionPageSizeError,
    QuestionRecipient, QuestionRecord, QuestionStatus, StoredAnswer, UnknownQuestionStatus,
};
pub use resource_event::{
    AcceptResourceEventOutcome, AcceptResourceEventRequest, ClaimedResourceDelivery,
    CompleteResourceDeliveryOutcome, CompleteResourceDeliveryRequest, EventEnvelope,
    EventOccurrenceKey, EventOccurrenceNamespace, ResourceDeliveryCompletion, ResourceDeliveryId,
    ResourceEventAcceptance, ResourceEventId, ResourceEventRecord, ResourceEventState,
    ResourceEventStateParseError, ResourceEventValueError, TerminalDeliveryIneligibility,
    TerminalDeliveryIneligibilityParseError,
};
pub use resource_handoff::{
    AcknowledgeResourceHandoffOutcome, ClaimResourceHandoffsRequest, ClaimedResourceHandoff,
    HeartbeatResourceHandoffRequest, ResourceHandoffClaimRequest, ResourceHandoffClaimToken,
};
pub use resource_lease::{
    AcquireResourceSourceLeaseOutcome, AcquireResourceSourceLeaseRequest,
    ClaimResourceDeliveriesRequest, HeartbeatResourceDeliveryRequest,
    HeartbeatResourceSourceLeaseRequest, ReleaseResourceDeliveryRequest,
    ReleaseResourceSourceLeaseRequest, ResourceDeliveryClaimToken, ResourceLeaseGeneration,
    ResourceLeaseGenerationOverflow, ResourceLeaseHolder, ResourceLeaseTtl,
    ResourceLeaseValueError, ResourceSourceLease, ResourceSourceLeaseToken,
};
pub use resource_recovery::{
    ClaimResourceRuntimeWorkRequest, ScopedClaimedResourceDelivery, ScopedClaimedResourceHandoff,
};
pub use resource_status::{
    LiveResourceStatus, MAX_FAILURE_MESSAGE_BYTES, MAX_FAILURE_SLOT_BYTES,
    MAX_STATUS_WORKER_ID_BYTES, ResourceFailureReason, ResourceStatusFailure, ResourceStatusPhase,
    ResourceStatusSnapshot, ResourceStatusValueError, StatusWorkerId,
};
pub use resource_subscription::{
    PutResourceSubscriptionOutcome, PutResourceSubscriptionRequest, ResourceConsumerIdentity,
    ResourceConsumerKind, ResourceSubscriptionId, ResourceSubscriptionPage,
    ResourceSubscriptionRecord, ResourceSubscriptionState, ResourceSubscriptionStateParseError,
    ResourceSubscriptionValueError, ResourceSubscriptionVersion,
    TransitionResourceSubscriptionRequest,
};
pub use resume_token::{
    ResumeTokenRow, ResumeTokenWaitKind, TokenHash, TokenHashLengthError,
    UnknownResumeTokenWaitKind,
};
pub use revision_catalog::{
    BeginDrainOutcome, ExecutablePlanRecordFormat, PlanFlavorRevisionIds, PlanFlavorRevisionRecord,
    PlanFlavorRevisionTarget, RevisionCatalogError, RevisionInsertOutcome, RevisionRecordBytes,
    RevisionReferenceCounts, WorkerFlavorRecordFormat, WorkerFlavorRevisionRecord,
};
pub use shared_resource::{
    ReconciliationCursor, ResolveSharedResourceOutcome, ResolveSharedResourceRequest,
    ResourceCompatibilityVersion, ResourceConfigurationIdentity, ResourceKind, ResourcePageSize,
    ResourceSlotIdentity, SharedResourceId, SharedResourceIdentity, SharedResourcePage,
    SharedResourceRecord, SharedResourceValueError,
};
pub use start_materialization::{
    ContractBundleFormat, ContractBundleRecord, MAX_CONTRACT_BUNDLE_BYTES, MaterializedStart,
    StartKey, StartReservation, StoredContractBundle, TriggerStartKey,
};
pub use tenant_provisioning::{
    TenantDefaultWorkspaceCreate, TenantOrgCreate, TenantProvisioningConflict,
    TenantProvisioningOutcome, TenantProvisioningRequest, TenantProvisioningRequestError,
};
pub use webhook::{WebhookActivationRecord, WebhookMode};
pub use workflow::{WorkflowActivation, WorkflowRecord, WorkflowVersionRecord};
