//! Operator configuration of an HTTP resource and the auth-neutral transport
//! built from it.

use std::{fmt, sync::Arc, time::Duration};

use http::HeaderName;
use nebula_resource::{ConfigFingerprint, Error, ResourceConfig};
use reqwest::{Url, header::HeaderValue};
use serde::Deserialize;

use super::{
    address::{AddressPolicy, PublicResolver, literal_address},
    auth::ApiKeyPlace,
};

const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_READ_IDLE_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_MAX_RESPONSE_BYTES: u64 = 1024 * 1024;
const DEFAULT_MAX_STREAM_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_API_KEY_HEADER: HeaderName = HeaderName::from_static("x-api-key");

/// Operator configuration of an HTTP resource: where the API lives and the
/// transport's bounds. It carries no credential; those come from the
/// resource's credential slots.
///
/// `base_url` is an origin plus an optional mount prefix
/// (`https://api.example.com/v3`); every request path is appended to it and
/// may not leave its origin. It must be `https`, or `http` for a loopback
/// host only, without userinfo, query or fragment.
///
/// Its `Debug` output redacts `base_url`.
#[derive(Clone, PartialEq, Eq, Hash, Deserialize, nebula_schema::Schema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct HttpConfig {
    /// Origin plus optional mount prefix every request path is appended to.
    #[property(display(label = "Base URL"))]
    pub base_url: String,
    /// Time allowed to establish a connection, TLS included, in milliseconds.
    #[property(display(label = "Connect timeout (ms)"), input(default = 5000))]
    #[serde(default = "default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    /// Time allowed for one buffered request, response body included, in
    /// milliseconds. The unit's deadline may shorten it.
    #[property(display(label = "Request timeout (ms)"), input(default = 30000))]
    #[serde(default = "default_request_timeout_ms")]
    pub request_timeout_ms: u64,
    /// Longest silence allowed between two reads of a response, in
    /// milliseconds; it bounds a stalled stream.
    #[property(display(label = "Read idle timeout (ms)"), input(default = 30000))]
    #[serde(default = "default_read_idle_timeout_ms")]
    pub read_idle_timeout_ms: u64,
    /// Largest buffered response body, in bytes.
    #[property(display(label = "Max response bytes"), input(default = 1048576))]
    #[serde(default = "default_max_response_bytes")]
    pub max_response_bytes: u64,
    /// Largest streamed response body, in bytes.
    #[property(display(label = "Max stream bytes"), input(default = 67108864))]
    #[serde(default = "default_max_stream_bytes")]
    pub max_stream_bytes: u64,
    /// PEM certificates trusted in addition to the platform's roots, for a
    /// private certificate authority.
    #[property(display(label = "Extra root certificates (PEM)"), input(default = []))]
    #[serde(default = "Vec::new")]
    pub extra_root_certificates_pem: Vec<String>,
    /// `User-Agent` sent with every request; the HTTP client's own when
    /// absent.
    #[property(display(label = "User agent"))]
    pub user_agent: Option<String>,
}

fn default_connect_timeout_ms() -> u64 {
    DEFAULT_CONNECT_TIMEOUT_MS
}

fn default_request_timeout_ms() -> u64 {
    DEFAULT_REQUEST_TIMEOUT_MS
}

fn default_read_idle_timeout_ms() -> u64 {
    DEFAULT_READ_IDLE_TIMEOUT_MS
}

fn default_max_response_bytes() -> u64 {
    DEFAULT_MAX_RESPONSE_BYTES
}

fn default_max_stream_bytes() -> u64 {
    DEFAULT_MAX_STREAM_BYTES
}

impl HttpConfig {
    /// A configuration for `base_url` with the default bounds: 5 s connect,
    /// 30 s request, 30 s read idle, 1 MiB buffered and 64 MiB streamed
    /// response bodies, platform roots only.
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            connect_timeout_ms: DEFAULT_CONNECT_TIMEOUT_MS,
            request_timeout_ms: DEFAULT_REQUEST_TIMEOUT_MS,
            read_idle_timeout_ms: DEFAULT_READ_IDLE_TIMEOUT_MS,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            max_stream_bytes: DEFAULT_MAX_STREAM_BYTES,
            extra_root_certificates_pem: Vec::new(),
            user_agent: None,
        }
    }

    /// Sets the connect timeout.
    #[must_use]
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout_ms = millis(timeout);
        self
    }

    /// Sets the buffered request timeout.
    #[must_use]
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout_ms = millis(timeout);
        self
    }

    /// Sets the read idle timeout.
    #[must_use]
    pub fn with_read_idle_timeout(mut self, timeout: Duration) -> Self {
        self.read_idle_timeout_ms = millis(timeout);
        self
    }

    /// Sets the largest buffered response body.
    #[must_use]
    pub fn with_max_response_bytes(mut self, bytes: u64) -> Self {
        self.max_response_bytes = bytes;
        self
    }

    /// Sets the largest streamed response body.
    #[must_use]
    pub fn with_max_stream_bytes(mut self, bytes: u64) -> Self {
        self.max_stream_bytes = bytes;
        self
    }

    /// Trusts one more PEM root certificate (or bundle).
    #[must_use]
    pub fn with_extra_root_certificate_pem(mut self, pem: impl Into<String>) -> Self {
        self.extra_root_certificates_pem.push(pem.into());
        self
    }

    /// Sets the `User-Agent` header.
    #[must_use]
    pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = Some(user_agent.into());
        self
    }

    /// The parsed base URL, checked as the type docs say.
    fn base(&self) -> Result<Url, Error> {
        let base = Url::parse(&self.base_url)
            .map_err(|_| refused("http base_url is not a valid absolute URL"))?;
        if base.cannot_be_a_base() || base.host_str().is_none() {
            return Err(refused("http base_url has no host"));
        }
        if !base.username().is_empty() || base.password().is_some() {
            return Err(refused(
                "http base_url must not carry userinfo; credentials come from credential slots",
            ));
        }
        if base.query().is_some() || base.fragment().is_some() {
            return Err(refused(
                "http base_url must not carry a query or a fragment",
            ));
        }
        match base.scheme() {
            "https" => Ok(base),
            "http" if is_loopback(&base) => Ok(base),
            "http" => Err(refused(
                "http base_url must use https unless its host is loopback",
            )),
            _ => Err(refused("http base_url must use https")),
        }
    }

    /// The extra roots, each PEM parsed into at least one certificate.
    fn extra_roots(&self) -> Result<Vec<reqwest::Certificate>, Error> {
        let mut roots = Vec::new();
        for pem in &self.extra_root_certificates_pem {
            let certificates = reqwest::Certificate::from_pem_bundle(pem.as_bytes())
                .map_err(|_| refused("an extra root certificate is not valid PEM"))?;
            if certificates.is_empty() {
                return Err(refused("an extra root certificate holds no certificate"));
            }
            roots.extend(certificates);
        }
        Ok(roots)
    }

    fn user_agent_header(&self) -> Result<Option<HeaderValue>, Error> {
        self.user_agent
            .as_deref()
            .map(|agent| {
                HeaderValue::from_str(agent)
                    .map_err(|_| refused("http user_agent is not a valid header value"))
            })
            .transpose()
    }
}

impl fmt::Debug for HttpConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpConfig")
            .field("base_url", &"<redacted>")
            .field("connect_timeout_ms", &self.connect_timeout_ms)
            .field("request_timeout_ms", &self.request_timeout_ms)
            .field("read_idle_timeout_ms", &self.read_idle_timeout_ms)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("max_stream_bytes", &self.max_stream_bytes)
            .field(
                "extra_root_certificates",
                &self.extra_root_certificates_pem.len(),
            )
            .field("user_agent", &self.user_agent.is_some())
            .finish()
    }
}

impl ResourceConfig for HttpConfig {
    /// Rejects an unusable configuration with a permanent error whose text
    /// never echoes the URL.
    fn validate(&self) -> Result<(), Error> {
        self.base()?;
        for (value, what) in [
            (
                self.connect_timeout_ms,
                "http connect_timeout_ms must be positive",
            ),
            (
                self.request_timeout_ms,
                "http request_timeout_ms must be positive",
            ),
            (
                self.read_idle_timeout_ms,
                "http read_idle_timeout_ms must be positive",
            ),
            (
                self.max_response_bytes,
                "http max_response_bytes must be positive",
            ),
            (
                self.max_stream_bytes,
                "http max_stream_bytes must be positive",
            ),
        ] {
            if value == 0 {
                return Err(refused(what));
            }
        }
        self.extra_roots()?;
        self.user_agent_header()?;
        self.fingerprinted().try_finish()?;
        Ok(())
    }

    /// Stable across builds: the effect journal binds recorded effects to
    /// it. Every field is operationally significant.
    fn fingerprint(&self) -> u64 {
        self.fingerprinted().finish()
    }

    /// The host of the base URL, whatever the slot: a request cannot leave it,
    /// and a redirect is not followed.
    fn credential_hosts(&self, _slot: &str) -> Option<Vec<String>> {
        let base = self.base().ok()?;
        base.host_str().map(|host| vec![host.to_owned()])
    }
}

impl HttpConfig {
    /// Every field, by its wire name, for the stable fingerprint.
    fn fingerprinted(&self) -> ConfigFingerprint {
        let Self {
            base_url,
            connect_timeout_ms,
            request_timeout_ms,
            read_idle_timeout_ms,
            max_response_bytes,
            max_stream_bytes,
            extra_root_certificates_pem,
            user_agent,
        } = self;
        ConfigFingerprint::new()
            .field("base_url", base_url)
            .field("connect_timeout_ms", connect_timeout_ms)
            .field("request_timeout_ms", request_timeout_ms)
            .field("read_idle_timeout_ms", read_idle_timeout_ms)
            .field("max_response_bytes", max_response_bytes)
            .field("max_stream_bytes", max_stream_bytes)
            .field("extra_root_certificates_pem", extra_root_certificates_pem)
            .field("user_agent", user_agent)
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// A permanent refusal of the configuration. Its text is static, so a failed
/// node's record repeats it.
fn refused(detail: &'static str) -> Error {
    Error::permanent(detail).with_detail(detail)
}

fn is_loopback(url: &Url) -> bool {
    url.host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case("localhost"))
        || literal_address(url).is_some_and(|address| address.is_loopback())
}

/// The bounds a transport applies to every exchange.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    /// Budget of one buffered exchange, body included.
    pub(super) request_timeout: Duration,
    /// Largest buffered response body.
    pub(super) max_response_bytes: u64,
    /// Largest streamed response body.
    pub(super) max_stream_bytes: u64,
}

struct TransportInner {
    client: reqwest::Client,
    base: Url,
    limits: Limits,
}

/// The auth-neutral HTTP transport of one resource instance: a connection
/// pool bound to one base URL, built once in `Provider::create` and reused
/// across credential rotations (credentials are applied per attempt, never
/// stored here).
///
/// Its policy is fixed: redirects are never followed (a `3xx` is an
/// answer; following it would be a new unit), requests are never retried by
/// the client, no proxy, no `Referer`, no cookie store, no default
/// credentials. TLS verifies against the platform's roots plus the
/// configured extra roots; there is no switch to skip verification. An
/// `https` base allows `https` only. Which addresses it may connect to is an
/// [`AddressPolicy`].
///
/// Cloning shares the pool. `Debug` shows no URL.
#[derive(Clone)]
pub struct HttpTransport {
    inner: Arc<TransportInner>,
    api_key_place: ApiKeyPlace,
}

impl HttpTransport {
    /// Builds the transport for `config`, free to connect to any address.
    ///
    /// # Errors
    ///
    /// A permanent [`Error`] when `config` does not validate or the client
    /// cannot be built; its text never echoes the URL.
    pub fn new(config: &HttpConfig) -> Result<Self, Error> {
        Self::with_address_policy(config, AddressPolicy::Any)
    }

    /// Builds the transport for `config`, connecting only where `policy`
    /// allows. A request to a refused host fails before anything is sent.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new), and a permanent [`Error`] when the base URL
    /// names an address `policy` refuses.
    pub fn with_address_policy(config: &HttpConfig, policy: AddressPolicy) -> Result<Self, Error> {
        config.validate()?;
        let base = config.base()?;
        if literal_address(&base).is_some_and(|address| !policy.allows(address)) {
            return Err(refused(
                "http base_url names an address this deployment may not connect to",
            ));
        }
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .referer(false)
            .connect_timeout(Duration::from_millis(config.connect_timeout_ms))
            .read_timeout(Duration::from_millis(config.read_idle_timeout_ms))
            .https_only(base.scheme() == "https")
            .tls_certs_merge(config.extra_roots()?);
        if let Some(agent) = config.user_agent_header()? {
            builder = builder.user_agent(agent);
        }
        if policy == AddressPolicy::PublicOnly {
            builder = builder.dns_resolver(PublicResolver);
        }
        let client = builder
            .build()
            .map_err(|_| refused("the HTTP client could not be built"))?;
        Ok(Self {
            inner: Arc::new(TransportInner {
                client,
                base,
                limits: Limits {
                    request_timeout: Duration::from_millis(config.request_timeout_ms),
                    max_response_bytes: config.max_response_bytes,
                    max_stream_bytes: config.max_stream_bytes,
                },
            }),
            api_key_place: ApiKeyPlace::Header(DEFAULT_API_KEY_HEADER),
        })
    }

    /// Names the header [`Authorize::api_key`](super::Authorize::api_key)
    /// fills, for a resource whose configuration says where its provider reads
    /// the key. `X-API-Key` otherwise.
    ///
    /// # Errors
    ///
    /// A permanent [`Error`] when `name` is no header name.
    pub fn with_api_key_header(mut self, name: &str) -> Result<Self, Error> {
        self.api_key_place = ApiKeyPlace::Header(
            HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| refused("the api key header is not a valid header name"))?,
        );
        Ok(self)
    }

    /// Has [`Authorize::api_key`](super::Authorize::api_key) send the key as
    /// `Authorization: Bearer <key>`, for a resource whose configuration says
    /// that its provider reads it there.
    #[must_use]
    pub fn with_api_key_as_bearer(mut self) -> Self {
        self.api_key_place = ApiKeyPlace::Bearer;
        self
    }

    pub(super) fn api_key_place(&self) -> &ApiKeyPlace {
        &self.api_key_place
    }

    pub(super) fn client(&self) -> &reqwest::Client {
        &self.inner.client
    }

    pub(super) fn base(&self) -> &Url {
        &self.inner.base
    }

    pub(super) fn limits(&self) -> Limits {
        self.inner.limits
    }
}

impl AsRef<HttpTransport> for HttpTransport {
    fn as_ref(&self) -> &HttpTransport {
        self
    }
}

impl fmt::Debug for HttpTransport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpTransport")
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn permanent_text(config: &HttpConfig) -> String {
        let error = config.validate().expect_err("rejected");
        assert!(
            matches!(error.kind(), nebula_resource::ErrorKind::Permanent),
            "{error:?}"
        );
        error.to_string()
    }

    #[rstest]
    #[case::not_a_url("not a url")]
    #[case::http_remote("http://api.example.com/v1")]
    #[case::userinfo("https://user:hunter2@api.example.com")]
    #[case::query("https://api.example.com/v1?key=hunter2")]
    #[case::fragment("https://api.example.com/v1#hunter2")]
    #[case::other_scheme("ftp://api.example.com")]
    fn a_bad_base_url_is_permanent_and_never_echoed(#[case] base: &str) {
        let text = permanent_text(&HttpConfig::new(base));
        assert!(!text.contains("example.com"), "{text}");
        assert!(!text.contains("hunter2"), "{text}");
    }

    #[rstest]
    #[case::localhost("http://localhost:8080")]
    #[case::ipv4("http://127.0.0.1:8080/mount")]
    #[case::ipv6("http://[::1]:8080")]
    #[case::https("https://api.example.com/v3")]
    fn https_or_loopback_http_validates(#[case] base: &str) {
        HttpConfig::new(base).validate().expect("valid");
        HttpTransport::new(&HttpConfig::new(base)).expect("transport builds");
    }

    #[rstest]
    #[case::port_and_mount("https://API.example.com:8443/v3", Some("api.example.com"))]
    #[case::trailing_dot("https://api.example.com./", Some("api.example.com."))]
    #[case::ipv6("http://[::1]:8080", Some("[::1]"))]
    #[case::other_alphabet("https://b\u{fc}cher.example", Some("xn--bcher-kva.example"))]
    #[case::userinfo("https://api.example.com@evil.example", None)]
    #[case::unusable("not a url", None)]
    fn a_credential_goes_to_the_host_of_the_base_url(
        #[case] base: &str,
        #[case] host: Option<&str>,
    ) {
        assert_eq!(
            HttpConfig::new(base).credential_hosts("token"),
            host.map(|host| vec![host.to_owned()])
        );
    }

    #[rstest]
    #[case::private("https://10.0.0.5/v1")]
    #[case::loopback("http://127.0.0.1:8080")]
    #[case::decimal_loopback("http://2130706433:8080")]
    #[case::unique_local("https://[fd00::1]")]
    fn public_only_refuses_a_literal_address_of_the_deployment(#[case] base: &str) {
        let config = HttpConfig::new(base);
        HttpTransport::with_address_policy(&config, AddressPolicy::Any).expect("any address");
        let error = HttpTransport::with_address_policy(&config, AddressPolicy::PublicOnly)
            .expect_err("refused");
        std::assert_matches!(error.kind(), nebula_resource::ErrorKind::Permanent);
        let shown = error.to_string();
        assert!(
            !shown.contains("10.0.0.5") && !shown.contains("127.0.0.1"),
            "{shown}"
        );
    }

    #[test]
    fn an_invalid_api_key_header_is_permanent() {
        let transport = HttpTransport::new(&HttpConfig::new("https://api.example.com"));
        let error = transport
            .expect("transport")
            .with_api_key_header("bad name")
            .expect_err("refused");
        std::assert_matches!(error.kind(), nebula_resource::ErrorKind::Permanent);
    }

    #[test]
    fn zero_bounds_are_permanent() {
        let base = || HttpConfig::new("https://api.example.com");
        for config in [
            base().with_connect_timeout(Duration::ZERO),
            base().with_request_timeout(Duration::ZERO),
            base().with_read_idle_timeout(Duration::ZERO),
            base().with_max_response_bytes(0),
            base().with_max_stream_bytes(0),
        ] {
            permanent_text(&config);
        }
    }

    #[test]
    fn bad_pem_and_user_agent_are_permanent() {
        let base = || HttpConfig::new("https://api.example.com");
        permanent_text(&base().with_extra_root_certificate_pem("not a certificate"));
        permanent_text(&base().with_user_agent("line\nbreak"));
    }

    #[test]
    fn defaults_fill_absent_fields_and_the_fingerprint_tracks_fields() {
        let parsed: HttpConfig =
            serde_json::from_value(serde_json::json!({ "base_url": "https://api.example.com" }))
                .expect("defaults");
        assert_eq!(parsed, HttpConfig::new("https://api.example.com"));
        assert_eq!(
            parsed.fingerprint(),
            HttpConfig::new("https://api.example.com").fingerprint()
        );
        let before = parsed.fingerprint();
        assert_ne!(
            before,
            parsed
                .with_request_timeout(Duration::from_secs(1))
                .fingerprint()
        );
        assert!(
            serde_json::from_value::<HttpConfig>(serde_json::json!({
                "base_url": "https://api.example.com",
                "proxy": "http://proxy"
            }))
            .is_err(),
            "unknown fields are rejected"
        );
    }

    /// The fingerprint is durable — the effect journal binds recorded
    /// effects to it — so its exact value is pinned. Computed independently
    /// as the first eight bytes of
    /// `printf 'nebula-resource/config-fingerprint/v1\0{...}' | sha256sum`
    /// over the canonical JSON of the defaults below.
    #[test]
    fn the_fingerprint_matches_its_golden_vector() {
        // {"base_url":"https://api.example.com","connect_timeout_ms":5000,
        //  "extra_root_certificates_pem":[],"max_response_bytes":1048576,
        //  "max_stream_bytes":67108864,"read_idle_timeout_ms":30000,
        //  "request_timeout_ms":30000,"user_agent":null}
        assert_eq!(
            HttpConfig::new("https://api.example.com").fingerprint(),
            0xde40_1b4a_6cad_0a61
        );
    }

    #[test]
    fn debug_shows_no_url() {
        let config = HttpConfig::new("https://api.example.com/secret-mount");
        let transport = HttpTransport::new(&config).expect("transport");
        for text in [format!("{config:?}"), format!("{transport:?}")] {
            assert!(!text.contains("example.com"), "{text}");
            assert!(!text.contains("secret-mount"), "{text}");
        }
    }
}
