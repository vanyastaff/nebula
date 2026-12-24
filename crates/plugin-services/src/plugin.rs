//! `ServicePlugin`: one service as a plugin.

use std::sync::Arc;

use nebula_credential::AnyCredential;
use nebula_metadata::PluginManifest;
use nebula_plugin::{Plugin, PluginError};

use crate::{
    GitHubOAuth2Credential, GoogleOAuth2Credential, MicrosoftOAuth2Credential,
    SlackOAuth2Credential,
};

/// One service: its manifest and its credential type.
///
/// ```rust
/// use nebula_plugin::ResolvedPlugin;
/// use nebula_plugin_services::ServicePlugin;
///
/// let plugin = ResolvedPlugin::from(ServicePlugin::github()?)?;
/// assert_eq!(plugin.key().as_str(), "github");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct ServicePlugin {
    manifest: PluginManifest,
    credential: Arc<dyn AnyCredential>,
}

impl std::fmt::Debug for ServicePlugin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServicePlugin")
            .field("manifest", &self.manifest)
            .field("credential", &self.credential.key())
            .finish()
    }
}

impl ServicePlugin {
    fn new(
        key: &str,
        name: &str,
        credential: impl AnyCredential + 'static,
    ) -> Result<Self, PluginError> {
        let manifest = PluginManifest::builder(key, name)
            .version(semver::Version::new(1, 0, 0))
            .description(format!("Sign in to {name}"))
            .build()?;
        Ok(Self {
            manifest,
            credential: Arc::new(credential),
        })
    }

    /// The `github` plugin.
    ///
    /// # Errors
    ///
    /// [`PluginError`] when the manifest is not admitted.
    pub fn github() -> Result<Self, PluginError> {
        Self::new("github", "GitHub", GitHubOAuth2Credential)
    }

    /// The `google` plugin.
    ///
    /// # Errors
    ///
    /// As [`github`](Self::github).
    pub fn google() -> Result<Self, PluginError> {
        Self::new("google", "Google", GoogleOAuth2Credential)
    }

    /// The `microsoft` plugin.
    ///
    /// # Errors
    ///
    /// As [`github`](Self::github).
    pub fn microsoft() -> Result<Self, PluginError> {
        Self::new("microsoft", "Microsoft", MicrosoftOAuth2Credential)
    }

    /// The `slack` plugin.
    ///
    /// # Errors
    ///
    /// As [`github`](Self::github).
    pub fn slack() -> Result<Self, PluginError> {
        Self::new("slack", "Slack", SlackOAuth2Credential)
    }

    /// Every plugin of this crate.
    ///
    /// # Errors
    ///
    /// As [`github`](Self::github).
    pub fn all() -> Result<[Self; 4], PluginError> {
        Ok([
            Self::github()?,
            Self::google()?,
            Self::microsoft()?,
            Self::slack()?,
        ])
    }
}

impl Plugin for ServicePlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn credentials(&self) -> Vec<Arc<dyn AnyCredential>> {
        vec![Arc::clone(&self.credential)]
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
