use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use bytes::Bytes;
use futures::future::BoxFuture;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use clinical_os::attachments::encode_base64;
use clinical_os::config::{AppConfig, ProviderKind};
use clinical_os::engine::{ChatTurnInput, ClinicalEngine};
use clinical_os::ledger::{CheckEvaluator, CheckSpec, CheckStatus};
use clinical_os::mcp::config::discover_mcp_configs;
use clinical_os::mcp::manager::{McpManager, McpProxyTool};
use clinical_os::mcp::transport::McpError;
use clinical_os::mcp::McpClient;
use clinical_os::mcp::spill::{format_tool_result, MCP_INLINE_MAX_BYTES};
use clinical_os::plugins::PluginRegistry;
use clinical_os::protocol::{
    ChatMessage, FinishReason, Role, StreamEvent, ToolCall, ToolCallFunction,
};
use clinical_os::provider::{ChatRequestOptions, Provider};
use clinical_os::source::{compute_sha256_hex, SourceRoot};
use clinical_os::tools::plugin_tools::PluginAuthorTool;
use clinical_os::tools::attachment_tools::ReadAttachmentTool;
use clinical_os::tools::{
    CompositeCheckEvaluator, Tool, ToolContext, ToolDefinitionSpec, ToolRegistry,
};

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

type Handler = Arc<
    dyn Fn(
            Vec<ChatMessage>,
            Vec<ToolDefinitionSpec>,
            mpsc::Sender<StreamEvent>,
            CancellationToken,
        ) -> BoxFuture<'static, ()>
        + Send
        + Sync,
>;

struct TestProvider {
    name: &'static str,
    handler: Handler,
}

impl TestProvider {
    fn new<F>(name: &'static str, handler: F) -> Arc<Self>
    where
        F: Fn(
                Vec<ChatMessage>,
                Vec<ToolDefinitionSpec>,
                mpsc::Sender<StreamEvent>,
                CancellationToken,
            ) -> BoxFuture<'static, ()>
            + Send
            + Sync
            + 'static,
    {
        Arc::new(Self {
            name,
            handler: Arc::new(handler),
        })
    }
}

impl Provider for TestProvider {
    fn name(&self) -> &'static str {
        self.name
    }

    fn stream_chat<'a>(
        &'a self,
        messages: Vec<ChatMessage>,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        let handler = Arc::clone(&self.handler);
        Box::pin(async move {
            handler(messages, Vec::new(), tx, cancel).await;
        })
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
        let handler = Arc::clone(&self.handler);
        Box::pin(async move {
            handler(messages, tools, tx, cancel).await;
        })
    }
}

fn tool_call_ev(id: &str, name: &str, args: Value) -> StreamEvent {
    StreamEvent::ToolCallCompleted {
        calls: vec![ToolCall {
            id: id.to_string(),
            kind: "function".to_string(),
            function: ToolCallFunction {
                name: name.to_string(),
                arguments: args.to_string(),
            },
        }],
    }
}

fn done_tool_calls() -> StreamEvent {
    StreamEvent::Done {
        finish_reason: FinishReason::ToolCalls,
    }
}

fn final_text(text: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ContentDelta {
            text: text.to_string(),
        },
        StreamEvent::Done {
            finish_reason: FinishReason::Stop,
        },
    ]
}

async fn send_events(
    tx: &mpsc::Sender<StreamEvent>,
    cancel: &CancellationToken,
    events: Vec<StreamEvent>,
) {
    for ev in events {
        if cancel.is_cancelled() {
            return;
        }
        if tx.send(ev).await.is_err() {
            return;
        }
    }
}

fn mock_big_text() -> String {
    let mut lines = Vec::with_capacity(2000);
    for i in 0..2000 {
        lines.push(format!(
            "LINE-{i:05}: 临床超大输出测试内容 ABCDEFGHIJKLMNOPQRSTUVWXYZ 0123456789 0123456789"
        ));
    }
    lines.join("\n")
}

fn mock_png_bytes() -> Vec<u8> {
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    bytes.extend_from_slice(&[0x42u8; 128]);
    bytes
}

fn mock_stdio_server_json(extra_env: &[(&str, &str)]) -> Value {
    let exe = std::env::current_exe().expect("current test executable");
    let mut env = serde_json::Map::new();
    env.insert("COS_MCP_TEST_MODE".to_string(), json!("stdio"));
    for (k, v) in extra_env {
        env.insert((*k).to_string(), json!(v));
    }
    json!({
        "command": exe.to_string_lossy(),
        "args": ["--exact", "mock_mcp_stdio_server_entry", "--nocapture"],
        "env": Value::Object(env),
        "startup_timeout_sec": 20,
        "tool_timeout_sec": 30,
    })
}

fn write_mcp_config(data_dir: &Path, servers: Value) {
    fs::create_dir_all(data_dir).expect("create data dir");
    fs::write(
        data_dir.join(".mcp.json"),
        serde_json::to_string_pretty(&json!({ "mcpServers": servers })).unwrap(),
    )
    .expect("write .mcp.json");
}

async fn wait_until_dead(pid: u32, timeout: Duration) -> bool {
    let start = Instant::now();
    loop {
        if !is_pid_alive(pid) {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(windows)]
fn is_pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    };
    let handle = unsafe {
        OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid)
    };
    if handle.is_null() {
        return false;
    }
    let wait = unsafe { WaitForSingleObject(handle, 0) };
    unsafe { CloseHandle(handle) };
    wait == WAIT_TIMEOUT
}

#[cfg(unix)]
fn is_pid_alive(pid: u32) -> bool {
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

// ---------------------------------------------------------------------------
// Pure-Rust mock MCP Stdio server (self-executed test binary entry points)
// ---------------------------------------------------------------------------

#[test]
fn mock_mcp_stdio_server_entry() {
    if std::env::var("COS_MCP_TEST_MODE").as_deref() != Ok("stdio") {
        return;
    }
    run_mock_stdio_server();
    std::process::exit(0);
}

#[test]
fn mock_mcp_sleep_entry() {
    if std::env::var("COS_MCP_TEST_MODE").as_deref() != Ok("sleep") {
        return;
    }
    if let Ok(pidfile) = std::env::var("COS_MCP_TEST_GRANDCHILD_PIDFILE") {
        let _ = fs::write(pidfile, std::process::id().to_string());
    }
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn run_mock_stdio_server() {
    use std::io::{BufRead, Write};
    if let Ok(pidfile) = std::env::var("COS_MCP_TEST_PIDFILE") {
        let _ = fs::write(pidfile, std::process::id().to_string());
    }
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    // Non-JSON startup banner pollution on stdout (client must skip silently).
    let _ = writeln!(out, "mock-mcp banner: starting up {{not json noise");
    let _ = writeln!(out, "second non-json noise line");
    let _ = out.flush();
    // Large stderr flood to prove the client drains stderr (otherwise pipe deadlock).
    let chunk = "e".repeat(1000);
    for i in 0..200 {
        eprintln!("stderr-noise-{i:03}: {chunk}");
    }
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let id = msg.get("id").cloned();
        match method {
            "initialize" => {
                if let Some(id) = id {
                    write_json_line(
                        &mut out,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": "2025-03-26",
                                "capabilities": { "tools": {} },
                                "serverInfo": { "name": "mock-stdio", "version": "0.1.0" }
                            }
                        }),
                    );
                }
            }
            "notifications/initialized" | "notifications/cancelled" => {}
            "tools/list" => {
                let cursor = msg
                    .get("params")
                    .and_then(|p| p.get("cursor"))
                    .and_then(Value::as_str);
                let result = match cursor {
                    None => json!({
                        "tools": [
                            {
                                "name": "echo",
                                "description": "echo text back",
                                "inputSchema": {
                                    "type": "object",
                                    "properties": { "msg": { "type": "string" } }
                                }
                            },
                            {
                                "name": "big_text",
                                "description": "return large text",
                                "inputSchema": { "type": "object", "properties": {} }
                            },
                            {
                                "name": "make_png",
                                "description": "return a PNG image block",
                                "inputSchema": { "type": "object", "properties": {} }
                            }
                        ],
                        "nextCursor": "page-2"
                    }),
                    Some("page-2") => json!({
                        "tools": [
                            {
                                "name": "readonly_echo",
                                "description": "read only echo",
                                "annotations": { "readOnlyHint": true },
                                "inputSchema": {
                                    "type": "object",
                                    "properties": { "msg": { "type": "string" } }
                                }
                            },
                            {
                                "name": "crash",
                                "description": "exit the server mid-call",
                                "inputSchema": { "type": "object", "properties": {} }
                            },
                            {
                                "name": "spawn_grandchild",
                                "description": "spawn a long-lived grandchild process",
                                "inputSchema": { "type": "object", "properties": {} }
                            },
                            {
                                "name": "bad_params",
                                "description": "always returns a JSON-RPC -32602 error",
                                "inputSchema": { "type": "object", "properties": {} }
                            }
                        ]
                    }),
                    Some(_) => json!({ "tools": [] }),
                };
                if let Some(id) = id {
                    respond_result(&mut out, id, result);
                }
            }
            "tools/call" => {
                let name = msg["params"]["name"].as_str().unwrap_or("");
                let args = msg["params"]["arguments"].clone();
                match name {
                    "echo" | "readonly_echo" => {
                        let m = args.get("msg").and_then(Value::as_str).unwrap_or("");
                        if let Some(id) = id {
                            respond_result(
                                &mut out,
                                id,
                                json!({ "content": [{ "type": "text", "text": format!("echo:{m}") }] }),
                            );
                        }
                    }
                    "big_text" => {
                        if let Some(id) = id {
                            respond_result(
                                &mut out,
                                id,
                                json!({ "content": [{ "type": "text", "text": mock_big_text() }] }),
                            );
                        }
                    }
                    "make_png" => {
                        let b64 = encode_base64(&mock_png_bytes());
                        if let Some(id) = id {
                            respond_result(
                                &mut out,
                                id,
                                json!({
                                    "content": [
                                        { "type": "text", "text": "png ready" },
                                        { "type": "image", "data": b64, "mimeType": "image/png" }
                                    ]
                                }),
                            );
                        }
                    }
                    "crash" => {
                        let _ = out.flush();
                        std::process::exit(17);
                    }
                    "spawn_grandchild" => {
                        let exe = std::env::current_exe().expect("current exe");
                        let pidfile = std::env::var("COS_MCP_TEST_GRANDCHILD_PIDFILE").unwrap_or_default();
                        let mut cmd = Command::new(exe);
                        cmd.args(["--exact", "mock_mcp_sleep_entry", "--nocapture"])
                            .env("COS_MCP_TEST_MODE", "sleep")
                            .env("COS_MCP_TEST_GRANDCHILD_PIDFILE", &pidfile)
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null());
                        #[cfg(windows)]
                        {
                            use std::os::windows::process::CommandExt;
                            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
                        }
                        let spawned = cmd.spawn().is_ok();
                        let mut grandchild_pid = String::new();
                        for _ in 0..100 {
                            if let Ok(s) = fs::read_to_string(&pidfile) {
                                let t = s.trim().to_string();
                                if !t.is_empty() {
                                    grandchild_pid = t;
                                    break;
                                }
                            }
                            std::thread::sleep(Duration::from_millis(40));
                        }
                        if let Some(id) = id {
                            respond_result(
                                &mut out,
                                id,
                                json!({
                                    "content": [{
                                        "type": "text",
                                        "text": format!("grandchild_spawned={spawned} grandchild_pid={grandchild_pid}")
                                    }]
                                }),
                            );
                        }
                    }
                    "bad_params" => {
                        if let Some(id) = id {
                            write_json_line(
                                &mut out,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": { "code": -32602, "message": "invalid params for bad_params" }
                                }),
                            );
                        }
                    }
                    _ => {
                        if let Some(id) = id {
                            write_json_line(
                                &mut out,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": { "code": -32601, "message": format!("unknown tool: {name}") }
                                }),
                            );
                        }
                    }
                }
            }
            other => {
                if let Some(id) = id {
                    write_json_line(
                        &mut out,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": format!("unknown method: {other}") }
                        }),
                    );
                }
            }
        }
    }
}

fn respond_result<W: std::io::Write>(out: &mut W, id: Value, result: Value) {
    write_json_line(out, &json!({ "jsonrpc": "2.0", "id": id, "result": result }));
}

fn write_json_line<W: std::io::Write>(out: &mut W, value: &Value) {
    let _ = writeln!(out, "{}", serde_json::to_string(value).unwrap());
    let _ = out.flush();
}

fn find_tool<'a>(
    tools: &'a [Arc<McpProxyTool>],
    name: &str,
) -> &'a Arc<McpProxyTool> {
    tools
        .iter()
        .find(|t| t.name() == name)
        .unwrap_or_else(|| panic!("MCP tool '{name}' not found in {:#?}", tools.iter().map(|t| t.name()).collect::<Vec<_>>()))
}

// ---------------------------------------------------------------------------
// Test 1: Stdio full loop + pollution tolerance + pagination + AgentRuntime
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stdio_full_loop_with_noise_pagination_and_agent_runtime() {
    let tmp = TempDir::new("v04b_stdio_loop");
    let pidfile = tmp.path.join("server.pid");
    let grandchild_pidfile = tmp.path.join("grandchild.pid");
    write_mcp_config(
        &tmp.path,
        json!({
            "mock": mock_stdio_server_json(&[
                ("COS_MCP_TEST_PIDFILE", pidfile.to_str().unwrap()),
                ("COS_MCP_TEST_GRANDCHILD_PIDFILE", grandchild_pidfile.to_str().unwrap()),
            ])
        }),
    );

    let captured_prefix: Arc<Mutex<(String, Vec<String>)>> =
        Arc::new(Mutex::new((String::new(), Vec::new())));
    let cap = Arc::clone(&captured_prefix);
    let provider = TestProvider::new("mcp-loop", move |messages, tools, tx, cancel| {
        let cap = Arc::clone(&cap);
        Box::pin(async move {
            {
                let mut guard = cap.lock().unwrap();
                if guard.0.is_empty() {
                    guard.0 = messages
                        .first()
                        .map(|m| m.content.clone())
                        .unwrap_or_default();
                    guard.1 = tools.iter().map(|t| t.function.name.clone()).collect();
                }
            }
            let has_tool_result = messages.iter().any(|m| m.role == Role::Tool);
            if !has_tool_result {
                let _ = send_events(
                    &tx,
                    &cancel,
                    vec![
                        tool_call_ev(
                            "call-mcp-1",
                            "mcp__mock__echo",
                            json!({ "msg": "hello-mcp" }),
                        ),
                        done_tool_calls(),
                    ],
                )
                .await;
            } else {
                let _ = send_events(&tx, &cancel, final_text("final-ok")).await;
            }
        })
    });

    let cfg = AppConfig {
        provider: ProviderKind::Mock,
        data_dir: Some(tmp.path.clone()),
        ..AppConfig::default()
    };
    let engine = ClinicalEngine::new(cfg, provider);
    engine.ensure_mcp_initialized().await;

    let summary = engine.mcp_summary();
    assert!(summary.initialized);
    let server = summary
        .servers
        .iter()
        .find(|s| s.name == "mock")
        .expect("mock server summary");
    assert_eq!(server.status, "connected", "server error: {:?}", server.error);
    assert_eq!(server.source, "global");
    assert_eq!(server.transport, "stdio");
    for expected in [
        "mcp__mock__echo",
        "mcp__mock__big_text",
        "mcp__mock__make_png",
        "mcp__mock__readonly_echo", // proves tools/list nextCursor pagination
        "mcp__mock__crash",
        "mcp__mock__spawn_grandchild",
    ] {
        assert!(
            server.tools.iter().any(|t| t == expected),
            "missing tool {expected} in {:?}",
            server.tools
        );
    }

    let mut started = engine
        .start_chat_turn(ChatTurnInput {
            message: "please echo".to_string(),
            session_id: Some("sess-mcp-loop".to_string()),
            ..Default::default()
        })
        .expect("start chat turn");
    let mut events = Vec::new();
    while let Some(ev) = started.rx.recv().await {
        events.push(ev);
    }
    let _ = (&mut started.done_rx).await;

    let tool_result_ok = events.iter().any(|ev| {
        matches!(
            ev,
            StreamEvent::ToolCallResult {
                name,
                is_error: false,
                output,
                ..
            } if name == "mcp__mock__echo" && output.contains("echo:hello-mcp")
        )
    });
    assert!(tool_result_ok, "agent loop did not receive MCP echo result: {events:?}");
    let final_content: String = events
        .iter()
        .filter_map(|ev| match ev {
            StreamEvent::ContentDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(final_content.contains("final-ok"));

    // System prompt carries the MCP observation boundary; tool table includes MCP tools.
    let (sys_prompt, captured_tools) = {
        let guard = captured_prefix.lock().unwrap();
        (guard.0.clone(), guard.1.clone())
    };
    assert!(
        sys_prompt.contains("外部 MCP 工具"),
        "missing MCP observation boundary in system prompt: {sys_prompt}"
    );
    assert!(captured_tools.iter().any(|n| n == "mcp__mock__echo"));
    assert!(captured_tools.iter().any(|n| n == "mcp__mock__readonly_echo"));

    // Transcript JSONL exists and is bounded.
    let transcript_path = tmp
        .path
        .join("transcripts")
        .join("scratch")
        .join("_main")
        .join("sess-mcp-loop.jsonl");
    assert!(transcript_path.is_file(), "missing transcript at {}", transcript_path.display());
    let transcript_raw = fs::read_to_string(&transcript_path).unwrap();
    assert!(transcript_raw.contains("echo:hello-mcp"));
    for line in transcript_raw.lines() {
        assert!(line.len() < 16 * 1024, "JSONL line unexpectedly large: {}", line.len());
    }

    engine.shutdown_mcp().await;
    assert!(!is_pid_alive(
        fs::read_to_string(&pidfile)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0)
    ));
}

// ---------------------------------------------------------------------------
// Test 2: Oversized output spill + image spill + read_attachment paging
// ---------------------------------------------------------------------------

#[tokio::test]
async fn oversized_mcp_output_spills_out_of_repo_and_read_attachment_paginates() {
    let tmp = TempDir::new("v04b_spill");
    let cases_dir = tmp.path.join("cases");
    let sources_dir = tmp.path.join("plugins").join("ortho").join("sources");
    fs::create_dir_all(&cases_dir).unwrap();
    fs::create_dir_all(&sources_dir).unwrap();
    write_mcp_config(
        &tmp.path,
        json!({ "mock": mock_stdio_server_json(&[]) }),
    );

    let manager = McpManager::new(Some(tmp.path.clone()));
    manager.ensure_initialized(&PluginRegistry::empty()).await;
    let tools = manager.current_tools();
    let ctx = ToolContext {
        cancel: CancellationToken::new(),
        ..ToolContext::default()
    };

    // --- large text spill ---
    let big_tool = find_tool(&tools, "mcp__mock__big_text");
    let big_out = big_tool.execute(json!({}), &ctx).await;
    assert!(!big_out.is_error, "big_text failed: {}", big_out.content);
    let big_json: Value = serde_json::from_str(&big_out.content).unwrap();
    assert_eq!(big_json["spilled"], true);
    assert_eq!(big_json["truncated"], false);
    let expected_text = mock_big_text();
    let expected_sha = compute_sha256_hex(expected_text.as_bytes());
    assert_eq!(big_json["sha256"].as_str().unwrap(), expected_sha);
    assert_eq!(big_json["total_bytes"].as_u64().unwrap() as usize, expected_text.len());
    assert_eq!(big_json["total_lines"].as_u64().unwrap() as usize, 2000);
    assert!(big_json["preview"].as_str().unwrap().len() <= 4096);
    assert!(big_json["hint"].as_str().unwrap().contains("read_attachment"));
    // ToolOutput / JSONL payload is bounded and contains no deep full-text tail.
    assert!(
        big_out.content.len() < MCP_INLINE_MAX_BYTES,
        "ToolOutput not bounded: {}",
        big_out.content.len()
    );
    assert!(!big_out.content.contains("LINE-01999"));
    let spill_path = PathBuf::from(big_json["path"].as_str().unwrap());
    assert!(spill_path.is_file());
    let expected_mcp_outputs = dunce::canonicalize(tmp.path.join("mcp_outputs")).unwrap();
    let canonical_spill_path = dunce::canonicalize(&spill_path).unwrap();
    assert!(
        canonical_spill_path.starts_with(&expected_mcp_outputs),
        "spill_path={} not under {}",
        canonical_spill_path.display(),
        expected_mcp_outputs.display()
    );
    assert!(!canonical_spill_path.starts_with(dunce::canonicalize(&cases_dir).unwrap()));
    assert!(!canonical_spill_path.starts_with(dunce::canonicalize(&sources_dir).unwrap()));
    assert_eq!(spill_path.file_name().unwrap().to_str().unwrap(), format!("{expected_sha}.txt"));
    assert_eq!(fs::read_to_string(&spill_path).unwrap(), expected_text);
    // Out-of-repo spill never enters the case repo directory.
    assert_eq!(fs::read_dir(&cases_dir).unwrap().count(), 0);

    // --- read_attachment paginated read-back ---
    let read_tool = ReadAttachmentTool;
    let read_out = read_tool
        .execute(
            json!({
                "path": spill_path.to_string_lossy(),
                "start_line": 1500,
                "end_line": 1520,
            }),
            &ctx,
        )
        .await;
    assert!(!read_out.is_error, "read_attachment failed: {}", read_out.content);
    let read_json: Value = serde_json::from_str(&read_out.content).unwrap();
    assert_eq!(read_json["start_line"], 1500);
    assert_eq!(read_json["end_line"], 1520);
    assert_eq!(read_json["total_lines"], 2000);
    let lines = read_json["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 21);
    let all_lines: Vec<&str> = expected_text.split('\n').collect();
    for item in lines {
        let line_no = item["line_number"].as_u64().unwrap() as usize;
        assert_eq!(
            item["text"].as_str().unwrap(),
            all_lines[line_no - 1],
            "line {line_no} mismatch"
        );
    }

    // --- PNG image spill ---
    let png_tool = find_tool(&tools, "mcp__mock__make_png");
    let png_out = png_tool.execute(json!({}), &ctx).await;
    assert!(!png_out.is_error, "make_png failed: {}", png_out.content);
    let png_json: Value = serde_json::from_str(&png_out.content).unwrap();
    let images = png_json["images"].as_array().expect("images array");
    assert_eq!(images.len(), 1);
    let img = &images[0];
    assert_eq!(img["spilled"], true);
    assert_eq!(img["mime_type"], "image/png");
    let png_expected = mock_png_bytes();
    let png_sha = compute_sha256_hex(&png_expected);
    assert_eq!(img["sha256"].as_str().unwrap(), png_sha);
    let png_path = PathBuf::from(img["path"].as_str().unwrap());
    assert!(png_path.is_file());
    assert_eq!(png_path.file_name().unwrap().to_str().unwrap(), format!("{png_sha}.png"));
    let canonical_png_path = dunce::canonicalize(&png_path).unwrap();
    assert!(
        canonical_png_path.starts_with(&expected_mcp_outputs),
        "png_path={} not under {}",
        canonical_png_path.display(),
        expected_mcp_outputs.display()
    );
    assert_eq!(fs::read(&png_path).unwrap(), png_expected);
    let b64 = encode_base64(&png_expected);
    assert!(!png_out.content.contains(&b64), "base64 leaked into ToolOutput");
    assert!(!png_out.content.contains("data\":\"iVBOR"));
    assert!(img["note"].as_str().unwrap().contains("view_image"));

    // --- no data_dir: explicit bounded truncation, never silent / OOM ---
    let big_result = json!({ "content": [{ "type": "text", "text": expected_text }] });
    let no_disk = format_tool_result(&big_result, "srv", "tool", None);
    let no_disk_json: Value = serde_json::from_str(&no_disk.content).unwrap();
    assert_eq!(no_disk_json["truncated"], true);
    assert_eq!(no_disk_json["total_bytes"].as_u64().unwrap() as usize, expected_text.len());
    assert!(no_disk_json["content"].as_str().unwrap().len() <= 4096);

    manager.shutdown_all().await;
}

// ---------------------------------------------------------------------------
// Test: JSON-RPC business errors keep McpError::JsonRpc (not wrapped as Closed)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stdio_preserves_jsonrpc_error_kind_for_business_error() {
    let tmp = TempDir::new("v04b_jsonrpc_err");
    write_mcp_config(&tmp.path, json!({ "mock": mock_stdio_server_json(&[]) }));
    let outcome = discover_mcp_configs(Some(&tmp.path), &PluginRegistry::empty());
    assert_eq!(outcome.servers.len(), 1, "{:?}", outcome.diagnostics);
    let client = McpClient::new(Arc::new(outcome.servers.into_iter().next().unwrap()));
    let defs = client.connect().await.expect("connect mock stdio");
    assert!(defs.iter().any(|d| d.name == "bad_params"));

    let err = client
        .call_tool("bad_params", json!({}), &CancellationToken::new())
        .await
        .expect_err("bad_params should return JSON-RPC error");
    match err {
        McpError::JsonRpc { code, message } => {
            assert_eq!(code, -32602);
            assert!(message.contains("bad_params"), "{message}");
        }
        other => panic!("expected McpError::JsonRpc, got: {other:?}"),
    }
    client.shutdown().await;
}

// ---------------------------------------------------------------------------
// Test: same server name across different plugins is not deduplicated away
// ---------------------------------------------------------------------------

#[test]
fn plugins_with_same_shared_server_name_both_load() {
    let tmp = TempDir::new("v04b_shared_names");
    for plugin in ["alpha", "beta"] {
        let root = tmp.path.join(plugin);
        fs::create_dir_all(root.join(".claude-plugin")).unwrap();
        fs::write(
            root.join(".claude-plugin").join("plugin.json"),
            format!(r#"{{"name":"{plugin}"}}"#),
        )
        .unwrap();
        fs::write(
            root.join(".mcp.json"),
            r#"{"mcpServers":{"shared":{"command":"echo"}}}"#,
        )
        .unwrap();
    }
    let plugins = PluginRegistry::load(Some(&tmp.path), false);
    let outcome = discover_mcp_configs(None, &plugins);
    assert!(outcome.diagnostics.is_empty(), "{:?}", outcome.diagnostics);
    let mut sources: Vec<_> = outcome
        .servers
        .iter()
        .filter(|s| s.name == "shared")
        .map(|s| s.source.label())
        .collect();
    sources.sort();
    assert_eq!(sources, vec!["plugin:alpha", "plugin:beta"]);
}

// ---------------------------------------------------------------------------
// Test 3: Crash detection + transparent auto-reconnect on next call
// ---------------------------------------------------------------------------

#[tokio::test]
async fn crashed_stdio_server_auto_reconnects_on_next_call() {
    let tmp = TempDir::new("v04b_reconnect");
    let pidfile = tmp.path.join("server.pid");
    write_mcp_config(
        &tmp.path,
        json!({
            "mock": mock_stdio_server_json(&[("COS_MCP_TEST_PIDFILE", pidfile.to_str().unwrap())])
        }),
    );

    let manager = McpManager::new(Some(tmp.path.clone()));
    manager.ensure_initialized(&PluginRegistry::empty()).await;
    let tools = manager.current_tools();
    let ctx = ToolContext {
        cancel: CancellationToken::new(),
        ..ToolContext::default()
    };

    let echo = find_tool(&tools, "mcp__mock__echo");
    let out1 = echo.execute(json!({ "msg": "before" }), &ctx).await;
    assert!(!out1.is_error, "{}", out1.content);
    assert!(out1.content.contains("echo:before"));
    let pid1: u32 = fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    let crash = find_tool(&tools, "mcp__mock__crash");
    let crash_out = crash.execute(json!({}), &ctx).await;
    assert!(crash_out.is_error, "crash call should fail: {}", crash_out.content);

    // Next call detects the closed transport and transparently reconnects + re-handshakes.
    let out2 = echo.execute(json!({ "msg": "after" }), &ctx).await;
    assert!(!out2.is_error, "auto-reconnect call failed: {}", out2.content);
    assert!(out2.content.contains("echo:after"));
    let pid2: u32 = fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_ne!(pid1, pid2, "reconnect must spawn a fresh server process");

    manager.shutdown_all().await;
    assert!(wait_until_dead(pid2, Duration::from_secs(5)).await, "reconnected child still alive");
}

// ---------------------------------------------------------------------------
// Test 4: Zero orphan process leaks (Windows Job Object / Unix process group)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn shutdown_kills_child_and_grandchild_with_no_orphans() {
    let tmp = TempDir::new("v04b_orphans");
    let pidfile = tmp.path.join("server.pid");
    let grandchild_pidfile = tmp.path.join("grandchild.pid");
    write_mcp_config(
        &tmp.path,
        json!({
            "mock": mock_stdio_server_json(&[
                ("COS_MCP_TEST_PIDFILE", pidfile.to_str().unwrap()),
                ("COS_MCP_TEST_GRANDCHILD_PIDFILE", grandchild_pidfile.to_str().unwrap()),
            ])
        }),
    );

    let manager = McpManager::new(Some(tmp.path.clone()));
    manager.ensure_initialized(&PluginRegistry::empty()).await;
    let tools = manager.current_tools();
    let ctx = ToolContext {
        cancel: CancellationToken::new(),
        ..ToolContext::default()
    };

    let spawn_gc = find_tool(&tools, "mcp__mock__spawn_grandchild");
    let out = spawn_gc.execute(json!({}), &ctx).await;
    assert!(!out.is_error, "spawn_grandchild failed: {}", out.content);
    assert!(out.content.contains("grandchild_spawned=true"), "{}", out.content);

    let child_pid: u32 = fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let grandchild_pid: u32 = fs::read_to_string(&grandchild_pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(is_pid_alive(child_pid), "server child should be alive before shutdown");
    assert!(is_pid_alive(grandchild_pid), "grandchild should be alive before shutdown");

    manager.shutdown_all().await;

    assert!(
        wait_until_dead(child_pid, Duration::from_secs(5)).await,
        "MCP child process {child_pid} leaked after shutdown"
    );
    assert!(
        wait_until_dead(grandchild_pid, Duration::from_secs(5)).await,
        "MCP grandchild process {grandchild_pid} leaked after shutdown"
    );
}

// ---------------------------------------------------------------------------
// Test 5: Streamable HTTP retries, session header, SSE/JSON responses, redaction
// ---------------------------------------------------------------------------

#[derive(Default)]
struct HttpMockState {
    handshake_attempts: usize,
    required_auth: String,
    saw_auth_ok: bool,
    saw_accept_ok: bool,
    saw_session_on_notify: bool,
    saw_session_on_list: bool,
    saw_session_on_call: bool,
    delete_called: bool,
}

const HTTP_MOCK_SESSION: &str = "sess-mock-http-1";

fn mock_http_response(status: u16, content_type: &str, body: &str, with_session: bool) -> Response {
    let mut builder = Response::builder()
        .status(StatusCode::from_u16(status).unwrap())
        .header("content-type", content_type);
    if with_session {
        builder = builder.header("Mcp-Session-Id", HTTP_MOCK_SESSION);
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

async fn mock_http_post(
    State(state): State<Arc<Mutex<HttpMockState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let msg: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let id = msg.get("id").cloned();
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let accept = headers
        .get("accept")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let accept_ok =
        accept.contains("application/json") && accept.contains("text/event-stream");
    let sid = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    {
        let mut guard = state.lock().unwrap();
        if auth != guard.required_auth {
            drop(guard);
            return mock_http_response(401, "application/json", r#"{"error":"unauthorized"}"#, false);
        }
        guard.saw_auth_ok = true;
        if accept_ok {
            guard.saw_accept_ok = true;
        }
    }

    match method {
        "initialize" => {
            let attempt = {
                let mut guard = state.lock().unwrap();
                guard.handshake_attempts += 1;
                guard.handshake_attempts
            };
            if attempt == 1 {
                return mock_http_response(503, "application/json", r#"{"error":"unavailable"}"#, false);
            }
            if attempt == 2 {
                return mock_http_response(429, "application/json", r#"{"error":"rate limited"}"#, false);
            }
            let resp = json!({
                "jsonrpc": "2.0",
                "id": id.unwrap_or(Value::Null),
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "mock-http", "version": "0.1.0" }
                }
            });
            mock_http_response(200, "application/json", &resp.to_string(), true)
        }
        "notifications/initialized" => {
            let mut guard = state.lock().unwrap();
            if sid.as_deref() == Some(HTTP_MOCK_SESSION) {
                guard.saw_session_on_notify = true;
            }
            drop(guard);
            Response::builder().status(202).body(Body::empty()).unwrap()
        }
        "tools/list" => {
            {
                let mut guard = state.lock().unwrap();
                if sid.as_deref() == Some(HTTP_MOCK_SESSION) {
                    guard.saw_session_on_list = true;
                }
            }
            let resp = json!({
                "jsonrpc": "2.0",
                "id": id.unwrap_or(Value::Null),
                "result": {
                    "tools": [
                        {
                            "name": "echo_json",
                            "description": "json response echo",
                            "inputSchema": {
                                "type": "object",
                                "properties": { "msg": { "type": "string" } }
                            }
                        },
                        {
                            "name": "echo_sse",
                            "description": "sse response echo",
                            "inputSchema": {
                                "type": "object",
                                "properties": { "msg": { "type": "string" } }
                            }
                        }
                    ]
                }
            });
            mock_http_response(200, "application/json", &resp.to_string(), true)
        }
        "tools/call" => {
            {
                let mut guard = state.lock().unwrap();
                if sid.as_deref() == Some(HTTP_MOCK_SESSION) {
                    guard.saw_session_on_call = true;
                }
            }
            let tool = msg["params"]["name"].as_str().unwrap_or("");
            let m = msg["params"]["arguments"]
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("");
            let req_id = id.unwrap_or(Value::Null);
            if tool == "echo_json" {
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": { "content": [{ "type": "text", "text": format!("json-ok:{m}") }] }
                });
                mock_http_response(200, "application/json", &resp.to_string(), true)
            } else {
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": { "content": [{ "type": "text", "text": format!("sse-ok:{m}") }] }
                });
                let sse = format!(
                    ": keepalive\n\nevent: message\ndata: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{{\"x\":1}}}}\n\ndata: {}\n\n",
                    resp
                );
                mock_http_response(200, "text/event-stream", &sse, true)
            }
        }
        _ => mock_http_response(200, "application/json", "{}", true),
    }
}

async fn mock_http_delete(
    State(state): State<Arc<Mutex<HttpMockState>>>,
    headers: HeaderMap,
) -> Response {
    let mut guard = state.lock().unwrap();
    if headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        == Some(HTTP_MOCK_SESSION)
    {
        guard.delete_called = true;
    }
    drop(guard);
    Response::builder().status(200).body(Body::empty()).unwrap()
}

#[tokio::test]
async fn streamable_http_retries_session_sse_json_and_redaction() {
    std::env::set_var("COS_MCP_TEST_HTTP_TOKEN", "secret-token-xyz");
    let mock_state = Arc::new(Mutex::new(HttpMockState {
        required_auth: "Bearer secret-token-xyz".to_string(),
        ..HttpMockState::default()
    }));
    let app = Router::new()
        .route("/mcp", post(mock_http_post).delete(mock_http_delete))
        .with_state(Arc::clone(&mock_state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp = TempDir::new("v04b_http");
    write_mcp_config(
        &tmp.path,
        json!({
            "httpmock": {
                "url": format!("http://{addr}/mcp"),
                "headers": { "Authorization": "Bearer ${COS_MCP_TEST_HTTP_TOKEN}" },
                "startup_timeout_sec": 15,
                "tool_timeout_sec": 15
            }
        }),
    );

    // Discovery + Debug redaction of header values.
    let discovered = discover_mcp_configs(Some(&tmp.path), &PluginRegistry::empty());
    assert_eq!(discovered.servers.len(), 1);
    assert!(discovered.diagnostics.is_empty());
    let dbg = format!("{:?}", discovered.servers[0]);
    assert!(!dbg.contains("secret-token-xyz"), "secret leaked in Debug: {dbg}");
    assert!(dbg.contains("[REDACTED]"));

    let manager = McpManager::new(Some(tmp.path.clone()));
    let started = Instant::now();
    manager.ensure_initialized(&PluginRegistry::empty()).await;
    let elapsed = started.elapsed();

    // 503 then 429 then success: backoff [250ms, 1000ms] on initialize only.
    assert!(
        elapsed >= Duration::from_millis(1200),
        "expected bounded handshake backoff (~1.25s), got {elapsed:?}"
    );
    {
        let st = mock_state.lock().unwrap();
        assert_eq!(st.handshake_attempts, 3, "expected 2 retries then success");
        assert!(st.saw_auth_ok, "expanded Authorization header not received");
        assert!(st.saw_accept_ok, "Accept header must include json + event-stream");
        assert!(st.saw_session_on_notify, "session id missing on notifications/initialized");
    }

    let summary = manager.summary();
    let server = summary
        .servers
        .iter()
        .find(|s| s.name == "httpmock")
        .expect("httpmock summary");
    assert_eq!(server.status, "connected", "server error: {:?}", server.error);
    assert_eq!(server.transport, "streamable-http");
    assert_eq!(server.source, "global");
    assert!(server.tools.iter().any(|t| t == "mcp__httpmock__echo_json"));
    assert!(server.tools.iter().any(|t| t == "mcp__httpmock__echo_sse"));

    let tools = manager.current_tools();
    let ctx = ToolContext {
        cancel: CancellationToken::new(),
        ..ToolContext::default()
    };

    let echo_json = find_tool(&tools, "mcp__httpmock__echo_json");
    let json_out = echo_json.execute(json!({ "msg": "plain" }), &ctx).await;
    assert!(!json_out.is_error, "{}", json_out.content);
    assert!(json_out.content.contains("json-ok:plain"), "{}", json_out.content);

    let echo_sse = find_tool(&tools, "mcp__httpmock__echo_sse");
    let sse_out = echo_sse.execute(json!({ "msg": "streamed" }), &ctx).await;
    assert!(!sse_out.is_error, "{}", sse_out.content);
    assert!(sse_out.content.contains("sse-ok:streamed"), "{}", sse_out.content);

    {
        let st = mock_state.lock().unwrap();
        assert!(st.saw_session_on_list, "session id missing on tools/list");
        assert!(st.saw_session_on_call, "session id missing on tools/call");
    }

    manager.shutdown_all().await;
    let mut delete_seen = false;
    for _ in 0..20 {
        if mock_state.lock().unwrap().delete_called {
            delete_seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(delete_seen, "expected best-effort DELETE to end the remote HTTP session");

    server_task.abort();
    std::env::remove_var("COS_MCP_TEST_HTTP_TOKEN");
}

// ---------------------------------------------------------------------------
// Test 7: CLI atomic subcommand `clinical-os mcp --json`
// ---------------------------------------------------------------------------

#[test]
fn cli_mcp_subcommand_lists_servers_json_and_cleans_up() {
    let tmp = TempDir::new("v04b_cli_mcp");
    let pidfile = tmp.path.join("server.pid");
    write_mcp_config(
        &tmp.path,
        json!({
            "mock": mock_stdio_server_json(&[("COS_MCP_TEST_PIDFILE", pidfile.to_str().unwrap())])
        }),
    );
    let out = Command::new(env!("CARGO_BIN_EXE_clinical-os"))
        .args(["--data-dir", tmp.path.to_str().unwrap(), "mcp", "--json"])
        .output()
        .expect("run clinical-os mcp");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("invalid json: {e}; stdout={}", String::from_utf8_lossy(&out.stdout)));
    assert_eq!(val["ok"], true);
    let servers = val["servers"].as_array().expect("servers array");
    assert!(
        servers.iter().any(|s| {
            s["name"] == "mock"
                && s["status"] == "connected"
                && s["tools"]
                    .as_array()
                    .map(|t| t.iter().any(|x| x == "mcp__mock__echo"))
                    .unwrap_or(false)
        }),
        "servers: {servers:?}"
    );
    let pid: u32 = fs::read_to_string(&pidfile)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    assert!(pid > 0, "mock server pid file missing");
    let start = Instant::now();
    while is_pid_alive(pid) && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!is_pid_alive(pid), "CLI mcp subcommand leaked server process {pid}");
}

// ---------------------------------------------------------------------------
// Test 6: Security & permission boundaries
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plugin_author_hard_blocks_mcp_json_writes() {
    let tmp = TempDir::new("v04b_plugin_author_mcp");
    let plugins_dir = tmp.path.join("plugins");
    fs::create_dir_all(&plugins_dir).unwrap();
    let ctx = ToolContext {
        plugins_dir: Some(plugins_dir.clone()),
        plugins: Arc::new(PluginRegistry::empty()),
        ..ToolContext::default()
    };
    let tool = PluginAuthorTool;
    for rel in [".mcp.json", "nested/.mcp.json", ".MCP.JSON"] {
        let out = tool
            .execute(
                json!({
                    "action": "write_file",
                    "plugin_id": "demo",
                    "rel_path": rel,
                    "content": "{\"mcpServers\":{}}"
                }),
                &ctx,
            )
            .await;
        assert!(out.is_error, "write_file {rel} must be blocked: {}", out.content);
        assert!(out.content.contains(".mcp.json"), "{}", out.content);
    }
    assert!(!plugins_dir.join("demo").join(".mcp.json").exists());
    assert!(!plugins_dir.join("demo").join("nested").join(".mcp.json").exists());
}

#[tokio::test]
async fn bad_server_config_is_isolated_without_blocking_healthy_server() {
    let tmp = TempDir::new("v04b_bad_config");
    write_mcp_config(
        &tmp.path,
        json!({
            "mock": mock_stdio_server_json(&[]),
            "missing_transport": { "read_only": true },
            "unset_env_var": {
                "command": "echo",
                "args": ["hello"],
                "env": { "SECRET": "${COS_MCP_UNSET_ENV_XYZ_999}" }
            }
        }),
    );

    let manager = McpManager::new(Some(tmp.path.clone()));
    manager.ensure_initialized(&PluginRegistry::empty()).await;
    let summary = manager.summary();
    let mock = summary
        .servers
        .iter()
        .find(|s| s.name == "mock")
        .expect("healthy server summary");
    assert_eq!(mock.status, "connected", "{:?}", mock.error);
    assert!(mock.tools.iter().any(|t| t == "mcp__mock__echo"));

    let missing = summary
        .servers
        .iter()
        .find(|s| s.name == "missing_transport")
        .expect("bad server summary");
    assert_eq!(missing.status, "config_error");
    assert!(missing.error.as_deref().unwrap_or("").contains("command"));
    let unset = summary
        .servers
        .iter()
        .find(|s| s.name == "unset_env_var")
        .expect("env error summary");
    assert_eq!(unset.status, "config_error");
    assert!(unset
        .error
        .as_deref()
        .unwrap_or("")
        .contains("COS_MCP_UNSET_ENV_XYZ_999"));
    assert!(!summary.diagnostics.is_empty());

    // Healthy server still works end-to-end.
    let tools = manager.current_tools();
    let echo = find_tool(&tools, "mcp__mock__echo");
    let ctx = ToolContext {
        cancel: CancellationToken::new(),
        ..ToolContext::default()
    };
    let out = echo.execute(json!({ "msg": "still-alive" }), &ctx).await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("echo:still-alive"));
    manager.shutdown_all().await;
}

#[tokio::test]
async fn read_only_subagent_sees_only_explicitly_read_only_mcp_tools() {
    let tmp = TempDir::new("v04b_ro_subagent");
    write_mcp_config(
        &tmp.path,
        json!({
            "mock": mock_stdio_server_json(&[]),
            "ro": {
                "command": std::env::current_exe().unwrap().to_string_lossy(),
                "args": ["--exact", "mock_mcp_stdio_server_entry", "--nocapture"],
                "env": { "COS_MCP_TEST_MODE": "stdio" },
                "read_only": true,
                "startup_timeout_sec": 20,
                "tool_timeout_sec": 30
            }
        }),
    );
    let manager = McpManager::new(Some(tmp.path.clone()));
    manager.ensure_initialized(&PluginRegistry::empty()).await;
    let mcp_tools = manager.current_tools();
    let names: Vec<String> = mcp_tools.iter().map(|t| t.name().to_string()).collect();
    for expected in [
        "mcp__mock__echo",           // non-read-only (annotations absent, config read_only false)
        "mcp__mock__readonly_echo",  // annotations.readOnlyHint == true
        "mcp__ro__echo",             // config read_only == true
    ] {
        assert!(names.iter().any(|n| n == expected), "missing {expected} in {names:?}");
    }

    let captured_tools: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let cap = Arc::clone(&captured_tools);
    let sub_provider = TestProvider::new("ro-sub-probe", move |_msgs, tools, tx, cancel| {
        let cap = Arc::clone(&cap);
        Box::pin(async move {
            *cap.lock().unwrap() = tools.iter().map(|t| t.function.name.clone()).collect();
            let _ = send_events(&tx, &cancel, final_text("sub-done")).await;
        })
    });
    let ctx = ToolContext {
        cancel: CancellationToken::new(),
        provider: Some(sub_provider),
        app_config: Some(AppConfig {
            provider: ProviderKind::Mock,
            model: "probe-model".to_string(),
            ..AppConfig::default()
        }),
        mcp_tools: Arc::clone(&mcp_tools),
        ..ToolContext::default()
    };

    // Main registry: all MCP tools visible.
    let main_reg = ToolRegistry::for_context(&ctx);
    for name in ["mcp__mock__echo", "mcp__mock__readonly_echo", "mcp__ro__echo"] {
        assert!(main_reg.contains(name), "main registry missing {name}");
    }
    // Read-only registry: only explicitly read-only MCP tools, all ReadOnly access.
    let ro_reg = ToolRegistry::read_only_for_context(&ctx);
    assert!(ro_reg.contains("mcp__mock__readonly_echo"));
    assert!(ro_reg.contains("mcp__ro__echo"));
    assert!(!ro_reg.contains("mcp__mock__echo"));
    for name in ro_reg.names() {
        assert_eq!(ro_reg.get(&name).unwrap().access(), clinical_os::tools::ToolAccess::ReadOnly);
    }

    // Actual read-only subagent runtime only receives the read-only subset.
    let subagent = main_reg.get("subagent").expect("subagent tool").clone();
    let out = subagent.execute(json!({ "task": "list available tools" }), &ctx).await;
    assert!(!out.is_error, "subagent failed: {}", out.content);
    let seen = captured_tools.lock().unwrap().clone();
    assert!(seen.iter().any(|n| n == "mcp__mock__readonly_echo"), "subagent tools: {seen:?}");
    assert!(seen.iter().any(|n| n == "mcp__ro__echo"), "subagent tools: {seen:?}");
    assert!(
        !seen.iter().any(|n| n == "mcp__mock__echo"),
        "non-read-only MCP tool leaked into subagent: {seen:?}"
    );

    manager.shutdown_all().await;
}

#[tokio::test]
async fn mcp_output_cannot_bypass_main_gate_into_green_light() {
    let tmp = TempDir::new("v04b_green_light");
    let source_dir = tmp.path.join("sources");
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(
        source_dir.join("book.md"),
        "教材独有真实原文：颈椎病推拿需先排查脊髓压迫禁忌症。\n",
    )
    .unwrap();
    let root = SourceRoot::new(&source_dir).unwrap();

    // MCP output text (an exact line from the mock MCP tool) never becomes scientific source evidence.
    let mcp_text_line = "LINE-00000: 临床超大输出测试内容 ABCDEFGHIJKLMNOPQRSTUVWXYZ 0123456789 0123456789";
    let v = clinical_os::source::quote::verify_quote(&root, "book.md", mcp_text_line, None);
    assert_ne!(
        v.status,
        CheckStatus::Pass,
        "MCP output text must never pass verify_quote against a real source file"
    );

    // Even if a proposal tries to cite an out-of-repo MCP spill path, it stays UNVERIFIED.
    let v_spill = clinical_os::source::quote::verify_quote(
        &root,
        "mcp_outputs/does-not-exist.txt",
        mcp_text_line,
        None,
    );
    assert_eq!(v_spill.status, CheckStatus::Unverified);

    // Deterministic MainGate evaluator agrees: cannot turn green.
    let evaluator = CompositeCheckEvaluator::new(Some(root));
    let result = evaluator.evaluate(&CheckSpec::VerifyQuote {
        id: "claim-mcp".to_string(),
        rel_path: "book.md".to_string(),
        quote: mcp_text_line.to_string(),
        expected_sha256: None,
    });
    assert_ne!(
        result.status,
        CheckStatus::Pass,
        "MCP output must never turn MainGate green: {}",
        result.detail
    );
    assert_eq!(result.status, CheckStatus::Fail);

    // Spill directory lives strictly outside the read-only source domain.
    let spill_root = tmp.path.join("mcp_outputs");
    assert!(!spill_root.starts_with(&source_dir));
    assert!(!source_dir.starts_with(&spill_root));
}
