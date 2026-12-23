//! Public lifecycle status of a stored credential.
//!
//! What a credential *can* do is decided by its capability sub-traits
//! ([`Interactive`](crate::Interactive), [`Refreshable`](crate::Refreshable),
//! [`Revocable`](crate::Revocable), [`Testable`](crate::Testable),
//! [`Dynamic`](crate::Dynamic)). What may be done with a stored one *now* is
//! decided by durable state: the retry gate, the reauthentication flag and the
//! operation claim. This module names that second answer for callers.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Which renewals a scheme family sanctions, declared in
/// [`SchemeFamily::refresh_classes`](crate::SchemeFamily::refresh_classes).
pub use nebula_core::auth::RefreshStrategyKind;
pub use nebula_storage_port::CredentialIncidentRef;

/// Secret-free durable availability of a persisted credential.
///
/// Claims remain internal authority, but their durable operation gate is part
/// of public availability. Claim ids, generations, holders, and fences never
/// enter this projection. Tombstones remain a persistence invariant:
/// management reads treat them as absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CredentialLifecycleState {
    /// No durable gate prevents ordinary credential use or refresh.
    Ready,
    /// Automatic refresh is deferred until a backend-authored instant.
    RefreshDeferred {
        /// Earliest instant at which automatic refresh may be attempted again.
        retry_at: DateTime<Utc>,
    },
    /// Automatic refresh is durably blocked until an explicit
    /// authority-changing transition supplies new material.
    RefreshBlocked,
    /// The credential cannot be used until interactive authorization succeeds.
    ReauthRequired,
    /// One typed provider operation is currently in flight.
    OperationInFlight {
        /// Public operation category; no claim authority is exposed.
        operation: CredentialLifecycleOperation,
    },
    /// An expired provider operation requires explicit reconciliation.
    ReconciliationRequired {
        /// Typed operation when the incident was created by an operation-aware
        /// runtime. `None` denotes a legacy unclassified incident, which cannot
        /// be adjudicated and must be replaced explicitly.
        operation: Option<CredentialLifecycleOperation>,
        /// The incident a reconciliation must name. `None` only while a legacy
        /// unclassified operation is still in flight, which has no expired
        /// incident yet.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        incident: Option<CredentialIncidentRef>,
    },
}

/// Public, secret-free provider operation category used by lifecycle status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialLifecycleOperation {
    /// Renewable material refresh.
    Refresh,
    /// Provider-side credential revocation.
    Revoke,
}

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
mod tests;
