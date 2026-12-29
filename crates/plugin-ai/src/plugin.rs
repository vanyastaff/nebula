//! `AiPlugin`: the plugin's manifest and what it contributes.

use std::{fmt, sync::Arc};

use nebula_action::{ActionFactory, factory::GenericStatelessFactory};
use nebula_core::plugin_key;
use nebula_metadata::{PluginDependency, PluginManifest};
use nebula_plugin::{Plugin, PluginError};
use nebula_resource::{KindActivator, Resident, ResidentConfig, ResourceFactory, topology};
use nebula_sdk::integration::resource::http::AddressPolicy;
use semver::{Comparator, Op, Version, VersionReq};

use crate::{ask::AskModel, model::Model};

/// The first-party `ai` plugin.
///
/// ```rust
/// use nebula_plugin::ResolvedPlugin;
/// use nebula_plugin_ai::AiPlugin;
///
/// let plugin = ResolvedPlugin::from(AiPlugin::try_new()?)?;
/// assert_eq!(plugin.key().as_str(), "ai");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct AiPlugin {
    manifest: PluginManifest,
    actions: Vec<Arc<dyn ActionFactory>>,
    addresses: AddressPolicy,
}

impl fmt::Debug for AiPlugin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AiPlugin")
            .field("manifest", &self.manifest)
            .field("addresses", &self.addresses)
            .finish_non_exhaustive()
    }
}

/// The plugin with the credential types [`Model`] takes, as far back as it has
/// them.
fn credential_plugin() -> PluginDependency {
    let since = Comparator {
        op: Op::Caret,
        major: 2,
        minor: Some(1),
        patch: None,
        pre: semver::Prerelease::EMPTY,
    };
    PluginDependency::new(
        plugin_key!("core"),
        VersionReq {
            comparators: vec![since],
        },
    )
}

impl AiPlugin {
    /// The plugin, its resources connecting to public addresses only.
    ///
    /// # Errors
    ///
    /// [`PluginError`] when the manifest or an action definition does not admit.
    pub fn try_new() -> Result<Self, PluginError> {
        let manifest = PluginManifest::builder("ai", "AI")
            .dependency(credential_plugin())
            .version(Version::new(1, 0, 0))
            .description("Has a language model fill in fields")
            .build()?;
        Ok(Self {
            manifest,
            actions: vec![Arc::new(GenericStatelessFactory::<AskModel>::new()?)],
            addresses: AddressPolicy::PublicOnly,
        })
    }

    /// Sets where this process lets a [`Model`] connect. A deployment's own
    /// decision: with [`AddressPolicy::Any`] everyone who may create a resource
    /// reaches what the worker reaches, a model on its own machine included.
    #[must_use]
    pub fn connecting_to(mut self, addresses: AddressPolicy) -> Self {
        self.addresses = addresses;
        self
    }
}

impl Plugin for AiPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn actions(&self) -> Vec<Arc<dyn ActionFactory>> {
        self.actions.clone()
    }

    fn resources(&self) -> Vec<Arc<dyn ResourceFactory>> {
        let addresses = self.addresses;
        let model = KindActivator::<Model, _, _>::new(
            move || Model::connecting_to(addresses),
            topology::fixed(|| Resident::new(ResidentConfig::default())),
        );
        vec![Arc::new(model.with_one_credential())]
    }
}
