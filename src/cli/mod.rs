pub mod at;
pub mod attach;
pub mod clipboard;
pub mod commands;
pub mod doctor;
pub mod render;
pub mod repl;

use std::fs;
use std::io::{self, Read, Write};
use std::process::ExitCode;
use std::sync::Arc;

use futures::future::BoxFuture;
use luoyin_daemon::{
    ChatTurnInput, DaemonEngine, DaemonError, MergeBranchInput, build_provider_from_spec,
};
use luoyin_ledger::LedgerError;
use luoyin_runtime::{
    ChatMessage, ChatRequestOptions, Provider, StreamEvent, TokenUsage, ToolDefinitionSpec,
};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::config::{AppConfig, BranchCommand, CaseCommand, CliArgs, CliCommand, OutputFormat};
use crate::distro::{
    TRAILER_CLINICAL_ENCOUNTER, build_clinical_engine, collect_doctor_report, run_clinical_serve,
};

use self::commands::ReplState;
use self::doctor::render_doctor_report;
use self::render::{
    AnsiPalette, render_branch_files, render_branch_preview, render_branches_list,
    render_ledger_detail, render_ledgers_list, render_merge_outcome, render_timeline,
};

// Stable CLI exit codes aligned with LuoYin.
pub const EXIT_OK: u8 = 0;
pub const EXIT_ERROR: u8 = 1;
pub const EXIT_CONFIG_OR_USAGE: u8 = 2;
pub const EXIT_VERIFICATION_FAILED: u8 = 3;
pub const EXIT_UNVERIFIED_ACK_REQUIRED: u8 = 4;
pub const EXIT_CONFLICT: u8 = 5;
pub const EXIT_NOT_FOUND: u8 = 6;
pub const EXIT_POLICY_DENIED: u8 = 7;
pub const EXIT_INTERRUPTED: u8 = 130;

/// Placeholder provider allowing interactive REPL & local commands to launch even before an API key
/// is configured, without silently pretending to be `MockProvider`.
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
        _tools: Vec<ToolDefinitionSpec>,
        _options: ChatRequestOptions,
        tx: mpsc::Sender<StreamEvent>,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        let hint = self.hint.clone();
        Box::pin(async move {
            let _ = tx.send(StreamEvent::Error { message: hint }).await;
        })
    }
}

pub fn exit_code_for_error(err: &DaemonError) -> u8 {
    match err {
        DaemonError::DataDirNotConfigured
        | DaemonError::SourceDirNotConfigured
        | DaemonError::InvalidInput { .. }
        | DaemonError::ProviderBuild(_) => EXIT_CONFIG_OR_USAGE,
        DaemonError::NotFound { .. } => EXIT_NOT_FOUND,
        DaemonError::Conflict { .. } => EXIT_CONFLICT,
        DaemonError::Ledger(lerr) => match lerr {
            LedgerError::VerificationFailed(_) => EXIT_VERIFICATION_FAILED,
            LedgerError::UnverifiedRequiresAcknowledgement(_) => EXIT_UNVERIFIED_ACK_REQUIRED,
            LedgerError::PolicyDenied(_) => EXIT_POLICY_DENIED,
            LedgerError::BranchNotFound(_) | LedgerError::RefNotFound(_) => EXIT_NOT_FOUND,
            LedgerError::BranchAlreadyExists(_)
            | LedgerError::MainHistoryRewritten { .. }
            | LedgerError::ReferenceOutOfDate { .. }
            | LedgerError::BranchHeadDrifted { .. }
            | LedgerError::MainHeadDrifted { .. }
            | LedgerError::MergeConflict(_)
            | LedgerError::CaseCollision { .. }
            | LedgerError::LockPermissionDenied { .. }
            | LedgerError::LockAlreadyExists { .. } => EXIT_CONFLICT,
            LedgerError::ProtectedMainBranch(_)
            | LedgerError::InvalidRefName(_)
            | LedgerError::InvalidPath(_)
            | LedgerError::InvalidTrailer(_)
            | LedgerError::InvalidCorrectionTarget(_)
            | LedgerError::MissingMergeBase(_)
            | LedgerError::InvalidConfig(_) => EXIT_CONFIG_OR_USAGE,
            LedgerError::Serialization(_) | LedgerError::Io(_) | LedgerError::Git { .. } => {
                EXIT_ERROR
            }
        },
        DaemonError::Transcript(luoyin_runtime::TranscriptError::InvalidSessionId(_)) => {
            EXIT_CONFIG_OR_USAGE
        }
        DaemonError::Attachment(luoyin_runtime::AttachmentError::NotFound(_)) => EXIT_NOT_FOUND,
        DaemonError::Attachment(
            luoyin_runtime::AttachmentError::InvalidId(_)
            | luoyin_runtime::AttachmentError::TooLarge { .. },
        ) => EXIT_CONFIG_OR_USAGE,
        DaemonError::Transcript(_) | DaemonError::Attachment(_) | DaemonError::Io(_) => EXIT_ERROR,
    }
}

pub fn build_cli_provider_or_unconfigured(
    config: &AppConfig,
) -> (Arc<dyn Provider>, Option<String>) {
    if let Err(err) = config.validate_provider() {
        let hint = format!("{err}");
        return (
            Arc::new(UnconfiguredProvider { hint: hint.clone() }),
            Some(hint),
        );
    }
    let daemon_cfg = config.to_daemon_config();
    match build_provider_from_spec(&daemon_cfg.provider) {
        Ok(p) => (p, None),
        Err(err) => {
            let hint = format!("初始化 Provider 失败: {err}");
            (
                Arc::new(UnconfiguredProvider { hint: hint.clone() }),
                Some(hint),
            )
        }
    }
}

/// Top-level CLI dispatcher invoked from `main.rs`.
pub async fn dispatch(args: CliArgs, config: AppConfig, port_explicit: bool) -> ExitCode {
    let palette = AnsiPalette::for_stdout(config.color);
    let json_mode = args.json || args.output_format == OutputFormat::Json;

    if matches!(args.command, Some(CliCommand::Serve))
        || (args.command.is_none() && args.prompt.is_none() && port_explicit)
    {
        let (provider, _) = build_cli_provider_or_unconfigured(&config);
        return match run_clinical_serve(config.to_daemon_config(), provider).await {
            Ok(()) => ExitCode::from(EXIT_OK),
            Err(err) => {
                eprintln!("错误: {err}");
                ExitCode::from(EXIT_ERROR)
            }
        };
    }

    if let Some(cmd) = args.command {
        return run_atomic_subcommand(cmd, &config, json_mode, palette).await;
    }

    if let Some(prompt_arg) = args.prompt {
        return run_headless_prompt(
            &prompt_arg,
            &config,
            args.ledger,
            args.branch,
            args.session,
            args.no_tools,
            args.output_format,
        )
        .await;
    }

    // Zero-argument interactive doctor REPL.
    let (provider, hint) = build_cli_provider_or_unconfigured(&config);
    let engine = build_clinical_engine(config.to_daemon_config(), provider);
    engine.reload_mcp().await;

    let (active_ledger_id, active_ledger_name) = match args.ledger.as_deref() {
        Some(q) => match engine.get_ledger_detail(q, 1) {
            Ok(d) => (Some(d.ledger_id), Some(d.name)),
            Err(err) => {
                eprintln!("警告: 绑定初始病例账本失败: {err}");
                (None, None)
            }
        },
        None => (None, None),
    };
    let session_id = args.session.unwrap_or_else(|| Uuid::new_v4().to_string());
    let repl_state = ReplState::new(
        engine,
        active_ledger_id,
        active_ledger_name,
        args.branch,
        session_id,
        palette,
    );
    repl::run_repl(repl_state, hint).await;
    ExitCode::from(EXIT_OK)
}

async fn run_atomic_subcommand(
    cmd: CliCommand,
    config: &AppConfig,
    json_mode: bool,
    palette: AnsiPalette,
) -> ExitCode {
    let (provider, _) = build_cli_provider_or_unconfigured(config);
    let engine = build_clinical_engine(config.to_daemon_config(), provider);

    match cmd {
        CliCommand::Serve => unreachable!("handled in dispatch"),
        CliCommand::Doctor => {
            let report = collect_doctor_report(&engine, None, None, None).await;
            if json_mode {
                print_json(&report);
            } else {
                println!("{}", render_doctor_report(&report, &palette));
            }
            ExitCode::from(EXIT_OK)
        }
        CliCommand::Mcp => {
            engine.reload_mcp().await;
            let ws = engine.workspace_status();
            engine.shutdown_mcp().await;
            if json_mode {
                print_json(&json!({
                    "ok": true,
                    "mcp_enabled": ws.mcp_enabled,
                    "mcp_tool_count": ws.mcp_tool_count,
                    "mcp_warnings": ws.mcp_warnings,
                }));
            } else {
                println!(
                    "mcp_enabled={}  mcp_tools={}",
                    ws.mcp_enabled, ws.mcp_tool_count
                );
                for w in ws.mcp_warnings {
                    println!("  ⚠ {w}");
                }
            }
            ExitCode::from(EXIT_OK)
        }
        CliCommand::Timeline { ledger } => match engine.get_dual_timeline(&ledger) {
            Ok(tl) => {
                if json_mode {
                    print_json(&json!({ "ok": true, "timeline": tl }));
                } else {
                    println!("{}", render_timeline(&tl, &palette));
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => print_daemon_error(&err, json_mode),
        },
        CliCommand::Export { ledger, output } => match engine.export_main_markdown(&ledger) {
            Ok(exported) => {
                if let Some(path) = output {
                    if let Some(parent) = path.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    if let Err(err) = fs::write(&path, &exported.markdown) {
                        eprintln!("写入导出文件失败: {err}");
                        return ExitCode::from(EXIT_ERROR);
                    }
                    if json_mode {
                        print_json(&json!({
                            "ok": true,
                            "ledger_id": exported.ledger_id,
                            "file_count": exported.file_count,
                            "path": path.display().to_string(),
                        }));
                    } else {
                        println!(
                            "已导出 {} 个文件 -> {}",
                            exported.file_count,
                            path.display()
                        );
                    }
                } else if json_mode {
                    print_json(&json!({ "ok": true, "export": exported }));
                } else {
                    print!("{}", exported.markdown);
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => print_daemon_error(&err, json_mode),
        },
        CliCommand::Case { action } => handle_case_action(&engine, action, json_mode, palette),
        CliCommand::Branch { action } => handle_branch_action(&engine, action, json_mode, palette),
        CliCommand::Review {
            ledger,
            branch,
            no_verify,
        } => match engine.preview_branch(&ledger, &branch, !no_verify) {
            Ok(preview) => {
                if json_mode {
                    print_json(&json!({ "ok": true, "preview": preview }));
                } else {
                    println!("{}", render_branch_preview(&preview, &palette));
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => print_daemon_error(&err, json_mode),
        },
        CliCommand::Merge {
            ledger,
            branch,
            kind,
            occurred_at,
            subject,
            body,
            corrects_commit,
            encounter,
            confirmed_by,
            trailers,
            ack_unverified,
            keep_branch,
        } => {
            let preview = match engine.preview_branch(&ledger, &branch, true) {
                Ok(p) => p,
                Err(err) => return print_daemon_error(&err, json_mode),
            };
            let mut extra_trailers = Vec::new();
            if let Some(enc) = encounter {
                extra_trailers.push((TRAILER_CLINICAL_ENCOUNTER.to_string(), enc));
            }
            for item in trailers {
                let Some((k, v)) = item.split_once('=') else {
                    eprintln!("无效的 --trailer 格式 '{item}'（应为 KEY=VALUE）");
                    return ExitCode::from(EXIT_CONFIG_OR_USAGE);
                };
                extra_trailers.push((k.trim().to_string(), v.trim().to_string()));
            }
            let input = MergeBranchInput {
                expected_branch_head: preview.preview.branch_head,
                expected_main_head: preview.preview.main_head,
                kind,
                occurred_at,
                corrects_commit,
                subject,
                body,
                confirmed_by,
                session_ref: None,
                extra_trailers,
                acknowledge_unverified: ack_unverified,
                delete_branch: !keep_branch,
            };
            match engine.confirm_and_merge_branch(&ledger, &branch, input) {
                Ok(outcome) => {
                    if json_mode {
                        print_json(&json!({ "ok": true, "outcome": outcome }));
                    } else {
                        println!("{}", render_merge_outcome(&outcome, &palette));
                    }
                    ExitCode::from(EXIT_OK)
                }
                Err(err) => print_daemon_error(&err, json_mode),
            }
        }
    }
}

fn handle_case_action(
    engine: &DaemonEngine,
    action: CaseCommand,
    json_mode: bool,
    palette: AnsiPalette,
) -> ExitCode {
    match action {
        CaseCommand::List => match engine.list_ledgers() {
            Ok(list) => {
                if json_mode {
                    print_json(&json!({ "ok": true, "ledgers": list }));
                } else {
                    println!("{}", render_ledgers_list(&list, &palette));
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => print_daemon_error(&err, json_mode),
        },
        CaseCommand::New { name, branch } => match engine.create_ledger(&name) {
            Ok(summary) => {
                if let Some(br) = branch.as_deref()
                    && let Err(err) = engine.create_branch(&summary.ledger_id, br)
                {
                    return print_daemon_error(&err, json_mode);
                }
                if json_mode {
                    print_json(&json!({ "ok": true, "ledger": summary, "branch": branch }));
                } else {
                    println!("created ledger {} ({})", summary.ledger_id, summary.name);
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => print_daemon_error(&err, json_mode),
        },
        CaseCommand::Show { ledger_id } => match engine.get_ledger_detail(&ledger_id, 30) {
            Ok(detail) => {
                if json_mode {
                    print_json(&json!({ "ok": true, "ledger": detail }));
                } else {
                    println!("{}", render_ledger_detail(&detail, &palette));
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => print_daemon_error(&err, json_mode),
        },
    }
}

fn handle_branch_action(
    engine: &DaemonEngine,
    action: BranchCommand,
    json_mode: bool,
    palette: AnsiPalette,
) -> ExitCode {
    match action {
        BranchCommand::List { ledger } => match engine.list_branches(&ledger) {
            Ok(branches) => {
                if json_mode {
                    print_json(&json!({ "ok": true, "branches": branches }));
                } else {
                    println!("{}", render_branches_list(&branches, &palette));
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => print_daemon_error(&err, json_mode),
        },
        BranchCommand::New { ledger, name } => match engine.create_branch(&ledger, &name) {
            Ok(info) => {
                if json_mode {
                    print_json(&json!({ "ok": true, "branch": info }));
                } else {
                    println!("created branch {} ({})", info.name, info.head_oid);
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => print_daemon_error(&err, json_mode),
        },
        BranchCommand::Delete { ledger, name } => match engine.delete_branch(&ledger, &name) {
            Ok(oid) => {
                if json_mode {
                    print_json(&json!({ "ok": true, "deleted": name, "previous_oid": oid }));
                } else {
                    println!("deleted branch {name}");
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => print_daemon_error(&err, json_mode),
        },
        BranchCommand::Files { ledger, branch } => {
            match engine.get_branch_files(&ledger, &branch) {
                Ok(snap) => {
                    if json_mode {
                        print_json(&json!({ "ok": true, "snapshot": snap }));
                    } else {
                        println!("{}", render_branch_files(&snap, &palette));
                    }
                    ExitCode::from(EXIT_OK)
                }
                Err(err) => print_daemon_error(&err, json_mode),
            }
        }
        BranchCommand::Diff { ledger, branch } => match engine.branch_diff(&ledger, &branch) {
            Ok(diff) => {
                if json_mode {
                    print_json(&json!({ "ok": true, "diff": diff }));
                } else {
                    println!("branch {} has {} changed file(s)", branch, diff.diffs.len());
                    for f in diff.diffs {
                        println!("  [{:?}] {}", f.kind, f.path);
                    }
                }
                ExitCode::from(EXIT_OK)
            }
            Err(err) => print_daemon_error(&err, json_mode),
        },
    }
}

async fn run_headless_prompt(
    prompt_arg: &str,
    config: &AppConfig,
    ledger: Option<String>,
    branch: Option<String>,
    session: Option<String>,
    no_tools: bool,
    output_format: OutputFormat,
) -> ExitCode {
    let prompt = if prompt_arg == "-" {
        let mut buf = String::new();
        if let Err(err) = io::stdin().read_to_string(&mut buf) {
            eprintln!("读取 stdin 失败: {err}");
            return ExitCode::from(EXIT_CONFIG_OR_USAGE);
        }
        buf
    } else {
        prompt_arg.to_string()
    };

    if let Err(err) = config.validate_provider() {
        eprintln!("Provider 配置错误: {err}");
        return ExitCode::from(EXIT_CONFIG_OR_USAGE);
    }
    let daemon_cfg = config.to_daemon_config();
    let provider = match build_provider_from_spec(&daemon_cfg.provider) {
        Ok(p) => p,
        Err(err) => return print_daemon_error(&err, output_format == OutputFormat::Json),
    };
    let engine = build_clinical_engine(daemon_cfg, provider);
    engine.reload_mcp().await;

    let mut started = match engine.start_chat_turn(ChatTurnInput {
        message: prompt,
        ledger_id: ledger,
        branch,
        session_id: session,
        enable_tools: Some(!no_tools),
        attachments: Vec::new(),
        reasoning_effort: config.reasoning_effort,
    }) {
        Ok(s) => s,
        Err(err) => {
            engine.shutdown_mcp().await;
            return print_daemon_error(&err, output_format == OutputFormat::Json);
        }
    };

    let mut content = String::new();
    let mut reasoning = String::new();
    let mut total_usage = TokenUsage::default();
    let mut exit_code = EXIT_OK;

    while let Some(ev) = started.rx.recv().await {
        if output_format == OutputFormat::StreamJson {
            println!(
                "{}",
                serde_json::to_string(&ev).unwrap_or_else(|_| "{}".into())
            );
        }
        match ev {
            StreamEvent::ReasoningDelta { text } => reasoning.push_str(&text),
            StreamEvent::ContentDelta { text } => {
                if output_format == OutputFormat::Text {
                    print!("{text}");
                    let _ = io::stdout().flush();
                }
                content.push_str(&text);
            }
            StreamEvent::Usage { usage } => total_usage.merge_add(&usage),
            StreamEvent::Done { .. } => break,
            StreamEvent::Interrupted { .. } => {
                exit_code = EXIT_INTERRUPTED;
                break;
            }
            StreamEvent::Error { message } => {
                if output_format == OutputFormat::Text {
                    eprintln!("错误: {message}");
                }
                exit_code = EXIT_ERROR;
                break;
            }
            _ => {}
        }
    }

    if output_format == OutputFormat::Text && !content.is_empty() && !content.ends_with('\n') {
        println!();
    } else if output_format == OutputFormat::Json {
        print_json(&json!({
            "ok": exit_code == EXIT_OK,
            "session_id": started.session_id,
            "content": content,
            "reasoning": reasoning,
            "usage": total_usage,
        }));
    }

    engine.shutdown_mcp().await;
    ExitCode::from(exit_code)
}

fn print_daemon_error(err: &DaemonError, json_mode: bool) -> ExitCode {
    let code = exit_code_for_error(err);
    if json_mode {
        print_json(&json!({
            "ok": false,
            "exit_code": code,
            "error": err.to_string(),
        }));
    } else {
        eprintln!("错误: {err}");
    }
    ExitCode::from(code)
}

fn print_json<T: serde::Serialize>(val: &T) {
    println!(
        "{}",
        serde_json::to_string_pretty(val).unwrap_or_else(|_| "{}".into())
    );
}
