//! Real core factories must carry their input declarations into durable plans.

use std::sync::Arc;

use nebula_core::{ArtifactSetDigest, NodeKey, PortKey, WorkflowVersionId, node_key};
use nebula_plugin::{
    ExecutablePlanRevision, FrozenPluginRegistry, PluginRegistry, RecordedExecutablePlanRevisionV1,
    ResolvedPlugin,
};
use nebula_plugin_core::CorePlugin;
use nebula_schema::ValuePath;
use nebula_workflow::{Connection, NodeDefinition, WorkflowBuilder, WorkflowDefinition};
use serde_json::{Value, json};

fn core_registry() -> FrozenPluginRegistry {
    let mut registry = PluginRegistry::new();
    registry
        .register(Arc::new(
            ResolvedPlugin::from(CorePlugin::try_new().unwrap()).unwrap(),
        ))
        .unwrap();
    registry
        .freeze(
            ArtifactSetDigest::from_bytes([0x47; 32]),
            "1.0.0".parse().unwrap(),
        )
        .unwrap()
}

fn node(id: NodeKey, action: &str, parameters: &Value) -> NodeDefinition {
    let mut node = NodeDefinition::new(id, "Core input contract", "core", action).unwrap();
    for (key, value) in parameters.as_object().unwrap() {
        node = node.with_parameter(key, value.clone());
    }
    node
}

fn assert_recorded_input(action: &str, parameters: Value) {
    let node = node(node_key!("step"), action, &parameters);
    assert_plan_loads_again(
        &WorkflowBuilder::new("Core input contract")
            .add_node(node)
            .build()
            .unwrap(),
    );
}

fn assert_plan_loads_again(workflow: &WorkflowDefinition) {
    let registry = core_registry();
    let plan = registry
        .compile_graph_v1(WorkflowVersionId::new(), workflow)
        .unwrap();
    let encoded = serde_json::to_vec(&RecordedExecutablePlanRevisionV1::from(&plan)).unwrap();
    let restored =
        ExecutablePlanRevision::try_from_recorded_v1(serde_json::from_slice(&encoded).unwrap())
            .unwrap();
    assert_eq!(restored.id(), plan.id());
    restored.validate_against(&registry).unwrap();
}

#[test]
fn set_fields_literal_data_round_trips_through_the_recorded_plan() {
    assert_recorded_input(
        "set_fields",
        json!({"data": null, "assignments": [
            {"name": "literal", "value": {"$expr": "{{ literal }}", "": [1, null]}}
        ]}),
    );
}

#[test]
fn array_empty_data_and_operations_round_trip_through_the_recorded_plan() {
    assert_recorded_input("array", json!({"data": [], "operations": []}));
}

#[test]
fn data_takes_the_whole_output_of_another_node() {
    let source = node(
        node_key!("source"),
        "set_fields",
        &json!({"assignments": []}),
    );
    let target = node(
        node_key!("target"),
        "set_fields",
        &json!({"assignments": []}),
    )
    .with_reference("data", source.id.clone(), ValuePath::root());
    let workflow = WorkflowBuilder::new("Whole output")
        .connect(source.id.clone(), target.id.clone())
        .add_node(source)
        .add_node(target)
        .build()
        .unwrap();
    assert_plan_loads_again(&workflow);
}

/// What activation says about `source` followed by `set_fields` over `port`.
fn refusals(source: NodeDefinition, port: &str) -> Vec<(String, String)> {
    let assignments = json!({"assignments": []});
    let edge = Connection::new(source.id.clone(), node_key!("target"))
        .with_from_port(PortKey::new(port).unwrap());
    let workflow = WorkflowBuilder::new("Two steps")
        .add_node(source)
        .add_node(node(node_key!("target"), "set_fields", &assignments))
        .add_connection(edge)
        .build()
        .unwrap();
    match core_registry().compile_graph_v1(WorkflowVersionId::new(), &workflow) {
        Ok(_) => Vec::new(),
        Err(error) => error
            .diagnostics()
            .iter()
            .map(|diagnostic| (diagnostic.path().to_owned(), diagnostic.actual().to_owned()))
            .collect(),
    }
}

#[test]
fn an_edge_leaves_the_ports_that_a_branching_action_has() {
    let condition = json!({"field": "kind", "op": "eq", "value": "book"});
    let check = json!({"condition": condition});
    let cases = json!({"cases": [{"condition": condition, "port": "books"}]});
    let error_case = json!({"cases": [{"condition": condition, "port": "error"}]});
    for (action, parameters, port, refused) in [
        ("if", &check, "true", None),
        ("if", &check, "false", None),
        ("if", &check, "error", None),
        ("if", &check, "out", Some("<missing>")),
        ("if", &check, "maybe", Some("<missing>")),
        ("switch", &cases, "books", None),
        ("switch", &cases, "default", None),
        ("switch", &cases, "error", None),
        ("switch", &cases, "films", Some("<missing>")),
        ("switch", &cases, "case", Some("<missing>")),
        // The edge would fire for the case and for a failure of the node.
        ("switch", &error_case, "error", Some("<duplicate>")),
        ("switch", &error_case, "default", None),
    ] {
        let expected = Vec::from_iter(refused.map(|actual| {
            (
                format!("/connections/source/{port}/target/<default>/from_port"),
                actual.to_owned(),
            )
        }));
        assert_eq!(
            refusals(node(node_key!("source"), action, parameters), port),
            expected,
            "{action} {parameters} from {port}"
        );
    }
}

/// `data` of `core.map` is known only when it runs; that `operations` is
/// missing is known now.
#[test]
fn an_expression_does_not_hide_a_missing_list() {
    let source = || node(node_key!("source"), "map", &json!({})).with_expression("data", "$input");
    assert_eq!(refusals(source(), "out").len(), 1);
    let complete = source().with_parameter("operations", json!([]));
    assert_eq!(refusals(complete, "out"), []);
}

/// A condition declares no fields, so a number in it may be computed. The port of
/// a case may be too, and then nobody can connect to it.
#[test]
fn a_literal_condition_takes_a_computed_value() {
    let switch = |computed: &str| {
        let parameters = json!({
            "data": {"cases": [
                {"condition": {"field": "total", "op": "gte", "value": null}, "port": null},
                {"condition": {"field": "kind", "op": "eq", "value": "book"}, "port": "books"},
            ]},
            "sources": [
                {"kind": "expression", "path": "/cases/0/condition/value", "text": "$input.limit"},
                {"kind": "expression", "path": "/cases/0/port", "text": computed},
            ],
        });
        node(node_key!("source"), "switch", &json!({}))
            .with_parameters(serde_json::from_value(parameters).unwrap())
    };
    assert_eq!(refusals(switch("$input.port"), "books"), []);
    assert_eq!(refusals(switch("$input.port"), "default"), []);
    assert_eq!(refusals(switch("'large'"), "large").len(), 1);
}

fn question(ports: &[&str]) -> Value {
    let choices: Vec<_> = ports
        .iter()
        .map(|port| json!({"port": port, "label": "Label"}))
        .collect();
    json!({
        "question": "Go on?",
        "choices": choices,
        "open_for": {"amount": 1, "unit": "days"},
    })
}

#[test]
fn a_question_has_a_port_for_each_choice_and_for_no_answer() {
    let ask = |port| {
        let parameters = question(&["approved", "declined"]);
        refusals(node(node_key!("source"), "ask", &parameters), port)
    };
    for port in ["approved", "declined", "no_answer", "error"] {
        assert_eq!(ask(port), [], "{port}");
    }
    for port in ["out", "choice", "default"] {
        assert_eq!(ask(port).len(), 1, "{port}");
    }
}

/// Nobody could tell the two answers apart, so the workflow is not activated.
#[test]
fn two_choices_with_one_port_are_refused() {
    let parameters = question(&["yes", "no", "yes"]);
    assert_eq!(
        refusals(node(node_key!("source"), "ask", &parameters), "no"),
        [(
            "/nodes/source/parameters/choices/2/port".to_owned(),
            "<unsupported-variant>".to_owned()
        )]
    );
}

#[test]
fn two_fields_with_one_name_are_refused() {
    let with = |names: &[&str]| {
        let fields: Vec<_> = names
            .iter()
            .map(|name| json!({"name": name, "label": "Label", "type": "text"}))
            .collect();
        let mut parameters = question(&["yes"]);
        parameters["fields"] = json!(fields);
        refusals(node(node_key!("source"), "ask", &parameters), "yes")
    };
    assert_eq!(with(&["sum", "day"]), []);
    let refused = with(&["sum", "day", "sum"]);
    assert_eq!(refused[0].0, "/nodes/source/parameters/fields/2/name");
}

/// The scheduler learns from the plan alone that the ports of a question are
/// conditions.
#[test]
fn a_plan_says_which_node_is_a_gate() {
    let registry = core_registry();
    let workflow = |action: &str, parameters: &Value| {
        WorkflowBuilder::new("Core input contract")
            .add_node(node(node_key!("step"), action, parameters))
            .build()
            .unwrap()
    };
    for (workflow, is_gate) in [
        (workflow("ask", &question(&["yes"])), true),
        (workflow("switch", &json!({"cases": []})), false),
    ] {
        assert_plan_loads_again(&workflow);
        let plan = registry
            .compile_graph_v1(WorkflowVersionId::new(), &workflow)
            .unwrap();
        let graph = plan.execution_graph().unwrap().dependency_graph().unwrap();
        assert_eq!(graph.is_gate(&node_key!("step")), is_gate);
        let recorded = serde_json::to_string(&RecordedExecutablePlanRevisionV1::from(&plan));
        assert_eq!(recorded.unwrap().contains(r#""gate":"#), is_gate);
    }
}
