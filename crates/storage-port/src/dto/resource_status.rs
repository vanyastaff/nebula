//! Cross-process resource runtime status.
//!
//! A resource instance lives in the `Manager` of the worker that activated
//! it; the API that reports its status runs in another process. Workers
//! publish a per-row snapshot and renew a liveness heartbeat; readers only
//! trust snapshots whose worker heartbeat has not expired, so a crashed
//! worker's status disappears on its own instead of reporting a stale
//! `ready` forever. Snapshots carry the lifecycle state and why a row failed:
//! never config or credential material.

use std::fmt;

/// Stable identity of a publishing worker process.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StatusWorkerId(String);

/// Longest accepted [`StatusWorkerId`] in bytes.
pub const MAX_STATUS_WORKER_ID_BYTES: usize = 128;

impl StatusWorkerId {
    /// Validates a worker identity: 1..=128 bytes, printable ASCII.
    ///
    /// # Errors
    ///
    /// [`ResourceStatusValueError::WorkerId`] when empty, too long or not
    /// printable ASCII.
    pub fn new(value: impl Into<String>) -> Result<Self, ResourceStatusValueError> {
        let value = value.into();
        let valid = !value.is_empty()
            && value.len() <= MAX_STATUS_WORKER_ID_BYTES
            && value.bytes().all(|byte| byte.is_ascii_graphic());
        if valid {
            Ok(Self(value))
        } else {
            Err(ResourceStatusValueError::WorkerId)
        }
    }

    /// The identity as stored.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for StatusWorkerId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("StatusWorkerId")
            .field(&self.0)
            .finish()
    }
}

/// Closed lifecycle vocabulary persisted for a resource row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ResourceStatusPhase {
    /// Runtime is being constructed.
    Initializing,
    /// Healthy and serving.
    Ready,
    /// Reloading; may still accept.
    Reloading,
    /// Draining in-flight work.
    Draining,
    /// Shutting down.
    ShuttingDown,
    /// Failed.
    Failed,
    /// A phase the publishing worker's build does not name.
    Unknown,
}

impl ResourceStatusPhase {
    /// Every phase, in persisted-token order.
    pub const ALL: [Self; 7] = [
        Self::Initializing,
        Self::Ready,
        Self::Reloading,
        Self::Draining,
        Self::ShuttingDown,
        Self::Failed,
        Self::Unknown,
    ];

    /// The persisted token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Initializing => "initializing",
            Self::Ready => "ready",
            Self::Reloading => "reloading",
            Self::Draining => "draining",
            Self::ShuttingDown => "shutting_down",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }

    /// Parses a persisted token.
    ///
    /// # Errors
    ///
    /// [`ResourceStatusValueError::Phase`] for an unrecognised token.
    pub fn parse(token: &str) -> Result<Self, ResourceStatusValueError> {
        Self::ALL
            .into_iter()
            .find(|phase| phase.as_str() == token)
            .ok_or(ResourceStatusValueError::Phase)
    }
}

/// Why a resource row failed, as a closed vocabulary: what has to happen
/// before it can serve again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ResourceFailureReason {
    /// A credential slot has no credential to use: none is bound, or the bound
    /// one was deleted or revoked. Another one has to be chosen.
    CredentialMissing,
    /// The bound credential needs a new login.
    CredentialLoginRequired,
    /// An operation on the bound credential has not finished, or nobody knows
    /// how it ended. The row serves again once it is settled.
    CredentialBusy,
    /// The bound credential cannot be used in its slot: it is of another type,
    /// lacks what the slot asks for, or its stored state was refused.
    CredentialUnusable,
    /// The kind refused the row's settings.
    SettingsRefused,
    /// The attempt ended for a reason that passes: storage did not answer, or
    /// the activation took too long or was stopped. The next one may succeed.
    Temporary,
    /// This installation cannot run the kind as it is set up. Changing the row
    /// does not help.
    Installation,
}

impl ResourceFailureReason {
    /// Every reason, in persisted-token order.
    pub const ALL: [Self; 7] = [
        Self::CredentialMissing,
        Self::CredentialLoginRequired,
        Self::CredentialBusy,
        Self::CredentialUnusable,
        Self::SettingsRefused,
        Self::Temporary,
        Self::Installation,
    ];

    /// The persisted token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CredentialMissing => "credential_missing",
            Self::CredentialLoginRequired => "credential_login_required",
            Self::CredentialBusy => "credential_busy",
            Self::CredentialUnusable => "credential_unusable",
            Self::SettingsRefused => "settings_refused",
            Self::Temporary => "temporary",
            Self::Installation => "installation",
        }
    }

    /// Parses a persisted token.
    ///
    /// # Errors
    ///
    /// [`ResourceStatusValueError::FailureReason`] for an unrecognised token.
    pub fn parse(token: &str) -> Result<Self, ResourceStatusValueError> {
        Self::ALL
            .into_iter()
            .find(|reason| reason.as_str() == token)
            .ok_or(ResourceStatusValueError::FailureReason)
    }
}

/// Longest slot name a [`ResourceStatusFailure`] carries, in bytes.
pub const MAX_FAILURE_SLOT_BYTES: usize = 128;

/// Longest message a [`ResourceStatusFailure`] carries, in bytes.
pub const MAX_FAILURE_MESSAGE_BYTES: usize = 1024;

/// Why one worker cannot serve a row.
///
/// Everybody who may read the resource sees it. Whoever builds one answers for
/// the text: ids, kinds, slot names, codes and text an author wrote for the
/// purpose, never the text of a foreign error, config or credential material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceStatusFailure {
    reason: ResourceFailureReason,
    slot: Option<String>,
    message: String,
}

impl ResourceStatusFailure {
    /// A failure for `reason` that `message` explains. The message is cut to
    /// [`MAX_FAILURE_MESSAGE_BYTES`].
    #[must_use]
    pub fn new(reason: ResourceFailureReason, message: impl Into<String>) -> Self {
        let mut message = message.into();
        message.truncate(message.floor_char_boundary(MAX_FAILURE_MESSAGE_BYTES));
        Self {
            reason,
            slot: None,
            message,
        }
    }

    /// Names the credential slot it is about. A name that is empty or longer
    /// than [`MAX_FAILURE_SLOT_BYTES`] names no declared slot and is left out.
    #[must_use]
    pub fn in_slot(mut self, slot: impl Into<String>) -> Self {
        let slot = slot.into();
        self.slot = (1..=MAX_FAILURE_SLOT_BYTES)
            .contains(&slot.len())
            .then_some(slot);
        self
    }

    /// What has to happen before the row can serve again.
    #[must_use]
    pub const fn reason(&self) -> ResourceFailureReason {
        self.reason
    }

    /// The credential slot it is about, if it is about one.
    #[must_use]
    pub fn slot(&self) -> Option<&str> {
        self.slot.as_deref()
    }

    /// What went wrong, for a person.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// One worker's view of one resource row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceStatusSnapshot {
    /// Stored resource row id (`res_…`).
    pub resource_id: String,
    /// Lifecycle phase.
    pub phase: ResourceStatusPhase,
    /// Serving healthily.
    pub healthy: bool,
    /// Accepting new acquires.
    pub accepting: bool,
    /// Stored row version the worker activated.
    pub row_version: u64,
    /// Why the row failed. `None` in every other phase, and for a worker whose
    /// build does not report it.
    pub failure: Option<ResourceStatusFailure>,
}

/// A snapshot published by a worker whose heartbeat is still live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveResourceStatus {
    /// The publishing worker.
    pub worker_id: StatusWorkerId,
    /// Its view of the row.
    pub snapshot: ResourceStatusSnapshot,
}

/// A resource-status value failed validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ResourceStatusValueError {
    /// Worker id empty, longer than 128 bytes, or not printable ASCII.
    #[error("resource status worker id must be 1..=128 printable ASCII bytes")]
    WorkerId,
    /// Phase token outside the closed vocabulary.
    #[error("resource status phase is not a known token")]
    Phase,
    /// Failure token outside the closed vocabulary.
    #[error("resource failure reason is not a known token")]
    FailureReason,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_tokens_round_trip_and_reject_unknown_tokens() {
        for phase in ResourceStatusPhase::ALL {
            assert_eq!(ResourceStatusPhase::parse(phase.as_str()), Ok(phase));
        }
        assert_eq!(
            ResourceStatusPhase::parse("Ready"),
            Err(ResourceStatusValueError::Phase)
        );
    }

    #[test]
    fn failure_reason_tokens_round_trip_and_reject_unknown_tokens() {
        for reason in ResourceFailureReason::ALL {
            assert_eq!(ResourceFailureReason::parse(reason.as_str()), Ok(reason));
        }
        assert_eq!(
            ResourceFailureReason::parse("failed"),
            Err(ResourceStatusValueError::FailureReason)
        );
    }

    #[test]
    fn a_failure_keeps_within_what_a_store_accepts() {
        let reason = ResourceFailureReason::CredentialMissing;
        // Two bytes a letter: the limit falls between two letters.
        let long = ResourceStatusFailure::new(reason, format!("x{}", "ж".repeat(1024)));
        assert_eq!(long.message().len(), MAX_FAILURE_MESSAGE_BYTES - 1);
        assert!(long.message().ends_with('ж'));

        let short = ResourceStatusFailure::new(reason, "gone").in_slot("auth");
        assert_eq!((short.slot(), short.message()), (Some("auth"), "gone"));
        for refused in [String::new(), "s".repeat(MAX_FAILURE_SLOT_BYTES + 1)] {
            assert_eq!(short.clone().in_slot(refused).slot(), None);
        }
    }

    #[test]
    fn worker_id_is_bounded_printable_ascii() {
        assert!(StatusWorkerId::new("worker:0a1b").is_ok());
        assert!(StatusWorkerId::new("").is_err());
        assert!(StatusWorkerId::new("has space").is_err());
        assert!(StatusWorkerId::new("x".repeat(MAX_STATUS_WORKER_ID_BYTES + 1)).is_err());
    }
}
