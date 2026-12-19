pub mod at;
pub mod attach;
pub mod clipboard;
pub mod commands;
pub mod doctor;
pub mod render;
pub mod repl;

use std::io::{self, IsTerminal, Read, Write};
use std::process::ExitCode;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::{
    AppConfig, BranchCommand, CaseCommand, CliArgs, CliCommand, ConfigError, ConfigSource,
    OutputFormat,
};
pub use crate::engine::{
    EXIT_CONFIG_OR_USAGE, EXIT_CONFLICT, EXIT_ERROR, EXIT_INTERRUPTED, EXIT_NOT_FOUND, EXIT_OK,
    EXIT_UNVERIFIED_ACK_REQUIRED, EXIT_VERIFICATION_FAILED,
};
use crate::engine::{
    ChatTurnInput, ClinicalEngine, EngineError, MergeBranchInput, ModelChoice,
    ProviderModelSetupInput,
};
use crate::ledger::LedgerError;
use crate::protocol::{ChatMessage, FinishReason, StreamEvent, TokenUsage};
use crate::provider::{build_provider_from_config, Provider};
use crate::server::{self, AppState};
use crate::tools::ToolDefinitionSpec;

use self::render::{
    render_branch_files, render_branch_preview, render_branches_list, render_case_detail,
    render_cases_list, render_main_history, render_mcp_summary, render_merge_outcome,
    render_plugins_list, render_timeline, truncate_summary, AnsiPalette,
};

/// Placeholder provider used in interactive REPL when a non-mock remote provider lacks an API key,
/// allowing the REPL and `/model` / `/case` / `/review` / `/merge` to start cleanly without silently
/// pretending to be `MockProvider`.
pub struct UnconfiguredProvider {
    pub hint: String,
}

impl Provider for UnconfiguredProvider {
    fn name(&self) -> &'static str {
        "unconfigured"
    }

    fn stream_chat<'a>(
        &'a self,
        _messages: Vec<ChatMessage>,
        tx: mpsc::Sender<StreamEvent>,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        let hint = self.hint.clone();
        Box::pin(async move {
            let _ = tx.send(StreamEvent::Error { message: hint }).await;
        })
    }

    fn stream_chat_with_tools<'a>(
        &'a self,
        _messages: Vec<ChatMessage>,
        _tools: Vec<ToolDefinitionSpec>,
        _tool_choice: Option<String>,
        tx: mpsc::Sender<StreamEvent>,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        let hint = self.hint.clone();
        Box::pin(async move {
            let _ = tx.send(StreamEvent::Error { message: hint }).await;
        })
    }
}

pub fn build_cli_provider_or_unconfigured(config: &AppConfig) -> (Arc<dyn Provider>, Option<String>) {
    if let Err(err) = config.validate() {
        let hint = format!(
            "{err}。请运行 `/model set ...` 配置、设置 `.env`，或以 `--provider mock` 启动离线调试。"
        );
        return (Arc::new(UnconfiguredProvider { hint: hint.clone() }), Some(hint));
    }
    match build_provider_from_config(config) {
        Ok(p) => (p, None),
        Err(err) => {
            let hint = format!("初始化 Provider 失败: {err}");
            (Arc::new(UnconfiguredProvider { hint: hint.clone() }), Some(hint))
        }
    }
}

fn print_engine_error(err: &EngineError, json_mode: bool) -> ExitCode {
    let (_, exit_code, code) = err.classify();
    if json_mode {
        let payload = match err {
            EngineError::Ledger(LedgerError::VerificationFailed(report)) => json!({
                "ok": false,
                "code": code,
                "error": format!("🔴 FAIL 红灯阻断：确定性校验存在错误，禁止合入 main（{}）", report.summary_trailer()),
                "report": report,
            }),
            EngineError::Ledger(LedgerError::UnverifiedRequiresAcknowledgement(report)) => json!({
                "ok": false,
                "code": code,
                "error": format!("🟡 UNVERIFIED 黄灯告警：{}，请加 `--ack-unverified` 显式知情确认", report.summary_trailer()),
                "report": report,
            }),
            other => json!({ "ok": false, "code": code, "error": other.to_string() }),
        };
        let _ = write_stdout_line(
            &serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".into()),
        );
    } else {
        eprintln!("错误: {err}");
    }
    ExitCode::from(exit_code)
}

fn is_json_flag(args: &CliArgs) -> bool {
    args.json || matches!(args.output_format, OutputFormat::Json)
}

pub async fn dispatch(args: CliArgs, config: AppConfig, port_explicit: bool) -> ExitCode {
    if args.command.is_some() && args.prompt.is_some() {
        eprintln!("参数错误：`-p/--print` 不能与子命令同时使用。");
        return ExitCode::from(EXIT_CONFIG_OR_USAGE);
    }

    match &args.command {
        Some(CliCommand::Serve) => run_serve(config).await,
        Some(_) => run_atomic_subcommand(&args, config).await,
        None if args.prompt.is_none() && port_explicit => run_serve(config).await,
        None => {
            let stdin_is_tty = io::stdin().is_terminal();
            if args.prompt.is_some() || !stdin_is_tty {
                run_headless(args, config).await
            } else {
                repl::run_repl(args, config).await
            }
        }
    }
}

pub(crate) fn resolve_cli_case_and_branch(
    engine: &ClinicalEngine,
    case_arg: Option<&str>,
    branch_arg: Option<&str>,
) -> Result<(Option<String>, Option<String>, Option<String>), (u8, String)> {
    let (active_case_id, active_case_name) = if let Some(c) = case_arg.map(str::trim).filter(|s| !s.is_empty()) {
        match engine.find_case_repo(c) {
            Ok((name, repo)) => (Some(repo.case_id().to_string()), Some(name)),
            Err(err) => {
                return Err((err.classify().1, format!("绑定病例失败: {err}")));
            }
        }
    } else {
        (None, None)
    };

    let active_branch = if let Some(b) = branch_arg.map(str::trim).filter(|s| !s.is_empty()) {
        let Some(cid) = active_case_id.as_deref() else {
            return Err((
                EXIT_CONFIG_OR_USAGE,
                "指定 `--branch` 前必须同时提供 `--case`".to_string(),
            ));
        };
        if b == "main" {
            Some("main".to_string())
        } else {
            match engine.list_branches(cid) {
                Ok(branches) if branches.iter().any(|info| info.name == b) => Some(b.to_string()),
                Ok(_) => {
                    return Err((
                        EXIT_NOT_FOUND,
                        format!("未找到工作分支 `{b}`，请先创建或检查分支名。"),
                    ));
                }
                Err(err) => {
                    return Err((err.classify().1, format!("读取分支失败: {err}")));
                }
            }
        }
    } else {
        None
    };

    Ok((active_case_id, active_case_name, active_branch))
}

/// Resolves `--resume`, `--continue`, or `--session` into the session id to use.
/// Shared by headless and REPL so both surfaces behave identically.
pub(crate) fn resolve_initial_session(
    engine: &ClinicalEngine,
    case_id: Option<&str>,
    branch: Option<&str>,
    args: &CliArgs,
) -> Result<Option<String>, (u8, String)> {
    let fail = |err: &EngineError, label: &str| (err.classify().1, format!("{label}: {err}"));
    if let Some(sid) = args.resume.as_deref() {
        return engine
            .restore_session(case_id, branch, sid.trim())
            .map(|res| Some(res.session_id))
            .map_err(|err| fail(&err, "恢复会话失败"));
    }
    if args.continue_session {
        let latest = engine
            .latest_session_id(case_id, branch)
            .map_err(|err| fail(&err, "读取最近会话失败"))?
            .ok_or_else(|| (EXIT_NOT_FOUND, "未找到可续接的历史会话".to_string()))?;
        engine
            .restore_session(case_id, branch, &latest)
            .map_err(|err| fail(&err, "续接会话失败"))?;
        return Ok(Some(latest));
    }
    if let Some(sid) = args.session.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        engine
            .restore_session(case_id, branch, sid)
            .map_err(|err| fail(&err, "恢复会话失败"))?;
        return Ok(Some(sid.to_string()));
    }
    Ok(None)
}

pub async fn prepare_non_interactive_engine(
    config: AppConfig,
) -> Result<Arc<ClinicalEngine>, String> {
    if config.config_source == ConfigSource::Unconfigured {
        return Err(ConfigError::NotConfigured.to_string());
    }
    config
        .validate_structural()
        .map_err(|err| err.to_string())?;

    let (init_provider, _) = build_cli_provider_or_unconfigured(&config);
    let engine = ClinicalEngine::new(config.clone(), init_provider);

    if config.config_source == ConfigSource::AutoDetectedEnv
        && (config.model.trim().is_empty() || config.context_window_tokens.is_none())
    {
        let model_empty = config.model.trim().is_empty();
        let setup = ProviderModelSetupInput {
            update: engine.get_provider_config_view().update_input(),
            apply_probe_context_window: true,
        };
        engine
            .probe_and_apply_provider_config(setup, |probe| {
                let has_metadata = if model_empty {
                    probe.reachable && !probe.models.is_empty()
                } else {
                    probe.matched_model.is_some()
                };
                if has_metadata {
                    ModelChoice::Auto
                } else {
                    ModelChoice::Skip
                }
            })
            .await
            .map_err(|err| format!("同步模型配置失败: {err}"))?;
    }

    let final_cfg = engine.current_config();
    final_cfg.validate().map_err(|err| err.to_string())?;
    if engine.current_provider().name() == "unconfigured" {
        let provider = build_provider_from_config(&final_cfg)
            .map_err(|err| format!("初始化 Provider 失败: {err}"))?;
        engine.update_provider(final_cfg, provider);
    }
    engine.ensure_mcp_initialized().await;
    Ok(engine)
}

pub async fn run_serve(config: AppConfig) -> ExitCode {
    let engine = match prepare_non_interactive_engine(config).await {
        Ok(e) => e,
        Err(msg) => {
            eprintln!("配置错误: {msg}");
            return ExitCode::from(EXIT_CONFIG_OR_USAGE);
        }
    };
    let config = engine.current_config();
    let provider = engine.current_provider();

    let bind_addr = config.bind_addr();
    let listener = match TcpListener::bind(bind_addr).await {
        Ok(listener) => listener,
        Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
            eprintln!(
                "端口 127.0.0.1:{} 已被占用，请更换 --port 参数",
                config.port
            );
            return ExitCode::from(EXIT_ERROR);
        }
        Err(err) => {
            eprintln!("监听 127.0.0.1:{} 失败: {err}", config.port);
            return ExitCode::from(EXIT_ERROR);
        }
    };

    let actual_addr = match listener.local_addr() {
        Ok(addr) => addr,
        Err(err) => {
            eprintln!("获取监听地址失败: {err}");
            return ExitCode::from(EXIT_ERROR);
        }
    };
    let startup_url = format!("http://{actual_addr}");
    let provider_name = provider.name();
    let model_name = config.model.clone();
    let base_url = config.base_url.clone();
    let data_dir_display = config
        .data_dir
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "(disabled)".to_string());
    let source_dir_display = config
        .source_dir
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "(none)".to_string());

    let state = AppState::from_engine(Arc::clone(&engine));
    let router = server::build_router(state);

    // Explicit handshake line for desktop/child-process launchers (especially `--port 0`).
    println!("Clinical-OS listening on {startup_url}");
    let _ = io::stdout().flush();

    tracing::info!(
        url = %startup_url,
        provider = %provider_name,
        model = %model_name,
        base_url = %base_url,
        data_dir = %data_dir_display,
        source_dir = %source_dir_display,
        "Clinical-OS v{} 服务已启动",
        env!("CARGO_PKG_VERSION")
    );

    if let Err(err) = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        eprintln!("服务运行异常退出: {err}");
        engine.shutdown_mcp().await;
        return ExitCode::from(EXIT_ERROR);
    }

    engine.shutdown_mcp().await;
    ExitCode::SUCCESS
}

async fn shutdown_signal() {
    if let Err(err) = tokio::signal::ctrl_c().await {
        tracing::warn!(error = %err, "监听 Ctrl+C 信号失败");
        return;
    }
    tracing::info!("收到退出信号，正在优雅关闭 Clinical-OS...");
}

async fn run_atomic_subcommand(args: &CliArgs, config: AppConfig) -> ExitCode {
    let json_mode = is_json_flag(args);
    let palette = AnsiPalette::for_stdout(args.color);
    let (dummy_provider, _) = build_cli_provider_or_unconfigured(&config);
    let engine = ClinicalEngine::new(config, dummy_provider);

    let Some(cmd) = args.command.as_ref() else {
        return ExitCode::from(EXIT_CONFIG_OR_USAGE);
    };

    match cmd {
        CliCommand::Case { action } => match action {
            CaseCommand::List => match engine.list_cases() {
                Ok(cases) => {
                    if json_mode {
                        print_json(&json!({ "ok": true, "cases": cases }));
                    } else {
                        let _ = write_stdout_line(&render_cases_list(&cases, false, &palette));
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => print_engine_error(&err, json_mode),
            },
            CaseCommand::Create { name } => match engine.create_case(name) {
                Ok(case) => {
                    if json_mode {
                        print_json(&json!({ "ok": true, "case": case }));
                    } else {
                        let _ = write_stdout_line(&format!(
                            "{} 已创建病例「{}」 ({})",
                            palette.green("✔"),
                            palette.bold(&case.name),
                            case.case_id
                        ));
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => print_engine_error(&err, json_mode),
            },
            CaseCommand::Show { id } => match engine.get_case_detail(id, 20) {
                Ok(detail) => {
                    if json_mode {
                        print_json(&json!({ "ok": true, "case": detail }));
                    } else {
                        let _ = write_stdout_line(&render_case_detail(&detail, &palette));
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => print_engine_error(&err, json_mode),
            },
        },
        CliCommand::Branch { action } => match action {
            BranchCommand::List { case_id } => match engine.list_branches(case_id) {
                Ok(branches) => {
                    if json_mode {
                        print_json(&json!({ "ok": true, "branches": branches }));
                    } else {
                        let _ = write_stdout_line(&render_branches_list(&branches, &palette));
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => print_engine_error(&err, json_mode),
            },
            BranchCommand::Create { case_id, name } => match engine.create_branch(case_id, name) {
                Ok(branch) => {
                    if json_mode {
                        print_json(&json!({ "ok": true, "branch": branch }));
                    } else {
                        let _ = write_stdout_line(&format!(
                            "{} 已创建工作分支 {} ({})",
                            palette.green("✔"),
                            palette.bold(&branch.name),
                            &branch.head_oid[..branch.head_oid.len().min(8)]
                        ));
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => print_engine_error(&err, json_mode),
            },
            BranchCommand::Delete { case_id, name } => match engine.delete_branch(case_id, name) {
                Ok(deleted) => {
                    if json_mode {
                        print_json(&json!({ "ok": true, "branch": deleted }));
                    } else {
                        let _ = write_stdout_line(&format!(
                            "{} 已删除工作分支 {}",
                            palette.green("✔"),
                            palette.bold(&deleted)
                        ));
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => print_engine_error(&err, json_mode),
            },
            BranchCommand::Files { case_id, branch } => {
                let target_branch = branch.as_deref().unwrap_or("main");
                match engine.get_branch_files(case_id, target_branch) {
                    Ok(snap) => {
                        if json_mode {
                            print_json(&json!({ "ok": true, "snapshot": snap }));
                        } else {
                            let _ = write_stdout_line(&render_branch_files(&snap, &palette));
                        }
                        ExitCode::SUCCESS
                    }
                    Err(err) => print_engine_error(&err, json_mode),
                }
            }
        },
        CliCommand::Review {
            case_id,
            branch,
            no_verify,
        } => match engine.preview_branch(case_id, branch, !no_verify) {
            Ok(preview) => {
                if json_mode {
                    print_json(&json!({ "ok": true, "preview": preview }));
                } else {
                    let _ = write_stdout_line(&render_branch_preview(&preview, &palette));
                }
                ExitCode::SUCCESS
            }
            Err(err) => print_engine_error(&err, json_mode),
        },
        CliCommand::Merge {
            case_id,
            branch,
            kind,
            occurred_at,
            subject,
            body,
            corrects_commit,
            confirmed_by,
            ack_unverified,
            keep_branch,
            session_ref,
        } => {
            let preview = match engine.preview_branch(case_id, branch, true) {
                Ok(p) => p,
                Err(err) => return print_engine_error(&err, json_mode),
            };
            let input = MergeBranchInput {
                expected_branch_head: preview.preview.branch_head,
                expected_main_head: preview.preview.main_head,
                kind: kind.clone(),
                occurred_at: occurred_at.clone(),
                corrects_commit: corrects_commit.clone(),
                subject: subject.clone(),
                body: body.clone(),
                confirmed_by: confirmed_by.clone(),
                session_ref: Some(
                    session_ref
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("cli-atomic")
                        .to_string(),
                ),
                acknowledge_unverified: *ack_unverified,
                delete_branch: !*keep_branch,
            };
            match engine.confirm_and_merge_branch(case_id, branch, input) {
                Ok(outcome) => {
                    if json_mode {
                        print_json(&json!({ "ok": true, "outcome": outcome }));
                    } else {
                        let _ = write_stdout_line(&render_merge_outcome(&outcome, &palette));
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => print_engine_error(&err, json_mode),
            }
        }
        CliCommand::Plugins => {
            let plugins = engine.list_plugins();
            if json_mode {
                print_json(&json!({ "ok": true, "plugins": plugins }));
            } else {
                let _ = write_stdout_line(&render_plugins_list(&plugins, &palette));
            }
            ExitCode::SUCCESS
        }
        CliCommand::Mcp => {
            engine.ensure_mcp_initialized().await;
            let summary = engine.mcp_summary();
            if json_mode {
                print_json(&json!({
                    "ok": true,
                    "initialized": summary.initialized,
                    "servers": summary.servers,
                    "diagnostics": summary.diagnostics,
                }));
            } else {
                let _ = write_stdout_line(&render_mcp_summary(&summary, &palette));
            }
            engine.shutdown_mcp().await;
            ExitCode::SUCCESS
        }
        CliCommand::History { case_id, limit } => match engine.main_history(case_id, *limit) {
            Ok(history) => {
                if json_mode {
                    print_json(&json!({ "ok": true, "history": history }));
                } else {
                    let _ = write_stdout_line(&render_main_history(&history, &palette));
                }
                ExitCode::SUCCESS
            }
            Err(err) => print_engine_error(&err, json_mode),
        },
        CliCommand::Timeline { case_id } => match engine.timeline(case_id) {
            Ok(timeline) => {
                if json_mode {
                    print_json(&json!({ "ok": true, "timeline": timeline }));
                } else {
                    let _ = write_stdout_line(&render_timeline(&timeline, &palette));
                }
                ExitCode::SUCCESS
            }
            Err(err) => print_engine_error(&err, json_mode),
        },
        CliCommand::Serve => ExitCode::SUCCESS,
    }
}

/// Writes raw text to stdout; returns `false` on write failure (notably `BrokenPipe`) instead of panicking.
fn write_stdout_raw(text: &str) -> bool {
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(text.as_bytes())
        .and_then(|_| stdout.flush())
        .is_ok()
}

/// Writes one line to stdout; returns `false` on write failure (notably `BrokenPipe`) instead of panicking.
fn write_stdout_line(line: &str) -> bool {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{line}")
        .and_then(|_| stdout.flush())
        .is_ok()
}

fn print_json(val: &serde_json::Value) {
    let _ = write_stdout_line(
        &serde_json::to_string_pretty(val).unwrap_or_else(|_| "{}".to_string()),
    );
}

fn read_headless_prompt(args: &CliArgs) -> Result<String, String> {
    if let Some(p) = args.prompt.as_deref() {
        if p == "-" {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| format!("读取标准输入失败: {e}"))?;
            let trimmed = buf.trim();
            if trimmed.is_empty() {
                return Err("标准输入为空，无法执行无头对话".to_string());
            }
            return Ok(buf);
        }
        if p.trim().is_empty() {
            return Err("`-p/--print` 提示词不能为空".to_string());
        }
        return Ok(p.to_string());
    }

    let mut buf = String::new();
    io::stdin()
        .read_to_string(&mut buf)
        .map_err(|e| format!("读取标准输入失败: {e}"))?;
    if buf.trim().is_empty() {
        return Err("管道标准输入为空，请提供提示词或使用 `-p \"...\"`".to_string());
    }
    Ok(buf)
}

async fn run_headless(args: CliArgs, config: AppConfig) -> ExitCode {
    let engine = match prepare_non_interactive_engine(config).await {
        Ok(e) => e,
        Err(msg) => {
            emit_headless_error(args.output_format, &msg);
            return ExitCode::from(EXIT_CONFIG_OR_USAGE);
        }
    };
    let code = run_headless_with_engine(args, Arc::clone(&engine)).await;
    engine.shutdown_mcp().await;
    code
}

async fn run_headless_with_engine(args: CliArgs, engine: Arc<ClinicalEngine>) -> ExitCode {
    let prompt = match read_headless_prompt(&args) {
        Ok(p) => p,
        Err(msg) => {
            emit_headless_error(args.output_format, &msg);
            return ExitCode::from(EXIT_CONFIG_OR_USAGE);
        }
    };

    let (resolved_case_id, _, resolved_branch) =
        match resolve_cli_case_and_branch(&engine, args.case.as_deref(), args.branch.as_deref()) {
            Ok(v) => v,
            Err((code, msg)) => {
                emit_headless_error(args.output_format, &msg);
                return ExitCode::from(code);
            }
        };

    // Resolve session continuity (`--resume`, `--continue`, or existing `--session`).
    let resolved_session_id = match resolve_initial_session(
        &engine,
        resolved_case_id.as_deref(),
        resolved_branch.as_deref(),
        &args,
    ) {
        Ok(sid) => sid,
        Err((code, msg)) => {
            emit_headless_error(args.output_format, &msg);
            return ExitCode::from(code);
        }
    };

    let input = ChatTurnInput {
        message: prompt,
        case_id: resolved_case_id,
        branch: resolved_branch,
        session_id: resolved_session_id,
        enable_tools: None,
        attachments: Vec::new(),
        reasoning_effort: None,
    };

    let mut started = match engine.start_chat_turn(input) {
        Ok(s) => s,
        Err(err) => {
            emit_headless_error(args.output_format, &err.to_string());
            return ExitCode::from(err.classify().1);
        }
    };

    let cancel_on_ctrlc = started.cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            cancel_on_ctrlc.cancel();
        }
    });

    let err_palette = AnsiPalette::for_stderr(args.color);
    let mut content_buf = String::new();
    let mut reasoning_buf = String::new();
    let mut last_usage: Option<TokenUsage> = None;
    let mut finish_reason: Option<FinishReason> = None;
    let mut error_msg: Option<String> = None;
    let mut interrupted_msg: Option<String> = None;
    let mut ended_with_newline = true;

    while let Some(ev) = started.rx.recv().await {
        if args.output_format == OutputFormat::StreamJson {
            if let Ok(line) = serde_json::to_string(&ev) {
                if !write_stdout_line(&line) {
                    started.cancel.cancel();
                    let _ = (&mut started.done_rx).await;
                    return ExitCode::SUCCESS;
                }
            }
        }
        match ev {
            StreamEvent::ReasoningDelta { text } => {
                reasoning_buf.push_str(&text);
            }
            StreamEvent::ContentDelta { text } => {
                if args.output_format == OutputFormat::Text {
                    if !write_stdout_raw(&text) {
                        started.cancel.cancel();
                        let _ = (&mut started.done_rx).await;
                        return ExitCode::SUCCESS;
                    }
                    ended_with_newline = text.ends_with('\n');
                }
                content_buf.push_str(&text);
            }
            StreamEvent::ToolCallStarted { name, arguments, .. } => {
                if args.output_format == OutputFormat::Text {
                    let arg_sum = truncate_summary(&arguments, 80);
                    eprintln!("{} {}({})", err_palette.dim("⏺"), name, err_palette.dim(&arg_sum));
                }
            }
            StreamEvent::ToolCallResult {
                name,
                output,
                is_error,
                ..
            } => {
                if args.output_format == OutputFormat::Text {
                    let sum = truncate_summary(&output, 100);
                    if is_error {
                        eprintln!("  {} {}: {}", err_palette.red("⎿ 错误"), name, sum);
                    } else {
                        eprintln!("  {} {}", err_palette.dim("⎿"), err_palette.dim(&sum));
                    }
                }
            }
            StreamEvent::LoopWarning {
                tool_name,
                repeat_count,
                message,
            } => {
                if args.output_format == OutputFormat::Text {
                    eprintln!(
                        "{}",
                        err_palette.yellow(&format!(
                            "⚠ 循环提醒 ({tool_name} x{repeat_count}): {message}"
                        ))
                    );
                }
            }
            StreamEvent::Compacted {
                epoch,
                folded_messages,
                kept_messages,
                auto,
                ..
            } => {
                if args.output_format == OutputFormat::Text {
                    eprintln!(
                        "{}",
                        err_palette.dim(&format!(
                            "📦 上下文已{}压缩（epoch={epoch}，折叠 {folded_messages} 条，保留 {kept_messages} 条）",
                            if auto { "自动" } else { "手动" }
                        ))
                    );
                }
            }
            StreamEvent::Usage { usage } => {
                last_usage = Some(usage);
            }
            StreamEvent::Done { finish_reason: fr } => {
                finish_reason = Some(fr);
                break;
            }
            StreamEvent::Interrupted { reason } => {
                interrupted_msg = Some(reason);
                break;
            }
            StreamEvent::Error { message } => {
                error_msg = Some(message);
                break;
            }
            StreamEvent::ToolCallCompleted { .. } => {}
        }
    }

    // Ensure background task finishes committing history and syncing JSONL before exit.
    let _ = (&mut started.done_rx).await;

    if error_msg.is_none() && interrupted_msg.is_none() && finish_reason.is_none() {
        emit_headless_error(
            args.output_format,
            "响应流在未收到 Done/Error/Interrupted 终结事件前意外关闭",
        );
        return ExitCode::from(EXIT_ERROR);
    }

    if let Some(err) = error_msg {
        match args.output_format {
            OutputFormat::Json => {
                print_json(&json!({
                    "ok": false,
                    "session_id": started.session_id,
                    "case_id": started.resolved_case_id,
                    "error": err,
                }));
            }
            OutputFormat::Text => {
                if !ended_with_newline {
                    let _ = write_stdout_line("");
                }
                eprintln!("{}", err_palette.red(&format!("错误: {err}")));
            }
            OutputFormat::StreamJson => {}
        }
        return ExitCode::from(EXIT_ERROR);
    }

    if let Some(reason) = interrupted_msg {
        match args.output_format {
            OutputFormat::Json => {
                print_json(&json!({
                    "ok": false,
                    "session_id": started.session_id,
                    "case_id": started.resolved_case_id,
                    "interrupted": reason,
                }));
            }
            OutputFormat::Text => {
                if !ended_with_newline {
                    let _ = write_stdout_line("");
                }
                eprintln!("{}", err_palette.yellow(&format!("[已中断: {reason}]")));
            }
            OutputFormat::StreamJson => {}
        }
        return ExitCode::from(EXIT_INTERRUPTED);
    }

    match args.output_format {
        OutputFormat::Text => {
            if !content_buf.is_empty() && !ended_with_newline {
                let _ = write_stdout_line("");
            }
        }
        OutputFormat::Json => {
            print_json(&json!({
                "ok": true,
                "session_id": started.session_id,
                "case_id": started.resolved_case_id,
                "branch": args.branch,
                "content": content_buf,
                "reasoning": reasoning_buf,
                "finish_reason": finish_reason,
                "usage": last_usage,
            }));
        }
        OutputFormat::StreamJson => {}
    }

    ExitCode::SUCCESS
}

fn emit_headless_error(format: OutputFormat, message: &str) {
    match format {
        OutputFormat::Json => {
            print_json(&json!({ "ok": false, "error": message }));
        }
        OutputFormat::StreamJson => {
            if let Ok(line) = serde_json::to_string(&StreamEvent::Error {
                message: message.to_string(),
            }) {
                let _ = write_stdout_line(&line);
            }
        }
        OutputFormat::Text => {
            eprintln!("错误: {message}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderKind;
    use crate::provider::mock::MockProvider;
    use axum::routing::get;
    use axum::Router;

    #[tokio::test]
    async fn prepare_non_interactive_engine_auto_probes_empty_model_and_context_window() {
        let app = Router::new().route(
            "/models",
            get(|| async {
                axum::Json(json!({
                    "data": [
                        {
                            "id": "deepseek-pro-test",
                            "display_name": "DeepSeek Pro Test",
                            "context_length": 131072,
                            "max_output_tokens": 8192,
                            "input_modalities": ["text", "image"]
                        }
                    ]
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1) Empty model under AutoDetectedEnv picks first model and fills context_window
        let cfg_empty = AppConfig {
            config_source: ConfigSource::AutoDetectedEnv,
            provider: ProviderKind::OpenAiChat,
            base_url: format!("http://{addr}"),
            model: String::new(),
            api_key: Some("sk-test".to_string()),
            context_window_tokens: None,
            ..AppConfig::default()
        };
        let eng1 = prepare_non_interactive_engine(cfg_empty).await.unwrap();
        let view1 = eng1.get_provider_config_view();
        assert_eq!(view1.model, "deepseek-pro-test");
        assert_eq!(view1.context_window_tokens, Some(131_072));
        assert_eq!(view1.model_display_name.as_deref(), Some("DeepSeek Pro Test"));
        assert_eq!(view1.input_modalities, vec!["text", "image"]);

        // 2) Non-empty model with context_window=None fills context_window metadata
        let cfg_no_win = AppConfig {
            config_source: ConfigSource::AutoDetectedEnv,
            provider: ProviderKind::OpenAiChat,
            base_url: format!("http://{addr}"),
            model: "deepseek-pro-test".to_string(),
            api_key: Some("sk-test".to_string()),
            context_window_tokens: None,
            ..AppConfig::default()
        };
        let eng2 = prepare_non_interactive_engine(cfg_no_win).await.unwrap();
        assert_eq!(
            eng2.get_provider_config_view().context_window_tokens,
            Some(131_072)
        );

        server_task.abort();
    }

    #[test]
    fn resolve_cli_case_and_branch_returns_accurate_exit_codes() {
        let tmp = std::env::temp_dir().join(format!("cos_cli_branch_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let cfg = AppConfig {
            data_dir: Some(tmp.clone()),
            ..AppConfig::default()
        };
        let engine = ClinicalEngine::new(cfg, Arc::new(MockProvider::new()));
        let created = engine.create_case("测试").unwrap();
        let _ = engine.create_branch(&created.case_id, "visit-1").unwrap();

        let err_no_case = resolve_cli_case_and_branch(&engine, None, Some("visit-1")).unwrap_err();
        assert_eq!(err_no_case.0, EXIT_CONFIG_OR_USAGE);

        let err_missing_branch =
            resolve_cli_case_and_branch(&engine, Some(&created.case_id), Some("no-such")).unwrap_err();
        assert_eq!(err_missing_branch.0, EXIT_NOT_FOUND);

        let ok = resolve_cli_case_and_branch(&engine, Some(&created.case_id), Some("visit-1")).unwrap();
        assert_eq!(ok.0.as_deref(), Some(created.case_id.as_str()));
        assert_eq!(ok.2.as_deref(), Some("visit-1"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
