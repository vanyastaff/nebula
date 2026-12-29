//! What every backend reads out of a stored question the same way.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
use std::collections::BTreeSet;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
use nebula_core::id::QuestionId;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
use nebula_storage_port::StorageError;
use nebula_storage_port::dto::{AnswerOutcome, QuestionRecord, QuestionStatus};
#[cfg(any(feature = "sqlite", feature = "postgres"))]
use nebula_storage_port::dto::{QuestionAudience, StoredAnswer};

/// Why an answer that changed nothing was refused, read from the question as it
/// stands.
pub(crate) fn refused_answer(record: QuestionRecord) -> AnswerOutcome {
    if record.status != QuestionStatus::Open {
        AnswerOutcome::NotOpen(record)
    } else if record.run_ends {
        AnswerOutcome::RunEnding(record)
    } else {
        AnswerOutcome::PastDeadline(record)
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn decode_id(id: &str) -> Result<QuestionId, StorageError> {
    id.parse()
        .map_err(|_| StorageError::Corrupt("column `id` is not a question id".into()))
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn decode_status(name: &str) -> Result<QuestionStatus, StorageError> {
    name.parse()
        .map_err(|_| StorageError::Corrupt("column `status` is not a question status".into()))
}

/// The flag decides whether the question names people. Without it, names are
/// not read as nobody's.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn decode_audience(restricted: bool, names: Vec<String>) -> QuestionAudience {
    if restricted {
        QuestionAudience::Named(names.into_iter().collect::<BTreeSet<_>>())
    } else {
        QuestionAudience::Anyone
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn decode_answer(
    value: Option<serde_json::Value>,
    answered_by: Option<String>,
) -> Result<Option<StoredAnswer>, StorageError> {
    match (value, answered_by) {
        (None, None) => Ok(None),
        (Some(value), Some(answered_by)) => Ok(Some(StoredAnswer { value, answered_by })),
        _ => Err(StorageError::Corrupt(
            "an answer is stored without its person, or a person without an answer".into(),
        )),
    }
}
