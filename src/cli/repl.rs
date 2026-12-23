use std::borrow::Cow;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use luoyin_daemon::ChatTurnInput;
use luoyin_runtime::{StreamEvent, TokenUsage};
use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::validate::Validator;
use rustyline::{Config, Context, Editor, EventHandler, Helper, KeyEvent};

use crate::config::provider_kind_label;

use super::at::{
    AtCompletionEnv, AtSourceMount, AtSourceScheme, at_completion_candidates,
    parse_at_token_before_cursor,
};
use super::attach::{pending_to_turn_inputs, stage_at_reference_files, stage_clipboard_png};
use super::clipboard::{ClipboardBridge, ClipboardEvent, ClipboardPasteHandler};
use super::commands::{ReplState, SlashOutcome, handle_slash_command};
use super::render::render_turn_status_ruler;

const BUILTIN_SLASH_COMMANDS: &[&str] = &[
    "/attach",
    "/branch",
    "/case",
    "/clear",
    "/clinician",
    "/compact",
    "/copy",
    "/doctor",
    "/exit",
    "/export",
    "/files",
    "/help",
    "/history",
    "/ledger",
    "/mcp",
    "/merge",
    "/model",
    "/plugins",
    "/reset",
    "/review",
    "/source",
    "/timeline",
];

#[derive(Default)]
struct CompletionSnapshot {
    at_env: AtCompletionEnv,
    skill_commands: Vec<String>,
}

struct ClinicalReplHelper {
    snapshot: Arc<Mutex<CompletionSnapshot>>,
}

impl Completer for ClinicalReplHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let guard = self.snapshot.lock().unwrap_or_else(|p| p.into_inner());

        // 1) `@...` completion for local files, primary/source/plugin mounts, and ledger files.
        if let Some(tok) = parse_at_token_before_cursor(&line[..pos]) {
            let pairs = at_completion_candidates(&guard.at_env, tok.body, tok.quoted)
                .into_iter()
                .map(|c| Pair {
                    display: c.clone(),
                    replacement: c,
                })
                .collect();
            return Ok((tok.start, pairs));
        }

        // 2) Leading `/...` completion for built-in commands and mounted plugin skills.
        let prefix = &line[..pos];
        if prefix.starts_with('/') && !prefix.contains(char::is_whitespace) {
            let needle = prefix.to_ascii_lowercase();
            let mut pairs = Vec::new();
            for cmd in BUILTIN_SLASH_COMMANDS {
                if cmd.starts_with(&needle) {
                    pairs.push(Pair {
                        display: (*cmd).to_string(),
                        replacement: (*cmd).to_string(),
                    });
                }
            }
            for skill in &guard.skill_commands {
                if skill.to_ascii_lowercase().starts_with(&needle) {
                    pairs.push(Pair {
                        display: skill.clone(),
                        replacement: skill.clone(),
                    });
                }
            }
            return Ok((0, pairs));
        }

        Ok((pos, Vec::new()))
    }
}

impl Hinter for ClinicalReplHelper {
    type Hint = String;
    fn hint(&self, _line: &str, _pos: usize, _ctx: &Context<'_>) -> Option<String> {
        None
    }
}

impl Highlighter for ClinicalReplHelper {
    fn highlight_prompt<'b, 's: 'b, 'p: 'b>(
        &'s self,
        prompt: &'p str,
        _default: bool,
    ) -> Cow<'b, str> {
        Cow::Borrowed(prompt)
    }
}

impl Validator for ClinicalReplHelper {}
impl Helper for ClinicalReplHelper {}

fn refresh_completion_snapshot(state: &ReplState, target: &Arc<Mutex<CompletionSnapshot>>) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mounts = state.engine.list_source_mounts();
    let mut source_mounts = Vec::new();
    for m in mounts.saved_mounts {
        if m.available {
            source_mounts.push(AtSourceMount {
                scheme: AtSourceScheme::Source,
                name: m.alias,
                root: PathBuf::from(m.path),
            });
        }
    }
    for m in mounts.plugin_mounts {
        if m.available {
            source_mounts.push(AtSourceMount {
                scheme: AtSourceScheme::Plugin,
                name: m.alias,
                root: PathBuf::from(m.path),
            });
        }
    }

    let case_files = state
        .active_ledger_id
        .as_deref()
        .and_then(|lid| {
            let br = state.active_branch.as_deref().unwrap_or("main");
            state.engine.get_branch_files(lid, br).ok()
        })
        .map(|snap| snap.files.into_iter().map(|f| f.path).collect())
        .unwrap_or_default();

    let registry = state.engine.load_plugin_registry();
    let mut skill_commands = Vec::new();
    for entry in registry.skills().values() {
        skill_commands.push(format!("/{}", entry.qualified_name));
        skill_commands.push(format!("/{}", entry.skill_name));
    }
    skill_commands.sort();
    skill_commands.dedup();

    let mut guard = target.lock().unwrap_or_else(|p| p.into_inner());
    guard.at_env = AtCompletionEnv {
        cwd,
        primary_source: mounts.primary_root.map(PathBuf::from),
        source_mounts,
        case_files,
    };
    guard.skill_commands = skill_commands;
}

/// Launch the interactive Clinical-OS doctor REPL.
pub async fn run_repl(mut state: ReplState, startup_hint: Option<String>) {
    print_startup_banner(&state, startup_hint.as_deref());

    let snapshot = Arc::new(Mutex::new(CompletionSnapshot::default()));
    let helper = ClinicalReplHelper {
        snapshot: Arc::clone(&snapshot),
    };
    let rl_cfg = Config::builder().auto_add_history(true).build();
    let mut editor =
        match Editor::<ClinicalReplHelper, rustyline::history::DefaultHistory>::with_config(rl_cfg)
        {
            Ok(ed) => ed,
            Err(err) => {
                eprintln!("初始化终端编辑器失败: {err}");
                return;
            }
        };
    editor.set_helper(Some(helper));

    let bridge = Arc::new(ClipboardBridge::default());
    for key in [KeyEvent::ctrl('v'), KeyEvent::alt('v')] {
        let handler =
            EventHandler::Conditional(Box::new(ClipboardPasteHandler::new(Arc::clone(&bridge))));
        editor.bind_sequence(key, handler);
    }

    loop {
        refresh_completion_snapshot(&state, &snapshot);
        let prompt = state.prompt_label();
        let line = match editor.readline(&prompt) {
            Ok(line) => line,
            Err(ReadlineError::Interrupted) => {
                println!("{}", state.palette.dim("（输入 `/exit` 或按 Ctrl+D 退出）"));
                continue;
            }
            Err(ReadlineError::Eof) => break,
            Err(err) => {
                eprintln!("读取输入失败: {err}");
                break;
            }
        };

        // Drain any clipboard images captured via Ctrl+V / Alt+V during readline.
        let data_dir = state.engine.data_dir().ok();
        for ev in bridge.drain() {
            match ev {
                ClipboardEvent::Image {
                    png_bytes,
                    width,
                    height,
                } => {
                    match stage_clipboard_png(
                        &mut state.pending_attachments,
                        data_dir.as_deref(),
                        &png_bytes,
                    ) {
                        Ok((att, _)) => println!(
                            "{}",
                            state.palette.green(&format!(
                                "📎 已暂存剪贴板图片 {} ({width}x{height}, {} B)",
                                att.filename, att.bytes
                            ))
                        ),
                        Err(err) => eprintln!(
                            "{}",
                            state.palette.yellow(&format!("暂存剪贴板图片失败: {err}"))
                        ),
                    }
                }
                ClipboardEvent::Notice(msg) => {
                    println!("{}", state.palette.yellow(&msg));
                }
            }
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let prompt_to_send = if trimmed.starts_with('/') {
            match handle_slash_command(trimmed, &mut state).await {
                SlashOutcome::Continue => continue,
                SlashOutcome::Exit => break,
                SlashOutcome::SendPrompt(expanded) => expanded,
            }
        } else {
            trimmed.to_string()
        };

        // Auto-stage local file `@` references when `data_dir` is configured.
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let notices = stage_at_reference_files(
            &prompt_to_send,
            &cwd,
            data_dir.as_deref(),
            &mut state.pending_attachments,
        );
        for notice in notices {
            println!("{}", state.palette.dim(&notice));
        }

        stream_repl_turn(&mut state, prompt_to_send).await;
    }

    state.engine.shutdown_mcp().await;
    println!("{}", state.palette.dim("再见。"));
}

fn print_startup_banner(state: &ReplState, startup_hint: Option<&str>) {
    let view = state.engine.provider_config_view();
    let p = &state.palette;
    println!(
        "{} {}  (LuoYin Kernel ABI {})",
        p.bold("Clinical-OS"),
        p.cyan(&format!("v{}", env!("CARGO_PKG_VERSION"))),
        luoyin_daemon::LEDGER_ABI_VERSION
    );
    println!(
        "  provider: {} / {}  |  输入 {} 查看命令，{} 退出",
        provider_kind_label(view.kind),
        view.model,
        p.cyan("/help"),
        p.cyan("/exit")
    );
    if let Some(hint) = startup_hint {
        println!("  {}", p.yellow(&format!("⚠ {hint}")));
    }
    println!();
}

async fn stream_repl_turn(state: &mut ReplState, message: String) {
    let attachments = pending_to_turn_inputs(&state.pending_attachments);
    let req = ChatTurnInput {
        message,
        ledger_id: state.active_ledger_id.clone(),
        branch: state.active_branch.clone(),
        session_id: Some(state.session_id.clone()),
        enable_tools: Some(true),
        attachments,
        reasoning_effort: None,
    };

    let mut started = match state.engine.start_chat_turn(req) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("{}", state.palette.red(&format!("启动对话失败: {err}")));
            return;
        }
    };
    state.pending_attachments.clear();
    state.session_id = started.session_id.clone();

    let p = state.palette;
    let mut in_reasoning = false;
    let mut assistant_buf = String::new();
    let mut total_usage = TokenUsage::default();
    let cancel = started.cancel.clone();

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                cancel.cancel();
                println!("\n{}", p.yellow("⚠ 已发送中断信号 (Ctrl+C)"));
            }
            maybe_ev = started.rx.recv() => {
                let Some(ev) = maybe_ev else { break };
                match ev {
                    StreamEvent::ReasoningDelta { text } => {
                        if !in_reasoning {
                            print!("{}", p.dim("[思考] "));
                            in_reasoning = true;
                        }
                        print!("{}", p.dim(&text));
                        let _ = io::stdout().flush();
                    }
                    StreamEvent::ContentDelta { text } => {
                        if in_reasoning {
                            println!();
                            in_reasoning = false;
                        }
                        print!("{text}");
                        let _ = io::stdout().flush();
                        assistant_buf.push_str(&text);
                    }
                    StreamEvent::ToolCallStarted { name, .. } => {
                        if in_reasoning {
                            println!();
                            in_reasoning = false;
                        }
                        println!("\n{}", p.cyan(&format!("🔧 调用工具: {name}")));
                    }
                    StreamEvent::ToolCallResult { name, is_error, .. } => {
                        let status = if is_error { p.red("ERR") } else { p.green("OK") };
                        println!("{}", p.dim(&format!("   ↳ {name} [{status}]")));
                    }
                    StreamEvent::LoopWarning { message, .. } => {
                        println!("\n{}", p.yellow(&format!("⚠ {message}")));
                    }
                    StreamEvent::Compacted { epoch, folded_messages, kept_messages, .. } => {
                        println!(
                            "\n{}",
                            p.dim(&format!(
                                "📦 上下文已派生压缩 (epoch={epoch}, folded={folded_messages}, kept={kept_messages})"
                            ))
                        );
                    }
                    StreamEvent::Usage { usage } => {
                        total_usage.merge_add(&usage);
                    }
                    StreamEvent::Done { .. } => {
                        if !assistant_buf.ends_with('\n') && !assistant_buf.is_empty() {
                            println!();
                        }
                        if let Some(ruler) = render_turn_status_ruler(&total_usage, &p) {
                            println!("{ruler}");
                        }
                        if !assistant_buf.trim().is_empty() {
                            state.last_assistant_reply = Some(assistant_buf);
                        }
                        break;
                    }
                    StreamEvent::Interrupted { reason } => {
                        println!("\n{}", p.yellow(&format!("已中断: {reason}")));
                        break;
                    }
                    StreamEvent::Error { message } => {
                        eprintln!("\n{}", p.red(&format!("错误: {message}")));
                        break;
                    }
                    StreamEvent::ToolCallCompleted { .. } => {}
                }
            }
        }
    }
    println!();
}
