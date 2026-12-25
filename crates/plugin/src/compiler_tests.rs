use std::{
    cell::RefCell,
    sync::{Arc, OnceLock},
};

use nebula_action::{
    Action, ActionContext, ActionError, ActionFactory, ActionKind, ActionMetadata, ActionResult,
    FromWorkflowNode, GenericTriggerFactory, InstanceFactory, StatelessAction, TriggerAction,
    TriggerContext, TriggerEventOutcome, TriggerSource,
};
use nebula_core::{
    ArtifactSetDigest, Dependencies, PluginKey, WorkflowId, WorkflowVersionId, node_key,
};
use nebula_metadata::PluginManifest;
use nebula_schema::{
    ObjectField, Predicate, Property, Rule, Schema, SecretField, UseTarget, ValidSchema, ValuePath,
    field_key,
};
use nebula_workflow::{NodeDefinition, NodeParameters, ValueSource, WorkflowBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::*;

const SECRET_PAYLOAD: &str = "compiler-secret-that-must-not-leak";

/// Red→green proof that provider selection does not depend on hash order.
///
/// `PluginKey` permits `.`, so `acme` and `acme.storage` can both
/// namespace-own `acme.storage.bucket`. The winner's key is hashed into the
/// content-addressed revision id, so picking whichever provider the
/// registry's `HashMap` yielded first made two replicas compile the same
/// registry and workflow to different `ExecutablePlanRevisionId`s.
#[test]
fn provider_selection_is_lowest_key_regardless_of_iteration_order() {
    let forward =
        lowest_keyed_provider([("acme.storage", "namespaced"), ("acme", "root")].into_iter());
    let reverse =
        lowest_keyed_provider([("acme", "root"), ("acme.storage", "namespaced")].into_iter());

    assert_eq!(
        forward, reverse,
        "the same provider set must resolve identically whatever order it is walked in"
    );
    assert_eq!(
        forward,
        Some("root"),
        "the lowest plugin key is the deterministic winner"
    );
    assert_eq!(
        lowest_keyed_provider(std::iter::empty::<(&str, &str)>()),
        None,
        "no provider still means no provider"
    );
}

/// Red→green proof that a deny-all connection filter is never inverted.
///
/// `None` is "unfiltered" and a present list is "only these", so an
/// explicitly empty list means "accept nothing". Canonicalizing it to
/// `None` admitted every source node onto the port — the exact opposite of
/// what the plugin declared — and produced a record the plan validator
/// rejects as noncanonical anyway.
#[test]
fn empty_connection_filter_is_refused_not_collapsed_to_unfiltered() {
    let empty: &[String] = &[];
    assert!(
        matches!(
            canonical_optional_strings(Some(empty)),
            Err(ContractProjectionError::EmptyConnectionFilter)
        ),
        "an explicitly empty filter must be refused, never read as unfiltered"
    );

    assert!(
        matches!(canonical_optional_strings(None), Ok(None)),
        "an absent filter is genuinely unfiltered"
    );

    let projected =
        canonical_optional_strings(Some(&["b".to_owned(), "a".to_owned(), "b".to_owned()]))
            .expect("a non-empty filter must project")
            .expect("a present filter must stay present");
    assert_eq!(
        &*projected,
        ["a".to_owned(), "b".to_owned()],
        "a present filter is sorted and deduplicated, and stays present"
    );
}

thread_local! {
    static INPUT_SCHEMA: RefCell<Option<ValidSchema>> = const { RefCell::new(None) };
    static OUTPUT_SCHEMA: RefCell<Option<ValidSchema>> = const { RefCell::new(None) };
    static TRIGGER_DRAFT: RefCell<Option<ActionMetadata>> = const { RefCell::new(None) };
}

#[derive(Deserialize)]
struct ContractInput(Value);

impl nebula_schema::HasSchema for ContractInput {
    fn schema() -> Result<ValidSchema, nebula_schema::ValidationReport> {
        Ok(INPUT_SCHEMA.with(|schema| {
            schema
                .borrow()
                .clone()
                .expect("input schema is installed during fixture admission")
        }))
    }
}

#[derive(Serialize)]
struct ContractOutput(Value);

impl nebula_schema::HasSchema for ContractOutput {
    fn schema() -> Result<ValidSchema, nebula_schema::ValidationReport> {
        Ok(OUTPUT_SCHEMA.with(|schema| {
            schema
                .borrow()
                .clone()
                .expect("output schema is installed during fixture admission")
        }))
    }
}

/// Backing stateless action for one compiler fixture key: every catalog entry
/// is its own type, so each fixture key has its own `INDEX`.
struct ContractAction<const INDEX: usize>;

/// Fixture keys the stateless compiler fixtures register, by `INDEX`.
const CONTRACT_KEYS: [&str; 7] = [
    "demo.conditional",
    "demo.dynamic",
    "demo.literal",
    "demo.run",
    "demo.secret",
    "demo.source",
    "demo.target",
];

impl<const INDEX: usize> Action for ContractAction<INDEX> {
    const KEY: &'static str = CONTRACT_KEYS[INDEX];
    type Input = ContractInput;
    type Output = ContractOutput;

    fn metadata() -> ActionMetadata {
        contract_metadata(Self::KEY)
    }

    fn dependencies() -> &'static Dependencies {
        empty_dependencies()
    }
}

impl<const INDEX: usize> StatelessAction for ContractAction<INDEX> {
    async fn execute(
        &self,
        input: ContractInput,
        _context: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<ContractOutput>, ActionError> {
        Ok(ActionResult::success(ContractOutput(input.0)))
    }
}

/// The metadata every compiler fixture declares, named after its local key.
fn contract_metadata(key: &str) -> ActionMetadata {
    let local_key = key.strip_prefix("demo.").unwrap_or(key);
    ActionMetadata::new(
        nebula_action::MetadataName::try_from(local_key).expect("fixture display name"),
        "compiler contract fixture",
    )
    .with_effect_contract(nebula_action::effect::ActionEffectContract::ReadOnly)
}

fn contract_action_factory<const INDEX: usize>() -> Arc<dyn ActionFactory> {
    Arc::new(
        InstanceFactory::new(ContractAction::<INDEX>)
            .expect("stateless compiler fixture contract must admit"),
    )
}

struct ContractTrigger;

impl Action for ContractTrigger {
    const KEY: &'static str = "demo.start";
    type Input = ContractInput;
    type Output = ContractOutput;

    fn metadata() -> ActionMetadata {
        TRIGGER_DRAFT.with(|draft| {
            draft
                .borrow()
                .clone()
                .expect("trigger draft is installed during fixture admission")
        })
    }

    fn dependencies() -> &'static Dependencies {
        empty_dependencies()
    }
}

impl FromWorkflowNode for ContractTrigger {
    type Error = ActionError;

    async fn from_workflow_node<'a>(
        _node: &'a NodeDefinition,
        _context: &'a dyn ActionContext,
    ) -> Result<Self, Self::Error> {
        Ok(Self)
    }
}

struct ContractTriggerSource;

impl TriggerSource for ContractTriggerSource {
    type Event = Value;
}

impl TriggerAction for ContractTrigger {
    type Source = ContractTriggerSource;
    type Error = ActionError;

    async fn start(&self, _context: &(impl TriggerContext + ?Sized)) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn stop(&self, _context: &(impl TriggerContext + ?Sized)) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn handle(
        &self,
        _context: &(impl TriggerContext + ?Sized),
        _event: Value,
    ) -> Result<TriggerEventOutcome, Self::Error> {
        Err(ActionError::fatal(
            "compiler contract trigger does not accept external events",
        ))
    }
}

fn empty_dependencies() -> &'static Dependencies {
    static DEPENDENCIES: OnceLock<Dependencies> = OnceLock::new();
    DEPENDENCIES.get_or_init(Dependencies::new)
}

struct TestPlugin {
    manifest: PluginManifest,
    actions: Vec<Arc<dyn ActionFactory>>,
}

impl std::fmt::Debug for TestPlugin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TestPlugin")
            .field("key", self.manifest.key())
            .finish()
    }
}

impl crate::Plugin for TestPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn actions(&self) -> Vec<Arc<dyn ActionFactory>> {
        self.actions.clone()
    }
}

fn action_factory(
    local_key: &str,
    kind: ActionKind,
    input_schema: ValidSchema,
    output_schema: ValidSchema,
) -> Arc<dyn ActionFactory> {
    let key = format!("demo.{local_key}");
    INPUT_SCHEMA.with(|schema| *schema.borrow_mut() = Some(input_schema));
    OUTPUT_SCHEMA.with(|schema| *schema.borrow_mut() = Some(output_schema));
    let factory: Arc<dyn ActionFactory> = match kind {
        ActionKind::Stateless => match CONTRACT_KEYS.iter().position(|known| *known == key) {
            Some(0) => contract_action_factory::<0>(),
            Some(1) => contract_action_factory::<1>(),
            Some(2) => contract_action_factory::<2>(),
            Some(3) => contract_action_factory::<3>(),
            Some(4) => contract_action_factory::<4>(),
            Some(5) => contract_action_factory::<5>(),
            Some(6) => contract_action_factory::<6>(),
            _ => panic!("compiler fixture key {key} has no fixture type"),
        },
        ActionKind::Trigger => {
            assert_eq!(
                key,
                ContractTrigger::KEY,
                "a typed trigger fixture has the one key its type declares"
            );
            TRIGGER_DRAFT.with(|installed| *installed.borrow_mut() = Some(contract_metadata(&key)));
            let factory = Arc::new(
                GenericTriggerFactory::<ContractTrigger>::new()
                    .expect("trigger compiler fixture contract must admit"),
            );
            TRIGGER_DRAFT.with(|installed| *installed.borrow_mut() = None);
            factory
        },
        _ => panic!("compiler contract fixture only supports stateless and trigger actions"),
    };
    INPUT_SCHEMA.with(|schema| *schema.borrow_mut() = None);
    OUTPUT_SCHEMA.with(|schema| *schema.borrow_mut() = None);
    factory
}

fn mode_equals(expected: &str) -> Rule {
    Rule::predicate(
        Predicate::eq("mode", expected).expect("the static fixture predicate path is valid"),
    )
    .expect("the static fixture predicate is bounded")
}

fn conditional_input_schema() -> ValidSchema {
    let for_mode = mode_equals("for");
    Schema::builder()
        .property(
            Property::select(field_key!("mode"))
                .option("for", "For a duration")
                .option("until", "Until an instant")
                .required(),
        )
        .property(
            Property::integer(field_key!("amount"))
                .min_int(1)
                .required_when(for_mode.clone()),
        )
        .property(
            Property::select(field_key!("unit"))
                .option("milliseconds", "Milliseconds")
                .option("seconds", "Seconds")
                .required_when(for_mode),
        )
        .build()
        .expect("fixture input schema is valid")
}

fn reference_discriminator_error(
    input_schema: ValidSchema,
    nested_key: &str,
    nested_value: Value,
    identity_byte: u8,
) -> PlanCompilationError {
    let mode_output = Schema::builder()
        .property(Property::string(field_key!("mode")))
        .build()
        .expect("fixture output schema is valid");
    let registry = frozen(vec![
        action_factory(
            "source",
            ActionKind::Stateless,
            ValidSchema::empty(),
            mode_output,
        ),
        action_factory(
            "conditional",
            ActionKind::Stateless,
            input_schema,
            ValidSchema::empty(),
        ),
    ]);
    let source = NodeDefinition::new(node_key!("source"), "Source", "demo", "source")
        .expect("fixture source node is valid");
    let target = NodeDefinition::new(node_key!("target"), "Target", "demo", "conditional")
        .expect("fixture target node is valid")
        .with_reference(
            "mode",
            node_key!("source"),
            ValuePath::from_pointer("/mode").unwrap(),
        )
        .with_parameter(nested_key, nested_value);
    let workflow = WorkflowBuilder::new("Reference-backed nested condition")
        .id(WorkflowId::from_bytes([identity_byte; 16]))
        .add_node(source)
        .add_node(target)
        .connect(node_key!("source"), node_key!("target"))
        .build()
        .expect("fixture workflow is structurally valid");

    compile_error(&registry, &workflow)
}

fn frozen(actions: Vec<Arc<dyn ActionFactory>>) -> FrozenPluginRegistry {
    let plugin = TestPlugin {
        manifest: PluginManifest::builder("demo", "Demo")
            .build()
            .expect("fixture manifest is valid"),
        actions,
    };
    let resolved =
        Arc::new(ResolvedPlugin::from(plugin).expect("fixture plugin contracts resolve"));
    let mut registry = crate::PluginRegistry::new();
    registry
        .register(resolved)
        .expect("fixture plugin registers once");
    registry
        .freeze(
            ArtifactSetDigest::from_bytes([0x61; 32]),
            "1.0.0"
                .parse()
                .expect("fixture runtime contract version is valid"),
        )
        .expect("fixture registry freezes")
}

fn one_node_workflow(node: NodeDefinition) -> WorkflowDefinition {
    WorkflowBuilder::new("Compiler contract")
        .id(WorkflowId::from_bytes([0x62; 16]))
        .add_node(node)
        .build()
        .expect("fixture workflow is structurally valid")
}

#[test]
fn current_checkpoint_policy_is_inherited_and_historical_contracts_mismatch() {
    let registry = frozen(vec![action_factory(
        "run",
        ActionKind::Stateless,
        ValidSchema::empty(),
        ValidSchema::empty(),
    )]);
    let workflow =
        one_node_workflow(NodeDefinition::new(node_key!("run"), "Run", "demo", "run").unwrap());
    let current = registry
        .compile_graph_v1(WorkflowVersionId::from_bytes([0x63; 16]), &workflow)
        .expect("current authoring compiles");
    assert!(
        current
            .recorded()
            .content
            .actions
            .iter()
            .all(|action| { action.checkpoint_policy == RecordedCheckpointPolicyV1::Inherit })
    );
    current
        .validate_against(&registry)
        .expect("current contracts match");
    assert_eq!(current.execution_graph().unwrap().nodes().len(), 1);
    for policy in [
        RecordedCheckpointPolicyV1::OnePass,
        RecordedCheckpointPolicyV1::Stepwise,
        RecordedCheckpointPolicyV1::ForcedHandoff,
    ] {
        let mut historical = current.recorded().clone();
        historical.content.actions[0].checkpoint_policy = policy;
        historical.claimed_id = historical.recomputed_id().unwrap();
        let plan = ExecutablePlanRevision::try_from_recorded_v1(historical)
            .expect("historical checkpoint policy passes integrity");
        std::assert_matches!(
            plan.validate_against(&registry),
            Err(crate::PlanRegistryCompatibilityError::ContractMismatch { section: "actions" })
        );
        std::assert_matches!(
            plan.execution_graph(),
            Err(crate::ExecutionGraphProjectionError::UnsupportedCheckpointPolicy)
        );
    }
}

fn compile_error(
    registry: &FrozenPluginRegistry,
    workflow: &WorkflowDefinition,
) -> PlanCompilationError {
    registry
        .compile_graph_v1(WorkflowVersionId::from_bytes([0x63; 16]), workflow)
        .expect_err("fixture must fail Graph-v1 compilation")
}

#[test]
fn json_pointer_escapes_dynamic_identifier_segments() {
    assert_eq!(
        JsonPointer::root("nodes")
            .child("a/b~c")
            .child("parameters")
            .into_string(),
        "/nodes/a~1b~0c/parameters"
    );
}

#[test]
fn diagnostics_are_stably_sorted_and_payload_free() {
    let mut diagnostics = Diagnostics::default();
    let plugin = PluginKey::new("sample").unwrap();
    diagnostics.push(
        DiagnosticCode::MissingPlugin,
        JsonPointer::root("nodes").child("b"),
        DiagnosticValue::RegisteredPlugin,
        DiagnosticValue::Plugin(&plugin),
        Remediation::RegisterPlugin,
    );
    diagnostics.push(
        DiagnosticCode::MissingPlugin,
        JsonPointer::root("nodes").child("a"),
        DiagnosticValue::RegisteredPlugin,
        DiagnosticValue::Plugin(&plugin),
        Remediation::RegisterPlugin,
    );
    let error = diagnostics.into_error().unwrap();
    assert_eq!(error.diagnostics().len(), 2);
    assert_eq!(error.diagnostics()[0].path(), "/nodes/a");
    assert_eq!(
        error.diagnostics()[0].code(),
        "PLUGIN_PLAN_GRAPH_V1:MISSING_PLUGIN"
    );
    assert!(!format!("{error:?}").contains("credential-value"));
}

#[test]
fn tagged_literal_is_not_reclassified_but_expression_is_rejected() {
    let input_schema = Schema::builder()
        .property(Property::string(field_key!("value")).no_expression())
        .build()
        .expect("fixture schema is valid");
    let registry = frozen(vec![action_factory(
        "literal",
        ActionKind::Stateless,
        input_schema,
        ValidSchema::empty(),
    )]);
    let literal = NodeDefinition::new(node_key!("run"), "Run", "demo", "literal")
        .expect("fixture node is valid")
        .with_parameter("value", "{{ $workflow.input }}");
    registry
        .compile_graph_v1(
            WorkflowVersionId::from_bytes([0x64; 16]),
            &one_node_workflow(literal),
        )
        .expect("the explicitly tagged literal remains a literal");

    let expression = NodeDefinition::new(node_key!("run"), "Run", "demo", "literal")
        .expect("fixture node is valid")
        .with_expression("value", "$workflow.input");
    let error = compile_error(&registry, &one_node_workflow(expression));
    assert!(error.diagnostics().iter().any(|diagnostic| {
        diagnostic.code() == "PLUGIN_PLAN_GRAPH_V1:INVALID_PARAMETER_CONTRACT"
            && diagnostic.path() == "/nodes/run/parameters/value"
    }));
}

#[test]
fn gradual_any_accepts_canonical_arbitrary_parameters() {
    let registry = frozen(vec![action_factory(
        "dynamic",
        ActionKind::Stateless,
        ValidSchema::any(),
        ValidSchema::empty(),
    )]);
    let node = NodeDefinition::new(node_key!("run"), "Run", "demo", "dynamic")
        .expect("fixture node is valid")
        .with_parameter("mode", "for")
        .with_parameter("payload", json!({"nested": [true, 7, null]}));

    registry
        .compile_graph_v1(
            WorkflowVersionId::from_bytes([0x68; 16]),
            &one_node_workflow(node),
        )
        .expect("a gradual Any input accepts a canonical parameter bag");
}

#[test]
fn gradual_any_accepts_a_whole_output_reference_under_an_arbitrary_key() {
    let output_schema = Schema::builder()
        .property(Property::string(field_key!("value")))
        .build()
        .expect("fixture output schema is valid");
    let registry = frozen(vec![
        action_factory(
            "source",
            ActionKind::Stateless,
            ValidSchema::empty(),
            output_schema,
        ),
        action_factory(
            "dynamic",
            ActionKind::Stateless,
            ValidSchema::any(),
            ValidSchema::empty(),
        ),
    ]);
    let source = NodeDefinition::new(node_key!("source"), "Source", "demo", "source")
        .expect("fixture source node is valid");
    let target = NodeDefinition::new(node_key!("target"), "Target", "demo", "dynamic")
        .expect("fixture target node is valid")
        .with_reference("arbitrary_payload", node_key!("source"), ValuePath::root());
    let workflow = WorkflowBuilder::new("Gradual whole-output reference")
        .id(WorkflowId::from_bytes([0x69; 16]))
        .add_node(source)
        .add_node(target)
        .connect(node_key!("source"), node_key!("target"))
        .build()
        .expect("fixture workflow is structurally valid");

    registry
        .compile_graph_v1(WorkflowVersionId::from_bytes([0x6a; 16]), &workflow)
        .expect("a gradual Any input accepts a whole-output reference");
}

/// A field takes the whole output of a node when its type is proven to fit.
#[test]
fn a_reference_to_a_whole_output_is_checked_against_its_field() {
    let record = |field: Property| Schema::builder().property(field).build().unwrap();
    let name = || record(Property::string(field_key!("name")).into());
    let token = || record(Property::secret(field_key!("token")).into());
    let text = || nebula_schema::schema_of::<String>().unwrap();
    let key = || field_key!("value");
    let json = || Property::from(Property::json(key()));
    let string = || Property::from(Property::string(key()));
    let object = Property::object(key()).property(Property::string(field_key!("name")));

    for (output, field, fits) in [
        (name(), json(), true),
        (ValidSchema::any(), json(), true),
        (text(), json(), true),
        (token(), json(), false),
        (text(), string(), true),
        (name(), string(), false),
        (ValidSchema::any(), string(), false),
        (name(), object.into(), true),
    ] {
        let case = format!("{:?} into {}", output.kind(), field.type_name());
        let registry = frozen(vec![
            action_factory(
                "source",
                ActionKind::Stateless,
                ValidSchema::empty(),
                output,
            ),
            action_factory(
                "target",
                ActionKind::Stateless,
                record(field),
                ValidSchema::empty(),
            ),
        ]);
        let source = NodeDefinition::new(node_key!("source"), "Source", "demo", "source").unwrap();
        let target = NodeDefinition::new(node_key!("target"), "Target", "demo", "target")
            .unwrap()
            .with_reference("value", node_key!("source"), ValuePath::root());
        let workflow = WorkflowBuilder::new("Whole-output reference")
            .add_node(source)
            .add_node(target)
            .connect(node_key!("source"), node_key!("target"))
            .build()
            .unwrap();

        if fits {
            registry
                .compile_graph_v1(WorkflowVersionId::new(), &workflow)
                .expect(&case);
            continue;
        }
        let error = compile_error(&registry, &workflow);
        let [refused] = error.diagnostics() else {
            panic!("{case}: {error:?}");
        };
        assert_eq!(
            [refused.code(), refused.path()],
            [
                "PLUGIN_PLAN_GRAPH_V1:INVALID_REFERENCE_CONTRACT",
                "/nodes/target/parameters/value"
            ],
            "{case}"
        );
    }
}

#[test]
fn gradual_any_accepts_an_existing_authored_path_under_an_arbitrary_key() {
    let output_schema = Schema::builder()
        .property(Property::string(field_key!("value")))
        .build()
        .expect("fixture output schema is valid");
    let registry = frozen(vec![
        action_factory(
            "source",
            ActionKind::Stateless,
            ValidSchema::empty(),
            output_schema,
        ),
        action_factory(
            "dynamic",
            ActionKind::Stateless,
            ValidSchema::any(),
            ValidSchema::empty(),
        ),
    ]);
    let source = NodeDefinition::new(node_key!("source"), "Source", "demo", "source")
        .expect("fixture source node is valid");
    let target = NodeDefinition::new(node_key!("target"), "Target", "demo", "dynamic")
        .expect("fixture target node is valid")
        .with_reference(
            "arbitrary_value",
            node_key!("source"),
            ValuePath::from_pointer("/value").unwrap(),
        );
    let workflow = WorkflowBuilder::new("Gradual authored-path reference")
        .id(WorkflowId::from_bytes([0x6b; 16]))
        .add_node(source)
        .add_node(target)
        .connect(node_key!("source"), node_key!("target"))
        .build()
        .expect("fixture workflow is structurally valid");

    registry
        .compile_graph_v1(WorkflowVersionId::from_bytes([0x6c; 16]), &workflow)
        .expect("a gradual Any input accepts an existing authored path");
}

#[test]
fn conditional_parameter_contract_is_checked_with_the_complete_parameter_bag() {
    let registry = frozen(vec![action_factory(
        "conditional",
        ActionKind::Stateless,
        conditional_input_schema(),
        ValidSchema::empty(),
    )]);
    let node = NodeDefinition::new(node_key!("run"), "Run", "demo", "conditional")
        .expect("fixture node is valid")
        .with_parameter("mode", "for")
        .with_parameter("amount", json!(60_000))
        .with_parameter("unit", "milliseconds");

    registry
        .compile_graph_v1(
            WorkflowVersionId::from_bytes([0x6d; 16]),
            &one_node_workflow(node),
        )
        .expect("conditional fields are validated with their discriminator present");
}

#[test]
fn conditional_parameter_contract_rejects_a_value_outside_the_field_rules() {
    let registry = frozen(vec![action_factory(
        "conditional",
        ActionKind::Stateless,
        conditional_input_schema(),
        ValidSchema::empty(),
    )]);
    let node = NodeDefinition::new(node_key!("run"), "Run", "demo", "conditional")
        .expect("fixture node is valid")
        .with_parameter("mode", "for")
        .with_parameter("amount", 0)
        .with_parameter("unit", "milliseconds");

    let error = compile_error(&registry, &one_node_workflow(node));
    assert!(
        error.diagnostics().iter().any(|diagnostic| {
            diagnostic.code() == "PLUGIN_PLAN_GRAPH_V1:INVALID_PARAMETER_CONTRACT"
                && diagnostic.path() == "/nodes/run/parameters/amount"
        }),
        "{:?}",
        error.diagnostics()
    );
}

#[test]
fn conditional_parameter_contract_rejects_a_reference_backed_discriminator() {
    let mode_output = Schema::builder()
        .property(Property::string(field_key!("mode")))
        .build()
        .expect("fixture output schema is valid");
    let registry = frozen(vec![
        action_factory(
            "source",
            ActionKind::Stateless,
            ValidSchema::empty(),
            mode_output,
        ),
        action_factory(
            "conditional",
            ActionKind::Stateless,
            conditional_input_schema(),
            ValidSchema::empty(),
        ),
    ]);
    let source = NodeDefinition::new(node_key!("source"), "Source", "demo", "source")
        .expect("fixture source node is valid");
    let target = NodeDefinition::new(node_key!("target"), "Target", "demo", "conditional")
        .expect("fixture target node is valid")
        .with_reference(
            "mode",
            node_key!("source"),
            ValuePath::from_pointer("/mode").unwrap(),
        )
        .with_parameter("amount", json!(60_000))
        .with_parameter("unit", "milliseconds");
    let workflow = WorkflowBuilder::new("Reference-backed conditional discriminator")
        .id(WorkflowId::from_bytes([0x6e; 16]))
        .add_node(source)
        .add_node(target)
        .connect(node_key!("source"), node_key!("target"))
        .build()
        .expect("fixture workflow is structurally valid");

    let error = compile_error(&registry, &workflow);
    assert!(
        error.diagnostics().iter().any(|diagnostic| {
            diagnostic.code() == "PLUGIN_PLAN_GRAPH_V1:INVALID_PARAMETER_CONTRACT"
                && diagnostic.path() == "/nodes/target/parameters/amount"
        }),
        "{:?}",
        error.diagnostics()
    );
}

#[test]
fn nested_object_condition_cannot_depend_on_a_reference_backed_discriminator() {
    let schema =
        Schema::builder()
            .property(Property::string(field_key!("mode")).required())
            .property(Property::object(field_key!("config")).property(
                Property::string(field_key!("token")).required_when(mode_equals("advanced")),
            ))
            .build()
            .expect("fixture nested-object schema is valid");

    let error = reference_discriminator_error(schema, "config", json!({}), 0x6f);
    assert!(
        error.diagnostics().iter().any(|diagnostic| {
            diagnostic.code() == "PLUGIN_PLAN_GRAPH_V1:INVALID_PARAMETER_CONTRACT"
                && diagnostic.path() == "/nodes/target/parameters/config"
        }),
        "{:?}",
        error.diagnostics()
    );
}

/// The condition of a row reads that row, so a referenced value elsewhere in
/// the list does not hold it back.
#[test]
fn a_row_condition_cannot_depend_on_a_reference_in_its_row() {
    let by_email = Rule::predicate(Predicate::Eq(
        ValuePath::from_pointer("/to/*/kind").unwrap(),
        json!("email"),
    ))
    .unwrap();
    let input = Schema::builder()
        .property(
            Property::list(field_key!("to")).item(
                Property::object(field_key!("recipient"))
                    .property(Property::string(field_key!("kind")))
                    .property(Property::string(field_key!("address")).required_when(by_email)),
            ),
        )
        .build()
        .unwrap();
    let output = Schema::builder()
        .property(Property::string(field_key!("mode")))
        .build()
        .unwrap();
    let registry = frozen(vec![
        action_factory(
            "source",
            ActionKind::Stateless,
            ValidSchema::empty(),
            output,
        ),
        action_factory(
            "conditional",
            ActionKind::Stateless,
            input,
            ValidSchema::empty(),
        ),
    ]);
    let compiled = |place: &str| {
        let data = json!({"to": [
            {"kind": "phone"},
            {"kind": "email", "address": "ops@example.com"},
        ]});
        let mut data: serde_json::Map<String, Value> = serde_json::from_value(data).unwrap();
        data["to"][1][place] = Value::Null;
        let reference = ValueSource::Reference {
            path: ValuePath::from_segments(["to", "1", place]),
            node: node_key!("source"),
            output: ValuePath::single("mode"),
        };
        let target = NodeDefinition::new(node_key!("target"), "Target", "demo", "conditional")
            .unwrap()
            .with_parameters(NodeParameters::new(data, vec![reference]).unwrap());
        let workflow = WorkflowBuilder::new("Reference in a row")
            .id(WorkflowId::from_bytes([0x71; 16]))
            .add_node(NodeDefinition::new(node_key!("source"), "Source", "demo", "source").unwrap())
            .add_node(target)
            .connect(node_key!("source"), node_key!("target"))
            .build()
            .unwrap();
        registry.compile_graph_v1(WorkflowVersionId::from_bytes([0x63; 16]), &workflow)
    };
    assert!(compiled("address").is_ok());
    let error = compiled("kind").unwrap_err();
    assert!(
        error.diagnostics().iter().any(|diagnostic| {
            diagnostic.code() == "PLUGIN_PLAN_GRAPH_V1:INVALID_PARAMETER_CONTRACT"
                && diagnostic.path() == "/nodes/target/parameters/to"
        }),
        "{:?}",
        error.diagnostics()
    );
}

#[test]
fn nested_list_condition_cannot_depend_on_a_reference_backed_discriminator() {
    let schema = Schema::builder()
        .property(Property::string(field_key!("mode")).required())
        .property(Property::list(field_key!("items")).item(
            Property::object(field_key!("item")).property(
                Property::string(field_key!("token")).required_when(mode_equals("advanced")),
            ),
        ))
        .build()
        .expect("fixture nested-list schema is valid");

    let error = reference_discriminator_error(schema, "items", json!([{}]), 0x70);
    assert!(
        error.diagnostics().iter().any(|diagnostic| {
            diagnostic.code() == "PLUGIN_PLAN_GRAPH_V1:INVALID_PARAMETER_CONTRACT"
                && diagnostic.path() == "/nodes/target/parameters/items"
        }),
        "{:?}",
        error.diagnostics()
    );
}

#[test]
fn nested_secret_parameter_is_rejected_without_payload_disclosure() {
    let input_schema = Schema::builder()
        .property(
            ObjectField::new(field_key!("auth")).property(SecretField::new(field_key!("token"))),
        )
        .build()
        .expect("fixture schema is valid");
    let registry = frozen(vec![action_factory(
        "secret",
        ActionKind::Stateless,
        input_schema,
        ValidSchema::empty(),
    )]);
    let node = NodeDefinition::new(node_key!("run"), "Run", "demo", "secret")
        .expect("fixture node is valid")
        .with_parameter("auth", json!({"token": SECRET_PAYLOAD}));
    let error = compile_error(&registry, &one_node_workflow(node));
    let diagnostic = error
        .diagnostics()
        .iter()
        .find(|diagnostic| {
            diagnostic.code() == "PLUGIN_PLAN_GRAPH_V1:INVALID_PARAMETER_CONTRACT"
                && diagnostic.path() == "/nodes/run/parameters/auth/token"
        })
        .expect("secret parameter has an exact safe diagnostic");
    for field in [
        diagnostic.code(),
        diagnostic.path(),
        diagnostic.expected(),
        diagnostic.actual(),
        diagnostic.remediation(),
        diagnostic.rule().unwrap().message(),
    ] {
        assert!(!field.contains(SECRET_PAYLOAD));
    }
    assert!(!error.to_string().contains(SECRET_PAYLOAD));
    assert!(!format!("{error:?}").contains(SECRET_PAYLOAD));
}

/// A form shows the text of the rule next to the field, so every kind of fault
/// has a place, a code and a text.
#[test]
fn a_fault_of_a_form_names_the_field_and_the_rule() {
    fn input() -> nebula_schema::SchemaBuilder {
        Schema::builder()
            .property(
                Property::string(field_key!("text"))
                    .required()
                    .no_expression(),
            )
            .property(Property::number(field_key!("retries")).max(3))
            .property(
                Property::list(field_key!("to")).item(
                    Property::object(field_key!("recipient"))
                        .property(Property::string(field_key!("address")).min_length(3)),
                ),
            )
            .property(SecretField::new(field_key!("token")))
            .property(Property::use_of(
                field_key!("db"),
                UseTarget::component("postgres.database"),
            ))
    }
    let registry = frozen(vec![
        action_factory(
            "run",
            ActionKind::Stateless,
            input().build().unwrap(),
            ValidSchema::empty(),
        ),
        action_factory(
            "start",
            ActionKind::Trigger,
            input().build().unwrap(),
            ValidSchema::empty(),
        ),
    ]);
    let faults = |workflow: WorkflowBuilder| {
        let workflow = workflow
            .id(WorkflowId::from_bytes([0x67; 16]))
            .build()
            .unwrap();
        let mut faults = compile_error(&registry, &workflow)
            .diagnostics()
            .iter()
            .map(|diagnostic| {
                let rule = diagnostic.rule().expect("a form fault names its rule");
                [diagnostic.path(), rule.code(), rule.message()].map(ToOwned::to_owned)
            })
            .collect::<Vec<_>>();
        faults.sort();
        faults
    };
    let run_node = |data, sources| {
        NodeDefinition::new(node_key!("run"), "Run", "demo", "run")
            .unwrap()
            .with_parameters(NodeParameters::new(data, sources).unwrap())
    };
    let in_node = |data: Value, sources: Vec<ValueSource>| {
        let Value::Object(data) = data else {
            unreachable!("the data of a case is an object")
        };
        faults(WorkflowBuilder::new("Form faults").add_node(run_node(data, sources)))
    };
    let empty_expression = ValueSource::Expression {
        path: ValuePath::single("text"),
        text: "  ".to_owned(),
    };
    let expression = ValueSource::Expression {
        path: ValuePath::single("text"),
        text: "$input".to_owned(),
    };
    let database = ValueSource::Use {
        path: ValuePath::single("db"),
        id: "main".to_owned(),
        of: "postgres.database".to_owned(),
    };
    assert_eq!(
        in_node(json!({"txt": "hi", "token": "abc"}), vec![]),
        [
            [
                "/nodes/run/parameters/text",
                "required",
                "field is required"
            ],
            [
                "/nodes/run/parameters/token",
                "secret.plain_text",
                "a workflow does not store a secret; take it from a credential",
            ],
            [
                "/nodes/run/parameters/txt",
                "field.not_found",
                "the action has no such field",
            ],
        ]
    );
    assert_eq!(
        in_node(
            json!({"text": "hi", "retries": 4, "to": [{"address": "abc"}, {"address": "a"}]}),
            vec![],
        ),
        [
            [
                "/nodes/run/parameters/retries",
                "max",
                "Value must be at most 3"
            ],
            [
                "/nodes/run/parameters/to/1/address",
                "min_length",
                "Must be at least 3 characters",
            ],
        ]
    );
    assert_eq!(
        in_node(json!({"text": null}), vec![empty_expression]),
        [[
            "/nodes/run/parameters/text",
            "expression.parse",
            "the expression is empty"
        ]]
    );
    assert_eq!(
        in_node(json!({"text": null}), vec![expression])[0][..2],
        ["/nodes/run/parameters/text", "expression.forbidden"]
    );
    assert_eq!(
        in_node(json!({"text": "hi", "db": null}), vec![database]),
        [[
            "/nodes/run/parameters/db",
            "use.unsupported",
            "a component cannot be chosen in the parameters; bind it to a slot of the node",
        ]]
    );
    assert_eq!(
        in_node(json!({"text": "hi", "db": "main"}), vec![])[0][..2],
        ["/nodes/run/parameters/db", "use.value_given"]
    );

    let trigger = WorkflowBuilder::new("Trigger faults")
        .add_node(run_node(
            serde_json::Map::from_iter([("text".to_owned(), json!("hi"))]),
            vec![],
        ))
        .add_trigger(
            node_key!("hook"),
            "demo".parse().unwrap(),
            "start".parse().unwrap(),
            json!({"text": "hi", "to": [{"address": "a"}]}),
        );
    assert_eq!(
        faults(trigger),
        [[
            "/trigger_bindings/hook/config/to/0/address",
            "min_length",
            "Must be at least 3 characters",
        ]]
    );
}

/// A pin is a promise about the interface, and the versions of one line keep it.
#[test]
fn a_node_and_a_trigger_run_on_any_version_of_the_line_they_ask_for() {
    let registry = frozen(vec![
        action_factory(
            "run",
            ActionKind::Stateless,
            ValidSchema::empty(),
            ValidSchema::empty(),
        ),
        action_factory(
            "start",
            ActionKind::Trigger,
            ValidSchema::empty(),
            ValidSchema::empty(),
        ),
    ]);
    let asking_for = |version: Option<Version>| {
        let mut workflow = WorkflowBuilder::new("Pinned")
            .id(WorkflowId::from_bytes([0x68; 16]))
            .add_node(NodeDefinition::new(node_key!("run"), "Run", "demo", "run").unwrap())
            .add_trigger(
                node_key!("hook"),
                "demo".parse().unwrap(),
                "start".parse().unwrap(),
                json!({}),
            )
            .build()
            .unwrap();
        workflow.nodes[0].interface_version = version.clone();
        workflow.trigger_bindings[0].interface_version = version;
        workflow
    };
    let version_id = WorkflowVersionId::from_bytes([0x69; 16]);
    let unpinned = registry
        .compile_graph_v1(version_id, &asking_for(None))
        .unwrap();
    for version in ["1.0.0", "1.7.3", "1.0.0-beta.1"] {
        let workflow = asking_for(Some(version.parse().unwrap()));
        let plan = registry.compile_graph_v1(version_id, &workflow).unwrap();
        assert_eq!(
            plan.id(),
            unpinned.id(),
            "the plan has the version of the build, whatever the author asked for"
        );
    }
    for (version, line) in [("2.0.0", "2.x"), ("0.1.0", "0.1.x")] {
        let workflow = asking_for(Some(version.parse().unwrap()));
        let error = compile_error(&registry, &workflow);
        let places = error
            .diagnostics()
            .iter()
            .map(|it| [it.code(), it.path(), it.expected(), it.actual()]);
        assert_eq!(
            places.collect::<Vec<_>>(),
            [
                "/nodes/run/interface_version",
                "/trigger_bindings/hook/interface_version"
            ]
            .map(|place| [
                "PLUGIN_PLAN_GRAPH_V1:ACTION_VERSION_MISMATCH",
                place,
                line,
                "1.0.0"
            ])
        );
    }
}

#[test]
fn trigger_secret_configuration_is_rejected_at_exact_path() {
    let trigger_schema = Schema::builder()
        .property(SecretField::new(field_key!("token")))
        .build()
        .expect("fixture schema is valid");
    let registry = frozen(vec![
        action_factory(
            "run",
            ActionKind::Stateless,
            ValidSchema::empty(),
            ValidSchema::empty(),
        ),
        action_factory(
            "start",
            ActionKind::Trigger,
            trigger_schema,
            ValidSchema::empty(),
        ),
    ]);
    let node =
        NodeDefinition::new(node_key!("run"), "Run", "demo", "run").expect("fixture node is valid");
    let workflow = WorkflowBuilder::new("Compiler trigger contract")
        .id(WorkflowId::from_bytes([0x65; 16]))
        .add_node(node)
        .add_trigger(
            node_key!("hook"),
            PluginKey::new("demo").expect("fixture plugin key is valid"),
            ActionKey::new("start").expect("fixture action key is valid"),
            json!({"token": SECRET_PAYLOAD}),
        )
        .build()
        .expect("fixture workflow is structurally valid");
    let error = compile_error(&registry, &workflow);
    assert!(error.diagnostics().iter().any(|diagnostic| {
        diagnostic.code() == "PLUGIN_PLAN_GRAPH_V1:INVALID_TRIGGER_CONFIGURATION"
            && diagnostic.path() == "/trigger_bindings/hook/config/token"
            && diagnostic.rule().unwrap().code() == "secret.plain_text"
    }));
    assert!(!format!("{error:?}").contains(SECRET_PAYLOAD));
}

/// The settings of a draft may be unfinished in every other way.
#[test]
fn a_draft_cannot_hold_a_secret_as_plain_text() {
    let settings = || {
        let token = || SecretField::new(field_key!("token"));
        let row = ObjectField::new(field_key!("row")).property(token());
        Schema::builder()
            .property(Property::string(field_key!("text")).required())
            .property(token().read_alias(field_key!("key")).unwrap())
            .property(Property::list(field_key!("rows")).item(row))
            .build()
            .unwrap()
    };
    let empty = ValidSchema::empty;
    let registry = frozen(vec![
        action_factory("secret", ActionKind::Stateless, settings(), empty()),
        action_factory("start", ActionKind::Trigger, settings(), empty()),
    ]);
    let refused = |document: Value| {
        let Err(error) = registry.refuse_plain_secrets(&document) else {
            return Vec::new();
        };
        assert!(!format!("{error:?} {error}").contains(SECRET_PAYLOAD));
        for diagnostic in error.diagnostics() {
            assert_eq!(diagnostic.rule().unwrap().code(), "secret.plain_text");
        }
        let places = error.diagnostics().iter();
        places.map(|it| it.path().to_owned()).collect::<Vec<_>>()
    };
    let node = |parameters: Value| {
        json!({"nodes": [{
            "id": "login", "plugin_key": "demo", "action_key": "secret", "parameters": parameters
        }]})
    };

    assert_eq!(
        refused(node(json!({"data": {
            "text": 5,
            "unknown": SECRET_PAYLOAD,
            "token": SECRET_PAYLOAD,
            "rows": [{}, {"token": SECRET_PAYLOAD}, {"token": ""}],
        }}))),
        [
            "/nodes/login/parameters/rows/1/token",
            "/nodes/login/parameters/token"
        ]
    );
    let mut disabled = node(json!({"data": {"key": SECRET_PAYLOAD}}));
    disabled["nodes"][0]["enabled"] = json!(false);
    disabled["nodes"][0].as_object_mut().unwrap().remove("id");
    assert_eq!(refused(disabled), ["/nodes/0/parameters/key"]);
    assert_eq!(
        refused(json!({"trigger_bindings": [{
            "id": "hook",
            "plugin_key": "demo",
            "action_key": "demo.start",
            "config": {"token": SECRET_PAYLOAD},
        }]})),
        ["/trigger_bindings/hook/config/token"]
    );

    let nothing: [&str; 0] = [];
    let expression = json!([{"kind": "expression", "path": "/token", "text": "$input.token"}]);
    let mut other_action = node(json!({"data": {"token": SECRET_PAYLOAD}}));
    other_action["nodes"][0]["action_key"] = json!("removed");
    for draft in [
        node(json!({})),
        node(json!({"data": {"token": null, "rows": null}})),
        node(json!({"data": {"token": ""}})),
        node(json!({"data": {"token": null}, "sources": expression})),
        other_action,
        json!({"nodes": [5, {}], "trigger_bindings": {}}),
        json!([]),
    ] {
        assert_eq!(refused(draft.clone()), nothing, "{draft}");
    }
}

#[test]
fn scalar_trigger_configuration_is_recorded_without_null_object_coercion() {
    for (schema, configuration) in [
        (nebula_schema::schema_of::<()>().unwrap(), Value::Null),
        (nebula_schema::schema_of::<u8>().unwrap(), json!(42)),
        (ValidSchema::empty(), json!({})),
        (ValidSchema::any(), json!(["{{ literal }}", null])),
    ] {
        let registry = frozen(vec![
            action_factory(
                "run",
                ActionKind::Stateless,
                ValidSchema::empty(),
                ValidSchema::empty(),
            ),
            action_factory("start", ActionKind::Trigger, schema, ValidSchema::empty()),
        ]);
        let workflow = WorkflowBuilder::new("Root trigger contract")
            .add_node(NodeDefinition::new(node_key!("run"), "Run", "demo", "run").unwrap())
            .add_trigger(
                node_key!("hook"),
                PluginKey::new("demo").unwrap(),
                ActionKey::new("start").unwrap(),
                configuration.clone(),
            )
            .build()
            .unwrap();
        let plan = registry
            .compile_graph_v1(WorkflowVersionId::new(), &workflow)
            .unwrap();
        let record = RecordedExecutablePlanRevisionV1::from(&plan);
        assert_eq!(record.content.triggers[0].configuration, configuration);
        let encoded = serde_json::to_vec(&record).unwrap();
        let decoded = serde_json::from_slice(&encoded).unwrap();
        let loaded = ExecutablePlanRevision::try_from_recorded_v1(decoded).unwrap();
        loaded.validate_against(&registry).unwrap();
        assert_eq!(loaded.id(), plan.id());
    }
}

#[test]
fn scalar_flow_edges_use_root_assignability_and_retain_empty_parameter_maps() {
    let scalar = nebula_schema::schema_of::<u8>().unwrap();
    let registry = frozen(vec![
        action_factory(
            "source",
            ActionKind::Stateless,
            ValidSchema::empty(),
            scalar.clone(),
        ),
        action_factory("target", ActionKind::Stateless, scalar.clone(), scalar),
    ]);
    let workflow = WorkflowBuilder::new("Scalar flow")
        .add_node(NodeDefinition::new(node_key!("source"), "Source", "demo", "source").unwrap())
        .add_node(NodeDefinition::new(node_key!("target"), "Target", "demo", "target").unwrap())
        .connect(node_key!("source"), node_key!("target"))
        .build()
        .unwrap();
    let plan = registry
        .compile_graph_v1(WorkflowVersionId::new(), &workflow)
        .unwrap();
    plan.validate_against(&registry).unwrap();
    assert_eq!(plan.execution_graph().unwrap().connections().len(), 1);
    assert!(
        plan.execution_graph()
            .unwrap()
            .nodes()
            .iter()
            .all(|node| node.parameters.is_empty())
    );
}

/// `source` hands its output to `target` over the default flow edge.
fn flow_edge(
    output: ValidSchema,
    input: ValidSchema,
    parameters: impl FnOnce(NodeDefinition) -> NodeDefinition,
) -> (FrozenPluginRegistry, WorkflowDefinition) {
    let registry = frozen(vec![
        action_factory(
            "source",
            ActionKind::Stateless,
            ValidSchema::empty(),
            output,
        ),
        action_factory("target", ActionKind::Stateless, input, ValidSchema::empty()),
    ]);
    let target =
        parameters(NodeDefinition::new(node_key!("target"), "Target", "demo", "target").unwrap());
    let workflow = WorkflowBuilder::new("Flow edge")
        .add_node(NodeDefinition::new(node_key!("source"), "Source", "demo", "source").unwrap())
        .add_node(target)
        .connect(node_key!("source"), node_key!("target"))
        .build()
        .unwrap();
    (registry, workflow)
}

#[test]
fn a_node_with_parameters_follows_a_node_with_any_output() {
    let input = Schema::builder()
        .property(Property::string(field_key!("value")).required())
        .build()
        .unwrap();
    let mistyped = Schema::builder()
        .property(Property::boolean(field_key!("value")))
        .build()
        .unwrap();
    for output in [
        ValidSchema::any(),
        ValidSchema::empty(),
        mistyped,
        nebula_schema::schema_of::<u8>().unwrap(),
    ] {
        for parameters in [
            |node: NodeDefinition| node.with_parameter("value", "fixture"),
            |node: NodeDefinition| node.with_expression("value", "$input"),
            |node: NodeDefinition| node.with_template("value", "got {{ $input }}"),
        ] {
            let (registry, workflow) = flow_edge(output.clone(), input.clone(), parameters);
            let plan = registry
                .compile_graph_v1(WorkflowVersionId::new(), &workflow)
                .unwrap_or_else(|error| panic!("{:?}: {:?}", workflow.nodes, error.diagnostics()));
            let encoded = serde_json::to_vec(plan.recorded()).unwrap();
            let loaded = ExecutablePlanRevision::try_from_recorded_v1(
                serde_json::from_slice(&encoded).unwrap(),
            )
            .expect("the recorded plan takes the same edge as the compiler");
            loaded.validate_against(&registry).unwrap();
            assert_eq!(loaded.id(), plan.id());
        }
    }
}

#[test]
fn a_node_without_parameters_must_fit_the_output_it_follows() {
    let input = Schema::builder()
        .property(Property::string(field_key!("value")))
        .build()
        .unwrap();
    let mistyped = Schema::builder()
        .property(Property::boolean(field_key!("value")))
        .build()
        .unwrap();
    let (registry, workflow) = flow_edge(input.clone(), input.clone(), |node| node);
    registry
        .compile_graph_v1(WorkflowVersionId::new(), &workflow)
        .expect("the output fits as the whole input");

    for output in [ValidSchema::any(), mistyped] {
        let (registry, workflow) = flow_edge(output, input.clone(), |node| node);
        let error = compile_error(&registry, &workflow);
        let [diagnostic] = error.diagnostics() else {
            panic!("one refused edge: {:?}", error.diagnostics());
        };
        assert_eq!(
            diagnostic.code(),
            "PLUGIN_PLAN_GRAPH_V1:SCHEMA_INCOMPATIBLE"
        );
        assert_eq!(
            diagnostic.path(),
            "/connections/source/out/target/<default>"
        );
        assert!(
            diagnostic
                .remediation()
                .contains("set parameters on the target node when its input has fields"),
            "{}",
            diagnostic.remediation()
        );
    }
}

#[test]
fn reference_alias_is_normalized_and_bad_contract_has_exact_path() {
    let value_schema = Schema::builder()
        .property(Property::string(field_key!("value")))
        .build()
        .expect("fixture schema is valid");
    let registry = frozen(vec![
        action_factory(
            "source",
            ActionKind::Stateless,
            ValidSchema::empty(),
            value_schema.clone(),
        ),
        action_factory(
            "target",
            ActionKind::Stateless,
            value_schema,
            ValidSchema::empty(),
        ),
    ]);
    let source = NodeDefinition::new(node_key!("source"), "Source", "demo", "source")
        .expect("fixture source node is valid");
    let target = NodeDefinition::new(node_key!("target"), "Target", "demo", "target")
        .expect("fixture target node is valid")
        .with_reference(
            "value",
            node_key!("source"),
            ValuePath::from_pointer("/value").unwrap(),
        );
    let workflow = WorkflowBuilder::new("Compiler reference contract")
        .id(WorkflowId::from_bytes([0x66; 16]))
        .add_node(source.clone())
        .add_node(target)
        .connect(node_key!("source"), node_key!("target"))
        .build()
        .expect("fixture workflow is structurally valid");
    let plan = registry
        .compile_graph_v1(WorkflowVersionId::from_bytes([0x67; 16]), &workflow)
        .expect("the ratified reference alias compiles");
    let recorded = RecordedExecutablePlanRevisionV1::from(&plan);
    let target = recorded
        .content
        .nodes
        .iter()
        .find(|node| node.id == "target")
        .expect("target node is recorded");
    assert_eq!(
        serde_json::to_value(&target.parameters).unwrap()["sources"][0]["output"],
        "/value"
    );

    let bad_target = NodeDefinition::new(node_key!("target"), "Target", "demo", "target")
        .expect("fixture target node is valid")
        .with_reference(
            "value",
            node_key!("source"),
            ValuePath::from_pointer("/missing").unwrap(),
        );
    let bad_workflow = WorkflowBuilder::new("Compiler bad reference contract")
        .id(WorkflowId::from_bytes([0x68; 16]))
        .add_node(source)
        .add_node(bad_target)
        .connect(node_key!("source"), node_key!("target"))
        .build()
        .expect("fixture workflow is structurally valid");
    let error = compile_error(&registry, &bad_workflow);
    assert!(error.diagnostics().iter().any(|diagnostic| {
        diagnostic.code() == "PLUGIN_PLAN_GRAPH_V1:INVALID_REFERENCE_CONTRACT"
            && diagnostic.path() == "/nodes/target/parameters/value"
    }));
}
