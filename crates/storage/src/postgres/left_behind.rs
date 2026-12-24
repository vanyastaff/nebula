//! Executions that another build left behind.
use chrono::{DateTime, Utc};
use nebula_storage_port::{Scope, StorageError, TransitionBatch, store::LeftBehindExecution};
use sqlx::{PgPool, Row};

use crate::left_behind::{check_limit, first_message_id_at};
use crate::sql_error::storage_error;

/// Each source of `due` reads its own partial index, so the executions that
/// only wait do not cost anything.
#[tracing::instrument(name = "left_behind.list", skip_all,
    fields(backend = "postgres", limit, found = tracing::field::Empty))]
pub(super) async fn list(
    pool: &PgPool,
    flavor: nebula_core::WorkerFlavorRevisionId,
    due_before: DateTime<Utc>,
    after: Option<&str>,
    limit: u32,
) -> Result<Vec<LeftBehindExecution>, StorageError> {
    check_limit(limit)?;
    let rows = sqlx::query(
        "WITH due (id, is_due) AS ( \
             SELECT execution_id, TRUE FROM execution_control_queue \
             WHERE status = 'Pending' AND id < $1 AND command NOT IN ('Cancel', 'Terminate') \
             UNION ALL \
             SELECT id, TRUE FROM executions WHERE next_wake_at < $2 \
             UNION ALL \
             SELECT a.execution_id, FALSE FROM execution_turn_acceptances a \
             JOIN executions t ON t.id = a.execution_id \
             WHERE t.status IN ('created', 'running') AND t.updated_at < $2 \
         ) \
         SELECT e.id, e.org_id, e.workspace_id, bool_or(due.is_due) AS is_due FROM due \
         JOIN executions e ON e.id = due.id \
         JOIN execution_revision_references r \
           ON r.execution_id = e.id AND r.org_id = e.org_id AND r.workspace_id = e.workspace_id \
         WHERE r.reference_state = 'live' AND r.worker_flavor_id <> $3 \
           AND e.status IN ('created', 'running', 'paused') AND e.cancel_requested_at IS NULL \
           AND (e.lease_expires_at IS NULL OR e.lease_expires_at < $2) \
           AND ($4::text IS NULL OR e.id COLLATE \"C\" > $4) \
         GROUP BY e.id ORDER BY e.id COLLATE \"C\" LIMIT $5",
    )
    .bind(first_message_id_at(due_before).as_slice())
    .bind(due_before)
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
/// accepted it yet.
///
/// This locks the commands, after the row of the execution as an acceptance
/// does. So a claim that is being made is seen, and the next one waits.
pub(super) async fn is_command_claimed(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    batch: &TransitionBatch,
) -> Result<bool, StorageError> {
    let claimed: Vec<bool> = sqlx::query_scalar(
        "SELECT status = 'Processing' FROM execution_control_queue \
         WHERE org_id = $1 AND workspace_id = $2 AND execution_id = $3 \
           AND status IN ('Pending', 'Processing') AND command NOT IN ('Cancel', 'Terminate') \
         FOR UPDATE",
    )
    .bind(&batch.scope().org_id)
    .bind(&batch.scope().workspace_id)
    .bind(batch.execution_id())
    .fetch_all(&mut **tx)
    .await
    .map_err(storage_error)?;
    Ok(claimed.contains(&true))
}
