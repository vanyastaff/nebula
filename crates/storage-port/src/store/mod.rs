//! Repository traits — ISP-segregated, object-safe, `#[async_trait]`.
//!
//! One atomic aggregate ([`crate::store::ExecutionStore`]) owns the §12.2 unit (state
//! transition + outbox + journal). All read-only and non-atomic concerns are
//! separate role traits so no impl becomes a god-object and consumers depend
//! only on what they use. Every trait is `dyn`-compatible — the engine/api
//! consume them as `Arc<dyn …>`.

mod checkpoint;
mod control_queue;
mod credential;
mod credential_refresh_schedule;
mod execution;
mod idempotency;
mod identity;
mod journal;
mod node_result;
mod operation_ledger;
mod question;
mod refresh_claim;
mod request_vault;
mod resource_status;
mod resource_subscription;
mod resume_producer;
mod resume_token;
mod revision_catalog;
mod start_acceptance;
mod turn_handoff;
mod webhook;
mod workflow;

pub use crate::dto::RevisionCatalogError;
pub use checkpoint::CheckpointStore;
pub use control_queue::{
    ClaimGeneration, ControlClaim, ControlClaimToken, ControlQueue, ReclaimOutcome,
};
pub use credential::{
    CredentialAlreadyExistsKey, CredentialPersistence, CredentialPersistenceError,
    StoredCredentialOperationalHead,
};
pub use credential_refresh_schedule::{
    CredentialRefreshCursor, CredentialRefreshHorizon, CredentialRefreshHorizonError,
    CredentialRefreshPageSize, CredentialRefreshPageSizeError, CredentialRefreshSchedule,
    CredentialRefreshScheduleError, DueCredentialRefresh, MAX_CREDENTIAL_REFRESH_HORIZON_SECS,
};
pub use execution::{ExecutionRetention, ExecutionStore};
pub use idempotency::IdempotencyGuard;
pub use identity::{
    MembershipStore, OrgStore, ResourceStore, TenantProvisioningStore, TriggerStore, WorkspaceStore,
};
pub use journal::ExecutionJournalReader;
pub use node_result::NodeResultStore;
pub use operation_ledger::{OperationLedger, OperationLedgerAdjudicator};
pub use question::QuestionStore;
pub use refresh_claim::{
    ClaimAttempt, ClaimToken, CredentialIncidentRef, CredentialOperationDecision,
    CredentialOperationIntent, CredentialOperationKind, CredentialOperationStatus, ExpiredClaim,
    HeartbeatError, MAX_ADJUDICATION_EVIDENCE_BYTES, ReauthEscalation, RefreshAdjudication,
    RefreshClaim, RefreshClaimAdjudicationError, RefreshClaimAdjudicator, RefreshClaimError,
    RefreshClaimReclaimer, RefreshClaimStore, RefreshOutcomeDecision, ReplicaId,
    RevokeOutcomeDecision, SentinelEscalationPolicy, SentinelEscalationPolicyError, SentinelState,
};
pub use request_vault::{RequestVault, RequestVaultError};
pub use resource_status::ResourceStatusStore;
pub use resource_subscription::{
    ResourceEventFanoutStore, ResourceExecutionHandoffStore, ResourceRuntimeRecovery,
    ResourceSourceLeaseStore, ResourceSubscriptionStore, SharedResourceStore,
};
pub use resume_producer::ResumeProducer;
pub use resume_token::ResumeTokenStore;
pub use revision_catalog::{PlanFlavorCatalog, PlanFlavorCatalogAdmin, PlanFlavorCatalogWriter};
pub use start_acceptance::{
    FingerprintVersion, StartAcceptanceStore, StartContractIdentity, StartFingerprint,
    StartMaterialization, StartMaterializationError, StartReservationMaintenance,
    StartRevisionRejection,
};
pub use turn_handoff::{
    ControlFlavorRefusal, ControlFlavorRefusalOutcome, ControlObservationAcknowledgement,
    ControlStartAcceptance, ControlStartHandoff, ControlTurnCommand, ControlTurnCommit,
    ControlTurnCommitOutcome, ControlTurnTransition, ExecutionAdmissionRefusal,
    ExecutionAdmissionRefusalOutcome, ExecutionTurnHandoff, FlavorMismatchSnapshot,
    LeftBehindExecution, RecoverableTurn, RecoverableTurnPage, RecoveryTurnAcceptance,
    RecoveryTurnHandoff, TurnRecovery,
};
pub use webhook::WebhookActivationStore;
pub use workflow::{WorkflowPublicationError, WorkflowStore, WorkflowVersionStore};
