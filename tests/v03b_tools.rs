use std::fs;
use std::path::PathBuf;

use clinical_os::api::build_thin_runtime_system_prompt_with_plugins;
use clinical_os::ledger::{CaseRepo, ClinicalKind};
use clinical_os::source::{SourceRoot, READ_SOURCE_MAX_BYTES, READ_SOURCE_MAX_LINES};
use clinical_os::tools::{ToolContext, ToolRegistry};
use serde_json::{json, Value};

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("clinical_os_{tag}_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&p).unwrap();
    p
}

/// `ToolOutput::err` wraps the message in `{"error": "..."}`; unwrap it for exact-message assertions.
fn tool_error_text(out: &clinical_os::tools::ToolOutput) -> String {
    let v: Value = serde_json::from_str(&out.content).unwrap();
    v["error"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn read_source_paginates_by_lines_and_bytes_and_handles_long_single_line() {
    let dir = temp_dir("read_source_bounds");

    // 1. 450-line file -> truncated at 200 lines, pages stitch seamlessly
    let long_lines: Vec<String> = (1..=450).map(|i| format!("第{i}行临床规范条文")).collect();
    fs::write(dir.join("long_450.md"), long_lines.join("\n")).unwrap();

    // 2. 40 lines x ~1 KiB each -> truncated by 24 KiB byte cap before 200 lines
    let wide_line = "证".repeat(340); // ~1020 UTF-8 bytes
    let wide_lines: Vec<String> = (1..=40).map(|i| format!("{i:02}:{wide_line}")).collect();
    fs::write(dir.join("wide_bytes.txt"), wide_lines.join("\n")).unwrap();

    // 3. Single gigantic line > 24 KiB -> still returns first line instead of empty deadlock
    let giant_line = "X".repeat(READ_SOURCE_MAX_BYTES + 2048);
    fs::write(dir.join("giant_single.txt"), format!("{giant_line}\nsecond")).unwrap();

    // 4. Short file -> not truncated, no hint
    fs::write(dir.join("short.md"), "行1\n行2").unwrap();

    let source_root = SourceRoot::new(&dir).unwrap();
    let ctx = ToolContext {
        source_root: Some(source_root),
        ..ToolContext::default()
    };
    let reg = ToolRegistry::for_context(&ctx);
    let read_tool = reg.get("read_source").unwrap();

    // Short file check
    let short_out = read_tool
        .execute(json!({ "rel_path": "short.md" }), &ctx)
        .await;
    assert!(!short_out.is_error);
    let short_val: Value = serde_json::from_str(&short_out.content).unwrap();
    assert_eq!(short_val["truncated"], false);
    assert!(short_val.get("hint").is_none());
    assert_eq!(short_val["lines"].as_array().unwrap().len(), 2);

    // 450-line pagination check
    let mut collected = Vec::new();
    let mut next_start = 1usize;
    let mut pages = 0usize;
    loop {
        pages += 1;
        let out = read_tool
            .execute(
                json!({ "rel_path": "long_450.md", "start_line": next_start }),
                &ctx,
            )
            .await;
        assert!(!out.is_error);
        let v: Value = serde_json::from_str(&out.content).unwrap();
        let lines = v["lines"].as_array().unwrap();
        assert!(lines.len() <= READ_SOURCE_MAX_LINES);
        for item in lines {
            collected.push(item["text"].as_str().unwrap().to_string());
        }
        if v["truncated"] == false {
            assert!(v.get("hint").is_none());
            assert_eq!(v["end_line"], 450);
            break;
        }
        let end_line = v["end_line"].as_u64().unwrap() as usize;
        let hint = v["hint"].as_str().unwrap();
        assert!(hint.contains("450"));
        assert!(hint.contains(&format!("start_line={}", end_line + 1)));
        next_start = end_line + 1;
    }
    assert_eq!(pages, 3);
    assert_eq!(collected, long_lines);

    // Byte-cap truncation check
    let wide_out = read_tool
        .execute(json!({ "rel_path": "wide_bytes.txt" }), &ctx)
        .await;
    let wide_val: Value = serde_json::from_str(&wide_out.content).unwrap();
    assert_eq!(wide_val["truncated"], true);
    assert!(wide_val["lines"].as_array().unwrap().len() < 40);
    assert!(wide_val["hint"].as_str().unwrap().contains("start_line="));

    // Giant single line still returns line 1
    let giant_out = read_tool
        .execute(json!({ "rel_path": "giant_single.txt" }), &ctx)
        .await;
    let giant_val: Value = serde_json::from_str(&giant_out.content).unwrap();
    assert_eq!(giant_val["lines"].as_array().unwrap().len(), 1);
    assert_eq!(giant_val["end_line"], 1);
    assert_eq!(giant_val["truncated"], true);
    assert!(giant_val["hint"].as_str().unwrap().contains("start_line=2"));

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn read_source_keeps_failing_on_prefixed_paths_and_appends_contract_hint() {
    let dir = temp_dir("read_source_prefix_hint");
    fs::write(dir.join("foo.md"), "唯一正文 FOO_MARKER\n第二行\n").unwrap();

    let source_root = SourceRoot::new(&dir).unwrap();
    let ctx = ToolContext {
        source_root: Some(source_root),
        ..ToolContext::default()
    };
    let reg = ToolRegistry::for_context(&ctx);
    let read_tool = reg.get("read_source").unwrap();

    // Sanity: the real relative path succeeds, so the prefixed forms below are not failing for lack of a file.
    let ok_out = read_tool
        .execute(json!({ "rel_path": "foo.md" }), &ctx)
        .await;
    assert!(!ok_out.is_error);
    assert!(ok_out.content.contains("FOO_MARKER"));

    const PRIMARY_HINT: &str = "（主只读真源无需 primary: 前缀，请直接传相对路径 \"foo.md\"）";

    // 1. `primary:foo.md` still errors (no auto-strip/retry), keeps the original error prefix + path, and appends the hint.
    let primary_out = read_tool
        .execute(json!({ "rel_path": "primary:foo.md" }), &ctx)
        .await;
    assert!(primary_out.is_error);
    let primary_msg = tool_error_text(&primary_out);
    assert!(primary_msg.starts_with("read_source 读取失败: "));
    assert!(primary_msg.contains("primary:foo.md"));
    assert!(primary_msg.ends_with(PRIMARY_HINT));
    assert!(
        !primary_msg.contains("FOO_MARKER"),
        "must not auto-strip the prefix and read the file"
    );

    // 2. `@primary:foo.md` gets the primary hint, not the generic leading-'@' hint.
    let at_primary_out = read_tool
        .execute(json!({ "rel_path": "@primary:foo.md" }), &ctx)
        .await;
    assert!(at_primary_out.is_error);
    let at_primary_msg = tool_error_text(&at_primary_out);
    assert!(at_primary_msg.starts_with("read_source 读取失败: "));
    assert!(at_primary_msg.contains("@primary:foo.md"));
    assert!(at_primary_msg.ends_with(PRIMARY_HINT));
    assert!(!at_primary_msg.contains("rel_path 无需前导"));
    assert!(!at_primary_msg.contains("FOO_MARKER"));

    // 3. `@foo.md` still errors and gets only the generic leading-'@' contract hint.
    let at_out = read_tool
        .execute(json!({ "rel_path": "@foo.md" }), &ctx)
        .await;
    assert!(at_out.is_error);
    let at_msg = tool_error_text(&at_out);
    assert!(at_msg.starts_with("read_source 读取失败: "));
    assert!(at_msg.contains("@foo.md"));
    assert!(at_msg.ends_with("（rel_path 无需前导 '@'）"));
    assert!(!at_msg.contains("FOO_MARKER"));

    // 4. Nested values echo the remainder with only the prefix removed in the hint.
    let nested_out = read_tool
        .execute(json!({ "rel_path": "primary:sub/bar.md" }), &ctx)
        .await;
    assert!(nested_out.is_error);
    let nested_msg = tool_error_text(&nested_out);
    assert!(
        nested_msg.ends_with("（主只读真源无需 primary: 前缀，请直接传相对路径 \"sub/bar.md\"）")
    );

    // 5. Unrelated missing paths keep the plain error without any prefix hint.
    let missing_out = read_tool
        .execute(json!({ "rel_path": "missing.md" }), &ctx)
        .await;
    assert!(missing_out.is_error);
    let missing_msg = tool_error_text(&missing_out);
    assert!(missing_msg.starts_with("read_source 读取失败: "));
    assert!(missing_msg.contains("missing.md"));
    assert!(!missing_msg.contains("无需"));

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn case_read_keeps_failing_on_prefixed_paths_and_appends_contract_hint() {
    let dir = temp_dir("case_read_prefix_hint");
    let repo = CaseRepo::init(&dir).unwrap();
    let main0 = repo.main_head_oid().unwrap();
    let branch = repo.create_branch("visit-hint", main0).unwrap();

    let ctx = ToolContext {
        case_repo: Some(repo),
        branch: Some(branch),
        ..ToolContext::default()
    };
    let reg = ToolRegistry::for_context(&ctx);
    let write_tool = reg.get("case_write").unwrap();
    let read_tool = reg.get("case_read").unwrap();

    let w_out = write_tool
        .execute(
            json!({
                "ops": [{ "action": "upsert", "path": "note.md", "content": "唯一正文 NOTE_MARKER\n" }],
                "commit_message": "seed note"
            }),
            &ctx,
        )
        .await;
    assert!(!w_out.is_error, "seed note failed: {}", w_out.content);

    // Sanity: the bare relative path succeeds on the current working branch.
    let ok_out = read_tool
        .execute(json!({ "action": "read_file", "path": "note.md" }), &ctx)
        .await;
    assert!(!ok_out.is_error);
    assert!(ok_out.content.contains("NOTE_MARKER"));

    const HINT: &str = "（case_read 的 path 无需 case: 或 '@' 前缀）";

    // 1. `@note.md` is a valid repo-relative path shape -> reaches the not-found branch: still errors + hint.
    let at_out = read_tool
        .execute(json!({ "action": "read_file", "path": "@note.md" }), &ctx)
        .await;
    assert!(at_out.is_error);
    let at_msg = tool_error_text(&at_out);
    assert!(at_msg.contains("文件 '@note.md' 不存在"));
    assert!(at_msg.ends_with(HINT));
    assert!(!at_msg.contains("NOTE_MARKER"));

    // 2. `case:note.md` is rejected by repo path validation -> read-error branch keeps original path/error + hint.
    let case_out = read_tool
        .execute(
            json!({ "action": "read_file", "path": "case:note.md" }),
            &ctx,
        )
        .await;
    assert!(case_out.is_error);
    let case_msg = tool_error_text(&case_out);
    assert!(case_msg.starts_with("读取文件 'case:note.md' 失败: "));
    assert!(case_msg.ends_with(HINT));
    assert!(!case_msg.contains("NOTE_MARKER"));

    // 3. `@case:note.md` -> same read-error branch with the original path preserved.
    let at_case_out = read_tool
        .execute(
            json!({ "action": "read_file", "path": "@case:note.md" }),
            &ctx,
        )
        .await;
    assert!(at_case_out.is_error);
    let at_case_msg = tool_error_text(&at_case_out);
    assert!(at_case_msg.starts_with("读取文件 '@case:note.md' 失败: "));
    assert!(at_case_msg.ends_with(HINT));
    assert!(!at_case_msg.contains("NOTE_MARKER"));

    // 4. Explicit target=main behaves the same.
    let main_out = read_tool
        .execute(
            json!({ "action": "read_file", "target": "main", "path": "@case:note.md" }),
            &ctx,
        )
        .await;
    assert!(main_out.is_error);
    let main_msg = tool_error_text(&main_out);
    assert!(main_msg.starts_with("读取文件 '@case:note.md' 失败: "));
    assert!(main_msg.ends_with(HINT));

    // 5. Unrelated argument errors keep their old message without the prefix hint.
    let missing_path = read_tool
        .execute(json!({ "action": "read_file" }), &ctx)
        .await;
    assert!(missing_path.is_error);
    let missing_path_msg = tool_error_text(&missing_path);
    assert!(missing_path_msg.contains("read_file 需要提供 path 参数"));
    assert!(!missing_path_msg.contains("无需"));

    let bad_oid = read_tool
        .execute(
            json!({
                "action": "read_file",
                "path": "case:note.md",
                "commit_oid": "not-a-sha"
            }),
            &ctx,
        )
        .await;
    assert!(bad_oid.is_error);
    let bad_oid_msg = tool_error_text(&bad_oid);
    assert!(bad_oid_msg.contains("commit_oid 非法"));
    assert!(!bad_oid_msg.contains("无需"));

    // 6. A plain missing relative path keeps the old not-found message with no hint.
    let plain_missing = read_tool
        .execute(json!({ "action": "read_file", "path": "missing.md" }), &ctx)
        .await;
    assert!(plain_missing.is_error);
    let plain_missing_msg = tool_error_text(&plain_missing);
    assert!(plain_missing_msg.contains("文件 'missing.md' 不存在"));
    assert!(!plain_missing_msg.contains("无需"));

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn search_source_caps_total_bytes_and_emits_explicit_hint() {
    let dir = temp_dir("search_source_bounds");

    // 50 matching lines, each ~900 bytes -> hits 24 KiB cap before max_matches=100
    let pad = "药".repeat(280);
    let content: String = (1..=50)
        .map(|i| format!("第{i}条 关键检索词 {pad}"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(dir.join("thick_guide.md"), content).unwrap();
    fs::write(dir.join("small.md"), "仅此一行含有 稀缺词。").unwrap();

    let source_root = SourceRoot::new(&dir).unwrap();
    let ctx = ToolContext {
        source_root: Some(source_root),
        ..ToolContext::default()
    };
    let reg = ToolRegistry::for_context(&ctx);
    let search_tool = reg.get("search_source").unwrap();

    let capped_out = search_tool
        .execute(
            json!({ "query": "关键检索词", "max_matches": 100 }),
            &ctx,
        )
        .await;
    assert!(!capped_out.is_error);
    let capped_val: Value = serde_json::from_str(&capped_out.content).unwrap();
    assert_eq!(capped_val["truncated"], true);
    let returned = capped_val["matches"].as_array().unwrap().len();
    assert!(returned > 0 && returned < 50);
    let hint = capped_val["hint"].as_str().unwrap();
    assert!(hint.contains("rel_path"));

    let small_out = search_tool
        .execute(json!({ "query": "稀缺词" }), &ctx)
        .await;
    let small_val: Value = serde_json::from_str(&small_out.content).unwrap();
    assert_eq!(small_val["truncated"], false);
    assert!(small_val.get("hint").is_none());

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn case_read_supports_bounded_pagination_and_keeps_short_files_compatible() {
    let dir = temp_dir("case_read_bounds");
    let repo = CaseRepo::init(&dir).unwrap();
    let main0 = repo.main_head_oid().unwrap();
    let branch = repo.create_branch("visit-bounds", main0).unwrap();

    let short_text = "主诉：头痛 3 天。\n既往史：无特殊。\n";
    let long_lines: Vec<String> = (1..=650).map(|i| format!("病程第{i}行记录")).collect();
    let long_text = long_lines.join("\n");

    let ctx = ToolContext {
        case_repo: Some(repo),
        branch: Some(branch),
        ..ToolContext::default()
    };
    let reg = ToolRegistry::for_context(&ctx);
    let write_tool = reg.get("case_write").unwrap();
    let read_tool = reg.get("case_read").unwrap();

    let w1 = write_tool
        .execute(
            json!({
                "ops": [
                    { "action": "upsert", "path": "short.md", "content": short_text },
                    { "action": "upsert", "path": "long.md", "content": long_text }
                ],
                "commit_message": "seed short and long notes"
            }),
            &ctx,
        )
        .await;
    assert!(!w1.is_error);

    // Short file keeps exact verbatim content & truncated=false
    let r_short = read_tool
        .execute(json!({ "action": "read_file", "path": "short.md" }), &ctx)
        .await;
    assert!(!r_short.is_error);
    let v_short: Value = serde_json::from_str(&r_short.content).unwrap();
    assert_eq!(v_short["path"], "short.md");
    assert_eq!(v_short["content"], short_text);
    assert_eq!(v_short["total_lines"], 2);
    assert_eq!(v_short["start_line"], 1);
    assert_eq!(v_short["end_line"], 2);
    assert_eq!(v_short["truncated"], false);
    assert!(v_short["hint"].is_null());

    // Long file paginates at 300 lines with explicit hint and stitches completely
    let mut stitched = Vec::new();
    let mut next_start = 1usize;
    loop {
        let r = read_tool
            .execute(
                json!({
                    "action": "read_file",
                    "path": "long.md",
                    "start_line": next_start
                }),
                &ctx,
            )
            .await;
        assert!(!r.is_error);
        let v: Value = serde_json::from_str(&r.content).unwrap();
        let chunk = v["content"].as_str().unwrap();
        for line in chunk.lines() {
            stitched.push(line.to_string());
        }
        if v["truncated"] == false {
            assert_eq!(v["end_line"], 650);
            assert!(v["hint"].is_null());
            break;
        }
        let end_line = v["end_line"].as_u64().unwrap() as usize;
        assert!(v["hint"]
            .as_str()
            .unwrap()
            .contains(&format!("start_line={}", end_line + 1)));
        next_start = end_line + 1;
    }
    assert_eq!(stitched, long_lines);

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn case_edit_enforces_branch_isolation_exact_unique_match_and_proposal() {
    let dir = temp_dir("case_edit");
    let repo = CaseRepo::init(&dir).unwrap();
    let main0 = repo.main_head_oid().unwrap();

    // 1. Permission isolation (Invariant 1): scratch & case-without-branch MUST NOT have case_edit
    let scratch_reg = ToolRegistry::for_context(&ToolContext::default());
    assert!(!scratch_reg.contains("case_edit"));

    let readonly_ctx = ToolContext {
        case_repo: Some(repo.clone()),
        branch: None,
        ..ToolContext::default()
    };
    let readonly_reg = ToolRegistry::for_context(&readonly_ctx);
    assert!(readonly_reg.contains("case_read"));
    assert!(!readonly_reg.contains("case_edit"));
    assert!(!readonly_reg.contains("case_write"));

    // 2. Working branch exposes case_edit
    let branch = repo.create_branch("visit-edit", main0).unwrap();
    let ctx = ToolContext {
        case_repo: Some(repo.clone()),
        branch: Some(branch.clone()),
        ..ToolContext::default()
    };
    let reg = ToolRegistry::for_context(&ctx);
    assert!(reg.contains("case_edit"));
    let write_tool = reg.get("case_write").unwrap();
    let edit_tool = reg.get("case_edit").unwrap();

    let original = "\
# 门诊病历
主诉：颈痛伴右上肢麻木 2 周。
用药计划：
- 药A：每日 1 次
- 药A：每日 1 次
随访：建议 2 周后复诊。
";
    let w_out = write_tool
        .execute(
            json!({
                "path": "门诊病历.md",
                "content": original,
                "commit_message": "初诊草稿"
            }),
            &ctx,
        )
        .await;
    assert!(!w_out.is_error);
    let head_before = branch.head_oid().unwrap();

    // 3. 0-match -> error, no new commit
    let zero_out = edit_tool
        .execute(
            json!({
                "path": "门诊病历.md",
                "old_string": "不存在的文本片段",
                "new_string": "任意内容"
            }),
            &ctx,
        )
        .await;
    assert!(zero_out.is_error);
    assert!(zero_out.content.contains("未在"));
    assert_eq!(branch.head_oid().unwrap(), head_before);

    // 4. Multi-match (>= 2) -> error with match count, no new commit
    let dup_out = edit_tool
        .execute(
            json!({
                "path": "门诊病历.md",
                "old_string": "- 药A：每日 1 次",
                "new_string": "- 药A：每日 2 次"
            }),
            &ctx,
        )
        .await;
    assert!(dup_out.is_error);
    assert!(dup_out.content.contains("2 处"));
    assert_eq!(branch.head_oid().unwrap(), head_before);

    // 5. Same old_string and new_string -> error, no new commit
    let noop_out = edit_tool
        .execute(
            json!({
                "path": "门诊病历.md",
                "old_string": "主诉：颈痛伴右上肢麻木 2 周。",
                "new_string": "主诉：颈痛伴右上肢麻木 2 周。"
            }),
            &ctx,
        )
        .await;
    assert!(noop_out.is_error);
    assert_eq!(branch.head_oid().unwrap(), head_before);

    // 6. Unique match with proposal -> succeeds, advances branch HEAD, keeps main untouched
    let ok_out = edit_tool
        .execute(
            json!({
                "path": "门诊病历.md",
                "old_string": "随访：建议 2 周后复诊。",
                "new_string": "随访：建议 1 周后复诊并复查颈椎 MRI。",
                "commit_message": "缩短随访周期",
                "proposal": {
                    "kind": "visit",
                    "occurred_at": "2026-12-16",
                    "summary": "更新随访周期"
                }
            }),
            &ctx,
        )
        .await;
    assert!(!ok_out.is_error, "case_edit failed: {}", ok_out.content);
    let ok_val: Value = serde_json::from_str(&ok_out.content).unwrap();
    let head_after = branch.head_oid().unwrap();
    assert_ne!(head_after, head_before);
    assert_eq!(ok_val["commit_oid"], head_after.to_string());
    assert_eq!(ok_val["branch"], "visit-edit");
    assert_eq!(ok_val["path"], "门诊病历.md");
    assert_eq!(ok_val["lines_before"], 6);
    assert_eq!(ok_val["lines_after"], 6);
    let diff = ok_val["diff"].as_str().unwrap();
    assert!(diff.contains("- 随访：建议 2 周后复诊。"));
    assert!(diff.contains("+ 随访：建议 1 周后复诊并复查颈椎 MRI。"));

    let updated_bytes = branch.read_file("门诊病历.md").unwrap().unwrap();
    let updated_text = String::from_utf8(updated_bytes).unwrap();
    assert!(updated_text.contains("随访：建议 1 周后复诊并复查颈椎 MRI。"));
    assert!(updated_text.contains("主诉：颈痛伴右上肢麻木 2 周。"));

    // Main branch remains completely untouched
    assert_eq!(repo.main_head_oid().unwrap(), main0);
    assert!(repo.read_main_file("门诊病历.md").unwrap().is_none());

    // Proposal draft saved
    let draft = branch.load_merge_proposal_draft().unwrap().unwrap();
    assert_eq!(draft.kind, ClinicalKind::Visit);
    assert_eq!(draft.summary, "更新随访周期");

    // 7. System prompt states objective environment/permission boundaries only.
    let sys = build_thin_runtime_system_prompt_with_plugins(
        Some("张某"),
        Some("visit-edit"),
        None,
        &reg.names(),
        None,
        None,
    );
    assert!(sys.contains("visit-edit"));
    assert!(sys.contains("main"));
    assert!(sys.contains("proposal.claims"));
    assert!(sys.contains("sources/"));
    assert!(!sys.contains("如需"));
    assert!(!sys.contains("须先"));

    let _ = fs::remove_dir_all(&dir);
}
