//! How an action's `#[slot]` fields get their values for one run.
//!
//! The declaration half lives on the type: `#[derive(Action)]` writes
//! [`Component::dependencies`](crate::Component::dependencies) from the
//! fields. This module is the other half: [`FromSlot`] fills one field from
//! the node's binding, and the derive calls it for every `#[slot]` field
//! before the action runs.
//!
//! A slot value type implements [`ResolveSlot`] once; `T` and `Option<T>`
//! then both work as field types. A resource slot takes the instance the
//! node binds, or, unbound, the one registered under the resource's own key.
//! A credential slot always resolves by the slot's key: start admission
//! already folded the node's binding into the run's binding manifest. An
//! optional slot that is unbound and finds nothing stays `None`; a slot bound
//! to an instance that does not resolve is an error either way.

use std::future::Future;

use nebula_component::SlotValue;
use nebula_credential::Credential;
use nebula_resource::{CredentialSlot, call::ResourceHandle, resource::Provider};
use nebula_workflow::NodeDefinition;

use crate::{ActionContext, ActionContextExt, ActionError};

/// A field type an action's `#[slot]` field can hold.
///
/// Implemented for every [`ResolveSlot`] value and for `Option` of one.
#[diagnostic::on_unimplemented(
    message = "an action cannot hold `{Self}` in a slot",
    label = "not an action slot value",
    note = "an action slot holds `ResourceHandle<R>` or `CredentialSlot<C>`, optionally in `Option<...>`"
)]
pub trait FromSlot: SlotValue + Sized {
    /// The value of slot `key` for the run of `node`.
    ///
    /// # Errors
    ///
    /// Returns [`ActionError::Fatal`] when a required slot finds no
    /// instance, or when a bound instance does not resolve.
    fn from_slot<'a>(
        node: &'a NodeDefinition,
        ctx: &'a dyn ActionContext,
        key: &'static str,
    ) -> impl Future<Output = Result<Self, ActionError>> + Send + 'a;
}

/// A single slot value an action can resolve.
///
/// [`FromSlot`] builds the required field from [`resolve`](Self::resolve)
/// and the optional one from [`try_resolve`](Self::try_resolve).
#[diagnostic::on_unimplemented(
    message = "an action cannot resolve `{Self}` for a slot",
    label = "not an action slot value",
    note = "an action slot holds `ResourceHandle<R>` or `CredentialSlot<C>`, optionally in `Option<...>`"
)]
pub trait ResolveSlot: SlotValue + Sized {
    /// The value of required slot `key`.
    ///
    /// # Errors
    ///
    /// Returns an error when no instance resolves, carrying the resolver's
    /// own error, or when the instance found is of another type.
    fn resolve<'a>(
        node: &'a NodeDefinition,
        ctx: &'a dyn ActionContext,
        key: &'static str,
    ) -> impl Future<Output = Result<Self, ActionError>> + Send + 'a;

    /// The value of optional slot `key`, or `None` when the slot is unbound
    /// and nothing is registered for it.
    ///
    /// # Errors
    ///
    /// Returns an error when the slot is bound and its instance does not
    /// resolve, or when the instance found is of another type.
    fn try_resolve<'a>(
        node: &'a NodeDefinition,
        ctx: &'a dyn ActionContext,
        key: &'static str,
    ) -> impl Future<Output = Result<Option<Self>, ActionError>> + Send + 'a;
}

impl<V: ResolveSlot> FromSlot for V {
    fn from_slot<'a>(
        node: &'a NodeDefinition,
        ctx: &'a dyn ActionContext,
        key: &'static str,
    ) -> impl Future<Output = Result<Self, ActionError>> + Send + 'a {
        V::resolve(node, ctx, key)
    }
}

impl<V: ResolveSlot> FromSlot for Option<V> {
    fn from_slot<'a>(
        node: &'a NodeDefinition,
        ctx: &'a dyn ActionContext,
        key: &'static str,
    ) -> impl Future<Output = Result<Self, ActionError>> + Send + 'a {
        V::try_resolve(node, ctx, key)
    }
}

/// A resource slot selects an instance by id: the node's binding, or the
/// resource's own key when the node binds none. Resource errors pass through
/// unchanged, so the accessor's classification (retryable or fatal) survives.
impl<R: Provider> ResolveSlot for ResourceHandle<R> {
    fn resolve<'a>(
        node: &'a NodeDefinition,
        ctx: &'a dyn ActionContext,
        key: &'static str,
    ) -> impl Future<Output = Result<Self, ActionError>> + Send + 'a {
        let resolved = match node.resource_binding(key) {
            Some(id) => {
                <dyn ActionContext as ActionContextExt>::resource_handle_by_id::<R>(ctx, id)
            },
            None => <dyn ActionContext as ActionContextExt>::resource_handle_by_id::<R>(
                ctx,
                nebula_resource::key_of::<R>().as_str(),
            ),
        };
        std::future::ready(resolved)
    }

    fn try_resolve<'a>(
        node: &'a NodeDefinition,
        ctx: &'a dyn ActionContext,
        key: &'static str,
    ) -> impl Future<Output = Result<Option<Self>, ActionError>> + Send + 'a {
        let resolved = match node.resource_binding(key) {
            Some(id) => {
                <dyn ActionContext as ActionContextExt>::resource_handle_by_id::<R>(ctx, id)
                    .map(Some)
            },
            None => <dyn ActionContext as ActionContextExt>::try_resource_handle_by_id::<R>(
                ctx,
                nebula_resource::key_of::<R>().as_str(),
            ),
        };
        std::future::ready(resolved)
    }
}

/// A credential slot always resolves by its own key. Start admission folds
/// the node's binding (the credential id it selects) into the run's binding
/// manifest under the slot key, so the binding only decides whether a failure
/// is an error for an optional slot.
impl<C> ResolveSlot for CredentialSlot<C>
where
    C: Credential,
    C::Scheme: zeroize::Zeroize,
{
    async fn resolve<'a>(
        node: &'a NodeDefinition,
        ctx: &'a dyn ActionContext,
        key: &'static str,
    ) -> Result<Self, ActionError> {
        <dyn ActionContext as ActionContextExt>::resolve_credential_by_id::<C>(ctx, key)
            .await
            .map(CredentialSlot::bound)
            .map_err(|error| unresolved_credential(node, key, &error))
    }

    async fn try_resolve<'a>(
        node: &'a NodeDefinition,
        ctx: &'a dyn ActionContext,
        key: &'static str,
    ) -> Result<Option<Self>, ActionError> {
        match <dyn ActionContext as ActionContextExt>::resolve_credential_by_id::<C>(ctx, key).await
        {
            Ok(guard) => Ok(Some(CredentialSlot::bound(guard))),
            Err(error) if node.credential_binding(key).is_some() => {
                Err(unresolved_credential(node, key, &error))
            },
            Err(_) => Ok(None),
        }
    }
}

/// The fatal error of a credential slot that did not resolve, with the
/// resolver's own (redacted) error. The bound credential id is not echoed.
fn unresolved_credential(
    node: &NodeDefinition,
    key: &str,
    error: &impl std::fmt::Display,
) -> ActionError {
    let binding = if node.credential_binding(key).is_some() {
        "bound "
    } else {
        "unbound "
    };
    ActionError::fatal(format!(
        "{binding}credential slot `{key}` does not resolve: {error}"
    ))
}

#[cfg(test)]
mod tests {
    use std::{
        any::Any,
        pin::Pin,
        sync::{Arc, Mutex},
    };

    use nebula_core::{
        CoreError, CredentialKey, ResourceKey,
        accessor::{CredentialAccessor, ResourceAccessor},
        node_key,
    };
    use nebula_credential::BearerTokenCredential;
    use nebula_resource::{
        Resident, ResourceConfig, ResourceContext,
        resource::{Metadata, Provider},
        topology::ResidentProvider,
    };

    use super::*;
    use crate::testing::TestContextBuilder;

    #[derive(Clone, nebula_schema::Schema, serde::Deserialize)]
    struct Config;

    impl ResourceConfig for Config {
        fn fingerprint(&self) -> u64 {
            0
        }
    }

    struct Ledger;

    impl nebula_resource::Component for Ledger {
        type Kind = nebula_resource::kind::Resource;
        type Config = Config;

        const KEY: &'static str = "action.slot.ledger";

        fn metadata() -> Metadata {
            Metadata::new(nebula_resource::metadata_name!("ledger"), "")
        }
    }

    #[async_trait::async_trait]
    impl Provider for Ledger {
        type Instance = ();
        type Topology = Resident<Self>;

        async fn create(
            &self,
            _: &Config,
            _: &ResourceContext,
        ) -> Result<(), nebula_resource::Error> {
            Ok(())
        }
    }

    nebula_resource::no_credential_slots!(Ledger);

    impl ResidentProvider for Ledger {}

    /// Records every lookup and refuses it, the way a host that serves rows
    /// only through `resource_handle_any` does when the row is not there.
    #[derive(Default)]
    struct Recorder {
        calls: Mutex<Vec<String>>,
    }

    impl Recorder {
        fn calls(&self) -> Vec<String> {
            self.calls
                .lock()
                .map(|calls| calls.clone())
                .unwrap_or_default()
        }

        fn record(&self, call: String) {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(call);
            }
        }
    }

    impl ResourceAccessor for Recorder {
        fn has(&self, _key: &ResourceKey) -> bool {
            true
        }

        fn resource_handle_any(
            &self,
            key: &ResourceKey,
        ) -> Result<Box<dyn Any + Send + Sync>, CoreError> {
            self.record(format!("resource {key}"));
            Err(CoreError::resource_unavailable(
                key.to_string(),
                "refused",
                false,
                None,
            ))
        }
    }

    impl CredentialAccessor for Recorder {
        fn has(&self, _key: &CredentialKey) -> bool {
            true
        }

        fn resolve_any(
            &self,
            key: &CredentialKey,
        ) -> Pin<Box<dyn Future<Output = Result<Box<dyn Any + Send + Sync>, CoreError>> + Send + '_>>
        {
            self.record(format!("credential {key}"));
            let source = format!("{key} is not configured");
            Box::pin(async move { Err(CoreError::CredentialNotConfigured(source)) })
        }

        fn try_resolve_any(
            &self,
            key: &CredentialKey,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Option<Box<dyn Any + Send + Sync>>, CoreError>>
                    + Send
                    + '_,
            >,
        > {
            self.record(format!("credential? {key}"));
            Box::pin(async { Ok(None) })
        }
    }

    fn node() -> NodeDefinition {
        NodeDefinition::new(node_key!("step"), "Step", "core", "core.step").expect("valid node")
    }

    fn context(recorder: &Arc<Recorder>) -> crate::ActionRuntimeContext {
        TestContextBuilder::new()
            .build()
            .with_resources(recorder.clone())
            .with_credentials(recorder.clone())
    }

    #[tokio::test]
    async fn a_bound_credential_slot_resolves_by_its_slot_key() {
        let recorder = Arc::new(Recorder::default());
        let ctx = context(&recorder);
        let node = node().with_credential_binding("auth", "cred_prod");

        let required =
            <CredentialSlot<BearerTokenCredential> as FromSlot>::from_slot(&node, &ctx, "auth")
                .await;
        let optional = <Option<CredentialSlot<BearerTokenCredential>> as FromSlot>::from_slot(
            &node, &ctx, "auth",
        )
        .await;

        assert!(required.is_err());
        assert!(
            optional.is_err(),
            "a bound slot that does not resolve is an error"
        );
        assert_eq!(recorder.calls(), ["credential auth", "credential auth"]);
    }

    #[tokio::test]
    async fn an_unbound_optional_credential_slot_that_does_not_resolve_is_none() {
        let recorder = Arc::new(Recorder::default());
        let ctx = context(&recorder);

        let optional = <Option<CredentialSlot<BearerTokenCredential>> as FromSlot>::from_slot(
            &node(),
            &ctx,
            "auth",
        )
        .await;

        assert!(matches!(optional, Ok(None)));
        assert_eq!(recorder.calls(), ["credential auth"]);
    }

    #[tokio::test]
    async fn a_required_credential_slot_reports_the_slot_and_the_cause() {
        let recorder = Arc::new(Recorder::default());
        let ctx = context(&recorder);
        let node = node().with_credential_binding("auth", "cred_prod");

        let Err(error) =
            <CredentialSlot<BearerTokenCredential> as FromSlot>::from_slot(&node, &ctx, "auth")
                .await
        else {
            panic!("an unresolved required slot is an error");
        };

        let rendered = format!("{error:?}");
        assert!(
            rendered.contains("bound credential slot `auth`"),
            "{rendered}"
        );
        assert!(!rendered.contains("cred_prod"), "{rendered}");
    }

    #[tokio::test]
    async fn a_required_unbound_resource_slot_asks_for_the_row_by_resource_key() {
        let recorder = Arc::new(Recorder::default());
        let ctx = context(&recorder);

        let required =
            <ResourceHandle<Ledger> as FromSlot>::from_slot(&node(), &ctx, "ledger").await;

        assert!(required.is_err());
        assert_eq!(recorder.calls(), ["resource action.slot.ledger"]);
    }

    #[tokio::test]
    async fn an_optional_unbound_resource_slot_without_a_row_is_none() {
        let recorder = Arc::new(Recorder::default());
        let ctx = context(&recorder);

        let optional =
            <Option<ResourceHandle<Ledger>> as FromSlot>::from_slot(&node(), &ctx, "ledger").await;

        assert!(matches!(optional, Ok(None)));
        assert!(recorder.calls().is_empty(), "the try seam answered `None`");
    }
}
