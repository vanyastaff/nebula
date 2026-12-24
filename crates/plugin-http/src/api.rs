//! `http.api`: one HTTP API, and how to sign in to it.

use std::{fmt, time::Duration};

use nebula_credential::{
    ApiKeyCredential, BasicAuthCredential, BearerTokenCredential, OAuth2Credential,
};
use nebula_plugin_services::{
    GitHubOAuth2Credential, GoogleOAuth2Credential, MicrosoftOAuth2Credential,
    SlackOAuth2Credential,
};
use nebula_resource::{
    Component, ConfigFingerprint, CredentialRefresh, CredentialSlot, Error, Metadata, PinSlots,
    Provider, Resident, ResidentProvider, Resource, ResourceConfig, ResourceContext,
    call::OperationError, kind,
};
use nebula_sdk::integration::resource::http::{
    AddressPolicy, Authorize, HttpApi, HttpConfig, HttpTransport,
};
use serde::Deserialize;

use crate::input::framing_header;

const DEFAULT_API_KEY_HEADER: &str = "X-API-Key";
const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_MAX_RESPONSE_BYTES: u64 = 1024 * 1024;
const DEFAULT_USER_AGENT: &str = "nebula";

/// Configuration of an [`Api`]: where it lives and the bounds of a request.
///
/// Only the base URL is required. `Debug` shows no URL.
#[derive(Clone, Deserialize, nebula_schema::Schema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ApiConfig {
    /// Origin and optional prefix every request path is appended to: `https`,
    /// or `http` for a loopback host.
    #[property(display(
        label = "Base URL",
        placeholder = "https://api.example.com/v1",
        description = "Address of the API. Requests are sent below it and nowhere else."
    ))]
    pub base_url: String,
    /// Header an API key is sent in; `X-API-Key` when absent.
    #[property(
        display(
            label = "API key header",
            description = "Used when an API key is bound."
        ),
        input(default = "X-API-Key")
    )]
    pub api_key_header: Option<String>,
    /// Time allowed for one request, its answer included, in milliseconds;
    /// 30 seconds when absent.
    #[property(display(label = "Request timeout (ms)"), input(default = 30000))]
    pub request_timeout_ms: Option<u64>,
    /// Time allowed to establish a connection, TLS included, in milliseconds;
    /// 5 seconds when absent.
    #[property(display(label = "Connect timeout (ms)"), input(default = 5000))]
    pub connect_timeout_ms: Option<u64>,
    /// Largest response body, in bytes; 1 MiB when absent.
    #[property(display(label = "Max response bytes"), input(default = 1048576))]
    pub max_response_bytes: Option<u64>,
    /// `User-Agent` of every request; `nebula` when absent.
    #[property(display(label = "User agent"), input(default = "nebula"))]
    pub user_agent: Option<String>,
    /// PEM certificates trusted in addition to the platform's roots.
    #[property(display(
        label = "Extra root certificates (PEM)",
        widget = textarea,
        description = "For an API behind a private certificate authority."
    ))]
    pub extra_root_certificates_pem: Option<Vec<String>>,
}

impl ApiConfig {
    /// A configuration for `base_url`, everything else at its default.
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key_header: None,
            request_timeout_ms: None,
            connect_timeout_ms: None,
            max_response_bytes: None,
            user_agent: None,
            extra_root_certificates_pem: None,
        }
    }

    fn api_key_header(&self) -> &str {
        self.api_key_header
            .as_deref()
            .unwrap_or(DEFAULT_API_KEY_HEADER)
    }

    fn transport(&self) -> HttpConfig {
        let request_timeout = self
            .request_timeout_ms
            .unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS);
        let connect_timeout = self
            .connect_timeout_ms
            .unwrap_or(DEFAULT_CONNECT_TIMEOUT_MS);
        let config = HttpConfig::new(&self.base_url)
            .with_request_timeout(Duration::from_millis(request_timeout))
            .with_connect_timeout(Duration::from_millis(connect_timeout))
            .with_max_response_bytes(
                self.max_response_bytes
                    .unwrap_or(DEFAULT_MAX_RESPONSE_BYTES),
            )
            .with_user_agent(self.user_agent.as_deref().unwrap_or(DEFAULT_USER_AGENT));
        self.extra_root_certificates_pem
            .iter()
            .flatten()
            .fold(config, HttpConfig::with_extra_root_certificate_pem)
    }
}

impl fmt::Debug for ApiConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ApiConfig")
            .field("transport", &self.transport())
            .field("api_key_header", &self.api_key_header())
            .finish()
    }
}

/// A refusal of the configuration, told to whoever saves it.
fn refused(detail: &'static str) -> Error {
    Error::permanent(detail).with_detail(detail)
}

impl ResourceConfig for ApiConfig {
    fn validate(&self) -> Result<(), Error> {
        self.transport().validate()?;
        let name = http::HeaderName::from_bytes(self.api_key_header().as_bytes())
            .map_err(|_| refused("api_key_header is not a valid header name"))?;
        if framing_header(&name) {
            return Err(refused(
                "api_key_header names a header the connection sets itself",
            ));
        }
        Ok(())
    }

    /// Of the values in effect: a default written out changes nothing.
    fn fingerprint(&self) -> u64 {
        ConfigFingerprint::new()
            .field("transport", &self.transport().fingerprint())
            .field("api_key_header", self.api_key_header())
            .finish()
    }

    fn credential_hosts(&self, slot: &str) -> Option<Vec<String>> {
        self.transport().credential_hosts(slot)
    }
}

/// `http.api`: an HTTP API with its connection pool.
///
/// It takes at most one credential, and none for a public API. The credential
/// is added to each request, so a refreshed one applies to the next request
/// without a new connection. A row whose credential was revoked sends nothing.
///
/// | Slot | What is sent |
/// |---|---|
/// | `bearer_token` | `Authorization: Bearer <token>` |
/// | `api_key` | the key in the header `api_key_header` names |
/// | `basic_auth` | `Authorization: Basic <…>` |
/// | `oauth2`, `github`, `google`, `microsoft`, `slack` | `Authorization: Bearer <access token>` |
#[derive(Resource)]
#[expect(
    clippy::struct_field_names,
    reason = "a slot is named after the credential type it takes"
)]
pub struct Api {
    #[credential(key = "bearer_token", purpose = "Bearer token", optional)]
    bearer_token: CredentialSlot<BearerTokenCredential>,
    #[credential(key = "api_key", purpose = "API key", optional)]
    api_key: CredentialSlot<ApiKeyCredential>,
    #[credential(key = "basic_auth", purpose = "User name and password", optional)]
    basic_auth: CredentialSlot<BasicAuthCredential>,
    #[credential(key = "oauth2", purpose = "OAuth2 account", optional)]
    oauth2: CredentialSlot<OAuth2Credential>,
    #[credential(key = "github", purpose = "GitHub account", optional)]
    github: CredentialSlot<GitHubOAuth2Credential>,
    #[credential(key = "google", purpose = "Google account", optional)]
    google: CredentialSlot<GoogleOAuth2Credential>,
    #[credential(key = "microsoft", purpose = "Microsoft account", optional)]
    microsoft: CredentialSlot<MicrosoftOAuth2Credential>,
    #[credential(key = "slack", purpose = "Slack bot", optional)]
    slack: CredentialSlot<SlackOAuth2Credential>,
    addresses: AddressPolicy,
}

impl fmt::Debug for Api {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Api")
            .field("addresses", &self.addresses)
            .finish_non_exhaustive()
    }
}

impl Api {
    /// The resource, connecting only where `addresses` allows.
    #[must_use]
    pub fn connecting_to(addresses: AddressPolicy) -> Self {
        Self {
            bearer_token: CredentialSlot::<BearerTokenCredential>::empty(),
            api_key: CredentialSlot::<ApiKeyCredential>::empty(),
            basic_auth: CredentialSlot::<BasicAuthCredential>::empty(),
            oauth2: CredentialSlot::<OAuth2Credential>::empty(),
            github: CredentialSlot::<GitHubOAuth2Credential>::empty(),
            google: CredentialSlot::<GoogleOAuth2Credential>::empty(),
            microsoft: CredentialSlot::<MicrosoftOAuth2Credential>::empty(),
            slack: CredentialSlot::<SlackOAuth2Credential>::empty(),
            addresses,
        }
    }
}

impl Component for Api {
    type Kind = kind::Resource;
    type Config = ApiConfig;

    const KEY: &'static str = "http.api";

    fn metadata() -> Metadata {
        Metadata::new(
            nebula_resource::metadata_name!("HTTP API"),
            "Any HTTP API: its address, limits and credential, shared by the workflows that call it",
        )
    }
}

#[async_trait::async_trait]
impl Provider for Api {
    type Instance = HttpTransport;
    type Topology = Resident<Self>;

    async fn create(
        &self,
        config: &ApiConfig,
        _context: &ResourceContext,
    ) -> Result<HttpTransport, Error> {
        HttpTransport::with_address_policy(&config.transport(), self.addresses)?
            .with_api_key_header(config.api_key_header())
    }

    async fn on_credential_refresh(
        &self,
        _slot: &str,
        _instance: &HttpTransport,
    ) -> Result<CredentialRefresh, Error> {
        Ok(CredentialRefresh::Applied)
    }
}

impl ResidentProvider for Api {}

impl HttpApi for Api {
    fn authorize(
        slots: &<Self as PinSlots>::Pinned,
        auth: &mut Authorize<'_>,
    ) -> Result<(), OperationError> {
        if let Some(token) = slots.bearer_token() {
            auth.bearer(Some(token))
        } else if let Some(key) = slots.api_key() {
            auth.api_key(Some(key))
        } else if let Some(login) = slots.basic_auth() {
            auth.basic(Some(login))
        } else if let Some(token) = slots
            .oauth2()
            .or_else(|| slots.github())
            .or_else(|| slots.google())
            .or_else(|| slots.microsoft())
            .or_else(|| slots.slack())
        {
            auth.bearer(Some(token))
        } else {
            auth.none()
        }
    }
}

#[cfg(test)]
mod tests {
    use nebula_schema::HasSchema as _;
    use serde_json::{Map, Value, json};

    use super::*;

    /// A form submits the defaults it shows, and an absent value means the same.
    #[test]
    fn the_defaults_of_the_form_are_the_ones_in_effect() {
        let form = ApiConfig::schema().expect("schema").form().expect("form");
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
        assert_eq!(shown.len(), 5, "{form}");
        shown.insert("base_url".to_owned(), json!("https://api.example.com"));

        let shown: ApiConfig = serde_json::from_value(shown.into()).expect("config");
        let absent = ApiConfig::new("https://api.example.com");
        shown.validate().expect("valid");
        assert_eq!(shown.fingerprint(), absent.fingerprint());
        assert!(!format!("{absent:?}").contains("example.com"));
    }
}
