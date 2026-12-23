//! Read/project-only credential runtime for execution workers.

use std::{fmt, future::Future, pin::Pin, sync::Arc};

use tokio_util::sync::CancellationToken;

use crate::{Capabilities, CredentialId, CredentialKey, CredentialPersistence, CredentialRegistry};

use crate::TenantScope;
pub(crate) mod availability;
pub(crate) mod slot;

pub(crate) use availability::observe_availability_with;
pub use availability::{
    CredentialAvailability, CredentialAvailabilityObservation, CredentialAvailabilityObserver,
    CredentialBlock, CredentialObserveError,
};
pub use slot::{
    CredentialGuardMetadata, CredentialSlotResolveError, CredentialSlotResolver,
    ErasedCredentialGuard, ErasedCredentialGuardTypeError,
};
use slot::{SlotResolutionRequest, resolve_slot_with};

/// Read/project-only credential runtime for execution composition roots.
///
/// This runtime owns no refresh coordinator, reclaim sweep, pending acquisition store, observer, or management command authority. Its
/// persistence input must already be the secure layered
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
}
