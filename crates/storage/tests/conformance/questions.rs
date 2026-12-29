//! Questions of waiting runs on every backend: a commit writes and closes them,
//! one answer wins and wakes the node, a deadline and an ending run refuse it.

use std::collections::BTreeSet;
use std::time::Duration;

use nebula_core::id::QuestionId;
use nebula_storage_port::dto::{
    AnswerOutcome, ControlCommand, NewQuestion, OpenQuestionQuery, QuestionAnswer,
    QuestionAudience, QuestionPageSize, QuestionRecipient, QuestionStatus, ResumeTarget,
};
use nebula_storage_port::store::ExecutionStore;
use nebula_storage_port::{
    ExecutionListing, ExecutionListingStatus as Status, FencingToken, MicrosInstant, Scope,
    StorageError, TransitionBatch, TransitionOutcome,
};
use serde_json::{Value, json};

use super::{Backend, scope_a, scope_b, seed_scope_and_workflow};

const WORKFLOW: &str = "wf_questions";

/// A run under lease, at the version of its last commit.
struct Run {
    id: String,
    scope: Scope,
    fencing: FencingToken,
    version: u64,
}

impl Run {
    async fn start(backend: &dyn Backend, scope: &Scope, workflow_id: &str, id: &str) -> Self {
        seed_scope_and_workflow(backend, scope, workflow_id).await;
        let store = backend.execution_store().await;
        store
            .create(scope, id, workflow_id, json!({}))
            .await
            .expect("create the run");
        let fencing = store
            .acquire_lease(scope, id, "questions", Duration::from_secs(30))
            .await
            .expect("lease the run")
            .expect("the lease of a new run is free");
        Self {
            id: id.to_owned(),
            scope: scope.clone(),
            fencing,
            version: 0,
        }
    }

    fn batch(&self, status: Status, questions: Vec<NewQuestion>) -> TransitionBatch {
        let finished = status.is_terminal().then(chrono::Utc::now);
        TransitionBatch::new(
            self.scope.clone(),
            &self.id,
            self.version,
            self.fencing,
            json!({"status": status.as_str()}),
            ExecutionListing::new(status, Some(chrono::Utc::now()), finished),
        )
        .with_questions(questions)
    }

    async fn commit(
        &mut self,
        store: &dyn ExecutionStore,
        status: Status,
        questions: Vec<NewQuestion>,
    ) -> Result<(), StorageError> {
        match store.commit(self.batch(status, questions)).await? {
            TransitionOutcome::Applied { new_version } => {
                self.version = new_version;
                Ok(())
            },
            other => panic!("the commit must apply, got {other:?}"),
        }
    }
}

fn seconds_from_now(seconds: i64) -> MicrosInstant {
    MicrosInstant::floor(chrono::Utc::now() + chrono::Duration::seconds(seconds))
}

fn named(names: &[&str]) -> QuestionAudience {
    QuestionAudience::Named(names.iter().map(|name| (*name).to_owned()).collect())
}

fn body() -> Value {
    json!({"question": "Pay the invoice?", "choices": [{"port": "yes", "label": "Да"}]})
}

fn question(id: QuestionId, node: &str, audience: QuestionAudience) -> NewQuestion {
    NewQuestion::new(
        id,
        node,
        body(),
        audience,
        seconds_from_now(0),
        Some(seconds_from_now(3600)),
    )
    .expect("the question can be stored")
}

fn answer(id: QuestionId, choice: &str, by: &str, message: u8) -> QuestionAnswer {
    QuestionAnswer::new(id, json!({"choice": choice}), by, [message; 16])
        .expect("the answer can be stored")
}

/// A question is there exactly when its commit applied, and a node has one open
/// question at most.
pub(crate) async fn assert_question_lands_with_its_commit(backend: &dyn Backend) {
    let name = backend.name();
    let store = backend.execution_store().await;
    let questions = backend.question_store().await;
    let scope = scope_a();
    let mut run = Run::start(backend, &scope, WORKFLOW, "exe_q_commit").await;

    let refused = QuestionId::new();
    let stale = Run {
        fencing: FencingToken::from_generation(run.fencing.generation() + 1),
        id: run.id.clone(),
        scope: scope.clone(),
        version: 0,
    };
    assert_eq!(
        store
            .commit(stale.batch(
                Status::Running,
                vec![question(refused, "ask", QuestionAudience::Anyone)]
            ))
            .await
            .expect("commit"),
        TransitionOutcome::FencedOut,
        "[{name}]"
    );
    assert_eq!(
        questions.get(&scope, refused).await.expect("get"),
        None,
        "[{name}] a refused commit asks nothing"
    );

    let id = QuestionId::new();
    let asked = question(id, "ask", named(&["usr_b", "usr_a"]));
    run.commit(store.as_ref(), Status::Running, vec![asked.clone()])
        .await
        .expect("park");
    let record = questions
        .get(&scope, id)
        .await
        .expect("get")
        .unwrap_or_else(|| panic!("[{name}] the question is stored"));
    assert_eq!(
        (
            record.id,
            record.execution_id.as_str(),
            record.workflow_id.as_str(),
            record.node_key.as_str(),
            &record.body,
            &record.audience,
            record.asked_at,
            record.expires_at,
            record.status,
            record.answer.as_ref(),
            record.settled_at,
        ),
        (
            id,
            "exe_q_commit",
            WORKFLOW,
            "ask",
            asked.body(),
            asked.audience(),
            asked.asked_at(),
            asked.expires_at(),
            QuestionStatus::Open,
            None,
            None,
        ),
        "[{name}]"
    );
    assert_eq!(record.scope, scope, "[{name}]");
    assert_eq!(
        questions
            .latest_of_node(&scope, "exe_q_commit", "ask")
            .await
            .expect("latest"),
        Some(record),
        "[{name}]"
    );
    assert_eq!(
        questions
            .latest_of_node(&scope, "exe_q_commit", "other")
            .await
            .expect("latest"),
        None,
        "[{name}]"
    );

    // The second open question of a node fails the whole commit.
    let second = QuestionId::new();
    let error = run
        .commit(
            store.as_ref(),
            Status::Paused,
            vec![question(second, "ask", QuestionAudience::Anyone)],
        )
        .await
        .expect_err("a node has one open question");
    assert!(
        matches!(
            error,
            StorageError::Duplicate {
                entity: "question",
                ..
            }
        ),
        "[{name}] {error:?}"
    );
    let stored = store
        .get(&scope, "exe_q_commit")
        .await
        .expect("get the run")
        .expect("the run exists");
    assert_eq!(
        (stored.version, stored.status),
        (run.version, Status::Running),
        "[{name}] nothing of the refused commit is stored"
    );
}

/// Of two answers one wins. It is stored with the one command that wakes the
/// node, and the other caller reads what won.
pub(crate) async fn assert_one_answer_wins_and_wakes_the_node(backend: &dyn Backend) {
    let name = backend.name();
    let store = backend.execution_store().await;
    let questions = backend.question_store().await;
    let scope = scope_a();
    let mut run = Run::start(backend, &scope, WORKFLOW, "exe_q_answer").await;
    let id = QuestionId::new();
    run.commit(
        store.as_ref(),
        Status::Paused,
        vec![question(id, "ask", QuestionAudience::Anyone)],
    )
    .await
    .expect("park");

    let (yes, no) = (
        answer(id, "yes", "usr_yes", 1).with_traceparent(Some("trace".into())),
        answer(id, "no", "usr_no", 2),
    );
    let (first, second) = tokio::join!(
        questions.answer(&scope, &yes),
        questions.answer(&scope, &no)
    );
    let (first, second) = (first.expect("answer"), second.expect("answer"));
    let (won, lost, by) = match (&first, &second) {
        (AnswerOutcome::Accepted(won), AnswerOutcome::NotOpen(lost)) => (won, lost, "usr_yes"),
        (AnswerOutcome::NotOpen(lost), AnswerOutcome::Accepted(won)) => (won, lost, "usr_no"),
        other => panic!("[{name}] exactly one answer wins, got {other:?}"),
    };
    assert_eq!(won, lost, "[{name}] the loser reads the answer that won");
    assert_eq!(won.status, QuestionStatus::Answered, "[{name}]");
    assert_eq!(
        won.answer
            .as_ref()
            .map(|answer| answer.answered_by.as_str()),
        Some(by),
        "[{name}]"
    );
    assert!(won.settled_at.is_some(), "[{name}]");
    assert_eq!(
        questions.get(&scope, id).await.expect("get").as_ref(),
        Some(won),
        "[{name}]"
    );
    // The deadline comes too late now.
    assert_eq!(
        questions
            .settle(&scope, id, seconds_from_now(7200))
            .await
            .expect("settle")
            .as_ref(),
        Some(won),
        "[{name}]"
    );

    let claimed = backend
        .worker_control_queue()
        .await
        .claim_pending(&[7; 16], 10)
        .await
        .expect("claim");
    assert_eq!(claimed.len(), 1, "[{name}] one answer, one command");
    let message = &claimed[0].msg;
    assert_eq!(message.command, ControlCommand::Resume, "[{name}]");
    assert_eq!(message.execution_id, "exe_q_answer", "[{name}]");
    assert_eq!(message.scope, scope, "[{name}]");
    assert_eq!(
        message.resume_target,
        Some(ResumeTarget::Question {
            question_id: id.to_string()
        }),
        "[{name}]"
    );
    assert_eq!(
        message.w3c_traceparent.as_deref(),
        (by == "usr_yes").then_some("trace"),
        "[{name}]"
    );

    // Answered, so the node may ask again.
    run.commit(
        store.as_ref(),
        Status::Paused,
        vec![question(QuestionId::new(), "ask", QuestionAudience::Anyone)],
    )
    .await
    .expect("a settled question does not stand in the way of the next one");
    assert_eq!(
        questions
            .answer(&scope, &answer(QuestionId::new(), "yes", "usr_yes", 3))
            .await
            .expect("answer"),
        AnswerOutcome::NotFound,
        "[{name}]"
    );
}

/// From the deadline on no answer is taken, also before the run notices.
pub(crate) async fn assert_deadline_refuses_the_answer(backend: &dyn Backend) {
    let name = backend.name();
    let store = backend.execution_store().await;
    let questions = backend.question_store().await;
    let scope = scope_a();
    let mut run = Run::start(backend, &scope, WORKFLOW, "exe_q_deadline").await;
    let (late, endless) = (QuestionId::new(), QuestionId::new());
    let deadline = seconds_from_now(-60);
    let ask = |id, node: &str, expires_at| {
        NewQuestion::new(
            id,
            node,
            body(),
            QuestionAudience::Anyone,
            seconds_from_now(-120),
            expires_at,
        )
        .expect("the question can be stored")
    };
    run.commit(
        store.as_ref(),
        Status::Paused,
        vec![
            ask(late, "late", Some(deadline)),
            ask(endless, "endless", None),
        ],
    )
    .await
    .expect("park");

    let open = questions
        .list_open(&scope, &OpenQuestionQuery::new())
        .await
        .expect("list");
    assert_eq!(
        open.items.iter().map(|item| item.id).collect::<Vec<_>>(),
        [endless],
        "[{name}] a question past its deadline is not open to anyone"
    );
    let outcome = questions
        .answer(&scope, &answer(late, "yes", "usr_a", 1))
        .await
        .expect("answer");
    assert!(
        matches!(&outcome, AnswerOutcome::PastDeadline(record)
            if record.status == QuestionStatus::Open),
        "[{name}] {outcome:?}"
    );

    let before = MicrosInstant::floor(deadline.to_datetime() - chrono::Duration::microseconds(1));
    let status = |record: Option<nebula_storage_port::dto::QuestionRecord>| {
        record.map(|record| (record.status, record.settled_at.is_some()))
    };
    for (now, expected) in [
        (before, (QuestionStatus::Open, false)),
        (deadline, (QuestionStatus::Expired, true)),
        (before, (QuestionStatus::Expired, true)),
    ] {
        assert_eq!(
            status(questions.settle(&scope, late, now).await.expect("settle")),
            Some(expected),
            "[{name}] at {now:?}"
        );
    }
    assert_eq!(
        status(
            questions
                .settle(&scope, endless, seconds_from_now(1_000_000))
                .await
                .expect("settle")
        ),
        Some((QuestionStatus::Open, false)),
        "[{name}] a question without a deadline does not expire"
    );
    let outcome = questions
        .answer(&scope, &answer(late, "yes", "usr_a", 1))
        .await
        .expect("answer");
    assert!(
        matches!(&outcome, AnswerOutcome::NotOpen(record)
            if record.status == QuestionStatus::Expired),
        "[{name}] {outcome:?}"
    );
}

/// A run that ends closes its open questions and keeps the answered ones; one
/// that is being cancelled takes no answer.
pub(crate) async fn assert_ending_run_takes_no_answer(backend: &dyn Backend) {
    let name = backend.name();
    let store = backend.execution_store().await;
    let questions = backend.question_store().await;
    let scope = scope_a();
    let mut run = Run::start(backend, &scope, WORKFLOW, "exe_q_ending").await;
    let mut other = Run::start(backend, &scope, WORKFLOW, "exe_q_beside").await;
    let (answered, open, beside) = (QuestionId::new(), QuestionId::new(), QuestionId::new());
    run.commit(
        store.as_ref(),
        Status::Paused,
        vec![
            question(answered, "first", QuestionAudience::Anyone),
            question(open, "second", QuestionAudience::Anyone),
        ],
    )
    .await
    .expect("park");
    other
        .commit(
            store.as_ref(),
            Status::Paused,
            vec![question(beside, "ask", QuestionAudience::Anyone)],
        )
        .await
        .expect("park");
    assert!(matches!(
        questions
            .answer(&scope, &answer(answered, "yes", "usr_a", 1))
            .await
            .expect("answer"),
        AnswerOutcome::Accepted(_)
    ));

    assert!(
        store
            .request_cancel(&scope, "exe_q_ending")
            .await
            .expect("cancel")
    );
    let outcome = questions
        .answer(&scope, &answer(open, "yes", "usr_a", 2))
        .await
        .expect("answer");
    assert!(
        matches!(&outcome, AnswerOutcome::RunEnding(record) if record.id == open),
        "[{name}] {outcome:?}"
    );
    let outcome = questions
        .answer(&scope, &answer(answered, "yes", "usr_a", 3))
        .await
        .expect("answer");
    assert!(
        matches!(&outcome, AnswerOutcome::NotOpen(record) if record.id == answered),
        "[{name}] what became of the question comes before what becomes of the run: {outcome:?}"
    );
    let listed = questions
        .list_open(&scope, &OpenQuestionQuery::new())
        .await
        .expect("list");
    assert_eq!(
        listed.items.iter().map(|item| item.id).collect::<Vec<_>>(),
        [beside],
        "[{name}] the questions of a run on its way out are not offered"
    );
    for (id, node, ends) in [(open, "second", true), (beside, "ask", false)] {
        let run = if ends { "exe_q_ending" } else { "exe_q_beside" };
        let by_id = questions.get(&scope, id).await.expect("get");
        let by_node = questions
            .latest_of_node(&scope, run, node)
            .await
            .expect("get");
        for record in [by_id, by_node] {
            let record = record.expect("the question exists");
            assert_eq!(
                (record.status, record.run_ends),
                (QuestionStatus::Open, ends),
                "[{name}] {node}"
            );
        }
    }

    run.commit(store.as_ref(), Status::Cancelled, Vec::new())
        .await
        .expect("end the run");
    for (id, expected) in [
        (answered, QuestionStatus::Answered),
        (open, QuestionStatus::Closed),
        (beside, QuestionStatus::Open),
    ] {
        let record = questions
            .get(&scope, id)
            .await
            .expect("get")
            .expect("the question is kept with its run");
        assert_eq!(
            (record.status, record.settled_at.is_some()),
            (expected, expected != QuestionStatus::Open),
            "[{name}]"
        );
    }
}

/// An answer and the end of its run lock the same two rows. Neither may fail
/// for that, however they meet.
pub(crate) async fn assert_answer_races_the_end_of_the_run(backend: &dyn Backend) {
    let name = backend.name();
    let store = backend.execution_store().await;
    let questions = backend.question_store().await;
    let scope = scope_a();
    for round in 0..20_u8 {
        let mut run = Run::start(backend, &scope, WORKFLOW, &format!("exe_q_race_{round}")).await;
        let id = QuestionId::new();
        run.commit(
            store.as_ref(),
            Status::Paused,
            vec![question(id, "ask", QuestionAudience::Anyone)],
        )
        .await
        .expect("park");
        let theirs = answer(id, "yes", "usr_a", round + 1);
        let (answered, ended) = tokio::join!(
            questions.answer(&scope, &theirs),
            store.commit(run.batch(Status::Cancelled, Vec::new()))
        );
        assert!(
            matches!(ended, Ok(TransitionOutcome::Applied { .. })),
            "[{name}] round {round}: {ended:?}"
        );
        let status = questions
            .get(&scope, id)
            .await
            .expect("get")
            .expect("the question is kept")
            .status;
        match answered {
            Ok(AnswerOutcome::Accepted(_)) => assert_eq!(status, QuestionStatus::Answered),
            Ok(AnswerOutcome::NotOpen(_)) => assert_eq!(status, QuestionStatus::Closed),
            other => panic!("[{name}] round {round}: {other:?}"),
        }
    }
}

/// The open list is newest first, pages without gaps through equal instants and
/// filters by workflow, run and person.
pub(crate) async fn assert_open_questions_filter_and_page(backend: &dyn Backend) {
    let name = backend.name();
    let store = backend.execution_store().await;
    let questions = backend.question_store().await;
    let scope = scope_a();
    let mut run = Run::start(backend, &scope, WORKFLOW, "exe_q_list").await;
    let mut other = Run::start(backend, &scope, "wf_questions_2", "exe_q_list_2").await;
    let asked_at = seconds_from_now(-10);
    let ask = |node: &str, audience| {
        let id = QuestionId::new();
        let question = NewQuestion::new(
            id,
            node,
            body(),
            audience,
            asked_at,
            Some(seconds_from_now(600)),
        )
        .expect("the question can be stored");
        (id, question)
    };
    let (anyone, q1) = ask("anyone", QuestionAudience::Anyone);
    let (ann, q2) = ask("ann", named(&["usr_ann", "bob@example.com"]));
    let (nobody, q3) = ask("nobody", QuestionAudience::Named(BTreeSet::new()));
    run.commit(store.as_ref(), Status::Paused, vec![q1, q2, q3])
        .await
        .expect("park");
    let (elsewhere, q4) = ask("ask", named(&["usr_carl"]));
    other
        .commit(store.as_ref(), Status::Paused, vec![q4])
        .await
        .expect("park");

    let newest_first = |ids: &[QuestionId]| {
        let mut ids = ids.to_vec();
        ids.sort_by_key(|id| std::cmp::Reverse(id.to_string()));
        ids
    };
    let recipient = |names: &[&str], unrestricted| QuestionRecipient {
        names: names.iter().map(|name| (*name).to_owned()).collect(),
        unrestricted,
    };
    let all = OpenQuestionQuery::new;
    for (what, query, expected) in [
        ("all", all(), vec![anyone, ann, nobody, elsewhere]),
        (
            "workflow",
            all().with_workflow("wf_questions_2"),
            vec![elsewhere],
        ),
        (
            "run",
            all().with_execution("exe_q_list"),
            vec![anyone, ann, nobody],
        ),
        (
            "one name of two",
            all().with_recipient(recipient(&["usr_bob", "bob@example.com"], false)),
            vec![ann],
        ),
        (
            "also those that name nobody",
            all().with_recipient(recipient(&["usr_ann"], true)),
            vec![anyone, ann],
        ),
        (
            "nothing for a stranger",
            all().with_recipient(recipient(&[], false)),
            vec![],
        ),
    ] {
        let page = questions.list_open(&scope, &query).await.expect("list");
        assert_eq!(
            page.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            newest_first(&expected),
            "[{name}] {what}"
        );
        assert_eq!(page.next_cursor, None, "[{name}] {what}");
    }

    let mut paged = Vec::new();
    let mut query = all().with_page_size(QuestionPageSize::new(1).expect("a valid size"));
    loop {
        let page = questions.list_open(&scope, &query).await.expect("list");
        assert_eq!(page.items.len(), 1, "[{name}]");
        paged.extend(page.items.iter().map(|item| item.id));
        match page.next_cursor {
            Some(cursor) => query = query.with_cursor(cursor),
            None => break,
        }
    }
    assert_eq!(
        paged,
        newest_first(&[anyone, ann, nobody, elsewhere]),
        "[{name}] equal instants are ordered by id"
    );
}

/// A question does not exist for another tenant, and goes with its run.
pub(crate) async fn assert_questions_are_scoped_and_purged(backend: &dyn Backend) {
    let name = backend.name();
    let store = backend.execution_store().await;
    let questions = backend.question_store().await;
    let (scope, foreign) = (scope_a(), scope_b());
    let mut run = Run::start(backend, &scope, WORKFLOW, "exe_q_scope").await;
    let id = QuestionId::new();
    run.commit(
        store.as_ref(),
        Status::Paused,
        vec![question(id, "ask", named(&["usr_a"]))],
    )
    .await
    .expect("park");

    assert_eq!(questions.get(&foreign, id).await.expect("get"), None);
    assert_eq!(
        questions
            .latest_of_node(&foreign, "exe_q_scope", "ask")
            .await
            .expect("latest"),
        None
    );
    assert!(
        questions
            .list_open(&foreign, &OpenQuestionQuery::new())
            .await
            .expect("list")
            .items
            .is_empty(),
        "[{name}]"
    );
    assert_eq!(
        questions
            .answer(&foreign, &answer(id, "yes", "usr_a", 1))
            .await
            .expect("answer"),
        AnswerOutcome::NotFound,
        "[{name}]"
    );
    assert_eq!(
        questions
            .settle(&foreign, id, seconds_from_now(7200))
            .await
            .expect("settle"),
        None,
        "[{name}]"
    );
    assert_eq!(
        questions
            .get(&scope, id)
            .await
            .expect("get")
            .map(|record| record.status),
        Some(QuestionStatus::Open),
        "[{name}] nothing of another tenant changed it"
    );

    run.commit(store.as_ref(), Status::Completed, Vec::new())
        .await
        .expect("end the run");
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(
        backend
            .execution_retention()
            .await
            .delete_finished_executions(Duration::ZERO, 10)
            .await
            .expect("purge"),
        1,
        "[{name}]"
    );
    assert_eq!(
        questions.get(&scope, id).await.expect("get"),
        None,
        "[{name}] the question goes with its run"
    );
}
