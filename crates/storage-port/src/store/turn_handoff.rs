//! Durable handoff from a control-queue claim to an execution turn.
//!
//! A queue claim protects *delivery*, not work. Holding one for the duration
//! of an action makes the queue's reclaim timeout an implicit limit on how long
//! an action may run: a slow action outlives its claim, a sweep redelivers the
//! row, and a second worker starts the same turn while the first is still
//! running it. Extending the claim while the action runs only moves the
//! problem — it turns the queue row into a second, weaker lease competing with
//! the execution aggregate's own.
//!
//! The handoff ends the claim at a definite point instead. Runtime control
//! durably accepts ownership of the execution turn under the aggregate's
//! lease/fence **and** completes the control row in one transaction
//! ([`ExecutionTurnHandoff::accept_control_start`]), so the two can never
//! disagree:
//!
//! - Crash before the commit: the row is still `Processing`, the reclaim sweep
//!   redelivers it, and no turn was ever accepted.
//! - Crash after the commit: the row is completed and the execution holds a
//!   durable lease, so recovery drives from aggregate truth rather than from
//!   the queue ([`TurnRecovery`]).
//!
//! After the handoff the action's duration is governed by the execution lease
//! and persisted recovery state. The queue claim is already finished, so it
//! cannot be extended by how long the action takes.

use core::fmt;
use std::time::Duration;

use crate::error::StorageError;
use crate::ids::{FencingToken, WorkerFlavorRevisionId};
use crate::scope::Scope;

/// Backend acknowledgement of a journal-backed operator decision.
/// Derived from receipt insertion in the same owner transaction; never caller supplied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlObservationAcknowledgement {
    /// The receipt and its observation were newly committed.
    Recorded,
    /// The existing immutable receipt was acknowledged without another observation.
    AlreadyRecorded,
    /// The decision stands, but writing its observation failed and was rolled
    /// back: the decision is not journaled.
    Unrecorded,
    /// The decision stands, but the observation's commit acknowledgement was
    /// lost: whether it is journaled is unknown.
    Unknown,
}

impl ControlObservationAcknowledgement {
    /// Static trace vocabulary; replay never denotes another durable decision.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Recorded => "recorded",
            Self::AlreadyRecorded => "already_recorded",
            Self::Unrecorded => "unrecorded",
            Self::Unknown => "unknown",
        }
    }

    /// Whether the observation is known to be durable. The decision it
    /// observes is definite either way.
    #[must_use]
    pub const fn is_durable(self) -> bool {
        matches!(self, Self::Recorded | Self::AlreadyRecorded)
    }
}

/// Trusted worker request to record a real claimed execution's flavor refusal.
#[derive(Debug)]
pub struct ControlFlavorRefusal<'a> {
    claim: &'a crate::store::ControlClaimToken,
    execution_id: &'a str,
    actual_worker_flavor_revision_id: WorkerFlavorRevisionId,
}
impl<'a> ControlFlavorRefusal<'a> {
    /// Bind the persisted claim to the actual frozen runtime flavor.
    #[must_use]
    pub const fn new(
        claim: &'a crate::store::ControlClaimToken,
        execution_id: &'a str,
        actual_worker_flavor_revision_id: WorkerFlavorRevisionId,
    ) -> Self {
        Self {
            claim,
            execution_id,
            actual_worker_flavor_revision_id,
        }
    }
    /// Stored queue claim identity and tenant boundary.
    #[must_use]
    pub const fn claim(&self) -> &'a crate::store::ControlClaimToken {
        self.claim
    }
    /// Real persisted execution linked by the queue row.
    #[must_use]
    pub const fn execution_id(&self) -> &'a str {
        self.execution_id
    }
    /// Actual linked runtime flavor; the backend derives the expected flavor.
    #[must_use]
    pub const fn actual_worker_flavor_revision_id(&self) -> WorkerFlavorRevisionId {
        self.actual_worker_flavor_revision_id
    }
}
/// Expected and runtime flavors of one flavor-mismatch decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlavorMismatchSnapshot {
    /// Exact flavor retained by the execution aggregate.
    pub expected: WorkerFlavorRevisionId,
    /// Flavor presented by the refused runtime.
    pub actual: WorkerFlavorRevisionId,
}

/// Acknowledged backend decision; no execution lease or queue completion is granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ControlFlavorRefusalOutcome {
    /// The owner decided an exact-flavor mismatch. The decision is definite;
    /// the acknowledgement says whether its journal observation is durable.
    /// An existing receipt reports its own immutable snapshot.
    FlavorMismatch {
        /// The decision's expected and runtime flavors: this decision's own
        /// values, or an existing receipt's immutable snapshot. `None` only
        /// when a receipt exists but its snapshot could not be read; it is
        /// never filled from the retrying runtime.
        snapshot: Option<FlavorMismatchSnapshot>,
        /// Authoritative storage adapter that decided.
        backend: crate::StorageBackendKind,
        /// New durable decision, existing receipt, or a missing observation.
        observation_acknowledgement: ControlObservationAcknowledgement,
    },
    /// Scoped stored queue row verified, but its claim generation advanced.
    ClaimFenced {
        /// Generation presented by the refused delivery.
        attempted_queue_claim_generation: u64,
        /// Current stored generation of that same verified delivery source.
        current_queue_claim_generation: u64,
        /// New durable decision or acknowledgement of the existing immutable receipt.
        observation_acknowledgement: ControlObservationAcknowledgement,
    },
    /// No current supported scoped execution/queue link was verified.
    ClaimSuperseded,
    /// The actual runtime agrees with the backend's retained exact flavor.
    NoMismatch,
}

/// Supported command semantics accepted by the existing execution owner.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ControlTurnCommand {
    /// Arm only the target recorded in the actual persisted Resume command.
    Resume {
        /// `None` preserves the existing untargeted Resume semantics.
        target: Option<crate::dto::ResumeTarget>,
    },
    /// Re-drive a supported nonterminal execution; this grants no rewind capability.
    Restart,
}

impl fmt::Debug for ControlTurnCommand {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl ControlTurnCommand {
    /// Exact command text persisted in the control queue.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Resume { .. } => "Resume",
            Self::Restart => "Restart",
        }
    }

    /// Expected target; storage compares it with the actual claimed row.
    #[must_use]
    pub fn target(&self) -> Option<&crate::dto::ResumeTarget> {
        match self {
            Self::Resume { target } => target.as_ref(),
            Self::Restart => None,
        }
    }
}

/// Single source of scope, execution CAS and actual owner fence.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub enum ControlTurnTransition<'a> {
    /// Accept an existing-state re-drive without inventing a state transition.
    Unchanged {
        /// Execution tenant.
        scope: &'a Scope,
        /// Scoped execution identifier.
        execution_id: &'a str,
        /// Version validated by runtime preflight.
        expected_version: u64,
        /// Actual live owner token, never a historical generation.
        fence: FencingToken,
    },
    /// Existing owner checkpoint, including all journal and outbox effects.
    Checkpoint(&'a crate::TransitionBatch),
}

impl ControlTurnTransition<'_> {
    /// Tenant controlling this transition.
    #[must_use]
    pub fn scope(&self) -> &Scope {
        match self {
            Self::Unchanged { scope, .. } => scope,
            Self::Checkpoint(batch) => batch.scope(),
        }
    }
    /// Execution being accepted.
    #[must_use]
    pub fn execution_id(&self) -> &str {
        match self {
            Self::Unchanged { execution_id, .. } => execution_id,
            Self::Checkpoint(batch) => batch.execution_id(),
        }
    }
    /// Expected persisted CAS version.
    #[must_use]
    pub fn expected_version(&self) -> u64 {
        match self {
            Self::Unchanged {
                expected_version, ..
            } => *expected_version,
            Self::Checkpoint(batch) => batch.expected_version(),
        }
    }
    /// Actual owner fence to validate under the aggregate lock.
    #[must_use]
    pub fn fence(&self) -> FencingToken {
        match self {
            Self::Unchanged { fence, .. } => *fence,
            Self::Checkpoint(batch) => batch.fencing(),
        }
    }
}

/// Atomically accept a claimed Resume/Restart under an already held execution lease.
/// Runtime owns signal matching and state-machine eligibility; these are technical
/// inputs whose persisted scope, command, target, CAS and fence storage rechecks.
pub struct ControlTurnCommit<'a> {
    /// Current control claim.
    claim: crate::store::ControlClaimToken,
    /// Exact live revision reference validated by runtime preflight.
    worker_flavor_revision_id: WorkerFlavorRevisionId,
    /// Expected command and immutable target.
    command: ControlTurnCommand,
    /// State checkpoint or unchanged re-drive, with its sole identity/fence source.
    transition: ControlTurnTransition<'a>,
}

impl<'a> ControlTurnCommit<'a> {
    /// Bind a claimed control command to its exact revision and owner transition.
    pub const fn new(
        claim: crate::store::ControlClaimToken,
        worker_flavor_revision_id: WorkerFlavorRevisionId,
        command: ControlTurnCommand,
        transition: ControlTurnTransition<'a>,
    ) -> Self {
        Self {
            claim,
            worker_flavor_revision_id,
            command,
            transition,
        }
    }

    /// Current control claim.
    pub const fn claim(&self) -> &crate::store::ControlClaimToken {
        &self.claim
    }

    /// Exact live revision validated by runtime preflight.
    pub const fn worker_flavor_revision_id(&self) -> WorkerFlavorRevisionId {
        self.worker_flavor_revision_id
    }

    /// Expected command and immutable target.
    pub const fn command(&self) -> &ControlTurnCommand {
        &self.command
    }

    /// Checkpoint or unchanged transition owned by the current execution fence.
    pub const fn transition(&self) -> &ControlTurnTransition<'a> {
        &self.transition
    }

    /// Replace the expected command while preserving the claim and transition.
    pub fn with_command(mut self, command: ControlTurnCommand) -> Self {
        self.command = command;
        self
    }

    /// Replace the exact worker revision while preserving the claim and transition.
    pub const fn with_worker_flavor_revision_id(
        mut self,
        worker_flavor_revision_id: WorkerFlavorRevisionId,
    ) -> Self {
        self.worker_flavor_revision_id = worker_flavor_revision_id;
        self
    }

    /// Replace the owner transition while preserving the claim and command.
    pub const fn with_transition(mut self, transition: ControlTurnTransition<'a>) -> Self {
        self.transition = transition;
        self
    }
}

impl fmt::Debug for ControlTurnCommit<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ControlTurnCommit")
            .field("command", &self.command)
            .finish_non_exhaustive()
    }
}

/// A runtime-owned admission refusal with no caller-selected payload or source.
///
/// The refusal is authorized by the live execution lease alone. It never
/// changes the aggregate, so it carries no expected version: sibling
/// checkpoints committed meanwhile cannot prevent it from being observed.
#[derive(Debug)]
pub struct ExecutionAdmissionRefusal<'a> {
    scope: &'a Scope,
    execution_id: &'a str,
    fence: FencingToken,
    node_key: &'a nebula_core::NodeKey,
    attempt: u32,
}
impl<'a> ExecutionAdmissionRefusal<'a> {
    /// Describe the actual pre-provider admission refusal of a current owner.
    #[must_use]
    pub const fn new(
        scope: &'a Scope,
        execution_id: &'a str,
        fence: FencingToken,
        node_key: &'a nebula_core::NodeKey,
        attempt: u32,
    ) -> Self {
        Self {
            scope,
            execution_id,
            fence,
            node_key,
            attempt,
        }
    }
    /// Tenant of the existing execution.
    #[must_use]
    pub const fn scope(&self) -> &'a Scope {
        self.scope
    }
    /// Existing execution identity.
    #[must_use]
    pub const fn execution_id(&self) -> &'a str {
        self.execution_id
    }
    /// Existing execution lease authority, not a queue claim.
    #[must_use]
    pub const fn fence(&self) -> FencingToken {
        self.fence
    }
    /// Exact node receiving the admission decision.
    #[must_use]
    pub const fn node_key(&self) -> &'a nebula_core::NodeKey {
        self.node_key
    }
    /// Node attempt, distinct from every lease/claim generation.
    #[must_use]
    pub const fn attempt(&self) -> u32 {
        self.attempt
    }
}

/// Recording a refusal never grants execution authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExecutionAdmissionRefusalOutcome {
    /// A current owner's refusal was attributed to its accepted turn. The
    /// acknowledgement says whether its observation is new, already durable,
    /// or missing; the throttle itself stands either way.
    Attributed {
        /// Actual authoritative storage adapter.
        backend: crate::StorageBackendKind,
        /// New durable decision, existing receipt, or a missing observation.
        observation_acknowledgement: ControlObservationAcknowledgement,
    },
    /// Owner is absent, expired, superseded or outside the execution tenant.
    FencedOut,
    /// No retained accepted-turn marker proves the decision source.
    MissingAcceptedTurn,
}

/// Rejections leave checkpoint, marker and queue untouched. Verified backend
/// refusals may append their own deduplicated execution-control observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
#[non_exhaustive]
pub enum ControlTurnCommitOutcome {
    /// The current owner may continue; this does not mint another lease.
    Accepted {
        /// Validated existing fence.
        fence: FencingToken,
        /// Persisted version after the optional checkpoint.
        new_version: u64,
    },
    /// Claim, command, scope, target or exact live reference no longer matches.
    ClaimSuperseded,
    /// A verified scoped command's stale claim was refused and observed durably.
    ClaimFenced {
        /// Generation presented by the refused delivery.
        attempted_queue_claim_generation: u64,
        /// Current stored generation of that same verified delivery source.
        current_queue_claim_generation: u64,
        /// New durable decision or acknowledgement of the existing immutable receipt.
        observation_acknowledgement: ControlObservationAcknowledgement,
    },
    /// Owner lease was absent, expired or superseded.
    FencedOut {
        /// New durable decision or acknowledgement of the existing immutable receipt.
        observation_acknowledgement: ControlObservationAcknowledgement,
    },
    /// The verified delivery addresses an existing execution of another flavor.
    FlavorMismatch {
        /// The decision's expected and runtime flavors: this decision's own
        /// values, or an existing receipt's immutable snapshot. `None` only
        /// when a receipt exists but its snapshot could not be read; it is
        /// never filled from the retrying runtime.
        snapshot: Option<FlavorMismatchSnapshot>,
        /// New durable decision or acknowledgement of the existing immutable receipt.
        observation_acknowledgement: ControlObservationAcknowledgement,
    },
    /// Runtime must reload and preflight the current aggregate.
    VersionConflict {
        /// Current version within the matched tenant only.
        actual: u64,
        /// New durable decision or acknowledgement of the existing immutable receipt.
        observation_acknowledgement: ControlObservationAcknowledgement,
    },
}

/// Exact preflight and current control claim to hand to the execution owner.
///
/// These fields are technical data. The backend rechecks their relationship to
/// the actual scoped Start row, immutable revision reference and execution CAS.
#[derive(Debug, Clone)]
pub struct ControlStartHandoff<'a> {
    /// Tenant owning both rows.
    scope: &'a Scope,
    /// Execution validated by the runtime's exact preflight.
    execution_id: &'a str,
    /// Current claim on the persisted Start command.
    claim: crate::store::ControlClaimToken,
    /// Holder recorded on the accepted execution lease.
    holder: &'a str,
    /// Backend-clock lease duration, clamped to one second through one day.
    lease_ttl: Duration,
    /// Execution version observed during exact preflight.
    expected_execution_version: u64,
    /// Exact worker flavor validated during preflight.
    worker_flavor_revision_id: WorkerFlavorRevisionId,
}

impl<'a> ControlStartHandoff<'a> {
    /// Bind an exact Start claim to its execution and worker revision.
    pub const fn for_claim(
        scope: &'a Scope,
        execution_id: &'a str,
        claim: crate::store::ControlClaimToken,
        worker_flavor_revision_id: WorkerFlavorRevisionId,
    ) -> ControlStartPreflight<'a> {
        ControlStartPreflight {
            scope,
            execution_id,
            claim,
            worker_flavor_revision_id,
        }
    }

    /// Tenant owning the execution and control row.
    pub const fn scope(&self) -> &Scope {
        self.scope
    }
    /// Execution validated by exact preflight.
    pub const fn execution_id(&self) -> &str {
        self.execution_id
    }
    /// Current generation-bound control claim.
    pub const fn claim(&self) -> &crate::store::ControlClaimToken {
        &self.claim
    }
    /// Holder requested for the execution lease.
    pub const fn holder(&self) -> &str {
        self.holder
    }
    /// Requested execution lease lifetime.
    pub const fn lease_ttl(&self) -> Duration {
        self.lease_ttl
    }
    /// Execution version observed by exact preflight.
    pub const fn expected_execution_version(&self) -> u64 {
        self.expected_execution_version
    }
    /// Exact worker revision observed by exact preflight.
    pub const fn worker_flavor_revision_id(&self) -> WorkerFlavorRevisionId {
        self.worker_flavor_revision_id
    }
    /// Rebind the request to a different tenant for policy and conformance checks.
    pub const fn with_scope(mut self, scope: &'a Scope) -> Self {
        self.scope = scope;
        self
    }
    /// Rebind the request to a different execution for policy and conformance checks.
    pub const fn with_execution_id(mut self, execution_id: &'a str) -> Self {
        self.execution_id = execution_id;
        self
    }
    /// Replace the current claim proof.
    pub fn with_claim(mut self, claim: crate::store::ControlClaimToken) -> Self {
        self.claim = claim;
        self
    }
    /// Replace the expected execution version.
    pub const fn with_expected_execution_version(mut self, version: u64) -> Self {
        self.expected_execution_version = version;
        self
    }
    /// Replace the exact worker revision.
    pub const fn with_worker_flavor_revision_id(
        mut self,
        worker_flavor_revision_id: WorkerFlavorRevisionId,
    ) -> Self {
        self.worker_flavor_revision_id = worker_flavor_revision_id;
        self
    }
    /// Replace the requested lease lifetime.
    pub const fn with_lease_ttl(mut self, lease_ttl: Duration) -> Self {
        self.lease_ttl = lease_ttl;
        self
    }
}

/// Claimed Start awaiting its exact execution preflight version.
#[derive(Debug, Clone)]
#[must_use = "bind the preflight version with `at_version`"]
pub struct ControlStartPreflight<'a> {
    scope: &'a Scope,
    execution_id: &'a str,
    claim: crate::store::ControlClaimToken,
    worker_flavor_revision_id: WorkerFlavorRevisionId,
}

impl<'a> ControlStartPreflight<'a> {
    /// Bind the execution version observed during exact preflight.
    pub fn at_version(self, expected_execution_version: u64) -> ControlStartLease<'a> {
        ControlStartLease {
            scope: self.scope,
            execution_id: self.execution_id,
            claim: self.claim,
            worker_flavor_revision_id: self.worker_flavor_revision_id,
            expected_execution_version,
        }
    }
}

/// Preflighted Start awaiting its explicit execution lease request.
#[derive(Debug, Clone)]
#[must_use = "finish the handoff with `lease_to`"]
pub struct ControlStartLease<'a> {
    scope: &'a Scope,
    execution_id: &'a str,
    claim: crate::store::ControlClaimToken,
    worker_flavor_revision_id: WorkerFlavorRevisionId,
    expected_execution_version: u64,
}

impl<'a> ControlStartLease<'a> {
    /// Request the execution lease that atomically completes this Start claim.
    pub fn lease_to(self, holder: &'a str, lease_ttl: Duration) -> ControlStartHandoff<'a> {
        ControlStartHandoff {
            scope: self.scope,
            execution_id: self.execution_id,
            claim: self.claim,
            holder,
            lease_ttl,
            expected_execution_version: self.expected_execution_version,
            worker_flavor_revision_id: self.worker_flavor_revision_id,
        }
    }
}

/// Atomic Control Start handoff decision; rejected decisions make no writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
#[non_exhaustive]
pub enum ControlStartAcceptance {
    /// Start is completed and the execution lease is durably owned.
    Accepted {
        /// Fence for the accepted execution turn.
        fence: FencingToken,
    },
    /// The claim no longer identifies a current scoped Start for this exact flavor.
    ClaimSuperseded,
    /// An existing live execution lease prevents this handoff.
    TurnHeldByAnotherOwner,
    /// Execution changed after runtime preflight; the caller must preflight again.
    VersionConflict {
        /// Current persisted version in the already matched tenant.
        actual: u64,
    },
}

/// Advisory discovery record; its historical generation is never a lease grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoverableTurn {
    /// Tenant of the originally accepted execution.
    scope: Scope,
    /// Execution requiring runtime eligibility and exact preflight.
    execution_id: String,
    /// Marker generation to recheck after preflight.
    accepted_fencing_generation: u64,
}

impl RecoverableTurn {
    /// Record a recovery candidate discovered from an accepted-turn marker.
    pub fn new(scope: Scope, execution_id: String, accepted_fencing_generation: u64) -> Self {
        Self {
            scope,
            execution_id,
            accepted_fencing_generation,
        }
    }
    /// Tenant of the accepted execution.
    pub const fn scope(&self) -> &Scope {
        &self.scope
    }
    /// Execution requiring exact runtime preflight.
    pub fn execution_id(&self) -> &str {
        &self.execution_id
    }
    /// Historical marker generation to recheck during acceptance.
    pub const fn accepted_fencing_generation(&self) -> u64 {
        self.accepted_fencing_generation
    }
}

/// Bounded scan page, including progress past currently leased executions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoverableTurnPage {
    /// Accepted executions whose leases were absent or expired when scanned.
    turns: Vec<RecoverableTurn>,
    /// Exclusive last scanned execution, or `None` when this pass is exhausted.
    /// An empty `turns` vector can still carry a cursor and must not reset progress.
    next_cursor: Option<String>,
}

impl RecoverableTurnPage {
    /// Build a bounded discovery page and its exclusive continuation cursor.
    pub fn new(turns: Vec<RecoverableTurn>, next_cursor: Option<String>) -> Self {
        Self { turns, next_cursor }
    }
    /// Candidates discovered in this page.
    pub fn turns(&self) -> &[RecoverableTurn] {
        &self.turns
    }
    /// Exclusive continuation cursor, when more rows may remain.
    pub fn next_cursor(&self) -> Option<&str> {
        self.next_cursor.as_deref()
    }
    /// Consume the page into candidates and its continuation cursor.
    pub fn into_parts(self) -> (Vec<RecoverableTurn>, Option<String>) {
        (self.turns, self.next_cursor)
    }
}

/// An execution that the workers of another build left behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftBehindExecution {
    scope: Scope,
    execution_id: String,
    is_due: bool,
}

impl LeftBehindExecution {
    /// Record an execution that another build is due to work on and does not.
    pub const fn new(scope: Scope, execution_id: String, is_due: bool) -> Self {
        Self {
            scope,
            execution_id,
            is_due,
        }
    }
    /// Tenant of the execution.
    pub const fn scope(&self) -> &Scope {
        &self.scope
    }
    /// The execution.
    pub fn execution_id(&self) -> &str {
        &self.execution_id
    }
    /// Whether a command waits for it or a durable timer of it has passed.
    ///
    /// Otherwise a worker has only given up its turn. All that is left may be
    /// to wait for a later timer, as after a restart of that worker, and only
    /// the state of the execution tells.
    pub const fn is_due(&self) -> bool {
        self.is_due
    }
}

/// Runtime's exact preflight applied to an advisory recovery candidate.
#[derive(Debug, Clone)]
pub struct RecoveryTurnHandoff<'a> {
    /// Execution tenant.
    scope: &'a Scope,
    /// Execution to recover.
    execution_id: &'a str,
    /// New holder recorded only if the atomic recheck succeeds.
    holder: &'a str,
    /// Backend-authored lease lifetime, clamped to one second through one day.
    lease_ttl: Duration,
    /// Actual execution version validated during runtime preflight.
    expected_execution_version: u64,
    /// Exact retained flavor validated by that preflight.
    worker_flavor_revision_id: WorkerFlavorRevisionId,
    /// Historical marker generation returned by discovery, not write authority.
    expected_accepted_fencing_generation: u64,
}

impl<'a> RecoveryTurnHandoff<'a> {
    /// Bind a discovered marker to its exact execution and worker revision.
    pub const fn for_candidate(
        scope: &'a Scope,
        execution_id: &'a str,
        worker_flavor_revision_id: WorkerFlavorRevisionId,
        expected_accepted_fencing_generation: u64,
    ) -> RecoveryTurnPreflight<'a> {
        RecoveryTurnPreflight {
            scope,
            execution_id,
            worker_flavor_revision_id,
            expected_accepted_fencing_generation,
        }
    }
    /// Tenant of the recovery candidate.
    pub const fn scope(&self) -> &Scope {
        self.scope
    }
    /// Execution requiring recovery.
    pub const fn execution_id(&self) -> &str {
        self.execution_id
    }
    /// New execution lease holder.
    pub const fn holder(&self) -> &str {
        self.holder
    }
    /// Requested execution lease lifetime.
    pub const fn lease_ttl(&self) -> Duration {
        self.lease_ttl
    }
    /// Execution version validated during preflight.
    pub const fn expected_execution_version(&self) -> u64 {
        self.expected_execution_version
    }
    /// Exact retained worker revision validated during preflight.
    pub const fn worker_flavor_revision_id(&self) -> WorkerFlavorRevisionId {
        self.worker_flavor_revision_id
    }
    /// Historical marker generation that acceptance must recheck.
    pub const fn expected_accepted_fencing_generation(&self) -> u64 {
        self.expected_accepted_fencing_generation
    }

    /// Rebind the candidate to a different tenant for policy and conformance checks.
    pub const fn with_scope(mut self, scope: &'a Scope) -> Self {
        self.scope = scope;
        self
    }
    /// Replace the exact worker revision validated during preflight.
    pub const fn with_worker_flavor_revision_id(
        mut self,
        worker_flavor_revision_id: WorkerFlavorRevisionId,
    ) -> Self {
        self.worker_flavor_revision_id = worker_flavor_revision_id;
        self
    }
    /// Replace the expected marker generation.
    pub const fn with_expected_accepted_fencing_generation(mut self, generation: u64) -> Self {
        self.expected_accepted_fencing_generation = generation;
        self
    }
    /// Replace the execution version observed during preflight.
    pub const fn with_expected_execution_version(mut self, version: u64) -> Self {
        self.expected_execution_version = version;
        self
    }
    /// Replace the requested lease lifetime.
    pub const fn with_lease_ttl(mut self, lease_ttl: Duration) -> Self {
        self.lease_ttl = lease_ttl;
        self
    }
}

/// Recovery candidate awaiting its exact execution preflight version.
#[derive(Debug, Clone)]
#[must_use = "bind the preflight version with `at_version`"]
pub struct RecoveryTurnPreflight<'a> {
    scope: &'a Scope,
    execution_id: &'a str,
    worker_flavor_revision_id: WorkerFlavorRevisionId,
    expected_accepted_fencing_generation: u64,
}

impl<'a> RecoveryTurnPreflight<'a> {
    /// Bind the execution version observed during exact preflight.
    pub const fn at_version(self, expected_execution_version: u64) -> RecoveryTurnLease<'a> {
        RecoveryTurnLease {
            scope: self.scope,
            execution_id: self.execution_id,
            worker_flavor_revision_id: self.worker_flavor_revision_id,
            expected_accepted_fencing_generation: self.expected_accepted_fencing_generation,
            expected_execution_version,
        }
    }
}

/// Preflighted recovery candidate awaiting its explicit lease request.
#[derive(Debug, Clone)]
#[must_use = "finish the handoff with `lease_to`"]
pub struct RecoveryTurnLease<'a> {
    scope: &'a Scope,
    execution_id: &'a str,
    worker_flavor_revision_id: WorkerFlavorRevisionId,
    expected_accepted_fencing_generation: u64,
    expected_execution_version: u64,
}

impl<'a> RecoveryTurnLease<'a> {
    /// Request a fresh execution lease after exact recovery preflight.
    pub const fn lease_to(self, holder: &'a str, lease_ttl: Duration) -> RecoveryTurnHandoff<'a> {
        RecoveryTurnHandoff {
            scope: self.scope,
            execution_id: self.execution_id,
            holder,
            lease_ttl,
            expected_execution_version: self.expected_execution_version,
            worker_flavor_revision_id: self.worker_flavor_revision_id,
            expected_accepted_fencing_generation: self.expected_accepted_fencing_generation,
        }
    }
}

/// Atomic recovery acceptance; rejected candidates change neither lease nor marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
#[non_exhaustive]
pub enum RecoveryTurnAcceptance {
    /// A fresh, durably acknowledged recovery lease.
    Accepted {
        /// Actual execution fence; historical candidate values cannot replace it.
        fence: FencingToken,
    },
    /// Marker, tenant or live exact reference no longer matches this candidate.
    CandidateSuperseded,
    /// A live execution lease currently prevents recovery.
    TurnHeldByAnotherOwner,
    /// Execution changed after preflight.
    VersionConflict {
        /// Current version within the already matched tenant.
        actual: u64,
    },
}

/// Durable owner of the control-claim → execution-turn handoff.
///
/// Implementations **own** both writes and must not delegate to
/// [`crate::store::ExecutionStore::acquire_lease`] plus a separate control-queue
/// acknowledgement — those run as separate operations, and a crash between
/// them is exactly the state this capability exists to make unreachable.
#[async_trait::async_trait]
pub trait ExecutionTurnHandoff: Send + Sync + fmt::Debug {
    /// Record a fixed flavor refusal before exact plan loading, under one owner transaction.
    ///
    /// Backend verifies the scoped real execution and persisted Processing command/target
    /// before deriving expected flavor. No caller payload, lease, or queue acknowledgement
    /// is accepted. Unknown commit acknowledgement grants no execution authority.
    ///
    /// # Errors
    /// Backend failures and invalid stored representations return bounded errors.
    async fn record_control_flavor_refusal(
        &self,
        request: &ControlFlavorRefusal<'_>,
    ) -> Result<ControlFlavorRefusalOutcome, StorageError>;

    /// Closed identity of the owning backend, preserved by decorators.
    fn backend_kind(&self) -> crate::StorageBackendKind;

    /// Commit an existing owner's checkpoint, recovery marker and queue completion.
    ///
    /// All three writes share one atomic boundary. No lease is acquired here.
    /// An unknown commit acknowledgement permits neither new frontier work nor
    /// caller-side queue cleanup; durable recovery resolves the accepted marker.
    ///
    /// # Errors
    /// Invalid envelopes and backend failures return bounded errors. Commit
    /// acknowledgement loss returns [`StorageError::AcknowledgementUnknown`].
    async fn commit_control_turn(
        &self,
        commit: &ControlTurnCommit<'_>,
    ) -> Result<ControlTurnCommitOutcome, StorageError>;

    /// Atomically complete a current Control Start and acquire its execution lease.
    ///
    /// Validate persisted command kind, scope, execution, claim generation and
    /// immutable worker flavor, then execution CAS and lease availability, before
    /// changing either row. Retained references remain routable during catalog
    /// drain; this is ownership transfer for an already admitted execution.
    /// A replayed or foreign claim grants no turn. Only a successful fresh
    /// acknowledgement returns an execution fence; an uncertain commit cannot
    /// be converted to authority by reading the rows afterward.
    ///
    /// # Errors
    /// Backend failures or invalid numeric representations return a bounded
    /// storage error. Rejections before commit leave both rows unchanged.
    /// A lost commit acknowledgement may have completed both writes.
    async fn accept_control_start(
        &self,
        handoff: &ControlStartHandoff<'_>,
    ) -> Result<ControlStartAcceptance, StorageError>;
}

/// Worker-only discovery and acceptance of durable turns that nobody drives
/// and that have something to do: an abandoned turn, and the next turn of a
/// paused execution whose time has come.
///
/// This capability deliberately spans tenants. It is separate from
/// [`ExecutionTurnHandoff`] so a tenant-bound caller can receive the handoff
/// capability without also receiving a global enumeration surface.
#[async_trait::async_trait]
pub trait TurnRecovery: Send + Sync + fmt::Debug {
    /// Closed identity of the backend that owns recovery acceptance.
    fn backend_kind(&self) -> crate::StorageBackendKind;

    /// Scan at most `limit` accepted markers with live references for this exact flavor.
    ///
    /// Only an execution that is created or running counts, or a paused one
    /// whose `next_wake_at` has passed by backend time. So however many
    /// executions wait, they do not hold up the discovery of the others.
    ///
    /// `limit` must be in `1..=256`. Apply flavor and exclusive cursor before the
    /// page limit; evaluate lease expiry using backend time afterward. The cursor
    /// advances past every scanned row, including live leases. Runtime still owns
    /// execution-state eligibility and exact preflight.
    ///
    /// # Errors
    /// Invalid limits and backend failures return bounded storage errors.
    async fn list_recoverable_turns(
        &self,
        flavor: WorkerFlavorRevisionId,
        after: Option<&str>,
        limit: u32,
    ) -> Result<RecoverableTurnPage, StorageError>;

    /// Executions of other builds that something has been due for since before
    /// `due_before`, with no worker on them, in the order of their ids.
    ///
    /// Something is due when a command waits in the control queue, when a
    /// durable timer has passed, or when an accepted turn was given up. A
    /// worker of the execution's own build takes any of these within seconds,
    /// so what stays longer has no such worker. An interrupt does not count:
    /// every build takes it. `due_before` is in the past by the time that the
    /// own build is given; a lease has to have run out, or to have been
    /// released, that long ago as well. A row without the end of a lease was
    /// never leased, or version 0.44 or older released it, and counts as free.
    ///
    /// At most `limit` rows are returned, `limit` is in `1..=256`, and a
    /// shorter page is the last one. `after` is the last execution of the page
    /// before. The list is advisory: it grants no authority over an execution.
    ///
    /// # Errors
    /// Invalid limits and backend failures return bounded storage errors.
    async fn list_left_behind(
        &self,
        flavor: WorkerFlavorRevisionId,
        due_before: chrono::DateTime<chrono::Utc>,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<LeftBehindExecution>, StorageError>;

    /// Recheck marker, exact live reference, CAS and expired lease, then grant once.
    ///
    /// The takeover of an abandoned turn is recorded in the journal of the
    /// execution. The next turn of a paused execution is not one.
    ///
    /// Lease acquisition and marker generation advance commit atomically. A lost
    /// acknowledgement grants no authority; recovery must discover and preflight
    /// again after the uncertain lease expires. Historical executions without an
    /// accepted marker are never inferred from leases or completed queue rows.
    ///
    /// # Errors
    /// Backend and malformed numeric values fail closed. Commit uncertainty returns
    /// [`StorageError::AcknowledgementUnknown`] without a fence.
    async fn accept_recovery_turn(
        &self,
        handoff: &RecoveryTurnHandoff<'_>,
    ) -> Result<RecoveryTurnAcceptance, StorageError>;
}
