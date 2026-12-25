//! Action, plugin and resource type catalog handlers

use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::{Path, State},
};
use nebula_action::{ActionDefinition, ActionFactory};
use nebula_core::{Dependencies, TenantContext};
use nebula_credential::CredentialSlotResolveError;
use nebula_engine::{
    ChosenCredentials, FormField, FormSourceError, LoaderResult, ResourceFactory, SelectOption,
    SourceRequest,
};

use crate::{
    domain::catalog::dto::{
        ActionDetailResponse, ActionSummary, ComponentFormResponse, CredentialSlotInfo,
        CredentialSlotsResponse, FormFieldsRequest, FormFieldsResponse, FormOption,
        FormOptionsRequest, FormOptionsResponse, ListActionsResponse, ListPluginsResponse,
        ListResourceTypesResponse, PluginDetailResponse, PluginSummary, ResourceSlotInfo,
        ResourceSlotsResponse, ResourceTypeSummary,
    },
    error::{ApiError, ApiResult, ProblemDetails, ValidationFieldError},
    extractors::ApiJson,
    middleware::tenancy::request_scope,
    state::AppState,
};

/// List all registered actions.
///
/// Returns key, name, and version for every action in the action registry.
/// Requires an [`ActionRegistry`](nebula_engine::ActionRegistry) to be
/// attached to [`AppState`] via [`AppState::with_action_registry`].
///
/// # Errors
///
/// Returns [`ApiError::ServiceUnavailable`] if no action registry is configured.
#[utoipa::path(
    get,
    path = "/actions",
    tag = "catalog",
    security(("bearer" = []), ("api_key" = [])),
    responses(
        (status = 200, description = "All registered actions.", body = ListActionsResponse),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to the catalog.", body = ProblemDetails),
        (status = 503, description = "Action registry is not configured on this instance.", body = ProblemDetails),
    ),
)]
pub async fn list_actions(State(state): State<AppState>) -> ApiResult<Json<ListActionsResponse>> {
    let registry = state
        .action_registry
        .as_ref()
        .ok_or_else(|| ApiError::ServiceUnavailable("Action registry not configured".into()))?;

    let actions: Vec<ActionSummary> = registry
        .keys()
        .into_iter()
        .map(|key| {
            let entry = registry.get_factory(&key);
            let name = entry.as_ref().map_or_else(
                || key.as_str().to_string(),
                |(meta, _)| meta.base().name().to_owned(),
            );
            let version = entry.map_or_else(
                || "1.0.0".to_string(),
                |(meta, _)| meta.base().version().to_string(),
            );
            ActionSummary {
                key: key.as_str().to_string(),
                name,
                version,
            }
        })
        .collect();

    Ok(Json(ListActionsResponse { actions }))
}

/// Get detail for a specific action by key.
///
/// Returns the action's metadata including description, version, and
/// isolation level.
///
/// # Errors
///
/// - [`ApiError::ServiceUnavailable`] if no action registry is configured.
/// - [`ApiError::NotFound`] if the action key is not registered.
#[utoipa::path(
    get,
    path = "/actions/{key}",
    tag = "catalog",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("key" = String, Path, description = "Action key (e.g. `http.request`)."),
    ),
    responses(
        (status = 200, description = "Action detail.", body = ActionDetailResponse),
        (status = 400, description = "Invalid action key.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to the catalog.", body = ProblemDetails),
        (status = 404, description = "Action key is not registered.", body = ProblemDetails),
        (status = 503, description = "Action registry is not configured on this instance.", body = ProblemDetails),
    ),
)]
pub async fn get_action(
    State(state): State<AppState>,
    Path(key): Path<String>,
) -> ApiResult<Json<ActionDetailResponse>> {
    let (meta, _) = registered_action(&state, &key)?;

    Ok(Json(ActionDetailResponse {
        key: meta.base().key().as_str().to_string(),
        name: meta.base().name().to_owned(),
        description: meta.base().description().to_owned(),
        version: meta.base().version().to_string(),
        // IsolationLevel does not implement Display; {:?} produces the variant name.
        isolation_level: format!("{:?}", meta.isolation_level()),
    }))
}

/// Get the form that edits an action's input.
///
/// # Errors
///
/// - [`ApiError::ServiceUnavailable`] if no action registry is configured.
/// - [`ApiError::NotFound`] if the action key is not registered.
#[utoipa::path(
    get,
    path = "/actions/{key}/form",
    tag = "catalog",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("key" = String, Path, description = "Action key (e.g. `http.request`)."),
    ),
    responses(
        (status = 200, description = "Action input form.", body = ComponentFormResponse),
        (status = 400, description = "Invalid action key.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to the catalog.", body = ProblemDetails),
        (status = 404, description = "Action key is not registered.", body = ProblemDetails),
        (status = 503, description = "Action registry is not configured on this instance.", body = ProblemDetails),
    ),
)]
pub async fn get_action_form(
    State(state): State<AppState>,
    Path(key): Path<String>,
) -> ApiResult<Json<ComponentFormResponse>> {
    let (meta, _) = registered_action(&state, &key)?;
    Ok(Json(ComponentFormResponse {
        version: Some(meta.base().version().to_string()),
        form: form_document(&key, meta.base().schema().form()),
        topology_form: None,
    }))
}

/// The latest registered version of one action.
fn registered_action(
    state: &AppState,
    key: &str,
) -> ApiResult<(Arc<ActionDefinition>, Arc<dyn ActionFactory>)> {
    let registry = state
        .action_registry
        .as_ref()
        .ok_or_else(|| ApiError::ServiceUnavailable("Action registry not configured".into()))?;

    let action_key = nebula_core::ActionKey::new(key)
        .map_err(|e| ApiError::validation_message(format!("Invalid action key: {e}")))?;

    registry
        .get_factory(&action_key)
        .ok_or_else(|| ApiError::NotFound(format!("Action '{key}' not found")))
}

/// The form document of a catalog entry.
///
/// An entry stays usable without one, so a failure is reported to operators and
/// published as an absent form instead of hiding the entry.
fn form_document<E: std::error::Error>(
    key: &str,
    form: Result<impl serde::Serialize, E>,
) -> Option<serde_json::Value> {
    let form = form
        .inspect_err(|error| tracing::warn!(%key, %error, "catalog entry has no form description"))
        .ok()?;
    serde_json::to_value(form)
        .inspect_err(|error| tracing::warn!(%key, %error, "form description failed to encode"))
        .ok()
}

const NO_RESOURCE_TYPES: &str = "Resource type registry not configured";

/// List the resource types this instance can create.
///
/// The list is the same allowlist that admits a resource's `kind` on create,
/// so every returned key is accepted there.
///
/// # Errors
///
/// - [`ApiError::ServiceUnavailable`] if no resource registry is configured.
/// - [`ApiError::Internal`] if an admitted definition is no longer available.
#[utoipa::path(
    get,
    path = "/resource-types",
    tag = "catalog",
    security(("bearer" = []), ("api_key" = [])),
    responses(
        (status = 200, description = "Resource types that can be created.", body = ListResourceTypesResponse),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to the catalog.", body = ProblemDetails),
        (status = 503, description = "Resource registry is not configured on this instance.", body = ProblemDetails),
    ),
)]
pub async fn list_resource_types(
    State(state): State<AppState>,
) -> ApiResult<Json<ListResourceTypesResponse>> {
    let registry = state
        .resource_registrars
        .as_ref()
        .ok_or_else(|| ApiError::ServiceUnavailable(NO_RESOURCE_TYPES.into()))?;
    let types = registry
        .kinds()
        .into_iter()
        .filter_map(|kind| Some((kind, registry.factory(kind)?)))
        .map(|(kind, factory)| {
            let definition = factory
                .definition()
                .map_err(|error| undefined_resource_type(kind, &error))?;
            Ok(ResourceTypeSummary {
                key: kind.to_owned(),
                name: definition.base().name().to_owned(),
                description: definition.base().description().to_owned(),
                version: definition.base().version().to_string(),
            })
        })
        .collect::<ApiResult<_>>()?;
    Ok(Json(ListResourceTypesResponse { types }))
}

/// Get the forms that edit a resource's `config` and `topology`.
///
/// # Errors
///
/// - [`ApiError::ServiceUnavailable`] if no resource registry is configured.
/// - [`ApiError::NotFound`] if the type is not registered.
/// - [`ApiError::Internal`] if an admitted definition is no longer available.
#[utoipa::path(
    get,
    path = "/resource-types/{key}/form",
    tag = "catalog",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("key" = String, Path, description = "Resource type key (e.g. `postgres.pool`)."),
    ),
    responses(
        (status = 200, description = "Resource type forms.", body = ComponentFormResponse),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to the catalog.", body = ProblemDetails),
        (status = 404, description = "Resource type is not registered.", body = ProblemDetails),
        (status = 503, description = "Resource registry is not configured on this instance.", body = ProblemDetails),
    ),
)]
#[expect(
    clippy::redundant_closure_for_method_calls,
    reason = "the method's type is not nameable here: nebula-schema is only a test-util dependency"
)]
pub async fn get_resource_type_form(
    State(state): State<AppState>,
    Path(key): Path<String>,
) -> ApiResult<Json<ComponentFormResponse>> {
    let factory = registered_resource_type(&state, &key)?;
    let base = factory
        .definition()
        .map_err(|error| undefined_resource_type(&key, &error))?
        .base();
    let topology = factory
        .topology_schema()
        .map_err(|error| undefined_resource_type(&key, &error))?;
    Ok(Json(ComponentFormResponse {
        version: None,
        // Stored configurations are activated as literal data.
        form: form_document(&key, base.schema().form().map(|form| form.literal_only())),
        topology_form: topology
            .and_then(|schema| form_document(&key, schema.form().map(|form| form.literal_only()))),
    }))
}

/// Get the credential slots of a resource type.
///
/// A form offers the credentials of each slot's type and submits the chosen
/// ones as `credential_bindings`, by the name of the slot. The rules are the
/// ones that creating and changing a resource apply.
///
/// # Errors
///
/// - [`ApiError::ServiceUnavailable`] if no resource registry is configured.
/// - [`ApiError::NotFound`] if the type is not registered.
#[utoipa::path(
    get,
    path = "/resource-types/{key}/credential-slots",
    tag = "catalog",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("key" = String, Path, description = "Resource type key (e.g. `postgres.pool`)."),
    ),
    responses(
        (status = 200, description = "Credentials that a resource of the type can be given.", body = CredentialSlotsResponse),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to the catalog.", body = ProblemDetails),
        (status = 404, description = "Resource type is not registered.", body = ProblemDetails),
        (status = 503, description = "Resource registry is not configured on this instance.", body = ProblemDetails),
    ),
)]
pub async fn get_resource_type_credential_slots(
    State(state): State<AppState>,
    Path(key): Path<String>,
) -> ApiResult<Json<CredentialSlotsResponse>> {
    let factory = registered_resource_type(&state, &key)?;
    Ok(Json(CredentialSlotsResponse {
        slots: credential_slots(factory.dependencies()),
        at_most_one: factory.takes_one_credential(),
    }))
}

fn credential_slots(dependencies: &Dependencies) -> Vec<CredentialSlotInfo> {
    dependencies
        .credential_slots()
        .map(|(slot, credential_key)| CredentialSlotInfo {
            name: slot.slot_key.to_owned(),
            credential_key: credential_key.as_str().to_owned(),
            required: slot.required,
            purpose: slot.purpose.map(str::to_owned),
        })
        .collect()
}

/// Get the credential slots of an action.
///
/// A form offers the credentials of each slot's type. The chosen ones go into the
/// `slot_bindings` of the workflow node, and into `credential_bindings` of a
/// request for the options or fields of this form.
///
/// # Errors
///
/// - [`ApiError::ServiceUnavailable`] if no action registry is configured.
/// - [`ApiError::NotFound`] if the action key is not registered.
#[utoipa::path(
    get,
    path = "/actions/{key}/credential-slots",
    tag = "catalog",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("key" = String, Path, description = "Action key (e.g. `http.request`)."),
    ),
    responses(
        (status = 200, description = "Credentials that a node with the action can be given.", body = CredentialSlotsResponse),
        (status = 400, description = "Invalid action key format.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to the catalog.", body = ProblemDetails),
        (status = 404, description = "Action key is not registered.", body = ProblemDetails),
        (status = 503, description = "Action registry is not configured on this instance.", body = ProblemDetails),
    ),
)]
pub async fn get_action_credential_slots(
    State(state): State<AppState>,
    Path(key): Path<String>,
) -> ApiResult<Json<CredentialSlotsResponse>> {
    let (_, factory) = registered_action(&state, &key)?;
    Ok(Json(CredentialSlotsResponse {
        slots: credential_slots(factory.dependencies()),
        at_most_one: false,
    }))
}

/// Get the resource slots of an action.
///
/// A form offers the resources of each slot's type. The chosen ones go into the
/// `slot_bindings` of the workflow node, by the name of the slot.
///
/// # Errors
///
/// - [`ApiError::ServiceUnavailable`] if no action registry is configured.
/// - [`ApiError::NotFound`] if the action key is not registered.
#[utoipa::path(
    get,
    path = "/actions/{key}/resource-slots",
    tag = "catalog",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("key" = String, Path, description = "Action key (e.g. `http.request`)."),
    ),
    responses(
        (status = 200, description = "Resources that a node with the action can be given.", body = ResourceSlotsResponse),
        (status = 400, description = "Invalid action key format.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to the catalog.", body = ProblemDetails),
        (status = 404, description = "Action key is not registered.", body = ProblemDetails),
        (status = 503, description = "Action registry is not configured on this instance.", body = ProblemDetails),
    ),
)]
pub async fn get_action_resource_slots(
    State(state): State<AppState>,
    Path(key): Path<String>,
) -> ApiResult<Json<ResourceSlotsResponse>> {
    let (_, factory) = registered_action(&state, &key)?;
    let slots = factory
        .dependencies()
        .resource_slots()
        .map(|(slot, kind)| ResourceSlotInfo {
            name: slot.slot_key.to_owned(),
            kind: kind.as_str().to_owned(),
            required: slot.required,
            purpose: slot.purpose.map(str::to_owned),
        })
        .collect();
    Ok(Json(ResourceSlotsResponse { slots }))
}

/// Load options for a field of an action's input form.
///
/// For a field whose form description names a `source`. The options are
/// suggestions: a value that is not among them is accepted when the action is
/// saved, because the list may be long, stale or filtered.
///
/// # Errors
///
/// - [`ApiError::NotFound`] if the action key is not registered.
/// - [`ApiError::Validation`] if the request does not fit the form, or the source
///   needs a credential and the request names none that it can use.
/// - [`ApiError::CredentialReauthRequired`] and the like if the credential cannot be
///   used now.
/// - [`ApiError::UpstreamError`] if the source failed or did not answer in time.
/// - [`ApiError::RateLimitExceeded`] if the workspace is loading too much.
#[utoipa::path(
    post,
    path = "/orgs/{org}/workspaces/{ws}/actions/{key}/options",
    tag = "workspaces.forms",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        ("key" = String, Path, description = "Action key (e.g. `http.request`)."),
    ),
    request_body = FormOptionsRequest,
    responses(
        (status = 200, description = "One page of options.", body = FormOptionsResponse),
        (status = 400, description = "Invalid action key, no field with a source at this address, values of another shape, or a credential that the source cannot use.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller cannot edit workflows in this workspace.", body = ProblemDetails),
        (status = 404, description = "Action key is not registered.", body = ProblemDetails),
        (status = 409, description = "The chosen credential needs a new login or is held by another operation.", body = ProblemDetails),
        (status = 429, description = "The workspace is already loading too many options.", body = ProblemDetails),
        (status = 502, description = "The option source failed or did not answer in time.", body = ProblemDetails),
        (status = 503, description = "Action registry is not configured on this instance, or the chosen credential cannot be opened now.", body = ProblemDetails),
    ),
)]
pub async fn load_action_options(
    State(state): State<AppState>,
    Extension(tenant): Extension<TenantContext>,
    Path((_org, _ws, key)): Path<(String, String, String)>,
    ApiJson(body): ApiJson<FormOptionsRequest>,
) -> ApiResult<Json<FormOptionsResponse>> {
    let scope = request_scope(&tenant)?;
    let (_, factory) = registered_action(&state, &key)?;
    let (credentials, request) = options_request(body);
    let page = state
        .form_sources
        .options_for_action(&scope, &*factory, &credentials, request)
        .await
        .map_err(source_error)?;
    Ok(Json(options_response(page)))
}

/// Load options for a field of a resource's `config` form.
///
/// Works as the options of an action's form do. The `topology` form has no
/// fields with a source.
///
/// # Errors
///
/// As [`load_action_options`], for the resource type registry.
#[utoipa::path(
    post,
    path = "/orgs/{org}/workspaces/{ws}/resource-types/{key}/options",
    tag = "workspaces.forms",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        ("key" = String, Path, description = "Resource type key (e.g. `postgres.pool`)."),
    ),
    request_body = FormOptionsRequest,
    responses(
        (status = 200, description = "One page of options.", body = FormOptionsResponse),
        (status = 400, description = "No field with a source at this address, values of another shape, or a credential that the source cannot use.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller cannot edit resources in this workspace.", body = ProblemDetails),
        (status = 404, description = "Resource type is not registered.", body = ProblemDetails),
        (status = 409, description = "The chosen credential needs a new login or is held by another operation.", body = ProblemDetails),
        (status = 429, description = "The workspace is already loading too many options.", body = ProblemDetails),
        (status = 502, description = "The option source failed or did not answer in time.", body = ProblemDetails),
        (status = 503, description = "Resource registry is not configured on this instance, or the chosen credential cannot be opened now.", body = ProblemDetails),
    ),
)]
pub async fn load_resource_type_options(
    State(state): State<AppState>,
    Extension(tenant): Extension<TenantContext>,
    Path((_org, _ws, key)): Path<(String, String, String)>,
    ApiJson(body): ApiJson<FormOptionsRequest>,
) -> ApiResult<Json<FormOptionsResponse>> {
    let scope = request_scope(&tenant)?;
    let factory = registered_resource_type(&state, &key)?;
    let (credentials, request) = options_request(body);
    let page = state
        .form_sources
        .options_for_resource(&scope, &**factory, &credentials, request)
        .await
        .map_err(source_error)?;
    Ok(Json(options_response(page)))
}

/// Load the fields of a dynamic record of an action's input form.
///
/// For a field of type `dynamic` whose form description names a `source`, such
/// as the columns of the table that the user has chosen.
///
/// # Errors
///
/// As [`load_action_options`].
#[utoipa::path(
    post,
    path = "/orgs/{org}/workspaces/{ws}/actions/{key}/fields",
    tag = "workspaces.forms",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        ("key" = String, Path, description = "Action key (e.g. `http.request`)."),
    ),
    request_body = FormFieldsRequest,
    responses(
        (status = 200, description = "The fields of the record.", body = FormFieldsResponse),
        (status = 400, description = "Invalid action key, no record with a source at this address, values of another shape, or a credential that the source cannot use.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller cannot edit workflows in this workspace.", body = ProblemDetails),
        (status = 404, description = "Action key is not registered.", body = ProblemDetails),
        (status = 409, description = "The chosen credential needs a new login or is held by another operation.", body = ProblemDetails),
        (status = 429, description = "The workspace is already loading too much.", body = ProblemDetails),
        (status = 502, description = "The source failed or did not answer in time.", body = ProblemDetails),
        (status = 503, description = "Action registry is not configured on this instance, or the chosen credential cannot be opened now.", body = ProblemDetails),
    ),
)]
pub async fn load_action_fields(
    State(state): State<AppState>,
    Extension(tenant): Extension<TenantContext>,
    Path((_org, _ws, key)): Path<(String, String, String)>,
    ApiJson(body): ApiJson<FormFieldsRequest>,
) -> ApiResult<Json<FormFieldsResponse>> {
    let scope = request_scope(&tenant)?;
    let (_, factory) = registered_action(&state, &key)?;
    let (credentials, request) = fields_request(body);
    let fields = state
        .form_sources
        .fields_for_action(&scope, &*factory, &credentials, request)
        .await
        .map_err(source_error)?;
    fields_response(&fields)
}

/// Load the fields of a dynamic record of a resource's `config` form.
///
/// Works as the fields of an action's form do.
///
/// # Errors
///
/// As [`load_action_options`], for the resource type registry.
#[utoipa::path(
    post,
    path = "/orgs/{org}/workspaces/{ws}/resource-types/{key}/fields",
    tag = "workspaces.forms",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("org" = String, Path, description = "Organisation slug or `org_<ULID>`."),
        ("ws" = String, Path, description = "Workspace slug or `ws_<ULID>`."),
        ("key" = String, Path, description = "Resource type key (e.g. `postgres.pool`)."),
    ),
    request_body = FormFieldsRequest,
    responses(
        (status = 200, description = "The fields of the record.", body = FormFieldsResponse),
        (status = 400, description = "No record with a source at this address, values of another shape, or a credential that the source cannot use.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller cannot edit resources in this workspace.", body = ProblemDetails),
        (status = 404, description = "Resource type is not registered.", body = ProblemDetails),
        (status = 409, description = "The chosen credential needs a new login or is held by another operation.", body = ProblemDetails),
        (status = 429, description = "The workspace is already loading too much.", body = ProblemDetails),
        (status = 502, description = "The source failed or did not answer in time.", body = ProblemDetails),
        (status = 503, description = "Resource registry is not configured on this instance, or the chosen credential cannot be opened now.", body = ProblemDetails),
    ),
)]
pub async fn load_resource_type_fields(
    State(state): State<AppState>,
    Extension(tenant): Extension<TenantContext>,
    Path((_org, _ws, key)): Path<(String, String, String)>,
    ApiJson(body): ApiJson<FormFieldsRequest>,
) -> ApiResult<Json<FormFieldsResponse>> {
    let scope = request_scope(&tenant)?;
    let factory = registered_resource_type(&state, &key)?;
    let (credentials, request) = fields_request(body);
    let fields = state
        .form_sources
        .fields_for_resource(&scope, &**factory, &credentials, request)
        .await
        .map_err(source_error)?;
    fields_response(&fields)
}

fn fields_request(body: FormFieldsRequest) -> (ChosenCredentials, SourceRequest) {
    let request = SourceRequest::new(body.field, body.values.into());
    (body.credential_bindings, request)
}

fn fields_response(fields: &[FormField]) -> ApiResult<Json<FormFieldsResponse>> {
    let fields = fields
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()
        .map_err(|error| ApiError::Internal(format!("form fields serialize: {error}")))?;
    Ok(Json(FormFieldsResponse { fields }))
}

fn options_request(body: FormOptionsRequest) -> (ChosenCredentials, SourceRequest) {
    let request = SourceRequest::new(body.field, body.values.into())
        .with_filter(body.filter)
        .with_cursor(body.cursor)
        .with_chosen(body.chosen);
    (body.credential_bindings, request)
}

fn options_response(page: LoaderResult<SelectOption>) -> FormOptionsResponse {
    FormOptionsResponse {
        options: page
            .items
            .into_iter()
            .map(|option| FormOption {
                value: option.value,
                label: option.label,
                description: option.description,
                disabled: option.disabled,
            })
            .collect(),
        next_cursor: page.next_cursor,
        total: page.total,
    }
}

fn source_error(error: FormSourceError) -> ApiError {
    match error {
        FormSourceError::Request(cause) => {
            let pointer = match cause.code() {
                "loader.too_many_chosen" => "/chosen".to_owned(),
                code if code.starts_with("field.") || code.starts_with("loader.") => {
                    "/field".to_owned()
                },
                _ => format!("/values{}", cause.path()),
            };
            ApiError::Validation {
                detail: "The request does not fit the form".to_owned(),
                errors: vec![ValidationFieldError::field(
                    cause.code(),
                    cause.message(),
                    pointer,
                )],
            }
        },
        FormSourceError::NoCredential { slot } => {
            binding_error(&slot, "credential.required", "Choose a credential first")
        },
        FormSourceError::Credential { slot, reason } => credential_error(&slot, &reason),
        FormSourceError::LimitedCredential { slot } => binding_error(
            &slot,
            "credential.limited",
            "The credential may only be sent to the hosts on its list, and this field does not say \
             where it sends it",
        ),
        FormSourceError::NoCredentialStore => {
            ApiError::ServiceUnavailable("Credential service not configured".into())
        },
        FormSourceError::Busy => ApiError::RateLimitExceeded,
        other => ApiError::UpstreamError(other.to_string()),
    }
}

/// A credential of another workspace and one that does not exist look the same.
fn credential_error(slot: &str, reason: &CredentialSlotResolveError) -> ApiError {
    match reason {
        CredentialSlotResolveError::NotFound => {
            binding_error(slot, "credential.not_found", "Credential not found")
        },
        CredentialSlotResolveError::Revoked => {
            binding_error(slot, "credential.revoked", "Credential is revoked")
        },
        CredentialSlotResolveError::WrongCredentialKey
        | CredentialSlotResolveError::MissingCapabilities => binding_error(
            slot,
            "credential.wrong_type",
            "The slot takes a credential of another type",
        ),
        CredentialSlotResolveError::ReauthRequired => ApiError::CredentialReauthRequired,
        CredentialSlotResolveError::StoredStateRefused(_) => ApiError::CredentialStateRefused,
        CredentialSlotResolveError::OperationBlocked { operation } => {
            ApiError::CredentialOperationBlocked {
                operation: operation.as_str(),
            }
        },
        CredentialSlotResolveError::RefreshInFlight { .. }
        | CredentialSlotResolveError::Unavailable
        | CredentialSlotResolveError::Cancelled => ApiError::ServiceUnavailable(reason.to_string()),
        _ => ApiError::Internal(reason.to_string()),
    }
}

fn binding_error(slot: &str, code: &str, message: &str) -> ApiError {
    ApiError::Validation {
        detail: "The form source cannot use the credential".to_owned(),
        errors: vec![ValidationFieldError::field(
            code,
            message,
            format!("/credential_bindings/{slot}"),
        )],
    }
}

fn registered_resource_type<'s>(
    state: &'s AppState,
    key: &str,
) -> ApiResult<&'s Arc<dyn ResourceFactory>> {
    state
        .resource_registrars
        .as_ref()
        .ok_or_else(|| ApiError::ServiceUnavailable(NO_RESOURCE_TYPES.into()))?
        .factory(key)
        .ok_or_else(|| ApiError::NotFound(format!("Resource type '{key}' not found")))
}

/// Registration already admitted the definition, so this is a server fault.
fn undefined_resource_type(kind: &str, error: &impl std::error::Error) -> ApiError {
    tracing::error!(%kind, %error, "registered resource type has no definition");
    ApiError::Internal(format!("resource type '{kind}' has no definition"))
}

/// List all registered plugins.
///
/// Returns key, name, and version for every plugin in the plugin registry.
/// Requires a [`PluginRegistry`](nebula_plugin::PluginRegistry) to be attached
/// to [`AppState`] via [`AppState::with_plugin_registry`].
///
/// # Errors
///
/// Returns [`ApiError::ServiceUnavailable`] if no plugin registry is configured.
#[utoipa::path(
    get,
    path = "/plugins",
    tag = "catalog",
    security(("bearer" = []), ("api_key" = [])),
    responses(
        (status = 200, description = "All registered plugins.", body = ListPluginsResponse),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to the catalog.", body = ProblemDetails),
        (status = 503, description = "Plugin registry is not configured on this instance.", body = ProblemDetails),
    ),
)]
pub async fn list_plugins(State(state): State<AppState>) -> ApiResult<Json<ListPluginsResponse>> {
    let registry_lock = state
        .plugin_registry
        .as_ref()
        .ok_or_else(|| ApiError::ServiceUnavailable("Plugin registry not configured".into()))?;

    let registry = registry_lock.read().await;

    let plugins: Vec<PluginSummary> = registry
        .iter()
        .map(|(key, resolved)| {
            let manifest = resolved.manifest();
            PluginSummary {
                key: key.as_str().to_string(),
                name: manifest.name().to_string(),
                version: resolved.version().to_string(),
            }
        })
        .collect();

    Ok(Json(ListPluginsResponse { plugins }))
}

/// Get detail for a specific plugin by key.
///
/// Returns plugin metadata including description, group, tags, and available
/// version numbers.
///
/// # Errors
///
/// - [`ApiError::ServiceUnavailable`] if no plugin registry is configured.
/// - [`ApiError::NotFound`] if the plugin key is not registered.
#[utoipa::path(
    get,
    path = "/plugins/{key}",
    tag = "catalog",
    security(("bearer" = []), ("api_key" = [])),
    params(
        ("key" = String, Path, description = "Plugin key (e.g. `slack`)."),
    ),
    responses(
        (status = 200, description = "Plugin detail.", body = PluginDetailResponse),
        (status = 400, description = "Invalid plugin key.", body = ProblemDetails),
        (status = 401, description = "Authentication required.", body = ProblemDetails),
        (status = 403, description = "Caller does not have access to the catalog.", body = ProblemDetails),
        (status = 404, description = "Plugin key is not registered.", body = ProblemDetails),
        (status = 503, description = "Plugin registry is not configured on this instance.", body = ProblemDetails),
    ),
)]
pub async fn get_plugin(
    State(state): State<AppState>,
    Path(key): Path<String>,
) -> ApiResult<Json<PluginDetailResponse>> {
    let registry_lock = state
        .plugin_registry
        .as_ref()
        .ok_or_else(|| ApiError::ServiceUnavailable("Plugin registry not configured".into()))?;

    let plugin_key: nebula_core::PluginKey = key
        .parse()
        .map_err(|e| ApiError::validation_message(format!("Invalid plugin key: {e}")))?;

    let registry = registry_lock.read().await;

    let resolved = registry
        .get(&plugin_key)
        .ok_or_else(|| ApiError::NotFound(format!("Plugin '{key}' not found")))?;

    let manifest = resolved.manifest();

    Ok(Json(PluginDetailResponse {
        key: manifest.key().as_str().to_string(),
        name: manifest.name().to_string(),
        description: manifest.description().to_string(),
        version: resolved.version().to_string(),
        group: manifest.group().to_vec(),
        tags: manifest.tags().to_vec(),
        icon_url: manifest.icon().as_url().map(str::to_string),
        author: manifest.author().map(str::to_string),
        license: manifest.license().map(str::to_string),
    }))
}
