use serde::Serialize;

use crate::config::{ConfigSource, ProviderKind};
use crate::engine::{CaseSummary, ProviderProbeInput, SourceMountEntry, SourceMountsOverview};
use crate::ledger::MainMonotonicityStatus;
use crate::plugins::PluginDiagnostic;
use crate::provider::models_probe::ProviderProbeResult;
use crate::source::display_clean_path;

use super::commands::{api_key_source_label, config_source_label, ReplState};
use super::render::{short_oid, AnsiPalette};

/// Machine-readable snapshot of one read-only `/doctor` run.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub provider: DoctorProviderSection,
    pub sources: SourceMountsOverview,
    pub plugins: DoctorPluginsSection,
    pub clinician: DoctorClinicianSection,
    pub cases: DoctorCasesSection,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorProviderSection {
    pub provider: ProviderKind,
    pub model: String,
    pub base_url: String,
    pub config_source: ConfigSource,
    pub has_api_key: bool,
    pub api_key_source: String,
    pub probe: ProviderProbeResult,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorPluginsSection {
    pub plugin_count: usize,
    pub skill_count: usize,
    pub diagnostics: Vec<PluginDiagnostic>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorClinicianSection {
    pub path: Option<String>,
    pub exists: bool,
    pub clinician_instructions_loaded: bool,
    pub clinician_instructions_snapshot_taken: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorCasesSection {
    pub cases: Vec<CaseSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Collects the five health groups without mutating configuration, ledgers or lock files.
/// A failing probe or case listing is recorded in its own section and never aborts the report.
pub async fn collect_doctor_report(state: &ReplState) -> DoctorReport {
    let engine = &state.engine;

    // 1. Provider: local config snapshot + one read-only `/models` probe (mock stays offline).
    let view = engine.get_provider_config_view();
    let probe = engine
        .probe_provider_models(ProviderProbeInput {
            provider: view.provider,
            base_url: view.base_url.clone(),
            api_key_env: Some(view.api_key_env.clone()),
            api_key: None,
            model: Some(view.model.clone()),
        })
        .await;
    let provider = DoctorProviderSection {
        provider: view.provider,
        model: view.model,
        base_url: view.base_url,
        config_source: view.config_source,
        has_api_key: view.has_api_key,
        api_key_source: view.api_key_source.to_string(),
        probe,
    };

    // 2. Read-only source mount availability.
    let sources = engine.list_source_mounts();

    // 3. Non-fatal plugin / skill load diagnostics from this single registry load.
    let registry = engine.load_plugin_registry();
    let plugins = DoctorPluginsSection {
        plugin_count: registry.plugins().len(),
        skill_count: registry.skills().count(),
        diagnostics: registry.diagnostics().to_vec(),
    };

    // 4. CLINICIAN.md path / existence plus the current session snapshot truth.
    let config = engine.current_config();
    let resolved = config.resolve_instructions_path();
    let exists = resolved.as_deref().is_some_and(|path| path.exists());
    let path = resolved.as_deref().map(display_clean_path);
    let info = engine.session_context_info(
        state.active_case_id.as_deref(),
        state.active_branch.as_deref(),
        Some(&state.session_id),
    );
    let clinician = DoctorClinicianSection {
        path,
        exists,
        clinician_instructions_loaded: info.clinician_instructions_loaded,
        clinician_instructions_snapshot_taken: info.clinician_instructions_snapshot_taken,
    };

    // 5. Case ledger health: stale lock files and main monotonicity for every case.
    let cases = match engine.list_cases() {
        Ok(cases) => DoctorCasesSection { cases, error: None },
        Err(err) => DoctorCasesSection {
            cases: Vec::new(),
            error: Some(err.to_string()),
        },
    };

    DoctorReport {
        provider,
        sources,
        plugins,
        clinician,
        cases,
    }
}

pub fn render_doctor_report(report: &DoctorReport, p: &AnsiPalette) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push(p.bold("Clinical-OS /doctor · 只读体检（不修改配置、账本或锁文件）"));

    render_provider_section(&mut lines, &report.provider, p);
    render_sources_section(&mut lines, &report.sources, p);
    render_plugins_section(&mut lines, &report.plugins, p);
    render_clinician_section(&mut lines, &report.clinician, p);
    render_cases_section(&mut lines, &report.cases, p);

    lines.join("\n")
}

fn render_provider_section(
    lines: &mut Vec<String>,
    section: &DoctorProviderSection,
    p: &AnsiPalette,
) {
    lines.push(String::new());
    lines.push(p.bold("[1/5] Provider"));
    lines.push(format!("  provider: {}", section.provider));
    lines.push(format!("  model: {}", section.model));
    lines.push(format!("  base_url: {}", section.base_url));
    lines.push(format!(
        "  config_source: {}",
        config_source_label(section.config_source)
    ));
    lines.push(format!(
        "  has_api_key: {}",
        if section.has_api_key {
            p.green("true")
        } else {
            p.yellow("false")
        }
    ));
    lines.push(format!(
        "  api_key_source: {}",
        api_key_source_label(&section.api_key_source)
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
        let display = match matched.display_name.as_deref() {
            Some(name) if !name.is_empty() && name != matched.id => {
                format!("{} ({name})", matched.id)
            }
            _ => matched.id.clone(),
        };
        lines.push(format!(
            "  matched model: {}",
            p.green(&format!("✓ {display}"))
        ));
    } else if probe.reachable && probe.error.is_none() {
        lines.push(format!(
            "  matched model: {}",
            p.yellow(&format!(
                "⚠ 未在返回的 {} 个模型中找到当前模型「{}」",
                probe.models.len(),
                section.model
            ))
        ));
    }
}

fn render_source_mount(entry: &SourceMountEntry, p: &AnsiPalette) -> Vec<String> {
    let mut lines = Vec::new();
    let status = if !entry.available {
        p.yellow("⚠ 不可用")
    } else if entry.file_count == 0 {
        p.yellow("⚠ 0 个文件（空真源）")
    } else {
        p.green("✓ 可用")
    };
    lines.push(format!(
        "    {status}  {}  available={}  file_count={}",
        p.bold(&entry.alias),
        entry.available,
        entry.file_count
    ));
    lines.push(format!("      path: {}", entry.path));
    if let Some(err) = entry.error.as_deref() {
        lines.push(format!("      error: {}", p.yellow(err)));
    }
    if !entry.available {
        lines.push(format!("      {}", p.yellow("⚠ 该只读真源不可用。")));
    } else if entry.file_count == 0 {
        lines.push(format!("      {}", p.yellow("⚠ 该只读真源为 0 个文件。")));
    }
    lines
}

fn render_sources_section(
    lines: &mut Vec<String>,
    overview: &SourceMountsOverview,
    p: &AnsiPalette,
) {
    lines.push(String::new());
    lines.push(p.bold("[2/5] 只读真源"));
    let mut any_mount = false;
    match overview.primary.as_ref() {
        Some(entry) => {
            any_mount = true;
            lines.push("  primary:".to_string());
            lines.extend(render_source_mount(entry, p));
        }
        None => lines.push(format!("  primary: {}", p.dim("未设置"))),
    }
    for (label, entries) in [
        ("saved_mounts", &overview.saved_mounts),
        ("plugin_mounts", &overview.plugin_mounts),
    ] {
        if entries.is_empty() {
            lines.push(format!("  {label}: {}", p.dim("（无）")));
        } else {
            any_mount = true;
            lines.push(format!("  {label} ({}):", entries.len()));
            for entry in entries {
                lines.extend(render_source_mount(entry, p));
            }
        }
    }
    if !any_mount {
        lines.push(format!("  {}", p.dim("未挂载任何只读真源。")));
    }
}

fn render_plugins_section(
    lines: &mut Vec<String>,
    section: &DoctorPluginsSection,
    p: &AnsiPalette,
) {
    lines.push(String::new());
    lines.push(p.bold("[3/5] 专科插件告警"));
    if section.diagnostics.is_empty() {
        lines.push(format!(
            "  {} 无插件告警（已加载插件 {} 个，技能 {} 个）",
            p.green("✓"),
            section.plugin_count,
            section.skill_count
        ));
        return;
    }
    lines.push(format!(
        "  {} 检测到 {} 条插件告警（已加载插件 {} 个，技能 {} 个）：",
        p.yellow("⚠"),
        section.diagnostics.len(),
        section.plugin_count,
        section.skill_count
    ));
    for (index, diag) in section.diagnostics.iter().enumerate() {
        lines.push(format!(
            "    {}. {} {}",
            index + 1,
            p.yellow("⚠"),
            diag.message
        ));
        if let Some(path) = diag.path.as_deref() {
            lines.push(format!("       path: {path}"));
        }
    }
}

fn render_clinician_section(
    lines: &mut Vec<String>,
    section: &DoctorClinicianSection,
    p: &AnsiPalette,
) {
    lines.push(String::new());
    lines.push(p.bold("[4/5] CLINICIAN.md"));
    match section.path.as_deref() {
        Some(path) => {
            lines.push(format!("  路径: {path}"));
            lines.push(format!(
                "  文件是否存在: {}",
                if section.exists {
                    p.green("true")
                } else {
                    p.yellow("false")
                }
            ));
        }
        None => {
            lines.push(format!(
                "  路径: {}（未配置 data_dir，也未通过 --instructions 指定）",
                p.dim("不可用")
            ));
            lines.push("  文件是否存在: false".to_string());
        }
    }
    let loaded = if section.clinician_instructions_loaded {
        p.green("true")
    } else {
        p.dim("false")
    };
    if section.clinician_instructions_snapshot_taken {
        lines.push(format!("  clinician_instructions_loaded: {loaded}"));
    } else {
        // No snapshot yet: `loaded` is only a live preview and freezes on the next turn.
        lines.push(format!(
            "  clinician_instructions_loaded: {loaded}{}",
            p.dim("（预览值；当前会话尚未生成快照，下一轮对话时锁定）")
        ));
    }
    lines.push(format!(
        "  clinician_instructions_snapshot_taken: {}",
        section.clinician_instructions_snapshot_taken
    ));
    lines.push(format!(
        "  {}",
        p.dim("说明: loaded 直接取当前 session_context_info 的返回值；本报告不热加载、不更新会话快照。")
    ));
}

fn render_cases_section(lines: &mut Vec<String>, section: &DoctorCasesSection, p: &AnsiPalette) {
    lines.push(String::new());
    lines.push(p.bold("[5/5] 病例仓"));
    if let Some(err) = section.error.as_deref() {
        lines.push(format!("  {} 无法枚举病例仓: {err}", p.yellow("⚠")));
        return;
    }
    if section.cases.is_empty() {
        lines.push(format!(
            "  {} 暂无病例仓（无病例也是正常状态）",
            p.green("✓")
        ));
        return;
    }

    let lock_count: usize = section
        .cases
        .iter()
        .map(|case| case.stale_locks.len())
        .sum();
    let rewrite_count = section
        .cases
        .iter()
        .filter(|case| {
            matches!(
                case.main_monotonicity,
                MainMonotonicityStatus::ExternalRewriteDetected { .. }
            )
        })
        .count();
    if lock_count == 0 && rewrite_count == 0 {
        lines.push(format!(
            "  {} 共 {} 个病例，无陈旧锁文件或 main 外部改写告警",
            p.green("✓"),
            section.cases.len()
        ));
    } else {
        lines.push(format!(
            "  {} 共 {} 个病例：陈旧锁文件 {} 个，main 外部改写告警 {} 个",
            p.yellow("⚠"),
            section.cases.len(),
            lock_count,
            rewrite_count
        ));
    }

    for case in &section.cases {
        lines.push(format!(
            "  • {}  {}",
            p.bold(&case.name),
            p.dim(&format!("({})", &case.case_id[..case.case_id.len().min(8)]))
        ));
        if case.stale_locks.is_empty() {
            lines.push(format!("      stale_locks: {}", p.dim("无")));
        } else {
            lines.push(format!(
                "      stale_locks: {}",
                p.yellow(&format!("⚠ {} 个", case.stale_locks.len()))
            ));
            for lock in &case.stale_locks {
                lines.push(format!(
                    "        - path: {}",
                    display_clean_path(&lock.path)
                ));
                match lock.age_secs {
                    Some(age) => lines.push(format!("          age: {age}s")),
                    None => lines.push("          age: 未知".to_string()),
                }
                lines.push(format!("          guidance: {}", lock.guidance));
            }
        }
        match &case.main_monotonicity {
            MainMonotonicityStatus::Monotonic {
                last_known_main,
                current_main,
            } => {
                // Neutral: monotonic is not a warning.
                lines.push(format!(
                    "      main_monotonicity: Monotonic（last_known_main={} → current_main={}）",
                    short_oid(last_known_main),
                    short_oid(current_main)
                ));
            }
            MainMonotonicityStatus::Unchecked => {
                // Neutral: unchecked simply means there is no last-known baseline yet.
                lines.push(format!("      main_monotonicity: {}", p.dim("Unchecked")));
            }
            MainMonotonicityStatus::ExternalRewriteDetected {
                last_known_main,
                current_main,
                warning,
            } => {
                lines.push(format!(
                    "      main_monotonicity: {}",
                    p.yellow("⚠ ExternalRewriteDetected")
                ));
                lines.push(format!(
                    "        last_known_main={last_known_main} → current_main={current_main}"
                ));
                lines.push(format!("        warning: {}", p.yellow(warning)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use crate::cli::commands::ReplState;
    use crate::config::{AppConfig, ColorMode, ConfigSource, ProviderKind};
    use crate::engine::{ChatTurnInput, ClinicalEngine};
    use crate::ledger::{MainMonotonicityStatus, StaleLockFile};
    use crate::provider::mock::MockProvider;

    use super::*;

    fn temp_root(label: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("cos_doctor_{label}_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn mock_config(data_dir: &Path) -> AppConfig {
        AppConfig {
            provider: ProviderKind::Mock,
            model: "mock".to_string(),
            config_source: ConfigSource::SavedConfig,
            data_dir: Some(data_dir.to_path_buf()),
            ..AppConfig::default()
        }
    }

    fn test_state(config: AppConfig, session_id: &str) -> ReplState {
        let engine =
            ClinicalEngine::new(config, Arc::new(MockProvider::with_delay(Duration::ZERO)));
        ReplState {
            engine,
            session_id: session_id.to_string(),
            active_case_id: None,
            active_case_name: None,
            active_branch: None,
            show_thinking: false,
            palette: AnsiPalette::for_stdout(ColorMode::Never),
            startup_key_hint: None,
            last_reply: None,
            pending_attachments: Vec::new(),
        }
    }

    async fn complete_mock_turn(state: &ReplState) {
        let mut started = state
            .engine
            .start_chat_turn(ChatTurnInput {
                message: "doctor 快照测试".to_string(),
                case_id: state.active_case_id.clone(),
                branch: state.active_branch.clone(),
                session_id: Some(state.session_id.clone()),
                enable_tools: Some(true),
                attachments: Vec::new(),
            })
            .unwrap();
        while started.rx.recv().await.is_some() {}
        let _ = started.done_rx.await;
    }

    #[tokio::test]
    async fn doctor_reports_normal_mock_environment_without_leaking_key_or_persisting() {
        let tmp = temp_root("normal");
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        let primary = tmp.join("primary-books");
        std::fs::create_dir_all(&primary).unwrap();
        std::fs::write(primary.join("guide.md"), "# 指南\n正文\n").unwrap();

        let plugin_dir = data_dir.join("plugins").join("alpha");
        std::fs::create_dir_all(plugin_dir.join(".claude-plugin")).unwrap();
        std::fs::create_dir_all(plugin_dir.join("skills/unique")).unwrap();
        std::fs::create_dir_all(plugin_dir.join("sources")).unwrap();
        std::fs::write(
            plugin_dir.join(".claude-plugin/plugin.json"),
            r#"{"name":"alpha","version":"1.0.0"}"#,
        )
        .unwrap();
        std::fs::write(
            plugin_dir.join("skills/unique/SKILL.md"),
            "---\nname: unique\ndescription: 测试技能\n---\nBODY",
        )
        .unwrap();
        std::fs::write(plugin_dir.join("sources/book.md"), "# 真源\n").unwrap();

        let secret = "sk-doctor-secret-9f3a-never-print";
        let mut cfg = mock_config(&data_dir);
        cfg.source_dir = Some(primary.clone());
        cfg.api_key = Some(secret.to_string());
        cfg.api_key_override = Some(secret.to_string());
        let state = test_state(cfg, "sess-doctor-normal");
        let case = state.engine.create_case("体检病例").unwrap();
        let main_before = state
            .engine
            .list_cases()
            .unwrap()
            .into_iter()
            .find(|c| c.case_id == case.case_id)
            .unwrap()
            .main_head;

        let report = collect_doctor_report(&state).await;

        // 1. Provider
        assert_eq!(report.provider.provider, ProviderKind::Mock);
        assert_eq!(report.provider.model, "mock");
        assert_eq!(
            report.provider.base_url,
            ProviderKind::Mock.default_base_url()
        );
        assert_eq!(report.provider.config_source, ConfigSource::SavedConfig);
        assert!(report.provider.has_api_key);
        assert!(report.provider.probe.reachable);
        assert!(report.provider.probe.error.is_none());
        assert_eq!(
            report
                .provider
                .probe
                .matched_model
                .as_ref()
                .map(|m| m.id.as_str()),
            Some("mock")
        );

        // 2. Sources: primary + plugin mount are both healthy.
        let primary_entry = report.sources.primary.as_ref().unwrap();
        assert!(primary_entry.available);
        assert_eq!(primary_entry.file_count, 1);
        assert!(report.sources.saved_mounts.is_empty());
        assert_eq!(report.sources.plugin_mounts.len(), 1);
        let plugin_mount = &report.sources.plugin_mounts[0];
        assert_eq!(plugin_mount.alias, "alpha");
        assert!(plugin_mount.available);
        assert_eq!(plugin_mount.file_count, 1);

        // 3. Plugins: one loaded plugin, one plugin skill + the builtin skill, no diagnostics.
        assert_eq!(report.plugins.plugin_count, 1);
        assert_eq!(report.plugins.skill_count, 2);
        assert!(report.plugins.diagnostics.is_empty());

        // 4. CLINICIAN.md: resolved path, not present, no snapshot yet.
        assert_eq!(
            report.clinician.path.as_deref(),
            Some(display_clean_path(&data_dir.join("CLINICIAN.md")).as_str())
        );
        assert!(!report.clinician.exists);
        assert!(!report.clinician.clinician_instructions_loaded);
        assert!(!report.clinician.clinician_instructions_snapshot_taken);

        // 5. Cases: the fresh case is present with no locks and neutral `Monotonic` baseline.
        assert!(report.cases.error.is_none());
        assert_eq!(report.cases.cases.len(), 1);
        assert_eq!(report.cases.cases[0].name, "体检病例");
        assert!(report.cases.cases[0].stale_locks.is_empty());
        assert!(matches!(
            report.cases.cases[0].main_monotonicity,
            MainMonotonicityStatus::Monotonic { .. }
        ));

        let rendered = render_doctor_report(&report, &state.palette);
        for expected in [
            "[1/5] Provider",
            "[2/5] 只读真源",
            "[3/5] 专科插件告警",
            "[4/5] CLINICIAN.md",
            "[5/5] 病例仓",
            "provider: mock",
            "model: mock",
            "has_api_key: true",
            "reachable: ✓ true",
            "matched model: ✓ mock",
            "无插件告警",
            "main_monotonicity: Monotonic",
        ] {
            assert!(
                rendered.contains(expected),
                "missing {expected:?} in:\n{rendered}"
            );
        }
        assert!(!rendered.contains(secret));
        assert!(!serde_json::to_string(&report).unwrap().contains(secret));

        // Read-only: no config was persisted, main did not move, and the report is complete.
        assert!(!data_dir.join("config.json").exists());
        let main_after = state
            .engine
            .list_cases()
            .unwrap()
            .into_iter()
            .find(|c| c.case_id == case.case_id)
            .unwrap()
            .main_head;
        assert_eq!(main_before, main_after);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn doctor_keeps_local_sections_when_key_is_missing_and_probe_fails() {
        let tmp = temp_root("missing_key");
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let missing_env = format!(
            "CLINICAL_OS_DOCTOR_TEST_MISSING_KEY_{}",
            uuid::Uuid::new_v4().simple()
        );
        let cfg = AppConfig {
            provider: ProviderKind::OpenAiChat,
            model: "deepseek-flash".to_string(),
            base_url: String::new(),
            api_key_env: missing_env,
            api_key: None,
            api_key_override: None,
            config_source: ConfigSource::SavedConfig,
            data_dir: Some(data_dir.clone()),
            ..AppConfig::default()
        };
        let state = test_state(cfg, "sess-doctor-missing-key");

        let report = collect_doctor_report(&state).await;
        assert_eq!(report.provider.provider, ProviderKind::OpenAiChat);
        assert_eq!(report.provider.model, "deepseek-flash");
        assert!(report.provider.base_url.is_empty());
        assert!(!report.provider.has_api_key);
        assert!(!report.provider.probe.reachable);
        assert!(report.provider.probe.matched_model.is_none());
        let probe_error = report.provider.probe.error.as_deref().unwrap();
        assert!(probe_error.contains("base_url"), "{probe_error}");

        let rendered = render_doctor_report(&report, &state.palette);
        for expected in [
            "provider: openai-chat",
            "model: deepseek-flash",
            "config_source: 本地 config.json 已保存",
            "has_api_key: false",
            "reachable: ⚠ false",
            "探测错误: ⚠ base_url 不能为空",
            "[2/5] 只读真源",
            "[3/5] 专科插件告警",
            "无插件告警",
            "[4/5] CLINICIAN.md",
            "[5/5] 病例仓",
            "暂无病例仓",
        ] {
            assert!(
                rendered.contains(expected),
                "missing {expected:?} in:\n{rendered}"
            );
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn doctor_report_keeps_empty_data_dir_read_only_without_creating_cases_root() {
        let tmp = temp_root("empty_data_dir");
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let cases_root = data_dir.join("cases");
        assert!(!cases_root.exists());

        let state = test_state(mock_config(&data_dir), "sess-doctor-empty-data-dir");
        let report = collect_doctor_report(&state).await;

        // An existing empty data_dir is a healthy environment: no error and no cases.
        assert!(
            report.cases.error.is_none(),
            "unexpected case listing error: {:?}",
            report.cases.error
        );
        assert!(report.cases.cases.is_empty());
        // /doctor is read-only: listing cases must not materialise <data_dir>/cases.
        assert!(
            !cases_root.exists(),
            "/doctor must not create {}",
            cases_root.display()
        );
        assert!(data_dir.exists());

        let rendered = render_doctor_report(&report, &state.palette);
        assert!(rendered.contains("暂无病例仓"));
        assert!(!rendered.contains("无法枚举病例仓"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn doctor_warns_on_unavailable_and_empty_source_mounts() {
        let tmp = temp_root("sources");
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let empty_primary = tmp.join("empty-primary");
        std::fs::create_dir_all(&empty_primary).unwrap();
        let missing_mount = tmp.join("does-not-exist");

        // Plugin mount with an empty `sources/` directory.
        let plugin_dir = data_dir.join("plugins").join("empty-sources");
        std::fs::create_dir_all(plugin_dir.join(".claude-plugin")).unwrap();
        std::fs::create_dir_all(plugin_dir.join("sources")).unwrap();
        std::fs::write(
            plugin_dir.join(".claude-plugin/plugin.json"),
            r#"{"name":"empty-sources"}"#,
        )
        .unwrap();

        let mut cfg = mock_config(&data_dir);
        cfg.source_dir = Some(empty_primary);
        cfg.source_mounts
            .insert("missing-books".to_string(), missing_mount);
        let state = test_state(cfg, "sess-doctor-sources");

        let report = collect_doctor_report(&state).await;
        let primary = report.sources.primary.as_ref().unwrap();
        assert!(primary.available);
        assert_eq!(primary.file_count, 0);
        assert!(primary.error.is_none());

        let missing = report
            .sources
            .saved_mounts
            .iter()
            .find(|m| m.alias == "missing-books")
            .unwrap();
        assert!(!missing.available);
        assert_eq!(missing.file_count, 0);
        assert!(missing.error.is_some());

        let plugin_entry = report
            .sources
            .plugin_mounts
            .iter()
            .find(|m| m.alias == "empty-sources")
            .unwrap();
        assert!(plugin_entry.available);
        assert_eq!(plugin_entry.file_count, 0);

        let rendered = render_doctor_report(&report, &state.palette);
        assert!(rendered.contains("missing-books"));
        assert!(rendered.contains("⚠ 不可用"));
        assert!(rendered.contains("error:"));
        assert!(rendered.contains("该只读真源不可用"));
        assert!(rendered.contains("0 个文件"));
        assert!(rendered.contains("该只读真源为 0 个文件"));
        assert!(rendered.contains("empty-sources"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn doctor_slash_command_is_reachable_and_returns_continue() {
        use crate::cli::commands::{handle_slash_command, SlashOutcome};
        use crate::cli::repl::SlashHelper;
        use rustyline::history::DefaultHistory;
        use rustyline::Editor;

        let tmp = temp_root("slash");
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut state = test_state(mock_config(&data_dir), "sess-doctor-slash");
        let mut rl = Editor::<SlashHelper, DefaultHistory>::new().unwrap();
        let outcome = handle_slash_command("/doctor", &mut state, &mut rl).await;
        assert!(matches!(outcome, SlashOutcome::Continue));
        // /doctor never takes the skill fallback path: an exact builtin name stays a builtin.
        let outcome = handle_slash_command("/doctor", &mut state, &mut rl).await;
        assert!(matches!(outcome, SlashOutcome::Continue));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn doctor_lists_plugin_manifest_and_frontmatter_diagnostics_from_registry() {
        let tmp = temp_root("plugins");
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let plugins_root = data_dir.join("plugins");

        // Broken plugin.json -> plugin skipped and diagnostic recorded.
        let bad_manifest = plugins_root.join("a-bad-manifest");
        std::fs::create_dir_all(bad_manifest.join(".claude-plugin")).unwrap();
        std::fs::write(
            bad_manifest.join(".claude-plugin/plugin.json"),
            "{ definitely not json",
        )
        .unwrap();

        // Malformed SKILL.md frontmatter -> skill skipped and diagnostic recorded.
        let bad_skill = plugins_root.join("b-bad-skill");
        std::fs::create_dir_all(bad_skill.join(".claude-plugin")).unwrap();
        std::fs::create_dir_all(bad_skill.join("skills/broken")).unwrap();
        std::fs::write(
            bad_skill.join(".claude-plugin/plugin.json"),
            r#"{"name":"bad-skill"}"#,
        )
        .unwrap();
        std::fs::write(
            bad_skill.join("skills/broken/SKILL.md"),
            "---\nname: broken\nthis line has no colon\n---\nBODY",
        )
        .unwrap();

        let state = test_state(mock_config(&data_dir), "sess-doctor-plugins");
        let registry = state.engine.load_plugin_registry();
        assert_eq!(registry.diagnostics().len(), 2);
        assert!(registry.diagnostics().iter().any(|d| {
            d.message.contains("解析 plugin.json 失败")
                && d.message.contains("跳过该插件")
                && d.path
                    .as_deref()
                    .is_some_and(|p| p.contains("a-bad-manifest"))
        }));
        assert!(registry.diagnostics().iter().any(|d| {
            d.message.contains("frontmatter 损坏")
                && d.message.contains("跳过该技能")
                && d.path.as_deref().is_some_and(|p| p.contains("broken"))
        }));

        // The skipped plugin is absent; the plugin whose only skill failed is still loaded empty.
        assert!(registry.plugins().contains_key("bad-skill"));
        assert!(!registry.plugins().contains_key("a-bad-manifest"));
        assert!(!registry
            .available_qualified_names()
            .iter()
            .any(|n| n.starts_with("bad-skill:")));

        let report = collect_doctor_report(&state).await;
        assert_eq!(report.plugins.plugin_count, 1);
        assert_eq!(report.plugins.skill_count, 1);
        assert_eq!(
            report.plugins.diagnostics.len(),
            registry.diagnostics().len()
        );
        assert_eq!(report.plugins.diagnostics, registry.diagnostics().to_vec());

        let rendered = render_doctor_report(&report, &state.palette);
        for diag in &report.plugins.diagnostics {
            assert!(
                rendered.contains(&diag.message),
                "missing diagnostic message: {diag:?}\n{rendered}"
            );
            assert!(rendered.contains(diag.path.as_deref().unwrap()));
        }
        assert!(rendered.contains("检测到 2 条插件告警"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn doctor_reports_clinician_snapshot_loaded_and_unloaded_without_hot_reload() {
        let tmp = temp_root("clinician");
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut state = test_state(mock_config(&data_dir), "sess-doctor-clinician");
        let path = data_dir.join("CLINICIAN.md");
        let expected_path = display_clean_path(&path);

        // Snapshot taken while the file is missing -> unloaded.
        complete_mock_turn(&state).await;
        let report = collect_doctor_report(&state).await;
        assert_eq!(
            report.clinician.path.as_deref(),
            Some(expected_path.as_str())
        );
        assert!(!report.clinician.exists);
        assert!(!report.clinician.clinician_instructions_loaded);
        assert!(report.clinician.clinician_instructions_snapshot_taken);
        let rendered = render_doctor_report(&report, &state.palette);
        assert!(rendered.contains("文件是否存在: false"));
        assert!(rendered.contains("clinician_instructions_loaded: false"));

        // The file appears mid-session: exists=true must not masquerade as loaded.
        std::fs::write(&path, "偏好：回答保持简练。").unwrap();
        let report = collect_doctor_report(&state).await;
        assert!(report.clinician.exists);
        assert!(!report.clinician.clinician_instructions_loaded);
        assert!(report.clinician.clinician_instructions_snapshot_taken);
        let rendered = render_doctor_report(&report, &state.palette);
        assert!(rendered.contains("文件是否存在: true"));
        assert!(rendered.contains("clinician_instructions_loaded: false"));
        assert!(rendered.contains(&expected_path));

        // /clear semantics: fresh session snapshots the file -> loaded.
        state
            .engine
            .reset_session(None, None, Some(&state.session_id));
        state.mint_new_session();
        complete_mock_turn(&state).await;
        let report = collect_doctor_report(&state).await;
        assert!(report.clinician.exists);
        assert!(report.clinician.clinician_instructions_loaded);
        assert!(report.clinician.clinician_instructions_snapshot_taken);
        let rendered = render_doctor_report(&report, &state.palette);
        assert!(rendered.contains("clinician_instructions_loaded: true"));
        assert!(rendered.contains("文件是否存在: true"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn doctor_renderer_previews_clinician_loaded_until_snapshot_without_changing_report_schema() {
        let p = AnsiPalette::for_stdout(ColorMode::Never);
        let mut report = empty_report_with_cases(DoctorCasesSection {
            cases: Vec::new(),
            error: None,
        });
        report.clinician = DoctorClinicianSection {
            path: Some(r"C:\cos\data\CLINICIAN.md".to_string()),
            exists: true,
            clinician_instructions_loaded: true,
            clinician_instructions_snapshot_taken: false,
        };

        let rendered = render_doctor_report(&report, &p);
        let loaded_line = rendered
            .lines()
            .find(|line| line.contains("clinician_instructions_loaded:"))
            .expect("clinician_instructions_loaded line");
        assert_eq!(
            loaded_line.trim(),
            "clinician_instructions_loaded: true（预览值；当前会话尚未生成快照，下一轮对话时锁定）"
        );
        assert!(loaded_line.contains("预览"));
        assert!(loaded_line.contains("锁定"));
        assert!(rendered.contains("clinician_instructions_snapshot_taken: false"));

        // The preview annotation is render-only: the machine-readable snapshot keeps its exact
        // four fields and raw bool semantics (no added preview/locked field, no rewritten value).
        let clinician = serde_json::to_value(&report.clinician).unwrap();
        let mut keys: Vec<&str> = clinician
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "clinician_instructions_loaded",
                "clinician_instructions_snapshot_taken",
                "exists",
                "path",
            ]
        );
        assert_eq!(
            clinician["clinician_instructions_loaded"],
            serde_json::json!(true)
        );
        assert_eq!(
            clinician["clinician_instructions_snapshot_taken"],
            serde_json::json!(false)
        );
        assert_eq!(clinician["exists"], serde_json::json!(true));
        assert_eq!(
            clinician["path"],
            serde_json::json!(r"C:\cos\data\CLINICIAN.md")
        );
        let report_json = serde_json::to_value(&report).unwrap();
        assert_eq!(report_json["clinician"], clinician);
        assert_eq!(report_json["clinician"].as_object().unwrap().len(), 4);
    }

    #[test]
    fn doctor_renderer_keeps_plain_clinician_loaded_line_once_snapshot_is_taken() {
        let p = AnsiPalette::for_stdout(ColorMode::Never);
        let mut report = empty_report_with_cases(DoctorCasesSection {
            cases: Vec::new(),
            error: None,
        });
        for loaded in [false, true] {
            report.clinician = DoctorClinicianSection {
                path: None,
                exists: false,
                clinician_instructions_loaded: loaded,
                clinician_instructions_snapshot_taken: true,
            };
            let rendered = render_doctor_report(&report, &p);
            let loaded_line = rendered
                .lines()
                .find(|line| line.contains("clinician_instructions_loaded:"))
                .expect("clinician_instructions_loaded line");
            assert_eq!(
                loaded_line.trim(),
                format!("clinician_instructions_loaded: {loaded}")
            );
            assert!(!loaded_line.contains("预览"));
            assert!(!loaded_line.contains("锁定"));
            assert!(!loaded_line.contains("尚未生成快照"));
            assert!(rendered.contains("clinician_instructions_snapshot_taken: true"));
        }
    }

    #[tokio::test]
    async fn doctor_reports_real_stale_lock_without_removing_it() {
        let tmp = temp_root("stale_lock");
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let state = test_state(mock_config(&data_dir), "sess-doctor-lock");
        let case = state.engine.create_case("锁体检").unwrap();
        let (_, repo) = state.engine.find_case_repo(&case.case_id).unwrap();
        let lock_path = repo
            .git_dir()
            .join("refs")
            .join("heads")
            .join("visit-stale.lock");
        std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        std::fs::write(&lock_path, "").unwrap();

        let report = collect_doctor_report(&state).await;
        assert_eq!(report.cases.cases.len(), 1);
        let entry = &report.cases.cases[0];
        assert_eq!(entry.stale_locks.len(), 1);
        assert_eq!(entry.stale_locks[0].path, lock_path);
        assert!(entry.stale_locks[0].age_secs.is_some());
        assert!(entry.stale_locks[0].guidance.contains("残留锁文件"));

        let rendered = render_doctor_report(&report, &state.palette);
        assert!(rendered.contains(&display_clean_path(&lock_path)));
        assert!(rendered.contains("age:"));
        assert!(rendered.contains(&entry.stale_locks[0].guidance));
        assert!(rendered.contains("⚠ 1 个"));

        // Read-only: the stale lock is reported, never deleted.
        assert!(lock_path.exists());
        let after = state.engine.list_cases().unwrap();
        assert_eq!(after[0].main_head, case.main_head);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn sample_case(
        name: &str,
        stale_locks: Vec<StaleLockFile>,
        main_monotonicity: MainMonotonicityStatus,
    ) -> CaseSummary {
        CaseSummary {
            case_id: "11111111-2222-3333-4444-555555555555".to_string(),
            name: name.to_string(),
            main_head: "a".repeat(40),
            branches: Vec::new(),
            stale_locks,
            main_monotonicity,
        }
    }

    fn empty_report_with_cases(cases: DoctorCasesSection) -> DoctorReport {
        DoctorReport {
            provider: DoctorProviderSection {
                provider: ProviderKind::Mock,
                model: "mock".to_string(),
                base_url: ProviderKind::Mock.default_base_url().to_string(),
                config_source: ConfigSource::Explicit,
                has_api_key: false,
                api_key_source: "none".to_string(),
                probe: ProviderProbeResult {
                    reachable: true,
                    models: Vec::new(),
                    matched_model: None,
                    error: None,
                },
            },
            sources: SourceMountsOverview {
                primary: None,
                saved_mounts: Vec::new(),
                plugin_mounts: Vec::new(),
            },
            plugins: DoctorPluginsSection {
                plugin_count: 0,
                skill_count: 0,
                diagnostics: Vec::new(),
            },
            clinician: DoctorClinicianSection {
                path: None,
                exists: false,
                clinician_instructions_loaded: false,
                clinician_instructions_snapshot_taken: false,
            },
            cases,
        }
    }

    #[test]
    fn doctor_renderer_shows_stale_lock_fields_and_neutral_or_warning_monotonicity() {
        let p = AnsiPalette::for_stdout(ColorMode::Never);
        let lock = StaleLockFile {
            path: PathBuf::from(r"C:\cos\case\.git\refs\heads\main.lock"),
            age_secs: Some(3725),
            guidance: "LOCK-GUIDANCE-MARKER".to_string(),
        };
        let cases = vec![
            sample_case(
                "stale-lock-case",
                vec![lock],
                MainMonotonicityStatus::Monotonic {
                    last_known_main: "a".repeat(40),
                    current_main: "b".repeat(40),
                },
            ),
            sample_case(
                "unchecked-case",
                Vec::new(),
                MainMonotonicityStatus::Unchecked,
            ),
            sample_case(
                "rewritten-case",
                Vec::new(),
                MainMonotonicityStatus::ExternalRewriteDetected {
                    last_known_main: "c".repeat(40),
                    current_main: "d".repeat(40),
                    warning: "EXTERNAL-REWRITE-MARKER".to_string(),
                },
            ),
        ];
        let report = empty_report_with_cases(DoctorCasesSection { cases, error: None });
        let rendered = render_doctor_report(&report, &p);

        assert!(rendered.contains("[5/5] 病例仓"));
        assert!(rendered.contains("stale-lock-case"));
        assert!(rendered.contains(r"C:\cos\case\.git\refs\heads\main.lock"));
        assert!(rendered.contains("age: 3725s"));
        assert!(rendered.contains("guidance: LOCK-GUIDANCE-MARKER"));
        assert!(rendered.contains("main_monotonicity: Monotonic"));
        assert!(rendered.contains("main_monotonicity: Unchecked"));
        assert!(rendered.contains("⚠ ExternalRewriteDetected"));
        assert!(rendered.contains("warning: EXTERNAL-REWRITE-MARKER"));
        assert!(rendered.contains("陈旧锁文件 1 个，main 外部改写告警 1 个"));

        // Monotonic and Unchecked are neutral: no warning marker on those status lines.
        let monotonic_line = rendered
            .lines()
            .find(|line| line.contains("main_monotonicity: Monotonic"))
            .unwrap();
        assert!(!monotonic_line.contains('⚠'));
        let unchecked_line = rendered
            .lines()
            .find(|line| line.contains("main_monotonicity: Unchecked"))
            .unwrap();
        assert!(!unchecked_line.contains('⚠'));
        let rewrite_line = rendered
            .lines()
            .find(|line| {
                line.contains("main_monotonicity:") && line.contains("ExternalRewriteDetected")
            })
            .unwrap();
        assert!(rewrite_line.contains('⚠'));

        // A failing case section becomes a warning; the other four groups still render.
        let failed = empty_report_with_cases(DoctorCasesSection {
            cases: Vec::new(),
            error: Some("data_dir 未配置".to_string()),
        });
        let rendered = render_doctor_report(&failed, &p);
        assert!(rendered.contains("无法枚举病例仓: data_dir 未配置"));
        for group in [
            "[1/5] Provider",
            "[2/5] 只读真源",
            "[3/5] 专科插件告警",
            "[4/5] CLINICIAN.md",
            "[5/5] 病例仓",
        ] {
            assert!(rendered.contains(group), "missing {group} in:\n{rendered}");
        }

        // An empty case list is a normal, healthy report.
        let empty = empty_report_with_cases(DoctorCasesSection {
            cases: Vec::new(),
            error: None,
        });
        let rendered = render_doctor_report(&empty, &p);
        assert!(rendered.contains("暂无病例仓"));
        assert!(rendered.contains("未挂载任何只读真源"));
        assert!(rendered.contains("无插件告警"));
    }
}
