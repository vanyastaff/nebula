//! Action authoring contracts.
//!
//! Action authors declare the key once as [`Action::KEY`] and return a keyless
//! [`ActionMetadata`] from [`Action::metadata`]. Runtime factories stamp the
//! key, bind the associated [`Action::Input`] and
//! [`Action::Output`] schemas and admit the terminal metadata; that admitted
//! state is intentionally outside the supported SDK surface.
//!
//! # Example
//!
//! ```rust
//! use nebula_sdk::action::{ActionMetadata, metadata_name};
//!
//! let metadata = ActionMetadata::new(metadata_name!("Greet"), "Produces a greeting");
//! let _: ActionMetadata = metadata;
//! ```
//!
//! # Waiting for a person
//!
//! An action that returns [`ActionResult::Wait`] with a [`Question`] waits for
//! the answer without holding a place on a server. It is not called again: the
//! node goes on along the port of the choice, or along [`NO_ANSWER_PORT`] when
//! the time is over. [`ActionMetadata::as_gate`] keeps what stands behind it
//! from running unless the answer leads there. [`Question::with_form`] lets the
//! person fill in the fields of a [`FormDesign`].
//!
//! ```rust
//! use std::time::Duration;
//! use nebula_sdk::action::{ActionResult, Question, QuestionChoice, WaitCondition, port_key};
//!
//! let question = Question::new(
//!     "Publish the page?",
//!     vec![
//!         QuestionChoice::new(port_key!("publish"), "Publish"),
//!         QuestionChoice::new(port_key!("discard"), "Discard"),
//!     ],
//! );
//! let result: ActionResult<()> = ActionResult::Wait {
//!     condition: WaitCondition::Question(Box::new(question)),
//!     timeout: Some(Duration::from_hours(24)),
//!     partial_output: None,
//! };
//! ```

pub use nebula_action::{
    Action, ActionEffectContract, ActionMetadata, ActionOutput, ActionResult, ActionUpgrade,
    Assignee, AssigneeError, InputPort, IsolationLevel, JournalProtocol, NO_ANSWER_PORT,
    OutputPort, Question, QuestionChoice, QuestionError, WaitCondition, key_of,
};
pub use nebula_core::{ActionKey, Dependencies, PortKey, UserId, action_key, port_key};
pub use nebula_metadata::{
    DeprecationNotice, Icon, MetadataError, MetadataName, MetadataVersion, metadata_name,
};
pub use nebula_schema::{DesignedField, DesignedKind, DesignedOption, FormDesign};
