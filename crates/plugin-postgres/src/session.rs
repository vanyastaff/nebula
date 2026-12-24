//! One statement in one transaction.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use futures::TryStreamExt as _;
use nebula_resource::{
    ErrorKind,
    call::{OperationError, SessionClosed, SessionEnd},
};
use serde_json::{Map, Value};
use sqlx::{
    Arguments as _, AssertSqlSafe, Column as _, Either, Executor as _, Row as _, SqlSafeStr as _,
    Statement as _, ValueRef as _,
    postgres::{PgArguments, PgColumn, PgRow, PgTypeInfo},
};

use crate::{
    codec::{self, Parameter, Shape},
    database::Connection,
    refusal::{Failure, Mistake, Refusal},
};

/// What a transaction may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    Read,
    Write,
}

/// The answer to a statement.
#[derive(Debug, Default)]
pub(crate) struct Fetched {
    /// Objects by column name.
    pub(crate) rows: Vec<Value>,
    /// How many rows the statement returned or changed, as the server counts.
    pub(crate) affected: u64,
}

/// A connection for the time of one call. The transaction starts with the
/// statement, so that one round trip opens it and sets its bounds.
pub struct Transaction<'c> {
    connection: &'c mut Connection,
}

impl std::fmt::Debug for Transaction<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Transaction")
            .finish_non_exhaustive()
    }
}

/// What the end of a call may take after its statement: the last answer of the
/// server and the `COMMIT`.
const RESERVE: Duration = Duration::from_secs(5);

/// The largest answer of a statement that may change data: it is kept with the
/// execution, which has room for 1 MiB.
const MAX_RECORDED_BYTES: u64 = 1_000_000;

impl<'c> Transaction<'c> {
    pub(crate) fn on(connection: &'c mut Connection) -> Self {
        Self { connection }
    }

    /// Runs `sql` with `parameters` and reads the whole answer. It is over in
    /// time for a `COMMIT` before `deadline`.
    ///
    /// The connection is given up when it is not known to be between two
    /// statements afterwards.
    pub(crate) async fn run(
        &mut self,
        access: Access,
        sql: &str,
        parameters: &[Value],
        deadline: Instant,
    ) -> Result<Fetched, Failure> {
        let left = deadline
            .saturating_duration_since(Instant::now())
            .saturating_sub(RESERVE);
        if left < Duration::from_secs(1) {
            return Err(Failure::Call(OperationError::new(
                ErrorKind::Transient,
                "no time was left for the statement",
            )));
        }
        let begin = begin(access, self.connection.statement_timeout.min(left));
        // Until the last answer is read, nobody else can use the connection.
        self.connection.usable = false;
        let running = self.exchange(access, begin, sql, parameters);
        match tokio::time::timeout(left, running).await {
            Ok(Ok(fetched)) => {
                self.connection.usable = true;
                Ok(fetched)
            },
            Ok(Err(Stopped { failure, usable })) => {
                self.connection.usable = usable;
                Err(failure)
            },
            Err(_elapsed) => Err(Failure::Call(OperationError::interrupted(
                "the server did not answer in time",
            ))),
        }
    }

    async fn exchange(
        &mut self,
        access: Access,
        begin: String,
        sql: &str,
        parameters: &[Value],
    ) -> Result<Fetched, Stopped> {
        let max_bytes = match access {
            Access::Read => self.connection.max_result_bytes,
            Access::Write => self.connection.max_result_bytes.min(MAX_RECORDED_BYTES),
        };
        let client = self.connection.client();
        // Two words of ours and a number.
        client
            .execute(sqlx::raw_sql(AssertSqlSafe(begin)))
            .await
            .map_err(|error| Stopped::running(&error))?;

        // The author of the workflow writes the SQL. It takes no expression, so
        // no value of a run gets into it.
        let statement = client
            .prepare(AssertSqlSafe(sql.to_owned()).into_sql_str())
            .await
            .map_err(|error| Stopped::reading(&error))?;
        let types = match statement.parameters() {
            Some(Either::Left(types)) => types,
            _ => &[],
        };
        let arguments = encode(parameters, types)?;
        let columns = columns(statement.columns())?;

        let mut fetched = Fetched::default();
        let mut bytes = 0_u64;
        let mut answer = client.fetch_many(statement.query_with(arguments));
        while let Some(step) = answer
            .try_next()
            .await
            .map_err(|error| Stopped::running(&error))?
        {
            match step {
                Either::Left(done) => fetched.affected = done.rows_affected(),
                Either::Right(row) => {
                    let row = read(&columns, &row)?;
                    bytes = bytes.saturating_add(json_len(&row));
                    if bytes > max_bytes {
                        return Err(Stopped::unread(
                            "the answer is larger than max_result_bytes of the resource (1 MB at most for postgres.execute); ask for fewer rows or columns",
                        ));
                    }
                    fetched.rows.push(row);
                },
            }
        }
        Ok(fetched)
    }

    /// Commits when the statement succeeded, otherwise undoes it.
    pub(crate) async fn close(self, end: SessionEnd) -> SessionClosed {
        let connection = self.connection;
        connection.touch();
        if end != SessionEnd::Commit {
            // An open transaction ends with its connection too.
            if connection.usable
                && let Err(error) = connection.client().execute(sqlx::raw_sql("ROLLBACK")).await
            {
                connection.usable = false;
                let _logged = Refusal::of(&error);
            }
            return SessionClosed::RolledBack { refused: None };
        }
        let committed = connection.client().execute(sqlx::raw_sql("COMMIT")).await;
        let Err(error) = committed else {
            return SessionClosed::Committed;
        };
        let refusal = Refusal::of(&error);
        connection.usable = refusal.usable;
        if refusal.usable {
            // A deferred constraint, or a conflict that only shows here.
            SessionClosed::RolledBack {
                refused: Some(refusal.into_call()),
            }
        } else {
            SessionClosed::Unknown(OperationError::interrupted(
                "the connection was lost during the COMMIT",
            ))
        }
    }
}

/// A statement that has no answer, and whether the connection waits for the
/// next one.
struct Stopped {
    failure: Failure,
    usable: bool,
}

impl Stopped {
    /// The statement ran.
    fn running(error: &sqlx::Error) -> Self {
        let refusal = Refusal::of(error);
        Self {
            usable: refusal.usable,
            failure: Failure::Call(refusal.into_call()),
        }
    }

    /// The server only read the statement.
    fn reading(error: &sqlx::Error) -> Self {
        let refusal = Refusal::of(error);
        Self {
            usable: refusal.usable,
            failure: refusal.into_reading(),
        }
    }

    /// The rest of the answer is still on its way, however long it is.
    fn unread(detail: &'static str) -> Self {
        Self {
            usable: false,
            failure: Failure::Call(OperationError::new(ErrorKind::Permanent, detail)),
        }
    }
}

impl From<Mistake> for Stopped {
    /// Found between two messages to the server.
    fn from(mistake: Mistake) -> Self {
        Self {
            failure: mistake.into(),
            usable: true,
        }
    }
}

/// Opens a transaction and bounds what follows in it. `LOCAL` ends with it.
/// The server's notices would reach the log of the process, text and all.
fn begin(access: Access, timeout: Duration) -> String {
    let mode = match access {
        Access::Read => "READ ONLY",
        Access::Write => "READ WRITE",
    };
    let timeout = timeout.as_millis().max(1);
    format!(
        "BEGIN {mode}; SET LOCAL statement_timeout = {timeout}; SET LOCAL client_min_messages = error"
    )
}

fn encode(parameters: &[Value], types: &[PgTypeInfo]) -> Result<PgArguments, Mistake> {
    if parameters.len() != types.len() {
        return Err(Mistake::in_parameters(format!(
            "the SQL has {} parameters, the node gives {}",
            types.len(),
            parameters.len()
        )));
    }
    let mut arguments = PgArguments::default();
    for (number, (value, ty)) in (1..).zip(parameters.iter().zip(types)) {
        let parameter = Parameter::new(value, ty).map_err(|expects| {
            Mistake::in_parameters(format!("parameter ${number} has to be {expects}"))
        })?;
        arguments.add(parameter).map_err(|_| {
            Mistake::in_parameters(format!("parameter ${number} is too large to be sent"))
        })?;
    }
    Ok(arguments)
}

/// Names and shapes of the columns, before the statement runs: a row is an
/// object, so its columns need names of their own and a form in JSON.
fn columns(columns: &[PgColumn]) -> Result<Vec<(String, Shape)>, Mistake> {
    let mut seen = HashMap::new();
    (1..)
        .zip(columns)
        .map(|(number, column): (usize, _)| {
            if let Some(first) = seen.insert(column.name(), number) {
                return Err(Mistake::in_sql(format!(
                    "columns {first} and {number} of the answer have the same name; give one another name with AS"
                )));
            }
            let shape = Shape::of(column.type_info()).ok_or_else(|| {
                Mistake::in_sql(format!(
                    "column {number} of the answer has a type without a JSON form; add ::text to it"
                ))
            })?;
            Ok((column.name().to_owned(), shape))
        })
        .collect()
}

fn read(columns: &[(String, Shape)], row: &PgRow) -> Result<Value, Stopped> {
    let mut object = Map::new();
    for (index, (name, shape)) in columns.iter().enumerate() {
        let value = row
            .try_get_raw(index)
            .map_err(|error| Stopped::running(&error))?;
        let value = if value.is_null() {
            Value::Null
        } else {
            value
                .as_bytes()
                .ok()
                .and_then(|bytes| codec::read(*shape, bytes))
                .ok_or_else(|| {
                    Stopped::unread(
                        "a value of the answer has no JSON form; add ::text to its column",
                    )
                })?
        };
        object.insert(name.clone(), value);
    }
    Ok(Value::Object(object))
}

/// Length of `value` as JSON, without writing it anywhere.
fn json_len(value: &Value) -> u64 {
    struct Counter(u64);

    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len() as u64);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    // A comma between two rows.
    let mut counter = Counter(1);
    match serde_json::to_writer(&mut counter, value) {
        Ok(()) => counter.0,
        Err(_) => u64::MAX,
    }
}
