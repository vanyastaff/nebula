//! `postgres.database`: one database, its connections and its login.

use std::{
    fmt,
    time::{Duration, Instant},
};

use nebula_credential::BasicAuthCredential;
use nebula_resource::{
    AddressError, AddressPolicy, BrokenCheck, CheckCost, Component, CredentialSlot, Error,
    InstanceMetrics, Metadata, PinSlots, PoolConfig, PoolProvider, Pooled, Provider,
    RecycleDecision, Resource, ResourceContext, TeardownCx,
    call::{OperationError, SessionClosed, SessionEnd, SessionProvider},
    kind,
};
use sqlx::{Connection as _, Executor as _, postgres::PgConnection};
use tokio::sync::Mutex;

use crate::{config::DatabaseConfig, refusal::Refusal, session::Transaction};

/// `postgres.database`: a PostgreSQL database with its pool of connections.
///
/// A connection logs in once with the bound login. A changed login gets new
/// connections; the old ones finish what they do and are closed.
///
/// Each statement runs in a transaction of its own, and a connection is reset
/// before another run gets it, so that no setting, lock or temporary table of
/// one run reaches the next.
#[derive(Resource)]
pub struct Database {
    #[credential(key = "login", purpose = "User name and password")]
    login: CredentialSlot<BasicAuthCredential>,
    addresses: AddressPolicy,
}

impl fmt::Debug for Database {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Database")
            .field("addresses", &self.addresses)
            .finish_non_exhaustive()
    }
}

impl Database {
    /// The resource, connecting only where `addresses` allows.
    #[must_use]
    pub fn connecting_to(addresses: AddressPolicy) -> Self {
        Self {
            login: CredentialSlot::<BasicAuthCredential>::empty(),
            addresses,
        }
    }
}

impl Component for Database {
    type Kind = kind::Resource;
    type Config = DatabaseConfig;

    const KEY: &'static str = "postgres.database";

    fn metadata() -> Metadata {
        Metadata::new(
            nebula_resource::metadata_name!("PostgreSQL database"),
            "A PostgreSQL database: its address, limits and login, with connections shared by the workflows that use it",
        )
    }
}

/// One connection of a [`Database`], used through
/// [`Transaction`].
pub struct Connection {
    /// Behind a lock for the hooks of the pool, which only borrow it. Nobody
    /// waits there: a connection has one user at a time.
    client: Mutex<PgConnection>,
    /// Between two statements, so that the next one can use it.
    pub(crate) usable: bool,
    /// When the server last answered.
    heard: Instant,
    pub(crate) statement_timeout: Duration,
    pub(crate) max_result_bytes: u64,
}

impl fmt::Debug for Connection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Connection")
            .field("usable", &self.usable)
            .finish_non_exhaustive()
    }
}

impl Connection {
    pub(crate) fn client(&mut self) -> &mut PgConnection {
        self.client.get_mut()
    }

    pub(crate) fn touch(&mut self) {
        self.heard = Instant::now();
    }
}

/// How long one address of several may take before the next is tried. The time
/// for all of them is the pool's `create_timeout_ms`.
const ONE_ADDRESS: Duration = Duration::from_secs(5);

/// A connection that was used this short ago is taken to be alive.
const FRESH: Duration = Duration::from_secs(1);

/// How long the reset of a connection may take before it is closed instead.
const RESET: Duration = Duration::from_secs(5);

#[async_trait::async_trait]
impl Provider for Database {
    type Instance = Connection;
    type Topology = Pooled<Self>;

    #[tracing::instrument(level = "debug", name = "postgres.connect", skip_all, err)]
    async fn create(
        &self,
        config: &DatabaseConfig,
        _context: &ResourceContext,
    ) -> Result<Connection, Error> {
        let Some(login) = self.login.load() else {
            return Err(Error::permanent("the login slot holds nothing"));
        };
        let options = config
            .options()
            .username(login.identity())
            .password(login.password().expose_secret());

        let addresses = nebula_resource::resolve_host(config.host(), self.addresses)
            .await
            .map_err(unreachable_host)?;
        let mut addresses = addresses.into_iter().peekable();
        while let Some(address) = addresses.next() {
            // The address that was checked, and the name for the certificate.
            let options = options.clone().hostaddr(address);
            let connecting = PgConnection::connect_with(&options);
            let connected = if addresses.peek().is_none() {
                connecting.await
            } else {
                match tokio::time::timeout(ONE_ADDRESS, connecting).await {
                    Ok(connected) => connected,
                    Err(_elapsed) => continue,
                }
            };
            match connected {
                Ok(client) => {
                    return Ok(Connection {
                        client: Mutex::new(client),
                        usable: true,
                        heard: Instant::now(),
                        statement_timeout: config.statement_timeout(),
                        max_result_bytes: config.max_result_bytes(),
                    });
                },
                // Another address may answer; what a server says holds for all.
                Err(sqlx::Error::Io(_)) if addresses.peek().is_some() => {},
                Err(error) => return Err(Refusal::of(&error).into_connecting()),
            }
        }
        Err(unreachable_host(AddressError::Unresolved(
            std::io::ErrorKind::NotFound.into(),
        )))
    }

    async fn check(&self, connection: &Connection) -> Result<(), Error> {
        if connection.heard.elapsed() < FRESH {
            return Ok(());
        }
        let mut client = connection.client.lock().await;
        client
            .ping()
            .await
            .map_err(|error| Refusal::of(&error).into_connecting())
    }

    fn check_cost(&self) -> CheckCost {
        CheckCost::Expensive
    }

    async fn destroy(&self, connection: Connection, cx: TeardownCx) -> Result<(), Error> {
        let usable = connection.usable;
        let client = connection.client.into_inner();
        let closing = async {
            if usable {
                client.close().await
            } else {
                client.close_hard().await
            }
        };
        match tokio::time::timeout_at(cx.deadline.into(), closing).await {
            Ok(Err(_)) => Err(Error::transient("the connection was not closed properly")),
            // Dropped at the deadline, which closes the socket.
            Ok(Ok(())) | Err(_) => Ok(()),
        }
    }
}

/// Why no address of the host is tried.
fn unreachable_host(error: AddressError) -> Error {
    match error {
        AddressError::Refused => {
            const DETAIL: &str = "the host is on a private network, which NEBULA_POSTGRES_PRIVATE_NETWORK does not allow";
            Error::permanent(DETAIL).with_detail(DETAIL)
        },
        error => {
            const DETAIL: &str = "the host name does not resolve";
            Error::transient(DETAIL)
                .with_detail(DETAIL)
                .with_source(error)
        },
    }
}

impl PoolProvider for Database {
    /// A database counts its connections, and servers and firewalls drop idle
    /// ones: none is kept without need, and one is asked before it is used.
    fn pool_defaults() -> PoolConfig {
        PoolConfig {
            min_size: 0,
            test_on_checkout: true,
            create_timeout: Duration::from_secs(15),
            ..PoolConfig::default()
        }
    }

    fn is_broken(&self, connection: &Connection) -> BrokenCheck {
        if connection.usable {
            BrokenCheck::Healthy
        } else {
            BrokenCheck::Broken("the last statement did not end".to_owned())
        }
    }

    /// Clears what a run may leave behind: settings, a role, advisory locks,
    /// temporary tables, `LISTEN`, prepared statements.
    async fn recycle(
        &self,
        connection: &Connection,
        _metrics: &InstanceMetrics,
    ) -> Result<RecycleDecision, Error> {
        let mut client = connection.client.lock().await;
        let reset = async {
            // The client's own list of them first.
            client.clear_cached_statements().await?;
            client.execute(sqlx::raw_sql("DISCARD ALL")).await
        };
        Ok(match tokio::time::timeout(RESET, reset).await {
            Ok(Ok(_)) => RecycleDecision::Keep,
            Ok(Err(error)) => {
                let _logged = Refusal::of(&error);
                RecycleDecision::Drop
            },
            Err(_elapsed) => RecycleDecision::Drop,
        })
    }
}

impl SessionProvider for Database {
    type Session<'c> = Transaction<'c>;

    async fn open<'c>(
        &'c self,
        connection: &'c mut Connection,
        _slots: &'c <Self as PinSlots>::Pinned,
    ) -> Result<Transaction<'c>, OperationError> {
        Ok(Transaction::on(connection))
    }

    async fn close<'c>(&'c self, transaction: Transaction<'c>, end: SessionEnd) -> SessionClosed {
        transaction.close(end).await
    }
}
