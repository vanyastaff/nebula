//! # nebula-plugin-core
//!
//! First-party **core** plugin for Nebula.
//!
//! Provides foundational utility actions available in every deployment, none of
//! which needs an external service or a credential, and the built-in credential
//! types.
//!
//! ## Actions
//!
//! | Key | Description |
//! |-----|-------------|
//! | `core.aggregate`       | Reduce an array of objects to grouped/scalar summaries (sum/count/avg/min/max/collect/join) |
//! | `core.ask`             | Ask a person and go on along the port of the answer             |
//! | `core.array`           | Shape a JSON array with chunk/flatten/take/skip operations applied left-to-right |
//! | `core.set_fields`      | Merge a list of named field assignments onto a JSON object      |
//! | `core.json_transform`  | Apply pick/omit/rename operations to a JSON object             |
//! | `core.datetime`        | Offset-aware RFC3339 timestamp formatting, parsing, arithmetic, and diff |
//! | `core.dedupe`          | Remove duplicate array elements by one or more key fields (first occurrence wins) |
//! | `core.filter`          | Filter array elements by a condition                           |
//! | `core.if`              | Binary branch: route to `"true"` or `"false"` port on a field condition |
//! | `core.map`             | Reshape each element of an array (per-element pick/omit/rename) |
//! | `core.sort`            | Sort an array of objects by one or more fields (asc/desc)           |
//! | `core.switch`          | N-way branch: route to the first matching case port, or `"default"` |
//!
//! ## Credential types
//!
//! `api_key`, `basic_auth`, `bearer_token`, `oauth2` and `signing_key`: the types
//! `nebula-credential` ships and a deployment can store. A workflow plan finds a
//! credential type through the plugin that contributes it, so a plugin whose
//! action or resource declares a slot of one of these depends on `core` in its
//! manifest.
//!
//! ## Usage
//!
//! Resolve the plugin, then wire it into the engine via
//! `WorkflowEngine::with_plugin` (wrapped in an `Arc`) at the composition root:
//!
//! ```rust
//! use nebula_core::ActionKey;
//! use nebula_plugin::ResolvedPlugin;
//! use nebula_plugin_core::CorePlugin;
//!
//! let plugin = ResolvedPlugin::from(CorePlugin::try_new()?)?;
//! assert_eq!(plugin.key().as_str(), "core");
//! assert!(plugin.action(&ActionKey::new("core.sort")?).is_some());
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

pub mod actions;
pub mod condition;
mod plugin;
mod util;

pub use plugin::CorePlugin;
