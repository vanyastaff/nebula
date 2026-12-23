//! Authored intent survives schema preparation, runtime dispatch, and repeated iterations.

use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicUsize, Ordering},
};

use nebula_action::{
    Action, ActionContext, ActionError, ActionResult, FromWorkflowNode, StatefulAction,
};
use nebula_core::{Dependencies, node_key};
use nebula_engine::{ActionRegistry, ExecutionResult};
use nebula_execution::context::ExecutionBudget;
use nebula_schema::{
    HasSchema, Property, Rule, Schema, Transformer, ValidSchema, ValidationReport, field_key,
};
use nebula_workflow::NodeDefinition;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::{make_engine, make_workflow, root_input::registry};

#[derive(Serialize, Deserialize, nebula_schema::Schema)]
struct RequiredInput {
    #[property(input(expressions = required))]
    value: i64,
}

#[derive(Serialize, Deserialize, nebula_schema::Schema)]
struct TextInput {
    value: String,
}

#[derive(Serialize, Deserialize)]
struct ForbiddenInput {
    value: i64,
}

impl HasSchema for ForbiddenInput {
    fn schema() -> Result<ValidSchema, ValidationReport> {
        Schema::builder()
            .property(
                Property::number(field_key!("value"))
                    .integer()
                    .no_expression(),
            )
            .build()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct OpaqueInput(Value);

impl HasSchema for OpaqueInput {
    fn schema() -> Result<ValidSchema, ValidationReport> {
        Schema::builder()
            .property(Property::object(field_key!("payload")))
            .build()
    }
}

#[derive(Serialize, Deserialize)]
struct TransformedInput {
    label: String,
    literal: String,
}

static ITERATION_INPUT_DECODES: AtomicUsize = AtomicUsize::new(0);

struct IterationInput {
    label: String,
    literal: String,
}

impl<'de> Deserialize<'de> for IterationInput {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        ITERATION_INPUT_DECODES.fetch_add(1, Ordering::SeqCst);
        let input = TransformedInput::deserialize(deserializer)?;
        Ok(Self {
            label: input.label,
            literal: input.literal,
        })
    }
}

impl HasSchema for IterationInput {
    fn schema() -> Result<ValidSchema, ValidationReport> {
        TransformedInput::schema()
    }
}

impl HasSchema for TransformedInput {
    fn schema() -> Result<ValidSchema, ValidationReport> {
        Schema::builder()
            .property(
                Property::string(field_key!("label"))
                    .required()
                    .read_alias("legacy_label")?
                    .with_transformer(Transformer::regex("^.(.*)$", 1)?)
                    .with_rule(
                        Rule::one_of([json!("ready")]).expect("bounded fixture rule must admit"),
                    ),
            )
            .property(
                Property::string(field_key!("literal"))
                    .required()
                    .with_transformer(Transformer::regex("^.(.*)$", 1)?),
            )
            .build()
    }
}

async fn execute_parameters<T>(
    wire: Value,
    parameters: impl FnOnce(NodeDefinition) -> NodeDefinition,
) -> (ExecutionResult, usize)
where
    T: HasSchema + DeserializeOwned + Serialize + Send + Sync + 'static,
{
    let (registry, calls) = registry::<T>();
    let (engine, _) = make_engine(registry);
    let node = parameters(
        NodeDefinition::new(node_key!("proof"), "Proof", "test", "test.root_echo").unwrap(),
    );
    let result = engine
        .execute_workflow(
            &nebula_engine::store_seam::single_tenant_scope(),
            &make_workflow(vec![node], vec![]),
            wire,
            ExecutionBudget::default(),
        )
        .await
        .unwrap();
    (result, calls.load(Ordering::SeqCst))
}

fn assert_rejected_before_execute(result: &ExecutionResult, calls: usize) {
    assert!(!result.is_success(), "{result:?}");
    let error = &result.node_errors[&node_key!("proof")];
    assert!(
        error.starts_with(
            "ENGINE:PARAM_RESOLUTION: parameter resolution failed for node proof, param '"
        ),
        "{error}"
    );
    assert!(error.ends_with("input schema validation failed"), "{error}");
    assert_eq!(result.node_output(&node_key!("proof")), None);
    assert_eq!(calls, 0);
}

#[tokio::test]
async fn required_expression_rejects_raw_and_named_literals() {
    for named in [false, true] {
        let (result, calls) = execute_parameters::<RequiredInput>(json!({"value": 7}), |node| {
            if named {
                node.with_parameter("value", 7)
            } else {
                node
            }
        })
        .await;
        assert_rejected_before_execute(&result, calls);
    }
}

#[tokio::test]
async fn forbidden_expression_is_not_authorized_by_a_resolved_number() {
    let (result, calls) = execute_parameters::<ForbiddenInput>(json!({"value": 7}), |node| {
        node.with_expression("value", "$input.value")
    })
    .await;
    assert_rejected_before_execute(&result, calls);
}

#[tokio::test]
async fn an_expression_needs_a_declared_place_unless_the_input_is_untyped() {
    let undeclared = |node: NodeDefinition| node.with_expression("undeclared", "7");
    let (result, calls) = execute_parameters::<Value>(Value::Null, undeclared).await;
    assert!(result.is_success(), "{result:?}");
    assert_eq!(
        result.node_output(&node_key!("proof")),
        Some(&json!({"undeclared": 7}))
    );
    assert_eq!(calls, 1);
    let (result, calls) = execute_parameters::<OpaqueInput>(Value::Null, undeclared).await;
    assert_rejected_before_execute(&result, calls);
}

#[tokio::test]
async fn template_lone_expression_stays_string_and_output_is_never_reparsed() {
    type Parameters = fn(NodeDefinition) -> NodeDefinition;
    let cases: [(Parameters, Value, Value); 3] = [
        (
            |node| node.with_template("value", "{{ 7 }}"),
            Value::Null,
            json!("7"),
        ),
        (
            |node| node.with_expression("value", "$input"),
            json!("{{ 7 }}"),
            json!("{{ 7 }}"),
        ),
        (
            |node| node.with_parameter("value", "{{ 7 }}"),
            Value::Null,
            json!("{{ 7 }}"),
        ),
    ];
    for (parameters, wire, expected) in cases {
        let (result, calls) = execute_parameters::<TextInput>(wire, parameters).await;
        assert!(result.is_success(), "{result:?}");
        assert_eq!(
            result.node_output(&node_key!("proof")),
            Some(&json!({"value": expected}))
        );
        assert_eq!(calls, 1);
    }
}

#[tokio::test]
async fn expression_and_literal_transforms_are_consumed_once() {
    let (result, calls) =
        execute_parameters::<TransformedInput>(json!({"label": "xready"}), |node| {
            node.with_expression("legacy_label", "$input.label")
                .with_parameter("literal", "xdata")
        })
        .await;
    assert!(result.is_success(), "{result:?}");
    assert_eq!(
        result.node_output(&node_key!("proof")),
        Some(&json!({"label": "ready", "literal": "data"}))
    );
    assert_eq!(calls, 1);
}

struct IterationProbe;

impl Action for IterationProbe {
    const KEY: &'static str = "test.iteration_probe";
    type Input = IterationInput;
    type Output = Value;

    fn metadata() -> nebula_action::ActionMetadata {
        nebula_action::ActionMetadata::new(
            nebula_action::metadata_name!("Iteration probe"),
            "Observe the same prepared input each iteration",
        )
        .with_effect_contract(nebula_action::effect::ActionEffectContract::ReadOnly)
    }

    fn dependencies() -> &'static Dependencies {
        static DEPENDENCIES: OnceLock<Dependencies> = OnceLock::new();
        DEPENDENCIES.get_or_init(Dependencies::new)
    }
}

impl FromWorkflowNode for IterationProbe {
    type Error = ActionError;

    async fn from_workflow_node<'a>(
        _: &'a NodeDefinition,
        _: &'a dyn ActionContext,
    ) -> Result<Self, ActionError> {
        Ok(Self)
    }
}

impl StatefulAction for IterationProbe {
    type State = Vec<(String, String)>;

    fn init_state(&self) -> Self::State {
        Vec::new()
    }

    async fn execute(
        &self,
        input: &IterationInput,
        state: &mut Self::State,
        _: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<Value>, ActionError> {
        state.push((input.label.clone(), input.literal.clone()));
        let output = serde_json::to_value(state.as_slice()).unwrap();
        Ok(if state.len() == 3 {
            ActionResult::success(output)
        } else {
            ActionResult::continue_with(output, None)
        })
    }
}

#[tokio::test]
async fn stateful_iterations_reuse_the_resolved_proof() {
    ITERATION_INPUT_DECODES.store(0, Ordering::SeqCst);
    let registry = Arc::new(ActionRegistry::new());
    registry
        .register_stateful_factory::<IterationProbe>()
        .unwrap();
    let (engine, _) = make_engine(registry);
    let node = NodeDefinition::new(
        node_key!("iterations"),
        "Iterations",
        "test",
        "test.iteration_probe",
    )
    .unwrap()
    .with_expression("legacy_label", "$input.label")
    .with_parameter("literal", "xdata");
    let result = engine
        .execute_workflow(
            &nebula_engine::store_seam::single_tenant_scope(),
            &make_workflow(vec![node], vec![]),
            json!({"label": "xready"}),
            ExecutionBudget::default(),
        )
        .await
        .unwrap();
    assert!(result.is_success(), "{result:?}");
    assert_eq!(
        result.node_output(&node_key!("iterations")),
        Some(&json!([
            ["ready", "data"],
            ["ready", "data"],
            ["ready", "data"]
        ]))
    );
    assert_eq!(ITERATION_INPUT_DECODES.load(Ordering::SeqCst), 1);
}

#[derive(Serialize, Deserialize)]
struct RuledInput {
    data: Option<Value>,
    limit: Option<i64>,
}

impl HasSchema for RuledInput {
    fn schema() -> Result<ValidSchema, ValidationReport> {
        let present = Rule::predicate(nebula_schema::Predicate::Set(
            nebula_schema::ValuePath::root().push("data"),
        ));
        Schema::builder()
            .property(Property::json(field_key!("data")))
            .property(Property::number(field_key!("limit")).integer())
            .root_rule(present.expect("bounded fixture rule must admit"))
            .build()
    }
}

/// Activation leaves a root rule that reads an expression to the engine.
#[tokio::test]
async fn a_root_rule_is_checked_on_what_the_expression_gave() {
    let parameters = |node: NodeDefinition| {
        node.with_expression("data", "$input.rows")
            .with_parameter("limit", 3)
    };
    let (result, calls) = execute_parameters::<RuledInput>(json!({"rows": [1]}), parameters).await;
    assert!(result.is_success(), "{result:?}");
    assert_eq!(calls, 1);

    for rows in [json!(null), json!([])] {
        let (result, calls) =
            execute_parameters::<RuledInput>(json!({"rows": rows}), parameters).await;
        assert!(!result.is_success(), "{result:?}");
        assert!(
            result.node_errors[&node_key!("proof")].starts_with("ENGINE:PARAM_RESOLUTION"),
            "{result:?}"
        );
        assert_eq!(
            calls, 0,
            "the action must not run on an input that breaks its rule"
        );
    }
}

#[derive(Serialize, Deserialize)]
struct TokenOrLoginInput {
    token: Option<Value>,
    login: Option<String>,
}

impl HasSchema for TokenOrLoginInput {
    fn schema() -> Result<ValidSchema, ValidationReport> {
        let given = |field| {
            Rule::predicate(nebula_schema::Predicate::Set(
                nebula_schema::ValuePath::root().push(field),
            ))
            .expect("bounded fixture rule must admit")
        };
        Schema::builder()
            .property(Property::secret(field_key!("token")))
            .property(Property::string(field_key!("login")))
            .root_rule(
                Rule::any([given("token"), given("login")])
                    .expect("bounded fixture rule must admit"),
            )
            .build()
    }
}

#[tokio::test]
async fn a_root_rule_knows_that_an_expression_gave_a_secret() {
    for (token, accepted) in [(json!("private"), true), (json!(""), false)] {
        let (result, calls) =
            execute_parameters::<TokenOrLoginInput>(json!({"token": token}), |node| {
                node.with_expression("token", "$input.token")
            })
            .await;
        assert_eq!(result.is_success(), accepted, "{result:?}");
        assert_eq!(calls, usize::from(accepted));
    }
}
