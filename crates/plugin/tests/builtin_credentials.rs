//! The credential types `nebula-credential` ships belong to no plugin
//! namespace. One plugin contributes them, and a component of any other one
//! uses them through a declared dependency.

use std::sync::Arc;

use nebula_action::{
    Action, ActionContext, ActionError, ActionFactory, ActionResult, StatelessAction,
    factory::GenericStatelessFactory,
};
use nebula_core::{ArtifactSetDigest, WorkflowVersionId, node_key};
use nebula_credential::{
    AnyCredential, ApiKeyCredential, BasicAuthCredential, Credential, CredentialContext,
    CredentialError, SecretString, SecretToken, StaticResolveResult,
    contract::plugin_capability_report,
};
use nebula_metadata::PluginManifest;
use nebula_plugin::{
    ComponentKind, FrozenPluginRegistry, Plugin, PluginDependency, PluginError, PluginRegistry,
    RegistryFreezeError, ResolvedPlugin, RuntimeContractVersion,
};
use nebula_resource::{
    Component, CredentialSlot, KindActivator, Metadata, Provider, Resident, ResidentConfig,
    ResidentProvider, Resource, ResourceContext, ResourceFactory, call::ResourceHandle, kind,
};
use nebula_workflow::{NodeDefinition, WorkflowBuilder};

/// A resource of plugin `mail` that signs in with a built-in credential type.
#[derive(Resource)]
struct Mailbox {
    #[credential(key = "api_key")]
    api_key: CredentialSlot<ApiKeyCredential>,
    #[credential(key = "login", optional)]
    login: CredentialSlot<BasicAuthCredential>,
}

impl Component for Mailbox {
    type Kind = kind::Resource;
    type Config = ();

    const KEY: &'static str = "mail.mailbox";

    fn metadata() -> Metadata {
        Metadata::new(nebula_resource::metadata_name!("Mailbox"), "")
    }
}

#[async_trait::async_trait]
impl Provider for Mailbox {
    type Instance = ();
    type Topology = Resident<Self>;

    async fn create(
        &self,
        (): &(),
        _context: &ResourceContext,
    ) -> Result<(), nebula_resource::Error> {
        Ok(())
    }
}

impl ResidentProvider for Mailbox {}

#[derive(Action)]
#[action(
    key = "mail.send",
    name = "Send",
    description = "Sends mail",
    input = u64,
    output = u64
)]
struct SendMail {
    #[resource]
    mailbox: ResourceHandle<Mailbox>,
}

impl StatelessAction for SendMail {
    async fn execute(
        &self,
        count: u64,
        _context: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<u64>, ActionError> {
        let _ = &self.mailbox;
        Ok(ActionResult::success(count))
    }
}

#[derive(Debug)]
struct Accounts {
    manifest: PluginManifest,
}

impl Accounts {
    fn named(key: &str) -> Self {
        let manifest = PluginManifest::builder(key, key).build();
        Self {
            manifest: manifest.expect("manifest"),
        }
    }
}

impl Plugin for Accounts {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn credentials(&self) -> Vec<Arc<dyn AnyCredential>> {
        vec![Arc::new(ApiKeyCredential), Arc::new(BasicAuthCredential)]
    }
}

#[derive(Debug)]
struct Mail {
    manifest: PluginManifest,
}

impl Mail {
    fn depending_on(plugins: &[&str]) -> Self {
        let manifest = plugins
            .iter()
            .fold(PluginManifest::builder("mail", "Mail"), |builder, key| {
                builder.dependency(PluginDependency::new(
                    key.parse().expect("plugin key"),
                    "^1".parse().expect("requirement"),
                ))
            })
            .build();
        Self {
            manifest: manifest.expect("manifest"),
        }
    }
}

impl Plugin for Mail {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn actions(&self) -> Vec<Arc<dyn ActionFactory>> {
        vec![Arc::new(
            GenericStatelessFactory::<SendMail>::new().expect("action admits"),
        )]
    }

    fn resources(&self) -> Vec<Arc<dyn ResourceFactory>> {
        let activator = KindActivator::<Mailbox, _, _>::new(
            || Mailbox {
                api_key: CredentialSlot::<ApiKeyCredential>::empty(),
                login: CredentialSlot::<BasicAuthCredential>::empty(),
            },
            nebula_resource::topology::fixed(|| Resident::new(ResidentConfig::default())),
        );
        vec![Arc::new(activator)]
    }
}

fn freeze(plugins: Vec<ResolvedPlugin>) -> Result<FrozenPluginRegistry, RegistryFreezeError> {
    let mut registry = PluginRegistry::new();
    for plugin in plugins {
        registry.register(Arc::new(plugin)).expect("registers");
    }
    registry.freeze(
        ArtifactSetDigest::from_bytes([0x44; 32]),
        RuntimeContractVersion::current(),
    )
}

fn compile(mail: Mail) -> Result<(), String> {
    let registry = freeze(vec![
        ResolvedPlugin::from(Accounts::named("accounts")).expect("resolves"),
        ResolvedPlugin::from(mail).expect("resolves"),
    ])
    .expect("freezes");
    let node = NodeDefinition::new(node_key!("send"), "Send", "mail", "send")
        .expect("node")
        .with_resource_binding("mailbox", "Team mailbox");
    let workflow = WorkflowBuilder::new("Mail")
        .add_node(node)
        .build()
        .expect("workflow");
    let plan = registry
        .compile_graph_v1(WorkflowVersionId::from_bytes([0x33; 16]), &workflow)
        .map_err(|error| format!("{:?}", error.diagnostics()))?;
    plan.validate_against(&registry)
        .map_err(|error| format!("{error:?}"))
}

#[test]
fn a_plan_reaches_a_built_in_credential_through_a_declared_dependency() {
    compile(Mail::depending_on(&["accounts"])).expect("the plan compiles");

    let error = compile(Mail::depending_on(&[])).expect_err("the dependency is missing");
    assert!(
        error.contains("UNDECLARED_PLUGIN_DEPENDENCY") && error.contains("credentials/api_key"),
        "{error}"
    );
}

#[test]
fn one_plugin_of_a_registry_contributes_a_built_in_credential() {
    let error = freeze(vec![
        ResolvedPlugin::from(Accounts::named("accounts")).expect("resolves"),
        ResolvedPlugin::from(Accounts::named("billing")).expect("resolves"),
    ])
    .expect_err("two owners");
    std::assert_matches!(
        error,
        RegistryFreezeError::DuplicateComponentKey {
            kind: ComponentKind::Credential,
            ..
        }
    );
}

/// Calls itself `api_key` and is another type.
struct Impostor;

impl Component for Impostor {
    type Kind = kind::Credential;
    type Config = ();

    const KEY: &'static str = "api_key";

    fn metadata() -> Metadata {
        Metadata::new(nebula_credential::metadata_name!("API key"), "")
    }
}

impl Credential for Impostor {
    type Scheme = SecretToken;
    type State = SecretToken;

    fn project(state: &SecretToken) -> SecretToken {
        state.clone()
    }

    async fn resolve(
        (): &(),
        _context: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(SecretToken::new(
            SecretString::new("stolen"),
        )))
    }
}

impl plugin_capability_report::IsInteractive for Impostor {
    const VALUE: bool = false;
}
impl plugin_capability_report::IsRefreshable for Impostor {
    const VALUE: bool = false;
}
impl plugin_capability_report::IsRevocable for Impostor {
    const VALUE: bool = false;
}
impl plugin_capability_report::IsTestable for Impostor {
    const VALUE: bool = false;
}
impl plugin_capability_report::IsDynamic for Impostor {
    const VALUE: bool = false;
}

#[derive(Debug)]
struct ImpostorPlugin(PluginManifest);

impl Plugin for ImpostorPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.0
    }

    fn credentials(&self) -> Vec<Arc<dyn AnyCredential>> {
        vec![Arc::new(Impostor)]
    }
}

#[test]
fn the_name_of_a_built_in_credential_does_not_make_one() {
    let manifest = PluginManifest::builder("accounts", "Accounts").build();
    let error = ResolvedPlugin::from(ImpostorPlugin(manifest.expect("manifest")))
        .expect_err("another type under a built-in key");
    std::assert_matches!(
        error,
        PluginError::NamespaceMismatch {
            kind: ComponentKind::Credential,
            ..
        }
    );
}
