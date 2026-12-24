//! A credential slot of an action, from the durable binding to the action.

use std::{collections::VecDeque, sync::Mutex};

use nebula_action::CredentialHandle;
use nebula_credential::{
    BearerTokenCredential, CredentialGuard, CredentialGuardMetadata, CredentialSlotResolveError,
    CredentialSlotResolver, ErasedCredentialGuard, SecretString, SecretToken, TenantScope, key_of,
};
use nebula_storage_port::store::CredentialOperationKind;
use serde_json::{Value, json};

use super::*;

/// Cannot run without a credential; answers with the token it was given.
#[derive(nebula_action::Action)]
#[action(key = "test.signed", input = Value, output = Value, read_only)]
struct Signed {
    #[credential]
    token: CredentialHandle<BearerTokenCredential>,
}

impl StatelessAction for Signed {
    async fn execute(
        &self,
        _: Value,
        _: &(impl nebula_action::ActionContext + ?Sized),
    ) -> Result<ActionResult<Value>, ActionError> {
        Ok(ActionResult::success(json!(
            self.token.token().expose_secret()
        )))
    }
}

/// Runs with a credential or without one; answers which it was.
#[derive(nebula_action::Action)]
#[action(key = "test.maybe_signed", input = Value, output = Value, read_only)]
struct MaybeSigned {
    #[credential]
    token: Option<CredentialHandle<BearerTokenCredential>>,
}

impl StatelessAction for MaybeSigned {
    async fn execute(
        &self,
        _: Value,
        _: &(impl nebula_action::ActionContext + ?Sized),
    ) -> Result<ActionResult<Value>, ActionError> {
        Ok(ActionResult::success(json!(self.token.is_some())))
    }
}

type Reply = Result<&'static str, CredentialSlotResolveError>;

/// Answers each read with the next reply and notes what was asked for.
#[derive(Default)]
struct ScriptedStore {
    replies: Mutex<VecDeque<Reply>>,
    reads: Mutex<Vec<nebula_core::CredentialId>>,
    /// The hosts the credential may be sent to.
    hosts: Option<nebula_credential::AllowedHosts>,
}

impl CredentialSlotResolver for ScriptedStore {
    fn resolve_slot<'a>(
        &'a self,
        scope: &'a TenantScope,
        credential_id: nebula_core::CredentialId,
        expected_key: nebula_core::CredentialKey,
        _: nebula_credential::Capabilities,
        _: CancellationToken,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<ErasedCredentialGuard, CredentialSlotResolveError>>
                + Send
                + 'a,
        >,
    > {
        assert_eq!(
            *scope,
            TenantScope::from_scope(&crate::store_seam::single_tenant_scope())
        );
        self.reads.lock().expect("reads lock").push(credential_id);
        let reply = self.replies.lock().expect("replies lock").pop_front();
        let metadata = CredentialGuardMetadata::new(credential_id, expected_key, 1, 1);
        let metadata = match self.hosts.clone() {
            Some(hosts) => metadata.with_allowed_hosts(hosts),
            None => metadata,
        };
        Box::pin(async move {
            let token = reply.expect("one more read than the test expects")?;
            Ok(ErasedCredentialGuard::from_typed(
                CredentialGuard::new(SecretToken::new(SecretString::new(token))),
                metadata,
            ))
        })
    }
}

type Shared = Arc<OnceLock<(WorkflowEngine, nebula_execution::ExecutionBindingManifestV2)>>;

/// Gives the running execution its binding manifest, as a durable turn does
/// before the first node.
struct Admit(Shared);

impl Action for Admit {
    const KEY: &'static str = "test.admit";
    type Input = Value;
    type Output = Value;

    fn metadata() -> ActionMetadata {
        pure_metadata(nebula_action::metadata_name!("Admit"), "binds credentials")
    }
    fn dependencies() -> &'static Dependencies {
        EchoHandler::dependencies()
    }
}

impl StatelessAction for Admit {
    async fn execute(
        &self,
        input: Value,
        ctx: &(impl nebula_action::ActionContext + ?Sized),
    ) -> Result<ActionResult<Value>, ActionError> {
        let (engine, manifest) = self.0.get().expect("set before the run");
        let execution_id = ctx.scope().execution_id.expect("a node of an execution");
        engine
            .credential_bindings_by_execution
            .insert(execution_id, Arc::new(manifest.clone()));
        engine.credential_scopes_by_execution.insert(
            execution_id,
            TenantScope::from_scope(&crate::store_seam::single_tenant_scope()),
        );
        Ok(ActionResult::success(input))
    }
}

/// Runs the node `subject` with the action `A`, after an admission that bound
/// its slot `token` to `bound`.
async fn run<A>(
    bound: Option<nebula_core::CredentialId>,
    replies: impl IntoIterator<Item = Reply>,
) -> (ExecutionResult, Vec<nebula_core::CredentialId>)
where
    A: StatelessAction<Input = Value, Output = Value>
        + nebula_action::FromWorkflowNode<Error = ActionError>,
{
    let subject = node_key!("subject");
    let store = Arc::new(ScriptedStore {
        replies: Mutex::new(replies.into_iter().collect()),
        ..ScriptedStore::default()
    });
    let shared = Shared::default();
    let registry = Arc::new(ActionRegistry::new());
    registry
        .register_stateless_instance(Admit(Arc::clone(&shared)))
        .expect("valid test catalog definition");
    registry
        .register_stateless_factory::<A>()
        .expect("valid test catalog definition");
    let (engine, _) = make_engine(registry);
    let engine = engine.with_credential_resolver(Arc::clone(&store) as _);
    let manifest = nebula_execution::ExecutionBindingManifestV2::new(
        bound.map(|id| credential_binding(&subject, "token", id)),
    )
    .expect("a valid manifest");
    let (engine, _) = shared.get_or_init(|| (engine, manifest));
    let admit = node_key!("admit");
    let workflow = make_workflow(
        vec![
            NodeDefinition::new(admit.clone(), "admit", "core", Admit::KEY).unwrap(),
            NodeDefinition::new(subject.clone(), "subject", "core", A::KEY)
                .unwrap()
                .with_retry(nebula_workflow::RetryConfig::fixed(2, 1)),
        ],
        vec![Connection::new(admit, subject)],
    );
    let result = engine
        .execute_unit_fixture(
            &crate::store_seam::single_tenant_scope(),
            &workflow,
            json!({}),
            ExecutionBudget::default(),
        )
        .await
        .expect("the workflow runs");
    let reads = store.reads.lock().expect("reads lock").clone();
    (result, reads)
}

fn credential_binding(
    node: &NodeKey,
    slot: &str,
    credential_id: nebula_core::CredentialId,
) -> nebula_execution::ExecutionBindingEntryV2 {
    nebula_execution::ExecutionBindingEntryV2::new(
        nebula_execution::ExecutionBindingSiteV2::Node(node.clone()),
        slot,
        nebula_execution::ExecutionBindingTargetV2::Credential {
            credential_id,
            contract: nebula_execution::CredentialBindingContractV2::new(
                key_of::<BearerTokenCredential>(),
                nebula_execution::BindingContractVersion::parse("1.0.0").unwrap(),
                [],
            ),
        },
    )
    .unwrap()
}

fn answer(result: &ExecutionResult) -> Option<&Value> {
    result.node_outputs.get(&node_key!("subject"))
}

fn refusal(result: &ExecutionResult) -> &str {
    result
        .node_errors
        .get(&node_key!("subject"))
        .unwrap_or_else(|| panic!("the node must fail: {result:?}"))
}

#[tokio::test]
async fn a_slot_holds_the_credential_the_admission_bound() {
    let id = nebula_core::CredentialId::new();

    let (result, reads) = run::<Signed>(Some(id), [Ok("abc")]).await;

    assert_eq!(answer(&result), Some(&json!("abc")), "{result:?}");
    assert_eq!(reads, [id]);
}

#[tokio::test]
async fn an_optional_slot_is_empty_only_when_nothing_is_bound() {
    let (unbound, reads) = run::<MaybeSigned>(None, []).await;
    assert_eq!(answer(&unbound), Some(&json!(false)), "{unbound:?}");
    assert!(reads.is_empty());

    let id = nebula_core::CredentialId::new();
    let (bound, _) = run::<MaybeSigned>(Some(id), [Ok("abc")]).await;
    assert_eq!(answer(&bound), Some(&json!(true)), "{bound:?}");

    let (revoked, _) =
        run::<MaybeSigned>(Some(id), [Err(CredentialSlotResolveError::Revoked)]).await;
    assert!(
        answer(&revoked).is_none(),
        "an action must not go on without the credential it was given: {revoked:?}"
    );
}

#[tokio::test]
async fn an_unbound_slot_is_denied_without_a_read() {
    let (result, reads) = run::<Signed>(None, []).await;

    assert!(
        refusal(&result).starts_with("ACTION:CAPABILITY_VIOLATION"),
        "{result:?}"
    );
    assert!(reads.is_empty());
}

/// Waiting cures a refresh in flight: the retry of the node reads again and
/// gets the new token.
#[tokio::test]
async fn a_failure_that_passes_is_retried() {
    let id = nebula_core::CredentialId::new();
    let refreshing = CredentialSlotResolveError::RefreshInFlight {
        retry_after: Duration::from_millis(1),
    };

    let (result, reads) = run::<Signed>(Some(id), [Err(refreshing), Ok("new")]).await;

    assert_eq!(answer(&result), Some(&json!("new")), "{result:?}");
    assert_eq!(reads, [id, id]);
}

#[tokio::test]
async fn a_failure_that_stays_is_not_retried_and_says_why() {
    for (error, reason) in [
        (
            CredentialSlotResolveError::NotFound,
            "the bound credential does not exist",
        ),
        (
            CredentialSlotResolveError::Revoked,
            "the credential is revoked",
        ),
        (
            CredentialSlotResolveError::WrongCredentialKey,
            "the credential is of another type",
        ),
    ] {
        let (result, reads) =
            run::<Signed>(Some(nebula_core::CredentialId::new()), [Err(error)]).await;

        let refusal = refusal(&result);
        assert!(refusal.starts_with("ACTION:FATAL"), "{refusal}");
        assert!(
            refusal.contains(&format!("credential slot `token`: {reason}")),
            "{refusal}"
        );
        assert_eq!(reads.len(), 1, "{error}");
    }
}

/// What the node's record says of each failure, and whether waiting helps.
#[tokio::test]
async fn every_failure_keeps_its_reason() {
    use CredentialSlotResolveError as E;
    let second = Some(Duration::from_secs(1));
    for (error, detail, retryable, wait) in [
        (
            E::RefreshInFlight {
                retry_after: Duration::from_secs(7),
            },
            "the credential is being refreshed",
            true,
            Some(Duration::from_secs(7)),
        ),
        (
            E::ReauthRequired,
            "the account owner has to log in again",
            true,
            Some(Duration::from_secs(30)),
        ),
        (
            E::OperationBlocked {
                operation: CredentialOperationKind::Revoke,
            },
            "an operation on the credential has not finished",
            true,
            second,
        ),
        (
            E::Unavailable,
            "the credential store is unavailable",
            true,
            second,
        ),
        (E::Cancelled, "the read was cancelled", true, None),
        (E::Revoked, "the credential is revoked", false, None),
        (
            E::WrongCredentialKey,
            "the credential is of another type",
            false,
            None,
        ),
        (
            E::MissingCapabilities,
            "the credential type lacks an operation this slot needs",
            false,
            None,
        ),
        (
            E::InvalidState,
            "the stored credential cannot be read",
            false,
            None,
        ),
    ] {
        let node = node_key!("subject");
        let manifest = nebula_execution::ExecutionBindingManifestV2::new([credential_binding(
            &node,
            "token",
            nebula_core::CredentialId::new(),
        )])
        .unwrap();
        let store = ScriptedStore {
            replies: Mutex::new(VecDeque::from([Err(error)])),
            ..ScriptedStore::default()
        };
        let accessor = crate::EngineCredentialAccessor::new(
            Some(&manifest),
            &nebula_execution::ExecutionBindingSiteV2::Node(node),
            Some((
                Arc::new(store),
                TenantScope::from_scope(&crate::store_seam::single_tenant_scope()),
            )),
            CancellationToken::new(),
            Signed::KEY.to_owned(),
        );

        let refused = accessor
            .resolve_any(&nebula_core::credential_key!("token"))
            .await
            .expect_err("the read fails");

        let nebula_core::CoreError::CredentialUnavailable {
            key,
            detail: shown,
            retryable: may_retry,
            retry_after,
        } = refused
        else {
            panic!("{error} became {refused:?}");
        };
        assert_eq!(key, key_of::<BearerTokenCredential>());
        assert_eq!((shown, may_retry, retry_after), (detail, retryable, wait));
    }
}

/// Nothing says where an action sends a credential of its own, so one that has a
/// list of hosts is refused, also to an action that reads the slot itself.
#[tokio::test]
async fn a_credential_with_a_list_of_hosts_is_not_given_to_an_action() {
    let node = node_key!("subject");
    let manifest = nebula_execution::ExecutionBindingManifestV2::new([credential_binding(
        &node,
        "token",
        nebula_core::CredentialId::new(),
    )])
    .unwrap();
    let store = ScriptedStore {
        replies: Mutex::new(VecDeque::from([Ok("secret"), Ok("secret")])),
        hosts: Some(nebula_credential::AllowedHosts::parse(["api.example.com"]).expect("a host")),
        ..ScriptedStore::default()
    };
    let accessor = crate::EngineCredentialAccessor::new(
        Some(&manifest),
        &nebula_execution::ExecutionBindingSiteV2::Node(node),
        Some((
            Arc::new(store),
            TenantScope::from_scope(&crate::store_seam::single_tenant_scope()),
        )),
        CancellationToken::new(),
        Signed::KEY.to_owned(),
    );
    let slot = nebula_core::credential_key!("token");

    let required = accessor.resolve_any(&slot).await.err();
    // An optional slot does not look empty: the action would go on without.
    let optional = accessor.try_resolve_any(&slot).await.err();

    for refused in [required, optional] {
        let refused = refused.expect("the credential stays with the engine");
        std::assert_matches!(
            &refused,
            nebula_core::CoreError::CredentialUnavailable { retryable: false, detail, .. }
                if detail.contains("hosts on its list")
        );
        assert!(!refused.to_string().contains("example.com"), "{refused}");
    }
}

/// A binding belongs to one node: another node of the execution that asks for
/// the same slot, and an engine that was given no credential store, get nothing.
#[tokio::test]
async fn a_binding_serves_its_own_node_only() {
    let manifest = nebula_execution::ExecutionBindingManifestV2::new([credential_binding(
        &node_key!("owner"),
        "token",
        nebula_core::CredentialId::new(),
    )])
    .unwrap();
    let accessor = |node: NodeKey| {
        crate::EngineCredentialAccessor::new(
            Some(&manifest),
            &nebula_execution::ExecutionBindingSiteV2::Node(node),
            None,
            CancellationToken::new(),
            Signed::KEY.to_owned(),
        )
    };
    let slot = nebula_core::credential_key!("token");

    let other = accessor(node_key!("other"));
    assert!(!other.has(&slot));
    assert!(other.try_resolve_any(&slot).await.unwrap().is_none());
    let denied = other.resolve_any(&slot).await.unwrap_err().to_string();
    assert!(
        denied.contains("credential:token") && denied.contains(Signed::KEY),
        "{denied}"
    );

    let owner = accessor(node_key!("owner"));
    assert!(owner.has(&slot));
    let refused = owner.try_resolve_any(&slot).await.unwrap_err();
    assert!(
        refused.to_string().contains("no credential store"),
        "a bound slot is never reported as unbound: {refused}"
    );
}
