//! An execution moves from the build that started it to another one: who finds
//! it, and what the commit that gives it a new contract accepts.
use super::*;
use chrono::{DateTime, Utc};
use nebula_storage_port::{
    ExecutionListing, ExecutionListingStatus, TransitionBatch, TransitionOutcome, dto::JournalEntry,
};

pub(super) async fn run(ports: &Ports) {
    found_only_while_something_is_due(ports).await;
    a_commit_changes_the_contract(ports).await;
}

/// Whether a worker of `flavor` finds the seeded execution, one row a page.
async fn is_found(
    ports: &Ports,
    seed: &Seed,
    flavor: WorkerFlavorRevisionId,
    due_before: DateTime<Utc>,
) -> bool {
    find(ports, seed, flavor, due_before).await.is_some()
}

/// What such a worker is told about the execution: whether something is due.
async fn find(
    ports: &Ports,
    seed: &Seed,
    flavor: WorkerFlavorRevisionId,
    due_before: DateTime<Utc>,
) -> Option<bool> {
    let mut after: Option<String> = None;
    let mut found = Vec::new();
    loop {
        let page = ports
            .recovery
            .list_left_behind(flavor, due_before, after.as_deref(), 1)
            .await
            .unwrap();
        let Some(last) = page.last() else { break };
        assert!(after.is_none_or(|after| last.execution_id() > after.as_str()));
        after = Some(last.execution_id().to_owned());
        found.extend(page);
    }
    let found = found
        .iter()
        .find(|found| found.execution_id() == seed.execution)?;
    assert_eq!(found.scope(), &seed.scope);
    Some(found.is_due())
}

const OTHER: WorkerFlavorRevisionId = WorkerFlavorRevisionId::from_bytes([0xA7; 32]);

fn soon() -> DateTime<Utc> {
    Utc::now() + chrono::Duration::seconds(1)
}

async fn found_only_while_something_is_due(ports: &Ports) {
    for limit in [0, 257] {
        assert!(matches!(
            ports
                .recovery
                .list_left_behind(OTHER, Utc::now(), None, limit)
                .await,
            Err(StorageError::InvalidInput(_))
        ));
    }
    // The Start is claimed and nothing else is due.
    let seed = seed(ports).await;
    assert!(!is_found(ports, &seed, OTHER, soon()).await);

    // A cancel is for every build, so it leaves nothing behind.
    let before = Utc::now() - chrono::Duration::seconds(1);
    enqueue_command(ports, &seed, ControlCommand::Cancel).await;
    assert!(!is_found(ports, &seed, OTHER, soon()).await);
    enqueue_command(ports, &seed, ControlCommand::Resume).await;
    assert_eq!(find(ports, &seed, OTHER, soon()).await, Some(true));
    assert!(!is_found(ports, &seed, OTHER, before).await);
    assert!(!is_found(ports, &seed, seed.flavor, soon()).await);
    let waiting = ports
        .queue
        .claim_pending_for_flavor(&[0xA1; 16], 16, seed.flavor)
        .await
        .unwrap();
    assert_eq!(waiting.len(), 2);
    for claim in &waiting {
        ports.queue.mark_completed(&claim.token).await.unwrap();
    }
    assert!(!is_found(ports, &seed, OTHER, soon()).await);

    // An accepted turn is left behind once nobody holds its lease.
    let ControlStartAcceptance::Accepted { fence } = ports
        .handoff
        .accept_control_start(&seed.request())
        .await
        .unwrap()
    else {
        panic!("the claimed start is accepted")
    };
    assert!(!is_found(ports, &seed, OTHER, soon()).await);
    let release = async |fence| {
        assert!(
            ports
                .execution
                .release_lease(&seed.scope, &seed.execution, fence)
                .await
                .unwrap()
        );
    };
    // Its own build has time from the release on, however old the state is.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let long_after_the_start = Utc::now();
    tokio::time::sleep(Duration::from_millis(20)).await;
    release(fence).await;
    assert_eq!(find(ports, &seed, OTHER, soon()).await, Some(false));
    assert!(!is_found(ports, &seed, OTHER, long_after_the_start).await);
    enqueue_command(ports, &seed, ControlCommand::Resume).await;
    assert_eq!(find(ports, &seed, OTHER, soon()).await, Some(true));
    let resume = ports
        .queue
        .claim_pending_for_flavor(&[0xA1; 16], 16, seed.flavor)
        .await
        .unwrap();
    ports.queue.mark_completed(&resume[0].token).await.unwrap();

    // A paused execution waits for its timer, and a finished one for nothing.
    let mut version = 0;
    let mut commit = async |status, wake: Option<DateTime<Utc>>| {
        let fence = ports
            .execution
            .acquire_lease(&seed.scope, &seed.execution, "x", Duration::from_secs(30))
            .await
            .unwrap()
            .unwrap();
        let outcome = ports
            .execution
            .commit(TransitionBatch::new(
                seed.scope.clone(),
                seed.execution.clone(),
                version,
                fence,
                serde_json::json!({}),
                ExecutionListing::new(status, None, None).with_next_wake_at(wake),
            ))
            .await
            .unwrap();
        version += 1;
        assert_eq!(
            outcome,
            TransitionOutcome::Applied {
                new_version: version
            }
        );
        release(fence).await;
    };
    let wake = Utc::now();
    let tomorrow = wake + chrono::Duration::days(1);
    commit(ExecutionListingStatus::Running, Some(tomorrow)).await;
    assert_eq!(find(ports, &seed, OTHER, soon()).await, Some(false));
    commit(ExecutionListingStatus::Running, Some(wake)).await;
    assert_eq!(find(ports, &seed, OTHER, soon()).await, Some(true));
    commit(ExecutionListingStatus::Paused, None).await;
    assert!(!is_found(ports, &seed, OTHER, soon()).await);
    commit(ExecutionListingStatus::Paused, Some(wake)).await;
    assert_eq!(find(ports, &seed, OTHER, soon()).await, Some(true));
    assert!(!is_found(ports, &seed, OTHER, wake).await);
    commit(ExecutionListingStatus::Completed, Some(wake)).await;
    assert!(!is_found(ports, &seed, OTHER, soon()).await);
    commit(ExecutionListingStatus::Paused, Some(wake)).await;
    assert!(
        ports
            .execution
            .request_cancel(&seed.scope, &seed.execution)
            .await
            .unwrap()
    );
    assert!(!is_found(ports, &seed, OTHER, soon()).await);
}

/// What a contract is made of.
#[derive(Clone)]
struct Parts {
    bundle: ExecutionContractBundleId,
    org: String,
    workspace: String,
    workflow: WorkflowId,
    version: WorkflowVersionId,
    plan: ExecutablePlanRevisionId,
    flavor: WorkerFlavorRevisionId,
}

impl Parts {
    async fn install(&self, ports: &Ports) {
        let pair = PlanFlavorRevisionRecord::graph_v1_json(
            self.plan,
            RevisionRecordBytes::try_from_vec(
                serde_json::to_vec(&serde_json::json!({
                    "claimed_id": self.plan, "workflow_version_id": self.version,
                    "worker_flavor_revision_id": self.flavor,
                    "plugin_set_id": PluginSetId::from_bytes([0x63; 32]),
                    "manifest": {"workflow_id": self.workflow}
                }))
                .unwrap(),
            )
            .unwrap(),
            WorkerFlavorRevisionRecord::v1_json(
                self.flavor,
                RevisionRecordBytes::try_from_vec(b"{}".to_vec()).unwrap(),
            ),
        );
        ports.catalog.insert(&pair).await.unwrap();
    }

    fn contract(&self) -> ContractBundleRecord {
        ContractBundleRecord::v2_json(
            StartContractIdentity::new(
                self.bundle,
                PlanFlavorRevisionIds::new(self.plan, self.flavor),
            ),
            serde_json::to_vec(&serde_json::json!({
                "bundle_id": self.bundle, "org_id": self.org, "workspace_id": self.workspace,
                "executable_plan_revision_id": self.plan,
                "plugin_set_id": PluginSetId::from_bytes([0x63; 32]),
                "revisions": {"workflow": self.version, "worker_flavor": self.flavor}
            }))
            .unwrap(),
        )
        .unwrap()
    }

    fn state(&self) -> serde_json::Value {
        serde_json::json!({
            "executable_plan_revision_id": self.plan, "worker_flavor_revision_id": self.flavor
        })
    }
}

async fn a_commit_changes_the_contract(ports: &Ports) {
    let seed = seed(ports).await;
    let queued = enqueue_command(ports, &seed, ControlCommand::Resume).await;
    let before = ports
        .starts
        .read_contract_bundle(&seed.scope, &seed.execution)
        .await
        .unwrap()
        .unwrap();
    let recorded: serde_json::Value = serde_json::from_slice(before.record().bytes()).unwrap();
    let row = ports
        .execution
        .get(&seed.scope, &seed.execution)
        .await
        .unwrap()
        .unwrap();
    let fits = Parts {
        bundle: ExecutionContractBundleId::new(),
        org: seed.scope.org_id.clone(),
        workspace: seed.scope.workspace_id.clone(),
        workflow: row.workflow_id.parse().unwrap(),
        version: serde_json::from_value(recorded["revisions"]["workflow"].clone()).unwrap(),
        plan: ExecutablePlanRevisionId::from_bytes([0xB1; 32]),
        flavor: OTHER,
    };
    fits.install(ports).await;
    let other_workflow = Parts {
        workflow: WorkflowId::new(),
        plan: ExecutablePlanRevisionId::from_bytes([0xB2; 32]),
        ..fits.clone()
    };
    other_workflow.install(ports).await;
    let other_version = Parts {
        version: WorkflowVersionId::new(),
        plan: ExecutablePlanRevisionId::from_bytes([0xB3; 32]),
        ..fits.clone()
    };
    other_version.install(ports).await;
    let not_installed = Parts {
        plan: ExecutablePlanRevisionId::from_bytes([0xB4; 32]),
        ..fits.clone()
    };
    let other_tenant = Parts {
        workspace: WorkspaceId::new().to_string(),
        ..fits.clone()
    };
    let fence = ports
        .execution
        .acquire_lease(&seed.scope, &seed.execution, "x", Duration::from_secs(30))
        .await
        .unwrap()
        .unwrap();
    let listing = ExecutionListing::CREATED;
    let batch = |state, contract| {
        TransitionBatch::new(
            seed.scope.clone(),
            seed.execution.clone(),
            0,
            fence,
            state,
            listing,
        )
        .with_journal(vec![JournalEntry {
            seq: None,
            payload: serde_json::json!({"moved": true}),
        }])
        .with_contract(contract)
    };
    let journal = async || {
        ports
            .journal
            .get_journal(&seed.scope, &seed.execution)
            .await
            .unwrap()
            .len()
    };
    let entries = journal().await;

    // A worker has claimed the Start and is about to take the execution.
    assert_eq!(
        ports
            .execution
            .commit(batch(fits.state(), fits.contract()))
            .await
            .unwrap(),
        TransitionOutcome::FencedOut
    );
    assert_eq!(journal().await, entries);
    ports.queue.mark_completed(&seed.claim).await.unwrap();

    let leased = ports
        .execution
        .get(&seed.scope, &seed.execution)
        .await
        .unwrap()
        .unwrap();
    for (what, refused) in [
        (
            "workflow",
            batch(other_workflow.state(), other_workflow.contract()),
        ),
        (
            "version",
            batch(other_version.state(), other_version.contract()),
        ),
        (
            "catalog",
            batch(not_installed.state(), not_installed.contract()),
        ),
        (
            "tenant",
            batch(other_tenant.state(), other_tenant.contract()),
        ),
        ("state", batch(row.state.clone(), fits.contract())),
        (
            "end",
            batch(fits.state(), fits.contract()).with_reference_transition(
                nebula_storage_port::ExecutionReferenceTransition::ReleaseLive,
            ),
        ),
    ] {
        let refusal = ports.execution.commit(refused).await;
        assert!(
            matches!(refusal, Err(StorageError::InvalidInput(_))),
            "{what}: {refusal:?}"
        );
        assert_eq!(
            ports
                .execution
                .get(&seed.scope, &seed.execution)
                .await
                .unwrap()
                .unwrap(),
            leased,
            "{what}"
        );
        assert_eq!(
            ports
                .starts
                .read_contract_bundle(&seed.scope, &seed.execution)
                .await
                .unwrap()
                .unwrap(),
            before,
            "{what}"
        );
        assert_eq!(journal().await, entries, "{what}");
        assert!(is_free_for(ports, OTHER).await, "{what}");
    }

    assert_eq!(
        ports
            .execution
            .commit(batch(fits.state(), fits.contract()))
            .await
            .unwrap(),
        TransitionOutcome::Applied { new_version: 1 }
    );
    assert_eq!(journal().await, entries + 1);
    assert_eq!(
        ports
            .starts
            .read_contract_bundle(&seed.scope, &seed.execution)
            .await
            .unwrap()
            .unwrap()
            .record(),
        &fits.contract()
    );
    // The waiting command now belongs to the other build, and so does the rest.
    assert!(is_free_for(ports, seed.flavor).await);
    let claims = ports
        .queue
        .claim_pending_for_flavor(&[0xA2; 16], 16, OTHER)
        .await
        .unwrap();
    assert_eq!(
        claims.iter().map(|claim| claim.msg.id).collect::<Vec<_>>(),
        [queued]
    );
    ports.queue.mark_completed(&claims[0].token).await.unwrap();

    // It moves as often as the build changes, and not once it has ended.
    let again = ports
        .execution
        .commit(
            TransitionBatch::new(
                seed.scope.clone(),
                seed.execution.clone(),
                1,
                fence,
                fits.state(),
                listing,
            )
            .with_contract(
                Parts {
                    bundle: ExecutionContractBundleId::new(),
                    ..fits.clone()
                }
                .contract(),
            ),
        )
        .await
        .unwrap();
    assert_eq!(again, TransitionOutcome::Applied { new_version: 2 });
    ports
        .execution
        .commit(
            TransitionBatch::new(
                seed.scope.clone(),
                seed.execution.clone(),
                2,
                fence,
                fits.state(),
                listing,
            )
            .with_reference_transition(
                nebula_storage_port::ExecutionReferenceTransition::ReleaseLive,
            ),
        )
        .await
        .unwrap();
    let ended = ports
        .execution
        .commit(
            TransitionBatch::new(
                seed.scope.clone(),
                seed.execution.clone(),
                3,
                fence,
                fits.state(),
                listing,
            )
            .with_contract(fits.contract()),
        )
        .await;
    assert!(matches!(ended, Err(StorageError::InvalidInput(_))));
}

/// Whether no command waits for `flavor`.
async fn is_free_for(ports: &Ports, flavor: WorkerFlavorRevisionId) -> bool {
    ports
        .queue
        .claim_pending_for_flavor(&[0xA3; 16], 16, flavor)
        .await
        .unwrap()
        .is_empty()
}
