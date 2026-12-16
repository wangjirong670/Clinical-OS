use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clinical_os::agent::compact::{
    split_history_for_compaction, DERIVED_SUMMARY_ASSISTANT_ACK, DERIVED_SUMMARY_USER_PREFIX,
};
use clinical_os::api::sessions::reconstruct_chat_history_from_records;
use clinical_os::config::{AppConfig, ProviderKind};
use clinical_os::protocol::{
    ChatMessage, FinishReason, Role, StreamEvent, TokenUsage, ToolCall, ToolCallFunction,
};
use clinical_os::provider::{ChatRequestOptions, Provider};
use clinical_os::server::{self, AppState};
use clinical_os::tools::ToolDefinitionSpec;
use clinical_os::transcript::{TranscriptRecord, TranscriptStore};
use futures::future::BoxFuture;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

type ScriptFn = Box<
    dyn FnMut(
            Vec<ChatMessage>,
            Vec<ToolDefinitionSpec>,
            mpsc::Sender<StreamEvent>,
            CancellationToken,
        ) -> BoxFuture<'static, ()>
        + Send,
>;

struct ScriptedProvider {
    scripts: Mutex<VecDeque<ScriptFn>>,
    recorded_calls: Mutex<Vec<(Vec<ChatMessage>, usize)>>,
}

impl ScriptedProvider {
    fn new(scripts: Vec<ScriptFn>) -> Arc<Self> {
        Arc::new(Self {
            scripts: Mutex::new(VecDeque::from(scripts)),
            recorded_calls: Mutex::new(Vec::new()),
        })
    }

    fn recorded(&self) -> Vec<(Vec<ChatMessage>, usize)> {
        self.recorded_calls.lock().unwrap().clone()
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
        self.stream_chat_with_options(
            messages,
            Vec::new(),
            None,
            ChatRequestOptions::default(),
            tx,
            cancel,
        )
    }

    fn stream_chat_with_options<'a>(
        &'a self,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinitionSpec>,
        _tool_choice: Option<String>,
        _options: ChatRequestOptions,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        self.recorded_calls
            .lock()
            .unwrap()
            .push((messages.clone(), tools.len()));
        let script = self
            .scripts
            .lock()
            .unwrap()
            .pop_front()
            .expect("scripted provider ran out of turns");
        let mut s = script;
        s(messages, tools, tx, cancel)
    }
}

async fn spawn_test_server(
    data_dir: Option<PathBuf>,
    context_window_tokens: Option<u64>,
    provider: Arc<dyn Provider>,
) -> (String, Arc<AppState>, tokio::task::JoinHandle<()>) {
    let config = AppConfig {
        port: 0,
        provider: ProviderKind::Mock,
        base_url: "http://127.0.0.1:8080/v1".to_string(),
        model: "test-compact-model".to_string(),
        api_key: None,
        idle_timeout: Duration::from_secs(10),
        data_dir,
        context_window_tokens,
        ..AppConfig::default()
    };
    let state = AppState::new(config, provider);
    let router = server::build_router(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{addr}"), state, handle)
}

fn parse_sse_events(body: &str) -> Result<Vec<StreamEvent>, String> {
    let mut events = Vec::new();
    for frame in body.split("\n\n") {
        let Some(line) = frame.lines().find(|l| l.starts_with("data:")) else {
            continue;
        };
        let json_str = line.strip_prefix("data:").unwrap_or("").trim();
        if json_str.is_empty() || json_str == "[DONE]" {
            continue;
        }
        let ev = serde_json::from_str::<StreamEvent>(json_str)
            .map_err(|err| format!("畸形 SSE 帧: {err}: {json_str}"))?;
        events.push(ev);
    }
    Ok(events)
}

fn temp_data_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("clinical_os_{tag}_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn split_history_preserves_atomic_tool_call_pairs_and_skips_short() {
    let short = vec![
        ChatMessage::user("u1"),
        ChatMessage::assistant("a1"),
        ChatMessage::user("u2"),
        ChatMessage::assistant("a2"),
    ];
    assert!(split_history_for_compaction(&short, 2).is_none());

    let with_tools = vec![
        ChatMessage::system("sys"),
        ChatMessage::user("u1"),
        ChatMessage::assistant("a1"),
        ChatMessage::user("u2"),
        ChatMessage::assistant_tool_calls(
            "calling",
            vec![ToolCall {
                id: "call_1".into(),
                kind: "function".into(),
                function: ToolCallFunction {
                    name: "calc".into(),
                    arguments: "{\"expression\":\"1+1\"}".into(),
                },
            }],
        ),
        ChatMessage::tool_result("call_1", "{\"result\":2}"),
    ];
    let (to_fold, kept) = split_history_for_compaction(&with_tools, 2).unwrap();
    assert_eq!(to_fold.len(), 3);
    assert_eq!(kept.len(), 2);
    assert_eq!(kept[0].role, Role::Assistant);
    assert_eq!(kept[1].role, Role::Tool);
}

#[tokio::test]
async fn manual_compact_endpoint_and_slash_command_work_and_skip_short_history() {
    let data_dir = temp_data_dir("manual_compact");
    let provider = ScriptedProvider::new(vec![
        // Turn 1
        Box::new(|_msgs, _tools, tx, _cancel| {
            Box::pin(async move {
                let _ = tx.send(StreamEvent::ContentDelta { text: "r1".into() }).await;
                let _ = tx.send(StreamEvent::Done { finish_reason: FinishReason::Stop }).await;
            })
        }),
        // Turn 2
        Box::new(|_msgs, _tools, tx, _cancel| {
            Box::pin(async move {
                let _ = tx.send(StreamEvent::ContentDelta { text: "r2".into() }).await;
                let _ = tx.send(StreamEvent::Done { finish_reason: FinishReason::Stop }).await;
            })
        }),
        // Turn 3
        Box::new(|_msgs, _tools, tx, _cancel| {
            Box::pin(async move {
                let _ = tx.send(StreamEvent::ContentDelta { text: "r3".into() }).await;
                let _ = tx.send(StreamEvent::Done { finish_reason: FinishReason::Stop }).await;
            })
        }),
        // Turn 4: compaction summary call (must have tools = 0)
        Box::new(|msgs, tools, tx, _cancel| {
            assert_eq!(tools.len(), 0, "compaction must use tools=[]");
            assert!(msgs[0].content.contains("保留用药时间线"));
            Box::pin(async move {
                let _ = tx
                    .send(StreamEvent::ContentDelta {
                        text: "患者阶段摘要：第1-2轮完成基线评估。".into(),
                    })
                    .await;
                let _ = tx.send(StreamEvent::Done { finish_reason: FinishReason::Stop }).await;
            })
        }),
        // Turn 5: subsequent chat sees derived summary + kept tail
        Box::new(|msgs, _tools, tx, _cancel| {
            let has_derived_prefix = msgs
                .iter()
                .any(|m| m.content.contains(DERIVED_SUMMARY_USER_PREFIX) && m.content.contains("患者阶段摘要"));
            let has_ack = msgs
                .iter()
                .any(|m| m.content.contains(DERIVED_SUMMARY_ASSISTANT_ACK));
            let has_kept_u3 = msgs.iter().any(|m| m.content == "u3");
            let still_has_u1 = msgs.iter().any(|m| m.content == "u1");
            assert!(has_derived_prefix);
            assert!(has_ack);
            assert!(has_kept_u3);
            assert!(!still_has_u1, "u1 must have been folded");
            Box::pin(async move {
                let _ = tx.send(StreamEvent::ContentDelta { text: "r4".into() }).await;
                let _ = tx.send(StreamEvent::Done { finish_reason: FinishReason::Stop }).await;
            })
        }),
    ]);

    let (base, state, server_task) =
        spawn_test_server(Some(data_dir.clone()), Some(128_000), provider).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 0. Short history on fresh session -> skipped gently
    let short_res: Value = client
        .post(format!("{base}/api/sessions/compact"))
        .json(&serde_json::json!({ "session_id": "sess-manual" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(short_res["compacted"], false);
    assert_eq!(short_res["message"], "当前对话较短，无需压缩");

    // 1..3. Build 6 messages in sess-manual
    for msg in ["u1", "u2", "u3"] {
        let res = client
            .post(format!("{base}/api/chat"))
            .json(&serde_json::json!({
                "message": msg,
                "session_id": "sess-manual",
                "enable_tools": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let _ = res.text().await.unwrap();
    }

    // 4. Trigger explicit `/compact 保留用药时间线` via /api/chat SSE
    let compact_sse_res = client
        .post(format!("{base}/api/chat"))
        .json(&serde_json::json!({
            "message": "/compact 保留用药时间线",
            "session_id": "sess-manual"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(compact_sse_res.status(), 200);
    let sse_body = compact_sse_res.text().await.unwrap();
    let events = parse_sse_events(&sse_body).expect("SSE frames must be valid StreamEvent JSON");
    assert!(matches!(
        events.as_slice(),
        [
            StreamEvent::Compacted {
                epoch: 1,
                folded_messages: 4,
                kept_messages: 2,
                auto: false,
                ..
            },
            StreamEvent::Done {
                finish_reason: FinishReason::Stop
            }
        ]
    ));

    // 5. Next normal turn uses folded derived summary + kept tail (u3, r3)
    let after_res = client
        .post(format!("{base}/api/chat"))
        .json(&serde_json::json!({
            "message": "u4",
            "session_id": "sess-manual",
            "enable_tools": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(after_res.status(), 200);
    let _ = after_res.text().await.unwrap();

    // 6. Verify JSONL keeps ALL original UserMsg/AssistantTurn lines AND appends CompactionEvent
    let store = TranscriptStore::new(&data_dir);
    let loaded = store.load_session(None, None, "sess-manual").unwrap();
    let user_msgs: Vec<&str> = loaded
        .records
        .iter()
        .filter_map(|r| match r {
            TranscriptRecord::UserMsg { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(user_msgs, vec!["u1", "u2", "u3", "u4"]);
    assert!(loaded.records.iter().any(|r| matches!(
        r,
        TranscriptRecord::CompactionEvent {
            epoch: 1,
            folded_messages: 4,
            kept_messages: 2,
            auto: false,
            ..
        }
    )));

    // 7. Reconstructing history from JSONL respects CompactionEvent
    let reconstructed = reconstruct_chat_history_from_records(&loaded.records);
    assert!(reconstructed
        .iter()
        .any(|m| m.content.contains(DERIVED_SUMMARY_USER_PREFIX)));
    assert!(!reconstructed.iter().any(|m| m.content == "u1"));
    assert!(reconstructed.iter().any(|m| m.content == "u3"));
    assert!(reconstructed.iter().any(|m| m.content == "u4"));

    // Verify `session_epoch` was NOT bumped by compaction
    assert_eq!(state.session_epoch(), 0);

    server_task.abort();
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn high_watermark_80_percent_auto_compacts_without_breaking_session_epoch() {
    let data_dir = temp_data_dir("auto_compact");
    let provider = ScriptedProvider::new(vec![
        // Turn 1
        Box::new(|_msgs, _tools, tx, _cancel| {
            Box::pin(async move {
                let _ = tx.send(StreamEvent::ContentDelta { text: "a1".into() }).await;
                let _ = tx.send(StreamEvent::Done { finish_reason: FinishReason::Stop }).await;
            })
        }),
        // Turn 2
        Box::new(|_msgs, _tools, tx, _cancel| {
            Box::pin(async move {
                let _ = tx.send(StreamEvent::ContentDelta { text: "a2".into() }).await;
                let _ = tx.send(StreamEvent::Done { finish_reason: FinishReason::Stop }).await;
            })
        }),
        // Turn 3: reports input_tokens = 850 (85% of 1000 context_window_tokens!)
        Box::new(|_msgs, _tools, tx, _cancel| {
            Box::pin(async move {
                let _ = tx.send(StreamEvent::ContentDelta { text: "a3".into() }).await;
                let _ = tx
                    .send(StreamEvent::Usage {
                        usage: TokenUsage {
                            input_tokens: Some(850),
                            output_tokens: Some(20),
                            cache_read_tokens: Some(400),
                            cache_write_tokens: None,
                        },
                    })
                    .await;
                let _ = tx.send(StreamEvent::Done { finish_reason: FinishReason::Stop }).await;
            })
        }),
        // Turn 4a: auto-compaction summarization step (tools = 0)
        Box::new(|_msgs, tools, tx, _cancel| {
            assert_eq!(tools.len(), 0);
            Box::pin(async move {
                let _ = tx
                    .send(StreamEvent::ContentDelta {
                        text: "高水位自动压缩摘要".into(),
                    })
                    .await;
                let _ = tx.send(StreamEvent::Done { finish_reason: FinishReason::Stop }).await;
            })
        }),
        // Turn 4b: main agent turn immediately after auto-compaction
        Box::new(|msgs, _tools, tx, _cancel| {
            assert!(msgs
                .iter()
                .any(|m| m.content.contains("高水位自动压缩摘要")));
            assert!(msgs.iter().any(|m| m.content == "q3"));
            assert!(msgs.iter().any(|m| m.content == "q4"));
            assert!(!msgs.iter().any(|m| m.content == "q1"));
            Box::pin(async move {
                let _ = tx.send(StreamEvent::ContentDelta { text: "a4".into() }).await;
                let _ = tx
                    .send(StreamEvent::Usage {
                        usage: TokenUsage {
                            input_tokens: Some(200),
                            output_tokens: Some(15),
                            cache_read_tokens: None,
                            cache_write_tokens: None,
                        },
                    })
                    .await;
                let _ = tx.send(StreamEvent::Done { finish_reason: FinishReason::Stop }).await;
            })
        }),
        // Turn 5: verifies Turn 4 actually committed to SessionState (session_epoch was NOT corrupted!)
        Box::new(|msgs, _tools, tx, _cancel| {
            assert!(
                msgs.iter().any(|m| m.content == "a4"),
                "Turn 4 must commit cleanly when auto-compaction ran (session_epoch untouched)"
            );
            Box::pin(async move {
                let _ = tx.send(StreamEvent::ContentDelta { text: "a5".into() }).await;
                let _ = tx.send(StreamEvent::Done { finish_reason: FinishReason::Stop }).await;
            })
        }),
    ]);

    let provider_ref = Arc::clone(&provider);
    let (base, _state, server_task) =
        spawn_test_server(Some(data_dir.clone()), Some(1_000), provider).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    for msg in ["q1", "q2", "q3"] {
        let res = client
            .post(format!("{base}/api/chat"))
            .json(&serde_json::json!({
                "message": msg,
                "session_id": "sess-auto",
                "enable_tools": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let _ = res.text().await.unwrap();
    }

    // Turn 4 triggers 80% auto-compaction before running agent turn
    let res4 = client
        .post(format!("{base}/api/chat"))
        .json(&serde_json::json!({
            "message": "q4",
            "session_id": "sess-auto",
            "enable_tools": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res4.status(), 200);
    let body4 = res4.text().await.unwrap();
    let ev4 = parse_sse_events(&body4).expect("SSE frames must be valid StreamEvent JSON");
    assert!(ev4.iter().any(|e| matches!(
        e,
        StreamEvent::Compacted {
            epoch: 1,
            folded_messages: 4,
            kept_messages: 2,
            auto: true,
            ..
        }
    )));
    assert!(ev4.iter().any(|e| matches!(
        e,
        StreamEvent::ContentDelta { text } if text == "a4"
    )));

    // Turn 5 confirms session history persisted Turn 4 (`a4`)
    let res5 = client
        .post(format!("{base}/api/chat"))
        .json(&serde_json::json!({
            "message": "q5",
            "session_id": "sess-auto",
            "enable_tools": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res5.status(), 200);
    let _ = res5.text().await.unwrap();

    assert_eq!(provider_ref.recorded().len(), 6);

    // JSONL has CompactionEvent(auto: true) followed by q4 and q5
    let store = TranscriptStore::new(&data_dir);
    let loaded = store.load_session(None, None, "sess-auto").unwrap();
    assert!(loaded.records.iter().any(|r| matches!(
        r,
        TranscriptRecord::CompactionEvent {
            epoch: 1,
            auto: true,
            ..
        }
    )));

    server_task.abort();
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn compact_returns_409_conflict_while_turn_is_active() {
    let started = Arc::new(Notify::new());
    let started_clone = Arc::clone(&started);
    let release = Arc::new(Notify::new());
    let release_clone = Arc::clone(&release);

    let provider = ScriptedProvider::new(vec![Box::new(move |_msgs, _tools, tx, _cancel| {
        let started = Arc::clone(&started_clone);
        let release = Arc::clone(&release_clone);
        Box::pin(async move {
            let _ = tx.send(StreamEvent::ContentDelta { text: "busy".into() }).await;
            started.notify_one();
            release.notified().await;
            let _ = tx.send(StreamEvent::Done { finish_reason: FinishReason::Stop }).await;
        })
    })]);

    let (base, _state, server_task) = spawn_test_server(None, Some(128_000), provider).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let c1 = client.clone();
    let b1 = base.clone();
    let active_req = tokio::spawn(async move {
        let res = c1
            .post(format!("{b1}/api/chat"))
            .json(&serde_json::json!({
                "message": "hello",
                "session_id": "sess-busy",
                "enable_tools": true
            }))
            .send()
            .await
            .unwrap();
        let _ = res.text().await;
    });

    started.notified().await;

    let conflict_res = client
        .post(format!("{base}/api/sessions/compact"))
        .json(&serde_json::json!({ "session_id": "sess-busy" }))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict_res.status(), 409);

    release.notify_one();
    let _ = active_req.await;
    server_task.abort();
}
