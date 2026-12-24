//! The credential runtime of execution workers: it reads and projects
//! credentials, and tells the store when a service refused one.

use std::{fmt, future::Future, pin::Pin, sync::Arc};

use tokio_util::sync::CancellationToken;

use crate::{Capabilities, CredentialId, CredentialKey, CredentialPersistence, CredentialRegistry};

use crate::TenantScope;
pub(crate) mod availability;
pub(crate) mod refusal;
pub(crate) mod slot;

pub(crate) use availability::observe_availability_with;
pub use availability::{
    CredentialAvailability, CredentialAvailabilityObservation, CredentialAvailabilityObserver,
    CredentialBlock, CredentialObserveError,
};
pub use refusal::CredentialRefusalOutcome;
use refusal::RefusedMaterial;
pub(crate) use refusal::report_refusal_with;
pub use slot::{
    CredentialGuardMetadata, CredentialSlotResolveError, CredentialSlotResolver,
    ErasedCredentialGuard, ErasedCredentialGuardTypeError,
};
use slot::{SlotResolutionRequest, resolve_slot_with};

/// The credential runtime of execution composition roots.
///
/// It reads and projects credentials. Its one write is the report of a
/// [refused credential](CredentialAvailabilityObserver::report_refusal), which
/// brings the expiry of the stored material forward and changes nothing else:
/// the management runtime refreshes it. It owns no refresh coordinator, reclaim
/// sweep, pending acquisition store, observer, or management command authority.
/// Its persistence input must already be the secure layered
/// `Audit(Encryption(raw))` store assembled by the composition root.
pub struct CredentialProjectionRuntime {
    store: Arc<dyn CredentialPersistence>,
    registry: Arc<CredentialRegistry>,
}

impl CredentialProjectionRuntime {
    /// Construct a projection runtime from pre-secured collaborators.
    #[must_use]
    pub fn from_secure_parts(
        store: Arc<dyn CredentialPersistence>,
        registry: Arc<CredentialRegistry>,
    ) -> Self {
        Self { store, registry }
    }
}

impl fmt::Debug for CredentialProjectionRuntime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CredentialProjectionRuntime([redacted])")
    }
}

impl CredentialSlotResolver for CredentialProjectionRuntime {
    fn resolve_slot<'a>(
        &'a self,
        scope: &'a TenantScope,
        credential_id: CredentialId,
        expected_key: CredentialKey,
        required_capabilities: Capabilities,
        cancel: CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<ErasedCredentialGuard, CredentialSlotResolveError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(resolve_slot_with(
            self.store.as_ref(),
            self.registry.as_ref(),
            SlotResolutionRequest {
                scope,
                credential_id,
                expected_key,
                required_capabilities,
                cancel,
            },
        ))
    }

    fn as_availability_observer(&self) -> Option<&dyn CredentialAvailabilityObserver> {
        Some(self)
    }

    fn into_availability_observer(
        self: Arc<Self>,
    ) -> Option<Arc<dyn CredentialAvailabilityObserver>> {
        Some(self)
    }
}

impl CredentialAvailabilityObserver for CredentialProjectionRuntime {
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
    > {
        Box::pin(observe_availability_with(
            self.store.as_ref(),
            scope,
            credential_id,
            expected_key,
            cancel,
        ))
    }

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
        Box::pin(report_refusal_with(
            self.store.as_ref(),
            self.registry.as_ref(),
            RefusedMaterial {
                scope,
                credential_id,
                expected_key,
                material_epoch,
            },
            cancel,
        ))
    }
}
