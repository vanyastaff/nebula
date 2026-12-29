//! Contract tests for nebula-action (Phase 1: Compatibility Contracts).
//!
//! These tests freeze the JSON serialization of boundary types used by
//! engine/runtime/API. Changing the output format is a breaking change —
//! update expected values intentionally and document in MIGRATION.md.

use std::{collections::HashMap, time::Duration};

use chrono::Utc;
use nebula_action::{
    ActionKind, ActionOutput, ActionResult, BranchKey, BreakReason, DynamicPort, FlowKind,
    InputPort, OutputPort, PortKey, Question, QuestionChoice, SupportPort, TerminationReason,
    WaitCondition, port_key,
};
use nebula_core::id::ExecutionId;

#[test]
fn action_output_value_serialization_contract() {
    let out = ActionOutput::<i32>::Value(42);
    let json = serde_json::to_string(&out).unwrap();
    assert_eq!(json, r#"{"type":"Value","data":42}"#);
    let back: ActionOutput<i32> = serde_json::from_str(&json).unwrap();
    assert!(matches!(back, ActionOutput::Value(42)));
}

#[test]
fn action_output_empty_serialization_contract() {
    let out: ActionOutput<serde_json::Value> = ActionOutput::Empty;
    let json = serde_json::to_string(&out).unwrap();
    assert_eq!(json, r#"{"type":"Empty"}"#);
    let back: ActionOutput<serde_json::Value> = serde_json::from_str(&json).unwrap();
    assert!(matches!(back, ActionOutput::Empty));
}

#[test]
fn flow_kind_serialization_contract() {
    let cases = [
        (FlowKind::Main, r#""main""#),
        (FlowKind::Error, r#""error""#),
    ];
    for (value, expected) in cases {
        let json = serde_json::to_string(&value).unwrap();
        assert_eq!(
            json, expected,
            "FlowKind serialization changed for {value:?}"
        );
    }
}

#[test]
fn support_port_serialization_contract() {
    let port = InputPort::Support(SupportPort {
        key: PortKey::new("model").expect("'model' is a valid port key"),
        name: "AI Model".to_string(),
        description: "Primary model input".to_string(),
        required: true,
        multi: false,
        filter: Default::default(),
    });
    let json = serde_json::to_string(&port).unwrap();
    assert_eq!(
        json,
        r#"{"type":"support","key":"model","name":"AI Model","description":"Primary model input","required":true,"multi":false,"filter":{}}"#
    );
    let back: InputPort = serde_json::from_str(&json).unwrap();
    assert_eq!(back, port);
}

#[test]
fn dynamic_port_serialization_contract() {
    let port = OutputPort::Dynamic(DynamicPort {
        key: PortKey::new("rule").expect("'rule' is a valid port key"),
        source_field: "rules".to_string(),
        label_field: Some("label".to_string()),
        include_fallback: true,
    });
    let json = serde_json::to_string(&port).unwrap();
    assert_eq!(
        json,
        r#"{"type":"dynamic","key":"rule","source_field":"rules","label_field":"label","include_fallback":true}"#
    );
    let back: OutputPort = serde_json::from_str(&json).unwrap();
    assert_eq!(back, port);
}

fn assert_result_roundtrip(case: ActionResult<serde_json::Value>) {
    let json = serde_json::to_string(&case).unwrap();
    let back: ActionResult<serde_json::Value> = serde_json::from_str(&json).unwrap();
    let v1: serde_json::Value = serde_json::from_str(&json).unwrap();
    let v2: serde_json::Value = serde_json::to_value(&back).unwrap();
    assert_eq!(v2, v1, "ActionResult serialization changed");
}

#[test]
fn action_result_serialization_contract_all_variants_roundtrip() {
    assert_result_roundtrip(ActionResult::Success {
        output: ActionOutput::Value(serde_json::json!({"ok": true})),
    });

    assert_result_roundtrip(ActionResult::Skip {
        reason: "filtered".to_string(),
        output: Some(ActionOutput::Value(serde_json::json!({"reason": "test"}))),
    });

    assert_result_roundtrip(ActionResult::Continue {
        output: ActionOutput::Value(serde_json::json!({"step": 1})),
        progress: Some(0.5),
        delay: Some(Duration::from_millis(250)),
    });

    assert_result_roundtrip(ActionResult::Break {
        output: ActionOutput::Value(serde_json::json!({"done": true})),
        reason: BreakReason::ConditionMet,
    });

    let mut alternatives = HashMap::new();
    alternatives.insert(
        BranchKey::new("true").expect("'true' is a valid branch key"),
        ActionOutput::Value(serde_json::json!({"v": 1})),
    );
    alternatives.insert(
        BranchKey::new("false").expect("'false' is a valid branch key"),
        ActionOutput::Value(serde_json::json!({"v": 0})),
    );
    assert_result_roundtrip(ActionResult::Branch {
        selected: BranchKey::new("true").expect("'true' is a valid branch key"),
        output: ActionOutput::Value(serde_json::json!({"selected": "true"})),
        alternatives,
    });

    assert_result_roundtrip(ActionResult::Route {
        port: PortKey::new("main").expect("'main' is a valid port key"),
        data: ActionOutput::Value(serde_json::json!({"routed": true})),
    });

    let mut outputs = HashMap::new();
    outputs.insert(
        PortKey::new("main").expect("'main' is a valid port key"),
        ActionOutput::Value(serde_json::json!({"main": true})),
    );
    outputs.insert(
        PortKey::new("audit").expect("'audit' is a valid port key"),
        ActionOutput::Value(serde_json::json!({"audit": "ok"})),
    );
    assert_result_roundtrip(ActionResult::MultiOutput {
        outputs,
        main_output: Some(ActionOutput::Value(serde_json::json!({"main": true}))),
    });

    assert_result_roundtrip(ActionResult::Wait {
        condition: WaitCondition::Duration {
            duration: Duration::from_millis(1500),
        },
        timeout: Some(Duration::from_secs(30)),
        partial_output: Some(ActionOutput::Value(serde_json::json!({"partial": true}))),
    });
}

#[test]
fn action_result_duration_millis_wire_format_contract() {
    let wait = ActionResult::<serde_json::Value>::Wait {
        condition: WaitCondition::Duration {
            duration: Duration::from_millis(250),
        },
        timeout: Some(Duration::from_secs(5)),
        partial_output: None,
    };
    let json = serde_json::to_string(&wait).unwrap();
    assert_eq!(
        json,
        r#"{"type":"Wait","condition":{"type":"Duration","duration":250},"timeout":5000,"partial_output":null}"#
    );
}

#[test]
fn wait_condition_serialization_contract() {
    let cases = [
        WaitCondition::Webhook {
            callback_id: "cb-1".to_string(),
        },
        WaitCondition::Until {
            datetime: Utc::now(),
        },
        WaitCondition::Duration {
            duration: Duration::from_secs(2),
        },
        WaitCondition::Question(Box::new(
            Question::new(
                "Pay?",
                vec![QuestionChoice::new(port_key!("yes"), "Pay").with_comment()],
            )
            .with_details("Invoice 17")
            .for_people(["ops@example.com".parse().unwrap()]),
        )),
        WaitCondition::Execution {
            execution_id: ExecutionId::new(),
        },
    ];
    for value in cases {
        let json = serde_json::to_string(&value).unwrap();
        let back: WaitCondition = serde_json::from_str(&json).unwrap();
        let json_back = serde_json::to_string(&back).unwrap();
        assert_eq!(json_back, json, "WaitCondition serialization changed");
    }
}

#[test]
fn break_reason_serialization_contract() {
    let cases = [
        BreakReason::Completed,
        BreakReason::MaxIterations,
        BreakReason::ConditionMet,
        BreakReason::Custom("custom".to_string()),
    ];
    for value in cases {
        let json = serde_json::to_string(&value).unwrap();
        let back: BreakReason = serde_json::from_str(&json).unwrap();
        let json_back = serde_json::to_string(&back).unwrap();
        assert_eq!(json_back, json, "BreakReason serialization changed");
    }
}

// ── Drop / Terminate / TerminationReason contracts ──────────────────────────
//
// These freeze the JSON shape for the new control-flow variants added in
// Phase 0 of the ControlAction work. Changing any of these values without
// a documented migration is a breaking change — the engine, audit log, and
// downstream persistence layers rely on the shape staying stable.

#[test]
fn action_result_drop_serialization_contract() {
    let drop_with_reason: ActionResult<i32> = ActionResult::drop_with_reason("filtered");
    let json = serde_json::to_string(&drop_with_reason).unwrap();
    assert_eq!(json, r#"{"type":"Drop","reason":"filtered"}"#);
    let back: ActionResult<i32> = serde_json::from_str(&json).unwrap();
    assert!(back.is_drop());

    let drop_no_reason: ActionResult<i32> = ActionResult::drop_item();
    let json = serde_json::to_string(&drop_no_reason).unwrap();
    assert_eq!(json, r#"{"type":"Drop","reason":null}"#);
}

#[test]
fn action_result_terminate_success_serialization_contract() {
    let terminate: ActionResult<i32> =
        ActionResult::terminate_success(Some("done early".to_string()));
    let json = serde_json::to_string(&terminate).unwrap();
    assert_eq!(
        json,
        r#"{"type":"Terminate","reason":{"type":"Success","note":"done early"}}"#
    );
    let back: ActionResult<i32> = serde_json::from_str(&json).unwrap();
    assert!(back.is_terminate());
}

#[test]
fn action_result_terminate_success_no_note_serialization_contract() {
    let terminate: ActionResult<i32> = ActionResult::terminate_success(None);
    let json = serde_json::to_string(&terminate).unwrap();
    assert_eq!(
        json,
        r#"{"type":"Terminate","reason":{"type":"Success","note":null}}"#
    );
}

#[test]
fn action_result_terminate_failure_serialization_contract() {
    let terminate: ActionResult<i32> =
        ActionResult::terminate_failure("E_VALIDATION", "field missing");
    let json = serde_json::to_string(&terminate).unwrap();
    assert_eq!(
        json,
        r#"{"type":"Terminate","reason":{"type":"Failure","code":"E_VALIDATION","message":"field missing"}}"#
    );
    let back: ActionResult<i32> = serde_json::from_str(&json).unwrap();
    match back {
        ActionResult::Terminate { reason } => match reason {
            TerminationReason::Failure { code, message } => {
                assert_eq!(code.as_str(), "E_VALIDATION");
                assert_eq!(message, "field missing");
            },
            TerminationReason::Success { .. } => panic!("expected Failure"),
            _ => panic!("unexpected TerminationReason variant"),
        },
        _ => panic!("expected Terminate"),
    }
}

#[test]
fn termination_reason_round_trip_contract() {
    let cases: Vec<TerminationReason> = vec![
        TerminationReason::Success { note: None },
        TerminationReason::Success {
            note: Some("early stop".to_string()),
        },
        TerminationReason::Failure {
            code: "E_FAIL".into(),
            message: "boom".to_string(),
        },
    ];
    for original in cases {
        let json = serde_json::to_string(&original).unwrap();
        let back: TerminationReason = serde_json::from_str(&json).unwrap();
        let json_back = serde_json::to_string(&back).unwrap();
        assert_eq!(json_back, json, "TerminationReason serialization changed");
    }
}

// ── ActionKind contract ─────────────────────────────────────────────────────
//
// The node-taxonomy discriminator (it superseded the retired `ActionCategory`).
// Serialized as a snake_case tag read by the UI editor, workflow validator, and
// audit log; changing any variant name is a breaking change for those consumers.

#[test]
fn action_kind_serialization_contract() {
    let cases = [
        (ActionKind::Stateless, r#""stateless""#),
        (ActionKind::Stateful, r#""stateful""#),
        (ActionKind::Stream, r#""stream""#),
        (ActionKind::Agent, r#""agent""#),
        (ActionKind::Interactive, r#""interactive""#),
        (ActionKind::Control, r#""control""#),
        (ActionKind::Trigger, r#""trigger""#),
        (ActionKind::Resource, r#""resource""#),
    ];
    for (value, expected) in cases {
        let json = serde_json::to_string(&value).unwrap();
        assert_eq!(
            json, expected,
            "ActionKind serialization changed for {value:?}"
        );
        let back: ActionKind = serde_json::from_str(&json).unwrap();
        assert_eq!(back, value);
    }
}
