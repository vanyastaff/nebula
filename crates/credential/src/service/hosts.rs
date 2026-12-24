//! The hosts a stored credential may be sent to: how the list is read and
//! changed.
//!
//! The list lies beside the state in the encrypted payload, see
//! [`state_envelope`](crate::state_envelope). Every other write of that payload
//! copies the list of the row it replaces.

use nebula_core::CredentialKey;

use super::error::CredentialServiceError;
use super::facade::CredentialService;
use super::ops::StoredState;
use crate::state_envelope::Extras;
use crate::{
    AllowedHosts, CredentialMaterial, CredentialMaterialTransition, CredentialReplacement,
    StoredLiveCredential, TenantScope,
};

/// The hosts a credential may be sent to, as one version of it says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialHosts {
    /// The list, or `None` if the credential may be sent to any host.
    pub hosts: Option<AllowedHosts>,
    /// The version of the credential.
    pub version: u64,
}

/// What a change of the list may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostsChange {
    /// Take hosts away. A host the credential may not be sent to now is refused.
    Narrow,
    /// Anything, also lift the limit.
    Any,
}

/// Whether a credential with `next` could be sent somewhere it cannot with `now`.
fn widens(now: Option<&AllowedHosts>, next: Option<&AllowedHosts>) -> bool {
    match (now, next) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some(now), Some(next)) => !now.covers(next),
    }
}

impl CredentialService {
    /// What a loaded row says beside the state. A row whose list of hosts cannot
    /// be read is refused, so that no write drops it.
    pub(crate) fn stored_extras(
        stored: &StoredLiveCredential,
    ) -> Result<Extras, CredentialServiceError> {
        Extras::read(stored.data()).map_err(CredentialServiceError::StateEnvelopeRefused)
    }

    /// The hosts the credential may be sent to.
    pub(crate) async fn hosts(
        &self,
        scope: &TenantScope,
        id: &str,
    ) -> Result<CredentialHosts, CredentialServiceError> {
        let stored = self.load_owned(scope, id).await?;
        Ok(CredentialHosts {
            hosts: Self::stored_extras(&stored)?.hosts,
            version: stored.version().get() as u64,
        })
    }

    /// Change the hosts the credential may be sent to.
    ///
    /// The state stays as it is, with its expiry, its retry gate and a new login
    /// it may be waiting for. The material epoch moves, so every process that
    /// holds the credential has to read it again, and with it the new list.
    ///
    /// # Errors
    ///
    /// - [`CredentialServiceError::HostsWidened`] if `change` is
    ///   [`HostsChange::Narrow`] and `hosts` allows more than the stored list.
    /// - [`CredentialServiceError::VersionConflict`] if the credential is not at
    ///   `expected_version`, or changed meanwhile.
    /// - [`CredentialServiceError::OperationBlocked`] while a refresh or a revoke
    ///   is under way or waits to be reconciled.
    pub(crate) async fn set_hosts(
        &self,
        scope: &TenantScope,
        id: &str,
        hosts: Option<AllowedHosts>,
        change: HostsChange,
        expected_version: Option<u64>,
    ) -> Result<CredentialHosts, CredentialServiceError> {
        let existing = self.load_owned(scope, id).await?;
        let selector = scope.selector(existing.credential_id());
        self.ensure_operation_open(&selector).await?;
        let expected = Self::fence_version(id, &existing, expected_version)?;

        let Extras {
            hosts: now,
            properties,
        } = Self::stored_extras(&existing)?;
        if change == HostsChange::Narrow && widens(now.as_ref(), hosts.as_ref()) {
            return Err(CredentialServiceError::HostsWidened);
        }
        if now == hosts {
            return Ok(CredentialHosts {
                hosts,
                version: expected.get() as u64,
            });
        }

        let extras = Extras { hosts, properties };
        let registered = self.registered(existing.credential_key())?;
        let state = (registered.operations.rewrap)(StoredState::from(&existing))?;
        let replacement = CredentialReplacement::new(
            expected,
            existing.name().map(str::to_owned),
            existing.reauth_required(),
            existing.metadata().clone(),
            CredentialMaterialTransition::Rewrite {
                material: CredentialMaterial::new(
                    state.payload(&extras).into(),
                    existing.state_kind().to_owned(),
                    existing.state_version(),
                    existing.expires_at(),
                ),
            },
        );
        let commit = self
            .store
            .replace(&selector, replacement)
            .await
            .map_err(|error| Self::map_store_err_for(id, error))?;

        let hosts = extras.hosts;
        let key: &CredentialKey = registered.definition.base().key();
        self.observer
            .on_material_replaced(scope, &existing.credential_id(), key);
        tracing::info!(
            credential.id = %id,
            credential.hosts = hosts.as_ref().map(|hosts| hosts.iter().len()),
            widened = widens(now.as_ref(), hosts.as_ref()),
            "changed the hosts the credential may be sent to"
        );
        Ok(CredentialHosts {
            hosts,
            version: commit.version().get() as u64,
        })
    }
}
