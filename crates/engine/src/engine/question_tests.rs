//! A node asks a person a question, and the run goes on by what became of it.

use nebula_action::{
    ActionOutput, OutputPort, Question, QuestionChoice, QuestionError, result::WaitCondition,
};
use nebula_metrics::naming::{NEBULA_ENGINE_QUESTIONS_TOTAL, question_outcome};
use nebula_schema::{DesignedField, DesignedKind, FormDesign};
use nebula_storage_port::{
    dto::{
        AnswerOutcome, MicrosInstant, OpenQuestionQuery, QuestionAnswer, QuestionPage,
        QuestionRecord, QuestionStatus,
    },
    ids::QuestionId,
    store::QuestionStore,
};
use serde_json::json;

use super::{wait_release_tests::ShiftedClock, *};
use crate::question::{AnswerBody, AnswerVia};

const HOUR: Duration = Duration::from_hours(1);
const TEXT: &str = "Pay the invoice?";

/// Asks once, and hands on what it got.
struct Ask {
    deadline: Option<Duration>,
    choices: Vec<QuestionChoice>,
    calls: Arc<AtomicU32>,
}

impl Action for Ask {
    const KEY: &'static str = "test.ask";
    type Input = serde_json::Value;
    type Output = serde_json::Value;

    fn metadata() -> ActionMetadata {
        ActionMetadata::new(nebula_action::metadata_name!("Ask"), "asks a person")
            .with_effect_contract(nebula_action::effect::ActionEffectContract::ReadOnly)
            .with_outputs(
                [port_key!("yes"), port_key!("no"), port_key!("no_answer")]
                    .map(OutputPort::flow)
                    .into(),
            )
    }

    fn dependencies() -> &'static Dependencies {
        EchoHandler::dependencies()
    }
}

impl StatelessAction for Ask {
    async fn execute(
        &self,
        _: Self::Input,
        _: &(impl nebula_action::ActionContext + ?Sized),
    ) -> Result<ActionResult<Self::Output>, ActionError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ActionResult::Wait {
            condition: WaitCondition::Question(Box::new(
                Question::new(TEXT, self.choices.clone()).with_form(
                    FormDesign::new([DesignedField::new(
                        "cost_centre",
                        "Cost centre",
                        DesignedKind::Text,
                    )]),
                    &json!(null),
                ),
            )),
            timeout: self.deadline,
            partial_output: Some(ActionOutput::Value(json!({"invoice": 17}))),
        })
    }
}

/// Counts its calls, and takes until the gate opens if there is one.
struct Follow<const N: usize> {
    calls: Arc<AtomicU32>,
    gate: Option<Arc<Notify>>,
}

macro_rules! follow {
    ($n:literal, $key:literal) => {
        impl Action for Follow<$n> {
            const KEY: &'static str = $key;
            type Input = serde_json::Value;
            type Output = serde_json::Value;

            fn metadata() -> ActionMetadata {
                ActionMetadata::new(nebula_action::metadata_name!("Follow"), "comes after")
                    .with_effect_contract(nebula_action::effect::ActionEffectContract::ReadOnly)
            }

            fn dependencies() -> &'static Dependencies {
                EchoHandler::dependencies()
            }
        }

        impl StatelessAction for Follow<$n> {
            async fn execute(
                &self,
                input: Self::Input,
                _: &(impl nebula_action::ActionContext + ?Sized),
            ) -> Result<ActionResult<Self::Output>, ActionError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if let Some(gate) = &self.gate {
                    gate.notified().await;
                }
                Ok(ActionResult::success(input))
            }
        }
    };
}
follow!(0, "test.after_yes");
follow!(1, "test.after_no");
follow!(2, "test.after_nobody");
follow!(3, "test.beside");

/// A question store whose first reads for a node fail.
#[derive(Clone)]
struct Unreachable {
    inner: Arc<dyn QuestionStore>,
    failures: Arc<AtomicU32>,
}

#[async_trait::async_trait]
impl QuestionStore for Unreachable {
    async fn get(
        &self,
        scope: &Scope,
        id: QuestionId,
    ) -> Result<Option<QuestionRecord>, StorageError> {
        self.inner.get(scope, id).await
    }

    async fn latest_of_node(
        &self,
        scope: &Scope,
        execution_id: &str,
        node_key: &str,
    ) -> Result<Option<QuestionRecord>, StorageError> {
        self.inner
            .latest_of_node(scope, execution_id, node_key)
            .await
    }

    async fn list_open(
        &self,
        scope: &Scope,
        query: &OpenQuestionQuery,
    ) -> Result<QuestionPage, StorageError> {
        self.inner.list_open(scope, query).await
    }

    async fn answer(
        &self,
        scope: &Scope,
        answer: &QuestionAnswer,
    ) -> Result<AnswerOutcome, StorageError> {
        self.inner.answer(scope, answer).await
    }

    async fn settle(
        &self,
        scope: &Scope,
        id: QuestionId,
        now: MicrosInstant,
    ) -> Result<Option<QuestionRecord>, StorageError> {
        let left = self
            .failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            });
        if left.is_ok() {
            return Err(StorageError::Connection("the database restarts".to_owned()));
        }
        self.inner.settle(scope, id, now).await
    }
}

/// The run `ask -> yes | no | nobody`, with a node beside it that needs nobody.
struct Scenario {
    stores: TestStores,
    clock: ShiftedClock,
    metrics: MetricsRegistry,
    engine: Arc<WorkflowEngine>,
    execution_id: ExecutionId,
    asked: Arc<AtomicU32>,
    /// Calls after `yes`, after `no`, after the deadline, and beside.
    calls: [Arc<AtomicU32>; 4],
}

/// What a scenario differs in from the usual one.
struct Setup {
    deadline: Option<Duration>,
    choices: Vec<QuestionChoice>,
    is_deadline_connected: bool,
    beside: Option<Arc<Notify>>,
    /// Whether a node reads the error of `ask`, and another one that comes
    /// after `beside` reads the outputs of the run before that.
    is_error_read: bool,
    failing_reads: u32,
    max_output_bytes: Option<u64>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            deadline: Some(HOUR),
            choices: vec![
                QuestionChoice::new(port_key!("yes"), "Pay"),
                QuestionChoice::new(port_key!("no"), "Do not pay"),
            ],
            is_deadline_connected: true,
            beside: None,
            is_error_read: false,
            failing_reads: 0,
            max_output_bytes: None,
        }
    }
}

impl Scenario {
    async fn new(setup: Setup) -> Self {
        let clock = ShiftedClock::default();
        let store = nebula_storage::InMemoryExecutionStore::with_clock(Arc::new(clock.clone()));
        let stores = TestStores::with_execution(Arc::new(store));
        let registry = Arc::new(ActionRegistry::new());
        let asked = Arc::new(AtomicU32::new(0));
        let calls: [Arc<AtomicU32>; 4] = std::array::from_fn(|_| Arc::default());
        registry
            .register_stateless_instance(Ask {
                deadline: setup.deadline,
                choices: setup.choices,
                calls: Arc::clone(&asked),
            })
            .unwrap();
        registry
            .register_stateless_instance(Follow::<0> {
                calls: Arc::clone(&calls[0]),
                gate: None,
            })
            .unwrap();
        registry
            .register_stateless_instance(Follow::<1> {
                calls: Arc::clone(&calls[1]),
                gate: None,
            })
            .unwrap();
        registry
            .register_stateless_instance(Follow::<2> {
                calls: Arc::clone(&calls[2]),
                gate: None,
            })
            .unwrap();
        registry
            .register_stateless_instance(Follow::<3> {
                calls: Arc::clone(&calls[3]),
                gate: setup.beside.clone(),
            })
            .unwrap();

        let node =
            |key: NodeKey, action: &str| NodeDefinition::new(key, "Node", "test", action).unwrap();
        let after = |port: PortKey, key: NodeKey| {
            Connection::new(node_key!("ask"), key).with_from_port(port)
        };
        let mut nodes = vec![
            node(node_key!("ask"), "test.ask"),
            node(node_key!("yes"), "test.after_yes"),
            node(node_key!("no"), "test.after_no"),
        ];
        let mut connections = vec![
            after(port_key!("yes"), node_key!("yes")),
            after(port_key!("no"), node_key!("no")),
        ];
        if setup.is_deadline_connected {
            nodes.push(node(node_key!("nobody"), "test.after_nobody"));
            connections.push(after(port_key!("no_answer"), node_key!("nobody")));
        }
        if setup.beside.is_some() {
            nodes.push(node(node_key!("beside"), "test.beside"));
        }
        if setup.is_error_read {
            nodes.push(
                node(node_key!("reads"), "test.beside").with_expression("run", "$execution.id"),
            );
            connections.push(Connection::new(node_key!("beside"), node_key!("reads")));
            nodes.push(
                node(node_key!("handler"), "test.after_nobody")
                    .with_expression("error", "$node.ask.error"),
            );
            connections.push(after(port_key!("error"), node_key!("handler")));
        }
        let workflow = make_workflow(nodes, connections);

        let (engine, metrics) = make_engine(registry);
        let budget = ExecutionBudget {
            max_output_bytes: setup.max_output_bytes,
            ..ExecutionBudget::default()
        };
        let (engine, execution_id) = stores
            .accepted_engine_fixture(
                engine
                    .with_clock(Arc::new(clock.clone()))
                    .with_wait_release(Duration::from_secs(5)),
                &workflow,
                json!(null),
                budget,
            )
            .await;
        let mut execution_stores = stores.execution_stores();
        execution_stores.questions = Arc::new(Unreachable {
            inner: Arc::clone(&execution_stores.questions),
            failures: Arc::new(AtomicU32::new(setup.failing_reads)),
        });
        Self {
            engine: Arc::new(engine.with_execution_stores(execution_stores)),
            stores,
            clock,
            metrics,
            execution_id,
            asked,
            calls,
        }
    }

    async fn drive(&self) -> ExecutionResult {
        let scope = crate::store_seam::single_tenant_scope();
        let turn = self.engine.resume_execution(&scope, self.execution_id);
        tokio::time::timeout(Duration::from_secs(10), turn)
            .await
            .expect("the turn ends")
            .unwrap()
    }

    async fn state(&self) -> serde_json::Value {
        self.stores
            .get_state(self.execution_id)
            .await
            .unwrap()
            .unwrap()
            .1
    }

    async fn question(&self) -> QuestionRecord {
        self.stores
            .execution
            .question_store()
            .latest_of_node(
                &crate::store_seam::single_tenant_scope(),
                &self.execution_id.to_string(),
                "ask",
            )
            .await
            .unwrap()
            .expect("the node has asked")
    }

    /// Store an answer. The command that wakes the node is queued with it, and
    /// nobody takes it from the queue here.
    async fn answer(&self, choice: PortKey, comment: Option<&str>) -> ResumeTarget {
        let id = self.question().await.id;
        let body = AnswerBody {
            choice,
            values: serde_json::Map::from_iter([("cost_centre".to_owned(), json!("4711"))]),
            comment: comment.map(str::to_owned),
            email: Some("ann@example.com".to_owned()),
            via: AnswerVia::Session,
        };
        let answer = QuestionAnswer::new(
            id,
            serde_json::to_value(body).unwrap(),
            "usr_ann".to_owned(),
            [7; 16],
        )
        .unwrap();
        let outcome = self
            .stores
            .execution
            .question_store()
            .answer(&crate::store_seam::single_tenant_scope(), &answer)
            .await
            .unwrap();
        assert!(matches!(outcome, AnswerOutcome::Accepted(_)), "{outcome:?}");
        ResumeTarget::Question {
            question_id: id.to_string(),
        }
    }

    /// Hand the command of an answer to a run that nobody drives.
    async fn wake(&self, target: &ResumeTarget) {
        self.engine
            .satisfy_signal_waits(
                &crate::store_seam::single_tenant_scope(),
                self.execution_id,
                Some(target),
            )
            .await
            .unwrap();
    }

    fn calls(&self) -> [u32; 4] {
        self.calls
            .each_ref()
            .map(|calls| calls.load(Ordering::SeqCst))
    }

    /// Counted questions: asked, answered, expired, lost.
    fn counted(&self) -> [u64; 4] {
        [
            question_outcome::ASKED,
            question_outcome::ANSWERED,
            question_outcome::EXPIRED,
            question_outcome::LOST,
        ]
        .map(|outcome| {
            let labels = self.metrics.interner().single("outcome", outcome);
            self.metrics
                .counter_labeled(NEBULA_ENGINE_QUESTIONS_TOTAL, &labels)
                .unwrap()
                .get()
        })
    }

    async fn output(&self) -> serde_json::Value {
        let state: ExecutionState = serde_json::from_str(&self.state().await.to_string()).unwrap();
        inspect_execution_outputs(&state)
            .unwrap()
            .remove(&node_key!("ask"))
            .and_then(|output| output.as_value().cloned())
            .expect("the node has an output")
    }

    async fn node(&self, key: &str) -> serde_json::Value {
        self.state().await["node_states"][key].clone()
    }
}

#[tokio::test]
async fn the_answer_chooses_the_port() {
    let run = Scenario::new(Setup::default()).await;
    assert_eq!(run.drive().await.status, ExecutionStatus::Paused);
    let question = run.question().await;
    assert_eq!(question.status, QuestionStatus::Open);
    assert_eq!(question.body["text"], TEXT);
    let waiting = run.state().await;
    assert!(
        !waiting.to_string().contains(TEXT),
        "the run does not keep a second copy of the question: {waiting}"
    );
    assert_eq!(run.output().await, json!({"invoice": 17}));
    assert_eq!(run.counted(), [1, 0, 0, 0]);

    let target = run.answer(port_key!("no"), Some("too much")).await;
    run.wake(&target).await;

    assert_eq!(run.drive().await.status, ExecutionStatus::Completed);
    assert_eq!(run.calls(), [0, 1, 0, 0]);
    assert_eq!(
        run.asked.load(Ordering::SeqCst),
        1,
        "it is not called again"
    );
    let settled = run.question().await;
    let mut output = run.output().await;
    let answered_at = output["answered_at"].take();
    assert_eq!(
        answered_at
            .as_str()
            .and_then(|at| at.parse::<DateTime<Utc>>().ok())
            .map(|at| at.timestamp_millis()),
        settled
            .settled_at
            .map(|at| at.to_datetime().timestamp_millis()),
    );
    assert_eq!(
        output,
        json!({
            "data": {"invoice": 17},
            "question_id": question.id.to_string(),
            "choice": "no",
            "values": {"cost_centre": "4711"},
            "comment": "too much",
            "answered_by": {"id": "usr_ann", "email": "ann@example.com"},
            "answered_at": null,
        })
    );
    // What the next node reads is the same object.
    let next = run
        .stores
        .load_node_output(run.execution_id, node_key!("no"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next["choice"], "no");
    assert_eq!(run.counted(), [1, 1, 0, 0]);
}

#[tokio::test]
async fn nobody_answers_in_time() {
    let run = Scenario::new(Setup::default()).await;
    assert_eq!(run.drive().await.status, ExecutionStatus::Paused);
    run.clock.advance(HOUR);

    assert_eq!(run.drive().await.status, ExecutionStatus::Completed);
    assert_eq!(run.calls(), [0, 0, 1, 0]);
    assert_eq!(run.counted(), [1, 0, 1, 0]);
    let question = run.question().await;
    assert_eq!(question.status, QuestionStatus::Expired);
    assert_eq!(
        run.output().await,
        json!({
            "data": {"invoice": 17},
            "question_id": question.id.to_string(),
            "choice": null,
            "values": {"cost_centre": null},
            "comment": null,
            "answered_by": null,
            "answered_at": null,
        })
    );
}

/// A forgotten deadline must not look like an answer.
#[tokio::test]
async fn a_deadline_that_leads_nowhere_fails_the_run() {
    let run = Scenario::new(Setup {
        is_deadline_connected: false,
        ..Setup::default()
    })
    .await;
    assert_eq!(run.drive().await.status, ExecutionStatus::Paused);
    run.clock.advance(HOUR);

    assert_eq!(run.drive().await.status, ExecutionStatus::Failed);
    assert_eq!(run.calls(), [0, 0, 0, 0]);
    assert_eq!(
        run.node("ask").await["error_message"]["code"],
        "RUNTIME:QUESTION_NOT_ANSWERED"
    );
    assert_eq!(run.question().await.status, QuestionStatus::Expired);
    assert_eq!(run.counted(), [1, 0, 1, 0]);
}

/// The answer is stored before anybody wakes the node, so losing the wake costs
/// time and not the answer.
#[tokio::test]
async fn the_deadline_finds_an_answer_whose_wake_was_lost() {
    let run = Scenario::new(Setup::default()).await;
    assert_eq!(run.drive().await.status, ExecutionStatus::Paused);
    run.answer(port_key!("yes"), None).await;
    run.clock.advance(HOUR);

    assert_eq!(run.drive().await.status, ExecutionStatus::Completed);
    assert_eq!(run.calls(), [1, 0, 0, 0]);
    let output = run.output().await;
    assert_eq!(output["choice"], "yes");
    assert_eq!(output["comment"], json!(null));
}

/// A question that is settled when its turn is lost is settled the same way in
/// the next one.
#[tokio::test]
async fn a_settled_question_survives_a_lost_turn() {
    let run = Scenario::new(Setup::default()).await;
    assert_eq!(run.drive().await.status, ExecutionStatus::Paused);
    run.clock.advance(HOUR);
    let scope = crate::store_seam::single_tenant_scope();
    let store = run.stores.execution.question_store();
    let id = run.question().await.id;
    let now = MicrosInstant::floor(run.clock.now());
    let first = store.settle(&scope, id, now).await.unwrap().unwrap();
    assert_eq!(first.status, QuestionStatus::Expired);

    assert_eq!(run.drive().await.status, ExecutionStatus::Completed);
    assert_eq!(run.calls(), [0, 0, 1, 0]);
}

/// The database may be away for a moment when the node wakes. The run waits for
/// it and does not lose the answer.
#[tokio::test]
async fn a_store_that_is_away_is_asked_again() {
    let run = Scenario::new(Setup {
        failing_reads: 1,
        ..Setup::default()
    })
    .await;
    assert_eq!(run.drive().await.status, ExecutionStatus::Paused);
    let target = run.answer(port_key!("yes"), None).await;
    run.wake(&target).await;

    assert_eq!(run.drive().await.status, ExecutionStatus::Completed);
    assert_eq!(run.calls(), [1, 0, 0, 0]);
}

/// A run that works on something else takes the answer without a new turn.
#[tokio::test]
async fn an_answer_reaches_a_run_that_is_busy() {
    let gate = Arc::new(Notify::new());
    let run = Arc::new(
        Scenario::new(Setup {
            beside: Some(Arc::clone(&gate)),
            ..Setup::default()
        })
        .await,
    );
    let turn = tokio::spawn({
        let run = Arc::clone(&run);
        async move { run.drive().await.status }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while run.node("ask").await["state"] != "waiting" || run.calls()[3] == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the node asks while the other one works");

    let target = run.answer(port_key!("yes"), None).await;
    let outcome = run.engine.resume_live(run.execution_id, Some(target)).await;
    assert!(
        matches!(
            outcome,
            ResumeDelivery::Acked(ResumeOutcome::Armed { count: 1 })
        ),
        "{outcome:?}"
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while run.calls()[0] == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the node after the choice runs beside the other one");
    gate.notify_one();

    assert_eq!(turn.await.unwrap(), ExecutionStatus::Completed);
    assert_eq!(run.calls(), [1, 0, 0, 1]);
}

/// Expressions of a turn share what they read. The error of an unanswered
/// question takes the place of what the node had while it waited there too.
#[tokio::test]
async fn an_expression_reads_the_error_of_an_unanswered_question() {
    let gate = Arc::new(Notify::new());
    let run = Arc::new(
        Scenario::new(Setup {
            deadline: Some(Duration::from_secs(1)),
            is_deadline_connected: false,
            beside: Some(Arc::clone(&gate)),
            is_error_read: true,
            ..Setup::default()
        })
        .await,
    );
    let turn = tokio::spawn({
        let run = Arc::clone(&run);
        async move { run.drive().await.status }
    });
    let until = |what: &'static str, is_met: Box<dyn Fn(&Scenario) -> bool + Send>| {
        let run = Arc::clone(&run);
        async move {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !is_met(&run) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect(what);
        }
    };
    until("the node asks", Box::new(|run| run.counted()[0] == 1)).await;
    gate.notify_one();
    until(
        "a node reads the outputs",
        Box::new(|run| run.calls()[3] == 2),
    )
    .await;
    until("the error is handled", Box::new(|run| run.calls()[2] == 1)).await;
    gate.notify_one();

    assert_eq!(turn.await.unwrap(), ExecutionStatus::Completed);
    let state: ExecutionState = serde_json::from_str(&run.state().await.to_string()).unwrap();
    let outputs = inspect_execution_outputs(&state).unwrap();
    let error = &outputs[&node_key!("handler")].as_value().unwrap()["error"];
    assert!(
        error
            .as_str()
            .is_some_and(|error| error.starts_with("RUNTIME:QUESTION_NOT_ANSWERED")),
        "{error}"
    );
}

/// Without a deadline the question stays open as long as the run may live.
#[tokio::test]
async fn a_question_without_a_deadline_only_waits_for_its_answer() {
    let run = Scenario::new(Setup {
        deadline: None,
        ..Setup::default()
    })
    .await;
    assert_eq!(run.drive().await.status, ExecutionStatus::Paused);
    assert_eq!(run.question().await.expires_at, None);
    run.clock.advance(HOUR);
    assert_eq!(run.drive().await.status, ExecutionStatus::Paused);

    let target = run.answer(port_key!("yes"), None).await;
    run.wake(&target).await;
    assert_eq!(run.drive().await.status, ExecutionStatus::Completed);
    assert_eq!(run.calls(), [1, 0, 0, 0]);
}

/// The engine does not park a node whose question cannot be answered.
#[tokio::test]
async fn a_question_that_nobody_can_answer_is_not_asked() {
    let twice = QuestionChoice::new(port_key!("yes"), "Pay");
    let run = Scenario::new(Setup {
        choices: vec![twice.clone(), twice],
        ..Setup::default()
    })
    .await;

    assert_eq!(run.drive().await.status, ExecutionStatus::Failed);
    let error = run.node("ask").await["error_message"].clone();
    assert_eq!(error["code"], "RUNTIME:INVALID_QUESTION");
    let why = QuestionError::DuplicatePort(port_key!("yes")).to_string();
    assert!(error.to_string().contains(&why), "{error}");
    let open = run
        .stores
        .execution
        .question_store()
        .list_open(
            &crate::store_seam::single_tenant_scope(),
            &OpenQuestionQuery::default(),
        )
        .await
        .unwrap();
    assert!(open.items.is_empty());
}

/// An answer counts against the output budget like any output. It fails its
/// node once and does not come back with every turn. The state of the run has to
/// fit as well, which is a little more than its outputs.
#[rstest::rstest]
#[case::the_output(2_000)]
#[case::only_the_state(1_750)]
#[tokio::test]
async fn an_answer_over_the_output_budget_fails_its_node(#[case] comment_bytes: usize) {
    let run = Scenario::new(Setup {
        max_output_bytes: Some(2_000),
        ..Setup::default()
    })
    .await;
    assert_eq!(run.drive().await.status, ExecutionStatus::Paused);
    let target = run
        .answer(port_key!("yes"), Some(&"x".repeat(comment_bytes)))
        .await;
    run.wake(&target).await;

    assert_eq!(run.drive().await.status, ExecutionStatus::Failed);
    assert_eq!(run.calls(), [0, 0, 0, 0]);
    assert_eq!(
        run.node("ask").await["error_message"]["code"],
        "RUNTIME:QUESTION_OVER_BUDGET"
    );
    assert_eq!(run.counted(), [1, 0, 0, 1]);
}
