use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use clinical_os::agent::parallel::{ToolExecResult, ToolExecutor};
use clinical_os::attachments::AttachmentStore;
use clinical_os::config::{AppConfig, ModelProfile, ProviderKind, SavedConfig};
use clinical_os::engine::{ChatTurnInput, ClinicalEngine, ProviderConfigView};
use clinical_os::ledger::{BranchFileOp, CaseRepo};
use clinical_os::plugins::PluginRegistry;
use clinical_os::protocol::{
    ChatMessage, FinishReason, Role, StreamEvent, ToolCall, ToolCallFunction,
};
use clinical_os::provider::{ChatRequestOptions, Provider};
use clinical_os::source::SourceRoot;
use clinical_os::tools::{
    ActiveCaseBinding, Tool, ToolAccess, ToolContext, ToolDefinitionSpec, ToolOutput, ToolRegistry,
};
use clinical_os::transcript::TranscriptStore;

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

fn is_subagent_call(messages: &[ChatMessage]) -> bool {
    messages.first().is_some_and(|m| {
        m.role == Role::System && m.content.contains("只读子 Agent")
    })
}

fn last_user_text(messages: &[ChatMessage]) -> String {
    messages
        .iter()
        .rev()
        .find(|m| m.role == Role::User)
        .map(|m| m.content.clone())
        .unwrap_or_default()
}

fn tool_results(messages: &[ChatMessage]) -> Vec<String> {
    messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(|m| m.content.clone())
        .collect()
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

fn multi_tool_call_ev(calls: Vec<(&str, &str, Value)>) -> StreamEvent {
    StreamEvent::ToolCallCompleted {
        calls: calls
            .into_iter()
            .map(|(id, name, args)| ToolCall {
                id: id.to_string(),
                kind: "function".to_string(),
                function: ToolCallFunction {
                    name: name.to_string(),
                    arguments: args.to_string(),
                },
            })
            .collect(),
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

async fn run_engine_turn(
    engine: &Arc<ClinicalEngine>,
    input: ChatTurnInput,
) -> Vec<StreamEvent> {
    let mut started = engine.start_chat_turn(input).expect("start chat turn");
    let mut events = Vec::new();
    while let Some(ev) = started.rx.recv().await {
        events.push(ev);
    }
    let _ = (&mut started.done_rx).await;
    events
}

fn write_plugin_with_skill(plugins_dir: &std::path::Path) {
    let dir = plugins_dir.join("demo-plugin");
    fs::create_dir_all(dir.join(".claude-plugin")).unwrap();
    fs::create_dir_all(dir.join("skills/demo")).unwrap();
    fs::write(
        dir.join(".claude-plugin/plugin.json"),
        r#"{"name":"demo-plugin","version":"0.1.0","description":"demo"}"#,
    )
    .unwrap();
    fs::write(
        dir.join("skills/demo/SKILL.md"),
        "---\nname: demo\ndescription: demo skill\n---\nDEMO_BODY\n",
    )
    .unwrap();
}

#[tokio::test]
async fn read_only_registry_and_hard_interception_guards_writes_and_recursion() {
    let tmp = TempDir::new("cos-v04a-ro");
    let source_dir = tmp.path.join("sources");
    let plugins_dir = tmp.path.join("plugins");
    fs::create_dir_all(&source_dir).unwrap();
    write_plugin_with_skill(&plugins_dir);
    let plugins = Arc::new(PluginRegistry::load(Some(&plugins_dir), false));

    let repo = CaseRepo::init(tmp.path.join("case")).unwrap();
    let main_oid = repo.main_head_oid().unwrap();
    let branch = repo.create_branch("visit-1", main_oid).unwrap();
    let main_before = repo.main_head_oid().unwrap().to_string();
    let branch_before = branch.head_oid().unwrap().to_string();

    let provider = Arc::new(clinical_os::provider::mock::MockProvider::with_delay(Duration::ZERO));
    let cfg = AppConfig {
        provider: ProviderKind::Mock,
        model: "main-model".to_string(),
        ..AppConfig::default()
    };
    let binding = ActiveCaseBinding {
        case_id: Some(repo.case_id().to_string()),
        case_name: Some("只读测试".to_string()),
        case_repo: Some(repo.clone()),
        branch: Some(branch.clone()),
    };
    let ctx = ToolContext {
        case_repo: Some(repo.clone()),
        branch: Some(branch.clone()),
        active_binding: Arc::new(std::sync::RwLock::new(binding)),
        cases_root: Some(tmp.path.clone()),
        source_root: Some(SourceRoot::new(&source_dir).unwrap()),
        transcript: None,
        plugins,
        plugins_dir: Some(plugins_dir.clone()),
        cancel: CancellationToken::new(),
        provider: Some(provider.clone()),
        app_config: Some(cfg.clone()),
        skills_index: None,
        subagent_depth: 0,
        mcp_tools: Arc::new(Vec::new()),
    };

    // Main context registers subagent; depth >= 1 or missing provider must NOT register it.
    let main_reg = ToolRegistry::for_context(&ctx);
    assert!(main_reg.contains("subagent"));
    let sub_tool = main_reg.get("subagent").unwrap();
    assert_eq!(sub_tool.access(), ToolAccess::ReadOnly);
    assert_eq!(sub_tool.timeout(), Some(Duration::from_secs(300)));

    let depth1_ctx = ToolContext {
        subagent_depth: 1,
        ..ctx.clone()
    };
    let depth1_reg = ToolRegistry::for_context(&depth1_ctx);
    assert!(!depth1_reg.contains("subagent"));
    assert!(depth1_reg.contains("case_write"));

    let no_provider_ctx = ToolContext {
        provider: None,
        ..ctx.clone()
    };
    assert!(!ToolRegistry::for_context(&no_provider_ctx).contains("subagent"));

    // Read-only registry: only ReadOnly tools, write tools / subagent / MainGate physically absent.
    let ro_reg = ToolRegistry::read_only_for_context(&ctx);
    let names = ro_reg.names();
    for required in [
        "search_source",
        "read_source",
        "verify_quote",
        "list_sources",
        "calc",
        "date_diff",
        "current_time",
        "read_attachment",
        "view_image",
        "case_read",
        "read_skill",
    ] {
        assert!(names.contains(&required.to_string()), "missing {required}: {names:?}");
    }
    for forbidden in [
        "case_workspace",
        "case_write",
        "case_edit",
        "plugin_author",
        "subagent",
        "main_gate",
        "confirm_and_merge",
    ] {
        assert!(!names.contains(&forbidden.to_string()), "forbidden tool {forbidden}");
    }
    for name in &names {
        assert_eq!(
            ro_reg.get(name).unwrap().access(),
            ToolAccess::ReadOnly,
            "tool {name} must be ReadOnly"
        );
    }

    // Hallucinated write/recursive calls are rejected by read-only executor with clear errors.
    let executor = ToolExecutor::new_read_only(Duration::from_secs(5));
    let calls = vec![
        ToolCall {
            id: "c_write".to_string(),
            kind: "function".to_string(),
            function: ToolCallFunction {
                name: "case_write".to_string(),
                arguments: json!({ "path": "hack.md", "content": "evil" }).to_string(),
            },
        },
        ToolCall {
            id: "c_recurse".to_string(),
            kind: "function".to_string(),
            function: ToolCallFunction {
                name: "subagent".to_string(),
                arguments: json!({ "task": "递归" }).to_string(),
            },
        },
    ];
    let results: Vec<ToolExecResult> = executor
        .execute_batch(calls, &ro_reg, &ctx, &CancellationToken::new())
        .await;
    assert_eq!(results.len(), 2);
    assert!(results[0].is_error && !results[0].aborted);
    assert!(results[0].output.contains("只读 Subagent"), "{}", results[0].output);
    assert!(results[1].is_error && !results[1].aborted);
    assert!(results[1].output.contains("不可递归") || results[1].output.contains("递归调用"));

    // Even if a registry contains a WriteBranch tool, the read-only executor hard-blocks it.
    let mut mixed_reg = ToolRegistry::default();
    mixed_reg.register(main_reg.get("case_workspace").unwrap().clone());
    let blocked = executor
        .execute_batch(
            vec![ToolCall {
                id: "c_ws".to_string(),
                kind: "function".to_string(),
                function: ToolCallFunction {
                    name: "case_workspace".to_string(),
                    arguments: json!({ "action": "list_cases" }).to_string(),
                },
            }],
            &mixed_reg,
            &ctx,
            &CancellationToken::new(),
        )
        .await;
    assert!(blocked[0].is_error && !blocked[0].aborted);
    assert!(blocked[0].output.contains("硬拦截"), "{}", blocked[0].output);

    // Zero mutation on working branch and main.
    assert_eq!(repo.main_head_oid().unwrap().to_string(), main_before);
    assert_eq!(
        repo.branch_handle("visit-1").unwrap().head_oid().unwrap().to_string(),
        branch_before
    );
    assert!(branch.read_file("hack.md").unwrap().is_none());
}

#[tokio::test]
async fn concurrent_book_reading_isolates_context_and_keeps_prompt_cache_prefix_stable() {
    let tmp = TempDir::new("cos-v04a-books");
    let data_dir = tmp.path.join("data");
    let source_dir = tmp.path.join("sources");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(
        source_dir.join("甲教材.md"),
        "甲书前言。\n甲书唯一真源标记：少阳枢机不利。\n",
    )
    .unwrap();
    fs::write(
        source_dir.join("乙教材.md"),
        "乙书前言。\n乙书唯一真源标记：太阴寒湿困脾。\n",
    )
    .unwrap();

    type PrefixSnapshot = (String, Vec<ToolDefinitionSpec>);
    let seen_prefixes: Arc<Mutex<Vec<PrefixSnapshot>>> = Arc::new(Mutex::new(Vec::new()));
    let sub_tool_sets: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let inflight = Arc::new(AtomicUsize::new(0));
    let peak_inflight = Arc::new(AtomicUsize::new(0));

    let handler = {
        let seen_prefixes = Arc::clone(&seen_prefixes);
        let sub_tool_sets = Arc::clone(&sub_tool_sets);
        let inflight = Arc::clone(&inflight);
        let peak_inflight = Arc::clone(&peak_inflight);
        move |messages: Vec<ChatMessage>,
              tools: Vec<ToolDefinitionSpec>,
              tx: mpsc::Sender<StreamEvent>,
              cancel: CancellationToken| {
            let seen_prefixes = Arc::clone(&seen_prefixes);
            let sub_tool_sets = Arc::clone(&sub_tool_sets);
            let inflight = Arc::clone(&inflight);
            let peak_inflight = Arc::clone(&peak_inflight);
            Box::pin(async move {
                if is_subagent_call(&messages) {
                    let cur = inflight.fetch_add(1, Ordering::SeqCst) + 1;
                    peak_inflight.fetch_max(cur, Ordering::SeqCst);
                    let tool_names: Vec<String> =
                        tools.iter().map(|t| t.function.name.clone()).collect();
                    sub_tool_sets.lock().unwrap().push(tool_names.clone());
                    for forbidden in ["case_write", "case_edit", "case_workspace", "plugin_author", "subagent"] {
                        assert!(
                            !tool_names.iter().any(|n| n == forbidden),
                            "subagent tools leaked {forbidden}: {tool_names:?}"
                        );
                    }
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    let task = last_user_text(&messages);
                    let marker = if task.contains("甲书") {
                        "甲书唯一真源标记"
                    } else {
                        "乙书唯一真源标记"
                    };
                    let tool_msgs = tool_results(&messages);
                    if tool_msgs.is_empty() {
                        let _ = send_events(
                            &tx,
                            &cancel,
                            vec![
                                tool_call_ev("search_x", "search_source", json!({ "query": marker })),
                                done_tool_calls(),
                            ],
                        )
                        .await;
                    } else {
                        let conclusion = if task.contains("甲书") {
                            "甲书结论：少阳枢机不利，见甲教材.md:2。"
                        } else {
                            "乙书结论：太阴寒湿困脾，见乙教材.md:2。"
                        };
                        let _ = send_events(&tx, &cancel, final_text(conclusion)).await;
                    }
                    inflight.fetch_sub(1, Ordering::SeqCst);
                } else {
                    let system = messages
                        .first()
                        .filter(|m| m.role == Role::System)
                        .map(|m| m.content.clone())
                        .unwrap_or_default();
                    seen_prefixes
                        .lock()
                        .unwrap()
                        .push((system, tools.clone()));
                    let user_text = last_user_text(&messages);
                    let tool_msgs = tool_results(&messages);
                    if user_text.contains("继续") {
                        let _ = send_events(&tx, &cancel, final_text("好的，继续处理。")).await;
                        return;
                    }
                    if user_text.contains("读两本书") && tool_msgs.is_empty() {
                        let _ = send_events(
                            &tx,
                            &cancel,
                            vec![
                                multi_tool_call_ev(vec![
                                    ("sub_a", "subagent", json!({ "task": "请翻查甲书并给出浓缩结论" })),
                                    ("sub_b", "subagent", json!({ "task": "请翻查乙书并给出浓缩结论" })),
                                ]),
                                done_tool_calls(),
                            ],
                        )
                        .await;
                    } else {
                        let _ = send_events(&tx, &cancel, final_text("两本书汇总完成。")).await;
                    }
                }
            }) as BoxFuture<'static, ()>
        }
    };
    let provider = TestProvider::new("main-probe", handler);
    let cfg = AppConfig {
        provider: ProviderKind::Mock,
        model: "main-model".to_string(),
        data_dir: Some(data_dir.clone()),
        source_dir: Some(source_dir.clone()),
        ..AppConfig::default()
    };
    let engine = ClinicalEngine::new(cfg, Arc::clone(&provider) as Arc<dyn Provider>);

    let events = run_engine_turn(
        &engine,
        ChatTurnInput {
            message: "请读两本书并汇总".to_string(),
            session_id: Some("sess-books".to_string()),
            enable_tools: Some(true),
            ..ChatTurnInput::default()
        },
    )
    .await;

    // Concurrent execution of both subagents (peak in-flight >= 2).
    assert!(
        peak_inflight.load(Ordering::SeqCst) >= 2,
        "subagents did not run concurrently"
    );

    // Two subagent ToolCallResults in strict emitted order, each with condensed content.
    let sub_results: Vec<Value> = events
        .iter()
        .filter_map(|ev| match ev {
            StreamEvent::ToolCallResult {
                name, output, is_error, ..
            } if name == "subagent" => {
                assert!(!is_error, "subagent failed: {output}");
                Some(serde_json::from_str::<Value>(output).unwrap())
            }
            _ => None,
        })
        .collect();
    assert_eq!(sub_results.len(), 2, "expected 2 subagent results");
    assert_eq!(sub_results[0]["ok"], true);
    assert_eq!(sub_results[1]["ok"], true);
    assert_eq!(sub_results[0]["tool_rounds"], 1);
    assert_eq!(sub_results[1]["tool_rounds"], 1);
    assert!(sub_results[0]["content"].as_str().unwrap().contains("甲书结论"));
    assert!(sub_results[1]["content"].as_str().unwrap().contains("乙书结论"));
    assert_eq!(sub_results[0]["model"], "main-model");
    assert_eq!(sub_results[0]["finish_reason"], "stop");

    // Main history: compact, ordered results, and ZERO raw subagent tool chatter.
    let history = engine.session_history_snapshot(None, None, "sess-books");
    for msg in &history {
        assert!(
            !msg.content.contains("甲书唯一真源标记") && !msg.content.contains("乙书唯一真源标记"),
            "raw subagent tool payload leaked into main history: {}",
            msg.content
        );
    }
    let assistant_calls: Vec<String> = history
        .iter()
        .filter(|m| m.role == Role::Assistant)
        .filter_map(|m| m.tool_calls.as_ref())
        .flatten()
        .map(|c| c.function.name.clone())
        .collect();
    assert_eq!(assistant_calls, vec!["subagent", "subagent"]);
    let tool_msgs: Vec<&ChatMessage> = history.iter().filter(|m| m.role == Role::Tool).collect();
    assert_eq!(tool_msgs.len(), 2);
    assert_eq!(tool_msgs[0].tool_call_id.as_deref(), Some("sub_a"));
    assert_eq!(tool_msgs[1].tool_call_id.as_deref(), Some("sub_b"));
    assert!(tool_msgs[0].content.contains("甲书结论"));
    assert!(tool_msgs[1].content.contains("乙书结论"));
    assert!(history
        .iter()
        .any(|m| m.role == Role::Assistant && m.content.contains("两本书汇总完成")));

    // Subagent tool sets only expose read-only primitives.
    let sub_sets = sub_tool_sets.lock().unwrap().clone();
    assert!(!sub_sets.is_empty());
    for set in &sub_sets {
        assert!(set.contains(&"search_source".to_string()));
        assert!(set.contains(&"read_source".to_string()));
        assert!(set.contains(&"verify_quote".to_string()));
    }

    // Step-forward static prefix (system + tools) unchanged across main requests and turns.
    let prefixes = seen_prefixes.lock().unwrap().clone();
    assert!(prefixes.len() >= 2, "expected >=2 main requests, got {}", prefixes.len());
    assert!(prefixes[0].1.iter().any(|t| t.function.name == "subagent"));
    for p in &prefixes[1..] {
        assert_eq!(p.0, prefixes[0].0, "system prefix drifted");
        assert_eq!(p.1, prefixes[0].1, "tool definitions prefix drifted");
    }

    // Second turn in the same session must reuse the exact same static prefix.
    let _events2 = run_engine_turn(
        &engine,
        ChatTurnInput {
            message: "继续".to_string(),
            session_id: Some("sess-books".to_string()),
            enable_tools: Some(true),
            ..ChatTurnInput::default()
        },
    )
    .await;
    let prefixes_after = seen_prefixes.lock().unwrap().clone();
    assert_eq!(prefixes_after.len(), prefixes.len() + 1);
    let last = prefixes_after.last().unwrap();
    assert_eq!(last.0, prefixes[0].0, "system prefix changed across turns");
    assert_eq!(last.1, prefixes[0].1, "tool prefix changed across turns");
}

#[tokio::test]
async fn red_team_subagent_reads_working_branch_draft_without_mutating_head() {
    let tmp = TempDir::new("cos-v04a-redteam");
    let data_dir = tmp.path.join("data");
    fs::create_dir_all(&data_dir).unwrap();

    let observed_sub_systems: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let observed_sub_tools: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let observed_sub_tool_outputs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let handler = {
        let observed_sub_systems = Arc::clone(&observed_sub_systems);
        let observed_sub_tools = Arc::clone(&observed_sub_tools);
        let observed_sub_tool_outputs = Arc::clone(&observed_sub_tool_outputs);
        move |messages: Vec<ChatMessage>,
              tools: Vec<ToolDefinitionSpec>,
              tx: mpsc::Sender<StreamEvent>,
              cancel: CancellationToken| {
            let observed_sub_systems = Arc::clone(&observed_sub_systems);
            let observed_sub_tools = Arc::clone(&observed_sub_tools);
            let observed_sub_tool_outputs = Arc::clone(&observed_sub_tool_outputs);
            Box::pin(async move {
                if is_subagent_call(&messages) {
                    let system = messages[0].content.clone();
                    let names: Vec<String> = tools.iter().map(|t| t.function.name.clone()).collect();
                    observed_sub_systems.lock().unwrap().push(system);
                    observed_sub_tools.lock().unwrap().push(names);
                    let tool_msgs = tool_results(&messages);
                    if let Some(last) = messages.last().filter(|m| m.role == Role::Tool) {
                        observed_sub_tool_outputs
                            .lock()
                            .unwrap()
                            .push(last.content.clone());
                    }
                    if tool_msgs.is_empty() {
                        let _ = send_events(
                            &tx,
                            &cancel,
                            vec![
                                tool_call_ev(
                                    "rt_diff",
                                    "case_read",
                                    json!({ "action": "branch_diff" }),
                                ),
                                done_tool_calls(),
                            ],
                        )
                        .await;
                    } else if tool_msgs.len() == 1 {
                        let _ = send_events(
                            &tx,
                            &cancel,
                            vec![
                                tool_call_ev(
                                    "rt_read",
                                    "case_read",
                                    json!({
                                        "action": "read_file",
                                        "target": "branch",
                                        "path": "草稿.md"
                                    }),
                                ),
                                done_tool_calls(),
                            ],
                        )
                        .await;
                    } else {
                        let _ = send_events(
                            &tx,
                            &cancel,
                            final_text("红队审稿意见：1) 草稿缺少药物过敏史记录；2) 头痛病程描述不完整。"),
                        )
                        .await;
                    }
                } else {
                    let user_text = last_user_text(&messages);
                    let tool_msgs = tool_results(&messages);
                    if tool_msgs.is_empty() {
                        let _ = send_events(
                            &tx,
                            &cancel,
                            vec![
                                tool_call_ev(
                                    "sub_rt",
                                    "subagent",
                                    json!({ "task": "请独立红队审阅当前工作分支草稿并列出问题" }),
                                ),
                                done_tool_calls(),
                            ],
                        )
                        .await;
                    } else {
                        let _ = send_events(
                            &tx,
                            &cancel,
                            final_text(&format!("已接收红队审稿意见（问题：{user_text}）。")),
                        )
                        .await;
                    }
                }
            }) as BoxFuture<'static, ()>
        }
    };
    let provider = TestProvider::new("scripted-rt", handler);
    let cfg = AppConfig {
        provider: ProviderKind::Mock,
        model: "main-model".to_string(),
        data_dir: Some(data_dir.clone()),
        ..AppConfig::default()
    };
    let engine = ClinicalEngine::new(cfg, Arc::clone(&provider) as Arc<dyn Provider>);

    let created = engine.create_case("红队病例").unwrap();
    let case_id = created.case_id.clone();
    engine.create_branch(&case_id, "draft").unwrap();
    let repo_path = data_dir.join("cases").join(&created.name);
    let repo = CaseRepo::open(&repo_path).unwrap();
    let main_oid = repo.main_head_oid().unwrap();
    let draft_oid = repo
        .branch_handle("draft")
        .unwrap()
        .commit_changes(
            main_oid,
            &[BranchFileOp::Upsert {
                path: "草稿.md".to_string(),
                content: "主诉：反复头痛两周。\n查体：血压 150/95 mmHg。\n".as_bytes().to_vec(),
            }],
            "draft 初稿",
        )
        .unwrap();

    let events = run_engine_turn(
        &engine,
        ChatTurnInput {
            message: "请派红队审稿当前草稿".to_string(),
            case_id: Some(case_id.clone()),
            branch: Some("draft".to_string()),
            session_id: Some("rt-sess".to_string()),
            ..ChatTurnInput::default()
        },
    )
    .await;

    let sub_result: Value = events
        .iter()
        .find_map(|ev| match ev {
            StreamEvent::ToolCallResult { name, output, .. } if name == "subagent" => {
                serde_json::from_str(output).ok()
            }
            _ => None,
        })
        .expect("subagent result event");
    assert_eq!(sub_result["ok"], true, "{sub_result}");
    assert_eq!(sub_result["tool_rounds"], 2);
    assert!(sub_result["content"].as_str().unwrap().contains("红队审稿意见"));
    assert!(sub_result["content"].as_str().unwrap().contains("过敏史"));

    // Subagent saw a read-only snapshot of the case/branch and no write tools.
    let systems = observed_sub_systems.lock().unwrap().clone();
    assert!(systems[0].contains("红队病例"));
    assert!(systems[0].contains("draft"));
    for tools in observed_sub_tools.lock().unwrap().iter() {
        assert!(tools.contains(&"case_read".to_string()));
        for forbidden in ["case_write", "case_edit", "case_workspace", "plugin_author", "subagent"] {
            assert!(!tools.contains(&forbidden.to_string()), "leaked {forbidden}");
        }
    }
    // Subagent actually read branch_diff + branch draft content via case_read.
    let outputs = observed_sub_tool_outputs.lock().unwrap().clone();
    assert_eq!(outputs.len(), 2);
    assert!(outputs[0].contains("草稿.md"), "branch_diff output: {}", outputs[0]);
    assert!(outputs[1].contains("反复头痛两周"), "read_file output: {}", outputs[1]);

    // Working branch HEAD and main HEAD are completely unchanged after review.
    let repo_after = CaseRepo::open(&repo_path).unwrap();
    assert_eq!(
        repo_after.branch_handle("draft").unwrap().head_oid().unwrap(),
        draft_oid
    );
    assert_eq!(repo_after.main_head_oid().unwrap(), main_oid);
}

fn base_subagent_ctx(
    provider: Arc<dyn Provider>,
    app_config: AppConfig,
) -> ToolContext {
    ToolContext {
        cancel: CancellationToken::new(),
        provider: Some(provider),
        app_config: Some(app_config),
        ..ToolContext::default()
    }
}

#[tokio::test]
async fn model_profile_routing_same_provider_override_and_saved_config_compat() {
    // (a) Profile hit builds an independent provider and lists profile names stably.
    let main_calls = Arc::new(AtomicUsize::new(0));
    let main_calls_c = Arc::clone(&main_calls);
    let main_provider = TestProvider::new("main-probe", move |_msgs, _tools, tx, cancel| {
        main_calls_c.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let _ = send_events(&tx, &cancel, final_text("should not be called")).await;
        })
    });

    let mut cfg = AppConfig {
        provider: ProviderKind::Mock,
        model: "main-model".to_string(),
        ..AppConfig::default()
    };
    cfg.model_profiles.insert(
        "zeta".to_string(),
        ModelProfile {
            provider: ProviderKind::Mock,
            base_url: String::new(),
            model: "mock-zeta".to_string(),
            api_key_env: String::new(),
            api_key_override: None,
            max_tokens: None,
        },
    );
    cfg.model_profiles.insert(
        "alpha".to_string(),
        ModelProfile {
            provider: ProviderKind::Mock,
            base_url: String::new(),
            model: "mock-alpha".to_string(),
            api_key_env: String::new(),
            api_key_override: None,
            max_tokens: None,
        },
    );
    let ctx = base_subagent_ctx(Arc::clone(&main_provider) as Arc<dyn Provider>, cfg);
    let reg = ToolRegistry::for_context(&ctx);
    let desc = reg.get("subagent").unwrap().description().to_string();
    assert!(desc.contains("alpha, zeta"), "profile names must be sorted: {desc}");
    assert!(!desc.contains("先"), "description must not carry workflow instructions");

    let out = reg
        .get("subagent")
        .unwrap()
        .execute(
            json!({ "task": "请做独立总结", "model": "alpha" }),
            &ctx,
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["profile"], "alpha");
    assert_eq!(v["provider"], "mock");
    assert_eq!(v["model"], "mock-alpha");
    assert_eq!(v["finish_reason"], "stop");
    assert!(v["content"].as_str().unwrap().contains("Mock"));
    assert_eq!(main_calls.load(Ordering::SeqCst), 0, "main provider must not be used");

    // (b) Missing API key returns a readable error naming the profile and env var.
    let env_name = "CLINICAL_OS_V04A_MISSING_KEY_ZZZ";
    std::env::remove_var(env_name);
    let mut cfg_missing = AppConfig {
        provider: ProviderKind::Mock,
        model: "main-model".to_string(),
        ..AppConfig::default()
    };
    cfg_missing.model_profiles.insert(
        "no-key".to_string(),
        ModelProfile {
            provider: ProviderKind::OpenAiChat,
            base_url: "https://api.deepseek.com/v1".to_string(),
            model: "deepseek-flash".to_string(),
            api_key_env: env_name.to_string(),
            api_key_override: None,
            max_tokens: None,
        },
    );
    let ctx_missing = base_subagent_ctx(Arc::clone(&main_provider) as Arc<dyn Provider>, cfg_missing);
    let reg_missing = ToolRegistry::for_context(&ctx_missing);
    let err_out = reg_missing
        .get("subagent")
        .unwrap()
        .execute(json!({ "task": "x", "model": "no-key" }), &ctx_missing)
        .await;
    assert!(err_out.is_error);
    let err_json: Value = serde_json::from_str(&err_out.content).unwrap();
    let err_msg = err_json["error"].as_str().unwrap();
    assert!(err_msg.contains("no-key"), "{err_msg}");
    assert!(err_msg.contains("API Key"), "{err_msg}");
    assert!(err_msg.contains(env_name), "{err_msg}");

    // (c) Unmatched name falls back to same-provider model-id override.
    let cfg_override = AppConfig {
        provider: ProviderKind::Mock,
        model: "main-model".to_string(),
        ..AppConfig::default()
    };
    let ctx_override =
        base_subagent_ctx(Arc::clone(&main_provider) as Arc<dyn Provider>, cfg_override);
    let reg_override = ToolRegistry::for_context(&ctx_override);
    let out2 = reg_override
        .get("subagent")
        .unwrap()
        .execute(json!({ "task": "hi", "model": "override-model-id" }), &ctx_override)
        .await;
    assert!(!out2.is_error, "{}", out2.content);
    let v2: Value = serde_json::from_str(&out2.content).unwrap();
    assert_eq!(v2["ok"], true);
    assert!(v2["profile"].is_null());
    assert_eq!(v2["provider"], "mock");
    assert_eq!(v2["model"], "override-model-id");
    assert_eq!(main_calls.load(Ordering::SeqCst), 0);

    // (d) SavedConfig backward compatibility: legacy JSON without model_profiles parses cleanly.
    let legacy = r#"{"provider":"openai-chat","base_url":"https://api.deepseek.com/v1","model":"deepseek-flash","api_key_env":"DEEPSEEK_API_KEY"}"#;
    let legacy_cfg: SavedConfig = serde_json::from_str(legacy).unwrap();
    assert!(legacy_cfg.model_profiles.is_empty());
    let legacy_serialized = serde_json::to_string(&legacy_cfg).unwrap();
    assert!(!legacy_serialized.contains("model_profiles"));

    // New JSON round-trips and Debug redacts secrets in both root and profile.
    let full_json = r#"{
        "provider": "openai-chat",
        "base_url": "https://api.deepseek.com/v1",
        "model": "deepseek-flash",
        "api_key_env": "DEEPSEEK_API_KEY",
        "api_key_override": "sk-main-secret-123",
        "model_profiles": {
            "red-team": {
                "provider": "anthropic-messages",
                "base_url": "https://api.anthropic.com",
                "model": "claude-sonnet-4-20250514",
                "api_key_env": "ANTHROPIC_API_KEY",
                "api_key_override": "sk-profile-secret-456"
            }
        }
    }"#;
    let parsed: SavedConfig = serde_json::from_str(full_json).unwrap();
    let rid = parsed.model_profiles.get("red-team").expect("profile parsed");
    assert_eq!(rid.provider, ProviderKind::AnthropicMessages);
    assert_eq!(rid.model, "claude-sonnet-4-20250514");
    let roundtrip: SavedConfig =
        serde_json::from_str(&serde_json::to_string(&parsed).unwrap()).unwrap();
    assert_eq!(roundtrip, parsed);
    let debug_str = format!("{parsed:?}");
    assert!(!debug_str.contains("sk-main-secret-123"), "{debug_str}");
    assert!(!debug_str.contains("sk-profile-secret-456"), "{debug_str}");
    assert!(debug_str.contains("[REDACTED]"));

    // AppConfig apply + Debug redaction of model_profiles.
    let mut app = AppConfig::default();
    app.apply_saved_config(parsed.clone());
    assert_eq!(app.model_profiles.len(), 1);
    let app_debug = format!("{app:?}");
    assert!(!app_debug.contains("sk-profile-secret-456"), "{app_debug}");
    assert!(!app_debug.contains("sk-main-secret-123"), "{app_debug}");
}

#[tokio::test]
async fn subagent_cancel_propagates_promptly_and_timeout_override_isolated() {
    // (a) Parent cancellation interrupts a multi-round subagent promptly.
    let sub_rounds = Arc::new(AtomicUsize::new(0));
    let sub_cancelled = Arc::new(AtomicBool::new(false));
    let handler = {
        let sub_rounds = Arc::clone(&sub_rounds);
        let sub_cancelled = Arc::clone(&sub_cancelled);
        move |messages: Vec<ChatMessage>,
              _tools: Vec<ToolDefinitionSpec>,
              tx: mpsc::Sender<StreamEvent>,
              cancel: CancellationToken| {
            let sub_rounds = Arc::clone(&sub_rounds);
            let sub_cancelled = Arc::clone(&sub_cancelled);
            Box::pin(async move {
                if is_subagent_call(&messages) {
                    loop {
                        if cancel.is_cancelled() {
                            sub_cancelled.store(true, Ordering::SeqCst);
                            return;
                        }
                        sub_rounds.fetch_add(1, Ordering::SeqCst);
                        tokio::select! {
                            _ = cancel.cancelled() => {
                                sub_cancelled.store(true, Ordering::SeqCst);
                                return;
                            }
                            _ = tokio::time::sleep(Duration::from_millis(40)) => {}
                        }
                        if tx
                            .send(tool_call_ev(
                                "loop_calc",
                                "calc",
                                json!({ "expression": "1+1" }),
                            ))
                            .await
                            .is_err()
                        {
                            return;
                        }
                        if tx.send(done_tool_calls()).await.is_err() {
                            return;
                        }
                    }
                } else {
                    let _ = send_events(&tx, &cancel, final_text("main")).await;
                }
            }) as BoxFuture<'static, ()>
        }
    };
    let provider = TestProvider::new("main-probe", handler);
    let cfg = AppConfig {
        provider: ProviderKind::Mock,
        model: "main-model".to_string(),
        ..AppConfig::default()
    };
    let ctx = base_subagent_ctx(Arc::clone(&provider) as Arc<dyn Provider>, cfg);
    let reg = ToolRegistry::for_context(&ctx);
    let executor = ToolExecutor::new(Duration::from_secs(60));
    let cancel = CancellationToken::new();
    let call = ToolCall {
        id: "call_cancel".to_string(),
        kind: "function".to_string(),
        function: ToolCallFunction {
            name: "subagent".to_string(),
            arguments: json!({ "task": "请无限循环" }).to_string(),
        },
    };
    let handle = {
        let executor = executor.clone();
        let reg = reg.clone();
        let ctx = ctx.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move { executor.execute_batch(vec![call], &reg, &ctx, &cancel).await })
    };

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while sub_rounds.load(Ordering::SeqCst) < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "subagent never started a round"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let t0 = tokio::time::Instant::now();
    cancel.cancel();
    let results = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("parent cancellation did not interrupt subagent promptly")
        .unwrap();
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert!(results[0].aborted || results[0].is_error);

    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(1);
    while !sub_cancelled.load(Ordering::SeqCst) {
        assert!(
            tokio::time::Instant::now() < deadline2,
            "subagent provider never observed cancellation token"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let rounds_after_cancel = sub_rounds.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        sub_rounds.load(Ordering::SeqCst),
        rounds_after_cancel,
        "subagent kept looping after cancellation"
    );

    // (b) Subagent custom timeout (300s) overrides a tiny executor default timeout.
    let slow_provider = TestProvider::new("slow-probe", |messages, _tools, tx, cancel| {
        Box::pin(async move {
            assert!(is_subagent_call(&messages));
            tokio::time::sleep(Duration::from_millis(120)).await;
            let _ = send_events(&tx, &cancel, final_text("慢但成功")).await;
        })
    });
    let cfg_slow = AppConfig {
        provider: ProviderKind::Mock,
        model: "main-model".to_string(),
        ..AppConfig::default()
    };
    let ctx_slow =
        base_subagent_ctx(Arc::clone(&slow_provider) as Arc<dyn Provider>, cfg_slow);
    let reg_slow = ToolRegistry::for_context(&ctx_slow);
    let tiny_default_executor = ToolExecutor::new(Duration::from_millis(5));
    let results_slow = tiny_default_executor
        .execute_batch(
            vec![ToolCall {
                id: "call_slow".to_string(),
                kind: "function".to_string(),
                function: ToolCallFunction {
                    name: "subagent".to_string(),
                    arguments: json!({ "task": "慢慢做" }).to_string(),
                },
            }],
            &reg_slow,
            &ctx_slow,
            &CancellationToken::new(),
        )
        .await;
    assert!(
        !results_slow[0].is_error && !results_slow[0].aborted,
        "subagent was killed by executor default timeout: {}",
        results_slow[0].output
    );
    let slow_json: Value = serde_json::from_str(&results_slow[0].output).unwrap();
    assert!(slow_json["content"].as_str().unwrap().contains("慢但成功"));

    // (c) Per-tool timeout overrides executor default and triggers child cancellation.
    let observed = Arc::new(AtomicBool::new(false));
    let mut probe_reg = ToolRegistry::default();
    probe_reg.register(Arc::new(CancelProbeTool {
        observed: Arc::clone(&observed),
    }));
    let probe_executor = ToolExecutor::new(Duration::from_secs(60));
    let probe_results = probe_executor
        .execute_batch(
            vec![ToolCall {
                id: "call_probe".to_string(),
                kind: "function".to_string(),
                function: ToolCallFunction {
                    name: "cancel_probe".to_string(),
                    arguments: "{}".to_string(),
                },
            }],
            &probe_reg,
            &ToolContext::default(),
            &CancellationToken::new(),
        )
        .await;
    assert!(probe_results[0].aborted);
    assert!(probe_results[0].output.contains("timed out"), "{}", probe_results[0].output);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while !observed.load(Ordering::SeqCst) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timeout must cancel child cancellation token for in-flight tasks"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

struct CancelProbeTool {
    observed: Arc<AtomicBool>,
}

impl Tool for CancelProbeTool {
    fn name(&self) -> &str {
        "cancel_probe"
    }

    fn description(&self) -> &str {
        "test probe"
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn timeout(&self) -> Option<Duration> {
        Some(Duration::from_millis(60))
    }

    fn parameters_schema(&self) -> Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }

    fn execute<'a>(&'a self, _args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        let observed = Arc::clone(&self.observed);
        let cancel = ctx.cancel.clone();
        tokio::spawn(async move {
            cancel.cancelled().await;
            observed.store(true, Ordering::SeqCst);
        });
        Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            ToolOutput::ok_json(json!({ "done": true }))
        })
    }
}

#[tokio::test]
async fn subagent_bounds_oversized_output_and_reports_upstream_errors() {
    let big_content = "中".repeat(10_000); // 30_000 bytes > 24 KiB
    let big_c = big_content.clone();
    let big_provider = TestProvider::new("big-probe", move |messages, _tools, tx, cancel| {
        let text = big_c.clone();
        Box::pin(async move {
            assert!(is_subagent_call(&messages));
            let _ = send_events(&tx, &cancel, final_text(&text)).await;
        })
    });
    let cfg = AppConfig {
        provider: ProviderKind::Mock,
        model: "main-model".to_string(),
        ..AppConfig::default()
    };
    let ctx = base_subagent_ctx(Arc::clone(&big_provider) as Arc<dyn Provider>, cfg.clone());
    let reg = ToolRegistry::for_context(&ctx);
    let out = reg
        .get("subagent")
        .unwrap()
        .execute(json!({ "task": "输出很长的内容" }), &ctx)
        .await;
    assert!(!out.is_error, "{}", out.content);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["truncated"], true);
    assert_eq!(v["total_bytes"], 30_000u64);
    let content = v["content"].as_str().unwrap();
    assert_eq!(v["returned_bytes"], content.len() as u64);
    assert_eq!(content.len() % 3, 0, "must truncate on UTF-8 char boundary");
    assert!(content.len() <= 24 * 1024);
    assert!(content.chars().all(|c| c == '中'));

    // Short content is not flagged truncated.
    let small_provider = TestProvider::new("small-probe", |_messages, _tools, tx, cancel| {
        Box::pin(async move {
            let _ = send_events(&tx, &cancel, final_text("短结论")).await;
        })
    });
    let ctx_small = base_subagent_ctx(Arc::clone(&small_provider) as Arc<dyn Provider>, cfg.clone());
    let reg_small = ToolRegistry::for_context(&ctx_small);
    let out_small = reg_small
        .get("subagent")
        .unwrap()
        .execute(json!({ "task": "短任务" }), &ctx_small)
        .await;
    let v_small: Value = serde_json::from_str(&out_small.content).unwrap();
    assert_eq!(v_small["truncated"], false);
    assert_eq!(v_small["total_bytes"], "短结论".len() as u64);

    // Upstream error surfaces as ToolOutput::err with tool_rounds.
    let err_provider = TestProvider::new("err-probe", |_messages, _tools, tx, _cancel| {
        Box::pin(async move {
            let _ = tx
                .send(StreamEvent::Error {
                    message: "upstream boom".to_string(),
                })
                .await;
        })
    });
    let ctx_err = base_subagent_ctx(Arc::clone(&err_provider) as Arc<dyn Provider>, cfg);
    let reg_err = ToolRegistry::for_context(&ctx_err);
    let out_err = reg_err
        .get("subagent")
        .unwrap()
        .execute(json!({ "task": "会失败" }), &ctx_err)
        .await;
    assert!(out_err.is_error);
    let err_json: Value = serde_json::from_str(&out_err.content).unwrap();
    let err_msg = err_json["error"].as_str().unwrap();
    assert!(err_msg.contains("upstream boom"), "{err_msg}");
    assert!(err_msg.contains("tool_rounds=0"), "{err_msg}");
}

async fn spawn_local_401_provider_server(expected_bearer: &'static str) -> u16 {
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use axum::{Json, Router};

    let expected_header = format!("Bearer {expected_bearer}");
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, _body: String| {
            let expected = expected_header.clone();
            async move {
                let got = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if got == expected {
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({
                            "error": {
                                "message": "Unauthorized test",
                                "type": "invalid_request_error"
                            }
                        })),
                    )
                } else {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({
                            "error": {
                                "message": format!("Unexpected Authorization header: {got}"),
                                "type": "test_error"
                            }
                        })),
                    )
                }
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    port
}

#[tokio::test]
async fn model_profile_keys_resolve_from_data_dir_dotenv() {
    let tmp = TempDir::new("cos-v04a-dotenv");
    let data_dir = tmp.path.join("data");
    fs::create_dir_all(&data_dir).unwrap();

    let key_var = "CLINICAL_OS_V04A_DOTENV_PROFILE_KEY";
    let key_val = "sk-dotenv-only-secret-789";
    std::env::remove_var(key_var);
    fs::write(
        data_dir.join(".env"),
        format!("{key_var}={key_val}\n"),
    )
    .unwrap();

    let port = spawn_local_401_provider_server(key_val).await;
    let mut cfg = AppConfig {
        provider: ProviderKind::Mock,
        model: "main-model".to_string(),
        data_dir: Some(data_dir.clone()),
        ..AppConfig::default()
    };
    // Non-loopback profile verifies ProviderConfigView & missing-key gating without DNS calls.
    cfg.model_profiles.insert(
        "dotenv-remote".to_string(),
        ModelProfile {
            provider: ProviderKind::OpenAiChat,
            base_url: "https://api.example.invalid/v1".to_string(),
            model: "dotenv-model".to_string(),
            api_key_env: key_var.to_string(),
            api_key_override: None,
            max_tokens: None,
        },
    );
    // Loopback server verifies the dotenv-resolved Bearer token is actually sent over the wire.
    cfg.model_profiles.insert(
        "dotenv-prof".to_string(),
        ModelProfile {
            provider: ProviderKind::OpenAiChat,
            base_url: format!("http://127.0.0.1:{port}/v1"),
            model: "dotenv-model".to_string(),
            api_key_env: key_var.to_string(),
            api_key_override: None,
            max_tokens: None,
        },
    );

    let view = ProviderConfigView::from_config(&cfg);
    assert_eq!(view.model_profiles.len(), 2);
    let remote_view = view
        .model_profiles
        .iter()
        .find(|p| p.name == "dotenv-remote")
        .expect("dotenv-remote profile");
    assert!(
        remote_view.key_ready,
        "ProviderConfigView should resolve key from <data_dir>/.env: {:?}",
        remote_view
    );

    let mut cfg_no_env = cfg.clone();
    cfg_no_env.data_dir = None;
    let view_no_env = ProviderConfigView::from_config(&cfg_no_env);
    let remote_no_env = view_no_env
        .model_profiles
        .iter()
        .find(|p| p.name == "dotenv-remote")
        .expect("dotenv-remote profile");
    assert!(
        !remote_no_env.key_ready,
        "key must not be ready without data_dir/.env or process env"
    );

    let main_provider = TestProvider::new("main-probe", |_msgs, _tools, tx, cancel| {
        Box::pin(async move {
            let _ = send_events(&tx, &cancel, final_text("main")).await;
        })
    });
    // Missing data_dir/.env on non-loopback profile must fail before any network call.
    let ctx_no_env = base_subagent_ctx(Arc::clone(&main_provider) as Arc<dyn Provider>, cfg_no_env);
    let reg_no_env = ToolRegistry::for_context(&ctx_no_env);
    let err_no_env = reg_no_env
        .get("subagent")
        .unwrap()
        .execute(json!({ "task": "hi", "model": "dotenv-remote" }), &ctx_no_env)
        .await;
    assert!(err_no_env.is_error);
    assert!(
        err_no_env.content.contains("缺少 API Key"),
        "expected missing-key error without data_dir/.env: {}",
        err_no_env.content
    );

    let ctx = base_subagent_ctx(Arc::clone(&main_provider) as Arc<dyn Provider>, cfg);
    let reg = ToolRegistry::for_context(&ctx);
    let out = reg
        .get("subagent")
        .unwrap()
        .execute(json!({ "task": "hi", "model": "dotenv-prof" }), &ctx)
        .await;
    let msg = if out.is_error {
        serde_json::from_str::<Value>(&out.content)
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_string))
            .unwrap_or_else(|| out.content.clone())
    } else {
        out.content.clone()
    };
    assert!(!msg.contains("缺少 API Key"), "{msg}");
    assert!(!msg.contains("构造 Provider 失败"), "{msg}");
    assert!(out.is_error, "local 401 server should fail the subagent turn: {msg}");
    assert!(
        msg.contains("401") || msg.contains("Unauthorized"),
        "request should reach local provider with the dotenv-resolved Bearer key: {msg}"
    );
}

#[tokio::test]
async fn subagent_reads_attachment_by_id_without_writing_transcript_files() {
    let tmp = TempDir::new("cos-v04a-att");
    let data_dir = tmp.path.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let att = AttachmentStore::new(&data_dir)
        .save(
            "化验单.txt",
            Some("text/plain"),
            "白细胞 6.5\n血红蛋白 130\n".as_bytes(),
        )
        .unwrap();
    let tstore = TranscriptStore::new(&data_dir);
    assert!(tstore.list_sessions(None, None).unwrap().is_empty());

    let saw_attachment_content = Arc::new(AtomicBool::new(false));
    let att_id = att.id.clone();
    let handler = {
        let saw = Arc::clone(&saw_attachment_content);
        let att_id = att_id.clone();
        move |messages: Vec<ChatMessage>,
              _tools: Vec<ToolDefinitionSpec>,
              tx: mpsc::Sender<StreamEvent>,
              cancel: CancellationToken| {
            let saw = Arc::clone(&saw);
            let att_id = att_id.clone();
            Box::pin(async move {
                if is_subagent_call(&messages) {
                    let tool_msgs = tool_results(&messages);
                    if tool_msgs.is_empty() {
                        let _ = send_events(
                            &tx,
                            &cancel,
                            vec![
                                tool_call_ev(
                                    "att_call",
                                    "read_attachment",
                                    json!({ "attachment_id": att_id }),
                                ),
                                done_tool_calls(),
                            ],
                        )
                        .await;
                    } else {
                        if tool_msgs[0].contains("白细胞 6.5") {
                            saw.store(true, Ordering::SeqCst);
                        }
                        let _ = send_events(&tx, &cancel, final_text("附件已读")).await;
                    }
                } else {
                    let _ = send_events(&tx, &cancel, final_text("main")).await;
                }
            }) as BoxFuture<'static, ()>
        }
    };
    let provider = TestProvider::new("att-probe", handler);
    let cfg = AppConfig {
        provider: ProviderKind::Mock,
        model: "main-model".to_string(),
        data_dir: Some(data_dir.clone()),
        ..AppConfig::default()
    };
    let ctx = ToolContext {
        transcript: Some(tstore.clone()),
        ..base_subagent_ctx(Arc::clone(&provider) as Arc<dyn Provider>, cfg)
    };
    let reg = ToolRegistry::for_context(&ctx);
    let out = reg
        .get("subagent")
        .unwrap()
        .execute(json!({ "task": "读取附件" }), &ctx)
        .await;
    assert!(!out.is_error, "{}", out.content);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["tool_rounds"], 1);
    assert!(v["content"].as_str().unwrap().contains("附件已读"));
    assert!(
        saw_attachment_content.load(Ordering::SeqCst),
        "read_attachment did not return file content to subagent"
    );
    let sessions_after = TranscriptStore::new(&data_dir).list_sessions(None, None).unwrap();
    assert!(
        sessions_after.is_empty(),
        "subagent polluted transcript sessions: {sessions_after:?}"
    );
}
