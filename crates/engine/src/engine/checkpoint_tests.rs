use nebula_action::result::WaitCondition;

use super::*;

nebula_action::stateless_entry!(
    /// The snapshot action under the same key with a drifted version.
    SnapshotVersionDrift(SnapshotHandler) = "exact.run",
    SnapshotHandler::metadata().with_version(semver::Version::new(99, 0, 0)),
);

nebula_action::stateless_entry!(
    /// The snapshot action under the same key with a drifted effect contract.
    SnapshotEffectDrift(SnapshotHandler) = "exact.run",
    SnapshotHandler::metadata().with_effect_contract(
        nebula_action::effect::ActionEffectContract::Journaled(nebula_action::JournalProtocol::V1),
    ),
);

nebula_action::stateless_entry!(
    /// The echo action under the core key, described as checkpoint tests read it.
    CheckpointEcho(EchoHandler) = "core.echo",
    pure_metadata(nebula_action::metadata_name!("Echo"), "echo"),
);

#[tokio::test]
async fn exact_turn_rejects_factory_effect_or_version_drift_before_instantiation() {
    for change_version in [false, true] {
        let original_runtime_registry = Arc::new(ActionRegistry::new());
        let (frozen, executions) =
            snapshot_registry_counted(&original_runtime_registry, "must-not-run");
        let stores = TestStores::new();
        let (id, _) = install_snapshot_execution(&stores, &frozen).await;
        let before = stores.get_state(id).await.unwrap();

        let changed_runtime_registry = Arc::new(ActionRegistry::new());
        let changed = if change_version {
            changed_runtime_registry.register_stateless_instance(SnapshotVersionDrift(
                SnapshotHandler::new("must-not-run"),
            ))
        } else {
            changed_runtime_registry.register_stateless_instance(SnapshotEffectDrift(
                SnapshotHandler::new("must-not-run"),
            ))
        };
        changed.expect("changed test definition is structurally valid");
        let changed_frozen = frozen_registered_snapshot(&changed_runtime_registry);
        let (engine, _) = make_engine(changed_runtime_registry);
        let engine = stores.attach(engine).with_plan_flavor_runtime(
            Arc::new(crate::PlanFlavorRevisionLoader::new(Arc::new(
                stores.execution.plan_flavor_catalog(),
            ))),
            changed_frozen,
            Arc::new(nebula_storage::inmem::InMemoryStartAcceptanceStore::new(
                &stores.execution,
            )),
        );
        let error = engine
            .resume_execution(&crate::store_seam::single_tenant_scope(), id)
            .await
            .unwrap_err();
        std::assert_matches!(
            error,
            EngineError::ExactRevision { source }
                if matches!(
                    *source,
                    crate::revision_catalog::PlanFlavorRevisionBridgeError::RegistryCompatibility {
                        source: nebula_plugin::PlanRegistryCompatibilityError::ContractMismatch {
                            section: "actions"
                        }
                    }
                )
        );
        assert_eq!(executions.load(Ordering::SeqCst), 0);
        assert_eq!(stores.get_state(id).await.unwrap(), before);
    }
}

#[tokio::test]
async fn malformed_non_action_checkpoint_facts_reject_before_instantiation() {
    for kind in ["recovered", "bypassed", "skipped"] {
        let runtime_registry = Arc::new(ActionRegistry::new());
        let (frozen, instantiations) = snapshot_registry_counted(&runtime_registry, "must-not-run");
        let stores = TestStores::new();
        let (id, _) = install_snapshot_execution(&stores, &frozen).await;
        let scope = crate::store_seam::single_tenant_scope();
        let (version, mut state) = stores.get_state(id).await.unwrap().unwrap();
        state["checkpoint"]["nodes"]["run"] =
            serde_json::json!({"kind":kind,"unexpected":"secret-canary"});
        let fence = stores
            .execution
            .acquire_lease(
                &scope,
                &id.to_string(),
                "corrupt-checkpoint-fixture",
                Duration::from_secs(30),
            )
            .await
            .unwrap()
            .unwrap();
        let outcome = stores
            .execution
            .commit(nebula_storage_port::TransitionBatch::new(
                scope.clone(),
                id.to_string(),
                version,
                fence,
                state.clone(),
                listing_of(&state),
            ))
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            nebula_storage_port::TransitionOutcome::Applied { .. }
        ));
        stores
            .execution
            .release_lease(&scope, &id.to_string(), fence)
            .await
            .unwrap();
        let before = stores.get_state(id).await.unwrap();
        let (engine, _) = make_engine(runtime_registry);
        let engine = stores.attach(engine).with_plan_flavor_runtime(
            Arc::new(crate::PlanFlavorRevisionLoader::new(Arc::new(
                stores.execution.plan_flavor_catalog(),
            ))),
            frozen,
            Arc::new(nebula_storage::inmem::InMemoryStartAcceptanceStore::new(
                &stores.execution,
            )),
        );
        let error = engine.resume_execution(&scope, id).await.unwrap_err();
        assert!(matches!(error, EngineError::InvalidRecordedExecution));
        assert!(!format!("{error:?} {error}").contains("secret-canary"));
        assert_eq!(instantiations.load(Ordering::SeqCst), 0);
        assert_eq!(stores.get_state(id).await.unwrap(), before);
    }
}

fn completed(state: &mut ExecutionState, node: &NodeKey, result: &ActionResult<serde_json::Value>) {
    state.start_node_attempt(node.clone()).unwrap();
    state
        .transition_node(node.clone(), NodeState::Completed)
        .unwrap();
    state
        .checkpoint
        .as_mut()
        .unwrap()
        .insert(node.clone(), checkpoint::action_checkpoint(result).unwrap());
}

#[test]
fn checkpoint_limit_counts_unselected_and_non_primary_payloads() {
    let node = node_key!("node");
    let mut state = ExecutionState::new(
        ExecutionId::new(),
        WorkflowId::new(),
        std::slice::from_ref(&node),
    );
    state.set_budget(ExecutionBudget::default().with_max_output_bytes(128));
    let alternatives = ActionResult::Branch {
        selected: BranchKey::new("selected").unwrap(),
        output: nebula_action::ActionOutput::Value(serde_json::Value::Null),
        alternatives: HashMap::from([(
            BranchKey::new("other").unwrap(),
            nebula_action::ActionOutput::Value(serde_json::json!("x".repeat(1024))),
        )]),
    };
    completed(&mut state, &node, &alternatives);
    let nodes = HashSet::from([node.clone()]);
    assert!(matches!(
        checkpoint::validated_checkpoint_outputs(&state, &nodes, &HashSet::new()),
        Err(EngineError::CheckpointPayloadLimit)
    ));
    state.checkpoint.as_mut().unwrap().insert(
        node,
        checkpoint::action_checkpoint(&ActionResult::MultiOutput {
            outputs: HashMap::from([(
                port_key!("other"),
                nebula_action::ActionOutput::Value(serde_json::json!("x".repeat(1024))),
            )]),
            main_output: None,
        })
        .unwrap(),
    );
    assert!(matches!(
        checkpoint::validated_checkpoint_outputs(&state, &nodes, &HashSet::new()),
        Err(EngineError::CheckpointPayloadLimit)
    ));
}

/// The operator sees what the next nodes got. A snapshot from before the
/// checkpoint kept the only copy of an output has a copy in the attempt too, with
/// what the engine handed on then: null without a main output.
#[rstest::rstest]
#[case::default_port(&[("a", 1), ("out", 2)], None, None, Some(2))]
#[case::same_on_all(&[("a", 1), ("b", 1)], None, None, Some(1))]
#[case::ports_differ(&[("a", 1), ("b", 2)], None, None, None)]
#[case::main_output(&[("a", 1), ("b", 2)], Some(3), Some(3), Some(3))]
fn a_node_with_many_ports_resumes_and_shows_what_it_handed_on(
    #[case] ports: &[(&str, i32)],
    #[case] main_output: Option<i32>,
    #[case] copy: Option<i32>,
    #[case] handed: Option<i32>,
) {
    let value = |value: i32| nebula_action::ActionOutput::Value(serde_json::json!(value));
    let result = ActionResult::MultiOutput {
        outputs: ports
            .iter()
            .map(|(port, output)| (PortKey::new(*port).unwrap(), value(*output)))
            .collect(),
        main_output: main_output.map(value),
    };
    let node = node_key!("node");
    let nodes = HashSet::from([node.clone()]);
    for old_snapshot in [false, true] {
        let mut state = ExecutionState::new(
            ExecutionId::new(),
            WorkflowId::new(),
            std::slice::from_ref(&node),
        );
        completed(&mut state, &node, &result);
        if old_snapshot {
            let copy = nebula_execution::state::AttemptOutcome::Success {
                output: nebula_execution::ExecutionOutput::inline(serde_json::json!(copy)),
                output_bytes: 0,
            };
            state.record_node_attempt(node.clone(), copy).unwrap();
        }
        let outputs = checkpoint::validated_checkpoint_outputs(&state, &nodes, &HashSet::new());
        assert_eq!(
            outputs.unwrap(),
            Vec::from_iter(handed.map(|value| (node.clone(), serde_json::json!(value))))
        );
        let shown = inspect_execution_outputs(&state).unwrap();
        assert_eq!(shown.get(&node), handed.map(value).as_ref());
    }
}

/// `source` has two edges to `target`, and only the one from `true` fired.
#[test]
fn an_edge_that_did_not_fire_delivers_nothing() {
    let (source, target) = (node_key!("source"), node_key!("target"));
    let edge = |port: PortKey| Connection::new(source.clone(), target.clone()).with_from_port(port);
    let graph = DependencyGraph::from_parts(
        &[
            NodeDefinition::new(source.clone(), "A", "core", "echo").unwrap(),
            NodeDefinition::new(target.clone(), "B", "core", "echo").unwrap(),
        ],
        &[
            edge(port_key!("true")),
            edge(port_key!("false")).with_to_port(port_key!("tools")),
        ],
    )
    .unwrap();
    let outputs = DashMap::from_iter([(source.clone(), serde_json::json!(1))]);
    let resolve = |fired: PortKey| {
        resolve_node_input_with_support(
            target.clone(),
            &graph,
            &outputs,
            &serde_json::json!("workflow input"),
            &HashMap::from([(target.clone(), HashSet::from([(source.clone(), fired)]))]),
        )
    };
    assert_eq!(
        resolve(port_key!("true")),
        (serde_json::json!(1), HashMap::new())
    );
    assert_eq!(
        resolve(port_key!("false")),
        (
            serde_json::Value::Null,
            HashMap::from([(port_key!("tools"), vec![serde_json::json!(1)])])
        )
    );
}

#[test]
fn default_budget_still_enforces_the_durable_checkpoint_ceiling() {
    let node = node_key!("node");
    let mut state = ExecutionState::new(
        ExecutionId::new(),
        WorkflowId::new(),
        std::slice::from_ref(&node),
    );
    state.node_states.get_mut(&node).unwrap().current_output =
        Some(nebula_execution::NodeOutput::inline(
            serde_json::json!(
                "x".repeat(usize::try_from(checkpoint::MAX_DURABLE_CHECKPOINT_BYTES).unwrap())
            ),
            NodeState::Completed,
            checkpoint::MAX_DURABLE_CHECKPOINT_BYTES,
        ));

    std::assert_matches!(
        checkpoint::validate_checkpoint_size(&state),
        Err(EngineError::CheckpointPayloadLimit)
    );
}

#[test]
fn encoded_checkpoint_is_bounded_before_execution_state_decode() {
    let encoded_state = serde_json::json!({
        "checkpoint": {
            "format_version": 1,
            "nodes": {
                "node": {
                    "kind": "action_result",
                    "format_version": 1,
                    "value": "x".repeat(
                        usize::try_from(checkpoint::MAX_DURABLE_CHECKPOINT_BYTES).unwrap()
                    )
                }
            }
        },
        "node_states": {}
    });

    std::assert_matches!(
        checkpoint::validate_encoded_checkpoint_size(&encoded_state),
        Err(EngineError::CheckpointPayloadLimit)
    );
}

#[test]
fn checkpoint_requires_supported_format_and_terminal_evidence() {
    let node = node_key!("node");
    let mut state = ExecutionState::new(
        ExecutionId::new(),
        WorkflowId::new(),
        std::slice::from_ref(&node),
    );
    state.start_node_attempt(node.clone()).unwrap();
    state
        .transition_node(node.clone(), NodeState::Completed)
        .unwrap();
    let nodes = HashSet::from([node.clone()]);
    assert!(matches!(
        checkpoint::validated_checkpoint_outputs(&state, &nodes, &HashSet::new()),
        Err(EngineError::InvalidRecordedCheckpoint)
    ));
    state.checkpoint.as_mut().unwrap().insert(
        node,
        nebula_execution::NodeCheckpoint::ActionResult {
            format_version: 99,
            value: serde_json::json!({"secret": "must remain redacted"}),
        },
    );
    let error =
        checkpoint::validated_checkpoint_outputs(&state, &nodes, &HashSet::new()).unwrap_err();
    assert!(matches!(error, EngineError::InvalidRecordedCheckpoint));
    assert!(!format!("{error:?} {error}").contains("must remain redacted"));
}

#[tokio::test]
async fn resume_does_not_activate_an_all_dead_join() {
    let registry = Arc::new(ActionRegistry::new());
    registry
        .register_stateless_instance(CheckpointEcho(EchoHandler))
        .expect("valid test catalog definition");
    let stores = TestStores::new();
    let (engine, _) = make_engine(registry);
    let a = node_key!("a");
    let b = node_key!("b");
    let join = node_key!("join");
    let workflow = make_workflow(
        vec![
            NodeDefinition::new(a.clone(), "A", "core", "echo").unwrap(),
            NodeDefinition::new(b.clone(), "B", "core", "echo").unwrap(),
            NodeDefinition::new(join.clone(), "Join", "core", "echo").unwrap(),
        ],
        vec![
            Connection::new(a.clone(), join.clone()),
            Connection::new(b.clone(), join.clone()),
        ],
    );
    let id = ExecutionId::new();
    let mut state = ExecutionState::new(id, workflow.id, &[a.clone(), b.clone(), join.clone()]);
    state.transition_status(ExecutionStatus::Running).unwrap();
    completed(&mut state, &a, &ActionResult::skip("dead branch A"));
    completed(&mut state, &b, &ActionResult::skip("dead branch B"));
    let engine = stores
        .attach_exact(engine, &workflow, serde_json::to_value(state).unwrap())
        .await;
    let result = engine
        .resume_execution(&crate::store_seam::single_tenant_scope(), id)
        .await
        .unwrap();
    assert!(result.is_success());
    assert!(result.node_output(&join).is_none());
    let (_, saved) = stores.get_state(id).await.unwrap().unwrap();
    assert_eq!(saved["node_states"][join.as_str()]["state"], "skipped");
}

/// The first resume completes the overdue wait; the second one starts from the
/// evidence that the first left, as after a crash before `b` started.
#[tokio::test]
async fn a_completed_wait_keeps_its_unfinished_output_from_the_next_node() {
    let (a, b) = (node_key!("a"), node_key!("b"));
    let workflow = make_workflow(
        vec![
            NodeDefinition::new(a.clone(), "A", "core", "echo").unwrap(),
            NodeDefinition::new(b.clone(), "B", "core", "echo").unwrap(),
        ],
        vec![Connection::new(a.clone(), b.clone())],
    );
    let picture = nebula_action::ActionOutput::Deferred(Box::new(nebula_action::DeferredOutput {
        handle_id: "job".to_owned(),
        resolution: nebula_action::Resolution::Await {
            channel_id: "drawn".to_owned(),
        },
        expected: nebula_action::ExpectedOutput::Dynamic,
        progress: None,
        producer: nebula_action::Producer {
            kind: nebula_action::ProducerKind::AiModel,
            name: None,
            version: None,
        },
        retry: None,
        timeout: None,
    }));
    let wait = ActionResult::Wait {
        condition: WaitCondition::Duration {
            duration: Duration::from_secs(1),
        },
        timeout: None,
        partial_output: Some(picture),
    };
    let mut evidence = checkpoint::action_checkpoint(&wait).unwrap();

    for state_of_a in [NodeState::Waiting, NodeState::Completed] {
        let registry = Arc::new(ActionRegistry::new());
        registry
            .register_stateless_instance(CheckpointEcho(EchoHandler))
            .expect("valid test catalog definition");
        let stores = TestStores::new();
        let (engine, _) = make_engine(registry);
        let id = ExecutionId::new();
        let mut state = ExecutionState::new(id, workflow.id, &[a.clone(), b.clone()]);
        state.transition_status(ExecutionStatus::Running).unwrap();
        state.start_node_attempt(a.clone()).unwrap();
        state.transition_node(a.clone(), state_of_a).unwrap();
        if state_of_a == NodeState::Waiting {
            let overdue = Utc::now() - chrono::TimeDelta::seconds(1);
            let node = state.node_states.get_mut(&a).unwrap();
            node.arm_wait_completion(overdue);
        }
        let nodes = state.checkpoint.as_mut().unwrap();
        nodes.insert(a.clone(), evidence);

        let engine = stores
            .attach_exact(engine, &workflow, serde_json::to_value(state).unwrap())
            .await;
        let result = engine
            .resume_execution(&crate::store_seam::single_tenant_scope(), id)
            .await
            .unwrap();
        assert!(!result.is_success(), "a was {state_of_a:?}");
        assert!(result.node_errors[&b].contains("not ready yet"));

        let (_, saved) = stores.get_state(id).await.unwrap().unwrap();
        let saved = &saved["checkpoint"]["nodes"][a.as_str()];
        assert_eq!(saved["kind"], "timer_completed");
        evidence = serde_json::from_value(saved.clone()).unwrap();
    }
}

#[tokio::test]
async fn resume_counts_distinct_ports_from_same_source_once_each() {
    let registry = Arc::new(ActionRegistry::new());
    registry
        .register_stateless_instance(CheckpointEcho(EchoHandler))
        .expect("valid test catalog definition");
    let stores = TestStores::new();
    let (engine, _) = make_engine(registry);
    let a = node_key!("a");
    let b = node_key!("b");
    let workflow = make_workflow(
        vec![
            NodeDefinition::new(a.clone(), "A", "core", "echo").unwrap(),
            NodeDefinition::new(b.clone(), "B", "core", "echo").unwrap(),
        ],
        vec![
            Connection::new(a.clone(), b.clone()),
            Connection::new(a.clone(), b.clone()).with_from_port(port_key!("error")),
        ],
    );
    let id = ExecutionId::new();
    let mut state = ExecutionState::new(id, workflow.id, &[a.clone(), b.clone()]);
    state.transition_status(ExecutionStatus::Running).unwrap();
    completed(
        &mut state,
        &a,
        &ActionResult::success(serde_json::json!("committed")),
    );
    let engine = stores
        .attach_exact(engine, &workflow, serde_json::to_value(state).unwrap())
        .await;
    let result = engine
        .resume_execution(&crate::store_seam::single_tenant_scope(), id)
        .await
        .unwrap();
    assert!(result.is_success());
    assert_eq!(
        result.node_output(&b),
        Some(&serde_json::json!("committed"))
    );
}

#[tokio::test]
async fn checkpoint_commits_only_processed_node_and_replaces_partial_output() {
    let stores = TestStores::new();
    let (engine, _) = make_engine(Arc::new(ActionRegistry::new()));
    let engine = stores.attach(engine);
    let scope = crate::store_seam::single_tenant_scope();
    let a = node_key!("a");
    let b = node_key!("b");
    let id = ExecutionId::new();
    let mut state = ExecutionState::new(id, WorkflowId::new(), &[a.clone(), b.clone()]);
    state.transition_status(ExecutionStatus::Running).unwrap();
    state.start_node_attempt(a.clone()).unwrap();
    state.start_node_attempt(b.clone()).unwrap();
    stores
        .inject_state(id, state.workflow_id, serde_json::to_value(&state).unwrap())
        .await;
    let fence = stores
        .execution
        .acquire_lease(
            &scope,
            &id.to_string(),
            "checkpoint-test",
            Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    let outputs = Arc::new(DashMap::new());
    outputs.insert(a.clone(), serde_json::json!("partial"));
    outputs.insert(b.clone(), serde_json::json!("unprocessed sibling secret"));
    let mut version = 0;
    state
        .override_node_state(a.clone(), NodeState::Waiting)
        .unwrap();
    let wait = ActionResult::Wait {
        condition: WaitCondition::Duration {
            duration: Duration::from_secs(1),
        },
        timeout: None,
        partial_output: Some(nebula_action::ActionOutput::Value(serde_json::json!(
            "partial"
        ))),
    };
    engine
        .checkpoint_node(
            &scope,
            id,
            a.clone(),
            Some(checkpoint::action_checkpoint(&wait).unwrap()),
            &outputs,
            &mut state,
            &mut version,
            Some(fence),
            persistence::ParkRows::default(),
        )
        .await
        .unwrap();
    let (_, first) = stores.get_state(id).await.unwrap().unwrap();
    assert!(first["checkpoint"]["nodes"].get(b.as_str()).is_none());
    assert!(!first.to_string().contains("unprocessed sibling secret"));
    state
        .transition_node(a.clone(), NodeState::Completed)
        .unwrap();
    engine
        .checkpoint_node(
            &scope,
            id,
            a.clone(),
            Some(checkpoint::action_checkpoint(&ActionResult::skip("outputless")).unwrap()),
            &outputs,
            &mut state,
            &mut version,
            Some(fence),
            persistence::ParkRows::default(),
        )
        .await
        .unwrap();
    let evidence = state.checkpoint.as_ref().unwrap().nodes().get(&a).unwrap();
    assert!(checkpoint::checkpoint_output(evidence).unwrap().is_none());
    let (_, second) = stores.get_state(id).await.unwrap().unwrap();
    assert!(!second["checkpoint"].to_string().contains("partial"));
    stores
        .execution
        .release_lease(&scope, &id.to_string(), fence)
        .await
        .unwrap();
}

#[tokio::test]
async fn failed_checkpoint_does_not_install_candidate_for_a_later_write() {
    let stores = TestStores::new();
    let failing = Arc::new(FailAtCommitN::new(stores.execution.clone(), 1));
    let (engine, _) = make_engine(Arc::new(ActionRegistry::new()));
    let engine = engine.with_execution_stores(crate::store_seam::ExecutionStores {
        execution: failing,
        ..stores.execution_stores()
    });
    let scope = crate::store_seam::single_tenant_scope();
    let node = node_key!("node");
    let id = ExecutionId::new();
    let mut state = ExecutionState::new(id, WorkflowId::new(), std::slice::from_ref(&node));
    state.transition_status(ExecutionStatus::Running).unwrap();
    state.start_node_attempt(node.clone()).unwrap();
    stores
        .inject_state(id, state.workflow_id, serde_json::to_value(&state).unwrap())
        .await;
    let fence = stores
        .execution
        .acquire_lease(
            &scope,
            &id.to_string(),
            "checkpoint-test",
            Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    let outputs = Arc::new(DashMap::new());
    let mut version = 0;
    let error = engine
        .checkpoint_node(
            &scope,
            id,
            node.clone(),
            Some(
                checkpoint::action_checkpoint(&ActionResult::success(serde_json::json!(
                    "uncommitted"
                )))
                .unwrap(),
            ),
            &outputs,
            &mut state,
            &mut version,
            Some(fence),
            persistence::ParkRows::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, EngineError::CheckpointFailed { .. }));
    assert!(
        !state
            .checkpoint
            .as_ref()
            .unwrap()
            .nodes()
            .contains_key(&node)
    );
    // A later unrelated owner write must still contain only committed evidence.
    engine
        .checkpoint_node(
            &scope,
            id,
            node.clone(),
            None,
            &outputs,
            &mut state,
            &mut version,
            Some(fence),
            persistence::ParkRows::default(),
        )
        .await
        .unwrap();
    let (_, saved) = stores.get_state(id).await.unwrap().unwrap();
    assert!(!saved.to_string().contains("uncommitted"));
    stores
        .execution
        .release_lease(&scope, &id.to_string(), fence)
        .await
        .unwrap();
}

/// Every snapshot write carries the outputs of all completed nodes, so each
/// output must ride there once: in the node's checkpoint evidence, not again
/// as an inline copy in its successful attempt.
#[tokio::test]
async fn linear_run_snapshot_carries_each_node_output_once() {
    const NODES: usize = 100;
    const PAYLOAD_BYTES: usize = 4096;
    let registry = Arc::new(ActionRegistry::new());
    registry
        .register_stateless_instance(CoreEchoEntry(EchoHandler))
        .unwrap();
    let keys: Vec<NodeKey> = (0..NODES)
        .map(|index| NodeKey::new(format!("n{index:03}")).unwrap())
        .collect();
    let workflow = make_workflow(
        keys.iter()
            .map(|key| NodeDefinition::new(key.clone(), "echo", "core", "echo").unwrap())
            .collect(),
        keys.windows(2)
            .map(|pair| Connection::new(pair[0].clone(), pair[1].clone()))
            .collect(),
    );
    let base = Arc::new(nebula_storage::InMemoryExecutionStore::new());
    let stores = TestStores::with_execution(base.clone());
    stores.save_workflow(&workflow).await;
    let recorder = Arc::new(FailAtCommitN::new(base, 0));
    let payload = "p".repeat(PAYLOAD_BYTES);
    let (engine, _) = make_engine(registry);
    let (engine, id) = stores
        .accepted_engine_fixture(
            engine,
            &workflow,
            serde_json::json!(payload),
            ExecutionBudget::default(),
        )
        .await;
    let engine = engine.with_execution_stores(crate::store_seam::ExecutionStores {
        execution: recorder.clone(),
        ..stores.execution_stores()
    });

    let result = engine
        .resume_execution(&crate::store_seam::single_tenant_scope(), id)
        .await
        .unwrap();
    assert!(result.is_success());

    let sizes = recorder.committed_state_bytes.lock().unwrap().clone();
    assert!(sizes.len() >= NODES, "one commit per node: {sizes:?}");
    // Each node commit adds one copy of the echoed payload plus bounded
    // per-node metadata. An inline attempt copy would add a second copy.
    let growth_per_node = (sizes[NODES - 1] - sizes[0]) / (NODES - 1);
    assert!(
        growth_per_node < PAYLOAD_BYTES + PAYLOAD_BYTES / 2,
        "snapshot grows {growth_per_node} bytes per {PAYLOAD_BYTES}-byte node output"
    );
    let (_, saved) = stores.get_state(id).await.unwrap().unwrap();
    assert_eq!(
        saved.to_string().matches(payload.as_str()).count(),
        NODES + 1,
        "one checkpoint copy per node plus the workflow input"
    );
    let attempt = &saved["node_states"]["n050"]["attempts"][0];
    assert!(attempt["output"].is_null(), "{attempt}");
    assert_eq!(attempt["output_bytes"], PAYLOAD_BYTES + 2);
}

/// Listing projection of a fixture snapshot read straight from its JSON: some
/// fixtures store deliberately undecodable states, which list as `created`.
fn listing_of(state: &serde_json::Value) -> nebula_storage_port::ExecutionListing {
    fn field<T: serde::de::DeserializeOwned>(state: &serde_json::Value, key: &str) -> Option<T> {
        serde_json::from_value(state.get(key)?.clone()).ok()
    }
    nebula_storage_port::ExecutionListing::new(
        field(state, "status").unwrap_or(nebula_storage_port::ExecutionListingStatus::Created),
        field(state, "started_at"),
        field(state, "completed_at"),
    )
}
