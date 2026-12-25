//! Proc-macro crate for the `Action` derive macro.
//!
//! `#[derive(Action)]` generates the `DeclaresDependencies`, `Action` and
//! `FromWorkflowNode` implementations of an action struct.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

extern crate proc_macro;

use proc_macro::TokenStream;

mod action;
mod action_attrs;
mod field_slots;

/// Derive macro for the `Action` trait.
///
/// # Attributes
///
/// ## Container attributes (`#[action(...)]` on the struct)
///
/// - `key = "..."` - Unique identifier for this action (required)
/// - `name = "..."` - Human-readable name (required)
/// - `description = "..."` - Short description (required)
/// - `version = "..."` - Interface version, e.g., "1.0" (default: "0.1.0")
/// - `upgrades = path::to::function` - A function without arguments that returns the
///   `ActionUpgrade`s from older versions, for example as an array
/// - `input = Type` - Action input type (required)
/// - `output = Type` - Action output type (required)
/// - `read_only` - Explicit author attestation that the action performs no external business
///   effects (`ActionEffectContract::ReadOnly`). Without it the effect contract is the
///   default `Journaled(JournalProtocol::V1)`: effects routed through resource handles are
///   journaled by the engine (a stateless action on a turn with execution stores; other
///   journaled actions get read-only handles, whose writes are refused before any
///   provider call).
///
/// # Example
///
/// For a compiling end-to-end example, see the runnable doctest on
/// `nebula_action::Action` in the parent crate.
///
/// ```text
/// #[derive(Action)]
/// #[action(
///     key = "directory.lookup",
///     name = "Directory lookup",
///     description = "Reads one directory entry",
///     version = "2.1",
///     input = LookupRequest,
///     output = LookupResult,
///     read_only
/// )]
/// pub struct DirectoryLookupAction;
/// ```
#[proc_macro_derive(Action, attributes(action, nebula, resource, credential))]
pub fn derive_action(input: TokenStream) -> TokenStream {
    nebula_macro_support::paths::resolve_generated_crate_paths(action::derive(input).into()).into()
}
