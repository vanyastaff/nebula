use nebula_action::{
    DataReference, DeferredOutput, ExpectedOutput, Producer, ProducerKind, Resolution,
};
use nebula_core::node_key;
use nebula_schema::MAX_INLINE_FILE_BYTES;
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
        Withheld::from([
            (held.clone(), OutputWithheld::NotReady),
            (timed, OutputWithheld::External)
        ])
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

#[rstest]
#[case::no_parameters(None, true)]
#[case::literal(Some(ParamValue::literal(json!("$input"))), false)]
#[case::input(Some(ParamValue::expression("$input.name")), true)]
#[case::json(Some(ParamValue::template("Hi {{ $json.name }}")), true)]
#[case::other_node(Some(ParamValue::expression("$node.a.name")), false)]
#[case::only_text(Some(ParamValue::expression("'$input'")), false)]
fn the_flow_input_is_read_whole_or_by_an_expression(
    #[case] parameter: Option<ParamValue>,
    #[case] reads: bool,
) {
    let parameters = parameter
        .map(|value| ("value".to_owned(), value))
        .into_iter()
        .collect();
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
    for parameter in [
        ParamValue::expression(expression),
        ParamValue::template(format!("{{{{ {expression} }}}}")),
    ] {
        let parameters = HashMap::from([("value".to_owned(), parameter)]);
        assert_eq!(names_node(&parameters, &node_key!("source")), reads);
    }
}
