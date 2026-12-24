//! Executions that another build left behind.
use chrono::{DateTime, Utc};
use nebula_storage_port::{
    MicrosInstant, Scope, StorageError, TransitionBatch, store::LeftBehindExecution,
};
use sqlx::{Row, SqlitePool};

use crate::left_behind::{check_limit, first_message_id_at};
use crate::sql_error::storage_error;

/// Each source of `due` reads its own partial index, so the executions that
/// only wait do not cost anything. For this SQLite has to be told: it takes a
/// partial index only if the query repeats the condition of the index, and it
/// keeps the order of a `CROSS JOIN`.
#[tracing::instrument(name = "left_behind.list", skip_all,
    fields(backend = "sqlite", limit, found = tracing::field::Empty))]
pub(super) async fn list(
    pool: &SqlitePool,
    flavor: nebula_core::WorkerFlavorRevisionId,
    due_before: DateTime<Utc>,
    after: Option<&str>,
    limit: u32,
) -> Result<Vec<LeftBehindExecution>, StorageError> {
    check_limit(limit)?;
    let rows = sqlx::query(
        "WITH due (id, is_due) AS ( \
             SELECT execution_id, TRUE FROM execution_control_queue \
             WHERE status = 'Pending' AND id < ?1 AND command NOT IN ('Cancel', 'Terminate') \
             UNION ALL \
             SELECT id, TRUE FROM executions WHERE next_wake_at IS NOT NULL AND next_wake_at < ?2 \
             UNION ALL \
             SELECT t.id, FALSE FROM executions t \
             CROSS JOIN execution_turn_acceptances a ON a.execution_id = t.id \
             WHERE t.status IN ('created', 'running', 'paused', 'cancelling') \
               AND t.status IN ('created', 'running') AND t.updated_at < ?2 \
         ) \
         SELECT e.id, e.org_id, e.workspace_id, MAX(due.is_due) AS is_due FROM due \
         CROSS JOIN executions e ON e.id = due.id \
         CROSS JOIN execution_revision_references r \
           ON r.execution_id = e.id AND r.org_id = e.org_id AND r.workspace_id = e.workspace_id \
         WHERE r.reference_state = 'live' AND r.worker_flavor_id <> ?3 \
           AND e.status IN ('created', 'running', 'paused') AND e.cancel_requested_at IS NULL \
           AND (e.lease_expires_at IS NULL OR e.lease_expires_at < ?2) \
           AND (?4 IS NULL OR e.id > ?4) \
         GROUP BY e.id ORDER BY e.id LIMIT ?5",
    )
    .bind(first_message_id_at(due_before).as_slice())
    .bind(MicrosInstant::floor(due_before).as_micros())
    .bind(flavor.as_bytes().as_slice())
    .bind(after)
    .bind(i64::from(limit))
    .fetch_all(pool)
    .await
    .map_err(storage_error)?;
    tracing::Span::current().record("found", rows.len());
    rows.iter()
        .map(|row| {
            Ok(LeftBehindExecution::new(
                Scope::new(
                    row.try_get::<String, _>("workspace_id")
                        .map_err(storage_error)?,
                    row.try_get::<String, _>("org_id").map_err(storage_error)?,
                ),
                row.try_get("id").map_err(storage_error)?,
                row.try_get("is_due").map_err(storage_error)?,
            ))
        })
        .collect()
}

/// Whether a worker has claimed a command of the execution of `batch` and not
/// accepted it yet. No claim is made meanwhile: the transaction that asks
/// writes, and SQLite has one writer.
pub(super) async fn is_command_claimed(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    batch: &TransitionBatch,
) -> Result<bool, StorageError> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM execution_control_queue \
         WHERE org_id = ? AND workspace_id = ? AND execution_id = ? \
           AND status = 'Processing' AND command NOT IN ('Cancel', 'Terminate'))",
    )
    .bind(&batch.scope().org_id)
    .bind(&batch.scope().workspace_id)
    .bind(batch.execution_id())
    .fetch_one(&mut **tx)
    .await
    .map_err(storage_error)
}
