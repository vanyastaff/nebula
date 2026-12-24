//! One source for the plugin set admitted by the API and executed by workers.

use std::sync::Arc;

use nebula_core::ArtifactSetDigest;
use nebula_plugin::{FrozenPluginRegistry, PluginRegistry, ResolvedPlugin, RuntimeContractVersion};
use nebula_plugin_ai::AiPlugin;
use nebula_plugin_core::CorePlugin;
use nebula_plugin_http::HttpPlugin;
use nebula_plugin_postgres::PostgresPlugin;
use nebula_plugin_services::ServicePlugin;

use crate::ResourceAddresses;

/// The linked first-party plugins and their matching frozen dispatch registry.
#[derive(Debug)]
pub struct CoreRelease {
    pub(crate) plugins: Vec<Arc<ResolvedPlugin>>,
    pub(crate) registry: Arc<FrozenPluginRegistry>,
}

/// A linked release failed admission before runtime construction.
#[derive(Debug, thiserror::Error)]
pub enum CoreReleaseError {
    /// The manifest of a linked plugin is invalid.
    #[error("linked plugin manifest is invalid")]
    Manifest(#[from] nebula_plugin::ManifestError),
    /// Plugin resolution or registration rejected a linked plugin.
    #[error("linked plugin registration failed")]
    Plugin(#[from] nebula_plugin::PluginError),
    /// The registered set cannot form an exact execution flavor.
    #[error("worker registry could not be frozen")]
    Freeze(#[from] nebula_plugin::RegistryFreezeError),
}

impl CoreRelease {
    /// Admit the statically linked plugins for a deployment artifact.
    ///
    /// The caller supplies artifact identity from its trusted release manifest;
    /// this function does not authenticate the binary or read environment state.
    ///
    /// # Errors
    /// Returns the failed manifest, registration or registry admission stage.
    pub fn new(artifact: ArtifactSetDigest) -> Result<Self, CoreReleaseError> {
        Self::connecting_to(artifact, ResourceAddresses::default())
    }

    /// The release of a process that runs actions, its resources connecting only
    /// where `addresses` allows. The policy is this process's own and not a part
    /// of the release's identity.
    ///
    /// # Errors
    /// As [`new`](Self::new).
    #[tracing::instrument(skip_all)]
    pub(crate) fn connecting_to(
        artifact: ArtifactSetDigest,
        addresses: ResourceAddresses,
    ) -> Result<Self, CoreReleaseError> {
        let mut plugins = vec![Arc::new(ResolvedPlugin::from(CorePlugin::try_new()?)?)];
        for service in ServicePlugin::all()? {
            plugins.push(Arc::new(ResolvedPlugin::from(service)?));
        }
        plugins.push(Arc::new(ResolvedPlugin::from(
            HttpPlugin::try_new()?.connecting_to(addresses.http),
        )?));
        plugins.push(Arc::new(ResolvedPlugin::from(
            PostgresPlugin::try_new()?.connecting_to(addresses.postgres),
        )?));
        plugins.push(Arc::new(ResolvedPlugin::from(
            AiPlugin::try_new()?.connecting_to(addresses.http),
        )?));
        let mut registry = PluginRegistry::new();
        for plugin in &plugins {
            registry.register(Arc::clone(plugin))?;
        }
        let registry = Arc::new(registry.freeze(artifact, RuntimeContractVersion::current())?);
        Ok(Self { plugins, registry })
    }

    /// Consume the release as the API's immutable validation/dispatch catalog.
    #[must_use]
    pub fn into_registry(self) -> Arc<FrozenPluginRegistry> {
        self.registry
    }
}
