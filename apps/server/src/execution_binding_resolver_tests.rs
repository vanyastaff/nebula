use std::{
    collections::BTreeMap,
    marker::PhantomData,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use nebula_action::{
    Action, ActionContext, ActionError, ActionFactory, ActionMetadata, ActionResult,
    InstanceFactory, StatelessAction, effect::ActionEffectContract,
};
use nebula_api::ports::credential_command::test_controller_from_service;
use nebula_core::{ArtifactSetDigest, Dependencies, SlotField, SlotKind, WorkflowVersionId};
use nebula_credential::{
    AnyCredential, ApiKeyCredential, BasicAuthCredential, Credential, CredentialActor,
    CredentialCommand, CredentialCommandResult, CredentialContext, CredentialDisplay,
    CredentialError, Metadata, SecretString, SecretToken, StaticResolveResult, TestResult,
};
use nebula_plugin::{Plugin, PluginManifest, PluginRegistry, ResolvedPlugin};
use nebula_storage::{credential::EnvKeyProvider, inmem::InMemoryResourceStore};
use serde_json::{Value, json};

use super::*;
use crate::credential_composition::compose_memory_service;

const HTTP_API: &str = "http.api";
const KEY: &str = "QkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkI=";

/// Posts as an account of the type `C`, through a proxy if there is one.
struct Post<C>(PhantomData<C>);

impl<C: Credential> Action for Post<C> {
    const KEY: &'static str = "desk.post";
    type Input = Value;
    type Output = Value;

    fn metadata() -> ActionMetadata {
        ActionMetadata::new(nebula_action::metadata_name!("Post"), "Posts something")
            .with_effect_contract(ActionEffectContract::ReadOnly)
    }

    fn dependencies() -> &'static Dependencies {
        Box::leak(Box::new(
            Dependencies::new()
                .slot_field(credential_slot::<C>("account", true))
                .slot_field(credential_slot::<BasicAuthCredential>("proxy", false)),
        ))
    }
}

fn credential_slot<C: Credential>(slot_key: &'static str, required: bool) -> SlotField {
    SlotField {
        slot_key,
        default_id: slot_key,
        kind: SlotKind::Credential {
            type_id: std::any::TypeId::of::<C>(),
            type_name: std::any::type_name::<C>(),
            key: nebula_credential::key_of::<C>(),
        },
        required,
        lazy: false,
        purpose: None,
    }
}

impl<C: Credential> StatelessAction for Post<C> {
    async fn execute(
        &self,
        input: Value,
        _context: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<Value>, ActionError> {
        Ok(ActionResult::success(input))
    }
}

/// A type `desk.key` in some version, which may be able to test a key.
macro_rules! desk_key {
    ($name:ident, $version:literal $(, $test:item)?) => {
        struct $name;

        #[nebula_credential::credential(key = "desk.key")]
        impl $name {
            type Config = ();
            type Scheme = SecretToken;
            type State = SecretToken;

            fn metadata() -> Metadata {
                Metadata::new(nebula_credential::metadata_name!("Desk key"), "")
                    .with_version($version.parse().expect("a version"))
            }

            fn project(state: &SecretToken) -> SecretToken {
                state.clone()
            }

            async fn resolve(
                (): &(),
                _context: &CredentialContext,
            ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
                let token = SecretToken::new(SecretString::new("token"));
                Ok(StaticResolveResult::Complete(token))
            }

            $($test)?
        }
    };
}

desk_key!(DeskKey, "1.0.0");
desk_key!(NextDeskKey, "2.0.0");
desk_key!(
    TestableDeskKey,
    "1.0.0",
    async fn test(
        _scheme: &SecretToken,
        _context: &CredentialContext,
    ) -> Result<TestResult, CredentialError> {
        Ok(TestResult::Success { account: None })
    }
);

struct Desk<C> {
    manifest: PluginManifest,
    account: Arc<C>,
}

impl<C> fmt::Debug for Desk<C> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Desk").finish_non_exhaustive()
    }
}

impl<C: Credential + AnyCredential> Plugin for Desk<C> {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn actions(&self) -> Vec<Arc<dyn ActionFactory>> {
        vec![Arc::new(
            InstanceFactory::new(Post::<C>(PhantomData)).expect("the action admits"),
        )]
    }

    fn credentials(&self) -> Vec<Arc<dyn AnyCredential>> {
        vec![self.account.clone(), Arc::new(BasicAuthCredential)]
    }
}

/// A build in which the slot `account` takes a `C`.
fn desk_with<C: Credential + AnyCredential>(account: C) -> Arc<FrozenPluginRegistry> {
    let desk = Desk {
        manifest: PluginManifest::builder("desk", "Desk")
            .build()
            .expect("manifest"),
        account: Arc::new(account),
    };
    let mut plugins = PluginRegistry::new();
    plugins
        .register(Arc::new(
            ResolvedPlugin::from(desk).expect("plugin resolves"),
        ))
        .expect("plugin registers");
    let digest = ArtifactSetDigest::from_bytes([7; 32]);
    let version = nebula_plugin::RuntimeContractVersion::current();
    Arc::new(plugins.freeze(digest, version).expect("registry freezes"))
}

fn desk() -> Arc<FrozenPluginRegistry> {
    desk_with(ApiKeyCredential)
}

/// The plugins that the server ships.
fn shipped() -> Arc<FrozenPluginRegistry> {
    nebula_deployment::CoreRelease::new(ArtifactSetDigest::from_bytes([0; 32]))
        .expect("the linked plugins are admitted")
        .into_registry()
}

/// A resource store that counts its reads and can be down.
#[derive(Debug)]
struct Resources {
    rows: InMemoryResourceStore,
    lists: AtomicUsize,
    gets: AtomicUsize,
    down: AtomicBool,
}

impl Resources {
    fn answer(&self, reads: &AtomicUsize) -> Result<(), StorageError> {
        reads.fetch_add(1, Ordering::SeqCst);
        if self.down.load(Ordering::SeqCst) {
            return Err(StorageError::Connection("down".to_owned()));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl ResourceStore for Resources {
    async fn create(&self, scope: &Scope, row: ResourceRow) -> Result<(), StorageError> {
        self.rows.create(scope, row).await
    }

    async fn get(&self, scope: &Scope, id: &str) -> Result<Option<ResourceRow>, StorageError> {
        self.answer(&self.gets)?;
        self.rows.get(scope, id).await
    }

    async fn list(&self, scope: &Scope) -> Result<Vec<ResourceRow>, StorageError> {
        self.answer(&self.lists)?;
        self.rows.list(scope).await
    }

    async fn update(
        &self,
        scope: &Scope,
        row: ResourceRow,
        expected_version: u64,
    ) -> Result<(), StorageError> {
        self.rows.update(scope, row, expected_version).await
    }

    async fn soft_delete(&self, scope: &Scope, id: &str) -> Result<(), StorageError> {
        self.rows.soft_delete(scope, id).await
    }
}

/// The type of a credential and its fields.
type Values = (&'static str, Value);

/// One server with the workspaces of a test.
struct Server {
    resources: Arc<Resources>,
    credentials: Arc<CredentialService>,
    resolver: ServerExecutionBindingResolver,
    registry: Arc<FrozenPluginRegistry>,
}

/// The only workspace of an organisation, which is all that the credential store
/// of a test provisions.
fn workspace(name: &str) -> Scope {
    Scope::new(format!("ws_{name}"), format!("org_{name}"))
}

impl Server {
    async fn with(registry: Arc<FrozenPluginRegistry>) -> Self {
        let key = EnvKeyProvider::from_base64(KEY).expect("valid test key");
        let types = Arc::clone(registry.credential_registry());
        let credentials = compose_memory_service(types, Arc::new(key))
            .await
            .expect("credential service composes");
        let resources = Arc::new(Resources {
            rows: InMemoryResourceStore::new(),
            lists: AtomicUsize::new(0),
            gets: AtomicUsize::new(0),
            down: AtomicBool::new(false),
        });
        Self {
            resolver: ServerExecutionBindingResolver::new(
                Arc::clone(&credentials),
                resources.clone(),
                Arc::clone(&registry),
            ),
            resources,
            credentials,
            registry,
        }
    }

    /// The slots are filled by another build than the one that compiles.
    fn filled_by(mut self, registry: Arc<FrozenPluginRegistry>) -> Self {
        self.resolver = ServerExecutionBindingResolver::new(
            Arc::clone(&self.credentials),
            self.resources.clone(),
            registry,
        );
        self
    }

    async fn resource(&self, scope: &Scope, kind: &str, name: &str, slug: &str) -> String {
        let row = resource_row(scope, kind, name, slug);
        let id = row.id.clone();
        self.resources.create(scope, row).await.expect("a row");
        id
    }

    async fn credential(&self, scope: &Scope, name: &str, (kind, values): Values) -> String {
        let created = test_controller_from_service(Arc::clone(&self.credentials))
            .execute(
                &CredentialActor::user(nebula_core::UserId::new()),
                scope,
                CredentialCommand::Create {
                    credential_key: kind.parse().expect("a type"),
                    properties: values,
                    display: CredentialDisplay {
                        display_name: Some(name.to_owned()),
                        ..CredentialDisplay::default()
                    },
                },
            )
            .await
            .expect("the credential is stored");
        let CredentialCommandResult::Head(head) = created else {
            panic!("a static type is stored at once");
        };
        head.id
    }

    /// What the slots of `nodes` hold in `scope`: a line for each filled one, or
    /// one for each fault.
    async fn slots(&self, scope: &Scope, nodes: Value) -> Result<Vec<String>, Vec<String>> {
        match self.resolve(scope, nodes).await {
            Ok(manifest) => Ok(manifest
                .entries()
                .iter()
                .map(|entry| {
                    let holds = match entry.target() {
                        ExecutionBindingTargetV2::Credential { credential_id, .. } => {
                            credential_id.to_string()
                        },
                        ExecutionBindingTargetV2::Resource { resource_id, .. } => {
                            resource_id.to_string()
                        },
                    };
                    let ExecutionBindingSiteV2::Node(node) = entry.site() else {
                        panic!("the workflow has no triggers");
                    };
                    format!("{node}.{} {holds}", entry.slot_key())
                })
                .collect()),
            Err(BindingResolutionError::Unfilled(slots)) => Err(slots
                .as_slice()
                .iter()
                .map(|slot| {
                    let PlanBindingSite::Node(node) = slot.requirement().site() else {
                        panic!("the workflow has no triggers");
                    };
                    let slot_key = slot.requirement().slot_key();
                    format!("{node}.{slot_key} {:?}", slot.fault())
                })
                .collect()),
            Err(error) => panic!("the stores answer: {error}"),
        }
    }

    async fn resolve(
        &self,
        scope: &Scope,
        nodes: Value,
    ) -> Result<ExecutionBindingManifestV2, BindingResolutionError> {
        let workflow = json!({
            "id": nebula_core::WorkflowId::new().to_string(),
            "name": "Slots",
            "version": { "major": 0, "minor": 1, "patch": 0 },
            "nodes": nodes,
            "connections": [],
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "schema_version": 3,
        });
        let workflow = serde_json::from_str(&workflow.to_string()).expect("a workflow");
        let plan = self
            .registry
            .compile_graph_v1(WorkflowVersionId::new(), &workflow)
            .unwrap_or_else(|error| panic!("it compiles: {:?}", error.diagnostics()));
        self.resolver.resolve(scope, plan.bindings()).await
    }
}

/// A node that sends an HTTP request through the resource in its slot `api`.
fn request(node: &str, api: Option<&str>) -> Value {
    let chosen = api.map(|id| json!({ "api": { "kind": "resource_id", "id": id } }));
    json!({
        "id": node, "name": node, "plugin_key": "http", "action_key": "request",
        "parameters": { "data": { "path": "/" }, "sources": [] },
        "slot_bindings": chosen.unwrap_or_else(|| json!({})),
    })
}

/// A node that posts, with what its slots `account` and `proxy` name.
fn post(node: &str, account: Option<&str>, proxy: Option<&str>) -> Value {
    let chosen = [("account", account), ("proxy", proxy)]
        .into_iter()
        .filter_map(|(slot, id)| {
            id.map(|id| {
                (
                    slot.to_owned(),
                    json!({ "kind": "credential_id", "id": id }),
                )
            })
        })
        .collect::<serde_json::Map<_, _>>();
    json!({
        "id": node, "name": node, "plugin_key": "desk", "action_key": "post",
        "slot_bindings": chosen,
    })
}

fn resource_row(scope: &Scope, kind: &str, name: &str, slug: &str) -> ResourceRow {
    ResourceRow {
        id: ResourceId::new().to_string(),
        workspace_id: scope.workspace_id.clone(),
        slug: slug.to_owned(),
        display_name: name.to_owned(),
        kind: kind.to_owned(),
        config: json!({}),
        credential_bindings: BTreeMap::new(),
        topology: None,
        resilience_override: None,
        created_at: "2026-01-01T00:00:00Z".to_owned(),
        created_by: "system".to_owned(),
        version: 0,
        deleted_at: None,
    }
}

#[tokio::test]
async fn every_slot_that_holds_nothing_is_named_at_once() {
    let server = Server::with(shipped()).await;
    let (ours, theirs) = (workspace("ours"), workspace("theirs"));
    let own = server.resource(&ours, HTTP_API, "Shop", "shop").await;
    let deleted = server.resource(&ours, HTTP_API, "Old shop", "old").await;
    server.resources.soft_delete(&ours, &deleted).await.unwrap();
    let foreign = server.resource(&theirs, HTTP_API, "Theirs", "it").await;
    let mail = server.resource(&ours, "mail.box", "Mail", "mail").await;
    let absent = ResourceId::new().to_string();

    let nodes = json!([
        request("a", Some(&own)),
        request("b", Some(&deleted)),
        request("c", Some(&foreign)),
        request("d", Some(&absent)),
        request("e", Some("not an id")),
        request("f", Some(&mail)),
        request("g", None),
    ]);
    assert_eq!(
        server.slots(&ours, nodes).await.unwrap_err(),
        [
            "b.api NotFound",
            "c.api NotFound",
            "d.api NotFound",
            "e.api NotFound",
            "f.api Incompatible",
            "g.api Empty",
        ]
    );
}

#[tokio::test]
async fn a_slot_left_alone_takes_the_one_of_its_kind_that_has_its_name() {
    let server = Server::with(shipped()).await;
    let ours = workspace("ours");
    let nodes = json!([request("send", None)]);

    // The name says nothing about the kind, so these are not meant.
    let theirs = workspace("theirs");
    server.resource(&ours, "mail.box", "api", "mail").await;
    server.resource(&theirs, "mail.box", "Mail", "api").await;
    for scope in [&ours, &theirs] {
        let empty = server.slots(scope, nodes.clone()).await;
        assert_eq!(empty.unwrap_err(), ["send.api Empty"]);
    }

    let named = server.resource(&ours, HTTP_API, "api", "shop").await;
    let filled = server.slots(&ours, nodes.clone()).await;
    assert_eq!(filled.unwrap(), [format!("send.api {named}")]);

    server.resource(&ours, HTTP_API, "Second shop", "api").await;
    let several = server.slots(&ours, nodes).await;
    assert_eq!(several.unwrap_err(), ["send.api Ambiguous"]);
}

#[tokio::test]
async fn nodes_that_share_a_connection_have_it_read_once() {
    let server = Server::with(shipped()).await;
    let ours = workspace("ours");
    let shop = server.resource(&ours, HTTP_API, "Shop", "shop").await;
    let api = server.resource(&ours, HTTP_API, "api", "api").await;
    let nodes = json!([
        request("a", Some(&shop)),
        request("b", Some(&shop)),
        request("c", None),
        request("d", None),
    ]);
    assert_eq!(
        server.slots(&ours, nodes).await.unwrap(),
        [
            format!("a.api {shop}"),
            format!("b.api {shop}"),
            format!("c.api {api}"),
            format!("d.api {api}"),
        ]
    );
    assert_eq!(server.resources.gets.load(Ordering::SeqCst), 1);
    assert_eq!(server.resources.lists.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_store_that_is_down_leaves_no_slot_empty() {
    let server = Server::with(shipped()).await;
    let ours = workspace("ours");
    server.resources.down.store(true, Ordering::SeqCst);
    for chosen in [None, Some(ResourceId::new().to_string())] {
        // The slot before it is empty for sure, and that is not the news.
        let nodes = json!([
            request("a", Some("not an id")),
            request("b", chosen.as_deref()),
        ]);
        let answer = server.resolve(&ours, nodes).await;
        assert_eq!(answer.unwrap_err(), BindingResolutionError::Unavailable);
    }
}

#[tokio::test]
async fn credential_slots_follow_the_same_rules_and_an_optional_one_may_stay_empty() {
    let server = Server::with(desk()).await;
    let (ours, theirs) = (workspace("ours"), workspace("theirs"));
    let key = |value: &str| ("api_key", json!({ "api_key": value }));
    let login = (
        "basic_auth",
        json!({ "username": "desk", "password": "anvil" }),
    );
    let own = server.credential(&ours, "Desk", key("own")).await;
    let proxy = server.credential(&ours, "Way out", login.clone()).await;
    let foreign = server.credential(&theirs, "Theirs", key("foreign")).await;

    let nodes = json!([
        post("a", Some(&own), None),
        post("b", Some(&own), Some(&proxy))
    ]);
    assert_eq!(
        server.slots(&ours, nodes).await.unwrap(),
        [
            format!("a.account {own}"),
            format!("b.account {own}"),
            format!("b.proxy {proxy}"),
        ]
    );

    // An optional slot that names something was filled by the author: without it
    // the action would do something else than what they asked for.
    let absent = CredentialId::new().to_string();
    let nodes = json!([
        post("a", None, None),
        post("b", Some(&proxy), Some(&absent)),
        post("c", Some(&foreign), Some(&own)),
    ]);
    assert_eq!(
        server.slots(&ours, nodes).await.unwrap_err(),
        [
            "a.account Empty",
            "b.account Incompatible",
            "b.proxy NotFound",
            "c.account NotFound",
            "c.proxy Incompatible",
        ]
    );

    // Left alone, a slot goes by its name, and only the required one has to find
    // something.
    let nodes = json!([post("a", None, None)]);
    server.credential(&ours, "account", login.clone()).await;
    server.credential(&ours, "proxy", key("proxy")).await;
    let other_kinds = server.slots(&ours, nodes.clone()).await;
    assert_eq!(other_kinds.unwrap_err(), ["a.account Empty"]);

    let account = server.credential(&theirs, "account", key("named")).await;
    let without_proxy = server.slots(&theirs, nodes.clone()).await;
    assert_eq!(without_proxy.unwrap(), [format!("a.account {account}")]);
    let proxy = server.credential(&theirs, "proxy", login).await;
    let with_proxy = server.slots(&theirs, nodes).await;
    assert_eq!(
        with_proxy.unwrap(),
        [format!("a.account {account}"), format!("a.proxy {proxy}")]
    );
}

#[test]
fn only_an_optional_slot_left_alone_may_stay_empty() {
    assert!(may_stay_unbound(false, SlotFault::Empty));
    assert!(!may_stay_unbound(true, SlotFault::Empty));
    for fault in [
        SlotFault::NotFound,
        SlotFault::Ambiguous,
        SlotFault::Incompatible,
    ] {
        assert!(!may_stay_unbound(false, fault), "{fault:?}");
        assert!(!may_stay_unbound(true, fault), "{fault:?}");
    }
}

#[test]
fn names_are_compared_exactly() {
    let row = resource_row(&workspace("ours"), HTTP_API, "Primary HTTP", "primary-http");
    let all = [Candidate::from(row.clone())];
    for name in ["Primary HTTP", "primary-http"] {
        assert_eq!(pick_by_name(&all, HTTP_API, name).as_ref(), Ok(&row.id));
    }
    for name in ["primary http", "Primary", ""] {
        assert_eq!(pick_by_name(&all, HTTP_API, name), Err(SlotFault::Empty));
    }
}

#[tokio::test]
async fn what_this_build_knows_differently_does_not_fit() {
    let compiled_and_filled_by = [
        (desk_with(DeskKey), desk_with(DeskKey), true),
        (desk_with(DeskKey), desk_with(NextDeskKey), false),
        (desk_with(TestableDeskKey), desk_with(DeskKey), false),
        (desk_with(DeskKey), desk_with(TestableDeskKey), true),
        (desk_with(DeskKey), desk(), false),
    ];
    for (case, (compiled, filled, fits)) in compiled_and_filled_by.into_iter().enumerate() {
        let server = Server::with(compiled).await.filled_by(filled);
        let ours = workspace("ours");
        let key = ("desk.key", Value::Null);
        let account = server.credential(&ours, "Team", key).await;
        let slots = server.slots(&ours, json!([post("send", Some(&account), None)]));
        let expected = if fits {
            Ok(vec![format!("send.account {account}")])
        } else {
            Err(vec!["send.account Incompatible".to_owned()])
        };
        assert_eq!(slots.await, expected, "case {case}");
    }

    // The type of the resource is not in this build at all.
    let server = Server::with(shipped()).await.filled_by(desk());
    let ours = workspace("ours");
    let shop = server.resource(&ours, HTTP_API, "Shop", "shop").await;
    let slots = server.slots(&ours, json!([request("send", Some(&shop))]));
    assert_eq!(slots.await.unwrap_err(), ["send.api Incompatible"]);
}
