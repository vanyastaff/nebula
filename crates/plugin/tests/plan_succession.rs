//! When the plan of one build may take the place of the plan that another
//! build activated.

use std::{any::TypeId, cell::RefCell, sync::Arc};

use nebula_action::{
    Action, ActionContext, ActionError, ActionFactory, ActionMetadata, ActionResult,
    FromWorkflowNode, GenericTriggerFactory, InstanceFactory, OutputPort, StatelessAction,
    TriggerAction, TriggerContext, TriggerEventOutcome, TriggerSource,
    effect::ActionEffectContract, port::default_output_ports,
};
use nebula_core::{
    ArtifactSetDigest, Dependencies, NodeKey, SlotField, SlotKind, WorkflowId, WorkflowVersionId,
    node_key, port_key,
};
use nebula_credential::{
    AnyCredential, CredentialContext, CredentialError, SecretString, SecretToken,
    StaticResolveResult,
};
use nebula_metadata::PluginManifest;
use nebula_plugin::{
    ExecutablePlanRevision, ExecutionProgress, PlanBindingRequirement, PlanCompilationError,
    PlanSuccessionError, Plugin, PluginRegistry, ResolvedPlugin, RuntimeContractVersion,
};
use nebula_resource::{
    Component, KindActivator, Metadata, Provider, Resident, ResidentConfig, ResidentProvider,
    ResourceContext, ResourceFactory, kind,
};
use nebula_schema::{
    HasSchema, Property, Schema, StringField, ValidSchema, ValidationReport, field_key,
};
use nebula_workflow::{NodeDefinition, WorkflowBuilder, WorkflowDefinition};
use serde_json::Value;

/// What a slot of an action takes.
#[derive(Clone, Copy)]
enum Takes {
    Mailbox,
    Login,
    Proxy,
}

/// The key of a slot, what it takes and whether it has to be filled.
type Slot = (&'static str, Takes, bool);

/// What the components of one build declare.
#[derive(Clone)]
struct Build {
    digest: u8,
    action: &'static str,
    trigger: &'static str,
    resource: &'static str,
    credential: &'static str,
    effects: ActionEffectContract,
    gate: bool,
    password: bool,
    /// Where the action sends its results.
    outputs: Vec<OutputPort>,
    /// The fields of its result.
    result: fn() -> Vec<Property>,
    /// Its slots. The workflow fills the first two by name.
    slots: Vec<Slot>,
    trigger_slot: Slot,
    /// The credential that every mailbox can go through.
    proxy: &'static str,
    needs_proxy: bool,
}

impl Default for Build {
    fn default() -> Self {
        Self {
            digest: 0x01,
            action: "1.4.0",
            trigger: "2.0.0",
            resource: "1.4.0",
            credential: "1.4.0",
            effects: ActionEffectContract::ReadOnly,
            gate: false,
            password: false,
            outputs: default_output_ports(),
            result: || vec![message().required().into()],
            slots: vec![
                ("mailbox", Takes::Mailbox, true),
                ("login", Takes::Login, true),
                ("archive", Takes::Mailbox, true),
            ],
            trigger_slot: ("inbox", Takes::Mailbox, true),
            proxy: "1.4.0",
            needs_proxy: false,
        }
    }
}

thread_local! {
    /// The build that a test compiles on: component metadata is a function of
    /// the type, and a test needs the same type in several versions.
    static BUILD: RefCell<Build> = RefCell::new(Build::default());
}

fn declared<T>(read: impl FnOnce(&Build) -> T) -> T {
    BUILD.with_borrow(read)
}

fn version(of: impl FnOnce(&Build) -> &'static str) -> semver::Version {
    declared(of).parse().expect("fixture version")
}

#[derive(serde::Serialize)]
struct Sent;

impl HasSchema for Sent {
    fn schema() -> Result<ValidSchema, ValidationReport> {
        Schema::builder()
            .properties(declared(|build| build.result)())
            .build()
    }
}

fn message() -> StringField {
    Property::string(field_key!("message_id"))
}

fn thread() -> StringField {
    Property::string(field_key!("thread_id"))
}

fn address() -> StringField {
    Property::string(field_key!("address"))
}

/// Whom the mail went to, with what the result says about each of them.
fn copies(copy: StringField) -> Property {
    Property::list(field_key!("copies"))
        .item(Property::object(field_key!("copy")).property(copy))
        .into()
}

struct Send;

impl Action for Send {
    const KEY: &'static str = "mail.send";
    type Input = Value;
    type Output = Sent;

    fn metadata() -> ActionMetadata {
        let metadata = ActionMetadata::new(nebula_action::metadata_name!("Send"), "Sends mail")
            .with_version(version(|build| build.action))
            .with_effect_contract(declared(|build| build.effects.clone()))
            .with_outputs(declared(|build| build.outputs.clone()));
        if declared(|build| build.gate) {
            metadata.as_gate()
        } else {
            metadata
        }
    }

    fn dependencies() -> &'static Dependencies {
        dependencies(&declared(|build| build.slots.clone()))
    }
}

/// Dependencies are static, and here every build has its own.
fn dependencies(slots: &[Slot]) -> &'static Dependencies {
    Box::leak(Box::new(
        slots
            .iter()
            .fold(Dependencies::new(), |dependencies, slot| {
                dependencies.slot_field(slot_field(*slot))
            }),
    ))
}

fn slot_field((slot_key, takes, required): Slot) -> SlotField {
    let kind = match takes {
        Takes::Mailbox => SlotKind::Resource {
            type_id: TypeId::of::<Mailbox>(),
            type_name: "Mailbox",
            key: nebula_resource::key_of::<Mailbox>(),
        },
        Takes::Login => SlotKind::Credential {
            type_id: if declared(|build| build.password) {
                TypeId::of::<PasswordLogin>()
            } else {
                TypeId::of::<TokenLogin>()
            },
            type_name: "Login",
            key: "mail.login".parse().expect("credential key"),
        },
        Takes::Proxy => SlotKind::Credential {
            type_id: TypeId::of::<ProxyLogin>(),
            type_name: "ProxyLogin",
            key: "mail.proxy".parse().expect("credential key"),
        },
    };
    SlotField {
        slot_key,
        default_id: "primary",
        kind,
        required,
        lazy: false,
        purpose: None,
    }
}

impl StatelessAction for Send {
    async fn execute(
        &self,
        _input: Value,
        _context: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<Sent>, ActionError> {
        Ok(ActionResult::success(Sent))
    }
}

struct Arrived;

impl Action for Arrived {
    const KEY: &'static str = "mail.arrived";
    type Input = ();
    type Output = ();

    fn metadata() -> ActionMetadata {
        ActionMetadata::new(nebula_action::metadata_name!("Arrived"), "New mail")
            .with_version(version(|build| build.trigger))
            .with_effect_contract(ActionEffectContract::ReadOnly)
    }

    fn dependencies() -> &'static Dependencies {
        dependencies(&[declared(|build| build.trigger_slot)])
    }
}

impl FromWorkflowNode for Arrived {
    type Error = ActionError;

    async fn from_workflow_node<'a>(
        _node: &'a NodeDefinition,
        _context: &'a dyn ActionContext,
    ) -> Result<Self, Self::Error> {
        Ok(Self)
    }
}

struct Inbox;

impl TriggerSource for Inbox {
    type Event = Value;
}

impl TriggerAction for Arrived {
    type Source = Inbox;
    type Error = ActionError;

    async fn start(&self, _context: &(impl TriggerContext + ?Sized)) -> Result<(), ActionError> {
        Ok(())
    }

    async fn stop(&self, _context: &(impl TriggerContext + ?Sized)) -> Result<(), ActionError> {
        Ok(())
    }

    async fn handle(
        &self,
        _context: &(impl TriggerContext + ?Sized),
        _event: Value,
    ) -> Result<TriggerEventOutcome, ActionError> {
        Err(ActionError::fatal("the fixture receives no events"))
    }
}

struct Mailbox;

impl nebula_core::DeclaresDependencies for Mailbox {
    fn dependencies() -> Dependencies {
        let required = declared(|build| build.needs_proxy);
        Dependencies::new().slot_field(slot_field(("proxy", Takes::Proxy, required)))
    }
}

impl nebula_resource::HasCredentialSlots for Mailbox {
    fn credential_slot_epoch(&self) -> u64 {
        0
    }

    fn declares_credential_slots() -> bool {
        false
    }
}

impl Component for Mailbox {
    type Kind = kind::Resource;
    type Config = ();

    const KEY: &'static str = "mail.mailbox";

    fn metadata() -> Metadata {
        Metadata::new(nebula_resource::metadata_name!("Mailbox"), "")
            .with_version(version(|build| build.resource))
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

struct TokenLogin;

#[nebula_credential::credential(key = "mail.login")]
impl TokenLogin {
    type Config = ();
    type Scheme = SecretToken;
    type State = SecretToken;

    fn metadata() -> Metadata {
        Metadata::new(nebula_credential::metadata_name!("Login"), "")
            .with_version(version(|build| build.credential))
    }

    fn project(state: &SecretToken) -> SecretToken {
        state.clone()
    }

    async fn resolve(
        (): &(),
        _context: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(SecretToken::new(
            SecretString::new("token"),
        )))
    }
}

struct ProxyLogin;

#[nebula_credential::credential(key = "mail.proxy")]
impl ProxyLogin {
    type Config = ();
    type Scheme = SecretToken;
    type State = SecretToken;

    fn metadata() -> Metadata {
        Metadata::new(nebula_credential::metadata_name!("Proxy"), "")
            .with_version(version(|build| build.proxy))
    }

    fn project(state: &SecretToken) -> SecretToken {
        state.clone()
    }

    async fn resolve(
        (): &(),
        _context: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(SecretToken::new(
            SecretString::new("proxy"),
        )))
    }
}

/// The same credential in a build where it signs in with a password.
struct PasswordLogin;

#[nebula_credential::credential(key = "mail.login")]
impl PasswordLogin {
    type Config = ();
    type Scheme = nebula_credential::scheme::IdentityPassword;
    type State = nebula_credential::scheme::IdentityPassword;

    fn metadata() -> Metadata {
        Metadata::new(nebula_credential::metadata_name!("Login"), "")
            .with_version(version(|build| build.credential))
    }

    fn project(
        state: &nebula_credential::scheme::IdentityPassword,
    ) -> nebula_credential::scheme::IdentityPassword {
        state.clone()
    }

    async fn resolve(
        (): &(),
        _context: &CredentialContext,
    ) -> Result<StaticResolveResult<nebula_credential::scheme::IdentityPassword>, CredentialError>
    {
        Ok(StaticResolveResult::Complete(
            nebula_credential::scheme::IdentityPassword::new("user", SecretString::new("password")),
        ))
    }
}

#[derive(Debug)]
struct Mail(PluginManifest);

impl Plugin for Mail {
    fn manifest(&self) -> &PluginManifest {
        &self.0
    }

    fn actions(&self) -> Vec<Arc<dyn ActionFactory>> {
        vec![
            Arc::new(InstanceFactory::new(Send).expect("action admits")),
            Arc::new(GenericTriggerFactory::<Arrived>::new().expect("trigger admits")),
        ]
    }

    fn resources(&self) -> Vec<Arc<dyn ResourceFactory>> {
        vec![Arc::new(KindActivator::<Mailbox, _, _>::new(
            || Mailbox,
            nebula_resource::topology::fixed(|| Resident::new(ResidentConfig::default())),
        ))]
    }

    fn credentials(&self) -> Vec<Arc<dyn AnyCredential>> {
        let login: Arc<dyn AnyCredential> = if declared(|build| build.password) {
            Arc::new(PasswordLogin)
        } else {
            Arc::new(TokenLogin)
        };
        vec![login, Arc::new(ProxyLogin)]
    }
}

fn workflow() -> WorkflowDefinition {
    let send = |id| {
        NodeDefinition::new(id, "Send", "mail", "send")
            .expect("node")
            .with_resource_binding("mailbox", "Team mailbox")
            .with_credential_binding("login", "Team login")
    };
    WorkflowBuilder::new("Mail")
        .id(WorkflowId::from_bytes([0x11; 16]))
        .add_trigger(
            node_key!("new_mail"),
            "mail".parse().expect("plugin key"),
            "mail.arrived".parse().expect("action key"),
            Value::Null,
        )
        .add_node(send(node_key!("first")))
        .add_node(send(node_key!("second")))
        .connect(node_key!("first"), node_key!("second"))
        .build()
        .expect("workflow")
}

/// The plan of the same workflow version on `build`.
fn plan(build: Build) -> ExecutablePlanRevision {
    compile(build, &workflow())
        .unwrap_or_else(|error| panic!("workflow compiles: {:?}", error.diagnostics()))
}

fn compile(
    build: Build,
    workflow: &WorkflowDefinition,
) -> Result<ExecutablePlanRevision, PlanCompilationError> {
    let digest = build.digest;
    BUILD.set(build);
    let manifest = PluginManifest::builder("mail", "Mail").build();
    let mut plugins = PluginRegistry::new();
    plugins
        .register(Arc::new(
            ResolvedPlugin::from(Mail(manifest.expect("manifest"))).expect("plugin resolves"),
        ))
        .expect("plugin registers");
    plugins
        .freeze(
            ArtifactSetDigest::from_bytes([digest; 32]),
            RuntimeContractVersion::current(),
        )
        .expect("registry freezes")
        .compile_graph_v1(WorkflowVersionId::from_bytes([0x33; 16]), workflow)
}

/// The places that somebody has to look at, with what they find there.
fn changes(activated: Build, now: Build) -> Vec<(String, String, String, String)> {
    let now = Build {
        digest: 0x02,
        ..now
    };
    changes_of(plan(now).check_successor_of(&plan(activated)))
}

/// The places that keep an execution of `started` from going on under `now`,
/// when its nodes `begun` have not finished and `filled` slots hold something.
fn obstacles(
    started: Build,
    now: Build,
    begun: &[NodeKey],
    filled: &[(NodeKey, &str)],
) -> Vec<(String, String, String, String)> {
    let now = Build {
        digest: 0x02,
        ..now
    };
    let progress = ExecutionProgress::new(
        begun.iter().cloned().collect(),
        filled
            .iter()
            .map(|(node, slot)| (node.clone(), (*slot).to_owned()))
            .collect(),
    );
    changes_of(plan(now).check_continuation_of(&plan(started), &progress))
}

fn changes_of(result: Result<(), PlanSuccessionError>) -> Vec<(String, String, String, String)> {
    let Err(error) = result else {
        return Vec::new();
    };
    error
        .diagnostics()
        .iter()
        .map(|entry| {
            (
                entry.code().to_owned(),
                entry.path().to_owned(),
                entry.expected().to_owned(),
                entry.actual().to_owned(),
            )
        })
        .collect()
}

fn change(
    code: &str,
    path: &str,
    expected: &str,
    actual: &str,
) -> (String, String, String, String) {
    (
        format!("PLUGIN_PLAN_SUCCESSION:{code}"),
        path.to_owned(),
        expected.to_owned(),
        actual.to_owned(),
    )
}

#[test]
fn a_build_with_the_same_components_takes_over() {
    let activated = plan(Build::default());
    let successor = plan(Build {
        digest: 0x02,
        ..Build::default()
    });
    assert_ne!(
        activated.id(),
        successor.id(),
        "a plan belongs to one build"
    );
    successor
        .check_successor_of(&activated)
        .expect("nothing changed for the workflow");
}

#[test]
fn a_newer_and_an_older_component_of_the_same_version_line_take_over() {
    let newer = Build {
        action: "1.5.0",
        trigger: "2.7.3",
        resource: "1.4.1",
        credential: "1.9.0",
        ..Build::default()
    };
    assert_eq!(changes(Build::default(), newer.clone()), []);
    assert_eq!(changes(newer, Build::default()), [], "a rollback");
}

#[test]
fn a_new_major_version_of_an_action_names_every_place_that_uses_it() {
    let now = Build {
        action: "2.0.0",
        trigger: "3.1.0",
        ..Build::default()
    };
    assert_eq!(
        changes(Build::default(), now),
        [
            change("ACTION_CHANGED", "/nodes/first/action_key", "1.x", "2.0.0"),
            change("ACTION_CHANGED", "/nodes/second/action_key", "1.x", "2.0.0"),
            change(
                "ACTION_CHANGED",
                "/trigger_bindings/new_mail/action_key",
                "2.x",
                "3.1.0"
            ),
        ]
    );
}

#[test]
fn an_older_major_version_does_not_take_over_either() {
    let activated = Build {
        resource: "2.0.0",
        ..Build::default()
    };
    assert_eq!(
        changes(activated, Build::default()),
        [change(
            "RESOURCE_CHANGED",
            "/components/resources/mail.mailbox",
            "2.x",
            "1.4.0"
        )]
    );
}

#[test]
fn before_the_first_stable_version_a_minor_one_is_a_new_line() {
    let at = |credential| Build {
        credential,
        ..Build::default()
    };
    assert_eq!(changes(at("0.4.1"), at("0.4.9")), []);
    let moved = |expected, actual| {
        [change(
            "CREDENTIAL_CHANGED",
            "/components/credentials/mail.login",
            expected,
            actual,
        )]
    };
    assert_eq!(changes(at("0.4.1"), at("0.5.0")), moved("0.4.x", "0.5.0"));
    assert_eq!(changes(at("0.4.1"), at("1.4.1")), moved("0.4.x", "1.4.1"));
}

/// The places alone, where the words for a change say nothing more.
fn places(changes: &[(String, String, String, String)]) -> Vec<&str> {
    changes.iter().map(|(_, path, ..)| path.as_str()).collect()
}

const BOTH_NODES: [&str; 2] = ["/nodes/first/action_key", "/nodes/second/action_key"];

#[test]
fn other_effects_and_another_way_to_sign_in_count_without_a_new_version() {
    let effects = Build {
        effects: ActionEffectContract::default(),
        ..Build::default()
    };
    assert_eq!(places(&changes(Build::default(), effects)), BOTH_NODES);

    let password = Build {
        password: true,
        ..Build::default()
    };
    assert_eq!(
        places(&changes(Build::default(), password)),
        ["/components/credentials/mail.login"]
    );
}

/// Whether a node runs after a refusal must not change without a word, for a
/// workflow that starts and for an execution that goes on.
#[test]
fn a_gate_that_comes_or_goes_counts_without_a_new_version() {
    let build = |action, gate| Build {
        action,
        gate,
        ..Build::default()
    };
    for (before, after) in [
        (build("1.4.0", true), build("1.4.0", false)),
        (build("1.4.0", false), build("1.4.0", true)),
        (build("1.4.0", true), build("1.3.0", false)),
    ] {
        let changed = changes(before.clone(), after.clone());
        assert_eq!(places(&changed), BOTH_NODES);
        assert_eq!(obstacles(before.clone(), after, &[], &[]), changed);
        assert_eq!(changes(before.clone(), before), []);
    }
}

#[test]
fn an_output_that_nothing_takes_counts_and_a_lost_one_does_not() {
    let with = |port| {
        let mut outputs = default_output_ports();
        outputs.push(port);
        Build {
            outputs,
            ..Build::default()
        }
    };
    let rejected = with(OutputPort::flow(port_key!("rejected")));
    assert_eq!(
        changes(Build::default(), rejected.clone()),
        ["first", "second"].map(|node| {
            change(
                "ACTION_CHANGED",
                &format!("/nodes/{node}/action_key"),
                "<outputs-of-the-activated-action>",
                "<another-output>",
            )
        })
    );
    assert_eq!(
        changes(rejected.clone(), Build::default()),
        [],
        "the workflow does not use it, or it would not compile"
    );
    for port in [
        OutputPort::dynamic(port_key!("rule"), "rules"),
        // An action may route a result there too, and not only fail.
        OutputPort::error(port_key!("failed")),
    ] {
        assert_eq!(places(&changes(rejected.clone(), with(port))), BOTH_NODES);
    }
}

#[test]
fn a_result_that_may_lack_a_field_counts_unless_the_action_is_older() {
    let returning = |action, result: fn() -> Vec<Property>| Build {
        action,
        result,
        ..Build::default()
    };
    let more = returning("1.5.0", || {
        vec![
            message().required().into(),
            thread().into(),
            copies(address().required()),
        ]
    });
    assert_eq!(changes(Build::default(), more.clone()), []);
    assert_eq!(changes(more.clone(), Build::default()), [], "a rollback");

    let changed: [fn() -> Vec<Property>; 5] = [
        // An optional field is gone.
        || vec![message().required().into(), copies(address().required())],
        // A field may now be missing.
        || {
            vec![
                message().into(),
                thread().into(),
                copies(address().required()),
            ]
        },
        // The same in an entry of a list.
        || {
            vec![
                message().required().into(),
                thread().into(),
                copies(address()),
            ]
        },
        // An entry is any JSON.
        || {
            vec![
                message().required().into(),
                thread().into(),
                Property::list(field_key!("copies"))
                    .item(Property::json(field_key!("copy")))
                    .into(),
            ]
        },
        // A field has another type.
        || {
            vec![
                message().required().into(),
                Property::number(field_key!("thread_id")).into(),
                copies(address().required()),
            ]
        },
    ];
    for result in changed {
        assert_eq!(
            changes(more.clone(), returning("1.6.0", result)),
            ["first", "second"].map(|node| {
                change(
                    "ACTION_CHANGED",
                    &format!("/nodes/{node}/action_key"),
                    "<result-of-the-activated-action>",
                    "<a-changed-result>",
                )
            })
        );
    }
}

#[test]
fn a_slot_that_is_gone_or_takes_something_else_names_its_places() {
    let with = |archive, inbox| {
        let mut build = Build::default();
        build.slots[2] = archive;
        build.trigger_slot = inbox;
        build
    };
    let at_slots = |archive: &str, inbox: &str, expected: &str, actual: &str| {
        [
            format!("/nodes/first/slot_bindings/{archive}"),
            format!("/nodes/second/slot_bindings/{archive}"),
            format!("/trigger_bindings/new_mail/bindings/{inbox}"),
        ]
        .map(|path| change("SLOT_CHANGED", &path, expected, actual))
    };

    let renamed = with(
        ("store", Takes::Mailbox, false),
        ("source", Takes::Mailbox, false),
    );
    assert_eq!(
        changes(Build::default(), renamed),
        at_slots(
            "archive",
            "inbox",
            "resource mail.mailbox",
            "<no-such-slot>"
        )
    );
    let other = with(
        ("archive", Takes::Login, true),
        ("inbox", Takes::Login, true),
    );
    assert_eq!(
        changes(Build::default(), other),
        at_slots(
            "archive",
            "inbox",
            "resource mail.mailbox",
            "credential mail.login"
        )
    );
    let optional = with(
        ("archive", Takes::Mailbox, false),
        ("inbox", Takes::Mailbox, false),
    );
    assert_eq!(
        changes(Build::default(), optional.clone()),
        at_slots("archive", "inbox", "<required-slot>", "<optional-slot>")
    );
    assert_eq!(
        changes(optional, Build::default()),
        at_slots("archive", "inbox", "<optional-slot>", "<required-slot>")
    );
}

#[test]
fn a_new_slot_counts_only_if_it_has_to_be_filled() {
    let with = |action, required| {
        let mut build = Build {
            action,
            ..Build::default()
        };
        build.slots.push(("footer", Takes::Mailbox, required));
        build
    };
    assert_eq!(changes(Build::default(), with("1.5.0", false)), []);
    assert_eq!(
        changes(with("1.5.0", false), Build::default()),
        [],
        "an older action does not know the slot, and the workflow does not name it"
    );
    let lost = with("1.3.0", false);
    assert_eq!(
        places(&changes(lost, Build::default())),
        [
            "/nodes/first/slot_bindings/footer",
            "/nodes/second/slot_bindings/footer"
        ]
    );
    assert_eq!(
        changes(Build::default(), with("1.5.0", true)),
        ["first", "second"].map(|node| {
            change(
                "SLOT_CHANGED",
                &format!("/nodes/{node}/slot_bindings/footer"),
                "<no-such-slot>",
                "<required-slot>",
            )
        })
    );
}

#[test]
fn a_slot_that_the_workflow_fills_by_name_may_change_its_need() {
    let with = |required| {
        let mut build = Build::default();
        build.slots[1].2 = required;
        build
    };
    assert_eq!(changes(with(true), with(false)), []);
    assert_eq!(changes(with(false), with(true)), []);
}

#[test]
fn a_credential_counts_only_where_the_workflow_depends_on_it() {
    let with = |proxy, needs_proxy| Build {
        proxy,
        needs_proxy,
        ..Build::default()
    };
    assert_eq!(
        changes(with("1.4.0", false), with("2.0.0", false)),
        [],
        "whoever fills the slot of the mailbox decides that, not the workflow"
    );
    assert_eq!(
        changes(with("1.4.0", true), with("2.0.0", true)),
        [change(
            "CREDENTIAL_CHANGED",
            "/components/credentials/mail.proxy",
            "1.x",
            "2.0.0"
        )]
    );
}

#[test]
fn a_node_that_has_begun_needs_the_very_same_version_of_its_action() {
    let newer = Build {
        action: "1.4.1",
        ..Build::default()
    };
    let begun = [node_key!("second")];
    assert_eq!(obstacles(Build::default(), newer.clone(), &[], &[]), []);
    assert_eq!(
        obstacles(Build::default(), Build::default(), &begun, &[]),
        []
    );
    let in_progress = |expected, actual| {
        [change(
            "NODE_IN_PROGRESS",
            "/nodes/second/action_key",
            expected,
            actual,
        )]
    };
    assert_eq!(
        obstacles(Build::default(), newer.clone(), &begun, &[]),
        in_progress("1.4.0", "1.4.1")
    );
    let before = ("mail.send".parse().unwrap(), "1.4.0".parse().unwrap());
    assert_eq!(
        plan(newer.clone()).nodes_changed_since(&plan(Build::default())),
        [
            (node_key!("first"), before.clone()),
            (node_key!("second"), before)
        ]
        .into()
    );
    let started = plan(Build::default());
    assert_eq!(started.nodes_changed_since(&started), [].into());
    assert_eq!(
        obstacles(newer, Build::default(), &begun, &[]),
        in_progress("1.4.1", "1.4.0"),
        "a rollback"
    );
    let other_line = Build {
        action: "2.0.0",
        ..Build::default()
    };
    assert_eq!(
        obstacles(Build::default(), other_line.clone(), &begun, &[]),
        changes(Build::default(), other_line),
        "a new version line says it all"
    );
}

#[test]
fn a_node_that_has_begun_needs_the_very_same_version_of_its_resources() {
    let newer = Build {
        resource: "1.4.1",
        ..Build::default()
    };
    let begun = [node_key!("second")];
    assert_eq!(obstacles(Build::default(), newer.clone(), &[], &[]), []);
    assert_eq!(
        obstacles(Build::default(), newer.clone(), &begun, &[]),
        ["archive", "mailbox"].map(|slot| change(
            "NODE_IN_PROGRESS",
            &format!("/nodes/second/slot_bindings/{slot}"),
            "resource mail.mailbox 1.4.0",
            "resource mail.mailbox 1.4.1",
        ))
    );
    let changed = plan(newer).nodes_changed_since(&plan(Build::default()));
    assert_eq!(
        changed.into_keys().collect::<Vec<_>>(),
        [node_key!("first"), node_key!("second")]
    );
    let credential = Build {
        credential: "1.4.1",
        ..Build::default()
    };
    assert_eq!(
        obstacles(Build::default(), credential, &begun, &[]),
        [],
        "a call is of a stored credential, whatever its version"
    );
}

#[test]
fn a_filled_slot_does_not_get_lost_on_the_way() {
    let mut newer = Build {
        action: "1.5.0",
        ..Build::default()
    };
    newer.slots.push(("footer", Takes::Login, false));
    let filled = [
        (node_key!("first"), "footer"),
        (node_key!("second"), "login"),
    ];
    assert_eq!(obstacles(newer.clone(), newer.clone(), &[], &filled), []);
    assert_eq!(obstacles(newer.clone(), Build::default(), &[], &[]), []);
    assert_eq!(
        obstacles(newer, Build::default(), &[], &filled),
        [change(
            "SLOT_CHANGED",
            "/nodes/first/slot_bindings/footer",
            "credential mail.login",
            "<no-such-slot>",
        )]
    );
}

fn addresses(slots: &[PlanBindingRequirement]) -> Vec<String> {
    slots.iter().map(PlanBindingRequirement::pointer).collect()
}

/// Somebody who repairs a workflow can be told about its slots too, whatever else
/// is wrong with it.
#[test]
fn a_refused_workflow_still_tells_which_slots_it_has() {
    let in_order = [
        "/nodes/first/slot_bindings/archive",
        "/nodes/first/slot_bindings/login",
        "/nodes/first/slot_bindings/mailbox",
        "/nodes/second/slot_bindings/archive",
        "/nodes/second/slot_bindings/login",
        "/nodes/second/slot_bindings/mailbox",
        "/trigger_bindings/new_mail/bindings/inbox",
    ];
    assert_eq!(
        addresses(plan(Build::default()).bindings()),
        in_order,
        "a plan and a refusal use the same addresses"
    );

    // An empty expression in `first`, and a slot in `second` that takes something
    // else than what the node names.
    let mut broken = workflow();
    broken.nodes[0] = broken.nodes[0].clone().with_expression("to", " ");
    broken.nodes[1] = broken.nodes[1]
        .clone()
        .with_credential_binding("mailbox", "Team login");
    broken.trigger_bindings[0].config = serde_json::json!({ "no_such_setting": 1 });
    let error = compile(Build::default(), &broken).expect_err("the workflow is refused");
    let refused: Vec<_> = error
        .diagnostics()
        .iter()
        .map(nebula_error::ActivationDiagnostic::path)
        .collect();
    assert_eq!(
        refused,
        [
            "/nodes/first/parameters/to",
            "/trigger_bindings/new_mail/config/no_such_setting",
            "/nodes/second/slot_bindings/mailbox",
        ]
    );
    let mut told = addresses(error.bindings());
    told.sort();
    let told_apart = in_order
        .into_iter()
        .filter(|place| *place != "/nodes/second/slot_bindings/mailbox")
        .collect::<Vec<_>>();
    assert_eq!(told, told_apart, "one place is not reported twice");
}
