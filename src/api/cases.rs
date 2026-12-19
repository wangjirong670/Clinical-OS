use std::path::Path;
use std::sync::Arc;

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::engine::MergeBranchInput;
use crate::ledger::{MainCommitSummary, MergePreview, MergeProposalDraft, VerifyReport};
use crate::server::AppState;

use super::map_engine_error;

pub async fn list_cases(State(state): State<Arc<AppState>>) -> Response {
    match state.engine.list_cases() {
        Ok(cases) => Json(json!({ "ok": true, "cases": cases })).into_response(),
        Err(err) => map_engine_error(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct CreateCaseRequest {
    pub name: String,
}

pub async fn create_case(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateCaseRequest>,
) -> Response {
    match state.engine.create_case(&req.name) {
        Ok(case) => (StatusCode::CREATED, Json(json!({ "ok": true, "case": case }))).into_response(),
        Err(err) => map_engine_error(err),
    }
}

pub async fn get_case_detail(
    State(state): State<Arc<AppState>>,
    AxumPath(case_id): AxumPath<String>,
) -> Response {
    match state.engine.get_case_detail(&case_id, 50) {
        Ok(case) => Json(json!({ "ok": true, "case": case })).into_response(),
        Err(err) => map_engine_error(err),
    }
}

pub async fn get_case_timeline(
    State(state): State<Arc<AppState>>,
    AxumPath(case_id): AxumPath<String>,
) -> Response {
    let (_, repo) = match state.engine.find_case_repo(&case_id) {
        Ok(found) => found,
        Err(err) => return map_engine_error(err),
    };
    match repo.timeline() {
        Ok(entries) => Json(json!({
            "ok": true,
            "case_id": repo.case_id().to_string(),
            "entries": entries,
        }))
        .into_response(),
        Err(err) => map_engine_error(err.into()),
    }
}

pub async fn export_case_main(
    State(state): State<Arc<AppState>>,
    AxumPath(case_id): AxumPath<String>,
) -> Response {
    match state.engine.export_main_markdown(&case_id) {
        Ok(export) => Json(json!({
            "ok": true,
            "case_id": export.case_id,
            "file_count": export.file_count,
            "filename": export.filename,
            "markdown": export.markdown,
        }))
        .into_response(),
        Err(err) => map_engine_error(err),
    }
}

pub async fn delete_branch(
    State(state): State<Arc<AppState>>,
    AxumPath((case_id, branch)): AxumPath<(String, String)>,
) -> Response {
    match state.engine.delete_branch(&case_id, &branch) {
        Ok(deleted_branch) => Json(json!({
            "ok": true,
            "case_id": case_id,
            "branch": deleted_branch,
            "deleted": true,
        }))
        .into_response(),
        Err(err) => map_engine_error(err),
    }
}

pub async fn list_branches(
    State(state): State<Arc<AppState>>,
    AxumPath(case_id): AxumPath<String>,
) -> Response {
    match state.engine.list_branches(&case_id) {
        Ok(branches) => Json(json!({ "ok": true, "branches": branches })).into_response(),
        Err(err) => map_engine_error(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct CreateBranchRequest {
    pub name: String,
}

pub async fn create_branch(
    State(state): State<Arc<AppState>>,
    AxumPath(case_id): AxumPath<String>,
    Json(req): Json<CreateBranchRequest>,
) -> Response {
    match state.engine.create_branch(&case_id, &req.name) {
        Ok(branch) => (
            StatusCode::CREATED,
            Json(json!({ "ok": true, "branch": branch })),
        )
            .into_response(),
        Err(err) => map_engine_error(err),
    }
}

pub async fn get_branch_files(
    State(state): State<Arc<AppState>>,
    AxumPath((case_id, branch)): AxumPath<(String, String)>,
) -> Response {
    match state.engine.get_branch_files(&case_id, &branch) {
        Ok(snapshot) => {
            if snapshot.read_only {
                Json(json!({
                    "ok": true,
                    "branch": snapshot.branch,
                    "read_only": true,
                    "files": snapshot.files,
                    "proposal_draft": Value::Null,
                }))
                .into_response()
            } else {
                Json(json!({
                    "ok": true,
                    "branch": snapshot.branch,
                    "head_oid": snapshot.head_oid,
                    "read_only": false,
                    "files": snapshot.files,
                    "proposal_draft": snapshot.proposal_draft,
                }))
                .into_response()
            }
        }
        Err(err) => map_engine_error(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct WriteBranchFileRequest {
    pub path: String,
    pub content: Option<String>,
    #[serde(default)]
    pub delete: bool,
    #[serde(default)]
    pub message: Option<String>,
}

pub async fn write_branch_file(
    State(state): State<Arc<AppState>>,
    AxumPath((case_id, branch)): AxumPath<(String, String)>,
    Json(req): Json<WriteBranchFileRequest>,
) -> Response {
    match state.engine.write_branch_file(
        &case_id,
        &branch,
        &req.path,
        req.content,
        req.delete,
        req.message,
    ) {
        Ok(new_head_oid) => Json(json!({
            "ok": true,
            "branch": branch,
            "new_head_oid": new_head_oid,
        }))
        .into_response(),
        Err(err) => map_engine_error(err),
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct PreviewRequest {
    #[serde(default = "default_true")]
    pub run_verification: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Serialize)]
pub struct PreviewResponseDto {
    pub ok: bool,
    pub preview: MergePreview,
    pub report: Option<VerifyReport>,
    pub proposal_draft: Option<MergeProposalDraft>,
    pub main_history: Vec<MainCommitSummary>,
    pub default_confirmed_by: String,
    pub default_occurred_at: String,
}

pub async fn preview_branch_merge(
    State(state): State<Arc<AppState>>,
    AxumPath((case_id, branch)): AxumPath<(String, String)>,
    body: Option<Json<PreviewRequest>>,
) -> Response {
    let req = body.map(|b| b.0).unwrap_or_default();
    match state
        .engine
        .preview_branch(&case_id, &branch, req.run_verification)
    {
        Ok(p) => Json(PreviewResponseDto {
            ok: true,
            preview: p.preview,
            report: p.report,
            proposal_draft: p.proposal_draft,
            main_history: p.main_history,
            default_confirmed_by: p.default_confirmed_by,
            default_occurred_at: p.default_occurred_at,
        })
        .into_response(),
        Err(err) => map_engine_error(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct MergeBranchRequest {
    pub expected_branch_head: String,
    pub expected_main_head: String,
    pub kind: String,
    pub occurred_at: String,
    #[serde(default)]
    pub corrects_commit: Option<String>,
    pub subject: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub confirmed_by: Option<String>,
    #[serde(default)]
    pub session_ref: Option<String>,
    #[serde(default)]
    pub acknowledge_unverified: bool,
    #[serde(default = "default_true")]
    pub delete_branch: bool,
}

pub async fn confirm_and_merge_branch(
    State(state): State<Arc<AppState>>,
    AxumPath((case_id, branch)): AxumPath<(String, String)>,
    Json(req): Json<MergeBranchRequest>,
) -> Response {
    let input = MergeBranchInput {
        expected_branch_head: req.expected_branch_head,
        expected_main_head: req.expected_main_head,
        kind: req.kind,
        occurred_at: req.occurred_at,
        corrects_commit: req.corrects_commit,
        subject: req.subject,
        body: req.body,
        confirmed_by: req.confirmed_by,
        session_ref: req.session_ref,
        acknowledge_unverified: req.acknowledge_unverified,
        delete_branch: req.delete_branch,
    };
    match state
        .engine
        .confirm_and_merge_branch(&case_id, &branch, input)
    {
        Ok(outcome) => Json(json!({ "ok": true, "outcome": outcome })).into_response(),
        Err(err) => map_engine_error(err),
    }
}

pub async fn list_sources(State(state): State<Arc<AppState>>) -> Response {
    match state.engine.list_sources() {
        Ok(res) => Json(res).into_response(),
        Err(err) => map_engine_error(err),
    }
}

pub async fn list_source_mounts(State(state): State<Arc<AppState>>) -> Response {
    Json(json!({
        "ok": true,
        "mounts": state.engine.list_source_mounts(),
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct AddSourceMountRequest {
    pub path: String,
    #[serde(default)]
    pub alias: Option<String>,
}

pub async fn add_source_mount(
    State(state): State<Arc<AppState>>,
    Json(req): Json<AddSourceMountRequest>,
) -> Response {
    match state
        .engine
        .add_source_mount(Path::new(&req.path), req.alias.as_deref())
    {
        Ok(mount) => (
            StatusCode::CREATED,
            Json(json!({
                "ok": true,
                "mount": mount,
                "mounts": state.engine.list_source_mounts(),
            })),
        )
            .into_response(),
        Err(err) => map_engine_error(err),
    }
}

pub async fn remove_source_mount(
    State(state): State<Arc<AppState>>,
    AxumPath(alias): AxumPath<String>,
) -> Response {
    match state.engine.remove_source_mount(&alias) {
        Ok(removed_path) => Json(json!({
            "ok": true,
            "alias": alias,
            "removed_path": removed_path,
            "mounts": state.engine.list_source_mounts(),
        }))
        .into_response(),
        Err(err) => map_engine_error(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct SourceContextQuery {
    pub rel_path: String,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
}

pub async fn get_source_context(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SourceContextQuery>,
) -> Response {
    match state
        .engine
        .get_source_context(&q.rel_path, q.start_line, q.end_line)
    {
        Ok(res) => Json(json!({
            "ok": true,
            "rel_path": res.rel_path,
            "sha256": res.sha256,
            "encoding": res.encoding,
            "total_lines": res.total_lines,
            "start_line": res.start_line,
            "end_line": res.end_line,
            "lines": res.lines,
        }))
        .into_response(),
        Err(err) => map_engine_error(err),
    }
}
