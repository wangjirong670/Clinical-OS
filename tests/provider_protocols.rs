use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::Router;
use bytes::Bytes;
use clap::{CommandFactory, FromArgMatches, Parser};
use futures::future::BoxFuture;
use futures::StreamExt;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use clinical_os::config::{AppConfig, CliArgs, ConfigError, ProviderKind, SavedConfig};
use clinical_os::protocol::{
    ChatMessage, FinishReason, StreamEvent, TokenUsage, ToolCall, ToolCallFunction,
};
use clinical_os::provider::anthropic_messages::AnthropicMessagesProvider;
use clinical_os::provider::http_util::parse_retry_after;
use clinical_os::provider::openai_chat::OpenAiChatProvider;
use clinical_os::provider::openai_responses::OpenAiResponsesProvider;
use clinical_os::provider::{ChatRequestOptions, Provider};
use clinical_os::server::{self, AppState};
use clinical_os::tools::{ToolDefinitionSpec, ToolFunctionSpec};

async fn spawn_mock_server<F, Fut>(path: &'static str, handler: F) -> (String, tokio::task::JoinHandle<()>)
where
    F: Fn(HeaderMap, Bytes) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = axum::response::Response> + Send + 'static,
{
    let handler = Arc::new(handler);
    let app = Router::new().route(
        path,
        post(move |headers: HeaderMap, body: Bytes| {
            let h = Arc::clone(&handler);
            async move { h(headers, body).await }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}/v1"), handle)
}

async fn run_with_tools(
    provider: &dyn Provider,
    messages: Vec<ChatMessage>,
    tools: Vec<ToolDefinitionSpec>,
    tool_choice: Option<String>,
) -> Vec<StreamEvent> {
    let (tx, mut rx) = mpsc::channel(64);
    let cancel = CancellationToken::new();
    provider
        .stream_chat_with_tools(messages, tools, tool_choice, tx, cancel)
        .await;
    let mut out = Vec::new();
    while let Some(ev) = rx.recv().await {
        out.push(ev);
    }
    out
}

fn sample_tools() -> Vec<ToolDefinitionSpec> {
    vec![
        ToolDefinitionSpec {
            kind: "function".to_string(),
            function: ToolFunctionSpec {
                name: "calc".to_string(),
                description: "Calculate expression".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": { "expr": { "type": "string" } },
                    "required": ["expr"]
                }),
            },
        },
        ToolDefinitionSpec {
            kind: "function".to_string(),
            function: ToolFunctionSpec {
                name: "date_diff".to_string(),
                description: "Days between dates".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {}
                }),
            },
        },
    ]
}

#[tokio::test]
async fn openai_responses_streams_reasoning_text_multi_tools_and_exits_on_completed() {
    let captured_body = Arc::new(Mutex::new(None::<Value>));
    let captured_clone = Arc::clone(&captured_body);

    let (base_url, server) = spawn_mock_server("/v1/responses", move |headers, body| {
        let captured = Arc::clone(&captured_clone);
        async move {
            assert_eq!(
                headers.get(header::AUTHORIZATION).unwrap().to_str().unwrap(),
                "Bearer sk-resp"
            );
            let req_json: Value = serde_json::from_slice(&body).unwrap();
            *captured.lock().unwrap() = Some(req_json);

            let events = vec![
                Ok::<_, std::io::Error>(Bytes::from_static(
                    b": keepalive\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: response.reasoning_summary_text.delta\ndata: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"\xe5\x85\x88\xe6\xa0\xb8\xe7\xae\x97\"}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: response.reasoning_text.delta\ndata: {\"type\":\"response.reasoning_text.delta\",\"delta\":\"\xe5\x89\x82\xe9\x87\x8f\"}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"\xe6\xad\xa3\xe5\x9c\xa8\xe8\xb0\x83\xe7\x94\xa8\"}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_a\",\"name\":\"calc\",\"arguments\":\"\"}}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"output_index\":0,\"delta\":\"{\\\"expr\\\":\"}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"output_index\":0,\"delta\":\"\\\"1+1\\\"}\"}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: response.function_call_arguments.done\ndata: {\"type\":\"response.function_call_arguments.done\",\"item_id\":\"fc_1\",\"output_index\":0,\"arguments\":\"{\\\"expr\\\":\\\"1+1\\\"}\"}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"id\":\"fc_2\",\"type\":\"function_call\",\"call_id\":\"call_b\",\"name\":\"date_diff\",\"arguments\":\"\"}}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: response.function_call_arguments.done\ndata: {\"type\":\"response.function_call_arguments.done\",\"item_id\":\"fc_2\",\"output_index\":1,\"arguments\":\"{}\"}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
                )),
            ];
            let stream = futures::stream::iter(events).chain(futures::stream::pending());
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                Body::from_stream(stream),
            )
                .into_response()
        }
    })
    .await;

    let provider = OpenAiResponsesProvider::new(
        base_url,
        "gpt-5-mini".into(),
        Some("sk-resp".into()),
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(provider.name(), "openai-responses");

    let messages = vec![
        ChatMessage::system("Sys 1"),
        ChatMessage::system("Sys 2"),
        ChatMessage::user("算一下"),
        ChatMessage::assistant_tool_calls(
            "准备调用",
            vec![ToolCall {
                id: "prev_1".into(),
                kind: "function".into(),
                function: ToolCallFunction {
                    name: "calc".into(),
                    arguments: "{\"expr\":\"2+2\"}".into(),
                },
            }],
        ),
        ChatMessage::tool_result("prev_1", "{\"result\":4}"),
    ];

    let events = tokio::time::timeout(
        Duration::from_millis(800),
        run_with_tools(&provider, messages, sample_tools(), Some("auto".into())),
    )
    .await
    .expect("keep-open response.completed should return immediately");

    let req = captured_body.lock().unwrap().clone().unwrap();
    assert_eq!(req["instructions"], "Sys 1\n\nSys 2");
    assert_eq!(req["tools"][0]["type"], "function");
    assert_eq!(req["tools"][0]["name"], "calc");
    assert_eq!(req["tool_choice"], "auto");
    assert_eq!(req["input"][0]["role"], "user");
    assert_eq!(req["input"][1]["role"], "assistant");
    assert_eq!(req["input"][2]["type"], "function_call");
    assert_eq!(req["input"][2]["call_id"], "prev_1");
    assert_eq!(req["input"][3]["type"], "function_call_output");
    assert_eq!(req["input"][3]["call_id"], "prev_1");

    assert_eq!(
        events,
        vec![
            StreamEvent::ReasoningDelta {
                text: "先核算".into()
            },
            StreamEvent::ReasoningDelta {
                text: "剂量".into()
            },
            StreamEvent::ContentDelta {
                text: "正在调用".into()
            },
            StreamEvent::ToolCallCompleted {
                calls: vec![
                    ToolCall {
                        id: "call_a".into(),
                        kind: "function".into(),
                        function: ToolCallFunction {
                            name: "calc".into(),
                            arguments: "{\"expr\":\"1+1\"}".into(),
                        },
                    },
                    ToolCall {
                        id: "call_b".into(),
                        kind: "function".into(),
                        function: ToolCallFunction {
                            name: "date_diff".into(),
                            arguments: "{}".into(),
                        },
                    },
                ]
            },
            StreamEvent::Done {
                finish_reason: FinishReason::ToolCalls
            },
        ]
    );
    server.abort();
}

#[tokio::test]
async fn openai_responses_incomplete_discards_partial_tools_and_keeps_text_only() {
    // 1. Incomplete with buffered function_call -> discard tools and emit Interrupted
    let (u1, s1) = spawn_mock_server("/v1/responses", |_, _| async move {
        let chunks = vec![
            Ok::<_, std::io::Error>(Bytes::from_static(
                b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"\xe5\x89\x8d\xe6\x96\x87\"}\n\n",
            )),
            Ok(Bytes::from_static(
                b"data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_x\",\"name\":\"calc\",\"arguments\":\"\"}}\n\n",
            )),
            Ok(Bytes::from_static(
                b"data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{\\\"expr\\\":\"}\n\n",
            )),
            Ok(Bytes::from_static(
                b"data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"usage\":{\"input_tokens\":21,\"output_tokens\":4}}}\n\n",
            )),
        ];
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            Body::from_stream(futures::stream::iter(chunks)),
        )
            .into_response()
    })
    .await;

    let p1 = OpenAiResponsesProvider::new(u1, "m".into(), None, Duration::from_secs(5)).unwrap();
    let e1 = run_with_tools(&p1, vec![ChatMessage::user("hi")], vec![], None).await;
    assert!(matches!(
        e1.as_slice(),
        [
            StreamEvent::ContentDelta { text },
            StreamEvent::Usage { usage },
            StreamEvent::Interrupted { .. }
        ] if text == "前文" && usage.input_tokens == Some(21) && usage.output_tokens == Some(4)
    ));
    s1.abort();

    // 2. Incomplete with text only -> keep text and emit Done(Length)
    let (u2, s2) = spawn_mock_server("/v1/responses", |_, _| async move {
        let chunks = vec![
            Ok::<_, std::io::Error>(Bytes::from_static(
                b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"\xe6\x88\xaa\xe6\x96\xad\xe6\x96\x87\xe6\x9c\xac\"}\n\n",
            )),
            Ok(Bytes::from_static(
                b"data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n",
            )),
        ];
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            Body::from_stream(futures::stream::iter(chunks)),
        )
            .into_response()
    })
    .await;

    let p2 = OpenAiResponsesProvider::new(u2, "m".into(), None, Duration::from_secs(5)).unwrap();
    let e2 = run_with_tools(&p2, vec![ChatMessage::user("hi")], vec![], None).await;
    assert_eq!(
        e2,
        vec![
            StreamEvent::ContentDelta {
                text: "截断文本".into()
            },
            StreamEvent::Done {
                finish_reason: FinishReason::Length
            }
        ]
    );
    s2.abort();
}

#[tokio::test]
async fn openai_responses_cancel_drops_pending_stream_immediately() {
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
    let dropped_tx = Arc::new(Mutex::new(Some(dropped_tx)));

    let (url, server) = spawn_mock_server("/v1/responses", move |_, _| {
        let dropped_tx = Arc::clone(&dropped_tx);
        async move {
            struct NotifyOnDrop(Option<tokio::sync::oneshot::Sender<()>>);
            impl Drop for NotifyOnDrop {
                fn drop(&mut self) {
                    if let Some(tx) = self.0.take() {
                        let _ = tx.send(());
                    }
                }
            }
            let guard = NotifyOnDrop(dropped_tx.lock().unwrap().take());
            let stream = futures::stream::once(async move {
                let _keep = &guard;
                Ok::<_, std::io::Error>(Bytes::from_static(
                    b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"begin\"}\n\n",
                ))
            })
            .chain(futures::stream::pending());
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                Body::from_stream(stream),
            )
                .into_response()
        }
    })
    .await;

    let provider =
        OpenAiResponsesProvider::new(url, "m".into(), None, Duration::from_secs(30)).unwrap();
    let (tx, mut rx) = mpsc::channel(16);
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    let task = tokio::spawn(async move {
        provider
            .stream_chat(vec![ChatMessage::user("hi")], tx, cancel_clone)
            .await;
    });

    assert_eq!(
        rx.recv().await,
        Some(StreamEvent::ContentDelta {
            text: "begin".into()
        })
    );
    cancel.cancel();
    tokio::time::timeout(Duration::from_millis(300), task)
        .await
        .expect("cancel should abort stream immediately")
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_millis(300), dropped_rx).await;
    server.abort();
}

#[tokio::test]
async fn anthropic_messages_streams_thinking_text_multi_tools_and_merges_tool_results() {
    let captured_body = Arc::new(Mutex::new(None::<Value>));
    let captured_clone = Arc::clone(&captured_body);

    let (base_url, server) = spawn_mock_server("/v1/messages", move |headers, body| {
        let captured = Arc::clone(&captured_clone);
        async move {
            assert_eq!(
                headers.get("x-api-key").unwrap().to_str().unwrap(),
                "sk-ant-test"
            );
            assert_eq!(
                headers.get("anthropic-version").unwrap().to_str().unwrap(),
                "2023-06-01"
            );
            let req_json: Value = serde_json::from_slice(&body).unwrap();
            *captured.lock().unwrap() = Some(req_json);

            let events = vec![
                Ok::<_, std::io::Error>(Bytes::from_static(
                    b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"}}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: ping\ndata: {\"type\":\"ping\"}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"\xe6\x80\x9d\xe8\x80\x83\xe4\xb8\xad\"}}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig123\"}}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"\xe5\xa5\xbd\xe7\x9a\x84\"}}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"calc\",\"input\":{}}}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"expr\\\":\"}}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"2+3\\\"}\"}}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":3,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_2\",\"name\":\"date_diff\",\"input\":{}}}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                )),
            ];
            let stream = futures::stream::iter(events).chain(futures::stream::pending());
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                Body::from_stream(stream),
            )
                .into_response()
        }
    })
    .await;

    let provider = AnthropicMessagesProvider::new(
        base_url,
        "claude-sonnet-4-5".into(),
        Some("sk-ant-test".into()),
        Duration::from_secs(5),
        4096,
    )
    .unwrap();
    assert_eq!(provider.name(), "anthropic-messages");

    let messages = vec![
        ChatMessage::system("System A"),
        ChatMessage::user("请计算并对比日期"),
        // Reasoning-only turn arrives as empty assistant content; omit it instead of sending an empty text block.
        ChatMessage::assistant(""),
        ChatMessage::assistant_tool_calls(
            "先查两项",
            vec![
                ToolCall {
                    id: "t1".into(),
                    kind: "function".into(),
                    function: ToolCallFunction {
                        name: "calc".into(),
                        arguments: "{\"expr\":\"1+1\"}".into(),
                    },
                },
                ToolCall {
                    id: "t2".into(),
                    kind: "function".into(),
                    function: ToolCallFunction {
                        name: "date_diff".into(),
                        arguments: "{broken-json".into(),
                    },
                },
            ],
        ),
        ChatMessage::tool_result("t1", "{\"ok\":true}"),
        ChatMessage::tool_result("t2", "{\"days\":3}"),
    ];

    let events = tokio::time::timeout(
        Duration::from_millis(800),
        run_with_tools(&provider, messages, sample_tools(), Some("auto".into())),
    )
    .await
    .expect("keep-open message_stop should return immediately");

    let req = captured_body.lock().unwrap().clone().unwrap();
    assert_eq!(req["max_tokens"], 4096);
    assert_eq!(
        req["system"],
        json!([{"type": "text", "text": "System A", "cache_control": {"type": "ephemeral"}}])
    );
    assert_eq!(req["tool_choice"], json!({"type": "auto"}));
    assert_eq!(req["tools"][0]["name"], "calc");
    assert!(req["tools"][0]["input_schema"].is_object());
    // Consecutive Role::Tool must merge into ONE role="user" message with two tool_result blocks.
    assert_eq!(req["messages"].as_array().unwrap().len(), 3);
    assert_eq!(req["messages"][1]["role"], "assistant");
    assert_eq!(req["messages"][1]["content"][1]["type"], "tool_use");
    assert_eq!(req["messages"][1]["content"][1]["input"], json!({"expr": "1+1"}));
    assert_eq!(req["messages"][1]["content"][2]["input"], json!("{broken-json"));
    assert_eq!(req["messages"][2]["role"], "user");
    assert_eq!(req["messages"][2]["content"].as_array().unwrap().len(), 2);
    assert_eq!(req["messages"][2]["content"][0]["type"], "tool_result");
    assert_eq!(req["messages"][2]["content"][0]["tool_use_id"], "t1");
    assert_eq!(req["messages"][2]["content"][1]["tool_use_id"], "t2");

    assert_eq!(
        events,
        vec![
            StreamEvent::ReasoningDelta {
                text: "思考中".into()
            },
            StreamEvent::ContentDelta {
                text: "好的".into()
            },
            StreamEvent::ToolCallCompleted {
                calls: vec![
                    ToolCall {
                        id: "toolu_1".into(),
                        kind: "function".into(),
                        function: ToolCallFunction {
                            name: "calc".into(),
                            arguments: "{\"expr\":\"2+3\"}".into(),
                        },
                    },
                    ToolCall {
                        id: "toolu_2".into(),
                        kind: "function".into(),
                        function: ToolCallFunction {
                            name: "date_diff".into(),
                            arguments: "".into(),
                        },
                    },
                ]
            },
            StreamEvent::Done {
                finish_reason: FinishReason::ToolCalls
            },
        ]
    );
    server.abort();
}

#[tokio::test]
async fn anthropic_messages_max_tokens_discards_tools_and_refusal_never_retries() {
    // 1. max_tokens with tool_use -> Interrupted (whole batch discarded)
    let (u1, s1) = spawn_mock_server("/v1/messages", |headers, _| async move {
        assert!(headers.get("x-api-key").is_none());
        let chunks = vec![
            Ok::<_, std::io::Error>(Bytes::from_static(
                b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_cut\",\"name\":\"calc\",\"input\":{}}}\n\n",
            )),
            Ok(Bytes::from_static(
                b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"expr\\\":\"}}\n\n",
            )),
            Ok(Bytes::from_static(
                b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"input_tokens\":12,\"output_tokens\":3}}\n\n",
            )),
            Ok(Bytes::from_static(
                b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            )),
        ];
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            Body::from_stream(futures::stream::iter(chunks)),
        )
            .into_response()
    })
    .await;

    let p1 = AnthropicMessagesProvider::new(u1, "claude".into(), None, Duration::from_secs(5), 8192)
        .unwrap();
    let e1 = run_with_tools(&p1, vec![ChatMessage::user("hi")], vec![], None).await;
    assert!(matches!(
        e1.as_slice(),
        [StreamEvent::Usage { usage }, StreamEvent::Interrupted { .. }]
            if usage.input_tokens == Some(12) && usage.output_tokens == Some(3)
    ));
    s1.abort();

    // 2. refusal stop_reason -> terminal non-retryable Error (1 attempt only)
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = Arc::clone(&attempts);
    let (u2, s2) = spawn_mock_server("/v1/messages", move |_, _| {
        let attempts = Arc::clone(&attempts_clone);
        async move {
            attempts.fetch_add(1, Ordering::SeqCst);
            let chunks = vec![
                Ok::<_, std::io::Error>(Bytes::from_static(
                    b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"}}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                )),
            ];
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                Body::from_stream(futures::stream::iter(chunks)),
            )
                .into_response()
        }
    })
    .await;

    let p2 = AnthropicMessagesProvider::new(u2, "claude".into(), None, Duration::from_secs(5), 8192)
        .unwrap();
    let e2 = run_with_tools(&p2, vec![ChatMessage::user("hi")], vec![], None).await;
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert!(matches!(
        e2.as_slice(),
        [StreamEvent::Error { message }] if message.contains("refusal")
    ));
    s2.abort();
}

#[tokio::test]
async fn anthropic_messages_cancel_drops_pending_stream_immediately() {
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
    let dropped_tx = Arc::new(Mutex::new(Some(dropped_tx)));

    let (url, server) = spawn_mock_server("/v1/messages", move |_, _| {
        let dropped_tx = Arc::clone(&dropped_tx);
        async move {
            struct NotifyOnDrop(Option<tokio::sync::oneshot::Sender<()>>);
            impl Drop for NotifyOnDrop {
                fn drop(&mut self) {
                    if let Some(tx) = self.0.take() {
                        let _ = tx.send(());
                    }
                }
            }
            let guard = NotifyOnDrop(dropped_tx.lock().unwrap().take());
            let stream = futures::stream::once(async move {
                let _keep = &guard;
                Ok::<_, std::io::Error>(Bytes::from_static(
                    b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
                ))
            })
            .chain(futures::stream::pending());
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                Body::from_stream(stream),
            )
                .into_response()
        }
    })
    .await;

    let provider =
        AnthropicMessagesProvider::new(url, "claude".into(), None, Duration::from_secs(30), 8192)
            .unwrap();
    let (tx, mut rx) = mpsc::channel(16);
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    let task = tokio::spawn(async move {
        provider
            .stream_chat(vec![ChatMessage::user("hi")], tx, cancel_clone)
            .await;
    });

    assert_eq!(
        rx.recv().await,
        Some(StreamEvent::ContentDelta {
            text: "hello".into()
        })
    );
    cancel.cancel();
    tokio::time::timeout(Duration::from_millis(300), task)
        .await
        .expect("cancel should abort stream immediately")
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_millis(300), dropped_rx).await;
    server.abort();
}

#[tokio::test]
async fn retry_layer_retries_429_retry_after_and_503_before_first_delta() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = Arc::clone(&attempts);

    let (base_url, server) = spawn_mock_server("/v1/responses", move |_, _| {
        let attempts = Arc::clone(&attempts_clone);
        async move {
            let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
            match n {
                1 => (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(header::RETRY_AFTER, "0")],
                    "rate limited",
                )
                    .into_response(),
                2 => (StatusCode::SERVICE_UNAVAILABLE, "temporarily busy").into_response(),
                _ => {
                    let chunks = vec![
                        Ok::<_, std::io::Error>(Bytes::from_static(
                            b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"\xe9\x87\x8d\xe8\xaf\x95\xe6\x88\x90\xe5\x8a\x9f\"}\n\n",
                        )),
                        Ok(Bytes::from_static(
                            b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
                        )),
                    ];
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        Body::from_stream(futures::stream::iter(chunks)),
                    )
                        .into_response()
                }
            }
        }
    })
    .await;

    let provider =
        OpenAiResponsesProvider::new(base_url, "m".into(), None, Duration::from_secs(5)).unwrap();
    let events = run_with_tools(&provider, vec![ChatMessage::user("hi")], vec![], None).await;

    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert_eq!(
        events,
        vec![
            StreamEvent::ContentDelta {
                text: "重试成功".into()
            },
            StreamEvent::Done {
                finish_reason: FinishReason::Stop
            },
        ]
    );
    server.abort();

    // Verify RFC 2822 / HTTP-date Retry-After parser handles past and future dates cleanly.
    assert_eq!(
        parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"),
        Some(Duration::ZERO)
    );
    assert_eq!(parse_retry_after("2"), Some(Duration::from_secs(2)));
}

#[tokio::test]
async fn retry_layer_never_retries_401_400_or_mid_stream_disconnect() {
    // 1. 401 -> 1 attempt only
    let a401 = Arc::new(AtomicUsize::new(0));
    let a401_c = Arc::clone(&a401);
    let (u1, s1) = spawn_mock_server("/v1/chat/completions", move |_, _| {
        let a = Arc::clone(&a401_c);
        async move {
            a.fetch_add(1, Ordering::SeqCst);
            (StatusCode::UNAUTHORIZED, "bad key").into_response()
        }
    })
    .await;
    let p1 = OpenAiChatProvider::new(u1, "m".into(), None, Duration::from_secs(5)).unwrap();
    let e1 = run_with_tools(&p1, vec![ChatMessage::user("hi")], vec![], None).await;
    assert_eq!(a401.load(Ordering::SeqCst), 1);
    assert!(matches!(e1.as_slice(), [StreamEvent::Error { message }] if message.contains("401")));
    s1.abort();

    // 2. 400 -> 1 attempt only
    let a400 = Arc::new(AtomicUsize::new(0));
    let a400_c = Arc::clone(&a400);
    let (u2, s2) = spawn_mock_server("/v1/messages", move |_, _| {
        let a = Arc::clone(&a400_c);
        async move {
            a.fetch_add(1, Ordering::SeqCst);
            (StatusCode::BAD_REQUEST, "invalid request").into_response()
        }
    })
    .await;
    let p2 =
        AnthropicMessagesProvider::new(u2, "m".into(), None, Duration::from_secs(5), 1024).unwrap();
    let e2 = run_with_tools(&p2, vec![ChatMessage::user("hi")], vec![], None).await;
    assert_eq!(a400.load(Ordering::SeqCst), 1);
    assert!(matches!(e2.as_slice(), [StreamEvent::Error { message }] if message.contains("400")));
    s2.abort();

    // 3. Mid-stream disconnect after visible delta -> 1 attempt only + Interrupted
    let amid = Arc::new(AtomicUsize::new(0));
    let amid_c = Arc::clone(&amid);
    let (u3, s3) = spawn_mock_server("/v1/responses", move |_, _| {
        let a = Arc::clone(&amid_c);
        async move {
            a.fetch_add(1, Ordering::SeqCst);
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                Body::from("data: {\"type\":\"response.output_text.delta\",\"delta\":\"半段\"}\n\n"),
            )
                .into_response()
        }
    })
    .await;
    let p3 = OpenAiResponsesProvider::new(u3, "m".into(), None, Duration::from_secs(5)).unwrap();
    let e3 = run_with_tools(&p3, vec![ChatMessage::user("hi")], vec![], None).await;
    assert_eq!(amid.load(Ordering::SeqCst), 1);
    assert!(matches!(
        e3.as_slice(),
        [
            StreamEvent::ContentDelta { text },
            StreamEvent::Interrupted { .. }
        ] if text == "半段"
    ));
    s3.abort();
}

#[test]
fn config_defaults_switch_by_provider_and_preserve_openai_chat_compat() {
    let chat_cfg = AppConfig::from_cli(
        CliArgs::try_parse_from(["clinical-os", "--provider", "openai-chat"]).unwrap(),
    );
    assert_eq!(chat_cfg.base_url, "https://api.deepseek.com/v1");
    assert_eq!(chat_cfg.api_key_env, "DEEPSEEK_API_KEY");

    let resp_cfg = AppConfig::from_cli(
        CliArgs::try_parse_from(["clinical-os", "--provider", "openai-responses"]).unwrap(),
    );
    assert_eq!(resp_cfg.base_url, "https://api.openai.com/v1");
    assert_eq!(resp_cfg.api_key_env, "OPENAI_API_KEY");

    let ant_args =
        CliArgs::try_parse_from(["clinical-os", "--provider", "anthropic-messages"]).unwrap();
    assert_eq!(ant_args.max_tokens, 8192);
    let ant_cfg = AppConfig::from_cli(ant_args);
    assert_eq!(ant_cfg.base_url, "https://api.anthropic.com/v1");
    assert_eq!(ant_cfg.api_key_env, "ANTHROPIC_API_KEY");

    // Explicit overrides win over provider defaults.
    let override_cfg = AppConfig::from_cli(
        CliArgs::try_parse_from([
            "clinical-os",
            "--provider",
            "anthropic-messages",
            "--base-url",
            "http://127.0.0.1:9999/v1",
            "--model",
            "claude-test",
            "--api-key-env",
            "MY_ANT_KEY",
        ])
        .unwrap(),
    );
    assert_eq!(override_cfg.base_url, "http://127.0.0.1:9999/v1");
    assert_eq!(override_cfg.api_key_env, "MY_ANT_KEY");
    assert!(override_cfg.validate().is_ok());

    // Remote providers without model or resolved key must fail validation.
    let mut remote_ant = ant_cfg;
    remote_ant.api_key = None;
    assert_eq!(remote_ant.validate().unwrap_err(), ConfigError::EmptyModel);
    remote_ant.model = "claude-test".to_string();
    assert_eq!(
        remote_ant.validate().unwrap_err(),
        ConfigError::MissingApiKey {
            provider: ProviderKind::AnthropicMessages,
            base_url: "https://api.anthropic.com/v1".to_string(),
            api_key_env: "ANTHROPIC_API_KEY".to_string(),
        }
    );
}

fn count_cache_control_markers(v: &Value) -> usize {
    match v {
        Value::Object(map) => {
            let self_hit = usize::from(map.contains_key("cache_control"));
            self_hit + map.values().map(count_cache_control_markers).sum::<usize>()
        }
        Value::Array(arr) => arr.iter().map(count_cache_control_markers).sum(),
        _ => 0,
    }
}

#[tokio::test]
async fn openai_chat_emits_usage_for_openai_and_deepseek_and_non_streaming() {
    let call_idx = Arc::new(AtomicUsize::new(0));
    let call_idx_clone = Arc::clone(&call_idx);
    let captured_reqs = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured_clone = Arc::clone(&captured_reqs);

    let (base_url, server) = spawn_mock_server("/v1/chat/completions", move |_headers, body| {
        let idx = call_idx_clone.fetch_add(1, Ordering::SeqCst);
        let captured = Arc::clone(&captured_clone);
        async move {
            let req_json: Value = serde_json::from_slice(&body).unwrap();
            captured.lock().unwrap().push(req_json);

            match idx {
                // 0: OpenAI style (finish_reason=stop, then trailing choices:[] usage chunk, then [DONE])
                0 => {
                    let events = vec![
                        Ok::<_, std::io::Error>(Bytes::from_static(
                            b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
                        )),
                        Ok(Bytes::from_static(
                            b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        )),
                        Ok(Bytes::from_static(
                            b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":30,\"prompt_tokens_details\":{\"cached_tokens\":80}}}\n\n",
                        )),
                        Ok(Bytes::from_static(b"data: [DONE]\n\n")),
                    ];
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        Body::from_stream(futures::stream::iter(events)),
                    )
                        .into_response()
                }
                // 1: DeepSeek style (prompt_cache_hit_tokens on final chunk)
                1 => {
                    let events = vec![
                        Ok::<_, std::io::Error>(Bytes::from_static(
                            b"data: {\"choices\":[{\"delta\":{\"content\":\"ds\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":200,\"completion_tokens\":50,\"prompt_cache_hit_tokens\":160}}\n\n",
                        )),
                        Ok(Bytes::from_static(b"data: [DONE]\n\n")),
                    ];
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        Body::from_stream(futures::stream::iter(events)),
                    )
                        .into_response()
                }
                // 2: Non-streaming JSON fallback with usage
                _ => (
                    [(header::CONTENT_TYPE, "application/json")],
                    r#"{"choices":[{"message":{"content":"json-ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":90,"completion_tokens":15,"prompt_tokens_details":{"cached_tokens":40}}}"#,
                )
                    .into_response(),
            }
        }
    })
    .await;

    let provider =
        OpenAiChatProvider::new(base_url, "deepseek-chat".into(), None, Duration::from_secs(5))
            .unwrap();

    let ev0 = run_with_tools(&provider, vec![ChatMessage::user("hi")], vec![], None).await;
    let ev1 = run_with_tools(&provider, vec![ChatMessage::user("hi")], vec![], None).await;
    let ev2 = run_with_tools(&provider, vec![ChatMessage::user("hi")], vec![], None).await;

    let reqs = captured_reqs.lock().unwrap();
    assert_eq!(reqs[0]["stream"], true);
    assert_eq!(reqs[0]["stream_options"], json!({"include_usage": true}));

    assert_eq!(
        ev0,
        vec![
            StreamEvent::ContentDelta { text: "ok".into() },
            StreamEvent::Usage {
                usage: TokenUsage {
                    input_tokens: Some(120),
                    output_tokens: Some(30),
                    cache_read_tokens: Some(80),
                    cache_write_tokens: None,
                }
            },
            StreamEvent::Done {
                finish_reason: FinishReason::Stop
            },
        ]
    );
    assert_eq!(
        ev1,
        vec![
            StreamEvent::ContentDelta { text: "ds".into() },
            StreamEvent::Usage {
                usage: TokenUsage {
                    input_tokens: Some(200),
                    output_tokens: Some(50),
                    cache_read_tokens: Some(160),
                    cache_write_tokens: None,
                }
            },
            StreamEvent::Done {
                finish_reason: FinishReason::Stop
            },
        ]
    );
    assert_eq!(
        ev2,
        vec![
            StreamEvent::ContentDelta {
                text: "json-ok".into()
            },
            StreamEvent::Usage {
                usage: TokenUsage {
                    input_tokens: Some(90),
                    output_tokens: Some(15),
                    cache_read_tokens: Some(40),
                    cache_write_tokens: None,
                }
            },
            StreamEvent::Done {
                finish_reason: FinishReason::Stop
            },
        ]
    );

    server.abort();
}

#[tokio::test]
async fn openai_chat_stop_with_tool_calls_interrupts_in_stream_and_json() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_clone = Arc::clone(&calls);
    let (base_url, server) = spawn_mock_server("/v1/chat/completions", move |_, _| {
        let n = calls_clone.fetch_add(1, Ordering::SeqCst);
        async move {
            if n == 0 {
                let chunk = json!({
                    "choices": [{
                        "delta": {"tool_calls": [{"index": 0, "id": "call_stop", "type": "function", "function": {"name": "calc", "arguments": "{}"}}]},
                        "finish_reason": "stop"
                    }]
                });
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    Body::from(format!("data: {chunk}\n\n")),
                )
                    .into_response()
            } else {
                let body = json!({
                    "choices": [{
                        "message": {"tool_calls": [{"id": "call_stop", "type": "function", "function": {"name": "calc", "arguments": "{}"}}]},
                        "finish_reason": "stop"
                    }]
                });
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    body.to_string(),
                )
                    .into_response()
            }
        }
    })
    .await;

    let provider =
        OpenAiChatProvider::new(base_url, "m".into(), None, Duration::from_secs(5)).unwrap();
    for _ in 0..2 {
        let events = run_with_tools(&provider, vec![ChatMessage::user("hi")], vec![], None).await;
        assert!(
            matches!(events.as_slice(), [StreamEvent::Interrupted { .. }]),
            "unexpected events: {events:?}"
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test]
async fn openai_chat_length_truncation_emits_usage_before_interrupted() {
    let (base_url, server) = spawn_mock_server("/v1/chat/completions", |_, _| async move {
        let chunk = json!({
            "choices": [{
                "delta": {"tool_calls": [{"index": 0, "id": "call_cut", "type": "function", "function": {"name": "calc", "arguments": "{\"expr\":"}}]},
                "finish_reason": "length"
            }],
            "usage": {"prompt_tokens": 30, "completion_tokens": 9}
        });
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            Body::from(format!("data: {chunk}\n\n")),
        )
            .into_response()
    })
    .await;

    let provider =
        OpenAiChatProvider::new(base_url, "m".into(), None, Duration::from_secs(5)).unwrap();
    let events = run_with_tools(&provider, vec![ChatMessage::user("hi")], vec![], None).await;
    assert!(
        matches!(
            events.as_slice(),
            [StreamEvent::Usage { usage }, StreamEvent::Interrupted { .. }]
                if usage.input_tokens == Some(30) && usage.output_tokens == Some(9)
        ),
        "unexpected events: {events:?}"
    );
    server.abort();
}

#[tokio::test]
async fn openai_chat_duplicate_tool_id_and_name_overwrite_without_concatenation() {
    let (base_url, server) = spawn_mock_server("/v1/chat/completions", |_, _| async move {
        let chunks = [
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "calc", "arguments": ""}}]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "calc", "arguments": "{\"expr\":\"1+1\"}"}}]}, "finish_reason": "tool_calls"}]}),
        ];
        let sse: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            Body::from(sse),
        )
            .into_response()
    })
    .await;

    let provider =
        OpenAiChatProvider::new(base_url, "m".into(), None, Duration::from_secs(5)).unwrap();
    let events = run_with_tools(&provider, vec![ChatMessage::user("hi")], vec![], None).await;
    assert_eq!(
        events,
        vec![
            StreamEvent::ToolCallCompleted {
                calls: vec![ToolCall {
                    id: "call_1".into(),
                    kind: "function".into(),
                    function: ToolCallFunction {
                        name: "calc".into(),
                        arguments: "{\"expr\":\"1+1\"}".into(),
                    },
                }]
            },
            StreamEvent::Done {
                finish_reason: FinishReason::ToolCalls
            },
        ]
    );
    server.abort();
}

#[tokio::test]
async fn openai_responses_carries_prompt_cache_key_and_emits_usage() {
    let captured_body = Arc::new(Mutex::new(None::<Value>));
    let captured_clone = Arc::clone(&captured_body);

    let (base_url, server) = spawn_mock_server("/v1/responses", move |_headers, body| {
        let captured = Arc::clone(&captured_clone);
        async move {
            let req_json: Value = serde_json::from_slice(&body).unwrap();
            *captured.lock().unwrap() = Some(req_json);

            let events = vec![
                Ok::<_, std::io::Error>(Bytes::from_static(
                    b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"done\"}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":300,\"output_tokens\":45,\"input_tokens_details\":{\"cached_tokens\":220}}}}\n\n",
                )),
            ];
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                Body::from_stream(futures::stream::iter(events)),
            )
                .into_response()
        }
    })
    .await;

    let provider = OpenAiResponsesProvider::new(
        base_url,
        "gpt-5-mini".into(),
        Some("sk-resp".into()),
        Duration::from_secs(5),
    )
    .unwrap();

    let (tx, mut rx) = mpsc::channel(32);
    provider
        .stream_chat_with_options(
            vec![ChatMessage::system("sys"), ChatMessage::user("hello")],
            vec![],
            None,
            ChatRequestOptions {
                cache_key: Some("case-42:sess-7".into()),
                attachments_dir: None,
                reasoning_effort: None,
            },
            tx,
            CancellationToken::new(),
        )
        .await;
    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        events.push(ev);
    }

    let req = captured_body.lock().unwrap().clone().unwrap();
    assert_eq!(req["prompt_cache_key"], "case-42:sess-7");
    assert_eq!(
        events,
        vec![
            StreamEvent::ContentDelta {
                text: "done".into()
            },
            StreamEvent::Usage {
                usage: TokenUsage {
                    input_tokens: Some(300),
                    output_tokens: Some(45),
                    cache_read_tokens: Some(220),
                    cache_write_tokens: None,
                }
            },
            StreamEvent::Done {
                finish_reason: FinishReason::Stop
            },
        ]
    );
    server.abort();
}

#[tokio::test]
async fn anthropic_messages_enforces_at_most_3_cache_breakpoints_and_merges_usage() {
    let captured_reqs = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured_clone = Arc::clone(&captured_reqs);

    let (base_url, server) = spawn_mock_server("/v1/messages", move |_headers, body| {
        let captured = Arc::clone(&captured_clone);
        async move {
            let req_json: Value = serde_json::from_slice(&body).unwrap();
            captured.lock().unwrap().push(req_json);

            let events = vec![
                Ok::<_, std::io::Error>(Bytes::from_static(
                    b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":500,\"output_tokens\":1,\"cache_read_input_tokens\":320,\"cache_creation_input_tokens\":100}}}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":42}}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                )),
            ];
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                Body::from_stream(futures::stream::iter(events)),
            )
                .into_response()
        }
    })
    .await;

    let provider = AnthropicMessagesProvider::new(
        base_url,
        "claude-sonnet-4-5".into(),
        Some("sk-ant".into()),
        Duration::from_secs(5),
        4096,
    )
    .unwrap();

    // Case 1: no system, no tools, 1 message -> 0 breakpoints
    let _ = run_with_tools(&provider, vec![ChatMessage::user("u1")], vec![], None).await;
    // Case 2: system only, no tools, 1 message -> 1 breakpoint
    let _ = run_with_tools(
        &provider,
        vec![ChatMessage::system("sys"), ChatMessage::user("u1")],
        vec![],
        None,
    )
    .await;
    // Case 3: system + 2 tools, 1 message -> 2 breakpoints (system + last tool)
    let _ = run_with_tools(
        &provider,
        vec![ChatMessage::system("sys"), ChatMessage::user("u1")],
        sample_tools(),
        Some("auto".into()),
    )
    .await;
    // Case 4: system + 2 tools + 4 messages -> 3 breakpoints (system + last tool + penultimate msg)
    let ev4 = run_with_tools(
        &provider,
        vec![
            ChatMessage::system("sys"),
            ChatMessage::user("u1"),
            ChatMessage::assistant("a1"),
            ChatMessage::user("u2"),
            ChatMessage::assistant("a2"),
        ],
        sample_tools(),
        Some("auto".into()),
    )
    .await;

    let reqs = captured_reqs.lock().unwrap();
    assert_eq!(count_cache_control_markers(&reqs[0]), 0);
    assert!(reqs[0].get("system").is_none());
    assert_eq!(count_cache_control_markers(&reqs[1]), 1);
    assert_eq!(count_cache_control_markers(&reqs[2]), 2);
    assert!(reqs[2]["tools"][0].get("cache_control").is_none());
    assert_eq!(reqs[2]["tools"][1]["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(count_cache_control_markers(&reqs[3]), 3);
    assert!(reqs[3]["messages"][1]["content"][0].get("cache_control").is_none());
    assert_eq!(
        reqs[3]["messages"][2]["content"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert!(reqs[3]["messages"][3]["content"][0].get("cache_control").is_none());
    for req in reqs.iter() {
        assert!(count_cache_control_markers(req) <= 3);
    }

    assert_eq!(
        ev4,
        vec![
            StreamEvent::ContentDelta { text: "ok".into() },
            StreamEvent::Usage {
                usage: TokenUsage {
                    input_tokens: Some(500),
                    output_tokens: Some(42),
                    cache_read_tokens: Some(320),
                    cache_write_tokens: Some(100),
                }
            },
            StreamEvent::Done {
                finish_reason: FinishReason::Stop
            },
        ]
    );

    server.abort();
}

async fn spawn_clinical_app(config: AppConfig, provider: Arc<dyn Provider>) -> (String, Arc<AppState>, tokio::task::JoinHandle<()>) {
    let state = AppState::new(config, provider);
    let router = server::build_router(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{addr}"), state, handle)
}

#[tokio::test]
async fn provider_probe_supports_deepseek_and_anthropic_and_handles_failures() {
    let captured_headers = Arc::new(Mutex::new(Vec::<(Option<String>, Option<String>, Option<String>)>::new()));
    let captured_clone = Arc::clone(&captured_headers);

    let app = Router::new()
        .route(
            "/deepseek/v1/models",
            get(move |headers: HeaderMap| {
                let cap = Arc::clone(&captured_clone);
                async move {
                    cap.lock().unwrap().push((
                        headers
                            .get(header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string),
                        None,
                        None,
                    ));
                    axum::Json(json!({
                        "data": [
                            {
                                "id": "deepseek-flash",
                                "name": "DeepSeek-V4.1-Flash",
                                "context_window": 1048576,
                                "max_output_tokens": 393216,
                                "input_modalities": ["text", "image"],
                                "output_modalities": ["text"]
                            },
                            {
                                "id": "deepseek-chat",
                                "display_name": "DeepSeek Chat",
                                "context_length": 131072,
                                "max_tokens": 8192
                            }
                        ]
                    }))
                }
            }),
        )
        .route(
            "/anthropic/v1/models",
            get({
                let cap = Arc::clone(&captured_headers);
                move |headers: HeaderMap| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().unwrap().push((
                            None,
                            headers
                                .get("x-api-key")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string),
                            headers
                                .get("anthropic-version")
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string),
                        ));
                        axum::Json(json!({
                            "data": [
                                {
                                    "id": "claude-sonnet-4-5",
                                    "display_name": "Claude Sonnet 4.5",
                                    "max_input_tokens": 200000,
                                    "max_tokens": 16384
                                }
                            ]
                        }))
                    }
                }
            }),
        )
        .route(
            "/err404/v1/models",
            get(|| async { (StatusCode::NOT_FOUND, "no models endpoint") }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let mock_server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let (base, _state, app_handle) = spawn_clinical_app(
        AppConfig::default(),
        Arc::new(clinical_os::provider::mock::MockProvider::new()),
    )
    .await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. DeepSeek-style probe
    let ds_res: Value = client
        .post(format!("{base}/api/provider/probe"))
        .json(&json!({
            "provider": "openai-chat",
            "base_url": format!("http://{mock_addr}/deepseek/v1"),
            "api_key": "sk-ds-probe",
            "model": "deepseek-flash"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ds_res["reachable"], true);
    assert_eq!(ds_res["matched_model"]["id"], "deepseek-flash");
    assert_eq!(ds_res["matched_model"]["display_name"], "DeepSeek-V4.1-Flash");
    assert_eq!(ds_res["matched_model"]["context_window"], 1_048_576);
    assert_eq!(ds_res["matched_model"]["max_output_tokens"], 393_216);
    assert_eq!(ds_res["matched_model"]["input_modalities"], json!(["text", "image"]));
    assert_eq!(ds_res["models"][0]["id"], "deepseek-chat");
    assert_eq!(ds_res["models"][1]["id"], "deepseek-flash");

    // 2. Anthropic-style probe
    let ant_res: Value = client
        .post(format!("{base}/api/provider/probe"))
        .json(&json!({
            "provider": "anthropic-messages",
            "base_url": format!("http://{mock_addr}/anthropic/v1"),
            "api_key": "sk-ant-probe",
            "model": "claude-sonnet-4-5"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ant_res["reachable"], true);
    assert_eq!(ant_res["matched_model"]["context_window"], 200_000);
    assert_eq!(ant_res["matched_model"]["max_output_tokens"], 16_384);

    {
        let h = captured_headers.lock().unwrap();
        assert_eq!(h[0].0.as_deref(), Some("Bearer sk-ds-probe"));
        assert_eq!(h[1].1.as_deref(), Some("sk-ant-probe"));
        assert_eq!(h[1].2.as_deref(), Some("2023-06-01"));
    }

    // 3. 404 returns reachable: false without panicking
    let err_res: Value = client
        .post(format!("{base}/api/provider/probe"))
        .json(&json!({
            "provider": "openai-chat",
            "base_url": format!("http://{mock_addr}/err404/v1"),
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(err_res["reachable"], false);
    assert!(err_res["error"].as_str().unwrap().contains("404"));

    // 4. Unreachable port returns reachable: false
    let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);
    let unreachable_res: Value = client
        .post(format!("{base}/api/provider/probe"))
        .json(&json!({
            "provider": "openai-chat",
            "base_url": format!("http://{closed_addr}/v1"),
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(unreachable_res["reachable"], false);
    assert!(unreachable_res["error"].as_str().is_some());

    app_handle.abort();
    mock_server.abort();
}

#[tokio::test]
async fn provider_config_persists_hot_swaps_and_never_leaks_plaintext_api_key() {
    let data_dir = std::env::temp_dir().join(format!("clinical_os_cfg_test_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&data_dir).unwrap();

    // Mock upstream chat completions endpoint for hot-switched provider
    let (mock_url, mock_server) = spawn_mock_server("/v1/chat/completions", |headers, body| async move {
        let auth = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(auth, "Bearer sk-hot-secret-999");
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["model"], "deepseek-flash");

        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"hot-ok\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            Body::from(sse),
        )
            .into_response()
    })
    .await;

    let init_cfg = AppConfig {
        data_dir: Some(data_dir.clone()),
        ..AppConfig::default()
    };
    let (base, state, app_handle) = spawn_clinical_app(
        init_cfg,
        Arc::new(clinical_os::provider::mock::MockProvider::new()),
    )
    .await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // Update config via POST /api/provider/config with an explicit secret key
    let secret = "sk-hot-secret-999";
    let post_res = client
        .post(format!("{base}/api/provider/config"))
        .json(&json!({
            "provider": "openai-chat",
            "base_url": mock_url,
            "model": "deepseek-flash",
            "model_display_name": "DeepSeek-V4.1-Flash",
            "api_key_env": "DEEPSEEK_API_KEY",
            "api_key": secret,
            "context_window_tokens": 1048576,
            "max_tokens": 393216,
            "auto_compact_percent": 60,
            "input_modalities": ["text", "image"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(post_res.status(), StatusCode::OK);
    let post_text = post_res.text().await.unwrap();
    assert!(!post_text.contains(secret), "POST response leaked plaintext key");
    let post_json: Value = serde_json::from_str(&post_text).unwrap();
    assert_eq!(post_json["has_api_key"], true);
    assert_eq!(post_json["api_key_source"], "override");
    assert_eq!(post_json["persisted"], true);
    assert_eq!(post_json["auto_compact_percent"], 60);

    // GET /api/provider/config must NEVER leak plaintext key
    let get_res = client
        .get(format!("{base}/api/provider/config"))
        .send()
        .await
        .unwrap();
    assert_eq!(get_res.status(), StatusCode::OK);
    let get_text = get_res.text().await.unwrap();
    assert!(!get_text.contains(secret), "GET /api/provider/config leaked plaintext key");
    let get_json: Value = serde_json::from_str(&get_text).unwrap();
    assert_eq!(get_json["has_api_key"], true);
    assert_eq!(get_json["api_key_source"], "override");
    assert_eq!(get_json["model_display_name"], "DeepSeek-V4.1-Flash");
    assert_eq!(get_json["context_window_tokens"], 1_048_576);
    assert_eq!(get_json["auto_compact_percent"], 60);

    // /api/health & /api/workspace/status reflect live hot-swapped config
    let health_json: Value = client
        .get(format!("{base}/api/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health_json["provider"], "openai-chat");
    assert_eq!(health_json["model"], "deepseek-flash");
    assert_eq!(health_json["model_display_name"], "DeepSeek-V4.1-Flash");
    assert_eq!(health_json["context_window_tokens"], 1_048_576);
    assert_eq!(health_json["auto_compact_percent"], 60);
    assert_eq!(health_json["input_modalities"], json!(["text", "image"]));

    // Updating another field without re-sending api_key preserves override key
    let post2: Value = client
        .post(format!("{base}/api/provider/config"))
        .json(&json!({
            "provider": "openai-chat",
            "base_url": mock_url,
            "model": "deepseek-flash",
            "model_display_name": "DeepSeek-V4.1-Flash",
            "api_key_env": "DEEPSEEK_API_KEY",
            "api_key": "",
            "context_window_tokens": 1048576,
            "max_tokens": 393216,
            "auto_compact_percent": 70,
            "input_modalities": ["text", "image"]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(post2["api_key_source"], "override");
    assert_eq!(post2["auto_compact_percent"], 70);

    // Live chat uses the hot-swapped OpenAiChatProvider with the saved key
    let chat_res = client
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "测试热切", "session_id": "hot-swap-1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(chat_res.status(), StatusCode::OK);
    let chat_body = chat_res.text().await.unwrap();
    assert!(chat_body.contains("hot-ok"), "chat response: {chat_body}");

    // Verify file persisted to <data_dir>/config.json and CLI precedence on restart
    assert!(data_dir.join("config.json").is_file());
    let saved = SavedConfig::load(&data_dir).unwrap().expect("saved config");
    assert_eq!(saved.auto_compact_percent, 70);
    assert_eq!(saved.api_key_override.as_deref(), Some(secret));

    let default_matches = CliArgs::command().get_matches_from(["clinical-os"]);
    let default_args = CliArgs::from_arg_matches(&default_matches).unwrap();
    let loaded_cfg = AppConfig::merge_cli_and_saved_config(default_args, &default_matches, Some(saved.clone()));
    assert_eq!(loaded_cfg.provider, ProviderKind::OpenAiChat);
    assert_eq!(loaded_cfg.model, "deepseek-flash");
    assert_eq!(loaded_cfg.auto_compact_percent, 70);

    let mock_matches = CliArgs::command().get_matches_from(["clinical-os", "--provider", "mock"]);
    let mock_args = CliArgs::from_arg_matches(&mock_matches).unwrap();
    let mock_cfg = AppConfig::merge_cli_and_saved_config(mock_args, &mock_matches, Some(saved));
    assert_eq!(mock_cfg.provider, ProviderKind::Mock);

    drop(state);
    app_handle.abort();
    mock_server.abort();
    let _ = std::fs::remove_dir_all(&data_dir);
}

struct ThresholdTestProvider {
    scripts: Mutex<std::collections::VecDeque<(usize, u64)>>,
    calls: Mutex<Vec<(Vec<ChatMessage>, usize)>>,
}

impl Provider for ThresholdTestProvider {
    fn name(&self) -> &'static str {
        "threshold-mock"
    }

    fn stream_chat<'a>(
        &'a self,
        messages: Vec<ChatMessage>,
        tx: mpsc::Sender<StreamEvent>,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        self.stream_chat_with_options(
            messages,
            Vec::new(),
            None,
            ChatRequestOptions::default(),
            tx,
            CancellationToken::new(),
        )
    }

    fn stream_chat_with_options<'a>(
        &'a self,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinitionSpec>,
        _tool_choice: Option<String>,
        _options: ChatRequestOptions,
        tx: mpsc::Sender<StreamEvent>,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        self.calls.lock().unwrap().push((messages, tools.len()));
        let next = self.scripts.lock().unwrap().pop_front().unwrap();
        Box::pin(async move {
            let _ = tx
                .send(StreamEvent::ContentDelta {
                    text: format!("turn-{}", next.0),
                })
                .await;
            if next.1 > 0 {
                let _ = tx
                    .send(StreamEvent::Usage {
                        usage: TokenUsage {
                            input_tokens: Some(next.1),
                            output_tokens: Some(10),
                            cache_read_tokens: None,
                            cache_write_tokens: None,
                        },
                    })
                    .await;
            }
            let _ = tx
                .send(StreamEvent::Done {
                    finish_reason: FinishReason::Stop,
                })
                .await;
        })
    }
}

#[tokio::test]
async fn auto_compact_percent_accepts_free_range_and_triggers_at_exact_threshold() {
    let provider = Arc::new(ThresholdTestProvider {
        scripts: Mutex::new(std::collections::VecDeque::from(vec![
            (1, 200),
            (2, 499), // below 1000 * 50% = 500 -> turn 3 must NOT compact
            (3, 500), // hits 500 -> turn 4 MUST auto-compact before running
            (99, 0),  // auto-compaction summary call (tools = 0)
            (4, 150), // turn 4 main call
        ])),
        calls: Mutex::new(Vec::new()),
    });

    let cfg = AppConfig {
        provider: ProviderKind::Mock,
        context_window_tokens: Some(1000),
        auto_compact_percent: 50,
        ..AppConfig::default()
    };
    let (base, _state, app_handle) = spawn_clinical_app(cfg, provider.clone()).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. Turns 1..3 stay below/reach 500; turn 3 must NOT auto-compact (usage was 499 < 500)
    for idx in 1..=3 {
        let body = client
            .post(format!("{base}/api/chat"))
            .json(&json!({
                "message": format!("msg-{idx}"),
                "session_id": "pct-50",
                "enable_tools": true
            }))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            !body.contains("\"type\":\"compacted\""),
            "turn {idx} should not compact before hitting 500: {body}"
        );
    }

    // 2. Turn 4 sees prior usage 500 >= 1000 * 50 / 100 and auto-compacts
    let t4_body = client
        .post(format!("{base}/api/chat"))
        .json(&json!({
            "message": "msg-4",
            "session_id": "pct-50",
            "enable_tools": true
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        t4_body.contains("\"type\":\"compacted\"") && t4_body.contains("\"auto\":true"),
        "turn 4 must auto-compact at exact 50% threshold (500): {t4_body}"
    );

    let calls = provider.calls.lock().unwrap();
    assert_eq!(calls.len(), 5);
    assert_eq!(calls[3].1, 0, "auto-compaction call must use tools=[]");
    drop(calls);

    // 3. Config API rejects out-of-range (<10 or >95) and accepts arbitrary integer in 10..=95
    for bad in [5u8, 9, 96, 100] {
        let bad_res = client
            .post(format!("{base}/api/provider/config"))
            .json(&json!({
                "provider": "mock",
                "base_url": "https://api.deepseek.com/v1",
                "model": "mock",
                "context_window_tokens": 2000,
                "max_tokens": 1024,
                "auto_compact_percent": bad,
                "input_modalities": []
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_res.status(), StatusCode::BAD_REQUEST, "expected 400 for {bad}");
    }

    let custom_ok = client
        .post(format!("{base}/api/provider/config"))
        .json(&json!({
            "provider": "mock",
            "base_url": "https://api.deepseek.com/v1",
            "model": "mock",
            "context_window_tokens": 2000,
            "max_tokens": 1024,
            "auto_compact_percent": 55,
            "input_modalities": []
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(custom_ok.status(), StatusCode::OK);
    let custom_json: Value = custom_ok.json().await.unwrap();
    assert_eq!(custom_json["auto_compact_percent"], 55);

    app_handle.abort();
}

#[tokio::test]
async fn provider_probe_reuses_inactive_profile_saved_key_without_borrowing_active_key() {
    let data_dir =
        std::env::temp_dir().join(format!("clinical_os_probe_profile_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&data_dir).unwrap();

    let captured_auth = Arc::new(Mutex::new(Vec::<(Option<String>, Option<String>)>::new()));
    let captured_clone = captured_auth.clone();
    let app = Router::new().route(
        "/v1/models",
        axum::routing::get(move |headers: axum::http::HeaderMap| {
            let captured_clone = captured_clone.clone();
            async move {
                let auth = headers
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                let x_api_key = headers
                    .get("x-api-key")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                captured_clone.lock().unwrap().push((auth, x_api_key));
                axum::Json(json!({
                    "data": [{
                        "id": "inactive-probe-model",
                        "display_name": "Inactive Probe Model",
                        "context_window": 128000,
                        "max_output_tokens": 8192
                    }]
                }))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let mock_server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let init_cfg = AppConfig {
        data_dir: Some(data_dir.clone()),
        ..AppConfig::default()
    };
    let (base, _state, app_handle) = spawn_clinical_app(
        init_cfg,
        Arc::new(clinical_os::provider::mock::MockProvider::new()),
    )
    .await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. Save active profile with its own private key
    let active_res = client
        .put(format!("{base}/api/provider/profiles/active-main"))
        .json(&json!({
            "name": "Active Main",
            "provider": "openai-chat",
            "base_url": format!("http://{mock_addr}/v1"),
            "model": "active-model",
            "api_key_env": "CLINICAL_OS_TEST_UNSET_ACTIVE_KEY",
            "api_key": "sk-active-saved",
            "max_tokens": 2048,
            "auto_compact_percent": 75,
            "activate": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(active_res.status(), StatusCode::OK);

    // 2. Save inactive profile with its own private key (activate: false)
    let inactive_res = client
        .put(format!("{base}/api/provider/profiles/inactive-standby"))
        .json(&json!({
            "name": "Inactive Standby",
            "provider": "openai-chat",
            "base_url": format!("http://{mock_addr}/v1"),
            "model": "inactive-probe-model",
            "api_key_env": "CLINICAL_OS_TEST_UNSET_INACTIVE_KEY",
            "api_key": "sk-inactive-saved",
            "max_tokens": 2048,
            "auto_compact_percent": 75,
            "activate": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(inactive_res.status(), StatusCode::OK);

    // 3. Save inactive profile with NO private key (activate: false)
    let inactive_nokey_res = client
        .put(format!("{base}/api/provider/profiles/inactive-nokey"))
        .json(&json!({
            "name": "Inactive NoKey",
            "provider": "openai-chat",
            "base_url": format!("http://{mock_addr}/v1"),
            "model": "inactive-probe-model",
            "api_key_env": "CLINICAL_OS_TEST_UNSET_NOKEY_ENV",
            "max_tokens": 2048,
            "auto_compact_percent": 75,
            "activate": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(inactive_nokey_res.status(), StatusCode::OK);

    // Seed a data_dir/.env value for both inactive env and a distinct Anthropic env
    std::fs::write(
        data_dir.join(".env"),
        "CLINICAL_OS_TEST_UNSET_INACTIVE_KEY=sk-from-dotenv\nCLINICAL_OS_TEST_CROSS_ANTHROPIC_KEY=sk-ant-from-dotenv\n",
    )
    .unwrap();

    // 4. Probe inactive profile with profile_id and NO explicit api_key -> saved private key beats .env
    let probe_saved: Value = client
        .post(format!("{base}/api/provider/probe"))
        .json(&json!({
            "provider": "openai-chat",
            "base_url": format!("http://{mock_addr}/v1"),
            "profile_id": "inactive-standby",
            "model": "inactive-probe-model"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(probe_saved["reachable"], true);
    assert_eq!(probe_saved["matched_model"]["id"], "inactive-probe-model");

    // 5. Explicit api_key still overrides the saved profile key
    let probe_override: Value = client
        .post(format!("{base}/api/provider/probe"))
        .json(&json!({
            "provider": "openai-chat",
            "base_url": format!("http://{mock_addr}/v1"),
            "profile_id": "inactive-standby",
            "api_key": "sk-explicit-draft",
            "model": "inactive-probe-model"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(probe_override["reachable"], true);

    // 6. Inactive profile without a saved key must NOT borrow the active profile's key
    let probe_nokey: Value = client
        .post(format!("{base}/api/provider/probe"))
        .json(&json!({
            "provider": "openai-chat",
            "base_url": format!("http://{mock_addr}/v1"),
            "profile_id": "inactive-nokey",
            "model": "inactive-probe-model"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(probe_nokey["reachable"], true);

    // 7. Switching to a different provider + env var while editing an existing profile
    // must NOT reuse the old profile's private key across providers
    let probe_cross_provider: Value = client
        .post(format!("{base}/api/provider/probe"))
        .json(&json!({
            "provider": "anthropic-messages",
            "base_url": format!("http://{mock_addr}/v1"),
            "profile_id": "inactive-standby",
            "api_key_env": "CLINICAL_OS_TEST_CROSS_ANTHROPIC_KEY",
            "model": "inactive-probe-model"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(probe_cross_provider["reachable"], true);

    {
        let auths = captured_auth.lock().unwrap();
        assert_eq!(auths.len(), 4);
        assert_eq!(auths[0].0.as_deref(), Some("Bearer sk-inactive-saved"));
        assert_eq!(auths[1].0.as_deref(), Some("Bearer sk-explicit-draft"));
        assert_eq!(auths[2].0.as_deref(), None);
        assert_eq!(auths[3].0.as_deref(), None);
        assert_eq!(auths[3].1.as_deref(), Some("sk-ant-from-dotenv"));
    }

    app_handle.abort();
    mock_server.abort();
    let _ = std::fs::remove_dir_all(&data_dir);
}
