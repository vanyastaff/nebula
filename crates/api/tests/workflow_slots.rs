//! What the API says about a workflow whose slots hold nothing it can run with.

mod common;

use std::sync::{Arc, OnceLock};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use common::{
    TEST_CSRF_COOKIE, TEST_CSRF_TOKEN, create_state_with_port_handles, create_test_jwt,
    make_valid_workflow_definition, port_scope, ws_path,
};
use nebula_action::{
    Action, ActionContext, ActionError, ActionFactory, ActionMetadata, ActionResult,
    InstanceFactory, StatelessAction, effect::ActionEffectContract,
};
use nebula_api::{ApiConfig, AppState, app};
use nebula_core::{CredentialId, WorkflowId};
use nebula_credential::{AnyCredential, ApiKeyCredential};
use nebula_engine::{
    BindingResolutionError, BindingResolutionFuture, ExecutionBindingResolver, SlotFault,
    UnfilledSlot, UnfilledSlots,
};
use nebula_execution::{
    BindingContractVersion, CredentialBindingContractV2, ExecutionBindingEntryV2,
    ExecutionBindingManifestV2, ExecutionBindingSiteV2, ExecutionBindingTargetV2,
};
use nebula_plugin::{
    FrozenPluginRegistry, PlanBindingContract, PlanBindingRequirement,
    PlanBindingSelectorProvenance, PlanBindingSite, Plugin, PluginManifest, PluginRegistry,
    ResolvedPlugin,
};
use serde_json::{Value, json};
use tower::ServiceExt;

/// Sends something as somebody, so it needs an account.
struct SendAs;

impl Action for SendAs {
    const KEY: &'static str = "core.send_as";
    type Input = Value;
    type Output = Value;

    fn metadata() -> ActionMetadata {
        ActionMetadata::new(
            nebula_action::metadata_name!("Send as"),
            "Sends as somebody",
        )
        .with_effect_contract(ActionEffectContract::ReadOnly)
    }

    fn dependencies() -> &'static nebula_core::Dependencies {
        static DEPENDENCIES: OnceLock<nebula_core::Dependencies> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            nebula_core::Dependencies::new().slot_field(nebula_core::SlotField {
                slot_key: "account",
                default_id: "account",
                kind: nebula_core::SlotKind::Credential {
                    type_id: std::any::TypeId::of::<ApiKeyCredential>(),
                    type_name: std::any::type_name::<ApiKeyCredential>(),
                    key: nebula_credential::key_of::<ApiKeyCredential>(),
                },
                required: true,
                lazy: false,
                purpose: None,
            })
        })
    }
}

impl StatelessAction for SendAs {
    async fn execute(
        &self,
        input: Value,
        _context: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<Value>, ActionError> {
        Ok(ActionResult::success(input))
    }
}

#[derive(Debug)]
struct Core(PluginManifest);

impl Plugin for Core {
    fn manifest(&self) -> &PluginManifest {
        &self.0
    }

    fn actions(&self) -> Vec<Arc<dyn ActionFactory>> {
        vec![Arc::new(
            InstanceFactory::new(SendAs).expect("the action admits"),
        )]
    }

    fn credentials(&self) -> Vec<Arc<dyn AnyCredential>> {
        vec![Arc::new(ApiKeyCredential)]
    }
}

fn registry() -> Arc<FrozenPluginRegistry> {
    let manifest = PluginManifest::builder("core", "Core").build();
    let mut plugins = PluginRegistry::new();
    plugins
        .register(Arc::new(
            ResolvedPlugin::from(Core(manifest.expect("manifest"))).expect("plugin resolves"),
        ))
        .expect("plugin registers");
    let digest = nebula_core::ArtifactSetDigest::from_bytes([0x71; 32]);
    Arc::new(
        plugins
            .freeze(digest, "1.0.0".parse().expect("version"))
            .expect("registry freezes"),
    )
}

/// The credentials of a workspace: the ids it has, unless its store is down.
#[derive(Default)]
struct Credentials(std::sync::Mutex<Option<Vec<CredentialId>>>);

impl Credentials {
    fn become_(&self, state: Option<Vec<CredentialId>>) {
        *self.0.lock().unwrap() = state;
    }

    fn find(&self, slot: &PlanBindingRequirement) -> Result<CredentialId, SlotFault> {
        let known = self.0.lock().unwrap().clone().unwrap_or_default();
        if slot.selector_provenance() == PlanBindingSelectorProvenance::DefaultName {
            return Err(SlotFault::Empty);
        }
        CredentialId::parse(slot.selector())
            .ok()
            .filter(|chosen| known.contains(chosen))
            .ok_or(SlotFault::NotFound)
    }
}

impl ExecutionBindingResolver for Credentials {
    fn resolve<'a>(
        &'a self,
        scope: &'a nebula_storage_port::Scope,
        slots: &'a [PlanBindingRequirement],
    ) -> BindingResolutionFuture<'a> {
        assert_eq!(*scope, port_scope(), "the slots of the caller's workspace");
        if self.0.lock().unwrap().is_none() {
            return Box::pin(async { Err(BindingResolutionError::Unavailable) });
        }
        let mut filled = Vec::new();
        let mut unfilled = Vec::new();
        for slot in slots {
            match self.find(slot) {
                Ok(id) => filled.push(entry(slot, id)),
                Err(fault) => unfilled.push(UnfilledSlot::new(slot.clone(), fault)),
            }
        }
        let answer = match UnfilledSlots::new(unfilled) {
            Some(slots) => Err(BindingResolutionError::Unfilled(slots)),
            None => Ok(ExecutionBindingManifestV2::new(filled).unwrap()),
        };
        Box::pin(async { answer })
    }
}

fn entry(slot: &PlanBindingRequirement, id: CredentialId) -> ExecutionBindingEntryV2 {
    let (PlanBindingSite::Node(node), PlanBindingContract::Credential { key, version, .. }) =
        (slot.site(), slot.contract())
    else {
        panic!("the fixture has credential slots of nodes only");
    };
    ExecutionBindingEntryV2::new(
        ExecutionBindingSiteV2::Node(node.clone()),
        slot.slot_key(),
        ExecutionBindingTargetV2::Credential {
            credential_id: id,
            contract: CredentialBindingContractV2::new(
                key.clone(),
                BindingContractVersion::parse(&version.to_string()).unwrap(),
                [],
            ),
        },
    )
    .unwrap()
}

/// The API over one workflow with two nodes that need an account.
struct Editor {
    state: AppState,
    workflow: WorkflowId,
    credentials: Arc<Credentials>,
}

impl Editor {
    /// `accounts` is what the nodes `first` and `second` name.
    async fn open(accounts: [Option<CredentialId>; 2]) -> Self {
        let (state, stores) = create_state_with_port_handles().await;
        let credentials = Arc::new(Credentials::default());
        credentials.become_(Some(accounts.into_iter().flatten().collect()));
        let state = stores.with_build(state, registry(), credentials.clone());
        let workflow = WorkflowId::new();
        let mut definition = make_valid_workflow_definition(&workflow);
        let nodes = ["first", "second"].into_iter().zip(accounts);
        definition["nodes"] = nodes
            .map(|(node, account)| {
                let mut node = json!({
                    "id": node, "name": node, "plugin_key": "core", "action_key": "send_as",
                });
                if let Some(id) = account {
                    node["slot_bindings"] = json!({
                        "account": { "kind": "credential_id", "id": id.to_string() },
                    });
                }
                node
            })
            .collect();
        stores.seed_workflow(workflow, definition).await;
        Self {
            state,
            workflow,
            credentials,
        }
    }

    async fn ask(&self, operation: &str) -> (StatusCode, Value) {
        let workflow = self.workflow;
        let response = app::build_app(self.state.clone(), &ApiConfig::for_test())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(ws_path(&format!("/workflows/{workflow}/{operation}")))
                    .header("authorization", format!("Bearer {}", create_test_jwt()))
                    .header("x-csrf-token", TEST_CSRF_TOKEN)
                    .header("cookie", TEST_CSRF_COOKIE)
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn activated(&self) -> bool {
        let id = self.workflow.to_string();
        let versions = &self.state.workflow_version_store;
        let versions = versions.list(&port_scope(), &id).await.unwrap();
        versions.iter().any(|version| version.activation.is_some())
    }
}

fn unfilled(node: &str, code: &str, rule: &str, detail: &str, remediation: &str) -> Value {
    json!({
        "code": format!("WORKFLOW_SLOT:{code}"),
        "path": format!("/nodes/{node}/slot_bindings/account"),
        "expected": "api_key",
        "actual": "<missing>",
        "rule": rule,
        "detail": detail,
        "remediation": remediation,
    })
}

#[tokio::test]
async fn a_check_and_an_activation_name_the_node_and_the_slot() {
    let (deleted, alive) = (CredentialId::new(), CredentialId::new());
    let editor = Editor::open([Some(deleted), None]).await;
    editor.credentials.become_(Some(vec![alive]));
    let errors = json!([
        unfilled(
            "second",
            "EMPTY",
            "required",
            "no credential is chosen",
            "choose one in the slot, or give one the name of the slot",
        ),
        unfilled(
            "first",
            "NOT_FOUND",
            "not_found",
            "the chosen credential does not exist",
            "choose one that exists in the workspace",
        ),
    ]);

    let (status, checked) = editor.ask("validate").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(checked, json!({ "valid": false, "errors": errors }));

    let (status, refused) = editor.ask("activate").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(refused["errors"], errors);
    assert!(
        !refused.to_string().contains(&deleted.to_string()),
        "the answer does not repeat what the workflow names"
    );
    let detail = refused["detail"].as_str().unwrap();
    assert!(detail.starts_with("Slots of the workflow need"), "{detail}");
    assert!(!editor.activated().await);
}

#[tokio::test]
async fn a_start_names_the_slot_whose_credential_is_gone_since_the_activation() {
    let (kept, deleted) = (CredentialId::new(), CredentialId::new());
    let editor = Editor::open([Some(kept), Some(deleted)]).await;
    let (status, checked) = editor.ask("validate").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(checked, json!({ "valid": true, "errors": [] }));
    let (status, _) = editor.ask("activate").await;
    assert_eq!(status, StatusCode::OK);

    editor.credentials.become_(Some(vec![kept]));
    let (status, refused) = editor.ask("execute").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        refused["type"]
            .as_str()
            .unwrap()
            .ends_with("workflow-start-rejected"),
        "{refused}"
    );
    assert_eq!(
        refused["errors"],
        json!([unfilled(
            "second",
            "NOT_FOUND",
            "not_found",
            "the chosen credential does not exist",
            "choose one that exists in the workspace",
        )])
    );
}

#[tokio::test]
async fn an_outage_is_not_an_empty_slot() {
    let account = CredentialId::new();
    let editor = Editor::open([Some(account), Some(account)]).await;
    editor.credentials.become_(None);
    for operation in ["validate", "activate"] {
        let (status, body) = editor.ask(operation).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{operation}");
        assert!(body.get("errors").is_none(), "{body}");
    }
    assert!(!editor.activated().await);
    editor.credentials.become_(Some(vec![account]));
    assert_eq!(editor.ask("activate").await.0, StatusCode::OK);

    editor.credentials.become_(None);
    let (status, _) = editor.ask("execute").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}
