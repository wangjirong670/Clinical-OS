use std::convert::Infallible;
use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures::stream;
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::api;
use crate::attachments::MAX_ATTACHMENT_BYTES;
use crate::config::AppConfig;
use crate::engine::{ChatAttachmentRefInput, ChatTurnInput, ClinicalEngine};
use crate::protocol::{ChatMessage, HealthResponse, ResetResponse, StreamEvent};
use crate::provider::Provider;

/// Shared HTTP/SSE adapter wrapping the transport-agnostic [`ClinicalEngine`].
pub struct AppState {
    pub engine: Arc<ClinicalEngine>,
}

impl AppState {
    /// Creates a new shared [`AppState`] backed by a fresh [`ClinicalEngine`].
    pub fn new(config: AppConfig, provider: Arc<dyn Provider>) -> Arc<Self> {
        Arc::new(Self {
            engine: ClinicalEngine::new(config, provider),
        })
    }

    /// Creates a new [`AppState`] wrapping an existing [`ClinicalEngine`].
    pub fn from_engine(engine: Arc<ClinicalEngine>) -> Arc<Self> {
        Arc::new(Self { engine })
    }

    /// Returns a cloned snapshot of the active runtime configuration.
    pub fn current_config(&self) -> AppConfig {
        self.engine.current_config()
    }

    /// Returns the currently active LLM provider handle.
    pub fn current_provider(&self) -> Arc<dyn Provider> {
        self.engine.current_provider()
    }

    /// Atomically hot-swaps the active runtime configuration and provider handle.
    pub fn update_provider(&self, config: AppConfig, provider: Arc<dyn Provider>) {
        self.engine.update_provider(config, provider);
    }

    /// Returns a cloned snapshot of the default in-memory conversation history (v0.1 direct mode).
    pub fn history_snapshot(&self) -> Vec<ChatMessage> {
        self.engine.history_snapshot()
    }

    /// Returns a cloned snapshot of a specific `(case_id, branch, session_id)` conversation history.
    pub fn session_history_snapshot(
        &self,
        case_id: Option<&str>,
        branch: Option<&str>,
        session_id: &str,
    ) -> Vec<ChatMessage> {
        self.engine.session_history_snapshot(case_id, branch, session_id)
    }

    /// Returns `true` if any generation turn currently holds an active-turn slot.
    pub fn is_turn_active(&self) -> bool {
        self.engine.is_turn_active()
    }

    /// Returns the monotonic session epoch of the default slot (incremented on `/api/reset`).
    pub fn session_epoch(&self) -> u64 {
        self.engine.session_epoch()
    }
}

/// RAII guard owned inside the SSE response stream (#20).
///
/// Dropping the HTTP response (e.g. client abort / clicking Stop) immediately cancels
/// the upstream provider token and releases `active_turn` without waiting for task unwinding.
struct StreamDropGuard {
    engine: Arc<ClinicalEngine>,
    session_key: String,
    turn_id: u64,
    cancel: CancellationToken,
    terminal_seen: bool,
}

impl Drop for StreamDropGuard {
    fn drop(&mut self) {
        if !self.terminal_seen {
            self.cancel.cancel();
            self.engine.release_turn(&self.session_key, self.turn_id);
        }
    }
}

/// Builds the Axum router exposing the pure JSON/SSE `/api/*` backend endpoints.
pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/workspace/status", get(api::workspace_status))
        .route("/api/doctor", get(api::config::get_doctor_report))
        .route(
            "/api/clinician",
            get(api::config::get_clinician_instructions)
                .put(api::config::update_clinician_instructions),
        )
        .route("/api/mcp/reload", post(api::config::reload_mcp))
        .route(
            "/api/provider/config",
            get(api::config::get_provider_config).post(api::config::update_provider_config),
        )
        .route("/api/provider/probe", post(api::config::probe_provider_models))
        .route(
            "/api/provider/profiles",
            get(api::config::list_provider_profiles),
        )
        .route(
            "/api/provider/profiles/{profile_id}",
            axum::routing::put(api::config::upsert_provider_profile)
                .delete(api::config::delete_provider_profile),
        )
        .route(
            "/api/provider/profiles/{profile_id}/activate",
            post(api::config::activate_provider_profile),
        )
        .route("/api/chat", post(chat))
        .route("/api/reset", post(reset))
        .route("/api/cases", get(api::cases::list_cases).post(api::cases::create_case))
        .route("/api/cases/{case_id}", get(api::cases::get_case_detail))
        .route("/api/cases/{case_id}/timeline", get(api::cases::get_case_timeline))
        .route("/api/cases/{case_id}/export", get(api::cases::export_case_main))
        .route(
            "/api/cases/{case_id}/branches",
            get(api::cases::list_branches).post(api::cases::create_branch),
        )
        .route(
            "/api/cases/{case_id}/branches/{branch}",
            delete(api::cases::delete_branch),
        )
        .route(
            "/api/cases/{case_id}/branches/{branch}/files",
            get(api::cases::get_branch_files).post(api::cases::write_branch_file),
        )
        .route(
            "/api/cases/{case_id}/branches/{branch}/preview",
            post(api::cases::preview_branch_merge),
        )
        .route(
            "/api/cases/{case_id}/branches/{branch}/merge",
            post(api::cases::confirm_and_merge_branch),
        )
        .route("/api/sources", get(api::cases::list_sources))
        .route(
            "/api/sources/mounts",
            get(api::cases::list_source_mounts).post(api::cases::add_source_mount),
        )
        .route(
            "/api/sources/mounts/{alias}",
            delete(api::cases::remove_source_mount),
        )
        .route("/api/sources/context", get(api::cases::get_source_context))
        .route("/api/sessions", get(api::sessions::list_sessions))
        .route(
            "/api/sessions/{session_id}",
            get(api::sessions::get_session_transcript).delete(api::sessions::delete_session),
        )
        .route(
            "/api/sessions/{session_id}/restore",
            post(api::sessions::restore_session_transcript),
        )
        .route("/api/sessions/compact", post(api::sessions::compact_session))
        .route(
            "/api/attachments",
            post(api::attachments::upload_attachment).layer(DefaultBodyLimit::max(MAX_ATTACHMENT_BYTES)),
        )
        .route("/api/attachments/{id}", get(api::attachments::get_attachment))
        .route(
            "/api/attachments/folders",
            post(api::attachments::create_attachment_folder),
        )
        .route(
            "/api/attachments/folders/{folder_id}/files",
            post(api::attachments::upload_folder_file).layer(DefaultBodyLimit::max(MAX_ATTACHMENT_BYTES)),
        )
        .route(
            "/api/attachments/folders/{folder_id}/finalize",
            post(api::attachments::finalize_attachment_folder),
        )
        .layer(middleware::from_fn(local_cors_middleware))
        .with_state(state)
}

/// Strictly allows loopback dev servers and Tauri webview origins; never returns `*`.
pub(crate) fn is_allowed_local_origin(origin: &str) -> bool {
    let Ok(parsed) = url::Url::parse(origin) else {
        return false;
    };
    match parsed.scheme() {
        "tauri" => parsed.host_str() == Some("localhost"),
        "http" | "https" => matches!(
            parsed.host_str(),
            Some("localhost" | "127.0.0.1" | "[::1]" | "tauri.localhost")
        ),
        _ => false,
    }
}

async fn local_cors_middleware(req: Request, next: Next) -> Response {
    let allowed_origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .filter(|origin| is_allowed_local_origin(origin))
        .and_then(|origin| HeaderValue::from_str(origin).ok());

    if req.method() == Method::OPTIONS {
        if let Some(origin_hdr) = allowed_origin {
            let mut resp = StatusCode::NO_CONTENT.into_response();
            let headers = resp.headers_mut();
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin_hdr);
            headers.append(header::VARY, HeaderValue::from_static("Origin"));
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, POST, PUT, DELETE, OPTIONS"),
            );
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("content-type, authorization"),
            );
            headers.insert(
                header::ACCESS_CONTROL_MAX_AGE,
                HeaderValue::from_static("600"),
            );
            return resp;
        }
    }

    let mut resp = next.run(req).await;
    if let Some(origin_hdr) = allowed_origin {
        let headers = resp.headers_mut();
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin_hdr);
        headers.append(header::VARY, HeaderValue::from_static("Origin"));
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("x-clinical-session-id"),
        );
    }
    resp
}

async fn health(State(state): State<Arc<AppState>>) -> Json<HealthResponse> {
    let cfg = state.current_config();
    let provider = state.current_provider();
    let active_profile_id = cfg
        .effective_active_provider_profile()
        .map(str::to_string);
    Json(HealthResponse {
        ok: true,
        provider: provider.name().to_string(),
        model: cfg.model,
        base_url: cfg.base_url,
        model_display_name: cfg.model_display_name,
        context_window_tokens: cfg.context_window_tokens,
        auto_compact_percent: cfg.auto_compact_percent,
        input_modalities: cfg.input_modalities,
        reasoning_effort: cfg.reasoning_effort,
        active_profile_id,
    })
}

#[derive(Debug, Deserialize, Default)]
struct ResetRequest {
    #[serde(default)]
    case_id: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
}

async fn reset(
    State(state): State<Arc<AppState>>,
    body: Option<Json<ResetRequest>>,
) -> Json<ResetResponse> {
    let req = body.map(|b| b.0).unwrap_or_default();
    state.engine.reset_session(req.case_id.as_deref(), req.branch.as_deref(), req.session_id.as_deref());
    Json(ResetResponse { ok: true })
}

#[derive(Debug, Deserialize, Default)]
struct ChatAttachmentInput {
    id: String,
    #[serde(default)]
    filename: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatTurnRequest {
    #[serde(default)]
    message: String,
    #[serde(default)]
    case_id: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    enable_tools: Option<bool>,
    #[serde(default)]
    attachments: Vec<ChatAttachmentInput>,
    #[serde(default)]
    reasoning_effort: Option<crate::config::ReasoningEffort>,
}

async fn chat(State(state): State<Arc<AppState>>, Json(req): Json<ChatTurnRequest>) -> Response {
    let input = ChatTurnInput {
        message: req.message,
        case_id: req.case_id,
        branch: req.branch,
        session_id: req.session_id,
        enable_tools: req.enable_tools,
        attachments: req
            .attachments
            .into_iter()
            .map(|a| ChatAttachmentRefInput {
                id: a.id,
                filename: a.filename,
            })
            .collect(),
        reasoning_effort: req.reasoning_effort,
    };

    let started = match state.engine.start_chat_turn(input) {
        Ok(s) => s,
        Err(err) => return api::map_engine_error(err),
    };

    let stream = build_sse_stream(
        Arc::clone(&state.engine),
        started.session_key,
        started.turn_id,
        started.cancel,
        started.rx,
    );
    let mut response = Sse::new(stream).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response.headers_mut().insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    if !started.session_id.is_empty() {
        if let Ok(val) = HeaderValue::from_str(&started.session_id) {
            response
                .headers_mut()
                .insert(HeaderName::from_static("x-clinical-session-id"), val);
        }
    }
    response
}

struct ChatSseState {
    cancel: CancellationToken,
    rx: mpsc::Receiver<StreamEvent>,
    finished: bool,
    drop_guard: StreamDropGuard,
}

fn build_sse_stream(
    engine: Arc<ClinicalEngine>,
    session_key: String,
    turn_id: u64,
    cancel: CancellationToken,
    rx: mpsc::Receiver<StreamEvent>,
) -> impl futures::Stream<Item = Result<Event, Infallible>> + Send + 'static {
    let init = ChatSseState {
        cancel: cancel.clone(),
        rx,
        finished: false,
        drop_guard: StreamDropGuard {
            engine,
            session_key,
            turn_id,
            cancel,
            terminal_seen: false,
        },
    };

    stream::unfold(init, |mut st| async move {
        if st.finished {
            return None;
        }

        let ev = tokio::select! {
            biased;
            _ = st.cancel.cancelled() => return None,
            maybe_ev = st.rx.recv() => match maybe_ev {
                Some(ev) => ev,
                None => StreamEvent::Error {
                    message: "响应流在未收到 Done/Error/Interrupted 终结事件前意外关闭"
                        .to_string(),
                },
            }
        };

        // Secondary post-select check (#21): drop any buffered event that raced with cancel.
        if st.cancel.is_cancelled() {
            return None;
        }

        if ev.is_terminal() {
            st.finished = true;
            st.drop_guard.terminal_seen = true;
        }

        let json = match serde_json::to_string(&ev) {
            Ok(payload) => payload,
            Err(err) => {
                tracing::error!(error = %err, "failed to serialize StreamEvent");
                return None;
            }
        };

        Some((Ok::<Event, Infallible>(Event::default().data(json)), st))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use crate::config::{AppConfig, ProviderKind};
    use crate::engine::DEFAULT_SESSION_KEY;
    use crate::protocol::{ChatRequest, FinishReason, Role};
    use futures::future::BoxFuture;
    use futures::StreamExt;
    use std::collections::VecDeque;
    use std::net::SocketAddr;
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio::sync::{oneshot, Notify};

    fn test_config() -> AppConfig {
        AppConfig {
            port: 0,
            provider: ProviderKind::Mock,
            base_url: "http://127.0.0.1:8080/v1".to_string(),
            model: "qwen4-35b-a3b-compact".to_string(),
            api_key_env: "OPENAI_API_KEY".to_string(),
            api_key: None,
            idle_timeout: Duration::from_secs(120),
            ..AppConfig::default()
        }
    }

    type ScriptHandler =
        Box<dyn FnMut(Vec<ChatMessage>, mpsc::Sender<StreamEvent>, CancellationToken) -> BoxFuture<'static, ()> + Send>;

    struct ScriptedProvider {
        scripts: Mutex<VecDeque<ScriptHandler>>,
        recorded_messages: Mutex<Vec<Vec<ChatMessage>>>,
    }

    impl ScriptedProvider {
        fn new(scripts: Vec<ScriptHandler>) -> Arc<Self> {
            Arc::new(Self {
                scripts: Mutex::new(VecDeque::from(scripts)),
                recorded_messages: Mutex::new(Vec::new()),
            })
        }

        fn recorded(&self) -> Vec<Vec<ChatMessage>> {
            self.recorded_messages.lock().unwrap().clone()
        }
    }

    impl Provider for ScriptedProvider {
        fn name(&self) -> &'static str {
            "scripted-mock"
        }

        fn stream_chat<'a>(
            &'a self,
            messages: Vec<ChatMessage>,
            tx: mpsc::Sender<StreamEvent>,
            cancel: CancellationToken,
        ) -> BoxFuture<'a, ()> {
            self.recorded_messages.lock().unwrap().push(messages.clone());
            let handler = self
                .scripts
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected extra turn in ScriptedProvider");
            let mut handler = handler;
            handler(messages, tx, cancel)
        }
    }

    async fn spawn_test_server(state: Arc<AppState>) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral loopback port");
        let addr = listener.local_addr().unwrap();
        let router = build_router(state);
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (addr, handle)
    }

    fn test_http_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build loopback reqwest client")
    }

    fn parse_sse_events(body: &str) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        for frame in body.split("\n\n") {
            let trimmed = frame.trim();
            if trimmed.is_empty() {
                continue;
            }
            for line in trimmed.lines() {
                if let Some(data) = line.strip_prefix("data:") {
                    let json_str = data.trim();
                    if !json_str.is_empty() {
                        events.push(
                            serde_json::from_str::<StreamEvent>(json_str)
                                .expect("valid StreamEvent JSON"),
                        );
                    }
                }
            }
        }
        events
    }

    #[tokio::test]
    async fn health_and_index_return_expected_payloads_and_headers() {
        let provider = ScriptedProvider::new(vec![]);
        let state = AppState::new(test_config(), provider);
        let (addr, server_task) = spawn_test_server(state).await;
        let client = test_http_client();

        let index_res = client
            .get(format!("http://{addr}/"))
            .send()
            .await
            .expect("GET /");
        assert_eq!(index_res.status(), StatusCode::NOT_FOUND);

        let asset_res = client
            .get(format!("http://{addr}/assets/app.js"))
            .send()
            .await
            .expect("GET /assets/app.js");
        assert_eq!(asset_res.status(), StatusCode::NOT_FOUND);

        let health_res = client
            .get(format!("http://{addr}/api/health"))
            .send()
            .await
            .expect("GET /api/health");
        assert_eq!(health_res.status(), StatusCode::OK);
        let health: HealthResponse = health_res.json().await.unwrap();
        assert_eq!(
            health,
            HealthResponse {
                ok: true,
                provider: "scripted-mock".to_string(),
                model: "qwen4-35b-a3b-compact".to_string(),
                base_url: "http://127.0.0.1:8080/v1".to_string(),
                model_display_name: None,
                context_window_tokens: None,
                auto_compact_percent: 80,
                input_modalities: Vec::new(),
                reasoning_effort: None,
                active_profile_id: None,
            }
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn chat_rejects_empty_message_with_400_and_keeps_session_unlocked() {
        let provider = ScriptedProvider::new(vec![]);
        let state = AppState::new(test_config(), provider);
        let (addr, server_task) = spawn_test_server(Arc::clone(&state)).await;
        let client = test_http_client();

        let res = client
            .post(format!("http://{addr}/api/chat"))
            .json(&ChatRequest {
                message: "  \n\t ".to_string(),
            })
            .send()
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let body: serde_json::Value = res.json().await.unwrap();
        assert_eq!(body["ok"], false);
        assert_eq!(body["code"], "empty_message");
        assert!(!state.is_turn_active());
        assert!(state.history_snapshot().is_empty());

        server_task.abort();
    }

    #[tokio::test]
    async fn done_commits_only_formal_content_and_excludes_reasoning_across_turns() {
        let provider = ScriptedProvider::new(vec![
            Box::new(|_msgs, tx, _cancel| {
                Box::pin(async move {
                    let _ = tx
                        .send(StreamEvent::ReasoningDelta {
                            text: "内部思考草稿：先排查心梗".into(),
                        })
                        .await;
                    let _ = tx
                        .send(StreamEvent::ContentDelta {
                            text: "建议先做".into(),
                        })
                        .await;
                    let _ = tx
                        .send(StreamEvent::ContentDelta {
                            text: "心电图检查。".into(),
                        })
                        .await;
                    let _ = tx
                        .send(StreamEvent::Done {
                            finish_reason: FinishReason::Stop,
                        })
                        .await;
                })
            }),
            Box::new(|_msgs, tx, _cancel| {
                Box::pin(async move {
                    let _ = tx
                        .send(StreamEvent::ContentDelta {
                            text: "第二轮回复".into(),
                        })
                        .await;
                    let _ = tx
                        .send(StreamEvent::Done {
                            finish_reason: FinishReason::Length,
                        })
                        .await;
                })
            }),
        ]);

        let state = AppState::new(test_config(), Arc::clone(&provider) as Arc<dyn Provider>);
        let (addr, server_task) = spawn_test_server(Arc::clone(&state)).await;
        let client = test_http_client();

        let res1 = client
            .post(format!("http://{addr}/api/chat"))
            .json(&ChatRequest {
                message: "胸痛两小时".to_string(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(res1.status(), StatusCode::OK);
        assert_eq!(
            res1.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
        assert_eq!(
            res1.headers()
                .get("x-accel-buffering")
                .and_then(|v| v.to_str().ok()),
            Some("no")
        );

        let body1 = res1.text().await.unwrap();
        let events1 = parse_sse_events(&body1);
        assert_eq!(
            events1,
            vec![
                StreamEvent::ReasoningDelta {
                    text: "内部思考草稿：先排查心梗".into(),
                },
                StreamEvent::ContentDelta {
                    text: "建议先做".into(),
                },
                StreamEvent::ContentDelta {
                    text: "心电图检查。".into(),
                },
                StreamEvent::Done {
                    finish_reason: FinishReason::Stop,
                },
            ]
        );
        assert_eq!(
            state.history_snapshot(),
            vec![
                ChatMessage::user("胸痛两小时"),
                ChatMessage::assistant("建议先做心电图检查。"),
            ]
        );
        assert!(!state.is_turn_active());

        let res2 = client
            .post(format!("http://{addr}/api/chat"))
            .json(&ChatRequest {
                message: "还需要查肌钙蛋白吗？".to_string(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(res2.status(), StatusCode::OK);
        let body2 = res2.text().await.unwrap();
        let events2 = parse_sse_events(&body2);
        assert_eq!(
            events2.last(),
            Some(&StreamEvent::Done {
                finish_reason: FinishReason::Length,
            })
        );

        let recorded = provider.recorded();
        assert_eq!(recorded.len(), 2);
        assert_eq!(
            recorded[1],
            vec![
                ChatMessage::user("胸痛两小时"),
                ChatMessage::assistant("建议先做心电图检查。"),
                ChatMessage::user("还需要查肌钙蛋白吗？"),
            ]
        );
        assert!(recorded[1]
            .iter()
            .all(|m| !m.content.contains("内部思考草稿") && m.role != Role::System));

        server_task.abort();
    }

    #[tokio::test]
    async fn error_and_interrupted_preserve_prior_history_and_unlock_next_turn() {
        let provider = ScriptedProvider::new(vec![
            Box::new(|_msgs, tx, _cancel| {
                Box::pin(async move {
                    let _ = tx
                        .send(StreamEvent::ContentDelta {
                            text: "基线回答".into(),
                        })
                        .await;
                    let _ = tx
                        .send(StreamEvent::Done {
                            finish_reason: FinishReason::Stop,
                        })
                        .await;
                })
            }),
            Box::new(|_msgs, tx, _cancel| {
                Box::pin(async move {
                    let _ = tx
                        .send(StreamEvent::ContentDelta {
                            text: "半截内容".into(),
                        })
                        .await;
                    let _ = tx
                        .send(StreamEvent::Interrupted {
                            reason: "上游断流".into(),
                        })
                        .await;
                })
            }),
            Box::new(|_msgs, tx, _cancel| {
                Box::pin(async move {
                    let _ = tx
                        .send(StreamEvent::Error {
                            message: "upstream 502".into(),
                        })
                        .await;
                })
            }),
            Box::new(|_msgs, tx, _cancel| {
                Box::pin(async move {
                    let _ = tx
                        .send(StreamEvent::ContentDelta {
                            text: "恢复成功".into(),
                        })
                        .await;
                    let _ = tx
                        .send(StreamEvent::Done {
                            finish_reason: FinishReason::Stop,
                        })
                        .await;
                })
            }),
        ]);

        let state = AppState::new(test_config(), Arc::clone(&provider) as Arc<dyn Provider>);
        let (addr, server_task) = spawn_test_server(Arc::clone(&state)).await;
        let client = test_http_client();

        // Turn 1: Done
        let r1 = client
            .post(format!("http://{addr}/api/chat"))
            .json(&ChatRequest {
                message: "q1".into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
        let _ = r1.text().await.unwrap();

        // Turn 2: Interrupted
        let r2 = client
            .post(format!("http://{addr}/api/chat"))
            .json(&ChatRequest {
                message: "q2".into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::OK);
        let ev2 = parse_sse_events(&r2.text().await.unwrap());
        assert!(matches!(ev2.last(), Some(StreamEvent::Interrupted { .. })));
        assert_eq!(
            state.history_snapshot(),
            vec![ChatMessage::user("q1"), ChatMessage::assistant("基线回答")]
        );
        assert!(!state.is_turn_active());

        // Turn 3: Error
        let r3 = client
            .post(format!("http://{addr}/api/chat"))
            .json(&ChatRequest {
                message: "q3".into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(r3.status(), StatusCode::OK);
        let ev3 = parse_sse_events(&r3.text().await.unwrap());
        assert!(matches!(ev3.last(), Some(StreamEvent::Error { .. })));
        assert_eq!(
            state.history_snapshot(),
            vec![ChatMessage::user("q1"), ChatMessage::assistant("基线回答")]
        );
        assert!(!state.is_turn_active());

        // Turn 4: Subsequent turn succeeds cleanly
        let r4 = client
            .post(format!("http://{addr}/api/chat"))
            .json(&ChatRequest {
                message: "q4".into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(r4.status(), StatusCode::OK);
        let _ = r4.text().await.unwrap();
        assert_eq!(
            state.history_snapshot(),
            vec![
                ChatMessage::user("q1"),
                ChatMessage::assistant("基线回答"),
                ChatMessage::user("q4"),
                ChatMessage::assistant("恢复成功"),
            ]
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn turn_guard_unlocks_on_provider_panic_and_early_return() {
        let provider = ScriptedProvider::new(vec![
            Box::new(|_msgs, _tx, _cancel| {
                Box::pin(async move {
                    panic!("simulated provider panic");
                })
            }),
            Box::new(|_msgs, _tx, _cancel| {
                Box::pin(async move {
                    // Returns early without emitting a terminal event.
                })
            }),
            Box::new(|_msgs, tx, _cancel| {
                Box::pin(async move {
                    let _ = tx
                        .send(StreamEvent::ContentDelta { text: "ok".into() })
                        .await;
                    let _ = tx
                        .send(StreamEvent::Done {
                            finish_reason: FinishReason::Stop,
                        })
                        .await;
                })
            }),
        ]);

        let state = AppState::new(test_config(), provider);
        let (addr, server_task) = spawn_test_server(Arc::clone(&state)).await;
        let client = test_http_client();

        let r1 = client
            .post(format!("http://{addr}/api/chat"))
            .json(&ChatRequest {
                message: "panic turn".into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
        let _ = r1.text().await.unwrap();
        assert!(!state.is_turn_active());

        let r2 = client
            .post(format!("http://{addr}/api/chat"))
            .json(&ChatRequest {
                message: "silent exit".into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::OK);
        let _ = r2.text().await.unwrap();
        assert!(!state.is_turn_active());

        let r3 = client
            .post(format!("http://{addr}/api/chat"))
            .json(&ChatRequest {
                message: "after panic".into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(r3.status(), StatusCode::OK);
        let ev3 = parse_sse_events(&r3.text().await.unwrap());
        assert_eq!(
            ev3.last(),
            Some(&StreamEvent::Done {
                finish_reason: FinishReason::Stop
            })
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn concurrent_chat_returns_409_conflict_while_turn_is_active() {
        let started = Arc::new(Notify::new());
        let started_clone = Arc::clone(&started);
        let release = Arc::new(Notify::new());
        let release_clone = Arc::clone(&release);

        let provider = ScriptedProvider::new(vec![Box::new(move |_msgs, tx, _cancel| {
            let started = Arc::clone(&started_clone);
            let release = Arc::clone(&release_clone);
            Box::pin(async move {
                let _ = tx
                    .send(StreamEvent::ContentDelta {
                        text: "first".into(),
                    })
                    .await;
                started.notify_one();
                release.notified().await;
                let _ = tx
                    .send(StreamEvent::Done {
                        finish_reason: FinishReason::Stop,
                    })
                    .await;
            })
        })]);

        let state = AppState::new(test_config(), provider);
        let (addr, server_task) = spawn_test_server(Arc::clone(&state)).await;
        let client = test_http_client();

        let c1 = client.clone();
        let req1 = tokio::spawn(async move {
            let r = c1
                .post(format!("http://{addr}/api/chat"))
                .json(&ChatRequest {
                    message: "turn 1".into(),
                })
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
            r.text().await.unwrap()
        });

        started.notified().await;

        let r2 = client
            .post(format!("http://{addr}/api/chat"))
            .json(&ChatRequest {
                message: "turn 2".into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::CONFLICT);
        let err: serde_json::Value = r2.json().await.unwrap();
        assert_eq!(err["ok"], false);
        assert_eq!(err["code"], "active_turn_conflict");

        release.notify_one();
        let _ = req1.await.unwrap();
        assert!(!state.is_turn_active());

        server_task.abort();
    }

    #[tokio::test]
    async fn stream_drop_guard_cancels_provider_and_unlocks_immediately_on_abort() {
        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
        let cancel_tx = Arc::new(Mutex::new(Some(cancel_tx)));

        let provider = ScriptedProvider::new(vec![
            Box::new(move |_msgs, tx, cancel| {
                let cancel_tx = Arc::clone(&cancel_tx);
                Box::pin(async move {
                    let _ = tx
                        .send(StreamEvent::ContentDelta {
                            text: "chunk-1".into(),
                        })
                        .await;
                    cancel.cancelled().await;
                    if let Some(done_tx) = cancel_tx.lock().unwrap().take() {
                        let _ = done_tx.send(());
                    }
                })
            }),
            Box::new(|_msgs, tx, _cancel| {
                Box::pin(async move {
                    let _ = tx
                        .send(StreamEvent::ContentDelta {
                            text: "new-turn".into(),
                        })
                        .await;
                    let _ = tx
                        .send(StreamEvent::Done {
                            finish_reason: FinishReason::Stop,
                        })
                        .await;
                })
            }),
        ]);

        let state = AppState::new(test_config(), provider);
        let (addr, server_task) = spawn_test_server(Arc::clone(&state)).await;
        let client = test_http_client();

        let mut res = client
            .post(format!("http://{addr}/api/chat"))
            .json(&ChatRequest {
                message: "slow turn".into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        // Read first SSE chunk then immediately abort HTTP response by dropping it.
        let first_chunk = res.chunk().await.unwrap().expect("first SSE chunk");
        assert!(!first_chunk.is_empty());
        drop(res);

        // StreamDropGuard must trigger provider cancellation promptly.
        tokio::time::timeout(Duration::from_secs(2), cancel_rx)
            .await
            .expect("provider cancelled promptly after client abort")
            .expect("cancel signal received");

        // Wait briefly for server task to process TCP close and drop SSE body.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while state.is_turn_active() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!state.is_turn_active());
        assert!(state.history_snapshot().is_empty());

        // Next turn can start immediately without 409.
        let res2 = client
            .post(format!("http://{addr}/api/chat"))
            .json(&ChatRequest {
                message: "next".into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(res2.status(), StatusCode::OK);
        let ev2 = parse_sse_events(&res2.text().await.unwrap());
        assert_eq!(
            ev2.last(),
            Some(&StreamEvent::Done {
                finish_reason: FinishReason::Stop
            })
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn post_cancel_buffered_deltas_are_suppressed() {
        let provider = ScriptedProvider::new(vec![]);
        let state = AppState::new(test_config(), provider);
        let cancel = CancellationToken::new();
        let (tx, rx) = mpsc::channel::<StreamEvent>(16);

        // Pre-buffer multiple events before the stream is polled.
        tx.send(StreamEvent::ContentDelta {
            text: "before".into(),
        })
        .await
        .unwrap();
        tx.send(StreamEvent::ContentDelta {
            text: "stale-after-cancel".into(),
        })
        .await
        .unwrap();
        tx.send(StreamEvent::Done {
            finish_reason: FinishReason::Stop,
        })
        .await
        .unwrap();

        let mut stream = Box::pin(build_sse_stream(
            Arc::clone(&state.engine),
            DEFAULT_SESSION_KEY.to_string(),
            1,
            cancel.clone(),
            rx,
        ));

        // Poll first event before cancelling.
        let first = stream.next().await.expect("first event").unwrap();
        drop(first);

        // Cancel while buffered stale delta & Done are still sitting in `rx`.
        cancel.cancel();

        // Neither the buffered delta nor the buffered Done may be emitted.
        assert!(stream.next().await.is_none());
        assert!(state.history_snapshot().is_empty());
    }

    #[tokio::test]
    async fn reset_cancels_active_turn_increments_epoch_and_blocks_stale_history() {
        let started = Arc::new(Notify::new());
        let started_clone = Arc::clone(&started);
        let (cancelled_tx, cancelled_rx) = oneshot::channel::<()>();
        let cancelled_tx = Arc::new(Mutex::new(Some(cancelled_tx)));

        let provider = ScriptedProvider::new(vec![Box::new(move |_msgs, tx, cancel| {
            let started = Arc::clone(&started_clone);
            let cancelled_tx = Arc::clone(&cancelled_tx);
            Box::pin(async move {
                let _ = tx
                    .send(StreamEvent::ContentDelta {
                        text: "stale".into(),
                    })
                    .await;
                started.notify_one();
                cancel.cancelled().await;
                if let Some(ch) = cancelled_tx.lock().unwrap().take() {
                    let _ = ch.send(());
                }
            })
        })]);

        let state = AppState::new(test_config(), provider);
        let (addr, server_task) = spawn_test_server(Arc::clone(&state)).await;
        let client = test_http_client();

        let c1 = client.clone();
        let chat_task = tokio::spawn(async move {
            let res = c1
                .post(format!("http://{addr}/api/chat"))
                .json(&ChatRequest {
                    message: "old turn".into(),
                })
                .send()
                .await
                .unwrap();
            let _ = res.text().await;
        });

        started.notified().await;
        assert_eq!(state.session_epoch(), 0);

        let reset_res = client
            .post(format!("http://{addr}/api/reset"))
            .send()
            .await
            .unwrap();
        assert_eq!(reset_res.status(), StatusCode::OK);
        let reset_body: ResetResponse = reset_res.json().await.unwrap();
        assert_eq!(reset_body, ResetResponse { ok: true });
        assert_eq!(state.session_epoch(), 1);
        assert!(!state.is_turn_active());

        tokio::time::timeout(Duration::from_secs(2), cancelled_rx)
            .await
            .expect("active turn cancelled by /api/reset")
            .expect("cancel signal");
        let _ = chat_task.await;
        assert!(state.history_snapshot().is_empty());

        // Direct epoch-mismatch guard test: even if a turn were not marked cancelled,
        // a stale epoch cannot commit into history.
        state.engine.commit_agent_history_and_release(
            DEFAULT_SESSION_KEY,
            999,
            0, // stale epoch
            vec![
                ChatMessage::user("stale user"),
                ChatMessage::assistant("stale assistant"),
            ],
            None,
        );
        assert!(state.history_snapshot().is_empty());

        server_task.abort();
    }

    #[tokio::test]
    async fn v02_sessions_are_isolated_per_case_and_session_id() {
        let provider = ScriptedProvider::new(vec![
            Box::new(|_messages, tx, _cancel| {
                Box::pin(async move {
                    let _ = tx.send(StreamEvent::ContentDelta { text: "reply-A".into() }).await;
                    let _ = tx.send(StreamEvent::Done { finish_reason: FinishReason::Stop }).await;
                })
            }),
            Box::new(|messages, tx, _cancel| {
                Box::pin(async move {
                    // Session B must NOT see Session A's history.
                    let saw_a = messages.iter().any(|m| m.content.contains("patient-A"));
                    let reply = if saw_a { "LEAKED" } else { "reply-B" };
                    let _ = tx.send(StreamEvent::ContentDelta { text: reply.into() }).await;
                    let _ = tx.send(StreamEvent::Done { finish_reason: FinishReason::Stop }).await;
                })
            }),
        ]);

        let state = AppState::new(test_config(), provider);
        let (addr, server_task) = spawn_test_server(Arc::clone(&state)).await;
        let client = test_http_client();

        let res_a = client
            .post(format!("http://{addr}/api/chat"))
            .json(&serde_json::json!({
                "message": "patient-A symptom",
                "session_id": "sess-a",
                "enable_tools": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res_a.status(), StatusCode::OK);
        let _ = res_a.text().await.unwrap();

        let res_b = client
            .post(format!("http://{addr}/api/chat"))
            .json(&serde_json::json!({
                "message": "patient-B symptom",
                "session_id": "sess-b",
                "enable_tools": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res_b.status(), StatusCode::OK);
        let body_b = res_b.text().await.unwrap();
        assert!(body_b.contains("reply-B"), "unexpected body_b: {body_b}");
        assert!(!body_b.contains("LEAKED"));

        // Resetting sess-a must NOT wipe sess-b.
        let reset_res = client
            .post(format!("http://{addr}/api/reset"))
            .json(&serde_json::json!({ "session_id": "sess-a" }))
            .send()
            .await
            .unwrap();
        assert_eq!(reset_res.status(), StatusCode::OK);

        assert!(state.session_history_snapshot(None, None, "sess-a").is_empty());
        assert!(!state.session_history_snapshot(None, None, "sess-b").is_empty());

        server_task.abort();
    }

    #[tokio::test]
    async fn clinician_instructions_snapshot_is_frozen_per_session_until_reset() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "clinical_os_clinician_snap_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let instructions_path = tmp_dir.join("CLINICIAN.md");
        std::fs::write(&instructions_path, "偏好1：剂量统一用 mg/d").unwrap();

        let provider = ScriptedProvider::new(vec![
            Box::new(|_messages, tx, _cancel| {
                Box::pin(async move {
                    let _ = tx.send(StreamEvent::ContentDelta { text: "t1".into() }).await;
                    let _ = tx.send(StreamEvent::Done { finish_reason: FinishReason::Stop }).await;
                })
            }),
            Box::new(|_messages, tx, _cancel| {
                Box::pin(async move {
                    let _ = tx.send(StreamEvent::ContentDelta { text: "t2".into() }).await;
                    let _ = tx.send(StreamEvent::Done { finish_reason: FinishReason::Stop }).await;
                })
            }),
            Box::new(|_messages, tx, _cancel| {
                Box::pin(async move {
                    let _ = tx.send(StreamEvent::ContentDelta { text: "t3".into() }).await;
                    let _ = tx.send(StreamEvent::Done { finish_reason: FinishReason::Stop }).await;
                })
            }),
        ]);
        let provider_ref = Arc::clone(&provider);
        let mut cfg = test_config();
        cfg.data_dir = Some(tmp_dir.clone());
        let state = AppState::new(cfg, provider);
        let (addr, server_task) = spawn_test_server(Arc::clone(&state)).await;
        let client = test_http_client();

        // Turn 1: snapshots CLINICIAN.md ("偏好1")
        let res1 = client
            .post(format!("http://{addr}/api/chat"))
            .json(&serde_json::json!({
                "message": "m1",
                "session_id": "sess-pref",
                "enable_tools": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res1.status(), StatusCode::OK);
        let _ = res1.text().await.unwrap();

        // Modify CLINICIAN.md on disk mid-session -> MUST NOT hot-reload in the same session!
        std::fs::write(&instructions_path, "偏好2：改用 g/d").unwrap();

        let res2 = client
            .post(format!("http://{addr}/api/chat"))
            .json(&serde_json::json!({
                "message": "m2",
                "session_id": "sess-pref",
                "enable_tools": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res2.status(), StatusCode::OK);
        let _ = res2.text().await.unwrap();

        // Reset session -> next turn MUST pick up updated CLINICIAN.md ("偏好2").
        let reset_res = client
            .post(format!("http://{addr}/api/reset"))
            .json(&serde_json::json!({ "session_id": "sess-pref" }))
            .send()
            .await
            .unwrap();
        assert_eq!(reset_res.status(), StatusCode::OK);

        let res3 = client
            .post(format!("http://{addr}/api/chat"))
            .json(&serde_json::json!({
                "message": "m3",
                "session_id": "sess-pref",
                "enable_tools": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res3.status(), StatusCode::OK);
        let _ = res3.text().await.unwrap();

        let recorded = provider_ref.recorded();
        assert_eq!(recorded.len(), 3);
        let sys1 = &recorded[0][0].content;
        let sys2 = &recorded[1][0].content;
        let sys3 = &recorded[2][0].content;

        assert!(sys1.contains("偏好1：剂量统一用 mg/d"));
        assert!(sys1.contains("不作为患者临床事实依据"));
        assert_eq!(sys1, sys2, "mid-session disk edits must not invalidate prefix cache");
        assert!(sys3.contains("偏好2：改用 g/d"));
        assert!(!sys3.contains("偏好1"));

        server_task.abort();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn local_cors_exposes_clinical_session_id_header() {
        let provider = ScriptedProvider::new(vec![Box::new(|_messages, tx, _cancel| {
            Box::pin(async move {
                let _ = tx
                    .send(StreamEvent::ContentDelta { text: "ok".into() })
                    .await;
                let _ = tx
                    .send(StreamEvent::Done {
                        finish_reason: FinishReason::Stop,
                    })
                    .await;
            })
        })]);

        let state = AppState::new(test_config(), provider);
        let (addr, server_task) = spawn_test_server(Arc::clone(&state)).await;
        let client = test_http_client();

        let res = client
            .post(format!("http://{addr}/api/chat"))
            .header(header::ORIGIN, "http://localhost:5173")
            .json(&ChatRequest {
                message: "hello".into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(
            res.headers()
                .get("x-clinical-session-id")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| !v.is_empty()),
            "expected non-empty x-clinical-session-id"
        );
        assert_eq!(
            res.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("http://localhost:5173")
        );
        assert_eq!(
            res.headers()
                .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
                .and_then(|v| v.to_str().ok()),
            Some("x-clinical-session-id")
        );
        let _ = res.text().await.unwrap();

        server_task.abort();
    }

    #[tokio::test]
    async fn delete_scratch_session_removes_file_listing_and_memory_history() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "clinical_os_del_scratch_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let provider = ScriptedProvider::new(vec![Box::new(|_messages, tx, _cancel| {
            Box::pin(async move {
                let _ = tx
                    .send(StreamEvent::ContentDelta {
                        text: "pong".into(),
                    })
                    .await;
                let _ = tx
                    .send(StreamEvent::Done {
                        finish_reason: FinishReason::Stop,
                    })
                    .await;
            })
        })]);

        let mut cfg = test_config();
        cfg.data_dir = Some(tmp_dir.clone());
        let state = AppState::new(cfg, provider);
        let (addr, server_task) = spawn_test_server(Arc::clone(&state)).await;
        let client = test_http_client();

        let chat_res = client
            .post(format!("http://{addr}/api/chat"))
            .json(&serde_json::json!({
                "message": "ping",
                "session_id": "sess-del-1"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(chat_res.status(), StatusCode::OK);
        let _ = chat_res.text().await.unwrap();

        let transcript_store = state.engine.transcript_store().unwrap();
        let file_path = transcript_store
            .session_path(None, None, "sess-del-1")
            .unwrap();
        assert!(file_path.is_file());
        assert!(!state
            .session_history_snapshot(None, None, "sess-del-1")
            .is_empty());

        let del_res = client
            .delete(format!("http://{addr}/api/sessions/sess-del-1"))
            .send()
            .await
            .unwrap();
        assert_eq!(del_res.status(), StatusCode::OK);
        let body: serde_json::Value = del_res.json().await.unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["session_id"], "sess-del-1");
        assert_eq!(body["deleted"], true);

        assert!(!file_path.exists());
        assert!(state
            .session_history_snapshot(None, None, "sess-del-1")
            .is_empty());

        let list_res: serde_json::Value = client
            .get(format!("http://{addr}/api/sessions"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list_res["ok"], true);
        assert!(list_res["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v != "sess-del-1"));

        server_task.abort();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn delete_case_branch_session_supports_case_prefix() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "clinical_os_del_branch_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let mut cfg = test_config();
        cfg.data_dir = Some(tmp_dir.clone());
        let state = AppState::new(cfg, ScriptedProvider::new(vec![]));
        let case = state.engine.create_case("delete-branch-case").unwrap();
        let cid: crate::ledger::CaseId = case.case_id.parse().unwrap();
        let prefix = &case.case_id[..8];
        state.engine.create_branch(&case.case_id, "visit-1").unwrap();

        let tstore = state.engine.transcript_store().unwrap();
        tstore
            .append(
                Some(cid),
                Some("visit-1"),
                "sess-b1",
                &crate::transcript::TranscriptRecord::UserMsg {
                    content: "branch note".into(),
                    timestamp: "2026-01-01T00:00:00Z".into(),
                    attachments: Vec::new(),
                },
            )
            .unwrap();
        let file_path = tstore
            .session_path(Some(cid), Some("visit-1"), "sess-b1")
            .unwrap();
        assert!(file_path.is_file());
        state.engine.replace_history_for_session(
            Some(&case.case_id),
            Some("visit-1"),
            "sess-b1".into(),
            vec![crate::protocol::ChatMessage::user("branch note")],
        );

        let (addr, server_task) = spawn_test_server(Arc::clone(&state)).await;
        let client = test_http_client();

        let del_res = client
            .delete(format!(
                "http://{addr}/api/sessions/sess-b1?case_id={prefix}&branch=visit-1"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(del_res.status(), StatusCode::OK);
        let body: serde_json::Value = del_res.json().await.unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["session_id"], "sess-b1");
        assert_eq!(body["deleted"], true);

        assert!(!file_path.exists());
        assert!(state
            .session_history_snapshot(Some(&case.case_id), Some("visit-1"), "sess-b1")
            .is_empty());

        server_task.abort();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn delete_session_returns_404_400_and_503_for_error_cases() {
        // 503 when --data-dir is not configured
        let no_data_state = AppState::new(test_config(), ScriptedProvider::new(vec![]));
        let (addr_no_data, server_no_data) = spawn_test_server(no_data_state).await;
        let client = test_http_client();

        let res_503 = client
            .delete(format!("http://{addr_no_data}/api/sessions/sess-any"))
            .send()
            .await
            .unwrap();
        assert_eq!(res_503.status(), StatusCode::SERVICE_UNAVAILABLE);
        let err_503: serde_json::Value = res_503.json().await.unwrap();
        assert_eq!(err_503["code"], "data_dir_not_configured");
        server_no_data.abort();

        // 404 and 400 with data_dir configured
        let tmp_dir = std::env::temp_dir().join(format!(
            "clinical_os_del_err_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let mut cfg = test_config();
        cfg.data_dir = Some(tmp_dir.clone());
        let state = AppState::new(cfg, ScriptedProvider::new(vec![]));
        let (addr, server_task) = spawn_test_server(state).await;

        let res_404 = client
            .delete(format!("http://{addr}/api/sessions/does-not-exist"))
            .send()
            .await
            .unwrap();
        assert_eq!(res_404.status(), StatusCode::NOT_FOUND);
        let err_404: serde_json::Value = res_404.json().await.unwrap();
        assert_eq!(err_404["ok"], false);
        assert_eq!(err_404["code"], "session_not_found");

        let res_400 = client
            .delete(format!("http://{addr}/api/sessions/bad:id"))
            .send()
            .await
            .unwrap();
        assert_eq!(res_400.status(), StatusCode::BAD_REQUEST);
        let err_400: serde_json::Value = res_400.json().await.unwrap();
        assert_eq!(err_400["ok"], false);
        assert_eq!(err_400["code"], "invalid_session_id");

        server_task.abort();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn delete_session_active_turn_conflict_returns_409_and_keeps_file() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "clinical_os_del_busy_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let started = Arc::new(Notify::new());
        let started_clone = Arc::clone(&started);
        let release = Arc::new(Notify::new());
        let release_clone = Arc::clone(&release);

        let provider = ScriptedProvider::new(vec![Box::new(move |_msgs, tx, _cancel| {
            let started = Arc::clone(&started_clone);
            let release = Arc::clone(&release_clone);
            Box::pin(async move {
                let _ = tx
                    .send(StreamEvent::ContentDelta {
                        text: "working".into(),
                    })
                    .await;
                started.notify_one();
                release.notified().await;
                let _ = tx
                    .send(StreamEvent::Done {
                        finish_reason: FinishReason::Stop,
                    })
                    .await;
            })
        })]);

        let mut cfg = test_config();
        cfg.data_dir = Some(tmp_dir.clone());
        let state = AppState::new(cfg, provider);
        let (addr, server_task) = spawn_test_server(Arc::clone(&state)).await;
        let client = test_http_client();

        let c1 = client.clone();
        let req1 = tokio::spawn(async move {
            let r = c1
                .post(format!("http://{addr}/api/chat"))
                .json(&serde_json::json!({
                    "message": "hold",
                    "session_id": "sess-busy"
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
            r.text().await.unwrap()
        });

        started.notified().await;
        let file_path = state
            .engine
            .transcript_store()
            .unwrap()
            .session_path(None, None, "sess-busy")
            .unwrap();
        assert!(file_path.is_file());

        let del_busy = client
            .delete(format!("http://{addr}/api/sessions/sess-busy"))
            .send()
            .await
            .unwrap();
        assert_eq!(del_busy.status(), StatusCode::CONFLICT);
        let err: serde_json::Value = del_busy.json().await.unwrap();
        assert_eq!(err["ok"], false);
        assert_eq!(err["code"], "active_turn_conflict");
        assert!(file_path.is_file());

        release.notify_one();
        let _ = req1.await.unwrap();

        let del_after = client
            .delete(format!("http://{addr}/api/sessions/sess-busy"))
            .send()
            .await
            .unwrap();
        assert_eq!(del_after.status(), StatusCode::OK);
        assert!(!file_path.exists());

        server_task.abort();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn delete_session_preserves_merged_main_head_files_and_session_ref_trailer() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "clinical_os_del_main_intact_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let mut cfg = test_config();
        cfg.data_dir = Some(tmp_dir.clone());
        let state = AppState::new(cfg, ScriptedProvider::new(vec![]));
        let case = state.engine.create_case("main-intact-case").unwrap();
        let cid: crate::ledger::CaseId = case.case_id.parse().unwrap();
        let sid = "sess-merged-ref";

        state.engine.create_branch(&case.case_id, "visit-1").unwrap();
        let branch_head = state
            .engine
            .write_branch_file(
                &case.case_id,
                "visit-1",
                "note.md",
                Some("初诊记录：神清，语利。".to_string()),
                false,
                Some("draft: add note.md".to_string()),
            )
            .unwrap();

        let tstore = state.engine.transcript_store().unwrap();
        tstore
            .append(
                Some(cid),
                Some("visit-1"),
                sid,
                &crate::transcript::TranscriptRecord::UserMsg {
                    content: "整理初诊记录".into(),
                    timestamp: "2026-01-01T00:00:00Z".into(),
                    attachments: Vec::new(),
                },
            )
            .unwrap();

        let outcome = state
            .engine
            .confirm_and_merge_branch(
                &case.case_id,
                "visit-1",
                crate::engine::MergeBranchInput {
                    expected_branch_head: branch_head,
                    expected_main_head: case.main_head.clone(),
                    kind: "visit".to_string(),
                    occurred_at: "2026-01-01T00:00:00Z".to_string(),
                    corrects_commit: None,
                    subject: "visit-1 初诊合入".to_string(),
                    body: None,
                    confirmed_by: Some("tester".to_string()),
                    session_ref: Some(sid.to_string()),
                    acknowledge_unverified: false,
                    delete_branch: false,
                },
            )
            .unwrap();

        let merged_main_head = outcome.merge_commit_oid.to_string();
        let files_before = state.engine.get_branch_files(&case.case_id, "main").unwrap();
        let history_before = state.engine.main_history(&case.case_id, 5).unwrap();
        let ref_before = history_before[0]
            .trailers
            .as_ref()
            .unwrap()
            .session_ref
            .clone();
        assert_eq!(ref_before, sid);

        let (addr, server_task) = spawn_test_server(Arc::clone(&state)).await;
        let client = test_http_client();

        let del_res = client
            .delete(format!(
                "http://{addr}/api/sessions/{sid}?case_id={}&branch=visit-1",
                case.case_id
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(del_res.status(), StatusCode::OK);
        assert!(!tstore
            .session_path(Some(cid), Some("visit-1"), sid)
            .unwrap()
            .exists());

        let detail_after = state.engine.get_case_detail(&case.case_id, 5).unwrap();
        let files_after = state.engine.get_branch_files(&case.case_id, "main").unwrap();
        let history_after = state.engine.main_history(&case.case_id, 5).unwrap();

        assert_eq!(detail_after.main_head, merged_main_head);
        assert_eq!(files_after.files.len(), files_before.files.len());
        assert_eq!(
            files_after
                .files
                .iter()
                .find(|f| f.path == "note.md")
                .map(|f| f.content.as_str()),
            Some("初诊记录：神清，语利。")
        );
        assert_eq!(
            history_after[0].trailers.as_ref().unwrap().session_ref,
            ref_before
        );
        assert!(history_after[0]
            .raw_message
            .contains(&format!("Session-Ref: {sid}")));

        server_task.abort();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn reasoning_effort_health_provider_config_and_chat_override() {
        use crate::config::ReasoningEffort;
        use crate::provider::ChatRequestOptions;
        use crate::tools::ToolDefinitionSpec;

        struct RecordingProvider {
            recorded_efforts: Mutex<Vec<Option<ReasoningEffort>>>,
        }

        impl Provider for RecordingProvider {
            fn name(&self) -> &'static str {
                "mock"
            }

            fn stream_chat<'a>(
                &'a self,
                _messages: Vec<ChatMessage>,
                tx: mpsc::Sender<StreamEvent>,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, ()> {
                Box::pin(async move {
                    let _ = tx
                        .send(StreamEvent::Done {
                            finish_reason: FinishReason::Stop,
                        })
                        .await;
                })
            }

            fn stream_chat_with_options<'a>(
                &'a self,
                _messages: Vec<ChatMessage>,
                _tools: Vec<ToolDefinitionSpec>,
                _tool_choice: Option<String>,
                options: ChatRequestOptions,
                tx: mpsc::Sender<StreamEvent>,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, ()> {
                self.recorded_efforts
                    .lock()
                    .unwrap()
                    .push(options.reasoning_effort);
                Box::pin(async move {
                    let _ = tx
                        .send(StreamEvent::ContentDelta { text: "ok".into() })
                        .await;
                    let _ = tx
                        .send(StreamEvent::Done {
                            finish_reason: FinishReason::Stop,
                        })
                        .await;
                })
            }
        }

        let tmp_dir =
            std::env::temp_dir().join(format!("cos_server_effort_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let recorder = Arc::new(RecordingProvider {
            recorded_efforts: Mutex::new(Vec::new()),
        });
        let cfg = AppConfig {
            provider: crate::config::ProviderKind::Mock,
            base_url: "https://api.deepseek.com/v1".to_string(),
            model: "mock".to_string(),
            data_dir: Some(tmp_dir.clone()),
            reasoning_effort: Some(ReasoningEffort::Medium),
            ..AppConfig::default()
        };
        let state = AppState::new(cfg, Arc::clone(&recorder) as Arc<dyn Provider>);
        let (addr, server_task) = spawn_test_server(Arc::clone(&state)).await;
        let client = test_http_client();

        // 1. GET /api/health reports current reasoning_effort.
        let health: serde_json::Value = client
            .get(format!("http://{addr}/api/health"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["reasoning_effort"], "medium");

        // 2. POST /api/chat without override inherits config ("medium").
        let r1 = client
            .post(format!("http://{addr}/api/chat"))
            .json(&serde_json::json!({ "message": "t1" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
        let _ = r1.text().await.unwrap();

        // 3. POST /api/chat with explicit null inherits config ("medium").
        let r2 = client
            .post(format!("http://{addr}/api/chat"))
            .json(&serde_json::json!({ "message": "t2", "reasoning_effort": null }))
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::OK);
        let _ = r2.text().await.unwrap();

        // 4. POST /api/chat with explicit override uses "high" only for that turn.
        let r3 = client
            .post(format!("http://{addr}/api/chat"))
            .json(&serde_json::json!({ "message": "t3", "reasoning_effort": "high" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r3.status(), StatusCode::OK);
        let _ = r3.text().await.unwrap();

        assert_eq!(
            *recorder.recorded_efforts.lock().unwrap(),
            vec![
                Some(ReasoningEffort::Medium),
                Some(ReasoningEffort::Medium),
                Some(ReasoningEffort::High),
            ]
        );

        // 5. GET + POST /api/provider/config round-trip persists reasoning_effort.
        let view1: serde_json::Value = client
            .get(format!("http://{addr}/api/provider/config"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(view1["reasoning_effort"], "medium");

        let view2: serde_json::Value = client
            .post(format!("http://{addr}/api/provider/config"))
            .json(&serde_json::json!({
                "provider": "mock",
                "base_url": "https://api.deepseek.com/v1",
                "model": "mock",
                "max_tokens": 4096,
                "auto_compact_percent": 80,
                "input_modalities": [],
                "reasoning_effort": "off"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(view2["reasoning_effort"], "off");

        let saved = crate::config::SavedConfig::load(&tmp_dir)
            .unwrap()
            .expect("saved config.json");
        assert_eq!(saved.reasoning_effort, Some(ReasoningEffort::Off));

        let health2: serde_json::Value = client
            .get(format!("http://{addr}/api/health"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health2["reasoning_effort"], "off");

        server_task.abort();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn provider_profiles_crud_switch_key_redaction_and_preservation() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "clinical_os_profiles_test_{}",
            uuid::Uuid::new_v4()
        ));
        let src_dir = tmp_dir.join("book-src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("note.txt"), "test source").unwrap();

        let env_secret = "sk-dotenv-secret-xyz-456";
        let env_var_name = "CLINICAL_OS_TEST_PROFILE_ENV_KEY";
        std::fs::write(tmp_dir.join(".env"), format!("{env_var_name}={env_secret}\n")).unwrap();

        let cfg = AppConfig {
            provider: ProviderKind::Mock,
            base_url: ProviderKind::Mock.default_base_url().to_string(),
            model: "mock".to_string(),
            data_dir: Some(tmp_dir.clone()),
            ..test_config()
        };
        let state = AppState::new(cfg, ScriptedProvider::new(vec![]));
        let (addr, server_task) = spawn_test_server(Arc::clone(&state)).await;
        let client = test_http_client();

        // 1. Initial GET is empty with null active_profile_id.
        let list0: serde_json::Value = client
            .get(format!("http://{addr}/api/provider/profiles"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list0["ok"], true);
        assert!(list0["active_profile_id"].is_null());
        assert_eq!(list0["profiles"].as_array().unwrap().len(), 0);

        // 2a. Non-active PUT with truly NO resolved API key (api_key_source == "none") succeeds,
        //     and attempting to activate it fails atomically with 400 invalid_config.
        let put_truly_no_key_res = client
            .put(format!("http://{addr}/api/provider/profiles/no-key-draft"))
            .json(&serde_json::json!({
                "name": "Pending Env Key",
                "provider": "openai-chat",
                "base_url": "https://api.example.com/v1",
                "model": "gpt-pending",
                "api_key_env": "UNSET_KEY_FOR_PROFILE_TEST"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(put_truly_no_key_res.status(), StatusCode::OK);
        let put_truly_no_key: serde_json::Value = put_truly_no_key_res.json().await.unwrap();
        assert_eq!(put_truly_no_key["profile"]["has_api_key"], false);
        assert_eq!(put_truly_no_key["profile"]["has_saved_api_key"], false);
        assert_eq!(put_truly_no_key["profile"]["api_key_source"], "none");

        let act_no_key = client
            .post(format!(
                "http://{addr}/api/provider/profiles/no-key-draft/activate"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(act_no_key.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            act_no_key.json::<serde_json::Value>().await.unwrap()["code"],
            "invalid_config"
        );
        let health_still_mock: serde_json::Value = client
            .get(format!("http://{addr}/api/health"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health_still_mock["model"], "mock");
        assert!(health_still_mock.get("active_profile_id").is_none());

        // 2b. Non-active PUT backed by .env API key reports api_key_source == "env" without leaking secret.
        let put_no_key_res = client
            .put(format!("http://{addr}/api/provider/profiles/deepseek-main"))
            .json(&serde_json::json!({
                "name": "DeepSeek 日常",
                "provider": "openai-chat",
                "base_url": "https://api.deepseek.com/v1",
                "model": "deepseek-chat",
                "model_display_name": "DeepSeek Chat",
                "api_key_env": env_var_name,
                "context_window_tokens": 131072,
                "max_tokens": 4096,
                "auto_compact_percent": 75,
                "input_modalities": ["text"],
                "reasoning_effort": "medium"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(put_no_key_res.status(), StatusCode::OK);
        let put_no_key_text = put_no_key_res.text().await.unwrap();
        assert!(!put_no_key_text.contains(env_secret));
        let put_no_key: serde_json::Value = serde_json::from_str(&put_no_key_text).unwrap();
        assert_eq!(put_no_key["ok"], true);
        assert_eq!(put_no_key["profile"]["api_key_source"], "env");
        assert_eq!(put_no_key["profile"]["has_api_key"], true);
        assert_eq!(put_no_key["profile"]["has_saved_api_key"], false);
        assert!(put_no_key["active_profile_id"].is_null());

        // 3. Save profile with explicit override key; plaintext must never leak in any response.
        let saved_secret = "sk-override-secret-alpha-789";
        let put_key_res = client
            .put(format!("http://{addr}/api/provider/profiles/deepseek-main"))
            .json(&serde_json::json!({
                "name": "DeepSeek 日常",
                "provider": "openai-chat",
                "base_url": "https://api.deepseek.com/v1",
                "model": "deepseek-chat",
                "api_key_env": "UNSET_KEY_FOR_PROFILE_TEST",
                "api_key": saved_secret,
                "max_tokens": 4096,
                "auto_compact_percent": 75
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(put_key_res.status(), StatusCode::OK);
        let put_key_text = put_key_res.text().await.unwrap();
        assert!(!put_key_text.contains(saved_secret));
        let put_key: serde_json::Value = serde_json::from_str(&put_key_text).unwrap();
        assert_eq!(put_key["profile"]["api_key_source"], "override");
        assert_eq!(put_key["profile"]["has_api_key"], true);
        assert_eq!(put_key["profile"]["has_saved_api_key"], true);

        // 4. Updating without api_key (or empty string) preserves existing saved key.
        for extra in [serde_json::json!({}), serde_json::json!({"api_key": "   "})] {
            let mut body = serde_json::json!({
                "name": "DeepSeek 日常 v2",
                "provider": "openai-chat",
                "base_url": "https://api.deepseek.com/v1",
                "model": "deepseek-chat",
                "api_key_env": "UNSET_KEY_FOR_PROFILE_TEST",
                "max_tokens": 8192,
                "auto_compact_percent": 80
            });
            for (k, v) in extra.as_object().unwrap() {
                body.as_object_mut().unwrap().insert(k.clone(), v.clone());
            }
            let txt = client
                .put(format!("http://{addr}/api/provider/profiles/deepseek-main"))
                .json(&body)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert!(!txt.contains(saved_secret));
            let val: serde_json::Value = serde_json::from_str(&txt).unwrap();
            assert_eq!(val["profile"]["name"], "DeepSeek 日常 v2");
            assert_eq!(val["profile"]["has_saved_api_key"], true);
            assert_eq!(val["profile"]["api_key_source"], "override");
            let persisted = crate::config::SavedConfig::load(&tmp_dir).unwrap().unwrap();
            assert_eq!(
                persisted.provider_profiles["deepseek-main"]
                    .api_key_override
                    .as_deref(),
                Some(saved_secret)
            );
        }

        // 5. Activate deepseek-main and verify GET /api/provider/config, /api/health, /api/provider/profiles redact key.
        let act_res = client
            .post(format!(
                "http://{addr}/api/provider/profiles/deepseek-main/activate"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(act_res.status(), StatusCode::OK);
        let act_text = act_res.text().await.unwrap();
        assert!(!act_text.contains(saved_secret));
        let act_val: serde_json::Value = serde_json::from_str(&act_text).unwrap();
        assert_eq!(act_val["active_profile_id"], "deepseek-main");
        assert_eq!(act_val["provider"], "openai-chat");
        assert_eq!(act_val["api_key_source"], "override");

        for ep in ["/api/provider/profiles", "/api/provider/config", "/api/health"] {
            let txt = client
                .get(format!("http://{addr}{ep}"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert!(!txt.contains(saved_secret), "secret leaked on {ep}");
            let val: serde_json::Value = serde_json::from_str(&txt).unwrap();
            assert_eq!(val["active_profile_id"], "deepseek-main", "ep={ep}");
        }

        // 6. Clearing key on active non-loopback profile with unset env fails atomically (400), leaving runtime & disk untouched.
        let fail_clear_res = client
            .put(format!("http://{addr}/api/provider/profiles/deepseek-main"))
            .json(&serde_json::json!({
                "name": "DeepSeek 日常 v2",
                "provider": "openai-chat",
                "base_url": "https://api.deepseek.com/v1",
                "model": "deepseek-chat",
                "api_key_env": "UNSET_KEY_FOR_PROFILE_TEST",
                "clear_api_key": true,
                "max_tokens": 8192,
                "auto_compact_percent": 80
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(fail_clear_res.status(), StatusCode::BAD_REQUEST);
        let fail_clear_json: serde_json::Value = fail_clear_res.json().await.unwrap();
        assert_eq!(fail_clear_json["code"], "invalid_config");
        let after_fail_cfg: serde_json::Value = client
            .get(format!("http://{addr}/api/provider/config"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(after_fail_cfg["active_profile_id"], "deepseek-main");
        assert_eq!(after_fail_cfg["api_key_source"], "override");

        // 7. Create & activate mock profile with empty base_url/model defaults.
        let mock_put: serde_json::Value = client
            .put(format!("http://{addr}/api/provider/profiles/local-mock"))
            .json(&serde_json::json!({
                "name": "Local Mock",
                "provider": "mock",
                "base_url": "",
                "model": "",
                "reasoning_effort": "high",
                "activate": true
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(mock_put["ok"], true);
        assert_eq!(mock_put["active_profile_id"], "local-mock");
        assert_eq!(mock_put["provider_config"]["model"], "mock");
        assert_eq!(mock_put["provider_config"]["reasoning_effort"], "high");

        // 8. Updating currently active profile refreshes runtime + disk automatically.
        let mock_upd: serde_json::Value = client
            .put(format!("http://{addr}/api/provider/profiles/local-mock"))
            .json(&serde_json::json!({
                "name": "Local Mock Updated",
                "provider": "mock",
                "base_url": "",
                "model": "",
                "model_display_name": "Mock V2",
                "reasoning_effort": "low"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(mock_upd["provider_config"]["model_display_name"], "Mock V2");
        assert_eq!(mock_upd["provider_config"]["reasoning_effort"], "low");

        // 9. Now deepseek-main is inactive, so clear_api_key succeeds and falls back to env / none.
        let cleared: serde_json::Value = client
            .put(format!("http://{addr}/api/provider/profiles/deepseek-main"))
            .json(&serde_json::json!({
                "name": "DeepSeek Env",
                "provider": "openai-chat",
                "base_url": "https://api.deepseek.com/v1",
                "model": "deepseek-chat",
                "api_key_env": env_var_name,
                "clear_api_key": true
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(cleared["profile"]["has_saved_api_key"], false);
        assert_eq!(cleared["profile"]["has_api_key"], true);
        assert_eq!(cleared["profile"]["api_key_source"], "env");

        // 10. Source mount add/remove preserves provider_profiles & active_profile_id.
        let add_mount = client
            .post(format!("http://{addr}/api/sources/mounts"))
            .json(&serde_json::json!({ "path": src_dir, "alias": "book" }))
            .send()
            .await
            .unwrap();
        assert_eq!(add_mount.status(), StatusCode::CREATED);
        let del_mount = client
            .delete(format!("http://{addr}/api/sources/mounts/book"))
            .send()
            .await
            .unwrap();
        assert_eq!(del_mount.status(), StatusCode::OK);
        let saved_after_mounts = crate::config::SavedConfig::load(&tmp_dir).unwrap().unwrap();
        assert_eq!(
            saved_after_mounts.active_provider_profile.as_deref(),
            Some("local-mock")
        );
        assert_eq!(saved_after_mounts.provider_profiles.len(), 3);

        // 11. Failing activate on invalid new profile leaves runtime & disk untouched.
        let bad_act_res = client
            .put(format!("http://{addr}/api/provider/profiles/bad-active"))
            .json(&serde_json::json!({
                "name": "Bad Active",
                "provider": "openai-chat",
                "base_url": "https://api.example.com/v1",
                "model": "gpt-x",
                "api_key_env": "UNSET_KEY_FOR_PROFILE_TEST",
                "activate": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_act_res.status(), StatusCode::BAD_REQUEST);
        let saved_after_bad = crate::config::SavedConfig::load(&tmp_dir).unwrap().unwrap();
        assert!(!saved_after_bad.provider_profiles.contains_key("bad-active"));
        assert_eq!(
            saved_after_bad.active_provider_profile.as_deref(),
            Some("local-mock")
        );

        // 12. Direct POST /api/provider/config preserves provider_profiles & clears active_profile_id.
        let adhoc_res: serde_json::Value = client
            .post(format!("http://{addr}/api/provider/config"))
            .json(&serde_json::json!({
                "provider": "mock",
                "base_url": "https://api.deepseek.com/v1",
                "model": "mock-adhoc",
                "max_tokens": 4096,
                "auto_compact_percent": 80,
                "input_modalities": []
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(adhoc_res.get("active_profile_id").is_none());
        let saved_after_adhoc = crate::config::SavedConfig::load(&tmp_dir).unwrap().unwrap();
        assert_eq!(saved_after_adhoc.active_provider_profile, None);
        assert_eq!(saved_after_adhoc.provider_profiles.len(), 3);

        // 13a. Re-activate local-mock, then DELETE an inactive profile -> active_profile_id stays intact.
        let react_res = client
            .post(format!(
                "http://{addr}/api/provider/profiles/local-mock/activate"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(react_res.status(), StatusCode::OK);
        let del_inactive: serde_json::Value = client
            .delete(format!("http://{addr}/api/provider/profiles/no-key-draft"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(del_inactive["ok"], true);
        assert_eq!(del_inactive["deleted"], true);
        assert_eq!(del_inactive["active_profile_id"], "local-mock");

        // 13b. DELETE currently active profile -> clears active_profile_id while keeping runtime config usable.
        let del_res: serde_json::Value = client
            .delete(format!("http://{addr}/api/provider/profiles/local-mock"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(del_res["ok"], true);
        assert_eq!(del_res["profile_id"], "local-mock");
        assert_eq!(del_res["deleted"], true);
        assert!(del_res["active_profile_id"].is_null());

        let health_after_del: serde_json::Value = client
            .get(format!("http://{addr}/api/health"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health_after_del["ok"], true);
        assert_eq!(health_after_del["model"], "mock");
        assert!(health_after_del.get("active_profile_id").is_none());

        // 14. Missing profile on activate / delete -> 404 profile_not_found.
        let act_404 = client
            .post(format!(
                "http://{addr}/api/provider/profiles/missing/activate"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(act_404.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            act_404.json::<serde_json::Value>().await.unwrap()["code"],
            "profile_not_found"
        );
        let del_404 = client
            .delete(format!("http://{addr}/api/provider/profiles/missing"))
            .send()
            .await
            .unwrap();
        assert_eq!(del_404.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            del_404.json::<serde_json::Value>().await.unwrap()["code"],
            "profile_not_found"
        );

        server_task.abort();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn provider_profiles_validation_and_missing_data_dir_errors() {
        // Without data_dir -> 503 data_dir_not_configured.
        let state_no_dir = AppState::new(test_config(), ScriptedProvider::new(vec![]));
        let (addr0, task0) = spawn_test_server(Arc::clone(&state_no_dir)).await;
        let client = test_http_client();

        let put_503 = client
            .put(format!("http://{addr0}/api/provider/profiles/p1"))
            .json(&serde_json::json!({
                "name": "P1",
                "provider": "mock",
                "base_url": "",
                "model": ""
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(put_503.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            put_503.json::<serde_json::Value>().await.unwrap()["code"],
            "data_dir_not_configured"
        );
        let act_503 = client
            .post(format!("http://{addr0}/api/provider/profiles/p1/activate"))
            .send()
            .await
            .unwrap();
        assert_eq!(act_503.status(), StatusCode::SERVICE_UNAVAILABLE);
        let del_503 = client
            .delete(format!("http://{addr0}/api/provider/profiles/p1"))
            .send()
            .await
            .unwrap();
        assert_eq!(del_503.status(), StatusCode::SERVICE_UNAVAILABLE);
        task0.abort();

        // With data_dir -> 400 validation codes.
        let tmp_dir = std::env::temp_dir().join(format!(
            "clinical_os_profiles_val_test_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let cfg = AppConfig {
            data_dir: Some(tmp_dir.clone()),
            ..test_config()
        };
        let state = AppState::new(cfg, ScriptedProvider::new(vec![]));
        let (addr, task) = spawn_test_server(Arc::clone(&state)).await;

        let cases = [
            (
                "bad.id",
                serde_json::json!({"name": "X", "provider": "mock", "base_url": "", "model": ""}),
                "invalid_profile_id",
            ),
            (
                "valid-1",
                serde_json::json!({"name": "   ", "provider": "mock", "base_url": "", "model": ""}),
                "invalid_profile_name",
            ),
            (
                "valid-1",
                serde_json::json!({"name": "X", "provider": "mock", "base_url": "", "model": "", "max_tokens": 0}),
                "invalid_max_tokens",
            ),
            (
                "valid-1",
                serde_json::json!({"name": "X", "provider": "mock", "base_url": "", "model": "", "auto_compact_percent": 5}),
                "invalid_auto_compact_percent",
            ),
            (
                "valid-1",
                serde_json::json!({"name": "X", "provider": "mock", "base_url": "", "model": "", "context_window_tokens": 512}),
                "invalid_context_window",
            ),
            (
                "valid-1",
                serde_json::json!({"name": "X", "provider": "openai-chat", "base_url": "https://api.deepseek.com/v1", "model": ""}),
                "invalid_config",
            ),
        ];

        for (id, body, expected_code) in cases {
            let res = client
                .put(format!("http://{addr}/api/provider/profiles/{id}"))
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "id={id} code={expected_code}");
            assert_eq!(
                res.json::<serde_json::Value>().await.unwrap()["code"],
                expected_code
            );
        }

        task.abort();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn non_active_profile_ops_preserve_disk_top_level_under_cli_override() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "clinical_os_profiles_cli_override_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let disk_secret = "sk-disk-real-top-level-key";
        let mut profiles = std::collections::BTreeMap::new();
        profiles.insert(
            "deepseek-main".to_string(),
            crate::config::SavedProviderProfile {
                name: "DeepSeek".to_string(),
                provider: ProviderKind::OpenAiChat,
                base_url: "https://api.deepseek.com/v1".to_string(),
                model: "deepseek-chat".to_string(),
                model_display_name: None,
                api_key_env: "DEEPSEEK_API_KEY".to_string(),
                api_key_override: Some(disk_secret.to_string()),
                context_window_tokens: Some(131072),
                max_tokens: 8192,
                auto_compact_percent: 80,
                input_modalities: vec!["text".to_string()],
                reasoning_effort: None,
            },
        );
        profiles.insert(
            "obsolete".to_string(),
            crate::config::SavedProviderProfile {
                name: "Old".to_string(),
                provider: ProviderKind::Mock,
                base_url: ProviderKind::Mock.default_base_url().to_string(),
                model: "mock".to_string(),
                model_display_name: None,
                api_key_env: String::new(),
                api_key_override: None,
                context_window_tokens: None,
                max_tokens: 4096,
                auto_compact_percent: 80,
                input_modalities: Vec::new(),
                reasoning_effort: None,
            },
        );
        let initial_disk = crate::config::SavedConfig {
            provider: ProviderKind::OpenAiChat,
            base_url: "https://api.deepseek.com/v1".to_string(),
            model: "deepseek-chat".to_string(),
            model_display_name: None,
            api_key_env: "DEEPSEEK_API_KEY".to_string(),
            api_key_override: Some(disk_secret.to_string()),
            context_window_tokens: Some(131072),
            max_tokens: 8192,
            auto_compact_percent: 80,
            input_modalities: vec!["text".to_string()],
            sources: std::collections::BTreeMap::new(),
            show_thinking: None,
            reasoning_effort: None,
            model_profiles: std::collections::BTreeMap::new(),
            provider_profiles: profiles.clone(),
            active_provider_profile: Some("deepseek-main".to_string()),
        };
        initial_disk.save(&tmp_dir).unwrap();

        // Simulate temporary CLI `--provider mock` override (Explicit config_source).
        let cfg = AppConfig {
            provider: ProviderKind::Mock,
            config_source: crate::config::ConfigSource::Explicit,
            base_url: ProviderKind::Mock.default_base_url().to_string(),
            model: "mock".to_string(),
            data_dir: Some(tmp_dir.clone()),
            provider_profiles: profiles,
            active_provider_profile: None,
            ..test_config()
        };
        let state = AppState::new(cfg, ScriptedProvider::new(vec![]));
        let (addr, task) = spawn_test_server(Arc::clone(&state)).await;
        let client = test_http_client();

        // Non-active PUT & DELETE of another profile must NOT clobber disk top-level config or disk active profile.
        let put_res = client
            .put(format!("http://{addr}/api/provider/profiles/claude-draft"))
            .json(&serde_json::json!({
                "name": "Claude Draft",
                "provider": "anthropic-messages",
                "base_url": "https://api.anthropic.com",
                "model": "claude-sonnet-4-5"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(put_res.status(), StatusCode::OK);

        let del_res = client
            .delete(format!("http://{addr}/api/provider/profiles/obsolete"))
            .send()
            .await
            .unwrap();
        assert_eq!(del_res.status(), StatusCode::OK);

        let after_disk = crate::config::SavedConfig::load(&tmp_dir).unwrap().unwrap();
        assert_eq!(after_disk.provider, ProviderKind::OpenAiChat);
        assert_eq!(after_disk.model, "deepseek-chat");
        assert_eq!(after_disk.api_key_override.as_deref(), Some(disk_secret));
        assert_eq!(
            after_disk.active_provider_profile.as_deref(),
            Some("deepseek-main")
        );
        assert!(after_disk.provider_profiles.contains_key("claude-draft"));
        assert!(!after_disk.provider_profiles.contains_key("obsolete"));

        task.abort();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
