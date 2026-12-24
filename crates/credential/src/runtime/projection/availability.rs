//! Secret-free availability observation of a bound credential.
//!
//! A resource row bound to a credential needs to know, cheaply and often,
//! whether the credential may be used right now at the material it already
//! holds: a credential can deny use without changing material (it needs
//! reauthentication, or a revoke or an unreconciled operation blocks it). The
//! observer answers from **one** operational-head read — the same
//! owner-qualified, secret-free checks slot projection runs before it decrypts
//! anything — and never loads or decrypts material. Consumers compare the
//! observed material epoch with what they installed and project (decrypt)
//! only when the material actually changed.
//!
//! An `Open` operation status also carries the credential's **use revision**
//! (the backend-authored admission epoch), exposed as
//! [`CredentialAvailabilityObservation::admission_epoch`]. A consumer that
//! admitted work at one use revision compares it with the observed one: a
//! higher revision at the same material means use was closed and reopened in
//! between (an abandoned revoke claim, a cleared reauthentication), so the old
//! admission must not continue (Design CONTRACT "old use revision does not
//! admit"). In-flight and reconciliation statuses carry no use revision.

use std::{future::Future, pin::Pin};

use nebula_storage_port::CredentialSelector;
use nebula_storage_port::store::{
    CredentialOperationKind, CredentialOperationStatus, StoredCredentialOperationalHead,
};
use tokio_util::sync::CancellationToken;

use super::refusal::CredentialRefusalOutcome;
use crate::runtime::availability::{CredentialUseAvailability, CredentialUseDenial, classify_use};
use crate::{CredentialId, CredentialKey, CredentialPersistenceError, TenantScope};

/// Whether a new use of the credential may be admitted now.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialAvailability {
    /// New uses are admitted at the observed material.
    Available,
    /// A refresh is crossing the provider boundary. Not a block: the refresh
    /// either commits new material or leaves the current one usable.
    RefreshInFlight,
    /// New uses are refused until the block clears.
    Blocked(CredentialBlock),
}

/// Why a credential refuses new uses at its current material.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialBlock {
    /// Interactive reauthentication must complete first.
    ReauthRequired,
    /// A non-refresh operation (a revoke) is crossing the provider boundary.
    OperationInFlight {
        /// The operation in flight.
        operation: CredentialOperationKind,
    },
    /// An operation's provider outcome is unknown and awaits reconciliation.
    ReconciliationRequired {
        /// The operation whose outcome is unknown.
        operation: CredentialOperationKind,
    },
}

/// One secret-free observation of a credential's availability and the
/// material it was observed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CredentialAvailabilityObservation {
    material_epoch: u64,
    revision: u64,
    admission_epoch: Option<u64>,
    availability: CredentialAvailability,
}

impl CredentialAvailabilityObservation {
    /// Construct an observation for a trusted observer adapter, without a
    /// use revision (see [`with_admission_epoch`](Self::with_admission_epoch)).
    #[must_use]
    pub const fn new(
        material_epoch: u64,
        revision: u64,
        availability: CredentialAvailability,
    ) -> Self {
        Self {
            material_epoch,
            revision,
            admission_epoch: None,
            availability,
        }
    }

    /// Attach the use revision (admission epoch) the observation was read
    /// with. Set it only from an `Open` operation status.
    #[must_use]
    pub const fn with_admission_epoch(mut self, admission_epoch: u64) -> Self {
        self.admission_epoch = Some(admission_epoch);
        self
    }

    /// Backend-authored use revision observed, when the operation status
    /// carried one (`Open`, whether available or awaiting reauthentication).
    /// `None` while an operation is in flight or awaits reconciliation, and
    /// from an adapter that does not report it.
    #[must_use]
    pub const fn admission_epoch(&self) -> Option<u64> {
        self.admission_epoch
    }

    /// Backend-authored material epoch observed.
    #[must_use]
    pub const fn material_epoch(&self) -> u64 {
        self.material_epoch
    }

    /// Persisted aggregate revision observed with the material epoch.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether new uses are admitted.
    #[must_use]
    pub const fn availability(&self) -> CredentialAvailability {
        self.availability
    }
}

/// Closed, secret-free failures of [`CredentialAvailabilityObserver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CredentialObserveError {
    /// No live operational head: the id is absent, belongs to another
    /// tenant, or the credential is tombstoned. A consumer that must tell a
    /// tombstone apart resolves the slot.
    #[error("credential has no live operational head")]
    Absent,
    /// The stored credential contract differs from the expected one.
    #[error("credential key does not match slot contract")]
    WrongCredentialKey,
    /// Credential persistence is temporarily unavailable.
    #[error("credential persistence is temporarily unavailable")]
    Unavailable,
    /// Stored state is inconsistent.
    #[error("credential state is invalid")]
    InvalidState,
    /// The observation was cancelled.
    #[error("credential observation cancelled")]
    Cancelled,
}

/// What a consumer of an owner-qualified credential learns about it without its
/// secret, and what it reports back. Object-safe.
pub trait CredentialAvailabilityObserver: Send + Sync {
    /// Observe whether `credential_id` may be used now, and at which material.
    /// Exactly one operational-head read; no material load, no decryption, no
    /// projection.
    fn observe_availability<'a>(
        &'a self,
        scope: &'a TenantScope,
        credential_id: CredentialId,
        expected_key: CredentialKey,
        cancel: CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CredentialAvailabilityObservation, CredentialObserveError>>
                + Send
                + 'a,
        >,
    >;

    /// Report that the service of `credential_id` refused the material handed
    /// out at `material_epoch`, such as with an HTTP `401`, and learn whether
    /// other material is there or on its way.
    ///
    /// The material may have been revoked at the service, or may live shorter
    /// than the service said. A refreshable credential is then due for its
    /// scheduled refresh at once instead of at its expiry; see
    /// [`CredentialRefusalOutcome`]. The report never calls the provider and
    /// never changes the material itself. It does not say that the caller may
    /// repeat its call: that depends on what the service did with it.
    ///
    /// The default is for an observer that cannot tell the store: it reports
    /// [`Kept`](CredentialRefusalOutcome::Kept).
    ///
    /// # Errors
    ///
    /// Why the credential could not be read or marked; the refusal then has no
    /// consequence.
    fn report_refusal<'a>(
        &'a self,
        scope: &'a TenantScope,
        credential_id: CredentialId,
        expected_key: CredentialKey,
        material_epoch: u64,
        cancel: CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<CredentialRefusalOutcome, CredentialObserveError>>
                + Send
                + 'a,
        >,
    > {
        let _ = (scope, credential_id, expected_key, material_epoch, cancel);
        Box::pin(std::future::ready(Ok(CredentialRefusalOutcome::Kept)))
    }
}

/// Shared implementation behind every observer: the owner-qualified head
/// checks of slot projection, stopping before any material read.
pub(crate) async fn observe_availability_with(
    store: &dyn crate::CredentialPersistence,
    scope: &TenantScope,
    credential_id: CredentialId,
    expected_key: CredentialKey,
    cancel: CancellationToken,
) -> Result<CredentialAvailabilityObservation, CredentialObserveError> {
    let selector = scope.selector(credential_id);
    let operational_head = cancel
        .run_until_cancelled(read_head(store, &selector, &expected_key))
        .await
        .ok_or(CredentialObserveError::Cancelled)??;
    let head = operational_head.head();
    let status = operational_head.status();
    let admission_epoch = match status {
        CredentialOperationStatus::Open {
            admission_epoch, ..
        } => Some(admission_epoch.get() as u64),
        _ => None,
    };
    let availability = match classify_use(status) {
        CredentialUseAvailability::Admit if head.reauth_required() => {
            CredentialAvailability::Blocked(CredentialBlock::ReauthRequired)
        },
        CredentialUseAvailability::Admit => CredentialAvailability::Available,
        CredentialUseAvailability::RefreshCrossing => CredentialAvailability::RefreshInFlight,
        CredentialUseAvailability::Denied(denial) => {
            CredentialAvailability::Blocked(match denial {
                CredentialUseDenial::ReauthRequired => CredentialBlock::ReauthRequired,
                CredentialUseDenial::OperationInFlight { operation } => {
                    CredentialBlock::OperationInFlight { operation }
                },
                CredentialUseDenial::Reconciliation { operation, .. } => {
                    CredentialBlock::ReconciliationRequired { operation }
                },
            })
        },
    };
    Ok(CredentialAvailabilityObservation {
        material_epoch: head.material_epoch().get() as u64,
        revision: head.version().get() as u64,
        admission_epoch,
        availability,
    })
}

/// The operational head of `selector`, if its contract is `expected_key`.
pub(super) async fn read_head(
    store: &dyn crate::CredentialPersistence,
    selector: &CredentialSelector,
    expected_key: &CredentialKey,
) -> Result<StoredCredentialOperationalHead, CredentialObserveError> {
    let operational_head = store
        .get_operational_head(selector)
        .await
        .map_err(observe_error)?;
    let actual_key = CredentialKey::new(operational_head.head().credential_key())
        .map_err(|_| CredentialObserveError::InvalidState)?;
    if actual_key != *expected_key {
        return Err(CredentialObserveError::WrongCredentialKey);
    }
    Ok(operational_head)
}

pub(super) fn observe_error(error: CredentialPersistenceError) -> CredentialObserveError {
    match error {
        CredentialPersistenceError::NotFound => CredentialObserveError::Absent,
        CredentialPersistenceError::Unavailable | CredentialPersistenceError::OutcomeUnknown => {
            CredentialObserveError::Unavailable
        },
        _ => CredentialObserveError::InvalidState,
    }
}

#[cfg(test)]
#[path = "availability_tests.rs"]
mod tests;
