//! What a question and an answer refuse, and who a question is for.

use std::collections::BTreeSet;

use nebula_storage_port::dto::{
    ControlCommand, MAX_QUESTION_ANSWER_BYTES, MAX_QUESTION_ASSIGNEE_BYTES, MAX_QUESTION_ASSIGNEES,
    MAX_QUESTION_BODY_BYTES, NewQuestion, OpenQuestionQuery, QuestionAnswer, QuestionAudience,
    QuestionContentError, QuestionRecipient, QuestionStatus, ResumeTarget,
};
use nebula_storage_port::ids::QuestionId;
use nebula_storage_port::{MicrosInstant, Scope};
use serde_json::{Value, json};

fn question(body: Value, names: Option<Vec<String>>) -> Result<NewQuestion, QuestionContentError> {
    NewQuestion::new(
        QuestionId::new(),
        "ask",
        body,
        names.map_or(QuestionAudience::Anyone, |names| {
            QuestionAudience::Named(names.into_iter().collect())
        }),
        MicrosInstant::now(),
        None,
    )
}

/// PostgreSQL refuses a NUL in text, SQLite stores it. The port refuses it
/// everywhere, wherever it hides in the JSON.
#[test]
fn a_nul_character_is_refused_at_any_depth() {
    for body in [
        json!("a\0b"),
        json!({"question": "a\0b"}),
        json!({"deep": [{"er": ["\0"]}]}),
        json!({"key\0": 1}),
    ] {
        assert_eq!(
            question(body.clone(), None).unwrap_err(),
            QuestionContentError::NulCharacter
        );
        assert_eq!(
            QuestionAnswer::new(QuestionId::new(), body, "usr_a", [1; 16]).unwrap_err(),
            QuestionContentError::NulCharacter
        );
    }
    question(
        json!({"question": "line\nline\t\u{1}", "n": 1, "x": null}),
        None,
    )
    .expect("other control characters can be stored");
}

#[test]
fn sizes_are_bounded() {
    // Two bytes are the quotes.
    let text = |bytes: usize| Value::String("x".repeat(bytes - 2));
    question(text(MAX_QUESTION_BODY_BYTES), None).expect("exactly the limit");
    assert_eq!(
        question(text(MAX_QUESTION_BODY_BYTES + 1), None).unwrap_err(),
        QuestionContentError::TooLarge {
            limit: MAX_QUESTION_BODY_BYTES
        }
    );
    assert_eq!(
        QuestionAnswer::new(
            QuestionId::new(),
            text(MAX_QUESTION_ANSWER_BYTES + 1),
            "usr_a",
            [1; 16]
        )
        .unwrap_err(),
        QuestionContentError::TooLarge {
            limit: MAX_QUESTION_ANSWER_BYTES
        }
    );

    let names = |count: usize| (0..count).map(|n| format!("usr_{n}")).collect::<Vec<_>>();
    question(json!({}), Some(names(MAX_QUESTION_ASSIGNEES))).expect("exactly the limit");
    assert_eq!(
        question(json!({}), Some(names(MAX_QUESTION_ASSIGNEES + 1))).unwrap_err(),
        QuestionContentError::TooManyAssignees
    );
    for name in [
        String::new(),
        "a\nb".to_owned(),
        "x".repeat(MAX_QUESTION_ASSIGNEE_BYTES + 1),
    ] {
        assert_eq!(
            question(json!({}), Some(vec![name])).unwrap_err(),
            QuestionContentError::InvalidAssignee
        );
    }
}

/// A question that names an empty set is for nobody, not for everybody.
#[test]
fn an_empty_list_of_names_is_not_anyone() {
    let person = QuestionRecipient {
        names: BTreeSet::from(["usr_a".to_owned(), "a@example.com".to_owned()]),
        unrestricted: true,
    };
    let named = |names: &[&str]| {
        QuestionAudience::Named(names.iter().map(|name| (*name).to_owned()).collect())
    };
    assert!(person.receives(&QuestionAudience::Anyone));
    assert!(person.receives(&named(&["usr_b", "a@example.com"])));
    assert!(!person.receives(&named(&["usr_b"])));
    assert!(!person.receives(&named(&[])));
    let viewer = QuestionRecipient {
        unrestricted: false,
        ..person
    };
    assert!(!viewer.receives(&QuestionAudience::Anyone));
    assert!(viewer.receives(&named(&["usr_a"])));
}

/// The command is built from the stored question, so that a caller cannot wake
/// another run.
#[test]
fn an_answer_wakes_only_its_question() {
    let id = QuestionId::new();
    let scope = Scope::new("ws", "org");
    let message = QuestionAnswer::new(id, json!({}), "usr_a", [9; 16])
        .expect("the answer can be stored")
        .with_traceparent(Some("trace".to_owned()))
        .resume_message(&scope, "exe");
    assert_eq!(message.id, [9; 16]);
    assert_eq!(message.command, ControlCommand::Resume);
    assert_eq!(message.execution_id, "exe");
    assert_eq!(message.scope, scope);
    assert_eq!(message.w3c_traceparent.as_deref(), Some("trace"));
    assert_eq!(
        message.resume_target,
        Some(ResumeTarget::Question {
            question_id: id.to_string()
        })
    );
}

/// `Debug` ends up in logs and errors: no text of a question or an answer.
#[test]
fn debug_shows_no_text() {
    let secret = "salary of Ann";
    let question = question(json!({"question": secret}), Some(vec![secret.to_owned()]))
        .expect("the question can be stored");
    let answer = QuestionAnswer::new(QuestionId::new(), json!(secret), "usr_a", [1; 16])
        .expect("the answer can be stored");
    let names = BTreeSet::from([secret.to_owned()]);
    let audience = QuestionAudience::Named(names.clone());
    let query = OpenQuestionQuery::new().with_recipient(QuestionRecipient {
        names,
        unrestricted: true,
    });
    for text in [
        format!("{question:?}"),
        format!("{answer:?}"),
        format!("{audience:?}"),
        format!("{query:?}"),
    ] {
        assert!(!text.contains(secret), "{text}");
    }
}

#[test]
fn a_status_has_one_name() {
    for status in [
        QuestionStatus::Open,
        QuestionStatus::Answered,
        QuestionStatus::Expired,
        QuestionStatus::Closed,
    ] {
        assert_eq!(status.as_str().parse(), Ok(status));
    }
    assert!("Open".parse::<QuestionStatus>().is_err());
}
