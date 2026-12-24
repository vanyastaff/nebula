//! What went wrong with a statement or a connection, in words that quote
//! nothing: the text of a server's error may hold data.

use nebula_action::{ActionError, ValidationReason};
use nebula_resource::{Error, ErrorKind, call::OperationError};

/// Why a statement has no answer.
#[derive(Debug)]
pub(crate) enum Failure {
    /// The node is written wrong, and nothing of it ran.
    Written(Mistake),
    /// The call failed.
    Call(OperationError),
}

/// What is wrong in the input of a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mistake {
    pub(crate) field: &'static str,
    /// Our own words, and numbers.
    pub(crate) detail: String,
}

impl Mistake {
    pub(crate) fn in_sql(detail: impl Into<String>) -> Self {
        Self {
            field: "sql",
            detail: detail.into(),
        }
    }

    pub(crate) fn in_parameters(detail: impl Into<String>) -> Self {
        Self {
            field: "parameters",
            detail: detail.into(),
        }
    }
}

impl From<Mistake> for ActionError {
    fn from(mistake: Mistake) -> Self {
        Self::validation(mistake.field, ValidationReason::Other, Some(mistake.detail))
    }
}

impl From<Mistake> for Failure {
    fn from(mistake: Mistake) -> Self {
        Self::Written(mistake)
    }
}

/// What is known after an error of the client.
#[derive(Debug)]
pub(crate) struct Refusal {
    pub(crate) kind: ErrorKind,
    pub(crate) detail: &'static str,
    /// Where in the statement, counted from 1 in characters.
    position: Option<usize>,
    /// Whether the connection can go on: the server said what is wrong, and
    /// waits for the next statement.
    pub(crate) usable: bool,
    /// Whether the server said it, and did not only fall silent.
    answered: bool,
}

impl Refusal {
    /// Reads `error`. Only its code reaches the log.
    pub(crate) fn of(error: &sqlx::Error) -> Self {
        let refusal = match error {
            sqlx::Error::Database(answer) => {
                let code = answer.code().unwrap_or_default();
                let (kind, detail) = explain(&code);
                tracing::debug!(sqlstate = %code, "PostgreSQL refused");
                Self {
                    kind,
                    detail,
                    position: position(answer.as_ref()),
                    usable: !ends_the_connection(answer.as_ref()),
                    answered: true,
                }
            },
            sqlx::Error::Io(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                Self::unusable(ErrorKind::Permanent, TLS_FAILED)
            },
            sqlx::Error::Tls(_) => Self::unusable(ErrorKind::Permanent, TLS_FAILED),
            sqlx::Error::Io(_) => Self::unusable(
                ErrorKind::Transient,
                "the connection to the server was lost",
            ),
            _ => Self::unusable(
                ErrorKind::Permanent,
                "the server answered in a way that is not supported, as it does to COPY",
            ),
        };
        if !refusal.answered {
            tracing::debug!(reason = refusal.detail, "PostgreSQL connection failed");
        }
        refusal
    }

    fn unusable(kind: ErrorKind, detail: &'static str) -> Self {
        Self {
            kind,
            detail,
            position: None,
            usable: false,
            answered: false,
        }
    }

    /// As the failure of a statement that ran, or was about to.
    pub(crate) fn into_call(self) -> OperationError {
        OperationError::new(self.kind, self.detail)
    }

    /// As the failure of a statement that the server only read: what it finds
    /// wrong there, the author of the statement can put right.
    pub(crate) fn into_reading(self) -> Failure {
        if !self.answered || self.kind != ErrorKind::Permanent {
            return Failure::Call(self.into_call());
        }
        Mistake::in_sql(match self.position {
            Some(position) => format!("{}, at character {position}", self.detail),
            None => self.detail.to_owned(),
        })
        .into()
    }

    /// As the failure to connect.
    pub(crate) fn into_connecting(self) -> Error {
        let detail = match self.kind {
            // Nothing was there to be lost.
            ErrorKind::Transient if !self.answered => "the server cannot be reached",
            _ => self.detail,
        };
        Error::new(self.kind, detail).with_detail(detail)
    }
}

const TLS_FAILED: &str =
    "no encrypted connection: the server has no TLS or its certificate is not valid for the host";

/// The place in the statement of the node, not in one that a function runs.
fn position(answer: &dyn sqlx::error::DatabaseError) -> Option<usize> {
    use sqlx::postgres::{PgDatabaseError, PgErrorPosition};

    match answer.try_downcast_ref::<PgDatabaseError>()?.position()? {
        PgErrorPosition::Original(position) => Some(position),
        PgErrorPosition::Internal { .. } => None,
    }
}

/// Whether the server closes the connection after `answer`, as when it shuts
/// down (57P01) or drops a session that was idle in a transaction (25P03). To a
/// `COMMIT` such an answer does not tell what became of it.
fn ends_the_connection(answer: &dyn sqlx::error::DatabaseError) -> bool {
    use sqlx::postgres::{PgDatabaseError, PgSeverity};

    answer
        .try_downcast_ref::<PgDatabaseError>()
        .is_none_or(|answer| matches!(answer.severity(), PgSeverity::Fatal | PgSeverity::Panic))
}

/// What a SQLSTATE means for the node:
/// <https://www.postgresql.org/docs/current/errcodes-appendix.html>.
fn explain(code: &str) -> (ErrorKind, &'static str) {
    use ErrorKind::{Permanent, Transient};

    match code {
        "0A000" => (Permanent, "not supported by the server (SQLSTATE 0A000)"),
        "21000" => (
            Permanent,
            "a subquery or ON CONFLICT met more than one row (SQLSTATE 21000)",
        ),
        "22001" => (
            Permanent,
            "a value is too long for its column (SQLSTATE 22001)",
        ),
        "22003" => (Permanent, "a number is out of range (SQLSTATE 22003)"),
        "22012" => (Permanent, "division by zero (SQLSTATE 22012)"),
        "22P02" => (
            Permanent,
            "a text is not a valid value of its type (SQLSTATE 22P02)",
        ),
        "23502" => (
            Permanent,
            "a column that must have a value got none (SQLSTATE 23502)",
        ),
        "23503" => (Permanent, "a foreign key does not hold (SQLSTATE 23503)"),
        "23505" => (
            Permanent,
            "a row with the same unique value exists (SQLSTATE 23505)",
        ),
        "23514" => (
            Permanent,
            "a check constraint does not hold (SQLSTATE 23514)",
        ),
        "25001" => (
            Permanent,
            "the statement cannot run in a transaction (SQLSTATE 25001)",
        ),
        "25006" => (
            Permanent,
            "the statement changes data, which postgres.query does not allow (SQLSTATE 25006)",
        ),
        "28000" | "28P01" => (
            Permanent,
            "the server refused the login (SQLSTATE class 28)",
        ),
        "2BP01" => (
            Permanent,
            "something else in the database depends on it (SQLSTATE 2BP01)",
        ),
        "3D000" => (Permanent, "the database does not exist (SQLSTATE 3D000)"),
        "40001" => (
            Transient,
            "a concurrent change got in the way (SQLSTATE 40001)",
        ),
        "40P01" => (Transient, "a deadlock was resolved (SQLSTATE 40P01)"),
        "42501" => (
            Permanent,
            "the login has no right to do this (SQLSTATE 42501)",
        ),
        "42601" => (Permanent, "the SQL has a syntax error (SQLSTATE 42601)"),
        "42702" => (Permanent, "a column name is ambiguous (SQLSTATE 42702)"),
        "42703" => (Permanent, "a column does not exist (SQLSTATE 42703)"),
        "42804" => (Permanent, "a type does not fit (SQLSTATE 42804)"),
        "42883" => (
            Permanent,
            "no function or operator takes these types (SQLSTATE 42883)",
        ),
        "42P01" => (Permanent, "a table does not exist (SQLSTATE 42P01)"),
        "42P18" => (
            Permanent,
            "the type of a parameter is not clear, write it as $1::text (SQLSTATE 42P18)",
        ),
        "53300" => (
            Transient,
            "the server has no connection left (SQLSTATE 53300)",
        ),
        "55P03" => (Transient, "a lock is taken (SQLSTATE 55P03)"),
        "57014" => (
            Transient,
            "the statement ran longer than allowed or was cancelled (SQLSTATE 57014)",
        ),
        "P0001" => (
            Permanent,
            "a function or a trigger of the database refused (SQLSTATE P0001)",
        ),
        _ => match code.get(..2) {
            Some("08") => (Transient, "the connection failed (SQLSTATE class 08)"),
            Some("22") => (Permanent, "a value is not valid (SQLSTATE class 22)"),
            Some("23") => (Permanent, "a constraint does not hold (SQLSTATE class 23)"),
            Some("40") => (
                Transient,
                "the server rolled the transaction back (SQLSTATE class 40)",
            ),
            Some("42") => (
                Permanent,
                "the statement does not fit the database (SQLSTATE class 42)",
            ),
            Some("53") => (Transient, "the server lacks resources (SQLSTATE class 53)"),
            Some("57") => (
                Transient,
                "the server is starting or shutting down (SQLSTATE class 57)",
            ),
            _ => (Permanent, "the server refused the statement"),
        },
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::conflict("40001", true)]
    #[case::another_rollback("40003", true)]
    #[case::shutdown("57P01", true)]
    #[case::out_of_memory("53200", true)]
    #[case::duplicate("23505", false)]
    #[case::exclusion("23P01", false)]
    #[case::raised("P0001", false)]
    #[case::nothing("", false)]
    fn only_what_passes_by_itself_is_worth_a_repeat(#[case] code: &str, #[case] repeat: bool) {
        assert_eq!(explain(code).0 == ErrorKind::Transient, repeat);
    }

    #[test]
    fn every_explanation_of_a_code_names_it() {
        for code in [
            "0A000", "21000", "22001", "22003", "22012", "22P02", "23502", "23503", "23505",
            "23514", "25001", "25006", "3D000", "40001", "40P01", "42501", "42601", "42702",
            "42703", "42804", "42883", "42P01", "42P18", "53300", "55P03", "57014", "2BP01",
            "P0001",
        ] {
            assert!(explain(code).1.contains(code), "{code}");
        }
    }
}
