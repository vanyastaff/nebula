//! What a failed action's error says about the credential slot or the resource
//! that failed it.

use std::{collections::HashMap, error::Error as _};

use nebula_action::{ActionError, CredentialSlotError};
use nebula_core::{CoreError, ResourceKey};
use nebula_error::{Classify, ErrorCode};
use nebula_resource::call::OperationError;

use crate::resource::BoundRow;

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
/// a row in `rows`, the node's stored resources, is the engine's own.
pub(crate) fn failure_cause(
    error: &ActionError,
    rows: Option<&HashMap<ResourceKey, BoundRow>>,
) -> Option<FailureCause> {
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
        && let Some(refusal) = rows
            .into_iter()
            .flatten()
            .filter(|(kind, _)| kind.as_str() == key)
            .find_map(|(_, row)| match row {
                BoundRow::Refused(refusal) if refusal.wrote(detail) => Some(refusal),
                _ => None,
            })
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
    use nebula_resource::ErrorKind;

    use super::*;
    use crate::resource::RowRefusal;

    const PROVIDER_TEXT: &str = "password `hunter2` was refused";

    fn db() -> ResourceKey {
        ResourceKey::new("db").expect("key")
    }

    fn refused(refusal: RowRefusal) -> HashMap<ResourceKey, BoundRow> {
        HashMap::from([(db(), BoundRow::Refused(refusal))])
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

    #[test]
    fn a_refused_row_says_why() {
        let refusal = RowRefusal::several_rows();
        let error = ActionError::from(refusal.to_core_error(&db()));
        let cause = failure_cause(&error, Some(&refused(refusal))).expect("the row was refused");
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
        for rows in [None, Some(refused(RowRefusal::several_rows()))] {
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
