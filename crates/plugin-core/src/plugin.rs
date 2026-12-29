//! `CorePlugin` — first-party `core` plugin implementation.

use std::sync::Arc;

use nebula_action::ActionFactory;
use nebula_action::factory::{GenericControlFactory, GenericStatelessFactory};
use nebula_credential::{
    AnyCredential, ApiKeyCredential, BasicAuthCredential, BearerTokenCredential, OAuth2Credential,
    SigningKeyCredential,
};
use nebula_metadata::PluginManifest;
use nebula_plugin::{Plugin, PluginError};

use crate::actions::{
    Aggregate, ArrayAction, CoreAsk, CoreDelay, CoreIf, CoreSwitch, DateTimeAction, Dedupe, Filter,
    JsonTransform, MapAction, SetFields, Sort,
};

/// First-party core plugin.
///
/// Provides foundational utility actions under the `core` plugin key, and the
/// built-in credential types a deployment can store: another plugin's component
/// uses them once its manifest depends on `core`.
///
/// Resolve it once, then wrap the resolved plugin in an `Arc` and hand it to the
/// engine via `WorkflowEngine::with_plugin` at the composition root.
///
/// ```rust
/// use std::sync::Arc;
/// use nebula_core::ActionKey;
/// use nebula_plugin::ResolvedPlugin;
/// use nebula_plugin_core::CorePlugin;
///
/// let resolved = ResolvedPlugin::from(CorePlugin::try_new()?)?;
/// assert_eq!(resolved.key().as_str(), "core");
///
/// // The resolved plugin (shareable via `Arc`) carries the built-in actions.
/// let plugin = Arc::new(resolved);
/// assert!(plugin.action(&ActionKey::new("core.aggregate")?).is_some());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct CorePlugin {
    manifest: PluginManifest,
    actions: Box<[Arc<dyn ActionFactory>]>,
}

impl core::fmt::Debug for CorePlugin {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("CorePlugin")
            .field("manifest", &self.manifest)
            .field("action_count", &self.actions.len())
            .finish()
    }
}

impl CorePlugin {
    /// Construct the core plugin with its canonical manifest.
    ///
    /// Returns `Err` if the plugin key or manifest is structurally invalid.
    /// For the built-in `core` plugin this should never fail in practice;
    /// the fallible return is required because `PluginManifest::builder().build()`
    /// validates and normalizes the key at construction time.
    pub fn try_new() -> Result<Self, PluginError> {
        let manifest = PluginManifest::builder("core", "Core")
            .version(semver::Version::new(2, 2, 0))
            .description("Built-in utility actions available in every Nebula deployment")
            .build()?;
        let actions: Box<[Arc<dyn ActionFactory>]> = Box::new([
            Arc::new(GenericStatelessFactory::<Aggregate>::new()?),
            Arc::new(GenericStatelessFactory::<ArrayAction>::new()?),
            Arc::new(GenericStatelessFactory::<SetFields>::new()?),
            Arc::new(GenericStatelessFactory::<JsonTransform>::new()?),
            Arc::new(GenericStatelessFactory::<DateTimeAction>::new()?),
            Arc::new(GenericStatelessFactory::<CoreAsk>::new()?),
            Arc::new(GenericStatelessFactory::<CoreDelay>::new()?),
            Arc::new(GenericStatelessFactory::<Dedupe>::new()?),
            Arc::new(GenericStatelessFactory::<Filter>::new()?),
            Arc::new(GenericStatelessFactory::<MapAction>::new()?),
            Arc::new(GenericStatelessFactory::<Sort>::new()?),
            Arc::new(GenericControlFactory::<CoreIf>::new()?),
            Arc::new(GenericControlFactory::<CoreSwitch>::new()?),
        ]);
        Ok(Self { manifest, actions })
    }
}

impl Plugin for CorePlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn actions(&self) -> Vec<Arc<dyn ActionFactory>> {
        self.actions.to_vec()
    }

    /// The set the server and the worker register, so that a plan never names
    /// a type they cannot resolve.
    fn credentials(&self) -> Vec<Arc<dyn AnyCredential>> {
        vec![
            Arc::new(ApiKeyCredential),
            Arc::new(BasicAuthCredential),
            Arc::new(BearerTokenCredential),
            Arc::new(OAuth2Credential),
            Arc::new(SigningKeyCredential),
        ]
    }
}

#[cfg(test)]
mod tests {
    use nebula_plugin::ResolvedPlugin;

    use super::*;

    #[test]
    fn plugin_key_is_core() {
        let plugin = CorePlugin::try_new().expect("CorePlugin::try_new must succeed");
        assert_eq!(plugin.key().as_str(), "core");
    }

    #[test]
    fn resolves_aggregate_action() {
        let resolved =
            ResolvedPlugin::from(CorePlugin::try_new().expect("CorePlugin::try_new must succeed"))
                .expect("CorePlugin must resolve without errors");
        let key = nebula_core::ActionKey::new("core.aggregate").unwrap();
        assert!(
            resolved.action(&key).is_some(),
            "core.aggregate must be registered in the resolved plugin"
        );
    }

    #[test]
    fn resolves_array_action() {
        let resolved =
            ResolvedPlugin::from(CorePlugin::try_new().expect("CorePlugin::try_new must succeed"))
                .expect("CorePlugin must resolve without errors");
        let key = nebula_core::ActionKey::new("core.array").unwrap();
        assert!(
            resolved.action(&key).is_some(),
            "core.array must be registered in the resolved plugin"
        );
    }

    /// The factory must stamp `ActionKind::Stateless` onto `core.array`'s
    /// metadata, proving the dispatch spine carries the stamped kind through
    /// resolution for this pure transform action.
    #[test]
    fn array_kind_is_stateless() {
        use nebula_action::metadata::ActionKind;

        let resolved =
            ResolvedPlugin::from(CorePlugin::try_new().expect("CorePlugin::try_new must succeed"))
                .expect("CorePlugin must resolve without errors");
        let key = nebula_core::ActionKey::new("core.array").unwrap();
        let factory = resolved
            .action(&key)
            .expect("core.array must be registered");
        assert_eq!(
            factory.definition().kind(),
            ActionKind::Stateless,
            "core.array must be stamped ActionKind::Stateless"
        );
    }

    #[test]
    fn resolves_set_fields_action() {
        let resolved =
            ResolvedPlugin::from(CorePlugin::try_new().expect("CorePlugin::try_new must succeed"))
                .expect("CorePlugin must resolve without errors");
        let key = nebula_core::ActionKey::new("core.set_fields").unwrap();
        assert!(
            resolved.action(&key).is_some(),
            "core.set_fields must be registered in the resolved plugin"
        );
    }

    #[test]
    fn resolves_json_transform_action() {
        let resolved =
            ResolvedPlugin::from(CorePlugin::try_new().expect("CorePlugin::try_new must succeed"))
                .expect("CorePlugin must resolve without errors");
        let key = nebula_core::ActionKey::new("core.json_transform").unwrap();
        assert!(
            resolved.action(&key).is_some(),
            "core.json_transform must be registered in the resolved plugin"
        );
    }

    #[test]
    fn resolves_datetime_action() {
        let resolved =
            ResolvedPlugin::from(CorePlugin::try_new().expect("CorePlugin::try_new must succeed"))
                .expect("CorePlugin must resolve without errors");
        let key = nebula_core::ActionKey::new("core.datetime").unwrap();
        assert!(
            resolved.action(&key).is_some(),
            "core.datetime must be registered in the resolved plugin"
        );
    }

    #[test]
    fn resolves_delay_action() {
        let resolved =
            ResolvedPlugin::from(CorePlugin::try_new().expect("CorePlugin::try_new must succeed"))
                .expect("CorePlugin must resolve without errors");
        let key = nebula_core::ActionKey::new("core.delay").unwrap();
        assert!(
            resolved.action(&key).is_some(),
            "core.delay must be registered in the resolved plugin"
        );
    }

    /// The factory must stamp `ActionKind::Stateless` onto `core.delay`'s
    /// metadata — Delay's timer-park capability is orthogonal to its kind. This
    /// proves the dispatch spine carries the stamped kind through resolution.
    #[test]
    fn delay_kind_is_stateless() {
        use nebula_action::metadata::ActionKind;

        let resolved =
            ResolvedPlugin::from(CorePlugin::try_new().expect("CorePlugin::try_new must succeed"))
                .expect("CorePlugin must resolve without errors");
        let key = nebula_core::ActionKey::new("core.delay").unwrap();
        let factory = resolved
            .action(&key)
            .expect("core.delay must be registered");
        assert_eq!(
            factory.definition().kind(),
            ActionKind::Stateless,
            "core.delay must be stamped ActionKind::Stateless"
        );
        assert_eq!(
            factory.definition().base().schema().kind(),
            nebula_schema::SchemaKind::Record,
            "core.delay must expose its typed conditional input contract"
        );
    }

    #[test]
    fn resolves_dedupe_action() {
        let resolved =
            ResolvedPlugin::from(CorePlugin::try_new().expect("CorePlugin::try_new must succeed"))
                .expect("CorePlugin must resolve without errors");
        let key = nebula_core::ActionKey::new("core.dedupe").unwrap();
        assert!(
            resolved.action(&key).is_some(),
            "core.dedupe must be registered in the resolved plugin"
        );
    }

    #[test]
    fn resolves_filter_action() {
        let resolved =
            ResolvedPlugin::from(CorePlugin::try_new().expect("CorePlugin::try_new must succeed"))
                .expect("CorePlugin must resolve without errors");
        let key = nebula_core::ActionKey::new("core.filter").unwrap();
        assert!(
            resolved.action(&key).is_some(),
            "core.filter must be registered in the resolved plugin"
        );
    }

    #[test]
    fn resolves_if_action() {
        let resolved =
            ResolvedPlugin::from(CorePlugin::try_new().expect("CorePlugin::try_new must succeed"))
                .expect("CorePlugin must resolve without errors");
        let key = nebula_core::ActionKey::new("core.if").unwrap();
        assert!(
            resolved.action(&key).is_some(),
            "core.if must be registered in the resolved plugin"
        );
    }

    #[test]
    fn resolves_switch_action() {
        let resolved =
            ResolvedPlugin::from(CorePlugin::try_new().expect("CorePlugin::try_new must succeed"))
                .expect("CorePlugin must resolve without errors");
        let key = nebula_core::ActionKey::new("core.switch").unwrap();
        assert!(
            resolved.action(&key).is_some(),
            "core.switch must be registered in the resolved plugin"
        );
    }

    #[test]
    fn resolves_sort_action() {
        let resolved =
            ResolvedPlugin::from(CorePlugin::try_new().expect("CorePlugin::try_new must succeed"))
                .expect("CorePlugin must resolve without errors");
        let key = nebula_core::ActionKey::new("core.sort").unwrap();
        assert!(
            resolved.action(&key).is_some(),
            "core.sort must be registered in the resolved plugin"
        );
    }

    #[test]
    fn resolves_map_action() {
        let resolved =
            ResolvedPlugin::from(CorePlugin::try_new().expect("CorePlugin::try_new must succeed"))
                .expect("CorePlugin must resolve without errors");
        let key = nebula_core::ActionKey::new("core.map").unwrap();
        assert!(
            resolved.action(&key).is_some(),
            "core.map must be registered in the resolved plugin"
        );
    }

    #[test]
    fn namespace_invariant_holds() {
        // ResolvedPlugin::from validates that every action key starts with
        // "core.". A construction failure here means a key was mis-prefixed.
        let core = CorePlugin::try_new().expect("CorePlugin::try_new must succeed");
        let result = ResolvedPlugin::from(core);
        assert!(
            result.is_ok(),
            "CorePlugin must pass namespace validation: {result:?}"
        );
    }
}
