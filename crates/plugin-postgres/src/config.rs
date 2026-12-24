//! Where a database is, and the bounds of a statement.

use std::{fmt, time::Duration};

use nebula_resource::{ConfigFingerprint, Error, ResourceConfig};
use nebula_schema::{EnumSelect, Schema};
use serde::Deserialize;
use sqlx::{
    ConnectOptions as _,
    postgres::{PgConnectOptions, PgSslMode},
};

const DEFAULT_PORT: u16 = 5432;
const DEFAULT_STATEMENT_TIMEOUT_MS: u64 = 30_000;
/// Below the longest a call to a resource may take.
const MAX_STATEMENT_TIMEOUT_MS: u64 = 240_000;
const DEFAULT_MAX_RESULT_BYTES: u64 = 1024 * 1024;
const APPLICATION_NAME: &str = "nebula";

/// How a connection is protected.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, EnumSelect)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TlsMode {
    /// Encrypted, to a server whose certificate is valid for the host.
    #[default]
    #[property(display(label = "Verify the server's certificate"))]
    Verify,
    /// Encrypted, to whoever answers: the certificate is not checked.
    #[property(display(label = "Encrypt only, any certificate"))]
    Encrypt,
    /// Not encrypted.
    #[property(display(label = "Off, for a trusted network"))]
    Off,
}

/// Configuration of a [`Database`](crate::Database).
///
/// The host and the database are required. `Debug` shows neither.
#[derive(Clone, Deserialize, Schema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DatabaseConfig {
    /// Name or address of the server.
    #[property(display(label = "Host", placeholder = "db.example.com"))]
    pub host: String,
    /// Port of the server; 5432 when absent.
    #[property(display(label = "Port"), input(default = 5432))]
    pub port: Option<u16>,
    /// Name of the database.
    #[property(display(label = "Database", placeholder = "orders"))]
    pub database: String,
    /// Protection of the connection; the certificate is verified when absent.
    #[property(display(label = "TLS"), input(default = "verify"))]
    pub tls: Option<TlsMode>,
    /// PEM certificates trusted in addition to the platform's roots.
    #[property(display(
        label = "Extra root certificates (PEM)",
        widget = textarea,
        description = "For a server whose certificate is signed by a private authority."
    ))]
    pub extra_root_certificates_pem: Option<Vec<String>>,
    /// Time allowed for one statement, in milliseconds; 30 seconds when absent.
    #[property(
        display(
            label = "Statement timeout (ms)",
            description = "The server stops a longer statement, which then changed nothing."
        ),
        input(default = 30000)
    )]
    pub statement_timeout_ms: Option<u64>,
    /// Largest answer as JSON, in bytes; 1 MiB when absent.
    #[property(
        display(
            label = "Max result bytes",
            description = "A statement with a larger answer fails and changes nothing."
        ),
        input(default = 1048576)
    )]
    pub max_result_bytes: Option<u64>,
}

impl DatabaseConfig {
    /// A configuration for `database` on `host`, everything else at its default.
    #[must_use]
    pub fn new(host: impl Into<String>, database: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            port: None,
            database: database.into(),
            tls: None,
            extra_root_certificates_pem: None,
            statement_timeout_ms: None,
            max_result_bytes: None,
        }
    }

    /// The host without the brackets an IPv6 address may be written in.
    pub(crate) fn host(&self) -> &str {
        self.host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(&self.host)
    }

    fn port(&self) -> u16 {
        self.port.unwrap_or(DEFAULT_PORT)
    }

    fn tls(&self) -> TlsMode {
        self.tls.unwrap_or_default()
    }

    fn roots(&self) -> &[String] {
        self.extra_root_certificates_pem.as_deref().unwrap_or(&[])
    }

    pub(crate) fn statement_timeout(&self) -> Duration {
        Duration::from_millis(
            self.statement_timeout_ms
                .unwrap_or(DEFAULT_STATEMENT_TIMEOUT_MS),
        )
    }

    pub(crate) fn max_result_bytes(&self) -> u64 {
        self.max_result_bytes.unwrap_or(DEFAULT_MAX_RESULT_BYTES)
    }

    /// Options of a connection, without an address and a login.
    pub(crate) fn options(&self) -> PgConnectOptions {
        // Not from a password file of the machine. What `PG*` variables of the
        // process say is overwritten, except its client certificate.
        let options = PgConnectOptions::new_without_pgpass()
            .host(self.host())
            .port(self.port())
            .database(&self.database)
            .application_name(APPLICATION_NAME)
            .ssl_mode(match self.tls() {
                TlsMode::Verify => PgSslMode::VerifyFull,
                TlsMode::Encrypt => PgSslMode::Require,
                TlsMode::Off => PgSslMode::Disable,
            })
            // A pooler refuses a startup parameter that it does not know.
            .extra_float_digits(None)
            // The text of a statement does not belong in the log.
            .disable_statement_logging();
        if self.roots().is_empty() {
            options
        } else {
            options.ssl_root_cert_from_pem(self.roots().join("\n").into_bytes())
        }
    }
}

impl fmt::Debug for DatabaseConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DatabaseConfig")
            .field("port", &self.port())
            .field("tls", &self.tls())
            .field("extra_root_certificates", &self.roots().len())
            .field("statement_timeout", &self.statement_timeout())
            .field("max_result_bytes", &self.max_result_bytes())
            .finish_non_exhaustive()
    }
}

/// A refusal of the configuration, told to whoever saves it.
fn refused(detail: &'static str) -> Error {
    Error::permanent(detail).with_detail(detail)
}

impl ResourceConfig for DatabaseConfig {
    fn validate(&self) -> Result<(), Error> {
        let host = self.host();
        // A path would name a socket of the worker's machine.
        if host.is_empty()
            || host
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || "/@?#[]".contains(c))
        {
            return Err(refused(
                "host must be the name or the address of a server, without a scheme or a port",
            ));
        }
        if self.port() == 0 {
            return Err(refused("port must be from 1 to 65535"));
        }
        if self.database.is_empty() || self.database.contains('\0') {
            return Err(refused("database must be the name of a database"));
        }
        if !(1..=MAX_STATEMENT_TIMEOUT_MS).contains(&(self.statement_timeout_ms.unwrap_or(1))) {
            return Err(refused("statement_timeout_ms must be from 1 to 240000"));
        }
        if self.max_result_bytes() == 0 {
            return Err(refused("max_result_bytes must be positive"));
        }
        if !self.roots().is_empty() && self.tls() != TlsMode::Verify {
            return Err(refused(
                "extra_root_certificates_pem has no effect unless tls is verify",
            ));
        }
        if !(self.roots().iter()).all(|pem| pem.contains("-----BEGIN CERTIFICATE-----")) {
            return Err(refused(
                "extra_root_certificates_pem must hold certificates in PEM",
            ));
        }
        Ok(())
    }

    /// Of the values in effect: a default written out changes nothing.
    fn fingerprint(&self) -> u64 {
        let tls = match self.tls() {
            TlsMode::Verify => "verify",
            TlsMode::Encrypt => "encrypt",
            TlsMode::Off => "off",
        };
        ConfigFingerprint::new()
            .field("host", self.host())
            .field("port", &self.port())
            .field("database", &self.database)
            .field("tls", tls)
            .field("extra_root_certificates_pem", self.roots())
            .field("statement_timeout_ms", &self.statement_timeout())
            .field("max_result_bytes", &self.max_result_bytes())
            .finish()
    }

    /// The host, whatever the slot: a login goes to no other server.
    fn credential_hosts(&self, _slot: &str) -> Option<Vec<String>> {
        Some(vec![self.host().to_owned()])
    }
}

#[cfg(test)]
mod tests {
    use nebula_schema::HasSchema as _;
    use rstest::rstest;
    use serde_json::{Map, Value, json};

    use super::*;

    /// A form submits the defaults it shows, and an absent value means the same.
    #[test]
    fn the_defaults_of_the_form_are_the_ones_in_effect() {
        let form = DatabaseConfig::schema()
            .expect("schema")
            .form()
            .expect("form");
        let form = serde_json::to_value(form).expect("serializes");
        let mut shown: Map<String, Value> = form["root"]["fields"]
            .as_array()
            .expect("fields")
            .iter()
            .filter_map(|field| {
                let default = field.get("default")?;
                Some((field["key"].as_str()?.to_owned(), default.clone()))
            })
            .collect();
        assert_eq!(shown.len(), 4, "{form}");
        shown.insert("host".to_owned(), json!("db.example.com"));
        shown.insert("database".to_owned(), json!("orders"));

        let shown: DatabaseConfig = serde_json::from_value(shown.into()).expect("config");
        let absent = DatabaseConfig::new("db.example.com", "orders");
        shown.validate().expect("valid");
        assert_eq!(shown.fingerprint(), absent.fingerprint());
        let debug = format!("{absent:?}");
        assert!(!debug.contains("example.com") && !debug.contains("orders"));
    }

    #[rstest]
    #[case::socket(json!({"host": "/var/run/postgresql"}))]
    #[case::url(json!({"host": "postgres://db.example.com"}))]
    #[case::no_host(json!({"host": ""}))]
    #[case::port_zero(json!({"port": 0}))]
    #[case::no_database(json!({"database": ""}))]
    #[case::no_time(json!({"statement_timeout_ms": 0}))]
    #[case::too_much_time(json!({"statement_timeout_ms": 240_001}))]
    #[case::no_answer(json!({"max_result_bytes": 0}))]
    #[case::not_a_certificate(json!({"extra_root_certificates_pem": ["oops"]}))]
    #[case::certificate_nobody_checks(json!({
        "tls": "encrypt",
        "extra_root_certificates_pem": ["-----BEGIN CERTIFICATE-----"]
    }))]
    fn a_setting_that_cannot_work_is_refused_when_it_is_saved(#[case] change: Value) {
        let mut config = json!({"host": "db.example.com", "database": "orders"});
        for (name, value) in change.as_object().expect("an object") {
            config[name] = value.clone();
        }
        let config: DatabaseConfig = serde_json::from_value(config).expect("the shape is right");
        config.validate().expect_err("refused");
    }

    #[test]
    fn every_setting_makes_another_connection() {
        let of = |change: fn(&mut DatabaseConfig)| {
            let mut config = DatabaseConfig::new("a", "b");
            change(&mut config);
            config.fingerprint()
        };
        let all = [
            of(|_| ()),
            of(|config| config.host = "c".to_owned()),
            of(|config| config.port = Some(1)),
            of(|config| config.database = "c".to_owned()),
            of(|config| config.tls = Some(TlsMode::Off)),
            of(|config| config.tls = Some(TlsMode::Encrypt)),
            of(|config| config.extra_root_certificates_pem = Some(vec!["c".to_owned()])),
            of(|config| config.statement_timeout_ms = Some(1)),
            of(|config| config.max_result_bytes = Some(1)),
        ];
        let different: std::collections::HashSet<_> = all.into_iter().collect();
        assert_eq!(different.len(), all.len());
    }

    #[test]
    fn a_login_goes_to_the_host_only() {
        for (host, sent_to) in [("db.example.com", "db.example.com"), ("[::1]", "::1")] {
            let config = DatabaseConfig::new(host, "orders");
            config.validate().expect("valid");
            assert_eq!(
                config.credential_hosts("login"),
                Some(vec![sent_to.to_owned()])
            );
        }
    }
}
