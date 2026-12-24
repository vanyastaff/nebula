#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

//! # nebula-workflow
//!
//! Workflow definition, DAG graph, and activation-time validator for the Nebula engine.
//!
//! **Role:** Workflow Definition + DAG + Validation. See `crates/workflow/README.md`.
//!
//! **Maturity:** `stable` — definition types, builder, DAG, and validator are in active use.
//! Activation must run shift-left validation before execution starts.
//!
//! ## Core Types
//!
//! - [`WorkflowDefinition`] — top-level workflow; carries nodes, connections, config, UI metadata.
//! - [`NodeDefinition`] and [`NodeParameters`] — individual steps, their data and its [sources](ValueSource).
//! - [`TriggerBinding`] — plugin-action reference that starts a workflow (parallel to [`NodeDefinition`]).
//! - [`Connection`] — directed edges wired port-to-port (spec 28 port-driven routing).
//! - [`DependencyGraph`] — `petgraph` wrapper; topological sort + per-level batching.
//! - [`WorkflowBuilder`] — fluent, validated construction API.
//! - [`validate_workflow`] — multi-error validator; required at activation.
//! - [`NodeState`] — execution progress tracking per node.
//!
//! ## Non-goals
//!
//! Not the execution state machine (`nebula-execution`), not the storage layer
//! (`nebula-storage` + `nebula-api`), not an expression evaluator (`nebula-expression`).

pub mod builder;
pub mod connection;
pub mod definition;
pub mod document;
pub mod error;
pub mod graph;
pub mod node;
pub mod parameters;
pub mod resolver;
pub mod state;
pub mod upgrade;
pub mod validate;
pub mod version;
pub mod version_line;

pub use builder::WorkflowBuilder;
pub use connection::{Connection, ErrorPortPayload};
pub use definition::{
    Annotation, CURRENT_SCHEMA_VERSION, CheckpointingConfig, ErrorStrategy, NodePosition,
    RetryConfig, TriggerBinding, UiMetadata, Viewport, WorkflowConfig, WorkflowDefinition,
};
pub use document::{DocumentError, check_document_parameters, settle, upgrade_document};
pub use error::{PortSchemaIncompatDetails, PortSchemaUndecidableDetails, WorkflowError};
pub use graph::DependencyGraph;
/// Re-export the shared serde helper so internal `crate::serde_duration_opt` still resolves.
pub(crate) use nebula_core::serde_helpers::duration_opt_ms as serde_duration_opt;
pub use node::{NodeDefinition, RateLimit, SlotBinding};
pub use parameters::{NodeParameters, ParametersError, ValueSource};
pub use resolver::{NodeIoSchemas, NodeSchemaResolver};
pub use state::NodeState;
pub use upgrade::{
    KeepReason, ParameterChange, ParameterStep, ParameterUpgrade, Replacement, StepFault,
    UpgradedParameters,
};
pub use validate::{
    SchemaCheckMode, ValidatedWorkflow, validate_workflow, validate_workflow_with_resolver,
    validate_workflow_with_resolver_mode,
};
pub use version::Version;
pub use version_line::VersionLine;
