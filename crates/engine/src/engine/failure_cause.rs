//! What a failed action's error says about the credential slot or the resource
//! that failed it.

use std::error::Error as _;

use nebula_action::{ActionError, CredentialSlotError};
use nebula_core::CoreError;
use nebula_error::{Classify, ErrorCode};
use nebula_resource::call::OperationError;

use crate::resource::SlotRows;

/// The part of an action's error that a credential slot or a resource wrote.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FailureCause {
    /// Which failure it was.
    pub(crate) code: ErrorCode,
    /// What happened, where that text is known to quote no provider.
    pub(crate) text: Option<String>,
}

/// Why a credential slot or a resource failed the action, if one did.
///
/// An action's error may quote a provider's answer, so its text never reaches a
/// record. Three texts cannot: a slot's error is its key and a static reason, a
/// managed call's error is a static string and typed facts, and the refusal of
/// a row in `rows`, what the node's slots bind, is the engine's own.
pub(crate) fn failure_cause(error: &ActionError, rows: Option<&SlotRows>) -> Option<FailureCause> {
    let source = error.source()?;
    if let Some(slot) = source.downcast_ref::<CredentialSlotError>() {
        return Some(FailureCause {
            code: slot.code().clone(),
            text: Some(slot.to_string()),
        });
    }
    if let Some(call) = source.downcast_ref::<OperationError>() {
        return Some(FailureCause {
            code: call.code(),
            text: Some(call.to_string()),
        });
    }
    let refused = source.downcast_ref::<CoreError>()?;
    if let CoreError::ResourceUnavailable { key, detail, .. } = refused
        && let Some(refusal) = rows.and_then(|rows| rows.refusal_that_wrote(key, detail))
    {
        return Some(FailureCause {
            code: refusal.code().clone(),
            text: Some(refused.to_string()),
        });
    }
    Some(FailureCause {
        code: refused.code(),
        text: None,
    })
}

#[cfg(test)]
mod tests {
    use nebula_core::{ResourceId, ResourceKey};
    use nebula_resource::ErrorKind;

    use super::*;
    use crate::resource::{BoundRow, RowRefusal};

    const PROVIDER_TEXT: &str = "password `hunter2` was refused";

    fn db() -> ResourceKey {
        ResourceKey::new("db").expect("key")
    }

    /// What a node resolves to whose slot `target` holds the only row of
    /// [`db`], and gets it refused.
    fn refused(refusal: RowRefusal) -> SlotRows {
        let mut rows = SlotRows::default();
        rows.bind(
            "target",
            db(),
            ResourceId::new(),
            BoundRow::Refused(refusal),
        );
        rows
    }

    #[test]
    fn a_managed_call_says_what_happened() {
        let cause = failure_cause(&OperationError::rejected("404 Not Found").into(), None)
            .expect("the call failed the action");
        assert_eq!(cause.code.as_str(), "RESOURCE:PERMANENT");
        assert!(
            cause
                .text
                .is_some_and(|text| text.contains("404 Not Found"))
        );
    }

    /// A lookup by slot says which slot it was, and the record repeats that; so
    /// does the refusal to guess between two rows of a kind.
    #[test]
    fn a_refused_row_says_why() {
        let mut rows = refused(RowRefusal::no_activator());
        let mut recorded = Vec::new();
        for lookup in [rows.of_slot("target", &db()), rows.of_kind(&db())] {
            let refusal = lookup.expect("bound").expect_err("refused");
            let error = ActionError::from(refusal.to_core_error(&db()));
            let cause = failure_cause(&error, Some(&rows)).expect("the row was refused");
            recorded.push((cause.code.as_str().to_owned(), cause.text.expect("a text")));
        }
        let code = "ENGINE:RESOURCE_ACTIVATION_UNAVAILABLE".to_owned();
        let why = "this engine is not configured to activate stored resources";
        assert_eq!(
            recorded,
            [
                (
                    code.clone(),
                    format!("resource unavailable: db: slot `target`: {why}")
                ),
                (code, format!("resource unavailable: db: {why}")),
            ]
        );

        let source = BoundRow::Refused(RowRefusal::no_activator());
        rows.bind("source", db(), ResourceId::new(), source);
        let refusal = rows.of_kind(&db()).expect("bound").expect_err("two rows");
        let error = ActionError::from(refusal.to_core_error(&db()));
        let cause = failure_cause(&error, Some(&rows)).expect("the lookup was refused");
        assert_eq!(cause.code.as_str(), "ENGINE:RESOURCE_ROWS_AMBIGUOUS");
        assert!(
            cause
                .text
                .is_some_and(|text| text.contains("several stored resources"))
        );
    }

    /// An accessor error whose text the engine did not write is named by code,
    /// also at a node that has a refused row.
    #[test]
    fn a_foreign_text_is_left_out() {
        let foreign = nebula_resource::Error::new(ErrorKind::Permanent, PROVIDER_TEXT)
            .with_resource_key(db())
            .to_core_error();
        assert!(foreign.to_string().contains(PROVIDER_TEXT));
        for rows in [None, Some(refused(RowRefusal::no_activator()))] {
            let cause = failure_cause(&foreign.clone().into(), rows.as_ref()).expect("a cause");
            assert_eq!(
                cause,
                FailureCause {
                    code: ErrorCode::new("CORE:RESOURCE_UNAVAILABLE"),
                    text: None,
                }
            );
        }
        // A managed call drops the text of the error it was made from.
        let call = OperationError::from(nebula_resource::Error::permanent(PROVIDER_TEXT));
        let cause = failure_cause(&call.into(), None).expect("a cause");
        assert!(cause.text.is_some_and(|text| !text.contains("hunter2")));
    }

    #[test]
    fn an_actions_own_failure_has_no_cause() {
        assert_eq!(
            failure_cause(&ActionError::fatal(PROVIDER_TEXT), None),
            None
        );
        assert_eq!(failure_cause(&ActionError::Cancelled, None), None);
    }
}
