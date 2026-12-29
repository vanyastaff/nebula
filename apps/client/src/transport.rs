//! HTTP adapter shared by the two hosts. No redirects or automatic mutation replay.

use nebula_api_contract::v1::{
    auth::{LoginRequest, LoginResponse},
    execution::{
        ExecutionDetailResponse, ExecutionResponse, ListExecutionsResponse, StartExecutionRequest,
    },
    health::VersionInfo,
    me::MeResponse,
    problem::ProblemDetails,
    question::{AnswerQuestionRequest, ListQuestionsResponse, Question},
    workflow::{
        ListWorkflowsResponse, UpdateWorkflowDocumentRequest, UpgradeWorkflowNodeRequest,
        UpgradeWorkflowNodeResponse, WorkflowDocumentResponse, WorkflowResponse,
    },
};
use serde::{Serialize, de::DeserializeOwned};
use std::{collections::BTreeMap, sync::Arc};
use url::Url;
use zeroize::Zeroizing;

const MAX_BODY: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    #[error("Use an HTTPS server address, or HTTP on loopback, without credentials or a query.")]
    Configuration,
    #[error(
        "The server could not be reached. Check the address, connection and browser CORS policy."
    )]
    ReadFailed,
    #[error("The write may have reached the server. Read its state before trying again.")]
    OutcomeUnknown,
    #[error("The server version changed. Read the current version and review your draft.")]
    Conflict,
    #[error("Sign in again; this session is no longer authorized.")]
    Unauthorized,
    #[error("Your account does not have permission for this operation.")]
    Forbidden,
    #[error("This server does not support the required client contract.")]
    Unsupported,
    #[error("The server response does not match the expected contract.")]
    InvalidResponse,
    #[error("Enter your authenticator code and sign in again.")]
    MfaRequired,
    #[error(
        "Browser password login requires the same origin as this page. Use a PAT for an operator-approved remote origin."
    )]
    #[cfg(target_arch = "wasm32")]
    BrowserOrigin,
    #[error("The question takes no answer any more.")]
    QuestionClosed,
    #[error("The server did not accept the answer. Check what is marked.")]
    AnswerRefused(Vec<FieldError>),
    #[error("The server rejected the request (HTTP {0}).")]
    Rejected(u16),
}

/// What the server does not accept in an answer, and where it stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FieldError {
    /// JSON Pointer into the request, such as `/values/sum`.
    pub(crate) pointer: String,
    pub(crate) detail: String,
}

pub(crate) enum SignIn {
    Password(LoginRequest),
    Token(Zeroizing<String>),
}

struct Authority {
    bearer: Option<Zeroizing<String>>,
    csrf: Option<Zeroizing<String>>,
    #[cfg(not(target_arch = "wasm32"))]
    cookie: Option<Zeroizing<String>>,
}

#[derive(Clone)]
pub(crate) struct Connection {
    endpoint: Url,
    authority: Arc<Authority>,
    #[cfg(not(target_arch = "wasm32"))]
    client: reqwest::Client,
}

pub(crate) struct SignedIn {
    pub(crate) connection: Connection,
    pub(crate) profile: MeResponse,
}

struct WireResponse {
    status: u16,
    content_type: String,
    body: Zeroizing<Vec<u8>>,
    #[cfg(not(target_arch = "wasm32"))]
    cookies: Vec<Zeroizing<String>>,
}

impl Connection {
    pub(crate) fn new(endpoint: &str) -> Result<Self, Failure> {
        let mut endpoint = Url::parse(endpoint.trim()).map_err(|_| Failure::Configuration)?;
        let loopback = match endpoint.host() {
            Some(url::Host::Ipv4(address)) => address.is_loopback(),
            Some(url::Host::Ipv6(address)) => address.is_loopback(),
            Some(url::Host::Domain(host)) => host == "localhost",
            None => false,
        };
        if (endpoint.scheme() != "https" && !(endpoint.scheme() == "http" && loopback))
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(Failure::Configuration);
        }
        let path = format!("{}/", endpoint.path().trim_end_matches('/'));
        endpoint.set_path(&path);
        #[cfg(not(target_arch = "wasm32"))]
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|_| Failure::Configuration)?;
        Ok(Self {
            endpoint,
            authority: Arc::new(Authority {
                bearer: None,
                csrf: None,
                #[cfg(not(target_arch = "wasm32"))]
                cookie: None,
            }),
            #[cfg(not(target_arch = "wasm32"))]
            client,
        })
    }

    pub(crate) fn endpoint(&self) -> &str {
        self.endpoint.as_str()
    }

    fn url(&self, segments: &[&str]) -> Result<Url, Failure> {
        let mut url = self.endpoint.clone();
        for segment in segments {
            if segment.is_empty()
                || matches!(*segment, "." | "..")
                || segment.chars().any(char::is_control)
            {
                return Err(Failure::Configuration);
            }
        }
        url.path_segments_mut()
            .map_err(|()| Failure::Configuration)?
            .pop_if_empty()
            .extend(["api", "v1"])
            .extend(segments.iter().copied());
        Ok(url)
    }

    pub(crate) async fn sign_in(mut self, intent: SignIn) -> Result<SignedIn, Failure> {
        let version: VersionInfo = self
            .read(
                self.endpoint
                    .join("version")
                    .map_err(|_| Failure::Configuration)?,
            )
            .await?;
        if version.name != "nebula" {
            return Err(Failure::Unsupported);
        }
        match intent {
            SignIn::Token(token) => {
                if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
                    return Err(Failure::Configuration);
                }
                self.authority = Arc::new(Authority {
                    bearer: Some(token),
                    csrf: None,
                    #[cfg(not(target_arch = "wasm32"))]
                    cookie: None,
                });
            },
            SignIn::Password(request) => {
                #[cfg(target_arch = "wasm32")]
                {
                    let origin = web_sys::window()
                        .ok_or(Failure::BrowserOrigin)?
                        .location()
                        .origin()
                        .map_err(|_| Failure::BrowserOrigin)?;
                    if self.endpoint.origin().ascii_serialization() != origin {
                        return Err(Failure::BrowserOrigin);
                    }
                }
                let body = Zeroizing::new(
                    serde_json::to_vec(&request).map_err(|_| Failure::Configuration)?,
                );
                let response = self
                    .exchange("POST", self.url(&["auth", "login"])?, Some(&body), None)
                    .await?;
                if response.status == 202 {
                    return Err(Failure::MfaRequired);
                }
                let login: LoginResponse = decode(&response, false, &[200])?;
                #[cfg(not(target_arch = "wasm32"))]
                let cookie = session_cookie(&response.cookies)?;
                self.authority = Arc::new(Authority {
                    bearer: None,
                    csrf: Some(Zeroizing::new(login.csrf_token.clone())),
                    #[cfg(not(target_arch = "wasm32"))]
                    cookie: Some(cookie),
                });
            },
        }
        let profile = self.read(self.url(&["me"])?).await?;
        Ok(SignedIn {
            connection: self,
            profile,
        })
    }

    pub(crate) async fn list(
        &self,
        org: &str,
        workspace: &str,
        page: usize,
    ) -> Result<ListWorkflowsResponse, Failure> {
        let mut url = self.url(&["orgs", org, "workspaces", workspace, "workflows"])?;
        url.query_pairs_mut()
            .append_pair("page", &page.to_string())
            .append_pair("page_size", "25");
        self.read(url).await
    }
    pub(crate) async fn load(
        &self,
        org: &str,
        workspace: &str,
        workflow: &str,
    ) -> Result<WorkflowDocumentResponse, Failure> {
        let document: WorkflowDocumentResponse = self
            .read(self.url(&["orgs", org, "workspaces", workspace, "workflows", workflow])?)
            .await
            .map_err(|failure| {
                if failure == Failure::InvalidResponse {
                    Failure::Unsupported
                } else {
                    failure
                }
            })?;
        if document.workflow.id != workflow || document.revision == 0 {
            return Err(Failure::InvalidResponse);
        }
        Ok(document)
    }
    pub(crate) async fn save(
        &self,
        org: &str,
        workspace: &str,
        workflow: &str,
        request: &UpdateWorkflowDocumentRequest,
    ) -> Result<WorkflowDocumentResponse, Failure> {
        let document: WorkflowDocumentResponse = self
            .write(
                "PUT",
                self.url(&["orgs", org, "workspaces", workspace, "workflows", workflow])?,
                request,
                None,
                &[200],
            )
            .await?;
        if document.workflow.id != workflow
            || request
                .expected_revision
                .and_then(|value| value.checked_add(1))
                != Some(document.revision)
            || request
                .update
                .definition
                .as_ref()
                .is_some_and(|patch| patch["nodes"] != document.definition["nodes"])
        {
            return Err(Failure::OutcomeUnknown);
        }
        Ok(document)
    }
    pub(crate) async fn publish(
        &self,
        org: &str,
        workspace: &str,
        workflow: &str,
        revision: u64,
    ) -> Result<WorkflowDocumentResponse, Failure> {
        self.switch("activate", org, workspace, workflow, revision)
            .await
    }
    pub(crate) async fn unpublish(
        &self,
        org: &str,
        workspace: &str,
        workflow: &str,
        revision: u64,
    ) -> Result<WorkflowDocumentResponse, Failure> {
        self.switch("deactivate", org, workspace, workflow, revision)
            .await
    }
    /// Drop what was saved since the publication.
    pub(crate) async fn discard(
        &self,
        org: &str,
        workspace: &str,
        workflow: &str,
        revision: u64,
    ) -> Result<WorkflowDocumentResponse, Failure> {
        let url = self.reviewed(org, workspace, workflow, "draft", revision)?;
        let nothing = serde_json::json!({});
        let document: WorkflowDocumentResponse =
            self.write("DELETE", url, &nothing, None, &[200]).await?;
        if document.workflow.id != workflow {
            return Err(Failure::OutcomeUnknown);
        }
        Ok(document)
    }
    /// Move a node to the version of its action that the server has, or ask what
    /// that would do.
    pub(crate) async fn upgrade(
        &self,
        org: &str,
        workspace: &str,
        workflow: &str,
        node: &str,
        request: &UpgradeWorkflowNodeRequest,
    ) -> Result<UpgradeWorkflowNodeResponse, Failure> {
        let url = self.url(&[
            "orgs",
            org,
            "workspaces",
            workspace,
            "workflows",
            workflow,
            "nodes",
            node,
            "upgrade",
        ])?;
        // A preview changes nothing, so it is a read that has a body.
        let answer: UpgradeWorkflowNodeResponse = if request.apply {
            self.write("POST", url, request, None, &[200]).await?
        } else {
            let body = serde_json::to_vec(request).map_err(|_| Failure::Configuration)?;
            let response = self.exchange("POST", url, Some(&body), None).await;
            let response = response.map_err(|failure| match failure {
                Failure::OutcomeUnknown => Failure::ReadFailed,
                other => other,
            })?;
            decode(&response, false, &[200])?
        };
        let is_saved = answer.document.as_ref().is_none_or(|document| {
            document.workflow.id == workflow
                && Some(document.revision) == request.expected_revision.checked_add(1)
        });
        if answer.node != node
            || !is_saved
            || answer.applied != answer.document.is_some()
            || (answer.applied && !request.apply)
        {
            return Err(if request.apply {
                Failure::OutcomeUnknown
            } else {
                Failure::InvalidResponse
            });
        }
        Ok(answer)
    }
    /// The address of an operation on the revision that the operator sees.
    fn reviewed(
        &self,
        org: &str,
        workspace: &str,
        workflow: &str,
        operation: &str,
        revision: u64,
    ) -> Result<Url, Failure> {
        let mut url = self.url(&[
            "orgs",
            org,
            "workspaces",
            workspace,
            "workflows",
            workflow,
            operation,
        ])?;
        url.query_pairs_mut()
            .append_pair("expected_revision", &revision.to_string());
        Ok(url)
    }
    async fn switch(
        &self,
        action: &str,
        org: &str,
        workspace: &str,
        workflow: &str,
        revision: u64,
    ) -> Result<WorkflowDocumentResponse, Failure> {
        let url = self.reviewed(org, workspace, workflow, action, revision)?;
        let _: WorkflowResponse = self
            .write("POST", url, &serde_json::json!({}), None, &[200])
            .await?;
        // Either changes the storage revision; obtain it before another edit/save.
        self.load(org, workspace, workflow)
            .await
            .map_err(|_| Failure::OutcomeUnknown)
    }
    pub(crate) async fn run(
        &self,
        org: &str,
        workspace: &str,
        workflow: &str,
        key: &str,
    ) -> Result<ExecutionResponse, Failure> {
        self.write(
            "POST",
            self.url(&[
                "orgs",
                org,
                "workspaces",
                workspace,
                "workflows",
                workflow,
                "executions",
            ])?,
            &StartExecutionRequest { input: None },
            Some(key),
            &[202],
        )
        .await
    }
    pub(crate) async fn status(
        &self,
        org: &str,
        workspace: &str,
        execution: &str,
    ) -> Result<ExecutionDetailResponse, Failure> {
        let detail: ExecutionDetailResponse = self
            .read(self.url(&[
                "orgs",
                org,
                "workspaces",
                workspace,
                "executions",
                execution,
            ])?)
            .await?;
        if detail.execution.id != execution {
            return Err(Failure::InvalidResponse);
        }
        Ok(detail)
    }
    pub(crate) async fn history(
        &self,
        org: &str,
        workspace: &str,
        workflow: &str,
    ) -> Result<ListExecutionsResponse, Failure> {
        self.read(self.url(&[
            "orgs",
            org,
            "workspaces",
            workspace,
            "workflows",
            workflow,
            "executions",
        ])?)
        .await
    }

    /// Open questions, newest first: those that wait for the operator, or all.
    pub(crate) async fn questions(
        &self,
        org: &str,
        workspace: &str,
        for_everybody: bool,
        cursor: Option<&str>,
    ) -> Result<ListQuestionsResponse, Failure> {
        let mut url = self.url(&["orgs", org, "workspaces", workspace, "questions"])?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("limit", "20");
            if !for_everybody {
                query.append_pair("for", "me");
            }
            if let Some(cursor) = cursor {
                query.append_pair("cursor", cursor);
            }
        }
        self.read(url).await
    }
    pub(crate) async fn question(
        &self,
        org: &str,
        workspace: &str,
        id: &str,
    ) -> Result<Question, Failure> {
        let url = self.url(&["orgs", org, "workspaces", workspace, "questions", id])?;
        let question: Question = self.read(url).await?;
        if question.id != id {
            return Err(Failure::InvalidResponse);
        }
        Ok(question)
    }
    /// Answer a question. The same answer again counts once, so the operator can
    /// repeat it after an unknown outcome.
    pub(crate) async fn answer(
        &self,
        org: &str,
        workspace: &str,
        id: &str,
        request: &AnswerQuestionRequest,
    ) -> Result<Question, Failure> {
        let url = self.url(&[
            "orgs",
            org,
            "workspaces",
            workspace,
            "questions",
            id,
            "answer",
        ])?;
        let body = Zeroizing::new(serde_json::to_vec(request).map_err(|_| Failure::Configuration)?);
        let response = self.exchange("POST", url, Some(&body), None).await?;
        let question: Question =
            decode(&response, true, &[200]).map_err(|failure| match failure {
                Failure::Conflict => Failure::QuestionClosed,
                Failure::Rejected(422) => refused_answer(&response),
                other => other,
            })?;
        if question.id != id || question.answer.is_none() {
            return Err(Failure::OutcomeUnknown);
        }
        Ok(question)
    }

    async fn read<T: DeserializeOwned>(&self, url: Url) -> Result<T, Failure> {
        decode(&self.exchange("GET", url, None, None).await?, false, &[200])
    }
    async fn write<T: DeserializeOwned>(
        &self,
        method: &str,
        url: Url,
        body: &impl Serialize,
        key: Option<&str>,
        statuses: &[u16],
    ) -> Result<T, Failure> {
        let body = Zeroizing::new(serde_json::to_vec(body).map_err(|_| Failure::Configuration)?);
        decode(
            &self.exchange(method, url, Some(&body), key).await?,
            true,
            statuses,
        )
    }

    #[tracing::instrument(name = "client.http", skip_all)]
    async fn exchange(
        &self,
        method: &str,
        url: Url,
        body: Option<&[u8]>,
        key: Option<&str>,
    ) -> Result<WireResponse, Failure> {
        let mutation = method != "GET";
        let failure = || {
            if mutation {
                Failure::OutcomeUnknown
            } else {
                Failure::ReadFailed
            }
        };
        let mut headers = BTreeMap::new();
        headers.insert("accept".to_owned(), "application/json".to_owned());
        if body.is_some() {
            headers.insert("content-type".into(), "application/json".into());
        }
        if let Some(token) = &self.authority.bearer {
            headers.insert("authorization".into(), format!("Bearer {}", token.as_str()));
        }
        if let Some(csrf) = &self.authority.csrf {
            headers.insert("x-csrf-token".into(), csrf.to_string());
        }
        if let Some(key) = key {
            headers.insert("idempotency-key".into(), key.to_owned());
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Some(cookie) = &self.authority.cookie {
                headers.insert("cookie".into(), cookie.to_string());
            }
            let mut request = self.client.request(
                reqwest::Method::from_bytes(method.as_bytes())
                    .map_err(|_| Failure::Configuration)?,
                url,
            );
            for (name, value) in &headers {
                let mut header = reqwest::header::HeaderValue::from_str(value)
                    .map_err(|_| Failure::Configuration)?;
                header.set_sensitive(true);
                request = request.header(name.as_str(), header);
            }
            if let Some(body) = body {
                request = request.body(body.to_vec());
            }
            let mut response = request.send().await.map_err(|_| failure())?;
            let status = response.status().as_u16();
            let content_type = response
                .headers()
                .get("content-type")
                .and_then(|header| header.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let cookies = response
                .headers()
                .get_all("set-cookie")
                .iter()
                .filter_map(|header| header.to_str().ok())
                .map(|header| Zeroizing::new(header.to_owned()))
                .collect();
            let mut bytes = Zeroizing::new(Vec::new());
            while let Some(chunk) = response.chunk().await.map_err(|_| failure())? {
                if chunk.len() > MAX_BODY.saturating_sub(bytes.len()) {
                    return Err(failure());
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(WireResponse {
                status,
                content_type,
                body: bytes,
                cookies,
            })
        }
        #[cfg(target_arch = "wasm32")]
        {
            let headers =
                serde_wasm_bindgen::to_value(&headers).map_err(|_| Failure::Configuration)?;
            let body = body.map(|body| String::from_utf8_lossy(body).into_owned());
            let value = browser_fetch(
                url.as_str(),
                method,
                headers,
                body,
                self.authority.bearer.is_none(),
                MAX_BODY as u32,
            )
            .await
            .map_err(|_| failure())?;
            let response: BrowserResponse =
                serde_wasm_bindgen::from_value(value).map_err(|_| failure())?;
            Ok(WireResponse {
                status: response.status,
                content_type: response.content_type,
                body: Zeroizing::new(response.body.into_bytes()),
            })
        }
    }
}

fn decode<T: DeserializeOwned>(
    response: &WireResponse,
    mutation: bool,
    statuses: &[u16],
) -> Result<T, Failure> {
    let invalid = || {
        if mutation {
            Failure::OutcomeUnknown
        } else {
            Failure::InvalidResponse
        }
    };
    let mime = response
        .content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim();
    if statuses.contains(&response.status) && mime == "application/json" {
        return serde_json::from_slice(&response.body).map_err(|_| invalid());
    }
    if mime != "application/problem+json" {
        return Err(invalid());
    }
    let problem: ProblemDetails = serde_json::from_slice(&response.body).map_err(|_| invalid())?;
    if problem.status != response.status {
        return Err(invalid());
    }
    Err(match response.status {
        401 => Failure::Unauthorized,
        403 => Failure::Forbidden,
        409 => Failure::Conflict,
        501 => Failure::Unsupported,
        500..=599 if mutation => Failure::OutcomeUnknown,
        status => Failure::Rejected(status),
    })
}

/// Why the server did not take an answer, as far as it says so.
fn refused_answer(response: &WireResponse) -> Failure {
    let problem = serde_json::from_slice::<ProblemDetails>(&response.body);
    let errors = problem.ok().and_then(|problem| problem.errors);
    let errors: Vec<_> = errors
        .into_iter()
        .flatten()
        .map(|error| FieldError {
            pointer: error.pointer.unwrap_or_default(),
            detail: error.detail,
        })
        .collect();
    if errors.is_empty() {
        return Failure::Rejected(response.status);
    }
    Failure::AnswerRefused(errors)
}

#[cfg(not(target_arch = "wasm32"))]
fn session_cookie(cookies: &[Zeroizing<String>]) -> Result<Zeroizing<String>, Failure> {
    let mut values = BTreeMap::new();
    for cookie in cookies {
        let pair = cookie.split(';').next().ok_or(Failure::InvalidResponse)?;
        let (name, value) = pair.split_once('=').ok_or(Failure::InvalidResponse)?;
        if matches!(name, "__Host-nebula-session" | "__Host-nebula-csrf")
            && (value.is_empty()
                || !value
                    .bytes()
                    .all(|byte| byte.is_ascii_graphic() && byte != b';')
                || values.insert(name, value).is_some())
        {
            return Err(Failure::InvalidResponse);
        }
    }
    if values.len() != 2 {
        return Err(Failure::InvalidResponse);
    }
    Ok(Zeroizing::new(
        values
            .into_iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; "),
    ))
}

#[cfg(target_arch = "wasm32")]
#[derive(serde::Deserialize)]
struct BrowserResponse {
    status: u16,
    content_type: String,
    body: String,
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen(inline_js = r#"
export async function browser_fetch(url, method, headers, body, session, maxBody) {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), 30000);
    try {
        const response = await fetch(url, {method, headers: Object.fromEntries(headers), body,
            redirect: 'error', cache: 'no-store', credentials: session ? 'same-origin' : 'omit', signal: controller.signal});
        const reader = response.body.getReader();
        const chunks = []; let size = 0;
        for (;;) {
            const {done, value} = await reader.read(); if (done) break;
            size += value.length;
            if (size > maxBody) { await reader.cancel(); throw new Error('Response too large'); }
            chunks.push(value);
        }
        const bytes = new Uint8Array(size); let offset = 0;
        for (const chunk of chunks) { bytes.set(chunk, offset); offset += chunk.length; }
        return {status: response.status, content_type: response.headers.get('content-type') || '', body: new TextDecoder('utf-8', {fatal:true}).decode(bytes)};
    } finally { clearTimeout(timer); }
}
"#)]
extern "C" {
    #[wasm_bindgen::prelude::wasm_bindgen(catch)]
    async fn browser_fetch(
        url: &str,
        method: &str,
        headers: wasm_bindgen::JsValue,
        body: Option<String>,
        session: bool,
        max_body: u32,
    ) -> Result<wasm_bindgen::JsValue, wasm_bindgen::JsValue>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_json, header, method, path, query_param},
    };

    /// Uses only an isolated, operator-enrolled test deployment; never a production account.
    #[tokio::test]
    #[ignore = "requires isolated SQLite server; see apps/client/README.md"]
    async fn live_existing_server_edit_conflict_publish_run_and_persisted_output() {
        use crate::document::Draft;
        use nebula_api_contract::v1::{
            auth::SecretString,
            execution::{ExecutionNodeOutput, ExecutionStatus},
            workflow::{CreateWorkflowRequest, WorkflowState},
        };
        let endpoint =
            std::env::var("NEBULA_CLIENT_TEST_ENDPOINT").expect("isolated test endpoint required");
        let signed_in = Connection::new(&endpoint)
            .unwrap()
            .sign_in(SignIn::Password(LoginRequest {
                email: "client-acceptance@example.test".into(),
                password: SecretString::new("isolated-client-acceptance-password".into()),
                totp: None,
            }))
            .await
            .unwrap();
        let connection = signed_in.connection;
        let name = format!("Client acceptance {}", uuid::Uuid::new_v4());
        let created: WorkflowResponse = connection.write("POST", connection.url(&["orgs", "personal", "workspaces", "default", "workflows"]).unwrap(),
            &CreateWorkflowRequest { name:name.clone(), description:None, definition:serde_json::json!({
                "nodes":[{"id":"transform","name":"Transform","plugin_key":"core","action_key":"json_transform","parameters":{
                    "data":{"data":{"value":1},"operations":[]}
                }}],"connections":[]
            }) }, None, &[201]).await.unwrap();
        let listed = connection.list("personal", "default", 1).await.unwrap();
        assert!(
            listed
                .workflows
                .iter()
                .any(|workflow| workflow.id == created.id)
        );
        let loaded = connection
            .load("personal", "default", &created.id)
            .await
            .unwrap();
        let mut draft = Draft::new(loaded).unwrap();
        draft.edit("transform", "data", r#"{"value":2}"#).unwrap();
        let mut competing = draft.save_request();
        competing.update.definition.as_mut().unwrap()["nodes"][0]["parameters"]["data"]["data"] =
            serde_json::json!({"value":3});
        connection
            .save("personal", "default", &created.id, &competing)
            .await
            .unwrap();
        assert_eq!(
            connection
                .save("personal", "default", &created.id, &draft.save_request())
                .await
                .unwrap_err(),
            Failure::Conflict
        );
        assert!(draft.dirty());
        draft.remote = Some(
            connection
                .load("personal", "default", &created.id)
                .await
                .unwrap(),
        );
        draft.reapply().unwrap();
        let saved = connection
            .save("personal", "default", &created.id, &draft.save_request())
            .await
            .unwrap();
        assert_eq!(saved.revision, 3);
        let published = connection
            .publish("personal", "default", &created.id, saved.revision)
            .await
            .unwrap();
        assert_eq!(
            published.definition["nodes"][0]["parameters"]["data"]["data"],
            serde_json::json!({"value":2})
        );
        let key = uuid::Uuid::new_v4().to_string();
        let receipt = connection
            .run("personal", "default", &created.id, &key)
            .await
            .unwrap();
        let replay = connection
            .run("personal", "default", &created.id, &key)
            .await
            .unwrap();
        assert_eq!(receipt.id, replay.id);
        let status = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                let status = connection
                    .status("personal", "default", &receipt.id)
                    .await
                    .unwrap();
                if matches!(
                    status.execution.status,
                    ExecutionStatus::Completed | ExecutionStatus::Failed
                ) {
                    break status;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("worker must reach persisted terminal status");
        assert_eq!(status.execution.status, ExecutionStatus::Completed);
        assert!(
            matches!(&status.nodes["transform"].output, Some(ExecutionNodeOutput::Inline { value }) if value == &serde_json::json!({"value":2}))
        );
        let history = connection
            .history("personal", "default", &created.id)
            .await
            .unwrap();
        assert_eq!(history.items.len(), 1);
        assert_eq!(history.items[0].id, receipt.id);

        // Edited while it is published, taken back, edited again and unpublished.
        let published_nodes = published.definition["nodes"].clone();
        let mut draft = Draft::new(published).unwrap();
        draft.edit("transform", "data", r#"{"value":4}"#).unwrap();
        let saved = connection
            .save("personal", "default", &created.id, &draft.save_request())
            .await
            .unwrap();
        assert_eq!(saved.workflow.state, Some(WorkflowState::Active));
        assert!(saved.workflow.has_draft);
        let discarded = connection
            .discard("personal", "default", &created.id, saved.revision)
            .await
            .unwrap();
        assert!(!discarded.workflow.has_draft);
        assert_eq!(discarded.definition["nodes"], published_nodes);
        let mut draft = Draft::new(discarded).unwrap();
        draft.edit("transform", "data", r#"{"value":5}"#).unwrap();
        let saved = connection
            .save("personal", "default", &created.id, &draft.save_request())
            .await
            .unwrap();
        let unpublished = connection
            .unpublish("personal", "default", &created.id, saved.revision)
            .await
            .unwrap();
        assert_eq!(unpublished.workflow.state, Some(WorkflowState::Inactive));
        assert_eq!(unpublished.definition["nodes"], saved.definition["nodes"]);
    }
    #[test]
    fn endpoints_cannot_smuggle_authority_or_use_cleartext_remote_transport() {
        for url in [
            "http://remote.test",
            "https://user:secret@example.test",
            "https://example.test/?token=secret",
            "https://example.test/#secret",
        ] {
            assert!(Connection::new(url).is_err());
        }
        let connection = Connection::new("http://127.0.0.1:8000/prefix").unwrap();
        assert_eq!(
            connection
                .url(&["orgs", "a/b", "workspaces", "ws"])
                .unwrap()
                .as_str(),
            "http://127.0.0.1:8000/prefix/api/v1/orgs/a%2Fb/workspaces/ws"
        );
    }
    #[tokio::test]
    async fn token_sign_in_probes_root_version_then_authenticates_the_profile() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/version"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"name":"nebula","version":"0.33.0"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/me"))
            .and(header("authorization", "Bearer isolated-fixture-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "user_id":"user_fixture", "email":"fixture@example.test",
                "display_name":"Fixture", "email_verified":true,
                "mfa_enabled":false, "tokens_count":1
            })))
            .expect(1)
            .mount(&server)
            .await;
        let signed_in = Connection::new(&server.uri())
            .unwrap()
            .sign_in(SignIn::Token(Zeroizing::new(
                "isolated-fixture-token".into(),
            )))
            .await
            .unwrap();
        assert_eq!(signed_in.profile.user_id, "user_fixture");
    }

    #[tokio::test]
    async fn mutation_redirect_never_reaches_a_second_destination_and_is_uncertain() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(
                "/api/v1/orgs/org/workspaces/ws/workflows/wf/executions",
            ))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/redirected", server.uri())),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/redirected"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let result = Connection::new(&server.uri())
            .unwrap()
            .run("org", "ws", "wf", "one-intent")
            .await;
        assert_eq!(result.unwrap_err(), Failure::OutcomeUnknown);
    }
    #[tokio::test]
    async fn publication_is_changed_at_the_revision_that_the_operator_sees() {
        let document = serde_json::json!({
            "id": "wf", "name": "Test", "created_at": 0, "updated_at": 0,
            "revision": 8, "definition": { "id": "wf", "nodes": [] }
        });
        let connection = async |verb: &str, route: &str| {
            let server = MockServer::start().await;
            let workflow = "/api/v1/orgs/org/workspaces/ws/workflows/wf";
            Mock::given(method(verb))
                .and(path(format!("{workflow}/{route}")))
                .and(query_param("expected_revision", "7"))
                .respond_with(ResponseTemplate::new(200).set_body_json(&document))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path(workflow))
                .respond_with(ResponseTemplate::new(200).set_body_json(&document))
                .mount(&server)
                .await;
            (Connection::new(&server.uri()).unwrap(), server)
        };
        let (published, _server) = connection("POST", "activate").await;
        let (unpublished, _other) = connection("POST", "deactivate").await;
        let (discarded, _third) = connection("DELETE", "draft").await;
        for answer in [
            published.publish("org", "ws", "wf", 7).await,
            unpublished.unpublish("org", "ws", "wf", 7).await,
            discarded.discard("org", "ws", "wf", 7).await,
        ] {
            assert_eq!(answer.unwrap().revision, 8);
        }
    }
    #[tokio::test]
    async fn only_a_saved_upgrade_of_a_node_can_have_an_uncertain_outcome() {
        let answer = |applied: bool| {
            let mut answer = serde_json::json!({
                "node": "send", "action_key": "mail.send",
                "from_version": "1.0.0", "to_version": "2.0.0",
                "parameters": { "data": {} }, "changes": [], "errors": [], "applied": applied,
            });
            if applied {
                answer["document"] = serde_json::json!({
                    "id": "wf", "name": "Test", "created_at": 0, "updated_at": 0,
                    "revision": 8, "definition": { "id": "wf", "nodes": [] }
                });
            }
            answer
        };
        let upgrade = async |apply: bool, status: u16, body: serde_json::Value| {
            let server = MockServer::start().await;
            let request = UpgradeWorkflowNodeRequest {
                expected_revision: 7,
                apply,
                from_version: None,
                to_version: None,
            };
            Mock::given(method("POST"))
                .and(path(
                    "/api/v1/orgs/org/workspaces/ws/workflows/wf/nodes/send/upgrade",
                ))
                .and(body_json(&request))
                .respond_with(ResponseTemplate::new(status).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;
            let connection = Connection::new(&server.uri()).unwrap();
            let answer = connection
                .upgrade("org", "ws", "wf", "send", &request)
                .await;
            answer.map(|it| it.document.map(|document| document.revision))
        };
        assert_eq!(upgrade(false, 200, answer(false)).await, Ok(None));
        assert_eq!(upgrade(true, 200, answer(true)).await, Ok(Some(8)));
        // There was nothing to save.
        assert_eq!(upgrade(true, 200, answer(false)).await, Ok(None));
        assert_eq!(
            upgrade(false, 200, answer(true)).await,
            Err(Failure::InvalidResponse)
        );
        for (apply, failure) in [
            (false, Failure::InvalidResponse),
            (true, Failure::OutcomeUnknown),
        ] {
            let broken = serde_json::json!("not an answer");
            assert_eq!(upgrade(apply, 200, broken).await, Err(failure));
        }
    }
    #[tokio::test]
    async fn an_answer_says_what_became_of_it() {
        let request = AnswerQuestionRequest {
            choice: "yes".into(),
            values: None,
            comment: None,
        };
        let answer = async |status: u16, mime: &str, body: serde_json::Value| {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path(
                    "/api/v1/orgs/org/workspaces/ws/questions/qst_1/answer",
                ))
                .and(body_json(&request))
                .respond_with(ResponseTemplate::new(status).set_body_raw(body.to_string(), mime))
                .expect(1)
                .mount(&server)
                .await;
            let connection = Connection::new(&server.uri()).unwrap();
            let answer = connection.answer("org", "ws", "qst_1", &request).await;
            answer.map(|question| question.id)
        };
        let question = |id: &str| {
            serde_json::json!({
                "id": id, "execution_id": "exe_1", "workflow_id": "wf_1", "node_key": "ask",
                "text": "Pay?", "choices": [], "status": "answered", "can_answer": false,
                "asked_at": "2026-12-24T09:30:00Z",
                "answer": {"choice": "yes", "user_id": "usr_1", "via": "session"}
            })
        };
        let json = "application/json";
        assert_eq!(
            answer(200, json, question("qst_1")).await,
            Ok("qst_1".into())
        );
        assert_eq!(
            answer(200, json, question("qst_2")).await,
            Err(Failure::OutcomeUnknown)
        );
        let problem = |status: u16, errors: serde_json::Value| {
            serde_json::json!({
                "type": "about:blank", "title": "T", "status": status, "errors": errors
            })
        };
        let mime = "application/problem+json";
        let errors = serde_json::json!([
            {"code": "required", "detail": "field is required", "pointer": "/values/sum"}
        ]);
        let refused = Failure::AnswerRefused(vec![FieldError {
            pointer: "/values/sum".into(),
            detail: "field is required".into(),
        }]);
        for (status, errors, failure) in [
            (409, serde_json::json!([]), Failure::QuestionClosed),
            (422, errors, refused),
            (422, serde_json::json!([]), Failure::Rejected(422)),
            (500, serde_json::json!([]), Failure::OutcomeUnknown),
            (403, serde_json::json!([]), Failure::Forbidden),
        ] {
            assert_eq!(
                answer(status, mime, problem(status, errors)).await,
                Err(failure)
            );
        }
    }
    #[tokio::test]
    async fn uncertain_start_reuses_the_same_key_only_on_explicit_reconciliation() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("idempotency-key", "same-intent"))
            .respond_with(ResponseTemplate::new(202).set_body_string("truncated receipt"))
            .expect(1)
            .mount(&server)
            .await;
        let connection = Connection::new(&server.uri()).unwrap();
        assert_eq!(
            connection
                .run("org", "ws", "wf", "same-intent")
                .await
                .unwrap_err(),
            Failure::OutcomeUnknown
        );
        server.verify().await;
        server.reset().await;
        Mock::given(method("POST")).and(header("idempotency-key", "same-intent"))
            .respond_with(ResponseTemplate::new(202).set_body_json(serde_json::json!({"id":"exe_one","workflow_id":"wf","status":"Created","started_at":0}))).expect(1).mount(&server).await;
        assert_eq!(
            connection
                .run("org", "ws", "wf", "same-intent")
                .await
                .unwrap()
                .id,
            "exe_one"
        );
    }
    #[tokio::test]
    async fn old_servers_without_document_revision_are_explicitly_unsupported() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id":"wf","name":"Old server","created_at":0,"updated_at":0}),
            ))
            .mount(&server)
            .await;
        assert_eq!(
            Connection::new(&server.uri())
                .unwrap()
                .load("org", "ws", "wf")
                .await
                .unwrap_err(),
            Failure::Unsupported
        );
    }
}
