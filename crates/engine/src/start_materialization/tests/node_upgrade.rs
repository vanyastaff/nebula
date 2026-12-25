//! Moving the nodes of a workflow that another build activated.

use nebula_plugin::{NodeActionVersions, NodeUpgradeRefusal, OutdatedNode};
use nebula_storage_port::dto::WorkflowVersionRecord;
use semver::Version;

use super::{
    another_build::{SharedCatalog, build, published, service},
    *,
};
use crate::NodeUpgradeFailure;

/// A build whose `start.run` calls `note` what the 1.x versions called `memo`.
fn build_with_note(digest: u8) -> Arc<FrozenPluginRegistry> {
    RUN_HELP_BYTES.set(1);
    RUN_KNOWS_MEMO.set(true);
    build(digest, "2.1.0")
}

/// The published version as a server before 0.47 stored it.
async fn activated_by_an_older_server(fixture: &Fixture) -> WorkflowVersionRecord {
    let mut version = published(fixture).await;
    for node in version.definition["nodes"].as_array_mut().unwrap() {
        node.as_object_mut().unwrap().remove("form_version");
    }
    version
}

fn node_with_memo() -> NodeDefinition {
    NodeDefinition::new(node_key!("run"), "Run", "start", "run")
        .unwrap()
        .with_parameter("memo", "hello")
}

#[tokio::test]
async fn a_node_of_an_older_activation_has_the_version_of_its_plan() {
    let fixture = Fixture::new().await;
    let catalog = Arc::new(SharedCatalog::of(&fixture));
    let on_new = service(&fixture, &build_with_note(0x58), &catalog);
    let version = activated_by_an_older_server(&fixture).await;

    let outdated = on_new
        .outdated_nodes(&version.definition, version.activation)
        .await
        .unwrap();
    let [
        OutdatedNode {
            node,
            from,
            to,
            can_upgrade,
            ..
        },
    ] = outdated.as_slice()
    else {
        panic!("expected one node, got {outdated:?}");
    };
    assert_eq!((node.as_str(), *can_upgrade), ("run", true));
    assert_eq!((from, to), (&Version::new(1, 0, 0), &Version::new(2, 1, 0)));

    // The answer is remembered: the plan never changes.
    *catalog.lost.lock() = version.activation.map(|it| it.revisions().plan());
    let upgrade = on_new
        .upgrade_node(&node_with_memo(), None, version.activation)
        .await
        .unwrap();
    assert_eq!(upgrade.from, Version::new(1, 0, 0));
    let parameters = serde_json::to_value(&upgrade.parameters).unwrap();
    assert_eq!(parameters["data"], serde_json::json!({ "note": "hello" }));
}

#[tokio::test]
async fn an_activation_says_the_versions_without_its_plan() {
    let fixture = Fixture::new().await;
    let catalog = Arc::new(SharedCatalog::of(&fixture));
    let on_new = service(&fixture, &build_with_note(0x58), &catalog);
    let version = published(&fixture).await;
    *catalog.lost.lock() = version.activation.map(|it| it.revisions().plan());
    let outdated = on_new
        .outdated_nodes(&version.definition, version.activation)
        .await
        .unwrap();
    assert_eq!(outdated.len(), 1);
    // Neither does a version that the caller names need it.
    let from = Version::new(1, 0, 0);
    on_new
        .upgrade_node(&node_with_memo(), Some(&from), version.activation)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_plan_that_is_away_is_not_an_unknown_version() {
    let fixture = Fixture::new().await;
    let catalog = Arc::new(SharedCatalog::of(&fixture));
    let on_new = service(&fixture, &build_with_note(0x58), &catalog);
    let version = activated_by_an_older_server(&fixture).await;
    *catalog.lost.lock() = version.activation.map(|it| it.revisions().plan());
    let error = on_new
        .outdated_nodes(&version.definition, version.activation)
        .await
        .unwrap_err();
    assert!(matches!(error, WorkflowStartError::RevisionUnavailable(_)));
    let error = on_new
        .upgrade_node(&node_with_memo(), None, version.activation)
        .await
        .unwrap_err();
    assert!(matches!(error, NodeUpgradeFailure::Unavailable(_)));

    // It is asked again as soon as it is back.
    *catalog.lost.lock() = None;
    on_new
        .upgrade_node(&node_with_memo(), None, version.activation)
        .await
        .unwrap();
}

/// Turning a workflow off must not fail because of a note.
#[tokio::test]
async fn a_document_gets_the_versions_of_the_plan_or_stays_as_it_is() {
    let fixture = Fixture::new().await;
    let catalog = Arc::new(SharedCatalog::of(&fixture));
    let on_new = service(&fixture, &build_with_note(0x58), &catalog);
    let version = activated_by_an_older_server(&fixture).await;
    let mut document = version.definition.clone();

    on_new.note_form_versions(&mut document, None).await;
    assert_eq!(document, version.definition);
    *catalog.lost.lock() = version.activation.map(|it| it.revisions().plan());
    let note = on_new.note_form_versions(&mut document, version.activation);
    note.await;
    assert_eq!(document, version.definition);

    *catalog.lost.lock() = None;
    let note = on_new.note_form_versions(&mut document, version.activation);
    note.await;
    assert_eq!(document["nodes"][0]["form_version"], "1.0.0");
}

#[tokio::test]
async fn a_plan_of_a_later_format_leaves_the_version_to_a_person() {
    let fixture = Fixture::new().await;
    let catalog = Arc::new(SharedCatalog::rewritten(&fixture, |plan| {
        plan["compiler_version"] = u16::MAX.into();
    }));
    let on_new = service(&fixture, &build_with_note(0x58), &catalog);
    let version = activated_by_an_older_server(&fixture).await;
    let outdated = on_new
        .outdated_nodes(&version.definition, version.activation)
        .await
        .unwrap();
    assert!(outdated.is_empty(), "{outdated:?}");
    let error = on_new
        .upgrade_node(&node_with_memo(), None, version.activation)
        .await
        .unwrap_err();
    let NodeUpgradeFailure::Refused(error) = error else {
        panic!("expected a refusal, got {error:?}");
    };
    assert!(matches!(error.reason(), NodeUpgradeRefusal::VersionUnknown));
}

#[test]
fn a_draft_without_an_activation_knows_only_what_its_nodes_say() {
    let registry = build_with_note(0x58);
    let mut document = serde_json::json!({ "nodes": [{
        "id": "run", "plugin_key": "start", "action_key": "run", "parameters": {},
    }]});
    let nothing = NodeActionVersions::default();
    assert!(registry.outdated_nodes(&document, &nothing).is_empty());
    document["nodes"][0]["form_version"] = "1.4.0".into();
    assert_eq!(registry.outdated_nodes(&document, &nothing).len(), 1);
}
