use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use chrono::DateTime;
use futures::future::BoxFuture;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use clinical_os::config::{AppConfig, ProviderKind};
use clinical_os::engine::{
    build_thin_runtime_system_prompt_with_plugins, ChatTurnInput, ClinicalEngine, EngineError,
};
use clinical_os::ledger::{
    BranchFileOp, BranchHandle, CaseId, CaseRepo, CheckSpec, ClinicalKind, ConfirmMergeRequest,
    LedgerError, UnverifiedFallbackEvaluator,
};
use clinical_os::protocol::{
    ChatMessage, FinishReason, Role, StreamEvent, ToolCall, ToolCallFunction,
};
use clinical_os::provider::mock::MockProvider;
use clinical_os::provider::{ChatRequestOptions, Provider};
use clinical_os::source::SourceRoot;
use clinical_os::tools::date_diff::parse_gregorian_date;
use clinical_os::tools::{
    ActiveCaseBinding, ToolAccess, ToolContext, ToolDefinitionSpec, ToolRegistry,
};
use clinical_os::transcript::{TranscriptRecord, TranscriptStore};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "cos-v04-symmetric-{tag}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn context_with_branch(repo: &CaseRepo, branch: Option<BranchHandle>) -> ToolContext {
    let binding = ActiveCaseBinding {
        case_id: Some(repo.case_id().to_string()),
        case_name: Some("测试病例".to_string()),
        case_repo: Some(repo.clone()),
        branch: branch.clone(),
    };
    ToolContext {
        case_repo: Some(repo.clone()),
        branch,
        active_binding: Arc::new(std::sync::RwLock::new(binding)),
        cases_root: repo.repo_dir().parent().map(Path::to_path_buf),
        ..ToolContext::default()
    }
}

async fn ok_json_tool(reg: &ToolRegistry, name: &str, ctx: &ToolContext, args: Value) -> Value {
    let out = reg
        .get(name)
        .unwrap_or_else(|| panic!("tool {name} not registered"))
        .execute(args, ctx)
        .await;
    assert!(!out.is_error, "{name} failed: {}", out.content);
    serde_json::from_str(&out.content).expect("tool output is JSON")
}

fn seed_main(repo: &CaseRepo, files: &[(&str, &str)]) {
    let main_oid = repo.main_head_oid().unwrap();
    let branch = repo.create_branch("seed-main", main_oid).unwrap();
    let ops: Vec<BranchFileOp> = files
        .iter()
        .map(|(path, content)| BranchFileOp::Upsert {
            path: (*path).to_string(),
            content: content.as_bytes().to_vec(),
        })
        .collect();
    let head = branch.commit_changes(main_oid, &ops, "seed main").unwrap();
    let req = ConfirmMergeRequest::new(
        "seed-main",
        head,
        main_oid,
        ClinicalKind::Visit,
        "2026-12-16T09:00:00Z",
        "tester",
        "sess-seed",
        "seed main",
    );
    repo.main_gate()
        .confirm_and_merge(req, &UnverifiedFallbackEvaluator, None)
        .unwrap();
}

fn snapshot_files(root: &Path) -> BTreeMap<PathBuf, u64> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, u64>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out);
            } else if let Ok(meta) = entry.metadata() {
                out.insert(
                    path.strip_prefix(base).unwrap().to_path_buf(),
                    meta.len(),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn draft_file_count(repo: &CaseRepo) -> usize {
    let dir = repo.git_dir().join("clinical-proposals");
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.path().is_file())
                .count()
        })
        .unwrap_or(0)
}

fn calc_claim() -> CheckSpec {
    CheckSpec::Calc {
        id: "calc-1".to_string(),
        expression: "1 + 1".to_string(),
        expected_result: Some("2".to_string()),
        precision: None,
    }
}

#[tokio::test]
async fn list_sources_lists_all_mount_kinds_filters_paginates_and_reports_missing_source() {
    let tmp = TempDir::new("list-sources");
    let primary = tmp.path.join("primary");
    let named = tmp.path.join("named");
    let plugin = tmp.path.join("plugin");
    fs::create_dir_all(primary.join("notes")).unwrap();
    fs::create_dir_all(primary.join("sub")).unwrap();
    fs::create_dir_all(&named).unwrap();
    fs::create_dir_all(plugin.join("chapters")).unwrap();
    fs::write(primary.join("alpha.md"), "alpha").unwrap();
    fs::write(primary.join("notes/gamma.md"), "gamma").unwrap();
    fs::write(primary.join("sub/beta.txt"), "beta").unwrap();
    fs::write(primary.join("ignored.bin"), "not listed").unwrap();
    fs::write(named.join("guide.txt"), "guide").unwrap();
    fs::write(named.join("other.md"), "other").unwrap();
    fs::write(plugin.join("ref.md"), "plugin ref").unwrap();
    fs::write(plugin.join("chapters/z.txt"), "plugin chapter").unwrap();

    let root = SourceRoot::from_mounts_with_sources(
        Some(&primary),
        BTreeMap::from([("named".to_string(), named)]),
        BTreeMap::from([("ortho-tcm".to_string(), plugin)]),
    )
    .unwrap()
    .expect("source root");
    let ctx = ToolContext {
        source_root: Some(root),
        ..ToolContext::default()
    };
    let reg = ToolRegistry::for_context(&ctx);
    let tool = reg.get("list_sources").expect("list_sources registered");
    assert_eq!(tool.access(), ToolAccess::ReadOnly);
    let names = reg.names();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted, "BTreeMap tool order must stay deterministic");
    assert!(names.contains(&"list_sources".to_string()));
    assert!(names.contains(&"current_time".to_string()));

    let all = ok_json_tool(&reg, "list_sources", &ctx, json!({})).await;
    assert_eq!(all["total_files"], 7);
    assert_eq!(all["matched_files"], 7);
    assert_eq!(all["offset"], 0);
    assert_eq!(all["returned"], 7);
    assert_eq!(all["truncated"], false);
    assert!(all.get("hint").is_none());
    let expected: BTreeSet<String> = [
        "alpha.md",
        "notes/gamma.md",
        "sub/beta.txt",
        "source:named/guide.txt",
        "source:named/other.md",
        "plugin:ortho-tcm/ref.md",
        "plugin:ortho-tcm/chapters/z.txt",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    let all_files: BTreeSet<String> = all["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(all_files, expected);

    let plugin_only = ok_json_tool(
        &reg,
        "list_sources",
        &ctx,
        json!({ "prefix": "plugin:ortho-tcm/" }),
    )
    .await;
    assert_eq!(plugin_only["total_files"], 7);
    assert_eq!(plugin_only["matched_files"], 2);
    let plugin_files: BTreeSet<String> = plugin_only["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        plugin_files,
        BTreeSet::from([
            "plugin:ortho-tcm/ref.md".to_string(),
            "plugin:ortho-tcm/chapters/z.txt".to_string(),
        ])
    );

    let filtered = ok_json_tool(
        &reg,
        "list_sources",
        &ctx,
        json!({ "prefix": "source:named/", "query": "GUIDE" }),
    )
    .await;
    assert_eq!(filtered["total_files"], 7);
    assert_eq!(filtered["matched_files"], 1);
    assert_eq!(filtered["files"], json!(["source:named/guide.txt"]));
    let upper_query = ok_json_tool(
        &reg,
        "list_sources",
        &ctx,
        json!({ "query": "ALPHA" }),
    )
    .await;
    assert_eq!(upper_query["matched_files"], 1);
    assert_eq!(upper_query["files"], json!(["alpha.md"]));

    let mut next_offset = 0usize;
    let mut paged = Vec::new();
    let mut pages = 0usize;
    loop {
        pages += 1;
        let page = ok_json_tool(
            &reg,
            "list_sources",
            &ctx,
            json!({ "offset": next_offset, "limit": 2 }),
        )
        .await;
        let files: Vec<String> = page["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(page["offset"], next_offset);
        assert_eq!(page["returned"], files.len());
        assert!(files.len() <= 2);
        paged.extend(files);
        if page["truncated"] == false {
            assert!(page.get("hint").is_none());
            break;
        }
        let hint = page["hint"].as_str().unwrap();
        let next = next_offset + page["returned"].as_u64().unwrap() as usize;
        assert!(hint.contains(&format!("offset={next}")));
        assert!(hint.contains("prefix/query"));
        next_offset = next;
    }
    assert_eq!(pages, 4);
    assert_eq!(paged.len(), 7);
    assert_eq!(paged.into_iter().collect::<BTreeSet<_>>(), expected);

    let clamped = ok_json_tool(
        &reg,
        "list_sources",
        &ctx,
        json!({ "limit": 0, "offset": 0 }),
    )
    .await;
    assert_eq!(clamped["returned"], 1);
    assert_eq!(clamped["truncated"], true);
    let beyond = ok_json_tool(
        &reg,
        "list_sources",
        &ctx,
        json!({ "offset": 99, "limit": 2 }),
    )
    .await;
    assert_eq!(beyond["returned"], 0);
    assert_eq!(beyond["truncated"], false);
    assert!(beyond.get("hint").is_none());

    let missing_ctx = ToolContext::default();
    let missing_out = ToolRegistry::for_context(&missing_ctx)
        .get("list_sources")
        .unwrap()
        .execute(json!({}), &missing_ctx)
        .await;
    assert!(missing_out.is_error);
    assert!(missing_out.content.contains("未配置只读源目录"));
    assert!(missing_out.content.contains("--source-dir"));
}

#[tokio::test]
async fn current_time_returns_parseable_fields_and_leaves_static_prompt_unchanged() {
    let ctx = ToolContext::default();
    let reg = ToolRegistry::for_context(&ctx);
    let tool = reg.get("current_time").expect("current_time registered");
    assert_eq!(tool.access(), ToolAccess::ReadOnly);
    let schema = tool.parameters_schema();
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["properties"], json!({}));
    assert_eq!(schema["additionalProperties"], false);

    let tool_names = reg.names();
    let prompt_before = build_thin_runtime_system_prompt_with_plugins(
        Some("测试病例"),
        Some("visit-time"),
        None,
        &tool_names,
        None,
        None,
    );
    let value = ok_json_tool(&reg, "current_time", &ctx, json!({})).await;
    let local_date = value["local_date"].as_str().unwrap();
    let local_rfc3339 = value["local_rfc3339"].as_str().unwrap();
    let utc_rfc3339 = value["utc_rfc3339"].as_str().unwrap();
    let weekday = value["weekday"].as_str().unwrap();
    assert_eq!(parse_gregorian_date(local_date).unwrap(), parse_gregorian_date(local_rfc3339).unwrap());
    let local_dt = DateTime::parse_from_rfc3339(local_rfc3339).unwrap();
    let utc_dt = DateTime::parse_from_rfc3339(utc_rfc3339).unwrap();
    assert_eq!(local_date, local_dt.format("%Y-%m-%d").to_string());
    assert_eq!(weekday, local_dt.format("%A").to_string());
    assert!(matches!(
        weekday,
        "Monday" | "Tuesday" | "Wednesday" | "Thursday" | "Friday" | "Saturday" | "Sunday"
    ));
    assert!(utc_dt.offset().local_minus_utc() == 0);

    let prompt_after = build_thin_runtime_system_prompt_with_plugins(
        Some("测试病例"),
        Some("visit-time"),
        None,
        &tool_names,
        None,
        None,
    );
    assert_eq!(prompt_before, prompt_after);
    assert!(!prompt_after.contains(local_rfc3339));
    assert!(!prompt_after.contains(utc_rfc3339));
    assert!(!prompt_after.contains(local_date));

    let bad = tool.execute(json!({ "unexpected": true }), &ctx).await;
    assert!(bad.is_error);
    assert!(bad.content.contains("current_time 参数格式错误"));
}

#[tokio::test]
async fn case_read_search_handles_literal_regex_prefix_targets_and_skips_binary_blobs() {
    let tmp = TempDir::new("case-search");
    let repo = CaseRepo::init(tmp.path.join("case")).unwrap();
    seed_main(&repo, &[("main.md", "Main marker MAIN_MARKER\n")]);
    let main_oid = repo.main_head_oid().unwrap();
    let branch = repo.create_branch("visit-search", main_oid).unwrap();
    let mut invalid_utf8 = vec![0xff, 0xfe, 0x00];
    invalid_utf8.extend_from_slice(b"chest pain invalid utf8");
    branch
        .commit_changes(
            main_oid,
            &[
                BranchFileOp::Upsert {
                    path: "notes/a.md".into(),
                    content: "首行\nPatient has Chest Pain.\nAftercare\n"
                        .as_bytes()
                        .to_vec(),
                },
                BranchFileOp::Upsert {
                    path: "notes/b.md".into(),
                    content: "chest pain lower\nNumeric 5-7 days\nCHEst PAIN upper\n"
                        .as_bytes()
                        .to_vec(),
                },
                BranchFileOp::Upsert {
                    path: "other/c.md".into(),
                    content: "chest pain outside prefix\n".as_bytes().to_vec(),
                },
                BranchFileOp::Upsert {
                    path: "binary_invalid.bin".into(),
                    content: invalid_utf8,
                },
                BranchFileOp::Upsert {
                    path: "binary_nul.dat".into(),
                    content: b"chest pain\0hidden".to_vec(),
                },
            ],
            "seed search files",
        )
        .unwrap();
    let ctx = context_with_branch(&repo, Some(branch));
    let reg = ToolRegistry::for_context(&ctx);

    let literal = ok_json_tool(
        &reg,
        "case_read",
        &ctx,
        json!({ "action": "search", "query": "chest pain" }),
    )
    .await;
    assert_eq!(literal["target"], "branch");
    assert_eq!(literal["files_searched"], 4);
    assert_eq!(literal["truncated"], false);
    assert!(literal.get("hint").is_none());
    let matches = literal["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 4);
    let positions: BTreeSet<(String, u64)> = matches
        .iter()
        .map(|m| {
            assert!(m["line"].is_string());
            assert!(m["snippet"].is_string());
            (
                m["path"].as_str().unwrap().to_string(),
                m["line_number"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        positions,
        BTreeSet::from([
            ("notes/a.md".to_string(), 2),
            ("notes/b.md".to_string(), 1),
            ("notes/b.md".to_string(), 3),
            ("other/c.md".to_string(), 1),
        ])
    );
    let chest = matches
        .iter()
        .find(|m| m["path"] == "notes/a.md")
        .unwrap();
    assert_eq!(chest["line"], "Patient has Chest Pain.");
    assert!(chest["snippet"].as_str().unwrap().contains("> 2: Patient has Chest Pain."));
    assert!(matches
        .iter()
        .all(|m| !m["path"].as_str().unwrap().ends_with(".bin")
            && !m["path"].as_str().unwrap().ends_with(".dat")));

    let sensitive = ok_json_tool(
        &reg,
        "case_read",
        &ctx,
        json!({
            "action": "search",
            "query": "Chest Pain",
            "case_sensitive": true
        }),
    )
    .await;
    assert_eq!(sensitive["matches"].as_array().unwrap().len(), 1);
    assert_eq!(sensitive["matches"][0]["path"], "notes/a.md");
    assert_eq!(sensitive["matches"][0]["line_number"], 2);

    let regex = ok_json_tool(
        &reg,
        "case_read",
        &ctx,
        json!({
            "action": "search",
            "query": r"\d+-\d+\s+days",
            "is_regex": true
        }),
    )
    .await;
    assert_eq!(regex["matches"].as_array().unwrap().len(), 1);
    assert_eq!(regex["matches"][0]["path"], "notes/b.md");
    assert_eq!(regex["matches"][0]["line_number"], 2);

    let prefixed = ok_json_tool(
        &reg,
        "case_read",
        &ctx,
        json!({
            "action": "search",
            "query": "chest pain",
            "path_prefix": "notes/"
        }),
    )
    .await;
    assert_eq!(prefixed["files_searched"], 2);
    assert_eq!(prefixed["matches"].as_array().unwrap().len(), 3);
    assert!(prefixed["matches"]
        .as_array()
        .unwrap()
        .iter()
        .all(|m| m["path"].as_str().unwrap().starts_with("notes/")));

    let on_main = ok_json_tool(
        &reg,
        "case_read",
        &ctx,
        json!({
            "action": "search",
            "query": "MAIN_MARKER",
            "target": "main"
        }),
    )
    .await;
    assert_eq!(on_main["target"], "main");
    assert_eq!(on_main["files_searched"], 1);
    assert_eq!(on_main["matches"].as_array().unwrap().len(), 1);
    assert_eq!(on_main["matches"][0]["path"], "main.md");

    let clamped = ok_json_tool(
        &reg,
        "case_read",
        &ctx,
        json!({
            "action": "search",
            "query": "chest pain",
            "max_matches": 0
        }),
    )
    .await;
    assert_eq!(clamped["matches"].as_array().unwrap().len(), 1);
    assert_eq!(clamped["truncated"], true);
    let hint = clamped["hint"].as_str().unwrap();
    assert!(hint.contains("max_matches"));
    assert!(hint.contains("path_prefix"));
    assert!(hint.contains("read_file"));

    let empty_query = reg
        .get("case_read")
        .unwrap()
        .execute(
            json!({ "action": "search", "query": "" }),
            &ctx,
        )
        .await;
    assert!(empty_query.is_error);
    assert!(empty_query.content.contains("检索关键词不能为空"));

    let bad_regex = reg
        .get("case_read")
        .unwrap()
        .execute(
            json!({
                "action": "search",
                "query": "[unclosed",
                "is_regex": true
            }),
            &ctx,
        )
        .await;
    assert!(bad_regex.is_error);
    assert!(bad_regex.content.contains("正则表达式无效"));

    let main_ctx = context_with_branch(&repo, None);
    let main_reg = ToolRegistry::for_context(&main_ctx);
    let branch_missing = main_reg
        .get("case_read")
        .unwrap()
        .execute(
            json!({
                "action": "search",
                "query": "chest pain",
                "target": "branch"
            }),
            &main_ctx,
        )
        .await;
    assert!(branch_missing.is_error);
    assert!(branch_missing.content.contains("未处于工作分支"));
}

#[tokio::test]
async fn case_read_search_bounds_long_lines_and_total_bytes_without_silent_truncation() {
    let tmp = TempDir::new("case-search-bounds");
    let repo = CaseRepo::init(tmp.path.join("case")).unwrap();
    let main_oid = repo.main_head_oid().unwrap();
    let branch = repo.create_branch("visit-bounds-search", main_oid).unwrap();
    let long_line = format!("{}NEEDLE{}", "甲".repeat(800), "乙".repeat(800));
    let wide_lines: Vec<String> = (1..=30)
        .map(|i| format!("第{i:02}条 字节压制词 {}", "药".repeat(400)))
        .collect();
    branch
        .commit_changes(
            main_oid,
            &[
                BranchFileOp::Upsert {
                    path: "longline.md".into(),
                    content: format!("{long_line}\n").into_bytes(),
                },
                BranchFileOp::Upsert {
                    path: "many.md".into(),
                    content: wide_lines.join("\n").into_bytes(),
                },
            ],
            "seed search bounds",
        )
        .unwrap();
    let ctx = context_with_branch(&repo, Some(branch));
    let reg = ToolRegistry::for_context(&ctx);

    let long = ok_json_tool(
        &reg,
        "case_read",
        &ctx,
        json!({ "action": "search", "query": "NEEDLE" }),
    )
    .await;
    let long_matches = long["matches"].as_array().unwrap();
    assert_eq!(long_matches.len(), 1);
    assert_eq!(long["truncated"], false);
    let line = long_matches[0]["line"].as_str().unwrap();
    assert!(line.contains("NEEDLE"));
    assert!(line.contains("已截取命中附近片段"));
    assert!(line.chars().count() < long_line.chars().count());
    assert!(long_matches[0]["snippet"]
        .as_str()
        .unwrap()
        .contains("> 1:"));

    let capped = ok_json_tool(
        &reg,
        "case_read",
        &ctx,
        json!({
            "action": "search",
            "query": "字节压制词",
            "max_matches": 100
        }),
    )
    .await;
    assert_eq!(capped["truncated"], true);
    let returned = capped["matches"].as_array().unwrap();
    assert!(!returned.is_empty());
    assert!(returned.len() < 30);
    let returned_bytes: usize = returned
        .iter()
        .map(|m| {
            m["path"].as_str().unwrap().len()
                + m["line"].as_str().unwrap().len()
                + m["snippet"].as_str().unwrap().len()
        })
        .sum();
    assert!(
        returned_bytes <= 24 * 1024,
        "search payload must stay bounded, got {returned_bytes} bytes"
    );
    let hint = capped["hint"].as_str().unwrap();
    assert!(hint.contains("max_matches"));
    assert!(hint.contains("read_file"));
    assert!(returned.iter().all(|m| m["path"] == "many.md"));
}

#[tokio::test]
async fn branch_diff_cumulative_commits_proposal_staleness_readonly_and_main_error() {
    let tmp = TempDir::new("branch-diff");
    let repo = CaseRepo::init(tmp.path.join("case")).unwrap();
    seed_main(
        &repo,
        &[
            ("protocol.md", "base\n"),
            ("same.md", "unchanged\n"),
            ("remove.md", "to remove\n"),
        ],
    );
    let main_head = repo.main_head_oid().unwrap();
    let branch = repo.create_branch("visit-diff", main_head).unwrap();
    let h1 = branch
        .commit_changes(
            main_head,
            &[
                BranchFileOp::Upsert {
                    path: "protocol.md".into(),
                    content: b"step1\n".to_vec(),
                },
                BranchFileOp::Upsert {
                    path: "draft.md".into(),
                    content: b"draft1\n".to_vec(),
                },
                BranchFileOp::Delete {
                    path: "remove.md".into(),
                },
            ],
            "commit one",
        )
        .unwrap();
    let h2 = branch
        .commit_changes(
            h1,
            &[
                BranchFileOp::Upsert {
                    path: "protocol.md".into(),
                    content: b"step2\nfinal line\n".to_vec(),
                },
                BranchFileOp::Upsert {
                    path: "draft.md".into(),
                    content: b"draft2\n".to_vec(),
                },
                BranchFileOp::Upsert {
                    path: "new.md".into(),
                    content: b"new file\n".to_vec(),
                },
            ],
            "commit two",
        )
        .unwrap();
    let ctx = context_with_branch(&repo, Some(branch.clone()));
    let reg = ToolRegistry::for_context(&ctx);

    let git_before = snapshot_files(repo.git_dir());
    let value = ok_json_tool(
        &reg,
        "case_read",
        &ctx,
        json!({ "action": "branch_diff" }),
    )
    .await;
    let git_after = snapshot_files(repo.git_dir());
    assert_eq!(
        git_before, git_after,
        "branch_diff must not write Git objects, refs, or notes"
    );
    assert_eq!(value["branch"], "visit-diff");
    assert_eq!(value["main_head"], main_head.to_string());
    assert_eq!(value["branch_head"], h2.to_string());
    assert_eq!(value["total_files"], 4);
    assert_eq!(value["truncated"], false);
    assert!(value.get("hint").is_none());
    assert_eq!(value["proposal"], Value::Null);
    assert_eq!(value["proposal_stale"], false);
    assert!(value.get("status").is_none());
    assert!(value.get("overall_status").is_none());
    let diffs = value["diffs"].as_array().unwrap();
    assert_eq!(diffs.len(), 4);
    let by_path: BTreeMap<&str, &Value> = diffs
        .iter()
        .map(|d| (d["path"].as_str().unwrap(), d))
        .collect();
    assert_eq!(by_path["protocol.md"]["kind"], "modified");
    assert_eq!(by_path["draft.md"]["kind"], "added");
    assert_eq!(by_path["new.md"]["kind"], "added");
    assert_eq!(by_path["remove.md"]["kind"], "deleted");
    assert!(!by_path.contains_key("same.md"));
    let protocol_diff = by_path["protocol.md"]["unified_diff"].as_str().unwrap();
    assert!(protocol_diff.contains("-base"));
    assert!(protocol_diff.contains("+step2"));
    assert!(protocol_diff.contains("+final line"));
    assert!(!protocol_diff.contains("step1"));
    let draft_diff = by_path["draft.md"]["unified_diff"].as_str().unwrap();
    assert!(draft_diff.contains("+draft2"));
    assert!(!draft_diff.contains("draft1"));
    assert!(by_path["remove.md"]["unified_diff"]
        .as_str()
        .unwrap()
        .contains("-to remove"));

    branch
        .save_merge_proposal_draft(
            ClinicalKind::Visit,
            "2026-12-16T09:00:00Z",
            None,
            "空 claims 不算过期",
            h1.to_string(),
            vec![],
        )
        .unwrap();
    let empty_claims = ok_json_tool(
        &reg,
        "case_read",
        &ctx,
        json!({ "action": "branch_diff" }),
    )
    .await;
    assert_eq!(empty_claims["proposal"]["summary"], "空 claims 不算过期");
    assert_eq!(empty_claims["proposal_stale"], false);

    branch
        .save_merge_proposal_draft(
            ClinicalKind::Visit,
            "2026-12-16T09:00:00Z",
            None,
            "旧 HEAD 的 claims",
            h1.to_string(),
            vec![calc_claim()],
        )
        .unwrap();
    let stale = ok_json_tool(
        &reg,
        "case_read",
        &ctx,
        json!({ "action": "branch_diff" }),
    )
    .await;
    assert_eq!(stale["proposal"]["claims"].as_array().unwrap().len(), 1);
    assert_eq!(stale["proposal_stale"], true);

    branch
        .save_merge_proposal_draft(
            ClinicalKind::Visit,
            "2026-12-16T09:00:00Z",
            None,
            "当前 HEAD 的 claims",
            h2.to_string(),
            vec![calc_claim()],
        )
        .unwrap();
    let fresh = ok_json_tool(
        &reg,
        "case_read",
        &ctx,
        json!({ "action": "branch_diff" }),
    )
    .await;
    assert_eq!(fresh["proposal_stale"], false);

    assert!(matches!(
        repo.branch_diff_against_main("no-such-branch"),
        Err(LedgerError::BranchNotFound(_))
    ));
    assert!(matches!(
        repo.branch_diff_against_main("main"),
        Err(LedgerError::ProtectedMainBranch(_))
    ));
    let main_ctx = context_with_branch(&repo, None);
    let main_reg = ToolRegistry::for_context(&main_ctx);
    let no_branch = main_reg
        .get("case_read")
        .unwrap()
        .execute(json!({ "action": "branch_diff" }), &main_ctx)
        .await;
    assert!(no_branch.is_error);
    assert!(no_branch.content.contains("未处于工作分支"));
}

#[tokio::test]
async fn branch_diff_caps_text_bytes_and_points_to_read_file() {
    let tmp = TempDir::new("branch-diff-bounds");
    let repo = CaseRepo::init(tmp.path.join("case")).unwrap();
    let main_oid = repo.main_head_oid().unwrap();
    let branch = repo.create_branch("visit-big-diff", main_oid).unwrap();
    let small = (1..=120)
        .map(|i| format!("small line {i:03} {}", "A".repeat(34)))
        .collect::<Vec<_>>()
        .join("\n");
    let large = (1..=400)
        .map(|i| format!("large {i:03} {}", "内容".repeat(40)))
        .collect::<Vec<_>>()
        .join("\n");
    branch
        .commit_changes(
            main_oid,
            &[
                BranchFileOp::Upsert {
                    path: "a_small.md".into(),
                    content: small.into_bytes(),
                },
                BranchFileOp::Upsert {
                    path: "b_large.md".into(),
                    content: large.into_bytes(),
                },
                BranchFileOp::Upsert {
                    path: "c_tail.md".into(),
                    content: b"tail\n".to_vec(),
                },
            ],
            "large diff input",
        )
        .unwrap();
    let ctx = context_with_branch(&repo, Some(branch));
    let reg = ToolRegistry::for_context(&ctx);
    let value = ok_json_tool(
        &reg,
        "case_read",
        &ctx,
        json!({ "action": "branch_diff" }),
    )
    .await;
    assert_eq!(value["total_files"], 3);
    assert_eq!(value["truncated"], true);
    let diffs = value["diffs"].as_array().unwrap();
    assert!(!diffs.is_empty());
    assert!(diffs.len() < 3);
    let text_bytes: usize = diffs
        .iter()
        .map(|d| d["unified_diff"].as_str().map_or(0, str::len))
        .sum();
    assert!(
        text_bytes <= 24 * 1024,
        "diff text must stay bounded, got {text_bytes} bytes"
    );
    let hint = value["hint"].as_str().unwrap();
    assert!(hint.contains("case_read(action=\"read_file\""));
    assert!(hint.contains("path="));
    assert!(hint.contains(".md"));
    assert!(hint.contains("target=\"branch\""));
}

#[tokio::test]
async fn branch_diff_deleted_large_file_hint_points_to_main() {
    let tmp = TempDir::new("branch-diff-deleted-bounds");
    let repo = CaseRepo::init(tmp.path.join("case")).unwrap();
    let big_path = "deleted_large.md";
    let large = (1..=400)
        .map(|i| format!("large {i:03} {}", "内容".repeat(40)))
        .collect::<Vec<_>>()
        .join("\n");
    seed_main(&repo, &[(big_path, large.as_str())]);
    let main_oid = repo.main_head_oid().unwrap();
    assert!(
        repo.read_main_file(big_path).unwrap().unwrap().len() > 24 * 1024,
        "the file on main must exceed the branch_diff byte cap"
    );
    let branch = repo.create_branch("visit-delete-large", main_oid).unwrap();
    branch
        .commit_changes(
            main_oid,
            &[BranchFileOp::Delete {
                path: big_path.into(),
            }],
            "delete the large file from main",
        )
        .unwrap();
    assert!(branch.read_file(big_path).unwrap().is_none());
    let ctx = context_with_branch(&repo, Some(branch));
    let reg = ToolRegistry::for_context(&ctx);

    let value = ok_json_tool(&reg, "case_read", &ctx, json!({ "action": "branch_diff" })).await;
    assert_eq!(value["total_files"], 1);
    assert_eq!(value["truncated"], true);
    assert_eq!(value["diffs"][0]["path"], big_path);
    assert_eq!(value["diffs"][0]["kind"], "deleted");
    let hint = value["hint"].as_str().unwrap();
    assert!(
        hint.contains(&format!(
            "case_read(action=\"read_file\", target=\"main\", path=\"{big_path}\")"
        )),
        "deleted file hint must point at main: {hint}"
    );
    assert!(
        !hint.contains("target=\"branch\""),
        "deleted file must not be hinted on branch: {hint}"
    );
}

#[tokio::test]
async fn case_read_read_verify_note_returns_merged_commit_report_or_not_found() {
    let tmp = TempDir::new("verify-note-read");
    let repo = CaseRepo::init(tmp.path.join("case")).unwrap();
    let main_oid = repo.main_head_oid().unwrap();
    let branch = repo.create_branch("visit-note", main_oid).unwrap();
    let branch_head = branch
        .write_file(main_oid, "note.md", "纯临床记录\n", "draft note")
        .unwrap();
    let req = ConfirmMergeRequest::new(
        "visit-note",
        branch_head,
        main_oid,
        ClinicalKind::Visit,
        "2026-12-16T09:00:00Z",
        "tester",
        "sess-note",
        "merge note",
    );
    let outcome = repo
        .main_gate()
        .confirm_and_merge(req, &UnverifiedFallbackEvaluator, None)
        .unwrap();
    assert!(outcome.branch_deleted);

    let ctx = context_with_branch(&repo, None);
    let reg = ToolRegistry::for_context(&ctx);
    let commit_oid = branch_head.to_string();
    let found = ok_json_tool(
        &reg,
        "case_read",
        &ctx,
        json!({ "action": "read_verify_note", "commit_oid": commit_oid }),
    )
    .await;
    assert_eq!(found["commit_oid"], commit_oid);
    assert_eq!(found["found"], true);
    assert_eq!(found["report"]["branch_head"], commit_oid);
    assert_eq!(found["report"]["overall_status"], "UNVERIFIED");
    assert_eq!(found["report"]["results"].as_array().unwrap().len(), 0);

    let absent_oid = "0".repeat(40);
    let absent = ok_json_tool(
        &reg,
        "case_read",
        &ctx,
        json!({ "action": "read_verify_note", "commit_oid": absent_oid }),
    )
    .await;
    assert_eq!(absent["commit_oid"], absent_oid);
    assert_eq!(absent["found"], false);
    assert_eq!(absent["report"], Value::Null);

    let bad = reg
        .get("case_read")
        .unwrap()
        .execute(
            json!({ "action": "read_verify_note", "commit_oid": "abc123" }),
            &ctx,
        )
        .await;
    assert!(bad.is_error);
    assert!(bad.content.contains("40 位十六进制"));
    let missing = reg
        .get("case_read")
        .unwrap()
        .execute(json!({ "action": "read_verify_note" }), &ctx)
        .await;
    assert!(missing.is_error);
    assert!(missing.content.contains("commit_oid"));
}

#[tokio::test]
async fn workspace_switch_and_delete_keep_binding_safe_and_cleanup_drafts() {
    let tmp = TempDir::new("workspace-switch-delete");
    let repo = CaseRepo::init(tmp.path.join("case")).unwrap();
    let main_oid = repo.main_head_oid().unwrap();
    let active = repo.create_branch("visit-active", main_oid).unwrap();
    let other = repo.create_branch("visit-other", main_oid).unwrap();
    repo.create_branch("visit-switch", main_oid).unwrap();
    active
        .save_merge_proposal_draft(
            ClinicalKind::Visit,
            "2026-12-16T09:00:00Z",
            None,
            "active draft",
            main_oid.to_string(),
            vec![calc_claim()],
        )
        .unwrap();
    other
        .save_merge_proposal_draft(
            ClinicalKind::Visit,
            "2026-12-16T09:00:00Z",
            None,
            "other draft",
            main_oid.to_string(),
            vec![],
        )
        .unwrap();
    assert_eq!(draft_file_count(&repo), 2);
    let ctx = context_with_branch(&repo, Some(active.clone()));
    let reg = ToolRegistry::for_context(&ctx);
    let ws = reg.get("case_workspace").unwrap();
    let case_id = repo.case_id().to_string();

    let reject_main = ws
        .execute(
            json!({ "action": "delete_branch", "branch": "main" }),
            &ctx,
        )
        .await;
    assert!(reject_main.is_error);
    assert!(reject_main.content.contains("main"));
    assert_eq!(repo.main_head_oid().unwrap(), main_oid);
    assert!(repo.branch_handle("visit-active").is_ok());

    let reject_missing = ws
        .execute(
            json!({ "action": "delete_branch", "branch": "visit-missing" }),
            &ctx,
        )
        .await;
    assert!(reject_missing.is_error);
    assert!(reject_missing.content.contains("不存在"));
    assert_eq!(
        ctx.current_binding()
            .branch
            .as_ref()
            .unwrap()
            .branch_name(),
        "visit-active"
    );

    let switch_missing = ws
        .execute(
            json!({ "action": "switch_branch", "branch": "visit-missing" }),
            &ctx,
        )
        .await;
    assert!(switch_missing.is_error);
    assert!(switch_missing.content.contains("create_branch"));
    assert!(switch_missing.content.contains("不存在"));
    assert_eq!(
        ctx.current_binding()
            .branch
            .as_ref()
            .unwrap()
            .branch_name(),
        "visit-active"
    );

    let switch_main = ws
        .execute(
            json!({ "action": "switch_branch", "branch": "main" }),
            &ctx,
        )
        .await;
    assert!(switch_main.is_error);
    assert_eq!(
        ctx.current_binding()
            .branch
            .as_ref()
            .unwrap()
            .branch_name(),
        "visit-active"
    );

    let switched = ok_json_tool(
        &reg,
        "case_workspace",
        &ctx,
        json!({ "action": "switch_branch", "branch": "visit-switch" }),
    )
    .await;
    assert_eq!(switched["case_id"], case_id);
    assert_eq!(switched["case_name"], "测试病例");
    assert_eq!(switched["branch"], "visit-switch");
    assert_eq!(switched["head_oid"], main_oid.to_string());
    let switched_binding = ctx.current_binding();
    assert_eq!(switched_binding.case_id.as_deref(), Some(case_id.as_str()));
    assert_eq!(switched_binding.case_name.as_deref(), Some("测试病例"));
    assert_eq!(
        switched_binding.branch.as_ref().unwrap().branch_name(),
        "visit-switch"
    );
    assert!(switched_binding.case_repo.is_some());

    let back = ok_json_tool(
        &reg,
        "case_workspace",
        &ctx,
        json!({ "action": "switch_branch", "branch": "visit-active" }),
    )
    .await;
    assert_eq!(back["branch"], "visit-active");
    assert_eq!(back["head_oid"], main_oid.to_string());

    let delete_other = ok_json_tool(
        &reg,
        "case_workspace",
        &ctx,
        json!({ "action": "delete_branch", "branch": "visit-other" }),
    )
    .await;
    assert_eq!(delete_other["branch"], "visit-other");
    assert_eq!(delete_other["was_active"], false);
    assert_eq!(draft_file_count(&repo), 1);
    assert!(matches!(
        repo.branch_handle("visit-other"),
        Err(LedgerError::BranchNotFound(_))
    ));
    assert_eq!(
        ctx.current_binding()
            .branch
            .as_ref()
            .unwrap()
            .branch_name(),
        "visit-active"
    );

    let delete_active = ok_json_tool(
        &reg,
        "case_workspace",
        &ctx,
        json!({ "action": "delete_branch", "branch": "visit-active" }),
    )
    .await;
    assert_eq!(delete_active["branch"], "visit-active");
    assert_eq!(delete_active["was_active"], true);
    assert_eq!(delete_active["case_id"], case_id);
    assert_eq!(delete_active["case_name"], "测试病例");
    assert_eq!(draft_file_count(&repo), 0);
    assert!(matches!(
        repo.branch_handle("visit-active"),
        Err(LedgerError::BranchNotFound(_))
    ));
    let after = ctx.current_binding();
    assert_eq!(after.case_id.as_deref(), Some(case_id.as_str()));
    assert_eq!(after.case_name.as_deref(), Some("测试病例"));
    assert!(after.case_repo.is_some());
    assert!(after.branch.is_none(), "active BranchHandle must be cleared");

    let write_after = reg
        .get("case_write")
        .unwrap()
        .execute(
            json!({ "path": "after-delete.md", "content": "must be rejected" }),
            &ctx,
        )
        .await;
    assert!(write_after.is_error);
    assert!(write_after.content.contains("权限拒绝"));
    assert!(write_after.content.contains("main 只读态"));
    let edit_after = reg
        .get("case_edit")
        .unwrap()
        .execute(
            json!({
                "path": "after-delete.md",
                "old_string": "must",
                "new_string": "should"
            }),
            &ctx,
        )
        .await;
    assert!(edit_after.is_error);
    assert!(edit_after.content.contains("main 只读态"));
    assert!(matches!(
        repo.read_main_file("after-delete.md"),
        Ok(None)
    ));
}

#[test]
fn ledger_and_engine_delete_branch_reject_main_and_missing() {
    let tmp = TempDir::new("delete-ledger-engine");
    let repo = CaseRepo::init(tmp.path.join("case")).unwrap();
    let main_oid = repo.main_head_oid().unwrap();
    repo.create_branch("visit-ledger", main_oid).unwrap();
    assert!(matches!(
        repo.delete_branch("main"),
        Err(LedgerError::ProtectedMainBranch(_))
    ));
    assert!(matches!(
        repo.delete_branch("visit-missing"),
        Err(LedgerError::BranchNotFound(_))
    ));
    assert_eq!(repo.main_head_oid().unwrap(), main_oid);
    assert!(repo.branch_handle("visit-ledger").is_ok());
    repo.delete_branch("visit-ledger").unwrap();
    assert!(matches!(
        repo.branch_handle("visit-ledger"),
        Err(LedgerError::BranchNotFound(_))
    ));

    let data_dir = tmp.path.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let engine = ClinicalEngine::new(
        AppConfig {
            provider: ProviderKind::Mock,
            data_dir: Some(data_dir),
            ..AppConfig::default()
        },
        Arc::new(MockProvider::new()),
    );
    let case = engine.create_case("引擎删除分支").unwrap();
    engine.create_branch(&case.case_id, "visit-engine").unwrap();
    assert!(matches!(
        engine.delete_branch(&case.case_id, "main"),
        Err(EngineError::Ledger(LedgerError::ProtectedMainBranch(_)))
    ));
    assert!(matches!(
        engine.delete_branch(&case.case_id, "visit-engine-missing"),
        Err(EngineError::Ledger(LedgerError::BranchNotFound(_)))
    ));
    assert_eq!(
        engine.delete_branch(&case.case_id, "visit-engine").unwrap(),
        "visit-engine"
    );
    assert!(matches!(
        engine.delete_branch(&case.case_id, "visit-engine"),
        Err(EngineError::Ledger(LedgerError::BranchNotFound(_)))
    ));
}

#[test]
fn cli_branch_delete_json_exits_cleanly_and_hard_rejects_main() {
    let tmp = TempDir::new("delete-cli");
    let data_dir = tmp.path.join("data");
    let binary = env!("CARGO_BIN_EXE_clinical-os");
    let run = |args: &[&str]| {
        Command::new(binary)
            .arg("--data-dir")
            .arg(&data_dir)
            .args(args)
            .output()
            .expect("run clinical-os")
    };
    let created = run(&["case", "create", "CLI删除分支", "--json"]);
    assert!(
        created.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let created_json: Value = serde_json::from_slice(&created.stdout).unwrap();
    let case_id = created_json["case"]["case_id"].as_str().unwrap().to_string();
    let branch_created = run(&[
        "branch",
        "create",
        "--case",
        &case_id,
        "visit-cli-delete",
        "--json",
    ]);
    assert!(branch_created.status.success());
    let deleted = run(&[
        "branch",
        "delete",
        "--case",
        &case_id,
        "visit-cli-delete",
        "--json",
    ]);
    assert!(
        deleted.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&deleted.stderr)
    );
    let deleted_json: Value = serde_json::from_slice(&deleted.stdout).unwrap();
    assert_eq!(deleted_json["ok"], true);
    assert_eq!(deleted_json["branch"], "visit-cli-delete");
    let listed = run(&["branch", "list", "--case", &case_id, "--json"]);
    assert!(listed.status.success());
    let listed_json: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert!(listed_json["branches"]
        .as_array()
        .unwrap()
        .iter()
        .all(|b| b["name"] != "visit-cli-delete"));

    let delete_main = run(&[
        "branch",
        "delete",
        "--case",
        &case_id,
        "main",
        "--json",
    ]);
    assert!(!delete_main.status.success());
    let delete_main_json: Value = serde_json::from_slice(&delete_main.stdout).unwrap();
    assert_eq!(delete_main_json["ok"], false);
    assert!(delete_main_json["error"].as_str().unwrap().contains("main"));
}

type StepFn = Box<dyn Fn(Vec<ChatMessage>, &[String]) -> Vec<StreamEvent> + Send + Sync>;

struct ScriptedProvider {
    steps: Vec<StepFn>,
    call_idx: Mutex<usize>,
}

impl ScriptedProvider {
    fn new(steps: Vec<StepFn>) -> Self {
        Self {
            steps,
            call_idx: Mutex::new(0),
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
        tools: Vec<ToolDefinitionSpec>,
        _tool_choice: Option<String>,
        _options: ChatRequestOptions,
        tx: mpsc::Sender<StreamEvent>,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let tool_names: Vec<String> = tools.iter().map(|t| t.function.name.clone()).collect();
            let idx = {
                let mut guard = self.call_idx.lock().unwrap();
                let current = *guard;
                *guard += 1;
                current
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
            for event in events {
                let _ = tx.send(event).await;
            }
        })
    }

    fn stream_chat<'a>(
        &'a self,
        _messages: Vec<ChatMessage>,
        _tx: mpsc::Sender<StreamEvent>,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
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
async fn model_deleting_active_branch_rebinds_turn_session_to_main_and_rejects_later_write() {
    let tmp = TempDir::new("delete-turn");
    let data_dir = tmp.path.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        Box::new(|_msgs, _tools| {
            vec![
                tool_call_ev(
                    "call_delete",
                    "case_workspace",
                    json!({ "action": "delete_branch", "branch": "visit-live" }),
                ),
                StreamEvent::Done {
                    finish_reason: FinishReason::ToolCalls,
                },
            ]
        }),
        Box::new(|_msgs, _tools| {
            vec![
                tool_call_ev(
                    "call_write",
                    "case_write",
                    json!({
                        "path": "after-delete.md",
                        "content": "must not be written"
                    }),
                ),
                StreamEvent::Done {
                    finish_reason: FinishReason::ToolCalls,
                },
            ]
        }),
        Box::new(|msgs, _tools| {
            let last_tool = msgs
                .iter()
                .rev()
                .find(|m| m.role == Role::Tool)
                .expect("case_write result is fed back");
            assert!(
                last_tool.content.contains("权限拒绝")
                    && last_tool.content.contains("main 只读态"),
                "unexpected case_write result: {}",
                last_tool.content
            );
            vec![
                StreamEvent::ContentDelta {
                    text: "已删除并退回 main".to_string(),
                },
                StreamEvent::Done {
                    finish_reason: FinishReason::Stop,
                },
            ]
        }),
    ]));
    let engine = ClinicalEngine::new(
        AppConfig {
            provider: ProviderKind::Mock,
            data_dir: Some(data_dir.clone()),
            ..AppConfig::default()
        },
        provider,
    );
    let case_id = engine.create_case("模型删除活跃分支").unwrap().case_id;
    engine.create_branch(&case_id, "visit-live").unwrap();
    let mut started = engine
        .start_chat_turn(ChatTurnInput {
            message: "请删除当前活跃工作分支".to_string(),
            case_id: Some(case_id.clone()),
            branch: Some("visit-live".to_string()),
            session_id: Some("sess-delete".to_string()),
            enable_tools: None,
            attachments: vec![],
            reasoning_effort: None,
        })
        .unwrap();
    let mut final_text = String::new();
    while let Some(event) = started.rx.recv().await {
        if let StreamEvent::ContentDelta { text } = event {
            final_text.push_str(&text);
        }
    }
    let _ = (&mut started.done_rx).await;
    assert_eq!(final_text, "已删除并退回 main");

    let final_binding = started.final_binding();
    assert_eq!(final_binding.case_id.as_deref(), Some(case_id.as_str()));
    assert_eq!(final_binding.case_name.as_deref(), Some("模型删除活跃分支"));
    assert!(final_binding.case_repo.is_some());
    assert!(
        final_binding.branch.is_none(),
        "deleting the active branch must clear BranchHandle"
    );
    let (_, repo) = engine.find_case_repo(&case_id).unwrap();
    assert!(matches!(
        repo.branch_handle("visit-live"),
        Err(LedgerError::BranchNotFound(_))
    ));
    assert!(repo.read_main_file("after-delete.md").unwrap().is_none());

    let main_history = engine.session_history_snapshot(
        Some(&case_id),
        Some("main"),
        "sess-delete",
    );
    assert!(main_history.iter().any(|m| {
        m.role == Role::User && m.content == "请删除当前活跃工作分支"
    }));
    assert!(main_history.iter().any(|m| {
        m.role == Role::Assistant && m.content == "已删除并退回 main"
    }));
    let old_branch_history = engine.session_history_snapshot(
        Some(&case_id),
        Some("visit-live"),
        "sess-delete",
    );
    assert!(
        old_branch_history.is_empty(),
        "old branch session key must not keep the rebound turn: {old_branch_history:?}"
    );
    let parsed_case_id: CaseId = case_id.parse().unwrap();
    let store = TranscriptStore::new(&data_dir);
    let main_transcript = store
        .load_session(Some(parsed_case_id), Some("main"), "sess-delete")
        .unwrap();
    assert!(main_transcript
        .records
        .iter()
        .any(|r| matches!(r, TranscriptRecord::SessionMeta { .. })));
}
