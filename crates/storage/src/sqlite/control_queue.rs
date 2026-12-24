//! SQLite `ControlQueue` + `ExecutionJournalReader` over
//! `execution_control_queue` and `execution_journal`.
//!
//! The queue is a single-consumer status flip (no `FOR UPDATE SKIP
//! LOCKED` equivalent — spec §5 SQLite boundary, documented not hidden).
//! Ids are the raw 16-byte ULID (`BLOB`), never UTF-8-of-ULID. `enqueue`
//! carries the tenant `Scope`; `mark_*` are fenced by the claiming
//! processor. Claim and reclaim instants are integer microseconds from
//! SQLite's clock ([`NOW_MICROS`]), the clock execution leases use.

use std::time::Duration;

use nebula_storage_port::dto::{ControlMsg, JournalEntry};
use nebula_storage_port::store::{
    ClaimGeneration, ControlClaim, ControlClaimToken, ControlQueue, ExecutionJournalReader,
    ReclaimOutcome,
};
use nebula_storage_port::{Scope, StorageError};
use sqlx::{Row, SqlitePool};

use crate::sql_error::{foreign_key_not_found, storage_error};

/// The current instant as integer microseconds since the Unix epoch.
pub(super) const NOW_MICROS: &str =
    "CAST((julianday('now') - 2440587.5) * 86400000000.0 AS INTEGER)";

/// `age` in microseconds for a `NOW_MICROS - ?` cutoff (saturating).
pub(super) fn age_micros(age: Duration) -> i64 {
    i64::try_from(age.as_micros()).unwrap_or(i64::MAX)
}

/// Decode a stored `reclaim_count`; a negative or oversized value is corrupt.
pub(super) fn decode_reclaim_count(value: i64) -> Result<u32, StorageError> {
    u32::try_from(value)
        .map_err(|_| StorageError::Corrupt("column `reclaim_count` is out of range".into()))
}

/// Decode a nullable `resume_target` JSON column.
pub(super) fn decode_resume_target<T: serde::de::DeserializeOwned>(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<Option<T>, StorageError> {
    row.try_get::<Option<String>, _>("resume_target")
        .map_err(storage_error)?
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| StorageError::Corrupt("column `resume_target` is not a resume target".into()))
}

/// Insert one `Pending` control message — the single insert shape of
/// `enqueue`, the execution outbox and the resume producer. A message that
/// names no execution in its tenant is `NotFound { entity: "execution" }`;
/// a taken id is `Duplicate { entity: "control_queue" }`.
pub(super) async fn insert_control_message<'e, E>(
    executor: E,
    msg: &ControlMsg,
) -> Result<(), StorageError>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let resume_target = msg
        .resume_target
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(StorageError::from)?;
    sqlx::query(
        "INSERT INTO execution_control_queue \
         (org_id, workspace_id, execution_id, id, command, status, \
          resume_target, w3c_traceparent, reclaim_count) \
         VALUES (?, ?, ?, ?, ?, 'Pending', ?, ?, ?)",
    )
    .bind(&msg.scope.org_id)
    .bind(&msg.scope.workspace_id)
    .bind(&msg.execution_id)
    .bind(msg.id.as_slice())
    .bind(msg.command.as_str())
    .bind(resume_target)
    .bind(msg.w3c_traceparent.as_deref())
    .bind(i64::from(msg.reclaim_count))
    .execute(executor)
    .await
    .map_err(
        |error| match foreign_key_not_found(error, "execution", &msg.execution_id) {
            StorageError::Duplicate { detail, .. } => StorageError::Duplicate {
                entity: "control_queue",
                detail,
            },
            other => other,
        },
    )?;
    Ok(())
}

fn decode_message(row: &sqlx::sqlite::SqliteRow, id: [u8; 16]) -> Result<ControlMsg, StorageError> {
    let resume_target = decode_resume_target(row)?;
    Ok(ControlMsg {
        id,
        execution_id: row.try_get("execution_id").map_err(storage_error)?,
        scope: Scope::new(
            row.try_get::<String, _>("workspace_id")
                .map_err(storage_error)?,
            row.try_get::<String, _>("org_id").map_err(storage_error)?,
        ),
        command: decode_command(&row.try_get::<String, _>("command").map_err(storage_error)?)?,
        w3c_traceparent: row.try_get("w3c_traceparent").map_err(storage_error)?,
        reclaim_count: decode_reclaim_count(row.try_get("reclaim_count").map_err(storage_error)?)?,
        resume_target,
    })
}

/// SQLite-backed durable-outbox handle.
#[derive(Clone, Debug)]
pub struct SqliteControlQueue {
    pool: SqlitePool,
}

impl SqliteControlQueue {
    /// Wrap a pool whose schema was installed via [`super::init_schema`].
    #[must_use]
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Exact-flavor claim with the interrupts of every flavor, interrupts first; `interrupts_only` drops every
    /// other command from the candidate set.
    async fn claim_for_flavor(
        &self,
        processor: &[u8; 16],
        batch_size: u32,
        worker_flavor: nebula_core::WorkerFlavorRevisionId,
        interrupts_only: bool,
    ) -> Result<Vec<ControlClaim>, StorageError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage_error)?;
        let claim = format!(
            "UPDATE execution_control_queue SET status = 'Processing', \
                 processed_by = ?, processed_at = {NOW_MICROS}, \
                 claim_generation = claim_generation + 1 \
             WHERE status = 'Pending' AND id IN ( \
                 SELECT c.id FROM execution_control_queue c \
                 WHERE c.status = 'Pending' \
                   AND (? = 0 OR c.command IN ('Cancel', 'Terminate')) \
                   AND EXISTS ( \
                     SELECT 1 FROM execution_revision_references r \
                     WHERE r.org_id = c.org_id AND r.workspace_id = c.workspace_id \
                       AND r.execution_id = c.execution_id \
                       AND r.reference_state = 'live' \
                       AND (r.worker_flavor_id = ? OR c.command IN ('Cancel', 'Terminate')) \
                 ) ORDER BY c.command IN ('Cancel', 'Terminate') DESC, c.id LIMIT ? \
             ) RETURNING id, execution_id, workspace_id, org_id, command, \
                 w3c_traceparent, reclaim_count, resume_target, claim_generation"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(claim))
            .bind(processor.as_slice())
            .bind(interrupts_only)
            .bind(worker_flavor.as_bytes().as_slice())
            .bind(i64::from(batch_size.clamp(1, 256)))
            .fetch_all(&mut *tx)
            .await
            .map_err(storage_error)?;
        let claims = rows
            .into_iter()
            .map(|row| {
                let id = decode_id(&row.try_get::<Vec<u8>, _>("id").map_err(storage_error)?)?;
                let generation = row.try_get("claim_generation").map_err(storage_error)?;
                let msg = decode_message(&row, id)?;
                let token = ControlClaimToken::new(
                    id,
                    decode_generation(generation, &id)?,
                    msg.scope.clone(),
                );
                Ok(ControlClaim { msg, token })
            })
            .collect::<Result<Vec<_>, StorageError>>()?;
        tx.commit().await.map_err(storage_error)?;
        tracing::debug!(
            claimed = claims.len(),
            interrupts_only,
            "claimed exact-flavor control commands"
        );
        Ok(claims)
    }

    /// Explain why a fenced acknowledgement matched no row.
    ///
    /// The fenced `UPDATE` reports only "zero rows", which conflates "the row
    /// is gone" with "this token is stale". An absent row is a lost write; a
    /// superseded token is the fence doing its job. The follow-up read runs on
    /// the failure path only.
    async fn unacknowledgeable(
        &self,
        claim: &ControlClaimToken,
    ) -> Result<StorageError, StorageError> {
        let exists: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM execution_control_queue \
                 WHERE id = ? AND workspace_id = ? AND org_id = ?",
        )
        .bind(claim.row_id().as_slice())
        .bind(&claim.scope().workspace_id)
        .bind(&claim.scope().org_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage_error)?;
        Ok(if exists.is_some() {
            StorageError::FencedOut {
                entity: "control_queue",
                id: ulid_hex(claim.row_id()),
            }
        } else {
            StorageError::NotFound {
                entity: "control_queue",
                id: ulid_hex(claim.row_id()),
            }
        })
    }
}

/// Hex-encode a 16-byte ULID without the optional `hex` crate.
fn ulid_hex(id: &[u8; 16]) -> String {
    id.iter().fold(String::with_capacity(32), |mut s, b| {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Widen a persisted generation to the port's `u64`.
///
/// A negative value is persisted corruption, and treating it as `0` would make
/// a stale token match. Fail closed instead.
fn decode_generation(generation: i64, id: &[u8; 16]) -> Result<ClaimGeneration, StorageError> {
    u64::try_from(generation)
        .map(ClaimGeneration::new)
        .map_err(|_| {
            StorageError::Serialization(format!(
                "invalid control_queue claim_generation {generation} (id={})",
                ulid_hex(id)
            ))
        })
}

/// Narrow a token's generation for binding against the `INTEGER` column.
///
/// A generation beyond `i64::MAX` cannot name a persisted row, so binding a
/// saturated value would fence against the wrong row. Fail closed instead.
fn generation_bind(claim: &ControlClaimToken) -> Result<i64, StorageError> {
    i64::try_from(claim.generation().get()).map_err(|_| {
        StorageError::Serialization(format!(
            "control_queue claim generation {} exceeds the persisted range (id={})",
            claim.generation(),
            ulid_hex(claim.row_id())
        ))
    })
}

fn decode_command(s: &str) -> Result<nebula_storage_port::dto::ControlCommand, StorageError> {
    use nebula_storage_port::dto::ControlCommand as C;
    match s {
        "Start" => Ok(C::Start),
        "Cancel" => Ok(C::Cancel),
        "Terminate" => Ok(C::Terminate),
        "Resume" => Ok(C::Resume),
        "Restart" => Ok(C::Restart),
        _ => Err(StorageError::Serialization(
            "column `command` holds an unknown control command".into(),
        )),
    }
}

fn decode_id(bytes: &[u8]) -> Result<[u8; 16], StorageError> {
    <[u8; 16]>::try_from(bytes).map_err(|_| {
        StorageError::Serialization(format!(
            "control-queue id must be 16 bytes, got {}",
            bytes.len()
        ))
    })
}

#[async_trait::async_trait]
impl ControlQueue for SqliteControlQueue {
    async fn enqueue(&self, msg: &ControlMsg) -> Result<(), StorageError> {
        insert_control_message(&self.pool, msg).await
    }

    async fn claim_pending(
        &self,
        processor: &[u8; 16],
        batch_size: u32,
    ) -> Result<Vec<ControlClaim>, StorageError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage_error)?;
        let rows = sqlx::query(
            "SELECT id, execution_id, workspace_id, org_id, command, \
                    w3c_traceparent, reclaim_count, resume_target \
             FROM execution_control_queue WHERE status = 'Pending' \
             ORDER BY command IN ('Cancel', 'Terminate') DESC, id LIMIT ?",
        )
        .bind(i64::from(batch_size.clamp(1, 256)))
        .fetch_all(&mut *tx)
        .await
        .map_err(storage_error)?;
        let mut claimed = Vec::with_capacity(rows.len());
        for row in rows {
            let id_bytes: Vec<u8> = row.try_get("id").map_err(storage_error)?;
            let id = decode_id(&id_bytes)?;
            // The claim flip is conditional on the row still being
            // `Pending`: a concurrent consumer or a reclaim sweep can
            // move it to `Processing`/`Pending`-with-bumped-reclaim
            // between the SELECT above and this UPDATE. Without the
            // `AND status = 'Pending'` guard the UPDATE would be a no-op
            // yet the message would still be pushed — returning work this
            // worker does not actually own (a double-claim). Only push
            // when this UPDATE actually won the row (`rows_affected == 1`).
            // `claim_generation` is incremented by the same statement that
            // makes the row `Processing`, and `RETURNING` hands back the value
            // this claim minted — no separate read a concurrent claim could
            // interleave with.
            let claim = format!(
                "UPDATE execution_control_queue \
                 SET status = 'Processing', processed_by = ?, \
                     processed_at = {NOW_MICROS}, \
                     claim_generation = claim_generation + 1 \
                 WHERE id = ? AND status = 'Pending' \
                 RETURNING claim_generation"
            );
            let minted: Option<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(claim))
                .bind(processor.as_slice())
                .bind(id_bytes.as_slice())
                .fetch_optional(&mut *tx)
                .await
                .map_err(storage_error)?;
            let Some(generation) = minted else {
                continue;
            };
            let msg = decode_message(&row, id)?;
            let token =
                ControlClaimToken::new(id, decode_generation(generation, &id)?, msg.scope.clone());
            claimed.push(ControlClaim { msg, token });
        }
        tx.commit().await.map_err(storage_error)?;
        Ok(claimed)
    }

    async fn claim_pending_for_flavor(
        &self,
        processor: &[u8; 16],
        batch_size: u32,
        worker_flavor: nebula_core::WorkerFlavorRevisionId,
    ) -> Result<Vec<ControlClaim>, StorageError> {
        self.claim_for_flavor(processor, batch_size, worker_flavor, false)
            .await
    }

    async fn claim_pending_interrupts_for_flavor(
        &self,
        processor: &[u8; 16],
        batch_size: u32,
        worker_flavor: nebula_core::WorkerFlavorRevisionId,
    ) -> Result<Vec<ControlClaim>, StorageError> {
        self.claim_for_flavor(processor, batch_size, worker_flavor, true)
            .await
    }

    async fn mark_completed(&self, claim: &ControlClaimToken) -> Result<(), StorageError> {
        let rows_updated = sqlx::query(
            "UPDATE execution_control_queue SET status = 'Completed' \
             WHERE id = ? AND workspace_id = ? AND org_id = ? \
               AND status = 'Processing' AND claim_generation = ?",
        )
        .bind(claim.row_id().as_slice())
        .bind(&claim.scope().workspace_id)
        .bind(&claim.scope().org_id)
        .bind(generation_bind(claim)?)
        .execute(&self.pool)
        .await
        .map_err(storage_error)?
        .rows_affected();
        if rows_updated == 0 {
            return Err(self.unacknowledgeable(claim).await?);
        }
        Ok(())
    }

    async fn mark_failed(
        &self,
        claim: &ControlClaimToken,
        error: &str,
    ) -> Result<(), StorageError> {
        let rows_updated = sqlx::query(
            "UPDATE execution_control_queue \
             SET status = 'Failed', error_message = ? \
             WHERE id = ? AND workspace_id = ? AND org_id = ? \
               AND status = 'Processing' AND claim_generation = ?",
        )
        .bind(error)
        .bind(claim.row_id().as_slice())
        .bind(&claim.scope().workspace_id)
        .bind(&claim.scope().org_id)
        .bind(generation_bind(claim)?)
        .execute(&self.pool)
        .await
        .map_err(storage_error)?
        .rows_affected();
        if rows_updated == 0 {
            return Err(self.unacknowledgeable(claim).await?);
        }
        Ok(())
    }

    async fn release_claim(&self, claim: &ControlClaimToken) -> Result<(), StorageError> {
        // Clear `processed_by` / `processed_at` along with the status: a row
        // returned to `Pending` must look unclaimed, or an immediate re-claim
        // would carry stale bookkeeping into the reclaim sweep's staleness
        // check. `reclaim_count` is deliberately untouched — this is a retry,
        // not a symptom of a stuck row.
        let rows_updated = sqlx::query(
            "UPDATE execution_control_queue \
             SET status = 'Pending', processed_by = NULL, processed_at = NULL \
             WHERE id = ? AND workspace_id = ? AND org_id = ? \
               AND status = 'Processing' AND claim_generation = ?",
        )
        .bind(claim.row_id().as_slice())
        .bind(&claim.scope().workspace_id)
        .bind(&claim.scope().org_id)
        .bind(generation_bind(claim)?)
        .execute(&self.pool)
        .await
        .map_err(storage_error)?
        .rows_affected();
        if rows_updated == 0 {
            return Err(self.unacknowledgeable(claim).await?);
        }
        Ok(())
    }

    async fn reclaim_stuck(
        &self,
        reclaim_after: Duration,
        max_reclaim_count: u32,
    ) -> Result<ReclaimOutcome, StorageError> {
        // A claim is stuck once SQLite's clock passed its claim instant by
        // `reclaim_after`; the same clock stamped `processed_at`.
        let reclaim_after = age_micros(reclaim_after);
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage_error)?;
        // Exhausted rows (past the reclaim budget) → Failed.
        //
        // A `command = 'Resume'` row is EXEMPT (ADR-0099 W-S3b): a Resume does
        // no work of its own and cannot poison-loop, so the reclaim budget must
        // never force-Fail it. Engine liveness (`acquire_lease`'s dead-vs-live
        // oracle) and the wait's own timeout are the only terminal authorities
        // for a parked Resume. The paired REDELIVER branch widens to catch the
        // exempt Resume at `reclaim_count >= max`, so it keeps redelivering
        // (observably) rather than wedging in `Processing`.
        let exhaust = format!(
            "UPDATE execution_control_queue \
             SET status = 'Failed', \
                 error_message = 'reclaim exhausted: presumed dead' \
             WHERE status = 'Processing' AND processed_at < {NOW_MICROS} - ? \
               AND reclaim_count >= ? AND command <> 'Resume'"
        );
        let exhausted = sqlx::query(sqlx::AssertSqlSafe(exhaust))
            .bind(reclaim_after)
            .bind(i64::from(max_reclaim_count))
            .execute(&mut *tx)
            .await
            .map_err(storage_error)?
            .rows_affected();
        // Remaining stale rows → back to Pending, bump reclaim_count. A
        // `command = 'Resume'` row redelivers regardless of `reclaim_count`
        // (the `OR command = 'Resume'` clause), the budget-exemption complement
        // of the exhaust branch above (ADR-0099 W-S3b) — without it an exempt
        // Resume at `reclaim_count >= max` would match neither branch and stay
        // stuck `Processing` forever.
        let reclaim = format!(
            "UPDATE execution_control_queue \
             SET status = 'Pending', reclaim_count = reclaim_count + 1, \
                 processed_by = NULL, processed_at = NULL \
             WHERE status = 'Processing' AND processed_at < {NOW_MICROS} - ? \
               AND (reclaim_count < ? OR command = 'Resume')"
        );
        let reclaimed = sqlx::query(sqlx::AssertSqlSafe(reclaim))
            .bind(reclaim_after)
            .bind(i64::from(max_reclaim_count))
            .execute(&mut *tx)
            .await
            .map_err(storage_error)?
            .rows_affected();
        tx.commit().await.map_err(storage_error)?;
        Ok(ReclaimOutcome {
            reclaimed,
            exhausted,
        })
    }

    async fn cleanup(&self, retention: Duration) -> Result<u64, StorageError> {
        // A terminal row keeps the `processed_at` of its last claim, stamped
        // by the SQLite clock this cutoff reads too. Pending and Processing
        // rows are never pruned.
        let cleanup = format!(
            "DELETE FROM execution_control_queue \
             WHERE status IN ('Completed', 'Failed') AND processed_at < {NOW_MICROS} - ?"
        );
        let deleted = sqlx::query(sqlx::AssertSqlSafe(cleanup))
            .bind(age_micros(retention))
            .execute(&self.pool)
            .await
            .map_err(storage_error)?
            .rows_affected();
        Ok(deleted)
    }
}

/// SQLite-backed journal reader.
#[derive(Clone, Debug)]
pub struct SqliteJournalReader {
    pool: SqlitePool,
}

impl SqliteJournalReader {
    /// Wrap a pool whose schema was installed via [`super::init_schema`].
    #[must_use]
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Scope-guard: the port-scoped journal table has no scope columns
    /// (journal rows are children of an execution), so a read first
    /// confirms the execution is visible in `scope`. A cross-tenant read
    /// then yields an empty journal, never another tenant's entries.
    async fn scope_ok(&self, scope: &Scope, execution_id: &str) -> Result<bool, StorageError> {
        let row = sqlx::query(
            "SELECT 1 AS ok FROM executions \
             WHERE id = ? AND workspace_id = ? AND org_id = ?",
        )
        .bind(execution_id)
        .bind(&scope.workspace_id)
        .bind(&scope.org_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage_error)?;
        Ok(row.is_some())
    }
}

#[async_trait::async_trait]
impl ExecutionJournalReader for SqliteJournalReader {
    async fn get_journal(
        &self,
        scope: &Scope,
        execution_id: &str,
    ) -> Result<Vec<JournalEntry>, StorageError> {
        if !self.scope_ok(scope, execution_id).await? {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            "SELECT seq, payload FROM execution_journal \
             WHERE execution_id = ? ORDER BY seq",
        )
        .bind(execution_id)
        .fetch_all(&self.pool)
        .await
        .map_err(storage_error)?;
        rows.into_iter()
            .map(|r| {
                let payload: String = r.try_get("payload").map_err(storage_error)?;
                Ok(JournalEntry {
                    seq: Some(r.try_get::<i64, _>("seq").map_err(storage_error)? as u64),
                    payload: serde_json::from_str(&payload)?,
                })
            })
            .collect()
    }

    async fn list_after(
        &self,
        scope: &Scope,
        execution_id: &str,
        after: u64,
    ) -> Result<Vec<JournalEntry>, StorageError> {
        if !self.scope_ok(scope, execution_id).await? {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            "SELECT seq, payload FROM execution_journal \
             WHERE execution_id = ? AND seq > ? ORDER BY seq",
        )
        .bind(execution_id)
        .bind(i64::try_from(after).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await
        .map_err(storage_error)?;
        rows.into_iter()
            .map(|r| {
                let payload: String = r.try_get("payload").map_err(storage_error)?;
                Ok(JournalEntry {
                    seq: Some(r.try_get::<i64, _>("seq").map_err(storage_error)? as u64),
                    payload: serde_json::from_str(&payload)?,
                })
            })
            .collect()
    }
}
