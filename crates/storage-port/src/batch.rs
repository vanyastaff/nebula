//! Atomic state-transition unit-of-work.
//!
//! [`TransitionBatch`] is the *only* way to apply a state transition. Its
//! fields are private and its one constructor, [`TransitionBatch::new`],
//! takes every required part — scope, execution id, expected CAS version,
//! lease [`FencingToken`], and the snapshot with its listing — so a batch
//! missing one does not compile. `commit` writes `new_state` + `outbox` + `journal` +
//! `resume_tokens` + `questions` in one transaction (or one mutex-guarded mutation for
//! InMemory), gated by the version CAS *and* the fencing token. This makes
//! a split between durable state and outbox/journal/resume-tokens/questions
//! impossible by construction: there is exactly one call site and one
//! transaction for all of them.
//!
//! The `resume_tokens` field carries at most one [`ResumeTokenRow`] per
//! signal-park: the engine mints the token and pushes the row here so
//! backends insert it atomically with the `Waiting` state snapshot.  See
//! ADR-0099 W-S3c.
use chrono::{DateTime, Utc};

use crate::dto::ResumeTokenRow;
use crate::dto::{ContractBundleRecord, ControlMsg, ExecutionListing, JournalEntry, NewQuestion};
use crate::ids::FencingToken;
use crate::scope::Scope;

/// How a terminal execution transition mutates its execution-owned
/// plan/flavor reference.
///
/// The terminal commit is the execution-owner transaction that releases a
/// live reference or moves it into a rollback window. Backends apply the
/// reference change atomically with the aggregate state, outbox, journal, and
/// resume-token writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionReferenceTransition {
    /// Release the live reference immediately (plain terminal transition).
    ReleaseLive,
    /// Keep the reference in a rollback window until `retain_until`.
    RetainRollback {
        /// Opaque rollback-window identity.
        window_id: [u8; 16],
        /// Absolute expiry of the rollback window.
        retain_until: DateTime<Utc>,
    },
}

/// The atomic transition payload consumed by `ExecutionStore::commit`.
#[derive(Debug, Clone)]
pub struct TransitionBatch {
    scope: Scope,
    execution_id: String,
    expected_version: u64,
    fencing: FencingToken,
    new_state: serde_json::Value,
    /// Queryable projection of `new_state`, written in the same statement.
    listing: ExecutionListing,
    outbox: Vec<ControlMsg>,
    journal: Vec<JournalEntry>,
    /// Resume-token rows to INSERT in the same transaction as the state
    /// snapshot.  Empty on non-signal-park commits.  The INSERT uses
    /// `ON CONFLICT(execution_id, node_key) DO NOTHING` so a crash
    /// re-drive that re-parks the same node does NOT mint a second token.
    resume_tokens: Vec<ResumeTokenRow>,
    /// Questions that nodes parked by this commit ask.
    questions: Vec<NewQuestion>,
    /// Optional execution-owned revision-reference mutation to apply in the
    /// same commit. `None` on non-terminal transitions.
    reference_transition: Option<ExecutionReferenceTransition>,
    /// The contract that the execution runs under from this commit on. `None`
    /// keeps the one it has.
    contract: Option<ContractBundleRecord>,
}

impl TransitionBatch {
    /// A transition of `execution_id` in `scope` from `expected_version`,
    /// under the lease `fencing`, to `state` with its `listing` projection.
    ///
    /// The snapshot and its projection are one argument pair so neither can be
    /// committed without the other. Outbox, journal, resume tokens and the
    /// reference transition start empty; add them with the `with_*` methods.
    #[must_use]
    pub fn new(
        scope: Scope,
        execution_id: impl Into<String>,
        expected_version: u64,
        fencing: FencingToken,
        state: serde_json::Value,
        listing: ExecutionListing,
    ) -> Self {
        Self {
            scope,
            execution_id: execution_id.into(),
            expected_version,
            fencing,
            new_state: state,
            listing,
            outbox: Vec::new(),
            journal: Vec::new(),
            resume_tokens: Vec::new(),
            questions: Vec::new(),
            reference_transition: None,
            contract: None,
        }
    }

    /// Control-queue rows to append in the same transaction.
    #[must_use]
    pub fn with_outbox(mut self, outbox: Vec<ControlMsg>) -> Self {
        self.outbox = outbox;
        self
    }

    /// Journal rows to append in the same transaction.
    #[must_use]
    pub fn with_journal(mut self, journal: Vec<JournalEntry>) -> Self {
        self.journal = journal;
        self
    }

    /// Resume-token rows to INSERT in the same transaction (W-S3c).
    ///
    /// The engine sets one row on a signal-park commit. Backends insert with
    /// `ON CONFLICT(execution_id, node_key) DO NOTHING`, so a crash re-drive
    /// does not produce a duplicate live token.
    #[must_use]
    pub fn with_resume_tokens(mut self, tokens: Vec<ResumeTokenRow>) -> Self {
        self.resume_tokens = tokens;
        self
    }

    /// Questions to store with the commit that parks the nodes that ask them.
    ///
    /// A node has one open question at most, so a second one while the first is
    /// open fails the commit. A commit that ends the execution closes its open
    /// questions, whether the batch says so or not.
    #[must_use]
    pub fn with_questions(mut self, questions: Vec<NewQuestion>) -> Self {
        self.questions = questions;
        self
    }

    /// An execution-owned revision-reference mutation applied atomically with
    /// the transition (terminal commits only).
    #[must_use]
    pub const fn with_reference_transition(
        mut self,
        transition: ExecutionReferenceTransition,
    ) -> Self {
        self.reference_transition = Some(transition);
        self
    }

    /// A contract that takes the place of the execution's own in the same
    /// commit, together with its live plan/flavor reference.
    ///
    /// This is how an execution goes on under another build. The commit is
    /// refused with [`StorageError::InvalidInput`] and changes nothing unless
    /// the contract names the plan and flavor in the new state, this tenant
    /// and the workflow version of the contract it replaces, and the catalog
    /// admits that plan and flavor, as it does for a start.
    ///
    /// It is answered with [`TransitionOutcome::FencedOut`] while a worker has
    /// claimed a command of the execution and not accepted it yet. That worker
    /// is about to take the execution, and would find a build that it does not
    /// know. An interrupt does not count, as every build takes it.
    ///
    /// [`StorageError::InvalidInput`]: crate::StorageError::InvalidInput
    #[must_use]
    pub fn with_contract(mut self, contract: ContractBundleRecord) -> Self {
        self.contract = Some(contract);
        self
    }

    /// Tenant scope this transition applies within.
    #[must_use]
    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    /// Target execution id (opaque string form).
    #[must_use]
    pub fn execution_id(&self) -> &str {
        &self.execution_id
    }

    /// CAS version the caller expects the row to be at.
    #[must_use]
    pub fn expected_version(&self) -> u64 {
        self.expected_version
    }

    /// Lease fencing token; a superseded token is rejected even on a
    /// version match.
    #[must_use]
    pub fn fencing(&self) -> FencingToken {
        self.fencing
    }

    /// Opaque new execution state to persist.
    #[must_use]
    pub fn new_state(&self) -> &serde_json::Value {
        &self.new_state
    }

    /// Listing projection of [`Self::new_state`]; backends write it in the
    /// same statement as the state.
    #[must_use]
    pub const fn listing(&self) -> ExecutionListing {
        self.listing
    }

    /// The same batch retargeted at `scope`: the batch itself, every outbox
    /// row, and every resume-token row. A question carries no scope of its own.
    ///
    /// This is how a tenancy decorator binds a batch to its tenant. Every
    /// other field is carried over unchanged, so adding a field to the batch
    /// can never be silently dropped by a hand-written rebuild.
    #[must_use]
    pub fn rebound_to(&self, scope: &Scope) -> Self {
        let mut batch = self.clone();
        batch.scope = scope.clone();
        for message in &mut batch.outbox {
            message.scope = scope.clone();
        }
        for token in &mut batch.resume_tokens {
            token.scope = scope.clone();
        }
        batch
    }

    /// The same batch with `entries` appended to its journal rows.
    ///
    /// Used by backends that add an owner-written observation to a verified
    /// batch inside their own lock.
    #[must_use]
    pub fn with_appended_journal(&self, entries: impl IntoIterator<Item = JournalEntry>) -> Self {
        let mut batch = self.clone();
        batch.journal.extend(entries);
        batch
    }

    /// Control-queue rows to append in the same transaction.
    #[must_use]
    pub fn outbox(&self) -> &[ControlMsg] {
        &self.outbox
    }

    /// Journal rows to append in the same transaction.
    #[must_use]
    pub fn journal(&self) -> &[JournalEntry] {
        &self.journal
    }

    /// Resume-token rows to INSERT in the same transaction (W-S3c).
    ///
    /// Empty on all non-signal-park commits.  Each backend must INSERT
    /// these rows using `ON CONFLICT(execution_id, node_key) DO NOTHING`
    /// so a crash re-drive that re-parks the same node does not mint a
    /// duplicate live token.
    #[must_use]
    pub fn resume_tokens(&self) -> &[ResumeTokenRow] {
        &self.resume_tokens
    }

    /// Questions to store in the same transaction.
    #[must_use]
    pub fn questions(&self) -> &[NewQuestion] {
        &self.questions
    }

    /// Optional execution-owned revision-reference mutation for this commit.
    ///
    /// `None` for non-terminal transitions.
    #[must_use]
    pub const fn reference_transition(&self) -> Option<ExecutionReferenceTransition> {
        self.reference_transition
    }

    /// The contract that replaces the execution's own, if any.
    #[must_use]
    pub const fn contract(&self) -> Option<&ContractBundleRecord> {
        self.contract.as_ref()
    }
}

/// Result of `ExecutionStore::commit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionOutcome {
    /// CAS + fencing succeeded; the row is now at `new_version`.
    Applied {
        /// Version the row was bumped to.
        new_version: u64,
    },
    /// CAS failed — the row's actual version differs from the expected one.
    VersionConflict {
        /// Version actually persisted at commit time.
        actual: u64,
    },
    /// The caller's fencing token was superseded by a newer lease
    /// generation; the transition was rejected even if the version matched.
    /// For a batch with a contract also: somebody is about to take the
    /// execution ([`TransitionBatch::with_contract`]).
    FencedOut,
}
