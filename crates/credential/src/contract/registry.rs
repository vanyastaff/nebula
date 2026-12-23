//! `CredentialRegistry`: every credential type this process knows, by key.
//!
//! An entry is the admitted catalog definition of a type together with the
//! operations it can run, so a type that is listed can also run. There is no
//! second table to keep in step.
//!
//! # A duplicate key is fatal
//!
//! Were the second registration of a key to replace the first, a stale or
//! malicious plugin with a colliding key (say `slack.oauth2`) would take over
//! every credential stored under it: its acquisition, its refresh and its
//! state. The first registration therefore stays, and the second is an error in
//! debug and release builds alike. The operator resolves it by removing a
//! plugin, pinning its version or renaming the key.
//!
//! # Append-only
//!
//! The registry changes only while the process starts. Reads need no lock, and
//! a new credential type is picked up by a restart.

use std::sync::Arc;

use ahash::AHashMap;
use nebula_core::CredentialKey;
use nebula_core::auth::{AuthPattern, RefreshStrategyKind};

use super::{any::AnyCredential, capabilities::Capabilities};
use crate::service::ops::ErasedOperations;

/// Errors raised by [`CredentialRegistry::register`].
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum RegisterError {
    /// The type could not produce a valid catalog definition.
    #[error("credential catalog admission failed")]
    Metadata(#[from] crate::CredentialAdmissionError),
    /// A refreshable credential's retry floor cannot be represented by the
    /// durable retry gate. The credential is rejected at startup rather than
    /// silently shortening its declared minimum.
    #[error("credential '{key}' declares an invalid minimum refresh retry backoff")]
    InvalidRefreshRetryBackoff {
        /// The credential whose refresh policy was rejected.
        key: CredentialKey,
        /// The structural reason the durable delay rejected the policy.
        #[source]
        source: crate::RetryDelayError,
    },
    /// Two types share one key. The first registration stays.
    #[error(
        "duplicate credential key '{key}': another credential type is already registered \
         under it; remove one of the two plugins, pin its version or rename the key"
    )]
    DuplicateKey {
        /// The key whose second registration was rejected.
        key: CredentialKey,
    },
    /// The credential declares a capability its scheme family cannot honour.
    ///
    /// It implements [`Refreshable`](crate::Refreshable), but its
    /// [`AuthScheme::Family`](crate::AuthScheme::Family) names no way to renew
    /// material: the [`refresh_classes`](crate::SchemeFamily::refresh_classes)
    /// of an opaque secret token, for example, hold `Static` only. Either the
    /// credential should not be refreshable, or the family is declared wrong.
    /// `Lease` is governed by [`Dynamic`](crate::Dynamic) and never a family
    /// class, so leased credentials are not the subject of this check.
    #[error(
        "unsound credential family for key '{key}': credential is Refreshable but \
         scheme family ({family_pattern:?}) declares no active refresh class \
         (refresh_classes = {family_classes:?}) — fix the family's refresh_classes \
         or drop the Refreshable impl"
    )]
    UnsoundFamily {
        /// The credential whose registration was rejected.
        key: CredentialKey,
        /// The offending family's cosmetic pattern, for operator identification.
        family_pattern: AuthPattern,
        /// The refresh classes the family declares.
        family_classes: &'static [RefreshStrategyKind],
    },
}

/// Credential types by key. See the [module documentation](self).
///
/// Lookup is zero-allocation via `Borrow<str>` on the `Arc<str>` key.
pub struct CredentialRegistry {
    entries: AHashMap<Arc<str>, RegisteredCredential>,
}

/// One admitted credential type.
pub(crate) struct RegisteredCredential {
    pub(crate) definition: crate::CredentialDefinition,
    pub(crate) operations: ErasedOperations,
}

impl CredentialRegistry {
    /// Construct an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: AHashMap::new(),
        }
    }

    /// Admit a credential type: its definition and the operations it declares.
    ///
    /// A refused type leaves the registry as it was; the type already
    /// registered under a duplicate key stays in force.
    ///
    /// # Errors
    ///
    /// - [`RegisterError::DuplicateKey`] when the key is taken.
    /// - [`RegisterError::InvalidRefreshRetryBackoff`] when the refresh policy
    ///   cannot be represented by the durable retry gate.
    /// - [`RegisterError::UnsoundFamily`] when the type is refreshable and its
    ///   scheme family is not.
    /// - [`RegisterError::Metadata`] when the definition is not valid.
    #[tracing::instrument(
        name = "credential.catalog.register",
        skip_all,
        fields(credential.key = %credential.key()),
        err
    )]
    pub fn register(&mut self, credential: &dyn AnyCredential) -> Result<(), RegisterError> {
        let key = credential.key();
        if self.entries.contains_key(key.as_str()) {
            return Err(RegisterError::DuplicateKey { key });
        }

        let operations = credential.erased_operations();
        if let Some(refresh) = &operations.refresh {
            let floor = refresh.policy.min_retry_backoff;
            if !floor.is_zero()
                && let Err(source) = crate::RetryDelay::new(floor)
            {
                return Err(RegisterError::InvalidRefreshRetryBackoff { key, source });
            }
            // Fail at boot, not at the first refresh.
            if !refresh.family_can_refresh {
                return Err(RegisterError::UnsoundFamily {
                    key,
                    family_pattern: refresh.family_pattern,
                    family_classes: refresh.family_classes,
                });
            }
        }

        let definition = credential.definition()?;
        tracing::info!(
            capabilities = ?operations.capabilities(),
            "credential registered"
        );
        self.entries.insert(
            key.as_str().into(),
            RegisteredCredential {
                definition,
                operations,
            },
        );
        Ok(())
    }

    /// The type registered under `key`.
    pub(crate) fn get(&self, key: &str) -> Option<&RegisteredCredential> {
        self.entries.get(key)
    }

    /// The definition captured only after successful catalog admission.
    #[must_use]
    pub fn definition(&self, key: &str) -> Option<&crate::CredentialDefinition> {
        self.entries.get(key).map(|entry| &entry.definition)
    }

    /// Iterate every admitted definition with the capabilities of its type.
    pub fn catalog(&self) -> impl Iterator<Item = (&crate::CredentialDefinition, Capabilities)> {
        self.entries
            .values()
            .map(|entry| (&entry.definition, entry.operations.capabilities()))
    }

    /// Largest look-ahead required by any registered refreshable type.
    #[must_use]
    pub(crate) fn maximum_refresh_horizon(&self) -> std::time::Duration {
        self.entries
            .values()
            .filter_map(|entry| entry.operations.refresh)
            .filter_map(|refresh| {
                refresh
                    .policy
                    .early_refresh
                    .checked_add(refresh.policy.jitter)
            })
            .max()
            .unwrap_or_default()
    }

    /// What the credential at `key` can do: the operations its type declares,
    /// not a self-attested metadata field.
    #[must_use]
    pub fn capabilities_of(&self, key: &str) -> Option<Capabilities> {
        self.entries
            .get(key)
            .map(|entry| entry.operations.capabilities())
    }

    /// Iterate the registered types that have every capability in `required`.
    ///
    /// Pass [`Capabilities::empty()`] for all of them. The order is not
    /// specified: a caller that shows a list sorts it by key.
    pub fn iter_compatible(
        &self,
        required: Capabilities,
    ) -> impl Iterator<Item = (&str, Capabilities)> + '_ {
        self.entries.iter().filter_map(move |(key, entry)| {
            let capabilities = entry.operations.capabilities();
            capabilities
                .contains(required)
                .then_some((key.as_ref(), capabilities))
        })
    }

    /// Number of registered credentials.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no credentials are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns `true` when a credential is registered under `key`.
    #[must_use]
    pub fn contains(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }

    /// Iterate registered credential keys.
    pub fn iter_keys(&self) -> impl Iterator<Item = &str> + '_ {
        self.entries.keys().map(AsRef::as_ref)
    }
}

impl std::fmt::Debug for CredentialRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialRegistry")
            .field("registered_keys", &self.entries.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl Default for CredentialRegistry {
    fn default() -> Self {
        Self::new()
    }
}
