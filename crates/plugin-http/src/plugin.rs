//! `HttpPlugin`: the plugin's manifest and what it contributes.

use std::sync::Arc;

use nebula_action::{ActionFactory, factory::GenericStatelessFactory};
use nebula_core::plugin_key;
use nebula_metadata::{PluginDependency, PluginManifest};
use nebula_plugin::{Plugin, PluginError};
use nebula_resource::{KindActivator, Resident, ResidentConfig, ResourceFactory, topology};
use nebula_sdk::integration::resource::http::AddressPolicy;
use semver::{Comparator, Op, VersionReq};

use crate::{api::Api, request::SendRequest};

/// The first-party `http` plugin.
///
/// ```rust
/// use nebula_plugin::ResolvedPlugin;
/// use nebula_plugin_http::HttpPlugin;
///
/// let plugin = ResolvedPlugin::from(HttpPlugin::try_new()?)?;
/// assert_eq!(plugin.key().as_str(), "http");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct HttpPlugin {
    manifest: PluginManifest,
    actions: Vec<Arc<dyn ActionFactory>>,
    addresses: AddressPolicy,
}

impl std::fmt::Debug for HttpPlugin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HttpPlugin")
            .field("manifest", &self.manifest)
            .field("addresses", &self.addresses)
            .finish_non_exhaustive()
    }
}

/// `core` as far back as it contributes the credential types [`Api`] takes.
fn core_dependency() -> PluginDependency {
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

impl HttpPlugin {
    /// The plugin, its resources connecting to public addresses only.
    ///
    /// # Errors
    ///
    /// [`PluginError`] when the manifest or an action definition does not admit.
    pub fn try_new() -> Result<Self, PluginError> {
        let manifest = PluginManifest::builder("http", "HTTP")
            .version(semver::Version::new(1, 0, 0))
            .description("Calls any HTTP API")
            .dependency(core_dependency())
            .build()?;
        Ok(Self {
            manifest,
            actions: vec![Arc::new(GenericStatelessFactory::<SendRequest>::new()?)],
            addresses: AddressPolicy::PublicOnly,
        })
    }

    /// Sets where this process lets an [`Api`] connect. A deployment's own
    /// decision: with [`AddressPolicy::Any`] everyone who may create a resource
    /// reaches what the worker reaches.
    #[must_use]
    pub fn connecting_to(mut self, addresses: AddressPolicy) -> Self {
        self.addresses = addresses;
        self
    }
}

impl Plugin for HttpPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn actions(&self) -> Vec<Arc<dyn ActionFactory>> {
        self.actions.clone()
    }

    fn resources(&self) -> Vec<Arc<dyn ResourceFactory>> {
        let addresses = self.addresses;
        let api = KindActivator::<Api, _, _>::new(
            move || Api::connecting_to(addresses),
            topology::fixed(|| Resident::new(ResidentConfig::default())),
        );
        vec![Arc::new(api.with_one_credential())]
    }
}
