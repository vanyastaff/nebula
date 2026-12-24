//! Resource lifecycle state tracking.
//!
//! [`ResourcePhase`] represents the current lifecycle phase of a resource,
//! and [`ResourceStatus`] bundles phase with generation and error information.

use crate::error::{CredentialUnavailableReason, ErrorKind};

/// Lifecycle phase of a managed resource.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourcePhase {
    /// Resource is being created for the first time.
    Initializing,
    /// Resource is healthy and accepting requests.
    Ready,
    /// Resource is being hot-reloaded with new config/credentials.
    Reloading,
    /// Resource is draining in-flight work before shutdown.
    Draining,
    /// Resource is shutting down.
    ShuttingDown,
    /// Resource has failed and is not usable.
    Failed,
}

impl ResourcePhase {
    /// Returns `true` if the resource can accept new acquire requests.
    pub fn is_accepting(&self) -> bool {
        matches!(self, Self::Ready | Self::Reloading)
    }

    /// Returns `true` if the resource is in a terminal or error state.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::ShuttingDown | Self::Failed)
    }
}

impl std::fmt::Display for ResourcePhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let label = match self {
            Self::Initializing => "initializing",
            Self::Ready => "ready",
            Self::Reloading => "reloading",
            Self::Draining => "draining",
            Self::ShuttingDown => "shutting_down",
            Self::Failed => "failed",
        };
        f.write_str(label)
    }
}

/// Structured summary of the last error a resource recorded.
///
/// Carries the typed [`ErrorKind`] classification alongside the
/// human-readable message, so status consumers can route on the kind
/// without parsing strings (the typed-observability definition of done).
#[derive(Debug, Clone)]
pub struct ResourceErrorSummary {
    /// Typed classification of the failure.
    pub kind: ErrorKind,
    /// Human-readable, secret-free description of the failure.
    pub message: String,
}

/// Snapshot of a resource's current status.
#[derive(Debug, Clone)]
pub struct ResourceStatus {
    /// Current lifecycle phase.
    pub phase: ResourcePhase,
    /// Monotonically increasing generation counter (incremented on reload).
    pub generation: u64,
    /// Typed summary of the last error, if any.
    pub last_error: Option<ResourceErrorSummary>,
}

impl ResourceStatus {
    /// Creates a new status in the initializing phase.
    pub fn new() -> Self {
        Self {
            phase: ResourcePhase::Initializing,
            generation: 0,
            last_error: None,
        }
    }

    /// The status of a registered row that accepts acquires, for fixtures
    /// that build a row without going through registration.
    #[cfg(test)]
    pub(crate) fn ready() -> Self {
        Self {
            phase: ResourcePhase::Ready,
            ..Self::new()
        }
    }
}

/// The bound credential slots currently denying use to a row, and why.
///
/// While any slot is listed the row admits no new work: acquires are
/// refused, leases admitted before the suspension observe
/// [`closing`](crate::ResourceGuard::closing), and no new instance is built.
/// Idle and retained instances are kept for reuse once every slot reopens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialSuspension {
    slots: Vec<(String, CredentialUnavailableReason)>,
}

impl CredentialSuspension {
    /// `slots` must be non-empty and sorted by slot name.
    pub(crate) fn new(slots: Vec<(String, CredentialUnavailableReason)>) -> Self {
        Self { slots }
    }

    /// Each suspended slot with its reason, ordered by slot name.
    pub fn slots(
        &self,
    ) -> impl ExactSizeIterator<Item = (&str, CredentialUnavailableReason)> + DoubleEndedIterator
    {
        self.slots
            .iter()
            .map(|(slot, reason)| (slot.as_str(), *reason))
    }

    /// The reason `slot` is suspended, if it is.
    pub fn reason_for(&self, slot: &str) -> Option<CredentialUnavailableReason> {
        self.slots
            .iter()
            .find(|(name, _)| name == slot)
            .map(|(_, reason)| *reason)
    }

    /// The reason reported to a refused caller: what a person has to put right
    /// (a new login first, then a host that is not allowed) before what passes
    /// by itself.
    pub fn reason(&self) -> CredentialUnavailableReason {
        self.leading().map_or(
            CredentialUnavailableReason::OperationBlocked,
            |(_, reason)| reason,
        )
    }

    /// The slot that gives [`reason`](Self::reason), with it.
    pub(crate) fn leading(&self) -> Option<(&str, CredentialUnavailableReason)> {
        self.slots().rev().max_by_key(|(_, reason)| reason.rank())
    }
}

impl Default for ResourceStatus {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_is_accepting() {
        assert!(ResourcePhase::Ready.is_accepting());
    }

    #[test]
    fn reloading_is_accepting() {
        assert!(ResourcePhase::Reloading.is_accepting());
    }

    #[test]
    fn initializing_is_not_accepting() {
        assert!(!ResourcePhase::Initializing.is_accepting());
    }

    #[test]
    fn a_suspension_is_told_by_what_a_person_has_to_do() {
        use CredentialUnavailableReason::{HostNotAllowed, OperationBlocked, ReauthRequired};
        let leading = |reasons: &[CredentialUnavailableReason]| {
            let slots = reasons
                .iter()
                .zip(["a", "b", "c"])
                .map(|(reason, slot)| (slot.to_owned(), *reason))
                .collect();
            let suspension = CredentialSuspension::new(slots);
            let (slot, reason) = suspension.leading().expect("a slot is suspended");
            assert_eq!(suspension.reason(), reason);
            (slot.to_owned(), reason)
        };
        assert_eq!(
            leading(&[OperationBlocked, HostNotAllowed, ReauthRequired]),
            ("c".to_owned(), ReauthRequired)
        );
        assert_eq!(
            leading(&[OperationBlocked, HostNotAllowed]),
            ("b".to_owned(), HostNotAllowed)
        );
        // The first of several alike.
        assert_eq!(
            leading(&[OperationBlocked, OperationBlocked]),
            ("a".to_owned(), OperationBlocked)
        );
    }

    #[test]
    fn draining_is_not_accepting() {
        assert!(!ResourcePhase::Draining.is_accepting());
    }

    #[test]
    fn shutting_down_is_terminal() {
        assert!(ResourcePhase::ShuttingDown.is_terminal());
    }

    #[test]
    fn failed_is_terminal() {
        assert!(ResourcePhase::Failed.is_terminal());
    }

    #[test]
    fn ready_is_not_terminal() {
        assert!(!ResourcePhase::Ready.is_terminal());
    }

    #[test]
    fn display_formats_correctly() {
        assert_eq!(ResourcePhase::Ready.to_string(), "ready");
        assert_eq!(ResourcePhase::ShuttingDown.to_string(), "shutting_down");
        assert_eq!(ResourcePhase::Failed.to_string(), "failed");
    }

    #[test]
    fn default_status_is_initializing() {
        let status = ResourceStatus::default();
        assert_eq!(status.phase, ResourcePhase::Initializing);
        assert_eq!(status.generation, 0);
        assert!(status.last_error.is_none());
    }
}
