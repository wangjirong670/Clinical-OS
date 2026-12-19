use std::fs;
use std::path::Path;

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    ActiveCaseBinding, CompositeCheckEvaluator, Tool, ToolAccess, ToolContext, ToolOutput,
};
use crate::engine::sanitize_case_dir_name;
use crate::ledger::{
    validate_working_branch_name, BranchDiffAgainstMain, BranchFileOp, CaseId, CaseRepo,
    CheckEvaluator, CheckSpec, ClinicalKind, DiffChangeKind, FileDiffEntry, LedgerError,
    VerifyReport,
};
use crate::text_search::{excerpt_long_line, format_snippet, TextMatcher, TextMatcherError};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CaseWorkspaceAction {
    ListCases,
    OpenOrCreateCase,
    CreateBranch,
    SwitchBranch,
    DeleteBranch,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseWorkspaceArgs {
    action: CaseWorkspaceAction,
    #[serde(default)]
    name_or_id: Option<String>,
    #[serde(default)]
    branch: Option<String>,
}

pub struct CaseWorkspaceTool;

impl Tool for CaseWorkspaceTool {
    fn name(&self) -> &str {
        "case_workspace"
    }

    fn description(&self) -> &str {
        "管理当前会话的病例工作区：列出已有病例、按名称/ID打开或新建病例并自动切入非 main 工作分支、在当前病例创建/切换/删除非 main 工作分支。"
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::WriteBranch
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list_cases", "open_or_create_case", "create_branch", "switch_branch", "delete_branch"]
                },
                "name_or_id": {
                    "type": "string",
                    "description": "open_or_create_case 必填：病例名称、UUID 或 UUID 前缀"
                },
                "branch": {
                    "type": "string",
                    "description": "工作分支名（禁止为 main；open_or_create_case 省略时自动生成 visit-YYYYMMDD，switch_branch/delete_branch 必填）"
                }
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let parsed: CaseWorkspaceArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("case_workspace 参数格式错误: {e}")),
            };

            match parsed.action {
                CaseWorkspaceAction::ListCases => {
                    let Some(cases_root) = ctx.cases_root.as_deref() else {
                        return ToolOutput::err("未配置 --data-dir 数据目录，无法列出病例");
                    };
                    let entries = scan_cases_in_root(cases_root);
                    let list: Vec<Value> = entries
                        .into_iter()
                        .map(|(name, repo)| {
                            let branches = repo.list_branches().unwrap_or_default();
                            json!({
                                "case_id": repo.case_id().to_string(),
                                "name": name,
                                "branches": branches,
                            })
                        })
                        .collect();
                    ToolOutput::ok_json(json!({ "cases": list }))
                }
                CaseWorkspaceAction::OpenOrCreateCase => {
                    let Some(cases_root) = ctx.cases_root.as_deref() else {
                        return ToolOutput::err("未配置 --data-dir 数据目录，无法打开或创建病例");
                    };
                    let Some(raw) = parsed
                        .name_or_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        return ToolOutput::err("open_or_create_case 需要提供非空的 name_or_id");
                    };

                    let (case_name, repo, created_case) = match resolve_or_create_case(cases_root, raw) {
                        Ok(v) => v,
                        Err(e) => return ToolOutput::err(e),
                    };

                    let explicit_branch = parsed
                        .branch
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty());

                    let (branch_handle, created_branch) = if let Some(b_name) = explicit_branch {
                        if let Err(e) = validate_working_branch_name(b_name) {
                            return ToolOutput::err(format!("工作分支名非法: {e}"));
                        }
                        match repo.branch_handle(b_name) {
                            Ok(h) => (h, false),
                            Err(LedgerError::BranchNotFound(_)) => {
                                let main_oid = match repo.main_head_oid() {
                                    Ok(o) => o,
                                    Err(e) => return ToolOutput::err(format!("读取 main HEAD 失败: {e}")),
                                };
                                match repo.create_branch(b_name, main_oid) {
                                    Ok(h) => (h, true),
                                    Err(e) => return ToolOutput::err(format!("创建工作分支失败: {e}")),
                                }
                            }
                            Err(e) => return ToolOutput::err(format!("打开工作分支失败: {e}")),
                        }
                    } else {
                        let b_name = repo.next_default_visit_branch_name();
                        let main_oid = match repo.main_head_oid() {
                            Ok(o) => o,
                            Err(e) => return ToolOutput::err(format!("读取 main HEAD 失败: {e}")),
                        };
                        match repo.create_branch(&b_name, main_oid) {
                            Ok(h) => (h, true),
                            Err(e) => return ToolOutput::err(format!("创建默认工作分支失败: {e}")),
                        }
                    };

                    let head_oid = match branch_handle.head_oid() {
                        Ok(o) => o.to_string(),
                        Err(e) => return ToolOutput::err(format!("读取分支 HEAD 失败: {e}")),
                    };
                    let case_id = repo.case_id().to_string();
                    let branch_name = branch_handle.branch_name().to_string();

                    ctx.update_binding(ActiveCaseBinding {
                        case_id: Some(case_id.clone()),
                        case_name: Some(case_name.clone()),
                        case_repo: Some(repo),
                        branch: Some(branch_handle),
                    });

                    ToolOutput::ok_json(json!({
                        "case_id": case_id,
                        "case_name": case_name,
                        "branch": branch_name,
                        "head_oid": head_oid,
                        "created_case": created_case,
                        "created_branch": created_branch,
                    }))
                }
                CaseWorkspaceAction::CreateBranch => {
                    let binding = ctx.current_binding();
                    let Some(repo) = binding.case_repo.as_ref() else {
                        return ToolOutput::err(
                            "当前未绑定病例仓，请先调用 case_workspace(action=\"open_or_create_case\") 打开或新建病例",
                        );
                    };
                    let Some(b_name) = parsed
                        .branch
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        return ToolOutput::err("create_branch 需要提供非空的 branch 参数");
                    };
                    let main_oid = match repo.main_head_oid() {
                        Ok(o) => o,
                        Err(e) => return ToolOutput::err(format!("读取 main HEAD 失败: {e}")),
                    };
                    let handle = match repo.create_branch(b_name, main_oid) {
                        Ok(h) => h,
                        Err(e) => return ToolOutput::err(format!("创建工作分支失败: {e}")),
                    };
                    let head_oid = match handle.head_oid() {
                        Ok(o) => o.to_string(),
                        Err(e) => return ToolOutput::err(format!("读取分支 HEAD 失败: {e}")),
                    };
                    let case_id = repo.case_id().to_string();
                    let branch_name = handle.branch_name().to_string();
                    let case_name = binding.case_name.clone().or_else(|| {
                        repo.repo_dir()
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(str::to_string)
                    });

                    ctx.update_binding(ActiveCaseBinding {
                        case_id: Some(case_id.clone()),
                        case_name: case_name.clone(),
                        case_repo: Some(repo.clone()),
                        branch: Some(handle),
                    });

                    ToolOutput::ok_json(json!({
                        "case_id": case_id,
                        "case_name": case_name,
                        "branch": branch_name,
                        "head_oid": head_oid,
                        "created_branch": true,
                    }))
                }
                CaseWorkspaceAction::SwitchBranch => {
                    let binding = ctx.current_binding();
                    let Some(repo) = binding.case_repo.clone() else {
                        return ToolOutput::err(
                            "当前未绑定病例仓，请先调用 case_workspace(action=\"open_or_create_case\") 打开或新建病例",
                        );
                    };
                    let Some(b_name) = parsed
                        .branch
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        return ToolOutput::err("switch_branch 需要提供非空的 branch 参数");
                    };
                    if let Err(e) = validate_working_branch_name(b_name) {
                        return ToolOutput::err(format!("工作分支名非法: {e}"));
                    }
                    let handle = match repo.branch_handle(b_name) {
                        Ok(h) => h,
                        Err(LedgerError::BranchNotFound(_)) => {
                            return ToolOutput::err(format!(
                                "工作分支 '{b_name}' 不存在，请改用 case_workspace(action=\"create_branch\", branch=\"{b_name}\") 创建"
                            ))
                        }
                        Err(e) => return ToolOutput::err(format!("打开工作分支失败: {e}")),
                    };
                    let head_oid = match handle.head_oid() {
                        Ok(o) => o.to_string(),
                        Err(e) => return ToolOutput::err(format!("读取分支 HEAD 失败: {e}")),
                    };
                    let case_id = repo.case_id().to_string();
                    let case_name = binding.case_name.clone().or_else(|| {
                        repo.repo_dir()
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(str::to_string)
                    });
                    ctx.update_binding(ActiveCaseBinding {
                        case_id: Some(case_id.clone()),
                        case_name: case_name.clone(),
                        case_repo: Some(repo),
                        branch: Some(handle),
                    });
                    ToolOutput::ok_json(json!({
                        "case_id": case_id,
                        "case_name": case_name,
                        "branch": b_name,
                        "head_oid": head_oid,
                    }))
                }
                CaseWorkspaceAction::DeleteBranch => {
                    let binding = ctx.current_binding();
                    let Some(repo) = binding.case_repo.clone() else {
                        return ToolOutput::err(
                            "当前未绑定病例仓，请先调用 case_workspace(action=\"open_or_create_case\") 打开或新建病例",
                        );
                    };
                    let Some(b_name) = parsed
                        .branch
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        return ToolOutput::err("delete_branch 需要提供非空的 branch 参数");
                    };
                    if let Err(e) = validate_working_branch_name(b_name) {
                        return ToolOutput::err(format!("工作分支名非法: {e}"));
                    }
                    if let Err(e) = repo.delete_branch(b_name) {
                        return ToolOutput::err(format!("删除工作分支失败: {e}"));
                    }
                    let was_active = binding
                        .branch
                        .as_ref()
                        .is_some_and(|h| h.branch_name() == b_name);
                    let case_id = repo.case_id().to_string();
                    let case_name = binding.case_name.clone().or_else(|| {
                        repo.repo_dir()
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(str::to_string)
                    });
                    if was_active {
                        let mut next = binding;
                        next.case_id = Some(case_id.clone());
                        next.case_name = case_name.clone();
                        next.branch = None;
                        ctx.update_binding(next);
                    }
                    ToolOutput::ok_json(json!({
                        "case_id": case_id,
                        "case_name": case_name,
                        "branch": b_name,
                        "was_active": was_active,
                    }))
                }
            }
        })
    }
}

fn scan_cases_in_root(cases_root: &Path) -> Vec<(String, CaseRepo)> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(cases_root) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() || !path.join(".git").exists() {
            continue;
        }
        if let Ok(repo) = CaseRepo::open(&path) {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("case")
                .to_string();
            out.push((name, repo));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn resolve_or_create_case(cases_root: &Path, raw: &str) -> Result<(String, CaseRepo, bool), String> {
    let existing = scan_cases_in_root(cases_root);

    if let Ok(target_id) = raw.parse::<CaseId>() {
        if let Some((name, repo)) = existing.into_iter().find(|(_, r)| r.case_id() == target_id) {
            return Ok((name, repo, false));
        }
        return Err(format!("未找到 case_id 为 '{raw}' 的病例仓"));
    }

    let sanitized = sanitize_case_dir_name(raw);
    let name_matches: Vec<(String, CaseRepo)> = existing
        .iter()
        .filter(|(n, _)| n == raw || n == &sanitized)
        .cloned()
        .collect();
    if name_matches.len() == 1 {
        let (name, repo) = name_matches.into_iter().next().unwrap();
        return Ok((name, repo, false));
    }
    if name_matches.len() > 1 {
        return Err(format!("名称 '{raw}' 匹配到多个病例，请改用 case_id 指定"));
    }

    if raw.len() <= 36 && raw.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        let lower_prefix = raw.to_ascii_lowercase();
        let prefix_matches: Vec<(String, CaseRepo)> = existing
            .into_iter()
            .filter(|(_, r)| {
                r.case_id()
                    .to_string()
                    .to_ascii_lowercase()
                    .starts_with(&lower_prefix)
            })
            .collect();
        if prefix_matches.len() == 1 {
            let (name, repo) = prefix_matches.into_iter().next().unwrap();
            return Ok((name, repo, false));
        }
        if prefix_matches.len() > 1 {
            let candidates: Vec<String> = prefix_matches
                .iter()
                .map(|(n, r)| format!("{} ({n})", &r.case_id().to_string()[..8]))
                .collect();
            return Err(format!(
                "case_id 前缀 '{raw}' 匹配到多个病例，请提供更长前缀: {}",
                candidates.join(", ")
            ));
        }
    }

    fs::create_dir_all(cases_root)
        .map_err(|e| format!("创建病例根目录失败: {e}"))?;
    let mut target = cases_root.join(&sanitized);
    if target.exists() {
        target = cases_root.join(format!("{sanitized}-{}", &uuid::Uuid::new_v4().to_string()[..6]));
    }
    let repo = CaseRepo::init(&target).map_err(|e| format!("初始化新病例仓失败: {e}"))?;
    let final_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&sanitized)
        .to_string();
    Ok((final_name, repo, true))
}

const CASE_READ_MAX_LINES: usize = 300;
const CASE_READ_MAX_BYTES: usize = 24 * 1024;
const CASE_SEARCH_MAX_BYTES: usize = 24 * 1024;
const CASE_SEARCH_LINE_MAX_CHARS: usize = 1200;
const CASE_SEARCH_CONTEXT_LINE_MAX_CHARS: usize = 160;
const CASE_BRANCH_DIFF_MAX_BYTES: usize = 24 * 1024;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CaseReadAction {
    ListFiles,
    ReadFile,
    MainHistory,
    Timeline,
    CommitDiff,
    Search,
    BranchDiff,
    ReadVerifyNote,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CaseReadTarget {
    Main,
    Branch,
}

#[derive(Debug, Deserialize)]
struct CaseReadArgs {
    action: CaseReadAction,
    #[serde(default)]
    target: Option<CaseReadTarget>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    commit_oid: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    start_line: Option<usize>,
    #[serde(default)]
    end_line: Option<usize>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    is_regex: bool,
    #[serde(default)]
    case_sensitive: bool,
    #[serde(default)]
    path_prefix: Option<String>,
    #[serde(default)]
    max_matches: Option<usize>,
}

pub struct CaseReadTool;

/// Pure parameter-contract hint for the common mistaken `case_read` `path` prefixes.
/// It only states the contract; it never strips, rewrites, or retries the path.
fn case_read_path_prefix_hint(path: &str) -> &'static str {
    if path.starts_with("case:") || path.starts_with("@case:") || path.starts_with('@') {
        "（case_read 的 path 无需 case: 或 '@' 前缀）"
    } else {
        ""
    }
}

impl Tool for CaseReadTool {
    fn name(&self) -> &str {
        "case_read"
    }

    fn description(&self) -> &str {
        "只读查询病例仓：列出 main 或当前工作分支文件、读取文件或全文检索、查看 main 第一父链过账历史（含会计三分法 Trailers）、投影 main 只读临床时间线（按 Occurred-At 升序含 effective/corrected_by 标记）、查看提交差异、查看当前工作分支相对 main 的差异与提案状态，或读取提交上的验真备注。"
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list_files", "read_file", "main_history", "timeline", "commit_diff", "search", "branch_diff", "read_verify_note"]
                },
                "target": {
                    "type": "string",
                    "enum": ["main", "branch"],
                    "description": "list_files / read_file / search 目标（默认若在工作分支则为 branch，否则 main）"
                },
                "path": { "type": "string", "description": "read_file 时必填的仓内相对路径" },
                "commit_oid": { "type": "string", "description": "read_verify_note 必填的 40 位十六进制提交 SHA；read_file / commit_diff 可选指定提交" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "main_history 返回条数上限（默认 20）" },
                "start_line": { "type": "integer", "minimum": 1, "description": "read_file 可选起始行号（1-based，含）" },
                "end_line": { "type": "integer", "minimum": 1, "description": "read_file 可选结束行号（1-based，含；单次最多 300 行 / 24 KiB）" },
                "query": { "type": "string", "description": "search 必填：检索关键词或正则表达式" },
                "is_regex": { "type": "boolean", "description": "search 是否按正则表达式匹配（默认 false）" },
                "case_sensitive": { "type": "boolean", "description": "search 是否区分大小写（默认 false）" },
                "path_prefix": { "type": "string", "description": "search 可选限定检索的仓内相对路径前缀" },
                "max_matches": { "type": "integer", "minimum": 1, "maximum": 100, "description": "search 最大返回条数（默认 20，clamp 1..=100）" }
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let binding = ctx.current_binding();
            let Some(case_repo) = binding.case_repo.as_ref() else {
                return ToolOutput::err("当前未绑定病例仓，请先调用 case_workspace(action=\"open_or_create_case\" | \"list_cases\") 打开或新建病例");
            };
            let parsed: CaseReadArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("case_read 参数格式错误: {e}")),
            };

            let target = parsed.target.unwrap_or(if binding.branch.is_some() {
                CaseReadTarget::Branch
            } else {
                CaseReadTarget::Main
            });

            match parsed.action {
                CaseReadAction::ListFiles => match target {
                    CaseReadTarget::Main => match case_repo.list_main_files() {
                        Ok(files) => ToolOutput::ok_json(json!({ "target": "main", "files": files })),
                        Err(e) => ToolOutput::err(format!("列出 main 文件失败: {e}")),
                    },
                    CaseReadTarget::Branch => {
                        let Some(branch) = binding.branch.as_ref() else {
                            return ToolOutput::err("当前未处于工作分支，无法读取 branch（可传 target='main'）");
                        };
                        match branch.list_files() {
                            Ok(files) => ToolOutput::ok_json(json!({
                                "target": "branch",
                                "branch": branch.branch_name(),
                                "files": files
                            })),
                            Err(e) => ToolOutput::err(format!("列出工作分支文件失败: {e}")),
                        }
                    }
                },
                CaseReadAction::ReadFile => {
                    let Some(path) = parsed.path.as_deref() else {
                        return ToolOutput::err("read_file 需要提供 path 参数");
                    };
                    let bytes_res = if let Some(oid_str) = parsed.commit_oid.as_deref() {
                        match gix::ObjectId::from_hex(oid_str.trim().as_bytes()) {
                            Ok(oid) => case_repo.read_file_at_commit(oid, path),
                            Err(e) => return ToolOutput::err(format!("commit_oid 非法: {e}")),
                        }
                    } else {
                        match target {
                            CaseReadTarget::Main => case_repo.read_main_file(path),
                            CaseReadTarget::Branch => {
                                let Some(branch) = binding.branch.as_ref() else {
                                    return ToolOutput::err("当前未处于工作分支，无法读取 branch（可传 target='main'）");
                                };
                                branch.read_file(path)
                            }
                        }
                    };
                    match bytes_res {
                        Ok(Some(bytes)) => {
                            let content = String::from_utf8_lossy(&bytes).into_owned();
                            build_bounded_case_read_output(
                                path,
                                &content,
                                parsed.start_line,
                                parsed.end_line,
                            )
                        }
                        Ok(None) => {
                            let hint = case_read_path_prefix_hint(path);
                            ToolOutput::err(format!("文件 '{path}' 不存在{hint}"))
                        }
                        Err(e) => {
                            let hint = case_read_path_prefix_hint(path);
                            ToolOutput::err(format!("读取文件 '{path}' 失败: {e}{hint}"))
                        }
                    }
                }
                CaseReadAction::MainHistory => {
                    let limit = parsed.limit.unwrap_or(20).clamp(1, 100);
                    match case_repo.main_first_parent_history(limit) {
                        Ok(history) => ToolOutput::ok_json(json!({ "history": history })),
                        Err(e) => ToolOutput::err(format!("读取 main 第一父链历史失败: {e}")),
                    }
                }
                CaseReadAction::Timeline => match case_repo.timeline() {
                    Ok(entries) => ToolOutput::ok_json(json!({
                        "case_id": case_repo.case_id().to_string(),
                        "entries": entries,
                    })),
                    Err(e) => ToolOutput::err(format!("读取临床时间线失败: {e}")),
                },
                CaseReadAction::CommitDiff => {
                    let Some(oid_str) = parsed.commit_oid.as_deref() else {
                        return ToolOutput::err("commit_diff 需要提供 commit_oid 参数");
                    };
                    let oid = match gix::ObjectId::from_hex(oid_str.trim().as_bytes()) {
                        Ok(id) => id,
                        Err(e) => return ToolOutput::err(format!("commit_oid 非法: {e}")),
                    };
                    match compute_commit_diff_json(case_repo.repo_dir(), oid) {
                        Ok(val) => ToolOutput::ok_json(val),
                        Err(e) => ToolOutput::err(format!("读取提交差异失败: {e}")),
                    }
                }
                CaseReadAction::Search => run_case_search(
                    &binding,
                    case_repo,
                    &target,
                    parsed.query.as_deref(),
                    parsed.is_regex,
                    parsed.case_sensitive,
                    parsed.path_prefix.as_deref(),
                    parsed.max_matches,
                ),
                CaseReadAction::BranchDiff => {
                    let Some(branch) = binding.branch.as_ref() else {
                        return ToolOutput::err(
                            "当前未处于工作分支，无法执行 branch_diff：branch_diff 只对比当前工作分支与 main；请先切换到非 main 工作分支",
                        );
                    };
                    run_branch_diff(case_repo, branch.branch_name())
                }
                CaseReadAction::ReadVerifyNote => {
                    run_read_verify_note(case_repo, parsed.commit_oid.as_deref())
                }
            }
        })
    }
}

fn decode_case_search_text(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    if text
        .chars()
        .any(|c| (c as u32) < 0x20 && !matches!(c, '\n' | '\r' | '\t' | '\x0c' | '\x0b'))
    {
        return None;
    }
    Some(text.to_string())
}

fn run_case_search(
    binding: &ActiveCaseBinding,
    case_repo: &CaseRepo,
    target: &CaseReadTarget,
    query: Option<&str>,
    is_regex: bool,
    case_sensitive: bool,
    path_prefix: Option<&str>,
    max_matches: Option<usize>,
) -> ToolOutput {
    let Some(query) = query else {
        return ToolOutput::err("search 需要提供 query 参数");
    };
    let matcher = match TextMatcher::new(query, is_regex, case_sensitive).map_err(|err| match err {
        TextMatcherError::EmptyQuery => "检索关键词不能为空".to_string(),
        TextMatcherError::InvalidRegex(e) => format!("正则表达式无效: {e}"),
    }) {
        Ok(m) => m,
        Err(e) => return ToolOutput::err(format!("case_read search 参数错误: {e}")),
    };
    let max_matches = max_matches.unwrap_or(20).clamp(1, 100);
    let (target_label, branch_handle) = match target {
        CaseReadTarget::Main => ("main", None),
        CaseReadTarget::Branch => {
            let Some(branch) = binding.branch.as_ref() else {
                return ToolOutput::err("当前未处于工作分支，无法检索 branch（可传 target='main'）");
            };
            ("branch", Some(branch))
        }
    };
    let files = match target {
        CaseReadTarget::Main => case_repo.list_main_files(),
        CaseReadTarget::Branch => branch_handle
            .expect("branch target always has a branch handle")
            .list_files(),
    };
    let files = match files {
        Ok(v) => v,
        Err(e) => return ToolOutput::err(format!("读取 {target_label} 文件树失败: {e}")),
    };

    let mut matches: Vec<Value> = Vec::new();
    let mut truncated = false;
    let mut files_searched = 0usize;
    let mut accumulated_bytes = 0usize;
    'files: for entry in files {
        if path_prefix.is_some_and(|prefix| !entry.path.starts_with(prefix)) {
            continue;
        }
        let bytes_res = match target {
            CaseReadTarget::Main => case_repo.read_main_file(&entry.path),
            CaseReadTarget::Branch => branch_handle
                .expect("branch target always has a branch handle")
                .read_file(&entry.path),
        };
        let bytes = match bytes_res {
            Ok(Some(v)) => v,
            Ok(None) => continue,
            Err(e) => {
                return ToolOutput::err(format!(
                    "case_read search 读取文件 '{}' 失败: {e}",
                    entry.path
                ))
            }
        };
        let Some(text) = decode_case_search_text(&bytes) else {
            continue;
        };
        files_searched += 1;
        let normalized_eol = if text.contains('\r') {
            Some(text.replace("\r\n", "\n").replace('\r', "\n"))
        } else {
            None
        };
        let text_ref = normalized_eol.as_deref().unwrap_or(&text);
        let lines: Vec<&str> = if text_ref.is_empty() {
            Vec::new()
        } else {
            text_ref.split('\n').collect()
        };

        for (idx, line) in lines.iter().enumerate() {
            if let Some(match_range) = matcher.find_match_char_range(line) {
                let read_hint = format!("case_read(action=\"read_file\", path=\"{}\")", entry.path);
                let bounded_line = excerpt_long_line(
                    line,
                    Some(match_range),
                    CASE_SEARCH_LINE_MAX_CHARS,
                    &read_hint,
                );
                let snippet = format_snippet(
                    &lines,
                    idx,
                    1,
                    Some(match_range),
                    CASE_SEARCH_LINE_MAX_CHARS,
                    CASE_SEARCH_CONTEXT_LINE_MAX_CHARS,
                    &read_hint,
                );
                let item_bytes = entry.path.len() + bounded_line.len() + snippet.len();
                if matches.len() >= max_matches
                    || (!matches.is_empty()
                        && accumulated_bytes.saturating_add(item_bytes)
                            > CASE_SEARCH_MAX_BYTES)
                {
                    truncated = true;
                    break 'files;
                }
                accumulated_bytes = accumulated_bytes.saturating_add(item_bytes);
                matches.push(json!({
                    "path": entry.path.clone(),
                    "line_number": idx + 1,
                    "line": bounded_line,
                    "snippet": snippet,
                }));
            }
        }
    }

    let returned = matches.len();
    let mut out = json!({
        "target": target_label,
        "files_searched": files_searched,
        "matches": matches,
        "truncated": truncated,
    });
    if truncated {
        out["hint"] = json!(format!(
            "检索结果已达单次返回上限（已返回 {returned} 条，约 {accumulated_bytes} 字节）；请收窄 query、设置 path_prefix 或提高 max_matches（最多 100）后重试；完整原文可按 path 调用 case_read(action=\"read_file\", target=\"{target_label}\", path=\"<path>\") 查看。"
        ));
    }
    ToolOutput::ok_json(out)
}

fn run_branch_diff(case_repo: &CaseRepo, branch_name: &str) -> ToolOutput {
    let raw = match case_repo.branch_diff_against_main(branch_name) {
        Ok(v) => v,
        Err(e) => {
            return ToolOutput::err(format!("读取工作分支相对 main 的差异失败: {e}"))
        }
    };
    let BranchDiffAgainstMain {
        branch,
        main_head,
        branch_head,
        diffs,
        proposal,
        proposal_stale,
    } = raw;
    let total_files = diffs.len();
    let mut bounded: Vec<FileDiffEntry> = Vec::new();
    let mut used_bytes = 0usize;
    let mut truncated = false;
    let mut detail_path: Option<String> = None;
    let mut detail_target = "branch";
    for mut entry in diffs {
        let diff_bytes = entry.unified_diff.as_ref().map_or(0, String::len);
        let remaining = CASE_BRANCH_DIFF_MAX_BYTES.saturating_sub(used_bytes);
        if diff_bytes <= remaining {
            used_bytes += diff_bytes;
            bounded.push(entry);
            continue;
        }
        truncated = true;
        if entry.kind == DiffChangeKind::Deleted {
            detail_target = "main";
        }
        if bounded.is_empty() && remaining > 0 {
            if let Some(text) = entry.unified_diff.take() {
                let cut = truncate_utf8_case_diff(&text, remaining);
                if cut > 0 {
                    entry.unified_diff = Some(text[..cut].to_string());
                }
            }
            detail_path = Some(entry.path.clone());
            bounded.push(entry);
        } else {
            detail_path = Some(entry.path);
        }
        break;
    }

    let example_path = detail_path
        .or_else(|| bounded.last().map(|entry| entry.path.clone()))
        .unwrap_or_default();
    let mut out = json!({
        "branch": branch,
        "main_head": main_head,
        "branch_head": branch_head,
        "total_files": total_files,
        "diffs": bounded,
        "truncated": truncated,
        "proposal": proposal,
        "proposal_stale": proposal_stale,
    });
    if truncated {
        out["hint"] = json!(format!(
            "diff 文本超过单次返回上限（{CASE_BRANCH_DIFF_MAX_BYTES} 字节，共 {total_files} 个变更文件）；完整内容请按 path 调用 case_read(action=\"read_file\", target=\"{detail_target}\", path=\"{example_path}\") 查看。"
        ));
    }
    ToolOutput::ok_json(out)
}

fn truncate_utf8_case_diff(text: &str, max_bytes: usize) -> usize {
    if text.len() <= max_bytes {
        return text.len();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn run_read_verify_note(case_repo: &CaseRepo, commit_oid: Option<&str>) -> ToolOutput {
    let Some(raw) = commit_oid.map(str::trim).filter(|s| !s.is_empty()) else {
        return ToolOutput::err("read_verify_note 需要提供 commit_oid 参数");
    };
    if raw.len() != 40 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return ToolOutput::err(format!(
            "commit_oid 非法：read_verify_note 需要 40 位十六进制 SHA（收到 '{raw}'）"
        ));
    }
    let oid = match gix::ObjectId::from_hex(raw.as_bytes()) {
        Ok(id) => id,
        Err(e) => return ToolOutput::err(format!("commit_oid 非法: {e}")),
    };
    match case_repo.read_verify_note_for_commit(oid) {
        Ok(report) => ToolOutput::ok_json(json!({
            "commit_oid": oid.to_string(),
            "found": report.is_some(),
            "report": report,
        })),
        Err(e) => ToolOutput::err(format!("读取提交验真备注失败: {e}")),
    }
}

fn compute_commit_diff_json(
    repo_dir: &std::path::Path,
    commit_oid: gix::ObjectId,
) -> Result<Value, String> {
    use gix::bstr::ByteSlice;
    use gix::object::tree::diff::ChangeDetached;

    let repo = gix::ThreadSafeRepository::open_opts(
        repo_dir,
        crate::ledger::isolated_open_options(),
    )
    .map_err(|e| format!("打开病例仓失败: {e}"))?
    .to_thread_local();

    let commit = repo
        .find_commit(commit_oid)
        .map_err(|e| format!("查找提交 {commit_oid} 失败: {e}"))?;
    let new_tree = commit.tree().map_err(|e| format!("读取提交树失败: {e}"))?;
    let old_tree = match commit.parent_ids().next() {
        Some(parent_id) => repo
            .find_commit(parent_id)
            .map_err(|e| format!("读取父提交失败: {e}"))?
            .tree()
            .map_err(|e| format!("读取父提交树失败: {e}"))?,
        None => repo.empty_tree(),
    };

    let changes = repo
        .diff_tree_to_tree(Some(&old_tree), Some(&new_tree), None)
        .map_err(|e| format!("计算提交差异失败: {e}"))?;

    let items: Vec<Value> = changes
        .into_iter()
        .filter_map(|ch| match ch {
            ChangeDetached::Addition { location, entry_mode, .. } if !entry_mode.is_tree() => {
                Some(json!({ "kind": "added", "path": location.to_str_lossy() }))
            }
            ChangeDetached::Deletion { location, entry_mode, .. } if !entry_mode.is_tree() => {
                Some(json!({ "kind": "deleted", "path": location.to_str_lossy() }))
            }
            ChangeDetached::Modification { location, entry_mode, .. } if !entry_mode.is_tree() => {
                Some(json!({ "kind": "modified", "path": location.to_str_lossy() }))
            }
            ChangeDetached::Rewrite { source_location, location, entry_mode, .. } if !entry_mode.is_tree() => {
                Some(json!({
                    "kind": "renamed",
                    "old_path": source_location.to_str_lossy(),
                    "path": location.to_str_lossy()
                }))
            }
            _ => None,
        })
        .collect();

    Ok(json!({
        "commit_oid": commit_oid.to_string(),
        "changes": items
    }))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WriteOpAction {
    Upsert,
    Delete,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteOpInput {
    action: WriteOpAction,
    path: String,
    #[serde(default)]
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposalInput {
    kind: ClinicalKind,
    occurred_at: String,
    #[serde(default)]
    corrects_commit: Option<String>,
    summary: String,
    #[serde(default)]
    claims: Vec<CheckSpec>,
}

fn claims_schema() -> Value {
    json!({
        "type": "array",
        "description": "可选：当前病历依赖的客观主张纯值快照（verify_quote / calc / date_diff）。declared_at_head 记录保存时的分支 HEAD；非空 claims 的 declared_at_head 与当前分支 HEAD 不一致时，门禁将该快照视为过期并标为 UNVERIFIED。",
        "items": {
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "kind": { "const": "verify_quote" },
                        "id": { "type": "string" },
                        "rel_path": { "type": "string" },
                        "quote": { "type": "string" },
                        "expected_sha256": { "type": "string" }
                    },
                    "required": ["kind", "id", "rel_path", "quote"],
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": {
                        "kind": { "const": "calc" },
                        "id": { "type": "string" },
                        "expression": { "type": "string" },
                        "expected_result": { "type": "string" },
                        "precision": { "type": "integer", "minimum": 0, "maximum": 12 }
                    },
                    "required": ["kind", "id", "expression"],
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": {
                        "kind": { "const": "date_diff" },
                        "id": { "type": "string" },
                        "occurred_at": { "type": "string" },
                        "reference_date": { "type": "string" },
                        "window_days": { "type": "integer", "minimum": 0 },
                        "window_range": {
                            "type": "array",
                            "items": { "type": "integer" },
                            "minItems": 2,
                            "maxItems": 2
                        }
                    },
                    "required": ["kind", "id", "occurred_at", "reference_date"],
                    "additionalProperties": false
                }
            ]
        }
    })
}

fn proposal_schema() -> Value {
    json!({
        "type": "object",
        "description": "可选更新 AI 起草的合并提案草稿（存储在业务文件树之外）；保存时 declared_at_head 写入当前新分支 HEAD。",
        "properties": {
            "kind": { "type": "string", "enum": ["visit", "estimate-change", "correction"] },
            "occurred_at": { "type": "string" },
            "corrects_commit": { "type": "string" },
            "summary": { "type": "string" },
            "claims": claims_schema()
        },
        "required": ["kind", "occurred_at", "summary"],
        "additionalProperties": false
    })
}

fn validate_claim_specs(claims: &[CheckSpec]) -> Result<(), String> {
    if claims.iter().any(|s| matches!(s, CheckSpec::Custom { .. })) {
        return Err("proposal.claims 仅支持 verify_quote / calc / date_diff 纯值项".to_string());
    }
    Ok(())
}

fn evaluate_claims_report(
    ctx: &ToolContext,
    branch_head: &str,
    claims: &[CheckSpec],
) -> VerifyReport {
    let evaluator = CompositeCheckEvaluator::new(ctx.source_root.clone());
    let results = claims.iter().map(|s| evaluator.evaluate(s)).collect();
    VerifyReport::from_results(branch_head.to_string(), claims.to_vec(), results)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseWriteArgs {
    #[serde(default)]
    ops: Vec<WriteOpInput>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    action: Option<WriteOpAction>,
    #[serde(default)]
    commit_message: Option<String>,
    #[serde(default)]
    proposal: Option<ProposalInput>,
}

pub struct CaseWriteTool;

impl Tool for CaseWriteTool {
    fn name(&self) -> &str {
        "case_write"
    }

    fn description(&self) -> &str {
        "在当前非 main 工作分支自由写入、更新或删除病历文件（纯 ODB 提交，不设目录或表单枷锁），并可选更新合并提案草稿。"
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::WriteBranch
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "ops": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "action": { "type": "string", "enum": ["upsert", "delete"] },
                            "path": { "type": "string" },
                            "content": { "type": "string" }
                        },
                        "required": ["action", "path"],
                        "additionalProperties": false
                    }
                },
                "path": { "type": "string", "description": "单文件快捷写入路径（与 ops 二选一）" },
                "content": { "type": "string", "description": "单文件快捷写入内容" },
                "action": { "type": "string", "enum": ["upsert", "delete"] },
                "commit_message": { "type": "string", "description": "分支提交说明" },
                "proposal": proposal_schema()
            },
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let binding = ctx.current_binding();
            let Some(branch) = binding.branch.as_ref() else {
                if binding.case_repo.is_none() {
                    return ToolOutput::err("权限拒绝：当前未绑定病例仓，禁止写入病例；请先调用 case_workspace(action=\"open_or_create_case\") 打开或新建病例并开启工作分支");
                }
                return ToolOutput::err("权限拒绝：当前处于 main 只读态（未绑定非 main 工作分支），禁止写入病例；请先调用 case_workspace(action=\"create_branch\") 创建工作分支");
            };
            let parsed: CaseWriteArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("case_write 参数格式错误: {e}")),
            };
            if let Some(prop) = parsed.proposal.as_ref() {
                if let Err(e) = validate_claim_specs(&prop.claims) {
                    return ToolOutput::err(e);
                }
            }

            let mut file_ops = Vec::new();
            for op in parsed.ops {
                match op.action {
                    WriteOpAction::Upsert => {
                        let Some(content) = op.content else {
                            return ToolOutput::err(format!("upsert '{}' 需要提供 content", op.path));
                        };
                        file_ops.push(BranchFileOp::Upsert {
                            path: op.path,
                            content: content.into_bytes(),
                        });
                    }
                    WriteOpAction::Delete => {
                        file_ops.push(BranchFileOp::Delete { path: op.path });
                    }
                }
            }
            if parsed.path.is_none() && (parsed.content.is_some() || parsed.action.is_some()) {
                return ToolOutput::err(
                    "case_write 参数不完整：提供了 content 或 action 但缺少必填字段 path（请补充文件名 path，或使用 ops 数组），本次未写入文件。",
                );
            }

            if let Some(path) = parsed.path {
                if path.trim().is_empty() {
                    return ToolOutput::err("case_write 参数错误：path 不能为空");
                }
                match parsed.action.unwrap_or(WriteOpAction::Upsert) {
                    WriteOpAction::Upsert => {
                        let Some(content) = parsed.content else {
                            return ToolOutput::err(format!("upsert '{path}' 需要提供 content"));
                        };
                        file_ops.push(BranchFileOp::Upsert {
                            path,
                            content: content.into_bytes(),
                        });
                    }
                    WriteOpAction::Delete => {
                        file_ops.push(BranchFileOp::Delete { path });
                    }
                }
            }

            if file_ops.is_empty() && parsed.proposal.is_none() {
                return ToolOutput::err("case_write 至少需要提供文件变更（ops/path）或 proposal");
            }

            let mut new_head_oid = match branch.head_oid() {
                Ok(oid) => oid,
                Err(e) => return ToolOutput::err(format!("读取分支 HEAD 失败: {e}")),
            };

            let files_touched: Vec<String> = file_ops
                .iter()
                .map(|op| match op {
                    BranchFileOp::Upsert { path, .. } | BranchFileOp::Delete { path } => {
                        path.clone()
                    }
                })
                .collect();

            if !file_ops.is_empty() {
                let msg = parsed
                    .commit_message
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Update working branch");
                new_head_oid = match branch.commit_changes(new_head_oid, &file_ops, msg) {
                    Ok(oid) => oid,
                    Err(e) => return ToolOutput::err(format!("写入工作分支失败: {e}")),
                };
            }

            let saved_proposal = if let Some(prop) = parsed.proposal {
                let declared_at_head = new_head_oid.to_string();
                match branch.save_merge_proposal_draft(
                    prop.kind,
                    prop.occurred_at,
                    prop.corrects_commit,
                    prop.summary,
                    declared_at_head,
                    prop.claims,
                ) {
                    Ok(draft) => Some(draft),
                    Err(e) => return ToolOutput::err(format!("保存合并提案草稿失败: {e}")),
                }
            } else {
                None
            };

            let claims_report = saved_proposal.as_ref().and_then(|draft| {
                (!draft.claims.is_empty()).then(|| {
                    evaluate_claims_report(ctx, &new_head_oid.to_string(), &draft.claims)
                })
            });
            let mut out = json!({
                "branch": branch.branch_name(),
                "head_oid": new_head_oid.to_string(),
                "files_written": files_touched,
                "proposal": saved_proposal
            });
            if let Some(report) = claims_report {
                out["claims_report"] = serde_json::to_value(report).unwrap_or(Value::Null);
            }
            ToolOutput::ok_json(out)
        })
    }
}

fn logical_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    lines
}

fn build_bounded_case_read_output(
    path: &str,
    raw_content: &str,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> ToolOutput {
    let start = start_line.unwrap_or(1);
    if start == 0 {
        return ToolOutput::err("case_read 参数错误：start_line 必须 >= 1");
    }
    if let Some(end) = end_line {
        if end < start {
            return ToolOutput::err(format!(
                "case_read 参数错误：end_line ({end}) 不能小于 start_line ({start})"
            ));
        }
    }

    let normalized_buf = if raw_content.contains('\r') {
        Some(raw_content.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        None
    };
    let text_ref = normalized_buf.as_deref().unwrap_or(raw_content);
    let all_lines = logical_lines(text_ref);
    let total_lines = all_lines.len();

    if total_lines == 0 {
        return ToolOutput::ok_json(json!({
            "path": path,
            "content": "",
            "total_lines": 0,
            "start_line": start,
            "end_line": 0,
            "truncated": false,
            "hint": null
        }));
    }

    if start_line.is_none()
        && end_line.is_none()
        && total_lines <= CASE_READ_MAX_LINES
        && raw_content.len() <= CASE_READ_MAX_BYTES
    {
        return ToolOutput::ok_json(json!({
            "path": path,
            "content": raw_content,
            "total_lines": total_lines,
            "start_line": 1,
            "end_line": total_lines,
            "truncated": false,
            "hint": null
        }));
    }

    let requested_end = end_line.unwrap_or(total_lines).min(total_lines);
    let mut selected: Vec<&str> = Vec::new();
    let mut acc_bytes = 0usize;
    if start <= total_lines {
        for ln in start..=requested_end {
            let line = all_lines[ln - 1];
            let line_bytes = line.len();
            if !selected.is_empty()
                && (selected.len() >= CASE_READ_MAX_LINES
                    || acc_bytes.saturating_add(line_bytes) > CASE_READ_MAX_BYTES)
            {
                break;
            }
            acc_bytes = acc_bytes.saturating_add(line_bytes);
            selected.push(line);
        }
    }

    let out_of_range = start > total_lines;
    let actual_end = if out_of_range {
        0
    } else if selected.is_empty() {
        requested_end
    } else {
        start + selected.len() - 1
    };
    let truncated = !out_of_range && actual_end < requested_end;
    let hint = if out_of_range {
        Some(format!(
            "文件 '{path}' 共 {total_lines} 行，请求的 start_line={start} 超出文件末尾，请将行号调整到 1..={total_lines}"
        ))
    } else if truncated {
        Some(format!(
            "文件 '{path}' 共 {total_lines} 行，本次仅返回 {start}..{actual_end} 行；请调用 case_read(action=\"read_file\", path=\"{path}\", start_line={}) 续读",
            actual_end + 1
        ))
    } else {
        None
    };

    ToolOutput::ok_json(json!({
        "path": path,
        "content": selected.join("\n"),
        "total_lines": total_lines,
        "start_line": start,
        "end_line": actual_end,
        "truncated": truncated,
        "hint": hint
    }))
}

fn format_compact_edit_diff(before: &str, old_string: &str, new_string: &str) -> String {
    let prefix_bytes = before.find(old_string).unwrap_or(0);
    let start_line_0 = before[..prefix_bytes].matches('\n').count();
    let before_lines: Vec<&str> = before
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let old_line_count = old_string.matches('\n').count() + 1;

    let ctx_before_start = start_line_0.saturating_sub(2);
    let after_end_idx = (start_line_0 + old_line_count + 2).min(before_lines.len());

    let mut out = Vec::new();
    out.push(format!("@@ line {} @@", start_line_0 + 1));
    for (idx, line) in before_lines
        .iter()
        .enumerate()
        .take(start_line_0)
        .skip(ctx_before_start)
    {
        out.push(format!("  {} | {}", idx + 1, line));
    }
    for line in old_string
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
    {
        out.push(format!("- {line}"));
    }
    for line in new_string
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
    {
        out.push(format!("+ {line}"));
    }
    for (idx, line) in before_lines
        .iter()
        .enumerate()
        .take(after_end_idx)
        .skip(start_line_0 + old_line_count)
    {
        out.push(format!("  {} | {}", idx + 1, line));
    }
    out.join("\n")
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseEditArgs {
    path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    commit_message: Option<String>,
    #[serde(default)]
    proposal: Option<ProposalInput>,
}

pub struct CaseEditTool;

impl Tool for CaseEditTool {
    fn name(&self) -> &str {
        "case_edit"
    }

    fn description(&self) -> &str {
        "在当前非 main 工作分支对已有病历文件执行局部精确唯一替换（old_string 必须精确匹配 1 次，0 次或多次匹配报错回喂），避免长病历整篇重写。"
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::WriteBranch
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "目标病历文件仓内相对路径" },
                "old_string": { "type": "string", "description": "待替换的精确原文片段（必须在文件中唯一匹配 1 次）" },
                "new_string": { "type": "string", "description": "替换后的新文本（可为空字符串表示删除该片段）" },
                "commit_message": { "type": "string", "description": "可选分支提交说明" },
                "proposal": proposal_schema()
            },
            "required": ["path", "old_string", "new_string"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let binding = ctx.current_binding();
            let Some(branch) = binding.branch.as_ref() else {
                if binding.case_repo.is_none() {
                    return ToolOutput::err("权限拒绝：当前未绑定病例仓，禁止编辑病例；请先调用 case_workspace(action=\"open_or_create_case\") 打开或新建病例并开启工作分支");
                }
                return ToolOutput::err("权限拒绝：当前处于 main 只读态（未绑定非 main 工作分支），禁止编辑病例；请先调用 case_workspace(action=\"create_branch\") 创建工作分支");
            };
            let parsed: CaseEditArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("case_edit 参数格式错误: {e}")),
            };
            if let Some(prop) = parsed.proposal.as_ref() {
                if let Err(e) = validate_claim_specs(&prop.claims) {
                    return ToolOutput::err(e);
                }
            }
            if parsed.path.trim().is_empty() {
                return ToolOutput::err("case_edit 参数错误：path 不能为空");
            }
            if parsed.old_string.is_empty() {
                return ToolOutput::err("case_edit 参数错误：old_string 不能为空");
            }
            if parsed.old_string == parsed.new_string {
                return ToolOutput::err("case_edit 参数错误：new_string 与 old_string 相同，无需修改");
            }

            let raw_bytes = match branch.read_file(&parsed.path) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => {
                    return ToolOutput::err(format!(
                        "未在当前工作分支找到文件 '{}'，若需新建请使用 case_write",
                        parsed.path
                    ))
                }
                Err(e) => return ToolOutput::err(format!("读取文件 '{}' 失败: {e}", parsed.path)),
            };

            let content = match String::from_utf8(raw_bytes) {
                Ok(s) => s,
                Err(e) => {
                    return ToolOutput::err(format!(
                        "文件 '{}' 不是合法 UTF-8 文本，无法执行局部精确替换: {e}",
                        parsed.path
                    ))
                }
            };

            let match_count = content.matches(&parsed.old_string).count();
            if match_count == 0 {
                return ToolOutput::err(format!(
                    "未在 '{}' 中找到精确匹配的 old_string，请先用 case_read 核对原文再重试",
                    parsed.path
                ));
            }
            if match_count >= 2 {
                return ToolOutput::err(format!(
                    "old_string 在 '{}' 中匹配到 {} 处，不唯一；请补充更多前后上下文使其唯一",
                    parsed.path, match_count
                ));
            }

            let lines_before = logical_lines(&content).len();
            let updated = content.replacen(&parsed.old_string, &parsed.new_string, 1);
            let lines_after = logical_lines(&updated).len();
            let diff = format_compact_edit_diff(&content, &parsed.old_string, &parsed.new_string);

            let head_oid = match branch.head_oid() {
                Ok(oid) => oid,
                Err(e) => return ToolOutput::err(format!("读取分支 HEAD 失败: {e}")),
            };
            let msg = parsed
                .commit_message
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("Edit {}", parsed.path));

            let new_head_oid = match branch.commit_changes(
                head_oid,
                &[BranchFileOp::Upsert {
                    path: parsed.path.clone(),
                    content: updated.into_bytes(),
                }],
                &msg,
            ) {
                Ok(oid) => oid,
                Err(e) => return ToolOutput::err(format!("提交工作分支编辑失败: {e}")),
            };

            let saved_proposal = if let Some(prop) = parsed.proposal {
                let declared_at_head = new_head_oid.to_string();
                match branch.save_merge_proposal_draft(
                    prop.kind,
                    prop.occurred_at,
                    prop.corrects_commit,
                    prop.summary,
                    declared_at_head,
                    prop.claims,
                ) {
                    Ok(draft) => Some(draft),
                    Err(e) => return ToolOutput::err(format!("保存合并提案草稿失败: {e}")),
                }
            } else {
                None
            };

            let claims_report = saved_proposal.as_ref().and_then(|draft| {
                (!draft.claims.is_empty()).then(|| {
                    evaluate_claims_report(ctx, &new_head_oid.to_string(), &draft.claims)
                })
            });
            let mut out = json!({
                "commit_oid": new_head_oid.to_string(),
                "branch": branch.branch_name(),
                "path": parsed.path,
                "lines_before": lines_before,
                "lines_after": lines_after,
                "diff": diff,
                "proposal": saved_proposal
            });
            if let Some(report) = claims_report {
                out["claims_report"] = serde_json::to_value(report).unwrap_or(Value::Null);
            }
            ToolOutput::ok_json(out)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::ConfirmMergeRequest;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "clinical-os-case-tools-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[tokio::test]
    async fn case_read_timeline_orders_by_occurred_at_and_marks_corrections() {
        let dir = temp_dir("timeline");
        let repo = CaseRepo::init(&dir).unwrap();
        let evaluator = CompositeCheckEvaluator::new(None);

        let main0 = repo.main_head_oid().unwrap();
        let b1 = repo.create_branch("visit-late", main0).unwrap();
        let h1 = b1
            .write_file(main0, "visit_late.md", "业务时间较晚的记录\n", "draft late")
            .unwrap();
        let m1 = repo
            .main_gate()
            .confirm_and_merge(
                ConfirmMergeRequest::new(
                    "visit-late",
                    h1,
                    main0,
                    ClinicalKind::Visit,
                    "2026-12-18T10:00:00Z",
                    "tester",
                    "sess-tl",
                    "较晚业务时间就诊",
                ),
                &evaluator,
                None,
            )
            .unwrap();

        let main1 = repo.main_head_oid().unwrap();
        let b2 = repo.create_branch("visit-early", main1).unwrap();
        let h2 = b2
            .write_file(main1, "visit_early.md", "业务时间较早的记录\n", "draft early")
            .unwrap();
        let m2 = repo
            .main_gate()
            .confirm_and_merge(
                ConfirmMergeRequest::new(
                    "visit-early",
                    h2,
                    main1,
                    ClinicalKind::Visit,
                    "2026-12-16T09:00:00Z",
                    "tester",
                    "sess-tl",
                    "较早业务时间就诊",
                ),
                &evaluator,
                None,
            )
            .unwrap();

        let main2 = repo.main_head_oid().unwrap();
        let b3 = repo.create_branch("corr-early", main2).unwrap();
        let h3 = b3
            .write_file(
                main2,
                "visit_early_corr.md",
                "冲正较早业务时间记录\n",
                "draft correction",
            )
            .unwrap();
        let mut corr_req = ConfirmMergeRequest::new(
            "corr-early",
            h3,
            main2,
            ClinicalKind::Correction,
            "2026-12-19T08:00:00Z",
            "tester",
            "sess-tl",
            "冲正较早记录",
        );
        corr_req.corrects_commit = Some(m2.merge_commit_oid.clone());
        let m3 = repo
            .main_gate()
            .confirm_and_merge(corr_req, &evaluator, None)
            .unwrap();

        let ctx = ToolContext {
            case_repo: Some(repo.clone()),
            ..ToolContext::default()
        };
        let tool = CaseReadTool;
        assert_eq!(tool.access(), ToolAccess::ReadOnly);

        let out = tool
            .execute(json!({ "action": "timeline", "limit": 1 }), &ctx)
            .await;
        assert!(!out.is_error, "unexpected error: {}", out.content);
        let v: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(v["case_id"], repo.case_id().to_string());
        let entries = v["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 3);

        assert_eq!(entries[0]["commit_oid"], m2.merge_commit_oid);
        assert_eq!(entries[0]["effective"], false);
        assert_eq!(entries[0]["corrected_by"], json!([m3.merge_commit_oid]));

        assert_eq!(entries[1]["commit_oid"], m1.merge_commit_oid);
        assert_eq!(entries[1]["effective"], true);
        assert_eq!(entries[1]["corrected_by"], json!([]));

        assert_eq!(entries[2]["commit_oid"], m3.merge_commit_oid);
        assert_eq!(entries[2]["kind"], "correction");
        assert_eq!(entries[2]["corrects_commit"], m2.merge_commit_oid);
        assert_eq!(entries[2]["effective"], true);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn case_read_read_file_out_of_range_returns_zero_end_line_and_hint() {
        let dir = temp_dir("read_file_oor");
        let repo = CaseRepo::init(&dir).unwrap();
        let main0 = repo.main_head_oid().unwrap();
        let branch = repo.create_branch("visit-oor", main0).unwrap();
        branch
            .write_file(main0, "notes.md", "第一行\n第二行\n第三行\n", "seed notes")
            .unwrap();

        let ctx = ToolContext {
            case_repo: Some(repo),
            branch: Some(branch),
            ..ToolContext::default()
        };
        let tool = CaseReadTool;

        for args in [
            json!({ "action": "read_file", "path": "notes.md", "start_line": 10 }),
            json!({ "action": "read_file", "path": "notes.md", "start_line": 10, "end_line": 20 }),
        ] {
            let out = tool.execute(args, &ctx).await;
            assert!(!out.is_error, "unexpected error: {}", out.content);
            let v: Value = serde_json::from_str(&out.content).unwrap();
            assert_eq!(v["path"], "notes.md");
            assert_eq!(v["content"], "");
            assert_eq!(v["total_lines"], 3);
            assert_eq!(v["start_line"], 10);
            assert_eq!(v["end_line"], 0);
            assert_eq!(v["truncated"], false);
            let hint = v["hint"]
                .as_str()
                .expect("out-of-range read_file must include hint");
            assert!(hint.contains("共 3 行"));
            assert!(hint.contains("start_line=10"));
            assert!(hint.contains("1..=3"));
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
