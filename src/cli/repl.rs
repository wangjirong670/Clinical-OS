use std::fs;
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::history::DefaultHistory;
use rustyline::validate::{ValidationContext, ValidationResult, Validator};
use rustyline::{Config, Context, Editor, EventHandler, Helper, KeyCode, KeyEvent, Modifiers};

use crate::config::{AppConfig, CliArgs};
use crate::engine::{ChatTurnInput, ClinicalEngine};
use crate::plugins::PluginRegistry;
use crate::protocol::{StreamEvent, TokenUsage};
use crate::source::display_clean_path;
use crate::tools::ActiveCaseBinding;

use super::at::{
    at_completion_candidates, parse_at_token_before_cursor, AtCompletionEnv, AtSourceMount,
    AtSourceScheme,
};
use super::attach::{
    format_attachment_bytes, pending_to_turn_inputs, stage_at_reference_files, stage_clipboard_png,
};
use super::clipboard::{ClipboardBridge, ClipboardEvent, ClipboardPasteHandler};
use super::commands::{
    handle_slash_command, run_startup_model_setup, ReplState, SlashOutcome,
};
use super::render::{
    format_token_count, render_tool_result_line, render_turn_status_ruler, short_oid,
    truncate_summary, AnsiPalette,
};
use super::{
    build_cli_provider_or_unconfigured, resolve_cli_case_and_branch, resolve_initial_session,
};

const SLASH_COMMANDS: &[&str] = &[
    "/case",
    "/branch",
    "/review",
    "/diff",
    "/merge",
    "/files",
    "/history",
    "/timeline",
    "/plugins",
    "/mcp",
    "/clinician",
    "/context",
    "/doctor",
    "/compact",
    "/copy",
    "/export",
    "/attach",
    "/clear",
    "/reset",
    "/resume",
    "/source",
    "/model",
    "/thinking",
    "/help",
    "/exit",
    "/quit",
];

const CTRL_C_EXIT_WINDOW: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SkillSlashCompletion {
    /// `/skill` tokens safe to offer in Tab completion (never shadowing built-in commands).
    pub candidates: Vec<String>,
    /// Qualified skill names containing whitespace that cannot be typed as a single `/name`.
    pub skipped: Vec<String>,
}

fn is_invocable_slash_token(token: &str) -> bool {
    token.starts_with('/') && token.len() > 1 && !token.chars().any(char::is_whitespace)
}

/// Builds startup Tab-completion candidates from the loaded plugin registry.
/// Lists each exact qualified name and, when globally unique, the short name.
pub(crate) fn skill_slash_completion(registry: &PluginRegistry) -> SkillSlashCompletion {
    let mut candidates: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    for entry in registry.skills() {
        let qualified = format!("/{}", entry.qualified_name);
        if is_invocable_slash_token(&qualified) {
            if !candidates.contains(&qualified) {
                candidates.push(qualified);
            }
        } else {
            skipped.push(entry.qualified_name.clone());
        }

        let short = format!("/{}", entry.skill_name);
        let short_is_unique = matches!(
            registry.resolve_skill(&entry.skill_name),
            Ok(found) if found.qualified_name == entry.qualified_name
        );
        if is_invocable_slash_token(&short)
            && !SLASH_COMMANDS.contains(&short.as_str())
            && short_is_unique
            && !candidates.contains(&short)
        {
            candidates.push(short);
        }
    }
    SkillSlashCompletion {
        candidates,
        skipped,
    }
}

#[derive(Default)]
pub struct SlashHelper {
    /// `/skill` tokens loaded from the startup registry snapshot (built-in commands excluded).
    skill_commands: Vec<String>,
    /// Shared hand-off from the Ctrl+V handler to the REPL loop.
    clipboard_bridge: Arc<ClipboardBridge>,
    /// Snapshot for `@` path completion, refreshed by the REPL before every readline.
    at_env: AtCompletionEnv,
}

impl SlashHelper {
    pub fn with_skill_commands(skill_commands: Vec<String>) -> Self {
        Self {
            skill_commands,
            ..Self::default()
        }
    }

    pub(crate) fn with_clipboard_bridge(mut self, bridge: Arc<ClipboardBridge>) -> Self {
        self.clipboard_bridge = bridge;
        self
    }

    pub(crate) fn set_at_env(&mut self, env: AtCompletionEnv) {
        self.at_env = env;
    }
}

impl Completer for SlashHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let prefix = &line[..pos];
        // `@` completion also applies inside a user-invoked `/<skill>` line, which is
        // free-form input; built-in slash commands keep their own completion.
        let first_token = prefix.split_whitespace().next().unwrap_or("");
        let is_builtin_slash = prefix.starts_with('/') && SLASH_COMMANDS.contains(&first_token);
        if !is_builtin_slash {
            if let Some(token) = parse_at_token_before_cursor(prefix) {
                let matches = at_completion_candidates(&self.at_env, token.body, token.quoted)
                    .into_iter()
                    .map(|replacement| Pair {
                        display: replacement.clone(),
                        replacement,
                    })
                    .collect();
                return Ok((token.start, matches));
            }
        }
        if !prefix.starts_with('/') {
            return Ok((0, Vec::new()));
        }
        if !prefix.contains(char::is_whitespace) {
            let mut matches: Vec<Pair> = SLASH_COMMANDS
                .iter()
                .filter(|cmd| cmd.starts_with(prefix))
                .map(|cmd| Pair {
                    display: (*cmd).to_string(),
                    replacement: (*cmd).to_string(),
                })
                .collect();
            for cmd in &self.skill_commands {
                if cmd.starts_with(prefix)
                    && !SLASH_COMMANDS.contains(&cmd.as_str())
                    && !matches.iter().any(|pair| pair.replacement == *cmd)
                {
                    matches.push(Pair {
                        display: cmd.clone(),
                        replacement: cmd.clone(),
                    });
                }
            }
            return Ok((0, matches));
        }

        let sub_choices: &[&str] = if prefix.starts_with("/case ") {
            &["list", "new", "use", "clear"]
        } else if prefix.starts_with("/branch ") {
            &["list", "new", "use", "delete"]
        } else if prefix.starts_with("/model ") {
            &["status", "probe", "set"]
        } else if prefix.starts_with("/source ") {
            &["list", "add", "rm"]
        } else if prefix.starts_with("/mcp ") {
            &["reload"]
        } else if prefix.starts_with("/clinician ") {
            &["edit"]
        } else if prefix.starts_with("/attach ") {
            &["clear"]
        } else {
            return Ok((0, Vec::new()));
        };

        let last_space = prefix.rfind(char::is_whitespace).map(|i| i + 1).unwrap_or(0);
        let sub_prefix = &prefix[last_space..];
        let matches = sub_choices
            .iter()
            .filter(|c| c.starts_with(sub_prefix))
            .map(|c| Pair {
                display: (*c).to_string(),
                replacement: (*c).to_string(),
            })
            .collect();
        Ok((last_space, matches))
    }
}

impl Hinter for SlashHelper {
    type Hint = String;

    fn hint(&self, _line: &str, _pos: usize, _ctx: &Context<'_>) -> Option<Self::Hint> {
        if self.clipboard_bridge.has_captured_image() {
            Some("  📎 剪贴板图片已捕获，按 Enter 后暂存".to_string())
        } else {
            None
        }
    }
}

impl Highlighter for SlashHelper {}

impl Validator for SlashHelper {
    fn validate(&self, ctx: &mut ValidationContext) -> rustyline::Result<ValidationResult> {
        if has_trailing_continuation(ctx.input()) {
            Ok(ValidationResult::Incomplete)
        } else {
            Ok(ValidationResult::Valid(None))
        }
    }
}

pub(crate) fn should_record_repl_history(input: &str) -> bool {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with('/') {
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("api_key=") {
            return false;
        }
    }
    true
}

fn has_trailing_continuation(input: &str) -> bool {
    if input.trim_start().starts_with('/') {
        return false;
    }
    input.trim_end_matches('\r').ends_with('\\')
}

fn normalize_multiline_input(raw: &str) -> String {
    if raw.trim_start().starts_with('/') {
        return raw.to_string();
    }
    raw.replace("\\\r\n", "\n").replace("\\\n", "\n")
}

fn should_exit_on_ctrl_c(last_interrupt: &mut Option<Instant>, now: Instant) -> bool {
    if last_interrupt.is_some_and(|last| now.saturating_duration_since(last) <= CTRL_C_EXIT_WINDOW)
    {
        *last_interrupt = None;
        true
    } else {
        *last_interrupt = Some(now);
        false
    }
}

impl Helper for SlashHelper {}

/// Clipboard image-paste keys registered for the REPL.
///
/// Windows consoles report Ctrl+V as the control character `'\x16'`; `KeyEvent::new` (and
/// `KeyEvent::normalize`, applied per key by `Editor::bind_sequence`) folds it into
/// `Char('V') + CTRL`. Alt+v and Alt+V arrive as `Char('v')` / `Char('V')` with `ALT` and
/// normalize to themselves. The table holds those normalized runtime forms, so each key
/// press matches exactly what `bind_sequence` stores and no case/modifier gap remains.
pub(crate) fn clipboard_paste_key_events() -> [KeyEvent; 3] {
    [
        KeyEvent(KeyCode::Char('V'), Modifiers::CTRL),
        KeyEvent(KeyCode::Char('v'), Modifiers::ALT),
        KeyEvent(KeyCode::Char('V'), Modifiers::ALT),
    ]
}

/// Binds every [`clipboard_paste_key_events`] key to the same [`ClipboardPasteHandler`].
/// Used by `run_repl` and by the binding tests so both exercise the production table.
pub(crate) fn bind_clipboard_paste_keys(
    rl: &mut Editor<SlashHelper, DefaultHistory>,
    clipboard_bridge: &Arc<ClipboardBridge>,
) {
    for key in clipboard_paste_key_events() {
        let handler = EventHandler::Conditional(Box::new(ClipboardPasteHandler::new(Arc::clone(
            clipboard_bridge,
        ))));
        let _ = rl.bind_sequence(key, handler);
    }
}

pub async fn run_repl(args: CliArgs, config: AppConfig) -> ExitCode {
    let palette = AnsiPalette::for_stdout(args.color);
    let initial_show_thinking = config.show_thinking.unwrap_or(false);
    let (provider, startup_key_hint) = build_cli_provider_or_unconfigured(&config);
    let engine = ClinicalEngine::new(config, provider);

    let (active_case_id, active_case_name, active_branch) =
        match resolve_cli_case_and_branch(&engine, args.case.as_deref(), args.branch.as_deref()) {
            Ok(v) => v,
            Err((code, msg)) => {
                eprintln!("{}", palette.red(&msg));
                return ExitCode::from(code);
            }
        };

    let session_id = match resolve_initial_session(
        &engine,
        active_case_id.as_deref(),
        active_branch.as_deref(),
        &args,
    ) {
        Ok(Some(sid)) => sid,
        Ok(None) => format!("sess-{}", &uuid::Uuid::new_v4().to_string()[..12]),
        Err((code, msg)) => {
            eprintln!("{}", palette.red(&msg));
            return ExitCode::from(code);
        }
    };

    let mut state = ReplState {
        engine,
        session_id,
        active_case_id,
        active_case_name,
        active_branch,
        show_thinking: initial_show_thinking,
        palette,
        startup_key_hint,
        last_reply: None,
        pending_attachments: Vec::new(),
    };

    let SkillSlashCompletion {
        candidates,
        skipped,
    } = skill_slash_completion(&state.engine.load_plugin_registry());

    let rl_cfg = Config::builder()
        .auto_add_history(false)
        .bracketed_paste(true)
        .build();
    let mut rl = match Editor::<SlashHelper, DefaultHistory>::with_config(rl_cfg) {
        Ok(ed) => ed,
        Err(err) => {
            eprintln!("初始化终端行编辑器失败: {err}");
            return ExitCode::FAILURE;
        }
    };
    let clipboard_bridge = Arc::new(ClipboardBridge::default());
    rl.set_helper(Some(
        SlashHelper::with_skill_commands(candidates)
            .with_clipboard_bridge(Arc::clone(&clipboard_bridge)),
    ));
    bind_clipboard_paste_keys(&mut rl, &clipboard_bridge);

    state.engine.ensure_mcp_initialized().await;
    run_startup_model_setup(&mut state, &mut rl).await;

    print_startup_banner(&state);
    if !skipped.is_empty() {
        println!(
            "{}",
            state.palette.yellow(&format!(
                "⚠ 以下技能全限定名含空白，无法以 `/名` 调用，已跳过 Tab 补全: {}",
                skipped.join(", ")
            ))
        );
    }

    if let Some(hist_path) = state.history_file_path() {
        if let Some(parent) = hist_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = rl.load_history(&hist_path);
    }

    let mut last_ctrl_c: Option<Instant> = None;
    loop {
        let prompt = state.prompt_string();
        if let Some(helper) = rl.helper_mut() {
            helper.set_at_env(build_at_completion_env(&state));
        }
        let read_result = rl.readline(&prompt);
        match read_result {
            Ok(line) => {
                apply_clipboard_events(&mut state, clipboard_bridge.drain());
                last_ctrl_c = None;
                let normalized = normalize_multiline_input(&line);
                let trimmed = normalized.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if should_record_repl_history(trimmed) {
                    let _ = rl.add_history_entry(trimmed);
                }
                if trimmed.starts_with('/') {
                    match handle_slash_command(trimmed, &mut state, &mut rl).await {
                        SlashOutcome::Exit => break,
                        SlashOutcome::RunTurn(prompt) => {
                            stage_local_at_references(trimmed, &mut state);
                            run_repl_turn(&prompt, &mut state).await
                        }
                        SlashOutcome::Continue => {}
                    }
                    continue;
                }
                stage_local_at_references(trimmed, &mut state);
                run_repl_turn(trimmed, &mut state).await;
            }
            Err(ReadlineError::Interrupted) => {
                discard_unsubmitted_clipboard_events(&state, &clipboard_bridge);
                if should_exit_on_ctrl_c(&mut last_ctrl_c, Instant::now()) {
                    break;
                }
                println!(
                    "{}",
                    state.palette.dim("再按一次 Ctrl+C 退出（或输入 /exit）")
                );
                continue;
            }
            Err(ReadlineError::Eof) => {
                discard_unsubmitted_clipboard_events(&state, &clipboard_bridge);
                break;
            }
            Err(err) => {
                discard_unsubmitted_clipboard_events(&state, &clipboard_bridge);
                eprintln!("{}", state.palette.red(&format!("输入读取异常: {err}")));
                break;
            }
        }
    }

    if let Some(hist_path) = state.history_file_path() {
        let _ = rl.save_history(&hist_path);
    }

    state.engine.shutdown_mcp().await;
    ExitCode::SUCCESS
}

fn print_startup_banner(state: &ReplState) {
    let p = &state.palette;
    let status = state.engine.workspace_status();
    let mounts = state.engine.list_source_mounts();
    let mount_count = usize::from(mounts.primary.is_some())
        + mounts.saved_mounts.len()
        + mounts.plugin_mounts.len();
    let data_disp = status
        .data_dir
        .as_deref()
        .map(|s| display_clean_path(std::path::Path::new(s)))
        .unwrap_or_else(|| "(disabled)".to_string());
    let model_label = status
        .model_display_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if status.model.is_empty() {
                "未指定模型"
            } else {
                &status.model
            }
        });
    let win_label = status
        .context_window_tokens
        .map(format_token_count)
        .unwrap_or_else(|| "未知".to_string());

    println!(
        "{} {}  ·  {} / {} · {}",
        p.bold("Clinical-OS"),
        p.cyan(&format!("v{}", env!("CARGO_PKG_VERSION"))),
        status.provider,
        p.bold(model_label),
        p.dim(&win_label)
    );
    println!(
        "{}",
        p.dim(&format!(
            "data: {data_disp}  ·  plugins: {}  ·  sources: {} 挂载 ({} 文件)",
            status.plugins.len(),
            mount_count,
            status.source_file_count
        ))
    );
    let ctx_str = match (
        state.active_case_name.as_deref(),
        state.active_case_id.as_deref(),
        state.active_branch.as_deref(),
    ) {
        (Some(cn), Some(cid), Some(bn)) => format!("[{cn} ({}) | {bn}]", short_oid(cid)),
        (Some(cn), Some(cid), None) => format!("[{cn} ({}) | main (只读)]", short_oid(cid)),
        _ => "[纯问答]".to_string(),
    };
    println!(
        "{} {}  ·  {}",
        p.dim("上下文:"),
        p.cyan(&ctx_str),
        p.dim(&state.session_id)
    );
    println!(
        "{}",
        p.dim("提示: Ctrl+V / Alt+V 暂存剪贴板图片 · @ 补全本机/真源/病例路径 · /attach <路径> · 行尾 `\\` 多行 · /help 帮助")
    );
    if let Some(hint) = state.startup_key_hint.as_deref() {
        println!("{}", p.yellow(&format!("引导: {hint}")));
    }
    println!();
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FinalBindingNotice {
    Switched { case_name: String, branch: String },
    ReturnedToMain { case_name: String },
}

impl FinalBindingNotice {
    fn render(&self, p: &AnsiPalette) -> String {
        match self {
            Self::Switched { case_name, branch } => format!(
                "{} 助手已切入病例「{}」工作分支 {}",
                p.green("✔"),
                p.bold(case_name),
                p.cyan(branch)
            ),
            Self::ReturnedToMain { case_name } => format!(
                "{} 助手已退回病例「{}」的 `main`（只读视图）",
                p.green("✔"),
                p.bold(case_name)
            ),
        }
    }
}

fn working_branch_name(branch: Option<&str>) -> Option<&str> {
    branch.filter(|name| *name != "main")
}

fn apply_final_binding(
    state: &mut ReplState,
    final_binding: &ActiveCaseBinding,
) -> Option<FinalBindingNotice> {
    let final_case_id = final_binding.case_id.as_deref()?;
    let final_branch_name = final_binding.branch.as_ref().map(|b| b.branch_name());
    let case_changed = state.active_case_id.as_deref() != Some(final_case_id);
    let branch_changed = working_branch_name(state.active_branch.as_deref())
        != working_branch_name(final_branch_name);
    if !case_changed && !branch_changed {
        if let Some(cname) = final_binding.case_name.as_ref() {
            state.active_case_name = Some(cname.clone());
        }
        return None;
    }
    state.active_case_id = Some(final_case_id.to_string());
    if let Some(cname) = final_binding.case_name.as_ref() {
        state.active_case_name = Some(cname.clone());
    }
    let case_name = state
        .active_case_name
        .clone()
        .unwrap_or_else(|| "-".to_string());
    if let Some(branch) = final_branch_name {
        state.active_branch = Some(branch.to_string());
        Some(FinalBindingNotice::Switched {
            case_name,
            branch: branch.to_string(),
        })
    } else {
        state.active_branch = Some("main".to_string());
        Some(FinalBindingNotice::ReturnedToMain { case_name })
    }
}

/// Pending formal assistant text for one streamed turn.
/// Only `ContentDelta` contributes; `Done` commits it to `last_reply`.
#[derive(Debug, Default)]
struct ReplyAccumulator {
    pending: String,
}

impl ReplyAccumulator {
    fn observe(&mut self, event: &StreamEvent, last_reply: &mut Option<String>) {
        match event {
            StreamEvent::ContentDelta { text } => self.pending.push_str(text),
            StreamEvent::Done { .. } => {
                if !self.pending.is_empty() {
                    *last_reply = Some(std::mem::take(&mut self.pending));
                }
            }
            StreamEvent::Interrupted { .. } | StreamEvent::Error { .. } => {
                self.pending.clear();
            }
            _ => {}
        }
    }
}

/// Applies clipboard events captured during a readline that returned a submitted line.
fn apply_clipboard_events(state: &mut ReplState, events: Vec<ClipboardEvent>) {
    for event in events {
        match event {
            ClipboardEvent::Image {
                png_bytes,
                width,
                height,
            } => {
                let data_dir = state.engine.current_config().data_dir;
                match stage_clipboard_png(
                    &mut state.pending_attachments,
                    data_dir.as_deref(),
                    &png_bytes,
                ) {
                    Ok((att, newly)) => {
                        if newly {
                            println!(
                                "{} 已暂存剪贴板图片 {}（{}×{}，{}）；下一轮对话将随消息发送（当前共 {} 个，/attach 查看）。",
                                state.palette.green("✔"),
                                state.palette.bold(&att.filename),
                                width,
                                height,
                                format_attachment_bytes(att.bytes),
                                state.pending_attachments.len()
                            );
                        } else {
                            println!(
                                "{} 剪贴板图片已在暂存列表中（当前共 {} 个）。",
                                state.palette.yellow("•"),
                                state.pending_attachments.len()
                            );
                        }
                    }
                    Err(message) => println!(
                        "{}",
                        state
                            .palette
                            .yellow(&format!("剪贴板图片未暂存: {message}"))
                    ),
                }
            }
            ClipboardEvent::Notice(message) => {
                println!("{}", state.palette.yellow(&message));
            }
        }
    }
}

/// Single dim notice used when a cancelled readline drops an un-staged clipboard image.
const CLIPBOARD_CANCELLED_DISCARD_HINT: &str = "已取消输入，已丢弃未暂存的剪贴板图片。";

/// Returns the one-line hint only when the discarded events include an image; text-only
/// notices never trigger the image hint.
fn cancelled_clipboard_discard_hint(events: &[ClipboardEvent]) -> Option<&'static str> {
    events
        .iter()
        .any(|event| matches!(event, ClipboardEvent::Image { .. }))
        .then_some(CLIPBOARD_CANCELLED_DISCARD_HINT)
}

/// Cancellation / read-error path (`Ctrl+C`, EOF, read failure): drain the clipboard bridge
/// and discard every unsubmitted event without staging images or touching
/// `pending_attachments`. Prints exactly one dim line when an image was dropped; returns
/// whether that image-hint condition held.
fn discard_unsubmitted_clipboard_events(state: &ReplState, bridge: &ClipboardBridge) -> bool {
    let events = bridge.drain();
    match cancelled_clipboard_discard_hint(&events) {
        Some(hint) => {
            println!("{}", state.palette.dim(hint));
            true
        }
        None => false,
    }
}

/// Builds the `@` completion snapshot from the current REPL binding.
fn build_at_completion_env(state: &ReplState) -> AtCompletionEnv {
    let mut env = AtCompletionEnv {
        cwd: std::env::current_dir().unwrap_or_default(),
        ..AtCompletionEnv::default()
    };
    if let Ok(Some(root)) = state.engine.open_source_root() {
        env.primary_source = root.primary_root().map(std::path::Path::to_path_buf);
        for (alias, dir) in root.extra_roots() {
            env.source_mounts.push(AtSourceMount {
                scheme: AtSourceScheme::Source,
                name: alias.clone(),
                root: dir.clone(),
            });
        }
        for (name, dir) in root.plugin_roots() {
            env.source_mounts.push(AtSourceMount {
                scheme: AtSourceScheme::Plugin,
                name: name.clone(),
                root: dir.clone(),
            });
        }
    }
    if let Some(case_id) = state.active_case_id.as_deref() {
        let branch = state
            .active_branch
            .as_deref()
            .filter(|branch| !branch.is_empty())
            .unwrap_or("main");
        if let Ok(snapshot) = state.engine.get_branch_files(case_id, branch) {
            env.case_files = snapshot.files.into_iter().map(|file| file.path).collect();
        }
    }
    env
}

/// Stages local files referenced as `@path` in a user-submitted line before the turn starts.
fn stage_local_at_references(line: &str, state: &mut ReplState) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let data_dir = state.engine.current_config().data_dir;
    let notices = stage_at_reference_files(
        line,
        &cwd,
        data_dir.as_deref(),
        &mut state.pending_attachments,
    );
    for notice in notices {
        println!("{} {}", state.palette.cyan("📎"), notice);
    }
}

async fn run_repl_turn(prompt: &str, state: &mut ReplState) {
    let p = state.palette;
    let staged = state.pending_attachments.clone();
    let input = ChatTurnInput {
        message: prompt.to_string(),
        case_id: state.active_case_id.clone(),
        branch: state.active_branch.clone(),
        session_id: Some(state.session_id.clone()),
        enable_tools: None,
        attachments: pending_to_turn_inputs(&staged),
        reasoning_effort: None,
    };

    let mut started = match state.engine.start_chat_turn(input) {
        Ok(s) => {
            if !staged.is_empty() {
                let names: Vec<&str> = staged.iter().map(|att| att.filename.as_str()).collect();
                println!(
                    "{} 随本轮发送 {} 个暂存附件：{}",
                    p.cyan("📎"),
                    staged.len(),
                    names.join("、")
                );
            }
            // The engine has accepted and resolved the attachments; a later stream error never re-sends them.
            state.pending_attachments.clear();
            s
        }
        Err(err) => {
            println!("{}", p.red(&format!("启动对话失败: {err}")));
            return;
        }
    };
    state.session_id = started.session_id.clone();

    let mut in_reasoning = false;
    let mut reasoning_collapsed_shown = false;
    let mut in_content = false;
    let mut last_char_newline = true;
    let mut last_usage: Option<TokenUsage> = None;
    let mut terminal_seen = false;
    let mut reply_accumulator = ReplyAccumulator::default();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum WaitPhase {
        WaitingFirstToken,
        ThinkingCollapsed,
    }

    const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let is_tty = io::stdout().is_terminal();
    let mut spinner_active = is_tty;
    let mut spinner_visible = false;
    let mut spinner_idx = 0usize;
    let mut wait_phase = WaitPhase::WaitingFirstToken;
    let mut spin_tick = tokio::time::interval(Duration::from_millis(90));
    spin_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let clear_spinner = |visible: &mut bool| {
        if *visible {
            print!("\r\x1b[2K");
            let _ = io::stdout().flush();
            *visible = false;
        }
    };

    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    loop {
        let ev = tokio::select! {
            biased;
            _ = &mut ctrl_c => {
                clear_spinner(&mut spinner_visible);
                started.cancel.cancel();
                if !last_char_newline {
                    println!();
                }
                println!("{}", p.yellow("[已中断]"));
                let _ = (&mut started.done_rx).await;
                return;
            }
            _ = spin_tick.tick(), if spinner_active => {
                let frame = SPINNER_FRAMES[spinner_idx % SPINNER_FRAMES.len()];
                spinner_idx = spinner_idx.wrapping_add(1);
                let label = match wait_phase {
                    WaitPhase::WaitingFirstToken => "等待响应…",
                    WaitPhase::ThinkingCollapsed => "思考中…（/thinking 可展开）",
                };
                print!("\r\x1b[2K{}", p.dim(&format!("{frame} {label}")));
                let _ = io::stdout().flush();
                spinner_visible = true;
                continue;
            }
            maybe_ev = started.rx.recv() => match maybe_ev {
                Some(ev) => ev,
                None => break,
            }
        };

        reply_accumulator.observe(&ev, &mut state.last_reply);

        match ev {
            StreamEvent::ReasoningDelta { text } => {
                if state.show_thinking {
                    clear_spinner(&mut spinner_visible);
                    spinner_active = false;
                    if !in_reasoning {
                        if in_content && !last_char_newline {
                            println!();
                        }
                        print!("{}", p.gray("  "));
                        in_reasoning = true;
                        in_content = false;
                    }
                    let indented = text.replace('\n', "\n  ");
                    print!("{}", p.gray(&indented));
                    let _ = io::stdout().flush();
                    last_char_newline = text.ends_with('\n');
                } else {
                    wait_phase = WaitPhase::ThinkingCollapsed;
                    if !is_tty && !reasoning_collapsed_shown {
                        println!("{}", p.dim("… (思考已折叠，输入 /thinking 可展开)"));
                        reasoning_collapsed_shown = true;
                        last_char_newline = true;
                    }
                }
            }
            StreamEvent::ContentDelta { text } => {
                clear_spinner(&mut spinner_visible);
                spinner_active = false;
                if in_reasoning {
                    if !last_char_newline {
                        println!();
                    }
                    in_reasoning = false;
                }
                in_content = true;
                print!("{text}");
                let _ = io::stdout().flush();
                last_char_newline = text.ends_with('\n');
            }
            StreamEvent::ToolCallStarted { name, arguments, .. } => {
                clear_spinner(&mut spinner_visible);
                spinner_active = false;
                if (in_reasoning || in_content) && !last_char_newline {
                    println!();
                }
                in_reasoning = false;
                in_content = false;
                last_char_newline = true;
                if name == "subagent" {
                    let summary = crate::cli::render::render_subagent_started_summary(&arguments);
                    println!("{} {} {}", p.cyan("⏺"), p.bold(&name), p.dim(&summary));
                } else {
                    let arg_sum = truncate_summary(&arguments, 88);
                    println!("{} {}({})", p.cyan("⏺"), p.bold(&name), p.dim(&arg_sum));
                }
            }
            StreamEvent::ToolCallResult {
                name,
                is_error,
                output,
                ..
            } => {
                clear_spinner(&mut spinner_visible);
                let summary = render_tool_result_line(&name, is_error, &output, &p);
                println!("  {} {}", p.dim("⎿"), summary);
                last_char_newline = true;
                wait_phase = WaitPhase::WaitingFirstToken;
                spinner_active = is_tty;
            }
            StreamEvent::LoopWarning {
                tool_name,
                repeat_count,
                message,
            } => {
                clear_spinner(&mut spinner_visible);
                if !last_char_newline {
                    println!();
                }
                println!(
                    "{}",
                    p.yellow(&format!(
                        "⚠ 循环提醒 ({tool_name} x{repeat_count}): {message}"
                    ))
                );
                last_char_newline = true;
            }
            StreamEvent::Compacted {
                epoch,
                folded_messages,
                kept_messages,
                auto,
                ..
            } => {
                clear_spinner(&mut spinner_visible);
                if !last_char_newline {
                    println!();
                }
                println!(
                    "{}",
                    p.dim(&format!(
                        "📦 上下文已{}压缩（epoch={epoch}，折叠 {folded_messages} 条，保留 {kept_messages} 条）",
                        if auto { "自动" } else { "手动" }
                    ))
                );
                last_char_newline = true;
            }
            StreamEvent::Usage { usage } => {
                last_usage = Some(usage);
            }
            StreamEvent::Done { .. } => {
                clear_spinner(&mut spinner_visible);
                terminal_seen = true;
                break;
            }
            StreamEvent::Interrupted { reason } => {
                clear_spinner(&mut spinner_visible);
                if !last_char_newline {
                    println!();
                }
                println!("{}", p.yellow(&format!("[已中断: {reason}]")));
                last_char_newline = true;
                terminal_seen = true;
                break;
            }
            StreamEvent::Error { message } => {
                clear_spinner(&mut spinner_visible);
                if !last_char_newline {
                    println!();
                }
                println!("{}", p.red(&format!("错误: {message}")));
                last_char_newline = true;
                terminal_seen = true;
                break;
            }
            StreamEvent::ToolCallCompleted { .. } => {}
        }
    }

    clear_spinner(&mut spinner_visible);
    let final_binding = started.final_binding();
    let _ = (&mut started.done_rx).await;

    if !last_char_newline {
        println!();
    }

    if !terminal_seen {
        println!(
            "{}",
            p.red("错误: 响应流在未收到 Done/Error/Interrupted 终结事件前意外关闭")
        );
        return;
    }

    if let Some(notice) = apply_final_binding(state, &final_binding) {
        println!("{}", notice.render(&p));
    }

    let info = state.engine.session_context_info(
        state.active_case_id.as_deref(),
        state.active_branch.as_deref(),
        Some(&state.session_id),
    );
    let usage_ref = last_usage.as_ref().or(info.last_usage.as_ref());
    println!(
        "{}\n",
        render_turn_status_ruler(
            usage_ref,
            info.context_window_tokens,
            &state.session_id,
            &p
        )
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ColorMode;
    use crate::protocol::FinishReason;
    use rustyline::history::MemHistory;

    #[test]
    fn reply_accumulator_commits_formal_content_only_on_done() {
        let mut last_reply = Some("旧回复".to_string());
        let mut acc = ReplyAccumulator::default();
        acc.observe(
            &StreamEvent::ReasoningDelta {
                text: "思考".into(),
            },
            &mut last_reply,
        );
        acc.observe(
            &StreamEvent::ContentDelta {
                text: "正式".into(),
            },
            &mut last_reply,
        );
        acc.observe(
            &StreamEvent::ToolCallStarted {
                call_id: "c1".into(),
                name: "calc".into(),
                arguments: "{}".into(),
            },
            &mut last_reply,
        );
        acc.observe(
            &StreamEvent::ToolCallCompleted { calls: Vec::new() },
            &mut last_reply,
        );
        acc.observe(
            &StreamEvent::ToolCallResult {
                call_id: "c1".into(),
                name: "calc".into(),
                is_error: false,
                output: "工具输出".into(),
            },
            &mut last_reply,
        );
        acc.observe(
            &StreamEvent::Usage {
                usage: TokenUsage::default(),
            },
            &mut last_reply,
        );
        acc.observe(
            &StreamEvent::LoopWarning {
                tool_name: "calc".into(),
                repeat_count: 2,
                message: "提醒".into(),
            },
            &mut last_reply,
        );
        acc.observe(
            &StreamEvent::Compacted {
                epoch: 1,
                folded_messages: 1,
                kept_messages: 1,
                auto: false,
                summary: "压缩摘要".into(),
            },
            &mut last_reply,
        );
        acc.observe(
            &StreamEvent::ContentDelta {
                text: "正文".into(),
            },
            &mut last_reply,
        );
        assert_eq!(last_reply.as_deref(), Some("旧回复"));

        acc.observe(
            &StreamEvent::Done {
                finish_reason: FinishReason::Stop,
            },
            &mut last_reply,
        );
        assert_eq!(last_reply.as_deref(), Some("正式正文"));

        acc.observe(
            &StreamEvent::ReasoningDelta {
                text: "第二轮思考".into(),
            },
            &mut last_reply,
        );
        acc.observe(
            &StreamEvent::ContentDelta {
                text: "半截".into(),
            },
            &mut last_reply,
        );
        acc.observe(
            &StreamEvent::Interrupted {
                reason: "取消".into(),
            },
            &mut last_reply,
        );
        assert_eq!(last_reply.as_deref(), Some("正式正文"));

        acc.observe(
            &StreamEvent::ContentDelta {
                text: "又半截".into(),
            },
            &mut last_reply,
        );
        acc.observe(
            &StreamEvent::Error {
                message: "失败".into(),
            },
            &mut last_reply,
        );
        assert_eq!(last_reply.as_deref(), Some("正式正文"));

        acc.observe(
            &StreamEvent::ContentDelta {
                text: "第三轮".into(),
            },
            &mut last_reply,
        );
        acc.observe(
            &StreamEvent::Done {
                finish_reason: FinishReason::Stop,
            },
            &mut last_reply,
        );
        assert_eq!(last_reply.as_deref(), Some("第三轮"));

        // An empty `Done` (no formal content in this turn) must not wipe the copyable reply.
        acc.observe(
            &StreamEvent::Done {
                finish_reason: FinishReason::Stop,
            },
            &mut last_reply,
        );
        assert_eq!(last_reply.as_deref(), Some("第三轮"));
    }

    #[test]
    fn slash_completer_suggests_top_and_subcommands() {
        let helper = SlashHelper::default();
        let hist = MemHistory::new();
        let ctx = Context::new(&hist);

        let (start, matches) = helper.complete("/re", 3, &ctx).unwrap();
        assert_eq!(start, 0);
        let displays: Vec<&str> = matches.iter().map(|p| p.display.as_str()).collect();
        assert!(displays.contains(&"/review"));
        assert!(displays.contains(&"/reset"));
        assert!(displays.contains(&"/resume"));
        let (_, copy_matches) = helper.complete("/co", 3, &ctx).unwrap();
        assert!(copy_matches.iter().any(|p| p.replacement == "/copy"));
        let (_, export_matches) = helper.complete("/ex", 3, &ctx).unwrap();
        assert!(export_matches.iter().any(|p| p.replacement == "/export"));
        let (_, timeline_matches) = helper.complete("/time", 5, &ctx).unwrap();
        assert!(timeline_matches
            .iter()
            .any(|p| p.replacement == "/timeline"));

        let (sub_start, sub_matches) = helper.complete("/case u", 7, &ctx).unwrap();
        assert_eq!(sub_start, 6);
        assert_eq!(sub_matches.len(), 1);
        assert_eq!(sub_matches[0].replacement, "use");

        let (_, model_matches) = helper.complete("/model p", 8, &ctx).unwrap();
        assert_eq!(model_matches.len(), 1);
        assert_eq!(model_matches[0].replacement, "probe");

        let (_, src_matches) = helper.complete("/source a", 9, &ctx).unwrap();
        assert_eq!(src_matches.len(), 1);
        assert_eq!(src_matches[0].replacement, "add");

        let (_, branch_matches) = helper.complete("/branch d", 9, &ctx).unwrap();
        assert_eq!(branch_matches.len(), 1);
        assert_eq!(branch_matches[0].replacement, "delete");

        let (_, clinician_matches) = helper.complete("/cli", 4, &ctx).unwrap();
        assert!(clinician_matches
            .iter()
            .any(|p| p.replacement == "/clinician"));
        let (clinician_start, clinician_sub) = helper.complete("/clinician e", 12, &ctx).unwrap();
        assert_eq!(clinician_start, 11);
        assert_eq!(clinician_sub.len(), 1);
        assert_eq!(clinician_sub[0].replacement, "edit");
    }

    #[test]
    fn final_binding_return_to_main_is_explicit_and_explicit_main_does_not_retrigger() {
        let engine = ClinicalEngine::new(
            AppConfig::default(),
            std::sync::Arc::new(crate::provider::mock::MockProvider::new()),
        );
        let mut state = ReplState {
            engine,
            session_id: "sess-repl-bind".to_string(),
            active_case_id: Some("case-id".to_string()),
            active_case_name: Some("测试病例".to_string()),
            active_branch: Some("visit-old".to_string()),
            show_thinking: false,
            palette: AnsiPalette::for_stdout(ColorMode::Never),
            startup_key_hint: None,
            last_reply: None,
            pending_attachments: Vec::new(),
        };
        let cleared = ActiveCaseBinding {
            case_id: Some("case-id".to_string()),
            case_name: Some("测试病例".to_string()),
            case_repo: None,
            branch: None,
        };
        let notice = apply_final_binding(&mut state, &cleared).expect("return-to-main notice");
        assert_eq!(state.active_branch.as_deref(), Some("main"));
        assert_eq!(state.active_case_id.as_deref(), Some("case-id"));
        match &notice {
            FinalBindingNotice::ReturnedToMain { case_name } => {
                assert_eq!(case_name, "测试病例")
            }
            other => panic!("unexpected notice: {other:?}"),
        }
        let rendered = notice.render(&state.palette);
        assert!(rendered.contains("main"));
        assert!(rendered.contains("只读视图"));
        assert!(!rendered.contains("已切入工作分支 main"));

        assert!(apply_final_binding(&mut state, &cleared).is_none());
        assert_eq!(state.active_branch.as_deref(), Some("main"));

        state.active_branch = None;
        assert!(apply_final_binding(&mut state, &cleared).is_none());
        assert!(state.active_branch.is_none());
    }

    #[test]
    fn trailing_backslash_continuation_and_normalization() {
        assert!(has_trailing_continuation("第一行\\"));
        assert!(has_trailing_continuation("主诉：颈痛三天\\"));
        assert!(!has_trailing_continuation("主诉：颈痛三天"));
        assert!(!has_trailing_continuation("/source add D:\\教材\\针灸学\\"));
        assert!(!has_trailing_continuation("  /source add D:\\教材\\针灸学\\"));
        assert_eq!(
            normalize_multiline_input("/source add D:\\教材\\针灸学\\"),
            "/source add D:\\教材\\针灸学\\"
        );
        assert_eq!(
            normalize_multiline_input("主诉：颈痛三天\\\n查体：C5-6压痛"),
            "主诉：颈痛三天\n查体：C5-6压痛"
        );
    }

    #[test]
    fn status_ruler_and_tool_result_render_cleanly() {
        let p = AnsiPalette::for_stdout(ColorMode::Never);
        let usage = TokenUsage {
            input_tokens: Some(10_000),
            output_tokens: Some(500),
            cache_read_tokens: Some(9_000),
            cache_write_tokens: None,
        };
        let ruler = render_turn_status_ruler(Some(&usage), Some(128_000), "sess-abc", &p);
        assert!(ruler.contains("10.0k / 128.0k (7%)"));
        assert!(ruler.contains("Cache 90%"));
        assert!(ruler.contains("sess-abc"));

        let unknown_ruler = render_turn_status_ruler(Some(&usage), None, "sess-abc", &p);
        assert!(unknown_ruler.contains("10.0k / 未知"));
        assert!(!unknown_ruler.contains('%') || unknown_ruler.contains("Cache 90%"));

        let tool_out = serde_json::json!({
            "status": "PASS",
            "rel_path": "guide.md",
            "detail": "引文命中第 12 行"
        })
        .to_string();
        let line = render_tool_result_line("verify_quote", false, &tool_out, &p);
        assert!(line.contains("\"status\":\"PASS\""));
        assert!(line.contains("guide.md"));
    }

    #[test]
    fn repl_history_filter_never_records_api_key_or_blank_inputs() {
        assert!(!should_record_repl_history(""));
        assert!(!should_record_repl_history("   \n\t "));
        assert!(!should_record_repl_history("/model set api_key=sk-secret-123"));
        assert!(!should_record_repl_history("/model set provider=openai-chat API_KEY=sk-secret"));
        assert!(should_record_repl_history("/model status"));
        assert!(should_record_repl_history("/model set model=deepseek-chat"));
        assert!(should_record_repl_history("患者颈肩痛3天"));
    }

    #[test]
    fn double_ctrl_c_within_window_exits() {
        let mut last_interrupt = None;
        let first = Instant::now();

        assert!(!should_exit_on_ctrl_c(&mut last_interrupt, first));
        assert!(should_exit_on_ctrl_c(
            &mut last_interrupt,
            first + Duration::from_secs(2)
        ));
        assert_eq!(last_interrupt, None);

        let next = first + Duration::from_secs(3);
        assert!(!should_exit_on_ctrl_c(&mut last_interrupt, next));
        let after_timeout = next + CTRL_C_EXIT_WINDOW + Duration::from_secs(1);
        assert!(!should_exit_on_ctrl_c(&mut last_interrupt, after_timeout));
        assert_eq!(last_interrupt, Some(after_timeout));
    }

    fn write_skill_plugin_fixture(
        root: &std::path::Path,
        plugin: &str,
        dir_name: &str,
        skill_name: &str,
        body: &str,
    ) {
        let plugin_dir = root.join(plugin);
        std::fs::create_dir_all(plugin_dir.join(".claude-plugin")).unwrap();
        std::fs::write(
            plugin_dir.join(".claude-plugin").join("plugin.json"),
            format!("{{\"name\":\"{plugin}\"}}"),
        )
        .unwrap();
        let skill_dir = plugin_dir.join("skills").join(dir_name);
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: {skill_name}\ndescription: 测试技能\n---\n{body}"),
        )
        .unwrap();
    }

    #[test]
    fn skill_slash_completion_lists_qualified_unique_short_and_skips_whitespace() {
        let root =
            std::env::temp_dir().join(format!("cos_skill_completion_{}", uuid::Uuid::new_v4()));
        write_skill_plugin_fixture(&root, "alpha", "shared", "shared", "A");
        write_skill_plugin_fixture(&root, "beta", "shared", "shared", "B");
        write_skill_plugin_fixture(&root, "alpha", "unique", "unique", "C");
        write_skill_plugin_fixture(&root, "alpha", "help", "help", "D");
        write_skill_plugin_fixture(&root, "alpha", "bad", "bad name", "E");
        let registry = PluginRegistry::load(Some(&root), true);
        let completion = skill_slash_completion(&registry);

        assert!(completion.candidates.contains(&"/alpha:unique".to_string()));
        assert!(completion.candidates.contains(&"/unique".to_string()));
        assert!(completion.candidates.contains(&"/alpha:shared".to_string()));
        assert!(completion.candidates.contains(&"/beta:shared".to_string()));
        assert!(completion.candidates.contains(&"/alpha:help".to_string()));
        assert!(completion
            .candidates
            .contains(&"/builtin:plugin-author".to_string()));
        assert!(!completion.candidates.contains(&"/shared".to_string()));
        assert!(!completion.candidates.contains(&"/help".to_string()));
        assert!(completion
            .candidates
            .iter()
            .all(|cmd| !cmd.chars().any(char::is_whitespace)));
        assert!(completion.skipped.contains(&"alpha:bad name".to_string()));

        let helper = SlashHelper::with_skill_commands(completion.candidates.clone());
        let hist = MemHistory::new();
        let ctx = Context::new(&hist);
        let (start, qualified_matches) = helper.complete("/alpha:u", 8, &ctx).unwrap();
        assert_eq!(start, 0);
        assert_eq!(
            qualified_matches
                .iter()
                .map(|pair| pair.replacement.as_str())
                .collect::<Vec<_>>(),
            vec!["/alpha:unique"]
        );
        let (_, short_matches) = helper.complete("/uni", 4, &ctx).unwrap();
        assert_eq!(
            short_matches
                .iter()
                .map(|pair| pair.replacement.as_str())
                .collect::<Vec<_>>(),
            vec!["/unique"]
        );
        let (_, all_matches) = helper.complete("/", 1, &ctx).unwrap();
        assert_eq!(
            all_matches
                .iter()
                .filter(|pair| pair.replacement.starts_with("/alpha:"))
                .count(),
            3
        );
        assert!(all_matches
            .iter()
            .any(|pair| pair.replacement == "/builtin:plugin-author"));
        assert!(all_matches.iter().any(|pair| pair.replacement == "/unique"));
        let (_, builtin_priority) = helper.complete("/he", 3, &ctx).unwrap();
        assert!(builtin_priority
            .iter()
            .any(|pair| pair.replacement == "/help"));
        assert_eq!(
            builtin_priority
                .iter()
                .filter(|pair| pair.replacement == "/help")
                .count(),
            1
        );

        // /doctor is a built-in slash command and completes from the static command table.
        assert!(SLASH_COMMANDS.contains(&"/doctor"));
        let (_, doctor_matches) = helper.complete("/doc", 4, &ctx).unwrap();
        assert_eq!(
            doctor_matches
                .iter()
                .map(|pair| pair.replacement.as_str())
                .collect::<Vec<_>>(),
            vec!["/doctor"]
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    fn pending_test_state(data_dir: &std::path::Path, session_id: &str) -> ReplState {
        let engine = ClinicalEngine::new(
            AppConfig {
                data_dir: Some(data_dir.to_path_buf()),
                ..AppConfig::default()
            },
            std::sync::Arc::new(crate::provider::mock::MockProvider::with_delay(
                Duration::ZERO,
            )),
        );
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

    #[test]
    fn clipboard_hint_and_events_stage_images_into_pending() {
        use crate::cli::clipboard::{encode_rgba_to_png, ClipboardPaste};

        let tmp = std::env::temp_dir().join(format!("cos_repl_clipboard_{}", uuid::Uuid::new_v4()));
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut state = pending_test_state(&data_dir, "sess-repl-clipboard");

        let bridge = Arc::new(ClipboardBridge::default());
        let helper =
            SlashHelper::with_skill_commands(Vec::new()).with_clipboard_bridge(Arc::clone(&bridge));
        let hist = rustyline::history::MemHistory::new();
        let ctx = Context::new(&hist);
        assert!(helper.hint("", 0, &ctx).is_none());
        assert!(!bridge.record(ClipboardPaste::NotImage));
        assert!(helper.hint("", 0, &ctx).is_none());

        let png = encode_rgba_to_png(1, 1, &[1, 2, 3, 255]).unwrap();
        assert!(bridge.record(ClipboardPaste::Image {
            png_bytes: png.clone(),
            width: 1,
            height: 1,
        }));
        assert!(helper
            .hint("", 0, &ctx)
            .unwrap()
            .contains("剪贴板图片已捕获"));
        apply_clipboard_events(&mut state, bridge.drain());
        assert!(helper.hint("", 0, &ctx).is_none());
        assert_eq!(state.pending_attachments.len(), 1);
        assert_eq!(state.pending_attachments[0].filename, "clipboard.png");
        assert_eq!(state.pending_attachments[0].mime_type, "image/png");
        assert!(data_dir
            .join("attachments")
            .join(&state.pending_attachments[0].id)
            .is_file());

        // The same screenshot pasted twice dedups by content-addressed id.
        apply_clipboard_events(
            &mut state,
            vec![ClipboardEvent::Image {
                png_bytes: png.clone(),
                width: 1,
                height: 1,
            }],
        );
        assert_eq!(state.pending_attachments.len(), 1);

        // Notices never panic and never touch pending state.
        apply_clipboard_events(
            &mut state,
            vec![ClipboardEvent::Notice(
                "剪贴板里没有可粘贴的图片或文本。".to_string(),
            )],
        );
        assert_eq!(state.pending_attachments.len(), 1);

        // No data_dir: gentle failure, nothing staged, no panic.
        let mut no_data = pending_test_state(&data_dir, "sess-repl-clipboard-nodata");
        no_data.engine = ClinicalEngine::new(
            AppConfig::default(),
            std::sync::Arc::new(crate::provider::mock::MockProvider::with_delay(
                Duration::ZERO,
            )),
        );
        apply_clipboard_events(
            &mut no_data,
            vec![ClipboardEvent::Image {
                png_bytes: encode_rgba_to_png(1, 1, &[9, 9, 9, 255]).unwrap(),
                width: 1,
                height: 1,
            }],
        );
        assert!(no_data.pending_attachments.is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn clipboard_paste_runtime_events_normalize_to_registered_bindings() {
        use rustyline::Cmd;
        use std::collections::HashSet;

        // Runtime events exactly as rustyline 15 receives them on Windows: Ctrl+V arrives
        // as the control char '\x16'; Alt+v / Alt+V arrive as chars with ALT.
        let runtime_events = [
            ("Ctrl+V", KeyEvent::new('\x16', Modifiers::NONE)),
            ("Alt+v", KeyEvent::new('v', Modifiers::ALT)),
            ("Alt+V", KeyEvent::new('V', Modifiers::ALT)),
        ];
        let expected = [
            ("Ctrl+V", KeyEvent(KeyCode::Char('V'), Modifiers::CTRL)),
            ("Alt+v", KeyEvent(KeyCode::Char('v'), Modifiers::ALT)),
            ("Alt+V", KeyEvent(KeyCode::Char('V'), Modifiers::ALT)),
        ];

        // `KeyEvent::normalize` is the per-key step `Event::normalize` applies when
        // `Editor::bind_sequence` registers a key. Prove every runtime event normalizes to
        // its canonical form, and that the raw control-char spelling normalizes too.
        for ((label, runtime), (_, expected_key)) in runtime_events.iter().zip(expected.iter()) {
            assert_eq!(
                KeyEvent::normalize(*runtime),
                *expected_key,
                "{label}: runtime event must normalize to {expected_key:?}"
            );
        }
        assert_eq!(
            KeyEvent::normalize(KeyEvent(KeyCode::Char('\x16'), Modifiers::NONE)),
            expected[0].1
        );

        // Registered table: every normalized runtime form is present, with no duplicates.
        let normalized_table: Vec<KeyEvent> = clipboard_paste_key_events()
            .iter()
            .map(|key| KeyEvent::normalize(*key))
            .collect();
        let unique: HashSet<KeyEvent> = normalized_table.iter().copied().collect();
        assert_eq!(
            unique.len(),
            normalized_table.len(),
            "registered clipboard key table has duplicate normalized entries: {normalized_table:?}"
        );
        for (label, expected_key) in &expected {
            assert!(
                normalized_table.contains(expected_key),
                "{label}: registered table {normalized_table:?} must contain {expected_key:?}"
            );
        }

        // Real `Editor::bind_sequence` collision checks on a fresh editor per runtime event.
        // Production registration runs first; re-binding the runtime event returns `Some`
        // only if that event hits an existing binding, so `Some` proves runtime reachability.
        for (label, runtime) in &runtime_events {
            let mut rl = Editor::<SlashHelper, DefaultHistory>::new().expect("fresh editor");
            let bridge = Arc::new(ClipboardBridge::default());
            bind_clipboard_paste_keys(&mut rl, &bridge);

            match rl.bind_sequence(*runtime, EventHandler::from(Cmd::Noop)) {
                Some(EventHandler::Conditional(_)) => {}
                Some(_) => panic!("{label}: runtime event replaced a non-clipboard binding"),
                None => panic!(
                    "{label}: runtime event {runtime:?} did not hit a registered clipboard binding"
                ),
            }
            assert!(
                rl.unbind_sequence(*runtime).is_some(),
                "{label}: runtime event {runtime:?} must resolve to a registered binding"
            );

            // Negative control: an unrelated key is not bound by production registration.
            assert!(
                rl.bind_sequence(
                    KeyEvent::new('w', Modifiers::CTRL),
                    EventHandler::from(Cmd::Noop)
                )
                .is_none(),
                "unrelated Ctrl+W must not collide with clipboard paste bindings"
            );
        }
    }

    #[test]
    fn cancelled_clipboard_discard_hint_reports_images_only_once() {
        let image = ClipboardEvent::Image {
            png_bytes: vec![1],
            width: 1,
            height: 1,
        };
        let notice = ClipboardEvent::Notice("剪贴板里没有可粘贴的图片或文本。".to_string());

        assert_eq!(cancelled_clipboard_discard_hint(&[]), None);
        assert_eq!(
            cancelled_clipboard_discard_hint(std::slice::from_ref(&notice)),
            None
        );
        assert_eq!(
            cancelled_clipboard_discard_hint(&[notice.clone(), notice.clone()]),
            None,
            "text-only notices must not trigger the image hint"
        );
        // Any number of dropped images still yields the single hint line.
        assert_eq!(
            cancelled_clipboard_discard_hint(&[notice, image.clone(), image]),
            Some("已取消输入，已丢弃未暂存的剪贴板图片。")
        );

        // The hint is rendered dim/grey: plain text when colors are off, ANSI dim (`2`) on.
        let plain = AnsiPalette::for_stdout(ColorMode::Never);
        assert_eq!(
            plain.dim(CLIPBOARD_CANCELLED_DISCARD_HINT),
            "已取消输入，已丢弃未暂存的剪贴板图片。"
        );
        let colored = AnsiPalette::for_stdout(ColorMode::Always);
        assert_eq!(
            colored.dim(CLIPBOARD_CANCELLED_DISCARD_HINT),
            "\x1b[2m已取消输入，已丢弃未暂存的剪贴板图片。\x1b[0m"
        );
    }

    #[test]
    fn cancelled_readline_discards_clipboard_image_without_staging_or_touching_pending() {
        use crate::cli::clipboard::{encode_rgba_to_png, ClipboardPaste};
        use crate::protocol::{AttachmentKind, AttachmentRef};

        let tmp = std::env::temp_dir().join(format!(
            "cos_repl_cancel_clipboard_{}",
            uuid::Uuid::new_v4()
        ));
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut state = pending_test_state(&data_dir, "sess-repl-cancel-clipboard");
        let bridge = ClipboardBridge::default();

        // Ctrl+C after readline captured an image but before the line was submitted.
        let png = encode_rgba_to_png(1, 1, &[1, 2, 3, 255]).unwrap();
        assert!(bridge.record(ClipboardPaste::Image {
            png_bytes: png.clone(),
            width: 1,
            height: 1,
        }));
        assert!(bridge.has_captured_image());

        // The exact helper called from the `Err(Interrupted)` / `Err(Eof)` / other `Err`
        // branches of `run_repl`.
        let hint_printed = discard_unsubmitted_clipboard_events(&state, &bridge);
        assert!(hint_printed, "helper must report the image-hint condition");
        assert!(
            bridge.drain().is_empty(),
            "cancel path must drain the clipboard bridge"
        );
        assert!(!bridge.has_captured_image());
        assert!(
            state.pending_attachments.is_empty(),
            "cancelled image must not enter pending_attachments"
        );
        assert!(
            !data_dir.join("attachments").exists(),
            "cancelled image must not be staged to disk"
        );

        // A pending attachment staged by an earlier submitted paste survives the cancel
        // untouched; the newly captured (cancelled) image is still discarded, not staged.
        let existing = AttachmentRef {
            id: format!("{}.png", "a".repeat(64)),
            filename: "existing.png".to_string(),
            mime_type: "image/png".to_string(),
            sha256: "a".repeat(64),
            bytes: 4,
            kind: AttachmentKind::Image,
            file_count: None,
        };
        state.pending_attachments.push(existing.clone());
        assert!(bridge.record(ClipboardPaste::Image {
            png_bytes: png,
            width: 1,
            height: 1,
        }));
        assert!(discard_unsubmitted_clipboard_events(&state, &bridge));
        assert!(bridge.drain().is_empty());
        assert!(!bridge.has_captured_image());
        assert_eq!(
            state.pending_attachments,
            vec![existing],
            "cancel must neither clear nor inflate existing pending_attachments"
        );
        assert!(
            !data_dir.join("attachments").exists(),
            "cancelled image must not be written to disk"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn cancelled_readline_text_notice_is_discarded_without_image_hint() {
        use crate::cli::clipboard::ClipboardPaste;

        let tmp = std::env::temp_dir().join(format!(
            "cos_repl_cancel_clipboard_notice_{}",
            uuid::Uuid::new_v4()
        ));
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let state = pending_test_state(&data_dir, "sess-repl-cancel-clipboard-notice");
        let bridge = ClipboardBridge::default();

        assert!(bridge.record(ClipboardPaste::Notice(
            "剪贴板里没有可粘贴的图片或文本。".to_string()
        )));
        assert!(!bridge.has_captured_image());
        assert!(
            !discard_unsubmitted_clipboard_events(&state, &bridge),
            "text-only notices must not trigger the image hint"
        );
        assert!(
            bridge.drain().is_empty(),
            "cancel path must drain notices too"
        );
        assert!(state.pending_attachments.is_empty());
        assert!(!data_dir.join("attachments").exists());

        // Empty bridge: nothing to drain, no hint.
        assert!(!discard_unsubmitted_clipboard_events(&state, &bridge));
        assert!(bridge.drain().is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn staged_attachment_enters_mock_turn_resolved_and_is_cleared_after_acceptance() {
        use crate::attachments::{format_attachment_context_for_model, AttachmentStore};
        use crate::cli::attach::{pending_to_turn_inputs, save_local_file};
        use crate::protocol::{AttachmentKind, Role};
        use crate::transcript::{TranscriptRecord, TranscriptStore};

        let tmp = std::env::temp_dir().join(format!("cos_repl_pending_{}", uuid::Uuid::new_v4()));
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let local_file = tmp.join("化验 单.txt");
        std::fs::write(&local_file, "WBC 6.5\n中性粒细胞 60%\n").unwrap();

        let mut state = pending_test_state(&data_dir, "sess-repl-attach");
        let store = AttachmentStore::new(&data_dir);
        let saved = save_local_file(&store, &local_file).unwrap();
        state.pending_attachments.push(saved.clone());
        // Exactly what run_repl_turn sends to ChatTurnInput.attachments.
        assert_eq!(
            pending_to_turn_inputs(std::slice::from_ref(&saved))[0].id,
            saved.id
        );

        run_repl_turn("请阅读这份化验单", &mut state).await;

        assert!(
            state.pending_attachments.is_empty(),
            "pending attachments are cleared once start_chat_turn accepts the turn"
        );
        let reply = state.last_reply.as_deref().unwrap_or("");
        assert!(reply.contains("Mock 临床助手"), "reply: {reply}");

        let history = state
            .engine
            .session_history_snapshot(None, None, "sess-repl-attach");
        let user = history
            .iter()
            .find(|message| message.role == Role::User)
            .expect("user message persisted in session history");
        assert_eq!(user.content, "请阅读这份化验单");
        assert_eq!(
            user.attachments.len(),
            1,
            "the staged attachment must be carried into ChatTurnInput and resolved"
        );
        let resolved = &user.attachments[0];
        assert_eq!(resolved.id, saved.id);
        assert_eq!(resolved.sha256, saved.sha256);
        assert_eq!(resolved.filename, "化验 单.txt");
        assert_eq!(resolved.kind, AttachmentKind::File);
        assert_eq!(resolved.mime_type, "text/plain");
        assert!(resolved.bytes > 0);

        let context = format_attachment_context_for_model(resolved, Some(store.dir()));
        assert!(
            context.contains("WBC 6.5"),
            "attachment content must resolve: {context}"
        );

        let transcript = TranscriptStore::new(&data_dir)
            .load_session(None, None, "sess-repl-attach")
            .unwrap();
        assert!(transcript.records.iter().any(|record| matches!(
            record,
            TranscriptRecord::UserMsg { attachments, .. }
                if attachments.iter().any(|att| att.sha256 == saved.sha256)
        )));
        assert!(data_dir.join("attachments").join(&saved.id).is_file());
        fn contains_bytes_under(dir: &std::path::Path, needle: &[u8]) -> bool {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return false;
            };
            entries.flatten().any(|entry| {
                let path = entry.path();
                if path.is_dir() {
                    contains_bytes_under(&path, needle)
                } else if path.is_file() {
                    std::fs::read(&path)
                        .map(|bytes| bytes.windows(needle.len()).any(|window| window == needle))
                        .unwrap_or(false)
                } else {
                    false
                }
            })
        }
        assert!(
            !contains_bytes_under(&data_dir.join("cases"), b"WBC 6.5"),
            "attachments are never copied into the case repo"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn failed_start_keeps_pending_attachments_for_retry() {
        use crate::protocol::{AttachmentKind, AttachmentRef};

        let tmp =
            std::env::temp_dir().join(format!("cos_repl_pending_fail_{}", uuid::Uuid::new_v4()));
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut state = pending_test_state(&data_dir, "sess-repl-attach-fail");
        let missing = AttachmentRef {
            id: format!("{}.txt", "0".repeat(64)),
            filename: "missing.txt".to_string(),
            mime_type: "text/plain".to_string(),
            sha256: "0".repeat(64),
            bytes: 1,
            kind: AttachmentKind::File,
            file_count: None,
        };
        state.pending_attachments.push(missing.clone());

        run_repl_turn("这一轮会因为附件缺失而启动失败", &mut state).await;

        assert_eq!(
            state.pending_attachments,
            vec![missing],
            "start_chat_turn failure must keep pending attachments for retry"
        );
        assert!(state.last_reply.is_none());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn at_tab_completion_uses_env_and_keeps_slash_completion_intact() {
        let tmp = std::env::temp_dir().join(format!("cos_repl_at_{}", uuid::Uuid::new_v4()));
        let cwd = tmp.join("cwd");
        let primary = tmp.join("primary");
        let named = tmp.join("named");
        let plugin = tmp.join("plugin");
        std::fs::create_dir_all(cwd.join("notes")).unwrap();
        std::fs::create_dir_all(&primary).unwrap();
        std::fs::create_dir_all(&named).unwrap();
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(cwd.join("notes").join("a.md"), "A").unwrap();
        std::fs::write(cwd.join("my file.txt"), "B").unwrap();
        std::fs::write(primary.join("guide.md"), "G").unwrap();
        std::fs::write(named.join("book.md"), "N").unwrap();
        std::fs::write(plugin.join("intro.md"), "I").unwrap();

        let env = AtCompletionEnv {
            cwd: cwd.clone(),
            primary_source: Some(primary),
            source_mounts: vec![
                AtSourceMount {
                    scheme: AtSourceScheme::Source,
                    name: "acup".to_string(),
                    root: named,
                },
                AtSourceMount {
                    scheme: AtSourceScheme::Plugin,
                    name: "ortho".to_string(),
                    root: plugin,
                },
            ],
            case_files: vec!["notes/chart.md".to_string()],
        };
        let mut helper = SlashHelper::default();
        helper.set_at_env(env);
        let hist = rustyline::history::MemHistory::new();
        let ctx = Context::new(&hist);

        let line = "请读 @no";
        let (start, matches) = helper.complete(line, line.len(), &ctx).unwrap();
        assert_eq!(start, line.find('@').unwrap());
        assert_eq!(
            matches
                .iter()
                .map(|pair| pair.replacement.as_str())
                .collect::<Vec<_>>(),
            vec!["@notes/"]
        );

        let line = "请看 @source:acup/";
        let (start, matches) = helper.complete(line, line.len(), &ctx).unwrap();
        assert_eq!(start, line.find('@').unwrap());
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].replacement, "@source:acup/book.md");

        let line = "请看 @case:notes/";
        let (_, matches) = helper.complete(line, line.len(), &ctx).unwrap();
        assert_eq!(matches[0].replacement, "@case:notes/chart.md");

        let line = "请看 @primary:";
        let (_, matches) = helper.complete(line, line.len(), &ctx).unwrap();
        assert_eq!(matches[0].replacement, "@primary:guide.md");

        // Quoted local token with a space completes and closes the quote.
        let line = "请看 @\"my f";
        let (_, matches) = helper.complete(line, line.len(), &ctx).unwrap();
        assert_eq!(matches[0].replacement, "@\"my file.txt\"");

        // No `@` token → no candidates; `/` command and subcommand completion are unchanged.
        assert!(helper
            .complete("普通文本", "普通文本".len(), &ctx)
            .unwrap()
            .1
            .is_empty());
        let (_, slash) = helper.complete("/at", 3, &ctx).unwrap();
        assert!(slash.iter().any(|pair| pair.replacement == "/attach"));
        let (sub_start, sub) = helper.complete("/attach c", 9, &ctx).unwrap();
        assert_eq!(sub_start, 8);
        assert_eq!(sub[0].replacement, "clear");

        // A user-invoked skill line is free-form input: `@` completion still applies.
        let line = "/alpha:unique 请读 @no";
        let (start, matches) = helper.complete(line, line.len(), &ctx).unwrap();
        assert_eq!(start, line.find('@').unwrap());
        assert_eq!(
            matches
                .iter()
                .map(|pair| pair.replacement.as_str())
                .collect::<Vec<_>>(),
            vec!["@notes/"]
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn build_at_completion_env_tracks_case_branch_and_readonly_source_mounts() {
        let tmp = std::env::temp_dir().join(format!("cos_repl_at_env_{}", uuid::Uuid::new_v4()));
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let books = tmp.join("books");
        std::fs::create_dir_all(&books).unwrap();
        std::fs::write(books.join("guide.md"), "GUIDE").unwrap();
        let engine = ClinicalEngine::new(
            AppConfig {
                data_dir: Some(data_dir.clone()),
                ..AppConfig::default()
            },
            std::sync::Arc::new(crate::provider::mock::MockProvider::with_delay(
                Duration::ZERO,
            )),
        );
        engine.add_source_mount(&books, Some("acup")).unwrap();
        let case = engine.create_case("AT 补全病例").unwrap();
        engine.create_branch(&case.case_id, "visit-at").unwrap();
        engine
            .write_branch_file(
                &case.case_id,
                "visit-at",
                "notes/at.md",
                Some("AT-CONTENT".to_string()),
                false,
                Some("seed at file".to_string()),
            )
            .unwrap();
        let mut state = pending_test_state(&data_dir, "sess-repl-at-env");
        state.engine = engine;
        state.active_case_id = Some(case.case_id.clone());
        state.active_case_name = Some(case.name.clone());
        state.active_branch = Some("visit-at".to_string());

        let env = build_at_completion_env(&state);
        assert_eq!(env.cwd, std::env::current_dir().unwrap());
        assert!(env.case_files.contains(&"notes/at.md".to_string()));
        assert!(env
            .source_mounts
            .iter()
            .any(|mount| mount.scheme == AtSourceScheme::Source && mount.name == "acup"));

        // No working branch → main (empty at this point); switching branches is reflected.
        state.active_branch = None;
        let env = build_at_completion_env(&state);
        assert!(env.case_files.is_empty());
        state.active_branch = Some("main".to_string());
        assert!(build_at_completion_env(&state).case_files.is_empty());
        state.active_branch = Some("visit-at".to_string());
        assert!(build_at_completion_env(&state)
            .case_files
            .contains(&"notes/at.md".to_string()));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
