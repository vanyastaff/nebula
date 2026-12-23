//! Read/project-only credential runtime for execution workers.

use std::{fmt, future::Future, pin::Pin, sync::Arc};

use tokio_util::sync::CancellationToken;

use crate::{
    Capabilities, CredentialId, CredentialKey, CredentialPersistence, CredentialRegistry,
    StateSource,
};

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

/// Construction failure for [`CredentialProjectionRuntime`].
///
/// Variants intentionally carry no registry keys, provider names, or backend
/// diagnostics. A trace emitted before the return names the credential key an
/// operator needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CredentialProjectionRuntimeBuildError {
    /// Dynamic credentials need lease lifecycle authority that projection-only workers do not own.
    #[error("dynamic credentials are not supported by the projection runtime")]
    DynamicUnsupported,
}

/// Read/project-only credential runtime for execution composition roots.
///
/// This runtime owns no refresh coordinator, lease lifecycle, reclaim sweep,
/// pending acquisition store, observer, or management command authority. Its
/// persistence input must already be the secure layered
/// `Audit(Encryption(raw))` store assembled by the composition root.
pub struct CredentialProjectionRuntime {
    store: Arc<dyn CredentialPersistence>,
    registry: Arc<CredentialRegistry>,
    source: StateSource,
}

impl CredentialProjectionRuntime {
    /// Construct a projection runtime from pre-secured collaborators.
    ///
    /// # Errors
    ///
    /// [`CredentialProjectionRuntimeBuildError::DynamicUnsupported`] when a
    /// registered type is leased per execution: this runtime deliberately has
    /// no lease lifecycle.
    pub fn from_secure_parts(
        store: Arc<dyn CredentialPersistence>,
        registry: Arc<CredentialRegistry>,
        source: StateSource,
    ) -> Result<Self, CredentialProjectionRuntimeBuildError> {
        refuse_leased_types(&registry)?;
        Ok(Self {
            store,
            registry,
            source,
        })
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
            &self.source,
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
            &self.source,
            scope,
            credential_id,
            expected_key,
            cancel,
        ))
    }
}

fn refuse_leased_types(
    registry: &CredentialRegistry,
) -> Result<(), CredentialProjectionRuntimeBuildError> {
    let Some((key, _)) = registry.iter_compatible(Capabilities::DYNAMIC).next() else {
        return Ok(());
    };
    tracing::error!(
        credential.key = key,
        "credential projection runtime rejected dynamic credential"
    );
    Err(CredentialProjectionRuntimeBuildError::DynamicUnsupported)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AnyCredential, BearerTokenCredential, BearerTokenProperties, CredentialContext,
        CredentialError, OAuth2Credential, SecretToken, resolve::StaticResolveResult,
    };

    struct LeasedCredential;

    #[nebula_credential::credential(key = "projection_leased_fixture", name = "Leased")]
    impl LeasedCredential {
        type Config = BearerTokenProperties;
        type Scheme = SecretToken;
        type State = SecretToken;

        fn project(state: &SecretToken) -> SecretToken {
            state.clone()
        }

        async fn resolve(
            properties: &BearerTokenProperties,
            _ctx: &CredentialContext,
        ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
            Ok(StaticResolveResult::Complete(SecretToken::new(
                properties.token.clone(),
            )))
        }

        async fn release(
            _state: &SecretToken,
            _ctx: &CredentialContext,
        ) -> Result<(), CredentialError> {
            Ok(())
        }
    }

    fn registry_of(credentials: &[&dyn AnyCredential]) -> CredentialRegistry {
        let mut registry = CredentialRegistry::new();
        for credential in credentials {
            registry
                .register(*credential)
                .expect("the fixture is admitted");
        }
        registry
    }

    #[test]
    fn a_leased_type_is_refused_whatever_else_is_registered() {
        assert_eq!(
            refuse_leased_types(&registry_of(&[&BearerTokenCredential, &OAuth2Credential])),
            Ok(())
        );
        assert_eq!(
            refuse_leased_types(&registry_of(&[&BearerTokenCredential, &LeasedCredential])),
            Err(CredentialProjectionRuntimeBuildError::DynamicUnsupported)
        );
    }

    #[test]
    fn the_build_error_names_no_type() {
        let error = CredentialProjectionRuntimeBuildError::DynamicUnsupported;
        let rendered = format!("{error:?} {error}");
        assert_eq!(
            rendered,
            "DynamicUnsupported dynamic credentials are not supported by the projection runtime"
        );
    }
}
