use nebula_api_contract::v1::{
    auth::{LoginRequest, LoginResponse, OAuthCallbackParams, OAuthProvider},
    credential::{
        CredentialLifecycleState, CredentialReconcileDecisionV1, CredentialReconcileOperationV1,
        CredentialResponse, CredentialSummary, ReconcileCredentialRequest,
        ReconcileCredentialResponse, TestCredentialResponse,
    },
    execution::{
        ExecutionDetailResponse, ExecutionNode, ExecutionNodeWait, ExecutionNodeWaitKind,
        ExecutionResponse, StartExecutionRequest,
    },
    problem::ProblemDetails,
    question::{AnswerQuestionRequest, AnswerVia, Question, QuestionStatus},
    shared::{PaginatedResponse, PaginationParams},
    webhook::{RegisterWebhookRequest, RegisterWebhookResponse},
    workflow::{
        KeptValueReason, UpdateWorkflowRequest, UpgradeWorkflowNodeRequest, WorkflowNodeChange,
        WorkflowResponse, WorkflowState,
    },
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

fn round_trip<T: Serialize + DeserializeOwned>(wire: Value) {
    let decoded: T = serde_json::from_value(wire.clone()).expect("wire body decodes");
    assert_eq!(
        serde_json::to_value(decoded).expect("wire body encodes"),
        wire
    );
}

#[test]
fn shared_transport_supports_both_endpoints_without_schema_traits() {
    round_trip::<StartExecutionRequest>(json!({"input":{"answer":42}}));
    round_trip::<ExecutionResponse>(json!({
        "id":"exe_01", "workflow_id":"wf_01", "status":"running", "started_at":1
    }));
    round_trip::<ProblemDetails>(json!({
        "type":"https://nebula.dev/problems/credential-operation-blocked",
        "title":"Credential operation blocked", "status":409, "operation":"refresh"
    }));
    round_trip::<RegisterWebhookRequest>(json!({
        "workflow_id":"wf_01", "trigger_id":"incoming", "provider":"generic",
        "replay_window_secs":null, "timestamp_header":null,
        "provider_config":null, "rate_limit_per_minute":null
    }));
    round_trip::<RegisterWebhookResponse>(json!({
        "webhook_url":"https://example.invalid/incoming", "signing_secret":"whsec_transit",
        "activation_id":"activation_01"
    }));
    let page = PaginatedResponse::last_page(vec![json!({"id":"exe_01"})]);
    assert_eq!(
        serde_json::to_value(page).unwrap(),
        json!({
            "items":[{"id":"exe_01"}], "has_more":false
        })
    );
    let pagination: PaginationParams = serde_json::from_value(json!({})).unwrap();
    assert_eq!(
        serde_json::to_value(pagination).unwrap(),
        json!({"page":1,"page_size":10})
    );
}

#[test]
fn execution_inspection_round_trips_optional_times_and_inline_null() {
    round_trip::<ExecutionDetailResponse>(json!({
        "id":"exe_01", "workflow_id":"wf_01", "status":"created",
        "created_at":"2026-10-07T00:00:00.000000Z",
        "updated_at":"2026-10-07T00:00:00.000000Z",
        "snapshot_version":0, "total_retries":0, "total_output_bytes":4,
        "nodes":{"step":{
            "status":"pending", "attempts":[],
            "output":{"type":"inline","value":null}
        }}
    }));
    round_trip::<ExecutionDetailResponse>(json!({
        "id":"exe_01", "workflow_id":"wf_01", "status":"running",
        "created_at":"2026-10-07T00:00:00.000000Z",
        "updated_at":"2026-10-07T00:00:00.000000Z",
        "snapshot_version":0, "total_retries":0, "total_output_bytes":0, "nodes":{},
        "blocked_by":[{
            "code":"PLUGIN_PLAN_SUCCESSION:ACTION_CHANGED",
            "detail":"changed", "path":"/nodes/step/action_key"
        }]
    }));
}

#[test]
fn a_node_says_what_it_waits_for() {
    for wait in [
        json!({"kind":"timer", "until":"2026-10-07T00:01:00.000000Z"}),
        json!({"kind":"webhook"}),
        json!({"kind":"question", "question_id":"qst_01"}),
        json!({"kind":"execution"}),
    ] {
        round_trip::<ExecutionNode>(json!({"status":"waiting", "wait":wait, "attempts":[]}));
    }
    // A client of today reads the runs of a later server.
    let later: ExecutionNodeWait = serde_json::from_value(json!({"kind":"eclipse"})).unwrap();
    assert_eq!(later.kind, ExecutionNodeWaitKind::Unknown);
}

#[test]
fn a_question_round_trips_and_keeps_its_texts_out_of_debug() {
    let mut question = json!({
        "id":"qst_01", "execution_id":"exe_01", "workflow_id":"wf_01", "node_key":"ask",
        "text":"Pay ACME?", "has_form":true,
        "choices":[{"port":"yes", "label":"Pay", "needs_comment":false, "skip_form":false}],
        "status":"open", "asked_at":"2026-10-07T00:00:00.000000Z", "can_answer":true
    });
    round_trip::<Question>(question.clone());
    for (field, value) in [
        ("details", json!("Invoice 17")),
        ("form", json!({"fields":[]})),
        ("proposal", json!({"note":"secret guess"})),
        ("assignees", json!(["ann@example.com"])),
        ("status", json!("answered")),
        ("expires_at", json!("2026-10-08T00:00:00.000000Z")),
        ("settled_at", json!("2026-10-07T01:00:00.000000Z")),
        (
            "answer",
            json!({
                "choice":"yes", "comment":"private", "user_id":"usr_01",
                "values":{"note":"secret note"},
                "email":"ann@example.com", "via":"session"
            }),
        ),
    ] {
        question[field] = value;
    }
    round_trip::<Question>(question.clone());
    let answer = json!({"choice":"yes", "comment":"private", "values":{"note":"secret note"}});
    round_trip::<AnswerQuestionRequest>(answer.clone());
    let shown = format!(
        "{:?} {:?} {:?}",
        serde_json::from_value::<Question>(question.clone()).unwrap(),
        serde_json::from_value::<Question>(question.clone())
            .unwrap()
            .answer,
        serde_json::from_value::<AnswerQuestionRequest>(answer).unwrap()
    );
    for text in ["ACME", "Invoice", "private", "secret", "ann@example.com"] {
        assert!(!shown.contains(text), "{shown}");
    }

    // A client of today reads the questions of a later server.
    question["status"] = json!("delegated");
    question["answer"]["via"] = json!("letter");
    let later: Question = serde_json::from_value(question).unwrap();
    assert_eq!(later.status, QuestionStatus::Unknown);
    assert_eq!(later.answer.unwrap().via, AnswerVia::Unknown);
}

#[test]
fn responses_omitting_empty_collections_decode_from_their_own_output() {
    // The server skips empty `tags`; a client must still decode that body.
    round_trip::<CredentialResponse>(json!({
        "id":"cred_01", "credential_key":"api_key", "name":"Untagged",
        "auth_pattern":"SecretToken",
        "capabilities":{"interactive":false,"refreshable":false,"testable":true,"revocable":false},
        "created_at":"2026-10-05T00:00:00Z", "updated_at":"2026-10-05T00:00:00Z",
        "version":1, "lifecycle":{"status":"ready"}
    }));
    round_trip::<CredentialSummary>(json!({
        "id":"cred_01", "credential_key":"github.oauth2", "name":"Work",
        "auth_pattern":"OAuth2", "version":1, "lifecycle":{"status":"ready"},
        "account":"octocat"
    }));
    for account in [json!({}), json!({"account":"octocat"})] {
        let mut checked = json!({
            "status":"success", "message":"accepted", "tested_at":"2026-10-05T00:00:00Z"
        });
        checked
            .as_object_mut()
            .expect("an object")
            .extend(account.as_object().expect("an object").clone());
        round_trip::<TestCredentialResponse>(checked);
    }
    // A problem body without extension members must not decode as `Some({})`.
    let problem: ProblemDetails = serde_json::from_value(json!({
        "type":"about:blank", "title":"Not Found", "status":404
    }))
    .expect("plain problem decodes");
    assert!(problem.extensions.is_none());
}

#[test]
fn credential_v1_preserves_incident_identity_and_frozen_unions() {
    let incident = "00000000-0000-4000-8000-000000000001";
    round_trip::<CredentialLifecycleState>(json!({
        "status":"reconciliation_required", "operation":"revoke", "incident":incident
    }));
    round_trip::<ReconcileCredentialRequest>(json!({
        "operation":"revoke", "incident":incident,
        "decision":"provider_revoked", "evidence":"operator observed revocation"
    }));
    round_trip::<ReconcileCredentialResponse>(json!({
        "operation":"revoke", "incident":incident, "decision":"provider_revoked",
        "changed":true, "evidence_digest":"0123456789abcdef", "message":"recorded"
    }));
    let legacy: ReconcileCredentialRequest = serde_json::from_value(json!({
        "incident":incident, "decision":"provider_not_applied", "evidence":"observed"
    }))
    .unwrap();
    assert_eq!(legacy.operation, CredentialReconcileOperationV1::Refresh);
    assert_eq!(
        legacy.decision,
        CredentialReconcileDecisionV1::ProviderNotApplied
    );
    assert!(
        serde_json::from_value::<ReconcileCredentialRequest>(json!({
            "incident":"not-a-uuid", "decision":"provider_applied", "evidence":"observed"
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<CredentialLifecycleState>(json!({"status":"unknown"})).is_err()
    );
    assert!(serde_json::from_value::<TestCredentialResponse>(json!({"status":"unknown"})).is_err());
}

#[test]
fn client_construction_and_decoding_keep_auth_authority_redacted() {
    let request: LoginRequest = serde_json::from_value(json!({
        "email":"person@example.invalid", "password":"secret_canary_password", "remember_me":false
    }))
    .unwrap();
    assert!(!format!("{request:?}").contains("secret_canary_password"));
    assert_eq!(
        serde_json::to_value(request).unwrap()["password"],
        "secret_canary_password"
    );
    let response: LoginResponse = serde_json::from_value(json!({
        "user": {"user_id":"user_01", "email":"person@example.invalid", "display_name":"User",
            "email_verified":true, "mfa_enabled":false},
        "csrf_token":"secret_canary_csrf"
    }))
    .unwrap();
    assert!(!format!("{response:?}").contains("secret_canary_csrf"));
    assert_eq!(
        serde_json::to_value(response).unwrap()["csrf_token"],
        "secret_canary_csrf"
    );
    round_trip::<OAuthCallbackParams>(json!({"state":"state", "code":"code", "error":null}));
    assert_eq!(
        serde_json::to_value(OAuthProvider::GitHub).unwrap(),
        "github"
    );
    assert!(
        "unknown_canary_provider"
            .parse::<OAuthProvider>()
            .unwrap_err()
            .to_string()
            .contains("unknown OAuth provider")
    );
}

#[test]
fn workflow_update_keeps_absence_distinct_from_explicit_null() {
    let absent: UpdateWorkflowRequest = serde_json::from_value(json!({})).unwrap();
    let explicit_null: UpdateWorkflowRequest =
        serde_json::from_value(json!({"definition":null})).unwrap();
    assert!(absent.definition.is_none());
    assert_eq!(explicit_null.definition, Some(Value::Null));
}

#[test]
fn an_upgrade_of_a_node_is_a_preview_unless_it_is_said_otherwise() {
    let read = |wire| serde_json::from_value::<UpgradeWorkflowNodeRequest>(wire);
    let request = read(json!({ "expected_revision": 7 })).unwrap();
    assert_eq!((request.apply, request.from_version), (false, None));
    assert!(
        read(json!({ "apply": true })).is_err(),
        "of which revision?"
    );
    assert!(read(json!({ "expected_revision": 7, "applies": true })).is_err());
}

#[test]
fn a_change_of_a_newer_server_reads_as_unknown() {
    for wire in [
        json!({ "op": "move", "from": "/subject", "to": "/message/title" }),
        json!({ "op": "keep", "path": "/format", "reason": "computed" }),
        json!({ "op": "keep", "path": "/rows/0/id", "reason": "not_a_group" }),
        json!({ "op": "takes_input" }),
    ] {
        round_trip::<WorkflowNodeChange>(wire);
    }
    let read = |wire| serde_json::from_value::<WorkflowNodeChange>(wire).unwrap();
    assert_eq!(
        read(json!({ "op": "split", "path": "/name", "into": ["/first", "/last"] })),
        WorkflowNodeChange::Unknown
    );
    assert_eq!(
        read(json!({ "op": "keep", "path": "/format", "reason": "tomorrow" })),
        WorkflowNodeChange::Keep {
            path: "/format".to_owned(),
            reason: KeptValueReason::Unknown,
        }
    );
}

#[test]
fn a_workflow_reads_from_an_older_and_from_a_newer_server() {
    let mut wire = json!({
        "id": "wf_1", "name": "Orders", "created_at": 1, "updated_at": 2
    });
    let older: WorkflowResponse = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(older.state, None);
    assert!(!older.has_draft);
    assert_eq!(serde_json::to_value(&older).unwrap(), wire);

    for (state, read) in [
        ("needs_activation", WorkflowState::NeedsActivation),
        ("a_state_of_tomorrow", WorkflowState::Unknown),
    ] {
        wire["state"] = json!(state);
        let workflow: WorkflowResponse = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(workflow.state, Some(read));
    }
}
