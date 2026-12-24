//! `postgres.query` and `postgres.execute`: one statement each.

use std::sync::{Arc, Mutex, PoisonError};

use nebula_action::{Action, ActionContext, ActionError, ActionResult, StatelessAction};
use nebula_resource::{
    ErrorKind,
    call::{OperationError, ResourceHandle, SessionSpec},
};
use nebula_schema::Schema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    database::Database,
    refusal::{Failure, Mistake},
    session::{Access, Fetched},
};

/// Input of both actions: one statement and its values.
#[derive(Debug, Clone, Deserialize, Schema)]
#[serde(deny_unknown_fields)]
pub struct StatementInput {
    /// One SQL statement. Values are written `$1`, `$2` and so on.
    ///
    /// It takes no expression: a value that became a part of the SQL could
    /// change what the statement does.
    #[property(
        display(
            label = "SQL",
            widget = textarea,
            placeholder = "SELECT id, total FROM orders WHERE customer = $1",
            description = "One statement. Write $1, $2 and so on for values and list them below."
        ),
        input(expressions = forbidden)
    )]
    pub sql: String,
    /// The values, `$1` first.
    #[property(display(
        label = "Parameters",
        description = "Values of $1, $2 and so on, in this order. They are sent apart from the SQL."
    ))]
    pub parameters: Option<Vec<Value>>,
}

/// Output of `postgres.query`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct Rows {
    /// The rows, each an object by column name.
    #[property(display(label = "Rows"))]
    pub rows: Vec<Value>,
    /// How many there are.
    #[property(display(label = "Row count"))]
    pub row_count: u64,
}

/// Output of `postgres.execute`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct Changed {
    /// How many rows the statement inserted, updated, deleted or, for a
    /// `SELECT`, returned.
    #[property(display(label = "Affected rows"))]
    pub affected: u64,
    /// The rows of `RETURNING`, each an object by column name.
    #[property(display(label = "Returned rows"))]
    pub rows: Vec<Value>,
}

/// `postgres.query`: runs one statement in a transaction that cannot change
/// data, and returns its rows.
#[derive(Action)]
#[action(
    key = "postgres.query",
    name = "Query PostgreSQL",
    description = "Reads rows from a PostgreSQL database with one SQL statement",
    input = StatementInput,
    output = Rows,
    read_only
)]
pub struct Query {
    #[resource]
    database: ResourceHandle<Database>,
}

/// `postgres.execute`: runs one statement in a transaction and commits it.
///
/// A failed statement changed nothing. When the connection is lost during the
/// commit, nobody can tell whether it did: the node fails and is not repeated.
#[derive(Action)]
#[action(
    key = "postgres.execute",
    name = "Change data in PostgreSQL",
    description = "Runs one SQL statement that may change data, and commits it",
    input = StatementInput,
    output = Changed
)]
pub struct Execute {
    #[resource]
    database: ResourceHandle<Database>,
}

impl std::fmt::Debug for Query {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Query").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Execute {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Execute").finish_non_exhaustive()
    }
}

/// Runs the statement as one call to the resource. `answer` makes the output,
/// which is also what a resumed execution is told.
async fn run<T>(
    database: &ResourceHandle<Database>,
    spec: SessionSpec,
    access: Access,
    input: StatementInput,
    answer: fn(Fetched) -> T,
) -> Result<ActionResult<T>, ActionError>
where
    T: Serialize + serde::de::DeserializeOwned + Send + 'static,
{
    // The error of a call is a static text. What is wrong in the node's own
    // input can be said more exactly, so it comes out beside the call.
    let mistake: Arc<Mutex<Option<Mistake>>> = Arc::default();
    let found = Arc::clone(&mistake);
    let result = database
        .session(spec, move |transaction, cx| {
            Box::pin(async move {
                let StatementInput { sql, parameters } = input;
                let parameters = parameters.unwrap_or_default();
                transaction
                    .run(access, &sql, &parameters, cx.deadline())
                    .await
                    .map(answer)
                    .map_err(|failure| match failure {
                        Failure::Call(error) => error,
                        Failure::Written(mistake) => {
                            *found.lock().unwrap_or_else(PoisonError::into_inner) = Some(mistake);
                            OperationError::new(
                                ErrorKind::Permanent,
                                "the statement or its parameters are not right",
                            )
                        },
                    })
            })
        })
        .await;
    match result {
        Ok(output) => Ok(ActionResult::success(output)),
        Err(error) => {
            let mistake = mistake
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            Err(mistake.map_or_else(|| error.into(), ActionError::from))
        },
    }
}

impl StatelessAction for Query {
    async fn execute(
        &self,
        input: StatementInput,
        _context: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<Rows>, ActionError> {
        let spec = SessionSpec::read("postgres.query");
        run(&self.database, spec, Access::Read, input, |fetched| Rows {
            row_count: fetched.rows.len() as u64,
            rows: fetched.rows,
        })
        .await
    }
}

impl StatelessAction for Execute {
    async fn execute(
        &self,
        input: StatementInput,
        _context: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<Changed>, ActionError> {
        let spec = SessionSpec::write("postgres.execute", &(&input.sql, &input.parameters));
        run(&self.database, spec, Access::Write, input, |fetched| {
            Changed {
                affected: fetched.affected,
                rows: fetched.rows,
            }
        })
        .await
    }
}
