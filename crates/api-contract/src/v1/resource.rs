//! Resource-listing DTOs (workspace-scoped).
//!
//! `GET /api/v1/orgs/{org}/workspaces/{ws}/resources` returns the
//! persisted resource definitions for a workspace. These DTOs are the
//! non-secret summary projection of `ResourceRow`.
//!
//! Config and credential bindings are not part of a summary. Only
//! `ResourceConfigResponse` carries them, and only to a caller who may change
//! the resource.

use std::{collections::BTreeMap, fmt};

use serde::{Deserialize, Serialize};
#[cfg(feature = "openapi")]
use utoipa::ToSchema;

/// One resource entry in [`ListResourcesResponse`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ResourceSummary {
    /// `res_<ULID>` identifier.
    pub id: String,
    /// Stable, workspace-unique, non-secret slug. Assigned at create and
    /// immutable thereafter (a PUT preserves it), so it is a durable
    /// client-side handle for the resource within its workspace.
    #[cfg_attr(feature = "openapi", schema(example = "primary-http-pool"))]
    pub slug: String,
    /// Caller-chosen display name.
    pub name: String,
    /// Resource type key (e.g. `"http_pool"`, `"redis_cache"`).
    pub kind: String,
    /// Monotonic CAS row version (the optimistic-concurrency token; a
    /// caller echoes it back as `expected_version` on a PUT). Non-secret
    /// concurrency metadata, not a resource-type semver.
    pub version: i64,
    /// Operator topology settings (see [`CreateResourceRequest::topology`]);
    /// `null` uses the kind's defaults. Non-secret: validated numbers and
    /// modes only.
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub topology: Option<serde_json::Value>,
    /// Operator resilience override (see
    /// [`CreateResourceRequest::resilience_override`]); `null` enforces the
    /// kind's declared policy.
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub resilience_override: Option<serde_json::Value>,
    /// IDs of workflows that currently reference this resource.
    ///
    /// Always empty for now: the resource store does not yet track
    /// workflow attachment, so this is reported as `[]` rather than
    /// fabricated. Populated once the attachment index lands.
    pub attached_to_workflows: Vec<String>,
}

/// `GET /api/v1/orgs/{org}/workspaces/{ws}/resources` response.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ListResourcesResponse {
    /// Resource summaries.
    pub resources: Vec<ResourceSummary>,
}

/// `POST /api/v1/orgs/{org}/workspaces/{ws}/resources` request body.
///
/// There is **deliberately no `workspace_id` / owner field**: the owning
/// workspace is taken solely from the authenticated path context, never
/// from the request body, so a caller can never create a resource in
/// another tenant's workspace (tenant isolation; the confused-deputy
/// abuse). `config` is validated against the target `kind`'s
/// `R::Config` schema (and rejected if it carries an undeclared,
/// secret-shaped field — no secret echo / product credential boundary) *before* the
/// row is persisted.
#[derive(Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct CreateResourceRequest {
    /// Workspace-unique slug for the new resource.
    pub slug: String,
    /// Human-readable display name.
    pub display_name: String,
    /// Resource kind key (e.g. `"http_pool"`). Must be a kind the
    /// instance has registered; an unknown kind is rejected.
    pub kind: String,
    /// Resource-specific, non-secret configuration. Validated against
    /// the kind's `R::Config` schema. Secrets must NOT be inlined here —
    /// they are bound through typed credential slots.
    #[cfg_attr(feature = "openapi", schema(value_type = Object))]
    pub config: serde_json::Value,
    /// Credential selectors keyed by the resource kind's declared slot name.
    /// Values are persisted for credential-runtime resolution. Of the read
    /// responses only [`ResourceConfigResponse`] returns them, and debug output
    /// never does.
    #[serde(default)]
    pub credential_bindings: BTreeMap<String, String>,
    /// Operator topology settings — pool size, timeouts, concurrency mode —
    /// in the shape the kind's topology accepts. Validated before the row is
    /// stored; omitted or `null` uses the kind's defaults.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub topology: Option<serde_json::Value>,
    /// Override of the resilience the kind declares:
    /// `{"rate": {"requests": 30, "period_ms": 1000, "burst": 5}}`. Only
    /// what the kind's policy allows is accepted (by default a slower rate
    /// than declared). Omitted or `null` enforces the declared policy.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub resilience_override: Option<serde_json::Value>,
}

impl fmt::Debug for CreateResourceRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CreateResourceRequest")
            .field("slug", &self.slug)
            .field("display_name", &self.display_name)
            .field("kind", &self.kind)
            .finish()
    }
}

/// `POST /api/v1/orgs/{org}/workspaces/{ws}/resources` response.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct CreateResourceResponse {
    /// `res_<ULID>` identifier of the newly created resource.
    pub id: String,
}

/// `PUT /api/v1/orgs/{org}/workspaces/{ws}/resources/{res}` request body.
///
/// Like [`CreateResourceRequest`] there is **deliberately no
/// `workspace_id` / owner field**: the owning workspace is never taken
/// from the request body. On update the persisted row keeps the existing
/// row's `workspace_id` (always the caller's authenticated workspace,
/// verified before the write) — a PUT can therefore never re-home a
/// resource into another tenant's workspace (tenant isolation; the
/// confused-deputy abuse).
///
/// `expected_version` is the optimistic-concurrency token the client
/// read from a prior GET; the store applies a CAS on it and a mismatch
/// is reported as **409 Conflict**. `config`/`kind` are re-validated
/// against the kind's `R::Config` schema (and rejected if the config
/// carries an undeclared, secret-shaped field — no secret echo /
/// product credential boundary) *before* the row is persisted, so a PUT can never
/// be a path to persist a config that a create would have rejected.
#[derive(Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct UpdateResourceRequest {
    /// New human-readable display name.
    pub display_name: String,
    /// Resource kind key (e.g. `"http_pool"`). Re-validated against the
    /// closed registrar allowlist; an unknown kind is rejected.
    pub kind: String,
    /// Resource-specific, non-secret configuration. Re-validated against
    /// the kind's `R::Config` schema. Secrets must NOT be inlined here —
    /// they are bound through typed credential slots.
    #[cfg_attr(feature = "openapi", schema(value_type = Object))]
    pub config: serde_json::Value,
    /// Replacement credential selectors keyed by declared slot name.
    /// Omission clears all bindings, matching full-replacement `PUT`
    /// semantics. Of the read responses only [`ResourceConfigResponse`]
    /// returns them, and debug output never does.
    #[serde(default)]
    pub credential_bindings: BTreeMap<String, String>,
    /// Replacement topology settings, validated as on create. Omission
    /// resets to the kind's defaults, matching full-replacement `PUT`
    /// semantics.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub topology: Option<serde_json::Value>,
    /// Replacement resilience override, validated as on create. Omission
    /// restores the kind's declared policy, matching full-replacement `PUT`
    /// semantics.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub resilience_override: Option<serde_json::Value>,
    /// Version the caller expects the stored row to be at (read from a
    /// prior GET). The update is applied with a CAS on this counter; a
    /// mismatch is **409 Conflict**.
    pub expected_version: i64,
}

impl fmt::Debug for UpdateResourceRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UpdateResourceRequest")
            .field("display_name", &self.display_name)
            .field("kind", &self.kind)
            .field("expected_version", &self.expected_version)
            .finish()
    }
}

/// `PUT /api/v1/orgs/{org}/workspaces/{ws}/resources/{res}` response.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct UpdateResourceResponse {
    /// `res_<ULID>` identifier of the updated resource.
    pub id: String,
    /// The row's new CAS version after the successful update.
    ///
    /// The successful store CAS advances this counter by one.
    pub version: i64,
}

/// `GET /api/v1/orgs/{org}/workspaces/{ws}/resources/{res}/config` response:
/// what a [`UpdateResourceRequest`] has to carry to change one setting and keep
/// the others.
///
/// Only a caller who may change the resource gets it. `Debug` prints neither
/// the config nor the credential selectors.
#[derive(Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ResourceConfigResponse {
    /// `res_<ULID>` identifier.
    pub id: String,
    /// Human-readable display name.
    pub display_name: String,
    /// Resource kind key, whose form edits `config`.
    pub kind: String,
    /// The stored configuration, in the layout the kind's form submits. A
    /// setting that is absent was never set: its default is not filled in. The
    /// config may be older than the kind's form and need repair.
    pub config: serde_json::Value,
    /// Values of the stored config that are left out of `config`. A `PUT` of
    /// `config` as it stands here drops them from the resource.
    pub withheld: Vec<WithheldConfigValue>,
    /// Credential selectors keyed by the resource kind's declared slot name.
    pub credential_bindings: BTreeMap<String, String>,
    /// Operator topology settings; `null` uses the kind's defaults.
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub topology: Option<serde_json::Value>,
    /// Operator resilience override; `null` enforces the kind's declared
    /// policy.
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub resilience_override: Option<serde_json::Value>,
    /// Version of the row this was read from, for
    /// [`UpdateResourceRequest::expected_version`].
    pub version: i64,
}

impl fmt::Debug for ResourceConfigResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResourceConfigResponse")
            .field("id", &self.id)
            .field("display_name", &self.display_name)
            .field("kind", &self.kind)
            .field("withheld", &self.withheld)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

/// A value of a stored config or credential that the server does not return.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct WithheldConfigValue {
    /// JSON Pointer to the value's place in `config`, or in the `data` of a
    /// credential, for example `/proxy/token`
    #[cfg_attr(feature = "openapi", schema(example = "/proxy/token"))]
    pub path: String,
    /// Why the value is not returned
    pub reason: WithheldConfigReason,
}

/// Why a value of a stored config or credential is not returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum WithheldConfigReason {
    /// The field is a secret. In a credential it has to be entered again. In a
    /// resource the kind has made the field a secret since the config was
    /// stored, and the value belongs in a credential.
    Secret,
    /// The kind or type no longer has a field for the value. It may have moved to a
    /// credential slot, so the value may be a secret.
    Undeclared,
}

/// Closed runtime-phase vocabulary for [`ResourceStatusDto::phase`].
///
/// Serialised as a stable lowercase token. The first seven mirror the
/// engine's read-only status seam projection; `Inactive` is the
/// API-side phase for a resource that exists as a definition but has no
/// live runtime (configured, never activated). `Unknown` is the
/// fail-safe for an unrecognised future engine phase — never a panic or
/// a guessed label (the engine seam is `#[non_exhaustive]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ResourcePhase {
    /// Runtime is being constructed.
    Initializing,
    /// Healthy and serving requests.
    Ready,
    /// Reloading (e.g. blue-green); may still accept.
    Reloading,
    /// Draining in-flight work; not accepting new acquires.
    Draining,
    /// Shutting down.
    ShuttingDown,
    /// Cannot serve: its current version could not be activated, or a
    /// credential it uses was deleted or revoked, needs a new login, or waits
    /// for an unfinished operation. The last two end on their own once the
    /// credential is usable again; a deleted or revoked one has to be replaced.
    /// [`ResourceFailuresResponse`] says which it is.
    Failed,
    /// Unrecognised future engine phase (fail-safe, not fabricated).
    Unknown,
    /// Configured as a definition but no live runtime exists yet.
    Inactive,
}

/// `GET /api/v1/orgs/{org}/workspaces/{ws}/resources/{res}/status`
/// response — a **read-only** runtime-status projection.
///
/// Carries lifecycle phase / health only. It deliberately has **no**
/// `config` / credential / secret field (no secret echo): a status read is
/// not a config read. There is also no acquire/release/drain control on
/// this DTO or its endpoint — resource lifecycle is engine-owned and not
/// exposed over HTTP (INTEGRATION_MODEL integration seam.1).
///
/// A resource that exists as a definition but has never been activated in
/// the engine reports `phase = "inactive"` (with `healthy`/`accepting`
/// `false`) — it exists as config, it is just not running. This is a
/// `200`, not a `404` (the row exists; absence of a *live runtime* is a
/// well-defined status, not a missing resource).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ResourceStatusDto {
    /// `res_<ULID>` identifier of the resource the status is for.
    pub id: String,
    /// Lifecycle phase, drawn from the closed [`ResourcePhase`]
    /// vocabulary (serialised as a stable lowercase token).
    pub phase: ResourcePhase,
    /// `true` iff the resource is in a healthy, request-serving phase
    /// (`ready`). A configured-but-inactive resource is not healthy.
    pub healthy: bool,
    /// `true` iff the resource can currently accept new acquire requests
    /// (`ready` / `reloading`). Surfaced read-only — it does not acquire.
    pub accepting: bool,
    /// Number of live worker processes currently serving the resource.
    /// With several, `phase` is the least healthy one reported, `healthy`
    /// requires all of them healthy and `accepting` any of them accepting.
    /// `0` for an inactive resource.
    pub instances: u32,
}

/// `GET /api/v1/orgs/{org}/workspaces/{ws}/resources/{res}/status/failures`
/// response: why the resource is `failed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ResourceFailuresResponse {
    /// `res_<ULID>` identifier of the resource the failures are of.
    pub id: String,
    /// What the workers that cannot serve the resource say, each failure once.
    /// Empty when the resource is in any other phase than `failed`.
    pub failures: Vec<ResourceFailure>,
}

/// One failure of a resource, and how many workers met it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
pub struct ResourceFailure {
    /// What has to happen before the resource can serve again.
    pub reason: ResourceFailureReason,
    /// The credential slot the failure is about, if it is about one: the key
    /// of [`CreateResourceRequest::credential_bindings`].
    pub slot: Option<String>,
    /// What went wrong, for a person to read. It may change between releases;
    /// decide by `reason`.
    #[cfg_attr(
        feature = "openapi",
        schema(example = "credential for slot `auth` needs a new login")
    )]
    pub message: String,
    /// Number of live worker processes that report the failure.
    pub workers: u32,
}

/// What has to happen before a failed resource can serve again.
///
/// More reasons may be added. One that this build does not know reads as
/// [`Unknown`](Self::Unknown), and [`ResourceFailure::message`] still says what
/// went wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ResourceFailureReason {
    /// A credential slot has no credential to use: none is bound, or the bound
    /// one was deleted or revoked. Choose another one.
    CredentialMissing,
    /// The bound credential needs a new login. The resource serves again after
    /// it; the resource itself does not change.
    CredentialLoginRequired,
    /// An operation on the bound credential has not finished. The resource
    /// serves again once it has. If the outcome of the operation is unknown, an
    /// administrator has to settle it.
    CredentialBusy,
    /// The bound credential cannot be used in its slot: it is of another type,
    /// lacks what the slot asks for, or its stored state was refused. Choose
    /// another one.
    CredentialUnusable,
    /// The kind refused the settings of the resource. Change them.
    SettingsRefused,
    /// Something that passes, such as a database that did not answer. The next
    /// execution that uses the resource tries again.
    Temporary,
    /// This installation cannot run the resource as it is set up, for example
    /// because the kind is not installed. Changing the resource does not help.
    Installation,
    /// The worker did not say why, or gave a reason this build does not know.
    #[serde(other)]
    Unknown,
}
