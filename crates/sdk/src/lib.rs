//! # nebula-sdk — Integration Author SDK
//!
//! Single-crate façade for writing Nebula integrations. External one-dependency
//! contracts cover keyless-metadata action authoring, `WorkflowBuilder`, credential `TestResult`,
//! and representative Action, Credential, Plugin, Resource, Schema, and
//! Validator derives; other manual/prelude workflows require focused proofs.
//!
//! Internal workspace crates are not re-exported. Use curated persona modules
//! and the prelude so integrations remain insulated from crate-boundary
//! refactors. In particular, use
//! `nebula_sdk::integration::credential::{TestFailureCode, TestResult}` for
//! credential-test outcomes instead of `nebula_sdk::nebula_credential`.
//!
//! ## Quick start
//!
//! ```rust,no_run
//! use nebula_sdk::prelude::*;
//!
//! let metadata = ActionMetadata::new(metadata_name!("Greet"), "A simple greeting action");
//!
//! let workflow = WorkflowBuilder::new("example_workflow")
//!.add_node("greet", "core", "example_greet")
//!.build();
//!
//! let _: ActionMetadata = metadata;
//! assert!(workflow.is_ok());
//! # Ok::<(), nebula_sdk::Error>(())
//! ```
//!
//! ## Modules
//!
//! - `prelude` — one-stop import for common types and traits.
//! - `client` — secret-free public product-state contracts.
//! - `integration` — curated contracts for integration authors.
//! - `action` — keyless action metadata and typed action authoring contracts.
//! - `workflow` — `WorkflowBuilder` for programmatic workflow construction.
//! - `runtime` — `TestRuntime`, `RunReport` — in-process test harness.
//! - `testing` (feature `testing`) — test helpers and fixtures.
//!
//! ## Canon
//!
//! - §3.5 integration model: Action, Credential, Resource, Schema, Plugin.
//! - §4.4 DX: curated persona APIs and builders are public contracts.
//! - §7 open source contract: breaking changes need explicit announcement.
//!
//! See `crates/sdk/README.md` for persona APIs and maturity notes.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(docsrs, feature(doc_auto_cfg))]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

// Ecosystem conveniences intentionally re-exported by the SDK. Nebula's
// internal crate topology is not: curated modules and the prelude are the
// supported surface.
pub use serde;
pub use serde_json;
pub use thiserror;
// Re-export tokio when needed for async
#[cfg(feature = "testing")]
pub use tokio;

mod resource_contribution;

/// Macro implementation paths. This is public only because exported macros
/// expand in downstream crates; it is hidden from documentation and is not a
/// supported integration persona.
#[doc(hidden)]
pub mod __private {
    /// Action contracts referenced by generated implementations.
    #[doc(hidden)]
    pub mod action {
        pub use nebula_action::{
            Action, ActionContext, ActionContextExt, ActionEffectContract, ActionError,
            ActionMetadata, ActionResult, FromWorkflowNode, MetadataVersion, StatelessAction,
            metadata_name,
        };
    }

    /// Core contracts referenced by generated implementations.
    #[doc(hidden)]
    pub mod core {
        pub use nebula_core::{
            ActionKey, CredentialKey, DeclaresDependencies, Dependencies, ResourceKey, SlotField,
            SlotKind,
        };

        pub mod auth {
            pub use nebula_core::auth::{
                AuthPattern, AuthScheme, ExternalScheme, PublicScheme, SensitiveScheme,
            };
        }

        pub mod sync {
            pub use nebula_core::sync::Lazy;
        }
    }

    /// Credential contracts referenced by generated implementations.
    #[doc(hidden)]
    pub mod credential {
        pub use nebula_credential::{
            AuthScheme, Component, Credential, CredentialGuard, CredentialGuardMetadata,
            CredentialLifecycle, CredentialPolicy, CredentialState, Dynamic, ErasedCredentialGuard,
            Interactive, Metadata, RefreshPolicy, RefreshStrategy, Refreshable, Revocable,
            RevokeStrategy, Testable, key_of, kind, metadata_name, schema_of,
        };

        pub mod contract {
            pub mod plugin_capability_report {
                pub use nebula_credential::contract::plugin_capability_report::{
                    IsDynamic, IsInteractive, IsRefreshable, IsRevocable, IsTestable,
                };
            }
        }
    }

    /// Plugin contracts referenced by generated implementations.
    #[doc(hidden)]
    pub mod plugin {
        pub use nebula_plugin::{Plugin, PluginKey, PluginManifest};
    }

    /// Resource contracts referenced by generated implementations.
    #[doc(hidden)]
    pub mod resource {
        pub use nebula_resource::{
            __assert_provider_key, ConfigFingerprint, Error, HasCredentialSlots, PinSlots,
            ResourceConfig, SlotInstallError, SlotUpdate, key_of,
        };

        /// Opaque resource contribution contracts used by SDK-only derives.
        #[doc(hidden)]
        pub mod contribution {
            pub use crate::resource_contribution::{
                ResourceContribution, ResourceContributionBridge,
            };
        }

        #[expect(
            clippy::module_inception,
            reason = "the hidden macro ABI mirrors nebula_resource::resource paths emitted by existing derives"
        )]
        pub mod resource {
            pub use nebula_resource::resource::Provider;
        }

        pub mod topology {
            pub use nebula_resource::topology::{Pooled, Resident, Topology};

            pub mod pooled {
                pub mod config {
                    pub use nebula_resource::topology::pooled::config::Config;
                }
            }

            pub mod resident {
                pub mod config {
                    pub use nebula_resource::topology::resident::config::Config;
                }
            }
        }
    }

    /// Schema contracts referenced by generated implementations.
    #[doc(hidden)]
    pub mod schema {
        pub use nebula_schema::PropertyTypeContract as PropertyType;
        pub use nebula_schema::{
            AdmittedSchemaGraph, AuthoredValue, BooleanWidget, ExpressionMode, FieldKey, FieldPath,
            HasSchema, HasSelectOptions, InputCodec, InputHint, ListWidget, LoaderRegistry,
            NumberWidget, ObjectWidget, OutputCodec, Property, RootShape, Rule, ScalarKind,
            ScalarSchema, Schema, SchemaDirection, SchemaTypeBuilder, SchemaTypeUse, SecretInput,
            SecretWidget, SelectOption, SelectWidget, SerdeTagging, StringWidget, TextFormat,
            ValidSchema, ValidationError, ValidationReport, VisibilityMode,
        };

        pub mod error {
            pub use nebula_schema::error::ValidationReport;
        }

        pub mod __private {
            pub use nebula_schema::__private::{
                LiteralFieldKey, embedded_record_fields, embedded_text, embedded_union,
                field_key_from_validated_literal, list_item_fields, list_item_union, serde,
                serde_json, tracing, union_newtype_payload, union_payload_fields, validator,
            };
        }
    }

    /// Validator contracts referenced by generated implementations.
    #[doc(hidden)]
    pub mod validator {
        pub use nebula_validator::validators;

        pub mod combinators {
            pub use nebula_validator::combinators::{SelfValidating, and, nested_validator, or};
        }

        pub mod foundation {
            pub use nebula_validator::foundation::{Validate, ValidationError, ValidationErrors};
        }

        pub mod __private {
            pub mod regex {
                pub use nebula_validator::__private::regex::Regex;
            }
        }
    }

    /// Workflow contracts referenced by generated implementations.
    #[doc(hidden)]
    pub mod workflow {
        pub use nebula_workflow::NodeDefinition;
    }

    #[doc(hidden)]
    pub use semver;
}

pub mod action;
pub mod client;
pub mod integration;
pub mod prelude;
pub mod runtime;
pub mod workflow;

pub use runtime::{RunReport, TestRuntime};

#[cfg(feature = "testing")]
pub mod testing;

/// Result type alias for SDK operations.
pub type Result<T> = std::result::Result<T, Error>;

/// SDK error type.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    /// Workflow building error.
    #[error("workflow error: {0}")]
    Workflow(String),

    /// Action execution error.
    #[error("action error: {0}")]
    Action(String),

    /// Parameter validation error.
    #[error("parameter error: {0}")]
    Parameter(String),

    /// Serialization error.
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    /// Generic error.
    #[error("{0}")]
    Other(String),
}

impl Error {
    /// Create a new workflow error.
    pub fn workflow(msg: impl Into<String>) -> Self {
        Self::Workflow(msg.into())
    }

    /// Create a new action error.
    pub fn action(msg: impl Into<String>) -> Self {
        Self::Action(msg.into())
    }

    /// Create a new parameter error.
    pub fn parameter(msg: impl Into<String>) -> Self {
        Self::Parameter(msg.into())
    }
}

/// Helper macro for creating JSON values.
///
/// # Examples
///
/// ```
/// use nebula_sdk::json;
///
/// let value = json!({
/// "name": "test",
/// "count": 42
/// });
/// ```
pub use serde_json::json;

/// Author a JSON root or named parameters with explicit data or template intent.
///
/// `data;` keeps every string and expression-shaped object as data. `template;`
/// opts into [`AuthoredValue::from_template_json`](prelude::AuthoredValue::from_template_json)
/// shorthand. Both forms return `Result<AuthoredValue, ValidationError>`; neither
/// validates a schema or produces a resolved runtime proof.
/// A single value after the semicolon authors that root; `key => value` pairs
/// author an object. With no values, the result is an empty object, not null.
///
/// # Errors
/// Returns a tree construction error, including excessive nesting.
///
/// # Panics
/// Like [`json!`], panics if a value's `Serialize` implementation fails or contains
/// a map with non-string keys. Object keys must convert to strings.
///
/// # Examples
///
/// ```
/// use nebula_sdk::params;
///
/// let values = params! { data;
///     "name" => "test",
///     "count" => 42,
/// }?;
/// assert_eq!(values.get("name").and_then(|value| value.as_str()), Some("test"));
/// # Ok::<(), nebula_sdk::prelude::ValidationError>(())
/// ```
///
/// ```
/// use nebula_sdk::prelude::*;
/// let values = params! { template; "name" => "{{ $input.name }}" }?;
/// std::assert_matches!(values.get("name"), Some(AuthoredValue::Expression(_)));
/// # Ok::<(), ValidationError>(())
/// ```
///
/// Unit and scalar inputs retain their JSON root shape:
///
/// ```
/// use nebula_sdk::prelude::*;
/// let schema = schema_of::<u8>()?;
/// let resolved = schema.validate(params! { data; 42_u8 }?)?.resolve_data()?;
/// assert_eq!(resolved.into_typed::<u8>()?, 42);
/// assert_eq!(params! { data; () }?.as_literal(), Some(&Value::Null));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// Authoring intent cannot be omitted:
///
/// ```compile_fail
/// nebula_sdk::params! { "name" => "{{ $input.name }}" };
/// ```
#[macro_export]
macro_rules! params {
    (data; $($key:expr => $value:expr),* $(,)?) => {
        $crate::__private::schema::AuthoredValue::from_data(
            $crate::serde_json::json!({ $(($key): $value),* })
        )
    };
    (template; $($key:expr => $value:expr),* $(,)?) => {
        $crate::__private::schema::AuthoredValue::from_template_json(
            $crate::serde_json::json!({ $(($key): $value),* })
        )
    };
    (data; $value:expr $(,)?) => {
        $crate::__private::schema::AuthoredValue::from_data(
            $crate::serde_json::json!($value)
        )
    };
    (template; $value:expr $(,)?) => {
        $crate::__private::schema::AuthoredValue::from_template_json(
            $crate::serde_json::json!($value)
        )
    };
}

/// Macro for defining a workflow.
///
/// Each node entry is `node_key: "plugin_key", "action_key"`, registered via
/// [`WorkflowBuilder::add_node`](crate::workflow::WorkflowBuilder::add_node).
/// Use `=> next_node` to declare a default downstream connection (compiled
/// to [`WorkflowBuilder::connect`](crate::workflow::WorkflowBuilder::connect)).
///
/// # Examples
///
/// ```
/// use nebula_sdk::workflow;
///
/// let builder = workflow! {
///     name: "my_workflow",
///     nodes: [
///         fetch: "http", "get" => transform,
///         transform: "json", "map" => store,
///         store: "db", "insert",
///     ]
/// };
/// let wf = builder.build().expect("valid workflow");
/// assert_eq!(wf.nodes.len(), 3);
/// assert_eq!(wf.connections.len(), 2);
/// ```
#[macro_export]
macro_rules! workflow {
    (
        name: $name:expr,
        nodes: [
            $($node_key:ident: $plugin:literal, $action:literal $(=> $next:ident)?),* $(,)?
        ]
    ) => {{
        use $crate::workflow::WorkflowBuilder;

        let mut builder = WorkflowBuilder::new($name);
        $(
            builder = builder.add_node(
                stringify!($node_key),
                $plugin,
                $action,
            );
            $(
                builder = builder.connect(stringify!($node_key), stringify!($next));
            )?
        )*
        builder
    }};
}

/// Macro for defining a simple stateless action with a unit struct.
///
/// Generates a unit `struct $name`, implements [`Action`](prelude::Action)
/// with keyless metadata and slot-binding [`Dependencies`](prelude::Dependencies),
/// and implements
/// [`StatelessAction`](prelude::StatelessAction) over the supplied
/// `input` / `output` types.
///
/// # Requirements
///
/// `Input` and `Output` must implement [`HasSchema`](prelude::HasSchema).
///
/// # Examples
///
/// See `examples/examples/sdk_hello_action.rs` for a runnable demo
/// (`cargo run -p nebula-examples --example sdk_hello_action`).
///
/// ```
/// use nebula_sdk::{prelude::*, simple_action};
///
/// simple_action! {
///     name: GreetAction,
///     key: "demo.greet",
///     input: Value,
///     output: Value,
///     async fn execute(&self, input, _ctx) {
///         let name = input.get("name").and_then(|v| v.as_str()).unwrap_or("world");
///         Ok(ActionResult::success(json!({
///             "message": format!("Hello, {name}!"),
///         })))
///     }
/// }
///
/// // The generated type declares its key and carries keyless metadata; admission is runtime-owned.
/// let _: ActionMetadata = <GreetAction as Action>::metadata();
/// ```
#[macro_export]
macro_rules! simple_action {
    (
        name: $name:ident,
        key: $key:literal,
        input: $input:ty,
        output: $output:ty,
        async fn execute(&$self:tt, $input_param:ident, $ctx_param:ident) $body:block
    ) => {
        pub struct $name;

        const _: () = ::core::assert!(
            $crate::__private::core::ActionKey::is_valid_key_const($key),
            "invalid action key literal"
        );

        impl $crate::__private::action::Action for $name {
            const KEY: &'static str = $key;
            type Input = $input;
            type Output = $output;

            fn metadata() -> $crate::__private::action::ActionMetadata {
                $crate::__private::action::ActionMetadata::new(
                    $crate::__private::action::metadata_name!(stringify!($name)),
                    stringify!($name),
                )
            }

            fn dependencies() -> &'static $crate::__private::core::Dependencies {
                static DEPS: ::std::sync::OnceLock<$crate::__private::core::Dependencies> =
                    ::std::sync::OnceLock::new();
                DEPS.get_or_init($crate::__private::core::Dependencies::new)
            }
        }

        impl $crate::__private::action::StatelessAction for $name {
            async fn execute(
                &$self,
                $input_param: <Self as $crate::__private::action::Action>::Input,
                $ctx_param: &(impl $crate::__private::action::ActionContext + ?Sized),
            ) -> ::std::result::Result<
                $crate::__private::action::ActionResult<<Self as $crate::__private::action::Action>::Output>,
                $crate::__private::action::ActionError,
            > {
                $body
            }
        }
    };
}
