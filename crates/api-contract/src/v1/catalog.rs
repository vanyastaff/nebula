//! Catalog DTOs: action, plugin and resource type catalog response types.

use serde::{Deserialize, Serialize};
#[cfg(feature = "openapi")]
use utoipa::ToSchema;

/// Summary entry in the action list.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ActionSummary {
    /// Action key (e.g. `"http.request"`)
    pub key: String,
    /// Human-readable name
    pub name: String,
    /// Interface version as `"major.minor"` (e.g. `"1.0"`)
    pub version: String,
}

/// Response for `GET /actions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ListActionsResponse {
    /// All registered actions
    pub actions: Vec<ActionSummary>,
}

/// Detailed action metadata response for `GET /actions/{key}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ActionDetailResponse {
    /// Action key (e.g. `"http.request"`)
    pub key: String,
    /// Human-readable name
    pub name: String,
    /// Short description
    pub description: String,
    /// Interface version as `"major.minor"`
    pub version: String,
    /// Isolation level name
    pub isolation_level: String,
    /// Description of the form that edits the action's input: ordered fields,
    /// labels, widgets, constraints and visibility conditions. Absent when the
    /// input has no form description; offer a JSON editor then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form: Option<serde_json::Value>,
}

/// Summary entry in the resource type list.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ResourceTypeSummary {
    /// Resource type key, used as `kind` when a resource is created
    pub key: String,
    /// Human-readable name
    pub name: String,
    /// Interface version as `"major.minor"` (e.g. `"1.0"`)
    pub version: String,
}

/// Response for `GET /resource-types`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ListResourceTypesResponse {
    /// Resource types this instance accepts, ordered by key
    pub types: Vec<ResourceTypeSummary>,
}

/// Detailed resource type response for `GET /resource-types/{key}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ResourceTypeDetailResponse {
    /// Resource type key, used as `kind` when a resource is created
    pub key: String,
    /// Human-readable name
    pub name: String,
    /// Short description
    pub description: String,
    /// Interface version as `"major.minor"`
    pub version: String,
    /// Description of the form that edits the resource's `config`. Absent when
    /// the config has no form description; offer a JSON editor then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form: Option<serde_json::Value>,
    /// Description of the form that edits the resource's `topology` settings.
    /// Absent when the type publishes no settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology_form: Option<serde_json::Value>,
}

/// Summary entry in the plugin list.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct PluginSummary {
    /// Plugin key (e.g. `"slack"`)
    pub key: String,
    /// Human-readable name
    pub name: String,
    /// Latest bundle semver version (e.g. `"1.2.0"`)
    pub version: String,
}

/// Response for `GET /plugins`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ListPluginsResponse {
    /// All registered plugins
    pub plugins: Vec<PluginSummary>,
}

/// Detailed plugin metadata response for `GET /plugins/{key}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct PluginDetailResponse {
    /// Plugin key (e.g. `"slack"`)
    pub key: String,
    /// Human-readable name
    pub name: String,
    /// Short description
    pub description: String,
    /// Bundle semver version (e.g. `"1.2.0"`). One plugin, one version —
    /// multi-version runtime registry was removed in the plugin load-path
    /// stabilization.
    pub version: String,
    /// Group hierarchy for UI categorization
    pub group: Vec<String>,
    /// Tags for filtering
    pub tags: Vec<String>,
    /// Optional icon URL (populated only when the manifest uses a URL-backed icon)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon_url: Option<String>,
    /// Optional author name
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Optional SPDX license identifier
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
}
