use nebula_core::node_key;
use nebula_schema::ValueTree;
use serde_json::json;

use super::*;

fn place(pointer: &str) -> ValuePath {
    ValuePath::from_pointer(pointer).unwrap()
}

fn expression(path: &str, text: &str) -> ValueSource {
    ValueSource::Expression {
        path: place(path),
        text: text.to_owned(),
    }
}

/// Read like a stored document: from text, and from a tree in memory.
fn read(wire: &Value) -> Result<NodeParameters, String> {
    let tree = serde_json::from_value(wire.clone()).map_err(|error| error.to_string());
    let text = serde_json::from_str(&wire.to_string());
    assert_eq!(tree.as_ref().ok(), text.as_ref().ok());
    tree
}

#[test]
fn the_wire_is_plain_data_and_a_list_of_sources() {
    let wire = json!({
        "data": {
            "body": {"{{ 1 }}": "{{ not code }}", "ids": [1, null]},
            "order": null,
            "subject": null
        },
        "sources": [
            {"kind": "expression", "path": "/body/ids/1", "text": "$input.id"},
            {"kind": "reference", "path": "/order", "node": "load", "output": "/body/id"},
            {"kind": "template", "path": "/subject", "text": "Order {{ $input.id }}"}
        ]
    });
    let parameters = read(&wire).unwrap();
    assert_eq!(serde_json::to_value(&parameters).unwrap(), wire);

    let mut built = NodeParameters::new(
        wire["data"].as_object().unwrap().clone(),
        vec![expression("/body/ids/1", "$input.id")],
    )
    .unwrap();
    built.set_template("subject", "Order {{ $input.id }}");
    built.set_reference("order", node_key!("load"), place("/body/id"));
    assert_eq!(built, parameters, "the order of adding does not matter");

    assert_eq!(read(&json!({})).unwrap(), NodeParameters::default());
    assert_eq!(
        serde_json::to_value(NodeParameters::default()).unwrap(),
        json!({"data": {}})
    );
}

#[test]
fn a_source_needs_an_empty_place_of_its_own() {
    let data = json!({"a": null, "b": 5, "list": [null]});
    let refused = |sources: &[&str]| {
        let sources = sources.iter().map(|path| expression(path, "1")).collect();
        NodeParameters::new(data.as_object().unwrap().clone(), sources).unwrap_err()
    };
    assert_eq!(refused(&[""]), ParametersError::Root);
    assert_eq!(refused(&["/b"]), ParametersError::Occupied(place("/b")));
    assert_eq!(
        refused(&["/list/0", "/a", "/list/0"]),
        ParametersError::Duplicate(place("/list/0"))
    );
    for missing in ["/c", "/a/inside", "/list/1", "/list/00", "/list/-", "/"] {
        assert_eq!(
            refused(&["/a", missing]),
            ParametersError::NoPlace(place(missing)),
            "{missing}"
        );
    }
}

#[test]
fn a_record_that_says_something_unknown_is_refused() {
    let source = |fields: Value| json!({"data": {"a": null}, "sources": [fields]});
    for (wire, told) in [
        (json!({"data": {}, "extra": 1}), "unknown field `extra`"),
        (
            json!({"url": {"type": "literal", "value": 1}}),
            "unknown field `url`",
        ),
        (
            source(json!({"kind": "model", "path": "/a"})),
            "unknown variant `model`",
        ),
        (
            source(json!({"kind": "expression", "path": "/a", "text": "1", "x": 1})),
            "unknown field `x`",
        ),
        (
            source(json!({"kind": "expression", "path": "a", "text": "1"})),
            "",
        ),
        (
            source(json!({"kind": "reference", "path": "/a", "node": "not a key", "output": ""})),
            "",
        ),
        (
            json!({"data": {"a": 1}, "sources": [{"kind": "expression", "path": "/a", "text": "1"}]}),
            "/a has both a value and a source",
        ),
    ] {
        let error = read(&wire).unwrap_err();
        assert!(error.contains(told), "{wire}: {error}");
    }
}

#[test]
fn setting_a_parameter_forgets_the_sources_it_had() {
    let mut parameters = NodeParameters::new(
        json!({"rows": [{"id": null}, {"id": null}], "rows2": null})
            .as_object()
            .unwrap()
            .clone(),
        vec![
            expression("/rows/0/id", "1"),
            expression("/rows/1/id", "2"),
            expression("/rows2", "3"),
        ],
    )
    .unwrap();
    parameters.set_value("rows", json!([]));
    assert_eq!(parameters.sources(), [expression("/rows2", "3")]);
    parameters.set_expression("rows", "4");
    parameters.set_expression("rows", "5");
    assert_eq!(
        parameters.sources(),
        [expression("/rows", "5"), expression("/rows2", "3")]
    );
    assert_eq!(
        parameters.source(&place("/rows")),
        Some(&expression("/rows", "5"))
    );
    assert_eq!(parameters.source(&place("/rows/0")), None);

    parameters.set_expression("a/b", "6");
    assert_eq!(parameters.sources()[0].path().as_str(), "/a~1b");
    let (data, sources) = parameters.clone().into_parts();
    assert_eq!(NodeParameters::new(data, sources).unwrap(), parameters);
}

#[test]
fn the_input_has_programs_and_referenced_data_in_place() {
    let mut parameters = NodeParameters::new(
        json!({"rows": [{"id": null}], "text": "{{ data }}"})
            .as_object()
            .unwrap()
            .clone(),
        vec![expression("/rows/0/id", "$input.id")],
    )
    .unwrap();
    parameters.set_template("title", "plain");
    parameters.set_reference("order", node_key!("load"), place("/body"));

    let values = parameters
        .authored(|path, node, output| {
            assert_eq!(
                (path.as_str(), node.as_str(), output.as_str()),
                ("/order", "load", "/body")
            );
            Ok::<_, ValidationError>(json!({"code": "{{ data as well }}"}))
        })
        .unwrap();
    let program = |pointer: &str| match values.get_path(&place(pointer)) {
        Some(ValueTree::Expression(program)) => Some((program.source(), program.syntax())),
        _ => None,
    };
    assert_eq!(
        program("/rows/0/id"),
        Some(("$input.id", ProgramSyntax::Expression))
    );
    assert_eq!(program("/title"), Some(("plain", ProgramSyntax::Template)));
    let text = |pointer: &str| values.get_path(&place(pointer)).unwrap().as_str();
    assert_eq!(text("/text"), Some("{{ data }}"));
    assert_eq!(text("/order/code"), Some("{{ data as well }}"));
}

#[test]
fn a_reference_that_cannot_be_read_stops_the_input() {
    #[derive(Debug, PartialEq)]
    struct Missing;
    impl From<ValidationError> for Missing {
        fn from(_: ValidationError) -> Self {
            unreachable!("the data is small")
        }
    }
    let mut parameters = NodeParameters::default();
    parameters.set_reference("order", node_key!("load"), ValuePath::root());
    assert_eq!(
        parameters.authored(|_, _, _| Err(Missing)).unwrap_err(),
        Missing
    );
}

fn chosen(path: &str, id: &str) -> ValueSource {
    ValueSource::Use {
        path: place(path),
        id: id.to_owned(),
        of: "postgres.database".to_owned(),
    }
}

#[test]
fn a_chosen_component_stands_beside_the_data() {
    let wire = json!({
        "data": {"db": null, "targets": [{"db": null, "table": "a"}]},
        "sources": [
            {"kind": "use", "path": "/db", "id": "main", "of": "postgres.database"},
            {"kind": "use", "path": "/targets/0/db", "id": "copy", "of": "postgres.database"}
        ]
    });
    let parameters = read(&wire).unwrap();
    assert_eq!(serde_json::to_value(&parameters).unwrap(), wire);
    assert_eq!(parameters.sources()[1], chosen("/targets/0/db", "copy"));
    assert_eq!(parameters.sources()[1].program(), None);

    let mut built = NodeParameters::default();
    built.set_use("db", "main", "postgres.database");
    assert_eq!(built.source(&place("/db")), Some(&chosen("/db", "main")));
    built.set_value("db", "main");
    assert!(built.sources().is_empty(), "data takes the choice away");
}

#[test]
fn a_chosen_component_is_not_read_as_data() {
    let data = json!({"db": null, "text": null});
    let sources = vec![chosen("/db", "main"), expression("/text", "1 + 1")];
    let parameters = NodeParameters::new(data.as_object().unwrap().clone(), sources).unwrap();
    let values = parameters
        .authored(|_, _, _| -> Result<Value, ValidationError> { unreachable!("no reference") })
        .unwrap();
    assert_eq!(
        values.get("db"),
        Some(&ValueTree::Use(ComponentRef::new(
            "main",
            "postgres.database"
        )))
    );
    assert!(matches!(values.get("text"), Some(ValueTree::Expression(_))));
}
