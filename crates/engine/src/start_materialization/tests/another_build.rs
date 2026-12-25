//! Starting a workflow on a build that did not activate it.

use std::sync::atomic::{AtomicUsize, Ordering};

use nebula_core::ExecutablePlanRevisionId;
use nebula_error::ActivationDiagnostics;
use nebula_plugin::WorkerFlavorContext;
use nebula_storage::InMemoryPlanFlavorCatalog;
use nebula_storage_port::{
    PlanFlavorCatalog, PlanFlavorCatalogWriter, PlanFlavorRevisionRecord, PlanFlavorRevisionTarget,
    RevisionCatalogError, RevisionInsertOutcome, RevisionRecordBytes, dto::WorkflowVersionRecord,
};
use parking_lot::Mutex;

use super::*;

/// The deployment's catalog, with what happens to it between two builds.
#[derive(Debug)]
pub(super) struct SharedCatalog {
    inner: InMemoryPlanFlavorCatalog,
    inserts: AtomicUsize,
    /// Why nothing can be inserted now.
    pub(super) refusal: Mutex<Option<RevisionCatalogError>>,
    /// A plan that is gone until somebody inserts it again.
    pub(super) lost: Mutex<Option<ExecutablePlanRevisionId>>,
    /// What a build with another format writes differently into a plan.
    rewrite: fn(&mut Value),
}

impl SharedCatalog {
    pub(super) fn of(fixture: &Fixture) -> Self {
        Self {
            inner: fixture.executions.plan_flavor_catalog(),
            inserts: AtomicUsize::new(0),
            refusal: Mutex::new(None),
            lost: Mutex::new(None),
            rewrite: |_| {},
        }
    }

    /// The same catalog, with what a build of another format writes.
    pub(super) fn rewritten(fixture: &Fixture, rewrite: fn(&mut Value)) -> Self {
        Self {
            rewrite,
            ..Self::of(fixture)
        }
    }

    pub(super) fn inserts(&self) -> usize {
        self.inserts.load(Ordering::Relaxed)
    }
}

#[async_trait::async_trait]
impl PlanFlavorCatalog for SharedCatalog {
    async fn load_exact(
        &self,
        ids: PlanFlavorRevisionIds,
    ) -> Result<PlanFlavorRevisionRecord, RevisionCatalogError> {
        if *self.lost.lock() == Some(ids.plan()) {
            return Err(RevisionCatalogError::PlanUnavailable {
                plan_id: ids.plan(),
            });
        }
        let stored = self.inner.load_exact(ids).await?;
        let mut plan: Value = serde_json::from_slice(stored.plan_bytes()).unwrap();
        (self.rewrite)(&mut plan);
        Ok(PlanFlavorRevisionRecord::graph_v1_json(
            ids.plan(),
            RevisionRecordBytes::try_from_vec(serde_json::to_vec(&plan).unwrap()).unwrap(),
            stored.worker_flavor().clone(),
        ))
    }
}

#[async_trait::async_trait]
impl PlanFlavorCatalogWriter for SharedCatalog {
    async fn insert(
        &self,
        record: &PlanFlavorRevisionRecord,
    ) -> Result<RevisionInsertOutcome, RevisionCatalogError> {
        self.inserts.fetch_add(1, Ordering::Relaxed);
        if let Some(refusal) = *self.refusal.lock() {
            return Err(refusal);
        }
        *self.lost.lock() = None;
        self.inner.insert(record).await
    }
}

/// A build with `start.run` in `version`.
pub(super) fn build(digest: u8, version: &'static str) -> Arc<FrozenPluginRegistry> {
    RUN_VERSION.set(version);
    frozen_from(digest, false)
}

pub(super) fn service(
    fixture: &Fixture,
    registry: &Arc<FrozenPluginRegistry>,
    catalog: &Arc<SharedCatalog>,
) -> WorkflowStartService {
    fixture.service_on(registry.clone(), catalog.clone(), catalog.clone())
}

pub(super) async fn start(
    fixture: &Fixture,
    service: &WorkflowStartService,
) -> Result<WorkflowStartReceipt, WorkflowStartError> {
    service
        .start(&fixture.scope, fixture.definition.id, None, None, None)
        .await
}

async fn queued(fixture: &Fixture) -> usize {
    InMemoryControlQueue::new(&fixture.executions)
        .claim_pending(&[7; 16], 100)
        .await
        .unwrap()
        .len()
}

/// Where somebody has to look before the activated version starts, if anywhere.
async fn check(
    fixture: &Fixture,
    service: &WorkflowStartService,
) -> Result<Vec<String>, WorkflowStartError> {
    let version = published(fixture).await;
    let places = service
        .check_activated(version.activation.unwrap(), &version.definition)
        .await?;
    Ok(places.iter().map(|it| it.path().to_owned()).collect())
}

pub(super) async fn published(fixture: &Fixture) -> WorkflowVersionRecord {
    let id = fixture.definition.id.to_string();
    let version = fixture.versions.get_published(&fixture.scope, &id).await;
    version.unwrap().unwrap()
}

/// Codes and places of an error that asks somebody to look at the workflow.
fn places(error: &WorkflowStartError) -> Vec<(String, String)> {
    let WorkflowStartError::IncompatibleBuild(reason) = error else {
        panic!("expected an incompatible build, got {error:?}");
    };
    reason
        .activation_diagnostics()
        .iter()
        .map(|entry| (entry.code().to_owned(), entry.path().to_owned()))
        .collect()
}

#[tokio::test]
async fn an_active_workflow_starts_on_both_builds_of_an_upgrade() {
    let fixture = Fixture::new().await;
    let catalog = Arc::new(SharedCatalog::of(&fixture));
    let old = fixture.registry.clone();
    let new = build(0x58, "1.3.0");
    let on_old = service(&fixture, &old, &catalog);
    let on_new = service(&fixture, &new, &catalog);

    let before = start(&fixture, &on_old).await.unwrap();
    let after = start(&fixture, &on_new).await.unwrap();
    let rolled_back = start(&fixture, &on_old).await.unwrap();

    for (receipt, registry) in [(&before, &old), (&after, &new), (&rolled_back, &old)] {
        assert_eq!(
            receipt.bundle().worker_flavor_revision_id(),
            WorkerFlavorContext::from_registry(registry).revision_id(),
            "a run belongs to the build that started it"
        );
        assert_eq!(
            receipt.state().executable_plan_revision_id,
            Some(receipt.bundle().executable_plan_revision_id())
        );
        assert_eq!(receipt.state().workflow_version_number, Some(2));
    }
    assert_ne!(
        before.bundle().executable_plan_revision_id(),
        after.bundle().executable_plan_revision_id()
    );
    assert_eq!(
        before.bundle().executable_plan_revision_id(),
        rolled_back.bundle().executable_plan_revision_id()
    );
    // The worker of the new build loads what the start has recorded.
    PlanFlavorRevisionLoader::new(catalog)
        .load_exact(
            PlanFlavorRevisionIds::new(
                after.bundle().executable_plan_revision_id(),
                after.bundle().worker_flavor_revision_id(),
            ),
            new,
        )
        .await
        .unwrap();
    assert_eq!(queued(&fixture).await, 3);
}

#[tokio::test]
async fn a_build_installs_its_plan_of_a_workflow_once() {
    let fixture = Fixture::new().await;
    let catalog = Arc::new(SharedCatalog::of(&fixture));
    let on_new = service(&fixture, &build(0x58, "1.0.0"), &catalog);
    let first = start(&fixture, &on_new).await.unwrap();
    let second = start(&fixture, &on_new).await.unwrap();
    assert_eq!(
        first.bundle().executable_plan_revision_id(),
        second.bundle().executable_plan_revision_id()
    );
    assert_eq!(catalog.inserts(), 1);

    // Another process of the same build arrives at the same plan.
    let on_replica = service(&fixture, &build(0x58, "1.0.0"), &catalog);
    let third = start(&fixture, &on_replica).await.unwrap();
    assert_eq!(
        first.bundle().executable_plan_revision_id(),
        third.bundle().executable_plan_revision_id()
    );
}

#[tokio::test]
async fn a_new_activation_replaces_what_the_build_remembers() {
    let fixture = Fixture::new().await;
    let catalog = Arc::new(SharedCatalog::of(&fixture));
    let on_new = service(&fixture, &build(0x58, "1.0.0"), &catalog);
    let first = start(&fixture, &on_new).await.unwrap();
    fixture
        .activation()
        .activate(
            &fixture.scope,
            fixture.definition.id,
            2,
            fixture.definition.clone(),
        )
        .await
        .unwrap();
    let second = start(&fixture, &on_new).await.unwrap();
    assert_eq!(first.state().workflow_version_number, Some(2));
    assert_eq!(second.state().workflow_version_number, Some(3));
    assert_ne!(
        first.bundle().executable_plan_revision_id(),
        second.bundle().executable_plan_revision_id(),
        "a plan belongs to one workflow version"
    );
}

#[tokio::test]
async fn a_changed_component_asks_for_a_new_activation() {
    let fixture = Fixture::new().await;
    let catalog = Arc::new(SharedCatalog::of(&fixture));
    let new = build(0x58, "2.0.0");
    let on_new = service(&fixture, &new, &catalog);

    let error = start(&fixture, &on_new).await.unwrap_err();
    assert_eq!(error.code(), "WORKFLOW_START:INCOMPATIBLE_BUILD");
    assert_eq!(
        places(&error),
        [(
            "PLUGIN_PLAN_SUCCESSION:ACTION_CHANGED".to_owned(),
            "/nodes/run/action_key".to_owned()
        )]
    );
    assert_eq!(catalog.inserts(), 0);
    assert_eq!(queued(&fixture).await, 0);

    WorkflowActivationService::new(
        fixture.workflows.clone(),
        fixture.versions.clone(),
        new,
        PlanFlavorRevisionInstaller::new(catalog),
        Arc::new(FixedClock),
    )
    .activate(
        &fixture.scope,
        fixture.definition.id,
        2,
        fixture.definition.clone(),
    )
    .await
    .unwrap();
    start(&fixture, &on_new).await.unwrap();
    assert_eq!(queued(&fixture).await, 1);
}

#[tokio::test]
async fn a_build_without_the_action_names_the_node() {
    let definition = WorkflowBuilder::new("Removed action")
        .add_node(
            NodeDefinition::new(node_key!("bound"), "Bound", "start", "resource_bound")
                .unwrap()
                .with_resource_binding("client", "primary"),
        )
        .build()
        .unwrap();
    let fixture = Fixture::new_with(frozen_with_resource_bound_action(), definition).await;
    let catalog = Arc::new(SharedCatalog::of(&fixture));
    let error = start(
        &fixture,
        &service(&fixture, &build(0x58, "1.0.0"), &catalog),
    )
    .await
    .unwrap_err();
    let places = places(&error);
    assert!(
        places
            .iter()
            .any(|(_, path)| path.starts_with("/nodes/bound")),
        "{places:?}"
    );
    assert_eq!(queued(&fixture).await, 0);
}

#[tokio::test]
async fn builds_that_share_a_digest_are_told_apart_by_their_contracts() {
    // The digest and the versions are the same, so the identity of the worker
    // flavor is too, and only the plan shows that the action is not the same.
    RUN_HAS_REPORT.set(true);
    let fixture = Fixture::new().await;
    let catalog = Arc::new(SharedCatalog::of(&fixture));
    let new = |has_report| {
        RUN_HAS_REPORT.set(has_report);
        build(0x57, "1.0.0")
    };
    let without = new(false);
    assert_eq!(
        WorkerFlavorContext::from_registry(&without).revision_id(),
        WorkerFlavorContext::from_registry(&fixture.registry).revision_id()
    );
    start(&fixture, &service(&fixture, &without, &catalog))
        .await
        .unwrap();
    assert_eq!(catalog.inserts(), 1);
    start(&fixture, &service(&fixture, &new(true), &catalog))
        .await
        .unwrap();
    assert_eq!(catalog.inserts(), 1);
}

fn has_unsupported_format(error: &WorkflowStartError) -> bool {
    places(error)
        == [(
            "WORKFLOW_START:UNSUPPORTED_FORMAT".to_owned(),
            "/workflow".to_owned(),
        )]
}

#[tokio::test]
async fn a_plan_in_a_format_of_another_build_asks_for_a_new_activation() {
    let fixture = Fixture::new().await;
    let catalog = Arc::new(SharedCatalog {
        rewrite: |plan| plan["compiler_version"] = u16::MAX.into(),
        ..SharedCatalog::of(&fixture)
    });
    for digest in [0x57, 0x58] {
        let on_build = service(&fixture, &build(digest, "1.0.0"), &catalog);
        let error = start(&fixture, &on_build).await.unwrap_err();
        assert!(has_unsupported_format(&error));
    }
    assert_eq!(catalog.inserts(), 0);
    assert_eq!(queued(&fixture).await, 0);
}

#[tokio::test]
async fn a_plan_with_parts_that_a_later_build_added_asks_for_a_new_activation() {
    // The format keeps its number when it gains a kind of field or a member.
    let additions: [fn(&mut Value); 3] = [
        |plan| {
            plan["content"]["actions"][0]["input_schema"]["schema"]["fields"] =
                serde_json::json!([{ "type": "hologram", "key": "scene" }]);
        },
        |plan| plan["content"]["actions"][0]["runs_on"] = "gpu".into(),
        |plan| plan["content"]["nodes"][0]["retry_policy"] = "until_noon".into(),
    ];
    for rewrite in additions {
        let fixture = Fixture::new().await;
        let catalog = Arc::new(SharedCatalog {
            rewrite,
            ..SharedCatalog::of(&fixture)
        });
        let on_older = service(&fixture, &build(0x58, "1.0.0"), &catalog);
        let error = start(&fixture, &on_older).await.unwrap_err();
        assert!(has_unsupported_format(&error));

        // The build that has written the plan must be able to read it.
        let on_same = service(&fixture, &fixture.registry, &catalog);
        std::assert_matches!(
            start(&fixture, &on_same).await,
            Err(WorkflowStartError::RevisionUnavailable(_))
        );
        assert_eq!(queued(&fixture).await, 0);
    }
}

#[tokio::test]
async fn a_forged_plan_is_a_fault_on_every_build() {
    let fixture = Fixture::new().await;
    let catalog = Arc::new(SharedCatalog {
        rewrite: |plan| plan["content"]["workflow_config"]["max_parallel_nodes"] = 11.into(),
        ..SharedCatalog::of(&fixture)
    });
    for digest in [0x57, 0x58] {
        let on_build = service(&fixture, &build(digest, "1.0.0"), &catalog);
        std::assert_matches!(
            start(&fixture, &on_build).await,
            Err(WorkflowStartError::RevisionUnavailable(_))
        );
    }
}

#[tokio::test]
async fn a_start_that_cannot_save_the_plan_can_be_repeated() {
    let fixture = Fixture::new().await;
    let catalog = Arc::new(SharedCatalog::of(&fixture));
    let on_new = service(&fixture, &build(0x58, "1.0.0"), &catalog);
    *catalog.refusal.lock() = Some(RevisionCatalogError::Unavailable);
    let error = start(&fixture, &on_new).await.unwrap_err();
    std::assert_matches!(
        &error,
        WorkflowStartError::RevisionUnavailable(source) if source.is_transient_catalog_failure()
    );
    assert_eq!(queued(&fixture).await, 0);

    *catalog.refusal.lock() = None;
    start(&fixture, &on_new).await.unwrap();
    assert_eq!(queued(&fixture).await, 1);
}

#[tokio::test]
async fn a_plan_that_the_catalog_does_not_take_says_why() {
    let fixture = Fixture::new().await;
    let catalog = Arc::new(SharedCatalog::of(&fixture));
    let on_new = service(&fixture, &build(0x58, "1.0.0"), &catalog);
    *catalog.refusal.lock() = Some(RevisionCatalogError::RecordTooLarge {
        max_bytes: 1,
        actual_bytes: 2,
    });
    let error = start(&fixture, &on_new).await.unwrap_err();
    assert_eq!(
        places(&error),
        [(
            "WORKFLOW_START:PLAN_TOO_LARGE".to_owned(),
            "/workflow".to_owned()
        )]
    );

    *catalog.refusal.lock() = Some(RevisionCatalogError::Draining {
        target: PlanFlavorRevisionTarget::WorkerFlavor(
            WorkerFlavorContext::from_registry(&fixture.registry).revision_id(),
        ),
    });
    std::assert_matches!(
        start(&fixture, &on_new).await,
        Err(WorkflowStartError::RevisionNotAdmitted(_))
    );
    assert_eq!(queued(&fixture).await, 0);
}

#[tokio::test]
async fn a_remembered_plan_that_is_gone_is_made_again() {
    let fixture = Fixture::new().await;
    let catalog = Arc::new(SharedCatalog::of(&fixture));
    let on_new = service(&fixture, &build(0x58, "1.0.0"), &catalog);
    let first = start(&fixture, &on_new).await.unwrap();
    *catalog.lost.lock() = Some(first.bundle().executable_plan_revision_id());
    let second = start(&fixture, &on_new).await.unwrap();
    assert_eq!(
        first.bundle().executable_plan_revision_id(),
        second.bundle().executable_plan_revision_id()
    );
    assert_eq!(catalog.inserts(), 2);
}

#[tokio::test]
async fn a_carried_workflow_binds_its_resources() {
    let definition = WorkflowBuilder::new("Bound")
        .add_node(
            NodeDefinition::new(
                node_key!("resource_run"),
                "Resource Run",
                "start",
                "resource_bound",
            )
            .unwrap()
            .with_resource_binding("client", "primary"),
        )
        .build()
        .unwrap();
    let fixture = Fixture::new_with(frozen_with_resource_bound_action(), definition).await;
    let catalog = Arc::new(SharedCatalog::of(&fixture));
    let new = frozen_from(0x58, true);
    let row = nebula_core::ResourceId::new();
    let on_new =
        service(&fixture, &new, &catalog).with_binding_resolver(Arc::new(ClientResolver(row)));
    let receipt = start(&fixture, &on_new).await.unwrap();
    let CheckedExecutionContract::V2(bundle) = receipt.bundle() else {
        panic!("a plan with slots records its bindings");
    };
    assert_eq!(bundle.binding_manifest().entries().iter().count(), 1);
    assert_eq!(
        receipt.bundle().worker_flavor_revision_id(),
        WorkerFlavorContext::from_registry(&new).revision_id()
    );
}

#[tokio::test]
async fn a_check_says_what_a_start_would_and_stores_nothing() {
    let fixture = Fixture::new().await;
    let catalog = Arc::new(SharedCatalog::of(&fixture));
    let on_old = service(&fixture, &fixture.registry, &catalog);
    let on_new = service(&fixture, &build(0x58, "1.3.0"), &catalog);
    let on_major = service(&fixture, &build(0x59, "2.0.0"), &catalog);
    let run = ["/nodes/run/action_key"];
    assert_eq!(check(&fixture, &on_old).await.unwrap(), [""; 0]);
    assert_eq!(check(&fixture, &on_new).await.unwrap(), [""; 0]);
    assert_eq!(check(&fixture, &on_major).await.unwrap(), run);
    assert_eq!(catalog.inserts(), 0);
    assert_eq!(queued(&fixture).await, 0);

    // The version and the build stay what they are, so once is enough.
    let activation = published(&fixture).await.activation.unwrap();
    *catalog.lost.lock() = Some(activation.revisions().plan());
    assert_eq!(check(&fixture, &on_new).await.unwrap(), [""; 0]);
    assert_eq!(check(&fixture, &on_major).await.unwrap(), run);
    let started_later = service(&fixture, &build(0x58, "1.3.0"), &catalog);
    std::assert_matches!(
        check(&fixture, &started_later).await,
        Err(WorkflowStartError::RevisionUnavailable(_)),
        "a catalog that has lost the plan is no reason to activate again"
    );
    *catalog.lost.lock() = None;
    assert_eq!(check(&fixture, &started_later).await.unwrap(), [""; 0]);
}

#[tokio::test]
async fn a_check_finds_a_workflow_that_a_start_cannot_save() {
    let fixture = Fixture::new().await;
    let catalog = Arc::new(SharedCatalog::of(&fixture));
    // Less than a record may have, but more than one string in it may.
    RUN_HELP_BYTES.set(RevisionRecordBytes::MAX_JSON_STRING_BYTES + 1);
    let on_new = service(&fixture, &build(0x58, "1.0.0"), &catalog);
    assert_eq!(check(&fixture, &on_new).await.unwrap(), ["/workflow"]);
    let error = start(&fixture, &on_new).await.unwrap_err();
    assert_eq!(
        places(&error),
        [(
            "WORKFLOW_START:PLAN_TOO_LARGE".to_owned(),
            "/workflow".to_owned()
        )]
    );
}

#[tokio::test]
async fn events_and_repeated_keys_survive_the_change_of_a_build() {
    let fixture = Fixture::new().await;
    let catalog = Arc::new(SharedCatalog::of(&fixture));
    let on_old = service(&fixture, &fixture.registry, &catalog);
    let on_new = service(&fixture, &build(0x58, "2.0.0"), &catalog);
    let on_patch = service(&fixture, &build(0x59, "1.0.1"), &catalog);
    let with_key = async |service: &WorkflowStartService| {
        service
            .start(
                &fixture.scope,
                fixture.definition.id,
                None,
                Some("order-17"),
                None,
            )
            .await
    };
    let with_event = async |service: &WorkflowStartService| {
        service
            .start_trigger(
                &fixture.scope,
                fixture.definition.id,
                Value::Null,
                TriggerStartKey::new("inbox", "mail-4"),
                None,
            )
            .await
    };

    // The original run answers, also where the workflow no longer starts.
    let keyed = with_key(&on_old).await.unwrap();
    for service in [&on_new, &on_patch] {
        let again = with_key(service).await.unwrap();
        assert_eq!(again.disposition(), WorkflowStartDisposition::Replayed);
        assert_eq!(again.state().execution_id, keyed.state().execution_id);
    }

    std::assert_matches!(
        with_event(&on_new).await,
        Err(WorkflowStartError::IncompatibleBuild(_))
    );
    let event = with_event(&on_patch).await.unwrap();
    assert_eq!(event.disposition(), WorkflowStartDisposition::Accepted);
    let again = with_event(&on_old).await.unwrap();
    assert_eq!(again.state().execution_id, event.state().execution_id);
    assert_eq!(queued(&fixture).await, 2);
}
