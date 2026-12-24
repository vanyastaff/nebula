use std::time::Duration;

use nebula_action::{PortKey, port_key};
use nebula_schema::{DesignedField, DesignedKind, FormDesign};
use nebula_storage::InMemoryExecutionStore;
use nebula_storage_port::{
    ExecutionListing, ExecutionListingStatus, TransitionBatch, TransitionOutcome,
    dto::NewQuestion,
    store::{ControlQueue, ExecutionStore},
};
use rstest::rstest;
use serde_json::json;

use super::*;

const VIEWER: WorkspaceRole = WorkspaceRole::WorkspaceViewer;
const RUNNER: WorkspaceRole = WorkspaceRole::WorkspaceRunner;
const EDITOR: WorkspaceRole = WorkspaceRole::WorkspaceEditor;
const ADMIN: WorkspaceRole = WorkspaceRole::WorkspaceAdmin;

const RUN: &str = "exe_1";
const NODE: &str = "ask";

fn person(email: Option<&str>) -> Person {
    Person::new(UserId::new(), email, AnswerVia::Session)
}

fn caller(person: Person, role: WorkspaceRole) -> QuestionCaller {
    QuestionCaller {
        can_decide: true,
        person: Some(person),
        role,
    }
}

fn answer(choice: &str, comment: Option<&str>) -> Answer {
    Answer {
        choice: choice.to_owned(),
        values: Map::new(),
        comment: comment.map(str::to_owned),
    }
}

/// A run that asks "Pay?" and waits.
struct Asked {
    store: InMemoryExecutionStore,
    service: QuestionService,
    scope: Scope,
    id: QuestionId,
}

impl Asked {
    async fn new(people: Option<Vec<Assignee>>, open_for: Duration) -> Self {
        Self::with_form(people, open_for, FormDesign::default(), &Value::Null).await
    }

    async fn with_form(
        people: Option<Vec<Assignee>>,
        open_for: Duration,
        form: FormDesign,
        proposal: &Value,
    ) -> Self {
        let store = InMemoryExecutionStore::new();
        let scope = Scope {
            org_id: "org_1".to_owned(),
            workspace_id: "ws_1".to_owned(),
        };
        let id = QuestionId::new();
        let mut question = Question::new(
            "Pay?",
            vec![
                QuestionChoice::new(port_key!("yes"), "Pay"),
                QuestionChoice::new(port_key!("no"), "Do not pay")
                    .with_comment()
                    .without_form(),
            ],
        )
        .with_form(form, proposal);
        question.assignees = people;
        let audience = match &question.assignees {
            None => QuestionAudience::Anyone,
            Some(people) => {
                QuestionAudience::Named(people.iter().cloned().map(String::from).collect())
            },
        };
        let asked_at = now();
        let expires_at = MicrosInstant::floor(asked_at.to_datetime() + open_for);
        let new = NewQuestion::new(
            id,
            NODE,
            question::encode(&question).unwrap(),
            audience,
            asked_at,
            Some(expires_at),
        )
        .unwrap();
        store
            .create(&scope, RUN, "wf_1", json!({"status": "running"}))
            .await
            .unwrap();
        let token = store
            .acquire_lease(&scope, RUN, "worker", Duration::from_mins(1))
            .await
            .unwrap()
            .unwrap();
        let commit = TransitionBatch::new(
            scope.clone(),
            RUN,
            0,
            token,
            json!({"status": "running"}),
            ExecutionListing::new(ExecutionListingStatus::Running, None, None),
        )
        .with_questions(vec![new]);
        let outcome = store.commit(commit).await.unwrap();
        assert!(matches!(outcome, TransitionOutcome::Applied { .. }));
        let service = QuestionService::new(Arc::new(store.question_store()));
        Self {
            store,
            service,
            scope,
            id,
        }
    }

    async fn open(people: Option<Vec<Assignee>>) -> Self {
        Self::new(people, Duration::from_hours(1)).await
    }

    async fn answer(
        &self,
        caller: &QuestionCaller,
        answer: Answer,
    ) -> Result<QuestionView, QuestionServiceError> {
        self.service
            .answer(&self.scope, caller, self.id, answer, None)
            .await
    }

    /// How many commands wait for the run.
    async fn wakes(&self) -> usize {
        let queue = nebula_storage::InMemoryControlQueue::new(&self.store);
        queue.claim_pending(&[1; 16], 10).await.unwrap().len()
    }
}

/// Who may answer, and whether the list of one's own shows the question.
#[rstest]
#[case::a_named_person_needs_no_role(true, VIEWER, true, true)]
#[case::another_person_needs_to_be_an_admin(false, EDITOR, false, false)]
#[case::an_admin_answers_for_others(false, ADMIN, true, false)]
#[tokio::test]
async fn a_question_that_names_people(
    #[case] is_named: bool,
    #[case] role: WorkspaceRole,
    #[case] can_answer: bool,
    #[case] is_own: bool,
    #[values(true, false)] by_email: bool,
) {
    let ann = person(Some("Ann@Example.com"));
    let name = if by_email {
        Assignee::email("ann@example.com").unwrap()
    } else {
        Assignee::user(ann.id)
    };
    let run = Asked::open(Some(vec![name])).await;
    let caller = caller(
        if is_named {
            ann
        } else {
            person(Some("bob@example.com"))
        },
        role,
    );
    assert_who(&run, &caller, can_answer, is_own).await;
}

#[rstest]
#[case(VIEWER, false)]
#[case(RUNNER, true)]
#[case(ADMIN, true)]
#[tokio::test]
async fn a_question_that_names_nobody(#[case] role: WorkspaceRole, #[case] is_theirs: bool) {
    let run = Asked::open(None).await;
    assert_who(&run, &caller(person(None), role), is_theirs, is_theirs).await;
}

/// A service account may read questions, and no role lets it answer.
#[tokio::test]
async fn a_program_does_not_answer() {
    let run = Asked::open(None).await;
    let program = QuestionCaller {
        can_decide: true,
        person: None,
        role: ADMIN,
    };
    assert_who(&run, &program, false, false).await;
}

/// An address that nobody has proven to be theirs names nobody.
#[tokio::test]
async fn an_address_without_proof_does_not_count() {
    let run = Asked::open(Some(vec![Assignee::email("ann@example.com").unwrap()])).await;
    assert_who(&run, &caller(person(None), RUNNER), false, false).await;
}

async fn assert_who(run: &Asked, caller: &QuestionCaller, can_answer: bool, is_own: bool) {
    let read = run
        .service
        .get(&run.scope, caller, run.id)
        .await
        .expect("everybody who sees the run sees the question");
    assert_eq!(read.can_answer, can_answer, "{caller:?}");
    for (only_own, is_listed) in [(false, true), (true, is_own)] {
        let list = run
            .service
            .list(&run.scope, caller, OpenQuestionQuery::new(), only_own)
            .await
            .unwrap();
        assert_eq!(!list.items.is_empty(), is_listed, "{caller:?} {only_own}");
    }
    let answered = run.answer(caller, answer("yes", None)).await;
    match answered {
        Ok(view) => assert_eq!(view.status, QuestionStatus::Answered),
        Err(QuestionServiceError::NotAllowed) => assert!(!can_answer, "{caller:?}"),
        Err(error) => panic!("{caller:?}: {error:?}"),
    }
    assert_eq!(run.wakes().await, usize::from(can_answer));
}

#[tokio::test]
async fn the_answer_says_who_and_how() {
    let run = Asked::open(None).await;
    let ann = person(Some("Ann@Example.com"));
    let id = ann.id;
    let view = run
        .answer(&caller(ann, RUNNER), answer("no", Some("Not our invoice")))
        .await
        .unwrap();
    assert_eq!(view.status, QuestionStatus::Answered);
    assert!(!view.can_answer);
    let given = view.answer.expect("the answer is there");
    assert_eq!(given.choice, "no");
    assert_eq!(given.comment.as_deref(), Some("Not our invoice"));
    assert_eq!(given.user_id, id.to_string());
    assert_eq!(given.email.as_deref(), Some("ann@example.com"));
    assert_eq!(given.via, AnswerVia::Session);
}

#[rstest]
#[case::no_such_choice("maybe", None, InvalidAnswer::UnknownChoice)]
#[case::a_label_is_no_choice("Pay", None, InvalidAnswer::UnknownChoice)]
#[case::no_reason("no", None, InvalidAnswer::CommentMissing)]
#[case::a_blank_reason("no", Some(" \n"), InvalidAnswer::CommentMissing)]
#[case::a_nul("yes", Some("a\0b"), InvalidAnswer::NulCharacter)]
#[tokio::test]
async fn an_answer_has_to_fit(
    #[case] choice: &str,
    #[case] comment: Option<&str>,
    #[case] expected: InvalidAnswer,
) {
    let run = Asked::open(None).await;
    let runner = caller(person(None), RUNNER);
    let error = run.answer(&runner, answer(choice, comment)).await;
    assert!(
        matches!(error, Err(QuestionServiceError::Invalid(ref invalid)) if *invalid == expected),
        "{error:?}"
    );
    // The question is still there for a better answer.
    run.answer(&runner, answer("yes", None)).await.unwrap();
}

#[tokio::test]
async fn a_comment_has_a_limit() {
    let run = Asked::open(None).await;
    let runner = caller(person(None), RUNNER);
    let long = "я".repeat(MAX_ANSWER_COMMENT_BYTES / 2);
    let error = run
        .answer(&runner, answer("yes", Some(&format!("{long}!"))))
        .await;
    assert!(matches!(
        error,
        Err(QuestionServiceError::Invalid(InvalidAnswer::CommentTooLong))
    ));
    run.answer(&runner, answer("yes", Some(&long)))
        .await
        .unwrap();
}

/// A client that lost the response sends the answer again. Anybody else learns
/// whose answer counts.
#[tokio::test]
async fn the_first_answer_counts() {
    let run = Asked::open(None).await;
    let ann = caller(person(None), RUNNER);
    let bob = caller(person(None), RUNNER);
    run.answer(&ann, answer("yes", Some("fine"))).await.unwrap();
    let again = run.answer(&ann, answer("yes", Some("fine"))).await.unwrap();
    assert_eq!(again.status, QuestionStatus::Answered);

    let ann_id = ann.person.as_ref().unwrap().id.to_string();
    for (who, changed) in [
        (&ann, answer("yes", None)),
        (&ann, answer("no", Some("fine"))),
        (&bob, answer("yes", Some("fine"))),
        // It is late, whatever is wrong with it.
        (&bob, answer("maybe", None)),
    ] {
        let Err(QuestionServiceError::NotOpen(view)) = run.answer(who, changed).await else {
            panic!("the first answer counts");
        };
        assert_eq!(view.status, QuestionStatus::Answered);
        assert_eq!(view.answer.unwrap().user_id, ann_id);
    }
    assert_eq!(run.wakes().await, 1, "the run is told once");
}

/// The deadline holds before the run has noticed it.
#[tokio::test]
async fn an_answer_after_the_deadline_is_late() {
    let run = Asked::new(None, Duration::ZERO).await;
    let runner = caller(person(None), RUNNER);
    let seen = run
        .service
        .of_node(&run.scope, &runner, RUN, NODE)
        .await
        .unwrap();
    assert_eq!(seen.status, QuestionStatus::Expired);
    assert!(!seen.can_answer);
    let Err(QuestionServiceError::NotOpen(view)) = run.answer(&runner, answer("yes", None)).await
    else {
        panic!("the deadline has passed");
    };
    assert_eq!(view.status, QuestionStatus::Expired);
    assert_eq!(run.wakes().await, 0);
}

#[tokio::test]
async fn a_question_of_another_tenant_does_not_exist() {
    let run = Asked::open(None).await;
    let runner = caller(person(None), RUNNER);
    let other = Scope {
        workspace_id: "ws_2".to_owned(),
        ..run.scope.clone()
    };
    let read = run.service.get(&other, &runner, run.id).await;
    assert!(matches!(read, Err(QuestionServiceError::NotFound)));
    let answered = run
        .service
        .answer(&other, &runner, run.id, answer("yes", None), None)
        .await;
    assert!(matches!(answered, Err(QuestionServiceError::NotFound)));
}

/// What people wrote stays out of the logs.
#[tokio::test]
async fn debug_output_holds_no_text() {
    let run = Asked::open(Some(vec![Assignee::email("ann@example.com").unwrap()])).await;
    let ann = caller(person(Some("ann@example.com")), VIEWER);
    let given = answer("yes", Some("a private remark"));
    let shown = format!("{ann:?} {given:?}");
    let view = run.answer(&ann, given).await.unwrap();
    let shown = format!("{shown} {view:?} {:?}", view.answer);
    for text in ["ann@example.com", "private", "Pay?"] {
        assert!(!shown.contains(text), "{shown}");
    }
}

/// Asks for a cost centre and, if known, a day.
async fn asked_with_a_form() -> Asked {
    let form = FormDesign::new([
        DesignedField::new("cost_centre", "Cost centre", DesignedKind::Text).required(),
        DesignedField::new("pay_on", "Pay on", DesignedKind::Date),
    ]);
    let proposal = json!({"cost_centre": "4711", "pay_on": "soon"});
    Asked::with_form(None, Duration::from_hours(1), form, &proposal).await
}

fn filled_in(choice: &str, comment: Option<&str>, values: Value) -> Answer {
    let Value::Object(values) = values else {
        panic!("values are an object");
    };
    Answer {
        values,
        ..answer(choice, comment)
    }
}

#[tokio::test]
async fn a_form_is_filled_in_and_checked() {
    let asked = asked_with_a_form().await;
    let ann = caller(person(None), RUNNER);
    let seen = asked
        .service
        .get(&asked.scope, &ann, asked.id)
        .await
        .unwrap();
    assert_eq!(
        Value::from(seen.question.proposal.clone()),
        json!({"cost_centre": "4711"})
    );
    let form = seen.form().expect("a description").to_string();
    assert!(
        form.contains("Cost centre") && form.contains("pay_on"),
        "{form}"
    );

    let refused = |values| {
        let answer = filled_in("yes", None, values);
        let (asked, ann) = (&asked, &ann);
        async move {
            match asked.answer(ann, answer).await {
                Err(QuestionServiceError::Invalid(InvalidAnswer::InvalidValues(values))) => values
                    .into_iter()
                    .map(|value| (value.path, value.code))
                    .collect::<Vec<_>>(),
                other => panic!("the values do not fit: {other:?}"),
            }
        }
    };
    let one = |path: &str, code: &str| vec![(path.to_owned(), code.to_owned())];
    assert_eq!(refused(json!({})).await, one("/cost_centre", "required"));
    assert_eq!(
        refused(json!({"cost_centre": "1", "other": 1})).await,
        one("/other", "unknown_field")
    );
    assert_eq!(refused(json!({"pay_on": "soon"})).await.len(), 2);
    assert_eq!(
        refused(json!({"cost_centre": "a\0"})).await,
        one("/cost_centre", "nul_character")
    );
    assert_eq!(asked.wakes().await, 0);

    let good = || filled_in("yes", None, json!({"cost_centre": "42", "pay_on": ""}));
    let view = asked.answer(&ann, good()).await.unwrap();
    assert_eq!(
        Value::from(view.answer.unwrap().values),
        json!({"cost_centre": "42", "pay_on": null})
    );
    // The same again is the same answer, however the empty field is written.
    let again = filled_in("yes", None, json!({"cost_centre": "42", "pay_on": null}));
    asked.answer(&ann, again).await.unwrap();
    for other in [json!({"cost_centre": "43"}), json!({})] {
        assert!(matches!(
            asked.answer(&ann, filled_in("yes", None, other)).await,
            Err(QuestionServiceError::NotOpen(_))
        ));
    }
    assert_eq!(asked.wakes().await, 1);
}

#[tokio::test]
async fn a_refusal_needs_no_form() {
    let asked = asked_with_a_form().await;
    let ann = caller(person(None), RUNNER);
    let with_values = filled_in("no", Some("too much"), json!({"cost_centre": "42"}));
    assert!(matches!(
        asked.answer(&ann, with_values).await,
        Err(QuestionServiceError::Invalid(InvalidAnswer::ValuesNotTaken))
    ));
    let blank = json!({"cost_centre": null, "pay_on": null});
    let untouched = filled_in("no", Some("too much"), blank.clone());
    for same in [answer("no", Some("too much")), untouched] {
        let view = asked.answer(&ann, same).await.unwrap();
        assert_eq!(Value::from(view.answer.unwrap().values), blank);
    }
    assert_eq!(asked.wakes().await, 1);
}

/// The limit of a field is in characters, that of an answer in bytes.
#[tokio::test]
async fn an_answer_over_the_limit_is_refused() {
    let form = FormDesign::new(
        (0..20).map(|n| DesignedField::new(format!("f{n}"), "F", DesignedKind::LongText)),
    );
    let asked = Asked::with_form(None, Duration::from_hours(1), form, &Value::Null).await;
    let values: Map<_, _> = (0..20)
        .map(|n| (format!("f{n}"), Value::from("x".repeat(16_000))))
        .collect();
    let answer = filled_in("yes", None, values.into());
    assert!(matches!(
        asked.answer(&caller(person(None), RUNNER), answer).await,
        Err(QuestionServiceError::Invalid(InvalidAnswer::TooLarge))
    ));
}

/// The port of a choice is a key, so a stored answer always names one.
#[test]
fn a_stored_answer_reads_back() {
    let body = AnswerBody {
        choice: PortKey::new("yes").unwrap(),
        values: Map::new(),
        comment: None,
        email: None,
        via: AnswerVia::Pat,
    };
    let stored = question::encode_answer(&body).unwrap();
    assert_eq!(stored, json!({"choice": "yes", "via": "pat"}));
    assert!(AnswerBody::decode(&stored).is_some_and(|read| read == body));
}
