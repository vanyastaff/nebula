use std::collections::HashMap;

use nebula_action::{
    DataReference, DeferredOutput, ExpectedOutput, Producer, ProducerKind, Resolution,
};
use nebula_core::node_key;
use nebula_schema::MAX_INLINE_FILE_BYTES;
use nebula_workflow::Connection;
use rstest::rstest;
use serde_json::json;

use super::*;

fn binary(bytes: Vec<u8>, metadata: Option<Value>) -> ActionOutput<Value> {
    ActionOutput::Binary(BinaryData {
        content_type: "text/plain".to_owned(),
        size: bytes.len() as u64,
        data: BinaryStorage::Inline { bytes },
        metadata,
    })
}

fn stored() -> ActionOutput<Value> {
    ActionOutput::Binary(BinaryData {
        content_type: "text/plain".to_owned(),
        size: 1,
        data: BinaryStorage::Stored {
            storage_type: "s3".to_owned(),
            path: "private/key".to_owned(),
            checksum: None,
        },
        metadata: None,
    })
}

fn reference() -> ActionOutput<Value> {
    ActionOutput::Reference(DataReference {
        storage_type: "s3".to_owned(),
        path: "private/key".to_owned(),
        size: None,
        content_type: None,
    })
}

fn deferred() -> ActionOutput<Value> {
    ActionOutput::Deferred(Box::new(DeferredOutput {
        handle_id: "job".to_owned(),
        resolution: Resolution::Await {
            channel_id: "channel".to_owned(),
        },
        expected: ExpectedOutput::Dynamic,
        progress: None,
        producer: Producer {
            kind: ProducerKind::AiModel,
            name: None,
            version: None,
        },
        retry: None,
        timeout: None,
    }))
}

fn handed(output: ActionOutput<Value>) -> Result<Option<Value>, OutputWithheld> {
    handoff(&ActionResult::Success { output })
}

#[rstest]
#[case::given(Some(json!({"filename": "a.txt"})), "a.txt")]
#[case::unix_path(Some(json!({"filename": "../../etc/passwd"})), "passwd")]
#[case::windows_path(Some(json!({"filename": r"C:\temp\a.txt"})), "a.txt")]
#[case::folder(Some(json!({"filename": "folder/"})), "file")]
#[case::not_text(Some(json!({"filename": 1})), "file")]
#[case::absent(None, "file")]
fn binary_becomes_a_file_with_a_safe_name(#[case] metadata: Option<Value>, #[case] name: &str) {
    assert_eq!(
        handed(binary(b"hello".to_vec(), metadata)),
        Ok(Some(json!({
            "$type": "file",
            "name": name,
            "mime_type": "text/plain",
            "size": 5,
            "data": "aGVsbG8="
        })))
    );
}

#[test]
fn collection_becomes_an_array_in_order() {
    let items = ActionOutput::Collection(vec![
        ActionOutput::Value(json!(1)),
        ActionOutput::Empty,
        binary(Vec::new(), None),
    ]);
    let value = handed(items).unwrap().unwrap();
    assert_eq!((&value[0], &value[1]), (&json!(1), &Value::Null));
    assert_eq!(value[2]["$type"], "file");
}

#[test]
fn no_output_is_not_a_withheld_one() {
    assert_eq!(handed(ActionOutput::Empty), Ok(None));
    assert_eq!(handoff(&ActionResult::skip("nothing")), Ok(None));
}

#[rstest]
#[case::deferred(deferred(), OutputWithheld::NotReady)]
#[case::reference(reference(), OutputWithheld::External)]
#[case::stored_binary(stored(), OutputWithheld::External)]
#[case::in_a_collection(
    ActionOutput::Collection(vec![ActionOutput::Value(json!(1)), deferred()]),
    OutputWithheld::NotReady
)]
#[case::large(
    binary(vec![0; MAX_INLINE_FILE_BYTES + 1], None),
    OutputWithheld::TooLarge { actual: MAX_INLINE_FILE_BYTES + 1, limit: MAX_INLINE_FILE_BYTES }
)]
fn what_has_no_value_is_withheld(
    #[case] output: ActionOutput<Value>,
    #[case] reason: OutputWithheld,
) {
    assert!(!reason.to_string().contains("private"));
    assert_eq!(handed(output), Err(reason));
}

fn ports(outputs: &[(&str, i32)], main_output: Option<i32>) -> ActionResult<Value> {
    ActionResult::MultiOutput {
        outputs: outputs
            .iter()
            .map(|(port, value)| {
                (
                    PortKey::new(*port).unwrap(),
                    ActionOutput::Value(json!(value)),
                )
            })
            .collect(),
        main_output: main_output.map(|value| ActionOutput::Value(json!(value))),
    }
}

#[rstest]
#[case::nothing(&[], None, Ok(None))]
#[case::the_same_on_all(&[("a", 1), ("b", 1)], None, Ok(Some(json!(1))))]
#[case::no_common_output(&[("a", 1), ("b", 2)], None, Err(OutputWithheld::PortsDiffer))]
#[case::main_output(&[("a", 1), ("b", 2)], Some(3), Ok(Some(json!(3))))]
#[case::default_port(&[("a", 1), ("out", 2)], None, Ok(Some(json!(2))))]
#[case::main_output_stands_for_the_default_port(&[("out", 2)], Some(3), Ok(Some(json!(3))))]
fn a_node_with_many_ports_hands_on_one_output(
    #[case] outputs: &[(&str, i32)],
    #[case] main_output: Option<i32>,
    #[case] handed: Result<Option<Value>, OutputWithheld>,
) {
    assert_eq!(handoff(&ports(outputs, main_output)), handed);
}

/// A node hands on its main output. The node after a port that carries something
/// else must not run on it.
#[rstest]
#[case::default_port("out", "$input", true)]
#[case::same_output("same", "$input", true)]
#[case::other_output("other", "$input", false)]
#[case::same_output_by_name("same", "$node.source", true)]
#[case::other_output_by_name("other", "$node.source", false)]
#[case::not_read("other", "1", true)]
fn a_node_after_a_port_never_runs_on_the_output_of_another(
    #[case] port: &str,
    #[case] expression: &str,
    #[case] runs: bool,
) {
    let node = |key| NodeDefinition::new(key, "Step", "demo", "demo.step").unwrap();
    let source = node_key!("source");
    let reader = node(node_key!("reader")).with_expression("value", expression);
    let connection = Connection::new(source.clone(), reader.id.clone())
        .with_from_port(PortKey::new(port).unwrap());
    let graph = DependencyGraph::from_parts(&[node(source.clone()), reader.clone()], &[connection])
        .unwrap();
    let edge = (source.clone(), PortKey::new(port).unwrap());
    let activated = HashMap::from([(reader.id.clone(), HashSet::from([edge]))]);

    let mut withheld = Withheld::default();
    let handed = withheld.record(
        &source,
        &ports(&[("same", 1), ("other", 2), ("out", 3)], Some(1)),
    );
    assert_eq!(handed, Ok(Some(json!(1))));
    let refused = refuse_withheld(&reader, &graph, &activated, &withheld);
    if runs {
        refused.unwrap();
    } else {
        assert!(matches!(
            refused,
            Err(EngineError::OutputWithheld {
                reason: OutputWithheld::PortsDiffer,
                ..
            })
        ));
    }

    withheld
        .record(&source, &ActionResult::success(json!(3)))
        .unwrap();
    assert_eq!(
        withheld,
        Withheld::default(),
        "a new result replaces the old"
    );
}

#[test]
fn a_resumed_execution_still_knows_what_it_withholds() {
    let (kept, held) = (node_key!("kept"), node_key!("held"));
    let mut checkpoint = ExecutionCheckpoint::empty_v1();
    for (node, output) in [
        (&kept, binary(b"hello".to_vec(), None)),
        (&held, deferred()),
    ] {
        let evidence = checkpoint::action_checkpoint(&ActionResult::Success { output }).unwrap();
        checkpoint.insert(node.clone(), evidence);
    }
    let timed = node_key!("timed");
    checkpoint.insert(
        timed.clone(),
        NodeCheckpoint::TimerCompleted {
            partial_output: None,
            withheld: Some(OutputWithheld::External),
        },
    );
    let many = node_key!("many");
    checkpoint.insert(
        many.clone(),
        checkpoint::action_checkpoint(&ports(&[("same", 1), ("other", 2)], Some(1))).unwrap(),
    );
    let evidence = checkpoint.nodes().clone();
    let mut state = ExecutionState::new(
        nebula_core::id::ExecutionId::new(),
        nebula_core::id::WorkflowId::new(),
        &[kept.clone(), held.clone()],
    );
    assert!(withheld_outputs(&state).unwrap().is_empty());
    state.checkpoint = Some(checkpoint);

    assert_eq!(
        withheld_outputs(&state).unwrap(),
        Withheld {
            nodes: BTreeMap::from([
                (held.clone(), OutputWithheld::NotReady),
                (timed, OutputWithheld::External)
            ]),
            ports: BTreeMap::from([(many, HashSet::from([PortKey::new("other").unwrap()]))]),
        }
    );
    let file = checkpoint::checkpoint_output(&evidence[&kept])
        .unwrap()
        .unwrap();
    assert_eq!(file["data"], "aGVsbG8=");
    assert_eq!(
        checkpoint::checkpoint_output(&evidence[&held]).unwrap(),
        None
    );
}

fn parameters(set: impl FnOnce(&mut NodeParameters)) -> NodeParameters {
    let mut parameters = NodeParameters::default();
    set(&mut parameters);
    parameters
}

#[rstest]
#[case::no_parameters(parameters(|_| {}), true)]
#[case::literal(parameters(|node| node.set_value("value", "$input")), false)]
#[case::input(parameters(|node| node.set_expression("value", "$input.name")), true)]
#[case::json(parameters(|node| node.set_template("value", "Hi {{ $json.name }}")), true)]
#[case::other_node(parameters(|node| node.set_expression("value", "$node.a.name")), false)]
#[case::only_text(parameters(|node| node.set_expression("value", "'$input'")), false)]
fn the_flow_input_is_read_whole_or_by_an_expression(
    #[case] parameters: NodeParameters,
    #[case] reads: bool,
) {
    assert_eq!(reads_flow_input(&parameters), reads);
}

#[rstest]
#[case::member("$node.source.name", true)]
#[case::whole("$node.source", true)]
#[case::index(r#"$node["source"].name"#, true)]
#[case::single_quotes("$node['source']", true)]
#[case::second_mention("$node.other + $node.source", true)]
#[case::chosen_at_run_time("$node[$input.key]", true)]
#[case::every_node("$node", true)]
#[case::longer_name("$node.source_2 + $node.sources", false)]
#[case::longer_index(r#"$node["source_2"]"#, false)]
#[case::only_text("$node.other + '$node.source'", false)]
#[case::does_not_compile("$node.source +", false)]
fn an_expression_names_the_node_it_reads(#[case] expression: &str, #[case] reads: bool) {
    for parameters in [
        parameters(|node| node.set_expression("value", expression)),
        parameters(|node| node.set_template("value", format!("{{{{ {expression} }}}}"))),
    ] {
        assert_eq!(names_node(&parameters, &node_key!("source")), reads);
    }
}
