use std::io::IsTerminal;

use crate::agent::compact::effective_context_tokens;
use crate::config::ColorMode;
use crate::engine::{BranchFilesSnapshot, BranchPreview, CaseDetail, CaseSummary, PluginSummary};
use crate::ledger::{
    BranchInfo, CheckStatus, ConfirmMergeOutcome, MainCommitSummary, TimelineEntry, VerifyReport,
};
use crate::protocol::TokenUsage;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy)]
pub struct AnsiPalette {
    pub enabled: bool,
}

impl AnsiPalette {
    pub fn for_stdout(mode: ColorMode) -> Self {
        let enabled = match mode {
            ColorMode::Always => true,
            ColorMode::Never => false,
            ColorMode::Auto => std::io::stdout().is_terminal(),
        };
        Self { enabled }
    }

    pub fn for_stderr(mode: ColorMode) -> Self {
        let enabled = match mode {
            ColorMode::Always => true,
            ColorMode::Never => false,
            ColorMode::Auto => std::io::stderr().is_terminal(),
        };
        Self { enabled }
    }

    fn wrap(&self, code: &str, text: &str) -> String {
        if self.enabled {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    pub fn bold(&self, text: &str) -> String {
        self.wrap("1", text)
    }

    pub fn dim(&self, text: &str) -> String {
        self.wrap("2", text)
    }

    pub fn gray(&self, text: &str) -> String {
        self.wrap("90", text)
    }

    pub fn red(&self, text: &str) -> String {
        self.wrap("31", text)
    }

    pub fn green(&self, text: &str) -> String {
        self.wrap("32", text)
    }

    pub fn yellow(&self, text: &str) -> String {
        self.wrap("33", text)
    }

    pub fn cyan(&self, text: &str) -> String {
        self.wrap("36", text)
    }
}

pub fn display_width(s: &str) -> usize {
    s.width()
}

pub fn pad_right_display_width(s: &str, target_width: usize) -> String {
    let w = display_width(s);
    if w >= target_width {
        s.to_string()
    } else {
        format!("{s}{}", " ".repeat(target_width - w))
    }
}

pub fn truncate_summary(raw: &str, max_chars: usize) -> String {
    let single_line = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let count = single_line.chars().count();
    if count <= max_chars {
        single_line
    } else {
        let prefix: String = single_line.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}

pub fn short_oid(oid: &str) -> &str {
    match oid.char_indices().nth(8) {
        Some((index, _)) => &oid[..index],
        None => oid,
    }
}

pub fn render_cases_list(cases: &[CaseSummary], in_repl: bool, p: &AnsiPalette) -> String {
    if cases.is_empty() {
        let msg = if in_repl {
            "暂无病例仓（可用 `/case new <名称>` 新建）。"
        } else {
            "暂无病例仓（可用 `clinical-os case create <名称>` 新建）。"
        };
        return p.dim(msg);
    }
    let mut lines = Vec::new();
    for c in cases {
        let id8 = short_oid(&c.case_id);
        let main8 = short_oid(&c.main_head);
        let branch_names: Vec<&str> = c
            .branches
            .iter()
            .filter(|b| !b.is_main)
            .map(|b| b.name.as_str())
            .collect();
        let br_str = if branch_names.is_empty() {
            p.dim("仅 main")
        } else {
            p.cyan(&branch_names.join(", "))
        };
        lines.push(format!(
            "{}  {}  main:{}  [{}]",
            p.bold(id8),
            c.name,
            p.gray(main8),
            br_str
        ));
    }
    lines.join("\n")
}

pub fn render_case_detail(detail: &CaseDetail, p: &AnsiPalette) -> String {
    let mut out = Vec::new();
    out.push(format!(
        "{} {} ({})",
        p.bold(&detail.name),
        p.dim(&detail.case_id),
        p.gray(&format!("main={}", short_oid(&detail.main_head)))
    ));
    if !detail.stale_locks.is_empty() {
        out.push(p.yellow(&format!(
            "警告：检测到 {} 个陈旧锁文件",
            detail.stale_locks.len()
        )));
    }
    out.push(format!(
        "分支 ({}): {}",
        detail.branches.len(),
        detail
            .branches
            .iter()
            .map(|b| if b.is_main {
                format!("{}*", b.name)
            } else {
                b.name.clone()
            })
            .collect::<Vec<_>>()
            .join(", ")
    ));
    out.push(format!(
        "main 文件 ({}): {}",
        detail.main_files.len(),
        if detail.main_files.is_empty() {
            "(空)".to_string()
        } else {
            detail
                .main_files
                .iter()
                .map(|f| f.path.clone())
                .collect::<Vec<_>>()
                .join(", ")
        }
    ));
    if !detail.main_history.is_empty() {
        out.push(String::new());
        out.push(p.bold("main 过账历史："));
        out.push(render_main_history(&detail.main_history, p));
    }
    out.join("\n")
}

pub fn render_branches_list(branches: &[BranchInfo], p: &AnsiPalette) -> String {
    if branches.is_empty() {
        return p.dim("无分支。");
    }
    branches
        .iter()
        .map(|b| {
            let tag = if b.is_main { p.green(" [只读]") } else { String::new() };
            format!(
                "{}{}  {}",
                p.bold(&b.name),
                tag,
                p.gray(short_oid(&b.head_oid))
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn render_branch_files(snap: &BranchFilesSnapshot, p: &AnsiPalette) -> String {
    let mut out = Vec::new();
    let mode = if snap.read_only {
        p.yellow("只读")
    } else {
        p.green("工作分支")
    };
    let head = snap
        .head_oid
        .as_deref()
        .map(|h| format!(" @ {}", short_oid(h)))
        .unwrap_or_default();
    out.push(format!("{} [{}]{}", p.bold(&snap.branch), mode, p.gray(&head)));
    if snap.files.is_empty() {
        out.push(p.dim("  (暂无文件)"));
    } else {
        for f in &snap.files {
            out.push(format!(
                "  {} ({} B)",
                p.cyan(&f.path),
                f.size
            ));
            for line in f.content.lines().take(20) {
                out.push(format!("    {}", p.dim(line)));
            }
            if f.content.lines().count() > 20 {
                out.push(p.dim("    ..."));
            }
        }
    }
    if let Some(draft) = snap.proposal_draft.as_ref() {
        out.push(format!(
            "{} kind={} occurred_at={} summary={}",
            p.bold("预填提案:"),
            draft.kind,
            draft.occurred_at,
            draft.summary
        ));
    }
    out.join("\n")
}

/// Render a `main` files snapshot as one deterministic Markdown document.
/// Files are ordered by path; each body is kept verbatim under its own heading.
pub fn render_main_export(snapshot: &BranchFilesSnapshot) -> String {
    let mut files: Vec<_> = snapshot.files.iter().collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut out = String::from("# Clinical-OS · main\n");
    for file in files {
        out.push_str("\n---\n\n## ");
        out.push_str(&file.path);
        out.push_str("\n\n");
        out.push_str(&file.content);
        if !file.content.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

pub fn render_main_history(history: &[MainCommitSummary], p: &AnsiPalette) -> String {
    if history.is_empty() {
        return p.dim("暂无 main 过账记录。");
    }
    let mut lines = Vec::new();
    for h in history {
        let (kind, occ, who, ver) = match h.trailers.as_ref() {
            Some(t) => (
                t.kind.as_str(),
                t.occurred_at.as_str(),
                t.confirmed_by.as_str(),
                t.verified_summary.as_str(),
            ),
            None => ("init", "-", "-", "-"),
        };
        lines.push(format!(
            "{} [{}] {} | {} | {} | {}",
            p.bold(short_oid(&h.commit_oid)),
            p.cyan(kind),
            h.subject,
            p.dim(occ),
            p.dim(who),
            p.gray(ver)
        ));
    }
    lines.join("\n")
}

pub fn render_timeline(entries: &[TimelineEntry], p: &AnsiPalette) -> String {
    if entries.is_empty() {
        return p.dim("暂无临床时间线记录（main 第一父链无可识别过账）。");
    }
    let effective: Vec<&TimelineEntry> = entries.iter().filter(|entry| entry.effective).collect();
    let corrected: Vec<&TimelineEntry> = entries.iter().filter(|entry| !entry.effective).collect();
    let mut out = Vec::new();
    out.push(p.bold(&format!(
        "临床事实时间线（按 Occurred-At 升序，共 {} 条）",
        entries.len()
    )));
    out.push(p.green(&format!("当前有效（{}）", effective.len())));
    if effective.is_empty() {
        out.push(format!("  {}", p.dim("（无）")));
    }
    for entry in effective {
        append_timeline_entry(&mut out, entry, false, p);
    }
    if !corrected.is_empty() {
        out.push(String::new());
        out.push(p.yellow(&format!("已冲正（不生效）（{}）", corrected.len())));
        for entry in corrected {
            append_timeline_entry(&mut out, entry, true, p);
        }
    }
    out.join("\n")
}

fn append_timeline_entry(
    out: &mut Vec<String>,
    entry: &TimelineEntry,
    is_corrected: bool,
    p: &AnsiPalette,
) {
    let (status, oid) = if is_corrected {
        (
            p.yellow("[已冲正·不生效]"),
            p.gray(short_oid(&entry.commit_oid)),
        )
    } else {
        (p.green("[当前有效]"), p.bold(short_oid(&entry.commit_oid)))
    };
    out.push(format!(
        "  {} {} | {} | {} | {}",
        status,
        oid,
        p.cyan(entry.kind.as_str()),
        entry.occurred_at,
        entry.subject
    ));
    if let Some(target) = entry.corrects_commit.as_deref() {
        out.push(format!(
            "      {} {}",
            p.dim("↳ 冲正目标:"),
            p.yellow(short_oid(target))
        ));
    }
    if !entry.corrected_by.is_empty() {
        let corrected_by: Vec<&str> = entry
            .corrected_by
            .iter()
            .map(|oid| short_oid(oid))
            .collect();
        out.push(format!(
            "      {} {}",
            p.dim("↳ 被冲正记录:"),
            p.yellow(&corrected_by.join(", "))
        ));
    }
}

pub fn render_plugins_list(plugins: &[PluginSummary], p: &AnsiPalette) -> String {
    if plugins.is_empty() {
        return p.dim("未加载任何专科插件（可放置于 <data_dir>/plugins/）。");
    }
    let mut lines = Vec::new();
    for pl in plugins {
        let ver = pl.version.as_deref().unwrap_or("-");
        let desc = pl.description.as_deref().unwrap_or("");
        let skills = if pl.skills.is_empty() {
            "none".to_string()
        } else {
            pl.skills.join(", ")
        };
        lines.push(format!(
            "{} {}  skills=[{}]  sources={}  mcp={}",
            p.bold(&pl.name),
            p.gray(ver),
            p.cyan(&skills),
            if pl.has_sources { "yes" } else { "no" },
            if pl.has_mcp { "yes" } else { "no" }
        ));
        if !desc.is_empty() {
            lines.push(format!("  {}", p.dim(desc)));
        }
    }
    lines.join("\n")
}

pub fn render_mcp_summary(summary: &crate::mcp::McpSummary, p: &AnsiPalette) -> String {
    let mut lines = Vec::new();
    if summary.servers.is_empty() && summary.diagnostics.is_empty() {
        return p.dim("未发现 MCP server（可在 <data_dir>/.mcp.json 或插件 .mcp.json 中手工配置）。");
    }
    lines.push(format!(
        "{} {}",
        p.bold("MCP servers"),
        p.dim(&format!("({})", summary.servers.len()))
    ));
    for srv in &summary.servers {
        let badge = match srv.status.as_str() {
            "connected" => p.green("● connected"),
            "config_error" => p.yellow("● config_error"),
            _ => p.red("● error"),
        };
        let ro = if srv.read_only { " read_only" } else { "" };
        lines.push(format!(
            "  {} {}  [{} / {}{}]",
            badge,
            p.bold(&srv.name),
            srv.source,
            srv.transport,
            ro
        ));
        if !srv.tools.is_empty() {
            lines.push(format!("    tools: {}", p.cyan(&srv.tools.join(", "))));
        }
        if let Some(err) = srv.error.as_deref() {
            lines.push(format!("    error: {}", p.red(err)));
        }
    }
    if !summary.diagnostics.is_empty() {
        lines.push(format!(
            "{} {}",
            p.bold("diagnostics"),
            p.dim(&format!("({})", summary.diagnostics.len()))
        ));
        for diag in &summary.diagnostics {
            let server = diag
                .server
                .as_deref()
                .map(|s| format!(" [{s}]"))
                .unwrap_or_default();
            lines.push(format!(
                "  {} {} ({}){server}: {}",
                p.yellow("!"),
                diag.source,
                diag.path,
                diag.message
            ));
        }
    }
    lines.join("\n")
}

pub fn render_status_badge(status: CheckStatus, is_no_checks: bool, p: &AnsiPalette) -> String {
    match status {
        CheckStatus::Pass => p.green("🟢 PASS"),
        CheckStatus::Fail => p.red("🔴 FAIL"),
        CheckStatus::Unverified if is_no_checks => p.dim("⚪ 纯临床记录 (UNVERIFIED 0/0/0)"),
        CheckStatus::Unverified => p.yellow("🟡 UNVERIFIED"),
    }
}

pub fn render_verify_report(report: &VerifyReport, p: &AnsiPalette) -> String {
    let mut out = Vec::new();
    let badge = render_status_badge(report.overall_status, report.is_no_checks(), p);
    out.push(format!(
        "{}  {}",
        badge,
        p.dim(&report.summary_trailer())
    ));
    if report.claims_stale {
        out.push(p.yellow(
            "  ⚠ proposal.claims 声明于旧 HEAD（declared_at_head ≠ 当前分支 HEAD）：旧校验天然过期，请刷新主张快照或勾选知情强合。",
        ));
    }
    for r in &report.results {
        let item_badge = match r.status {
            CheckStatus::Pass => p.green("🟢 PASS"),
            CheckStatus::Unverified => p.yellow("🟡 UNVERIFIED"),
            CheckStatus::Fail => p.red("🔴 FAIL"),
        };
        let src = r
            .source_rel_path
            .as_deref()
            .map(|s| format!(" ({s})"))
            .unwrap_or_default();
        out.push(format!(
            "  {} [{}{}] {}",
            item_badge,
            p.bold(&r.spec_id),
            p.cyan(&src),
            r.detail
        ));
        // Always show source context excerpt for anti green-light numbness (INVARIANTS.md).
        if let Some(excerpt) = r.context_excerpt.as_deref() {
            out.push(p.dim("    ┌─ 引文原文前后上下文 ─"));
            for line in excerpt.lines() {
                if line.trim_start().starts_with('>') {
                    out.push(format!("    │ {}", p.green(line)));
                } else {
                    out.push(format!("    │ {}", p.dim(line)));
                }
            }
            out.push(p.dim("    └──────────────────────"));
        }
    }
    out.join("\n")
}

pub fn render_unified_diff(diff: &str, p: &AnsiPalette) -> String {
    let mut out = Vec::new();
    for line in diff.lines() {
        if line.starts_with("@@") {
            out.push(p.cyan(line));
        } else if line.starts_with('+') && !line.starts_with("+++") {
            out.push(p.green(line));
        } else if line.starts_with('-') && !line.starts_with("---") {
            out.push(p.red(line));
        } else {
            out.push(p.dim(line));
        }
    }
    out.join("\n")
}

pub fn render_branch_preview(preview: &BranchPreview, p: &AnsiPalette) -> String {
    let mut out = Vec::new();
    out.push(format!(
        "{} {}  main={}  branch={}  base={}",
        p.bold("分支审阅预览:"),
        p.cyan(&preview.preview.branch_name),
        p.gray(short_oid(&preview.preview.main_head)),
        p.gray(short_oid(&preview.preview.branch_head)),
        p.gray(short_oid(&preview.preview.merge_base)),
    ));

    if preview.preview.has_conflicts {
        out.push(p.red(&format!(
            "合并冲突: {}",
            preview.preview.conflict_paths.join(", ")
        )));
    }

    if preview.preview.diffs.is_empty() {
        out.push(p.dim("（工作分支相对 main 无文件改动）"));
    } else {
        out.push(String::new());
        out.push(p.bold("变更 Diff："));
        for d in &preview.preview.diffs {
            out.push(format!("  {} [{:?}]", p.bold(&d.path), d.kind));
            if let Some(ud) = d.unified_diff.as_deref() {
                for line in render_unified_diff(ud, p).lines() {
                    out.push(format!("    {line}"));
                }
            } else if d.is_binary {
                out.push(p.dim("    (binary file)"));
            }
        }
    }

    out.push(String::new());
    out.push(p.bold("确定性三灯校验："));
    if let Some(rep) = preview.report.as_ref() {
        out.push(render_verify_report(rep, p));
    } else {
        out.push(p.yellow("🟡 尚无校验报告（UNVERIFIED）"));
    }

    if let Some(draft) = preview.proposal_draft.as_ref() {
        out.push(String::new());
        out.push(format!(
            "{} kind={}  occurred_at={}  summary={}",
            p.bold("AI 预填提案:"),
            draft.kind,
            draft.occurred_at,
            draft.summary
        ));
        if let Some(cc) = draft.corrects_commit.as_deref() {
            out.push(format!("  corrects_commit: {cc}"));
        }
    }

    out.join("\n")
}

pub fn render_merge_outcome(outcome: &ConfirmMergeOutcome, p: &AnsiPalette) -> String {
    let badge = render_status_badge(outcome.report.overall_status, outcome.report.is_no_checks(), p);
    format!(
        "{} 已「确认·留痕并合并」至 main: {} (prev={}, branch={}, branch_deleted={}, {})",
        p.green("✔"),
        p.bold(short_oid(&outcome.merge_commit_oid)),
        p.gray(short_oid(&outcome.previous_main_oid)),
        p.gray(short_oid(&outcome.merged_branch_oid)),
        outcome.branch_deleted,
        badge
    )
}

pub fn format_token_count(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.2}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

pub fn render_turn_status_ruler(
    usage: Option<&TokenUsage>,
    context_window_tokens: Option<u64>,
    session_id: &str,
    p: &AnsiPalette,
) -> String {
    let window_str = context_window_tokens
        .map(|w| format_token_count(w.max(1)))
        .unwrap_or_else(|| "未知".to_string());
    let (used_part, cache_str) = match usage.and_then(|u| effective_context_tokens(u).map(|tok| (u, tok))) {
        Some((u, used)) => {
            let pct_suffix = context_window_tokens
                .map(|w| format!(" ({}%)", used.saturating_mul(100) / w.max(1)))
                .unwrap_or_default();
            let cache = match u.cache_read_tokens {
                Some(cr) if used > 0 => format!("Cache {}%", cr.min(used).saturating_mul(100) / used),
                _ => "Cache -".to_string(),
            };
            (format!("{} / {window_str}{pct_suffix}", format_token_count(used)), cache)
        }
        None => (format!("- / {window_str}"), "Cache -".to_string()),
    };
    p.dim(&format!("─ {used_part} · {cache_str} · {session_id} ─"))
}

pub fn render_subagent_started_summary(arguments: &str) -> String {
    let parsed = serde_json::from_str::<serde_json::Value>(arguments).ok();
    let model = parsed
        .as_ref()
        .and_then(|v| v.get("model"))
        .and_then(|m| m.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("继承主模型");
    let task = parsed
        .as_ref()
        .and_then(|v| v.get("task"))
        .and_then(|t| t.as_str())
        .unwrap_or(arguments);
    format!("(model={model} · task: {})", truncate_summary(task, 80))
}

pub fn render_tool_result_line(name: &str, is_error: bool, output: &str, p: &AnsiPalette) -> String {
    if is_error {
        let msg = serde_json::from_str::<serde_json::Value>(output)
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
            .unwrap_or_else(|| output.to_string());
        return format!("{} {}", p.red("错误:"), truncate_summary(&msg, 120));
    }

    if name == "subagent" {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(output) {
            if v.get("ok").and_then(|b| b.as_bool()) == Some(true) {
                let model = v
                    .get("model")
                    .and_then(|m| m.as_str())
                    .unwrap_or("-");
                let profile = v
                    .get("profile")
                    .and_then(|m| m.as_str())
                    .map(|pr| format!(" profile={pr}"))
                    .unwrap_or_default();
                let rounds = v.get("tool_rounds").and_then(|r| r.as_u64()).unwrap_or(0);
                let usage = v.get("usage").cloned().unwrap_or_else(|| serde_json::json!({}));
                let input = usage.get("input_tokens").and_then(|n| n.as_u64()).unwrap_or(0);
                let output_tokens = usage.get("output_tokens").and_then(|n| n.as_u64()).unwrap_or(0);
                let bytes = v
                    .get("returned_bytes")
                    .or_else(|| v.get("total_bytes"))
                    .and_then(|n| n.as_u64())
                    .unwrap_or(0);
                let truncated = if v.get("truncated").and_then(|b| b.as_bool()).unwrap_or(false) {
                    " · 已截断"
                } else {
                    ""
                };
                let line = format!(
                    "subagent[{model}{profile}] · {rounds} rounds · in={input} out={output_tokens} · {bytes}B{truncated}"
                );
                return p.dim(&truncate_summary(&line, 140));
            }
        }
    }

    p.dim(&truncate_summary(output, 120))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::BranchFileContent;

    #[test]
    fn display_width_and_padding_align_ascii_and_cjk_columns() {
        assert_eq!(display_width("abc"), 3);
        assert_eq!(display_width("中文"), 4);
        assert_eq!(display_width("/case new <名称>"), 16);

        let a = pad_right_display_width("/case new <名称>", 20);
        let b = pad_right_display_width("/merge", 20);
        assert_eq!(display_width(&a), 20);
        assert_eq!(display_width(&b), 20);
        assert_eq!(pad_right_display_width("已超出目标宽度", 4), "已超出目标宽度");
    }

    #[test]
    fn main_export_is_path_sorted_verbatim_and_deterministic() {
        let snapshot = BranchFilesSnapshot {
            branch: "main".to_string(),
            head_oid: Some("HEAD-MUST-NOT-APPEAR".to_string()),
            read_only: true,
            files: vec![
                BranchFileContent {
                    path: "notes/z-last.md".to_string(),
                    size: 0,
                    content: "Z 原文\n\n含空行\n".to_string(),
                },
                BranchFileContent {
                    path: "notes/a-first.md".to_string(),
                    size: 0,
                    content: "A 原文无尾换行".to_string(),
                },
                BranchFileContent {
                    path: "notes/m-middle.md".to_string(),
                    size: 0,
                    content: "## 文件内标题\n| 列 | 值 |\n|---|---|\n| A | 1 |".to_string(),
                },
            ],
            proposal_draft: None,
        };
        let out = render_main_export(&snapshot);
        assert!(out.starts_with("# Clinical-OS · main\n"));
        let a_pos = out.find("## notes/a-first.md").unwrap();
        let m_pos = out.find("## notes/m-middle.md").unwrap();
        let z_pos = out.find("## notes/z-last.md").unwrap();
        assert!(a_pos < m_pos && m_pos < z_pos);
        assert!(out.contains("## notes/a-first.md\n\nA 原文无尾换行\n"));
        assert!(out.contains(
            "## notes/m-middle.md\n\n## 文件内标题\n| 列 | 值 |\n|---|---|\n| A | 1 |\n"
        ));
        assert!(out.ends_with("## notes/z-last.md\n\nZ 原文\n\n含空行\n"));
        assert!(!out.contains("HEAD-MUST-NOT-APPEAR"));

        let mut reversed = snapshot.clone();
        reversed.files.reverse();
        assert_eq!(out, render_main_export(&reversed));
        assert_eq!(out.as_bytes(), render_main_export(&snapshot).as_bytes());
    }

    #[test]
    fn timeline_renderer_separates_effective_and_corrected_records() {
        let p = AnsiPalette { enabled: false };
        let original_oid = "1111111111111111111111111111111111111111".to_string();
        let correction_oid = "2222222222222222222222222222222222222222".to_string();
        let entries = vec![
            TimelineEntry {
                commit_oid: original_oid.clone(),
                subject: "原始误记".to_string(),
                kind: crate::ledger::ClinicalKind::Visit,
                occurred_at: "2026-12-16".to_string(),
                effective: false,
                corrected_by: vec![correction_oid.clone()],
                corrects_commit: None,
            },
            TimelineEntry {
                commit_oid: correction_oid.clone(),
                subject: "红字冲正".to_string(),
                kind: crate::ledger::ClinicalKind::Correction,
                occurred_at: "2026-12-17T08:00:00+08:00".to_string(),
                effective: true,
                corrected_by: Vec::new(),
                corrects_commit: Some(original_oid.clone()),
            },
        ];

        let out = render_timeline(&entries, &p);
        let current_pos = out.find("当前有效（1）").unwrap();
        let corrected_pos = out.find("已冲正（不生效）（1）").unwrap();
        let original_pos = out.find("原始误记").unwrap();
        let correction_pos = out.find("红字冲正").unwrap();
        assert!(current_pos < corrected_pos);
        assert!(correction_pos > current_pos && correction_pos < corrected_pos);
        assert!(original_pos > corrected_pos);
        assert!(out.contains("[当前有效]"));
        assert!(out.contains("[已冲正·不生效]"));
        assert!(out.contains(&format!("冲正目标: {}", short_oid(&original_oid))));
        assert!(out.contains(&format!("被冲正记录: {}", short_oid(&correction_oid))));
        assert!(render_timeline(&[], &p).contains("暂无临床时间线记录"));
    }

    #[test]
    fn short_oid_and_timeline_renderer_tolerate_non_ascii_external_targets() {
        assert_eq!(
            short_oid("1111111111111111111111111111111111111111"),
            "11111111"
        );
        assert_eq!(short_oid("short"), "short");
        assert_eq!(short_oid("更正记录"), "更正记录");
        assert_eq!(short_oid("更正记录更正记录更正记录"), "更正记录更正记录");

        let p = AnsiPalette { enabled: false };
        let entries = vec![TimelineEntry {
            commit_oid: "1111111111111111111111111111111111111111".to_string(),
            subject: "外部改写的冲正条目".to_string(),
            kind: crate::ledger::ClinicalKind::Correction,
            occurred_at: "2026-12-18".to_string(),
            effective: true,
            corrected_by: Vec::new(),
            corrects_commit: Some("更正记录".to_string()),
        }];
        let out = render_timeline(&entries, &p);
        assert!(out.contains("冲正目标: 更正记录"));
    }
}
