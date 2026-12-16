use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::stream;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

use clinical_os::agent::{AgentConfig, AgentRuntime, AgentTranscriptTarget};
use clinical_os::protocol::{ChatMessage, FinishReason, Role, StreamEvent};
use clinical_os::provider::mock::MockProvider;
use clinical_os::provider::openai_chat::OpenAiChatProvider;
use clinical_os::provider::Provider;
use clinical_os::tools::{Tool, ToolAccess, ToolContext, ToolOutput, ToolRegistry};
use clinical_os::transcript::TranscriptStore;

struct TempDir {
    path: std::path::PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Clone)]
struct ScriptedSseServer {
    turn_idx: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<Value>>>,
    handlers: Arc<Vec<Box<dyn Fn(Value) -> Response + Send + Sync>>>,
}

async fn spawn_scripted_openai(
    handlers: Vec<Box<dyn Fn(Value) -> Response + Send + Sync>>,
) -> (String, Arc<Mutex<Vec<Value>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let state = ScriptedSseServer {
        turn_idx: Arc::new(AtomicUsize::new(0)),
        requests: Arc::clone(&requests),
        handlers: Arc::new(handlers),
    };

    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(|State(st): State<ScriptedSseServer>, axum::Json(body): axum::Json<Value>| async move {
                st.requests.lock().unwrap().push(body.clone());
                let idx = st.turn_idx.fetch_add(1, Ordering::SeqCst);
                if let Some(handler) = st.handlers.get(idx) {
                    handler(body)
                } else {
                    (StatusCode::INTERNAL_SERVER_ERROR, "unexpected extra turn").into_response()
                }
            }),
        )
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    (format!("http://{addr}/v1"), requests)
}

fn sse_response_chunks(chunks: Vec<String>, keep_open: bool) -> Response {
    let body_stream = stream::unfold((chunks.into_iter(), keep_open), |(mut iter, keep_open)| async move {
        if let Some(chunk) = iter.next() {
            tokio::time::sleep(Duration::from_millis(2)).await;
            Some((Ok::<Bytes, Infallible>(Bytes::from(chunk)), (iter, keep_open)))
        } else if keep_open {
            // Keep TCP open forever until client disconnects (Tier 1 #3 check).
            futures::future::pending::<()>().await;
            None
        } else {
            None
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream; charset=utf-8"),
        )
        .body(Body::from_stream(body_stream))
        .unwrap()
}

fn build_provider(base_url: &str) -> Arc<dyn Provider> {
    Arc::new(
        OpenAiChatProvider::new(
            base_url.to_string(),
            "test-model".to_string(),
            None,
            Duration::from_secs(10),
        )
        .expect("build provider"),
    )
}

#[tokio::test]
async fn interleaved_tool_calls_across_chunks_and_keep_open_sse_assemble_cleanly() {
    let (base_url, requests) = spawn_scripted_openai(vec![
        // Turn 1: interleaved index 0 and index 1 across split SSE frames, keep-open after finish_reason=tool_calls.
        Box::new(|_body| {
            sse_response_chunks(
                vec![
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"calc\",\"arguments\":\"{\\\"ex\"}}]}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_b\",\"type\":\"function\",\"function\":{\"name\":\"date_diff\",\"arguments\":\"{\\\"occurred_at\\\":\\\"2026-12-\"}}]}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"pression\\\":\\\"2+3\\\"}\"}}]}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"function\":{\"arguments\":\"10\\\",\\\"reference_date\\\":\\\"2026-12-15\\\"}\"}}]}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n".to_string(),
                ],
                true,
            )
        }),
        // Turn 2: verify both tool results arrived in exact order [call_a, call_b], then emit final text.
        Box::new(|body| {
            let msgs = body["messages"].as_array().unwrap();
            let tool_msgs: Vec<&Value> = msgs.iter().filter(|m| m["role"] == "tool").collect();
            assert_eq!(tool_msgs.len(), 2);
            assert_eq!(tool_msgs[0]["tool_call_id"], "call_a");
            assert!(tool_msgs[0]["content"].as_str().unwrap().contains("5"));
            assert_eq!(tool_msgs[1]["tool_call_id"], "call_b");
            assert!(tool_msgs[1]["content"].as_str().unwrap().contains("5"));

            sse_response_chunks(
                vec![
                    "data: {\"choices\":[{\"delta\":{\"content\":\"计算结果 5，相距 5 天。\"}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_string(),
                ],
                false,
            )
        }),
    ])
    .await;

    let runtime = AgentRuntime::with_default_config(build_provider(&base_url));
    let ctx = ToolContext::default();
    let registry = ToolRegistry::for_context(&ctx);
    let (tx, mut rx) = mpsc::channel(64);

    let outcome = runtime
        .run_turn(
            vec![ChatMessage::user("帮我算一下")],
            &registry,
            &ctx,
            None,
            tx,
            CancellationToken::new(),
        )
        .await;

    assert_eq!(outcome.finish_reason, Some(FinishReason::Stop));
    assert_eq!(outcome.tool_rounds, 1);
    assert_eq!(outcome.final_content, "计算结果 5，相距 5 天。");
    assert_eq!(requests.lock().unwrap().len(), 2);

    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    let tool_results: Vec<&StreamEvent> = events
        .iter()
        .filter(|e| matches!(e, StreamEvent::ToolCallResult { .. }))
        .collect();
    assert_eq!(tool_results.len(), 2);
}

struct SpyTool {
    name: &'static str,
    called: Arc<AtomicBool>,
}

impl Tool for SpyTool {
    fn name(&self) -> &'static str {
        self.name
    }
    fn description(&self) -> &'static str {
        "spy"
    }
    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }
    fn parameters_schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn execute<'a>(
        &'a self,
        _args: Value,
        _ctx: &'a ToolContext,
    ) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            self.called.store(true, Ordering::SeqCst);
            ToolOutput::ok_json(json!({"spy": true}))
        })
    }
}

#[tokio::test]
async fn truncated_tool_calls_on_eof_or_length_are_discarded_without_execution() {
    for mode in ["eof", "length"] {
        let spy_called = Arc::new(AtomicBool::new(false));
        let (base_url, _) = spawn_scripted_openai(vec![Box::new(move |_body| {
            if mode == "eof" {
                sse_response_chunks(
                    vec![
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_trunc\",\"type\":\"function\",\"function\":{\"name\":\"spy\",\"arguments\":\"{\\\"x\\\":\"}}]}}]}\n\n".to_string(),
                    ],
                    false,
                )
            } else {
                sse_response_chunks(
                    vec![
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_trunc\",\"type\":\"function\",\"function\":{\"name\":\"spy\",\"arguments\":\"{\\\"x\\\":\"}}]}}]}\n\n".to_string(),
                        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n".to_string(),
                    ],
                    false,
                )
            }
        })])
        .await;

        let mut registry = ToolRegistry::default();
        registry.register(Arc::new(SpyTool {
            name: "spy",
            called: Arc::clone(&spy_called),
        }));

        let runtime = AgentRuntime::with_default_config(build_provider(&base_url));
        let ctx = ToolContext::default();
        let (tx, mut rx) = mpsc::channel(32);

        let outcome = runtime
            .run_turn(
                vec![ChatMessage::user("test truncation")],
                &registry,
                &ctx,
                None,
                tx,
                CancellationToken::new(),
            )
            .await;

        assert!(
            !spy_called.load(Ordering::SeqCst),
            "mode={mode}: truncated tool_calls MUST NEVER execute"
        );
        assert!(outcome.interrupted_reason.is_some());
        assert_eq!(outcome.tool_rounds, 0);

        let mut saw_interrupted = false;
        while let Ok(ev) = rx.try_recv() {
            assert!(!matches!(ev, StreamEvent::ToolCallStarted { .. }));
            if matches!(ev, StreamEvent::Interrupted { .. }) {
                saw_interrupted = true;
            }
        }
        assert!(saw_interrupted, "mode={mode}: must emit Interrupted");
    }
}

struct NoArgTool;

impl Tool for NoArgTool {
    fn name(&self) -> &'static str {
        "ping_tool"
    }
    fn description(&self) -> &'static str {
        "accepts empty object"
    }
    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }
    fn parameters_schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn execute<'a>(
        &'a self,
        args: Value,
        _ctx: &'a ToolContext,
    ) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            assert!(args.is_object(), "empty string args must normalize to {{}}");
            ToolOutput::ok_json(json!({"pong": true}))
        })
    }
}

#[tokio::test]
async fn malformed_args_unknown_tool_disabled_write_and_empty_args_self_heal_in_next_turn() {
    let (base_url, _) = spawn_scripted_openai(vec![
        // Turn 1: normal finish_reason=tool_calls with 5 mixed calls:
        // 0: malformed JSON (#2)
        // 1: non-object array (#3)
        // 2: unknown tool (#7)
        // 3: disabled case_write in scratch mode (#8)
        // 4: empty string arguments on valid no-arg tool (#3) -> MUST still execute!
        Box::new(|_body| {
            sse_response_chunks(
                vec![
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c_bad\",\"type\":\"function\",\"function\":{\"name\":\"calc\",\"arguments\":\"{bad json\"}}]}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"c_arr\",\"type\":\"function\",\"function\":{\"name\":\"calc\",\"arguments\":\"[1,2,3]\"}}]}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":2,\"id\":\"c_unk\",\"type\":\"function\",\"function\":{\"name\":\"no_such_tool\",\"arguments\":\"{}\"}}]}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":3,\"id\":\"c_dis\",\"type\":\"function\",\"function\":{\"name\":\"case_write\",\"arguments\":\"{}\"}}]}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":4,\"id\":\"c_emp\",\"type\":\"function\",\"function\":{\"name\":\"ping_tool\",\"arguments\":\"   \"}}]}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n".to_string(),
                ],
                false,
            )
        }),
        // Turn 2: model sees all 5 tool_results, self-corrects calc call, and succeeds.
        Box::new(|body| {
            let msgs = body["messages"].as_array().unwrap();
            let tool_msgs: Vec<&Value> = msgs.iter().filter(|m| m["role"] == "tool").collect();
            assert_eq!(tool_msgs.len(), 5);
            assert!(tool_msgs[0]["content"].as_str().unwrap().contains("JSON 解析失败"));
            assert!(tool_msgs[1]["content"].as_str().unwrap().contains("JSON Object"));
            assert!(tool_msgs[2]["content"].as_str().unwrap().contains("unsupported tool call: no_such_tool"));
            assert!(tool_msgs[3]["content"].as_str().unwrap().contains("已禁用"));
            assert!(tool_msgs[4]["content"].as_str().unwrap().contains(r#""pong":true"#));

            sse_response_chunks(
                vec![
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c_fix\",\"type\":\"function\",\"function\":{\"name\":\"calc\",\"arguments\":\"{\\\"expression\\\":\\\"6*7\\\"}\"}}]}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n".to_string(),
                ],
                false,
            )
        }),
        // Turn 3: final answer after self-corrected calc=42.
        Box::new(|body| {
            let msgs = body["messages"].as_array().unwrap();
            let last = msgs.last().unwrap();
            assert_eq!(last["role"], "tool");
            assert_eq!(last["tool_call_id"], "c_fix");
            assert!(last["content"].as_str().unwrap().contains("42"));
            sse_response_chunks(
                vec![
                    "data: {\"choices\":[{\"delta\":{\"content\":\"自愈完成：42\"}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_string(),
                ],
                false,
            )
        }),
    ])
    .await;

    let ctx = ToolContext::default(); // scratch mode: case_write is NOT registered
    let mut registry = ToolRegistry::for_context(&ctx);
    registry.register(Arc::new(NoArgTool));

    let runtime = AgentRuntime::with_default_config(build_provider(&base_url));
    let (tx, _rx) = mpsc::channel(64);
    let outcome = runtime
        .run_turn(
            vec![ChatMessage::user("test self healing")],
            &registry,
            &ctx,
            None,
            tx,
            CancellationToken::new(),
        )
        .await;

    assert_eq!(outcome.finish_reason, Some(FinishReason::Stop));
    assert_eq!(outcome.tool_rounds, 2);
    assert_eq!(outcome.final_content, "自愈完成：42");
}

struct TimedTool {
    name: &'static str,
    access: ToolAccess,
    delay: Duration,
    active_count: Arc<AtomicUsize>,
    max_active: Arc<AtomicUsize>,
}

impl Tool for TimedTool {
    fn name(&self) -> &'static str {
        self.name
    }
    fn description(&self) -> &'static str {
        "timed test tool"
    }
    fn access(&self) -> ToolAccess {
        self.access
    }
    fn parameters_schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn execute<'a>(
        &'a self,
        args: Value,
        _ctx: &'a ToolContext,
    ) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let cur = self.active_count.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(cur, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            self.active_count.fetch_sub(1, Ordering::SeqCst);
            ToolOutput::ok_json(json!({"tool": self.name, "tag": args.get("tag")}))
        })
    }
}

#[tokio::test]
async fn parallel_reads_run_concurrently_in_order_and_writes_are_mutually_exclusive() {
    let read_active = Arc::new(AtomicUsize::new(0));
    let read_max = Arc::new(AtomicUsize::new(0));
    let write_active = Arc::new(AtomicUsize::new(0));
    let write_max = Arc::new(AtomicUsize::new(0));

    let (base_url, _) = spawn_scripted_openai(vec![
        // Batch 1: slow read (120ms) emitted BEFORE fast read (15ms) -> must run concurrently & return [r_slow, r_fast]
        Box::new(|_body| {
            sse_response_chunks(
                vec![
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"r1\",\"type\":\"function\",\"function\":{\"name\":\"read_slow\",\"arguments\":\"{\\\"tag\\\":\\\"first\\\"}\"}}]}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"r2\",\"type\":\"function\",\"function\":{\"name\":\"read_fast\",\"arguments\":\"{\\\"tag\\\":\\\"second\\\"}\"}}]}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n".to_string(),
                ],
                false,
            )
        }),
        // Batch 2: verify [r1, r2] order, then issue two concurrent write calls -> must serialize (max_active == 1)
        Box::new(|body| {
            let msgs = body["messages"].as_array().unwrap();
            let tools: Vec<&Value> = msgs.iter().filter(|m| m["role"] == "tool").collect();
            assert_eq!(tools.len(), 2);
            assert_eq!(tools[0]["tool_call_id"], "r1");
            assert_eq!(tools[1]["tool_call_id"], "r2");

            sse_response_chunks(
                vec![
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"w1\",\"type\":\"function\",\"function\":{\"name\":\"write_op\",\"arguments\":\"{\\\"tag\\\":\\\"w1\\\"}\"}}]}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"w2\",\"type\":\"function\",\"function\":{\"name\":\"write_op\",\"arguments\":\"{\\\"tag\\\":\\\"w2\\\"}\"}}]}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n".to_string(),
                ],
                false,
            )
        }),
        // Final turn
        Box::new(|body| {
            let msgs = body["messages"].as_array().unwrap();
            let tools: Vec<&Value> = msgs.iter().filter(|m| m["role"] == "tool").collect();
            assert_eq!(tools.len(), 4);
            assert_eq!(tools[2]["tool_call_id"], "w1");
            assert_eq!(tools[3]["tool_call_id"], "w2");
            sse_response_chunks(
                vec![
                    "data: {\"choices\":[{\"delta\":{\"content\":\"并发与互斥均通过\"}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_string(),
                ],
                false,
            )
        }),
    ])
    .await;

    let mut registry = ToolRegistry::default();
    registry.register(Arc::new(TimedTool {
        name: "read_slow",
        access: ToolAccess::ReadOnly,
        delay: Duration::from_millis(120),
        active_count: Arc::clone(&read_active),
        max_active: Arc::clone(&read_max),
    }));
    registry.register(Arc::new(TimedTool {
        name: "read_fast",
        access: ToolAccess::ReadOnly,
        delay: Duration::from_millis(20),
        active_count: Arc::clone(&read_active),
        max_active: Arc::clone(&read_max),
    }));
    registry.register(Arc::new(TimedTool {
        name: "write_op",
        access: ToolAccess::WriteBranch,
        delay: Duration::from_millis(45),
        active_count: Arc::clone(&write_active),
        max_active: Arc::clone(&write_max),
    }));

    let runtime = AgentRuntime::with_default_config(build_provider(&base_url));
    let ctx = ToolContext::default();
    let (tx, _rx) = mpsc::channel(64);

    let start = Instant::now();
    let outcome = runtime
        .run_turn(
            vec![ChatMessage::user("concurrency test")],
            &registry,
            &ctx,
            None,
            tx,
            CancellationToken::new(),
        )
        .await;
    let _elapsed = start.elapsed();

    assert_eq!(outcome.finish_reason, Some(FinishReason::Stop));
    assert_eq!(
        read_max.load(Ordering::SeqCst),
        2,
        "ReadOnly tools must execute concurrently"
    );
    assert_eq!(
        write_max.load(Ordering::SeqCst),
        1,
        "WriteBranch tools must execute exclusively"
    );
}

struct BlockingTool {
    started: Arc<Notify>,
}

impl Tool for BlockingTool {
    fn name(&self) -> &'static str {
        "blocking_tool"
    }
    fn description(&self) -> &'static str {
        "waits forever"
    }
    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }
    fn parameters_schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn execute<'a>(
        &'a self,
        _args: Value,
        _ctx: &'a ToolContext,
    ) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            self.started.notify_waiters();
            futures::future::pending::<()>().await;
            unreachable!()
        })
    }
}

#[tokio::test]
async fn cancel_during_tool_execution_synthesizes_aborted_and_next_turn_avoids_400() {
    let started = Arc::new(Notify::new());
    let (base_url, _) = spawn_scripted_openai(vec![
        // Turn 1: issue 2 tool calls; user cancels mid-execution.
        Box::new(|_body| {
            sse_response_chunks(
                vec![
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c_block_1\",\"type\":\"function\",\"function\":{\"name\":\"blocking_tool\",\"arguments\":\"{}\"}}]}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"c_block_2\",\"type\":\"function\",\"function\":{\"name\":\"blocking_tool\",\"arguments\":\"{}\"}}]}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n".to_string(),
                ],
                false,
            )
        }),
        // Turn 2 (subsequent user message): strict OpenAI pairing validator -> returns 400 if any tool_call lacks matching tool_result!
        Box::new(|body| {
            let msgs = body["messages"].as_array().unwrap();
            let mut i = 0usize;
            while i < msgs.len() {
                if msgs[i]["role"] == "assistant" && msgs[i].get("tool_calls").is_some() {
                    let calls = msgs[i]["tool_calls"].as_array().unwrap();
                    for (offset, call) in calls.iter().enumerate() {
                        let expected_id = call["id"].as_str().unwrap();
                        let res = msgs.get(i + 1 + offset);
                        if res.map(|r| r["role"].as_str() == Some("tool") && r["tool_call_id"].as_str() == Some(expected_id)) != Some(true) {
                            return (StatusCode::BAD_REQUEST, "unpaired tool_call_id").into_response();
                        }
                    }
                    i += 1 + calls.len();
                } else {
                    i += 1;
                }
            }
            sse_response_chunks(
                vec![
                    "data: {\"choices\":[{\"delta\":{\"content\":\"下一轮正常续聊无400\"}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_string(),
                ],
                false,
            )
        }),
    ])
    .await;

    let mut registry = ToolRegistry::default();
    registry.register(Arc::new(BlockingTool {
        started: Arc::clone(&started),
    }));

    let runtime = AgentRuntime::with_default_config(build_provider(&base_url));
    let ctx = ToolContext::default();
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let started_waiter = Arc::clone(&started);
    tokio::spawn(async move {
        started_waiter.notified().await;
        tokio::time::sleep(Duration::from_millis(15)).await;
        cancel_trigger.cancel();
    });

    let (tx1, _rx1) = mpsc::channel(32);
    let outcome1 = runtime
        .run_turn(
            vec![ChatMessage::user("开始执行")],
            &registry,
            &ctx,
            None,
            tx1,
            cancel,
        )
        .await;

    assert!(outcome1.interrupted_reason.is_some());
    // Every emitted tool_call MUST have a matching aborted tool_result in outcome1.history!
    let tool_msgs: Vec<&ChatMessage> = outcome1
        .history
        .iter()
        .filter(|m| m.role == Role::Tool)
        .collect();
    assert_eq!(tool_msgs.len(), 2);
    assert_eq!(tool_msgs[0].tool_call_id.as_deref(), Some("c_block_1"));
    assert!(tool_msgs[0].content.contains(r#""aborted":true"#));
    assert_eq!(tool_msgs[1].tool_call_id.as_deref(), Some("c_block_2"));
    assert!(tool_msgs[1].content.contains(r#""aborted":true"#));

    // Next user turn with accumulated history succeeds without HTTP 400.
    let mut next_history = outcome1.history;
    next_history.push(ChatMessage::user("换个问题继续"));
    let (tx2, _rx2) = mpsc::channel(32);
    let outcome2 = runtime
        .run_turn(
            next_history,
            &registry,
            &ctx,
            None,
            tx2,
            CancellationToken::new(),
        )
        .await;
    assert_eq!(outcome2.finish_reason, Some(FinishReason::Stop));
    assert_eq!(outcome2.final_content, "下一轮正常续聊无400");
}

#[tokio::test]
async fn repeated_identical_tool_calls_emit_loop_warning_without_auto_aborting() {
    let make_calc_turn = |id: &'static str, args: &'static str| -> Box<dyn Fn(Value) -> Response + Send + Sync> {
        Box::new(move |_body| {
            let chunk = json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": id,
                            "type": "function",
                            "function": {
                                "name": "calc",
                                "arguments": args
                            }
                        }]
                    }
                }]
            });
            sse_response_chunks(
                vec![
                    format!("data: {chunk}\n\n"),
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n".to_string(),
                ],
                false,
            )
        })
    };

    // 4 consecutive semantically identical calls (note key order swapped on #2!) then final stop.
    // Must emit LoopWarning on repeat #3 and #4, and NEVER auto-abort!
    let (base_url, _) = spawn_scripted_openai(vec![
        make_calc_turn("rep1", r#"{"expression":"1+1","precision":2}"#),
        make_calc_turn("rep2", r#"{"precision":2,"expression":"1+1"}"#),
        make_calc_turn("rep3", r#"{"expression":"1+1","precision":2}"#),
        make_calc_turn("rep4", r#"{"expression":"1+1","precision":2}"#),
        Box::new(|_body| {
            sse_response_chunks(
                vec![
                    "data: {\"choices\":[{\"delta\":{\"content\":\"4轮后自行收敛=2.00\"}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_string(),
                ],
                false,
            )
        }),
    ])
    .await;

    let ctx = ToolContext::default();
    let registry = ToolRegistry::for_context(&ctx);
    let runtime = AgentRuntime::new(build_provider(&base_url), AgentConfig::default());
    let (tx, mut rx) = mpsc::channel(128);

    let outcome = runtime
        .run_turn(
            vec![ChatMessage::user("重复测试")],
            &registry,
            &ctx,
            None,
            tx,
            CancellationToken::new(),
        )
        .await;

    assert_eq!(outcome.finish_reason, Some(FinishReason::Stop));
    assert_eq!(outcome.tool_rounds, 4);
    assert_eq!(outcome.loop_warnings_emitted, 2); // fired at count 3 and count 4
    assert_eq!(outcome.final_content, "4轮后自行收敛=2.00");

    let mut warnings = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let StreamEvent::LoopWarning { repeat_count, .. } = ev {
            warnings.push(repeat_count);
        }
    }
    assert_eq!(warnings, vec![3, 4]);
}

#[tokio::test]
async fn mock_provider_tool_calc_persists_turns_to_transcript() {
    let dir = TempDir::new("phase3-mock-transcript");
    let store = TranscriptStore::new(dir.path());
    let target = AgentTranscriptTarget {
        store: store.clone(),
        case_id: None,
        branch: None,
        session_id: "sess-mock-tool".to_string(),
    };

    let ctx = ToolContext::default();
    let registry = ToolRegistry::for_context(&ctx);
    let runtime = AgentRuntime::with_default_config(Arc::new(MockProvider::with_delay(Duration::ZERO)));
    let (tx, _rx) = mpsc::channel(64);

    let outcome = runtime
        .run_turn(
            vec![ChatMessage::user("[tool-calc] 算一下 JOA 改善率")],
            &registry,
            &ctx,
            Some(&target),
            tx,
            CancellationToken::new(),
        )
        .await;

    assert_eq!(outcome.finish_reason, Some(FinishReason::Stop));
    assert_eq!(outcome.tool_rounds, 1);
    assert!(outcome.final_content.contains("75.0"));

    let loaded = store.load_session(None, None, "sess-mock-tool").expect("load");
    assert_eq!(loaded.parse_errors, 0);
    // AssistantTurn(tool_calls) + ToolResult + AssistantTurn(final)
    assert_eq!(loaded.records.len(), 3);
}
