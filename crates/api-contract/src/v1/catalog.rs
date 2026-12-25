//! Catalog DTOs: action, plugin and resource type catalog response types.

use std::{collections::BTreeMap, fmt};

use serde::{Deserialize, Serialize};
#[cfg(feature = "openapi")]
use utoipa::ToSchema;

#[cfg(feature = "openapi")]
fn form_values_schema() -> utoipa::openapi::schema::Object {
    utoipa::openapi::schema::ObjectBuilder::new()
        .schema_type(utoipa::openapi::schema::Type::Object)
        .write_only(true)
        .description(Some(
            "Current data of the form, in the shape it submits. Only the values that the field depends on are used; leave out what the user typed into secret fields.",
        ))
        .build()
}

/// Summary entry in the action list.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ActionSummary {
    /// Action key (e.g. `"http.request"`)
    pub key: String,
    /// Human-readable name
    pub name: String,
    /// Interface version (e.g. `"1.0.0"`)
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
    /// Interface version (e.g. `"1.0.0"`)
    pub version: String,
    /// Isolation level name
    pub isolation_level: String,
}

/// Summary entry in the resource type list.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ResourceTypeSummary {
    /// Resource type key, used as `kind` when a resource is created
    pub key: String,
    /// Human-readable name
    pub name: String,
    /// Short description
    pub description: String,
    /// Interface version (e.g. `"1.0.0"`)
    pub version: String,
}

/// Response for `GET /resource-types`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ListResourceTypesResponse {
    /// Resource types this instance accepts, ordered by key
    pub types: Vec<ResourceTypeSummary>,
}

/// Response for `GET /actions/{key}/form`, `GET /credentials/types/{key}/form`
/// and `GET /resource-types/{key}/form`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ComponentFormResponse {
    /// Version of the action whose form this is. An editor that fills in the
    /// parameters of a node with it writes it into the `form_version` of the
    /// node. Absent for other components.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Description of the form that edits the component's input: ordered
    /// fields, labels, widgets, constraints and visibility conditions. Absent
    /// when the input has no form description; offer a JSON editor then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form: Option<serde_json::Value>,
    /// Description of the form that edits a resource's `topology` settings.
    /// Absent for other components and when the type publishes no settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology_form: Option<serde_json::Value>,
}

/// Response for `GET /actions/{key}/credential-slots` and
/// `GET /resource-types/{key}/credential-slots`: the credentials that a node with
/// the action, or a resource of the type, can be given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct CredentialSlotsResponse {
    /// Slots in the order to show them. Empty when no credential is taken.
    pub slots: Vec<CredentialSlotInfo>,
    /// Whether the slots are alternatives, such as a token or a login: a
    /// resource that binds two of them is refused. Always `false` for an action.
    pub at_most_one: bool,
}

/// One credential slot of a component.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct CredentialSlotInfo {
    /// Name of the slot, the key to use in `credential_bindings` and in the
    /// `slot_bindings` of a workflow node.
    pub name: String,
    /// Credential type that the slot takes. It is the `credential_key` of a
    /// credential, by which the credential list can be filtered, and the key of
    /// `GET /credentials/types/{key}`.
    pub credential_key: String,
    /// Whether a node or a resource without a credential in this slot is refused.
    pub required: bool,
    /// Short text to show with the choice, when the author gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
}

/// Response for `GET /actions/{key}/resource-slots`: the resources that a node
/// with the action can be given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ResourceSlotsResponse {
    /// Slots in the order to show them. Empty when no resource is taken.
    pub slots: Vec<ResourceSlotInfo>,
}

/// One resource slot of an action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ResourceSlotInfo {
    /// Name of the slot, the key to use in the `slot_bindings` of a workflow
    /// node.
    pub name: String,
    /// Resource type that the slot takes: the `kind` of a resource, and the key
    /// of `GET /resource-types/{key}/form`. Two slots may take the same type,
    /// for example the database to read from and the one to write to.
    pub kind: String,
    /// Whether the workflow cannot start while a node leaves this slot empty.
    pub required: bool,
    /// Short text to show with the choice, when the author gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
}

/// Request for `POST .../actions/{key}/options` and
/// `POST .../resource-types/{key}/options` of a workspace.
#[derive(Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(deny_unknown_fields)]
pub struct FormOptionsRequest {
    /// JSON Pointer to the field's value in `values`, for example `/channel` or
    /// `/recipients/0/channel`. The value itself may still be missing.
    pub field: String,
    /// Current data of the form, in the shape it submits. Only the values that
    /// the field depends on are used, and never the value of a secret field.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(schema_with = form_values_schema))]
    pub values: serde_json::Map<String, serde_json::Value>,
    /// Ids of the credentials chosen in the form, by the name of the slot, for a
    /// source that names a `credential` type in the form description. The other
    /// slots are ignored.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub credential_bindings: BTreeMap<String, String>,
    /// Text the user typed to narrow the options of a searchable field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    /// `next_cursor` of the previous page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Values already chosen in the field, at most 100. The response then has the
    /// options that were found for them, whose labels the form shows, instead of a
    /// page; `filter` and `cursor` do not apply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chosen: Vec<serde_json::Value>,
}

impl fmt::Debug for FormOptionsRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FormOptionsRequest")
            .field("field", &self.field)
            .field("values", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

/// One page of options for a form field.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct FormOptionsResponse {
    /// Options in the order to show them
    pub options: Vec<FormOption>,
    /// Send it as `cursor` to get the next page. Absent on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// How many options there are on all pages, when the source knows
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
}

/// One option of a form field.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct FormOption {
    /// Value the form submits
    pub value: serde_json::Value,
    /// Text to show
    pub label: String,
    /// Longer text to show next to the label
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Shown but not selectable
    #[serde(default)]
    pub disabled: bool,
}

/// Request for `POST .../actions/{key}/fields` and
/// `POST .../resource-types/{key}/fields` of a workspace.
#[derive(Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(deny_unknown_fields)]
pub struct FormFieldsRequest {
    /// JSON Pointer to the record in `values`, for example `/row`. The record
    /// itself may still be missing.
    pub field: String,
    /// Current data of the form, in the shape it submits. Only the values that
    /// the record depends on are used, and never the value of a secret field.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(schema_with = form_values_schema))]
    pub values: serde_json::Map<String, serde_json::Value>,
    /// Ids of the credentials chosen in the form, by the name of the slot, for a
    /// source that names a `credential` type in the form description. The other
    /// slots are ignored.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub credential_bindings: BTreeMap<String, String>,
}

impl fmt::Debug for FormFieldsRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FormFieldsRequest")
            .field("field", &self.field)
            .field("values", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

/// The fields of a record whose shape is known only while the form is filled in.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct FormFieldsResponse {
    /// Fields in the order to show them, described as the fields of a form are.
    /// `key` is the name of the value in the record and may be any text.
    pub fields: Vec<serde_json::Value>,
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
