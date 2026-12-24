//! A credential type a plugin brings works like a built-in one.
//!
//! The type is contributed the way a plugin author contributes it and is
//! admitted by the registry freeze. Nothing in the server names it, so this
//! suite fails as soon as running a type needs a second registration.

use std::sync::Arc;

use nebula_api::ports::credential_command::test_controller_from_service;
use nebula_core::{ArtifactSetDigest, CredentialId, UserId, credential_key};
use nebula_credential::{
    AnyCredential, Capabilities, CredentialActor, CredentialCommand, CredentialCommandResult,
    CredentialContext, CredentialController, CredentialDisplay, CredentialRegistry,
    CredentialSlotResolver as _, SecretString, SecretToken, TenantScope,
    error::CredentialError,
    resolve::{StaticResolveResult, TestResult},
};
use nebula_plugin::{
    Plugin, PluginManifest, PluginRegistry, ResolvedPlugin, RuntimeContractVersion,
};
use nebula_schema::Schema;
use nebula_storage_port::{CredentialOwner, Scope};
use tokio_util::sync::CancellationToken;

use super::{
    DEVELOPMENT_KEY_BASE64, compose_first_party_runtime, encryption, provision_owner_on_pool,
};
use crate::deployment_database::DeploymentDatabase;

#[derive(Schema, serde::Deserialize)]
struct AcmeTokenProperties {
    /// The account the token belongs to.
    #[property(display(label = "Account"), input(required))]
    account: String,
    /// The secret half of the token.
    #[property(display(label = "Secret"), input(secret, required))]
    secret: SecretString,
}

/// Joins two form fields into the token Acme's API expects, so a value that
/// reaches a slot can only have come through this type's own `resolve`.
struct AcmeToken;

#[nebula_credential::credential(key = "acme.token", name = "Acme token")]
impl AcmeToken {
    type Config = AcmeTokenProperties;
    type Scheme = SecretToken;
    type State = SecretToken;

    fn project(state: &SecretToken) -> SecretToken {
        state.clone()
    }

    async fn resolve(
        properties: &AcmeTokenProperties,
        _context: &CredentialContext,
    ) -> Result<StaticResolveResult<SecretToken>, CredentialError> {
        Ok(StaticResolveResult::Complete(SecretToken::new(
            SecretString::new(format!(
                "{}:{}",
                properties.account,
                properties.secret.expose_secret()
            )),
        )))
    }

    async fn test(
        scheme: &SecretToken,
        _context: &CredentialContext,
    ) -> Result<TestResult, CredentialError> {
        assert_eq!(scheme.token().expose_secret(), "wile:anvil");
        Ok(TestResult::Success { account: None })
    }
}

#[derive(Debug)]
struct AcmePlugin(PluginManifest);

impl Plugin for AcmePlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.0
    }

    fn credentials(&self) -> Vec<Arc<dyn AnyCredential>> {
        vec![Arc::new(AcmeToken)]
    }
}

fn acme_types() -> Arc<CredentialRegistry> {
    let manifest = PluginManifest::builder("acme", "Acme")
        .build()
        .expect("the fixture manifest is valid");
    let mut plugins = PluginRegistry::new();
    plugins
        .register(Arc::new(
            ResolvedPlugin::from(AcmePlugin(manifest)).expect("the fixture plugin resolves"),
        ))
        .expect("the fixture plugin registers");
    let frozen = plugins
        .freeze(
            ArtifactSetDigest::from_bytes([7; 32]),
            RuntimeContractVersion::current(),
        )
        .expect("the fixture plugin set freezes");
    Arc::clone(frozen.credential_registry())
}

async fn execute(
    controller: &CredentialController,
    scope: &Scope,
    command: CredentialCommand,
) -> CredentialCommandResult {
    controller
        .execute(&CredentialActor::user(UserId::new()), scope, command)
        .await
        .expect("the credential command succeeds")
}

#[tokio::test]
async fn a_plugin_credential_type_is_listed_stored_tested_and_read_into_a_slot() {
    let pool = nebula_storage::sqlite::open_memory_deployment()
        .await
        .expect("in-memory deployment database");
    let scope = Scope::new("ws_acme", "org_acme");
    let mut runtime = compose_first_party_runtime(
        &DeploymentDatabase::Memory(pool.clone()),
        acme_types(),
        encryption(DEVELOPMENT_KEY_BASE64).key_provider,
        Vec::new(),
        None,
        Arc::new(nebula_metrics::MetricsRegistry::new()),
    )
    .await
    .expect("the runtime composes from the plugin set");
    provision_owner_on_pool(&pool, &CredentialOwner::from_scope(&scope)).await;

    let service = runtime.service();
    let listed: Vec<_> = service
        .list_types()
        .into_iter()
        .map(|info| info.key)
        .collect();
    assert_eq!(listed, ["acme.token"]);

    let controller = test_controller_from_service(Arc::clone(&service));
    let created = execute(
        &controller,
        &scope,
        CredentialCommand::Create {
            credential_key: credential_key!("acme.token"),
            properties: serde_json::json!({ "account": "wile", "secret": "anvil" }),
            display: CredentialDisplay::default(),
        },
    )
    .await;
    let CredentialCommandResult::Head(head) = created else {
        panic!("a static type is stored at once");
    };
    let credential_id: CredentialId = head.id.parse().expect("a stored id parses");

    let tested = execute(
        &controller,
        &scope,
        CredentialCommand::Test { credential_id },
    )
    .await;
    std::assert_matches!(
        tested,
        CredentialCommandResult::Tested(TestResult::Success { .. })
    );

    let token = service
        .resolve_slot(
            &TenantScope::from_scope(&scope),
            credential_id,
            credential_key!("acme.token"),
            Capabilities::TESTABLE,
            CancellationToken::new(),
        )
        .await
        .expect("an action slot reads the stored credential")
        .into_typed::<SecretToken>()
        .expect("the slot holds the scheme the type declares");
    assert_eq!(token.token().expose_secret(), "wile:anvil");

    runtime.shutdown().await;
}
