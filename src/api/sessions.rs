use std::sync::Arc;

use axum::extract::{Path as AxumPath, Query, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

pub use crate::engine::reconstruct_chat_history_from_records;
use crate::server::AppState;

use super::map_engine_error;

#[derive(Debug, Deserialize, Default)]
pub struct SessionListQuery {
    pub case_id: Option<String>,
    pub branch: Option<String>,
}

pub async fn list_sessions(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SessionListQuery>,
) -> Response {
    match state.engine.list_sessions(q.case_id.as_deref(), q.branch.as_deref()) {
        Ok(sessions) => Json(json!({ "ok": true, "sessions": sessions })).into_response(),
        Err(err) => map_engine_error(err),
    }
}

pub async fn get_session_transcript(
    State(state): State<Arc<AppState>>,
    AxumPath(session_id): AxumPath<String>,
    Query(q): Query<SessionListQuery>,
) -> Response {
    match state
        .engine
        .load_session_transcript(q.case_id.as_deref(), q.branch.as_deref(), &session_id)
    {
        Ok(loaded) => Json(json!({
            "ok": true,
            "session_id": session_id,
            "records": loaded.records,
            "parse_errors": loaded.parse_errors,
        }))
        .into_response(),
        Err(err) => map_engine_error(err),
    }
}

/// Restore a saved JSONL session into active in-memory chat history so the user can seamlessly continue chatting.
pub async fn restore_session_transcript(
    State(state): State<Arc<AppState>>,
    AxumPath(session_id): AxumPath<String>,
    Query(q): Query<SessionListQuery>,
) -> Response {
    match state
        .engine
        .restore_session(q.case_id.as_deref(), q.branch.as_deref(), &session_id)
    {
        Ok(res) => Json(json!({
            "ok": true,
            "session_id": res.session_id,
            "records": res.loaded.records,
            "parse_errors": res.loaded.parse_errors,
        }))
        .into_response(),
        Err(err) => map_engine_error(err),
    }
}

/// Delete an out-of-repo JSONL session transcript and clear its in-memory slot.
pub async fn delete_session(
    State(state): State<Arc<AppState>>,
    AxumPath(session_id): AxumPath<String>,
    Query(q): Query<SessionListQuery>,
) -> Response {
    match state
        .engine
        .delete_session(q.case_id.as_deref(), q.branch.as_deref(), &session_id)
    {
        Ok(()) => Json(json!({
            "ok": true,
            "session_id": session_id,
            "deleted": true,
        }))
        .into_response(),
        Err(err) => map_engine_error(err),
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct CompactSessionRequest {
    #[serde(default)]
    pub case_id: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub instruction: Option<String>,
}

/// Explicitly compacts older conversation turns into an in-memory derived summary
/// and appends a `CompactionEvent` to the out-of-repo JSONL transcript (never deleting originals).
pub async fn compact_session(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CompactSessionRequest>,
) -> Response {
    match state
        .engine
        .compact_session(
            req.case_id.as_deref(),
            req.branch.as_deref(),
            req.session_id.as_deref(),
            req.instruction.as_deref(),
        )
        .await
    {
        Ok(res) => Json(json!({
            "ok": true,
            "compacted": res.compacted,
            "epoch": res.epoch,
            "folded_messages": res.folded_messages,
            "kept_messages": res.kept_messages,
            "summary": res.summary,
            "message": res.message,
        }))
        .into_response(),
        Err(err) => map_engine_error(err),
    }
}
