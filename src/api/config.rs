use std::sync::Arc;

use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::Json;

pub use crate::engine::{ProviderConfigView, ProviderProbeInput, UpdateProviderConfigInput};
use crate::server::AppState;

use super::map_engine_error;

pub async fn get_provider_config(State(state): State<Arc<AppState>>) -> Json<ProviderConfigView> {
    Json(state.engine.get_provider_config_view())
}

pub async fn probe_provider_models(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ProviderProbeInput>,
) -> Response {
    let result = state.engine.probe_provider_models(req).await;
    Json(result).into_response()
}

pub async fn update_provider_config(
    State(state): State<Arc<AppState>>,
    Json(req): Json<UpdateProviderConfigInput>,
) -> Response {
    match state.engine.update_provider_config(req) {
        Ok(view) => Json(view).into_response(),
        Err(err) => map_engine_error(err),
    }
}
