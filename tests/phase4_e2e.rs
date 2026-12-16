use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use bytes::Bytes;
use futures::stream;
use serde_json::{json, Value};
use tokio::net::TcpListener;

use clinical_os::config::{AppConfig, ProviderKind};
use clinical_os::provider::openai_chat::OpenAiChatProvider;
use clinical_os::provider::Provider;
use clinical_os::server::{self, AppState};

struct TempDir {
    path: std::path::PathBuf,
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

#[derive(Clone)]
struct ScriptedUpstream {
    idx: Arc<AtomicUsize>,
    handlers: Arc<Vec<Box<dyn Fn(Value) -> Response + Send + Sync>>>,
}

fn sse_chunks(chunks: Vec<String>) -> Response {
    let body = stream::iter(
        chunks
            .into_iter()
            .map(|c| Ok::<Bytes, Infallible>(Bytes::from(c))),
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream; charset=utf-8"),
        )
        .body(Body::from_stream(body))
        .unwrap()
}

async fn spawn_upstream(
    handlers: Vec<Box<dyn Fn(Value) -> Response + Send + Sync>>,
) -> String {
    let state = ScriptedUpstream {
        idx: Arc::new(AtomicUsize::new(0)),
        handlers: Arc::new(handlers),
    };
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(|State(st): State<ScriptedUpstream>, axum::Json(body): axum::Json<Value>| async move {
                let i = st.idx.fetch_add(1, Ordering::SeqCst);
                if let Some(h) = st.handlers.get(i) {
                    h(body)
                } else {
                    (StatusCode::INTERNAL_SERVER_ERROR, "unexpected turn").into_response()
                }
            }),
        )
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1")
}

async fn spawn_clinical_server(
    data_dir: std::path::PathBuf,
    source_dir: std::path::PathBuf,
    upstream_url: String,
) -> (String, tokio::task::JoinHandle<()>) {
    let config = AppConfig {
        port: 0,
        provider: ProviderKind::OpenAiChat,
        base_url: upstream_url.clone(),
        model: "test-clinical-model".to_string(),
        api_key_env: "DEEPSEEK_API_KEY".to_string(),
        api_key: None,
        idle_timeout: Duration::from_secs(30),
        data_dir: Some(data_dir),
        source_dir: Some(source_dir),
        ..AppConfig::default()
    };
    let provider: Arc<dyn Provider> = Arc::new(
        OpenAiChatProvider::new(
            upstream_url,
            "test-clinical-model".to_string(),
            None,
            Duration::from_secs(30),
        )
        .unwrap(),
    );
    let state = AppState::new(config, provider);
    let router = server::build_router(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{addr}"), handle)
}

fn tool_call_sse(calls: Vec<(&str, &str, Value)>) -> Response {
    let mut frames = Vec::new();
    for (idx, (id, name, args)) in calls.into_iter().enumerate() {
        let chunk = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": idx,
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": args.to_string()
                        }
                    }]
                }
            }]
        });
        frames.push(format!("data: {chunk}\n\n"));
    }
    frames.push("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n".to_string());
    sse_chunks(frames)
}

#[tokio::test]
async fn phase4_full_http_e2e_green_red_yellow_toctou_correction_and_restart_recovery() {
    let data_dir = TempDir::new("phase4-data");
    let source_dir = TempDir::new("phase4-source");

    let textbook_rel = "中医骨伤科学（节选）.md";
    let textbook_path = source_dir.path().join(textbook_rel);
    fs::write(
        &textbook_path,
        "# 颈椎病与抗血小板洗脱规范\n\n第一行背景说明。\n氯吡格雷用于支架术后抗血小板治疗，择期侵入性小针刀操作前需至少停药 5-7 天洗脱期。\n颈椎 JOA 17 分制改善率公式：(术后评分 - 术前评分) / (17 - 术前评分) * 100%。\n末行随访建议。\n",
    )
    .unwrap();
    let textbook_sha = clinical_os::ledger::compute_file_sha256(&textbook_path).unwrap();

    let upstream_url = spawn_upstream(vec![
        // Chat 1 step 1: write draft + verify_quote + calc + date_diff on visit-01
        Box::new(move |_body| {
            tool_call_sse(vec![
                (
                    "tc_write",
                    "case_write",
                    json!({
                        "ops": [{
                            "action": "upsert",
                            "path": "初诊病历.md",
                            "content": "# 初诊评估\n停氯吡格雷仅 3 天，未满 5-7 天洗脱期，暂缓小针刀。JOA 改善率 75.0%。\n"
                        }],
                        "commit_message": "draft: 初诊评估",
                        "proposal": {
                            "kind": "visit",
                            "occurred_at": "2026-12-15T09:00:00Z",
                            "summary": "初诊评估：拦截未满洗脱期小针刀并记录 JOA 改善率",
                            "claims": [
                                {
                                    "kind": "verify_quote",
                                    "id": "q-1",
                                    "rel_path": textbook_rel,
                                    "quote": "氯吡格雷用于支架术后抗血小板治疗，择期侵入性小针刀操作前需至少停药 5-7 天洗脱期。"
                                },
                                {
                                    "kind": "calc",
                                    "id": "c-1",
                                    "expression": "(3+4+2+2+1+3 - (2+2+1+1+1+2)) / (17 - 9) * 100",
                                    "expected_result": "75.0",
                                    "precision": 1
                                },
                                {
                                    "kind": "date_diff",
                                    "id": "d-1",
                                    "occurred_at": "2026-12-12",
                                    "reference_date": "2026-12-15",
                                    "window_range": [5, 7]
                                }
                            ]
                        }
                    }),
                ),
            ])
        }),
        // Chat 1 step 2: after case_write advances branch HEAD, run deterministic checks bound to NEW branch HEAD!
        Box::new(move |_body| {
            tool_call_sse(vec![
                (
                    "tc_search",
                    "search_source",
                    json!({ "query": "氯吡格雷" }),
                ),
                (
                    "tc_quote",
                    "verify_quote",
                    json!({
                        "rel_path": textbook_rel,
                        "quote": "氯吡格雷用于支架术后抗血小板治疗，择期侵入性小针刀操作前需至少停药 5-7 天洗脱期。"
                    }),
                ),
                (
                    "tc_calc",
                    "calc",
                    json!({
                        "expression": "(3+4+2+2+1+3 - (2+2+1+1+1+2)) / (17 - 9) * 100",
                        "precision": 1
                    }),
                ),
                (
                    "tc_date",
                    "date_diff",
                    json!({
                        "occurred_at": "2026-12-12",
                        "reference_date": "2026-12-15",
                        "window_range": [5, 7]
                    }),
                ),
            ])
        }),
        // Chat 1 step 3: final answer
        Box::new(|_body| {
            sse_chunks(vec![
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"所有确定性工具均已核验通过。\"},\"finish_reason\":null}]}\n\n".to_string(),
                "data: {\"choices\":[{\"delta\":{\"content\":\"已完成初诊记录、原文引证、JOA 改善率 75.0% 及停药 3 天未满洗脱期判定，请审阅过账。\"},\"finish_reason\":null}]}\n\n".to_string(),
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_string(),
            ])
        }),
        // Chat 2 (red-light tampering branch): verify a tampered quote -> FAIL!
        Box::new(move |_body| {
            tool_call_sse(vec![
                (
                    "tc_tamper_write",
                    "case_write",
                    json!({
                        "ops": [{
                            "action": "upsert",
                            "path": "篡改草稿.md",
                            "content": "错误声称停药 1 天即可。\n"
                        }],
                        "commit_message": "draft: tamper test",
                        "proposal": {
                            "kind": "visit",
                            "occurred_at": "2026-12-15T10:00:00Z",
                            "summary": "篡改引文草稿",
                            "claims": [{
                                "kind": "verify_quote",
                                "id": "q-tamper",
                                "rel_path": textbook_rel,
                                "quote": "择期侵入性小针刀操作前仅需停药 1 天洗脱期。"
                            }]
                        }
                    }),
                ),
            ])
        }),
        Box::new(move |_body| {
            tool_call_sse(vec![(
                "tc_tamper_quote",
                "verify_quote",
                json!({
                    "rel_path": textbook_rel,
                    "quote": "择期侵入性小针刀操作前仅需停药 1 天洗脱期。"
                }),
            )])
        }),
        Box::new(|_body| {
            sse_chunks(vec![
                "data: {\"choices\":[{\"delta\":{\"content\":\"已尝试核验引文。\"},\"finish_reason\":null}]}\n\n".to_string(),
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_string(),
            ])
        }),
        // Chat 3 (TOCTOU yellow-light branch): valid quote initially PASS, then source file mutated before merge!
        Box::new(move |_body| {
            tool_call_sse(vec![(
                "tc_y_write",
                "case_write",
                json!({
                    "ops": [{
                        "action": "upsert",
                        "path": "复诊评估.md",
                        "content": "复诊核对指南。\n"
                    }],
                    "commit_message": "draft: toctou test",
                    "proposal": {
                        "kind": "estimate-change",
                        "occurred_at": "2026-12-15T11:00:00Z",
                        "summary": "复诊更新判断",
                        "claims": [{
                            "kind": "verify_quote",
                            "id": "q-yellow",
                            "rel_path": textbook_rel,
                            "quote": "氯吡格雷用于支架术后抗血小板治疗，择期侵入性小针刀操作前需至少停药 5-7 天洗脱期。",
                            "expected_sha256": textbook_sha
                        }]
                    }
                }),
            )])
        }),
        Box::new(move |_body| {
            tool_call_sse(vec![(
                "tc_y_quote",
                "verify_quote",
                json!({
                    "rel_path": textbook_rel,
                    "quote": "氯吡格雷用于支架术后抗血小板治疗，择期侵入性小针刀操作前需至少停药 5-7 天洗脱期。"
                }),
            )])
        }),
        Box::new(|_body| {
            sse_chunks(vec![
                "data: {\"choices\":[{\"delta\":{\"content\":\"复诊草稿已备好。\"},\"finish_reason\":null}]}\n\n".to_string(),
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_string(),
            ])
        }),
    ])
    .await;

    let (base, server_handle) = spawn_clinical_server(
        data_dir.path().to_path_buf(),
        source_dir.path().to_path_buf(),
        upstream_url.clone(),
    )
    .await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. Workspace status + source listing
    let ws: Value = client
        .get(format!("{base}/api/workspace/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ws["source_file_count"], 1);

    // 2. Create case & working branch `visit-01`
    let created_case: Value = client
        .post(format!("{base}/api/cases"))
        .json(&json!({ "name": "张某颈椎病" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let case_id = created_case["case"]["case_id"].as_str().unwrap().to_string();

    let created_br: Value = client
        .post(format!("{base}/api/cases/{case_id}/branches"))
        .json(&json!({ "name": "visit-01" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created_br["branch"]["name"], "visit-01");

    // 3. Run /api/chat on working branch `visit-01`
    let chat_resp = client
        .post(format!("{base}/api/chat"))
        .json(&json!({
            "message": "记录初诊并核验引文、JOA 改善率与停药洗脱期",
            "case_id": case_id,
            "branch": "visit-01",
            "session_id": "sess-e2e-01"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), StatusCode::OK);
    let sse_text = chat_resp.text().await.unwrap();
    assert!(sse_text.contains("tool_call_started"));
    assert!(sse_text.contains("tool_call_result"));
    assert!(sse_text.contains("75.0%"));

    // 4. Preview & verify -> MUST be GREEN PASS with context_excerpt & AI prefilled proposal!
    let preview1: Value = client
        .post(format!("{base}/api/cases/{case_id}/branches/visit-01/preview"))
        .json(&json!({ "run_verification": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(preview1["report"]["overall_status"], "PASS");
    assert_eq!(preview1["report"]["pass_count"], 3);
    assert_eq!(preview1["proposal_draft"]["kind"], "visit");
    let quote_check = preview1["report"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["kind"] == "verify_quote")
        .unwrap();
    assert!(
        quote_check["context_excerpt"]
            .as_str()
            .unwrap()
            .contains("第一行背景说明"),
        "green quote check must expose surrounding original context"
    );

    // 5. Confirm-and-merge GREEN onto `main`
    let merge1_resp = client
        .post(format!("{base}/api/cases/{case_id}/branches/visit-01/merge"))
        .json(&json!({
            "expected_branch_head": preview1["preview"]["branch_head"],
            "expected_main_head": preview1["preview"]["main_head"],
            "kind": "visit",
            "occurred_at": "2026-12-15T09:00:00Z",
            "subject": "初诊评估：拦截未满洗脱期小针刀并记录 JOA 改善率",
            "session_ref": "sess-e2e-01",
            "acknowledge_unverified": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(merge1_resp.status(), StatusCode::OK);
    let merge1: Value = merge1_resp.json().await.unwrap();
    let first_posting_oid = merge1["outcome"]["merge_commit_oid"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(merge1["outcome"]["branch_deleted"], true);

    // 6. Red-light tampering scenario -> MUST hard-block with HTTP 422!
    client
        .post(format!("{base}/api/cases/{case_id}/branches"))
        .json(&json!({ "name": "tamper-01" }))
        .send()
        .await
        .unwrap();
    let _ = client
        .post(format!("{base}/api/chat"))
        .json(&json!({
            "message": "写篡改引文",
            "case_id": case_id,
            "branch": "tamper-01",
            "session_id": "sess-e2e-01"
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let preview_red: Value = client
        .post(format!("{base}/api/cases/{case_id}/branches/tamper-01/preview"))
        .json(&json!({ "run_verification": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(preview_red["report"]["overall_status"], "FAIL");

    let merge_red_resp = client
        .post(format!("{base}/api/cases/{case_id}/branches/tamper-01/merge"))
        .json(&json!({
            "expected_branch_head": preview_red["preview"]["branch_head"],
            "expected_main_head": preview_red["preview"]["main_head"],
            "kind": "visit",
            "occurred_at": "2026-12-15T10:00:00Z",
            "subject": "试图合入红灯草稿",
            "acknowledge_unverified": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(merge_red_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // 7. Yellow-light TOCTOU scenario: preview PASS -> modify source file -> merge refuses silent PASS (428) -> ack=true succeeds!
    client
        .post(format!("{base}/api/cases/{case_id}/branches"))
        .json(&json!({ "name": "yellow-toctou" }))
        .send()
        .await
        .unwrap();
    let _ = client
        .post(format!("{base}/api/chat"))
        .json(&json!({
            "message": "写复诊草稿并验真",
            "case_id": case_id,
            "branch": "yellow-toctou",
            "session_id": "sess-e2e-01"
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let preview_y: Value = client
        .post(format!("{base}/api/cases/{case_id}/branches/yellow-toctou/preview"))
        .json(&json!({ "run_verification": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(preview_y["report"]["overall_status"], "PASS");

    // Mutate source textbook on disk AFTER preview (even keeping the quote text!)
    let mut mutated = fs::read_to_string(&textbook_path).unwrap();
    mutated.push_str("\n额外修订注释。\n");
    fs::write(&textbook_path, mutated).unwrap();

    // Attempt merge without acknowledge_unverified -> MUST downgrade to UNVERIFIED (428), NEVER silent PASS!
    let merge_y_blocked = client
        .post(format!("{base}/api/cases/{case_id}/branches/yellow-toctou/merge"))
        .json(&json!({
            "expected_branch_head": preview_y["preview"]["branch_head"],
            "expected_main_head": preview_y["preview"]["main_head"],
            "kind": "estimate-change",
            "occurred_at": "2026-12-15T11:00:00Z",
            "subject": "复诊更新判断",
            "acknowledge_unverified": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(merge_y_blocked.status(), StatusCode::PRECONDITION_REQUIRED);

    // Acknowledge yellow light explicitly -> succeeds!
    let merge_y_ok = client
        .post(format!("{base}/api/cases/{case_id}/branches/yellow-toctou/merge"))
        .json(&json!({
            "expected_branch_head": preview_y["preview"]["branch_head"],
            "expected_main_head": preview_y["preview"]["main_head"],
            "kind": "estimate-change",
            "occurred_at": "2026-12-15T11:00:00Z",
            "subject": "复诊更新判断（知情确认黄灯）",
            "acknowledge_unverified": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(merge_y_ok.status(), StatusCode::OK);

    // 8. Red-ink correction posting pointing to first_posting_oid -> preserves old commit permanently!
    client
        .post(format!("{base}/api/cases/{case_id}/branches"))
        .json(&json!({ "name": "corr-01" }))
        .send()
        .await
        .unwrap();
    client
        .post(format!("{base}/api/cases/{case_id}/branches/corr-01/files"))
        .json(&json!({
            "path": "初诊病历.md",
            "content": "# 初诊评估（红字更正）\n核对确认为停药 3 天。\n",
            "commit_message": "draft: correction"
        }))
        .send()
        .await
        .unwrap();
    let preview_corr: Value = client
        .post(format!("{base}/api/cases/{case_id}/branches/corr-01/preview"))
        .json(&json!({ "run_verification": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let merge_corr = client
        .post(format!("{base}/api/cases/{case_id}/branches/corr-01/merge"))
        .json(&json!({
            "expected_branch_head": preview_corr["preview"]["branch_head"],
            "expected_main_head": preview_corr["preview"]["main_head"],
            "kind": "correction",
            "occurred_at": "2026-12-15T12:00:00Z",
            "corrects_commit": first_posting_oid,
            "subject": "红字冲正初诊病历措辞",
            "body": "核正初诊表述，旧记录永久保留",
            "acknowledge_unverified": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(merge_corr.status(), StatusCode::OK);

    // 9. Restart server (drop old server handle & spawn fresh AppState on same data_dir/source_dir)
    server_handle.abort();
    let (base2, server_handle2) = spawn_clinical_server(
        data_dir.path().to_path_buf(),
        source_dir.path().to_path_buf(),
        upstream_url,
    )
    .await;

    let detail_after_restart: Value = client
        .get(format!("{base2}/api/cases/{case_id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let main_history = detail_after_restart["case"]["main_history"]
        .as_array()
        .unwrap();
    // 3 postings (correction -> estimate-change -> visit) + 1 initial baseline = 4 commits on main first-parent chain
    assert_eq!(main_history.len(), 4);
    assert_eq!(main_history[0]["trailers"]["kind"], "correction");
    assert_eq!(
        main_history[0]["trailers"]["corrects_commit"],
        first_posting_oid
    );
    assert!(
        main_history.iter().any(|c| c["commit_oid"] == first_posting_oid),
        "original corrected commit must remain permanently on main"
    );

    // Verify out-of-repo JSONL session fully recovered after restart
    let sessions: Value = client
        .get(format!("{base2}/api/sessions?case_id={case_id}&branch=visit-01"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s == "sess-e2e-01"));

    let restored: Value = client
        .post(format!("{base2}/api/sessions/sess-e2e-01/restore?case_id={case_id}&branch=visit-01"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(restored["parse_errors"], 0);
    assert!(restored["records"].as_array().unwrap().len() >= 10);

    server_handle2.abort();
}

#[tokio::test]
async fn phase1_claims_no_folding_and_staleness_after_head_advance_e2e() {
    let data_dir = TempDir::new("p1e-data");
    let source_dir = TempDir::new("p1e-source");

    let a_rel = "A.md";
    let good_quote = "氯吡格雷用于支架术后抗血小板治疗，择期侵入性小针刀操作前需至少停药 5-7 天洗脱期。";
    fs::write(source_dir.path().join(a_rel), format!("{good_quote}\n")).unwrap();

    let upstream_url = spawn_upstream(vec![
        // Branch 1: same-source claims hold one FAIL and one PASS; the later PASS must not swallow FAIL.
        Box::new(move |_body| {
            tool_call_sse(vec![(
                "fp_write",
                "case_write",
                json!({
                    "path": "fail-pass.md",
                    "content": "同源一错一对 claims。\n",
                    "commit_message": "draft: same-source fail and pass claims",
                    "proposal": {
                        "kind": "visit",
                        "occurred_at": "2026-12-15T09:00:00Z",
                        "summary": "同源一错一对 claims",
                        "claims": [
                            {
                                "kind": "verify_quote",
                                "id": "q-bad",
                                "rel_path": a_rel,
                                "quote": "手滑漏字引文"
                            },
                            {
                                "kind": "verify_quote",
                                "id": "q-good",
                                "rel_path": a_rel,
                                "quote": good_quote
                            }
                        ]
                    }
                }),
            )])
        }),
        Box::new(|_body| {
            sse_chunks(vec![
                "data: {\"choices\":[{\"delta\":{\"content\":\"已写入并即时校验 claims。\"},\"finish_reason\":null}]}\n\n".to_string(),
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_string(),
            ])
        }),
        // Branch 2: case_write declares claims, then case_edit advances HEAD without refreshing them.
        Box::new(move |_body| {
            tool_call_sse(vec![(
                "stale_write",
                "case_write",
                json!({
                    "path": "stale.md",
                    "content": "初诊草稿\n",
                    "commit_message": "draft: declare claims at first head",
                    "proposal": {
                        "kind": "visit",
                        "occurred_at": "2026-12-15T09:10:00Z",
                        "summary": "claims 快照声明",
                        "claims": [{
                            "kind": "verify_quote",
                            "id": "q-stale-good",
                            "rel_path": a_rel,
                            "quote": good_quote
                        }]
                    }
                }),
            )])
        }),
        Box::new(move |_body| {
            tool_call_sse(vec![(
                "stale_edit",
                "case_edit",
                json!({
                    "path": "stale.md",
                    "old_string": "初诊草稿",
                    "new_string": "初诊草稿（已编辑）",
                    "commit_message": "draft: advance HEAD without refreshing claims"
                }),
            )])
        }),
        Box::new(|_body| {
            sse_chunks(vec![
                "data: {\"choices\":[{\"delta\":{\"content\":\"已推进 HEAD，但未刷新 claims。\"},\"finish_reason\":null}]}\n\n".to_string(),
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_string(),
            ])
        }),
        // Branch 2 refresh: proposal-only case_write refreshes claims at the new HEAD.
        Box::new(move |_body| {
            tool_call_sse(vec![(
                "refresh_claims",
                "case_write",
                json!({
                    "proposal": {
                        "kind": "visit",
                        "occurred_at": "2026-12-15T09:10:00Z",
                        "summary": "claims 快照刷新",
                        "claims": [{
                            "kind": "verify_quote",
                            "id": "q-refreshed",
                            "rel_path": a_rel,
                            "quote": good_quote
                        }]
                    }
                }),
            )])
        }),
        Box::new(|_body| {
            sse_chunks(vec![
                "data: {\"choices\":[{\"delta\":{\"content\":\"已在新 HEAD 刷新 claims 快照。\"},\"finish_reason\":null}]}\n\n".to_string(),
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_string(),
            ])
        }),
        // Branch 3: a stale snapshot that still contains a FAIL must remain a hard red block.
        Box::new(move |_body| {
            tool_call_sse(vec![(
                "stale_fail_write",
                "case_write",
                json!({
                    "path": "stale-fail.md",
                    "content": "待修正。\n",
                    "commit_message": "draft: stale fail claims",
                    "proposal": {
                        "kind": "visit",
                        "occurred_at": "2026-12-15T09:20:00Z",
                        "summary": "陈旧快照仍含 FAIL",
                        "claims": [{
                            "kind": "verify_quote",
                            "id": "q-stale-bad",
                            "rel_path": a_rel,
                            "quote": "不存在的假引文"
                        }]
                    }
                }),
            )])
        }),
        Box::new(move |_body| {
            tool_call_sse(vec![(
                "advance_with_write",
                "case_write",
                json!({
                    "path": "stale-fail.md",
                    "content": "已改写但未刷新 claims。\n",
                    "commit_message": "draft: advance HEAD via case_write"
                }),
            )])
        }),
        Box::new(|_body| {
            sse_chunks(vec![
                "data: {\"choices\":[{\"delta\":{\"content\":\"已推进 HEAD，旧 claims 仍在。\"},\"finish_reason\":null}]}\n\n".to_string(),
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_string(),
            ])
        }),
    ])
    .await;

    let (base, server_handle) = spawn_clinical_server(
        data_dir.path().to_path_buf(),
        source_dir.path().to_path_buf(),
        upstream_url,
    )
    .await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let created_case: Value = client
        .post(format!("{base}/api/cases"))
        .json(&json!({ "name": "claims快照与不过期失效" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let case_id = created_case["case"]["case_id"].as_str().unwrap().to_string();

    let run_chat = |branch: &str, session: &str| {
        let client = &client;
        let base = &base;
        let case_id = &case_id;
        let body = json!({
            "message": "按脚本执行 claims 写入与病历编辑",
            "case_id": case_id,
            "branch": branch,
            "session_id": session
        });
        async move {
            client
                .post(format!("{base}/api/chat"))
                .json(&body)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        }
    };

    // ---------------- Branch 1: FAIL must never be swallowed by same-source PASS ----------------
    client
        .post(format!("{base}/api/cases/{case_id}/branches"))
        .json(&json!({ "name": "visit-fail-pass" }))
        .send()
        .await
        .unwrap();
    let chat_fp = run_chat("visit-fail-pass", "sess-fail-pass").await;
    assert!(chat_fp.contains("tool_call_result"));

    let prev_fp: Value = client
        .post(format!("{base}/api/cases/{case_id}/branches/visit-fail-pass/preview"))
        .json(&json!({ "run_verification": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(prev_fp["report"]["overall_status"], "FAIL");
    assert_eq!(prev_fp["report"]["fail_count"], 1);
    assert_eq!(prev_fp["report"]["pass_count"], 1);
    assert_eq!(prev_fp["report"]["results"].as_array().unwrap().len(), 2);
    assert_eq!(prev_fp["report"]["results"][0]["spec_id"], "q-bad");
    assert_eq!(prev_fp["report"]["results"][0]["status"], "FAIL");
    assert_eq!(prev_fp["report"]["results"][1]["spec_id"], "q-good");
    assert_eq!(prev_fp["report"]["results"][1]["status"], "PASS");

    let merge_fp = client
        .post(format!("{base}/api/cases/{case_id}/branches/visit-fail-pass/merge"))
        .json(&json!({
            "expected_branch_head": prev_fp["preview"]["branch_head"],
            "expected_main_head": prev_fp["preview"]["main_head"],
            "kind": "visit",
            "occurred_at": "2026-12-15T09:00:00Z",
            "subject": "同源 PASS 不得吞没 FAIL",
            "acknowledge_unverified": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(merge_fp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // ---------------- Branch 2: case_edit advances HEAD, old claims snapshot becomes stale ----------------
    client
        .post(format!("{base}/api/cases/{case_id}/branches"))
        .json(&json!({ "name": "visit-stale" }))
        .send()
        .await
        .unwrap();
    let chat_stale = run_chat("visit-stale", "sess-stale").await;
    assert!(chat_stale.contains("tool_call_result"));

    let prev_stale: Value = client
        .post(format!("{base}/api/cases/{case_id}/branches/visit-stale/preview"))
        .json(&json!({ "run_verification": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(prev_stale["report"]["overall_status"], "UNVERIFIED");
    assert_eq!(prev_stale["report"]["claims_stale"], true);
    assert_eq!(prev_stale["report"]["pass_count"], 1);
    assert_eq!(prev_stale["report"]["fail_count"], 0);
    assert_eq!(prev_stale["report"]["results"].as_array().unwrap().len(), 1);
    assert_eq!(prev_stale["report"]["results"][0]["status"], "PASS");

    let mut stale_heads = json!({
        "expected_branch_head": prev_stale["preview"]["branch_head"],
        "expected_main_head": prev_stale["preview"]["main_head"],
        "kind": "visit",
        "occurred_at": "2026-12-15T09:10:00Z",
        "subject": "旧 claims 快照过期"
    });
    stale_heads["acknowledge_unverified"] = json!(false);
    let merge_stale = client
        .post(format!("{base}/api/cases/{case_id}/branches/visit-stale/merge"))
        .json(&stale_heads)
        .send()
        .await
        .unwrap();
    assert_eq!(merge_stale.status(), StatusCode::PRECONDITION_REQUIRED);

    // Refresh claims on the new HEAD via proposal-only case_write -> PASS, merge proceeds.
    let chat_refresh = run_chat("visit-stale", "sess-stale-refresh").await;
    assert!(chat_refresh.contains("tool_call_result"));
    let prev_fresh: Value = client
        .post(format!("{base}/api/cases/{case_id}/branches/visit-stale/preview"))
        .json(&json!({ "run_verification": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(prev_fresh["report"]["overall_status"], "PASS");
    assert_eq!(prev_fresh["report"]["claims_stale"], false);
    assert_eq!(prev_fresh["report"]["pass_count"], 1);

    let merge_fresh = client
        .post(format!("{base}/api/cases/{case_id}/branches/visit-stale/merge"))
        .json(&json!({
            "expected_branch_head": prev_fresh["preview"]["branch_head"],
            "expected_main_head": prev_fresh["preview"]["main_head"],
            "kind": "visit",
            "occurred_at": "2026-12-15T09:10:00Z",
            "subject": "刷新 claims 后过账",
            "acknowledge_unverified": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(merge_fresh.status(), StatusCode::OK);

    // ---------------- Branch 3: case_write advances HEAD; stale FAIL still hard-blocks ----------------
    client
        .post(format!("{base}/api/cases/{case_id}/branches"))
        .json(&json!({ "name": "visit-stale-fail" }))
        .send()
        .await
        .unwrap();
    let chat_sf = run_chat("visit-stale-fail", "sess-stale-fail").await;
    assert!(chat_sf.contains("tool_call_result"));

    let prev_sf: Value = client
        .post(format!("{base}/api/cases/{case_id}/branches/visit-stale-fail/preview"))
        .json(&json!({ "run_verification": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(prev_sf["report"]["overall_status"], "FAIL");
    assert_eq!(prev_sf["report"]["claims_stale"], true);
    assert_eq!(prev_sf["report"]["fail_count"], 1);
    assert_eq!(prev_sf["report"]["pass_count"], 0);

    let merge_sf = client
        .post(format!("{base}/api/cases/{case_id}/branches/visit-stale-fail/merge"))
        .json(&json!({
            "expected_branch_head": prev_sf["preview"]["branch_head"],
            "expected_main_head": prev_sf["preview"]["main_head"],
            "kind": "visit",
            "occurred_at": "2026-12-15T09:20:00Z",
            "subject": "陈旧快照中的 FAIL 仍须硬阻断",
            "acknowledge_unverified": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(merge_sf.status(), StatusCode::UNPROCESSABLE_ENTITY);

    server_handle.abort();
}
