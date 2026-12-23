use std::io::IsTerminal;

use luoyin_daemon::{
    BranchFilesSnapshot, BranchPreviewResult, DualTimelineResult, LedgerDetail, LedgerSummary,
    PluginSummary,
};
use luoyin_ledger::{
    BranchInfo, CheckStatus, ConfirmMergeOutcome, MainCommitSummary, MainMonotonicityStatus,
    TimelineEntry, VerifyReport,
};
use luoyin_runtime::TokenUsage;
use unicode_width::UnicodeWidthStr;

use crate::config::ColorMode;

#[derive(Debug, Clone, Copy)]
pub struct AnsiPalette {
    pub enabled: bool,
}

impl AnsiPalette {
    pub fn for_stdout(mode: ColorMode) -> Self {
        let enabled = match mode {
            ColorMode::Always => true,
            ColorMode::Never => false,
            ColorMode::Auto => {
                std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal()
            }
        };
        Self { enabled }
    }

    pub fn bold(&self, text: &str) -> String {
        self.wrap("1", text)
    }

    pub fn dim(&self, text: &str) -> String {
        self.wrap("2", text)
    }

    pub fn green(&self, text: &str) -> String {
        self.wrap("32", text)
    }

    pub fn yellow(&self, text: &str) -> String {
        self.wrap("33", text)
    }

    pub fn red(&self, text: &str) -> String {
        self.wrap("31", text)
    }

    pub fn cyan(&self, text: &str) -> String {
        self.wrap("36", text)
    }

    fn wrap(&self, code: &str, text: &str) -> String {
        if self.enabled {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }
}

pub fn display_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

pub fn pad_right_display_width(text: &str, target: usize) -> String {
    let w = display_width(text);
    if w >= target {
        text.to_string()
    } else {
        format!("{text}{}", " ".repeat(target - w))
    }
}

pub fn short_oid(oid: &str) -> &str {
    if oid.len() > 8 { &oid[..8] } else { oid }
}

pub fn render_status_badge(status: CheckStatus, p: &AnsiPalette) -> String {
    match status {
        CheckStatus::Pass => p.green("🟢 PASS"),
        CheckStatus::Unverified => p.yellow("🟡 UNVERIFIED"),
        CheckStatus::Fail => p.red("🔴 FAIL"),
    }
}

pub fn render_ledgers_list(ledgers: &[LedgerSummary], p: &AnsiPalette) -> String {
    if ledgers.is_empty() {
        return p.dim("（暂无病例账本，请先运行 `/case new <名称>`）");
    }
    let mut out = vec![p.bold("病例账本列表 (LuoYin Ledgers):")];
    for item in ledgers {
        let mono = match &item.main_monotonicity {
            MainMonotonicityStatus::Monotonic { .. } => p.green("ok"),
            MainMonotonicityStatus::Unchecked => p.dim("unchecked"),
            MainMonotonicityStatus::ExternalRewriteDetected { .. } => p.red("⚠ REWRITTEN"),
        };
        let lock = if item.stale_lock_count > 0 {
            format!(
                "  {}",
                p.yellow(&format!("⚠ stale_locks={}", item.stale_lock_count))
            )
        } else {
            String::new()
        };
        out.push(format!(
            "  {}  {}  branches={}  main={}  mono={}{}",
            p.cyan(short_oid(&item.ledger_id)),
            pad_right_display_width(&item.name, 20),
            item.branch_count,
            short_oid(&item.main_head),
            mono,
            lock
        ));
    }
    out.join("\n")
}

pub fn render_ledger_detail(detail: &LedgerDetail, p: &AnsiPalette) -> String {
    let mut out = vec![
        format!(
            "{} {} ({})",
            p.bold("病例账本:"),
            detail.name,
            p.cyan(&detail.ledger_id)
        ),
        format!("  main_head: {}", short_oid(&detail.main_head)),
        format!("  分支数: {}", detail.branches.len()),
    ];
    if !detail.branches.is_empty() {
        out.push(render_branches_list(&detail.branches, p));
    }
    if !detail.main_history.is_empty() {
        out.push(render_main_history(&detail.main_history, p));
    }
    out.join("\n")
}

pub fn render_branches_list(branches: &[BranchInfo], p: &AnsiPalette) -> String {
    if branches.is_empty() {
        return p.dim("  （暂无分支）");
    }
    let mut out = vec![p.bold("分支列表:")];
    for b in branches {
        let tag = if b.is_main {
            p.cyan("[main · Ring 0 只读]")
        } else {
            p.green("[working · Ring 3]")
        };
        out.push(format!(
            "  {}  {}  {}",
            pad_right_display_width(&b.name, 22),
            short_oid(&b.head_oid),
            tag
        ));
    }
    out.join("\n")
}

pub fn render_branch_files(snapshot: &BranchFilesSnapshot, p: &AnsiPalette) -> String {
    let mode = if snapshot.read_only {
        p.cyan("只读")
    } else {
        p.green("可写")
    };
    let mut out = vec![format!(
        "{} {} ({}) · {}",
        p.bold("分支文件:"),
        snapshot.branch,
        short_oid(&snapshot.head_oid),
        mode
    )];
    if snapshot.files.is_empty() {
        out.push(p.dim("  （当前分支尚无文件）"));
    } else {
        for f in &snapshot.files {
            let bin = if f.is_binary { " [binary]" } else { "" };
            out.push(format!("  {}  ({} B){}", f.path, f.bytes, bin));
        }
    }
    if let Some(prop) = snapshot.proposal_draft.as_ref() {
        out.push(format!(
            "  {} kind={} occurred_at={} claims={}",
            p.cyan("提案草稿:"),
            prop.kind,
            prop.occurred_at,
            prop.claims.len()
        ));
    }
    out.join("\n")
}

pub fn render_main_history(history: &[MainCommitSummary], p: &AnsiPalette) -> String {
    if history.is_empty() {
        return p.dim("（main 尚无落印记录）");
    }
    let mut out = vec![p.bold("主链落印历史 (main first-parent):")];
    for c in history {
        let kind = c
            .trailers
            .as_ref()
            .map(|t| t.kind.as_str())
            .unwrap_or("init");
        let occurred = c
            .trailers
            .as_ref()
            .map(|t| t.occurred_at.as_str())
            .unwrap_or("-");
        out.push(format!(
            "  {}  [{}]  {}  {}",
            p.cyan(short_oid(&c.commit_oid)),
            kind,
            occurred,
            c.subject
        ));
    }
    out.join("\n")
}

pub fn render_timeline(tl: &DualTimelineResult, p: &AnsiPalette) -> String {
    let mut out = vec![format!(
        "{} {}",
        p.bold("双时间轴投影:"),
        p.cyan(&tl.ledger_id)
    )];
    out.push(p.bold("  [业务发生时间轴 · Occurred-At]"));
    if tl.event_timeline.is_empty() {
        out.push(p.dim("    （暂无落印条目）"));
    } else {
        for e in &tl.event_timeline {
            append_timeline_entry(&mut out, e, p);
        }
    }
    out.push(p.bold("  [过账确认时间轴 · Confirmed-At]"));
    if tl.posting_timeline.is_empty() {
        out.push(p.dim("    （暂无落印条目）"));
    } else {
        for e in &tl.posting_timeline {
            append_timeline_entry(&mut out, e, p);
        }
    }
    out.join("\n")
}

fn append_timeline_entry(out: &mut Vec<String>, e: &TimelineEntry, p: &AnsiPalette) {
    let status = if !e.effective {
        p.yellow("[已冲正·不生效]")
    } else {
        p.green("[生效]")
    };
    out.push(format!(
        "    {} {} [{}] occurred={} confirmed={} {}",
        p.cyan(short_oid(&e.commit_oid)),
        status,
        e.kind.as_str(),
        e.occurred_at,
        e.confirmed_at,
        e.subject
    ));
}

pub fn render_plugins_list(plugins: &[PluginSummary], p: &AnsiPalette) -> String {
    if plugins.is_empty() {
        return p.dim("（未挂载专科 Plugin）");
    }
    let mut out = vec![p.bold("已加载专科 Plugin:")];
    for pl in plugins {
        let ver = pl.version.as_deref().unwrap_or("-");
        out.push(format!(
            "  {} ({})  skills={}  sources={}  mcp={}",
            p.cyan(&pl.name),
            ver,
            pl.skill_count,
            pl.has_sources,
            pl.has_mcp_config
        ));
    }
    out.join("\n")
}

pub fn render_verify_report(report: &VerifyReport, p: &AnsiPalette) -> String {
    let mut out = vec![format!(
        "验真结论: {}  (pass={} / unverified={} / fail={}{})",
        render_status_badge(report.overall_status, p),
        report.pass_count,
        report.unverified_count,
        report.fail_count,
        if report.claims_stale {
            ", stale=true"
        } else {
            ""
        }
    )];
    for r in &report.results {
        out.push(format!(
            "  - [{}] {} ({:?}): {}",
            render_status_badge(r.status, p),
            r.spec_id,
            r.kind,
            r.detail
        ));
    }
    out.join("\n")
}

pub fn render_branch_preview(preview: &BranchPreviewResult, p: &AnsiPalette) -> String {
    let mut out = vec![format!(
        "{} {} -> main ({}..{})",
        p.bold("分支合并预览:"),
        preview.preview.branch_name,
        short_oid(&preview.preview.main_head),
        short_oid(&preview.preview.branch_head)
    )];
    if preview.preview.has_conflicts {
        out.push(p.red(&format!(
            "⚠ 合并冲突: {}",
            preview.preview.conflict_paths.join(", ")
        )));
    }
    if let Some(report) = preview.report.as_ref() {
        out.push(render_verify_report(report, p));
    } else {
        out.push(p.yellow("🟡 尚未生成验真报告（--no-verify）"));
    }
    out.push(format!("变更文件数: {}", preview.preview.diffs.len()));
    for d in &preview.preview.diffs {
        out.push(format!("  [{:?}] {}", d.kind, d.path));
        if let Some(diff) = d.unified_diff.as_deref() {
            for line in diff.lines().take(24) {
                if line.starts_with('+') && !line.starts_with("+++") {
                    out.push(format!("    {}", p.green(line)));
                } else if line.starts_with('-') && !line.starts_with("---") {
                    out.push(format!("    {}", p.red(line)));
                } else {
                    out.push(format!("    {}", p.dim(line)));
                }
            }
        }
    }
    out.join("\n")
}

pub fn render_merge_outcome(outcome: &ConfirmMergeOutcome, p: &AnsiPalette) -> String {
    let mut out = vec![
        p.green(&format!(
            "✓ 已确认·留痕并落印合入 main: {}",
            short_oid(&outcome.merge_commit_oid)
        )),
        format!(
            "  {}  previous_main={}  merged_branch={}  branch_deleted={}",
            render_status_badge(outcome.report.overall_status, p),
            short_oid(&outcome.previous_main_oid),
            short_oid(&outcome.merged_branch_oid),
            outcome.branch_deleted
        ),
    ];
    if let Some(w) = outcome.last_known_main_warning.as_deref() {
        out.push(p.yellow(&format!("  ⚠ {w}")));
    }
    out.join("\n")
}

pub fn render_turn_status_ruler(usage: &TokenUsage, p: &AnsiPalette) -> Option<String> {
    if usage.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if let Some(i) = usage.input_tokens {
        parts.push(format!("in={i}"));
    }
    if let Some(o) = usage.output_tokens {
        parts.push(format!("out={o}"));
    }
    if let Some(cr) = usage.cache_read_tokens {
        parts.push(format!("cache_read={cr}"));
    }
    if let Some(cw) = usage.cache_write_tokens {
        parts.push(format!("cache_write={cw}"));
    }
    Some(p.dim(&format!("── tokens: {} ──", parts.join(" · "))))
}
