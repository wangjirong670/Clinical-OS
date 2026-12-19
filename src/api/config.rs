use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

pub use crate::engine::{
    ClinicianInstructionsView, DeleteProviderProfileResult, DoctorReport, ProviderConfigView,
    ProviderProbeInput, ProviderProfileView, ProviderProfilesListView,
    UpdateClinicianInstructionsResult, UpdateProviderConfigInput, UpsertProviderProfileInput,
    UpsertProviderProfileResult,
};
use crate::server::AppState;

use super::map_engine_error;

#[derive(Debug, Default, Deserialize)]
pub struct SessionScopeQuery {
    #[serde(default)]
    pub case_id: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
}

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

pub async fn list_provider_profiles(
    State(state): State<Arc<AppState>>,
) -> Json<ProviderProfilesListView> {
    Json(state.engine.list_provider_profiles())
}

pub async fn upsert_provider_profile(
    State(state): State<Arc<AppState>>,
    Path(profile_id): Path<String>,
    Json(req): Json<UpsertProviderProfileInput>,
) -> Response {
    match state.engine.upsert_provider_profile(&profile_id, req) {
        Ok(res) => Json(res).into_response(),
        Err(err) => map_engine_error(err),
    }
}

pub async fn activate_provider_profile(
    State(state): State<Arc<AppState>>,
    Path(profile_id): Path<String>,
) -> Response {
    match state.engine.activate_provider_profile(&profile_id) {
        Ok(view) => Json(view).into_response(),
        Err(err) => map_engine_error(err),
    }
}

pub async fn delete_provider_profile(
    State(state): State<Arc<AppState>>,
    Path(profile_id): Path<String>,
) -> Response {
    match state.engine.delete_provider_profile(&profile_id) {
        Ok(res) => Json(res).into_response(),
        Err(err) => map_engine_error(err),
    }
}

pub async fn get_doctor_report(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SessionScopeQuery>,
) -> Json<DoctorReport> {
    let report = state
        .engine
        .collect_doctor_report(
            q.case_id.as_deref(),
            q.branch.as_deref(),
            q.session_id.as_deref(),
        )
        .await;
    Json(report)
}

pub async fn get_clinician_instructions(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SessionScopeQuery>,
) -> Json<ClinicianInstructionsView> {
    Json(state.engine.read_clinician_instructions(
        q.case_id.as_deref(),
        q.branch.as_deref(),
        q.session_id.as_deref(),
    ))
}

#[derive(Debug, Deserialize)]
pub struct UpdateClinicianInstructionsRequest {
    pub content: String,
}

pub async fn update_clinician_instructions(
    State(state): State<Arc<AppState>>,
    Json(req): Json<UpdateClinicianInstructionsRequest>,
) -> Response {
    match state.engine.write_clinician_instructions(&req.content) {
        Ok(res) => Json(json!({
            "ok": true,
            "path": res.path,
            "exists": res.exists,
            "cleared": res.cleared,
            "bytes": res.bytes,
            "requires_new_session": res.requires_new_session,
        }))
        .into_response(),
        Err(err) => map_engine_error(err),
    }
}

pub async fn reload_mcp(State(state): State<Arc<AppState>>) -> Response {
    state.engine.reload_mcp().await;
    Json(json!({
        "ok": true,
        "mcp": state.engine.mcp_summary(),
    }))
    .into_response()
}
