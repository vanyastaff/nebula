//! Integration tests for `#[derive(Action)]` macro (Variant A).
//!
//! Tests verify that the macro correctly emits the `Action` trait impl
//! plus a `FromWorkflowNode` factory body that resolves slot fields.

use nebula_action::{
    Action, ActionContext, ActionError, ActionFactory, ActionResult, MetadataVersion,
    StatelessAction, effect::ActionEffectContract,
};
use nebula_schema::HasSchema;

// -- No slot fields ---------------------------------------------------------

#[derive(Action)]
#[action(
    key = "test.no_cred",
    name = "No Cred",
    description = "no credentials",
    input = serde_json::Value,
    output = serde_json::Value
)]
struct NoCredAction;

impl StatelessAction for NoCredAction {
    async fn execute(
        &self,
        input: serde_json::Value,
        _: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<serde_json::Value>, ActionError> {
        Ok(ActionResult::success(input))
    }
}

#[test]
fn no_credentials_returns_empty_slot_fields() {
    assert!(NoCredAction::dependencies().slot_fields().is_empty());
}

#[test]
fn no_resources_in_dependencies() {
    assert!(NoCredAction::dependencies().resources().is_empty());
}

#[test]
fn metadata_key_matches_attribute() {
    let factory = nebula_action::GenericStatelessFactory::<NoCredAction>::new()
        .expect("valid test catalog definition");
    let meta = factory.definition();
    assert_eq!(meta.base().key().as_str(), "test.no_cred");
    assert_eq!(meta.base().name().to_owned(), "No Cred");
    assert_eq!(meta.base().description().to_owned(), "no credentials");
}

#[derive(Action)]
#[action(
    key = "test.read_only",
    description = "explicit no-effect contract",
    input = serde_json::Value,
    output = serde_json::Value,
    read_only
)]
struct ReadOnlyAction;

impl StatelessAction for ReadOnlyAction {
    async fn execute(
        &self,
        input: serde_json::Value,
        _: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<serde_json::Value>, ActionError> {
        Ok(ActionResult::success(input))
    }
}

mod older {
    use nebula_action::ActionUpgrade;

    pub(super) fn upgrades() -> [ActionUpgrade; 2] {
        [3, 4].map(|minor| {
            ActionUpgrade::from_version(&nebula_action::MetadataVersion::new(0, minor, 0))
                .move_value("/text", "/body/text")
        })
    }
}

#[derive(Action)]
#[action(
    key = "test.upgraded",
    description = "says what became of its older parameters",
    version = "0.5",
    input = serde_json::Value,
    output = serde_json::Value,
    upgrades = older::upgrades
)]
struct UpgradedAction;

impl StatelessAction for UpgradedAction {
    async fn execute(
        &self,
        input: serde_json::Value,
        _: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<serde_json::Value>, ActionError> {
        Ok(ActionResult::success(input))
    }
}

#[test]
fn a_function_gives_the_upgrades_from_older_versions() {
    let factory = nebula_action::GenericStatelessFactory::<UpgradedAction>::new()
        .expect("valid test catalog definition");
    let upgrades = factory.definition().upgrades();
    let lines: Vec<_> = upgrades.iter().map(|it| it.from.to_string()).collect();
    assert_eq!(lines, ["0.3.x", "0.4.x"]);
    assert!(upgrades.iter().all(|it| it.steps.len() == 1));
}

#[test]
fn effect_contract_defaults_to_journaled_unless_read_only_is_attested() {
    let journaled = nebula_action::GenericStatelessFactory::<NoCredAction>::new()
        .expect("valid default-journaled definition");
    let declared = nebula_action::GenericStatelessFactory::<ReadOnlyAction>::new()
        .expect("valid no-effect definition");

    assert_eq!(
        journaled.definition().effect_contract(),
        &ActionEffectContract::Journaled(nebula_action::JournalProtocol::V1)
    );
    assert_eq!(
        declared.definition().effect_contract(),
        &ActionEffectContract::ReadOnly
    );
}

#[test]
fn input_schema_derives_from_input_via_schema_of() {
    // P3: there is no `Action::input_schema()` method. The action's
    // input schema is reached through the `Input: HasSchema` associated-type
    // bound via `nebula_schema::schema_of` — the single source of truth.
    let schema = nebula_schema::schema_of::<<NoCredAction as Action>::Input>()
        .expect("valid test catalog definition");
    let direct = <serde_json::Value as HasSchema>::schema().expect("valid test catalog definition");
    assert_eq!(schema, direct);
}

// -- Default name + description (omitted attrs) ----------------------------

#[derive(Action)]
#[action(
    key = "test.defaults",
    input = serde_json::Value,
    output = serde_json::Value
)]
/// Default action description.
struct DefaultsAction;

impl StatelessAction for DefaultsAction {
    async fn execute(
        &self,
        input: serde_json::Value,
        _: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<serde_json::Value>, ActionError> {
        Ok(ActionResult::success(input))
    }
}

#[test]
fn name_defaults_to_struct_name() {
    let factory = nebula_action::GenericStatelessFactory::<DefaultsAction>::new()
        .expect("valid test catalog definition");
    let meta = factory.definition();
    assert_eq!(meta.base().name().to_owned(), "DefaultsAction");
    assert_eq!(meta.base().description(), "Default action description.");
}

// -- Default version --------------------------------------------------------

#[derive(Action)]
#[action(
    key = "test.versioned",
    description = "Versioned action",
    version = "2.5.0",
    input = serde_json::Value,
    output = serde_json::Value
)]
struct VersionedAction;

impl StatelessAction for VersionedAction {
    async fn execute(
        &self,
        input: serde_json::Value,
        _: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<serde_json::Value>, ActionError> {
        Ok(ActionResult::success(input))
    }
}

#[test]
fn explicit_version_is_propagated() {
    let factory = nebula_action::GenericStatelessFactory::<VersionedAction>::new()
        .expect("valid test catalog definition");
    let meta = factory.definition();
    assert_eq!(meta.base().version().major, 2);
    assert_eq!(meta.base().version().minor, 5);
    assert_eq!(meta.base().version().patch, 0);
}

#[derive(Action)]
#[action(
    key = "test.full-semver",
    name = "Full SemVer",
    description = "Full version fixture",
    version = "2.5.0-rc.7+build.009",
    input = serde_json::Value,
    output = serde_json::Value
)]
struct FullSemverAction;

impl StatelessAction for FullSemverAction {
    async fn execute(
        &self,
        input: serde_json::Value,
        _: &(impl ActionContext + ?Sized),
    ) -> Result<ActionResult<serde_json::Value>, ActionError> {
        Ok(ActionResult::success(input))
    }
}

nebula_action::stateless_entry!(
    /// The same entry as [`FullSemverAction`], with hand-written metadata.
    ManualFullSemverAction(FullSemverAction) = "test.full-semver",
    nebula_action::ActionMetadata::try_new("Full SemVer", "Full version fixture")
        .expect("valid name")
        .with_version("2.5.0-rc.7+build.009".parse().expect("valid full SemVer")),
);

#[test]
fn macro_and_manual_metadata_preserve_the_exact_full_semver() {
    let generated = nebula_action::GenericStatelessFactory::<FullSemverAction>::new()
        .expect("valid generated definition");
    let version: MetadataVersion = "2.5.0-rc.7+build.009".parse().expect("valid full SemVer");
    let manual = nebula_action::InstanceFactory::new(ManualFullSemverAction(FullSemverAction))
        .expect("valid manual definition");

    assert_eq!(generated.definition().base().version(), &version);
    assert_eq!(**generated.definition(), **manual.definition());
}

// -- Resource handle fields -------------------------------------------------

mod resource_handle_fields {
    use std::{any::Any, sync::Arc};

    use nebula_action::{FromWorkflowNode, testing::TestContextBuilder};
    use nebula_core::{
        CoreError, ResourceKey, ScopeLevel, accessor::ResourceAccessor, node_key, scope::Scope,
    };
    use nebula_resource::{
        AcquireOptions, ErrorKind, Manager, PinSlots, RegistrationSpec, Resident, ResidentConfig,
        ResourceConfig, ResourceContext, SlotIdentity,
        call::{Cost, Effect, Operation, OperationCx, OperationError, ResourceHandle},
        resource::{Component, Metadata, Provider, kind},
        topology::ResidentProvider,
    };
    use nebula_workflow::NodeDefinition;
    use tokio_util::sync::CancellationToken;

    use super::*;

    #[derive(Clone, nebula_schema::Schema, serde::Deserialize)]
    struct Config;

    impl ResourceConfig for Config {
        fn fingerprint(&self) -> u64 {
            0
        }
    }

    macro_rules! resident {
        ($ty:ident, $key:literal, $value:expr) => {
            #[derive(Clone)]
            struct $ty;

            impl Component for $ty {
                type Kind = kind::Resource;
                type Config = Config;

                const KEY: &'static str = $key;

                fn metadata() -> Metadata {
                    Metadata::new(nebula_resource::metadata_name!($key), "")
                }
            }

            #[async_trait::async_trait]
            impl Provider for $ty {
                type Instance = u64;
                type Topology = Resident<Self>;

                async fn create(
                    &self,
                    _: &Config,
                    _: &ResourceContext,
                ) -> Result<u64, nebula_resource::Error> {
                    Ok($value)
                }
            }

            nebula_resource::no_credential_slots!($ty);

            impl ResidentProvider for $ty {}
        };
    }

    resident!(Db, "derive.row.db", 7);
    resident!(Cache, "derive.row.cache", 9);

    #[derive(Action)]
    #[action(
        key = "test.resource_handle_fields",
        name = "Resource handle fields",
        description = "row facade slots",
        input = serde_json::Value,
        output = serde_json::Value,
        read_only
    )]
    struct RowAction {
        #[resource]
        db: ResourceHandle<Db>,
        #[resource(key = "cache")]
        cache: Option<ResourceHandle<Cache>>,
    }

    impl StatelessAction for RowAction {
        async fn execute(
            &self,
            input: serde_json::Value,
            _: &(impl ActionContext + ?Sized),
        ) -> Result<ActionResult<serde_json::Value>, ActionError> {
            Ok(ActionResult::success(input))
        }
    }

    /// Reads the instance in one free attempt.
    #[derive(serde::Serialize, serde::Deserialize)]
    struct Read;

    impl<R: Provider<Instance = u64> + PinSlots> Operation<R> for Read {
        type Output = u64;
        const KEY: &'static str = "counter.read";
        const EFFECT: Effect = Effect::Read;

        async fn run(self, cx: &mut OperationCx<'_, R>) -> Result<u64, OperationError> {
            cx.call(Cost::FREE, async |value, _| Ok(*value)).await
        }
    }

    /// Serves the manager's rows for the unbound identity at the global
    /// scope.
    struct RowsOf(Arc<Manager>);

    impl ResourceAccessor for RowsOf {
        fn has(&self, _key: &ResourceKey) -> bool {
            true
        }

        fn resource_handle_any(
            &self,
            key: &ResourceKey,
        ) -> Result<Box<dyn Any + Send + Sync>, CoreError> {
            self.0
                .handle_any(
                    key,
                    &ResourceContext::minimal(Scope::default(), CancellationToken::new()),
                    &AcquireOptions::default(),
                    &SlotIdentity::Unbound,
                )
                .map_err(|error| error.to_core_error())
        }

        fn try_resource_handle_any(
            &self,
            key: &ResourceKey,
        ) -> Result<Option<Box<dyn Any + Send + Sync>>, CoreError> {
            match self.0.handle_any(
                key,
                &ResourceContext::minimal(Scope::default(), CancellationToken::new()),
                &AcquireOptions::default(),
                &SlotIdentity::Unbound,
            ) {
                Ok(row) => Ok(Some(row)),
                Err(error) if matches!(error.kind(), ErrorKind::NotFound) => Ok(None),
                Err(error) => Err(error.to_core_error()),
            }
        }
    }

    /// Serves ordinary rows from `manager` but refuses one selected row as
    /// temporarily unavailable.
    struct RetryingRows {
        manager: Arc<Manager>,
        retry_key: ResourceKey,
    }

    impl ResourceAccessor for RetryingRows {
        fn has(&self, _key: &ResourceKey) -> bool {
            true
        }

        fn resource_handle_any(
            &self,
            key: &ResourceKey,
        ) -> Result<Box<dyn Any + Send + Sync>, CoreError> {
            if key == &self.retry_key {
                return Err(CoreError::resource_unavailable(
                    key.to_string(),
                    "row temporarily unavailable",
                    true,
                    None,
                ));
            }
            RowsOf(Arc::clone(&self.manager)).resource_handle_any(key)
        }

        fn try_resource_handle_any(
            &self,
            key: &ResourceKey,
        ) -> Result<Option<Box<dyn Any + Send + Sync>>, CoreError> {
            if key == &self.retry_key {
                return Err(CoreError::resource_unavailable(
                    key.to_string(),
                    "row temporarily unavailable",
                    true,
                    None,
                ));
            }
            RowsOf(Arc::clone(&self.manager)).try_resource_handle_any(key)
        }
    }

    fn register<R>(manager: &Manager, resource: R)
    where
        R: Provider<Config = Config, Topology = Resident<R>> + ResidentProvider + Clone,
    {
        manager
            .register(RegistrationSpec {
                resource,
                config: Config,
                scope: ScopeLevel::Global,
                slot_identity: SlotIdentity::Unbound,
                topology: Resident::new(ResidentConfig::default()),
                recovery_gate: None,
                rate_limit: None,
            })
            .expect("register");
    }

    fn node() -> NodeDefinition {
        NodeDefinition::new(
            node_key!("rows"),
            "Rows",
            "test",
            "test.resource_handle_fields",
        )
        .expect("valid node")
        .with_resource_binding("db", "derive.row.db")
    }

    #[test]
    fn row_fields_declare_their_resources() {
        let deps = RowAction::dependencies();
        let slots = deps.slot_fields();
        assert_eq!(slots.len(), 2);
        let db = slots.iter().find(|s| s.slot_key == "db").expect("db slot");
        assert!(db.required && !db.lazy);
        assert!(matches!(
            &db.kind,
            nebula_core::SlotKind::Resource { key, type_id, .. }
                if *key == nebula_resource::key_of::<Db>() && *type_id == std::any::TypeId::of::<Db>()
        ));
        let cache = slots
            .iter()
            .find(|s| s.slot_key == "cache")
            .expect("cache slot");
        assert!(!cache.required && !cache.lazy);
    }

    #[tokio::test]
    async fn row_fields_resolve_to_usable_facades() {
        let manager = Arc::new(Manager::new());
        register(&manager, Db);
        register(&manager, Cache);
        // The plugin-author harness: a real manager serves the handles.
        let context = TestContextBuilder::new()
            .with_resource_manager(Arc::clone(&manager))
            .build();
        assert!(context.has_resource("derive.row.db").await);
        assert!(!context.has_resource("derive.row.missing").await);

        let node = node().with_resource_binding("cache", "derive.row.cache");
        let action = RowAction::from_workflow_node(&node, &context)
            .await
            .expect("both rows resolve");
        assert_eq!(action.db.submit(Read).await.expect("db unit"), 7);
        let cache = action.cache.expect("bound cache row");
        assert_eq!(cache.submit(Read).await.expect("cache unit"), 9);
        // Named by the slot of the action, also when the node picks the row.
        assert_eq!(
            (action.db.slot(), cache.slot()),
            (Some("db"), Some("cache"))
        );
    }

    #[tokio::test]
    async fn projected_nodes_resolve_rows_through_the_provider_contract_keys() {
        let manager = Arc::new(Manager::new());
        register(&manager, Db);
        register(&manager, Cache);
        let context = TestContextBuilder::new()
            .build()
            .with_resources(Arc::new(RowsOf(Arc::clone(&manager))));
        let projected = NodeDefinition::new(
            node_key!("rows"),
            "Rows",
            "test",
            "test.resource_handle_fields",
        )
        .expect("valid projected node");

        let action = RowAction::from_workflow_node(&projected, &context)
            .await
            .expect("provider keys resolve without concrete selectors");
        assert_eq!(action.db.resource_key(), &nebula_resource::key_of::<Db>());
        let cache = action.cache.expect("the optional provider row exists");
        assert_eq!(cache.resource_key(), &nebula_resource::key_of::<Cache>());
        assert_eq!(cache.slot(), Some("cache"));
    }

    #[tokio::test]
    async fn an_optional_row_is_absent_unbound_and_fatal_when_bound_to_nothing() {
        let manager = Arc::new(Manager::new());
        register(&manager, Db);
        let context = TestContextBuilder::new()
            .with_resource_manager(Arc::clone(&manager))
            .build();

        let action = RowAction::from_workflow_node(&node(), &context)
            .await
            .expect("the optional row is absent");
        assert!(action.cache.is_none());

        let bound = node().with_resource_binding("cache", "derive.row.cache");
        let Err(error) = RowAction::from_workflow_node(&bound, &context).await else {
            panic!("an explicit binding to an unregistered row must fail");
        };
        assert!(matches!(error, ActionError::Fatal { .. }), "{error}");
    }

    #[tokio::test]
    async fn required_and_optional_rows_preserve_retryable_resolution_failures() {
        let manager = Arc::new(Manager::new());
        register(&manager, Db);

        let required_context =
            TestContextBuilder::new()
                .build()
                .with_resources(Arc::new(RetryingRows {
                    manager: Arc::clone(&manager),
                    retry_key: nebula_resource::key_of::<Db>(),
                }));
        let Err(required_error) = RowAction::from_workflow_node(&node(), &required_context).await
        else {
            panic!("required row is temporarily unavailable");
        };
        assert!(
            matches!(required_error, ActionError::Retryable { .. }),
            "{required_error}"
        );

        let optional_context =
            TestContextBuilder::new()
                .build()
                .with_resources(Arc::new(RetryingRows {
                    manager,
                    retry_key: nebula_resource::key_of::<Cache>(),
                }));
        let Err(optional_error) = RowAction::from_workflow_node(&node(), &optional_context).await
        else {
            panic!("optional row is temporarily unavailable, not absent");
        };
        assert!(
            matches!(optional_error, ActionError::Retryable { .. }),
            "{optional_error}"
        );
    }

    /// An account that opens with the balance it is configured with.
    #[derive(Clone)]
    struct Account(u64);

    impl Component for Account {
        type Kind = kind::Resource;
        type Config = Config;

        const KEY: &'static str = "derive.row.account";

        fn metadata() -> Metadata {
            Metadata::new(nebula_resource::metadata_name!("derive.row.account"), "")
        }
    }

    #[async_trait::async_trait]
    impl Provider for Account {
        type Instance = u64;
        type Topology = Resident<Self>;

        async fn create(
            &self,
            _: &Config,
            _: &ResourceContext,
        ) -> Result<u64, nebula_resource::Error> {
            Ok(self.0)
        }
    }

    nebula_resource::no_credential_slots!(Account);

    impl ResidentProvider for Account {}

    /// Three slots of one kind.
    #[derive(Action)]
    #[action(
        key = "test.transfer",
        name = "Transfer",
        description = "takes from one account and gives to another",
        input = serde_json::Value,
        output = serde_json::Value,
        read_only
    )]
    struct Transfer {
        #[resource]
        source: ResourceHandle<Account>,
        #[resource]
        target: ResourceHandle<Account>,
        #[resource]
        fee: Option<ResourceHandle<Account>>,
    }

    impl StatelessAction for Transfer {
        async fn execute(
            &self,
            _: serde_json::Value,
            _: &(impl ActionContext + ?Sized),
        ) -> Result<ActionResult<serde_json::Value>, ActionError> {
            let balances = serde_json::json!([
                self.source.submit(Read).await?,
                self.target.submit(Read).await?,
                self.fee.is_some(),
            ]);
            Ok(ActionResult::success(balances))
        }
    }

    /// The provider refuses.
    #[derive(serde::Serialize, serde::Deserialize)]
    struct Refused;

    impl Operation<Account> for Refused {
        type Output = ();
        const KEY: &'static str = "account.refused";
        const EFFECT: Effect = Effect::Read;

        async fn run(self, cx: &mut OperationCx<'_, Account>) -> Result<(), OperationError> {
            cx.call(Cost::FREE, async |_, ()| {
                Err(OperationError::rejected("the account is closed"))
            })
            .await
        }
    }

    /// A node holds several resources of one kind, each in the slot it is bound
    /// to; the slot nothing is bound to stays empty. What fails says where.
    #[tokio::test]
    async fn two_slots_of_one_kind_hold_two_resources() {
        let manager = Arc::new(Manager::new());
        let mut harness = TestContextBuilder::new().with_resource_manager(Arc::clone(&manager));
        for (slot, balance) in [("source", 40), ("target", 2)] {
            let row = SlotIdentity::from_row_bindings(Some(slot), std::iter::empty());
            manager
                .register(RegistrationSpec {
                    resource: Account(balance),
                    config: Config,
                    scope: ScopeLevel::Global,
                    slot_identity: row.clone(),
                    topology: Resident::new(ResidentConfig::default()),
                    recovery_gate: None,
                    rate_limit: None,
                })
                .expect("register");
            harness = harness.with_resource_slot(slot, row);
        }
        let context = harness.build();
        let node = NodeDefinition::new(node_key!("transfer"), "Transfer", "test", "test.transfer")
            .expect("valid node");

        let action = Transfer::from_workflow_node(&node, &context)
            .await
            .expect("both accounts resolve");
        let result = action
            .execute(serde_json::Value::Null, &context)
            .await
            .expect("both accounts answer");
        let balances = result.into_primary_output().expect("an output");
        assert_eq!(
            balances.as_value(),
            Some(&serde_json::json!([40, 2, false]))
        );

        assert_eq!(action.target.slot(), Some("target"));
        let refused = action.target.submit(Refused).await.expect_err("refused");
        assert_eq!(refused.slot(), Some("target"));
        assert_eq!(
            refused.to_string(),
            "[derive.row.account, slot `target`] the account is closed (permanent; sent)"
        );
    }

    /// A slot that is bound to a resource which does not exist fails the node,
    /// also when the action can do without one.
    #[tokio::test]
    async fn a_bound_slot_without_its_row_is_an_error() {
        let manager = Arc::new(Manager::new());
        register(&manager, Db);
        register(&manager, Cache);
        let row = SlotIdentity::from_row_bindings(Some("gone"), std::iter::empty());
        let context = TestContextBuilder::new()
            .with_resource_manager(manager)
            .with_resource_slot("cache", row)
            .build();
        let Err(error) = RowAction::from_workflow_node(&node(), &context).await else {
            panic!("a bound resource is not absent");
        };
        assert!(matches!(error, ActionError::Fatal { .. }), "{error}");
    }
}

// -- Credential handle fields -----------------------------------------------

mod credential_handle_fields {
    use nebula_action::{
        CredentialHandle, CredentialSlotError, FromWorkflowNode, testing::TestContextBuilder,
    };
    use nebula_core::node_key;
    use nebula_credential::{
        ApiKeyCredential, BasicAuthCredential, BearerTokenCredential, SecretString, SecretToken,
        scheme::IdentityPassword,
    };
    use nebula_workflow::NodeDefinition;

    use super::*;

    #[derive(Action)]
    #[action(
        key = "test.credential_handle_fields",
        input = serde_json::Value,
        output = serde_json::Value,
        read_only
    )]
    struct Signed {
        #[credential(purpose = "signs the request")]
        token: CredentialHandle<BearerTokenCredential>,
        #[credential(key = "fallback")]
        login: Option<CredentialHandle<BasicAuthCredential>>,
    }

    impl StatelessAction for Signed {
        async fn execute(
            &self,
            _: serde_json::Value,
            _: &(impl ActionContext + ?Sized),
        ) -> Result<ActionResult<serde_json::Value>, ActionError> {
            Ok(ActionResult::success(serde_json::json!({
                "token": self.token.token().expose_secret(),
                "login": self.login.as_ref().map(|login| login.identity()),
            })))
        }
    }

    fn failed_slot(error: &ActionError) -> &str {
        std::error::Error::source(error)
            .and_then(|source| source.downcast_ref::<CredentialSlotError>())
            .unwrap_or_else(|| panic!("the slot must be named: {error:?}"))
            .slot()
            .as_str()
    }

    fn token() -> SecretToken {
        SecretToken::new(SecretString::new("abc"))
    }

    fn node() -> NodeDefinition {
        NodeDefinition::new(node_key!("signed"), "Signed", "test", Signed::KEY).expect("valid node")
    }

    async fn run(context: TestContextBuilder) -> Result<serde_json::Value, ActionError> {
        let context = context.build();
        let action = Signed::from_workflow_node(&node(), &context).await?;
        let result = action.execute(serde_json::json!({}), &context).await?;
        let output = result
            .into_primary_output()
            .expect("a success has an output");
        Ok(output.into_value().expect("an inline value"))
    }

    #[test]
    fn the_fields_declare_their_credential_types() {
        let slots = Signed::dependencies().slot_fields();
        let shown: Vec<_> = slots
            .iter()
            .map(|slot| {
                let nebula_core::SlotKind::Credential { key, .. } = &slot.kind else {
                    panic!("not a credential slot: {slot:?}");
                };
                (slot.slot_key, key.as_str(), slot.required, slot.purpose)
            })
            .collect();
        assert_eq!(
            shown,
            [
                ("token", "bearer_token", true, Some("signs the request")),
                ("fallback", "basic_auth", false, None),
            ]
        );
    }

    #[tokio::test]
    async fn the_fields_hold_the_bound_material() {
        let bare =
            run(TestContextBuilder::new()
                .with_credential::<BearerTokenCredential>("token", token()))
            .await
            .expect("the optional slot may stay empty");
        assert_eq!(bare, serde_json::json!({"token": "abc", "login": null}));

        let full = run(TestContextBuilder::new()
            .with_credential::<BearerTokenCredential>("token", token())
            .with_credential::<BasicAuthCredential>(
                "fallback",
                IdentityPassword::new("ada", SecretString::new("pw")),
            ))
        .await
        .expect("both slots are bound");
        assert_eq!(full, serde_json::json!({"token": "abc", "login": "ada"}));
    }

    #[tokio::test]
    async fn an_action_is_not_built_without_its_credential() {
        let unbound = run(TestContextBuilder::new())
            .await
            .expect_err("`token` is required");
        std::assert_matches!(unbound, ActionError::CapabilityViolation { .. });

        let other =
            run(TestContextBuilder::new().with_credential::<ApiKeyCredential>("token", token()))
                .await
                .expect_err("an API key is not a bearer token");
        assert_eq!(failed_slot(&other), "token");

        let wrong_optional = run(TestContextBuilder::new()
            .with_credential::<BearerTokenCredential>("token", token())
            .with_credential::<BearerTokenCredential>("fallback", token()))
        .await
        .expect_err("a bound optional slot is not skipped");
        assert_eq!(failed_slot(&wrong_optional), "fallback");
    }
}
