use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::Router;
use bytes::Bytes;
use futures::future::BoxFuture;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use clinical_os::agent::{AgentRuntime, AgentTranscriptTarget};
use clinical_os::api::build_thin_runtime_system_prompt_with_plugins;
use clinical_os::attachments::{encode_base64, AttachmentStore};
use clinical_os::config::{AppConfig, ProviderKind};
use clinical_os::ledger::CheckStatus;
use clinical_os::plugins::PluginRegistry;
use clinical_os::protocol::{
    AttachmentKind, ChatMessage, FinishReason, StreamEvent, ToolCall, ToolCallFunction,
};
use clinical_os::provider::anthropic_messages::AnthropicMessagesProvider;
use clinical_os::provider::openai_chat::OpenAiChatProvider;
use clinical_os::provider::openai_responses::OpenAiResponsesProvider;
use clinical_os::provider::{ChatRequestOptions, Provider};
use clinical_os::server::{self, AppState};
use clinical_os::source::quote::verify_quote;
use clinical_os::source::{compute_sha256_hex, SourceRoot};
use clinical_os::tools::{ToolContext, ToolDefinitionSpec, ToolRegistry};
use clinical_os::transcript::{TranscriptRecord, TranscriptStore};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn test_http_client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn sample_png_bytes() -> Vec<u8> {
    // Valid PNG magic + minimal IHDR chunk
    b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90wS\xde"
        .to_vec()
}

fn test_config_with_data_dir(data_dir: Option<PathBuf>) -> AppConfig {
    AppConfig {
        provider: ProviderKind::Mock,
        base_url: "http://127.0.0.1:8080/v1".to_string(),
        model: "mock-model".to_string(),
        idle_timeout: Duration::from_secs(5),
        data_dir,
        ..AppConfig::default()
    }
}

async fn spawn_app_server(state: Arc<AppState>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = server::build_router(state);
    let handle = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{addr}"), handle)
}

async fn spawn_mock_upstream(
    route_path: &'static str,
    sse_chunks: Vec<&'static str>,
) -> (
    String,
    Arc<Mutex<Vec<Value>>>,
    tokio::task::JoinHandle<()>,
) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured);
    let app = Router::new().route(
        route_path,
        post(move |body: Bytes| {
            let captured = Arc::clone(&captured_clone);
            let chunks = sse_chunks.clone();
            async move {
                let parsed: Value = serde_json::from_slice(&body).unwrap();
                captured.lock().unwrap().push(parsed);
                let payload = chunks.join("");
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    Body::from(payload),
                )
                    .into_response()
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), captured, handle)
}

#[tokio::test]
async fn attachments_http_arbitrary_files_dedup_validation_and_get() {
    let tmp = TempDir::new("v03d_http");
    let client = test_http_client();

    // 1. Without data_dir -> 503 on upload and 400 when /api/chat receives attachments
    let state_no_dir = AppState::new(
        test_config_with_data_dir(None),
        Arc::new(clinical_os::provider::mock::MockProvider::new()),
    );
    let (base_no_dir, srv_no_dir) = spawn_app_server(state_no_dir).await;
    let res_503 = client
        .post(format!("{base_no_dir}/api/attachments?filename=lab.png"))
        .header(header::CONTENT_TYPE, "image/png")
        .body(sample_png_bytes())
        .send()
        .await
        .unwrap();
    assert_eq!(res_503.status(), StatusCode::SERVICE_UNAVAILABLE);

    let fake_id = format!("{}.png", "a".repeat(64));
    let res_400_no_dir = client
        .post(format!("{base_no_dir}/api/chat"))
        .json(&json!({
            "message": "",
            "attachments": [{ "id": fake_id }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res_400_no_dir.status(), StatusCode::BAD_REQUEST);
    srv_no_dir.abort();

    // 2. With data_dir -> upload PNG, .md, .json, unknown binary .dat; dedup, reject empty & bad image magic
    let state = AppState::new(
        test_config_with_data_dir(Some(tmp.path().to_path_buf())),
        Arc::new(clinical_os::provider::mock::MockProvider::new()),
    );
    let (base, srv) = spawn_app_server(state).await;

    let png = sample_png_bytes();
    let up1 = client
        .post(format!("{base}/api/attachments?filename=lab_panel.png"))
        .header(header::CONTENT_TYPE, "image/png")
        .body(png.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(up1.status(), StatusCode::OK);
    let up1_json: Value = up1.json().await.unwrap();
    let expected_sha = compute_sha256_hex(&png);
    let expected_id = format!("{expected_sha}.png");
    assert_eq!(up1_json["id"], expected_id);
    assert_eq!(up1_json["sha256"], expected_sha);
    assert_eq!(up1_json["mime_type"], "image/png");
    assert_eq!(up1_json["kind"], "image");
    assert_eq!(up1_json["bytes"], png.len() as u64);
    assert_eq!(up1_json["url"], format!("/api/attachments/{expected_id}"));

    // Same content with different name deduplicates to same SHA-256 id
    let up2 = client
        .post(format!("{base}/api/attachments?filename=copy.png"))
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(png.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(up2.status(), StatusCode::OK);
    let up2_json: Value = up2.json().await.unwrap();
    assert_eq!(up2_json["id"], expected_id);

    // Upload .md -> File
    let md_bytes = b"# Synthetic Protocol\nQuote target: Alpha-99.\n".to_vec();
    let up_md = client
        .post(format!("{base}/api/attachments?filename=guideline.md"))
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(md_bytes.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(up_md.status(), StatusCode::OK);
    let up_md_json: Value = up_md.json().await.unwrap();
    assert_eq!(up_md_json["mime_type"], "text/markdown");
    assert_eq!(up_md_json["kind"], "file");

    // Upload .json -> File
    let json_bytes = br#"{"crp": 18.5, "unit": "mg/L"}"#.to_vec();
    let up_json = client
        .post(format!("{base}/api/attachments?filename=labs.json"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(json_bytes.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(up_json.status(), StatusCode::OK);
    let up_json_val: Value = up_json.json().await.unwrap();
    assert_eq!(up_json_val["kind"], "file");
    assert!(up_json_val["id"].as_str().unwrap().ends_with(".json"));

    // Upload unknown binary .dat -> File, GET retrieves byte-identical payload
    let dat_bytes = vec![0x00, 0x11, 0xFF, 0xFE, 0x42, 0x99];
    let up_dat = client
        .post(format!("{base}/api/attachments?filename=dicom_meta.dat"))
        .body(dat_bytes.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(up_dat.status(), StatusCode::OK);
    let up_dat_val: Value = up_dat.json().await.unwrap();
    assert_eq!(up_dat_val["kind"], "file");
    let dat_id = up_dat_val["id"].as_str().unwrap();
    assert!(dat_id.ends_with(".dat"));

    let get_dat = client
        .get(format!("{base}/api/attachments/{dat_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(get_dat.status(), StatusCode::OK);
    assert_eq!(get_dat.bytes().await.unwrap().as_ref(), dat_bytes.as_slice());

    // GET PNG retrieves byte-identical payload + content-type
    let get_png = client
        .get(format!("{base}/api/attachments/{expected_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(get_png.status(), StatusCode::OK);
    assert_eq!(
        get_png.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_eq!(get_png.bytes().await.unwrap().as_ref(), png.as_slice());

    // Reject empty and missing ID
    let res_empty = client
        .post(format!("{base}/api/attachments?filename=empty.txt"))
        .body(Vec::<u8>::new())
        .send()
        .await
        .unwrap();
    assert_eq!(res_empty.status(), StatusCode::BAD_REQUEST);

    let res_get_missing = client
        .get(format!("{base}/api/attachments/{}.png", "b".repeat(64)))
        .send()
        .await
        .unwrap();
    assert_eq!(res_get_missing.status(), StatusCode::NOT_FOUND);

    // Reject empty message + empty attachments, and reject missing attachment ID on /api/chat
    let res_empty_chat = client
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "   ", "attachments": [] }))
        .send()
        .await
        .unwrap();
    assert_eq!(res_empty_chat.status(), StatusCode::BAD_REQUEST);

    let res_missing_att_chat = client
        .post(format!("{base}/api/chat"))
        .json(&json!({
            "message": "看图",
            "attachments": [{ "id": format!("{}.png", "c".repeat(64)) }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res_missing_att_chat.status(), StatusCode::BAD_REQUEST);

    srv.abort();
}

#[tokio::test]
async fn folder_three_step_upload_preserves_nested_tree() {
    let tmp = TempDir::new("v03d_folder_http");
    let client = test_http_client();
    let state = AppState::new(
        test_config_with_data_dir(Some(tmp.path().to_path_buf())),
        Arc::new(clinical_os::provider::mock::MockProvider::new()),
    );
    let (base, srv) = spawn_app_server(state).await;

    // Step 1: create folder
    let create_res = client
        .post(format!("{base}/api/attachments/folders"))
        .json(&json!({ "name": "knee-case-pack" }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_res.status(), StatusCode::OK);
    let create_json: Value = create_res.json().await.unwrap();
    let folder_id = create_json["id"].as_str().unwrap().to_string();
    assert!(folder_id.starts_with("dir-"));
    assert_eq!(create_json["name"], "knee-case-pack");

    // Step 2: upload nested files (.md, .png, .dat) and reject `..` rel_path
    let bad_rel = client
        .post(format!(
            "{base}/api/attachments/folders/{folder_id}/files?rel_path=..%2Fescape.txt"
        ))
        .body(b"evil".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(bad_rel.status(), StatusCode::BAD_REQUEST);

    let md_bytes = b"# Nested Note\nMeniscus grade II.\n".to_vec();
    let png_bytes = sample_png_bytes();
    let raw_bytes = vec![0x00, 0x01, 0x02];

    for (rel, body) in [
        ("notes/summary.md", md_bytes.clone()),
        ("imaging/mri/slice01.png", png_bytes.clone()),
        ("raw/meta.dat", raw_bytes.clone()),
    ] {
        let up = client
            .post(format!(
                "{base}/api/attachments/folders/{folder_id}/files?rel_path={rel}"
            ))
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(up.status(), StatusCode::OK, "failed uploading {rel}");
    }

    // Step 3: finalize
    let fin = client
        .post(format!("{base}/api/attachments/folders/{folder_id}/finalize"))
        .json(&json!({ "name": "knee-case-pack" }))
        .send()
        .await
        .unwrap();
    assert_eq!(fin.status(), StatusCode::OK);
    let fin_json: Value = fin.json().await.unwrap();
    assert_eq!(fin_json["id"], folder_id);
    assert_eq!(fin_json["kind"], "folder");
    assert_eq!(fin_json["filename"], "knee-case-pack");
    assert_eq!(fin_json["file_count"], 3);
    assert_eq!(
        fin_json["bytes"],
        (md_bytes.len() + png_bytes.len() + raw_bytes.len()) as u64
    );

    // Verify exact disk preservation
    let folder_disk = tmp.path().join("attachments").join("folders").join(&folder_id);
    assert_eq!(
        fs::read(folder_disk.join("imaging/mri/slice01.png")).unwrap(),
        png_bytes
    );
    assert_eq!(
        fs::read(folder_disk.join("notes/summary.md")).unwrap(),
        md_bytes
    );

    srv.abort();
}

#[tokio::test]
async fn three_standard_protocols_emit_user_and_tool_multimodal_payloads() {
    let tmp = TempDir::new("v03d_protocols");
    let store = AttachmentStore::new(tmp.path());
    let png = sample_png_bytes();
    let img_att = store.save("lab.png", Some("image/png"), &png).unwrap();
    let md_att = store
        .save("note.md", Some("text/markdown"), b"# Guide\nCRP threshold\n")
        .unwrap();
    let folder_sess = store.create_folder("mini-dir").unwrap();
    store
        .save_folder_file(&folder_sess.id, "sub/chart.png", &png)
        .unwrap();
    store
        .save_folder_file(&folder_sess.id, "sub/info.txt", b"extra info")
        .unwrap();
    let folder_att = store.describe_folder(&folder_sess.id, None).unwrap();

    let expected_b64 = encode_base64(&png);
    let expected_data_uri = format!("data:image/png;base64,{expected_b64}");

    let msgs = vec![
        ChatMessage::system("sys"),
        ChatMessage::user("纯文本历史消息"),
        ChatMessage::assistant("已收到"),
        ChatMessage::user_with_attachments(
            "请结合化验单、说明和文件夹解读",
            vec![img_att.clone(), md_att.clone(), folder_att.clone()],
        ),
        ChatMessage::assistant_tool_calls(
            "",
            vec![ToolCall {
                id: "call_view_1".to_string(),
                kind: "function".to_string(),
                function: ToolCallFunction {
                    name: "view_image".to_string(),
                    arguments: json!({ "attachment_id": img_att.id }).to_string(),
                },
            }],
        ),
        ChatMessage::tool_result_with_attachments(
            "call_view_1",
            r#"{"ok":true,"note":"已加载图片供视觉观察"}"#,
            vec![img_att.clone()],
        ),
    ];
    let opts = ChatRequestOptions {
        cache_key: None,
        attachments_dir: Some(store.dir().to_path_buf()),
        reasoning_effort: None,
    };

    // 1. OpenAI Chat Completions
    let (chat_base, chat_cap, chat_srv) = spawn_mock_upstream(
        "/v1/chat/completions",
        vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ],
    )
    .await;
    let chat_provider = OpenAiChatProvider::new(
        format!("{chat_base}/v1"),
        "gpt-4o".into(),
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let (tx, mut rx) = mpsc::channel(16);
    chat_provider
        .stream_chat_with_options(
            msgs.clone(),
            vec![],
            None,
            opts.clone(),
            tx,
            CancellationToken::new(),
        )
        .await;
    while rx.recv().await.is_some() {}
    let chat_req = chat_cap.lock().unwrap().pop().unwrap();
    // Attachment-free user message stays plain string
    assert_eq!(chat_req["messages"][1]["content"], "纯文本历史消息");
    assert!(chat_req["messages"][1].get("attachments").is_none());
    // Multimodal user message includes text (file + folder manifest) + 2 inline images (img_att + folder small image)
    let chat_mm = chat_req["messages"][3]["content"].as_array().unwrap();
    assert_eq!(chat_mm[0]["type"], "text");
    let mm_text = chat_mm[0]["text"].as_str().unwrap();
    assert!(mm_text.contains("请结合化验单、说明和文件夹解读"));
    assert!(mm_text.contains(&md_att.sha256));
    assert!(mm_text.contains("sub/chart.png"));
    assert_eq!(chat_mm[1]["type"], "image_url");
    assert_eq!(chat_mm[1]["image_url"]["url"], expected_data_uri);
    assert_eq!(chat_mm[2]["type"], "image_url");
    assert_eq!(chat_mm[2]["image_url"]["url"], expected_data_uri);
    // Role::Tool with image emits standard tool message followed by user vision observation message
    assert_eq!(chat_req["messages"][5]["role"], "tool");
    assert_eq!(chat_req["messages"][5]["tool_call_id"], "call_view_1");
    assert_eq!(chat_req["messages"][6]["role"], "user");
    let tool_vision = chat_req["messages"][6]["content"].as_array().unwrap();
    assert_eq!(tool_vision[0]["type"], "text");
    assert!(tool_vision[0]["text"]
        .as_str()
        .unwrap()
        .contains("[view_image 视觉观察，非客观验真源]"));
    assert_eq!(tool_vision[1]["type"], "image_url");
    assert_eq!(tool_vision[1]["image_url"]["url"], expected_data_uri);
    chat_srv.abort();

    // 2. OpenAI Responses API
    let (resp_base, resp_cap, resp_srv) = spawn_mock_upstream(
        "/v1/responses",
        vec![
            "event: response.output_text.delta\ndata: {\"delta\":\"ok\"}\n\n",
            "event: response.completed\ndata: {\"response\":{\"status\":\"completed\"}}\n\n",
        ],
    )
    .await;
    let resp_provider = OpenAiResponsesProvider::new(
        format!("{resp_base}/v1"),
        "gpt-5".into(),
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let (tx, mut rx) = mpsc::channel(16);
    resp_provider
        .stream_chat_with_options(
            msgs.clone(),
            vec![],
            None,
            opts.clone(),
            tx,
            CancellationToken::new(),
        )
        .await;
    while rx.recv().await.is_some() {}
    let resp_req = resp_cap.lock().unwrap().pop().unwrap();
    assert_eq!(resp_req["input"][0]["content"], "纯文本历史消息");
    let resp_mm = resp_req["input"][2]["content"].as_array().unwrap();
    assert_eq!(resp_mm[0]["type"], "input_text");
    assert_eq!(resp_mm[1]["type"], "input_image");
    assert_eq!(resp_mm[1]["image_url"], expected_data_uri);
    // Role::Tool with image -> function_call_output.output array [input_text, input_image]
    let resp_tool_out = resp_req["input"][4]["output"].as_array().unwrap();
    assert_eq!(resp_req["input"][4]["type"], "function_call_output");
    assert_eq!(resp_req["input"][4]["call_id"], "call_view_1");
    assert_eq!(resp_tool_out[0]["type"], "input_text");
    assert_eq!(resp_tool_out[1]["type"], "input_image");
    assert_eq!(resp_tool_out[1]["image_url"], expected_data_uri);
    resp_srv.abort();

    // 3. Anthropic Messages API
    let (anth_base, anth_cap, anth_srv) = spawn_mock_upstream(
        "/v1/messages",
        vec![
            "event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":10}}}\n\n",
            "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
            "event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
            "event: message_stop\ndata: {}\n\n",
        ],
    )
    .await;
    let anth_provider = AnthropicMessagesProvider::new(
        format!("{anth_base}/v1"),
        "claude-sonnet".into(),
        Some("sk-ant".into()),
        Duration::from_secs(5),
        1024,
    )
    .unwrap();
    let (tx, mut rx) = mpsc::channel(16);
    anth_provider
        .stream_chat_with_options(msgs, vec![], None, opts.clone(), tx, CancellationToken::new())
        .await;
    while rx.recv().await.is_some() {}
    let anth_req = anth_cap.lock().unwrap().pop().unwrap();
    let anth_mm = anth_req["messages"][2]["content"].as_array().unwrap();
    assert_eq!(anth_mm[0]["type"], "text");
    assert_eq!(anth_mm[1]["type"], "image");
    assert_eq!(anth_mm[1]["source"]["type"], "base64");
    assert_eq!(anth_mm[1]["source"]["media_type"], "image/png");
    assert_eq!(anth_mm[1]["source"]["data"], expected_b64);
    // Role::Tool with image -> tool_result.content array [text, image]
    let anth_tool_res = &anth_req["messages"][4]["content"][0];
    assert_eq!(anth_tool_res["type"], "tool_result");
    assert_eq!(anth_tool_res["tool_use_id"], "call_view_1");
    let anth_tool_blocks = anth_tool_res["content"].as_array().unwrap();
    assert_eq!(anth_tool_blocks[0]["type"], "text");
    assert_eq!(anth_tool_blocks[1]["type"], "image");
    assert_eq!(anth_tool_blocks[1]["source"]["data"], expected_b64);
    // Cache breakpoints stay <= 3
    let raw_anth = serde_json::to_string(&anth_req).unwrap();
    assert!(raw_anth.matches("cache_control").count() <= 3);
    anth_srv.abort();

    // 4. Missing file on disk degrades gracefully to text placeholder without erroring
    fs::remove_file(store.resolve_path(&img_att.id).unwrap()).unwrap();
    let (deg_base, deg_cap, deg_srv) = spawn_mock_upstream(
        "/v1/chat/completions",
        vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"degraded-ok\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ],
    )
    .await;
    let deg_provider = OpenAiChatProvider::new(
        format!("{deg_base}/v1"),
        "gpt-4o".into(),
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let (tx, mut rx) = mpsc::channel(16);
    deg_provider
        .stream_chat_with_options(
            vec![ChatMessage::user_with_attachments("", vec![img_att])],
            vec![],
            None,
            opts,
            tx,
            CancellationToken::new(),
        )
        .await;
    let mut got_done = false;
    while let Some(ev) = rx.recv().await {
        if matches!(ev, StreamEvent::Done { .. }) {
            got_done = true;
        }
    }
    assert!(got_done);
    let deg_req = deg_cap.lock().unwrap().pop().unwrap();
    let deg_content = deg_req["messages"][0]["content"].as_str().unwrap();
    assert!(deg_content.contains("图片附件无法读取"));
    deg_srv.abort();
}

#[tokio::test]
async fn read_attachment_and_view_image_tools_work_end_to_end_without_bloating_jsonl() {
    let tmp = TempDir::new("v03d_tools");
    let att_store = AttachmentStore::new(tmp.path());
    let tstore = TranscriptStore::new(tmp.path());

    // Build a folder with a multi-line text file (>200 lines) and a PNG image
    let folder = att_store.create_folder("study-pack").unwrap();
    let long_md: String = (1..=250)
        .map(|i| format!("Line {i}: clinical observation item {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    att_store
        .save_folder_file(&folder.id, "docs/long.md", long_md.as_bytes())
        .unwrap();
    let png = sample_png_bytes();
    let b64 = encode_base64(&png);
    att_store
        .save_folder_file(&folder.id, "scans/xray.png", &png)
        .unwrap();
    let folder_att = att_store.describe_folder(&folder.id, None).unwrap();

    let ctx = ToolContext {
        transcript: Some(tstore.clone()),
        ..ToolContext::default()
    };
    let reg = ToolRegistry::for_context(&ctx);
    assert!(reg.contains("read_attachment"));
    assert!(reg.contains("view_image"));

    let read_tool = reg.get("read_attachment").unwrap();
    // 1. List folder directory
    let list_out = read_tool
        .execute(json!({ "attachment_id": folder.id }), &ctx)
        .await;
    assert!(!list_out.is_error, "{}", list_out.content);
    let list_json: Value = serde_json::from_str(&list_out.content).unwrap();
    assert_eq!(list_json["total_files"], 2);

    // 2. Paginated read of text file inside folder
    let page1 = read_tool
        .execute(
            json!({
                "attachment_id": folder.id,
                "rel_path": "docs/long.md",
                "start_line": 1
            }),
            &ctx,
        )
        .await;
    assert!(!page1.is_error, "{}", page1.content);
    let p1_json: Value = serde_json::from_str(&page1.content).unwrap();
    assert_eq!(p1_json["total_lines"], 250);
    assert_eq!(p1_json["start_line"], 1);
    assert_eq!(p1_json["end_line"], 200);
    assert_eq!(p1_json["truncated"], true);

    // 3. view_image on folder image returns zero-copy AttachmentRef without duplicating file or embedding base64
    let view_tool = reg.get("view_image").unwrap();
    let view_out = view_tool
        .execute(
            json!({
                "attachment_id": folder.id,
                "rel_path": "scans/xray.png"
            }),
            &ctx,
        )
        .await;
    assert!(!view_out.is_error, "{}", view_out.content);
    assert_eq!(view_out.attachments.len(), 1);
    assert_eq!(view_out.attachments[0].kind, AttachmentKind::Image);
    assert_eq!(
        view_out.attachments[0].id,
        format!("{}/scans/xray.png", folder.id)
    );
    assert!(!view_out.content.contains(&b64));
    let dup_copy_path = att_store
        .dir()
        .join(format!("{}.png", compute_sha256_hex(&png)));
    assert!(
        !dup_copy_path.exists(),
        "view_image must be zero-copy and NOT duplicate folder images into attachments root"
    );

    // 4. Full AgentRuntime loop: step 0 calls view_image, step 1 receives image in Role::Tool and finishes
    struct ScriptedViewImageProvider {
        step: AtomicUsize,
        seen_second_step_msgs: Mutex<Vec<ChatMessage>>,
        seen_att_dir: Mutex<Option<PathBuf>>,
    }
    impl Provider for ScriptedViewImageProvider {
        fn name(&self) -> &'static str {
            "scripted-view"
        }
        fn stream_chat<'a>(
            &'a self,
            _messages: Vec<ChatMessage>,
            _tx: mpsc::Sender<StreamEvent>,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
        fn stream_chat_with_options<'a>(
            &'a self,
            messages: Vec<ChatMessage>,
            _tools: Vec<ToolDefinitionSpec>,
            _tool_choice: Option<String>,
            options: ChatRequestOptions,
            tx: mpsc::Sender<StreamEvent>,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, ()> {
            let step = self.step.fetch_add(1, Ordering::SeqCst);
            *self.seen_att_dir.lock().unwrap() = options.attachments_dir;
            let folder_id_arg = messages[0].attachments[0].id.clone();
            if step == 1 {
                *self.seen_second_step_msgs.lock().unwrap() = messages;
            }
            Box::pin(async move {
                if step == 0 {
                    let _ = tx
                        .send(StreamEvent::ToolCallCompleted {
                            calls: vec![ToolCall {
                                id: "c_view".to_string(),
                                kind: "function".to_string(),
                                function: ToolCallFunction {
                                    name: "view_image".to_string(),
                                    arguments: json!({
                                        "attachment_id": folder_id_arg,
                                        "rel_path": "scans/xray.png"
                                    })
                                    .to_string(),
                                },
                            }],
                        })
                        .await;
                    let _ = tx
                        .send(StreamEvent::Done {
                            finish_reason: FinishReason::ToolCalls,
                        })
                        .await;
                } else {
                    let _ = tx
                        .send(StreamEvent::ContentDelta {
                            text: "影像已查看完成".to_string(),
                        })
                        .await;
                    let _ = tx
                        .send(StreamEvent::Done {
                            finish_reason: FinishReason::Stop,
                        })
                        .await;
                }
            })
        }
    }

    let scripted = Arc::new(ScriptedViewImageProvider {
        step: AtomicUsize::new(0),
        seen_second_step_msgs: Mutex::new(Vec::new()),
        seen_att_dir: Mutex::new(None),
    });
    let runtime = AgentRuntime::with_default_config(Arc::clone(&scripted) as Arc<dyn Provider>);
    let target = AgentTranscriptTarget {
        store: tstore.clone(),
        case_id: None,
        branch: None,
        session_id: "sess-tools".to_string(),
    };
    let (tx, mut rx) = mpsc::channel(32);
    let outcome = runtime
        .run_turn(
            vec![ChatMessage::user_with_attachments(
                "请看文件夹里的 xray.png",
                vec![folder_att],
            )],
            &reg,
            &ctx,
            Some(&target),
            tx,
            CancellationToken::new(),
        )
        .await;
    while rx.recv().await.is_some() {}
    assert_eq!(outcome.final_content, "影像已查看完成");
    assert_eq!(
        scripted.seen_att_dir.lock().unwrap().as_deref(),
        Some(att_store.dir())
    );
    let step2_msgs = scripted.seen_second_step_msgs.lock().unwrap();
    let tool_msg = step2_msgs
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("c_view"))
        .unwrap();
    assert_eq!(tool_msg.attachments.len(), 1);
    assert_eq!(tool_msg.attachments[0].kind, AttachmentKind::Image);

    // Transcript JSONL stays < 4 KiB and contains NO base64
    let jsonl_path = tstore.session_path(None, None, "sess-tools").unwrap();
    let raw_jsonl = fs::read_to_string(&jsonl_path).unwrap();
    assert!(!raw_jsonl.contains(&b64));
    for line in raw_jsonl.lines() {
        assert!(line.len() < 4096);
    }
}

#[tokio::test]
async fn local_absolute_path_read_attachment_and_view_image_zero_copy_and_corrupt_degrade() {
    let tmp = TempDir::new("v03d_local_abs");
    let local_dir = tmp.path().join("local_clinic");
    fs::create_dir_all(local_dir.join("sub")).unwrap();
    let text_file = local_dir.join("sub/notes.md");
    fs::write(&text_file, "line1\nline2\nline3\n").unwrap();
    let img_file = local_dir.join("sub/xray.png");
    let png = sample_png_bytes();
    fs::write(&img_file, &png).unwrap();
    let corrupt_file = local_dir.join("sub/corrupt.png");
    fs::write(&corrupt_file, b"not-a-valid-png").unwrap();

    // Works even without --data-dir / transcript configured
    let reg = ToolRegistry::for_context(&ToolContext::default());
    let read_tool = reg.get("read_attachment").unwrap();
    let view_tool = reg.get("view_image").unwrap();

    // 1. read_attachment(path = dir)
    let dir_out = read_tool
        .execute(
            json!({ "path": local_dir.to_string_lossy() }),
            &ToolContext::default(),
        )
        .await;
    assert!(!dir_out.is_error, "{}", dir_out.content);
    let dir_json: Value = serde_json::from_str(&dir_out.content).unwrap();
    assert_eq!(dir_json["kind"], "folder");
    assert_eq!(dir_json["total_files"], 3);

    // 2. read_attachment(path = text_file)
    let txt_out = read_tool
        .execute(
            json!({ "path": text_file.to_string_lossy(), "start_line": 2, "end_line": 3 }),
            &ToolContext::default(),
        )
        .await;
    assert!(!txt_out.is_error, "{}", txt_out.content);
    let txt_json: Value = serde_json::from_str(&txt_out.content).unwrap();
    assert_eq!(txt_json["total_lines"], 3);
    assert_eq!(txt_json["lines"].as_array().unwrap().len(), 2);

    // 3. view_image(path = img_file) -> zero-copy AttachmentRef resolved by absolute path
    let img_out = view_tool
        .execute(
            json!({ "path": img_file.to_string_lossy() }),
            &ToolContext::default(),
        )
        .await;
    assert!(!img_out.is_error, "{}", img_out.content);
    assert_eq!(img_out.attachments.len(), 1);
    assert!(std::path::Path::new(&img_out.attachments[0].id).is_absolute());
    let loaded_b64 = clinical_os::attachments::load_image_base64(&img_out.attachments[0], None).unwrap();
    assert_eq!(loaded_b64, encode_base64(&png));

    // 4. view_image(path = corrupt_file) -> degrades gracefully to readable text without attaching broken image
    let bad_out = view_tool
        .execute(
            json!({ "path": corrupt_file.to_string_lossy() }),
            &ToolContext::default(),
        )
        .await;
    assert!(!bad_out.is_error, "{}", bad_out.content);
    assert!(bad_out.attachments.is_empty());
    let bad_json: Value = serde_json::from_str(&bad_out.content).unwrap();
    assert_eq!(bad_json["degraded"], true);
}

#[tokio::test]
async fn transcript_jsonl_compact_restore_and_compaction_never_embed_base64() {
    let tmp = TempDir::new("v03d_transcript_compact");
    let client = test_http_client();

    let (up_base, up_cap, up_srv) = spawn_mock_upstream(
        "/v1/chat/completions",
        vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"收到影像与摘要\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ],
    )
    .await;

    let mut cfg = test_config_with_data_dir(Some(tmp.path().to_path_buf()));
    cfg.provider = ProviderKind::OpenAiChat;
    cfg.base_url = format!("{up_base}/v1");
    cfg.model = "vision-model".to_string();
    let provider = Arc::new(
        OpenAiChatProvider::new(cfg.base_url.clone(), cfg.model.clone(), None, Duration::from_secs(5))
            .unwrap(),
    );

    let state = AppState::new(cfg, provider);
    let (base, srv) = spawn_app_server(Arc::clone(&state)).await;

    let png = sample_png_bytes();
    let b64 = encode_base64(&png);
    let up = client
        .post(format!("{base}/api/attachments?filename=xray.png"))
        .header(header::CONTENT_TYPE, "image/png")
        .body(png)
        .send()
        .await
        .unwrap();
    let att: Value = up.json().await.unwrap();
    let att_id = att["id"].as_str().unwrap().to_string();

    // Turn 1: image-only (empty text + attachment!)
    let r1 = client
        .post(format!("{base}/api/chat"))
        .json(&json!({
            "message": "",
            "session_id": "sess-mm-1",
            "attachments": [{ "id": att_id, "filename": "xray.png" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let _ = r1.text().await.unwrap();

    // Turns 2 & 3 so compaction has >= 5 non-system messages
    for msg in ["第2轮提问", "第3轮提问"] {
        let r = client
            .post(format!("{base}/api/chat"))
            .json(&json!({
                "message": msg,
                "session_id": "sess-mm-1"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let _ = r.text().await.unwrap();
    }

    // Verify JSONL lines are < 4 KiB and NEVER contain base64
    let tstore = TranscriptStore::new(tmp.path());
    let jsonl_path = tstore.session_path(None, None, "sess-mm-1").unwrap();
    let raw_jsonl = fs::read_to_string(&jsonl_path).unwrap();
    assert!(!raw_jsonl.contains(&b64), "JSONL must never embed base64");
    for line in raw_jsonl.lines() {
        assert!(line.len() < 4096, "JSONL line exceeded 4 KiB: {}", line.len());
    }
    let loaded = tstore.load_session(None, None, "sess-mm-1").unwrap();
    let user1 = loaded.records.iter().find_map(|r| match r {
        TranscriptRecord::UserMsg { attachments, .. } if !attachments.is_empty() => Some(attachments),
        _ => None,
    });
    assert!(user1.is_some());
    assert_eq!(user1.unwrap()[0].kind, AttachmentKind::Image);

    // Clear in-memory history via /api/reset, then restore via /api/sessions/{id}/restore
    client
        .post(format!("{base}/api/reset"))
        .json(&json!({ "session_id": "sess-mm-1" }))
        .send()
        .await
        .unwrap();
    assert!(state.session_history_snapshot(None, None, "sess-mm-1").is_empty());

    let restore = client
        .post(format!("{base}/api/sessions/sess-mm-1/restore"))
        .send()
        .await
        .unwrap();
    assert_eq!(restore.status(), StatusCode::OK);
    let restored_hist = state.session_history_snapshot(None, None, "sess-mm-1");
    assert_eq!(restored_hist[0].attachments.len(), 1);
    assert_eq!(restored_hist[0].attachments[0].filename, "xray.png");

    // Trigger /api/sessions/compact and verify compaction prompt has NO base64, only metadata note
    up_cap.lock().unwrap().clear();
    let compact_res = client
        .post(format!("{base}/api/sessions/compact"))
        .json(&json!({ "session_id": "sess-mm-1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(compact_res.status(), StatusCode::OK);
    let compact_json: Value = compact_res.json().await.unwrap();
    assert_eq!(compact_json["compacted"], true);

    let captured_compact = up_cap.lock().unwrap().pop().unwrap();
    let compact_prompt = captured_compact["messages"][1]["content"].as_str().unwrap();
    assert!(!compact_prompt.contains(&b64));
    assert!(compact_prompt.contains("附带图片观察（非客观校验绿灯依据）"));
    assert!(compact_prompt.contains("xray.png"));

    srv.abort();
    up_srv.abort();
}

#[tokio::test]
async fn invariant2_attachments_never_enter_source_root_or_pass_verify_quote() {
    let tmp = TempDir::new("v03d_inv2");
    let source_dir = tmp.path().join("sources");
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(source_dir.join("real.md"), b"Legit source sentence.\n").unwrap();

    let att_store = AttachmentStore::new(tmp.path());
    let img = att_store
        .save("scan.png", Some("image/png"), &sample_png_bytes())
        .unwrap();
    let md = att_store
        .save(
            "uploaded.md",
            Some("text/markdown"),
            b"Uploaded guide sentence that must NOT pass verify_quote directly.\n",
        )
        .unwrap();
    let folder = att_store.create_folder("att-dir").unwrap();
    att_store
        .save_folder_file(
            &folder.id,
            "nested/guide.md",
            b"Folder guide sentence that must NOT pass verify_quote directly.\n",
        )
        .unwrap();

    let plugins = PluginRegistry::load(None, true);
    let source_root = SourceRoot::from_mounts(Some(&source_dir), plugins.source_mounts().clone())
        .unwrap()
        .unwrap();

    // Neither image, single file, nor folder file inside <data_dir>/attachments/ can PASS verify_quote
    let v_img = verify_quote(&source_root, &img.id, "PNG", None);
    assert_ne!(v_img.status, CheckStatus::Pass);
    let v_md = verify_quote(
        &source_root,
        &md.id,
        "Uploaded guide sentence",
        Some(&md.sha256),
    );
    assert_ne!(v_md.status, CheckStatus::Pass);
    let v_rel = verify_quote(
        &source_root,
        &format!("../attachments/{}", md.id),
        "Uploaded guide sentence",
        None,
    );
    assert_ne!(v_rel.status, CheckStatus::Pass);
    let v_folder = verify_quote(
        &source_root,
        &format!("../attachments/folders/{}/nested/guide.md", folder.id),
        "Folder guide sentence",
        None,
    );
    assert_ne!(v_folder.status, CheckStatus::Pass);

    let local_abs = tmp.path().join("local_outside.md");
    fs::write(&local_abs, b"Local file sentence that must NOT pass verify_quote.").unwrap();
    let v_local_abs = verify_quote(
        &source_root,
        &local_abs.to_string_lossy(),
        "Local file sentence",
        None,
    );
    assert_ne!(v_local_abs.status, CheckStatus::Pass);

    // System prompt statically states multimodal / attachment verification boundary
    let sys_prompt = build_thin_runtime_system_prompt_with_plugins(
        None,
        None,
        Some("sources"),
        &["verify_quote".to_string(), "plugin_author".to_string()],
        None,
        None,
    );
    assert!(sys_prompt.contains("严禁直接作为 verify_quote 确定性绿灯依据"));
    assert!(sys_prompt.contains("import_source"));
}

#[tokio::test]
async fn folder_and_file_attachments_link_with_v03c_plugin_author_import_source_and_verify_pass() {
    let tmp = TempDir::new("v03d_v03c_linkage");
    let att_store = AttachmentStore::new(tmp.path());
    let raw_md = b"# Clinical Guideline\r\nExact Verifiable Quote: Delta-9000.\r\n";
    let md_att = att_store
        .save("ortho_guideline.md", Some("text/markdown"), raw_md)
        .unwrap();

    // Also upload a folder containing nested .md + .png
    let folder = att_store.create_folder("ortho-pack").unwrap();
    let folder_md = b"# Folder Guideline\nExact Folder Quote: Omega-777.\n";
    att_store
        .save_folder_file(&folder.id, "sub/chapter1.md", folder_md)
        .unwrap();
    att_store
        .save_folder_file(&folder.id, "sub/figure1.png", &sample_png_bytes())
        .unwrap();
    let folder_att = att_store.describe_folder(&folder.id, None).unwrap();

    let plugins_dir = tmp.path().join("plugins");
    let plugins = Arc::new(PluginRegistry::load(Some(&plugins_dir), true));
    let ctx = ToolContext {
        plugins,
        plugins_dir: Some(plugins_dir.clone()),
        ..ToolContext::default()
    };
    let tools = ToolRegistry::for_context(&ctx);
    let author = tools.get("plugin_author").unwrap();

    let upsert = author
        .execute(
            json!({
                "action": "write_file",
                "plugin_id": "ortho-test",
                "rel_path": ".claude-plugin/plugin.json",
                "content": serde_json::to_string_pretty(&json!({
                    "name": "ortho-test",
                    "version": "0.1.0",
                    "description": "synthetic ortho test plugin"
                })).unwrap()
            }),
            &ctx,
        )
        .await;
    assert!(!upsert.is_error, "{}", upsert.content);

    // Capture what OpenAiChatProvider sends to upstream for folder + file attachments
    let (up_base, up_cap, up_srv) = spawn_mock_upstream(
        "/v1/chat/completions",
        vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ],
    )
    .await;
    let provider =
        OpenAiChatProvider::new(format!("{up_base}/v1"), "m".into(), None, Duration::from_secs(5))
            .unwrap();
    let (tx, mut rx) = mpsc::channel(16);
    provider
        .stream_chat_with_options(
            vec![ChatMessage::user_with_attachments(
                "请导入此指南和文件夹为专科插件真源",
                vec![md_att.clone(), folder_att.clone()],
            )],
            vec![],
            None,
            ChatRequestOptions {
                cache_key: None,
                attachments_dir: Some(att_store.dir().to_path_buf()),
                reasoning_effort: None,
            },
            tx,
            CancellationToken::new(),
        )
        .await;
    while rx.recv().await.is_some() {}

    let req = up_cap.lock().unwrap().pop().unwrap();
    let mm_parts = req["messages"][0]["content"].as_array().unwrap();
    let user_prompt = mm_parts[0]["text"].as_str().unwrap();
    let disk_paths: Vec<&str> = user_prompt
        .split("路径=")
        .skip(1)
        .filter_map(|seg| seg.split(" | ").next())
        .collect();
    assert_eq!(disk_paths.len(), 2, "expected file and folder disk paths: {user_prompt}");
    up_srv.abort();

    // 1. Import single file
    let imp_file = author
        .execute(
            json!({
                "action": "import_source",
                "plugin_id": "ortho-test",
                "from_path": disk_paths[0]
            }),
            &ctx,
        )
        .await;
    assert!(!imp_file.is_error, "{}", imp_file.content);
    let imp_file_val: Value = serde_json::from_str(&imp_file.content).unwrap();
    let file_source_ref = imp_file_val["files"][0]["source_ref"]
        .as_str()
        .unwrap()
        .to_string();

    // 2. Import uploaded folder directly
    let imp_folder = author
        .execute(
            json!({
                "action": "import_source",
                "plugin_id": "ortho-test",
                "from_path": disk_paths[1],
                "target_subdir": "bundle"
            }),
            &ctx,
        )
        .await;
    assert!(!imp_folder.is_error, "{}", imp_folder.content);
    let imp_folder_val: Value = serde_json::from_str(&imp_folder.content).unwrap();
    assert_eq!(imp_folder_val["imported_count"], 1);
    let folder_source_ref = imp_folder_val["files"][0]["source_ref"]
        .as_str()
        .unwrap()
        .to_string();

    // Reload PluginRegistry & SourceRoot -> both file & folder sources PASS verify_quote!
    let reloaded_plugins = PluginRegistry::load(Some(&plugins_dir), true);
    let source_root = SourceRoot::from_mounts(None, reloaded_plugins.source_mounts().clone())
        .unwrap()
        .expect("plugin source mounted");

    let v1 = verify_quote(
        &source_root,
        &file_source_ref,
        "Exact Verifiable Quote: Delta-9000.",
        Some(&md_att.sha256),
    );
    assert_eq!(v1.status, CheckStatus::Pass, "{v1:?}");

    let v2 = verify_quote(
        &source_root,
        &folder_source_ref,
        "Exact Folder Quote: Omega-777.",
        Some(&compute_sha256_hex(folder_md)),
    );
    assert_eq!(v2.status, CheckStatus::Pass, "{v2:?}");
}
