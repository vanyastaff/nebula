//! What the stored resources one execution binds resolve to, per node.
//!
//! An execution's binding manifest names exact stored rows, while an action asks
//! for a resource by its kind. [`NodeResourceRows`] is the translation: for each
//! node and kind, the registry row that serves it, or why none does. A refused
//! kind is recorded, never left out: left out, the node's lookup would fall
//! through to whatever other row of that kind its scope holds.

use std::{borrow::Cow, collections::HashMap, time::Duration};

use nebula_core::{CoreError, NodeKey, ResourceKey};
use nebula_error::{Classify, ErrorCode};
use nebula_resource::{RegistrarError, SlotIdentity};

use super::StoredResourceActivationError;

/// Stored-resource rows a durable execution binds, per node.
pub(crate) type NodeResourceRows = HashMap<NodeKey, HashMap<ResourceKey, BoundRow>>;

/// What one resource kind resolves to for one node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BoundRow {
    /// The registry row that serves it.
    Registered(SlotIdentity),
    /// No row serves it; the action that asks is told why.
    Refused(RowRefusal),
}

/// Why a node cannot get a stored resource it binds.
///
/// The detail reaches the action's error and the execution's record, so it
/// carries ids, kinds, slot names and error codes only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RowRefusal {
    detail: Cow<'static, str>,
    code: ErrorCode,
    retry: Retry,
}

/// Whether activating a refused row again may succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Retry {
    Never,
    /// The reason passes, after this long if that is known.
    After(Option<Duration>),
}

impl RowRefusal {
    /// The row could not be activated.
    pub(crate) fn activation_failed(error: &StoredResourceActivationError) -> Self {
        let detail = match error {
            // The typed registration's own text may quote the config; the
            // detail its author gave cannot.
            StoredResourceActivationError::Register(source) => match source {
                RegistrarError::Register { source, .. } if let Some(detail) = source.detail() => {
                    format!("{error}: {detail} ({})", source.code())
                },
                _ => format!("{error} ({})", source.code()),
            },
            _ => error.to_string(),
        };
        Self {
            detail: detail.into(),
            code: error.code(),
            retry: if error.is_retryable() {
                Retry::After(error.retry_hint().and_then(|hint| hint.after))
            } else {
                Retry::Never
            },
        }
    }

    /// The node binds several rows of one kind, and a lookup by kind cannot say
    /// which one it means.
    pub(crate) const fn several_rows() -> Self {
        Self::fixed(
            "ENGINE:RESOURCE_ROWS_AMBIGUOUS",
            "the node binds several stored resources of this kind, and an action asks for a \
             resource by its kind",
        )
    }

    /// This engine cannot activate stored rows at all.
    pub(crate) const fn no_activator() -> Self {
        Self::fixed(
            "ENGINE:RESOURCE_ACTIVATION_UNAVAILABLE",
            "this engine is not configured to activate stored resources",
        )
    }

    const fn fixed(code: &'static str, detail: &'static str) -> Self {
        Self {
            detail: Cow::Borrowed(detail),
            code: ErrorCode::new(code),
            retry: Retry::Never,
        }
    }

    /// Whether activating the row again may succeed.
    pub(crate) const fn is_retryable(&self) -> bool {
        matches!(self.retry, Retry::After(_))
    }

    /// The code of the reason.
    pub(crate) fn code(&self) -> &ErrorCode {
        &self.code
    }

    /// Whether `detail` is this refusal's own text.
    ///
    /// A [`CoreError`] says nothing about who wrote its detail. One that comes
    /// back equal to what the engine handed out quotes nothing foreign.
    pub(crate) fn wrote(&self, detail: &str) -> bool {
        self.detail == detail
    }

    /// The refusal as an action sees it when it asks for `key`.
    pub(crate) fn to_core_error(&self, key: &ResourceKey) -> CoreError {
        let retry_after = match self.retry {
            Retry::Never => None,
            Retry::After(delay) => delay,
        };
        CoreError::resource_unavailable(
            key.as_str(),
            self.detail.as_ref(),
            self.is_retryable(),
            retry_after,
        )
    }
}

#[cfg(test)]
mod tests {
    use nebula_credential::CredentialSlotResolveError;

    use super::*;

    fn seen_by_an_action(error: &StoredResourceActivationError) -> CoreError {
        RowRefusal::activation_failed(error).to_core_error(&ResourceKey::new("db").unwrap())
    }

    #[test]
    fn a_refused_registration_is_named_by_code_without_its_text() {
        let source = nebula_resource::Error::permanent("password `hunter2` is too short");
        let code = source.code();
        let error = seen_by_an_action(&StoredResourceActivationError::Register(
            RegistrarError::Register {
                kind: "db".to_owned(),
                source,
            },
        ));
        let text = error.to_string();
        assert!(text.contains(code.as_str()), "{text}");
        assert!(!text.contains("hunter2"), "{text}");
        assert!(!error.is_retryable());
    }

    #[test]
    fn a_refused_registration_gives_the_detail_of_its_author() {
        let error = seen_by_an_action(&StoredResourceActivationError::Register(
            RegistrarError::Register {
                kind: "db".to_owned(),
                source: nebula_resource::Error::permanent("password `hunter2` is too short")
                    .with_detail("the password is too short"),
            },
        ));
        let text = error.to_string();
        assert!(text.contains(": the password is too short ("), "{text}");
        assert!(!text.contains("hunter2"), "{text}");
    }

    #[test]
    fn a_passing_reason_says_when_to_try_again() {
        let retry_after = Duration::from_secs(3);
        let error = seen_by_an_action(&StoredResourceActivationError::Credential {
            slot: "auth".to_owned(),
            source: CredentialSlotResolveError::RefreshInFlight { retry_after },
        });
        assert!(error.is_retryable());
        assert_eq!(
            error.retry_hint().and_then(|hint| hint.after),
            Some(retry_after)
        );
    }
}
