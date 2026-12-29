use super::*;
use nebula_core::{
    ExecutablePlanRevisionId, PluginSetId, WorkerFlavorRevisionId, WorkflowId, WorkflowVersionId,
};
use nebula_schema::{ModeField, ObjectField, Property, Schema, SecretField, ValuePath, field_key};
use serde_json::{Value, json};
use std::assert_matches;

const SECRET_PAYLOAD: &str = "credential-value-that-must-not-leak";
const ACTUAL_CONTRACT_DETAIL: &str = "registered-contract-v2";

#[test]
fn current_schema_policy_uses_its_own_plan_envelope() {
    let recorded = RecordedSchemaV1::new(ValidSchema::empty());
    assert_eq!(recorded.schema_wire_version, 3);
    assert_eq!(
        serde_json::to_value(recorded).unwrap()["schema"]["policy_version"],
        json!(2)
    );
}

#[test]
fn a_frozen_read_only_effect_record_keeps_its_wire_tag() {
    use crate::plan_effect::RecordedActionEffectV1;

    let frozen = json!("NoExternalEffects");
    let decoded: RecordedActionEffectV1 = serde_json::from_value(frozen.clone()).unwrap();
    assert!(decoded == RecordedActionEffectV1::ReadOnly);
    assert_eq!(serde_json::to_value(&decoded).unwrap(), frozen);
    assert!(serde_json::from_value::<RecordedActionEffectV1>(json!("ReadOnly")).is_err());
}

#[test]
fn a_journaled_effect_record_round_trips_and_rejects_unknown_protocols() {
    use crate::plan_effect::RecordedActionEffectV1;
    use nebula_action::{JournalProtocol, effect::ActionEffectContract};

    let contract = ActionEffectContract::Journaled(JournalProtocol::V1);
    let recorded = RecordedActionEffectV1::project(&contract).unwrap();
    let wire = serde_json::to_value(&recorded).unwrap();
    assert_eq!(wire, json!({ "Journaled": { "protocol_version": 1 } }));
    let decoded: RecordedActionEffectV1 = serde_json::from_value(wire).unwrap();
    assert!(decoded == recorded);
    assert_eq!(decoded.checked_contract().unwrap(), contract);

    let future: RecordedActionEffectV1 =
        serde_json::from_value(json!({ "Journaled": { "protocol_version": 2 } })).unwrap();
    assert!(future.checked_contract().is_err());
    assert!(
        serde_json::from_value::<RecordedActionEffectV1>(
            json!({ "Journaled": { "protocol_version": 1, "extra": true } })
        )
        .is_err()
    );
    assert!(serde_json::from_value::<RecordedActionEffectV1>(json!("Undeclared")).is_err());
}

#[test]
fn current_compiler_epoch_identifies_property_semantics_with_journaled_effects_and_agents() {
    assert_eq!(PlanEpoch::CURRENT.compiler_version(), 8);
    assert_eq!(PlanEpoch::CURRENT.canonical_hash_version(), 3);
    assert!(PlanEpoch::CURRENT.records_journaled_effects());
    assert!(PlanEpoch::CURRENT.records_agent_kind());
    assert!(!PlanEpoch::GraphV5.records_journaled_effects());
    assert!(PlanEpoch::GraphV6.records_journaled_effects());
    for epoch in [
        PlanEpoch::GraphV1,
        PlanEpoch::GraphV3,
        PlanEpoch::GraphV4Legacy,
        PlanEpoch::GraphV4,
        PlanEpoch::GraphV5,
        PlanEpoch::GraphV6,
    ] {
        assert!(!epoch.records_agent_kind());
    }
    assert_eq!(
        PlanEpoch::from_record(COMPILER_VERSION_GRAPH_V5, CANONICAL_HASH_VERSION_V3),
        Some(PlanEpoch::GraphV5),
        "epoch-5 records stay readable"
    );
    assert_eq!(
        PlanEpoch::from_record(COMPILER_VERSION_GRAPH_V6, CANONICAL_HASH_VERSION_V3),
        Some(PlanEpoch::GraphV6),
        "epoch-6 records stay readable"
    );
}

/// `effect_epoch_record` with its action recorded as an agent.
fn agent_epoch_record(
    epoch: PlanEpoch,
    effect: crate::plan_effect::RecordedActionEffectV1,
) -> RecordedExecutablePlanRevisionV1 {
    let mut record = effect_epoch_record(epoch, effect);
    record.content.actions[0].kind = RecordedActionKindV1::Agent;
    reseal(&mut record);
    record
}

#[test]
fn only_the_agent_epoch_admits_an_agent_kind_record() {
    use crate::plan_effect::RecordedActionEffectV1;

    let journaled = || RecordedActionEffectV1::Journaled {
        protocol_version: 1,
    };
    let current = agent_epoch_record(PlanEpoch::GraphV7, journaled());
    assert_eq!(
        current.claimed_id.to_string(),
        "27547dbf08a4053e91f9c5795fadd8901310f6a84233dd4b1d834418e697eaff",
        "the epoch-7 Agent record identity is a frozen golden vector"
    );
    let encoded = serde_json::to_vec(&current).unwrap();
    let loaded =
        ExecutablePlanRevision::try_from_recorded_v1(serde_json::from_slice(&encoded).unwrap())
            .expect("epoch 7 records agent kinds");
    assert_eq!(loaded.id(), current.claimed_id);
    assert_eq!(
        serde_json::to_vec(&RecordedExecutablePlanRevisionV1::from(&loaded)).unwrap(),
        encoded
    );

    // Earlier epochs froze a kind grammar without Agent: an agent record
    // relabelled as one of them is never reinterpreted, even with a valid
    // seal and an effect the epoch's grammar holds.
    for (epoch, effect) in [
        (PlanEpoch::GraphV5, RecordedActionEffectV1::ReadOnly),
        (PlanEpoch::GraphV6, RecordedActionEffectV1::ReadOnly),
        (PlanEpoch::GraphV6, journaled()),
    ] {
        assert_matches!(
            ExecutablePlanRevision::try_from_recorded_v1(agent_epoch_record(epoch, effect)),
            Err(ExecutablePlanIntegrityError::NonCanonical {
                section: "actions.kind"
            })
        );
    }
    ExecutablePlanRevision::try_from_recorded_v1(agent_epoch_record(
        PlanEpoch::GraphV7,
        RecordedActionEffectV1::ReadOnly,
    ))
    .expect("epoch 7 records a read-only agent");

    // An agent runs only without capability gating; no compiler records one.
    let mut gated = agent_epoch_record(PlanEpoch::GraphV7, journaled());
    gated.content.actions[0].isolation = RecordedIsolationV1::CapabilityGated;
    reseal(&mut gated);
    assert_matches!(
        ExecutablePlanRevision::try_from_recorded_v1(gated),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "actions.isolation"
        })
    );
}

/// `fixture_record` at `epoch` with its action's effect replaced by `effect`.
fn effect_epoch_record(
    epoch: PlanEpoch,
    effect: crate::plan_effect::RecordedActionEffectV1,
) -> RecordedExecutablePlanRevisionV1 {
    let mut record = fixture_record();
    label(
        &mut record,
        epoch.compiler_version(),
        epoch.canonical_hash_version(),
    );
    record.content.actions[0].effect_contract = Some(effect);
    reseal(&mut record);
    record
}

#[test]
fn only_the_journaled_epoch_admits_a_journaled_effect_record() {
    use crate::plan_effect::RecordedActionEffectV1;

    let journaled = || RecordedActionEffectV1::Journaled {
        protocol_version: 1,
    };
    let current = effect_epoch_record(PlanEpoch::GraphV6, journaled());
    assert_eq!(
        current.claimed_id.to_string(),
        "61ef9b245b264410fe697345dfd5c82571d89bce16ba83372bbf180be41bd607",
        "the epoch-6 Journaled record identity is a frozen golden vector"
    );
    let encoded = serde_json::to_vec(&current).unwrap();
    let loaded =
        ExecutablePlanRevision::try_from_recorded_v1(serde_json::from_slice(&encoded).unwrap())
            .expect("epoch 6 records Journaled effects");
    assert_eq!(loaded.id(), current.claimed_id);
    assert_eq!(
        serde_json::to_vec(&RecordedExecutablePlanRevisionV1::from(&loaded)).unwrap(),
        encoded
    );

    // Epoch 5 froze a grammar without Journaled: the same bytes relabelled
    // as epoch 5 are never reinterpreted, even with a valid seal.
    let relabelled = effect_epoch_record(PlanEpoch::GraphV5, journaled());
    assert_matches!(
        ExecutablePlanRevision::try_from_recorded_v1(relabelled),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "actions.effects"
        })
    );

    // Epoch 5 records read exactly as before.
    let legacy = effect_epoch_record(PlanEpoch::GraphV5, RecordedActionEffectV1::ReadOnly);
    let loaded = ExecutablePlanRevision::try_from_recorded_v1(legacy.clone())
        .expect("an epoch-5 read-only record stays readable");
    assert_eq!(loaded.id(), legacy.claimed_id);
}

#[test]
fn the_epoch_header_refuses_unknown_epochs_before_the_body() {
    let header = |record: &RecordedExecutablePlanRevisionV1| {
        serde_json::from_value::<RecordedPlanEpochV1>(serde_json::to_value(record).unwrap())
            .unwrap()
    };
    for epoch in [
        PlanEpoch::GraphV5,
        PlanEpoch::GraphV6,
        PlanEpoch::GraphV7,
        PlanEpoch::GraphV8,
    ] {
        let record =
            effect_epoch_record(epoch, crate::plan_effect::RecordedActionEffectV1::ReadOnly);
        header(&record).check().unwrap();
    }

    // A future epoch whose body carries an effect variant this reader's
    // closed grammar cannot decode is refused by its header alone.
    let mut future = serde_json::to_value(effect_epoch_record(
        PlanEpoch::GraphV7,
        crate::plan_effect::RecordedActionEffectV1::ReadOnly,
    ))
    .unwrap();
    future["compiler_version"] = json!(COMPILER_VERSION_GRAPH_V8 + 1);
    future["content"]["actions"][0]["effect_contract"] = json!({ "FutureEffect": {} });
    assert!(serde_json::from_value::<RecordedExecutablePlanRevisionV1>(future.clone()).is_err());
    let header = serde_json::from_value::<RecordedPlanEpochV1>(future).unwrap();
    assert_matches!(
        header.check(),
        Err(ExecutablePlanIntegrityError::UnsupportedFormat)
    );

    let mut legacy = fixture_record();
    legacy.compiler_version = COMPILER_VERSION_GRAPH_V4;
    assert_matches!(
        serde_json::from_value::<RecordedPlanEpochV1>(serde_json::to_value(&legacy).unwrap())
            .unwrap()
            .check(),
        Err(ExecutablePlanIntegrityError::UnsupportedSchemaPolicy)
    );
}

#[test]
fn recorded_schema_rejects_ambiguous_policy_markers() {
    for schema in [
        r#"{"policy_version":1,"policy_version":2,"fields":[]}"#,
        r#"{"policy_version":2,"policy_version":2,"fields":[]}"#,
        r#"{"fields":[{}],"fields":[],"policy_version":2}"#,
    ] {
        let wire = format!(r#"{{"schema_wire_version":3,"schema":{schema}}}"#);
        assert!(serde_json::from_str::<RecordedSchemaV1>(&wire).is_err());
    }
}

#[test]
fn current_plan_cannot_promote_historical_schema_at_any_catalog_site() {
    for site in 0..4 {
        let mut record = match site {
            2 => resource_binding_record("primary"),
            3 => credential_binding_record("primary", Capabilities::REFRESHABLE.bits()),
            _ => fixture_record(),
        };
        let schema = match site {
            0 => &mut record.content.actions[0].input_schema,
            1 => &mut record.content.actions[0].output_schema,
            2 => &mut record.content.resources[0].configuration_schema,
            _ => &mut record.content.credentials[0].properties_schema,
        };
        *schema = recorded_schema(historical_schema(&schema.schema));
        reseal(&mut record);
        let bytes = serde_json::to_vec(&record).unwrap();
        let evidence: RecordedExecutablePlanRevisionV1 = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(serde_json::to_vec(&evidence).unwrap(), bytes);
        assert_matches!(
            ExecutablePlanRevision::try_from(evidence),
            Err(ExecutablePlanIntegrityError::UnsupportedSchemaPolicy)
        );
    }
}

#[test]
fn legacy_scalar_envelope_two_preserves_its_bytes_without_current_authority() {
    let bytes = r#"{"schema_wire_version":2,"schema":{"kind":"scalar","scalar":{"version":1,"type":"null"}}}"#;
    let schema: RecordedSchemaV1 = serde_json::from_str(bytes).unwrap();
    assert_eq!(serde_json::to_string(&schema).unwrap(), bytes);
    assert_eq!(schema.schema.policy_version(), 1);
    assert_matches!(
        validate_schema(&schema, "actions.input_schema", PlanEpoch::CURRENT),
        Err(ExecutablePlanIntegrityError::UnsupportedSchemaPolicy)
    );
}

fn diagnostic(
    code: &str,
    path: &str,
    expected: &str,
    actual: &str,
    remediation: &str,
) -> ActivationDiagnostic {
    ActivationDiagnostic::new(code, path, expected, actual, remediation)
        .expect("the fixture uses non-empty diagnostic fields")
}

#[test]
fn activation_diagnostics_reject_empty_fields_sort_dedupe_and_redact() {
    assert!(ActivationDiagnostic::new("", "graph.node", "expected", "actual", "fix").is_none());
    assert!(ActivationDiagnostic::new("E002", "graph.node", "expected", "", "fix").is_none());

    let later = diagnostic(
        "E002",
        "graph.node[2]",
        "registered action",
        ACTUAL_CONTRACT_DETAIL,
        "install the action",
    );
    let earlier = diagnostic(
        "E001",
        "graph.node[1]",
        "compatible schema",
        ACTUAL_CONTRACT_DETAIL,
        "update the parameter",
    );
    let error = PlanCompilationError::new(vec![later, earlier.clone(), earlier.clone()])
        .expect("the fixture has diagnostics");

    assert_eq!(
        error.diagnostics(),
        &[
            earlier.clone(),
            diagnostic(
                "E002",
                "graph.node[2]",
                "registered action",
                ACTUAL_CONTRACT_DETAIL,
                "install the action",
            )
        ]
    );
    assert!(!format!("{error}").contains(ACTUAL_CONTRACT_DETAIL));
    assert!(!format!("{error:?}").contains(ACTUAL_CONTRACT_DETAIL));
    assert!(!format!("{earlier}").contains(ACTUAL_CONTRACT_DETAIL));
    assert!(!format!("{earlier:?}").contains(ACTUAL_CONTRACT_DETAIL));
    assert!(PlanCompilationError::new(Vec::new()).is_none());
}

/// Every integrity rejection reports all five activation-diagnostic fields.
///
/// The list is exhaustive by construction: `activation_diagnostics` matches
/// the enum without a wildcard, so a new variant fails to compile there
/// before it can reach a caller with a missing field.
#[test]
fn every_plan_integrity_rejection_reports_all_five_fields() {
    use nebula_error::ActivationDiagnostics;

    let rejections = [
        ExecutablePlanIntegrityError::UnsupportedFormat,
        ExecutablePlanIntegrityError::UnsupportedSchemaPolicy,
        ExecutablePlanIntegrityError::NonCanonical {
            section: "bindings",
        },
        ExecutablePlanIntegrityError::ConvertersUnsupported,
        ExecutablePlanIntegrityError::UnknownCredentialCapability,
        ExecutablePlanIntegrityError::CanonicalEncoding,
        ExecutablePlanIntegrityError::RevisionIdMismatch {
            claimed: ExecutablePlanRevisionId::from_bytes([0x11; 32]),
            computed: ExecutablePlanRevisionId::from_bytes([0x22; 32]),
        },
    ];

    for rejection in &rejections {
        let diagnostics = rejection.activation_diagnostics();
        assert!(
            !diagnostics.is_empty(),
            "a rejection with nothing to report is not actionable"
        );
        for reported in diagnostics {
            for field in [
                reported.code(),
                reported.path(),
                reported.expected(),
                reported.actual(),
                reported.remediation(),
            ] {
                assert!(
                    !field.trim().is_empty(),
                    "activation diagnostics require all five fields"
                );
            }
        }
    }
}

/// A compilation rejection hands its diagnostics through already canonical,
/// so two runs over the same workflow report the same sequence.
#[test]
fn compilation_diagnostics_come_through_canonically_ordered() {
    use nebula_error::ActivationDiagnostics;

    let later = diagnostic("E002", "/nodes/b", "a contract", "second", "fix it");
    let earlier = diagnostic("E001", "/nodes/a", "a contract", "first", "fix it");
    let error = PlanCompilationError::new(vec![later.clone(), earlier.clone(), earlier.clone()])
        .expect("the fixture has diagnostics");

    assert_eq!(error.activation_diagnostics(), vec![earlier, later]);
}

fn recorded_semver(major: u64, minor: u64, patch: u64) -> RecordedSemverV1 {
    RecordedSemverV1 {
        major,
        minor,
        patch,
        pre: String::new(),
        build: String::new(),
    }
}

fn recorded_schema(schema: ValidSchema) -> RecordedSchemaV1 {
    RecordedSchemaV1::new(schema)
}

fn historical_schema(schema: &ValidSchema) -> ValidSchema {
    let mut wire = serde_json::to_value(schema).unwrap();
    wire.as_object_mut().unwrap().remove("policy_version");
    serde_json::from_value(wire).expect("historical definition remains structural evidence")
}

/// Label `record` as one of another epoch, in the grammar that epoch has for
/// the workflow format and for a node without parameters.
fn label(record: &mut RecordedExecutablePlanRevisionV1, compiler: u16, hash: u16) {
    record.compiler_version = compiler;
    record.canonical_hash_version = hash;
    record.manifest.workflow_definition_schema_version = if compiler >= COMPILER_VERSION_GRAPH_V8 {
        nebula_workflow::CURRENT_SCHEMA_VERSION
    } else {
        TAGGED_PARAMETERS_WORKFLOW_VERSION
    };
    for node in &mut record.content.nodes {
        if node.parameters.is_empty() {
            node.parameters = parameters(compiler, []);
        }
    }
}

/// The parameters of a node as `compiler` records them.
fn parameters<const N: usize>(
    compiler: u16,
    values: [(&str, RecordedParameterValueV1); N],
) -> RecordedParametersV1 {
    let tagged = RecordedParametersV1::Tagged(
        values
            .into_iter()
            .map(|(key, value)| RecordedParameterV1 {
                key: key.into(),
                value,
            })
            .collect(),
    );
    if compiler >= COMPILER_VERSION_GRAPH_V8 {
        RecordedParametersV1::Sourced(tagged.node_parameters().unwrap().into_owned())
    } else {
        tagged
    }
}

fn current_parameters<const N: usize>(
    values: [(&str, RecordedParameterValueV1); N],
) -> RecordedParametersV1 {
    parameters(PlanEpoch::CURRENT.compiler_version(), values)
}

fn literal(value: Value) -> RecordedParameterValueV1 {
    RecordedParameterValueV1::Literal { value }
}

fn historical_fixture_record() -> RecordedExecutablePlanRevisionV1 {
    let mut record = fixture_record();
    label(
        &mut record,
        COMPILER_VERSION_GRAPH_V1,
        CANONICAL_HASH_VERSION_V1,
    );
    for action in &mut record.content.actions {
        action.effect_contract = None;
        action.input_schema = recorded_schema(historical_schema(&action.input_schema.schema));
        action.output_schema = recorded_schema(historical_schema(&action.output_schema.schema));
    }
    reseal(&mut record);
    record
}

fn empty_dependencies() -> RecordedDependenciesV1 {
    RecordedDependenciesV1 {
        credentials: Vec::new().into_boxed_slice(),
        resources: Vec::new().into_boxed_slice(),
        slots: Vec::new().into_boxed_slice(),
    }
}

fn minimal_action(dependencies: RecordedDependenciesV1) -> RecordedActionV1 {
    RecordedActionV1 {
        effect_contract: Some(crate::plan_effect::RecordedActionEffectV1::ReadOnly),
        gate: false,
        key: "demo.echo".into(),
        plugin_key: "demo".into(),
        version: recorded_semver(1, 0, 0),
        kind: RecordedActionKindV1::Stateless,
        isolation: RecordedIsolationV1::None,
        checkpoint_policy: RecordedCheckpointPolicyV1::Inherit,
        max_concurrent: None,
        inputs: vec![RecordedInputPortV1::Flow { key: "in".into() }].into_boxed_slice(),
        outputs: vec![RecordedOutputPortV1::Flow {
            key: "out".into(),
            flow_kind: RecordedFlowKindV1::Main,
        }]
        .into_boxed_slice(),
        input_schema: recorded_schema(ValidSchema::empty()),
        output_schema: recorded_schema(ValidSchema::empty()),
        dependencies,
    }
}

fn minimal_node(id: &str) -> RecordedNodeV1 {
    RecordedNodeV1 {
        id: id.into(),
        plugin_key: "demo".into(),
        action_key: "demo.echo".into(),
        action_version: recorded_semver(1, 0, 0),
        parameters: current_parameters([]),
        retry_policy: None,
        timeout: None,
        rate_limit: None,
        enabled: true,
    }
}

fn workflow_config() -> RecordedWorkflowConfigV1 {
    RecordedWorkflowConfigV1 {
        timeout: None,
        max_parallel_nodes: 1,
        checkpointing: RecordedCheckpointingV1 {
            enabled: true,
            interval: None,
        },
        retry_policy: None,
        error_strategy: RecordedErrorStrategyV1::FailFast,
    }
}

fn resource_binding(slot_key: &str, selector: &str) -> RecordedBindingV1 {
    RecordedBindingV1 {
        site: RecordedBindingSiteV1::Node("fetch".into()),
        slot_key: slot_key.into(),
        selector: selector.into(),
        selector_provenance: Some(RecordedBindingSelectorProvenanceV1::ResourceIdOverride),
        contract: RecordedBindingContractV1::Resource {
            key: "demo.client".into(),
            version: recorded_semver(1, 0, 0),
        },
        required: true,
        lazy: false,
    }
}

fn credential_binding(slot_key: &str, selector: &str, capability_bits: u8) -> RecordedBindingV1 {
    RecordedBindingV1 {
        site: RecordedBindingSiteV1::Node("fetch".into()),
        slot_key: slot_key.into(),
        selector: selector.into(),
        selector_provenance: Some(RecordedBindingSelectorProvenanceV1::CredentialIdOverride),
        contract: RecordedBindingContractV1::Credential {
            key: "demo.oauth".into(),
            version: recorded_semver(2, 1, 0),
            required_capability_bits: capability_bits,
        },
        required: true,
        lazy: true,
    }
}

fn reseal(record: &mut RecordedExecutablePlanRevisionV1) {
    record.claimed_id = record
        .recomputed_id()
        .expect("the fixture is canonical and hashable");
}

fn fixture_record() -> RecordedExecutablePlanRevisionV1 {
    let mut record = RecordedExecutablePlanRevisionV1 {
        record_version: RECORD_VERSION_V1,
        compiler_version: PlanEpoch::CURRENT.compiler_version(),
        canonical_hash_version: PlanEpoch::CURRENT.canonical_hash_version(),
        profile: RecordedPlanProfileV1::GraphV1,
        claimed_id: ExecutablePlanRevisionId::from_bytes([0; 32]),
        workflow_version_id: WorkflowVersionId::from_bytes([1; 16]),
        plugin_set_id: PluginSetId::from_bytes([2; 32]),
        worker_flavor_revision_id: WorkerFlavorRevisionId::from_bytes([3; 32]),
        manifest: RecordedPlanManifestV1 {
            workflow_definition_schema_version: nebula_workflow::CURRENT_SCHEMA_VERSION,
            workflow_id: WorkflowId::from_bytes([4; 16]),
            workflow_semantic_version: RecordedWorkflowVersionV1 {
                major: 1,
                minor: 2,
                patch: 3,
                pre: None,
                build: None,
            },
        },
        content: RecordedGraphContentV1 {
            plugins: vec![RecordedPluginV1 {
                key: "demo".into(),
                version: recorded_semver(1, 0, 0),
            }]
            .into_boxed_slice(),
            nodes: vec![minimal_node("fetch")].into_boxed_slice(),
            connections: Vec::new().into_boxed_slice(),
            actions: vec![minimal_action(empty_dependencies())].into_boxed_slice(),
            resources: Vec::new().into_boxed_slice(),
            credentials: Vec::new().into_boxed_slice(),
            triggers: Vec::new().into_boxed_slice(),
            variables: Vec::new().into_boxed_slice(),
            workflow_config: workflow_config(),
            converters: Vec::new().into_boxed_slice(),
        },
        bindings: Vec::new().into_boxed_slice(),
    };
    reseal(&mut record);
    record
}

fn resource_binding_record(selector: &str) -> RecordedExecutablePlanRevisionV1 {
    let mut record = fixture_record();
    record.content.resources = vec![RecordedResourceV1 {
        key: "demo.client".into(),
        plugin_key: "demo".into(),
        version: recorded_semver(1, 0, 0),
        configuration_schema: recorded_schema(ValidSchema::empty()),
        dependencies: empty_dependencies(),
    }]
    .into_boxed_slice();
    record.content.actions[0].dependencies.slots = vec![RecordedSlotV1::Resource {
        slot_key: "client".into(),
        default_selector: "primary".into(),
        contract_key: "demo.client".into(),
        required: true,
        lazy: false,
    }]
    .into_boxed_slice();
    record.bindings = vec![resource_binding("client", selector)].into_boxed_slice();
    reseal(&mut record);
    record
}

#[test]
fn historical_checkpoint_policies_are_readable_but_cannot_project() {
    for policy in [
        RecordedCheckpointPolicyV1::OnePass,
        RecordedCheckpointPolicyV1::Stepwise,
        RecordedCheckpointPolicyV1::ForcedHandoff,
    ] {
        for trigger_only in [false, true] {
            let mut record = fixture_record();
            if trigger_only {
                let mut trigger = minimal_action(empty_dependencies());
                trigger.key = "demo.trigger".into();
                trigger.kind = RecordedActionKindV1::Trigger;
                trigger.checkpoint_policy = policy.clone();
                record.content.actions = vec![record.content.actions[0].clone(), trigger].into();
                record.content.triggers = vec![RecordedTriggerV1 {
                    id: "start".into(),
                    plugin_key: "demo".into(),
                    action_key: "demo.trigger".into(),
                    action_version: recorded_semver(1, 0, 0),
                    configuration: json!({}),
                }]
                .into();
            } else {
                record.content.actions[0].checkpoint_policy = policy.clone();
            }
            reseal(&mut record);
            let wire = serde_json::to_vec(&record).expect("historical record serializes");
            let decoded = serde_json::from_slice(&wire).expect("historical record decodes");
            let plan = ExecutablePlanRevision::try_from_recorded_v1(decoded)
                .expect("historical checkpoint tags pass structural integrity");
            assert_eq!(serde_json::to_vec(plan.recorded()).unwrap(), wire);
            assert_matches!(
                plan.execution_graph(),
                Err(crate::ExecutionGraphProjectionError::UnsupportedCheckpointPolicy)
            );
        }
    }
}

fn credential_binding_record(
    selector: &str,
    required_capability_bits: u8,
) -> RecordedExecutablePlanRevisionV1 {
    let mut record = fixture_record();
    record.content.credentials = vec![RecordedCredentialV1 {
        key: "demo.oauth".into(),
        plugin_key: "demo".into(),
        version: recorded_semver(2, 1, 0),
        pattern: RecordedAuthPatternV1::OAuth2,
        properties_schema: recorded_schema(ValidSchema::empty()),
        capability_bits: Capabilities::REFRESHABLE.bits(),
    }]
    .into_boxed_slice();
    record.content.actions[0].dependencies.slots = vec![RecordedSlotV1::Credential {
        slot_key: "auth".into(),
        default_selector: "primary".into(),
        contract_key: "demo.oauth".into(),
        required: true,
        lazy: true,
    }]
    .into_boxed_slice();
    record.bindings = vec![credential_binding(
        "auth",
        selector,
        required_capability_bits,
    )]
    .into_boxed_slice();
    reseal(&mut record);
    record
}

fn object_with_secret_default(default: Value) -> ValidSchema {
    let field = Property::from(
        ObjectField::new(field_key!("auth"))
            .property(SecretField::new(field_key!("token")))
            .default(default),
    );
    serde_json::from_value(json!({ "fields": [serde_json::to_value(field).unwrap()] }))
        .expect("historical schema wire remains readable as legacy evidence")
}

fn mode_with_secret_default(default: Value) -> ValidSchema {
    let field = Property::from(
        ModeField::new(field_key!("auth"))
            .variant("token", "Token", SecretField::new(field_key!("token")))
            .default(default),
    );
    serde_json::from_value(json!({ "fields": [serde_json::to_value(field).unwrap()] }))
        .expect("historical schema wire remains readable as legacy evidence")
}

#[test]
fn checked_record_rejects_forged_id_and_unknown_fields() {
    let record = fixture_record();
    let mut forged = record.clone();
    forged.claimed_id = ExecutablePlanRevisionId::from_bytes([9; 32]);

    assert!(matches!(
        ExecutablePlanRevision::try_from_recorded_v1(forged),
        Err(ExecutablePlanIntegrityError::RevisionIdMismatch { .. })
    ));

    let mut encoded = serde_json::to_value(record).expect("the record serializes");
    encoded
        .as_object_mut()
        .expect("a record is a JSON object")
        .insert("future_field".into(), json!(true));
    let error = serde_json::from_value::<RecordedExecutablePlanRevisionV1>(encoded)
        .expect_err("unknown top-level record fields must fail closed");
    assert!(error.to_string().contains("unknown field"));
}

#[test]
fn minimal_typed_record_is_integrity_valid() {
    let record = fixture_record();
    let plan = ExecutablePlanRevision::try_from(record)
        .expect("the fixture is a fully closed Graph-v1 record");
    assert!(plan.bindings().is_empty());
}

#[test]
fn effect_lookup_distinguishes_current_declarations_from_unknown_actions() {
    let plan = ExecutablePlanRevision::try_from(fixture_record())
        .expect("the fixture is a fully closed Graph-v1 record");

    assert_eq!(
        plan.action_effect_contract(&ActionKey::new("demo.echo").unwrap())
            .unwrap(),
        PlanActionEffectContract::Declared(nebula_action::effect::ActionEffectContract::ReadOnly)
    );
    assert_eq!(
        plan.action_effect_contract(&ActionKey::new("demo.missing").unwrap())
            .unwrap(),
        PlanActionEffectContract::UnknownAction
    );
}

#[test]
fn graph_v1_hash_matches_literal_golden_and_independent_record_projection() {
    let record = historical_fixture_record();
    assert_eq!(record.compiler_version, COMPILER_VERSION_GRAPH_V1);
    assert_eq!(record.recomputed_id().unwrap(), record.claimed_id);
    assert_matches!(
        ExecutablePlanRevision::try_from(record.clone()),
        Err(ExecutablePlanIntegrityError::UnsupportedSchemaPolicy)
    );
    assert_eq!(
        record.claimed_id.to_string(),
        "f1e5fa3021749835b3bea5848df1d517d405e5a26b95d5ec597f872fd1ae8f79"
    );

    let mut projected = serde_json::to_value(&record).expect("record serializes");
    projected
        .as_object_mut()
        .expect("record is an object")
        .remove("claimed_id");
    let canonical = canonical_json_v1(&projected).expect("record projection is canonical");
    let mut independent = Sha256::new();
    independent.update([1]);
    independent.update((EXECUTABLE_PLAN_GRAPH_V1_DOMAIN.len() as u64).to_be_bytes());
    independent.update(EXECUTABLE_PLAN_GRAPH_V1_DOMAIN);
    independent.update([2]);
    independent.update((canonical.len() as u64).to_be_bytes());
    independent.update(canonical);
    let digest: [u8; 32] = independent.finalize().into();
    assert_eq!(
        record.claimed_id,
        ExecutablePlanRevisionId::from_bytes(digest)
    );
}

#[test]
fn compiler_effect_tuples_are_closed_and_legacy_fields_stay_absent() {
    for compiler in [
        COMPILER_VERSION_GRAPH_V1,
        COMPILER_VERSION_GRAPH_V3,
        COMPILER_VERSION_GRAPH_V4,
        COMPILER_VERSION_GRAPH_V5,
        COMPILER_VERSION_GRAPH_V6,
        COMPILER_VERSION_GRAPH_V7,
        COMPILER_VERSION_GRAPH_V8,
    ] {
        for hash in [
            CANONICAL_HASH_VERSION_V1,
            CANONICAL_HASH_VERSION_V2,
            CANONICAL_HASH_VERSION_V3,
        ] {
            for declared in [false, true] {
                let mut record = fixture_record();
                label(&mut record, compiler, hash);
                record.content.actions[0].effect_contract =
                    declared.then_some(crate::plan_effect::RecordedActionEffectV1::ReadOnly);
                reseal(&mut record);
                let expected = matches!(
                    compiler,
                    COMPILER_VERSION_GRAPH_V5
                        | COMPILER_VERSION_GRAPH_V6
                        | COMPILER_VERSION_GRAPH_V7
                        | COMPILER_VERSION_GRAPH_V8
                ) && hash == CANONICAL_HASH_VERSION_V3
                    && declared;
                assert_eq!(
                    ExecutablePlanRevision::try_from(record.clone()).is_ok(),
                    expected,
                    "compiler={compiler}, hash={hash}, declared={declared}"
                );
                if !declared {
                    assert!(
                        !serde_json::to_string(&record)
                            .unwrap()
                            .contains("effect_contract")
                    );
                }
            }
        }
    }
}

#[test]
fn scalar_aware_compiler_epoch_preserves_legacy_schema_bytes() {
    let mut record = historical_fixture_record();
    label(
        &mut record,
        COMPILER_VERSION_GRAPH_V4,
        CANONICAL_HASH_VERSION_V3,
    );
    record.content.actions[0].effect_contract =
        Some(crate::plan_effect::RecordedActionEffectV1::ReadOnly);
    reseal(&mut record);
    let encoded = serde_json::to_vec(&record).unwrap();
    let decoded: RecordedExecutablePlanRevisionV1 = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(decoded.recomputed_id().unwrap(), record.claimed_id);
    assert_eq!(serde_json::to_vec(&decoded).unwrap(), encoded);
    assert_eq!(
        serde_json::to_value(&record.content.actions[0].input_schema).unwrap(),
        json!({"schema_wire_version": 1, "schema": {"fields": []}})
    );

    let current_id = record.claimed_id;
    label(
        &mut record,
        COMPILER_VERSION_GRAPH_V3,
        CANONICAL_HASH_VERSION_V2,
    );
    reseal(&mut record);
    assert_ne!(current_id, record.claimed_id);
    assert_matches!(
        ExecutablePlanRevision::try_from(record),
        Err(ExecutablePlanIntegrityError::UnsupportedSchemaPolicy)
    );
}

#[test]
fn legacy_empty_record_never_decodes_as_null() {
    for (compiler, hash, effect) in [
        (COMPILER_VERSION_GRAPH_V1, CANONICAL_HASH_VERSION_V1, None),
        (
            COMPILER_VERSION_GRAPH_V3,
            CANONICAL_HASH_VERSION_V2,
            Some(crate::plan_effect::RecordedActionEffectV1::ReadOnly),
        ),
    ] {
        let mut record = historical_fixture_record();
        label(&mut record, compiler, hash);
        record.content.actions[0].effect_contract = effect;
        reseal(&mut record);
        let encoded = serde_json::to_vec(&record).unwrap();
        let decoded: RecordedExecutablePlanRevisionV1 = serde_json::from_slice(&encoded).unwrap();
        let schema = &decoded.content.actions[0].input_schema.schema;
        assert_eq!(schema.kind(), SchemaKind::Record);
        let report = schema
            .validate(AuthoredValue::from_data(json!({})).unwrap())
            .unwrap_err();
        assert!(
            report
                .errors()
                .any(|error| error.code() == "schema.unsupported_policy")
        );
        assert!(
            schema
                .validate(AuthoredValue::from_data(Value::Null).unwrap())
                .is_err()
        );
        assert_eq!(serde_json::to_vec(&decoded).unwrap(), encoded);
        assert_matches!(
            ExecutablePlanRevision::try_from(decoded),
            Err(ExecutablePlanIntegrityError::UnsupportedSchemaPolicy)
        );
    }
}

#[test]
fn scalar_schema_envelopes_require_current_policy_at_every_contract_site() {
    let scalar = nebula_schema::schema_of::<()>().unwrap();
    for site in ["input", "output", "resource", "credential"] {
        for compiler in [1, 3, 4, 5] {
            for wire_version in [1, 2, 3] {
                let mut record = match site {
                    "resource" => resource_binding_record("primary"),
                    "credential" => {
                        credential_binding_record("primary", Capabilities::REFRESHABLE.bits())
                    },
                    _ => fixture_record(),
                };
                label(&mut record, compiler, compiler_epoch_hash(compiler));
                record.content.actions[0].effect_contract =
                    (compiler != 1).then_some(crate::plan_effect::RecordedActionEffectV1::ReadOnly);
                let contract = match site {
                    "input" => &mut record.content.actions[0].input_schema,
                    "output" => &mut record.content.actions[0].output_schema,
                    "resource" => &mut record.content.resources[0].configuration_schema,
                    "credential" => &mut record.content.credentials[0].properties_schema,
                    _ => unreachable!("the fixture enumerates all contract sites"),
                };
                contract.schema = scalar.clone();
                contract.schema_wire_version = wire_version;
                if compiler >= COMPILER_VERSION_GRAPH_V4 {
                    match site {
                        "resource" => {
                            record.bindings[0].selector_provenance =
                                Some(RecordedBindingSelectorProvenanceV1::ResourceIdOverride);
                        },
                        "credential" => {
                            record.bindings[0].selector_provenance =
                                Some(RecordedBindingSelectorProvenanceV1::CredentialIdOverride);
                        },
                        _ => {},
                    }
                }
                reseal(&mut record);
                let encoded = serde_json::to_vec(&record).unwrap();
                let decoded = serde_json::from_slice::<RecordedExecutablePlanRevisionV1>(&encoded);
                if wire_version != 3 {
                    assert!(
                        decoded.is_err(),
                        "current policy must not decode under a legacy envelope"
                    );
                    continue;
                }
                let decoded = decoded.unwrap();
                let checked = ExecutablePlanRevision::try_from_recorded_v1(decoded);
                assert_eq!(
                    checked.is_ok(),
                    compiler == 5 && wire_version == 3,
                    "site={site}, compiler={compiler}, schema_wire={wire_version}: {checked:?}"
                );
                if let Ok(plan) = checked {
                    assert_eq!(
                        serde_json::to_vec(&RecordedExecutablePlanRevisionV1::from(&plan)).unwrap(),
                        encoded
                    );
                }
            }
        }
    }
}

fn compiler_epoch_hash(compiler: u16) -> u16 {
    match compiler {
        COMPILER_VERSION_GRAPH_V1 => CANONICAL_HASH_VERSION_V1,
        COMPILER_VERSION_GRAPH_V3 => CANONICAL_HASH_VERSION_V2,
        COMPILER_VERSION_GRAPH_V4 => CANONICAL_HASH_VERSION_V3,
        _ => CANONICAL_HASH_VERSION_V3,
    }
}

#[test]
fn scalar_schema_descriptor_versions_and_mixed_shapes_fail_closed() {
    for invalid in [
        json!({"kind": "scalar", "scalar": {"version": 2, "type": "null"}}),
        json!({"kind": "scalar", "scalar": {"type": "null"}}),
        json!({"kind": "scalar", "scalar": {"version": 1, "type": "future"}}),
        json!({"kind": "scalar", "scalar": {"version": 1, "type": "null"}, "fields": []}),
        json!({"kind": "scalar", "scalar": {"version": 1, "type": "null"}, "root_rules": []}),
        json!({"fields": [], "scalar": {"version": 1, "type": "null"}}),
        json!({"kind": "scalar", "scalar": {"version": 1, "type": "string", "unexpected": SECRET_PAYLOAD}}),
    ] {
        let error = serde_json::from_value::<RecordedSchemaV1>(json!({
            "schema_wire_version": 2, "schema": invalid,
        }))
        .err()
        .expect("a mixed or unsupported scalar wire must fail closed");
        assert!(!error.to_string().contains(SECRET_PAYLOAD));
        assert!(!format!("{error:?}").contains(SECRET_PAYLOAD));
    }
}

#[test]
fn scalar_compiler_does_not_relabel_legacy_record_any_or_union_schema_wire() {
    let union = ValidSchema::union(
        Property::mode(field_key!("choice")).variant(
            "text",
            "Text",
            Property::string(field_key!("text")),
        ),
        nebula_schema::SerdeTagging::External,
    )
    .unwrap();
    for schema in [ValidSchema::empty(), ValidSchema::any(), union] {
        let schema = historical_schema(&schema);
        for epoch in [PlanEpoch::GraphV1, PlanEpoch::GraphV3, PlanEpoch::GraphV4] {
            let mut record = historical_fixture_record();
            label(
                &mut record,
                epoch.compiler_version(),
                epoch.canonical_hash_version(),
            );
            record.content.actions[0].effect_contract = epoch
                .records_effect_contract()
                .then_some(crate::plan_effect::RecordedActionEffectV1::ReadOnly);
            record.content.actions[0].output_schema = RecordedSchemaV1::new(schema.clone());
            assert_eq!(
                record.content.actions[0].output_schema.schema_wire_version,
                1
            );
            reseal(&mut record);
            let encoded = serde_json::to_vec(&record).unwrap();
            let loaded: RecordedExecutablePlanRevisionV1 =
                serde_json::from_slice(&encoded).unwrap();
            assert_eq!(serde_json::to_vec(&loaded).unwrap(), encoded);
            assert_matches!(
                ExecutablePlanRevision::try_from(loaded),
                Err(ExecutablePlanIntegrityError::UnsupportedSchemaPolicy)
            );
            record.content.actions[0].output_schema.schema_wire_version =
                SCHEMA_WIRE_VERSION_SCALAR_V2;
            reseal(&mut record);
            std::assert_matches!(
                serde_json::from_value::<RecordedExecutablePlanRevisionV1>(
                    serde_json::to_value(record).unwrap()
                ),
                Err(_)
            );
        }
    }
}

#[test]
fn trigger_root_configuration_preserves_legacy_normalization_without_scalar_coercion() {
    let mut trigger = minimal_action(empty_dependencies());
    trigger.kind = RecordedActionKindV1::Trigger;
    for epoch in [PlanEpoch::GraphV1, PlanEpoch::GraphV3] {
        validate_trigger_configuration(&Value::Null, &trigger, epoch).unwrap();
        validate_trigger_configuration(&json!({}), &trigger, epoch).unwrap();
    }
    assert!(validate_trigger_configuration(&Value::Null, &trigger, PlanEpoch::GraphV4).is_err());
    validate_trigger_configuration(&json!({}), &trigger, PlanEpoch::GraphV4).unwrap();

    trigger.input_schema = RecordedSchemaV1::new(nebula_schema::schema_of::<()>().unwrap());
    validate_trigger_configuration(&Value::Null, &trigger, PlanEpoch::GraphV4).unwrap();
    assert!(validate_trigger_configuration(&json!({}), &trigger, PlanEpoch::GraphV4).is_err());
    trigger.input_schema = RecordedSchemaV1::new(nebula_schema::schema_of::<u8>().unwrap());
    validate_trigger_configuration(&json!(42), &trigger, PlanEpoch::GraphV4).unwrap();
    for invalid in [json!(256), json!(-1), json!("42"), json!({}), Value::Null] {
        assert!(validate_trigger_configuration(&invalid, &trigger, PlanEpoch::GraphV4).is_err());
    }
}

#[test]
fn effect_plan_hash_uses_new_domain_and_complete_record_projection() {
    let mut record = historical_fixture_record();
    label(
        &mut record,
        COMPILER_VERSION_GRAPH_V3,
        CANONICAL_HASH_VERSION_V2,
    );
    record.content.actions[0].effect_contract =
        Some(crate::plan_effect::RecordedActionEffectV1::ReadOnly);
    reseal(&mut record);
    let mut projected = serde_json::to_value(&record).unwrap();
    projected.as_object_mut().unwrap().remove("claimed_id");
    let canonical = canonical_json_v1(&projected).unwrap();
    let mut independent = Sha256::new();
    independent.update([1]);
    independent.update((EXECUTABLE_PLAN_GRAPH_V2_DOMAIN.len() as u64).to_be_bytes());
    independent.update(EXECUTABLE_PLAN_GRAPH_V2_DOMAIN);
    independent.update([2]);
    independent.update((canonical.len() as u64).to_be_bytes());
    independent.update(canonical);
    let digest: [u8; 32] = independent.finalize().into();
    assert_eq!(
        record.claimed_id,
        ExecutablePlanRevisionId::from_bytes(digest)
    );
    assert_matches!(
        ExecutablePlanRevision::try_from(record),
        Err(ExecutablePlanIntegrityError::UnsupportedSchemaPolicy)
    );
}

#[test]
fn intrinsic_error_edges_require_the_effect_aware_compiler() {
    let mut record = fixture_record();
    record.content.nodes = vec![minimal_node("source"), minimal_node("target")].into_boxed_slice();
    record.content.connections = vec![RecordedConnectionV1 {
        from_node: "source".into(),
        from_port: "error".into(),
        to_node: "target".into(),
        to_port: None,
    }]
    .into_boxed_slice();
    let mut legacy = record.clone();
    label(
        &mut legacy,
        COMPILER_VERSION_GRAPH_V1,
        CANONICAL_HASH_VERSION_V1,
    );
    reseal(&mut legacy);
    assert_matches!(
        ExecutablePlanRevision::try_from(legacy),
        Err(ExecutablePlanIntegrityError::UnsupportedSchemaPolicy)
    );
    reseal(&mut record);
    let plan = ExecutablePlanRevision::try_from(record).expect("intrinsic error edge is certified");
    assert_eq!(
        plan.execution_graph().unwrap().connections()[0]
            .from_port
            .as_ref()
            .unwrap()
            .as_str(),
        "error"
    );
}

#[test]
fn intrinsic_error_edges_cannot_name_a_support_port() {
    let support_port = RecordedInputPortV1::Support {
        key: "model".into(),
        required: false,
        multi: true,
        allowed_node_types: None,
        allowed_tags: None,
    };
    let edge = |from_port: &str| RecordedConnectionV1 {
        from_node: "source".into(),
        from_port: from_port.into(),
        to_node: "target".into(),
        to_port: Some("model".into()),
    };

    let mut record = fixture_record();
    record.content.actions[0].inputs =
        vec![RecordedInputPortV1::Flow { key: "in".into() }, support_port].into_boxed_slice();
    record.content.nodes = vec![minimal_node("source"), minimal_node("target")].into_boxed_slice();
    record.content.connections = vec![edge("out")].into_boxed_slice();
    reseal(&mut record);
    ExecutablePlanRevision::try_from(record.clone())
        .expect("a declared main flow edge into a support port is certified");

    // The error port is a flow port, so it cannot feed the port that just
    // admitted the main flow. Sorted by (from_node, from_port, ...): "error"
    // precedes "out".
    record.content.connections = vec![edge("error"), edge("out")].into_boxed_slice();
    reseal(&mut record);
    assert!(matches!(
        ExecutablePlanRevision::try_from(record),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "connections.to_port"
        })
    ));
}

#[test]
fn resealed_error_references_cannot_read_success_only_fields() {
    let mut record = fixture_record();
    record.content.actions[0].effect_contract =
        Some(crate::plan_effect::RecordedActionEffectV1::ReadOnly);
    record.content.actions[0].input_schema.schema =
        nebula_schema::schema_of::<nebula_workflow::ErrorPortPayload>()
            .expect("valid test catalog definition");
    record.content.actions[0].output_schema.schema = Schema::builder()
        .property(Property::string(nebula_schema::field_key!("success_only")).required())
        .build()
        .unwrap();
    let nodes = ["source", "target"].map(|id| {
        let mut node = minimal_node(id);
        let error = if id == "target" {
            RecordedParameterValueV1::Reference {
                node_key: "source".into(),
                output_path: ValuePath::from_pointer("/error").unwrap(),
            }
        } else {
            literal(json!("fixture"))
        };
        node.parameters =
            current_parameters([("error", error), ("node_id", literal(json!("source")))]);
        node
    });
    record.content.nodes = nodes.into();
    record.content.connections = vec![RecordedConnectionV1 {
        from_node: "source".into(),
        from_port: "error".into(),
        to_node: "target".into(),
        to_port: None,
    }]
    .into_boxed_slice();
    reseal(&mut record);
    ExecutablePlanRevision::try_from(record.clone()).expect("intrinsic error field is valid");
    record.content.nodes[1].parameters = current_parameters([
        (
            "error",
            RecordedParameterValueV1::Reference {
                node_key: "source".into(),
                output_path: ValuePath::from_pointer("/success_only").unwrap(),
            },
        ),
        ("node_id", literal(json!("source"))),
    ]);
    reseal(&mut record);
    assert!(matches!(
        ExecutablePlanRevision::try_from(record),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "nodes.parameters.reference.path"
        })
    ));
}

#[test]
fn json_object_order_is_invariant_but_array_order_and_included_fields_are_not() {
    let mut object_a_then_b = fixture_record();
    object_a_then_b.content.variables = vec![RecordedVariableV1 {
        name: "value".into(),
        value: serde_json::from_str(r#"{"a":1,"b":2}"#).expect("fixture JSON is valid"),
    }]
    .into_boxed_slice();
    reseal(&mut object_a_then_b);

    let mut object_b_then_a = fixture_record();
    object_b_then_a.content.variables = vec![RecordedVariableV1 {
        name: "value".into(),
        value: serde_json::from_str(r#"{"b":2,"a":1}"#).expect("fixture JSON is valid"),
    }]
    .into_boxed_slice();
    reseal(&mut object_b_then_a);
    assert_eq!(object_a_then_b.claimed_id, object_b_then_a.claimed_id);

    let mut array_a_then_b = fixture_record();
    array_a_then_b.content.variables = vec![RecordedVariableV1 {
        name: "value".into(),
        value: json!(["a", "b"]),
    }]
    .into_boxed_slice();
    reseal(&mut array_a_then_b);
    let mut array_b_then_a = fixture_record();
    array_b_then_a.content.variables = vec![RecordedVariableV1 {
        name: "value".into(),
        value: json!(["b", "a"]),
    }]
    .into_boxed_slice();
    reseal(&mut array_b_then_a);
    assert_ne!(array_a_then_b.claimed_id, array_b_then_a.claimed_id);

    let mut changed_schema_version = fixture_record();
    changed_schema_version
        .manifest
        .workflow_definition_schema_version += 1;
    reseal(&mut changed_schema_version);
    assert_ne!(
        fixture_record().claimed_id,
        changed_schema_version.claimed_id
    );
}

#[test]
fn unsupported_versions_and_profile_fail_closed() {
    for mutate in [
        |record: &mut RecordedExecutablePlanRevisionV1| record.record_version += 1,
        |record: &mut RecordedExecutablePlanRevisionV1| {
            record.compiler_version = COMPILER_VERSION_GRAPH_V8 + 1;
        },
        |record: &mut RecordedExecutablePlanRevisionV1| record.canonical_hash_version += 1,
    ] {
        let mut record = fixture_record();
        mutate(&mut record);
        assert!(matches!(
            ExecutablePlanRevision::try_from(record),
            Err(ExecutablePlanIntegrityError::UnsupportedFormat)
        ));
    }

    let mut encoded = serde_json::to_value(fixture_record()).expect("record serializes");
    encoded
        .as_object_mut()
        .expect("record is an object")
        .insert("profile".into(), json!("future-profile"));
    assert!(
        serde_json::from_value::<RecordedExecutablePlanRevisionV1>(encoded).is_err(),
        "an unknown execution profile must fail during record decoding"
    );
}

#[test]
fn collection_and_converter_canonicality_fail_closed() {
    let mut unsorted = fixture_record();
    unsorted.content.nodes = vec![minimal_node("b"), minimal_node("a")].into_boxed_slice();
    assert!(matches!(
        ExecutablePlanRevision::try_from(unsorted),
        Err(ExecutablePlanIntegrityError::NonCanonical { section: "nodes" })
    ));

    let mut duplicate = fixture_record();
    duplicate.content.nodes = vec![minimal_node("a"), minimal_node("a")].into_boxed_slice();
    assert!(matches!(
        ExecutablePlanRevision::try_from(duplicate),
        Err(ExecutablePlanIntegrityError::NonCanonical { section: "nodes" })
    ));

    let mut converter = fixture_record();
    converter.content.converters = vec![RecordedConverterV1 {
        key: "implicit".into(),
    }]
    .into_boxed_slice();
    assert!(matches!(
        ExecutablePlanRevision::try_from(converter),
        Err(ExecutablePlanIntegrityError::ConvertersUnsupported)
    ));
}

#[test]
fn explicit_literals_are_not_reclassified_as_expressions() {
    let mut literal = fixture_record();
    literal.content.actions[0].input_schema = recorded_schema(
        Schema::builder()
            .property(Property::string(field_key!("value")).no_expression())
            .build()
            .expect("fixture schema is valid"),
    );
    literal.content.nodes[0].parameters = current_parameters([(
        "value",
        RecordedParameterValueV1::Literal {
            value: json!("{{ $workflow.input }}"),
        },
    )]);
    reseal(&mut literal);
    ExecutablePlanRevision::try_from(literal.clone())
        .expect("the tagged literal must remain a literal");

    literal.content.nodes[0].parameters = current_parameters([(
        "value",
        RecordedParameterValueV1::Expression {
            expression: "{{ $workflow.input }}".into(),
        },
    )]);
    reseal(&mut literal);
    assert!(matches!(
        ExecutablePlanRevision::try_from(literal),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "nodes.parameters.schema"
        })
    ));
}

#[test]
fn parameter_validation_rejects_invalid_nested_values_and_secret_literals() {
    let mut nested = fixture_record();
    nested.content.actions[0].input_schema = recorded_schema(
        Schema::builder()
            .property(
                ObjectField::new(field_key!("config"))
                    .property(Property::string(field_key!("name")).required()),
            )
            .build()
            .expect("fixture schema is valid"),
    );
    nested.content.nodes[0].parameters = current_parameters([(
        "config",
        RecordedParameterValueV1::Literal { value: json!({}) },
    )]);
    reseal(&mut nested);
    assert!(matches!(
        ExecutablePlanRevision::try_from(nested),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "nodes.parameters.schema"
        })
    ));

    let mut secret = fixture_record();
    secret.content.actions[0].input_schema = recorded_schema(
        Schema::builder()
            .property(
                ObjectField::new(field_key!("auth"))
                    .property(SecretField::new(field_key!("token"))),
            )
            .build()
            .expect("fixture schema is valid"),
    );
    secret.content.nodes[0].parameters = current_parameters([(
        "auth",
        RecordedParameterValueV1::Literal {
            value: json!({"token": SECRET_PAYLOAD}),
        },
    )]);
    reseal(&mut secret);
    let error = ExecutablePlanRevision::try_from(secret)
        .expect_err("an executable plan cannot persist credential material");
    assert!(matches!(
        error,
        ExecutablePlanIntegrityError::NonCanonical {
            section: "nodes.parameters.secret"
        }
    ));
    assert!(!format!("{error:?}").contains(SECRET_PAYLOAD));
}

#[rstest::rstest]
#[case::secret_alias(json!({"nested": {"legacy_token": SECRET_PAYLOAD}}))]
#[case::container_alias(json!({"legacy_nested": {"token": SECRET_PAYLOAD}}))]
#[case::shadowed_alias(json!({"nested": {}, "legacy_nested": {"legacy_token": SECRET_PAYLOAD}}))]
fn recorded_literals_reject_secret_read_aliases(#[case] value: Value) {
    let mut record = fixture_record();
    record.content.actions[0].input_schema = recorded_schema(
        Schema::builder()
            .property(
                ObjectField::new(field_key!("auth")).property(
                    ObjectField::new(field_key!("nested"))
                        .read_alias(field_key!("legacy_nested"))
                        .unwrap()
                        .property(
                            SecretField::new(field_key!("token"))
                                .read_alias(field_key!("legacy_token"))
                                .unwrap(),
                        ),
                ),
            )
            .build()
            .unwrap(),
    );
    record.content.nodes[0].parameters =
        current_parameters([("auth", RecordedParameterValueV1::Literal { value })]);
    reseal(&mut record);
    let error = ExecutablePlanRevision::try_from(record)
        .expect_err("recorded aliases cannot retain secrets");
    assert_matches!(
        error,
        ExecutablePlanIntegrityError::NonCanonical {
            section: "nodes.parameters.secret"
        }
    );
    assert!(!format!("{error:?}: {error}").contains(SECRET_PAYLOAD));
}

#[test]
fn trigger_configuration_rejects_a_secret_read_alias() {
    let mut action = minimal_action(empty_dependencies());
    action.input_schema = recorded_schema(
        Schema::builder()
            .property(
                SecretField::new(field_key!("token"))
                    .read_alias(field_key!("legacy_token"))
                    .unwrap(),
            )
            .build()
            .unwrap(),
    );
    let faults = validate_trigger_configuration(
        &json!({"legacy_token": SECRET_PAYLOAD}),
        &action,
        PlanEpoch::CURRENT,
    )
    .expect_err("trigger aliases cannot retain secrets");
    let [fault] = faults.as_slice() else {
        panic!("one fault for one secret: {faults:?}");
    };
    assert_eq!(fault.section, "triggers.configuration.secret");
    assert_eq!(fault.error.path().as_str(), "/legacy_token");
    assert!(!format!("{fault:?}: {}", fault.error).contains(SECRET_PAYLOAD));
}

#[test]
fn node_parameter_set_cannot_bypass_required_fields_or_root_rules() {
    let mut missing = fixture_record();
    missing.content.actions[0].input_schema = recorded_schema(
        Schema::builder()
            .property(Property::string(field_key!("name")).required())
            .build()
            .expect("fixture schema is valid"),
    );
    reseal(&mut missing);
    assert!(matches!(
        ExecutablePlanRevision::try_from(missing),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "nodes.parameters.required"
        })
    ));

    let mut root_rules = fixture_record();
    root_rules.content.actions[0].input_schema = recorded_schema(
        Schema::builder()
            .property(Property::string(field_key!("name")))
            .root_rule(
                nebula_schema::Rule::predicate(
                    nebula_schema::Predicate::eq("name", json!("expected"))
                        .expect("fixture predicate is valid"),
                )
                .unwrap(),
            )
            .build()
            .expect("fixture schema is valid"),
    );
    reseal(&mut root_rules);
    assert!(matches!(
        ExecutablePlanRevision::try_from(root_rules),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "nodes.parameters.schema"
        })
    ));
}

#[test]
fn dynamic_source_paths_have_one_canonical_spelling() {
    for path in ["", "value", "items.0.name", "184467440737095516160"] {
        assert!(is_canonical_reference_path(path), "{path:?} is canonical");
    }
    for alias in [
        "$",
        "$.value",
        ".value",
        "value.",
        "value..name",
        "items.00",
    ] {
        assert!(
            !is_canonical_reference_path(alias),
            "{alias:?} must be normalized before persistence"
        );
    }
}

fn root_rule_record(
    epoch: PlanEpoch,
    rule: nebula_schema::Rule,
    value: Option<RecordedParameterValueV1>,
) -> RecordedExecutablePlanRevisionV1 {
    let mut record = fixture_record();
    label(
        &mut record,
        epoch.compiler_version(),
        epoch.canonical_hash_version(),
    );
    record.content.actions[0].effect_contract = epoch
        .records_effect_contract()
        .then_some(crate::plan_effect::RecordedActionEffectV1::ReadOnly);
    record.content.actions[0].input_schema = recorded_schema(
        Schema::builder()
            .property(
                Property::list(field_key!("data"))
                    .item(Property::dynamic(field_key!("item")))
                    .expression_mode(nebula_schema::ExpressionMode::Allowed),
            )
            .root_rule(rule)
            .build()
            .unwrap(),
    );
    let compiler = epoch.compiler_version();
    record.content.nodes[0].parameters = match value {
        Some(value) => parameters(compiler, [("data", value)]),
        None => parameters(compiler, []),
    };
    reseal(&mut record);
    record
}

#[test]
fn static_root_rules_are_proved_in_current_plans_without_changing_legacy_epochs() {
    let path = nebula_schema::ValuePath::root().push("data");
    let rule = nebula_schema::Rule::any([
        nebula_schema::Rule::predicate(nebula_schema::Predicate::Set(path.clone())).unwrap(),
        nebula_schema::Rule::predicate(nebula_schema::Predicate::Eq(path, json!([]))).unwrap(),
    ])
    .unwrap();
    for epoch in [
        PlanEpoch::GraphV1,
        PlanEpoch::GraphV3,
        PlanEpoch::GraphV4,
        PlanEpoch::GraphV5,
        PlanEpoch::GraphV6,
        PlanEpoch::GraphV7,
        PlanEpoch::GraphV8,
    ] {
        for value in [json!([]), json!([1])] {
            let record = root_rule_record(
                epoch,
                rule.clone(),
                Some(RecordedParameterValueV1::Literal { value }),
            );
            let encoded = serde_json::to_vec(&record).unwrap();
            let checked = ExecutablePlanRevision::try_from_recorded_v1(
                serde_json::from_slice(&encoded).unwrap(),
            );
            if matches!(
                epoch,
                PlanEpoch::GraphV5 | PlanEpoch::GraphV6 | PlanEpoch::GraphV7 | PlanEpoch::GraphV8
            ) {
                let checked = checked.expect("current plans prove pure root presence predicates");
                assert_eq!(checked.id(), record.claimed_id);
                assert_eq!(
                    serde_json::to_vec(&RecordedExecutablePlanRevisionV1::from(&checked)).unwrap(),
                    encoded
                );
            } else {
                assert_matches!(
                    checked,
                    Err(ExecutablePlanIntegrityError::UnsupportedSchemaPolicy)
                );
            }
        }
    }
}

#[test]
fn current_root_rules_are_rechecked_after_resealed_parameter_changes() {
    let rule = nebula_schema::Rule::predicate(nebula_schema::Predicate::Eq(
        nebula_schema::ValuePath::root().push("data"),
        json!([]),
    ))
    .unwrap();
    let record = root_rule_record(
        PlanEpoch::CURRENT,
        rule,
        Some(RecordedParameterValueV1::Literal { value: json!([]) }),
    );
    let checked = ExecutablePlanRevision::try_from(record.clone()).unwrap();
    assert_eq!(checked.id(), record.claimed_id);
    for value in [None, Some(json!([1])), Some(Value::Null)] {
        let mut tampered = record.clone();
        tampered.content.nodes[0].parameters = match value {
            Some(value) => current_parameters([("data", literal(value))]),
            None => current_parameters([]),
        };
        reseal(&mut tampered);
        assert_matches!(
            ExecutablePlanRevision::try_from(tampered),
            Err(ExecutablePlanIntegrityError::NonCanonical {
                section: "nodes.parameters.schema"
            })
        );
    }
}

#[test]
fn a_root_rule_that_waits_for_an_expression_is_left_to_the_engine() {
    let presence = nebula_schema::Rule::predicate(nebula_schema::Predicate::Set(
        nebula_schema::ValuePath::root().push("data"),
    ))
    .unwrap();
    for epoch in [
        PlanEpoch::GraphV5,
        PlanEpoch::GraphV6,
        PlanEpoch::GraphV7,
        PlanEpoch::GraphV8,
    ] {
        for value in [
            RecordedParameterValueV1::Expression {
                expression: "[]".into(),
            },
            RecordedParameterValueV1::Template {
                template: "{{ [] }}".into(),
            },
        ] {
            let record = root_rule_record(epoch, presence.clone(), Some(value));
            let claimed = record.claimed_id;
            let checked = ExecutablePlanRevision::try_from(record).unwrap();
            assert_eq!(checked.id(), claimed);
        }
    }
    // The rule is still broken when a literal already breaks it.
    let record = root_rule_record(
        PlanEpoch::CURRENT,
        presence,
        Some(RecordedParameterValueV1::Literal { value: Value::Null }),
    );
    assert_matches!(
        ExecutablePlanRevision::try_from(record),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "nodes.parameters.schema"
        })
    );
}

/// A reference waits for its value like an expression does.
#[test]
fn a_root_rule_that_waits_for_another_node_is_left_to_the_engine() {
    let data = || ValuePath::root().push("data");
    let presence = nebula_schema::Rule::predicate(nebula_schema::Predicate::Set(data())).unwrap();
    let unique = nebula_schema::Rule::unique_by("id").unwrap();
    for (rule, admitted) in [(presence, true), (unique, false)] {
        let mut record = fixture_record();
        record.content.actions[0].output_schema = recorded_schema(
            Schema::builder()
                .property(Property::string(field_key!("items")).required())
                .build()
                .unwrap(),
        );
        let mut consumer = record.content.actions[0].clone();
        consumer.key = "demo.list".into();
        consumer.input_schema = recorded_schema(
            Schema::builder()
                .property(Property::json(field_key!("data")))
                .root_rule(rule)
                .build()
                .unwrap(),
        );
        record.content.actions = vec![record.content.actions[0].clone(), consumer].into();
        record.content.nodes = vec![
            minimal_node("source"),
            RecordedNodeV1 {
                action_key: "demo.list".into(),
                parameters: current_parameters([(
                    "data",
                    RecordedParameterValueV1::Reference {
                        node_key: "source".into(),
                        output_path: ValuePath::root().push("items"),
                    },
                )]),
                ..minimal_node("target")
            },
        ]
        .into_boxed_slice();
        record.content.connections = vec![RecordedConnectionV1 {
            from_node: "source".into(),
            from_port: "out".into(),
            to_node: "target".into(),
            to_port: None,
        }]
        .into_boxed_slice();
        reseal(&mut record);
        let checked = ExecutablePlanRevision::try_from(record);
        if admitted {
            checked.unwrap();
        } else {
            assert_matches!(
                checked,
                Err(ExecutablePlanIntegrityError::NonCanonical {
                    section: "nodes.parameters.root_rules"
                })
            );
        }
    }
}

/// `core.map` in short: two lists, and a root rule for each of them.
#[test]
fn an_expression_does_not_hide_a_root_rule_that_is_already_broken() {
    let set = |key: &str| {
        nebula_schema::Rule::predicate(nebula_schema::Predicate::Set(ValuePath::root().push(key)))
            .unwrap()
    };
    let data = RecordedParameterValueV1::Expression {
        expression: "$input".into(),
    };
    for (parameters, admitted) in [
        (
            current_parameters([("data", data.clone()), ("operations", literal(json!([1])))]),
            true,
        ),
        (current_parameters([("data", data)]), false),
    ] {
        let mut record = fixture_record();
        record.content.actions[0].input_schema = recorded_schema(
            Schema::builder()
                .property(Property::json(field_key!("data")))
                .property(Property::json(field_key!("operations")))
                .root_rule(set("data"))
                .root_rule(set("operations"))
                .build()
                .unwrap(),
        );
        record.content.nodes[0].parameters = parameters;
        reseal(&mut record);
        let checked = ExecutablePlanRevision::try_from(record);
        if admitted {
            checked.unwrap();
        } else {
            assert_matches!(
                checked,
                Err(ExecutablePlanIntegrityError::NonCanonical {
                    section: "nodes.parameters.schema"
                })
            );
        }
    }
}

/// Whether a computed secret is there is known only after its source has run, so
/// the engine decides. What plain data already breaks is refused here.
#[test]
fn a_root_rule_that_reads_a_computed_secret_waits_for_the_engine() {
    for (rule_reads, login, admitted) in [
        ("/token", None, true),
        ("/auth", None, true),
        ("/auth/password", None, true),
        ("/login", None, false),
        ("/login", Some("ada"), true),
    ] {
        let mut record = fixture_record();
        record.content.actions[0].input_schema = recorded_schema(
            Schema::builder()
                .property(Property::secret(field_key!("token")))
                .property(Property::string(field_key!("login")))
                .property(
                    Property::object(field_key!("auth"))
                        .property(Property::string(field_key!("user")))
                        .property(Property::secret(field_key!("password"))),
                )
                .root_rule(
                    nebula_schema::Rule::predicate(nebula_schema::Predicate::Set(
                        ValuePath::parse(rule_reads).unwrap(),
                    ))
                    .unwrap(),
                )
                .build()
                .unwrap(),
        );
        let computed = || RecordedParameterValueV1::Expression {
            expression: "$input".into(),
        };
        record.content.nodes[0].parameters = match login {
            Some(login) => current_parameters([
                ("auth", computed()),
                ("login", literal(json!(login))),
                ("token", computed()),
            ]),
            None => current_parameters([("auth", computed()), ("token", computed())]),
        };
        reseal(&mut record);
        let checked = ExecutablePlanRevision::try_from(record);
        if admitted {
            checked.unwrap();
        } else {
            assert_matches!(
                checked,
                Err(ExecutablePlanIntegrityError::NonCanonical {
                    section: "nodes.parameters.schema"
                })
            );
        }
    }
}

#[test]
fn a_root_rule_over_a_scalar_passthrough_is_refused() {
    let presence = nebula_schema::Rule::predicate(nebula_schema::Predicate::Set(
        nebula_schema::ValuePath::root().push("data"),
    ))
    .unwrap();
    // A scalar passthrough has no payload to prove its root rules against.
    let mut scalar = root_rule_record(
        PlanEpoch::CURRENT,
        presence,
        Some(RecordedParameterValueV1::Literal { value: json!([]) }),
    );
    scalar.content.actions[0].input_schema = RecordedSchemaV1::new(
        ValidSchema::scalar(
            nebula_schema::ScalarSchema::string().root_rule(nebula_schema::Rule::min_length(1)),
        )
        .unwrap(),
    );
    scalar.content.nodes[0].parameters = current_parameters([]);
    reseal(&mut scalar);
    assert_matches!(
        ExecutablePlanRevision::try_from(scalar),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "nodes.parameters.root_rules"
        })
    );
}

/// `unique_by` wants a list, and the input of a node is an object.
#[test]
fn a_root_rule_over_the_whole_object_is_refused() {
    for value in [
        RecordedParameterValueV1::Literal { value: json!([]) },
        RecordedParameterValueV1::Expression {
            expression: "$input".into(),
        },
    ] {
        let rule = nebula_schema::Rule::unique_by("id").unwrap();
        assert_matches!(
            ExecutablePlanRevision::try_from(root_rule_record(
                PlanEpoch::CURRENT,
                rule,
                Some(value)
            )),
            Err(ExecutablePlanIntegrityError::NonCanonical {
                section: "nodes.parameters.root_rules"
            })
        );
    }
}

#[test]
fn current_root_rules_do_not_prove_unknown_passthrough_against_empty_objects() {
    let rule = nebula_schema::Rule::not(
        nebula_schema::Rule::predicate(nebula_schema::Predicate::Set(
            nebula_schema::ValuePath::root().push("data"),
        ))
        .unwrap(),
    )
    .unwrap();
    let record = root_rule_record(PlanEpoch::CURRENT, rule, None);
    let prepared = record.content.actions[0]
        .input_schema
        .schema
        .validate(AuthoredValue::object())
        .unwrap();
    assert!(
        prepared.pending().is_empty(),
        "the synthetic empty object satisfies this rule"
    );
    assert_matches!(
        ExecutablePlanRevision::try_from(record),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "nodes.parameters.root_rules"
        })
    );
}

#[test]
fn graph_cycle_check_is_iterative_for_deep_dags() {
    let nodes = (0..10_000)
        .map(|index| index.to_string())
        .collect::<Vec<_>>();
    let mut adjacency = HashMap::with_capacity(nodes.len());
    for pair in nodes.windows(2) {
        adjacency.insert(pair[0].as_str(), vec![pair[1].as_str()]);
    }
    assert!(!graph_has_cycle(
        nodes.iter().map(String::as_str),
        &adjacency
    ));
    adjacency
        .entry(nodes.last().expect("the fixture is not empty").as_str())
        .or_default()
        .push(nodes[0].as_str());
    assert!(graph_has_cycle(
        nodes.iter().map(String::as_str),
        &adjacency
    ));
}

#[test]
fn only_replayable_connection_contracts_are_certified() {
    let mut dynamic_declaration = fixture_record();
    dynamic_declaration.content.actions[0].outputs = vec![
        RecordedOutputPortV1::Dynamic {
            key: "branch".into(),
            source_field: "route".into(),
            label_field: None,
            include_fallback: true,
        },
        RecordedOutputPortV1::Flow {
            key: "out".into(),
            flow_kind: RecordedFlowKindV1::Main,
        },
    ]
    .into_boxed_slice();
    reseal(&mut dynamic_declaration);
    ExecutablePlanRevision::try_from(dynamic_declaration.clone())
        .expect("an unused dynamic declaration does not claim routing semantics");

    dynamic_declaration.content.nodes =
        vec![minimal_node("source"), minimal_node("target")].into_boxed_slice();
    dynamic_declaration.content.connections = vec![RecordedConnectionV1 {
        from_node: "source".into(),
        from_port: "branch".into(),
        to_node: "target".into(),
        to_port: None,
    }]
    .into_boxed_slice();
    reseal(&mut dynamic_declaration);
    assert!(matches!(
        ExecutablePlanRevision::try_from(dynamic_declaration),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "connections.from_port"
        })
    ));

    let mut error_flow = fixture_record();
    error_flow.content.actions[0].outputs[0] = RecordedOutputPortV1::Flow {
        key: "out".into(),
        flow_kind: RecordedFlowKindV1::Error,
    };
    error_flow.content.nodes =
        vec![minimal_node("source"), minimal_node("target")].into_boxed_slice();
    error_flow.content.connections = vec![RecordedConnectionV1 {
        from_node: "source".into(),
        from_port: "out".into(),
        to_node: "target".into(),
        to_port: None,
    }]
    .into_boxed_slice();
    reseal(&mut error_flow);
    assert!(matches!(
        ExecutablePlanRevision::try_from(error_flow),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "connections.from_port"
        })
    ));
}

/// A `source` with the given outputs and parameters, connected to `target` on
/// `from_port`.
fn port_record(
    epoch: PlanEpoch,
    outputs: Vec<RecordedOutputPortV1>,
    parameters: RecordedParametersV1,
    from_port: &str,
) -> RecordedExecutablePlanRevisionV1 {
    let mut record = fixture_record();
    record.content.actions[0].outputs = outputs.into_boxed_slice();
    record.content.actions[0].input_schema = recorded_schema(
        Schema::builder()
            .property(
                Property::list(field_key!("cases")).item(Property::object(field_key!("case"))),
            )
            .property(Property::json(field_key!("nested")))
            .build()
            .unwrap(),
    );
    record.content.nodes = vec![
        RecordedNodeV1 {
            parameters,
            ..minimal_node("source")
        },
        minimal_node("target"),
    ]
    .into_boxed_slice();
    label(
        &mut record,
        epoch.compiler_version(),
        epoch.canonical_hash_version(),
    );
    record.content.connections = vec![RecordedConnectionV1 {
        from_node: "source".into(),
        from_port: from_port.into(),
        to_node: "target".into(),
        to_port: None,
    }]
    .into_boxed_slice();
    reseal(&mut record);
    record
}

fn assert_port(record: RecordedExecutablePlanRevisionV1, admitted: bool, context: &str) {
    let claimed = record.claimed_id;
    match ExecutablePlanRevision::try_from(record) {
        Ok(plan) => {
            assert!(
                admitted,
                "{context}: admitted a port the node does not have"
            );
            assert_eq!(plan.id(), claimed);
        },
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "connections.from_port",
        }) => assert!(!admitted, "{context}: refused a port the node has"),
        Err(other) => panic!("{context}: {other:?}"),
    }
}

#[test]
fn an_edge_may_leave_any_main_port_the_action_declares() {
    let declared = || {
        vec![
            RecordedOutputPortV1::Flow {
                key: "broken".into(),
                flow_kind: RecordedFlowKindV1::Error,
            },
            RecordedOutputPortV1::Flow {
                key: "false".into(),
                flow_kind: RecordedFlowKindV1::Main,
            },
            RecordedOutputPortV1::Flow {
                key: "true".into(),
                flow_kind: RecordedFlowKindV1::Main,
            },
        ]
    };
    for epoch in [
        PlanEpoch::GraphV5,
        PlanEpoch::GraphV6,
        PlanEpoch::GraphV7,
        PlanEpoch::GraphV8,
    ] {
        for (port, admitted) in [
            ("true", true),
            ("false", true),
            ("error", true),
            ("out", false),
            ("maybe", false),
            ("broken", false),
        ] {
            assert_port(
                port_record(epoch, declared(), current_parameters([]), port),
                admitted,
                port,
            );
        }
    }
}

#[test]
fn a_dynamic_output_has_a_port_for_each_item_of_a_literal_list() {
    let dynamic = |source_field: &str, label_field: Option<&str>, include_fallback| {
        vec![RecordedOutputPortV1::Dynamic {
            key: "case".into(),
            source_field: source_field.into(),
            label_field: label_field.map(Into::into),
            include_fallback,
        }]
    };
    let literal = |key: &str, value: Value| current_parameters([(key, literal(value))]);
    let cases = json!([{"port": "paid"}, {"port": "late"}, {"port": 7}, {}]);
    let labelled = || dynamic("cases", Some("port"), true);
    let check = |outputs, parameters, port: &str, admitted| {
        assert_port(
            port_record(PlanEpoch::CURRENT, outputs, parameters, port),
            admitted,
            port,
        );
    };

    for (port, admitted) in [
        ("paid", true),
        ("late", true),
        ("default", true),
        ("case", false),
        ("case_0", false),
        ("7", false),
        ("unpaid", false),
    ] {
        check(labelled(), literal("cases", cases.clone()), port, admitted);
    }
    for (port, admitted) in [
        ("case_0", true),
        ("case_3", true),
        ("case_4", false),
        ("paid", false),
        ("default", false),
    ] {
        check(
            dynamic("cases", None, false),
            literal("cases", cases.clone()),
            port,
            admitted,
        );
    }
    // The list may sit inside a parameter.
    check(
        dynamic("nested.1.rules", Some("port"), false),
        literal("nested", json!([null, {"rules": cases}])),
        "late",
        true,
    );

    // Before the run nobody can name the ports of a list that an expression
    // makes. The fallback port does not depend on the list.
    let expression = || {
        let expression = "{{ $input }}".into();
        current_parameters([("cases", RecordedParameterValueV1::Expression { expression })])
    };
    check(labelled(), expression(), "paid", false);
    check(labelled(), expression(), "default", true);
    check(labelled(), current_parameters([]), "paid", false);

    // One computed label hides only its own port.
    let mixed = || {
        let source = ValueSource::Expression {
            path: ValuePath::parse("/cases/0/port").unwrap(),
            text: "$input.port".into(),
        };
        let data = serde_json::from_value(json!({"cases": [{"port": null}, {"port": "late"}]}));
        RecordedParametersV1::Sourced(NodeParameters::new(data.unwrap(), vec![source]).unwrap())
    };
    check(labelled(), mixed(), "late", true);
    check(labelled(), mixed(), "paid", false);
    check(labelled(), mixed(), "null", false);
    check(dynamic("cases", None, false), mixed(), "case_0", true);
}

/// The action routes by the label it gets, after the schema has prepared it.
#[test]
fn a_port_is_named_by_the_label_the_action_gets() {
    for (case, port, admitted) in [
        (json!({"port": "Paid"}), "paid", true),
        (json!({"port": "Paid"}), "Paid", false),
        (json!({"label": "paid"}), "paid", true),
    ] {
        let mut record = port_record(
            PlanEpoch::CURRENT,
            vec![RecordedOutputPortV1::Dynamic {
                key: "case".into(),
                source_field: "cases".into(),
                label_field: Some("port".into()),
                include_fallback: false,
            }],
            current_parameters([("cases", literal(json!([case])))]),
            port,
        );
        record.content.actions[0].input_schema = recorded_schema(
            Schema::builder()
                .property(
                    Property::list(field_key!("cases")).item(
                        Property::object(field_key!("case")).property(
                            Property::string(field_key!("port"))
                                .read_alias("label")
                                .unwrap()
                                .with_transformer(nebula_schema::Transformer::Lowercase),
                        ),
                    ),
                )
                .build()
                .unwrap(),
        );
        reseal(&mut record);
        assert_port(record, admitted, port);
    }
}

#[test]
fn an_object_that_declares_no_fields_takes_any_key() {
    let with = |value: Value| {
        port_record(
            PlanEpoch::CURRENT,
            vec![RecordedOutputPortV1::Flow {
                key: "out".into(),
                flow_kind: RecordedFlowKindV1::Main,
            }],
            current_parameters([("cases", literal(value))]),
            "out",
        )
    };
    ExecutablePlanRevision::try_from(with(json!([{"any": {"key": 1}}, {}])))
        .expect("a row has the keys its author gives it");

    let mut closed = with(json!([{"name": "a", "other": "b"}]));
    closed.content.actions[0].input_schema = recorded_schema(
        Schema::builder()
            .property(Property::list(field_key!("cases")).item(
                Property::object(field_key!("case")).property(Property::string(field_key!("name"))),
            ))
            .build()
            .unwrap(),
    );
    reseal(&mut closed);
    assert_matches!(
        ExecutablePlanRevision::try_from(closed),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "nodes.parameters.schema"
        })
    );
}

#[test]
fn a_recorded_flow_edge_must_fit_only_a_target_without_parameters() {
    let mut record = fixture_record();
    record.content.actions[0].input_schema = recorded_schema(
        Schema::builder()
            .property(Property::string(nebula_schema::field_key!("value")))
            .build()
            .unwrap(),
    );
    record.content.actions[0].output_schema = recorded_schema(ValidSchema::any());
    record.content.connections = vec![RecordedConnectionV1 {
        from_node: "source".into(),
        from_port: "out".into(),
        to_node: "target".into(),
        to_port: None,
    }]
    .into_boxed_slice();
    for epoch in [
        PlanEpoch::GraphV5,
        PlanEpoch::GraphV6,
        PlanEpoch::GraphV7,
        PlanEpoch::GraphV8,
    ] {
        let compiler = epoch.compiler_version();
        let with_parameter = RecordedNodeV1 {
            parameters: parameters(
                compiler,
                [(
                    "value",
                    RecordedParameterValueV1::Expression {
                        expression: "{{ $input }}".into(),
                    },
                )],
            ),
            ..minimal_node("target")
        };
        record.content.nodes = vec![minimal_node("source"), with_parameter].into_boxed_slice();
        label(&mut record, compiler, epoch.canonical_hash_version());
        reseal(&mut record);
        ExecutablePlanRevision::try_from(record.clone())
            .expect("the parameters are the input, whatever the payload is");

        record.content.nodes =
            vec![minimal_node("source"), minimal_node("target")].into_boxed_slice();
        label(&mut record, compiler, epoch.canonical_hash_version());
        reseal(&mut record);
        assert_matches!(
            ExecutablePlanRevision::try_from(record.clone()),
            Err(ExecutablePlanIntegrityError::NonCanonical {
                section: "connections.schema"
            })
        );
    }
}

/// `source` and `target`, whose parameters come from everywhere.
fn parameter_record(epoch: PlanEpoch) -> RecordedExecutablePlanRevisionV1 {
    let compiler = epoch.compiler_version();
    let mut record = fixture_record();
    let schema = Schema::builder()
        .property(Property::json(field_key!("data")))
        .property(Property::string(field_key!("id")))
        .property(Property::string(field_key!("order")))
        .property(Property::string(field_key!("subject")))
        .property(Property::string(field_key!("title")))
        .build()
        .unwrap();
    record.content.actions[0].input_schema = recorded_schema(schema.clone());
    record.content.actions[0].output_schema = recorded_schema(schema);
    let expression = |text: &str| RecordedParameterValueV1::Expression {
        expression: text.into(),
    };
    let target = RecordedNodeV1 {
        parameters: parameters(
            compiler,
            [
                ("data", literal(json!({"$expr": "{{ data }}"}))),
                ("id", expression(" {{ $input.id }} ")),
                (
                    "order",
                    RecordedParameterValueV1::Reference {
                        node_key: "source".into(),
                        output_path: ValuePath::single("order"),
                    },
                ),
                ("subject", expression("Order {{ $input.id }}")),
                (
                    "title",
                    RecordedParameterValueV1::Template {
                        template: "{{ $input.id }}".into(),
                    },
                ),
            ],
        ),
        ..minimal_node("target")
    };
    record.content.nodes = vec![minimal_node("source"), target].into_boxed_slice();
    record.content.connections = vec![RecordedConnectionV1 {
        from_node: "source".into(),
        from_port: "out".into(),
        to_node: "target".into(),
        to_port: None,
    }]
    .into_boxed_slice();
    label(&mut record, compiler, epoch.canonical_hash_version());
    reseal(&mut record);
    record
}

#[test]
fn a_plan_recorded_before_value_sources_runs_as_it_did() {
    let recorded = parameter_record(PlanEpoch::GraphV7);
    assert_eq!(
        recorded.claimed_id.to_string(),
        "f62d4722fe5b19ed66d607a17580ac7fd1455b1f9e9338a65767acea9739a43b",
        "the epoch-7 parameter grammar is a frozen golden vector"
    );
    let wire = serde_json::to_value(&recorded).unwrap();
    assert_eq!(wire["manifest"]["workflow_definition_schema_version"], 2);
    assert_eq!(
        wire["content"]["nodes"][1]["parameters"][1],
        json!({"key": "id", "value": {"kind": "expression", "expression": " {{ $input.id }} "}})
    );

    let current = parameter_record(PlanEpoch::GraphV8);
    let expected = json!({
        "data": {
            "data": {"$expr": "{{ data }}"},
            "id": null, "order": null, "subject": null, "title": null
        },
        "sources": [
            {"kind": "expression", "path": "/id", "text": "$input.id"},
            {"kind": "reference", "path": "/order", "node": "source", "output": "/order"},
            {"kind": "template", "path": "/subject", "text": "Order {{ $input.id }}"},
            {"kind": "template", "path": "/title", "text": "{{ $input.id }}"}
        ]
    });
    assert_eq!(
        serde_json::to_value(&current).unwrap()["content"]["nodes"][1]["parameters"],
        expected
    );
    assert_eq!(
        current.claimed_id.to_string(),
        "8fe581853956390bc5e79b57919b53ae07a7d5a9cc9da7c9aaf29e18ee6a3283",
        "the epoch-8 parameter grammar is a frozen golden vector"
    );

    for record in [recorded, current] {
        let encoded = serde_json::to_vec(&record).unwrap();
        let loaded =
            ExecutablePlanRevision::try_from_recorded_v1(serde_json::from_slice(&encoded).unwrap())
                .unwrap();
        assert_eq!(loaded.id(), record.claimed_id);
        assert_eq!(
            serde_json::to_vec(&RecordedExecutablePlanRevisionV1::from(&loaded)).unwrap(),
            encoded,
            "a plan is never rewritten"
        );
        let graph = loaded.execution_graph().unwrap();
        assert_eq!(
            serde_json::to_value(&graph.nodes()[1].parameters).unwrap(),
            expected
        );
    }
}

#[test]
fn parameters_have_the_grammar_of_their_epoch() {
    let refused = |mut record: RecordedExecutablePlanRevisionV1| {
        reseal(&mut record);
        match ExecutablePlanRevision::try_from(record) {
            Err(ExecutablePlanIntegrityError::NonCanonical { section }) => section,
            other => panic!("expected a non-canonical record, got {other:?}"),
        }
    };
    let old = parameter_record(PlanEpoch::GraphV7);
    let new = parameter_record(PlanEpoch::GraphV8);

    let mut mixed = old.clone();
    mixed.content.nodes = new.content.nodes.clone();
    assert_eq!(refused(mixed), "nodes.parameters");
    let mut mixed = new.clone();
    mixed.content.nodes = old.content.nodes.clone();
    assert_eq!(refused(mixed), "nodes.parameters");
    let mut mixed = old.clone();
    mixed.manifest = new.manifest.clone();
    assert_eq!(
        refused(mixed),
        "manifest.workflow_definition_schema_version"
    );
    let mut mixed = new;
    mixed.manifest = old.manifest;
    assert_eq!(
        refused(mixed),
        "manifest.workflow_definition_schema_version"
    );
}

#[test]
fn a_record_with_unsorted_or_misplaced_sources_does_not_load() {
    let record = serde_json::to_value(parameter_record(PlanEpoch::GraphV8)).unwrap();
    let loads = |parameters: &dyn Fn(&mut Value)| {
        let mut wire = record.clone();
        parameters(&mut wire["content"]["nodes"][1]["parameters"]);
        serde_json::from_value::<RecordedExecutablePlanRevisionV1>(wire)
            .is_ok_and(|record| ExecutablePlanRevision::try_from_recorded_v1(record).is_ok())
    };
    assert!(loads(&|_| {}));
    assert!(!loads(&|parameters| {
        parameters["data"]["id"] = json!("a value and a source");
    }));
    assert!(!loads(&|parameters| {
        parameters["sources"][0]["kind"] = json!("model");
    }));
}

#[test]
fn an_error_edge_carries_the_error_and_not_the_output_of_its_source() {
    let text = || Property::string(field_key!("error")).into();
    let number = || Property::number(field_key!("error")).into();
    let object = |error: Property| Schema::builder().property(error).build().unwrap();
    // The error payload has its message in `error`; the source returns a number there.
    for (from_port, input, fits) in [
        ("error", text(), true),
        ("error", number(), false),
        ("out", number(), true),
        ("out", text(), false),
    ] {
        let mut record = fixture_record();
        record.content.actions[0].input_schema = recorded_schema(object(input));
        record.content.actions[0].output_schema = recorded_schema(object(number()));
        record.content.nodes =
            vec![minimal_node("source"), minimal_node("target")].into_boxed_slice();
        record.content.connections = vec![RecordedConnectionV1 {
            from_node: "source".into(),
            from_port: from_port.into(),
            to_node: "target".into(),
            to_port: None,
        }]
        .into_boxed_slice();
        reseal(&mut record);
        let checked = ExecutablePlanRevision::try_from(record);
        if fits {
            checked.expect("the payload of the port fits the input");
        } else {
            assert_matches!(
                checked,
                Err(ExecutablePlanIntegrityError::NonCanonical {
                    section: "connections.schema"
                })
            );
        }
    }
}

#[test]
fn tag_filtered_support_ports_are_recordable_but_not_certifiable_edges() {
    let mut record = fixture_record();
    record.content.actions[0].inputs = vec![
        RecordedInputPortV1::Flow { key: "in".into() },
        RecordedInputPortV1::Support {
            key: "model".into(),
            required: false,
            multi: false,
            allowed_node_types: None,
            allowed_tags: Some(vec!["llm".into()].into_boxed_slice()),
        },
    ]
    .into_boxed_slice();
    reseal(&mut record);
    ExecutablePlanRevision::try_from(record.clone())
        .expect("unused tag-filter declarations remain an exact contract fact");

    record.content.nodes = vec![minimal_node("source"), minimal_node("target")].into_boxed_slice();
    record.content.connections = vec![RecordedConnectionV1 {
        from_node: "source".into(),
        from_port: "out".into(),
        to_node: "target".into(),
        to_port: Some("model".into()),
    }]
    .into_boxed_slice();
    reseal(&mut record);
    assert!(matches!(
        ExecutablePlanRevision::try_from(record),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "connections.to_port.tag_filter"
        })
    ));
}

#[test]
fn support_port_node_type_filters_admit_only_their_declared_actions() {
    let support_port = |allowed: &str| RecordedInputPortV1::Support {
        key: "model".into(),
        required: false,
        multi: false,
        allowed_node_types: Some(vec![allowed.into()].into_boxed_slice()),
        allowed_tags: None,
    };

    let mut record = fixture_record();
    record.content.actions[0].inputs = vec![
        RecordedInputPortV1::Flow { key: "in".into() },
        support_port("demo.echo"),
    ]
    .into_boxed_slice();
    reseal(&mut record);
    ExecutablePlanRevision::try_from(record.clone())
        .expect("an unused node-type filter remains an exact contract fact");

    record.content.nodes = vec![minimal_node("source"), minimal_node("target")].into_boxed_slice();
    record.content.connections = vec![RecordedConnectionV1 {
        from_node: "source".into(),
        from_port: "out".into(),
        to_node: "target".into(),
        to_port: Some("model".into()),
    }]
    .into_boxed_slice();
    reseal(&mut record);
    ExecutablePlanRevision::try_from(record.clone())
        .expect("the filter admits the action both nodes declare");

    record.content.actions[0].inputs[1] = support_port("demo.other");
    reseal(&mut record);
    assert!(matches!(
        ExecutablePlanRevision::try_from(record),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "connections.to_port.filter"
        })
    ));
}

#[test]
fn binding_integrity_rejects_unknown_bits_and_duplicate_site_slot() {
    let unknown_bits = credential_binding_record("primary", 0b1000_0000);
    assert!(matches!(
        ExecutablePlanRevision::try_from(unknown_bits),
        Err(ExecutablePlanIntegrityError::UnknownCredentialCapability)
    ));

    let mut duplicate_site_slot = resource_binding_record("primary");
    duplicate_site_slot.bindings = vec![
        resource_binding("client", "primary"),
        resource_binding("client", "secondary"),
    ]
    .into_boxed_slice();
    assert!(matches!(
        ExecutablePlanRevision::try_from(duplicate_site_slot),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "bindings"
        })
    ));
}

#[test]
fn typed_schema_rejects_unknown_fields_and_any_secret_bearing_default() {
    let mut unknown_wire = serde_json::to_value(fixture_record()).expect("record serializes");
    let schema = unknown_wire
        .pointer_mut("/content/actions/0/input_schema/schema")
        .expect("fixture action input schema exists");
    schema.as_object_mut().expect("schema is an object").insert(
        "fields".into(),
        json!([{
            "type": "future_secret",
            "key": "future",
            "payload": SECRET_PAYLOAD
        }]),
    );
    let mut unknown = serde_json::from_value::<RecordedExecutablePlanRevisionV1>(unknown_wire)
        .expect("unknown schema field kinds are preserved by the schema wire");
    reseal(&mut unknown);
    let error = ExecutablePlanRevision::try_from(unknown)
        .expect_err("Graph-v1 must reject opaque future schema fields");
    assert!(matches!(
        error,
        ExecutablePlanIntegrityError::NonCanonical {
            section: "actions.input_schema"
        }
    ));
    assert!(!format!("{error:?}").contains(SECRET_PAYLOAD));

    for secret_schema in [
        object_with_secret_default(json!({"token": SECRET_PAYLOAD})),
        object_with_secret_default(Value::Null),
        mode_with_secret_default(json!({"mode": "token", "value": SECRET_PAYLOAD})),
        mode_with_secret_default(Value::Null),
    ] {
        let mut record = fixture_record();
        record.content.actions[0].input_schema = recorded_schema(secret_schema);
        reseal(&mut record);
        assert!(matches!(
            ExecutablePlanRevision::try_from(record),
            Err(ExecutablePlanIntegrityError::NonCanonical {
                section: "actions.input_schema"
            } | ExecutablePlanIntegrityError::UnsupportedSchemaPolicy)
        ));
    }
}

#[test]
fn malformed_schema_decode_is_secret_free_and_fail_closed() {
    let mut encoded = serde_json::to_value(fixture_record()).expect("record serializes");
    let schema = encoded
        .pointer_mut("/content/actions/0/input_schema/schema")
        .expect("fixture action input schema exists");
    *schema = json!({
        "policy_version": 2,
        "fields": [{
            "type": "string",
            "key": format!("{SECRET_PAYLOAD} invalid")
        }]
    });

    let error = serde_json::from_value::<RecordedExecutablePlanRevisionV1>(encoded)
        .expect_err("a malformed typed schema must fail during decoding");
    assert!(error.to_string().contains("invalid Graph-v1 schema wire"));
    assert!(!error.to_string().contains(SECRET_PAYLOAD));
    assert!(!format!("{error:?}").contains(SECRET_PAYLOAD));
}

#[test]
fn non_object_recorded_schema_diagnostics_do_not_echo_payloads() {
    for payload in [
        json!(SECRET_PAYLOAD),
        json!([SECRET_PAYLOAD]),
        json!(null),
        json!(42),
    ] {
        let mut encoded = serde_json::to_value(fixture_record()).unwrap();
        *encoded
            .pointer_mut("/content/actions/0/input_schema/schema")
            .unwrap() = payload;
        for error in [
            serde_json::from_value::<RecordedExecutablePlanRevisionV1>(encoded.clone())
                .unwrap_err(),
            serde_json::from_str::<RecordedExecutablePlanRevisionV1>(&encoded.to_string())
                .unwrap_err(),
        ] {
            let mut cause: Option<&dyn std::error::Error> = Some(&error);
            while let Some(error) = cause {
                assert!(!error.to_string().contains(SECRET_PAYLOAD));
                assert!(!format!("{error:?}").contains(SECRET_PAYLOAD));
                cause = error.source();
            }
        }
    }
}

#[test]
fn exact_component_build_metadata_is_kept_but_plugin_build_metadata_is_rejected() {
    let mut component = fixture_record();
    component.content.actions[0].version.build = "linux.1".into();
    component.content.nodes[0].action_version.build = "linux.1".into();
    reseal(&mut component);
    ExecutablePlanRevision::try_from(component)
        .expect("exact component versions retain valid build metadata");

    let mut plugin = fixture_record();
    plugin.content.plugins[0].version.build = "linux.1".into();
    reseal(&mut plugin);
    assert!(matches!(
        ExecutablePlanRevision::try_from(plugin),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "plugins.version"
        })
    ));
}

#[test]
fn empty_reference_path_means_whole_output_and_requires_a_durable_edge() {
    let mut record = fixture_record();
    record.content.actions[0].input_schema = recorded_schema(
        Schema::builder()
            .property(
                ObjectField::new(field_key!("payload"))
                    .property(Property::string(field_key!("value"))),
            )
            .build()
            .expect("fixture consumer schema is valid"),
    );
    record.content.actions[0].output_schema = recorded_schema(
        Schema::builder()
            .property(Property::string(field_key!("value")))
            .build()
            .expect("fixture producer schema is valid"),
    );
    record.content.actions[0].inputs = vec![
        RecordedInputPortV1::Flow { key: "in".into() },
        RecordedInputPortV1::Support {
            key: "support".into(),
            required: false,
            multi: false,
            allowed_node_types: None,
            allowed_tags: None,
        },
    ]
    .into_boxed_slice();
    record.content.nodes = vec![minimal_node("source"), minimal_node("target")].into_boxed_slice();
    record.content.nodes[1].parameters = current_parameters([(
        "payload",
        RecordedParameterValueV1::Reference {
            node_key: "source".into(),
            output_path: ValuePath::root(),
        },
    )]);
    record.content.connections = vec![RecordedConnectionV1 {
        from_node: "source".into(),
        from_port: "out".into(),
        to_node: "target".into(),
        to_port: Some("support".into()),
    }]
    .into_boxed_slice();
    reseal(&mut record);
    ExecutablePlanRevision::try_from(record)
        .expect("an empty reference path selects the producer's whole output");
}

#[test]
fn component_closure_and_binding_references_fail_closed() {
    let mut unused = fixture_record();
    unused.content.credentials = vec![RecordedCredentialV1 {
        key: "demo.oauth".into(),
        plugin_key: "demo".into(),
        version: recorded_semver(1, 0, 0),
        pattern: RecordedAuthPatternV1::OAuth2,
        properties_schema: recorded_schema(ValidSchema::empty()),
        capability_bits: Capabilities::REFRESHABLE.bits(),
    }]
    .into_boxed_slice();
    reseal(&mut unused);
    assert!(matches!(
        ExecutablePlanRevision::try_from(unused),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "components.unused"
        })
    ));

    let mut dangling = resource_binding_record("primary");
    dangling.bindings[0].site = RecordedBindingSiteV1::Node("missing".into());
    reseal(&mut dangling);
    assert!(matches!(
        ExecutablePlanRevision::try_from(dangling),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "bindings.site"
        })
    ));
}

#[test]
fn nested_unknown_fields_fail_closed() {
    let record = resource_binding_record("primary");
    let mut encoded = serde_json::to_value(record).expect("record serializes");
    encoded
        .get_mut("bindings")
        .and_then(Value::as_array_mut)
        .and_then(|bindings| bindings.first_mut())
        .and_then(Value::as_object_mut)
        .expect("fixture binding is an object")
        .insert("future_field".into(), json!(true));
    let wire = serde_json::to_string(&encoded).expect("mutated record serializes");
    let error = serde_json::from_str::<RecordedExecutablePlanRevisionV1>(&wire)
        .expect_err("unknown nested record fields must fail closed");
    assert!(
        error.to_string().contains("unknown field"),
        "unexpected nested decode error: {error}"
    );
}

#[test]
fn checked_plan_roundtrips_record_and_redacts_debug_surfaces() {
    let record = credential_binding_record(SECRET_PAYLOAD, Capabilities::REFRESHABLE.bits());
    assert!(!format!("{record:?}").contains(SECRET_PAYLOAD));

    let wire_value = serde_json::to_value(&record).expect("record serializes");
    let decoded = serde_json::from_value::<RecordedExecutablePlanRevisionV1>(wire_value)
        .expect("record deserializes from an owned JSON value");
    let plan = ExecutablePlanRevision::try_from(decoded).expect("record is integrity-valid");
    assert_eq!(plan.bindings().len(), 1);
    assert_eq!(plan.bindings()[0].selector(), SECRET_PAYLOAD);
    assert!(!format!("{:?}", plan.bindings()[0]).contains(SECRET_PAYLOAD));
    assert!(!format!("{plan:?}").contains(SECRET_PAYLOAD));

    let graph = plan.execution_graph().expect("checked plan projects");
    assert_eq!(graph.bindings(), plan.bindings());
    assert_eq!(graph.bindings()[0].selector(), SECRET_PAYLOAD);
    assert!(
        graph
            .nodes()
            .iter()
            .all(|node| node.slot_bindings.is_empty())
    );
    assert!(!format!("{graph:?}").contains(SECRET_PAYLOAD));

    let projected = RecordedExecutablePlanRevisionV1::from(&plan);
    let reloaded = ExecutablePlanRevision::try_from(projected).expect("roundtrip remains valid");
    assert_eq!(reloaded.id(), plan.id());
    assert_eq!(reloaded.workflow_version_id(), plan.workflow_version_id());
    assert_eq!(reloaded.plugin_set_id(), plan.plugin_set_id());
    assert_eq!(
        reloaded.worker_flavor_revision_id(),
        plan.worker_flavor_revision_id()
    );
}

#[test]
fn legacy_binding_records_decode_without_inventing_selector_provenance() {
    let mut binding = credential_binding(
        "auth",
        "cred_legacy-looking",
        Capabilities::REFRESHABLE.bits(),
    );
    binding.selector_provenance = None;
    let wire = serde_json::to_value(&binding).unwrap();
    let decoded: RecordedBindingV1 = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(&decoded).unwrap(), wire);
    let binding = PlanBindingRequirement::try_from(&decoded).unwrap();

    assert_eq!(
        binding.selector_provenance(),
        PlanBindingSelectorProvenance::Legacy
    );
}

#[test]
fn current_binding_records_distinguish_defaults_from_overrides_without_prefix_inference() {
    let mut default_record = credential_binding_record("auth", Capabilities::REFRESHABLE.bits());
    label(
        &mut default_record,
        COMPILER_VERSION_GRAPH_V5,
        CANONICAL_HASH_VERSION_V3,
    );
    default_record.content.actions[0].effect_contract =
        Some(crate::plan_effect::RecordedActionEffectV1::ReadOnly);
    default_record.bindings[0].slot_key = "auth".into();
    default_record.bindings[0].selector = "auth".into();
    default_record.bindings[0].selector_provenance =
        Some(RecordedBindingSelectorProvenanceV1::DefaultName);
    reseal(&mut default_record);

    let mut override_record =
        credential_binding_record("primary", Capabilities::REFRESHABLE.bits());
    label(
        &mut override_record,
        COMPILER_VERSION_GRAPH_V5,
        CANONICAL_HASH_VERSION_V3,
    );
    override_record.content.actions[0].effect_contract =
        Some(crate::plan_effect::RecordedActionEffectV1::ReadOnly);
    override_record.bindings[0].selector_provenance =
        Some(RecordedBindingSelectorProvenanceV1::CredentialIdOverride);
    reseal(&mut override_record);

    let default_plan = ExecutablePlanRevision::try_from(default_record).unwrap();
    let override_plan = ExecutablePlanRevision::try_from(override_record).unwrap();
    assert_eq!(
        default_plan.bindings()[0].selector_provenance(),
        PlanBindingSelectorProvenance::DefaultName
    );
    assert_eq!(
        override_plan.bindings()[0].selector_provenance(),
        PlanBindingSelectorProvenance::CredentialIdOverride
    );
    assert_eq!(override_plan.bindings()[0].selector(), "primary");
}

#[test]
fn current_binding_record_rejects_cross_kind_selector_provenance() {
    let mut record = credential_binding_record("primary", Capabilities::REFRESHABLE.bits());
    label(
        &mut record,
        COMPILER_VERSION_GRAPH_V5,
        CANONICAL_HASH_VERSION_V3,
    );
    record.content.actions[0].effect_contract =
        Some(crate::plan_effect::RecordedActionEffectV1::ReadOnly);
    record.bindings[0].selector_provenance =
        Some(RecordedBindingSelectorProvenanceV1::ResourceIdOverride);
    reseal(&mut record);

    assert!(matches!(
        ExecutablePlanRevision::try_from(record),
        Err(ExecutablePlanIntegrityError::NonCanonical {
            section: "bindings.selector_provenance"
        })
    ));
}

/// Only a new plan is refused for a repeated row. A plan from before the check
/// has to load, or its workflow and its waiting runs would stop.
#[test]
fn a_recorded_plan_with_a_repeated_row_still_loads() {
    let row = Property::object(field_key!("item"))
        .property(Property::string(field_key!("name")).required());
    let rows = Property::list(field_key!("rows"))
        .item(row)
        .with_rule(nebula_schema::Rule::unique_by("name").unwrap())
        .no_expression();
    let mut record = fixture_record();
    record.content.actions[0].input_schema =
        recorded_schema(Schema::builder().property(rows).build().unwrap());
    let data = json!({"rows": [{"name": "a"}, {"name": "a"}]});
    let parameters = NodeParameters::new(data.as_object().unwrap().clone(), Vec::new()).unwrap();
    let refused = repeated_rows(&parameters, &record.content.actions[0]);
    assert_eq!(refused.len(), 1);
    record.content.nodes[0].parameters = RecordedParametersV1::Sourced(parameters);
    reseal(&mut record);
    ExecutablePlanRevision::try_from_recorded_v1(record).unwrap();
}
