use std::collections::HashMap;
use std::io::Read;
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eventsource_stream::Eventsource;
use futures::StreamExt;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

use clinical_os::config::{AppConfig, ProviderKind};
use clinical_os::protocol::{ChatMessage, FinishReason, HealthResponse, ResetResponse, StreamEvent};
use clinical_os::provider::openai_chat::OpenAiChatProvider;
use clinical_os::provider::Provider;
use clinical_os::server::{self, AppState};

#[derive(Debug, Clone)]
struct CapturedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

impl CapturedRequest {
    fn json_body(&self) -> Value {
        serde_json::from_str(&self.body).expect("upstream request body should be valid JSON")
    }
}

struct StubUpstream {
    base_url: String,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for StubUpstream {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_raw_upstream<F, Fut>(handler: F) -> StubUpstream
where
    F: Fn(usize, CapturedRequest, TcpStream) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let counter = Arc::new(AtomicUsize::new(0));
    let handler = Arc::new(handler);

    let reqs_ref = Arc::clone(&requests);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let reqs = Arc::clone(&reqs_ref);
            let counter = Arc::clone(&counter);
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let Some(req) = read_http_request(&mut socket).await else {
                    return;
                };
                let idx = counter.fetch_add(1, Ordering::SeqCst);
                reqs.lock().unwrap().push(req.clone());
                handler(idx, req, socket).await;
            });
        }
    });

    StubUpstream {
        base_url: format!("http://{addr}/v1"),
        requests,
        handle,
    }
}

async fn read_http_request(socket: &mut TcpStream) -> Option<CapturedRequest> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let header_end;

    loop {
        let n = socket.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }

    let header_text = String::from_utf8_lossy(&buf[..header_end - 4]);
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }

    let mut body_bytes = buf[header_end..].to_vec();
    while body_bytes.len() < content_length {
        let n = socket.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        body_bytes.extend_from_slice(&tmp[..n]);
    }
    body_bytes.truncate(content_length);

    Some(CapturedRequest {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body_bytes).to_string(),
    })
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn write_sse_headers(socket: &mut TcpStream) {
    let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
    socket.write_all(headers.as_bytes()).await.unwrap();
    socket.flush().await.unwrap();
}

async fn write_sse_headers_keep_open(socket: &mut TcpStream) {
    let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\n\r\n";
    socket.write_all(headers.as_bytes()).await.unwrap();
    socket.flush().await.unwrap();
}

struct TestServer {
    base_url: String,
    state: Arc<AppState>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_clinical_server(
    upstream_base_url: String,
    model: &str,
    api_key: Option<String>,
    idle_timeout: Duration,
) -> TestServer {
    let config = AppConfig {
        port: 0,
        provider: ProviderKind::OpenAiChat,
        base_url: upstream_base_url.clone(),
        model: model.to_string(),
        api_key_env: "DEEPSEEK_API_KEY".to_string(),
        api_key: api_key.clone(),
        idle_timeout,
        ..AppConfig::default()
    };
    let provider: Arc<dyn Provider> = Arc::new(
        OpenAiChatProvider::new(upstream_base_url, model.to_string(), api_key, idle_timeout)
            .expect("build OpenAiChatProvider"),
    );
    let state = AppState::new(config, provider);
    let router = server::build_router(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    TestServer {
        base_url: format!("http://{addr}"),
        state,
        handle,
    }
}

fn direct_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build loopback client")
}

async fn post_chat_events(
    client: &reqwest::Client,
    server_url: &str,
    message: &str,
) -> Vec<StreamEvent> {
    let resp = client
        .post(format!("{server_url}/api/chat"))
        .json(&json!({ "message": message }))
        .send()
        .await
        .expect("POST /api/chat");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    let mut sse = Box::pin(resp.bytes_stream().eventsource());
    let mut events = Vec::new();
    while let Some(item) = sse.next().await {
        let ev = item.expect("valid SSE frame from server");
        let parsed: StreamEvent =
            serde_json::from_str(&ev.data).expect("valid StreamEvent JSON from server");
        events.push(parsed);
    }
    events
}

fn collect_reasoning(events: &[StreamEvent]) -> String {
    events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::ReasoningDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn collect_content(events: &[StreamEvent]) -> String {
    events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::ContentDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn sse_delta_frame(delta: Value, finish_reason: Option<&str>) -> String {
    let payload = json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason
        }]
    });
    format!("data: {payload}\n\n")
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn edge_01_non_sse_application_json_fallback_both_modes() {
    let upstream = spawn_raw_upstream(|idx, _req, mut socket| async move {
        let body = if idx == 0 {
            json!({
                "id": "cmpl-1",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "reasoning_content": "先排除急性冠脉综合征",
                        "content": "建议立刻查心电图。"
                    },
                    "finish_reason": "stop"
                }]
            })
            .to_string()
        } else {
            json!({
                "id": "cmpl-2",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "<think>评估出血风险</think>暂不盲目溶栓。"
                    },
                    "finish_reason": "stop"
                }]
            })
            .to_string()
        };

        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        socket.write_all(resp.as_bytes()).await.unwrap();
        socket.flush().await.unwrap();
    })
    .await;

    let server = spawn_clinical_server(
        upstream.base_url.clone(),
        "test-model",
        None,
        Duration::from_secs(5),
    )
    .await;
    let client = direct_http_client();

    let ev1 = post_chat_events(&client, &server.base_url, "胸痛2小时").await;
    assert_eq!(collect_reasoning(&ev1), "先排除急性冠脉综合征");
    assert_eq!(collect_content(&ev1), "建议立刻查心电图。");
    assert_eq!(
        ev1.last(),
        Some(&StreamEvent::Done {
            finish_reason: FinishReason::Stop
        })
    );

    let ev2 = post_chat_events(&client, &server.base_url, "能否溶栓？").await;
    assert_eq!(collect_reasoning(&ev2), "评估出血风险");
    assert_eq!(collect_content(&ev2), "暂不盲目溶栓。");
    assert_eq!(
        ev2.last(),
        Some(&StreamEvent::Done {
            finish_reason: FinishReason::Stop
        })
    );

    assert_eq!(
        server.state.history_snapshot(),
        vec![
            ChatMessage::user("胸痛2小时"),
            ChatMessage::assistant("建议立刻查心电图。"),
            ChatMessage::user("能否溶栓？"),
            ChatMessage::assistant("暂不盲目溶栓。"),
        ]
    );
}

#[tokio::test]
async fn edge_02_empty_sse_stream_emits_error_and_leaves_history_untouched() {
    let upstream = spawn_raw_upstream(|_idx, _req, mut socket| async move {
        write_sse_headers(&mut socket).await;
        let _ = socket.shutdown().await;
    })
    .await;

    let server = spawn_clinical_server(
        upstream.base_url.clone(),
        "test-model",
        None,
        Duration::from_secs(5),
    )
    .await;
    let client = direct_http_client();

    let events = post_chat_events(&client, &server.base_url, "测试空流").await;
    assert_eq!(events.len(), 1);
    assert!(matches!(events[0], StreamEvent::Error { .. }));
    assert!(server.state.history_snapshot().is_empty());
    assert!(!server.state.is_turn_active());
}

#[tokio::test]
async fn edge_03_keep_open_sse_after_done_or_stop_finishes_promptly() {
    let keep_open_notify = Arc::new(Notify::new());
    let notify_clone = Arc::clone(&keep_open_notify);

    let upstream = spawn_raw_upstream(move |idx, _req, mut socket| {
        let notify = Arc::clone(&notify_clone);
        async move {
            write_sse_headers_keep_open(&mut socket).await;
            if idx == 0 {
                let frame = sse_delta_frame(json!({"content": "第一轮完成"}), None);
                socket.write_all(frame.as_bytes()).await.unwrap();
                socket.write_all(b"data: [DONE]\n\n").await.unwrap();
            } else {
                let frame = sse_delta_frame(json!({"content": "第二轮完成"}), Some("stop"));
                socket.write_all(frame.as_bytes()).await.unwrap();
            }
            socket.flush().await.unwrap();
            // Keep TCP socket open indefinitely (far longer than 2s test window / 3s idle_timeout).
            notify.notified().await;
        }
    })
    .await;

    let server = spawn_clinical_server(
        upstream.base_url.clone(),
        "test-model",
        None,
        Duration::from_secs(3),
    )
    .await;
    let client = direct_http_client();

    let start1 = Instant::now();
    let ev1 = post_chat_events(&client, &server.base_url, "轮次1").await;
    assert!(
        start1.elapsed() < Duration::from_millis(800),
        "keep-open [DONE] took {:?}",
        start1.elapsed()
    );
    assert_eq!(collect_content(&ev1), "第一轮完成");
    assert_eq!(
        ev1.last(),
        Some(&StreamEvent::Done {
            finish_reason: FinishReason::Stop
        })
    );

    let start2 = Instant::now();
    let ev2 = post_chat_events(&client, &server.base_url, "轮次2").await;
    assert!(
        start2.elapsed() < Duration::from_millis(800),
        "keep-open finish_reason=stop took {:?}",
        start2.elapsed()
    );
    assert_eq!(collect_content(&ev2), "第二轮完成");
    assert_eq!(
        ev2.last(),
        Some(&StreamEvent::Done {
            finish_reason: FinishReason::Stop
        })
    );

    keep_open_notify.notify_waiters();
}

#[tokio::test]
async fn edge_04_finish_reason_length_without_done_commits_content() {
    let upstream = spawn_raw_upstream(|_idx, _req, mut socket| async move {
        write_sse_headers(&mut socket).await;
        let f1 = sse_delta_frame(json!({"content": "禁忌症包括：1. 活动性出血；"}), None);
        let f2 = sse_delta_frame(json!({"content": "2. 近期颅内"}), Some("length"));
        socket.write_all(f1.as_bytes()).await.unwrap();
        socket.write_all(f2.as_bytes()).await.unwrap();
        socket.flush().await.unwrap();
        // Deliberately omit `data: [DONE]` and close stream.
    })
    .await;

    let server = spawn_clinical_server(
        upstream.base_url.clone(),
        "test-model",
        None,
        Duration::from_secs(5),
    )
    .await;
    let client = direct_http_client();

    let events = post_chat_events(&client, &server.base_url, "列出禁忌症").await;
    assert_eq!(collect_content(&events), "禁忌症包括：1. 活动性出血；2. 近期颅内");
    assert_eq!(
        events.last(),
        Some(&StreamEvent::Done {
            finish_reason: FinishReason::Length
        })
    );
    assert_eq!(
        server.state.history_snapshot(),
        vec![
            ChatMessage::user("列出禁忌症"),
            ChatMessage::assistant("禁忌症包括：1. 活动性出血；2. 近期颅内"),
        ]
    );
}

#[tokio::test]
async fn edge_06_08_10_sse_framing_unknown_fields_malformed_and_split_utf8() {
    let upstream = spawn_raw_upstream(|_idx, _req, mut socket| async move {
        write_sse_headers(&mut socket).await;

        // Frame 1 & 2: CRLF + no space after `data:` + unknown `timings`/custom fields + malformed JSON frame
        let f1 = json!({
            "id": "1",
            "timings": {"predicted_ms": 12.3},
            "custom_ext": {"vendor": "strata"},
            "choices": [{"index": 0, "delta": {"content": "中医"}, "finish_reason": null}]
        })
        .to_string();
        let f2 = json!({
            "id": "2",
            "choices": [{"index": 0, "delta": {"content": "辨证"}, "finish_reason": null}]
        })
        .to_string();

        let multi_chunk = format!(
            "data:{f1}\r\n\r\ndata: {{not-valid-json}}\r\n\r\ndata: {f2}\r\n\r\n"
        );
        socket.write_all(multi_chunk.as_bytes()).await.unwrap();
        socket.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;

        // Frame 3: multi-byte Chinese + 4-byte emoji split across raw TCP byte boundaries & split line!
        let f3 = sse_delta_frame(json!({"content": "脉象🩺平稳"}), None);
        let bytes = f3.as_bytes();
        // Find the byte offset inside the multi-byte character '脉' or '🩺' to force mid-char TCP splits.
        let emoji_pos = f3.find('🩺').expect("emoji present");
        let split_a = emoji_pos + 1; // 1 byte into 4-byte emoji
        let split_b = emoji_pos + 3; // 3 bytes into 4-byte emoji

        socket.write_all(&bytes[..split_a]).await.unwrap();
        socket.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;

        socket.write_all(&bytes[split_a..split_b]).await.unwrap();
        socket.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;

        socket.write_all(&bytes[split_b..]).await.unwrap();
        socket.write_all(b"data:[DONE]\r\n\r\n").await.unwrap();
        socket.flush().await.unwrap();
    })
    .await;

    let server = spawn_clinical_server(
        upstream.base_url.clone(),
        "test-model",
        None,
        Duration::from_secs(5),
    )
    .await;
    let client = direct_http_client();

    let events = post_chat_events(&client, &server.base_url, "四诊合参").await;
    assert_eq!(collect_content(&events), "中医辨证脉象🩺平稳");
    assert!(!collect_content(&events).contains('\u{FFFD}'));
    assert_eq!(
        events.last(),
        Some(&StreamEvent::Done {
            finish_reason: FinishReason::Stop
        })
    );
}

#[tokio::test]
async fn edge_07_22_comment_heartbeats_ignored_and_refresh_idle_timeout() {
    let upstream = spawn_raw_upstream(|_idx, _req, mut socket| async move {
        write_sse_headers(&mut socket).await;
        // idle_timeout is 350ms; send `: ping` / `: keep-alive` every 120ms for 600ms (> 350ms total).
        for i in 0..5 {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let ping = if i % 2 == 0 {
                b": ping\n\n".as_slice()
            } else {
                b": keep-alive\r\n\r\n".as_slice()
            };
            if socket.write_all(ping).await.is_err() {
                return;
            }
            let _ = socket.flush().await;
        }
        let frame = sse_delta_frame(json!({"content": "长思考后输出"}), Some("stop"));
        socket.write_all(frame.as_bytes()).await.unwrap();
        socket.write_all(b"data: [DONE]\n\n").await.unwrap();
        socket.flush().await.unwrap();
    })
    .await;

    let server = spawn_clinical_server(
        upstream.base_url.clone(),
        "test-model",
        None,
        Duration::from_millis(350),
    )
    .await;
    let client = direct_http_client();

    let events = post_chat_events(&client, &server.base_url, "长病历").await;
    assert_eq!(collect_content(&events), "长思考后输出");
    assert_eq!(
        events.last(),
        Some(&StreamEvent::Done {
            finish_reason: FinishReason::Stop
        })
    );
}

#[tokio::test]
async fn edge_09_11_null_content_reasoning_separation_and_multi_turn_history_excludes_reasoning() {
    let upstream = spawn_raw_upstream(|idx, _req, mut socket| async move {
        write_sse_headers(&mut socket).await;
        if idx == 0 {
            let r1 = sse_delta_frame(
                json!({"content": null, "reasoning_content": "PRIVATE_REASONING_ALPHA"}),
                None,
            );
            let r2 = sse_delta_frame(
                json!({"content": "", "reasoning_content": "_BETA"}),
                None,
            );
            let c1 = sse_delta_frame(
                json!({"content": "正式回答：建议低盐饮食。", "reasoning_content": null}),
                Some("stop"),
            );
            socket.write_all(r1.as_bytes()).await.unwrap();
            socket.write_all(r2.as_bytes()).await.unwrap();
            socket.write_all(c1.as_bytes()).await.unwrap();
            socket.write_all(b"data: [DONE]\n\n").await.unwrap();
        } else {
            let c2 = sse_delta_frame(json!({"content": "每日钠摄入<2g。"}), Some("stop"));
            socket.write_all(c2.as_bytes()).await.unwrap();
            socket.write_all(b"data: [DONE]\n\n").await.unwrap();
        }
        socket.flush().await.unwrap();
    })
    .await;

    let server = spawn_clinical_server(
        upstream.base_url.clone(),
        "test-model",
        None,
        Duration::from_secs(5),
    )
    .await;
    let client = direct_http_client();

    let ev1 = post_chat_events(&client, &server.base_url, "高血压怎么吃？").await;
    assert_eq!(collect_reasoning(&ev1), "PRIVATE_REASONING_ALPHA_BETA");
    assert_eq!(collect_content(&ev1), "正式回答：建议低盐饮食。");
    assert_eq!(
        ev1.last(),
        Some(&StreamEvent::Done {
            finish_reason: FinishReason::Stop
        })
    );

    let ev2 = post_chat_events(&client, &server.base_url, "具体几克？").await;
    assert_eq!(collect_content(&ev2), "每日钠摄入<2g。");

    let reqs = upstream.requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    let turn2_body = reqs[1].json_body();
    let messages = turn2_body["messages"].as_array().unwrap();
    assert_eq!(
        messages,
        &vec![
            json!({"role": "user", "content": "高血压怎么吃？"}),
            json!({"role": "assistant", "content": "正式回答：建议低盐饮食。"}),
            json!({"role": "user", "content": "具体几克？"}),
        ]
    );
    assert!(!reqs[1].body.contains("PRIVATE_REASONING"));
}

#[tokio::test]
async fn edge_12_inline_think_split_across_chunks_and_unclosed_think_at_eof() {
    let upstream = spawn_raw_upstream(|idx, _req, mut socket| async move {
        write_sse_headers(&mut socket).await;
        if idx == 0 {
            let chunks = [
                "<thi",
                "nk>思考片段A",
                "</th",
                "ink>正文第一段",
            ];
            for ch in chunks {
                let frame = sse_delta_frame(json!({"content": ch}), None);
                socket.write_all(frame.as_bytes()).await.unwrap();
                socket.flush().await.unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            socket.write_all(b"data: [DONE]\n\n").await.unwrap();
        } else {
            let chunks = ["前文", "<think>未闭合的思考内容"];
            for ch in chunks {
                let frame = sse_delta_frame(json!({"content": ch}), None);
                socket.write_all(frame.as_bytes()).await.unwrap();
                socket.flush().await.unwrap();
            }
            socket.write_all(b"data: [DONE]\n\n").await.unwrap();
        }
        socket.flush().await.unwrap();
    })
    .await;

    let server = spawn_clinical_server(
        upstream.base_url.clone(),
        "test-model",
        None,
        Duration::from_secs(5),
    )
    .await;
    let client = direct_http_client();

    let ev1 = post_chat_events(&client, &server.base_url, "测试标签拆分").await;
    assert_eq!(collect_reasoning(&ev1), "思考片段A");
    assert_eq!(collect_content(&ev1), "正文第一段");
    assert_eq!(
        ev1.last(),
        Some(&StreamEvent::Done {
            finish_reason: FinishReason::Stop
        })
    );

    let ev2 = post_chat_events(&client, &server.base_url, "测试未闭合标签").await;
    assert_eq!(collect_reasoning(&ev2), "未闭合的思考内容");
    assert_eq!(collect_content(&ev2), "前文");
    assert_eq!(
        ev2.last(),
        Some(&StreamEvent::Done {
            finish_reason: FinishReason::Stop
        })
    );
}

#[tokio::test]
async fn edge_14_19_mid_stream_eof_interrupted_no_retry_and_recovery() {
    let upstream = spawn_raw_upstream(|idx, _req, mut socket| async move {
        write_sse_headers(&mut socket).await;
        if idx == 0 {
            let f1 = sse_delta_frame(json!({"content": "半截输出"}), None);
            socket.write_all(f1.as_bytes()).await.unwrap();
            socket.flush().await.unwrap();
            // Drop socket abruptly without [DONE] or finish_reason.
        } else {
            let f2 = sse_delta_frame(json!({"content": "下一轮恢复成功"}), Some("stop"));
            socket.write_all(f2.as_bytes()).await.unwrap();
            socket.write_all(b"data: [DONE]\n\n").await.unwrap();
            socket.flush().await.unwrap();
        }
    })
    .await;

    let server = spawn_clinical_server(
        upstream.base_url.clone(),
        "test-model",
        None,
        Duration::from_secs(5),
    )
    .await;
    let client = direct_http_client();

    let ev1 = post_chat_events(&client, &server.base_url, "第一轮中途断流").await;
    assert_eq!(collect_content(&ev1), "半截输出");
    assert!(matches!(ev1.last(), Some(StreamEvent::Interrupted { .. })));
    assert_eq!(
        upstream.requests.lock().unwrap().len(),
        1,
        "must not auto-retry after emitting visible delta"
    );
    assert!(
        server.state.history_snapshot().is_empty(),
        "interrupted turn must not pollute history"
    );
    assert!(!server.state.is_turn_active());

    let ev2 = post_chat_events(&client, &server.base_url, "恢复测试").await;
    assert_eq!(collect_content(&ev2), "下一轮恢复成功");
    assert_eq!(
        ev2.last(),
        Some(&StreamEvent::Done {
            finish_reason: FinishReason::Stop
        })
    );
}

#[tokio::test]
async fn edge_22_19_real_idle_timeout_before_and_after_delta_then_recover() {
    let upstream = spawn_raw_upstream(|idx, _req, mut socket| async move {
        write_sse_headers_keep_open(&mut socket).await;
        if idx == 0 {
            // Silent forever -> idle_timeout before any delta -> Error
            tokio::time::sleep(Duration::from_secs(5)).await;
        } else if idx == 1 {
            // Emits one delta, then silent forever -> idle_timeout -> Interrupted
            let f1 = sse_delta_frame(json!({"content": "已输出部分"}), None);
            socket.write_all(f1.as_bytes()).await.unwrap();
            socket.flush().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        } else {
            let f2 = sse_delta_frame(json!({"content": "超时后已恢复"}), Some("stop"));
            socket.write_all(f2.as_bytes()).await.unwrap();
            socket.write_all(b"data: [DONE]\n\n").await.unwrap();
            socket.flush().await.unwrap();
        }
    })
    .await;

    let server = spawn_clinical_server(
        upstream.base_url.clone(),
        "test-model",
        None,
        Duration::from_millis(200),
    )
    .await;
    let client = direct_http_client();

    let ev1 = post_chat_events(&client, &server.base_url, "首包超时").await;
    assert!(matches!(ev1.last(), Some(StreamEvent::Error { .. })));
    assert!(server.state.history_snapshot().is_empty());
    assert!(!server.state.is_turn_active());

    let ev2 = post_chat_events(&client, &server.base_url, "中途超时").await;
    assert_eq!(collect_content(&ev2), "已输出部分");
    assert!(matches!(ev2.last(), Some(StreamEvent::Interrupted { .. })));
    assert!(server.state.history_snapshot().is_empty());
    assert!(!server.state.is_turn_active());

    let ev3 = post_chat_events(&client, &server.base_url, "超时后恢复").await;
    assert_eq!(collect_content(&ev3), "超时后已恢复");
    assert_eq!(
        ev3.last(),
        Some(&StreamEvent::Done {
            finish_reason: FinishReason::Stop
        })
    );
}

#[tokio::test]
async fn edge_20_21_client_abort_drops_upstream_promptly_and_unlocks_next_turn() {
    let upstream_closed = Arc::new(Notify::new());
    let closed_clone = Arc::clone(&upstream_closed);

    let upstream = spawn_raw_upstream(move |idx, _req, mut socket| {
        let closed_notify = Arc::clone(&closed_clone);
        async move {
            write_sse_headers_keep_open(&mut socket).await;
            if idx == 0 {
                let first = sse_delta_frame(json!({"content": "第一段"}), None);
                socket.write_all(first.as_bytes()).await.unwrap();
                socket.flush().await.unwrap();

                // Stream chunks slowly and detect when client/backend closes upstream socket.
                for i in 0..100 {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    let frame = sse_delta_frame(json!({"content": format!("第{i}段")}), None);
                    if socket.write_all(frame.as_bytes()).await.is_err()
                        || socket.flush().await.is_err()
                    {
                        closed_notify.notify_waiters();
                        return;
                    }
                }
            } else {
                let frame = sse_delta_frame(json!({"content": "取消后立即恢复"}), Some("stop"));
                socket.write_all(frame.as_bytes()).await.unwrap();
                socket.write_all(b"data: [DONE]\n\n").await.unwrap();
                socket.flush().await.unwrap();
            }
        }
    })
    .await;

    let server = spawn_clinical_server(
        upstream.base_url.clone(),
        "test-model",
        None,
        Duration::from_secs(5),
    )
    .await;
    let client = direct_http_client();

    let resp = client
        .post(format!("{}/api/chat", server.base_url))
        .json(&json!({ "message": "长回复测试取消" }))
        .send()
        .await
        .unwrap();
    let mut sse = Box::pin(resp.bytes_stream().eventsource());

    let first_ev = sse.next().await.expect("first event").expect("valid SSE");
    assert!(first_ev.data.contains("第一段"));

    // Simulate browser clicking Stop / closing SSE response mid-stream.
    let drop_at = Instant::now();
    drop(sse);

    tokio::time::timeout(Duration::from_secs(1), upstream_closed.notified())
        .await
        .expect("upstream socket should close promptly after client abort");
    assert!(drop_at.elapsed() < Duration::from_secs(1));

    // Wait briefly for TurnGuard/StreamDropGuard release if needed, then verify immediate next turn.
    let ev2 = post_chat_events(&client, &server.base_url, "只回复：已恢复").await;
    assert_eq!(collect_content(&ev2), "取消后立即恢复");
    assert_eq!(
        ev2.last(),
        Some(&StreamEvent::Done {
            finish_reason: FinishReason::Stop
        })
    );
    assert_eq!(
        server.state.history_snapshot(),
        vec![
            ChatMessage::user("只回复：已恢复"),
            ChatMessage::assistant("取消后立即恢复"),
        ]
    );
}

#[tokio::test]
async fn edge_24_and_reset_cancels_active_turn_and_clears_history() {
    let upstream_closed = Arc::new(Notify::new());
    let closed_clone = Arc::clone(&upstream_closed);

    let upstream = spawn_raw_upstream(move |idx, _req, mut socket| {
        let closed_notify = Arc::clone(&closed_clone);
        async move {
            write_sse_headers_keep_open(&mut socket).await;
            if idx == 0 {
                let f = sse_delta_frame(json!({"content": "历史第一句"}), Some("stop"));
                socket.write_all(f.as_bytes()).await.unwrap();
                socket.write_all(b"data: [DONE]\n\n").await.unwrap();
                socket.flush().await.unwrap();
            } else if idx == 1 {
                let f = sse_delta_frame(json!({"content": "将被reset中断"}), None);
                socket.write_all(f.as_bytes()).await.unwrap();
                socket.flush().await.unwrap();
                for i in 0..100 {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    let f = sse_delta_frame(json!({"content": format!("续{i}")}), None);
                    if socket.write_all(f.as_bytes()).await.is_err()
                        || socket.flush().await.is_err()
                    {
                        closed_notify.notify_waiters();
                        return;
                    }
                }
            } else {
                let f = sse_delta_frame(json!({"content": "重置后新会话"}), Some("stop"));
                socket.write_all(f.as_bytes()).await.unwrap();
                socket.write_all(b"data: [DONE]\n\n").await.unwrap();
                socket.flush().await.unwrap();
            }
        }
    })
    .await;

    let server = spawn_clinical_server(
        upstream.base_url.clone(),
        "test-model",
        None,
        Duration::from_secs(5),
    )
    .await;
    let client = direct_http_client();

    // Check GET /api/health
    let health_resp: HealthResponse = client
        .get(format!("{}/api/health", server.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(health_resp.ok);
    assert_eq!(health_resp.provider, "openai-chat");
    assert_eq!(health_resp.model, "test-model");

    // Turn 1 builds history
    let _ = post_chat_events(&client, &server.base_url, "先建立历史").await;
    assert_eq!(server.state.history_snapshot().len(), 2);

    // Turn 2 starts streaming, then /api/reset cancels it and clears history
    let resp2 = client
        .post(format!("{}/api/chat", server.base_url))
        .json(&json!({ "message": "在途生成" }))
        .send()
        .await
        .unwrap();
    let mut sse2 = Box::pin(resp2.bytes_stream().eventsource());
    let first = sse2.next().await.unwrap().unwrap();
    assert!(first.data.contains("将被reset中断"));

    let reset_resp: ResetResponse = client
        .post(format!("{}/api/reset", server.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(reset_resp.ok);

    tokio::time::timeout(Duration::from_secs(1), upstream_closed.notified())
        .await
        .expect("reset should cancel active upstream stream promptly");

    // Drain remaining SSE stream on Turn 2; must terminate without committing history.
    while let Some(_item) = sse2.next().await {}
    assert!(server.state.history_snapshot().is_empty());
    assert!(!server.state.is_turn_active());

    // Turn 3 starts with a clean history
    let ev3 = post_chat_events(&client, &server.base_url, "新话题").await;
    assert_eq!(collect_content(&ev3), "重置后新会话");
    let reqs = upstream.requests.lock().unwrap();
    let turn3_msgs = reqs[2].json_body()["messages"].as_array().unwrap().clone();
    assert_eq!(turn3_msgs, vec![json!({"role": "user", "content": "新话题"})]);
}

#[test]
fn dod_4_binary_port_conflict_outputs_readable_chinese_error() {
    let occupied = StdTcpListener::bind("127.0.0.1:0").expect("bind test port");
    let port = occupied.local_addr().unwrap().port();

    let output = Command::new(env!("CARGO_BIN_EXE_clinical-os"))
        .args(["--provider", "mock", "--port", &port.to_string()])
        .output()
        .expect("run clinical-os binary");

    assert!(!output.status.success(), "expected non-zero exit on port conflict");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("已被占用"),
        "expected readable Chinese port-conflict hint containing '已被占用', got: {stderr}"
    );
}

#[test]
fn edge_25_26_binary_missing_api_key_outputs_readable_chinese_error() {
    let temp_dir = std::env::temp_dir().join(format!(
        "clinical_os_missing_key_test_{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&temp_dir);

    let output = Command::new(env!("CARGO_BIN_EXE_clinical-os"))
        .current_dir(&temp_dir)
        .env_remove("DEFINITELY_MISSING_KEY_XYZ")
        .args([
            "--provider",
            "openai-chat",
            "--base-url",
            "https://example.com/v1",
            "--api-key-env",
            "DEFINITELY_MISSING_KEY_XYZ",
        ])
        .output()
        .expect("run clinical-os binary");

    let _ = std::fs::remove_dir_all(&temp_dir);

    assert!(
        !output.status.success(),
        "expected non-zero exit when API key is missing for non-loopback endpoint"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("缺少 API Key") && stderr.contains("DEFINITELY_MISSING_KEY_XYZ"),
        "expected readable Chinese missing-API-key error, got: {stderr}"
    );
}

#[tokio::test]
async fn edge_25_26_binary_loopback_bypasses_proxy_and_omits_auth_header_when_key_missing() {
    let upstream = spawn_raw_upstream(|_idx, _req, mut socket| async move {
        write_sse_headers(&mut socket).await;
        let f = sse_delta_frame(json!({"content": "直连回环成功"}), Some("stop"));
        socket.write_all(f.as_bytes()).await.unwrap();
        socket.write_all(b"data: [DONE]\n\n").await.unwrap();
        socket.flush().await.unwrap();
    })
    .await;

    // Pick a free ephemeral port for the binary server, then release before spawning.
    let probe = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let server_port = probe.local_addr().unwrap().port();
    drop(probe);

    let temp_dir = std::env::temp_dir().join(format!(
        "clinical_os_loopback_proxy_test_{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&temp_dir);

    let mut child = Command::new(env!("CARGO_BIN_EXE_clinical-os"))
        .current_dir(&temp_dir)
        .env_remove("DEFINITELY_MISSING_KEY_XYZ")
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("ALL_PROXY", "http://127.0.0.1:1")
        .args([
            "--provider",
            "openai-chat",
            "--port",
            &server_port.to_string(),
            "--base-url",
            &upstream.base_url,
            "--model",
            "local-strata-test",
            "--api-key-env",
            "DEFINITELY_MISSING_KEY_XYZ",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn clinical-os binary");

    let stderr_pipe = child.stderr.take().unwrap();
    let _guard = ChildGuard(child);
    let server_url = format!("http://127.0.0.1:{server_port}");
    let client = direct_http_client();

    // Wait until /api/health responds.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(resp) = client.get(format!("{server_url}/api/health")).send().await {
            if resp.status().is_success() {
                break;
            }
        }
        if Instant::now() >= deadline {
            let mut buf = String::new();
            let mut reader = stderr_pipe;
            let _ = reader.read_to_string(&mut buf);
            panic!("clinical-os binary did not become healthy in time; stderr: {buf}");
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    let events = post_chat_events(&client, &server_url, "测试无代理无鉴权直连").await;
    assert_eq!(collect_content(&events), "直连回环成功");
    assert_eq!(
        events.last(),
        Some(&StreamEvent::Done {
            finish_reason: FinishReason::Stop
        })
    );

    let reqs = upstream.requests.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(reqs[0].path, "/v1/chat/completions");
    assert!(
        !reqs[0].headers.contains_key("authorization"),
        "loopback without API key must not send Authorization header, got headers: {:?}",
        reqs[0].headers
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}
