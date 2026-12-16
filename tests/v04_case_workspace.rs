use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use clinical_os::config::{AppConfig, ProviderKind};
use clinical_os::engine::{ChatTurnInput, ClinicalEngine};
use clinical_os::ledger::{CaseId, CaseRepo, CheckStatus};
use clinical_os::protocol::{ChatMessage, FinishReason, Role, StreamEvent, ToolCall, ToolCallFunction};
use clinical_os::provider::{ChatRequestOptions, Provider};
use clinical_os::tools::{ToolContext, ToolRegistry};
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
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

type StepFn = Box<dyn Fn(Vec<ChatMessage>, &[String]) -> Vec<StreamEvent> + Send + Sync>;

struct ScriptedProvider {
    steps: Vec<StepFn>,
    call_idx: Mutex<usize>,
    seen_requests: Mutex<Vec<(Vec<ChatMessage>, Vec<String>)>>,
}

impl ScriptedProvider {
    fn new(steps: Vec<StepFn>) -> Self {
        Self {
            steps,
            call_idx: Mutex::new(0),
            seen_requests: Mutex::new(Vec::new()),
        }
    }
}

impl Provider for ScriptedProvider {
    fn name(&self) -> &'static str {
        "scripted"
    }

    fn stream_chat_with_options<'a>(
        &'a self,
        messages: Vec<ChatMessage>,
        tools: Vec<clinical_os::tools::ToolDefinitionSpec>,
        _tool_choice: Option<String>,
        _options: ChatRequestOptions,
        tx: mpsc::Sender<StreamEvent>,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let tool_names: Vec<String> = tools.iter().map(|t| t.function.name.clone()).collect();
            self.seen_requests
                .lock()
                .unwrap()
                .push((messages.clone(), tool_names.clone()));
            let idx = {
                let mut g = self.call_idx.lock().unwrap();
                let cur = *g;
                *g += 1;
                cur
            };
            let events = if let Some(step) = self.steps.get(idx) {
                step(messages, &tool_names)
            } else {
                vec![
                    StreamEvent::ContentDelta {
                        text: "done".to_string(),
                    },
                    StreamEvent::Done {
                        finish_reason: FinishReason::Stop,
                    },
                ]
            };
            for ev in events {
                let _ = tx.send(ev).await;
            }
        })
    }

    fn stream_chat<'a>(
        &'a self,
        messages: Vec<ChatMessage>,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        let _ = (messages, tx, cancel);
        Box::pin(async {})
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

#[tokio::test]
async fn case_workspace_enforces_main_isolation_and_gates_unbound_writes() {
    let tmp = TempDir::new("cos_ws_gate");
    let cases_root = tmp.path.join("cases");
    fs::create_dir_all(&cases_root).unwrap();

    // Unbound context with cases_root configured: tools are stably registered for Prompt Cache,
    // but case_read / case_write / case_edit reject calls until case_workspace binds a branch.
    let ctx = ToolContext {
        cases_root: Some(cases_root.clone()),
        ..ToolContext::default()
    };
    let reg = ToolRegistry::for_context(&ctx);
    assert!(reg.contains("case_workspace"));
    assert!(reg.contains("case_read"));
    assert!(reg.contains("case_write"));
    assert!(reg.contains("case_edit"));
    assert!(!reg.contains("main_gate"));

    let read_err = reg
        .get("case_read")
        .unwrap()
        .execute(json!({ "action": "list_files" }), &ctx)
        .await;
    assert!(read_err.is_error);
    assert!(read_err.content.contains("case_workspace"));

    let write_err = reg
        .get("case_write")
        .unwrap()
        .execute(json!({ "path": "a.md", "content": "x" }), &ctx)
        .await;
    assert!(write_err.is_error);
    assert!(write_err.content.contains("权限拒绝"));

    // Create case + default working branch visit-YYYYMMDD, then collide -> -2
    let ws = reg.get("case_workspace").unwrap();
    let out1 = ws
        .execute(
            json!({ "action": "open_or_create_case", "name_or_id": "测试患者" }),
            &ctx,
        )
        .await;
    assert!(!out1.is_error, "{}", out1.content);
    let v1: Value = serde_json::from_str(&out1.content).unwrap();
    assert_eq!(v1["created_case"], true);
    assert_eq!(v1["created_branch"], true);
    let b1 = v1["branch"].as_str().unwrap().to_string();
    assert!(b1.starts_with("visit-"));

    // Reject creating `main` branch
    let main_err = ws
        .execute(json!({ "action": "create_branch", "branch": "main" }), &ctx)
        .await;
    assert!(main_err.is_error);

    // Re-opening same case without branch creates `-2`
    let out2 = ws
        .execute(
            json!({ "action": "open_or_create_case", "name_or_id": "测试患者" }),
            &ctx,
        )
        .await;
    assert!(!out2.is_error, "{}", out2.content);
    let v2: Value = serde_json::from_str(&out2.content).unwrap();
    assert_eq!(v2["created_case"], false);
    assert_eq!(v2["created_branch"], true);
    assert_eq!(v2["branch"].as_str().unwrap(), format!("{b1}-2"));

    // Case open on main (branch=None) rejects write/edit
    let case_id = v1["case_id"].as_str().unwrap();
    let repo = CaseRepo::open(cases_root.join("测试患者")).unwrap();
    assert_eq!(repo.case_id().to_string(), case_id);
    let readonly_ctx = ToolContext {
        case_repo: Some(repo),
        branch: None,
        cases_root: Some(cases_root),
        ..ToolContext::default()
    };
    let edit_err = reg
        .get("case_edit")
        .unwrap()
        .execute(
            json!({ "path": "a.md", "old_string": "x", "new_string": "y" }),
            &readonly_ctx,
        )
        .await;
    assert!(edit_err.is_error);
    assert!(edit_err.content.contains("main 只读态"));
}

#[tokio::test]
async fn case_workspace_same_turn_write_verify_and_cross_binding_continuity() {
    let tmp = TempDir::new("cos_ws_e2e");
    let data_dir = tmp.path.join("data");
    let source_dir = tmp.path.join("sources");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(
        source_dir.join("骨伤教材.md"),
        "颈椎间盘突出急性期应避免暴力旋转复位。\n",
    )
    .unwrap();
    let local_note = tmp.path.join("local_note.txt");
    fs::write(&local_note, "患者主诉颈肩痛 3 天").unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1 Step 1: open_or_create_case
        Box::new(|_msgs, tool_names| {
            assert!(tool_names.contains(&"case_workspace".to_string()));
            assert!(tool_names.contains(&"case_write".to_string()));
            vec![
                tool_call_ev(
                    "call_ws",
                    "case_workspace",
                    json!({
                        "action": "open_or_create_case",
                        "name_or_id": "王某",
                        "branch": "visit-auto"
                    }),
                ),
                StreamEvent::Done {
                    finish_reason: FinishReason::ToolCalls,
                },
            ]
        }),
        // Turn 1 Step 2: case_write + verify_quote in the SAME turn
        Box::new(|_msgs, _| {
            vec![
                StreamEvent::ToolCallCompleted {
                    calls: vec![
                        ToolCall {
                            id: "call_w".to_string(),
                            kind: "function".to_string(),
                            function: ToolCallFunction {
                                name: "case_write".to_string(),
                                arguments: json!({
                                    "path": "诊疗记录.md",
                                    "content": "颈椎间盘突出急性期应避免暴力旋转复位。\n",
                                    "commit_message": "记录初诊",
                                    "proposal": {
                                        "kind": "visit",
                                        "occurred_at": "2026-12-15T09:00:00Z",
                                        "summary": "颈椎间盘突出初诊记录",
                                        "claims": [{
                                            "kind": "verify_quote",
                                            "id": "q1",
                                            "rel_path": "骨伤教材.md",
                                            "quote": "颈椎间盘突出急性期应避免暴力旋转复位。"
                                        }]
                                    }
                                })
                                .to_string(),
                            },
                        },
                        ToolCall {
                            id: "call_vq".to_string(),
                            kind: "function".to_string(),
                            function: ToolCallFunction {
                                name: "verify_quote".to_string(),
                                arguments: json!({
                                    "rel_path": "骨伤教材.md",
                                    "quote": "颈椎间盘突出急性期应避免暴力旋转复位。"
                                })
                                .to_string(),
                            },
                        },
                    ],
                },
                StreamEvent::Done {
                    finish_reason: FinishReason::ToolCalls,
                },
            ]
        }),
        // Turn 1 Step 3: finish
        Box::new(|_msgs, _| {
            vec![
                StreamEvent::ContentDelta {
                    text: "已建病例并核验入支。".to_string(),
                },
                StreamEvent::Done {
                    finish_reason: FinishReason::Stop,
                },
            ]
        }),
        // Turn 2: verify Turn 1's pure user message and reply are present in history
        Box::new(|msgs, _| {
            let user_texts: Vec<&str> = msgs
                .iter()
                .filter(|m| m.role == Role::User)
                .map(|m| m.content.as_str())
                .collect();
            assert!(
                user_texts.len() >= 2,
                "expected turn 1 + turn 2 user messages, got: {user_texts:?}"
            );
            assert!(user_texts[0].contains("并建病例记录"));
            assert!(msgs
                .iter()
                .any(|m| m.role == Role::Assistant && m.content.contains("已建病例并核验入支")));
            vec![
                StreamEvent::ContentDelta {
                    text: "已接续上一轮记忆。".to_string(),
                },
                StreamEvent::Done {
                    finish_reason: FinishReason::Stop,
                },
            ]
        }),
    ]));

    let cfg = AppConfig {
        provider: ProviderKind::Mock,
        data_dir: Some(data_dir.clone()),
        source_dir: Some(source_dir),
        ..AppConfig::default()
    };
    let engine = ClinicalEngine::new(cfg, provider.clone());

    let raw_prompt = format!("请看 {} 并建病例记录", local_note.display());
    let mut started1 = engine
        .start_chat_turn(ChatTurnInput {
            message: raw_prompt.clone(),
            case_id: None,
            branch: None,
            session_id: Some("sess-rebind".to_string()),
            ..Default::default()
        })
        .unwrap();
    while started1.rx.recv().await.is_some() {}
    let _ = (&mut started1.done_rx).await;

    // Outbound Turn 1 request and scratch TranscriptRecord::UserMsg both carry the raw message.
    {
        let reqs = provider.seen_requests.lock().unwrap();
        let first_user = reqs[0]
            .0
            .iter()
            .find(|m| m.role == Role::User)
            .unwrap();
        assert_eq!(first_user.content, raw_prompt);
    }
    let t_store = TranscriptStore::new(&data_dir);
    let scratch_loaded = t_store.load_session(None, None, "sess-rebind").unwrap();
    let scratch_user = scratch_loaded
        .records
        .iter()
        .find_map(|r| match r {
            TranscriptRecord::UserMsg { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .unwrap();
    assert_eq!(scratch_user, raw_prompt);

    let binding = started1.final_binding();
    let new_case_id = binding.case_id.expect("bound case_id");
    let new_branch = binding.branch.expect("bound branch");
    assert_eq!(new_branch.branch_name(), "visit-auto");

    // Same-turn verify_quote was recorded on the new case/branch and MainGate preview passes!
    let preview = engine
        .preview_branch(&new_case_id, "visit-auto", true)
        .expect("preview_branch succeeds");
    let report = preview.report.expect("verify report present");
    assert_eq!(report.overall_status, CheckStatus::Pass);
    assert_eq!(report.pass_count, 1);

    // New case TranscriptStore has SessionMeta for sess-rebind
    let parsed_cid = new_case_id.parse().unwrap();
    let new_case_loaded = t_store.load_session(Some(parsed_cid), Some("visit-auto"), "sess-rebind").unwrap();
    assert!(new_case_loaded
        .records
        .iter()
        .any(|r| matches!(r, TranscriptRecord::SessionMeta { .. })));

    // Turn 2 on the newly bound case/branch seamlessly inherits Turn 1 memory
    let mut started2 = engine
        .start_chat_turn(ChatTurnInput {
            message: "继续补充医嘱".to_string(),
            case_id: Some(new_case_id),
            branch: Some("visit-auto".to_string()),
            session_id: Some("sess-rebind".to_string()),
            ..Default::default()
        })
        .unwrap();
    let mut t2_text = String::new();
    while let Some(ev) = started2.rx.recv().await {
        if let StreamEvent::ContentDelta { text } = ev {
            t2_text.push_str(&text);
        }
    }
    let _ = started2.done_rx.await;
    assert!(t2_text.contains("已接续上一轮记忆"));
}

async fn run_branch_turn(engine: &Arc<ClinicalEngine>, cid: &str, branch: &str, sid: &str, message: &str) -> String {
    let mut started = engine.start_chat_turn(ChatTurnInput {
        message: message.to_string(), case_id: Some(cid.to_string()),
        branch: Some(branch.to_string()), session_id: Some(sid.to_string()), ..Default::default()
    }).unwrap();
    let mut out = String::new();
    while let Some(ev) = started.rx.recv().await {
        if let StreamEvent::ContentDelta { text } = ev { out.push_str(&text); }
    }
    let _ = started.done_rx.await;
    out
}

#[tokio::test]
async fn branch_switch_same_session_id_isolates_memory_jsonl_and_restore() {
    let tmp = TempDir::new("cos_branch_scope");
    let data_dir = tmp.path.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let cfg = AppConfig { provider: ProviderKind::Mock, data_dir: Some(data_dir.clone()), ..AppConfig::default() };
    let engine = ClinicalEngine::new(cfg, provider.clone());
    let cid = engine.create_case("分支串味回归").unwrap().case_id;
    engine.create_branch(&cid, "visit-a").unwrap();
    engine.create_branch(&cid, "visit-b").unwrap();
    let sid = "sess-shared";
    let turns = [("visit-a", "A-only-user"), ("main", "main-only-user"), ("visit-b", "B-only-user")];
    for (branch, user_msg) in turns {
        assert_eq!(run_branch_turn(&engine, &cid, branch, sid, user_msg).await, "done");
    }

    let history = |branch: Option<&str>| -> Vec<String> {
        engine.session_history_snapshot(Some(&cid), branch, sid).into_iter().map(|m| m.content).collect()
    };
    let expected = |user_msg: &str| vec![user_msg.to_string(), "done".to_string()];
    for (branch, user_msg) in turns {
        assert_eq!(history(Some(branch)), expected(user_msg));
    }
    assert_eq!(history(None), expected("main-only-user"));

    let seen = provider.seen_requests.lock().unwrap();
    assert_eq!(seen.len(), 3);
    let text = |i: usize| -> String { seen[i].0.iter().map(|m| m.content.as_str()).collect() };
    assert!(text(1).contains("main-only-user") && !text(1).contains("A-only-user") && !text(1).contains("B-only-user"));
    assert!(text(2).contains("B-only-user") && !text(2).contains("A-only-user") && !text(2).contains("main-only-user"));
    drop(seen);

    let store = TranscriptStore::new(&data_dir);
    let parsed: CaseId = cid.parse().unwrap();
    let path = |b: Option<&str>| store.session_path(Some(parsed), b, sid).unwrap();
    let (pa, pm, pb) = (path(Some("visit-a")), path(Some("main")), path(Some("visit-b")));
    assert_eq!(pm, path(None));
    assert!(pa != pm && pm != pb && pa != pb);
    for (p, own, foreign) in [
        (&pa, "A-only-user", ["main-only-user", "B-only-user"]),
        (&pm, "main-only-user", ["A-only-user", "B-only-user"]),
        (&pb, "B-only-user", ["A-only-user", "main-only-user"]),
    ] {
        let raw = fs::read_to_string(p).unwrap();
        assert!(raw.contains(own) && raw.contains("done"));
        for f in foreign { assert!(!raw.contains(f), "{} 串入 {f}", p.display()); }
    }

    engine.reset_session(None, None, None);
    assert!(history(Some("visit-a")).is_empty() && history(Some("main")).is_empty() && history(Some("visit-b")).is_empty());
    engine.restore_session(Some(&cid), Some("visit-a"), sid).unwrap();
    assert_eq!(history(Some("visit-a")), expected("A-only-user"));
    assert!(history(Some("main")).is_empty() && history(Some("visit-b")).is_empty());
    engine.restore_session(Some(&cid), Some("main"), sid).unwrap();
    assert_eq!(history(Some("main")), expected("main-only-user"));
    assert_eq!(history(None), expected("main-only-user"));
    assert!(history(Some("visit-b")).is_empty());
    engine.restore_session(Some(&cid), Some("visit-b"), sid).unwrap();
    assert_eq!(history(Some("visit-b")), expected("B-only-user"));
    assert_eq!(history(Some("visit-a")), expected("A-only-user"));
}
