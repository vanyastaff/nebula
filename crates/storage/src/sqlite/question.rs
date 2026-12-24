//! SQLite [`QuestionStore`]. Instants are INTEGER microseconds since the Unix
//! epoch, and the backend clock is that of the process.

use nebula_core::id::QuestionId;
use nebula_storage_port::dto::{
    AnswerOutcome, OpenQuestionQuery, QuestionAnswer, QuestionPage, QuestionRecord,
};
use nebula_storage_port::store::QuestionStore;
use nebula_storage_port::{MicrosInstant, Scope, StorageError, TransitionBatch};
use sqlx::{Row, Sqlite, SqlitePool, Transaction};

use crate::question::{decode_answer, decode_audience, decode_id, decode_status, refused_answer};
use crate::sql_error::{storage_error, storage_error_for};

/// One question with its run's workflow and the people it names.
const SELECT_QUESTION: &str = "SELECT q.id, q.org_id, q.workspace_id, q.execution_id, \
        e.workflow_id, q.node_key, q.body, q.restricted, q.asked_at, q.expires_at, \
        q.status, q.answer, q.answered_by, q.settled_at, \
        (e.status NOT IN ('created', 'running', 'paused') \
         OR e.cancel_requested_at IS NOT NULL) AS run_ends, \
        (SELECT json_group_array(a.assignee) FROM execution_question_assignees a \
         WHERE a.org_id = q.org_id AND a.workspace_id = q.workspace_id \
           AND a.question_id = q.id) AS assignees \
     FROM execution_questions q \
     JOIN executions e ON e.org_id = q.org_id AND e.workspace_id = q.workspace_id \
                      AND e.id = q.execution_id \
     WHERE q.org_id = ";

/// SQLite-backed questions. Wrap the pool of the execution store.
#[derive(Clone, Debug)]
pub struct SqliteQuestionStore {
    pool: SqlitePool,
    /// Reads outside a transaction. The writer itself unless
    /// [`Self::with_read_pool`] supplied a read-only pool.
    reads: SqlitePool,
}

impl SqliteQuestionStore {
    /// Wrap an existing pool. The caller installs the port schema (see
    /// [`super::init_schema`]).
    #[must_use]
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            reads: pool.clone(),
            pool,
        }
    }

    /// Serve the reads of people from `reads`, a read-only pool over the same
    /// WAL database ([`super::DeploymentPool::read_pool`]). What the engine and
    /// an answer read stays on the writer.
    #[must_use]
    pub fn with_read_pool(mut self, reads: SqlitePool) -> Self {
        self.reads = reads;
        self
    }
}

/// The base query within one tenant.
fn select_in(scope: &Scope) -> sqlx::QueryBuilder<Sqlite> {
    let mut sql = sqlx::QueryBuilder::new(SELECT_QUESTION);
    sql.push_bind(scope.org_id.clone())
        .push(" AND q.workspace_id = ")
        .push_bind(scope.workspace_id.clone());
    sql
}

fn decode(row: &sqlx::sqlite::SqliteRow) -> Result<QuestionRecord, StorageError> {
    let text = |column: &str| row.try_get::<String, _>(column).map_err(storage_error);
    let instant = |column: &str| {
        row.try_get::<Option<i64>, _>(column)
            .map_err(storage_error)?
            .map(crate::execution_listing::decode_sort_key)
            .transpose()
    };
    let json = |text: &str| {
        serde_json::from_str::<serde_json::Value>(text)
            .map_err(|_| StorageError::Corrupt("a stored question is not JSON".into()))
    };
    Ok(QuestionRecord {
        id: decode_id(&text("id")?)?,
        scope: Scope::new(text("workspace_id")?, text("org_id")?),
        execution_id: text("execution_id")?,
        workflow_id: text("workflow_id")?,
        node_key: text("node_key")?,
        body: json(&text("body")?)?,
        audience: decode_audience(
            row.try_get("restricted").map_err(storage_error)?,
            serde_json::from_str(&text("assignees")?)
                .map_err(|_| StorageError::Corrupt("the named people are not a list".into()))?,
        ),
        asked_at: crate::execution_listing::decode_sort_key(
            row.try_get("asked_at").map_err(storage_error)?,
        )?,
        expires_at: instant("expires_at")?,
        status: decode_status(&text("status")?)?,
        answer: decode_answer(
            row.try_get::<Option<String>, _>("answer")
                .map_err(storage_error)?
                .as_deref()
                .map(json)
                .transpose()?,
            row.try_get("answered_by").map_err(storage_error)?,
        )?,
        settled_at: instant("settled_at")?,
        run_ends: row.try_get("run_ends").map_err(storage_error)?,
    })
}

async fn load<'e, E>(
    executor: E,
    scope: &Scope,
    id: QuestionId,
) -> Result<Option<QuestionRecord>, StorageError>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    let mut sql = select_in(scope);
    sql.push(" AND q.id = ").push_bind(id.to_string());
    sql.build()
        .fetch_optional(executor)
        .await
        .map_err(storage_error)?
        .as_ref()
        .map(decode)
        .transpose()
}

/// Store the questions of a commit and, if it ends the run, close every open
/// one. The caller holds the lock of the run.
pub(super) async fn apply_commit(
    tx: &mut Transaction<'_, Sqlite>,
    batch: &TransitionBatch,
) -> Result<(), StorageError> {
    let scope = batch.scope();
    for question in batch.questions() {
        sqlx::query(
            "INSERT INTO execution_questions \
             (org_id, workspace_id, execution_id, id, node_key, body, restricted, \
              asked_at, expires_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )
        .bind(&scope.org_id)
        .bind(&scope.workspace_id)
        .bind(batch.execution_id())
        .bind(question.id().to_string())
        .bind(question.node_key())
        .bind(serde_json::to_string(question.body())?)
        .bind(question.audience().is_restricted())
        .bind(question.asked_at().as_micros())
        .bind(question.expires_at().map(MicrosInstant::as_micros))
        .execute(&mut **tx)
        .await
        .map_err(|error| storage_error_for("question", error))?;
        for name in question.audience().names() {
            sqlx::query(
                "INSERT INTO execution_question_assignees \
                 (org_id, workspace_id, question_id, assignee) VALUES (?1, ?2, ?3, ?4)",
            )
            .bind(&scope.org_id)
            .bind(&scope.workspace_id)
            .bind(question.id().to_string())
            .bind(name)
            .execute(&mut **tx)
            .await
            .map_err(storage_error)?;
        }
    }
    if batch.listing().status().is_terminal() {
        sqlx::query(
            "UPDATE execution_questions SET status = 'closed', settled_at = ?2 \
             WHERE execution_id = ?1 AND status = 'open'",
        )
        .bind(batch.execution_id())
        .bind(MicrosInstant::now().as_micros())
        .execute(&mut **tx)
        .await
        .map_err(storage_error)?;
    }
    Ok(())
}

#[async_trait::async_trait]
impl QuestionStore for SqliteQuestionStore {
    async fn get(
        &self,
        scope: &Scope,
        id: QuestionId,
    ) -> Result<Option<QuestionRecord>, StorageError> {
        load(&self.reads, scope, id).await
    }

    async fn latest_of_node(
        &self,
        scope: &Scope,
        execution_id: &str,
        node_key: &str,
    ) -> Result<Option<QuestionRecord>, StorageError> {
        let mut sql = select_in(scope);
        sql.push(" AND q.execution_id = ")
            .push_bind(execution_id)
            .push(" AND q.node_key = ")
            .push_bind(node_key)
            .push(" ORDER BY q.asked_at DESC, q.id DESC LIMIT 1");
        sql.build()
            .fetch_optional(&self.reads)
            .await
            .map_err(storage_error)?
            .as_ref()
            .map(decode)
            .transpose()
    }

    async fn list_open(
        &self,
        scope: &Scope,
        query: &OpenQuestionQuery,
    ) -> Result<QuestionPage, StorageError> {
        let mut sql = select_in(scope);
        // `status` is a literal, or the partial index is not used.
        sql.push(
            " AND q.status = 'open' \
              AND e.status IN ('created', 'running', 'paused') \
              AND e.cancel_requested_at IS NULL \
              AND (q.expires_at IS NULL OR q.expires_at > ",
        );
        sql.push_bind(MicrosInstant::now().as_micros()).push(")");
        if let Some(workflow_id) = query.workflow_id() {
            sql.push(" AND e.workflow_id = ").push_bind(workflow_id);
        }
        if let Some(execution_id) = query.execution_id() {
            sql.push(" AND q.execution_id = ").push_bind(execution_id);
        }
        if let Some(recipient) = query.recipient() {
            sql.push(
                " AND CASE WHEN q.restricted THEN EXISTS ( \
                    SELECT 1 FROM execution_question_assignees a \
                    WHERE a.org_id = q.org_id AND a.workspace_id = q.workspace_id \
                      AND a.question_id = q.id \
                      AND a.assignee IN (SELECT value FROM json_each(",
            )
            .push_bind(serde_json::to_string(&recipient.names)?)
            .push("))) ELSE ")
            .push_bind(recipient.unrestricted)
            .push(" END");
        }
        if let Some(cursor) = query.cursor() {
            let asked_at = cursor.asked_at().as_micros();
            sql.push(" AND (q.asked_at < ")
                .push_bind(asked_at)
                .push(" OR (q.asked_at = ")
                .push_bind(asked_at)
                .push(" AND q.id < ")
                .push_bind(cursor.id().to_string())
                .push("))");
        }
        sql.push(" ORDER BY q.asked_at DESC, q.id DESC LIMIT ")
            .push_bind(i64::from(query.fetch_limit()));
        let rows = sql
            .build()
            .fetch_all(&self.reads)
            .await
            .map_err(storage_error)?;
        let records = rows.iter().map(decode).collect::<Result<Vec<_>, _>>()?;
        Ok(QuestionPage::from_overfetched(records, query))
    }

    async fn answer(
        &self,
        scope: &Scope,
        answer: &QuestionAnswer,
    ) -> Result<AnswerOutcome, StorageError> {
        let id = answer.id().to_string();
        let now = MicrosInstant::now().as_micros();
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage_error)?;
        let execution_id: Option<String> = sqlx::query_scalar(
            "SELECT execution_id FROM execution_questions \
             WHERE org_id = ?1 AND workspace_id = ?2 AND id = ?3",
        )
        .bind(&scope.org_id)
        .bind(&scope.workspace_id)
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage_error)?;
        let Some(execution_id) = execution_id else {
            return Ok(AnswerOutcome::NotFound);
        };
        let run_ends: Option<bool> = sqlx::query_scalar(
            "SELECT status NOT IN ('created', 'running', 'paused') \
                    OR cancel_requested_at IS NOT NULL \
             FROM executions WHERE org_id = ?1 AND workspace_id = ?2 AND id = ?3",
        )
        .bind(&scope.org_id)
        .bind(&scope.workspace_id)
        .bind(&execution_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage_error)?;
        let Some(run_ends) = run_ends else {
            return Ok(AnswerOutcome::NotFound);
        };
        let accepted = !run_ends
            && sqlx::query(
                "UPDATE execution_questions \
                 SET status = 'answered', answer = ?4, answered_by = ?5, settled_at = ?6 \
                 WHERE org_id = ?1 AND workspace_id = ?2 AND id = ?3 AND status = 'open' \
                   AND (expires_at IS NULL OR expires_at > ?6)",
            )
            .bind(&scope.org_id)
            .bind(&scope.workspace_id)
            .bind(&id)
            .bind(serde_json::to_string(&answer.answer().value)?)
            .bind(&answer.answer().answered_by)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(storage_error)?
            .rows_affected()
                == 1;
        let Some(record) = load(&mut *tx, scope, answer.id()).await? else {
            return Ok(AnswerOutcome::NotFound);
        };
        if !accepted {
            return Ok(refused_answer(record));
        }
        super::control_queue::insert_control_message(
            &mut *tx,
            &answer.resume_message(scope, &execution_id),
        )
        .await?;
        tx.commit()
            .await
            .map_err(|_| StorageError::AcknowledgementUnknown {
                operation: "question_answer",
            })?;
        Ok(AnswerOutcome::Accepted(record))
    }

    async fn settle(
        &self,
        scope: &Scope,
        id: QuestionId,
        now: MicrosInstant,
    ) -> Result<Option<QuestionRecord>, StorageError> {
        sqlx::query(
            "UPDATE execution_questions SET status = 'expired', settled_at = ?5 \
             WHERE org_id = ?1 AND workspace_id = ?2 AND id = ?3 AND status = 'open' \
               AND expires_at <= ?4",
        )
        .bind(&scope.org_id)
        .bind(&scope.workspace_id)
        .bind(id.to_string())
        .bind(now.as_micros())
        .bind(MicrosInstant::now().as_micros())
        .execute(&self.pool)
        .await
        .map_err(storage_error)?;
        load(&self.pool, scope, id).await
    }
}
