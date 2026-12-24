//! Action, plugin and resource type catalog routes.

use utoipa_axum::{router::OpenApiRouter, routes};

use super::handler;
use crate::state::AppState;

/// Action, plugin and resource type catalog routes.
pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(handler::list_actions))
        .routes(routes!(handler::get_action))
        .routes(routes!(handler::get_action_form))
        .routes(routes!(handler::get_action_credential_slots))
        .routes(routes!(handler::get_action_resource_slots))
        .routes(routes!(handler::list_plugins))
        .routes(routes!(handler::get_plugin))
        .routes(routes!(handler::list_resource_types))
        .routes(routes!(handler::get_resource_type_form))
        .routes(routes!(handler::get_resource_type_credential_slots))
}
