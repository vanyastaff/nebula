use nebula_resource::{GateState, RecoveryGate, RecoveryGateConfig, state::ResourcePhase};
use nebula_storage_port::dto::ResourceFailureReason;

use super::*;

fn live(
    worker: &str,
    phase: ResourceStatusPhase,
    healthy: bool,
    accepting: bool,
) -> LiveResourceStatus {
    LiveResourceStatus {
        worker_id: StatusWorkerId::new(worker).expect("valid worker id"),
        snapshot: ResourceStatusSnapshot {
            resource_id: "res_test".to_owned(),
            phase,
            healthy,
            accepting,
            row_version: 1,
            failure: None,
        },
    }
}

fn needs_a_login() -> ResourceStatusFailure {
    ResourceStatusFailure::new(ResourceFailureReason::CredentialLoginRequired, "log in")
        .in_slot("auth")
}

/// A worker that cannot serve the row, for `failure`.
fn failed(worker: &str, failure: Option<ResourceStatusFailure>) -> LiveResourceStatus {
    let mut status = live(worker, ResourceStatusPhase::Failed, false, false);
    status.snapshot.failure = failure;
    status
}

#[test]
fn no_serving_worker_means_no_status() {
    assert_eq!(aggregate(&[]), None);
}

#[test]
fn aggregate_reports_the_least_healthy_phase_across_workers() {
    let status = aggregate(&[
        live("a", ResourceStatusPhase::Ready, true, true),
        live("b", ResourceStatusPhase::Failed, false, false),
        live("c", ResourceStatusPhase::Reloading, false, true),
    ])
    .expect("serving workers produce a status");
    assert_eq!(status.phase, "failed");
    assert!(
        !status.healthy,
        "one unhealthy worker makes the row unhealthy"
    );
    assert!(
        status.accepting,
        "one accepting worker keeps the row accepting"
    );
    assert_eq!(
        status.instances, 2,
        "a worker reporting a failure serves nothing and is not counted"
    );

    let all_ready = aggregate(&[
        live("a", ResourceStatusPhase::Ready, true, true),
        live("b", ResourceStatusPhase::Ready, true, true),
    ])
    .expect("serving workers produce a status");
    assert_eq!(all_ready.phase, "ready");
    assert!(all_ready.healthy);
}

#[test]
fn equal_failures_are_one_with_the_number_of_workers() {
    let storage = ResourceStatusFailure::new(ResourceFailureReason::Temporary, "storage");
    let status = aggregate(&[
        failed("a", Some(needs_a_login())),
        live("b", ResourceStatusPhase::Ready, true, true),
        failed("c", None),
        failed("d", Some(storage.clone())),
        failed("e", Some(needs_a_login())),
    ])
    .expect("workers report the row");
    assert_eq!(status.phase, "failed");
    assert_eq!(
        status.failures,
        [(Some(needs_a_login()), 2), (None, 1), (Some(storage), 1)]
            .map(|(failure, workers)| ResourceRuntimeFailure { failure, workers }),
        "a worker that gives no reason still counts as one that failed"
    );

    let serving = aggregate(&[live("a", ResourceStatusPhase::Ready, true, true)])
        .expect("a worker serves the row");
    assert_eq!(serving.failures, []);
}

#[test]
fn every_persisted_phase_has_a_severity() {
    for phase in ResourceStatusPhase::ALL {
        assert!(
            SEVERITY.contains(&phase),
            "{phase:?} must be ranked so aggregation never falls back"
        );
    }
}

#[test]
fn projection_matches_canonical_display_and_phase_predicates() {
    for phase in [
        ResourcePhase::Initializing,
        ResourcePhase::Ready,
        ResourcePhase::Reloading,
        ResourcePhase::Draining,
        ResourcePhase::ShuttingDown,
        ResourcePhase::Failed,
    ] {
        let status = project(phase, None, Some(&GateState::Idle));
        assert_eq!(status, project(phase, None, None), "a row without a gate");
        assert_eq!(
            status.phase.as_str(),
            phase.to_string(),
            "persisted token must equal nebula-resource's Display for {phase:?}"
        );
        assert_eq!(status.healthy, matches!(phase, ResourcePhase::Ready));
        assert_eq!(status.accepting, phase.is_accepting());
        assert_eq!(
            status.failure.is_some(),
            matches!(phase, ResourcePhase::Failed),
            "a failed row says why, and no other does ({phase:?})"
        );

        assert_eq!(
            project(phase, Some(needs_a_login()), Some(&closed_gate())),
            RowStatus {
                phase: ResourceStatusPhase::Failed,
                healthy: false,
                accepting: false,
                failure: Some(needs_a_login()),
            },
            "a row its credential keeps from serving is neither ready nor healthy ({phase:?})"
        );
    }
}

fn closed_gate() -> GateState {
    let gate = RecoveryGate::new(RecoveryGateConfig::default());
    gate.try_begin()
        .expect("an open gate")
        .fail_transient("no route to db.internal");
    gate.state()
}

/// A row whose service does not answer holds its calls back, though its
/// lifecycle goes on. One that goes away says so instead.
#[test]
fn a_silent_service_makes_a_serving_row_fail() {
    let trying = GateState::InProgress { attempt: 2 };
    for gate in [closed_gate(), trying] {
        for phase in [ResourcePhase::Ready, ResourcePhase::Reloading] {
            let status = project(phase, None, Some(&gate));
            assert_eq!(status.phase, ResourceStatusPhase::Failed);
            assert!(!status.healthy && !status.accepting);
            let failure = status.failure.expect("says why");
            assert_eq!(failure.reason(), ResourceFailureReason::Temporary);
            assert_eq!(failure.slot(), None);
            assert!(failure.message().starts_with("the service did not answer"));
            assert!(!failure.message().contains("db.internal"));
        }
        for phase in [ResourcePhase::Initializing, ResourcePhase::Draining] {
            let status = project(phase, None, Some(&gate));
            assert_eq!(status, project(phase, None, None));
        }
    }
}

#[tokio::test]
async fn stored_status_reads_what_live_workers_published_and_forgets_withdrawn_ones() {
    let store: Arc<dyn ResourceStatusStore> =
        Arc::new(nebula_storage::inmem::InMemoryResourceStatusStore::new());
    let scope = Scope::new("ws_status", "org_status");
    let reader = StoredResourceStatus::new(Arc::clone(&store));
    assert_eq!(
        reader.runtime_status(&scope, "res_a", 3).await.unwrap(),
        None,
        "nothing published: inactive"
    );

    for (worker, phase, healthy) in [
        ("worker:a", ResourceStatusPhase::Ready, true),
        ("worker:b", ResourceStatusPhase::Draining, false),
    ] {
        let worker = StatusWorkerId::new(worker).unwrap();
        store
            .heartbeat(&worker, Duration::from_secs(30))
            .await
            .unwrap();
        store
            .publish(
                &scope,
                &worker,
                &ResourceStatusSnapshot {
                    resource_id: "res_a".to_owned(),
                    phase,
                    healthy,
                    accepting: healthy,
                    row_version: 3,
                    failure: None,
                },
            )
            .await
            .unwrap();
    }

    let status = reader
        .runtime_status(&scope, "res_a", 3)
        .await
        .unwrap()
        .expect("two live workers serve the row");
    assert_eq!(status.phase, "draining");
    assert_eq!(status.instances, 2);
    assert!(!status.healthy);
    assert!(status.accepting);

    assert_eq!(
        reader.runtime_status(&scope, "res_a", 4).await.unwrap(),
        None,
        "workers still running version 3 do not make version 4 look served"
    );

    let other_scope = Scope::new("ws_other", "org_status");
    assert_eq!(
        reader
            .runtime_status(&other_scope, "res_a", 3)
            .await
            .unwrap(),
        None,
        "another workspace never sees this row's status"
    );

    store
        .withdraw_worker(&StatusWorkerId::new("worker:b").unwrap())
        .await
        .unwrap();
    let status = reader
        .runtime_status(&scope, "res_a", 3)
        .await
        .unwrap()
        .expect("one worker still serves the row");
    assert_eq!((status.phase, status.instances), ("ready", 1));
}
