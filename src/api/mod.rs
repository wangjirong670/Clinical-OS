pub mod attachments;
pub mod cases;
pub mod config;
pub mod sessions;

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;
use serde_json::json;

use crate::attachments::AttachmentStore;
pub use crate::engine::{build_thin_runtime_system_prompt_with_plugins, EngineError, WorkspaceStatus};
use crate::ledger::LedgerError;
use crate::server::AppState;

#[derive(Debug, Serialize)]
pub struct ApiErrorBody {
    pub ok: bool,
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
}

pub fn api_error(status: StatusCode, code: Option<&'static str>, msg: impl Into<String>) -> Response {
    (
        status,
        Json(ApiErrorBody {
            ok: false,
            error: msg.into(),
            code,
        }),
    )
        .into_response()
}

pub(crate) fn map_engine_error(err: EngineError) -> Response {
    match &err {
        EngineError::Ledger(LedgerError::VerificationFailed(report)) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "ok": false,
                "code": "verification_failed_blocked",
                "error": format!("红灯阻断（FAIL）：确定性校验存在错误，禁止合入 main（{}）", report.summary_trailer()),
                "report": report,
            })),
        )
            .into_response(),
        EngineError::Ledger(LedgerError::UnverifiedRequiresAcknowledgement(report)) => (
            StatusCode::PRECONDITION_REQUIRED,
            Json(json!({
                "ok": false,
                "code": "unverified_requires_ack",
                "error": format!("黄灯告警（UNVERIFIED）：{}，需显式勾选知情确认（acknowledge_unverified=true）后方可强合", report.summary_trailer()),
                "report": report,
            })),
        )
            .into_response(),
        _ => {
            let (status, _, code) = err.classify();
            api_error(status, Some(code), err.to_string())
        }
    }
}

pub fn attachment_store(state: &AppState) -> Result<AttachmentStore, Response> {
    state.engine.attachment_store().map_err(|err| match err {
        EngineError::DataDirNotConfigured => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            Some("data_dir_not_configured"),
            "未配置 --data-dir 数据目录，无法保存或读取附件",
        ),
        other => map_engine_error(other),
    })
}

pub async fn workspace_status(State(state): State<Arc<AppState>>) -> Json<WorkspaceStatus> {
    Json(state.engine.workspace_status())
}
