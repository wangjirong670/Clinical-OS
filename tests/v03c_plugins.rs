use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use futures::future::BoxFuture;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use clinical_os::config::{AppConfig, ProviderKind};
use clinical_os::ledger::{CaseRepo, CheckStatus, ClinicalKind, ConfirmMergeRequest};
use clinical_os::plugins::PluginRegistry;
use clinical_os::protocol::{ChatMessage, FinishReason, StreamEvent};
use clinical_os::provider::Provider;
use clinical_os::server::{self, AppState};
use clinical_os::source::SourceRoot;
use clinical_os::tools::{CompositeCheckEvaluator, ToolContext, ToolRegistry};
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
    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct RecordingMockProvider {
    recorded_messages: Mutex<Vec<Vec<ChatMessage>>>,
}

impl RecordingMockProvider {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            recorded_messages: Mutex::new(Vec::new()),
        })
    }

    fn recorded(&self) -> Vec<Vec<ChatMessage>> {
        self.recorded_messages.lock().unwrap().clone()
    }
}

impl Provider for RecordingMockProvider {
    fn name(&self) -> &'static str {
        "recording-mock"
    }

    fn stream_chat<'a>(
        &'a self,
        messages: Vec<ChatMessage>,
        tx: mpsc::Sender<StreamEvent>,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.recorded_messages.lock().unwrap().push(messages);
            let _ = tx
                .send(StreamEvent::ContentDelta {
                    text: "ok".to_string(),
                })
                .await;
            let _ = tx
                .send(StreamEvent::Done {
                    finish_reason: FinishReason::Stop,
                })
                .await;
        })
    }
}

async fn spawn_server(state: Arc<AppState>) -> (String, tokio::task::JoinHandle<()>) {
    let app = server::build_router(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), handle)
}

#[test]
fn parses_claude_code_manifests_and_tolerant_skill_frontmatter() {
    let tmp = TempDir::new("v03c_manifest");
    let plugins_dir = tmp.path().join("plugins");

    // Plugin 1: author string, unknown fields ignored, normal skill + missing-name skill + malformed skill
    let p1 = plugins_dir.join("plugin-one");
    fs::create_dir_all(p1.join(".claude-plugin")).unwrap();
    fs::create_dir_all(p1.join("skills/normal-skill")).unwrap();
    fs::create_dir_all(p1.join("skills/dir-fallback")).unwrap();
    fs::create_dir_all(p1.join("skills/no-desc")).unwrap();
    fs::create_dir_all(p1.join("skills/broken-yaml")).unwrap();
    fs::create_dir_all(p1.join("sources")).unwrap();
    fs::write(p1.join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();

    fs::write(
        p1.join(".claude-plugin/plugin.json"),
        r#"{
            "name": "ortho-tcm",
            "version": "1.2.0",
            "description": "中医骨伤与推拿插件",
            "author": "Dr. Zhang",
            "extra_unknown_field": { "ignored": true }
        }"#,
    )
    .unwrap();

    fs::write(
        p1.join("skills/normal-skill/SKILL.md"),
        "---\nname: tuina-protocol\ndescription: \"推拿分期评估与禁忌筛查\"\n---\nFULL_BODY_TUINA_SECRET",
    )
    .unwrap();
    fs::write(
        p1.join("skills/dir-fallback/SKILL.md"),
        "---\ndescription: '无 name 字段回退目录名'\n---\nBODY_FALLBACK",
    )
    .unwrap();
    fs::write(
        p1.join("skills/no-desc/SKILL.md"),
        "---\nname: no-desc-skill\n---\nBODY_NO_DESC",
    )
    .unwrap();
    fs::write(
        p1.join("skills/broken-yaml/SKILL.md"),
        "---\nname: unclosed\ndescription: bad\n# missing closing delimiter",
    )
    .unwrap();

    // Plugin 2: author object form
    let p2 = plugins_dir.join("plugin-two");
    fs::create_dir_all(p2.join(".claude-plugin")).unwrap();
    fs::create_dir_all(p2.join("skills/shared")).unwrap();
    fs::write(
        p2.join(".claude-plugin/plugin.json"),
        r#"{
            "name": "acupuncture-ext",
            "author": { "name": "Dr. Li", "email": "li@example.com" }
        }"#,
    )
    .unwrap();
    fs::write(
        p2.join("skills/shared/SKILL.md"),
        "---\nname: shared-name\ndescription: 针灸工作法\n---\nBODY_ACU",
    )
    .unwrap();

    // Plugin 3: missing name -> skipped cleanly
    let p3 = plugins_dir.join("invalid-plugin");
    fs::create_dir_all(p3.join(".claude-plugin")).unwrap();
    fs::write(p3.join(".claude-plugin/plugin.json"), r#"{"name": "   "}"#).unwrap();

    let reg = PluginRegistry::load(Some(&plugins_dir), true);
    assert_eq!(reg.plugins().len(), 2);

    let ortho = reg.plugins().get("ortho-tcm").unwrap();
    assert_eq!(ortho.manifest.version.as_deref(), Some("1.2.0"));
    assert_eq!(ortho.manifest.author, Some(json!("Dr. Zhang")));
    assert!(ortho.has_sources);
    assert!(ortho.has_mcp);

    let acu = reg.plugins().get("acupuncture-ext").unwrap();
    assert_eq!(
        acu.manifest.author,
        Some(json!({ "name": "Dr. Li", "email": "li@example.com" }))
    );
    assert!(!acu.has_sources);
    assert!(!acu.has_mcp);

    let names = reg.available_qualified_names();
    assert_eq!(
        names,
        vec![
            "acupuncture-ext:shared-name",
            "builtin:plugin-author",
            "ortho-tcm:dir-fallback",
            "ortho-tcm:no-desc-skill",
            "ortho-tcm:tuina-protocol",
        ]
    );

    // Progressive index must contain summaries ONLY, never skill bodies.
    let index = reg.format_skills_index_prompt().unwrap();
    assert!(index.contains("ortho-tcm:tuina-protocol"));
    assert!(index.contains("推拿分期评估与禁忌筛查"));
    assert!(!index.contains("FULL_BODY_TUINA_SECRET"));
    assert!(!index.contains("BODY_ACU"));
}

#[tokio::test]
async fn read_skill_supports_qualified_and_unique_short_names_and_rejects_ambiguity() {
    let tmp = TempDir::new("v03c_read_skill");
    let plugins_dir = tmp.path().join("plugins");

    for (plugin, desc, body) in [
        ("p-alpha", "Alpha 评估", "ALPHA_BODY"),
        ("p-beta", "Beta 评估", "BETA_BODY"),
    ] {
        let dir = plugins_dir.join(plugin);
        fs::create_dir_all(dir.join(".claude-plugin")).unwrap();
        fs::create_dir_all(dir.join("skills/common")).unwrap();
        fs::create_dir_all(dir.join("skills/unique-a")).unwrap();
        fs::write(
            dir.join(".claude-plugin/plugin.json"),
            format!(r#"{{"name":"{plugin}"}}"#),
        )
        .unwrap();
        fs::write(
            dir.join("skills/common/SKILL.md"),
            format!("---\nname: common\ndescription: {desc}\n---\n{body}"),
        )
        .unwrap();
        if plugin == "p-alpha" {
            fs::write(
                dir.join("skills/unique-a/SKILL.md"),
                "---\nname: solo\ndescription: 唯一技能\n---\nSOLO_BODY",
            )
            .unwrap();
        }
    }

    // Empty registry -> read_skill is NOT registered.
    let empty_reg = ToolRegistry::for_context(&ToolContext::default());
    assert!(!empty_reg.contains("read_skill"));

    let plugins = Arc::new(PluginRegistry::load(Some(&plugins_dir), true));
    let ctx = ToolContext {
        plugins,
        ..ToolContext::default()
    };
    let reg = ToolRegistry::for_context(&ctx);
    let tool = reg.get("read_skill").expect("read_skill registered");

    // 1. Qualified name succeeds.
    let out1 = tool.execute(json!({ "name": "p-beta:common" }), &ctx).await;
    assert!(!out1.is_error, "{}", out1.content);
    let v1: Value = serde_json::from_str(&out1.content).unwrap();
    assert_eq!(v1["qualified_name"], "p-beta:common");
    assert!(v1["body"].as_str().unwrap().contains("BETA_BODY"));

    // 2. Globally unique short name succeeds.
    let out2 = tool.execute(json!({ "name": "solo" }), &ctx).await;
    assert!(!out2.is_error, "{}", out2.content);
    let v2: Value = serde_json::from_str(&out2.content).unwrap();
    assert_eq!(v2["qualified_name"], "p-alpha:solo");
    assert!(v2["body"].as_str().unwrap().contains("SOLO_BODY"));

    // 3. Ambiguous short name fails cleanly with candidates.
    let err_amb = tool.execute(json!({ "name": "common" }), &ctx).await;
    assert!(err_amb.is_error);
    assert!(err_amb.content.contains("p-alpha:common"));
    assert!(err_amb.content.contains("p-beta:common"));

    // 4. Unknown name fails listing available skills.
    let err_missing = tool.execute(json!({ "name": "missing" }), &ctx).await;
    assert!(err_missing.is_error);
    assert!(err_missing.content.contains("p-alpha:solo"));
}

#[tokio::test]
async fn session_skills_snapshot_freezes_mid_session_until_reset_and_workspace_status_lists_plugins()
{
    let tmp = TempDir::new("v03c_session_snap");
    let data_dir = tmp.path().join("data");
    let plugins_dir = data_dir.join("plugins");
    let p_dir = plugins_dir.join("ortho");
    fs::create_dir_all(p_dir.join(".claude-plugin")).unwrap();
    fs::create_dir_all(p_dir.join("skills/eval")).unwrap();
    fs::create_dir_all(p_dir.join("sources")).unwrap();
    fs::write(
        p_dir.join(".claude-plugin/plugin.json"),
        r#"{"name":"ortho","version":"0.1.0","description":"骨伤科插件"}"#,
    )
    .unwrap();
    let skill_path = p_dir.join("skills/eval/SKILL.md");
    fs::write(
        &skill_path,
        "---\nname: eval\ndescription: 初版摘要V1\n---\nHIDDEN_SKILL_BODY_NEVER_IN_PREFIX",
    )
    .unwrap();
    fs::write(p_dir.join("sources/book.md"), "正文行1\n").unwrap();

    let provider = RecordingMockProvider::new();
    let cfg = AppConfig {
        provider: ProviderKind::Mock,
        data_dir: Some(data_dir),
        // Intentionally omit explicit plugins_dir to verify default <data_dir>/plugins resolution
        ..AppConfig::default()
    };
    let state = AppState::new(cfg, provider.clone());
    let (base, handle) = spawn_server(state).await;
    let client = reqwest::Client::new();

    // Workspace status exposes plugin summary and plugin source count.
    let ws: Value = client
        .get(format!("{base}/api/workspace/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ws["ok"], true);
    assert_eq!(ws["source_file_count"], 1);
    let plugins_arr = ws["plugins"].as_array().unwrap();
    assert_eq!(plugins_arr.len(), 1);
    assert_eq!(plugins_arr[0]["name"], "ortho");
    assert_eq!(plugins_arr[0]["has_sources"], true);
    assert_eq!(plugins_arr[0]["skills"], json!(["ortho:eval"]));

    // Turn 1: snapshots V1 summary (never body).
    let r1 = client
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "m1", "session_id": "s-plugin", "enable_tools": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let _ = r1.text().await.unwrap();

    // Mutate SKILL.md on disk mid-session -> MUST NOT hot-reload!
    fs::write(
        &skill_path,
        "---\nname: eval\ndescription: 改版摘要V2\n---\nHIDDEN_SKILL_BODY_NEVER_IN_PREFIX",
    )
    .unwrap();

    let r2 = client
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "m2", "session_id": "s-plugin", "enable_tools": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let _ = r2.text().await.unwrap();

    // Reset session -> Turn 3 MUST pick up V2.
    let rst = client
        .post(format!("{base}/api/reset"))
        .json(&json!({ "session_id": "s-plugin" }))
        .send()
        .await
        .unwrap();
    assert_eq!(rst.status(), StatusCode::OK);

    let r3 = client
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "m3", "session_id": "s-plugin", "enable_tools": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::OK);
    let _ = r3.text().await.unwrap();

    let recorded = provider.recorded();
    assert_eq!(recorded.len(), 3);
    let sys1 = &recorded[0][0].content;
    let sys2 = &recorded[1][0].content;
    let sys3 = &recorded[2][0].content;

    assert!(sys1.contains("初版摘要V1"));
    assert!(!sys1.contains("HIDDEN_SKILL_BODY_NEVER_IN_PREFIX"));
    assert!(sys1.contains("read_skill"));
    assert_eq!(sys1, sys2, "mid-session SKILL.md edits must not break prompt cache");
    assert!(sys3.contains("改版摘要V2"));
    assert!(!sys3.contains("初版摘要V1"));

    handle.abort();
}

#[tokio::test]
async fn plugin_sources_end_to_end_verify_quote_pass_and_main_gate_toctou_downgrade_without_source_dir(
) {
    let tmp = TempDir::new("v03c_plugin_sources_e2e");
    let data_dir = tmp.path().join("data");
    let plugins_dir = tmp.path().join("custom-plugins");
    let ortho_dir = plugins_dir.join("ortho-tcm");
    fs::create_dir_all(ortho_dir.join(".claude-plugin")).unwrap();
    fs::create_dir_all(ortho_dir.join("sources/教材")).unwrap();
    fs::write(
        ortho_dir.join(".claude-plugin/plugin.json"),
        r#"{"name":"ortho-tcm","version":"1.0.0"}"#,
    )
    .unwrap();
    let book_path = ortho_dir.join("sources/教材/推拿禁忌.md");
    fs::write(
        &book_path,
        "# 推拿适应证与禁忌证\n脊髓型颈椎病伴明显椎管狭窄者禁用颈椎旋转扳法。\n",
    )
    .unwrap();
    // Binary file in plugin sources/ must be skipped cleanly.
    fs::write(ortho_dir.join("sources/教材/diagram.png"), b"\x89PNG\r\n").unwrap();

    // Case repository + branch setup (Notice: NO --source-dir configured!)
    let cases_dir = data_dir.join("cases");
    fs::create_dir_all(&cases_dir).unwrap();
    let repo_dir = cases_dir.join("case-ortho");
    let repo = CaseRepo::init(&repo_dir).unwrap();
    let case_id_str = repo.case_id().to_string();
    let main0 = repo.main_head_oid().unwrap();
    let branch = repo.create_branch("visit-tuina", main0).unwrap();

    let plugins = Arc::new(PluginRegistry::load(Some(&plugins_dir), true));
    let source_root = SourceRoot::from_mounts(None, plugins.source_mounts().clone())
        .unwrap()
        .expect("plugin sources mounted even without --source-dir");
    let store = TranscriptStore::new(&data_dir);

    let ctx = ToolContext {
        case_repo: Some(repo.clone()),
        branch: Some(branch.clone()),
        source_root: Some(source_root.clone()),
        transcript: Some(store.clone()),
        plugins: Arc::clone(&plugins),
        plugins_dir: None,
        ..ToolContext::default()
    };
    let reg = ToolRegistry::for_context(&ctx);

    // 1. search_source finds plugin:ortho-tcm/教材/推拿禁忌.md
    let search_out = reg
        .get("search_source")
        .unwrap()
        .execute(json!({ "query": "旋转扳法" }), &ctx)
        .await;
    assert!(!search_out.is_error, "{}", search_out.content);
    let search_val: Value = serde_json::from_str(&search_out.content).unwrap();
    assert_eq!(search_val["files_searched"], 1);
    let rel_path = search_val["matches"][0]["rel_path"].as_str().unwrap();
    assert_eq!(rel_path, "plugin:ortho-tcm/教材/推拿禁忌.md");

    // 2. read_source reads lines from plugin namespace
    let read_out = reg
        .get("read_source")
        .unwrap()
        .execute(json!({ "rel_path": rel_path, "start_line": 1, "end_line": 5 }), &ctx)
        .await;
    assert!(!read_out.is_error, "{}", read_out.content);
    let read_val: Value = serde_json::from_str(&read_out.content).unwrap();
    let sha = read_val["sha256"].as_str().unwrap().to_string();

    // 3. write branch note with proposal.claims -> PASS, then verify_quote stays a pure query.
    let w_out = reg
        .get("case_write")
        .unwrap()
        .execute(
            json!({
                "path": "诊疗记录.md",
                "content": "禁用颈椎旋转扳法。\n",
                "commit_message": "记录禁忌",
                "proposal": {
                    "kind": "visit",
                    "occurred_at": "2026-12-16T01:00:00Z",
                    "summary": "推拿禁忌记录",
                    "claims": [{
                        "kind": "verify_quote",
                        "id": "q-tuina",
                        "rel_path": rel_path,
                        "quote": "脊髓型颈椎病伴明显椎管狭窄者禁用颈椎旋转扳法。",
                        "expected_sha256": sha.clone()
                    }]
                }
            }),
            &ctx,
        )
        .await;
    assert!(!w_out.is_error);
    let branch_head_hex = serde_json::from_str::<Value>(&w_out.content).unwrap()["head_oid"]
        .as_str()
        .unwrap()
        .to_string();

    let vq_out = reg
        .get("verify_quote")
        .unwrap()
        .execute(
            json!({
                "rel_path": rel_path,
                "quote": "脊髓型颈椎病伴明显椎管狭窄者禁用颈椎旋转扳法。",
                "expected_sha256": sha
            }),
            &ctx,
        )
        .await;
    assert!(!vq_out.is_error, "{}", vq_out.content);
    let vq_val: Value = serde_json::from_str(&vq_out.content).unwrap();
    assert_eq!(vq_val["status"], "PASS");

    // 4. HTTP /api/sources, /api/sources/context, /preview, and /merge ALL work WITHOUT --source-dir!
    let provider = RecordingMockProvider::new();
    let cfg = AppConfig {
        provider: ProviderKind::Mock,
        data_dir: Some(data_dir.clone()),
        source_dir: None,
        plugins_dir: Some(plugins_dir.clone()),
        ..AppConfig::default()
    };
    let state = AppState::new(cfg, provider);
    let (base, server_handle) = spawn_server(state).await;
    let client = reqwest::Client::new();

    let srcs: Value = client
        .get(format!("{base}/api/sources"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(srcs["configured"], true);
    assert_eq!(srcs["files"].as_array().unwrap().len(), 1);
    assert_eq!(
        srcs["files"][0]["rel_path"],
        "plugin:ortho-tcm/教材/推拿禁忌.md"
    );

    let ctx_resp: Value = client
        .get(format!("{base}/api/sources/context"))
        .query(&[("rel_path", "plugin:ortho-tcm/教材/推拿禁忌.md")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ctx_resp["ok"], true);
    assert_eq!(
        ctx_resp["rel_path"],
        "plugin:ortho-tcm/教材/推拿禁忌.md"
    );

    // Preview with run_verification=true -> PASS
    let prev: Value = client
        .post(format!(
            "{base}/api/cases/{case_id_str}/branches/visit-tuina/preview"
        ))
        .json(&json!({ "run_verification": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(prev["ok"], true);
    assert_eq!(prev["report"]["overall_status"], "PASS");

    // Confirm and merge BEFORE mutating source -> PASS (no acknowledge_unverified needed!)
    let merge_ok = client
        .post(format!(
            "{base}/api/cases/{case_id_str}/branches/visit-tuina/merge"
        ))
        .json(&json!({
            "expected_branch_head": branch_head_hex,
            "expected_main_head": main0.to_string(),
            "kind": "visit",
            "occurred_at": "2026-12-16T01:00:00Z",
            "subject": "插件源验真合入",
            "delete_branch": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(merge_ok.status(), StatusCode::OK);
    let merge_ok_val: Value = merge_ok.json().await.unwrap();
    assert_eq!(merge_ok_val["outcome"]["report"]["overall_status"], "PASS");

    // 5. Now create a second branch, verify_quote -> PASS, then MUTATE plugin source on disk ->
    //    MainGate pre-merge TOCTOU MUST downgrade to UNVERIFIED and block without acknowledgement!
    let current_main = repo.main_head_oid().unwrap();
    let b2 = repo.create_branch("visit-toctou", current_main).unwrap();
    let b2_head = b2
        .commit_changes(
            current_main,
            &[clinical_os::ledger::BranchFileOp::Upsert {
                path: "复诊.md".to_string(),
                content: b"test\n".to_vec(),
            }],
            "复诊草稿",
        )
        .unwrap();

    let ctx2 = ToolContext {
        case_repo: Some(repo.clone()),
        branch: Some(b2),
        source_root: Some(source_root.clone()),
        transcript: Some(store.clone()),
        plugins,
        plugins_dir: None,
        ..ToolContext::default()
    };
    let reg2 = ToolRegistry::for_context(&ctx2);
    let vq2 = reg2
        .get("verify_quote")
        .unwrap()
        .execute(
            json!({
                "rel_path": rel_path,
                "quote": "脊髓型颈椎病伴明显椎管狭窄者禁用颈椎旋转扳法。",
                "expected_sha256": sha
            }),
            &ctx2,
        )
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&vq2.content).unwrap()["status"],
        "PASS"
    );

    let _w2_out = reg2
        .get("case_write")
        .unwrap()
        .execute(
            json!({
                "proposal": {
                    "kind": "visit",
                    "occurred_at": "2026-12-16T01:10:00Z",
                    "summary": "复诊草稿",
                    "claims": [{
                        "kind": "verify_quote",
                        "id": "q-toctou",
                        "rel_path": rel_path,
                        "quote": "脊髓型颈椎病伴明显椎管狭窄者禁用颈椎旋转扳法。",
                        "expected_sha256": sha.clone()
                    }]
                }
            }),
            &ctx2,
        )
        .await;
    assert!(!_w2_out.is_error, "{}", _w2_out.content);

    let gate = repo.main_gate();
    let eval = CompositeCheckEvaluator::new(Some(source_root.clone()));
    let rep_pass = gate
        .run_verification("visit-toctou", b2_head, &eval, Some(&source_root))
        .unwrap();
    assert_eq!(rep_pass.overall_status, CheckStatus::Pass);

    // Mutate plugin source on disk after verification note was written!
    fs::write(
        &book_path,
        "# 推拿适应证与禁忌证\n内容已被外部修改。\n",
    )
    .unwrap();

    let prev_after = gate
        .preview_merge(
            "visit-toctou",
            Some(b2_head),
            None,
            &eval,
            Some(&source_root),
        )
        .unwrap();
    assert_eq!(
        prev_after.verify_report.as_ref().unwrap().overall_status,
        CheckStatus::Unverified
    );

    let blocked_req = ConfirmMergeRequest::new(
        "visit-toctou",
        b2_head,
        current_main,
        ClinicalKind::Visit,
        "2026-12-16T01:10:00Z",
        "tester",
        "sess-tuina-2",
        "篡改后尝试合入",
    );
    let err = gate
        .confirm_and_merge(blocked_req, &eval, Some(&source_root))
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("UNVERIFIED") || msg.contains("黄灯") || msg.contains("acknowledge"),
        "unexpected error: {msg}"
    );
    server_handle.abort();
}
