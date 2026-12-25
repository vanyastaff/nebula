//! A node whose parameters were filled in for an older version of its action,
//! on a build that has a newer one.

use std::{cell::RefCell, sync::OnceLock};

use nebula_action::{
    Action, ActionContext, ActionError, ActionFactory, ActionMetadata, ActionResult, ActionUpgrade,
    InstanceFactory, MetadataVersion, StatelessAction, metadata_name,
};
use nebula_core::{ArtifactSetDigest, Dependencies, WorkflowId, WorkflowVersionId, node_key};
use nebula_error::ActivationDiagnostics;
use nebula_metadata::PluginManifest;
use nebula_plugin::{
    FrozenPluginRegistry, NodeActionVersions, NodeUpgradeRefusal, Plugin, PluginRegistry,
    ResolvedPlugin, RuntimeContractVersion,
};
use nebula_schema::{
    HasSchema, Property, Schema, StringField, ValidSchema, ValidationReport, field_key,
};
use nebula_workflow::{NodeDefinition, WorkflowBuilder, WorkflowDefinition};
use pretty_assertions::assert_eq;
use semver::Version;
use serde_json::{Value, json};
use std::sync::Arc;

thread_local! {
    /// The version of the action in the build that a test makes next.
    static VERSION: RefCell<Version> = const { RefCell::new(Version::new(1, 0, 0)) };
}

fn version() -> Version {
    VERSION.with_borrow(Clone::clone)
}

/// `mail.send`. Version 2 has other names for the fields of version 1. Version 3
/// takes any text as `format` and means Markdown by another word.
struct Send;

#[derive(serde::Deserialize)]
struct Letter;

impl HasSchema for Letter {
    fn schema() -> Result<ValidSchema, ValidationReport> {
        let text = |key| Property::string(key);
        let recipients = |field: StringField| {
            Property::list(field_key!("recipients"))
                .item(Property::object(field_key!("recipient")).property(field))
        };
        if version().major == 1 {
            return Schema::builder()
                .property(text(field_key!("subject")).required())
                .property(text(field_key!("format")))
                .property(text(field_key!("password")))
                .property(recipients(text(field_key!("email"))))
                .build();
        }
        let form = Schema::builder().property(
            Property::object(field_key!("message"))
                .property(text(field_key!("title")).required().min_length(3))
                .required(),
        );
        if version().major == 3 {
            return form.property(text(field_key!("format"))).build();
        }
        form.property(
            Property::select(field_key!("format"))
                .option("md", "Markdown")
                .option("text", "Text")
                .required(),
        )
        .property(Property::secret(field_key!("token")))
        .property(recipients(text(field_key!("address"))))
        .build()
    }
}

impl Action for Send {
    const KEY: &'static str = "mail.send";
    type Input = Letter;
    type Output = Value;

    fn metadata() -> ActionMetadata {
        let metadata =
            ActionMetadata::new(metadata_name!("Send"), "Sends a letter").with_version(version());
        if version().major == 3 {
            return metadata.with_upgrade(
                ActionUpgrade::from_version(&MetadataVersion::new(2, 0, 0))
                    .replace_value("/format", [("md", "markdown")])
                    .remove("/preview"),
            );
        }
        if version().major < 2 {
            return metadata;
        }
        metadata.with_upgrade(
            ActionUpgrade::from_version(&MetadataVersion::new(1, 0, 0))
                .move_value("/subject", "/message/title")
                .move_value("/recipients/*/email", "/recipients/*/address")
                .move_value("/password", "/token")
                .replace_value("/format", [("markdown", "md")])
                .set_missing("/format", "text"),
        )
    }

    fn dependencies() -> &'static Dependencies {
        static DEPENDENCIES: OnceLock<Dependencies> = OnceLock::new();
        DEPENDENCIES.get_or_init(Dependencies::new)
    }
}

impl StatelessAction for Send {
    async fn execute(
        &self,
        _: Letter,
        _: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<Value>, ActionError> {
        Ok(ActionResult::success(Value::Null))
    }
}

#[derive(Debug)]
struct Mail(PluginManifest);

impl Plugin for Mail {
    fn manifest(&self) -> &PluginManifest {
        &self.0
    }

    fn actions(&self) -> Vec<Arc<dyn ActionFactory>> {
        vec![Arc::new(InstanceFactory::new(Send).expect("action admits"))]
    }
}

/// A build with this version of the action.
fn build(major: u64, minor: u64) -> FrozenPluginRegistry {
    VERSION.set(Version::new(major, minor, 0));
    let manifest = PluginManifest::builder("mail", "Mail").build();
    let mut plugins = PluginRegistry::new();
    let mail = ResolvedPlugin::from(Mail(manifest.expect("manifest"))).expect("plugin resolves");
    plugins.register(Arc::new(mail)).expect("plugin registers");
    plugins
        .freeze(
            ArtifactSetDigest::from_bytes([1; 32]),
            RuntimeContractVersion::current(),
        )
        .expect("registry freezes")
}

fn node(parameters: Value) -> NodeDefinition {
    let mut node = NodeDefinition::new(node_key!("send"), "Send", "mail", "send").expect("node");
    node.parameters = serde_json::from_value(parameters).expect("parameters");
    node
}

fn workflow(node: NodeDefinition) -> WorkflowDefinition {
    WorkflowBuilder::new("Letters")
        .id(WorkflowId::from_bytes([1; 16]))
        .add_node(node)
        .build()
        .expect("workflow")
}

/// What the plan of a workflow with this node says about it on version `1.minor`.
fn activated(node: NodeDefinition, minor: u64) -> NodeActionVersions {
    build(1, minor)
        .compile_graph_v1(WorkflowVersionId::from_bytes([2; 16]), &workflow(node))
        .expect("workflow compiles")
        .node_action_versions()
}

fn letter() -> NodeDefinition {
    node(json!({
        "data": {"subject": null, "format": "markdown", "recipients": [{"email": "anna@example.com"}, {"email": null}]},
        "sources": [
            {"kind": "expression", "path": "/recipients/1/email", "text": "$input.email"},
            {"kind": "template", "path": "/subject", "text": "Order {{ $input.id }}"}
        ]
    }))
}

fn nobody() -> NodeActionVersions {
    NodeActionVersions::default()
}

fn paths(diagnostics: &[nebula_error::ActivationDiagnostic]) -> Vec<(&str, Option<&str>)> {
    diagnostics
        .iter()
        .map(|it| (it.path(), it.rule().map(nebula_error::DiagnosticRule::code)))
        .collect()
}

#[test]
fn an_activated_node_goes_from_the_version_of_its_plan_to_the_one_of_the_build() {
    let plan = activated(letter(), 3);
    let build = build(2, 1);
    let upgrade = build.upgrade_node(&letter(), None, &plan).expect("a way");

    assert_eq!(upgrade.action_key.as_str(), "mail.send");
    assert_eq!(upgrade.from, Version::new(1, 3, 0));
    assert_eq!(upgrade.to, Version::new(2, 1, 0));
    assert_eq!(paths(&upgrade.diagnostics), []);

    let mut stored = serde_json::to_value(letter()).unwrap();
    stored["note"] = json!("a field of an editor");
    let before = stored.clone();
    upgrade.write_to(&mut stored).unwrap();
    assert_eq!(
        stored["parameters"],
        json!({
            "data": {"message": {"title": null}, "format": "md", "recipients": [{"address": "anna@example.com"}, {"address": null}]},
            "sources": [
                {"kind": "template", "path": "/message/title", "text": "Order {{ $input.id }}"},
                {"kind": "expression", "path": "/recipients/1/address", "text": "$input.email"}
            ]
        })
    );
    assert_eq!(stored["form_version"], "2.1.0");
    for (field, value) in before.as_object().unwrap() {
        if field != "parameters" {
            assert_eq!(&stored[field], value, "{field}");
        }
    }

    // The node says it itself now, so the plan of the older build does not count.
    let document = json!({"nodes": [stored]});
    assert_eq!(build.outdated_nodes(&document, &plan), []);
    let moved: NodeDefinition = serde_json::from_str(&document["nodes"][0].to_string()).unwrap();
    let again = build.upgrade_node(&moved, None, &plan).unwrap();
    assert_eq!(
        (again.changes, &again.parameters),
        (vec![], &moved.parameters)
    );
    build
        .compile_graph_v1(WorkflowVersionId::new(), &workflow(moved))
        .expect("the moved workflow fits the build");
}

/// Each of them knows less than the one before it.
#[test]
fn the_caller_the_node_the_plan_and_the_pin_say_which_version_it_was() {
    let build = build(2, 0);
    let from = |node: &NodeDefinition, named: Option<&Version>, plan: &NodeActionVersions| {
        let upgrade = build.upgrade_node(node, named, plan);
        upgrade.map(|it| it.from.to_string()).unwrap_or_default()
    };
    let plan = activated(letter(), 4);
    let mut node = letter();
    assert_eq!(from(&node, None, &nobody()), "");
    node.interface_version = Some(Version::new(1, 5, 0));
    assert_eq!(from(&node, None, &nobody()), "1.5.0");
    assert_eq!(from(&node, None, &plan), "1.4.0");
    node.form_version = Some(Version::new(1, 3, 0));
    assert_eq!(from(&node, None, &plan), "1.3.0");
    assert_eq!(from(&node, Some(&Version::new(1, 2, 0)), &plan), "1.2.0");

    // The list of outdated nodes finds it in the same places.
    let document = |node: &NodeDefinition| json!({"nodes": [node]});
    let listed = build.outdated_nodes(&document(&node), &plan);
    assert_eq!(listed[0].from, Version::new(1, 3, 0));
    let listed = build.outdated_nodes(&document(&letter()), &plan);
    assert_eq!(listed[0].from, Version::new(1, 4, 0));
    assert_eq!(build.outdated_nodes(&document(&letter()), &nobody()), []);
}

#[test]
fn a_plan_says_nothing_about_a_node_that_has_another_action_now() {
    let plan = activated(letter(), 0);
    let build = build(2, 0);
    let mut other = letter();
    other.id = node_key!("other");
    let refused = build.upgrade_node(&other, None, &plan).unwrap_err();
    assert!(matches!(
        refused.reason(),
        NodeUpgradeRefusal::VersionUnknown
    ));
}

#[test]
fn a_pin_of_the_older_line_moves_along_and_another_one_stays() {
    let build = build(2, 0);
    let pinned = |pin: Option<&str>| {
        let mut node = letter();
        node.interface_version = pin.map(|pin| pin.parse().unwrap());
        let from = Version::new(1, 0, 0);
        let upgrade = build.upgrade_node(&node, Some(&from), &nobody()).unwrap();
        let mut stored = serde_json::to_value(node).unwrap();
        upgrade.write_to(&mut stored).unwrap();
        stored["interface_version"].clone()
    };
    assert_eq!(pinned(Some("1.0.0")), "2.0.0");
    assert_eq!(pinned(Some("2.4.0")), "2.4.0");
    assert_eq!(pinned(None), Value::Null);
}

#[test]
fn the_new_form_says_what_is_left_to_do_and_a_disabled_node_is_looked_at_too() {
    let build = build(2, 0);
    let mut node = node(json!({"data": {"subject": "Hi", "format": "html", "color": "red"}}));
    node.enabled = false;
    let upgrade = build
        .upgrade_node(&node, Some(&Version::new(1, 0, 0)), &nobody())
        .unwrap();
    assert_eq!(
        serde_json::to_value(&upgrade.changes).unwrap(),
        json!([{"op": "move", "from": "/subject", "to": "/message/title"}])
    );
    assert_eq!(
        paths(&upgrade.diagnostics),
        [("/nodes/send/parameters/color", Some("field.not_found"))]
    );
    node.parameters =
        serde_json::from_value(json!({"data": {"subject": "Hi", "format": "html"}})).unwrap();
    let upgrade = build
        .upgrade_node(&node, Some(&Version::new(1, 0, 0)), &nobody())
        .unwrap();
    assert_eq!(
        paths(&upgrade.diagnostics),
        [
            ("/nodes/send/parameters/format", Some("option.invalid")),
            ("/nodes/send/parameters/message/title", Some("min_length")),
        ]
    );
}

/// The older form had plain text there. A workflow that writes a secret down is
/// not saved, so the upgrade has to let go of it, and to say so.
#[test]
fn a_text_in_a_field_that_became_a_secret_goes_away() {
    let build = build(2, 0);
    let node = node(json!({"data": {"subject": "Hello", "password": "hunter2"}}));
    let upgrade = build
        .upgrade_node(&node, Some(&Version::new(1, 0, 0)), &nobody())
        .unwrap();
    assert_eq!(
        serde_json::to_value(&upgrade.changes).unwrap(),
        json!([
            {"op": "move", "from": "/subject", "to": "/message/title"},
            {"op": "move", "from": "/password", "to": "/token"},
            {"op": "set_missing", "path": "/format"},
            {"op": "drop_secret", "path": "/token"}
        ])
    );
    assert!(!format!("{upgrade:?}").contains("hunter2"));
    let mut stored = serde_json::to_value(&node).unwrap();
    upgrade.write_to(&mut stored).unwrap();
    build
        .refuse_plain_secrets(&json!({"nodes": [stored]}))
        .expect("the moved node can be saved");
}

/// The steps are for another version. A secret in such a node was there before.
#[test]
fn a_node_on_this_version_line_stays_as_it_is_with_a_secret_in_it() {
    let build = build(2, 1);
    let parameters =
        json!({"data": {"message": {"title": "Hello"}, "format": "md", "token": "hunter2"}});
    let mut node = node(parameters);
    node.form_version = Some(Version::new(2, 0, 0));
    let upgrade = build.upgrade_node(&node, None, &nobody()).unwrap();
    assert_eq!(upgrade.changes, []);
    assert_eq!(upgrade.parameters, node.parameters);
    let told: Vec<_> = upgrade
        .diagnostics
        .iter()
        .map(nebula_error::ActivationDiagnostic::path)
        .collect();
    assert_eq!(told, ["/nodes/send/parameters/token"]);
    let mut stored = serde_json::to_value(&node).unwrap();
    assert!(!upgrade.write_to(&mut stored).unwrap());
}

/// A person has filled in the newer form with an editor that does not write the
/// version, and the activated plan still says the older one.
#[test]
fn a_named_version_of_this_line_is_noted_in_a_node_that_says_none() {
    let build = build(2, 1);
    let mut node = node(json!({"data": {"message": {"title": "Hello"}, "format": "md"}}));
    let named = Version::new(2, 0, 0);
    let plan = activated(letter(), 3);
    let upgrade = build.upgrade_node(&node, Some(&named), &plan).unwrap();
    assert_eq!(upgrade.changes, []);
    let mut stored = serde_json::to_value(&node).unwrap();
    assert!(upgrade.write_to(&mut stored).unwrap());
    node.form_version = Some(Version::new(2, 1, 0));
    assert_eq!(stored, serde_json::to_value(&node).unwrap());
    assert!(!upgrade.write_to(&mut stored).unwrap());
}

/// Without parameters the input of a node is what the previous node sends. The
/// steps cannot reach that, so a person has to look.
#[test]
fn a_node_that_takes_its_input_from_the_previous_one_says_so() {
    let changes = |build: &FrozenPluginRegistry, from: u64, parameters: Value| {
        let from = Version::new(from, 0, 0);
        let upgrade = build.upgrade_node(&node(parameters), Some(&from), &nobody());
        serde_json::to_value(upgrade.unwrap().changes).unwrap()
    };
    assert_eq!(
        changes(&build(2, 0), 1, json!({})),
        json!([{"op": "takes_input"}])
    );
    // It had a parameter, and that one is gone.
    assert_eq!(
        changes(&build(3, 0), 2, json!({"data": {"preview": true}})),
        json!([{"op": "remove", "path": "/preview"}, {"op": "takes_input"}])
    );
}

#[test]
fn an_activation_keeps_an_older_version_as_long_as_its_steps_would_do_something() {
    let build = build(3, 0);
    let form_version = |format: &str, older: Option<&str>| {
        let mut node = node(json!({"data": {"message": {"title": "Hello"}, "format": format}}));
        node.form_version = older.map(|version| version.parse().unwrap());
        let mut disabled = node.clone().disabled();
        disabled.id = node_key!("off");
        let mut workflow = workflow(node);
        workflow.nodes.push(disabled.clone());
        let plan = build
            .compile_graph_v1(WorkflowVersionId::new(), &workflow)
            .expect("the form takes the parameters");
        build.write_form_versions(&plan, &mut workflow);
        assert_eq!(workflow.nodes[1], disabled);
        let version = workflow.nodes[0].form_version.clone();
        let listed = build.outdated_nodes(
            &serde_json::to_value(&workflow).unwrap(),
            &plan.node_action_versions(),
        );
        let is_listed = listed.iter().any(|it| it.node == "send");
        (version.unwrap().to_string(), is_listed)
    };
    let written = |version: &str, is_listed| (version.to_owned(), is_listed);
    // `md` means nothing to version 3, and its form does not say so.
    assert_eq!(form_version("md", Some("2.1.0")), written("2.1.0", true));
    assert_eq!(form_version("text", Some("2.1.0")), written("3.0.0", false));
    assert_eq!(form_version("md", None), written("3.0.0", false));
    // The action says nothing about these, and a person has filled in the form.
    assert_eq!(form_version("md", Some("1.0.0")), written("3.0.0", false));
    assert_eq!(form_version("md", Some("4.0.0")), written("3.0.0", false));
    assert_eq!(form_version("md", Some("3.0.0")), written("3.0.0", false));
}

/// The nodes get what only the plan of an older activation knows.
#[test]
fn a_document_takes_the_versions_of_its_plan_along() {
    let plan = activated(letter(), 4);
    let entry =
        |id: &str, action: &str| json!({"id": id, "plugin_key": "mail", "action_key": action});
    let mut document = json!({"nodes": [
        entry("send", "send"),
        entry("send", "mail.send"),
        entry("send", "receive"),
        entry("other", "send"),
        {"id": "send", "plugin_key": "mail", "action_key": "send", "form_version": "2.0.0"},
        {"id": "unfinished"},
        7
    ]});
    let mut expected = document.clone();
    expected["nodes"][0]["form_version"] = json!("1.4.0");
    expected["nodes"][1]["form_version"] = json!("1.4.0");
    plan.note_in(&mut document);
    assert_eq!(document, expected);

    let mut empty = json!({});
    plan.note_in(&mut empty);
    assert_eq!(empty, json!({}));
}

#[test]
fn a_node_without_a_way_is_refused_with_a_reason() {
    let refused = |build: &FrozenPluginRegistry, node: &NodeDefinition, from: Option<Version>| {
        let error = build
            .upgrade_node(node, from.as_ref(), &nobody())
            .unwrap_err();
        let diagnostics = error.activation_diagnostics();
        let [only] = diagnostics.as_slice() else {
            panic!("one reason: {diagnostics:?}");
        };
        [only.code(), only.path(), only.expected(), only.actual()].map(ToOwned::to_owned)
    };
    let form = "/nodes/send/form_version";
    let newer = build(2, 0);
    assert_eq!(
        refused(&newer, &letter(), None),
        [
            "PLUGIN_NODE_UPGRADE:VERSION_UNKNOWN",
            form,
            "<version-of-the-form>",
            "<missing>"
        ]
    );
    assert_eq!(
        refused(&newer, &letter(), Some(Version::new(0, 9, 0))),
        ["PLUGIN_NODE_UPGRADE:NOT_DESCRIBED", form, "1.x", "0.9.0"]
    );
    let mut unknown = letter();
    unknown.action_key = "receive".parse().unwrap();
    assert_eq!(
        refused(&newer, &unknown, Some(Version::new(1, 0, 0))),
        [
            "PLUGIN_NODE_UPGRADE:MISSING_ACTION",
            "/nodes/send/action_key",
            "<registered-action>",
            "receive"
        ]
    );
    let older = build(1, 0);
    assert_eq!(
        refused(&older, &letter(), Some(Version::new(2, 0, 0))),
        [
            "PLUGIN_NODE_UPGRADE:INSTALLED_IS_OLDER",
            form,
            "1.x",
            "2.0.0"
        ]
    );
}

#[test]
fn a_draft_lists_the_nodes_of_another_version_line() {
    let build = build(2, 1);
    let node = |id: &str, action: &str, version: &str| json!({"id": id, "plugin_key": "mail", "action_key": action, "form_version": version});
    let document = json!({"nodes": [
        node("old", "send", "1.2.0"),
        node("older", "mail.send", "0.4.0"),
        node("newer", "send", "3.0.0"),
        node("current", "send", "2.0.0"),
        node("gone", "receive", "1.0.0"),
        node("broken", "send", "one"),
        {"id": "unfinished"},
        7
    ]});
    let listed = build.outdated_nodes(&document, &nobody());
    let listed: Vec<_> = listed
        .iter()
        .map(|it| {
            assert_eq!(it.action_key.as_str(), "mail.send");
            assert_eq!(it.to, Version::new(2, 1, 0));
            (it.node.as_str(), it.from.to_string(), it.can_upgrade)
        })
        .collect();
    assert_eq!(
        listed,
        [
            ("old", "1.2.0".to_owned(), true),
            ("older", "0.4.0".to_owned(), false),
            ("newer", "3.0.0".to_owned(), false),
        ]
    );
}

/// The version of the form is a note for the editor. It changes no plan, so
/// builds that know nothing of it read the same.
#[test]
fn the_version_of_the_form_does_not_change_the_plan() {
    let build = build(1, 0);
    let plan = |node| {
        let id = WorkflowVersionId::from_bytes([3; 16]);
        build.compile_graph_v1(id, &workflow(node)).unwrap().id()
    };
    let mut noted = letter();
    noted.form_version = Some(Version::new(9, 0, 0));
    assert_eq!(plan(noted), plan(letter()));
}
