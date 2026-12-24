//! Credential contract surface — the Credential trait and its associated types.
//!
//! Action / resource / plugin authors bind to these types; they never touch
//! persistence, orchestration, or transport concerns.
//!
//! # Canonical import paths
//!
//! This submodule is `pub` for escape hatches. Prefer flat root re-exports:
//! `use nebula_credential::Credential;` (not `nebula_credential::contract::Credential`).

mod account;
pub(crate) mod any;
mod capabilities;
mod credential;
mod hosts;
mod interactive;
mod pending;
mod refresh_attempt;
mod refreshable;
/// Credential types by key: `CredentialRegistry` and its errors.
pub mod registry;
/// Resolve result types: interaction, refresh, test.
pub mod resolve;
mod revocable;
mod state;
mod testable;

pub use account::AccountName;
pub use any::AnyCredential;
pub use capabilities::Capabilities;
pub use credential::Credential;
pub use hosts::{AllowedHosts, AllowedHostsError};
pub use interactive::Interactive;
pub use pending::{NoPendingState, PendingState, PendingToken};
pub use refresh_attempt::{
    CompletedDispatch, CompletedResponseProof, RefreshAttempt, RefreshDispatchError, RefreshReport,
};
pub(crate) use refresh_attempt::{RefreshReauthPhase, RefreshReportKind};
pub use refreshable::{RefreshExecutionMode, Refreshable};
pub use registry::{CredentialRegistry, RegisterError};
pub use resolve::{
    DisplayData, InteractionRequest, ReauthReason, RefreshPolicy, ResolveResult,
    StaticResolveResult, TestFailureCode, TestResult, UserInput,
};
pub use revocable::Revocable;
pub use state::{CredentialState, StateWireFingerprint};
pub use testable::Testable;

// Written by `#[credential]`; not an authoring surface.
#[doc(hidden)]
pub use crate::service::ops::{CredentialOperations, DeclaresCredentialOperations};
