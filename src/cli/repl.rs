use std::fs;
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::history::DefaultHistory;
use rustyline::validate::{ValidationContext, ValidationResult, Validator};
use rustyline::{Config, Context, Editor, Helper};

use crate::config::{AppConfig, CliArgs};
use crate::engine::{ChatTurnInput, ClinicalEngine};
use crate::protocol::{StreamEvent, TokenUsage};
use crate::source::display_clean_path;
use crate::tools::ActiveCaseBinding;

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
    "/plugins",
    "/mcp",
    "/context",
    "/compact",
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

#[derive(Default)]
pub struct SlashHelper;

impl Completer for SlashHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let prefix = &line[..pos];
        if !prefix.starts_with('/') {
            return Ok((0, Vec::new()));
        }
        if !prefix.contains(char::is_whitespace) {
            let matches = SLASH_COMMANDS
                .iter()
                .filter(|cmd| cmd.starts_with(prefix))
                .map(|cmd| Pair {
                    display: (*cmd).to_string(),
                    replacement: (*cmd).to_string(),
                })
                .collect();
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
    };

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
    rl.set_helper(Some(SlashHelper));

    state.engine.ensure_mcp_initialized().await;
    run_startup_model_setup(&mut state, &mut rl).await;

    print_startup_banner(&state);

    if let Some(hist_path) = state.history_file_path() {
        if let Some(parent) = hist_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = rl.load_history(&hist_path);
    }

    let mut last_ctrl_c: Option<Instant> = None;
    loop {
        let prompt = state.prompt_string();
        match rl.readline(&prompt) {
            Ok(line) => {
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
                    if matches!(
                        handle_slash_command(trimmed, &mut state, &mut rl).await,
                        SlashOutcome::Exit
                    ) {
                        break;
                    }
                    continue;
                }
                run_repl_turn(trimmed, &mut state).await;
            }
            Err(ReadlineError::Interrupted) => {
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
                break;
            }
            Err(err) => {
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
        p.dim("提示: 支持直接粘贴本机图片/文件路径零拷贝查看 · 行尾 `\\` 可多行输入 · /help 查看命令")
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

async fn run_repl_turn(prompt: &str, state: &mut ReplState) {
    let p = state.palette;
    let input = ChatTurnInput {
        message: prompt.to_string(),
        case_id: state.active_case_id.clone(),
        branch: state.active_branch.clone(),
        session_id: Some(state.session_id.clone()),
        enable_tools: None,
        attachments: Vec::new(),
    };

    let mut started = match state.engine.start_chat_turn(input) {
        Ok(s) => s,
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
    use rustyline::history::MemHistory;

    #[test]
    fn slash_completer_suggests_top_and_subcommands() {
        let helper = SlashHelper;
        let hist = MemHistory::new();
        let ctx = Context::new(&hist);

        let (start, matches) = helper.complete("/re", 3, &ctx).unwrap();
        assert_eq!(start, 0);
        let displays: Vec<&str> = matches.iter().map(|p| p.display.as_str()).collect();
        assert!(displays.contains(&"/review"));
        assert!(displays.contains(&"/reset"));
        assert!(displays.contains(&"/resume"));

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
}
