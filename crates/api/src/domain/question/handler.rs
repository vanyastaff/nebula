//! Question handlers.

use axum::{
    Extension, Json,
    extract::{Path, State},
};
use nebula_core::{
    ExecutionId, NodeKey, Permission, Principal, QuestionId, TenantContext, WorkflowId,
};
use nebula_engine::{
    Answer, AnswerVia, GivenAnswer, InvalidAnswer, Person, QuestionCaller, QuestionList,
    QuestionServiceError, QuestionView,
};
use nebula_storage_port::dto::{self as port, OpenQuestionQuery, QuestionPageSize};

use super::dto::{
    self, AnswerQuestionRequest, ListQuestionsParams, ListQuestionsResponse, Question,
    QuestionAnswer, QuestionChoice, QuestionStatus,
};
use crate::{
    domain::{
        auth::backend::AuthError,
        paging::{self, Cursor, id_filter, invalid, rfc3339},
    },
    error::{ApiError, ApiResult, ProblemDetails, ValidationFieldError},
    extractors::{ApiJson, ApiQuery},
    middleware::{
        auth::{AuthContext, AuthMethod},
        tenancy::request_scope,
    },
    state::AppState,
    trace_capture::w3c_trace_context_for_control_queue,
};

/// Questions of the workspace that wait for an answer, newest first.
///
/// Questions that were answered, that ran out of time or whose execution ended
/// are not in the list. Read one by its id, or by the node that asked it.
///
/// # Errors
///
/// [`ApiError::Validation`] for a malformed filter or cursor.
#[utoipa::path(
    get,
    path = "/orgs/{org}/workspaces/{ws}/questions",
    tag = "workspaces.questions",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        ListQuestionsParams,
    ),
    responses(
        (status = 200, description = "One page of open questions, newest first.", body = ListQuestionsResponse),
        (status = 400, description = "Malformed filter or cursor.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to this workspace.", body = ProblemDetails),
        (status = 500, description = "The questions could not be read.", body = ProblemDetails),
        (status = 503, description = "This server keeps no questions.", body = ProblemDetails),
    ),
)]
pub async fn list_questions(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Extension(tenant): Extension<TenantContext>,
    ApiQuery(params): ApiQuery<ListQuestionsParams>,
) -> ApiResult<Json<ListQuestionsResponse>> {
    let scope = request_scope(&tenant)?;
    let (query, is_own) = open_questions(&params)?;
    let questions = state.questions()?;
    let caller = caller(&state, &auth, &tenant).await?;
    let page = questions.list(&scope, &caller, query, is_own).await?;
    Ok(Json(list_response(page)?))
}

/// One question, whatever became of it.
///
/// # Errors
///
/// [`ApiError::NotFound`] if the workspace has no such question.
#[utoipa::path(
    get,
    path = "/orgs/{org}/workspaces/{ws}/questions/{question}",
    tag = "workspaces.questions",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        ("question" = String, Path, description = "Question identifier (`qst_<ULID>`)."),
    ),
    responses(
        (status = 200, description = "The question, with the answer if there is one.", body = Question),
        (status = 400, description = "Invalid question identifier.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to this workspace.", body = ProblemDetails),
        (status = 404, description = "Question does not exist.", body = ProblemDetails),
        (status = 500, description = "The question could not be read.", body = ProblemDetails),
        (status = 503, description = "This server keeps no questions.", body = ProblemDetails),
    ),
)]
pub async fn get_question(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Extension(tenant): Extension<TenantContext>,
    Path((_org, _ws, id)): Path<(String, String, String)>,
) -> ApiResult<Json<Question>> {
    let scope = request_scope(&tenant)?;
    let id = question_id(&id)?;
    let questions = state.questions()?;
    let caller = caller(&state, &auth, &tenant).await?;
    let question = questions.get(&scope, &caller, id).await?;
    Ok(Json(wire(question)))
}

/// The question that a node of an execution asked last, whatever became of it.
///
/// A node of another kind has none, and so has one that has not run yet.
///
/// # Errors
///
/// [`ApiError::NotFound`] if the node has asked nothing.
#[utoipa::path(
    get,
    path = "/orgs/{org}/workspaces/{ws}/executions/{exec}/questions/{node}",
    tag = "workspaces.questions",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        ("exec" = String, Path, description = "Execution identifier (`exe_<ULID>`)."),
        ("node" = String, Path, description = "Identifier of the node in the workflow."),
    ),
    responses(
        (status = 200, description = "The question, with the answer if there is one.", body = Question),
        (status = 400, description = "Invalid execution identifier.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to this workspace.", body = ProblemDetails),
        (status = 404, description = "The node of this execution has asked nothing.", body = ProblemDetails),
        (status = 500, description = "The question could not be read.", body = ProblemDetails),
        (status = 503, description = "This server keeps no questions.", body = ProblemDetails),
    ),
)]
pub async fn get_node_question(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Extension(tenant): Extension<TenantContext>,
    Path((_org, _ws, execution_id, node)): Path<(String, String, String, String)>,
) -> ApiResult<Json<Question>> {
    let scope = request_scope(&tenant)?;
    let execution_id = ExecutionId::parse(&execution_id)
        .map_err(|e| ApiError::validation_message(format!("Invalid execution ID: {e}")))?;
    // What is not a key names no node.
    let node = NodeKey::new(&node).map_err(|_| QuestionServiceError::NotFound)?;
    let questions = state.questions()?;
    let caller = caller(&state, &auth, &tenant).await?;
    let question = questions
        .of_node(&scope, &caller, &execution_id.to_string(), node.as_str())
        .await?;
    Ok(Json(wire(question)))
}

/// Answer a question. Its execution goes on along the chosen port.
///
/// The first answer counts and cannot be changed. The same answer of the same
/// person once more is taken as the first one, so a client that lost the
/// response sends it again.
///
/// Only a person answers, and only one whom the question names, or for a
/// question that names nobody, one with the role `runner` or above. Admins of
/// the workspace may answer for others. A personal access token needs the scope
/// `executions:answer`.
///
/// # Errors
///
/// In this order: [`ApiError::NotFound`], [`ApiError::Forbidden`],
/// [`ApiError::QuestionNotOpen`], [`ApiError::InvalidAnswer`].
#[utoipa::path(
    post,
    path = "/orgs/{org}/workspaces/{ws}/questions/{question}/answer",
    tag = "workspaces.questions",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        ("question" = String, Path, description = "Question identifier (`qst_<ULID>`)."),
    ),
    request_body = AnswerQuestionRequest,
    responses(
        (status = 200, description = "The answer is stored, and the execution goes on. The body is the question with the answer.", body = Question),
        (status = 400, description = "Invalid question identifier, or the body is not JSON.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "The question is for other people, or the caller is a program.", body = ProblemDetails),
        (status = 404, description = "Question does not exist.", body = ProblemDetails),
        (status = 409, description = "The question takes no answer any more (`question-not-open`): somebody else has answered, the time is over, or the execution has ended. `question` is the question as it is now.", body = ProblemDetails),
        (status = 422, description = "Request body does not match the request schema, or the answer does not fit the question (`invalid-answer`): `errors` says whether it is the choice, the comment or a field of the form (`/values/<field>`).", body = ProblemDetails),
        (status = 500, description = "It is not known whether the answer is stored. Send the same answer again: it counts once.", body = ProblemDetails),
        (status = 503, description = "This server keeps no questions.", body = ProblemDetails),
    ),
)]
pub async fn answer_question(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Extension(tenant): Extension<TenantContext>,
    Path((_org, _ws, id)): Path<(String, String, String)>,
    ApiJson(request): ApiJson<AnswerQuestionRequest>,
) -> ApiResult<Json<Question>> {
    let scope = request_scope(&tenant)?;
    let id = question_id(&id)?;
    let questions = state.questions()?;
    let caller = caller(&state, &auth, &tenant).await?;
    let answer = Answer {
        choice: request.choice,
        values: request.values.unwrap_or_default(),
        comment: request.comment,
    };
    let question = questions
        .answer(
            &scope,
            &caller,
            id,
            answer,
            w3c_trace_context_for_control_queue(),
        )
        .await?;
    Ok(Json(wire(question)))
}

fn question_id(raw: &str) -> Result<QuestionId, ApiError> {
    QuestionId::parse(raw)
        .map_err(|e| ApiError::validation_message(format!("Invalid question ID: {e}")))
}

/// Who asks. Only a user account is a person; a static key and a service account
/// are programs.
async fn caller(
    state: &AppState,
    auth: &AuthContext,
    tenant: &TenantContext,
) -> Result<QuestionCaller, ApiError> {
    let role = tenant
        .workspace_role
        .ok_or_else(|| ApiError::Forbidden("workspace role required".to_owned()))?
        .role;
    let via = match auth.auth_method {
        AuthMethod::Session { .. } => Some(AnswerVia::Session),
        AuthMethod::Jwt => Some(AnswerVia::Jwt),
        AuthMethod::Pat => Some(AnswerVia::Pat),
        AuthMethod::ApiKey => None,
    };
    let person = match (&auth.principal, via) {
        (Principal::User(id), Some(via)) => {
            let email = match &state.auth_backend {
                Some(backend) => match backend.get_user_profile(&id.to_string()).await {
                    Ok(profile) => profile.email_verified.then_some(profile.email),
                    // A signed token can name an account that lives elsewhere.
                    Err(AuthError::UserNotFound) => None,
                    Err(error) => return Err(error.into()),
                },
                None => None,
            };
            Some(Person::new(*id, email.as_deref(), via))
        },
        _ => None,
    };
    Ok(QuestionCaller {
        can_decide: auth.grant.require(Permission::ExecutionAnswer).is_ok(),
        person,
        role,
    })
}

/// The query of a list, and whether it is for the questions of the caller alone.
fn open_questions(params: &ListQuestionsParams) -> Result<(OpenQuestionQuery, bool), ApiError> {
    let mut query = OpenQuestionQuery::new()
        .with_page_size(paging::page_size(params.limit, QuestionPageSize::new)?);
    if let Some(raw) = params.workflow_id.as_deref() {
        let id: WorkflowId = id_filter("workflow_id", "wf", raw)?;
        query = query.with_workflow(id.to_string());
    }
    if let Some(raw) = params.execution_id.as_deref() {
        let id: ExecutionId = id_filter("execution_id", "exe", raw)?;
        query = query.with_execution(id.to_string());
    }
    if let Some(token) = params.cursor.as_deref() {
        let after: Cursor<QuestionId> = token.parse()?;
        query = query.with_cursor(port::QuestionCursor::new(after.at, after.id));
    }
    let is_own = match params.recipient.as_deref() {
        None => false,
        Some("me") => true,
        // The value is likely a person, whose name does not belong in a log.
        Some(_) => {
            return Err(invalid(
                "invalid_for",
                "for names nobody whose questions can be listed",
                "me",
                "<redacted>",
            ));
        },
    };
    Ok((query, is_own))
}

fn list_response(page: QuestionList) -> Result<ListQuestionsResponse, ApiError> {
    let next_cursor = page
        .next_cursor
        .map(|cursor| {
            Cursor {
                at: cursor.asked_at(),
                id: cursor.id(),
            }
            .encode()
        })
        .transpose()?;
    Ok(ListQuestionsResponse {
        items: page.items.into_iter().map(in_list).collect(),
        has_more: next_cursor.is_some(),
        next_cursor,
    })
}

/// A form can be large, and a list has many questions.
fn in_list(view: QuestionView) -> Question {
    Question {
        proposal: None,
        ..shown(view, None)
    }
}

fn wire(view: QuestionView) -> Question {
    let form = view.form();
    shown(view, form)
}

fn shown(view: QuestionView, form: Option<serde_json::Value>) -> Question {
    let asked = view.question;
    let has_form = !asked.form.is_empty();
    Question {
        id: view.id.to_string(),
        execution_id: view.execution_id,
        workflow_id: view.workflow_id,
        node_key: view.node_key,
        text: asked.text,
        details: asked.details,
        choices: asked
            .choices
            .into_iter()
            .map(|choice| QuestionChoice {
                port: String::from(choice.port),
                label: choice.label,
                needs_comment: choice.needs_comment,
                skip_form: choice.skip_form,
            })
            .collect(),
        has_form,
        form,
        proposal: (!asked.proposal.is_empty()).then(|| asked.proposal.into()),
        assignees: asked
            .assignees
            .map(|people| people.into_iter().map(String::from).collect()),
        status: match view.status {
            port::QuestionStatus::Open => QuestionStatus::Open,
            port::QuestionStatus::Answered => QuestionStatus::Answered,
            port::QuestionStatus::Expired => QuestionStatus::Expired,
            port::QuestionStatus::Closed => QuestionStatus::Closed,
        },
        asked_at: rfc3339(view.asked_at),
        expires_at: view.expires_at.map(rfc3339),
        settled_at: view.settled_at.map(rfc3339),
        answer: view.answer.map(wire_answer),
        can_answer: view.can_answer,
    }
}

fn wire_answer(answer: GivenAnswer) -> QuestionAnswer {
    QuestionAnswer {
        choice: answer.choice,
        values: (!answer.values.is_empty()).then(|| answer.values.into()),
        comment: answer.comment,
        user_id: answer.user_id,
        email: answer.email,
        via: match answer.via {
            AnswerVia::Session => dto::AnswerVia::Session,
            AnswerVia::Jwt => dto::AnswerVia::Jwt,
            AnswerVia::Pat => dto::AnswerVia::Pat,
            _ => dto::AnswerVia::Unknown,
        },
    }
}

impl From<QuestionServiceError> for ApiError {
    fn from(error: QuestionServiceError) -> Self {
        match error {
            QuestionServiceError::NotFound => Self::NotFound("question not found".to_owned()),
            QuestionServiceError::NotAllowed => {
                Self::Forbidden("this question is for other people".to_owned())
            },
            QuestionServiceError::NotOpen(question) => Self::QuestionNotOpen {
                question: Box::new(wire(*question)),
            },
            QuestionServiceError::Invalid(error) => {
                if let InvalidAnswer::InvalidValues(values) = error {
                    let errors = values.into_iter().map(|value| {
                        let pointer = format!("/values{}", value.path);
                        ValidationFieldError::field(value.code, value.message, pointer)
                    });
                    return Self::InvalidAnswer {
                        errors: errors.collect(),
                    };
                }
                let (code, pointer) = match error {
                    InvalidAnswer::UnknownChoice => ("unknown_choice", "/choice"),
                    InvalidAnswer::CommentMissing => ("comment_missing", "/comment"),
                    InvalidAnswer::CommentTooLong => ("comment_too_long", "/comment"),
                    InvalidAnswer::NulCharacter => ("comment_nul_character", "/comment"),
                    InvalidAnswer::ValuesNotTaken => ("values_not_taken", "/values"),
                    InvalidAnswer::TooLarge => ("answer_too_large", "/values"),
                    _ => ("invalid_answer", ""),
                };
                Self::InvalidAnswer {
                    errors: vec![ValidationFieldError::field(
                        code,
                        error.to_string(),
                        pointer,
                    )],
                }
            },
            QuestionServiceError::Store(error) => Self::Storage(error),
            _ => Self::Internal("the stored question cannot be read".to_owned()),
        }
    }
}
