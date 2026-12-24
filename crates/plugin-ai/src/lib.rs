//! # nebula-plugin-ai
//!
//! The first-party **`ai`** plugin: a language model as a resource, and the
//! action that has it fill in a form.
//!
//! - [`Model`] (`ai.model`) is the resource: which service answers, which model
//!   and within which bounds, with at most one credential.
//! - [`AskModel`] (`ai.ask`) is the action. The author of a workflow says what
//!   to find out and which fields the answer has. The model gets the limits of
//!   the fields, and its answer passes the check that the answer of a person to
//!   `core.ask` passes ([`FormDesign::read`](nebula_schema::FormDesign::read)).
//!   So the next node gets values of the right kind, or the node fails.
//!
//! A question to a model is a read whose answer is recorded: a run that goes on
//! after a crash takes the recorded answer and does not ask again.
//!
//! The credential types come from the `core` plugin, which this one depends on.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod answer;
mod ask;
mod form;
mod input;
mod model;
mod plugin;
mod question;
mod wire;

pub use ask::AskModel;
pub use input::{AskInput, Filled, Usage};
pub use model::{Model, ModelApi, ModelConfig};
pub use nebula_sdk::integration::resource::http::AddressPolicy;
pub use plugin::AiPlugin;
