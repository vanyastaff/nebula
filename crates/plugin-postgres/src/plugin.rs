//! `PostgresPlugin`: the plugin's manifest and what it contributes.

use std::sync::Arc;

use nebula_action::{ActionFactory, factory::GenericStatelessFactory};
use nebula_core::plugin_key;
use nebula_metadata::{PluginDependency, PluginManifest};
use nebula_plugin::{Plugin, PluginError};
use nebula_resource::{AddressPolicy, KindActivator, ResourceFactory};
use semver::{Comparator, Op, VersionReq};

use crate::{
    actions::{Execute, Query},
    database::Database,
};

/// The first-party `postgres` plugin.
///
/// ```rust
/// use nebula_plugin::ResolvedPlugin;
/// use nebula_plugin_postgres::PostgresPlugin;
///
/// let plugin = ResolvedPlugin::from(PostgresPlugin::try_new()?)?;
/// assert_eq!(plugin.key().as_str(), "postgres");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct PostgresPlugin {
    manifest: PluginManifest,
    actions: Vec<Arc<dyn ActionFactory>>,
    addresses: AddressPolicy,
}

impl std::fmt::Debug for PostgresPlugin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PostgresPlugin")
            .field("manifest", &self.manifest)
            .field("addresses", &self.addresses)
            .finish_non_exhaustive()
    }
}

/// The plugin that contributes `basic_auth`, as far back as it does.
fn core_plugin() -> PluginDependency {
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

impl PostgresPlugin {
    /// The plugin, its resources connecting to public addresses only.
    ///
    /// # Errors
    ///
    /// [`PluginError`] when the manifest or an action definition does not admit.
    pub fn try_new() -> Result<Self, PluginError> {
        let manifest = PluginManifest::builder("postgres", "PostgreSQL")
            .dependency(core_plugin())
            .version(semver::Version::new(1, 0, 0))
            .description("Reads and changes data in a PostgreSQL database")
            .build()?;
        Ok(Self {
            manifest,
            actions: vec![
                Arc::new(GenericStatelessFactory::<Query>::new()?),
                Arc::new(GenericStatelessFactory::<Execute>::new()?),
            ],
            addresses: AddressPolicy::PublicOnly,
        })
    }

    /// Sets where this process lets a [`Database`] connect. A deployment's own
    /// decision: with [`AddressPolicy::Any`] everyone who may create a resource
    /// reaches the database servers the worker reaches.
    #[must_use]
    pub fn connecting_to(mut self, addresses: AddressPolicy) -> Self {
        self.addresses = addresses;
        self
    }
}

impl Plugin for PostgresPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn actions(&self) -> Vec<Arc<dyn ActionFactory>> {
        self.actions.clone()
    }

    fn resources(&self) -> Vec<Arc<dyn ResourceFactory>> {
        let addresses = self.addresses;
        vec![Arc::new(KindActivator::configurable(move || {
            Database::connecting_to(addresses)
        }))]
    }
}
