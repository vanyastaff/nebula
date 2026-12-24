//! What the stored resources one execution binds resolve to, per node and slot.
//!
//! An execution's binding manifest names exact stored rows, one per resource slot
//! of a node, and an action asks for a slot. [`NodeResourceRows`] is the
//! translation: for each slot, the registry row that serves it, or why none
//! does. A refused slot is recorded, never left out: left out, the node's lookup
//! would fall through to whatever other row of that kind its scope holds.
//!
//! An action may also ask by kind. That works while the node binds one row of
//! the kind, see [`SlotRows::of_kind`].

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};

use nebula_core::{CoreError, NodeKey, ResourceId, ResourceKey};
use nebula_error::{Classify, ErrorCode};
use nebula_resource::SlotIdentity;

use super::StoredResourceActivationError;

/// Stored-resource rows a durable execution binds, per node.
pub(crate) type NodeResourceRows = HashMap<NodeKey, Arc<SlotRows>>;

/// What the resource slots of one node resolve to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SlotRows(BTreeMap<String, SlotRow>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct SlotRow {
    kind: ResourceKey,
    resource_id: ResourceId,
    row: BoundRow,
}

impl SlotRows {
    /// Records that `slot` binds the stored resource `resource_id` of `kind`,
    /// which resolved to `row`.
    pub(crate) fn bind(
        &mut self,
        slot: &str,
        kind: ResourceKey,
        resource_id: ResourceId,
        row: BoundRow,
    ) {
        self.0.insert(
            slot.to_owned(),
            SlotRow {
                kind,
                resource_id,
                row,
            },
        );
    }

    /// The row of `slot`; `None` when the node binds nothing to it.
    ///
    /// `kind` is what the action declares the slot to be.
    pub(crate) fn of_slot(
        &self,
        slot: &str,
        kind: &ResourceKey,
    ) -> Option<Result<&SlotIdentity, RowRefusal>> {
        let bound = self.0.get(slot)?;
        Some(if bound.kind == *kind {
            bound.row.served().map_err(|refusal| refusal.in_slot(slot))
        } else {
            Err(RowRefusal::other_kind().in_slot(slot))
        })
    }

    /// The row a lookup by `kind` means; `None` when the node binds none.
    ///
    /// A row that several slots bind is still one row. Two different rows are
    /// refused, not guessed between.
    pub(crate) fn of_kind(&self, kind: &ResourceKey) -> Option<Result<&SlotIdentity, RowRefusal>> {
        let mut bound = self.0.values().filter(|bound| bound.kind == *kind);
        let first = bound.next()?;
        Some(
            if bound.all(|other| other.resource_id == first.resource_id) {
                first.row.served().map_err(Clone::clone)
            } else {
                Err(RowRefusal::several_rows())
            },
        )
    }

    /// Whether activating the refused rows again may give the node one.
    pub(crate) fn may_recover(&self) -> bool {
        self.0
            .values()
            .any(|bound| matches!(&bound.row, BoundRow::Refused(refusal) if refusal.is_retryable()))
    }

    /// The refusal whose own text `detail` is, of a lookup for `kind`.
    ///
    /// A [`CoreError`] says nothing about who wrote its detail. One that comes
    /// back equal to what the engine handed out quotes nothing foreign.
    pub(crate) fn refusal_that_wrote(&self, kind: &str, detail: &str) -> Option<RowRefusal> {
        let kind = ResourceKey::new(kind).ok()?;
        self.0
            .keys()
            .filter_map(|slot| self.of_slot(slot, &kind)?.err())
            .chain(self.of_kind(&kind).and_then(Result::err))
            .find(|refusal| refusal.detail == detail)
    }
}

/// What one resource slot resolves to for one node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BoundRow {
    /// The registry row that serves it.
    Registered(SlotIdentity),
    /// No row serves it; the action that asks is told why.
    Refused(RowRefusal),
}

impl BoundRow {
    fn served(&self) -> Result<&SlotIdentity, &RowRefusal> {
        match self {
            Self::Registered(identity) => Ok(identity),
            Self::Refused(refusal) => Err(refusal),
        }
    }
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
        Self {
            detail: error.disclosed().into(),
            code: error.code(),
            retry: if error.is_retryable() {
                Retry::After(error.retry_hint().and_then(|hint| hint.after))
            } else {
                Retry::Never
            },
        }
    }

    /// The node binds several rows of the kind, and a lookup by kind cannot say
    /// which one it means.
    pub(crate) const fn several_rows() -> Self {
        Self::fixed(
            "ENGINE:RESOURCE_ROWS_AMBIGUOUS",
            "the node binds several stored resources of this kind, and only a slot says which \
             one is meant",
        )
    }

    /// The slot holds a resource of another kind than the action asks for: its
    /// factory names another provider than its declaration.
    const fn other_kind() -> Self {
        Self::fixed(
            "ENGINE:RESOURCE_SLOT_KIND",
            "a stored resource of another kind is bound to it",
        )
    }

    /// The refusal as a lookup by `slot` reports it: a node may have two slots
    /// of one kind.
    fn in_slot(&self, slot: &str) -> Self {
        Self {
            detail: format!("slot `{slot}`: {}", self.detail).into(),
            ..self.clone()
        }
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
    use nebula_resource::RegistrarError;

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
