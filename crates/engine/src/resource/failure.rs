//! Why a stored resource cannot serve, as its status and the record of a
//! failed node say it.
//!
//! The text reaches everybody who may read the resource or the execution, so
//! it is made of ids, kinds, slot names, error codes and what an author wrote
//! for the purpose. The text of a foreign error stays in the logs.

use nebula_credential::CredentialSlotResolveError;
use nebula_error::{Classify, ErrorCategory};
use nebula_resource::{CredentialUnavailableReason, RegistrarError};
use nebula_storage_port::dto::{ResourceFailureReason, ResourceStatusFailure};

use super::{
    StoredResourceActivationError,
    activation::{CredentialClass, classify},
};

impl StoredResourceActivationError {
    /// What went wrong, for a person.
    pub(crate) fn disclosed(&self) -> String {
        match self {
            // The typed registration's own text may quote the config; the
            // detail its author gave cannot.
            Self::Register(source) => match source {
                RegistrarError::Register { source, .. } if let Some(detail) = source.detail() => {
                    format!("{self}: {detail} ({})", source.code())
                },
                _ => format!("{self} ({})", source.code()),
            },
            _ => self.to_string(),
        }
    }

    /// The failure as the resource's status tells it.
    pub(crate) fn status_failure(&self) -> ResourceStatusFailure {
        let (reason, slot) = match self {
            Self::Credential { slot, source } => {
                let reason = match classify(source) {
                    CredentialClass::Blocked(reason) => return credential_denied(slot, reason),
                    CredentialClass::Transient => ResourceFailureReason::Temporary,
                    CredentialClass::Terminal => match source {
                        CredentialSlotResolveError::NotFound
                        | CredentialSlotResolveError::Revoked => {
                            ResourceFailureReason::CredentialMissing
                        },
                        _ => ResourceFailureReason::CredentialUnusable,
                    },
                };
                (reason, Some(slot))
            },
            Self::MissingRequiredSlot { slot } => {
                (ResourceFailureReason::CredentialMissing, Some(slot))
            },
            Self::UndeclaredSlot { slot }
            | Self::InvalidCredentialSelector { slot }
            | Self::CredentialHost { slot } => {
                (ResourceFailureReason::CredentialUnusable, Some(slot))
            },
            Self::TimedOut(_) | Self::Cancelled => (ResourceFailureReason::Temporary, None),
            // A cancelled registration is not worth repeating by itself, but it
            // says nothing about the settings either.
            Self::Storage(_) | Self::Register(_)
                if self.is_retryable() || self.category() == ErrorCategory::Cancelled =>
            {
                (ResourceFailureReason::Temporary, None)
            },
            Self::Register(RegistrarError::Register { .. }) => {
                (ResourceFailureReason::SettingsRefused, None)
            },
            // The kind, its policy or the engine around it. The last three
            // are answered before a version of the row is read, so no row is
            // ever recorded as failed with them.
            Self::Register(_)
            | Self::Storage(_)
            | Self::UnknownKind { .. }
            | Self::UndeclaredAccountSlot { .. }
            | Self::NoCredentialResolver { .. }
            | Self::InvalidTenantScope
            | Self::NotFound { .. }
            | Self::KindMismatch { .. } => (ResourceFailureReason::Installation, None),
        };
        let failure = ResourceStatusFailure::new(reason, self.disclosed());
        match slot {
            Some(slot) => failure.in_slot(slot),
            None => failure,
        }
    }
}

/// The credential of `slot` was revoked or deleted under a registered row.
pub(crate) fn credential_revoked(slot: &str) -> ResourceStatusFailure {
    StoredResourceActivationError::Credential {
        slot: slot.to_owned(),
        source: CredentialSlotResolveError::Revoked,
    }
    .status_failure()
}

/// Bound credentials suspend a registered row, `slots` with their reasons. A
/// slot that waits for a person, for a login first, is named before the others,
/// which may open by themselves.
pub(crate) fn credential_suspended<'a>(
    slots: impl Iterator<Item = (&'a str, CredentialUnavailableReason)>,
) -> Option<ResourceStatusFailure> {
    slots
        .min_by_key(|(_, reason)| match reason {
            CredentialUnavailableReason::ReauthRequired => 0,
            CredentialUnavailableReason::HostNotAllowed => 1,
            _ => 2,
        })
        .map(|(slot, reason)| credential_denied(slot, reason))
}

/// The credential of `slot` exists but may not be used now.
fn credential_denied(slot: &str, reason: CredentialUnavailableReason) -> ResourceStatusFailure {
    let (reason, message) = match reason {
        CredentialUnavailableReason::ReauthRequired => (
            ResourceFailureReason::CredentialLoginRequired,
            format!("credential for slot `{slot}` needs a new login"),
        ),
        CredentialUnavailableReason::OperationBlocked => (
            ResourceFailureReason::CredentialBusy,
            format!(
                "credential for slot `{slot}` cannot be used until an operation on it finishes"
            ),
        ),
        CredentialUnavailableReason::Absent => (
            ResourceFailureReason::CredentialMissing,
            format!("credential for slot `{slot}` does not exist any more"),
        ),
        CredentialUnavailableReason::HostNotAllowed => {
            return StoredResourceActivationError::CredentialHost {
                slot: slot.to_owned(),
            }
            .status_failure();
        },
        _ => (
            ResourceFailureReason::Temporary,
            format!("credential for slot `{slot}` cannot be used now: {reason}"),
        ),
    };
    ResourceStatusFailure::new(reason, message).in_slot(slot)
}

/// The service behind a registered row did not answer the last calls, so new
/// ones are held back. It stays so until a call is answered, and without a
/// call nobody finds out.
pub(crate) fn service_silent() -> ResourceStatusFailure {
    ResourceStatusFailure::new(
        ResourceFailureReason::Temporary,
        "the service did not answer the last calls; one call at a time tries it until it does",
    )
}

/// The worker declared a registered row failed. It does so only when a
/// shutdown gives up on work that still holds the row.
pub(crate) fn abandoned_in_shutdown() -> ResourceStatusFailure {
    ResourceStatusFailure::new(
        ResourceFailureReason::Temporary,
        "the worker gave the resource up while it shut down",
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nebula_credential::CredentialOperationKind;
    use nebula_resource::Error;
    use nebula_storage_port::StorageError;

    use super::{ResourceFailureReason as Reason, StoredResourceActivationError as Activation, *};

    fn credential(source: CredentialSlotResolveError) -> Activation {
        Activation::Credential {
            slot: "auth".to_owned(),
            source,
        }
    }

    fn registration(source: Error) -> Activation {
        Activation::Register(RegistrarError::Register {
            kind: "db".to_owned(),
            source,
        })
    }

    #[test]
    fn every_recorded_failure_says_what_has_to_happen() {
        let slot = || "auth".to_owned();
        for (error, reason, in_slot) in [
            (
                credential(CredentialSlotResolveError::Revoked),
                Reason::CredentialMissing,
                true,
            ),
            (
                credential(CredentialSlotResolveError::NotFound),
                Reason::CredentialMissing,
                true,
            ),
            (
                Activation::MissingRequiredSlot { slot: slot() },
                Reason::CredentialMissing,
                true,
            ),
            (
                credential(CredentialSlotResolveError::ReauthRequired),
                Reason::CredentialLoginRequired,
                true,
            ),
            (
                credential(CredentialSlotResolveError::OperationBlocked {
                    operation: CredentialOperationKind::Refresh,
                }),
                Reason::CredentialBusy,
                true,
            ),
            (
                credential(CredentialSlotResolveError::WrongCredentialKey),
                Reason::CredentialUnusable,
                true,
            ),
            (
                credential(CredentialSlotResolveError::MissingCapabilities),
                Reason::CredentialUnusable,
                true,
            ),
            (
                Activation::InvalidCredentialSelector { slot: slot() },
                Reason::CredentialUnusable,
                true,
            ),
            (
                Activation::UndeclaredSlot { slot: slot() },
                Reason::CredentialUnusable,
                true,
            ),
            (
                Activation::CredentialHost { slot: slot() },
                Reason::CredentialUnusable,
                true,
            ),
            (
                credential(CredentialSlotResolveError::Unavailable),
                Reason::Temporary,
                true,
            ),
            (
                Activation::TimedOut(Duration::from_secs(30)),
                Reason::Temporary,
                false,
            ),
            (Activation::Cancelled, Reason::Temporary, false),
            (
                Activation::Storage(StorageError::Connection("db:5432".to_owned())),
                Reason::Temporary,
                false,
            ),
            (
                registration(Error::transient("busy")),
                Reason::Temporary,
                false,
            ),
            (registration(Error::cancelled()), Reason::Temporary, false),
            (
                registration(Error::permanent("port 0")),
                Reason::SettingsRefused,
                false,
            ),
            (
                Activation::Register(RegistrarError::UnknownKind("db".to_owned())),
                Reason::Installation,
                false,
            ),
            (
                Activation::UnknownKind {
                    kind: "db".to_owned(),
                },
                Reason::Installation,
                false,
            ),
            (
                Activation::NoCredentialResolver { slot: slot() },
                Reason::Installation,
                false,
            ),
        ] {
            let failure = error.status_failure();
            assert_eq!(failure.reason(), reason, "{error:?}");
            assert_eq!(failure.slot(), in_slot.then_some("auth"), "{error:?}");
            assert!(!failure.message().is_empty(), "{error:?}");
        }
    }

    #[test]
    fn a_foreign_text_is_not_shown() {
        for error in [
            registration(Error::permanent("password `hunter2` is too short")),
            registration(Error::transient("no answer from hunter2.internal")),
            Activation::Storage(StorageError::Connection(
                "postgres://u:hunter2@db".to_owned(),
            )),
        ] {
            let failure = error.status_failure();
            assert!(!failure.message().contains("hunter2"), "{failure:?}");
        }
        let detailed = registration(
            Error::permanent("password `hunter2` is too short").with_detail("too short"),
        );
        assert!(detailed.status_failure().message().contains("too short"));
    }

    #[test]
    fn a_login_is_named_before_what_passes_by_itself() {
        use CredentialUnavailableReason::{HostNotAllowed, OperationBlocked, ReauthRequired};
        let suspended = |slots: [(&str, CredentialUnavailableReason); 2]| {
            let failure = credential_suspended(slots.into_iter()).expect("a slot is suspended");
            (failure.reason(), failure.slot().map(str::to_owned))
        };
        assert_eq!(
            suspended([("a", OperationBlocked), ("b", ReauthRequired)]),
            (Reason::CredentialLoginRequired, Some("b".to_owned()))
        );
        assert_eq!(
            suspended([("a", OperationBlocked), ("b", OperationBlocked)]),
            (Reason::CredentialBusy, Some("a".to_owned()))
        );
        assert_eq!(
            suspended([("a", OperationBlocked), ("b", HostNotAllowed)]),
            (Reason::CredentialUnusable, Some("b".to_owned()))
        );
        assert_eq!(
            suspended([("a", HostNotAllowed), ("b", ReauthRequired)]),
            (Reason::CredentialLoginRequired, Some("b".to_owned()))
        );
    }
}
