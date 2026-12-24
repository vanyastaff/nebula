//! Durable control-signal outbox trait (cancel/terminate/pause + lease reclaim).
use std::time::Duration;

use crate::dto::ControlMsg;
use crate::error::StorageError;

/// Storage-minted generation of one claim attempt on a queue row.
///
/// Every successful claim mints a strictly greater generation for that row.
/// Reclaim clears ownership but never decrements or reuses a generation, so a
/// generation identifies **one claim attempt** for the lifetime of the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClaimGeneration(u64);

impl ClaimGeneration {
    /// Wrap a generation minted by a storage backend.
    #[must_use]
    pub const fn new(generation: u64) -> Self {
        Self(generation)
    }

    /// The raw generation, for persistence and diagnostics.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for ClaimGeneration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Summary of a single `reclaim_stuck` sweep.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReclaimOutcome {
    /// Rows moved `Processing → Pending` for redelivery.
    pub reclaimed: u64,
    /// Rows moved `Processing → Failed` because the reclaim budget ran out.
    pub exhausted: u64,
}

/// Proof that its holder owns the *current* claim on one control-queue row.
///
/// A stable processor identity cannot fence an ABA reclaim. One runner may
/// claim a command, lose it to the reclaim sweep, and claim it again — at which point an acknowledgement issued against the
/// *first* claim still satisfies `processed_by = <self>` and terminalises a
/// command the second attempt is still dispatching. The generation makes the
/// two attempts distinguishable.
///
/// Storage backends construct this value from the row they transition to
/// `Processing`. Acknowledgement still validates the row id, tenant scope, and
/// generation against durable state, so constructing a value does not bypass
/// the fence.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ControlClaimToken {
    row_id: [u8; 16],
    generation: ClaimGeneration,
    scope: crate::Scope,
}

impl ControlClaimToken {
    /// Construct a token from a claimed row's durable identity.
    #[must_use]
    pub const fn new(row_id: [u8; 16], generation: ClaimGeneration, scope: crate::Scope) -> Self {
        Self {
            row_id,
            generation,
            scope,
        }
    }

    /// The row this claim is for.
    #[must_use]
    pub const fn row_id(&self) -> &[u8; 16] {
        &self.row_id
    }

    /// The claim attempt this token proves ownership of.
    #[must_use]
    pub const fn generation(&self) -> ClaimGeneration {
        self.generation
    }

    /// Tenant scope bound to the claimed row.
    #[must_use]
    pub const fn scope(&self) -> &crate::Scope {
        &self.scope
    }
}

/// One claimed control command: the message plus the token that acknowledges it.
///
/// The two travel together so a caller cannot acknowledge one row with another
/// row's authority.
#[derive(Clone, Debug)]
pub struct ControlClaim {
    /// The claimed control message.
    pub msg: ControlMsg,
    /// Authority to acknowledge exactly this claim attempt.
    pub token: ControlClaimToken,
}

/// Durable control-command outbox.
///
/// `enqueue` is scoped so a low-privilege tenant cannot enqueue a
/// Cancel/Terminate for another tenant's execution (§6.1 confused-deputy
/// mitigation). Ids are typed 16-byte ULIDs (raw bytes on [`ControlMsg`]) —
/// the legacy "UTF-8 of the ULID string" encoding is gone. Acknowledgement is
/// fenced on a storage-minted claim generation, not on the processor identity.
#[async_trait::async_trait]
pub trait ControlQueue: Send + Sync + std::fmt::Debug {
    /// Enqueue a control command (scoped).
    async fn enqueue(&self, msg: &ControlMsg) -> Result<(), StorageError>;

    /// Atomically claim up to `batch_size` pending commands for
    /// `processor`. Postgres uses `FOR UPDATE SKIP LOCKED`; SQLite uses a
    /// single-consumer status flip.
    ///
    /// Interrupt commands ([`ControlCommand::is_interrupt`](crate::dto::ControlCommand::is_interrupt)) are claimed
    /// ahead of the others; within each group the oldest id comes first. A
    /// backlog of `Start` rows therefore cannot hold a `Cancel` back.
    ///
    /// `processor` is recorded for observability only; it carries no
    /// authority. The returned [`ControlClaimToken`] is what acknowledges the
    /// row.
    async fn claim_pending(
        &self,
        processor: &[u8; 16],
        batch_size: u32,
    ) -> Result<Vec<ControlClaim>, StorageError>;

    /// Claim only commands whose persisted execution reference has this exact
    /// flavor, and interrupt commands of every flavor.
    ///
    /// To cancel an execution runs no component of it, so any worker can. The
    /// build that started the execution may be gone for good after an upgrade,
    /// and a cancel that only its workers take would wait forever.
    ///
    /// The execution must agree with the message's scope and retain a live
    /// reference to the exact flavor, or to any one for an interrupt. Apply this predicate before
    /// ordering/limiting and minting claims. Catalog drain does not invalidate
    /// an existing live reference, while a terminally released reference cannot
    /// admit a new delivery. Missing or released references never fall back to
    /// unfiltered claiming or fields decoded from execution JSON.
    ///
    /// Orders interrupts first, as [`Self::claim_pending`] does.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] when the exact-flavor claim cannot be read or
    /// durably acquired.
    async fn claim_pending_for_flavor(
        &self,
        processor: &[u8; 16],
        batch_size: u32,
        worker_flavor: nebula_core::WorkerFlavorRevisionId,
    ) -> Result<Vec<ControlClaim>, StorageError>;

    /// [`Self::claim_pending_for_flavor`] restricted to interrupt commands
    /// ([`ControlCommand::is_interrupt`](crate::dto::ControlCommand::is_interrupt)).
    ///
    /// The consumer calls this when every regular slot holds a dispatch. Those
    /// dispatches can be runs parked on a durable wait, and the command most
    /// likely to be waiting behind them is the `Cancel` for one of them.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] when the claim cannot be read or durably
    /// acquired.
    async fn claim_pending_interrupts_for_flavor(
        &self,
        processor: &[u8; 16],
        batch_size: u32,
        worker_flavor: nebula_core::WorkerFlavorRevisionId,
    ) -> Result<Vec<ControlClaim>, StorageError>;

    /// Mark a claimed command completed.
    ///
    /// Fenced on `(row id, status = Processing, claim generation)`. A token
    /// from a superseded claim changes nothing and returns
    /// [`StorageError::FencedOut`]; an unknown row returns
    /// [`StorageError::NotFound`].
    async fn mark_completed(&self, claim: &ControlClaimToken) -> Result<(), StorageError>;

    /// Mark a claimed command failed (records `error`). Same generation fence
    /// as [`Self::mark_completed`].
    async fn mark_failed(&self, claim: &ControlClaimToken, error: &str)
    -> Result<(), StorageError>;

    /// Return a claimed command to `Pending` so the next poll redelivers it.
    ///
    /// For a dispatch that could not be completed *now* but is expected to
    /// succeed shortly — momentary lease contention, say. Without this the only
    /// way back to `Pending` is the reclaim sweep, which by design waits
    /// minutes: correct for detecting a runner that died mid-dispatch, far too
    /// slow for a command that merely arrived a few milliseconds early. A user
    /// waiting on a cancel would feel every second of it.
    ///
    /// Same generation fence as [`Self::mark_completed`], so a superseded claim
    /// cannot release a row another processor now owns. The reclaim budget is
    /// deliberately **not** consumed: this is an ordinary retry, not evidence of
    /// a stuck row, and burning the budget here would eventually fail a command
    /// that was never in trouble.
    async fn release_claim(&self, claim: &ControlClaimToken) -> Result<(), StorageError>;

    /// Reclaim rows stuck in `Processing` past `reclaim_after`. Rows under
    /// the `max_reclaim_count` budget go back to `Pending`; rows past it go
    /// to `Failed`.
    async fn reclaim_stuck(
        &self,
        reclaim_after: Duration,
        max_reclaim_count: u32,
    ) -> Result<ReclaimOutcome, StorageError>;

    /// Delete `Completed` and `Failed` rows last claimed more than
    /// `retention` ago; returns the count deleted. `Pending` and `Processing`
    /// rows are never deleted.
    async fn cleanup(&self, retention: Duration) -> Result<u64, StorageError>;
}
