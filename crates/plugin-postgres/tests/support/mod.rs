//! A private schema on the server of `DATABASE_URL`, and rows of the resource
//! that connect to it.

use std::{any::Any, str::FromStr as _, sync::Arc, time::Duration};

use nebula_action::{
    ActionError, ActionHandle, ActionInput, ActionResult, testing::TestContextBuilder,
};
use nebula_core::{
    CoreError, CredentialId, CredentialKey, ResourceKey, Scope, ScopeLevel,
    accessor::ResourceAccessor, node_key,
};
use nebula_credential::{
    CredentialGuard, CredentialGuardMetadata, ErasedCredentialGuard, IdentityPassword,
    SecretString, TenantScope,
};
use nebula_plugin::Plugin;
use nebula_plugin_postgres::{AddressPolicy, PostgresPlugin};
use nebula_resource::{
    AcquireOptions, CredentialSlotInstall, Manager, RegisterRequest, ResourceActivatorRegistry,
    ResourceConfigInput, ResourceContext, SlotBinding, SlotIdentity,
};
use nebula_workflow::NodeDefinition;
use serde_json::{Value, json};
use sqlx::{
    AssertSqlSafe, Connection as _, Executor as _, Row as _,
    postgres::{PgConnectOptions, PgConnection},
};
use tokio_util::sync::CancellationToken;

pub(crate) struct Database {
    url: String,
    /// The schema and the login of this test have one name.
    pub(crate) schema: String,
    pub(crate) password: String,
}

impl Database {
    /// `None` without `DATABASE_URL`.
    pub(crate) async fn new() -> Option<Self> {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            assert!(
                std::env::var_os("NEBULA_REQUIRE_POSTGRES").is_none(),
                "NEBULA_REQUIRE_POSTGRES is set but DATABASE_URL is not"
            );
            return None;
        };
        let schema = format!("plugin_{}", uuid::Uuid::new_v4().simple());
        let database = Self {
            url,
            password: format!("password-of-{schema}"),
            schema,
        };
        let (schema, password) = (&database.schema, &database.password);
        database
            .admin(&format!(
                "SET client_min_messages = error;
                 CREATE ROLE {schema} LOGIN PASSWORD '{password}';
                 ALTER ROLE {schema} SET search_path = {schema};
                 CREATE SCHEMA {schema} AUTHORIZATION {schema};
                 SET ROLE {schema};
                 SET search_path = {schema};
                 CREATE TYPE mood AS ENUM ('good', 'bad');
                 CREATE DOMAIN positive AS int CHECK (VALUE > 0);
                 CREATE TABLE orders (
                     id int PRIMARY KEY,
                     customer text NOT NULL,
                     total numeric(10, 2) CHECK (total >= 0),
                     note text
                 );
                 CREATE TABLE lines (
                     order_id int REFERENCES orders DEFERRABLE INITIALLY DEFERRED
                 );
                 CREATE FUNCTION add_order() RETURNS int LANGUAGE sql
                     AS 'INSERT INTO orders VALUES (9, ''x'', 1) RETURNING id';
                 CREATE FUNCTION fail(code text) RETURNS int LANGUAGE plpgsql
                     AS 'BEGIN RAISE EXCEPTION ''secret'' USING ERRCODE = code; END';
                 CREATE TABLE slow_commits (id int);
                 CREATE FUNCTION wait() RETURNS trigger LANGUAGE plpgsql
                     AS 'BEGIN PERFORM pg_sleep(30); RETURN NULL; END';
                 CREATE CONSTRAINT TRIGGER wait AFTER INSERT ON slow_commits
                     DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION wait();"
            ))
            .await;
        Some(database)
    }

    async fn connect(&self) -> PgConnection {
        PgConnection::connect(&self.url).await.expect("connects")
    }

    async fn admin(&self, sql: &str) {
        self.connect()
            .await
            .execute(sqlx::raw_sql(AssertSqlSafe(sql.to_owned())))
            .await
            .expect("runs");
    }

    async fn number(&self, sql: &str) -> i64 {
        self.connect()
            .await
            .fetch_one(sqlx::raw_sql(AssertSqlSafe(sql.to_owned())))
            .await
            .expect("reads")
            .get(0)
    }

    /// The certificate of the server, or `None` when it has no TLS.
    pub(crate) async fn certificate(&self) -> Option<String> {
        self.connect()
            .await
            .fetch_one(sqlx::raw_sql(
                "SELECT CASE current_setting('ssl')
                        WHEN 'on' THEN pg_read_file(current_setting('ssl_cert_file')) END",
            ))
            .await
            .expect("reads")
            .get(0)
    }

    pub(crate) async fn count(&self, table: &str) -> i64 {
        self.number(&format!("SELECT count(*) FROM {}.{table}", self.schema))
            .await
    }

    /// Waits until the row's statement, or its `COMMIT`, is in `pg_sleep`.
    pub(crate) async fn until_active(&self, row: &Row) {
        let sleeping = format!(
            "SELECT count(*) FROM pg_stat_activity
              WHERE usename = '{}' AND wait_event = 'PgSleep'",
            row.login
        );
        for _ in 0..500 {
            if self.number(&sleeping).await > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the statement does not run");
    }

    pub(crate) async fn terminate(&self, row: &Row) {
        self.admin(&format!(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = '{}'",
            row.login
        ))
        .await;
    }

    /// A row free to connect to the server, once at a time: the next statement
    /// waits until the connection is reset.
    pub(crate) async fn row(&self, config: Value) -> Row {
        self.row_with(config, json!({"max_size": 1}), AddressPolicy::Any)
            .await
            .expect("registers")
    }

    /// A row with `config` over the settings of the server.
    pub(crate) async fn row_with(
        &self,
        config: Value,
        topology: Value,
        addresses: AddressPolicy,
    ) -> Result<Row, String> {
        let server = PgConnectOptions::from_str(&self.url).expect("a url");
        let mut whole = json!({
            "host": server.get_host(),
            "port": server.get_port(),
            "database": server.get_database().unwrap_or("postgres"),
            "tls": "off",
        });
        for (name, value) in config.as_object().expect("settings") {
            whole[name] = value.clone();
        }

        let plugin = PostgresPlugin::try_new()
            .expect("plugin admits")
            .connecting_to(addresses);
        let manager = Arc::new(Manager::new());
        let mut kinds = ResourceActivatorRegistry::new();
        for factory in plugin.resources() {
            kinds
                .insert(factory.key().as_str().to_owned(), factory)
                .expect("one kind");
        }
        let expressions = nebula_expression::ExpressionEngine::default();
        let credential = CredentialKey::new("basic_auth").expect("credential key");
        let login = IdentityPassword::new(&self.schema, SecretString::new(&self.password));
        let guard = ErasedCredentialGuard::from_typed(
            CredentialGuard::new(login),
            CredentialGuardMetadata::new(CredentialId::new(), credential.clone(), 1, 1)
                .with_scope(TenantScope::new("org", "workspace")),
        );
        let registered = kinds
            .register(
                "postgres.database",
                &manager,
                RegisterRequest {
                    config: ResourceConfigInput::data(whole),
                    expr_engine: &expressions,
                    slot_bindings: vec![SlotBinding {
                        slot_name: "login".to_owned(),
                        credential_key: credential,
                        credential_id: None,
                        credential_scope: None,
                    }],
                    slot_installs: vec![CredentialSlotInstall {
                        slot_name: "login".to_owned(),
                        guard,
                    }],
                    scope: ScopeLevel::Global,
                    recovery_gate: None,
                    topology: Some(topology),
                    resilience_override: None,
                    limit_key: None,
                    row_id: None,
                },
            )
            .await
            .map_err(|error| error.to_string())?;
        Ok(Row {
            url: self.url.clone(),
            login: self.schema.clone(),
            plugin,
            manager,
            identity: registered.slot_identity,
        })
    }
}

/// One `postgres.database` row and the actions over it.
pub(crate) struct Row {
    url: String,
    login: String,
    plugin: PostgresPlugin,
    manager: Arc<Manager>,
    identity: SlotIdentity,
}

impl Row {
    pub(crate) async fn query(&self, sql: &str, parameters: Value) -> Result<Value, ActionError> {
        self.run(0, "query", sql, parameters).await
    }

    pub(crate) async fn execute(&self, sql: &str, parameters: Value) -> Result<Value, ActionError> {
        self.run(1, "execute", sql, parameters).await
    }

    async fn run(
        &self,
        index: usize,
        name: &str,
        sql: &str,
        parameters: Value,
    ) -> Result<Value, ActionError> {
        let context = TestContextBuilder::new()
            .build()
            .with_resources(Arc::new(BoundRow {
                manager: Arc::clone(&self.manager),
                identity: self.identity.clone(),
            }));
        let node = NodeDefinition::new(node_key!("call"), "Call", "postgres", name).expect("node");
        let factory = self.plugin.actions().remove(index);
        let handle = factory.instantiate(&node, &context).await?;
        let ActionHandle::Stateless(action) = handle else {
            panic!("the action is stateless");
        };
        let input = json!({"sql": sql, "parameters": parameters});
        let prepared = action.prepare_input(ActionInput::Raw(input))?;
        match action.dispatch(prepared, &context).await? {
            ActionResult::Success { output } => Ok(output.into_value().expect("a value")),
            other => panic!("unexpected result: {other:?}"),
        }
    }

    /// How many connections the row has to the server.
    pub(crate) async fn connections(&self) -> i64 {
        let mut admin = PgConnection::connect(&self.url).await.expect("connects");
        admin
            .fetch_one(sqlx::raw_sql(AssertSqlSafe(format!(
                "SELECT count(*) FROM pg_stat_activity WHERE usename = '{}'",
                self.login
            ))))
            .await
            .expect("reads")
            .get(0)
    }
}

/// What the record of a failed node says: its error and the static texts of
/// what caused it.
pub(crate) fn detail(error: &ActionError) -> String {
    let error: &dyn std::error::Error = error;
    std::iter::successors(Some(error), |error| error.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

struct BoundRow {
    manager: Arc<Manager>,
    identity: SlotIdentity,
}

impl ResourceAccessor for BoundRow {
    fn has(&self, key: &ResourceKey) -> bool {
        self.resource_handle_any(key).is_ok()
    }

    fn resource_handle_any(
        &self,
        key: &ResourceKey,
    ) -> Result<Box<dyn Any + Send + Sync>, CoreError> {
        let context = ResourceContext::minimal(Scope::default(), CancellationToken::new());
        self.manager
            .handle_any(key, &context, &AcquireOptions::default(), &self.identity)
            .map_err(|error| error.to_core_error())
    }
}
