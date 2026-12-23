//! A file one node returns is a file the next node receives.

use std::sync::{Arc, OnceLock};

use nebula_action::{
    Action, ActionContext, ActionError, ActionMetadata, ActionOutput, ActionResult, BinaryData,
    BinaryStorage, DeferredOutput, ExpectedOutput, Producer, ProducerKind, Resolution,
    StatelessAction,
};
use nebula_core::{Dependencies, NodeKey, node_key};
use nebula_engine::{ActionRegistry, ExecutionResult};
use nebula_execution::context::ExecutionBudget;
use nebula_schema::File;
use nebula_workflow::{Connection, NodeDefinition, ParamValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{make_engine, make_workflow};

/// Returns the output it was built with.
struct Produce(ActionOutput<Value>);

impl Action for Produce {
    const KEY: &'static str = "test.produce";
    type Input = Value;
    type Output = Value;

    fn metadata() -> ActionMetadata {
        ActionMetadata::new(nebula_action::metadata_name!("Produce"), "Return an output")
            .with_effect_contract(nebula_action::effect::ActionEffectContract::ReadOnly)
    }

    fn dependencies() -> &'static Dependencies {
        static DEPENDENCIES: OnceLock<Dependencies> = OnceLock::new();
        DEPENDENCIES.get_or_init(Dependencies::new)
    }
}

impl StatelessAction for Produce {
    async fn execute(
        &self,
        _input: Value,
        _context: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<Value>, ActionError> {
        Ok(ActionResult::Success {
            output: self.0.clone(),
        })
    }
}

/// Sends a letter with an optional file, and hands both on.
struct Send;

#[derive(Serialize, Deserialize, nebula_schema::Schema)]
struct Letter {
    text: String,
    attachment: Option<File>,
}

impl Action for Send {
    const KEY: &'static str = "test.send";
    type Input = Letter;
    type Output = Letter;

    fn metadata() -> ActionMetadata {
        ActionMetadata::new(nebula_action::metadata_name!("Send"), "Send a letter")
            .with_effect_contract(nebula_action::effect::ActionEffectContract::ReadOnly)
    }

    fn dependencies() -> &'static Dependencies {
        static DEPENDENCIES: OnceLock<Dependencies> = OnceLock::new();
        DEPENDENCIES.get_or_init(Dependencies::new)
    }
}

impl StatelessAction for Send {
    async fn execute(
        &self,
        letter: Letter,
        _context: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<Letter>, ActionError> {
        Ok(ActionResult::success(letter))
    }
}

fn report() -> ActionOutput<Value> {
    ActionOutput::Binary(BinaryData {
        content_type: "text/csv".to_owned(),
        data: BinaryStorage::Inline {
            bytes: b"a;b".to_vec(),
        },
        size: 3,
        metadata: Some(json!({"filename": "report.csv"})),
    })
}

fn drawing() -> ActionOutput<Value> {
    ActionOutput::Deferred(Box::new(DeferredOutput {
        handle_id: "job".to_owned(),
        resolution: Resolution::Await {
            channel_id: "drawn".to_owned(),
        },
        expected: ExpectedOutput::Binary {
            content_type: "image/png".to_owned(),
        },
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

fn source() -> NodeKey {
    node_key!("source")
}

fn letter() -> NodeKey {
    node_key!("letter")
}

/// Run `source` and then `letter` with these parameters.
async fn run(output: ActionOutput<Value>, parameters: &[(&str, ParamValue)]) -> ExecutionResult {
    let registry = Arc::new(ActionRegistry::new());
    registry
        .register_stateless_instance(Produce(output))
        .unwrap();
    registry.register_stateless_instance(Send).unwrap();
    let (engine, _) = make_engine(registry);
    let produce = NodeDefinition::new(source(), "Source", "test", "test.produce").unwrap();
    let send = parameters.iter().fold(
        NodeDefinition::new(letter(), "Letter", "test", "test.send").unwrap(),
        |node, (key, value)| node.with_parameter(*key, value.clone()),
    );
    engine
        .execute_workflow(
            &nebula_engine::store_seam::single_tenant_scope(),
            &make_workflow(
                vec![produce, send],
                vec![Connection::new(source(), letter())],
            ),
            Value::Null,
            ExecutionBudget::default(),
        )
        .await
        .unwrap()
}

fn text(value: &str) -> (&'static str, ParamValue) {
    ("text", ParamValue::template(value))
}

#[tokio::test]
async fn the_next_node_receives_the_file() {
    let file = File::inline("report.csv", b"a;b".to_vec())
        .unwrap()
        .with_mime_type("text/csv");
    for attachment in [
        ParamValue::expression("$input"),
        ParamValue::expression("$node.source"),
        ParamValue::root_reference(source()),
    ] {
        let result = run(
            report(),
            &[text("See {{ $input.name }}"), ("attachment", attachment)],
        )
        .await;

        assert!(result.is_success(), "{result:?}");
        assert_eq!(
            result.node_output(&letter()),
            Some(&json!({"text": "See report.csv", "attachment": file}))
        );
    }
}

#[tokio::test]
async fn a_node_that_reads_an_unfinished_file_fails_with_the_reason() {
    for attachment in [
        ParamValue::expression("$input"),
        ParamValue::expression("$node.source"),
        ParamValue::root_reference(source()),
    ] {
        let result = run(drawing(), &[text("Hi"), ("attachment", attachment.clone())]).await;

        assert!(!result.is_success(), "{attachment:?}: {result:?}");
        assert!(!result.node_errors.contains_key(&source()));
        let error = &result.node_errors[&letter()];
        assert!(error.contains("not ready yet"), "{attachment:?}: {error}");
    }
}

#[tokio::test]
async fn a_node_that_does_not_read_it_still_runs() {
    let result = run(drawing(), &[text("Hi")]).await;

    assert!(result.is_success(), "{result:?}");
    assert_eq!(result.node_output(&source()), None);
    assert_eq!(
        result.node_output(&letter()),
        Some(&json!({"text": "Hi", "attachment": null}))
    );
}
