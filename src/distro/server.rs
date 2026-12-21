use std::io::{self, Write};
use std::sync::Arc;

use axum::extract::{Query, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use luoyin_daemon::{
    DaemonConfig, DaemonState, LEDGER_ABI_VERSION, SESSION_ID_HEADER, build_router,
    is_allowed_local_origin,
};
use luoyin_runtime::Provider;
use serde::Deserialize;
use tokio::net::TcpListener;

use super::build_clinical_engine;
use super::doctor::collect_doctor_report;

#[derive(Debug, Default, Deserialize)]
struct DoctorQuery {
    ledger_id: Option<String>,
    branch: Option<String>,
    session_id: Option<String>,
}

async fn get_doctor_report(
    State(state): State<Arc<DaemonState>>,
    Query(query): Query<DoctorQuery>,
) -> impl IntoResponse {
    let report = collect_doctor_report(
        &state.engine,
        query.ledger_id.as_deref(),
        query.branch.as_deref(),
        query.session_id.as_deref(),
    )
    .await;
    (StatusCode::OK, Json(report))
}

async fn doctor_cors_preflight() -> impl IntoResponse {
    StatusCode::NO_CONTENT
}

/// Build the full Clinical-OS v1.0 Axum [`Router`]:
/// mounts every standard LuoYin `/api/*` syscall verbatim plus Clinical-OS `GET /api/doctor`.
pub fn build_clinical_router(state: Arc<DaemonState>) -> Router {
    let doctor_router = Router::new()
        .route(
            "/api/doctor",
            get(get_doctor_report).options(doctor_cors_preflight),
        )
        .layer(middleware::from_fn(clinical_local_cors))
        .with_state(Arc::clone(&state));

    build_router(state).merge(doctor_router)
}

/// Start the headless Clinical-OS v1.0 HTTP/SSE server (`serve --port 0` supported).
pub async fn run_clinical_serve(
    config: DaemonConfig,
    provider: Arc<dyn Provider>,
) -> Result<(), String> {
    let bind_addr = config.bind_addr()?;
    let engine = build_clinical_engine(config.clone(), provider);
    engine.reload_mcp().await;

    let listener = TcpListener::bind(bind_addr).await.map_err(|err| {
        if err.kind() == io::ErrorKind::AddrInUse {
            format!("监听地址 {bind_addr} 已被占用，请更换 --port 参数")
        } else {
            format!("绑定监听地址 {bind_addr} 失败: {err}")
        }
    })?;
    let actual_addr = listener
        .local_addr()
        .map_err(|err| format!("获取实际监听地址失败: {err}"))?;
    let startup_url = format!("http://{actual_addr}");

    let state = DaemonState::from_engine(Arc::clone(&engine));
    let router = build_clinical_router(state);

    println!("clinical-os listening on {startup_url}");
    let _ = io::stdout().flush();

    tracing::info!(
        url = %startup_url,
        distro_version = %env!("CARGO_PKG_VERSION"),
        kernel_abi = %LEDGER_ABI_VERSION,
        provider = %engine.current_provider().name(),
        model = %config.provider.model(),
        mcp_enabled = luoyin_runtime::MCP_ENABLED,
        "Clinical-OS v{} started",
        env!("CARGO_PKG_VERSION")
    );

    let serve_result = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await;

    engine.shutdown_mcp().await;
    serve_result.map_err(|err| format!("服务运行异常退出: {err}"))
}

async fn shutdown_signal() {
    if let Err(err) = tokio::signal::ctrl_c().await {
        tracing::warn!(error = %err, "failed to listen for ctrl_c shutdown signal");
    }
}

async fn clinical_local_cors(req: Request, next: Next) -> Response {
    let allowed_origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .filter(|origin| is_allowed_local_origin(origin))
        .and_then(|origin| HeaderValue::from_str(origin).ok());

    if req.method() == Method::OPTIONS {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        apply_cors_headers(&mut resp, allowed_origin.as_ref());
        return resp;
    }

    let mut resp = next.run(req).await;
    apply_cors_headers(&mut resp, allowed_origin.as_ref());
    resp
}

fn apply_cors_headers(resp: &mut Response, allowed_origin: Option<&HeaderValue>) {
    let headers = resp.headers_mut();
    headers.append(header::VARY, HeaderValue::from_static("Origin"));
    if let Some(origin) = allowed_origin {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, PUT, DELETE, OPTIONS"),
        );
        let allow_headers = format!("content-type, accept, {SESSION_ID_HEADER}");
        if let Ok(val) = HeaderValue::from_str(&allow_headers) {
            headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, val);
        }
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static(SESSION_ID_HEADER),
        );
    }
}
