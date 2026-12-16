use std::sync::Arc;

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::attachments::{mime_for_ext, AttachmentError, AttachmentStore};
use crate::protocol::AttachmentRef;
use crate::server::AppState;

use super::{api_error, attachment_store};

#[derive(Debug, Deserialize, Default)]
pub struct UploadAttachmentQuery {
    #[serde(default)]
    pub filename: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct UploadAttachmentResponse {
    #[serde(flatten)]
    pub attachment: AttachmentRef,
    pub url: String,
}

/// Uploads a raw binary attachment (`POST /api/attachments?filename=...`) into `<data_dir>/attachments/`.
pub async fn upload_attachment(
    State(state): State<Arc<AppState>>,
    Query(q): Query<UploadAttachmentQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let store = match attachment_store(&state) {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let filename = q.filename.as_deref().unwrap_or("attachment");

    match store.save(filename, content_type, &body) {
        Ok(att) => {
            let url = format!("/api/attachments/{}", att.id);
            (
                StatusCode::OK,
                Json(UploadAttachmentResponse {
                    attachment: att,
                    url,
                }),
            )
                .into_response()
        }
        Err(AttachmentError::TooLarge { .. }) => api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            Some("attachment_too_large"),
            AttachmentError::TooLarge {
                max: crate::attachments::MAX_ATTACHMENT_BYTES,
                actual: body.len(),
            }
            .to_string(),
        ),
        Err(
            err @ (AttachmentError::EmptyFile
            | AttachmentError::InvalidId(_)
            | AttachmentError::InvalidRelativePath(_)),
        ) => api_error(StatusCode::BAD_REQUEST, Some("invalid_attachment"), err.to_string()),
        Err(AttachmentError::NotFound(msg)) => {
            api_error(StatusCode::NOT_FOUND, Some("attachment_not_found"), msg)
        }
        Err(AttachmentError::Io(msg)) => {
            api_error(StatusCode::INTERNAL_SERVER_ERROR, Some("io_error"), msg)
        }
    }
}

/// Serves an out-of-repo attachment (`GET /api/attachments/{id}`).
pub async fn get_attachment(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let store = match attachment_store(&state) {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let (_, ext) = match AttachmentStore::validate_file_id(&id) {
        Ok(parts) => parts,
        Err(err) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                Some("invalid_attachment_id"),
                err.to_string(),
            )
        }
    };
    let mime = mime_for_ext(ext);

    match store.read_bytes(&id) {
        Ok(bytes) => (StatusCode::OK, [(header::CONTENT_TYPE, mime)], bytes).into_response(),
        Err(AttachmentError::NotFound(_)) => api_error(
            StatusCode::NOT_FOUND,
            Some("attachment_not_found"),
            format!("附件 '{id}' 不存在"),
        ),
        Err(AttachmentError::InvalidId(bad)) => api_error(
            StatusCode::BAD_REQUEST,
            Some("invalid_attachment_id"),
            format!("非法的附件 ID '{bad}'"),
        ),
        Err(err) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            Some("io_error"),
            err.to_string(),
        ),
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct CreateFolderRequest {
    #[serde(default)]
    pub name: Option<String>,
}

/// Creates a folder upload batch (`POST /api/attachments/folders`) under `<data_dir>/attachments/folders/dir-<uuid>/`.
pub async fn create_attachment_folder(
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Response {
    let store = match attachment_store(&state) {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let name = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<CreateFolderRequest>(&body) {
            Ok(req) => req.name,
            Err(err) => {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    Some("invalid_json"),
                    format!("请求 JSON 解析失败: {err}"),
                )
            }
        }
    };
    match store.create_folder(name.as_deref().unwrap_or("folder")) {
        Ok(session) => (StatusCode::OK, Json(session)).into_response(),
        Err(err) => map_attachment_error(err, 0),
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct UploadFolderFileQuery {
    #[serde(default)]
    pub rel_path: Option<String>,
}

/// Uploads a single file into a folder upload batch (`POST /api/attachments/folders/{folder_id}/files?rel_path=...`).
pub async fn upload_folder_file(
    State(state): State<Arc<AppState>>,
    AxumPath(folder_id): AxumPath<String>,
    Query(q): Query<UploadFolderFileQuery>,
    body: Bytes,
) -> Response {
    let store = match attachment_store(&state) {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let Some(rel_path) = q.rel_path.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            Some("missing_rel_path"),
            "缺少 rel_path 查询参数",
        );
    };
    match store.save_folder_file(&folder_id, rel_path, &body) {
        Ok(saved) => (StatusCode::OK, Json(saved)).into_response(),
        Err(err) => map_attachment_error(err, body.len()),
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct FinalizeFolderRequest {
    #[serde(default)]
    pub name: Option<String>,
}

/// Finalizes a folder upload batch (`POST /api/attachments/folders/{folder_id}/finalize`) and returns its `AttachmentRef`.
pub async fn finalize_attachment_folder(
    State(state): State<Arc<AppState>>,
    AxumPath(folder_id): AxumPath<String>,
    body: Bytes,
) -> Response {
    let store = match attachment_store(&state) {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let name_hint = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<FinalizeFolderRequest>(&body) {
            Ok(req) => req.name,
            Err(err) => {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    Some("invalid_json"),
                    format!("请求 JSON 解析失败: {err}"),
                )
            }
        }
    };
    match store.describe_folder(&folder_id, name_hint.as_deref()) {
        Ok(att) => (StatusCode::OK, Json(att)).into_response(),
        Err(err) => map_attachment_error(err, 0),
    }
}

fn map_attachment_error(err: AttachmentError, actual_bytes: usize) -> Response {
    match err {
        AttachmentError::TooLarge { max, actual } => api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            Some("attachment_too_large"),
            AttachmentError::TooLarge {
                max,
                actual: actual.max(actual_bytes),
            }
            .to_string(),
        ),
        err @ (AttachmentError::EmptyFile
        | AttachmentError::InvalidId(_)
        | AttachmentError::InvalidRelativePath(_)) => {
            api_error(StatusCode::BAD_REQUEST, Some("invalid_attachment"), err.to_string())
        }
        AttachmentError::NotFound(msg) => {
            api_error(StatusCode::NOT_FOUND, Some("attachment_not_found"), msg)
        }
        AttachmentError::Io(msg) => api_error(StatusCode::INTERNAL_SERVER_ERROR, Some("io_error"), msg),
    }
}
