//! An action whose form loads the options of two fields, one of them with a
//! credential, and the fields of another.

use std::sync::{Arc, OnceLock};

use nebula_action::{Action, ActionMetadata, ActionResult, InstanceFactory, StatelessAction};
use nebula_api::AppState;
use nebula_credential::{ApiKeyCredential, WithCredential};
use nebula_engine::ActionRegistry;
use nebula_schema::{
    AuthoredValue, FieldSource, LoaderContext, LoaderResult, OptionSource, Property, Schema,
    SelectOption, SourceField, ValidationError,
};

/// What the source says when it fails. No response may repeat it.
pub(crate) const PROVIDER_WORDS: &str = "invalid token xoxb-live-1";

/// The workspace that the form holds; `down` is one whose provider fails.
fn workspace(context: &LoaderContext) -> Result<String, ValidationError> {
    let workspace = context
        .values
        .get("workspace")
        .and_then(AuthoredValue::as_str)
        .unwrap_or("none");
    if workspace == "down" {
        return Err(ValidationError::builder("chat.unauthorized")
            .message(PROVIDER_WORDS)
            .build());
    }
    Ok(workspace.to_owned())
}

/// Lists the channels of a workspace.
struct Channels;

impl OptionSource for Channels {
    type Access = ();
    const KEY: &'static str = "chat.channels";
    const SEARCHABLE: bool = true;

    async fn load(context: LoaderContext) -> Result<LoaderResult<SelectOption>, ValidationError> {
        let workspace = workspace(&context)?;
        let page = context.cursor.as_deref().unwrap_or("first");
        let filter = context.filter.as_deref().unwrap_or("all");
        let option = SelectOption::new("C1", format!("{workspace}/{filter}/{page}"))
            .with_description("Where the team talks");
        Ok(match context.cursor {
            None => LoaderResult::page(vec![option], "second").with_total(2),
            Some(_) => vec![option].into(),
        })
    }
}

/// The profile fields that a workspace has defined for its messages.
struct Extras;

impl FieldSource for Extras {
    type Access = ();
    const KEY: &'static str = "chat.extras";

    async fn load(context: LoaderContext) -> Result<Vec<SourceField>, ValidationError> {
        let workspace = workspace(&context)?;
        Ok(vec![
            SourceField::new(format!("{workspace}: priority"), Property::integer),
            SourceField::new("Topic", |key| Property::string(key).required()),
        ])
    }
}

/// Lists the people that the account knows.
struct People;

impl OptionSource for People {
    type Access = WithCredential<ApiKeyCredential>;
    const KEY: &'static str = "chat.people";

    async fn load(
        context: LoaderContext<Self::Access>,
    ) -> Result<LoaderResult<SelectOption>, ValidationError> {
        let key = context.access.token().expose_secret();
        let account = key.rsplit('-').next().unwrap_or("nobody");
        Ok(vec![SelectOption::new("U1", format!("known to {account}"))].into())
    }
}

#[derive(serde::Deserialize, Schema)]
struct Message {
    workspace: String,
    #[property(options(source = People))]
    mention: Option<String>,
    #[property(options(source = Channels, depends_on(workspace)))]
    channel: String,
    #[property(fields(source = Extras, depends_on(workspace)))]
    extras: Option<serde_json::Map<String, serde_json::Value>>,
}

/// Keeps messages. Only its key matters here.
struct Archive;

struct SendMessage;

impl Action for SendMessage {
    const KEY: &'static str = "chat.send";
    type Input = Message;
    type Output = serde_json::Value;

    fn metadata() -> ActionMetadata {
        ActionMetadata::new(nebula_action::metadata_name!("Send"), "Sends a message")
    }

    fn dependencies() -> &'static nebula_core::Dependencies {
        static DEPENDENCIES: OnceLock<nebula_core::Dependencies> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            let archive = |slot_key, required, purpose| nebula_core::SlotField {
                slot_key,
                default_id: slot_key,
                kind: nebula_core::SlotKind::Resource {
                    type_id: std::any::TypeId::of::<Archive>(),
                    type_name: std::any::type_name::<Archive>(),
                    key: nebula_core::resource_key!("chat.archive"),
                },
                required,
                lazy: false,
                purpose,
            };
            nebula_core::Dependencies::new()
                .slot_field(nebula_core::SlotField {
                    slot_key: "account",
                    default_id: "account",
                    kind: nebula_core::SlotKind::Credential {
                        type_id: std::any::TypeId::of::<ApiKeyCredential>(),
                        type_name: std::any::type_name::<ApiKeyCredential>(),
                        key: nebula_credential::key_of::<ApiKeyCredential>(),
                    },
                    required: true,
                    lazy: false,
                    purpose: Some("The account that posts"),
                })
                .slot_field(archive("archive", true, Some("Where the message is kept")))
                .slot_field(archive("copy", false, None))
        })
    }
}

impl StatelessAction for SendMessage {
    async fn execute(
        &self,
        _input: Self::Input,
        _context: &(impl nebula_action::ActionContext + ?Sized),
    ) -> Result<ActionResult<Self::Output>, nebula_action::ActionError> {
        Ok(ActionResult::success(serde_json::Value::Null))
    }
}

/// `state` serving the action `chat.send`.
pub(crate) fn with_form_action(state: AppState) -> AppState {
    let actions = ActionRegistry::new();
    actions.register_factory(Arc::new(
        InstanceFactory::new(SendMessage).expect("the action admits"),
    ));
    state.with_action_registry(Arc::new(actions))
}
