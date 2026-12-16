use std::convert::Infallible;
use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderName, HeaderValue};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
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
        .route(
            "/api/provider/config",
            get(api::config::get_provider_config).post(api::config::update_provider_config),
        )
        .route("/api/provider/probe", post(api::config::probe_provider_models))
        .route("/api/chat", post(chat))
        .route("/api/reset", post(reset))
        .route("/api/cases", get(api::cases::list_cases).post(api::cases::create_case))
        .route("/api/cases/{case_id}", get(api::cases::get_case_detail))
        .route(
            "/api/cases/{case_id}/branches",
            get(api::cases::list_branches).post(api::cases::create_branch),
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
        .route("/api/sources/context", get(api::cases::get_source_context))
        .route("/api/sessions", get(api::sessions::list_sessions))
        .route("/api/sessions/{session_id}", get(api::sessions::get_session_transcript))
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
        .with_state(state)
}

async fn health(State(state): State<Arc<AppState>>) -> Json<HealthResponse> {
    let cfg = state.current_config();
    let provider = state.current_provider();
    Json(HealthResponse {
        ok: true,
        provider: provider.name().to_string(),
        model: cfg.model,
        base_url: cfg.base_url,
        model_display_name: cfg.model_display_name,
        context_window_tokens: cfg.context_window_tokens,
        auto_compact_percent: cfg.auto_compact_percent,
        input_modalities: cfg.input_modalities,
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
}
