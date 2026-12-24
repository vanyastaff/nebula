//! `ai.model`: one language model, and how to reach it.

use std::{fmt, time::Duration};

use nebula_credential::{ApiKeyCredential, BearerTokenCredential};
use nebula_resource::{
    Component, ConfigFingerprint, CredentialRefresh, CredentialSlot, Error, Metadata, PinSlots,
    Provider, Resident, ResidentProvider, Resource, ResourceConfig, ResourceContext,
    call::OperationError, kind,
};
use nebula_schema::{EnumSelect, Schema};
use nebula_sdk::integration::resource::http::{
    AddressPolicy, Authorize, HttpApi, HttpConfig, HttpTransport,
};
use serde::Deserialize;

const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 16_000;
const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 120_000;
/// Largest answer of the service. A recorded answer may have 1 MiB, and what is
/// recorded is smaller than what the service sent.
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;
/// Longest name of a model, in bytes.
const MAX_MODEL_NAME_BYTES: usize = 256;

/// The interface a model is asked through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, EnumSelect)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ModelApi {
    /// `POST /v1/messages` of Anthropic.
    #[property(display(label = "Anthropic Messages"))]
    AnthropicMessages,
    /// `POST /chat/completions` of OpenAI, which many other services and local
    /// servers offer too.
    #[property(display(label = "OpenAI Chat Completions, or a compatible service"))]
    OpenaiChat,
}

impl ModelApi {
    const fn base_url(self) -> &'static str {
        match self {
            Self::AnthropicMessages => "https://api.anthropic.com",
            Self::OpenaiChat => "https://api.openai.com/v1",
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::AnthropicMessages => "anthropic_messages",
            Self::OpenaiChat => "openai_chat",
        }
    }
}

/// Configuration of a [`Model`].
///
/// `Debug` shows no URL.
#[derive(Clone, Deserialize, Schema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ModelConfig {
    /// The interface of the service.
    #[property(display(label = "Interface"))]
    pub api: ModelApi,
    /// The name of the model, as the service spells it.
    #[property(display(
        label = "Model",
        description = "The name of the model, as the service spells it."
    ))]
    pub model: String,
    /// Address of the service, without the path of the interface; the
    /// provider's own when absent.
    #[property(display(
        label = "Base URL",
        placeholder = "https://api.openai.com/v1",
        description = "Only for another service with the same interface. Without it: https://api.anthropic.com or https://api.openai.com/v1."
    ))]
    pub base_url: Option<String>,
    /// Most tokens of one answer, those the model thinks in included; 16 000
    /// when absent.
    #[property(
        display(
            label = "Max output tokens",
            description = "For one answer, with what the model thinks before it."
        ),
        input(default = 16000)
    )]
    pub max_output_tokens: Option<u32>,
    /// Time allowed for one answer, in milliseconds; 2 minutes when absent.
    #[property(display(label = "Request timeout (ms)"), input(default = 120000))]
    pub request_timeout_ms: Option<u64>,
    /// Whether the service is given the fields as a JSON schema that it keeps
    /// the answer to; yes when absent. Without it the schema is part of the
    /// prompt. The answer is checked in both cases.
    #[property(
        display(
            label = "Structured output",
            description = "Turn it off for a model or a service that takes no JSON schema. The answer is checked in both cases."
        ),
        input(default = true)
    )]
    pub structured_output: Option<bool>,
}

/// A refusal of the configuration, told to whoever saves it.
fn refused(detail: &'static str) -> Error {
    Error::permanent(detail).with_detail(detail)
}

impl ModelConfig {
    /// The model `model` behind `api`, everything else at its default.
    #[must_use]
    pub fn new(api: ModelApi, model: impl Into<String>) -> Self {
        Self {
            api,
            model: model.into(),
            base_url: None,
            max_output_tokens: None,
            request_timeout_ms: None,
            structured_output: None,
        }
    }

    fn transport(&self) -> HttpConfig {
        let timeout = self
            .request_timeout_ms
            .unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS);
        let base_url = self.base_url.as_deref();
        HttpConfig::new(base_url.unwrap_or_else(|| self.api.base_url()))
            .with_request_timeout(Duration::from_millis(timeout))
            .with_max_response_bytes(MAX_RESPONSE_BYTES)
            .with_user_agent("nebula")
    }

    fn settings(&self) -> Settings {
        Settings {
            api: self.api,
            model: self.model.clone(),
            max_output_tokens: self.max_output_tokens.unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS),
            structured_output: self.structured_output.unwrap_or(true),
        }
    }
}

impl fmt::Debug for ModelConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ModelConfig")
            .field("transport", &self.transport())
            .field("settings", &self.settings())
            .finish()
    }
}

impl ResourceConfig for ModelConfig {
    fn validate(&self) -> Result<(), Error> {
        self.transport().validate()?;
        if self.model.trim().is_empty() || self.model.len() > MAX_MODEL_NAME_BYTES {
            return Err(refused("model needs a name of at most 256 bytes"));
        }
        if self.max_output_tokens == Some(0) {
            return Err(refused("max_output_tokens must be at least 1"));
        }
        Ok(())
    }

    /// Of the values in effect: a default written out changes nothing.
    fn fingerprint(&self) -> u64 {
        let settings = self.settings();
        ConfigFingerprint::new()
            .field("transport", &self.transport().fingerprint())
            .field("api", settings.api.as_str())
            .field("model", &settings.model)
            .field("max_output_tokens", &settings.max_output_tokens)
            .field("structured_output", &settings.structured_output)
            .finish()
    }

    fn credential_hosts(&self, slot: &str) -> Option<Vec<String>> {
        self.transport().credential_hosts(slot)
    }
}

/// What a request says about the model, from the configuration.
#[derive(Debug, Clone)]
pub(crate) struct Settings {
    pub(crate) api: ModelApi,
    pub(crate) model: String,
    pub(crate) max_output_tokens: u32,
    pub(crate) structured_output: bool,
}

/// The connection to the service of a [`Model`]. Opaque: `ai.ask` uses it.
#[derive(Debug, Clone)]
pub struct Connection {
    transport: HttpTransport,
    pub(crate) settings: Settings,
}

impl AsRef<HttpTransport> for Connection {
    fn as_ref(&self) -> &HttpTransport {
        &self.transport
    }
}

/// `ai.model`: a language model with its connection pool.
///
/// It takes at most one credential, and none for a server that asks for none.
///
/// | Slot | Interface | What is sent |
/// |---|---|---|
/// | `api_key` | Anthropic Messages | the key in `X-API-Key` |
/// | `api_key` | OpenAI Chat Completions | `Authorization: Bearer <key>` |
/// | `bearer_token` | both | `Authorization: Bearer <token>` |
#[derive(Resource)]
pub struct Model {
    #[credential(key = "api_key", purpose = "API key", optional)]
    api_key: CredentialSlot<ApiKeyCredential>,
    #[credential(key = "bearer_token", purpose = "Bearer token", optional)]
    bearer_token: CredentialSlot<BearerTokenCredential>,
    addresses: AddressPolicy,
}

impl fmt::Debug for Model {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Model")
            .field("addresses", &self.addresses)
            .finish_non_exhaustive()
    }
}

impl Model {
    /// The resource, connecting only where `addresses` allows.
    #[must_use]
    pub fn connecting_to(addresses: AddressPolicy) -> Self {
        Self {
            api_key: CredentialSlot::<ApiKeyCredential>::empty(),
            bearer_token: CredentialSlot::<BearerTokenCredential>::empty(),
            addresses,
        }
    }
}

impl Component for Model {
    type Kind = kind::Resource;
    type Config = ModelConfig;

    const KEY: &'static str = "ai.model";

    fn metadata() -> Metadata {
        Metadata::new(
            nebula_resource::metadata_name!("Language model"),
            "A language model: the service that runs it, its limits and credential",
        )
    }
}

#[async_trait::async_trait]
impl Provider for Model {
    type Instance = Connection;
    type Topology = Resident<Self>;

    async fn create(
        &self,
        config: &ModelConfig,
        _context: &ResourceContext,
    ) -> Result<Connection, Error> {
        let transport = HttpTransport::with_address_policy(&config.transport(), self.addresses)?;
        let transport = match config.api {
            ModelApi::AnthropicMessages => transport.with_api_key_header("x-api-key")?,
            ModelApi::OpenaiChat => transport.with_api_key_as_bearer(),
        };
        Ok(Connection {
            transport,
            settings: config.settings(),
        })
    }

    async fn on_credential_refresh(
        &self,
        _slot: &str,
        _instance: &Connection,
    ) -> Result<CredentialRefresh, Error> {
        Ok(CredentialRefresh::Applied)
    }
}

impl ResidentProvider for Model {}

impl HttpApi for Model {
    fn authorize(
        slots: &<Self as PinSlots>::Pinned,
        auth: &mut Authorize<'_>,
    ) -> Result<(), OperationError> {
        if let Some(key) = slots.api_key() {
            auth.api_key(Some(key))
        } else if let Some(token) = slots.bearer_token() {
            auth.bearer(Some(token))
        } else {
            auth.none()
        }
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
        let form = ModelConfig::schema().expect("schema").form().expect("form");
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
        assert_eq!(shown.len(), 3, "{form}");
        shown.insert("api".to_owned(), json!("openai_chat"));
        shown.insert("model".to_owned(), json!("m"));

        let shown: ModelConfig = serde_json::from_value(shown.into()).expect("config");
        let absent = ModelConfig::new(ModelApi::OpenaiChat, "m");
        shown.validate().expect("valid");
        assert_eq!(shown.fingerprint(), absent.fingerprint());
        assert!(!format!("{absent:?}").contains("openai.com"));
    }

    #[rstest]
    #[case::minimal(json!({"api": "anthropic_messages", "model": "m"}), true)]
    #[case::own_server(json!({"api": "openai_chat", "model": "m", "base_url": "http://127.0.0.1:11434/v1"}), true)]
    #[case::plain_http(json!({"api": "openai_chat", "model": "m", "base_url": "http://a.example"}), false)]
    #[case::no_name(json!({"api": "openai_chat", "model": " "}), false)]
    #[case::no_tokens(json!({"api": "openai_chat", "model": "m", "max_output_tokens": 0}), false)]
    #[case::no_time(json!({"api": "openai_chat", "model": "m", "request_timeout_ms": 0}), false)]
    fn a_config_is_checked_when_it_is_saved(#[case] config: Value, #[case] valid: bool) {
        let config: ModelConfig = serde_json::from_value(config).expect("config");
        assert_eq!(config.validate().is_ok(), valid);
    }

    /// Whatever changes a request makes another row.
    #[test]
    fn every_setting_counts_in_the_fingerprint() {
        let base = ModelConfig::new(ModelApi::OpenaiChat, "m");
        let change = |edit: fn(&mut ModelConfig)| {
            let mut config = base.clone();
            edit(&mut config);
            config.fingerprint()
        };
        let mut prints = vec![
            base.fingerprint(),
            change(|config| config.api = ModelApi::AnthropicMessages),
            change(|config| config.model = "n".to_owned()),
            change(|config| config.base_url = Some("https://a.example".to_owned())),
            change(|config| config.max_output_tokens = Some(1)),
            change(|config| config.request_timeout_ms = Some(1)),
            change(|config| config.structured_output = Some(false)),
        ];
        prints.sort_unstable();
        prints.dedup();
        assert_eq!(prints.len(), 7);
    }
}
