//! Questions of waiting runs over HTTP: list, read, answer.
//!
//! The rules themselves are tested beside `nebula_engine::QuestionService`, and
//! a run that asks and goes on in `apps/worker/tests/smoke.rs`. Here: who the
//! caller is, what is on the wire, and which problem says what.

mod common;

use std::{str::FromStr, sync::Arc, time::Duration};

use axum::http::StatusCode;
use common::{
    AskedQuestion, PortHandles, TEST_ORG, TEST_WS, ask_question, ask_question_with, build_me_state,
    create_state_with_port_handles,
    http_helpers::{auth_get, body_json, mutating},
    me_support::jwt_for,
    ws_path,
};
use nebula_api::{
    ApiConfig, AppState, app,
    domain::{
        auth::backend::{
            AuthBackend, CreatePatParams, InMemoryAuthBackend, SignupRequest, dto::SecretString,
        },
        org::InMemoryMembershipStore,
    },
    state::MembershipStore,
};
use nebula_core::{OrgRole, Principal, QuestionId, UserId, WorkspaceRole};
use nebula_storage_port::dto::{ControlCommand, QuestionAudience, ResumeTarget};
use serde_json::{Value, json};
use tower::ServiceExt;

const RUNNER: WorkspaceRole = WorkspaceRole::WorkspaceRunner;
const VIEWER: WorkspaceRole = WorkspaceRole::WorkspaceViewer;

struct Server {
    state: AppState,
    handles: PortHandles,
    accounts: Arc<InMemoryAuthBackend>,
    members: Arc<InMemoryMembershipStore>,
}

struct Member {
    id: UserId,
    token: String,
}

impl Server {
    async fn new() -> Self {
        let (state, handles) = create_state_with_port_handles().await;
        let accounts = Arc::new(InMemoryAuthBackend::new());
        let members = InMemoryMembershipStore::new().into_arc();
        let state = state
            .with_auth_backend(Arc::clone(&accounts) as Arc<dyn AuthBackend>)
            .with_membership_store(Arc::clone(&members) as Arc<dyn MembershipStore>);
        Self {
            state,
            handles,
            accounts,
            members,
        }
    }

    /// A member of the workspace, signed in with a JWT.
    async fn member(&self, email: &str, is_verified: bool, role: WorkspaceRole) -> Member {
        let profile = self
            .accounts
            .register_user(SignupRequest {
                email: email.to_owned(),
                password: SecretString::new("Strong-Passw0rd-2026".to_owned()),
                display_name: "Member".to_owned(),
            })
            .await
            .unwrap();
        if is_verified {
            let letter = self.accounts.emails().pop().unwrap();
            self.accounts.verify_email(&letter.body).await.unwrap();
        }
        let id = UserId::from_str(&profile.user_id).unwrap();
        self.join(Principal::User(id), role).await;
        Member {
            id,
            token: jwt_for(&profile.user_id),
        }
    }

    async fn join(&self, principal: Principal, role: WorkspaceRole) {
        let org = TEST_ORG.parse().unwrap();
        self.members
            .seed_for_test(org, principal.clone(), OrgRole::OrgMember)
            .await;
        self.members
            .upsert_workspace_member(org, TEST_WS.parse().unwrap(), &principal, role)
            .await
            .unwrap();
    }

    async fn asks(&self, audience: QuestionAudience, age: Duration) -> AskedQuestion {
        ask_question(self.state.execution_store.as_ref(), audience, age).await
    }

    async fn get(&self, token: &str, path: &str) -> (StatusCode, Value) {
        self.send(auth_get(&ws_path(path), token)).await
    }

    async fn answer(&self, token: &str, id: QuestionId, body: Value) -> (StatusCode, Value) {
        let path = ws_path(&format!("/questions/{id}/answer"));
        self.send(mutating("POST", &path, token, Some(&body.to_string())))
            .await
    }

    async fn send(&self, request: axum::http::Request<axum::body::Body>) -> (StatusCode, Value) {
        let app = app::build_app(self.state.clone(), &ApiConfig::for_test());
        let response = app.oneshot(request).await.unwrap();
        (response.status(), body_json(response).await)
    }

    /// The ids on the pages of a list, page by page.
    async fn pages(&self, token: &str, filter: &str) -> Vec<Vec<String>> {
        let mut pages = Vec::new();
        let mut cursor = String::new();
        loop {
            let (status, page) = self
                .get(token, &format!("/questions?{filter}{cursor}"))
                .await;
            assert_eq!(status, StatusCode::OK, "{page}");
            let ids = page["items"].as_array().unwrap().iter();
            pages.push(
                ids.map(|item| item["id"].as_str().unwrap().to_owned())
                    .collect(),
            );
            assert_eq!(page["has_more"], json!(page["next_cursor"].is_string()));
            match page["next_cursor"].as_str() {
                Some(next) => cursor = format!("&cursor={next}"),
                None => return pages,
            }
        }
    }
}

fn named(names: &[&str]) -> QuestionAudience {
    QuestionAudience::Named(names.iter().map(|name| (*name).to_owned()).collect())
}

const NOW: Duration = Duration::ZERO;

#[tokio::test]
async fn a_question_is_read_and_answered() {
    let server = Server::new().await;
    let ann = server.member("Ann@Example.com", true, VIEWER).await;
    let asked = server.asks(named(&["ann@example.com"]), NOW).await;

    let (status, question) = server
        .get(&ann.token, &format!("/questions/{}", asked.id))
        .await;
    assert_eq!(status, StatusCode::OK, "{question}");
    let (asked_at, expires_at) = (&question["asked_at"], &question["expires_at"]);
    for instant in [asked_at, expires_at] {
        chrono::DateTime::parse_from_rfc3339(instant.as_str().unwrap()).unwrap();
    }
    let mut expected = json!({
        "id": asked.id.to_string(),
        "execution_id": asked.execution_id.to_string(),
        "workflow_id": asked.workflow_id.to_string(),
        "node_key": "ask",
        "text": "Pay?",
        "details": "Invoice 17\nACME",
        "choices": [
            {"port": "yes", "label": "Pay", "needs_comment": false, "skip_form": false},
            {"port": "no", "label": "Do not pay", "needs_comment": true, "skip_form": false},
        ],
        "has_form": false,
        "assignees": ["ann@example.com"],
        "status": "open",
        "asked_at": asked_at,
        "expires_at": expires_at,
        "can_answer": true,
    });
    assert_eq!(question, expected);
    let of_node = format!("/executions/{}/questions/ask", asked.execution_id);
    assert_eq!(
        server.get(&ann.token, &of_node).await,
        (StatusCode::OK, expected.clone())
    );

    let request = json!({"choice": "no", "comment": "Not ours"});
    let (status, answered) = server.answer(&ann.token, asked.id, request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{answered}");
    expected["status"] = json!("answered");
    expected["can_answer"] = json!(false);
    expected["settled_at"] = answered["settled_at"].clone();
    expected["answer"] = json!({
        "choice": "no",
        "comment": "Not ours",
        "user_id": ann.id.to_string(),
        "email": "ann@example.com",
        "via": "jwt",
    });
    assert!(answered["settled_at"].is_string());
    assert_eq!(answered, expected);

    // A lost response is asked for again, and the run is told once.
    let again = server.answer(&ann.token, asked.id, request).await;
    assert_eq!(again, (StatusCode::OK, expected.clone()));
    assert_eq!(
        server.get(&ann.token, &of_node).await,
        (StatusCode::OK, expected)
    );
    let commands = server.handles.control_queue.snapshot();
    let resumes: Vec<_> = commands
        .iter()
        .map(|(message, _)| message)
        .filter(|message| message.command == ControlCommand::Resume)
        .collect();
    assert_eq!(resumes.len(), 1);
    assert_eq!(resumes[0].execution_id, asked.execution_id.to_string());
    assert_eq!(
        resumes[0].resume_target,
        Some(ResumeTarget::Question {
            question_id: asked.id.to_string()
        })
    );
}

#[tokio::test]
async fn whoever_is_late_learns_who_was_faster() {
    let server = Server::new().await;
    let ann = server.member("ann@example.com", true, RUNNER).await;
    let bob = server.member("bob@example.com", true, RUNNER).await;
    let asked = server.asks(QuestionAudience::Anyone, NOW).await;
    let yes = json!({"choice": "yes"});
    let (status, _) = server.answer(&ann.token, asked.id, yes.clone()).await;
    assert_eq!(status, StatusCode::OK);

    let (status, problem) = server.answer(&bob.token, asked.id, yes.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        problem["type"],
        "https://nebula.dev/problems/question-not-open"
    );
    assert_eq!(problem["question"]["status"], "answered");
    assert_eq!(problem["question"]["answer"]["user_id"], ann.id.to_string());
    assert_eq!(problem["question"]["can_answer"], false);

    let old = server
        .asks(QuestionAudience::Anyone, Duration::from_hours(2))
        .await;
    let (status, problem) = server.answer(&bob.token, old.id, yes).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(problem["question"]["status"], "expired");
}

#[tokio::test]
async fn an_answer_that_does_not_fit_names_the_field() {
    let server = Server::new().await;
    let ann = server.member("ann@example.com", true, RUNNER).await;
    let asked = server.asks(QuestionAudience::Anyone, NOW).await;
    let long = "x".repeat(4 * 1024 + 1);
    for (body, code, pointer) in [
        (json!({"choice": "maybe"}), "unknown_choice", "/choice"),
        (json!({"choice": "no"}), "comment_missing", "/comment"),
        (
            json!({"choice": "no", "comment": " "}),
            "comment_missing",
            "/comment",
        ),
        (
            json!({"choice": "yes", "comment": long}),
            "comment_too_long",
            "/comment",
        ),
        (
            json!({"choice": "yes", "comment": "\0"}),
            "comment_nul_character",
            "/comment",
        ),
    ] {
        let (status, problem) = server.answer(&ann.token, asked.id, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
        assert_eq!(
            problem["type"],
            "https://nebula.dev/problems/invalid-answer"
        );
        assert_eq!(problem["errors"][0]["code"], code);
        assert_eq!(problem["errors"][0]["pointer"], pointer);
    }
    let unknown_field = json!({"choice": "yes", "remark": "x"});
    let (status, _) = server.answer(&ann.token, asked.id, unknown_field).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(server.handles.control_queue.snapshot().is_empty());
}

/// The form comes with the question and not with a list, and each value that does
/// not fit is named by its place.
#[tokio::test]
async fn a_form_is_shown_and_checked() {
    let server = Server::new().await;
    let ann = server.member("ann@example.com", true, RUNNER).await;
    let body = json!({
        "text": "Pay?",
        "choices": [
            {"port": "yes", "label": "Pay"},
            {"port": "no", "label": "Do not pay", "skip_form": true},
        ],
        "form": [
            {"name": "cost_centre", "label": "Cost centre", "type": "text", "required": true},
            {"name": "pay_on", "label": "Pay on", "type": "date"},
        ],
        "proposal": {"cost_centre": "4711"},
    });
    let asked = ask_question_with(
        server.state.execution_store.as_ref(),
        QuestionAudience::Anyone,
        Duration::ZERO,
        body,
    )
    .await;

    let (_, page) = server.get(&ann.token, "/questions").await;
    let listed = &page["items"][0];
    assert_eq!(listed["has_form"], json!(true));
    assert!(listed.get("form").is_none() && listed.get("proposal").is_none());

    let path = format!("/questions/{}", asked.id);
    let (status, question) = server.get(&ann.token, &path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(question["proposal"], json!({"cost_centre": "4711"}));
    assert_eq!(question["choices"][1]["skip_form"], json!(true));
    let fields = question["form"]["root"]["fields"].as_array().unwrap();
    let keys: Vec<_> = fields.iter().map(|field| &field["key"]).collect();
    assert_eq!(keys, ["cost_centre", "pay_on"], "{question}");

    let wrong = json!({"choice": "yes", "values": {"pay_on": "soon", "a/b": 1}});
    let (status, problem) = server.answer(&ann.token, asked.id, wrong).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let mut places: Vec<_> = problem["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|error| error["pointer"].as_str().unwrap())
        .collect();
    places.sort_unstable();
    assert_eq!(
        places,
        ["/values/a~1b", "/values/cost_centre", "/values/pay_on"]
    );

    let right = json!({"choice": "yes", "values": {"cost_centre": "42"}});
    let (status, question) = server.answer(&ann.token, asked.id, right).await;
    assert_eq!(status, StatusCode::OK, "{question}");
    assert_eq!(
        question["answer"]["values"],
        json!({"cost_centre": "42", "pay_on": null})
    );
}

/// Who may answer depends on what the server knows of the caller: the role, the
/// proven address, and whether it is a person at all.
#[tokio::test]
async fn the_caller_is_who_the_account_says() {
    let server = Server::new().await;
    let unproven = server.member("ann@example.com", false, RUNNER).await;
    let viewer = server.member("bob@example.com", true, VIEWER).await;
    let runner = server.member("cid@example.com", true, RUNNER).await;
    let pat = |scopes: &[&str]| {
        let params = CreatePatParams {
            name: "question-e2e".to_owned(),
            scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
            ttl_seconds: None,
        };
        let id = runner.id.to_string();
        let accounts = Arc::clone(&server.accounts);
        async move { accounts.create_pat(&id, params).await.unwrap().plaintext }
    };
    let reads_only = pat(&["executions:read"]).await;
    let answers = pat(&["executions:read", "executions:answer"]).await;

    let for_ann = || named(&["ann@example.com"]);
    for (token, audience, status) in [
        (&unproven.token, for_ann(), StatusCode::FORBIDDEN),
        (&runner.token, for_ann(), StatusCode::FORBIDDEN),
        (
            &viewer.token,
            QuestionAudience::Anyone,
            StatusCode::FORBIDDEN,
        ),
        (&reads_only, QuestionAudience::Anyone, StatusCode::FORBIDDEN),
        (&answers, QuestionAudience::Anyone, StatusCode::OK),
        (&runner.token, QuestionAudience::Anyone, StatusCode::OK),
    ] {
        let asked = server.asks(audience, NOW).await;
        let (_, question) = server.get(token, &format!("/questions/{}", asked.id)).await;
        let (actual, body) = server
            .answer(token, asked.id, json!({"choice": "yes"}))
            .await;
        assert_eq!(actual, status, "{body}");
        assert_eq!(question["can_answer"], actual == StatusCode::OK);
    }

    // A program cannot take a decision, even with the role of an admin. The
    // tenant directory of the real server gives the static key no role at all.
    let key = "nbl_sk_question_e2e";
    let mut server = server;
    server.state = server.state.clone().with_api_keys(vec![key.to_owned()]);
    server
        .join(Principal::System, WorkspaceRole::WorkspaceAdmin)
        .await;
    let asked = server.asks(QuestionAudience::Anyone, NOW).await;
    let request = |method: &str, path: &str, body: &str| {
        axum::http::Request::builder()
            .method(method)
            .uri(ws_path(path))
            .header("x-api-key", key)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_owned()))
            .unwrap()
    };
    let path = format!("/questions/{}", asked.id);
    let (status, question) = server.send(request("GET", &path, "")).await;
    assert_eq!(status, StatusCode::OK, "{question}");
    assert_eq!(question["can_answer"], false);
    let answer = request("POST", &format!("{path}/answer"), r#"{"choice":"yes"}"#);
    let (status, _) = server.send(answer).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_list_holds_open_questions_newest_first() {
    let server = Server::new().await;
    let ann = server.member("ann@example.com", true, RUNNER).await;
    let bob = server.member("bob@example.com", true, VIEWER).await;
    let minutes = |n| Duration::from_mins(n);
    let for_ann = server.asks(named(&["ann@example.com"]), minutes(5)).await;
    let for_bob = server.asks(named(&[&bob.id.to_string()]), minutes(4)).await;
    let for_all = server.asks(QuestionAudience::Anyone, minutes(3)).await;
    let expired = server.asks(QuestionAudience::Anyone, minutes(61)).await;
    let answered = server.asks(QuestionAudience::Anyone, minutes(1)).await;
    let (status, _) = server
        .answer(&ann.token, answered.id, json!({"choice": "yes"}))
        .await;
    assert_eq!(status, StatusCode::OK);

    let id = |asked: &AskedQuestion| asked.id.to_string();
    let all = [id(&for_all), id(&for_bob), id(&for_ann)];
    assert_eq!(server.pages(&ann.token, "").await, [all.to_vec()]);
    assert_eq!(
        server.pages(&ann.token, "limit=1").await,
        all.clone().map(|id| vec![id])
    );
    for (member, own) in [
        (&ann, vec![id(&for_all), id(&for_ann)]),
        (&bob, vec![id(&for_bob)]),
    ] {
        assert_eq!(server.pages(&member.token, "for=me").await, [own]);
    }
    let of_workflow = format!("workflow_id={}", for_bob.workflow_id);
    let of_run = format!("execution_id={}", for_bob.execution_id);
    for filter in [of_workflow, of_run] {
        assert_eq!(
            server.pages(&ann.token, &filter).await,
            [[id(&for_bob)].to_vec()]
        );
    }
    let (status, gone) = server
        .get(&ann.token, &format!("/questions/{}", expired.id))
        .await;
    assert_eq!(
        (status, &gone["status"]),
        (StatusCode::OK, &json!("expired"))
    );
}

#[tokio::test]
async fn what_makes_no_sense_is_refused() {
    let server = Server::new().await;
    let ann = server.member("ann@example.com", true, RUNNER).await;
    let run = server.asks(QuestionAudience::Anyone, NOW).await;
    for (path, status, code) in [
        (
            "/questions?for=bob@example.com",
            StatusCode::BAD_REQUEST,
            "invalid_for",
        ),
        (
            "/questions?limit=0",
            StatusCode::BAD_REQUEST,
            "invalid_limit",
        ),
        (
            "/questions?cursor=abc",
            StatusCode::BAD_REQUEST,
            "invalid_cursor",
        ),
        (
            "/questions?workflow_id=1",
            StatusCode::BAD_REQUEST,
            "invalid_workflow_id",
        ),
        (
            "/questions?execution_id=1",
            StatusCode::BAD_REQUEST,
            "invalid_execution_id",
        ),
    ] {
        let (actual, problem) = server.get(&ann.token, path).await;
        assert_eq!(actual, status, "{path}: {problem}");
        assert_eq!(problem["errors"][0]["code"], code, "{path}");
        assert!(!problem.to_string().contains("bob"), "{path}: {problem}");
    }
    let nobody = QuestionId::new();
    let node = |node: &str| format!("/executions/{}/questions/{node}", run.execution_id);
    for (path, status) in [
        ("/questions/17".to_owned(), StatusCode::BAD_REQUEST),
        (format!("/questions/{nobody}"), StatusCode::NOT_FOUND),
        (node("pay"), StatusCode::NOT_FOUND),
        (node("%00"), StatusCode::NOT_FOUND),
    ] {
        let (actual, problem) = server.get(&ann.token, &path).await;
        assert_eq!(actual, status, "{path}: {problem}");
    }
}

#[tokio::test]
async fn a_server_without_questions_says_so() {
    let state = build_me_state().with_insecure_tenant_rbac_bypass_for_tests();
    let app = app::build_app(state, &ApiConfig::for_test());
    let token = jwt_for(&UserId::new().to_string());
    let response = app
        .oneshot(auth_get(&ws_path("/questions"), &token))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}
