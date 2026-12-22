//! An action whose form loads the options of a field.

use std::sync::{Arc, OnceLock};

use nebula_action::{Action, ActionMetadata, ActionResult, InstanceFactory, StatelessAction};
use nebula_api::AppState;
use nebula_engine::ActionRegistry;
use nebula_schema::{
    AuthoredValue, LoaderContext, LoaderResult, OptionSource, Schema, SelectOption, ValidationError,
};

/// What the source says when it fails. No response may repeat it.
pub(crate) const PROVIDER_WORDS: &str = "invalid token xoxb-live-1";

/// Lists the channels of `workspace`; for the workspace `down` it fails.
struct Channels;

impl OptionSource for Channels {
    const KEY: &'static str = "chat.channels";
    const SEARCHABLE: bool = true;

    async fn load(context: LoaderContext) -> Result<LoaderResult<SelectOption>, ValidationError> {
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

#[derive(serde::Deserialize, Schema)]
struct Message {
    workspace: String,
    #[property(options(source = Channels, depends_on(workspace)))]
    channel: String,
}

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
        DEPENDENCIES.get_or_init(nebula_core::Dependencies::new)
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
