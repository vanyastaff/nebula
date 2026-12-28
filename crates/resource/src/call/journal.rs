//! The effect journal seam: the port through which a resource handle's
//! effectful units reach the execution owner that records them.
//!
//! The resource runtime never writes durable effect state. A row an action
//! gets with effect-owner authority
//! ([`Manager::handle_any_journaled`](crate::Manager::handle_any_journaled))
//! carries a [`EffectJournal`]; every `Idempotent`, `Write` or
//! `RecordedRead` unit submitted with
//! [`ResourceHandle::submit`](super::ResourceHandle::submit) or
//! [`ResourceHandle::session`](super::ResourceHandle::session) is driven
//! through it (a `Read` never is):
//!
//! 1. **Submit** — the owner admits the unit with an in-flight [`InFlight`]
//!    ([`admit`](EffectJournal::admit)); a
//!    [closed](EffectJournal::is_closed) owner, or one between two runs,
//!    refuses it. A submission is
//!    lazy: one dropped before its first poll never reaches the owner.
//! 2. **Prepare** — the first poll takes the unit's positional occurrence
//!    label in the owner's one sequence for all its effect units, whatever
//!    their resource or kind
//!    ([`next_occurrence`](EffectJournal::next_occurrence)), and hands the
//!    owner a [`JournalIntent`]; the returned
//!    [`JournalSlot`]'s [`SlotPhase`] replays a recorded outcome, refuses an
//!    unknown one, or lets the unit run.
//! 3. **Grant** — each attempt, after its checkout and credential reads and
//!    before its registration, asks for a [`CallGrant`]: the only authority
//!    for one provider call, within the grant's budget (the unit's deadline
//!    shrinks to it).
//! 4. **Explain / settle** — every granted call is either explained
//!    ([`Crossing`]) or settled ([`CallOutcome`]) exactly once.
//!
//! The engine implements the owner over its operation ledger; this crate
//! only drives the seam.
//!
//! A [`RecordedRead`](Effect::RecordedRead) unit is driven through the
//! seam too ([`Recovery::Observation`]): its answer is settled with the
//! owner before the unit returns it — a settle the owner does not take
//! fails the unit retryably, so the caller never sees an answer a replay
//! would not — and a failure is recorded with
//! [`record_unsent_failure`](EffectJournal::record_unsent_failure) whatever
//! was sent. A plain `Read` never is.

use std::{fmt, num::NonZeroU32, sync::SyncView, time::Duration};

use nebula_core::ResourceKey;

use super::{cost::Effect, declaration::IdempotencyKey};
use crate::{
    dedup::SlotIdentity,
    error::{CredentialUnavailableReason, ErrorKind},
};

/// The owner of a row's execution-owned effects: prepares, grants and
/// records them. Implemented by the engine; object safe
/// (`Arc<dyn EffectJournal>`).
///
/// Every method but [`next_ordinal`](Self::next_ordinal),
/// [`next_occurrence`](Self::next_occurrence),
/// [`release_occurrence`](Self::release_occurrence), [`track`](Self::track)
/// and [`is_closed`](Self::is_closed) is a durable step. A refusal
/// ([`JournalRefusal`]) never means a provider call happened.
#[async_trait::async_trait]
pub trait EffectJournal: Send + Sync + fmt::Debug {
    /// The next ordinal in the owner's one sequence for all its effect
    /// units, in the order units start preparing: positional, whatever the
    /// unit's resource, kind (operation or session), name and version.
    /// Synchronous: it is taken by the unit's first poll, right before
    /// [`prepare`](Self::prepare) — never at submit, so a submission dropped
    /// unpolled takes no position.
    ///
    /// Everything but the position stays out of the occurrence on purpose:
    /// the resource, kind, name and version are part of the effect's
    /// contract, so a changed effect under a recorded occurrence — another
    /// `KEY` or `VERSION`, another resource, a session where an operation
    /// was — is a mismatch the owner refuses with nothing sent, never a
    /// fresh occurrence that sends the effect again. Units polled in another
    /// order than an earlier run polled them meet each other's recorded
    /// positions the same way, across resources and kinds: a different
    /// intent is a mismatch, an identical one is interchangeable.
    fn next_ordinal(&self) -> u32;

    /// The occurrence label of the next effect unit: what the unit's first
    /// poll records its effect under, right before
    /// [`prepare`](Self::prepare).
    ///
    /// Defaults to `unit/v1/#{ordinal:06}` with the
    /// [`next_ordinal`](Self::next_ordinal) — one flat positional sequence.
    /// An owner whose units run in several positional runs (a stateful
    /// action's iterations) overrides it to prefix the run, e.g.
    /// `it{n}/unit/v1/#{ordinal:06}`, restarting the ordinal per run. The
    /// label must be visible ASCII of at most 512 bytes; whatever the
    /// prefix, everything but the position stays out of it (see
    /// [`next_ordinal`](Self::next_ordinal)).
    fn next_occurrence(&self) -> String {
        format!("unit/v1/#{:06}", self.next_ordinal())
    }

    /// The unit labelled `occurrence` stopped preparing: its
    /// [`prepare`](Self::prepare) returned, or it gave up before reaching
    /// the owner or while the owner prepared (cancelled, past its deadline,
    /// dropped). Called once per [`next_occurrence`](Self::next_occurrence),
    /// whatever happened. An owner that refuses a fresh effect above a
    /// position its run never met waits for this before deciding; defaults
    /// to nothing.
    fn release_occurrence(&self, occurrence: &str) {
        let _ = occurrence;
    }

    /// The unit labelled `occurrence` settled — replayed, refused, given up
    /// or finished its last call — so nothing of it can still reach the
    /// provider. Called once per [`next_occurrence`](Self::next_occurrence),
    /// after [`release_occurrence`](Self::release_occurrence): by the unit
    /// runtime when the unit settles, whether or not a caller keeps its
    /// handle, or — for a unit that never settled through its runtime —
    /// when its owned state is dropped. An owner that records which units ran
    /// concurrently uses it to tell a unit that finished before another
    /// began from one still open; defaults to nothing.
    fn finish_occurrence(&self, occurrence: &str) {
        let _ = occurrence;
    }

    /// Durably prepares the effect `intent` describes (recovering an
    /// unacknowledged earlier prepare) and returns its slot.
    ///
    /// # Errors
    ///
    /// Why the owner could not prepare it.
    async fn prepare(&self, intent: &JournalIntent<'_>) -> Result<JournalSlot, JournalRefusal>;

    /// Grants one provider call on `slot`. `Ok` is the only authority for a
    /// provider call, and only within the grant's
    /// [`budget`](CallGrant::budget), when it has one.
    ///
    /// # Errors
    ///
    /// [`JournalRefusal::Unknown`] when the slot's outcome became unknown (an
    /// opaque effect that may have been sent, an exhausted budget, a
    /// stable-key window that passed); otherwise why the owner refused.
    async fn grant(&self, slot: &JournalSlot) -> Result<CallGrant, JournalRefusal>;

    /// Records how a granted `call` crossed the provider boundary, when it
    /// did not settle.
    ///
    /// # Errors
    ///
    /// Why the owner could not record it.
    async fn explain(
        &self,
        slot: &JournalSlot,
        call: CallGrant,
        crossing: Crossing,
    ) -> Result<(), JournalRefusal>;

    /// Records the outcome of a granted `call` (recommitting the exact
    /// evidence when an acknowledgement was lost).
    ///
    /// # Errors
    ///
    /// Why the owner could not record it; the unit then fails with an
    /// unknown outcome.
    async fn settle(
        &self,
        slot: &JournalSlot,
        call: CallGrant,
        outcome: CallOutcome<'_>,
    ) -> Result<(), JournalRefusal>;

    /// The unit of `slot` settled failing with `failure`, and nothing of it
    /// crossed: its last call was explained
    /// [`NotCrossed`](Crossing::NotCrossed), or it failed before a call was
    /// granted — or, for a recorded read ([`Recovery::Observation`]), it
    /// failed with no answer recorded, whatever was sent (its last call
    /// explained first). An owner keeps it to fail the effect the same way when a
    /// later run must not send it again
    /// ([`JournalRefusal::Superseded`]). The unit runtime awaits it before
    /// the unit's failure reaches its caller, so nothing the program runs
    /// after that failure precedes the record. A refusal changes nothing
    /// about the unit's result; an owner that could not record it must fail
    /// closed (hold later effects of its run and defer), never let a later
    /// run replay the effect without it. Defaults to nothing.
    ///
    /// # Errors
    ///
    /// Why the owner did not record it.
    async fn record_unsent_failure(
        &self,
        slot: &JournalSlot,
        failure: UnsentFailure,
    ) -> Result<(), JournalRefusal> {
        let _ = (slot, failure);
        Ok(())
    }

    /// An in-flight ticket held by every submitted unit until it is gone;
    /// the owner drains them before finalizing its node.
    fn track(&self) -> InFlight;

    /// Admits a submitted unit: its in-flight ticket, or why the owner
    /// refuses it — [`Closed`](JournalRefusal::Closed) when it
    /// [closed](Self::is_closed), or
    /// [`BetweenRuns`](JournalRefusal::BetweenRuns) when its units run in
    /// positional runs and none is open. The unit runtime submits through
    /// it. Defaults to [`track`](Self::track) unless closed; an owner whose
    /// runs roll over overrides it so that admission and rollover are one
    /// atomic transition.
    ///
    /// # Errors
    ///
    /// Why the owner refuses the unit; nothing was sent.
    fn admit(&self) -> Result<InFlight, JournalRefusal> {
        if self.is_closed() {
            return Err(JournalRefusal::Closed);
        }
        Ok(self.track())
    }

    /// Whether the owner closed (its node finished): a closed owner refuses
    /// every new unit.
    fn is_closed(&self) -> bool;
}

/// What kind of unit an effect belongs to: its occurrence namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum UnitKind {
    /// A submitted [`Operation`](super::Operation), named by its key.
    Operation,
    /// A session, named by its [`SessionSpec`](super::SessionSpec) name.
    Session,
}

impl UnitKind {
    /// The kind's segment of an occurrence label: `op` or `session`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Operation => "op",
            Self::Session => "session",
        }
    }
}

impl fmt::Display for UnitKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// How the owner recovers an effect whose outcome it does not know, derived
/// from the unit's [`Effect`]: an [`Idempotent`](Effect::Idempotent) unit
/// recovers by [`StableKey`](Self::StableKey) within its key window, a
/// [`Write`](Effect::Write) is [`Opaque`](Self::Opaque), a
/// [`RecordedRead`](Effect::RecordedRead) an
/// [`Observation`](Self::Observation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Recovery {
    /// The provider deduplicates requests carrying the same idempotency key
    /// for `window`: within it, an ambiguous attempt may be sent again
    /// with the same [`IdempotencyKey`].
    StableKey {
        /// How long the provider remembers a key. Non-zero.
        window: Duration,
    },
    /// Nothing tells a repeat apart: an ambiguous attempt is never sent
    /// again, its outcome is unknown until reconciled.
    Opaque,
    /// A recorded read ([`Effect::RecordedRead`]): nothing to recover on the
    /// provider's side. The answer is recorded before the unit returns it;
    /// a call the owner holds no answer for may be asked again (within the
    /// owner's ceiling: a spent one fails the unit
    /// [`Exhausted`](crate::ErrorKind::Exhausted), never with an unknown
    /// outcome), and a failure is recorded whatever was sent, so a run that
    /// must not ask again fails it the same way
    /// ([`JournalRefusal::Superseded`]).
    Observation,
}

impl Recovery {
    /// Stable lowercase name: `stable_key`, `opaque` or `observation`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StableKey { .. } => "stable_key",
            Self::Opaque => "opaque",
            Self::Observation => "observation",
        }
    }
}

/// What an owner prepares: one effect of one unit.
///
/// Derived by the runtime from the operation (or the session spec): its
/// contract is `(operation, version)`, its canonical request the
/// key-sorted JSON of the operation value, its recovery the effect's.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct JournalIntent<'a> {
    /// The row the effect runs against.
    pub resource_key: &'a ResourceKey,
    /// The row's credential slot identity.
    pub binding: &'a SlotIdentity,
    /// The row's configuration as the unit found it when it was prepared:
    /// its [`ResourceConfig::fingerprint`](crate::ResourceConfig::fingerprint)
    /// (a configuration holds no secrets; credentials are bound separately,
    /// by `binding`). An owner binds it into the effect's destination, so an
    /// effect recorded against one configuration (one endpoint) is never
    /// granted again after a reload points the row elsewhere.
    pub config_fingerprint: u64,
    /// Whether an operation or a session.
    pub kind: UnitKind,
    /// The operation key or the session name: unique within the resource.
    pub operation: &'a str,
    /// The operation's interface version: the journal contract, with
    /// `operation`. At least 1.
    pub version: u32,
    /// The unit's declared effect: `Idempotent`, `Write` or `RecordedRead`.
    pub effect: Effect,
    /// How an unknown outcome is recovered.
    pub recovery: Recovery,
    /// Whether a success is recorded with its output (replayed on resume)
    /// or digest-only (a resume fails `Permanent`).
    pub record_output: bool,
    /// Attempts the unit may be granted
    /// ([`Operation::max_attempts`](super::Operation::max_attempts)).
    pub max_invocations: NonZeroU32,
    /// The occurrence label the owner assigned
    /// ([`EffectJournal::next_occurrence`]; `unit/v1/#{ordinal:06}` by
    /// default): visible ASCII, at most 512 bytes. Positional in the owner's
    /// one sequence — the resource,
    /// `kind`, `operation` and `version` are not part of it, so a changed
    /// effect under a recorded occurrence is a mismatch.
    pub occurrence: &'a str,
    /// The canonical request (canonicalization version 1: key-sorted
    /// compact JSON), 1 byte to 1 MiB. Digest it; store, encrypted, only
    /// what [`keepable_request`](Self::keepable_request) returns.
    pub canonical_request: &'a [u8],
    /// The operation declared that its request carries a secret
    /// ([`Operation::holds_secret`](super::Operation::holds_secret)).
    pub holds_secret: bool,
    /// The developer part of the provider idempotency key: 1 to 256 bytes
    /// of visible ASCII.
    pub key_part: Option<&'a str>,
}

impl JournalIntent<'_> {
    /// The request an owner may keep, encrypted, until the outcome of the
    /// effect is known.
    ///
    /// Only a write of one operation is worth keeping, and only when its
    /// bytes say everything the operation needs to be sent again and nothing
    /// that must not be stored. A digest of
    /// [`canonical_request`](Self::canonical_request) is taken either way.
    ///
    /// # Errors
    ///
    /// Why the request must not be kept.
    pub fn keepable_request(&self) -> Result<&[u8], NotKept> {
        if self.kind == UnitKind::Session {
            Err(NotKept::Session)
        } else if !matches!(self.effect, Effect::Idempotent | Effect::Write) {
            Err(NotKept::Read)
        } else if self.holds_secret {
            Err(NotKept::Secret)
        } else if self.canonical_request.len() > MAX_KEPT_REQUEST_LEN {
            Err(NotKept::TooLong)
        } else if holds_redacted(self.canonical_request) {
            Err(NotKept::Secret)
        } else {
            Ok(self.canonical_request)
        }
    }
}

/// Largest canonical request an owner keeps, in bytes.
pub const MAX_KEPT_REQUEST_LEN: usize = 64 * 1024;

/// Why an owner digests a request and does not keep it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum NotKept {
    /// A read changes nothing outside: without an answer it is asked again
    /// by the program that asked it.
    Read,
    /// A session runs a closure of its action: its request alone cannot
    /// repeat it.
    Session,
    /// The request carries a secret: the operation said so, or a secret
    /// value in it serialized redacted.
    Secret,
    /// The request is over [`MAX_KEPT_REQUEST_LEN`].
    TooLong,
}

impl NotKept {
    /// Stable lowercase name: `read`, `session`, `secret` or `too_long`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Session => "session",
            Self::Secret => "secret",
            Self::TooLong => "too_long",
        }
    }
}

/// Whether a value of `canonical` JSON is the text a secret type writes in
/// place of itself. Such a request is not the one that was sent.
fn holds_redacted(canonical: &[u8]) -> bool {
    [
        nebula_schema::SECRET_REDACTED,
        nebula_credential::REDACTED_SENTINEL,
    ]
    .into_iter()
    .any(|sentinel| {
        canonical
            .windows(sentinel.len() + 2)
            .any(|window| match window {
                [b'"', text @ .., b'"'] => text == sentinel.as_bytes(),
                _ => false,
            })
    })
}

impl fmt::Debug for JournalIntent<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JournalIntent")
            .field("resource_key", self.resource_key)
            .field("config_fingerprint", &self.config_fingerprint)
            .field("kind", &self.kind)
            .field("operation", &self.operation)
            .field("version", &self.version)
            .field("effect", &self.effect)
            .field("recovery", &self.recovery)
            .field("record_output", &self.record_output)
            .field("max_invocations", &self.max_invocations)
            .field("occurrence", &self.occurrence)
            .field("canonical_request_len", &self.canonical_request.len())
            .field("holds_secret", &self.holds_secret)
            .field("key_part", &self.key_part.is_some())
            .finish_non_exhaustive()
    }
}

/// Where a prepared effect stands.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SlotPhase {
    /// No outcome is recorded and a call may be granted: the unit runs.
    Runnable,
    /// An outcome is recorded: the unit replays it without a provider call.
    Replay(RecordedOutcome),
    /// The outcome is unknown: the unit fails `OutcomeUnknown` without a
    /// provider call until the effect is reconciled.
    Unknown,
}

/// A recorded outcome, as a resumed unit replays it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecordedOutcome {
    /// The effect applied; its output serialized as JSON.
    Succeeded(Vec<u8>),
    /// The effect applied and only a digest was kept (the unit declared no
    /// recorded output, or its output was over the recording cap).
    OutputUnavailable,
    /// The provider definitively rejected the effect.
    Failed(ErrorKindCode),
}

/// A prepared effect, as its owner identifies it.
///
/// Opaque to the runtime: built by the owner with [`new`](Self::new) and
/// handed back to it on every later step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalSlot {
    id: [u8; 16],
    idempotency_key: IdempotencyKey,
    revision: u64,
    phase: SlotPhase,
}

impl JournalSlot {
    /// The slot `id` at `revision`, whose provider idempotency key is
    /// `idempotency_key`, in `phase`.
    #[must_use]
    pub fn new(
        id: [u8; 16],
        idempotency_key: IdempotencyKey,
        revision: u64,
        phase: SlotPhase,
    ) -> Self {
        Self {
            id,
            idempotency_key,
            revision,
            phase,
        }
    }

    /// The owner's slot id.
    #[must_use]
    pub fn id(&self) -> &[u8; 16] {
        &self.id
    }

    /// The provider idempotency key of the effect.
    #[must_use]
    pub fn idempotency_key(&self) -> &IdempotencyKey {
        &self.idempotency_key
    }

    /// The revision the slot was prepared at.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Where the effect stands.
    #[must_use]
    pub fn phase(&self) -> &SlotPhase {
        &self.phase
    }
}

/// One granted provider call, as its owner identifies it, and how long the
/// owner's guarantees cover it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CallGrant {
    id: [u8; 16],
    budget: Option<Duration>,
}

impl CallGrant {
    /// The call `id`, bounded only by the unit's deadline.
    #[must_use]
    pub const fn from_bytes(id: [u8; 16]) -> Self {
        Self { id, budget: None }
    }

    /// The same call, which must start and finish within `budget` of the
    /// moment the owner hands it out: past it the owner can no longer
    /// vouch for the call (a stable key's deduplication window ends). The
    /// runtime bounds the unit by the earlier of its deadline and the
    /// budget, and refuses a call whose budget is zero.
    #[must_use]
    pub const fn with_budget(mut self, budget: Duration) -> Self {
        self.budget = Some(budget);
        self
    }

    /// The call id.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.id
    }

    /// How long the call may run from the moment it was handed out; `None`
    /// when only the unit's deadline bounds it.
    #[must_use]
    pub const fn budget(&self) -> Option<Duration> {
        self.budget
    }
}

/// How a granted call that did not settle crossed the provider boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Crossing {
    /// Nothing reached the provider, or the provider applied nothing (it
    /// throttled): the call may be granted again.
    NotCrossed,
    /// The request may have been applied: a stable-key effect may be
    /// granted again within its window, an opaque one's outcome is unknown.
    Ambiguous,
}

/// How a granted call settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CallOutcome<'a> {
    /// The effect applied; its output serialized as JSON.
    Applied(&'a [u8]),
    /// The effect applied; only a digest is recorded.
    AppliedWithoutOutput,
    /// The provider definitively rejected the effect.
    Rejected(ErrorKindCode),
}

/// Why an owner refused a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum JournalRefusal {
    /// The owner's store is unavailable.
    Unavailable,
    /// The owner could not learn whether its write was acknowledged.
    AcknowledgementUnknown,
    /// The effect differs from the one recorded under its occurrence (its
    /// operation, version, request or key part changed).
    Mismatch,
    /// The owner closed: its node finished.
    Closed,
    /// The owner lost the lease that authorizes its writes.
    LeaseLost,
    /// The effect's outcome is unknown: no call is granted. For a recorded
    /// read ([`Recovery::Observation`]), whose outcome is never unknown, the
    /// owner's ceiling for asking again is spent: the unit fails
    /// [`Exhausted`](crate::ErrorKind::Exhausted).
    Unknown,
    /// The owner already holds as many effects as it records for one run
    /// of its node: no further effect is prepared.
    SlotCapExceeded,
    /// The owner's units run in positional runs (a stateful action's
    /// iterations) and none is open: a unit submitted between two runs
    /// belongs to neither.
    BetweenRuns,
    /// The effect was recorded and never sent, and a later effect of the
    /// owner's run may since have been applied: sending it now would apply
    /// it out of order. It is not sent; the unit fails as it did when the
    /// run moved past it — with the recorded [`UnsentFailure`]
    /// ([`EffectJournal::record_unsent_failure`]), or `Permanent` when none
    /// was recorded.
    Superseded(Option<UnsentFailure>),
    /// The owner records, with each fresh effect, the lower units of its run
    /// still open, and these are too interleaved — more separate runs of
    /// open positions than it can record — to record exactly. Nothing is
    /// prepared or sent.
    ConcurrencyLimit,
}

impl JournalRefusal {
    /// Stable lowercase name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::AcknowledgementUnknown => "acknowledgement_unknown",
            Self::Mismatch => "mismatch",
            Self::Closed => "closed",
            Self::LeaseLost => "lease_lost",
            Self::Unknown => "unknown",
            Self::SlotCapExceeded => "slot_cap_exceeded",
            Self::BetweenRuns => "between_runs",
            Self::Superseded(_) => "superseded",
            Self::ConcurrencyLimit => "concurrency_limit",
        }
    }
}

impl fmt::Display for JournalRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// An in-flight unit, as its owner counts them: dropping it releases it.
pub struct InFlight {
    /// Only [`Drop`] touches it, through `&mut self`, so `SyncView` makes the
    /// ticket `Sync` without a lock.
    release: SyncView<Option<Box<dyn FnOnce() + Send>>>,
}

impl InFlight {
    /// A ticket that runs `release` once, when it is dropped.
    #[must_use]
    pub fn new(release: impl FnOnce() + Send + 'static) -> Self {
        Self {
            release: SyncView::new(Some(Box::new(release))),
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Some(release) = self.release.as_mut().take() {
            release();
        }
    }
}

impl fmt::Debug for InFlight {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("InFlight").finish_non_exhaustive()
    }
}

/// The closed, secret-free code of a provider's definitive rejection: an
/// [`ErrorKind`] without its payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKindCode {
    /// [`ErrorKind::Transient`].
    Transient,
    /// [`ErrorKind::Permanent`].
    Permanent,
    /// [`ErrorKind::Exhausted`].
    Exhausted,
    /// [`ErrorKind::Backpressure`].
    Backpressure,
    /// [`ErrorKind::NotFound`].
    NotFound,
    /// [`ErrorKind::Cancelled`].
    Cancelled,
    /// [`ErrorKind::Revoked`].
    Revoked,
    /// [`ErrorKind::Ambiguous`].
    Ambiguous,
    /// [`ErrorKind::CredentialUnavailable`].
    CredentialUnavailable,
    /// [`ErrorKind::OutcomeUnknown`].
    OutcomeUnknown,
}

impl ErrorKindCode {
    /// The code of `kind`.
    #[must_use]
    pub fn of(kind: &ErrorKind) -> Self {
        match kind {
            ErrorKind::Transient => Self::Transient,
            ErrorKind::Permanent => Self::Permanent,
            ErrorKind::Exhausted { .. } => Self::Exhausted,
            ErrorKind::Backpressure => Self::Backpressure,
            ErrorKind::NotFound => Self::NotFound,
            ErrorKind::Cancelled => Self::Cancelled,
            ErrorKind::Revoked => Self::Revoked,
            ErrorKind::Ambiguous => Self::Ambiguous,
            ErrorKind::CredentialUnavailable { .. } => Self::CredentialUnavailable,
            ErrorKind::OutcomeUnknown => Self::OutcomeUnknown,
        }
    }

    /// Stable lowercase name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Transient => "transient",
            Self::Permanent => "permanent",
            Self::Exhausted => "exhausted",
            Self::Backpressure => "backpressure",
            Self::NotFound => "not_found",
            Self::Cancelled => "cancelled",
            Self::Revoked => "revoked",
            Self::Ambiguous => "ambiguous",
            Self::CredentialUnavailable => "credential_unavailable",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }

    /// The code [`as_str`](Self::as_str) names.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [
            Self::Transient,
            Self::Permanent,
            Self::Exhausted,
            Self::Backpressure,
            Self::NotFound,
            Self::Cancelled,
            Self::Revoked,
            Self::Ambiguous,
            Self::CredentialUnavailable,
            Self::OutcomeUnknown,
        ]
        .into_iter()
        .find(|code| code.as_str() == name)
    }

    /// The kind a replayed rejection fails with. Only non-retryable kinds
    /// are recorded as rejections; a retryable code is replayed as
    /// `Permanent`, because a recorded rejection is final.
    pub(crate) fn replayed_kind(self) -> ErrorKind {
        match self {
            Self::NotFound => ErrorKind::NotFound,
            Self::Cancelled => ErrorKind::Cancelled,
            Self::Ambiguous => ErrorKind::Ambiguous,
            Self::OutcomeUnknown => ErrorKind::OutcomeUnknown,
            Self::Permanent
            | Self::Transient
            | Self::Exhausted
            | Self::Backpressure
            | Self::Revoked
            | Self::CredentialUnavailable => ErrorKind::Permanent,
        }
    }
}

impl fmt::Display for ErrorKindCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// How a unit that sent nothing failed: its [`ErrorKind`] with the kind's
/// own secret-free payload (an `Exhausted` retry hint, in whole
/// milliseconds; a `CredentialUnavailable` reason). The unit's static detail
/// and sent state are not part of it.
///
/// Recorded by the owner when the unit settles
/// ([`EffectJournal::record_unsent_failure`]) and handed back with
/// [`JournalRefusal::Superseded`], so a run that must not send the effect
/// again fails it the same way the run that moved past it saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UnsentFailure {
    code: ErrorKindCode,
    /// `Exhausted` only: the retry hint, in whole milliseconds.
    retry_after_ms: Option<u64>,
    /// `CredentialUnavailable` only.
    credential: Option<CredentialUnavailableReason>,
}

impl UnsentFailure {
    /// The failure of `kind`.
    #[must_use]
    pub fn of(kind: &ErrorKind) -> Self {
        let (retry_after_ms, credential) = match kind {
            ErrorKind::Exhausted { retry_after } => (
                retry_after
                    .map(|retry_after| u64::try_from(retry_after.as_millis()).unwrap_or(u64::MAX)),
                None,
            ),
            ErrorKind::CredentialUnavailable { reason } => (None, Some(*reason)),
            _ => (None, None),
        };
        Self {
            code: ErrorKindCode::of(kind),
            retry_after_ms,
            credential,
        }
    }

    /// The kind the failure is replayed as: the recorded kind with its
    /// payload.
    #[must_use]
    pub fn kind(self) -> ErrorKind {
        match self.code {
            ErrorKindCode::Transient => ErrorKind::Transient,
            ErrorKindCode::Permanent => ErrorKind::Permanent,
            ErrorKindCode::Exhausted => ErrorKind::Exhausted {
                retry_after: self.retry_after_ms.map(Duration::from_millis),
            },
            ErrorKindCode::Backpressure => ErrorKind::Backpressure,
            ErrorKindCode::NotFound => ErrorKind::NotFound,
            ErrorKindCode::Cancelled => ErrorKind::Cancelled,
            ErrorKindCode::Revoked => ErrorKind::Revoked,
            ErrorKindCode::Ambiguous => ErrorKind::Ambiguous,
            ErrorKindCode::CredentialUnavailable => {
                self.credential.map_or(ErrorKind::Permanent, |reason| {
                    ErrorKind::CredentialUnavailable { reason }
                })
            },
            ErrorKindCode::OutcomeUnknown => ErrorKind::OutcomeUnknown,
        }
    }

    /// The failure's code: its kind
    /// ([`ErrorKindCode::as_str`]), then `@` and the retry hint in
    /// milliseconds for `exhausted`, or `@` and the reason for
    /// `credential_unavailable` — e.g. `exhausted@1500`,
    /// `credential_unavailable@reauth_required`. At most 64 bytes of
    /// `[a-z0-9_@]`.
    #[must_use]
    pub fn code(self) -> String {
        match (self.retry_after_ms, self.credential) {
            (Some(retry_after_ms), _) => format!("{}@{retry_after_ms}", self.code),
            (None, Some(reason)) => format!("{}@{}", self.code, credential_code(reason)),
            (None, None) => self.code.as_str().to_owned(),
        }
    }

    /// The failure a [`code`](Self::code) names; `None` for a code this
    /// version does not know.
    #[must_use]
    pub fn parse(code: &str) -> Option<Self> {
        let (kind, payload) = match code.split_once('@') {
            Some((kind, payload)) => (kind, Some(payload)),
            None => (code, None),
        };
        let code = ErrorKindCode::parse(kind)?;
        let (retry_after_ms, credential) = match (code, payload) {
            (_, None) => (None, None),
            (ErrorKindCode::Exhausted, Some(payload)) => (Some(payload.parse().ok()?), None),
            (ErrorKindCode::CredentialUnavailable, Some(payload)) => {
                (None, Some(credential_reason(payload)?))
            },
            (_, Some(_)) => return None,
        };
        Some(Self {
            code,
            retry_after_ms,
            credential,
        })
    }
}

/// The stable code of a credential `reason`.
const fn credential_code(reason: CredentialUnavailableReason) -> &'static str {
    match reason {
        CredentialUnavailableReason::ReauthRequired => "reauth_required",
        CredentialUnavailableReason::OperationBlocked => "operation_blocked",
        CredentialUnavailableReason::RefreshInFlight => "refresh_in_flight",
        CredentialUnavailableReason::Rebinding => "rebinding",
        CredentialUnavailableReason::CheckUnavailable => "check_unavailable",
        CredentialUnavailableReason::Absent => "absent",
        CredentialUnavailableReason::Refused => "refused",
        CredentialUnavailableReason::HostNotAllowed => "host_not_allowed",
    }
}

/// The credential reason a [`credential_code`] names.
fn credential_reason(code: &str) -> Option<CredentialUnavailableReason> {
    [
        CredentialUnavailableReason::ReauthRequired,
        CredentialUnavailableReason::OperationBlocked,
        CredentialUnavailableReason::RefreshInFlight,
        CredentialUnavailableReason::Rebinding,
        CredentialUnavailableReason::CheckUnavailable,
        CredentialUnavailableReason::Absent,
        CredentialUnavailableReason::Refused,
        CredentialUnavailableReason::HostNotAllowed,
    ]
    .into_iter()
    .find(|reason| credential_code(*reason) == code)
}
