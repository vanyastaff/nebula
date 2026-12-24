//! The credential slots of one node.
//!
//! An action asks for the credential of a slot it declared; it never names a
//! credential. Which credential a slot holds was decided when the execution was
//! admitted and is written in the execution's durable binding manifest.
//! [`EngineCredentialAccessor`] reads that manifest and nothing else, so a slot
//! the manifest does not bind for this node is refused, whatever the action
//! asks for: a node without a manifest gets no credential at all.

use std::{any::Any, collections::HashMap, fmt, future::Future, pin::Pin, sync::Arc};

use nebula_core::{CoreError, CredentialId, CredentialKey, accessor::CredentialAccessor};
use nebula_credential::{
    Capabilities, CredentialSlotResolveError, CredentialSlotResolver, TenantScope,
};
use nebula_execution::{
    CredentialBindingContractV2, CredentialCapability, ExecutionBindingManifestV2,
    ExecutionBindingSiteV2, ExecutionBindingTargetV2,
};
use nebula_resource::CredentialUnavailableReason;
use tokio_util::sync::CancellationToken;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Reads the credentials bound to the slots of one node.
///
/// Every read goes to the credential store again, so an action retried after a
/// refresh or a new login gets the new material.
pub struct EngineCredentialAccessor {
    bindings: HashMap<String, (CredentialId, CredentialBindingContractV2)>,
    source: Option<(Arc<dyn CredentialSlotResolver>, TenantScope)>,
    cancel: CancellationToken,
    action: String,
}

impl EngineCredentialAccessor {
    /// An accessor for the slots `manifest` binds at `site`, reading them for
    /// the tenant in `source`. `action` names the action in a refusal.
    pub(crate) fn new(
        manifest: Option<&ExecutionBindingManifestV2>,
        site: &ExecutionBindingSiteV2,
        source: Option<(Arc<dyn CredentialSlotResolver>, TenantScope)>,
        cancel: CancellationToken,
        action: String,
    ) -> Self {
        let bindings = manifest
            .into_iter()
            .flat_map(ExecutionBindingManifestV2::entries)
            .filter(|entry| entry.site() == site)
            .filter_map(|entry| match entry.target() {
                ExecutionBindingTargetV2::Credential {
                    credential_id,
                    contract,
                } => Some((
                    entry.slot_key().to_owned(),
                    (*credential_id, contract.clone()),
                )),
                _ => None,
            })
            .collect();
        Self {
            bindings,
            source,
            cancel,
            action,
        }
    }

    /// Resolves `slot`, or `None` when the manifest does not bind it.
    async fn read(&self, slot: &str) -> Option<Result<Box<dyn Any + Send + Sync>, CoreError>> {
        let (credential_id, contract) = self.bindings.get(slot)?;
        let Some((resolver, scope)) = &self.source else {
            return Some(Err(CoreError::credential_unusable(
                contract.key().clone(),
                "this engine has no credential store",
            )));
        };
        let resolved = resolver
            .resolve_slot(
                scope,
                *credential_id,
                contract.key().clone(),
                required_capabilities(contract),
                self.cancel.clone(),
            )
            .await;
        Some(match resolved {
            // Nothing says where an action sends what a slot of its own gives
            // it, so a credential that has a list of hosts stays here.
            Ok(guard) if guard.metadata().allowed_hosts().is_some() => {
                tracing::debug!(
                    credential.key = contract.key().as_str(),
                    slot,
                    "credential with a list of hosts not given to an action"
                );
                Err(CoreError::credential_unusable(
                    contract.key().clone(),
                    "the credential may only be sent to the hosts on its list, and an action does \
                     not say where it sends it; use it through a resource",
                ))
            },
            Ok(guard) => Ok(Box::new(guard)),
            Err(error) => {
                tracing::debug!(
                    credential.key = contract.key().as_str(),
                    slot,
                    %error,
                    "credential slot could not be read"
                );
                Err(slot_error(contract.key().clone(), error))
            },
        })
    }
}

impl fmt::Debug for EngineCredentialAccessor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EngineCredentialAccessor")
            .field("slots", &self.bindings.keys())
            .field("action", &self.action)
            .finish_non_exhaustive()
    }
}

impl CredentialAccessor for EngineCredentialAccessor {
    /// Whether the slot is bound. Says nothing about whether the credential
    /// can be used now.
    fn has(&self, slot: &CredentialKey) -> bool {
        self.bindings.contains_key(slot.as_str())
    }

    /// # Errors
    ///
    /// - [`CoreError::CredentialAccessDenied`] when the slot is not bound.
    /// - [`CoreError::CredentialNotFound`] when the bound credential is gone.
    /// - [`CoreError::CredentialUnavailable`] when it exists and cannot be used.
    fn resolve_any(
        &self,
        slot: &CredentialKey,
    ) -> BoxFuture<'_, Result<Box<dyn Any + Send + Sync>, CoreError>> {
        let slot = slot.as_str().to_owned();
        Box::pin(async move {
            self.read(&slot).await.unwrap_or_else(|| {
                Err(CoreError::CredentialAccessDenied {
                    capability: format!("credential:{slot}"),
                    action_id: self.action.clone(),
                })
            })
        })
    }

    /// `None` only when the slot is not bound; a bound credential that cannot
    /// be used is an error, as in [`resolve_any`](Self::resolve_any).
    fn try_resolve_any(
        &self,
        slot: &CredentialKey,
    ) -> BoxFuture<'_, Result<Option<Box<dyn Any + Send + Sync>>, CoreError>> {
        let slot = slot.as_str().to_owned();
        Box::pin(async move { self.read(&slot).await.transpose() })
    }
}

fn required_capabilities(contract: &CredentialBindingContractV2) -> Capabilities {
    contract
        .required_capabilities()
        .iter()
        .fold(Capabilities::empty(), |set, capability| {
            set | match capability {
                CredentialCapability::Interactive => Capabilities::INTERACTIVE,
                CredentialCapability::Refreshable => Capabilities::REFRESHABLE,
                CredentialCapability::Revocable => Capabilities::REVOCABLE,
                CredentialCapability::Testable => Capabilities::TESTABLE,
            }
        })
}

/// What a failed read means to the node.
///
/// The text ends up in the node's record, so every text here is static. The
/// waits are those a resource with the same credential would ask for.
fn slot_error(key: CredentialKey, error: CredentialSlotResolveError) -> CoreError {
    use CredentialSlotResolveError as E;
    let (detail, retry_after) = match error {
        E::NotFound => return CoreError::credential_not_found(key),
        E::RefreshInFlight { retry_after } => {
            ("the credential is being refreshed", Some(retry_after))
        },
        E::ReauthRequired => (
            "the account owner has to log in again",
            Some(CredentialUnavailableReason::ReauthRequired.retry_after()),
        ),
        E::OperationBlocked { .. } => (
            "an operation on the credential has not finished",
            Some(CredentialUnavailableReason::OperationBlocked.retry_after()),
        ),
        E::Unavailable => (
            "the credential store is unavailable",
            Some(CredentialUnavailableReason::CheckUnavailable.retry_after()),
        ),
        E::Cancelled => ("the read was cancelled", None),
        E::Revoked => return CoreError::credential_unusable(key, "the credential is revoked"),
        E::WrongCredentialKey => {
            return CoreError::credential_unusable(key, "the credential is of another type");
        },
        E::MissingCapabilities => {
            return CoreError::credential_unusable(
                key,
                "the credential type lacks an operation this slot needs",
            );
        },
        _ => {
            return CoreError::credential_unusable(key, "the stored credential cannot be read");
        },
    };
    CoreError::credential_retry_later(key, detail, retry_after)
}
