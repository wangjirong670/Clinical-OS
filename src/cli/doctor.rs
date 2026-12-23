use luoyin_daemon::SourceMountEntry;
use luoyin_ledger::MainMonotonicityStatus;

use crate::config::provider_kind_label;
use crate::distro::{
    DoctorLedgersSection, DoctorPluginsSection, DoctorProviderSection, DoctorReport,
};

use super::render::{AnsiPalette, short_oid};

/// Render the five-section read-only clinical diagnostic report for terminal output.
pub fn render_doctor_report(report: &DoctorReport, p: &AnsiPalette) -> String {
    let mut lines = vec![p.bold(&format!(
        "{} v{} /doctor · 只读体检（Kernel ABI {}；不修改配置、账本或锁文件）",
        report.distro, report.distro_version, report.kernel_abi_version
    ))];

    render_provider_section(&mut lines, &report.provider, p);
    render_sources_section(&mut lines, &report.sources, p);
    render_plugins_section(&mut lines, &report.plugins, p);
    render_clinician_section(&mut lines, &report.clinician, p);
    render_ledgers_section(&mut lines, &report.ledgers, p);

    lines.join("\n")
}

fn render_provider_section(
    lines: &mut Vec<String>,
    section: &DoctorProviderSection,
    p: &AnsiPalette,
) {
    lines.push(String::new());
    lines.push(p.bold("[1/5] Provider"));
    lines.push(format!(
        "  kind: {}",
        provider_kind_label(section.config.kind)
    ));
    lines.push(format!("  model: {}", section.config.model));
    if let Some(url) = section.config.base_url.as_deref() {
        lines.push(format!("  base_url: {url}"));
    }
    lines.push(format!(
        "  has_api_key: {} {}",
        if section.config.has_api_key {
            p.green("true")
        } else {
            p.yellow("false")
        },
        section
            .config
            .api_key_masked
            .as_deref()
            .map(|m| format!("({m})"))
            .unwrap_or_default()
    ));
    let probe = &section.probe;
    lines.push(format!(
        "  连通探测 reachable: {}",
        if probe.reachable {
            p.green("✓ true")
        } else {
            p.yellow("⚠ false")
        }
    ));
    if let Some(err) = probe.error.as_deref() {
        lines.push(format!("  探测错误: {}", p.yellow(&format!("⚠ {err}"))));
    }
    if let Some(matched) = probe.matched_model.as_ref() {
        lines.push(format!(
            "  matched model: {}",
            p.green(&format!("✓ {}", matched.id))
        ));
    } else if probe.reachable && probe.error.is_none() {
        lines.push(format!(
            "  matched model: {}",
            p.yellow(&format!(
                "⚠ 返回 {} 个模型中未找到「{}」",
                probe.models.len(),
                section.config.model
            ))
        ));
    }
}

fn render_mount(entry: &SourceMountEntry, p: &AnsiPalette) -> String {
    let badge = if !entry.available {
        p.yellow("⚠ 不可用")
    } else if entry.file_count == 0 {
        p.yellow("⚠ 0 文件")
    } else {
        p.green("✓ 可用")
    };
    format!(
        "    {badge}  {}  files={}  path={}",
        p.bold(&entry.alias),
        entry.file_count,
        entry.path
    )
}

fn render_sources_section(
    lines: &mut Vec<String>,
    overview: &luoyin_daemon::SourceMountsOverview,
    p: &AnsiPalette,
) {
    lines.push(String::new());
    lines.push(p.bold("[2/5] 只读真源"));
    match overview.primary_root.as_deref() {
        Some(root) => lines.push(format!("  primary: {root}")),
        None => lines.push(format!("  primary: {}", p.dim("未设置"))),
    }
    if overview.saved_mounts.is_empty() {
        lines.push(format!("  saved_mounts: {}", p.dim("（无）")));
    } else {
        lines.push(format!("  saved_mounts ({}):", overview.saved_mounts.len()));
        for entry in &overview.saved_mounts {
            lines.push(render_mount(entry, p));
        }
    }
    if overview.plugin_mounts.is_empty() {
        lines.push(format!("  plugin_mounts: {}", p.dim("（无）")));
    } else {
        lines.push(format!(
            "  plugin_mounts ({}):",
            overview.plugin_mounts.len()
        ));
        for entry in &overview.plugin_mounts {
            lines.push(render_mount(entry, p));
        }
    }
}

fn render_plugins_section(
    lines: &mut Vec<String>,
    section: &DoctorPluginsSection,
    p: &AnsiPalette,
) {
    lines.push(String::new());
    lines.push(p.bold("[3/5] 专科 Plugin & MCP 观察总线"));
    lines.push(format!(
        "  plugins: {}  |  mcp_enabled: {}  |  mcp_tools: {}",
        section.plugins.len(),
        section.mcp_enabled,
        section.mcp_tool_count
    ));
    for pl in &section.plugins {
        lines.push(format!(
            "    - {} (skills={}, sources={}, mcp={})",
            pl.name, pl.skill_count, pl.has_sources, pl.has_mcp_config
        ));
    }
    for diag in &section.diagnostics {
        lines.push(format!(
            "    {}",
            p.yellow(&format!("⚠ plugin: {}", diag.message))
        ));
    }
    for warn in &section.mcp_warnings {
        lines.push(format!("    {}", p.yellow(&format!("⚠ mcp: {warn}"))));
    }
}

fn render_clinician_section(
    lines: &mut Vec<String>,
    section: &luoyin_daemon::OperatorInstructionsView,
    p: &AnsiPalette,
) {
    lines.push(String::new());
    lines.push(p.bold("[4/5] CLINICIAN.md（个人临床偏好）"));
    lines.push(format!(
        "  enabled: {}  |  exists: {}  |  snapshot_taken: {}",
        section.enabled, section.exists, section.snapshot_taken
    ));
    if let Some(path) = section.path.as_deref() {
        lines.push(format!("  path: {path}"));
    }
}

fn render_ledgers_section(
    lines: &mut Vec<String>,
    section: &DoctorLedgersSection,
    p: &AnsiPalette,
) {
    lines.push(String::new());
    lines.push(p.bold("[5/5] 病例账本健康度 (LuoYin Ledgers)"));
    if !section.data_dir_configured {
        lines.push(format!("  {}", p.dim("未配置 data_dir")));
        return;
    }
    if let Some(err) = section.error.as_deref() {
        lines.push(format!("  {}", p.red(&format!("读取失败: {err}"))));
        return;
    }
    if section.ledgers.is_empty() {
        lines.push(format!("  {}", p.dim("（暂无账本）")));
        return;
    }
    for item in &section.ledgers {
        let mono = match &item.main_monotonicity {
            MainMonotonicityStatus::Monotonic { .. } => p.green("✓ monotonic"),
            MainMonotonicityStatus::Unchecked => p.dim("unchecked"),
            MainMonotonicityStatus::ExternalRewriteDetected { .. } => p.red("🔴 REWRITTEN"),
        };
        let locks = if item.stale_lock_count > 0 {
            p.yellow(&format!("⚠ stale_locks={}", item.stale_lock_count))
        } else {
            p.green("locks=0")
        };
        lines.push(format!(
            "  - {} ({})  branches={}  main={}  {mono}  {locks}",
            item.name,
            short_oid(&item.ledger_id),
            item.branch_count,
            short_oid(&item.main_head)
        ));
    }
}
