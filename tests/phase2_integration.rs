use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use encoding_rs::GBK;
use serde_json::{json, Value};

use clinical_os::ledger::{CaseRepo, CheckStatus, ClinicalKind, ConfirmMergeRequest};
use clinical_os::source::decode::decode_source_bytes;
use clinical_os::source::quote::verify_quote;
use clinical_os::source::SourceRoot;
use clinical_os::tools::calc::evaluate_calc_expression;
use clinical_os::tools::date_diff::evaluate_date_diff;
use clinical_os::tools::{CompositeCheckEvaluator, ToolContext, ToolRegistry};
use clinical_os::transcript::{
    load_jsonl_file_bounded, TranscriptRecord, TranscriptStore, MAX_RECORD_BYTES,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("clinical-os-p2-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn encoding_matrix_utf8_bom_gbk_utf16_and_utf32_rejection() {
    let tmp = TempDir::new();

    // 1) UTF-8 + UTF-8 BOM + mixed CRLF/LF
    let mut utf8_bom = vec![0xEF, 0xBB, 0xBF];
    utf8_bom.extend_from_slice("第一行\r\n第二行\n第三行\r\n".as_bytes());
    fs::write(tmp.path().join("utf8_bom.md"), &utf8_bom).unwrap();

    // 2) GBK encoded Chinese text
    let (gbk_bytes, _, had_errors) = GBK.encode("氯吡格雷停药至少5至7天后再行侵入性操作。\n");
    assert!(!had_errors);
    fs::write(tmp.path().join("gbk_guide.txt"), gbk_bytes.as_ref()).unwrap();

    // 3) UTF-16LE with BOM (even bytes)
    let mut utf16le = vec![0xFF, 0xFE];
    for unit in "脊髓型颈椎病".encode_utf16() {
        utf16le.extend_from_slice(&unit.to_le_bytes());
    }
    fs::write(tmp.path().join("utf16_ok.txt"), &utf16le).unwrap();

    // 4) UTF-16LE with odd byte count -> explicit error (never silently drop trailing byte)
    let mut utf16_odd = utf16le.clone();
    utf16_odd.push(0x41);
    assert!(decode_source_bytes(&utf16_odd).is_err());

    // 5) UTF-32LE & UTF-32BE BOM -> explicit error (never mis-decode as UTF-16LE)
    let utf32_le = vec![0xFF, 0xFE, 0x00, 0x00, 0x41, 0x00, 0x00, 0x00];
    let utf32_be = vec![0x00, 0x00, 0xFE, 0xFF, 0x00, 0x00, 0x00, 0x41];
    assert!(decode_source_bytes(&utf32_le).is_err());
    assert!(decode_source_bytes(&utf32_be).is_err());

    let root = SourceRoot::new(tmp.path()).unwrap();
    let r1 = root.read_lines("utf8_bom.md", Some(1), Some(3)).unwrap();
    assert_eq!(r1.lines[0].text, "第一行");
    assert_eq!(r1.lines[2].text, "第三行");

    let r2 = root.read_lines("gbk_guide.txt", None, None).unwrap();
    assert!(r2.lines[0].text.contains("氯吡格雷停药至少5至7天"));

    let r3 = root.read_lines("utf16_ok.txt", None, None).unwrap();
    assert_eq!(r3.lines[0].text, "脊髓型颈椎病");
}

#[test]
fn path_safety_chinese_fullwidth_spaces_dunce_long_path_and_traversal_reject() {
    let tmp = TempDir::new();
    let chinese_name = "中医骨伤科学（第4版） 节选.md";
    fs::write(
        tmp.path().join(chinese_name),
        "神经根型颈椎病牵引治疗需注意体位与力度。\n",
    )
    .unwrap();

    // Create a nested >260 char path on Windows (when OS allows long paths or test dunce::canonicalize).
    let long_sub = format!("{}/{}/{}", "a".repeat(90), "b".repeat(90), "c".repeat(60));
    let long_dir = tmp.path().join(&long_sub);
    let long_rel = format!("{long_sub}/长路径教材.txt");
    let long_created = fs::create_dir_all(&long_dir).is_ok()
        && fs::write(long_dir.join("长路径教材.txt"), "长路径内容。\n").is_ok();

    let root = SourceRoot::new(tmp.path()).unwrap();
    let lines = root.read_lines(chinese_name, None, None).unwrap();
    assert!(lines.lines[0].text.contains("神经根型颈椎病"));

    // Traversal & absolute paths must be hard-rejected.
    assert!(root.resolve_path("../outside.md").is_err());
    assert!(root.resolve_path("sub/../../outside.md").is_err());
    assert!(root.resolve_path("/etc/passwd").is_err());

    if long_created {
        let long_lines = root.read_lines(&long_rel, None, None).unwrap();
        assert_eq!(long_lines.lines[0].text, "长路径内容。");
    }
}

#[test]
fn ultra_thin_quote_normalization_and_no_aggressive_punct_or_fullwidth_folding() {
    let tmp = TempDir::new();
    let mut raw = vec![0xEF, 0xBB, 0xBF];
    raw.extend_from_slice(
        "前言。\r\n氯吡格雷术前\r\n   需停药 5-7   天，\n以免增加出血风险。\r\n结语。\n".as_bytes(),
    );
    let src_path = tmp.path().join("抗血小板指南.md");
    fs::write(&src_path, &raw).unwrap();

    let root = SourceRoot::new(tmp.path()).unwrap();

    // 1) Hard line-breaks + consecutive whitespace + BOM -> PASS with context lines
    let pass = verify_quote(
        &root,
        "抗血小板指南.md",
        "氯吡格雷术前 需停药 5-7 天， 以免增加出血风险。",
        None,
    );
    assert_eq!(pass.status, CheckStatus::Pass);
    assert_eq!(pass.start_line, Some(2));
    assert_eq!(pass.end_line, Some(4));
    assert!(!pass.context_before.is_empty());
    assert!(!pass.context_after.is_empty());

    // 2) Altered comma (fullwidth '，' -> halfwidth ',') or altered hyphen -> FAIL (Tier 2 #21)
    let fail_punct = verify_quote(
        &root,
        "抗血小板指南.md",
        "氯吡格雷术前 需停药 5-7 天, 以免增加出血风险。",
        None,
    );
    assert_eq!(fail_punct.status, CheckStatus::Fail);
    assert!(fail_punct.mismatch_hint.is_some());

    // 3) Altered digit -> FAIL
    let fail_digit = verify_quote(
        &root,
        "抗血小板指南.md",
        "氯吡格雷术前 需停药 3-5 天， 以免增加出血风险。",
        None,
    );
    assert_eq!(fail_digit.status, CheckStatus::Fail);

    // 4) Stale expected_sha256 or deleted file -> UNVERIFIED
    let stale_hash = verify_quote(
        &root,
        "抗血小板指南.md",
        "氯吡格雷术前 需停药 5-7 天， 以免增加出血风险。",
        Some("0000000000000000000000000000000000000000000000000000000000000000"),
    );
    assert_eq!(stale_hash.status, CheckStatus::Unverified);

    let missing = verify_quote(&root, "不存在.md", "任意文本", None);
    assert_eq!(missing.status, CheckStatus::Unverified);
}

#[test]
fn calc_joa_17_point_accuracy_and_error_guards() {
    let joa = evaluate_calc_expression(
        "(3+4+2+2+1+3 - (2+2+1+1+1+2)) / (17 - 9) * 100",
        Some(1),
    )
    .unwrap();
    assert!((joa.value - 75.0).abs() < 1e-9);
    assert_eq!(joa.formatted, "75.0");

    assert!((evaluate_calc_expression("round(2^3 + abs(-4.5), 1)", None).unwrap().value - 12.5).abs() < 1e-9);
    assert!((evaluate_calc_expression("min(10, 3, 7) + max(1, 9)", None).unwrap().value - 12.0).abs() < 1e-9);

    // Division by zero & malformed syntax
    assert!(evaluate_calc_expression("10 / (3 - 3)", None).is_err());
    assert!(evaluate_calc_expression("(3 + 4", None).is_err());
    assert!(evaluate_calc_expression("unknown_fn(1)", None).is_err());
}

#[test]
fn date_diff_clopidogrel_washout_and_warfarin_windows() {
    // Clopidogrel stopped 3 days ago vs 5-7 day washout window -> outside window
    let clop = evaluate_date_diff("2026-12-12", Some("2026-12-15"), None, Some([5, 7])).unwrap();
    assert_eq!(clop.elapsed_days, 3);
    assert_eq!(clop.within_window, Some(false));

    // Clopidogrel stopped 6 days ago -> within 5-7 day washout window
    let clop_ok = evaluate_date_diff("2026-12-09", Some("2026-12-15"), None, Some([5, 7])).unwrap();
    assert_eq!(clop_ok.elapsed_days, 6);
    assert_eq!(clop_ok.within_window, Some(true));

    // Warfarin stopped 365 days ago -> exact elapsed days
    let warf = evaluate_date_diff("2025-12-15", Some("2026-12-15"), Some(90), None).unwrap();
    assert_eq!(warf.elapsed_days, 365);
    assert_eq!(warf.within_window, Some(false));
}

#[tokio::test]
async fn jsonl_crash_recovery_pure_query_claims_snapshot_and_tool_registry_scoping() {
    let tmp = TempDir::new();
    let data_dir = tmp.path().join("data");
    let repo_dir = tmp.path().join("case");
    let source_dir = tmp.path().join("sources");
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(
        source_dir.join("骨伤科规范.md"),
        "氯吡格雷需停药5-7天方可实施小针刀治疗。\n",
    )
    .unwrap();

    // 1) ToolRegistry scoping: scratch mode has NO case_read / case_write; case-only has case_read; branch has case_write.
    let scratch_reg = ToolRegistry::for_context(&ToolContext::default());
    let scratch_names = scratch_reg.names();
    assert!(scratch_names.contains(&"search_source".to_string()));
    assert!(scratch_names.contains(&"calc".to_string()));
    assert!(!scratch_names.contains(&"case_read".to_string()));
    assert!(!scratch_names.contains(&"case_write".to_string()));

    let case_repo = CaseRepo::init(&repo_dir).unwrap();
    let main0 = case_repo.main_head_oid().unwrap();
    let branch = case_repo.create_branch("visit-p2", main0).unwrap();
    let source_root = SourceRoot::new(&source_dir).unwrap();
    let store = TranscriptStore::new(&data_dir);

    let ctx_s1 = ToolContext {
        case_repo: Some(case_repo.clone()),
        branch: Some(branch.clone()),
        source_root: Some(source_root.clone()),
        transcript: Some(store.clone()),
        ..ToolContext::default()
    };
    let branch_reg = ToolRegistry::for_context(&ctx_s1);
    assert!(branch_reg.contains("case_read"));
    assert!(branch_reg.contains("case_write"));
    assert!(!branch_reg.contains("main_gate"));

    // 2) Run tools in sess-1: write branch file + run verify_quote + calc
    let write_out = branch_reg
        .get("case_write")
        .unwrap()
        .execute(
            json!({
                "path": "诊疗记录/初诊.md",
                "content": "患者服用氯吡格雷，停药3天，暂缓小针刀。\n",
                "commit_message": "记录初诊与暂缓小针刀"
            }),
            &ctx_s1,
        )
        .await;
    assert!(!write_out.is_error, "case_write failed: {}", write_out.content);
    let write_json: Value = serde_json::from_str(&write_out.content).unwrap();
    let head_oid = write_json["head_oid"].as_str().unwrap().to_string();

    let vq_out = branch_reg
        .get("verify_quote")
        .unwrap()
        .execute(
            json!({
                "rel_path": "骨伤科规范.md",
                "quote": "氯吡格雷需停药5-7天方可实施小针刀治疗。"
            }),
            &ctx_s1,
        )
        .await;
    assert!(!vq_out.is_error);

    // Pure query tools never write proposal/transcript verification state.
    assert_eq!(branch.load_merge_proposal_draft().unwrap(), None);
    let loaded_before_crash = store
        .load_session(Some(case_repo.case_id()), Some("visit-p2"), "sess-1")
        .unwrap();
    assert_eq!(loaded_before_crash.records.len(), 0);

    let calc_out = branch_reg
        .get("calc")
        .unwrap()
        .execute(
            json!({
                "expression": "(3+4+2+2+1+3 - (2+2+1+1+1+2)) / (17 - 9) * 100",
                "precision": 1
            }),
            &ctx_s1,
        )
        .await;
    assert!(!calc_out.is_error);
    assert_eq!(branch.load_merge_proposal_draft().unwrap(), None);

    // Claims enter only through proposal.claims and are evaluated immediately on save.
    let claims_out = branch_reg
        .get("case_write")
        .unwrap()
        .execute(
            json!({
                "proposal": {
                    "kind": "visit",
                    "occurred_at": "2026-12-15T10:00:00Z",
                    "summary": "初诊记录与用药核对",
                    "claims": [
                        {
                            "kind": "verify_quote",
                            "id": "q-1",
                            "rel_path": "骨伤科规范.md",
                            "quote": "氯吡格雷需停药5-7天方可实施小针刀治疗。"
                        },
                        {
                            "kind": "calc",
                            "id": "c-1",
                            "expression": "(3+4+2+2+1+3 - (2+2+1+1+1+2)) / (17 - 9) * 100",
                            "expected_result": "75.0",
                            "precision": 1
                        }
                    ]
                }
            }),
            &ctx_s1,
        )
        .await;
    assert!(!claims_out.is_error, "case_write claims failed: {}", claims_out.content);
    let claims_json: Value = serde_json::from_str(&claims_out.content).unwrap();
    assert_eq!(claims_json["head_oid"], head_oid);
    assert_eq!(claims_json["proposal"]["declared_at_head"], head_oid);
    assert_eq!(claims_json["claims_report"]["overall_status"], "PASS");
    assert_eq!(claims_json["claims_report"]["pass_count"], 2);
    let draft = branch.load_merge_proposal_draft().unwrap().unwrap();
    assert_eq!(draft.declared_at_head, head_oid);
    assert_eq!(draft.claims.len(), 2);

    // 3) Simulate crash on sess-1 JSONL: append truncated half-line WITHOUT '\n',
    //    plus a corrupt JSON line, plus an oversized >4MiB line on a test file.
    let s1_path = store
        .session_path(Some(case_repo.case_id()), Some("visit-p2"), "sess-1")
        .unwrap();
    fs::create_dir_all(s1_path.parent().unwrap()).unwrap();
    fs::write(&s1_path, b"").unwrap();
    {
        let mut f = OpenOptions::new().append(true).open(&s1_path).unwrap();
        f.write_all(b"{\"type\":\"user_msg\",\"content\":\"half").unwrap();
    }
    // Reopen via TranscriptStore -> must insert '\n' before appending new valid record!
    store
        .append_and_sync(
            Some(case_repo.case_id()),
            Some("visit-p2"),
            "sess-1",
            &TranscriptRecord::UserMsg {
                content: "恢复后的新消息".into(),
                timestamp: "2026-12-15T12:00:00Z".into(),
                attachments: Vec::new(),
            },
        )
        .unwrap();

    let loaded = store
        .load_session(Some(case_repo.case_id()), Some("visit-p2"), "sess-1")
        .unwrap();
    assert_eq!(loaded.parse_errors, 1, "half-line counted once, new line NOT glued");
    assert!(loaded.records.iter().any(|r| matches!(
        r,
        TranscriptRecord::UserMsg { content, .. } if content == "恢复后的新消息"
    )));

    // Oversized line (> MAX_RECORD_BYTES) skipped cleanly without OOM
    let big_path = tmp.path().join("oversized.jsonl");
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&big_path)
            .unwrap();
        let big_line = format!(
            "{{\"type\":\"user_msg\",\"content\":\"{}\",\"timestamp\":\"2026-12-15T00:00:00Z\"}}\n",
            "x".repeat(MAX_RECORD_BYTES + 128)
        );
        f.write_all(big_line.as_bytes()).unwrap();
        f.write_all(
            b"{\"type\":\"user_msg\",\"content\":\"after_big\",\"timestamp\":\"2026-12-15T00:00:01Z\"}\n",
        )
        .unwrap();
    }
    let big_loaded = load_jsonl_file_bounded(&big_path, MAX_RECORD_BYTES).unwrap();
    assert_eq!(big_loaded.parse_errors, 1);
    assert_eq!(big_loaded.records.len(), 1);

    // 4) Legacy transcript record types (check_spec / verify_snapshot) are unknown now:
    //    loaded tolerantly by skipping those lines without crashing or scanning business logic.
    let legacy_path = tmp.path().join("legacy.jsonl");
    fs::write(
        &legacy_path,
        concat!(
            "{\"type\":\"check_spec\",\"branch\":\"visit-p2\",\"head_oid\":\"deadbeef\",\"spec\":{\"kind\":\"calc\",\"id\":\"old\",\"expression\":\"1+1\"},\"recorded_at\":\"2026-12-15T00:00:00Z\"}\n",
            "{\"type\":\"verify_snapshot\",\"branch\":\"visit-p2\",\"head_oid\":\"deadbeef\",\"report\":{},\"timestamp\":\"2026-12-15T00:00:00Z\"}\n",
            "{\"type\":\"user_msg\",\"content\":\"still alive\",\"timestamp\":\"2026-12-15T00:00:01Z\"}\n"
        ),
    )
    .unwrap();
    let legacy_loaded = load_jsonl_file_bounded(&legacy_path, MAX_RECORD_BYTES).unwrap();
    assert_eq!(legacy_loaded.parse_errors, 2);
    assert_eq!(legacy_loaded.records.len(), 1);

    // 5) The gate reads claims only from the branch proposal draft, re-evaluates on live disk,
    //    persists the note, and confirm_and_merge consumes the same snapshot.
    let head_gix: gix::ObjectId = head_oid.parse().unwrap();
    let gate = case_repo.main_gate();
    let eval = CompositeCheckEvaluator::new(Some(SourceRoot::new(&source_dir).unwrap()));
    let report = gate
        .run_verification("visit-p2", head_gix, &eval, Some(&source_dir))
        .unwrap();
    assert_eq!(report.overall_status, CheckStatus::Pass);
    assert_eq!(report.pass_count, 2);

    let outcome = gate
        .confirm_and_merge(
            ConfirmMergeRequest::new(
                "visit-p2",
                head_gix,
                main0,
                ClinicalKind::Visit,
                "2026-12-15",
                "rongyingwjr",
                "sess-1",
                "Phase 2 端到端过账",
            ),
            &eval,
            Some(&source_dir),
        )
        .unwrap();
    assert_eq!(outcome.report.overall_status, CheckStatus::Pass);
}

#[tokio::test]
async fn case_write_rejects_content_without_path_instead_of_silently_dropping() {
    let tmp = TempDir::new();
    let repo = CaseRepo::init(tmp.path().join("case-repo")).unwrap();
    let main_oid = repo.main_head_oid().unwrap();
    let branch = repo.create_branch("visit-guard", main_oid).unwrap();

    let ctx = ToolContext {
        case_repo: Some(repo),
        branch: Some(branch),
        source_root: None,
        transcript: None,
        ..ToolContext::default()
    };
    let reg = ToolRegistry::for_context(&ctx);
    let write_tool = reg.get("case_write").expect("case_write registered");

    let out = write_tool
        .execute(
            json!({
                "action": "upsert",
                "content": "# 随访计划\n不应被静默吞掉的正文",
                "proposal": {
                    "kind": "visit",
                    "occurred_at": "2026-12-15T14:00:00Z",
                    "summary": "随访计划"
                }
            }),
            &ctx,
        )
        .await;
    assert!(
        out.is_error,
        "case_write with content/action but missing path must fail so model self-corrects"
    );
    assert!(out.content.contains("path"));
}
