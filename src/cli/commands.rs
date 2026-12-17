use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustyline::error::ReadlineError;
use rustyline::history::DefaultHistory;
use rustyline::Editor;

use crate::agent::compact::effective_context_tokens;
use crate::config::{resolve_api_key_with_data_dir, ConfigSource, ProviderKind};
use crate::engine::{
    ClinicalEngine, MergeBranchInput, ModelChoice, ProviderConfigView, ProviderModelSetupInput,
    ProviderModelSetupOutcome, UpdateProviderConfigInput,
};
use crate::ledger::{CheckStatus, ClinicalKind};
use crate::provider::models_probe::ModelMetadata;

use super::render::{
    display_width, format_token_count, pad_right_display_width, render_branch_files,
    render_branch_preview, render_branches_list, render_cases_list, render_main_history,
    render_mcp_summary, render_merge_outcome, render_plugins_list, short_oid, AnsiPalette,
};
use super::repl::SlashHelper;

pub enum SlashOutcome {
    Continue,
    Exit,
}

pub struct ReplState {
    pub engine: Arc<ClinicalEngine>,
    pub session_id: String,
    pub active_case_id: Option<String>,
    pub active_case_name: Option<String>,
    pub active_branch: Option<String>,
    pub show_thinking: bool,
    pub palette: AnsiPalette,
    pub startup_key_hint: Option<String>,
}

impl ReplState {
    pub fn prompt_string(&self) -> String {
        match (
            self.active_case_name.as_deref(),
            self.active_branch.as_deref(),
        ) {
            (Some(cname), Some("main")) | (Some(cname), None) => {
                format!("[{cname} | main (只读)] ❯ ")
            }
            (Some(cname), Some(bname)) => format!("[{cname} | {bname}] ❯ "),
            _ => "[纯问答] ❯ ".to_string(),
        }
    }

    pub fn mint_new_session(&mut self) {
        self.session_id = format!("sess-{}", &uuid::Uuid::new_v4().to_string()[..12]);
    }

    pub fn history_file_path(&self) -> Option<PathBuf> {
        self.engine
            .current_config()
            .data_dir
            .map(|d| d.join("cli_history.txt"))
    }
}

pub async fn handle_slash_command(
    line: &str,
    state: &mut ReplState,
    rl: &mut Editor<SlashHelper, DefaultHistory>,
) -> SlashOutcome {
    let trimmed = line.trim();
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("");
    let rest = parts.next().map(str::trim).unwrap_or("");

    match cmd {
        "/exit" | "/quit" => return SlashOutcome::Exit,
        "/help" => {
            print_help(&state.palette);
        }
        "/thinking" => {
            let next = !state.show_thinking;
            match state.engine.set_show_thinking(next) {
                Ok(()) => {
                    state.show_thinking = next;
                    println!(
                        "{} 思考流显示已切换为: {}",
                        state.palette.cyan("•"),
                        if state.show_thinking {
                            state.palette.green("展开（暗灰实时）")
                        } else {
                            state.palette.yellow("折叠")
                        }
                    );
                }
                Err(err) => println!(
                    "{}",
                    state
                        .palette
                        .red(&format!("保存思考流显示设置失败: {err}"))
                ),
            }
        }
        "/clear" | "/reset" => {
            state.engine.reset_session(
                state.active_case_id.as_deref(),
                state.active_branch.as_deref(),
                Some(&state.session_id),
            );
            state.mint_new_session();
            println!(
                "{} 已清空当前会话内存并新开会话 {}（下次对话将重新快照 CLINICIAN.md 与专科插件）。",
                state.palette.green("✔"),
                state.palette.bold(&state.session_id)
            );
        }
        "/case" => handle_case_cmd(rest, state),
        "/branch" => handle_branch_cmd(rest, state),
        "/files" => handle_files_cmd(state),
        "/history" => handle_history_cmd(state),
        "/plugins" => {
            let plugins = state.engine.list_plugins();
            println!("{}", render_plugins_list(&plugins, &state.palette));
        }
        "/mcp" => handle_mcp_cmd(rest, state).await,
        "/review" | "/diff" => handle_review_cmd(state),
        "/merge" => handle_merge_cmd(state, rl),
        "/context" => handle_context_cmd(state),
        "/compact" => handle_compact_cmd(rest, state).await,
        "/resume" => handle_resume_cmd(rest, state),
        "/source" => handle_source_cmd(rest, state),
        "/model" => handle_model_cmd(rest, state, rl).await,
        other => {
            println!(
                "{} 未知命令 `{other}`，输入 `/help` 查看全部命令。",
                state.palette.yellow("!")
            );
        }
    }
    SlashOutcome::Continue
}

fn print_help(p: &AnsiPalette) {
    let groups: &[(&str, &[(&str, &str)])] = &[
        (
            "病例与审阅",
            &[
                ("/case [list|new <名称> [分支]|use <id> [分支]|clear]", "列出/新建(自动开分支)/切换/解绑病例"),
                ("/branch [list|new <名称>|use <名称>|delete <名称>]", "列出/新建/切换/删除工作分支（含 main 只读）"),
                ("/review  (别名 /diff)", "纯内存干跑 Diff + 三灯明细 + 引文上下文"),
                ("/merge", "三灯检查 -> AI 提案卡一键确认·留痕并合并"),
                ("/files", "查看当前分支（或 main）文件清单与内容"),
                ("/history", "查看 main 第一父链过账历史"),
            ],
        ),
        (
            "真源与模型",
            &[
                ("/plugins", "列出已加载专科插件、技能与只读真源"),
                ("/mcp [reload]", "查看已连接 MCP Server 与工具清单，或重新发现连接"),
                ("/source [list|add <路径> [别名]|rm <别名>]", "管理持久化多目录只读真源（source:<别名>/...）"),
                ("/model [status|probe|set]", "查看、实时探测 /models 或交互切换模型"),
            ],
        ),
        (
            "会话控制",
            &[
                ("/context", "查看上下文窗口、自动压缩阈值与缓存命中率"),
                ("/compact [指令]", "手动阶梯折叠压缩早期对话"),
                ("/clear  (别名 /reset)", "清空会话内存、新开会话并重载偏好与插件"),
                ("/resume [session_id]", "列出或恢复历史 JSONL 会话"),
                ("/thinking", "切换思考流展开/折叠（默认折叠）"),
                ("/help", "显示本帮助"),
                ("/exit  (别名 /quit)", "退出 Clinical-OS"),
            ],
        ),
    ];
    let col_width = groups
        .iter()
        .flat_map(|(_, items)| items.iter().map(|(cmd, _)| display_width(cmd)))
        .max()
        .unwrap_or(40)
        + 2;

    println!("{}", p.bold("可用斜杠命令（输入 / 按 Tab 自动补全；行尾 `\\` 可多行续写）："));
    for (title, items) in groups {
        println!("  {}", p.bold(title));
        for (cmd, desc) in *items {
            let padded = pad_right_display_width(cmd, col_width);
            println!("    {}{}", p.cyan(&padded), p.dim(desc));
        }
    }
}

async fn handle_mcp_cmd(rest: &str, state: &ReplState) {
    let sub = rest.trim();
    if sub.eq_ignore_ascii_case("reload") {
        state.engine.reload_mcp().await;
        let summary = state.engine.mcp_summary();
        println!("{}", render_mcp_summary(&summary, &state.palette));
        println!(
            "{}",
            state.palette.yellow(
                "MCP 工具表已重新发现连接；当前会话保持旧工具快照，请运行 /clear 或新开会话启用新工具集。"
            )
        );
    } else if sub.is_empty() {
        if !state.engine.mcp_summary().initialized {
            state.engine.ensure_mcp_initialized().await;
        }
        let summary = state.engine.mcp_summary();
        println!("{}", render_mcp_summary(&summary, &state.palette));
    } else {
        println!("{}", state.palette.yellow("用法: /mcp 或 /mcp reload"));
    }
}

fn split_first_arg_and_rest(raw: &str) -> Result<(String, Option<String>), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("参数不能为空".to_string());
    }
    let first_char = trimmed.chars().next().unwrap();
    if first_char == '"' || first_char == '\'' {
        let rest_after_open = &trimmed[first_char.len_utf8()..];
        let Some(close_idx) = rest_after_open.find(first_char) else {
            return Err("引号未闭合".to_string());
        };
        let first = rest_after_open[..close_idx].trim().to_string();
        if first.is_empty() {
            return Err("首参数不能为空".to_string());
        }
        let tail = rest_after_open[close_idx + first_char.len_utf8()..].trim();
        let second = (!tail.is_empty()).then(|| tail.to_string());
        Ok((first, second))
    } else if let Some((first, tail)) = trimmed.split_once(char::is_whitespace) {
        let second = tail.trim();
        Ok((
            first.to_string(),
            (!second.is_empty()).then(|| second.to_string()),
        ))
    } else {
        Ok((trimmed.to_string(), None))
    }
}

fn parse_source_add_args(raw: &str) -> Result<(PathBuf, Option<String>), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("用法: /source add <本机目录路径> [别名]".to_string());
    }
    if trimmed.starts_with('"') || trimmed.starts_with('\'') {
        let (path_str, alias) = split_first_arg_and_rest(trimmed)?;
        return Ok((PathBuf::from(path_str), alias));
    }
    if Path::new(trimmed).is_dir() {
        return Ok((PathBuf::from(trimmed), None));
    }
    if let Some((left, right)) = trimmed.rsplit_once(char::is_whitespace) {
        let left_t = left.trim();
        let right_t = right.trim();
        if !left_t.is_empty() && !right_t.is_empty() && Path::new(left_t).is_dir() {
            return Ok((PathBuf::from(left_t), Some(right_t.to_string())));
        }
    }
    let (path_str, alias) = split_first_arg_and_rest(trimmed)?;
    Ok((PathBuf::from(path_str), alias))
}

fn handle_case_cmd(rest: &str, state: &mut ReplState) {
    let mut parts = rest.splitn(2, char::is_whitespace);
    let sub = parts.next().unwrap_or("").trim();
    let arg = parts.next().map(str::trim).unwrap_or("");

    match sub {
        "" | "list" => match state.engine.list_cases() {
            Ok(cases) => println!("{}", render_cases_list(&cases, true, &state.palette)),
            Err(err) => println!("{}", state.palette.red(&format!("错误: {err}"))),
        },
        "new" => {
            if arg.is_empty() {
                println!(
                    "{}",
                    state
                        .palette
                        .yellow("用法: /case new <病例名称> [分支名]")
                );
                return;
            }
            let (case_name, init_branch) = match split_first_arg_and_rest(arg) {
                Ok(pair) => pair,
                Err(err) => {
                    println!("{}", state.palette.red(&format!("参数格式错误: {err}")));
                    return;
                }
            };
            match state.engine.create_case(&case_name) {
                Ok(c) => {
                    state.active_case_id = Some(c.case_id.clone());
                    state.active_case_name = Some(c.name.clone());
                    state.active_branch = None;
                    state.mint_new_session();

                    let branch_to_create = match init_branch {
                        Some(b) => b,
                        None => match state.engine.find_case_repo(&c.case_id) {
                            Ok((_, repo)) => repo.next_default_visit_branch_name(),
                            Err(_) => format!("visit-{}", chrono::Local::now().format("%Y%m%d")),
                        },
                    };
                    match state.engine.create_branch(&c.case_id, &branch_to_create) {
                        Ok(b) => {
                            state.active_branch = Some(b.name.clone());
                            println!(
                                "{} 已新建病例「{}」 ({}) 并切入工作分支 {}，新开会话 {}",
                                state.palette.green("✔"),
                                state.palette.bold(&c.name),
                                short_oid(&c.case_id),
                                state.palette.cyan(&b.name),
                                state.session_id
                            );
                        }
                        Err(err) => {
                            println!(
                                "{} 已新建病例「{}」 ({}) [main 只读态]，新开会话 {}（创建工作分支 `{}` 失败: {}）",
                                state.palette.yellow("!"),
                                state.palette.bold(&c.name),
                                short_oid(&c.case_id),
                                state.session_id,
                                branch_to_create,
                                err
                            );
                        }
                    }
                }
                Err(err) => println!("{}", state.palette.red(&format!("错误: {err}"))),
            }
        }
        "use" => {
            if arg.is_empty() {
                println!(
                    "{}",
                    state
                        .palette
                        .yellow("用法: /case use <case_id 或 8位前缀> [分支名]")
                );
                return;
            }
            let (case_target, branch_opt) = match split_first_arg_and_rest(arg) {
                Ok(pair) => pair,
                Err(err) => {
                    println!("{}", state.palette.red(&format!("参数格式错误: {err}")));
                    return;
                }
            };
            match state.engine.find_case_repo(&case_target) {
                Ok((name, repo)) => {
                    let cid = repo.case_id().to_string();
                    let branches = repo.list_branches().unwrap_or_default();
                    let non_main: Vec<&str> = branches
                        .iter()
                        .filter(|b| !b.is_main)
                        .map(|b| b.name.as_str())
                        .collect();

                    state.active_case_id = Some(cid.clone());
                    state.active_case_name = Some(name.clone());
                    state.mint_new_session();

                    match branch_opt {
                        Some(ref b_arg) if b_arg == "main" => {
                            state.active_branch = Some("main".to_string());
                            println!(
                                "{} 已切换到病例「{}」 ({}) [main 只读态]，新开会话 {}",
                                state.palette.green("✔"),
                                state.palette.bold(&name),
                                short_oid(&cid),
                                state.session_id
                            );
                        }
                        Some(b_arg) => {
                            if branches.iter().any(|b| b.name == b_arg) {
                                state.active_branch = Some(b_arg.clone());
                                println!(
                                    "{} 已切换到病例「{}」 ({}) 工作分支 {}，新开会话 {}",
                                    state.palette.green("✔"),
                                    state.palette.bold(&name),
                                    short_oid(&cid),
                                    state.palette.cyan(&b_arg),
                                    state.session_id
                                );
                            } else {
                                state.active_branch = None;
                                println!(
                                    "{} 已切换到病例「{}」 ({}) [main 只读态]（未找到分支 `{}`，可用 `/branch new {}` 创建）",
                                    state.palette.yellow("!"),
                                    state.palette.bold(&name),
                                    short_oid(&cid),
                                    b_arg,
                                    b_arg
                                );
                            }
                        }
                        None if non_main.len() == 1 => {
                            let auto_branch = non_main[0].to_string();
                            state.active_branch = Some(auto_branch.clone());
                            println!(
                                "{} 已切换到病例「{}」 ({})，自动切入唯一未合并工作分支 {}，新开会话 {}",
                                state.palette.green("✔"),
                                state.palette.bold(&name),
                                short_oid(&cid),
                                state.palette.cyan(&auto_branch),
                                state.session_id
                            );
                        }
                        None => {
                            state.active_branch = None;
                            println!(
                                "{} 已切换到病例「{}」 ({}) [main 只读态]，新开会话 {}",
                                state.palette.green("✔"),
                                state.palette.bold(&name),
                                short_oid(&cid),
                                state.session_id
                            );
                            if non_main.len() > 1 {
                                println!(
                                    "  {}",
                                    state.palette.dim(&format!(
                                        "当前存在 {} 个工作分支（{}），可用 `/branch use <分支名>` 切入。",
                                        non_main.len(),
                                        non_main.join(", ")
                                    ))
                                );
                            }
                        }
                    }
                }
                Err(err) => println!("{}", state.palette.red(&format!("错误: {err}"))),
            }
        }
        "clear" => {
            state.active_case_id = None;
            state.active_case_name = None;
            state.active_branch = None;
            state.mint_new_session();
            println!(
                "{} 已退出病例上下文，回到 [纯问答] 模式，新开会话 {}。",
                state.palette.green("✔"),
                state.palette.bold(&state.session_id)
            );
        }
        _ => {
            println!(
                "{}",
                state
                    .palette
                    .yellow("用法: /case [list | new <名称> [分支名] | use <id或前缀> [分支名] | clear]")
            );
        }
    }
}

fn handle_branch_cmd(rest: &str, state: &mut ReplState) {
    let Some(case_id) = state.active_case_id.as_deref() else {
        println!(
            "{}",
            state.palette.yellow("当前未绑定病例，请先运行 `/case use <id>` 或 `/case new <名称>`。")
        );
        return;
    };
    let mut parts = rest.splitn(2, char::is_whitespace);
    let sub = parts.next().unwrap_or("").trim();
    let arg = parts.next().map(str::trim).unwrap_or("");

    match sub {
        "" | "list" => match state.engine.list_branches(case_id) {
            Ok(branches) => println!("{}", render_branches_list(&branches, &state.palette)),
            Err(err) => println!("{}", state.palette.red(&format!("错误: {err}"))),
        },
        "new" => {
            if arg.is_empty() {
                println!("{}", state.palette.yellow("用法: /branch new <分支名>"));
                return;
            }
            match state.engine.create_branch(case_id, arg) {
                Ok(b) => {
                    state.active_branch = Some(b.name.clone());
                    println!("{} 已创建并切换到工作分支 {}", state.palette.green("✔"), state.palette.bold(&b.name));
                }
                Err(err) => println!("{}", state.palette.red(&format!("错误: {err}"))),
            }
        }
        "use" => {
            if arg.is_empty() {
                println!("{}", state.palette.yellow("用法: /branch use <分支名>"));
                return;
            }
            if arg == "main" {
                state.active_branch = Some("main".to_string());
                println!(
                    "{} 已切换到 `main`（只读视图）。",
                    state.palette.green("✔")
                );
                return;
            }
            match state.engine.list_branches(case_id) {
                Ok(branches) if branches.iter().any(|b| b.name == arg) => {
                    state.active_branch = Some(arg.to_string());
                    println!("{} 已切换到工作分支 {}", state.palette.green("✔"), state.palette.bold(arg));
                }
                Ok(_) => println!(
                    "{}",
                    state.palette.red(&format!("未找到分支 `{arg}`，可用 `/branch new {arg}` 创建。"))
                ),
                Err(err) => println!("{}", state.palette.red(&format!("错误: {err}"))),
            }
        }
        "delete" => {
            if arg.is_empty() {
                println!("{}", state.palette.yellow("用法: /branch delete <分支名>"));
                return;
            }
            match state.engine.delete_branch(case_id, arg) {
                Ok(deleted) => {
                    if state.active_branch.as_deref() == Some(deleted.as_str()) {
                        state.active_branch = Some("main".to_string());
                        println!(
                            "{} 已删除当前工作分支 {}，已退回 `main`（只读视图）。",
                            state.palette.green("✔"),
                            state.palette.bold(&deleted)
                        );
                    } else {
                        println!(
                            "{} 已删除工作分支 {}。",
                            state.palette.green("✔"),
                            state.palette.bold(&deleted)
                        );
                    }
                }
                Err(err) => println!("{}", state.palette.red(&format!("错误: {err}"))),
            }
        }
        _ => {
            println!(
                "{}",
                state.palette.yellow("用法: /branch [list | new <名称> | use <名称> | delete <名称>]")
            );
        }
    }
}

fn handle_files_cmd(state: &ReplState) {
    let Some(case_id) = state.active_case_id.as_deref() else {
        println!("{}", state.palette.yellow("当前未绑定病例。"));
        return;
    };
    let target = state.active_branch.as_deref().unwrap_or("main");
    match state.engine.get_branch_files(case_id, target) {
        Ok(snap) => println!("{}", render_branch_files(&snap, &state.palette)),
        Err(err) => println!("{}", state.palette.red(&format!("错误: {err}"))),
    }
}

fn handle_history_cmd(state: &ReplState) {
    let Some(case_id) = state.active_case_id.as_deref() else {
        println!("{}", state.palette.yellow("当前未绑定病例。"));
        return;
    };
    match state.engine.main_history(case_id, 20) {
        Ok(hist) => println!("{}", render_main_history(&hist, &state.palette)),
        Err(err) => println!("{}", state.palette.red(&format!("错误: {err}"))),
    }
}

fn handle_review_cmd(state: &ReplState) {
    let Some(case_id) = state.active_case_id.as_deref() else {
        println!("{}", state.palette.yellow("当前未绑定病例。"));
        return;
    };
    let Some(branch) = state
        .active_branch
        .as_deref()
        .filter(|b| *b != "main")
    else {
        println!(
            "{}",
            state.palette.yellow("请先切换到非 `main` 的工作分支后再执行 `/review`。")
        );
        return;
    };
    match state.engine.preview_branch(case_id, branch, true) {
        Ok(preview) => println!("{}", render_branch_preview(&preview, &state.palette)),
        Err(err) => println!("{}", state.palette.red(&format!("错误: {err}"))),
    }
}

fn prompt_with_default(
    rl: &mut Editor<SlashHelper, DefaultHistory>,
    label: &str,
    default: &str,
) -> Option<String> {
    match rl.readline_with_initial(label, (default, "")) {
        Ok(val) => Some(val.trim().to_string()),
        Err(ReadlineError::Interrupted | ReadlineError::Eof) => None,
        Err(_) => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MergeProposalForm {
    pub kind: ClinicalKind,
    pub occurred_at: String,
    pub corrects_commit: Option<String>,
    pub subject: String,
    pub body: Option<String>,
    pub confirmed_by: String,
    pub delete_branch: bool,
}

impl MergeProposalForm {
    pub fn from_preview(preview: &crate::engine::BranchPreview) -> Self {
        let draft = preview.proposal_draft.as_ref();
        Self {
            kind: draft.map(|d| d.kind).unwrap_or(ClinicalKind::Visit),
            occurred_at: draft
                .map(|d| d.occurred_at.clone())
                .unwrap_or_else(|| preview.default_occurred_at.clone()),
            corrects_commit: draft.and_then(|d| d.corrects_commit.clone()),
            subject: draft.map(|d| d.summary.clone()).unwrap_or_default(),
            body: None,
            confirmed_by: preview.default_confirmed_by.clone(),
            delete_branch: true,
        }
    }

    pub fn can_one_key_confirm(&self) -> bool {
        if self.subject.trim().is_empty() {
            return false;
        }
        if self.kind == ClinicalKind::Correction
            && self
                .corrects_commit
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
        {
            return false;
        }
        true
    }
}

pub(crate) fn render_merge_proposal_card(form: &MergeProposalForm, p: &AnsiPalette) -> String {
    let mut lines = Vec::new();
    lines.push(p.bold("┌─ AI 预填过账提案卡 ─────────────────────────────"));
    lines.push(format!("│  过账类型:   {}", p.cyan(form.kind.as_str())));
    lines.push(format!("│  业务时间:   {}", form.occurred_at));
    let subj_disp = if form.subject.trim().is_empty() {
        p.yellow("(待填写)")
    } else {
        form.subject.clone()
    };
    lines.push(format!("│  过账摘要:   {subj_disp}"));
    if form.kind == ClinicalKind::Correction {
        let cc_disp = form
            .corrects_commit
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| short_oid(s).to_string())
            .unwrap_or_else(|| "(待填写)".to_string());
        lines.push(format!("│  冲正目标:   {}", p.yellow(&cc_disp)));
    }
    if let Some(b) = form.body.as_deref().filter(|s| !s.trim().is_empty()) {
        lines.push(format!("│  补充说明:   {b}"));
    }
    lines.push(format!("│  确认·留痕人: {}", form.confirmed_by));
    lines.push(format!(
        "│  分支收尾:   {}",
        if form.delete_branch {
            "合并后删除工作分支"
        } else {
            "保留工作分支"
        }
    ));
    lines.push(p.bold("└──────────────────────────────────────────────────"));
    lines.join("\n")
}

fn edit_merge_proposal_fields(
    form: &mut MergeProposalForm,
    preview: &crate::engine::BranchPreview,
    rl: &mut Editor<SlashHelper, DefaultHistory>,
    p: &AnsiPalette,
) -> bool {
    let Some(kind_raw) = prompt_with_default(
        rl,
        "过账类型 (visit | estimate-change | correction): ",
        form.kind.as_str(),
    ) else {
        println!("{}", p.dim("已取消。"));
        return false;
    };
    let kind: ClinicalKind = match kind_raw.parse() {
        Ok(k) => k,
        Err(err) => {
            println!("{}", p.red(&format!("{err}")));
            return false;
        }
    };
    form.kind = kind;

    form.corrects_commit = if kind == ClinicalKind::Correction {
        println!("{}", p.bold("最近 main 过账记录（供选择被冲正提交）："));
        for item in preview.main_history.iter().take(10) {
            println!(
                "  {}  {}",
                p.cyan(short_oid(&item.commit_oid)),
                item.subject
            );
        }
        let default_cc = form.corrects_commit.as_deref().unwrap_or("");
        let Some(cc_raw) = prompt_with_default(
            rl,
            "被冲正提交 OID (可输入 8 位前缀或完整 SHA): ",
            default_cc,
        ) else {
            println!("{}", p.dim("已取消。"));
            return false;
        };
        if cc_raw.is_empty() {
            println!("{}", p.red("correction 红字冲正必须填写 Corrects-Commit。"));
            return false;
        }
        let matched: Vec<&str> = preview
            .main_history
            .iter()
            .filter(|h| h.commit_oid.starts_with(&cc_raw))
            .map(|h| h.commit_oid.as_str())
            .collect();
        let resolved = if matched.len() == 1 {
            matched[0].to_string()
        } else {
            cc_raw
        };
        Some(resolved)
    } else {
        None
    };

    let Some(occurred_at) =
        prompt_with_default(rl, "业务发生时间 (Occurred-At): ", &form.occurred_at)
    else {
        println!("{}", p.dim("已取消。"));
        return false;
    };
    form.occurred_at = occurred_at;

    let Some(subject) = prompt_with_default(rl, "过账摘要 (Subject): ", &form.subject) else {
        println!("{}", p.dim("已取消。"));
        return false;
    };
    if subject.is_empty() {
        println!("{}", p.red("过账摘要不能为空。"));
        return false;
    }
    form.subject = subject;

    let Some(confirmed_by) =
        prompt_with_default(rl, "确认·留痕人 (Confirmed-By): ", &form.confirmed_by)
    else {
        println!("{}", p.dim("已取消。"));
        return false;
    };
    form.confirmed_by = confirmed_by;

    form.body = prompt_with_default(
        rl,
        "补充说明/冲正理由 (Body，可选，回车跳过): ",
        form.body.as_deref().unwrap_or(""),
    )
    .and_then(|s| (!s.trim().is_empty()).then(|| s.trim().to_string()));

    let keep_default = if form.delete_branch { "N" } else { "y" };
    let keep_raw = prompt_with_default(
        rl,
        "合并后保留工作分支？[y/N] (默认删除已合分支): ",
        keep_default,
    )
    .unwrap_or_else(|| keep_default.to_string());
    form.delete_branch = !matches!(keep_raw.trim().to_ascii_lowercase().as_str(), "y" | "yes");
    true
}

fn handle_merge_cmd(state: &mut ReplState, rl: &mut Editor<SlashHelper, DefaultHistory>) {
    let Some(case_id) = state.active_case_id.clone() else {
        println!("{}", state.palette.yellow("当前未绑定病例。"));
        return;
    };
    let Some(branch) = state
        .active_branch
        .clone()
        .filter(|b| b != "main")
    else {
        println!(
            "{}",
            state.palette.yellow("请先切换到非 `main` 的工作分支后再执行 `/merge`。")
        );
        return;
    };

    let preview = match state.engine.preview_branch(&case_id, &branch, true) {
        Ok(p) => p,
        Err(err) => {
            println!("{}", state.palette.red(&format!("审阅预览失败: {err}")));
            return;
        }
    };
    println!("{}", render_branch_preview(&preview, &state.palette));

    if preview.preview.has_conflicts {
        println!(
            "{}",
            state.palette.red("存在合并冲突，请先在工作分支解决后再合并。")
        );
        return;
    }

    let mut ack_unverified = false;
    if let Some(rep) = preview.report.as_ref() {
        if rep.overall_status == CheckStatus::Fail {
            println!(
                "{}",
                state.palette.red("🔴 FAIL 红灯硬阻断：存在确定性校验错误，禁止合入 main。请回工作分支修正重验。")
            );
            return;
        }
        if rep.overall_status == CheckStatus::Unverified && !rep.is_no_checks() {
            let confirm = match rl.readline(&state.palette.yellow(
                "🟡 检测到黄灯 UNVERIFIED 校验项，输入 `yes` 确认知情强合（其余取消）: ",
            )) {
                Ok(v) => v,
                Err(_) => return,
            };
            if confirm.trim() != "yes" {
                println!("{}", state.palette.dim("已取消「确认·留痕并合并」。"));
                return;
            }
            ack_unverified = true;
        }
    }

    let mut form = MergeProposalForm::from_preview(&preview);
    println!("\n{}", render_merge_proposal_card(&form, &state.palette));

    if form.can_one_key_confirm() {
        let choice = match rl.readline(&state.palette.bold(
            "[Enter] 确认·留痕并合并 · [e] 编辑字段 · [n] 取消: ",
        )) {
            Ok(v) => v.trim().to_ascii_lowercase(),
            Err(_) => {
                println!("{}", state.palette.dim("已取消。"));
                return;
            }
        };
        match choice.as_str() {
            "" => {}
            "e" | "edit" => {
                if !edit_merge_proposal_fields(&mut form, &preview, rl, &state.palette) {
                    return;
                }
            }
            _ => {
                println!("{}", state.palette.dim("已取消「确认·留痕并合并」。"));
                return;
            }
        }
    } else {
        println!(
            "{}",
            state.palette.dim("预填提案缺少必填项，请补充确认以下字段：")
        );
        if !edit_merge_proposal_fields(&mut form, &preview, rl, &state.palette) {
            return;
        }
    }

    let input = MergeBranchInput {
        expected_branch_head: preview.preview.branch_head,
        expected_main_head: preview.preview.main_head,
        kind: form.kind.as_str().to_string(),
        occurred_at: form.occurred_at,
        corrects_commit: form.corrects_commit,
        subject: form.subject,
        body: form.body,
        confirmed_by: Some(form.confirmed_by),
        session_ref: Some(state.session_id.clone()),
        acknowledge_unverified: ack_unverified,
        delete_branch: form.delete_branch,
    };

    match state
        .engine
        .confirm_and_merge_branch(&case_id, &branch, input)
    {
        Ok(outcome) => {
            println!("{}", render_merge_outcome(&outcome, &state.palette));
            if outcome.branch_deleted {
                state.active_branch = Some("main".to_string());
            }
        }
        Err(err) => println!("{}", state.palette.red(&format!("合并失败: {err}"))),
    }
}

fn handle_context_cmd(state: &ReplState) {
    let info = state.engine.session_context_info(
        state.active_case_id.as_deref(),
        state.active_branch.as_deref(),
        Some(&state.session_id),
    );
    let p = &state.palette;
    println!("{}", p.bold("当前会话上下文状态："));
    println!("  session_id: {}", p.cyan(&info.session_id));
    match info.context_window_tokens {
        Some(win) => println!(
            "  上下文窗口: {} tokens (自动压缩软限 {}%)",
            format_token_count(win),
            info.auto_compact_percent
        ),
        None => println!(
            "  上下文窗口: 未知 (自动压缩已暂停；可通过 /model probe 探测)"
        ),
    }
    println!(
        "  工作记忆消息数: {}  ·  压缩 epoch: {}",
        info.message_count, info.compaction_epoch
    );
    if let Some(usage) = info.last_usage.as_ref() {
        let used = effective_context_tokens(usage).unwrap_or(0);
        let pct_suffix = info
            .context_window_tokens
            .map(|w| format!(" ({}%)", used.saturating_mul(100) / w.max(1)))
            .unwrap_or_default();
        let cache = match usage.cache_read_tokens {
            Some(cr) if used > 0 => format!("{}%", cr.min(used).saturating_mul(100) / used),
            _ => "-".to_string(),
        };
        println!(
            "  最近轮次用量: {}{}  ·  Cache 命中率: {}",
            format_token_count(used),
            pct_suffix,
            cache
        );
    } else {
        println!("  最近轮次用量: 暂无");
    }
    println!(
        "  CLINICIAN.md: {} ({})",
        if info.clinician_instructions_loaded {
            p.green("已加载")
        } else {
            p.dim("未加载/未创建")
        },
        info.clinician_instructions_path
            .as_deref()
            .unwrap_or("-")
    );
    println!(
        "  专科插件 ({}) / 只读真源文件 ({})",
        info.plugins.len(),
        info.source_file_count
    );
    for pl in &info.plugins {
        println!(
            "    - {} (skills: {})",
            p.bold(&pl.name),
            pl.skills.join(", ")
        );
    }
}

async fn handle_compact_cmd(rest: &str, state: &ReplState) {
    let instruction = if rest.is_empty() { None } else { Some(rest) };
    match state
        .engine
        .compact_session(
            state.active_case_id.as_deref(),
            state.active_branch.as_deref(),
            Some(&state.session_id),
            instruction,
        )
        .await
    {
        Ok(res) if res.compacted => {
            println!(
                "{} 已压缩上下文（epoch={}）：折叠 {} 条，保留 {} 条。",
                state.palette.green("✔"),
                res.epoch,
                res.folded_messages,
                res.kept_messages
            );
        }
        Ok(res) => {
            println!(
                "{}",
                state.palette.dim(
                    res.message
                        .as_deref()
                        .unwrap_or("当前对话较短，无需压缩。")
                )
            );
        }
        Err(err) => println!("{}", state.palette.red(&format!("压缩失败: {err}"))),
    }
}

fn handle_resume_cmd(rest: &str, state: &mut ReplState) {
    if rest.is_empty() {
        match state.engine.list_sessions(state.active_case_id.as_deref(), state.active_branch.as_deref()) {
            Ok(list) if list.is_empty() => {
                println!("{}", state.palette.dim("当前桶暂无已保存的 JSONL 会话。"));
            }
            Ok(list) => {
                println!("{}", state.palette.bold("可恢复的历史会话（`/resume <session_id>`）："));
                for sid in list {
                    let mark = if sid == state.session_id {
                        state.palette.green(" (当前)")
                    } else {
                        String::new()
                    };
                    println!("  {}{}", state.palette.cyan(&sid), mark);
                }
            }
            Err(err) => println!("{}", state.palette.red(&format!("错误: {err}"))),
        }
        return;
    }

    match state
        .engine
        .restore_session(state.active_case_id.as_deref(), state.active_branch.as_deref(), rest)
    {
        Ok(res) => {
            state.session_id = res.session_id.clone();
            println!(
                "{} 已恢复会话 {}（共 {} 条日志记录）。",
                state.palette.green("✔"),
                state.palette.bold(&res.session_id),
                res.loaded.records.len()
            );
        }
        Err(err) => println!("{}", state.palette.red(&format!("恢复会话失败: {err}"))),
    }
}

fn handle_source_cmd(rest: &str, state: &ReplState) {
    let mut parts = rest.splitn(2, char::is_whitespace);
    let sub = parts.next().unwrap_or("").trim();
    let arg = parts.next().map(str::trim).unwrap_or("");
    let p = &state.palette;

    match sub {
        "" | "list" => {
            let overview = state.engine.list_source_mounts();
            println!("{}", p.bold("已挂载只读真源目录："));
            if overview.saved_mounts.is_empty()
                && overview.primary.is_none()
                && overview.plugin_mounts.is_empty()
            {
                println!(
                    "  {}",
                    p.dim("暂无挂载真源（可用 `/source add <本机目录路径> [别名]` 添加并持久化）。")
                );
                return;
            }
            if !overview.saved_mounts.is_empty() {
                println!("  {}", p.bold("持久化命名真源 (config.json):"));
                for m in &overview.saved_mounts {
                    let status = if m.available {
                        p.green(&format!("可用 · {} 文件", m.file_count))
                    } else {
                        p.red(&format!(
                            "失效: {}",
                            m.error.as_deref().unwrap_or("路径不可访问")
                        ))
                    };
                    println!(
                        "    {}  {}  [{}]  {}",
                        p.cyan(&format!("source:{}/", m.alias)),
                        p.dim(&m.path),
                        status,
                        ""
                    );
                }
            }
            if let Some(primary) = &overview.primary {
                println!(
                    "  {}  {}  [{}]",
                    p.cyan("--source-dir:"),
                    p.dim(&primary.path),
                    if primary.available {
                        p.green(&format!("可用 · {} 文件", primary.file_count))
                    } else {
                        p.red("不可用")
                    }
                );
            }
            if !overview.plugin_mounts.is_empty() {
                println!("  {}", p.bold("插件真源:"));
                for m in &overview.plugin_mounts {
                    println!(
                        "    {}  {}  [{}]",
                        p.cyan(&format!("plugin:{}/", m.alias)),
                        p.dim(&m.path),
                        p.green(&format!("{} 文件", m.file_count))
                    );
                }
            }
        }
        "add" => {
            let (path, alias) = match parse_source_add_args(arg) {
                Ok(parsed) => parsed,
                Err(msg) => {
                    println!("{}", p.yellow(&msg));
                    return;
                }
            };
            match state.engine.add_source_mount(&path, alias.as_deref()) {
                Ok(entry) => {
                    println!(
                        "{} 已挂载并持久化只读真源 {}（{} 个文本文件）：{}\n  {}",
                        p.green("✔"),
                        p.cyan(&format!("source:{}/", entry.alias)),
                        entry.file_count,
                        p.dim(&entry.path),
                        p.dim("已持久化，下一轮对话即生效（新插件需 `/clear` 刷新静态前缀）。")
                    );
                }
                Err(err) => println!("{}", p.red(&format!("挂载真源失败: {err}"))),
            }
        }
        "rm" | "remove" => {
            if arg.is_empty() {
                println!("{}", p.yellow("用法: /source rm <别名>"));
                return;
            }
            match state.engine.remove_source_mount(arg) {
                Ok(removed) => {
                    println!(
                        "{} 已移除真源挂载 `{}`（原路径 {}），已更新 config.json。\n  {}",
                        p.green("✔"),
                        arg,
                        p.dim(&removed),
                        p.dim("已持久化，下一轮对话即生效（新插件需 `/clear` 刷新静态前缀）。")
                    );
                }
                Err(err) => println!("{}", p.red(&format!("移除失败: {err}"))),
            }
        }
        _ => {
            println!(
                "{}",
                p.yellow("用法: /source [list | add <路径> [别名] | rm <别名>]")
            );
        }
    }
}

fn format_model_line(m: &ModelMetadata) -> String {
    let win = m
        .context_window
        .map(format_token_count)
        .unwrap_or_else(|| "未知窗口".to_string());
    let mods = if m.input_modalities.is_empty() {
        "text".to_string()
    } else {
        m.input_modalities.join(", ")
    };
    match m.display_name.as_deref() {
        Some(disp) if disp != m.id => format!("{}  ({disp} · {win} · {mods})", m.id),
        _ => format!("{}  ({win} · {mods})", m.id),
    }
}

/// CLI 唯一薄交互 picker：只负责终端展示模型列表与读取用户选择；探测、元数据
/// 应用与持久化一律经引擎 `probe_and_apply_provider_config` 单一入口。
fn pick_model_from_probe(
    rl: &mut Editor<SlashHelper, DefaultHistory>,
    p: &AnsiPalette,
    probe: &crate::provider::models_probe::ProviderProbeResult,
    preferred_model: &str,
    empty_default: &str,
) -> ModelChoice {
    if probe.reachable && !probe.models.is_empty() {
        let shown = probe.models.len().min(20);
        println!("{}", p.bold(&format!("探测到 {} 个可用模型：", probe.models.len())));
        for (idx, m) in probe.models.iter().take(shown).enumerate() {
            println!("  {:>2}) {}", idx + 1, format_model_line(m));
        }
        if probe.models.len() > shown {
            let omitted = probe.models.len() - shown;
            println!("  {}", p.dim(&format!("… 其余 {omitted} 个已省略，可直接输入模型 ID")));
        }
        let default_pick = probe
            .models
            .iter()
            .position(|m| m.id == preferred_model)
            .map(|i| (i + 1).to_string())
            .unwrap_or_else(|| {
                if preferred_model.is_empty() { empty_default.to_string() } else { preferred_model.to_string() }
            });
        let Some(raw) = prompt_with_default(rl, "选择模型编号或直接输入模型 ID（回车跳过）: ", &default_pick) else {
            return ModelChoice::Skip;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return ModelChoice::Skip;
        }
        if let Ok(num) = trimmed.parse::<usize>() {
            if (1..=probe.models.len()).contains(&num) {
                return ModelChoice::Pick(probe.models[num - 1].id.clone());
            }
        }
        return ModelChoice::Pick(trimmed.to_string());
    }
    if let Some(err) = probe.error.as_deref() {
        println!("{}", p.yellow(&format!("探测 /models 未成功（{err}），转为手动输入。")));
    }
    let manual = prompt_with_default(rl, "model ID（回车跳过）: ", preferred_model).unwrap_or_default();
    let trimmed = manual.trim();
    if trimmed.is_empty() { ModelChoice::Skip } else { ModelChoice::Pick(trimmed.to_string()) }
}

/// 壳层唯一的交互式 provider 配置收集：只读终端输入，不做探测、应用或持久化。
fn prompt_provider_setup(
    rl: &mut Editor<SlashHelper, DefaultHistory>,
    base: &UpdateProviderConfigInput,
) -> Option<ProviderModelSetupInput> {
    let raw = prompt_with_default(
        rl,
        "provider (openai-chat | openai-responses | anthropic-messages | mock；1/2/3 可简写): ",
        base.provider.as_str(),
    )?;
    let provider = parse_provider_kind(&raw)?;
    let same = provider == base.provider;
    let default_url = if same && !base.base_url.is_empty() {
        base.base_url.clone()
    } else {
        provider.default_base_url().to_string()
    };
    let base_url = prompt_with_default(rl, "base_url: ", &default_url)?;
    let default_env = if same {
        base.api_key_env.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| provider.default_api_key_env().to_string())
    } else {
        provider.default_api_key_env().to_string()
    };
    let api_key_env = prompt_with_default(rl, "api_key_env: ", &default_env)?;
    let key_in = prompt_with_default(rl, "api_key (留空读环境变量；建议优先使用 .env / 环境变量): ", "")?;
    let model = if same && !base.model.is_empty() {
        base.model.clone()
    } else {
        crate::config::default_model_for_provider(provider).to_string()
    };
    let update = UpdateProviderConfigInput {
        provider,
        base_url,
        model,
        model_display_name: if same { base.model_display_name.clone() } else { None },
        api_key_env: Some(api_key_env),
        api_key: (!key_in.is_empty()).then_some(key_in),
        context_window_tokens: if same { base.context_window_tokens } else { None },
        max_tokens: base.max_tokens,
        auto_compact_percent: base.auto_compact_percent,
        input_modalities: if same { base.input_modalities.clone() } else { Vec::new() },
    };
    Some(ProviderModelSetupInput { update, apply_probe_context_window: true })
}

async fn probe_and_apply_with_picker(
    engine: &ClinicalEngine,
    rl: &mut Editor<SlashHelper, DefaultHistory>,
    p: &AnsiPalette,
    setup: ProviderModelSetupInput,
    preferred_model: &str,
    empty_default: &str,
) -> Result<ProviderModelSetupOutcome, crate::engine::EngineError> {
    let base = setup.update.base_url.trim_end_matches('/');
    println!("{}", p.dim(&format!("正在探测 {base}/models ...")));
    engine
        .probe_and_apply_provider_config(setup, |probe| {
            pick_model_from_probe(rl, p, probe, preferred_model, empty_default)
        })
        .await
}

fn print_switched_config(p: &AnsiPalette, view: &ProviderConfigView) {
    println!(
        "{} 已热切换并保存模型配置: {} / {} (窗口={}, persisted={})",
        p.green("✔"),
        view.provider,
        p.bold(&view.model),
        view.context_window_tokens
            .map(format_token_count)
            .unwrap_or_else(|| "未知".to_string()),
        view.persisted
    );
}

/// REPL 启动期模型准备：未配置时走一次引导，环境变量自动识别时探测/选模型。
/// 提示只收集输入；探测、应用与持久化全部委托引擎单一入口。
pub async fn run_startup_model_setup(
    state: &mut ReplState,
    rl: &mut Editor<SlashHelper, DefaultHistory>,
) {
    let cfg = state.engine.current_config();
    let p = state.palette;
    let cur = state.engine.get_provider_config_view();
    let (setup, preferred_model, empty_default) = match cfg.config_source {
        ConfigSource::AutoDetectedEnv if !cur.model.trim().is_empty() => {
            let outcome = state
                .engine
                .probe_and_apply_provider_config(
                    ProviderModelSetupInput {
                        update: cur.update_input(),
                        apply_probe_context_window: true,
                    },
                    |probe| {
                        if probe.matched_model.is_some() {
                            ModelChoice::Auto
                        } else {
                            ModelChoice::Skip
                        }
                    },
                )
                .await;
            match outcome {
                Ok(outcome) if outcome.applied.is_some() => state.startup_key_hint = None,
                Ok(outcome) => {
                    if let Some(err) = outcome.probe.error.as_deref() {
                        println!(
                            "{}",
                            p.dim(&format!(
                                "提示: 首次探测 /models 未完成（{err}），上下文窗口暂为未知。"
                            ))
                        );
                    }
                }
                Err(err) => println!("{}", p.yellow(&format!("保存模型配置失败: {err}"))),
            }
            return;
        }
        ConfigSource::AutoDetectedEnv => {
            println!(
                "{}",
                p.cyan(&format!(
                    "已从环境变量识别 {}，请选定要使用的模型：",
                    cur.api_key_env
                ))
            );
            (
                ProviderModelSetupInput {
                    update: cur.update_input(),
                    apply_probe_context_window: true,
                },
                String::new(),
                "1".to_string(),
            )
        }
        ConfigSource::Unconfigured => {
            println!(
                "{}",
                p.bold("欢迎使用 Clinical-OS！检测到尚未配置模型（任一步留空回车或 Ctrl+C 可跳过直接进入本地账本）：")
            );
            let base = UpdateProviderConfigInput {
                provider: ProviderKind::OpenAiChat,
                base_url: ProviderKind::OpenAiChat.default_base_url().to_string(),
                model: crate::config::default_model_for_provider(ProviderKind::OpenAiChat)
                    .to_string(),
                model_display_name: None,
                api_key_env: Some(ProviderKind::OpenAiChat.default_api_key_env().to_string()),
                api_key: None,
                context_window_tokens: None,
                max_tokens: cfg.max_tokens,
                auto_compact_percent: cfg.auto_compact_percent,
                input_modalities: Vec::new(),
            };
            let Some(setup) = prompt_provider_setup(rl, &base) else {
                return;
            };
            let env_name = setup.update.api_key_env.clone().unwrap_or_default();
            let has_key = setup.update.api_key.is_some()
                || resolve_api_key_with_data_dir(&env_name, cfg.data_dir.as_deref()).is_some();
            if !has_key && !crate::config::is_loopback_url(&setup.update.base_url) {
                println!(
                    "{}",
                    p.dim("已跳过模型配置，稍后可随时运行 `/model set` 配置。")
                );
                return;
            }
            let preferred_model = setup.update.model.clone();
            (setup, preferred_model, String::new())
        }
        _ => return,
    };

    match probe_and_apply_with_picker(
        &state.engine,
        rl,
        &p,
        setup,
        &preferred_model,
        &empty_default,
    )
    .await
    {
        Ok(outcome) => {
            let Some(view) = outcome.applied else {
                println!(
                    "{}",
                    p.dim("已跳过模型配置，稍后可随时运行 `/model set` 配置。")
                );
                return;
            };
            state.startup_key_hint = None;
            if cfg.config_source == ConfigSource::Unconfigured {
                println!(
                    "{} 已配置并持久化至 config.json: {} / {}\n",
                    p.green("✔"),
                    view.provider,
                    p.bold(view.model_display_name.as_deref().unwrap_or(&view.model))
                );
            }
        }
        Err(err) => {
            let label = if cfg.config_source == ConfigSource::Unconfigured {
                "保存配置失败"
            } else {
                "保存模型配置失败"
            };
            println!("{}", p.red(&format!("{label}: {err}")));
        }
    }
}

async fn handle_model_cmd(
    rest: &str,
    state: &mut ReplState,
    rl: &mut Editor<SlashHelper, DefaultHistory>,
) {
    let sub = rest.split_whitespace().next().unwrap_or("");
    let p = state.palette;

    match sub {
        "" | "status" => {
            let v = state.engine.get_provider_config_view();
            println!("{}", p.bold("当前模型与 Provider 配置："));
            println!(
                "  provider:            {} ({})",
                v.provider,
                config_source_label(v.config_source)
            );
            println!("  base_url:            {}", v.base_url);
            let model_disp = match v.model_display_name.as_deref() {
                Some(dn) if dn != v.model => format!("{} ({dn})", v.model),
                _ => v.model.clone(),
            };
            println!("  model:               {}", model_disp);
            println!(
                "  api_key:             {} ({}, env={})",
                if v.has_api_key { "已配置" } else { "未配置" },
                api_key_source_label(v.api_key_source),
                v.api_key_env
            );
            let win_disp = v
                .context_window_tokens
                .map(|w| format!("{} ({w})", format_token_count(w)))
                .unwrap_or_else(|| "未知".to_string());
            if v.provider == ProviderKind::AnthropicMessages {
                println!(
                    "  context_window:      {} · max_tokens: {} · auto_compact: {}%",
                    win_disp, v.max_tokens, v.auto_compact_percent
                );
            } else {
                println!(
                    "  context_window:      {} · auto_compact: {}%",
                    win_disp, v.auto_compact_percent
                );
            }
            println!(
                "  input_modalities:    {}",
                if v.input_modalities.is_empty() {
                    "-".to_string()
                } else {
                    v.input_modalities.join(", ")
                }
            );
            if !v.model_profiles.is_empty() {
                println!(
                    "  model_profiles:      （只读展示；在 config.json 的 model_profiles 中配置）"
                );
                for mp in &v.model_profiles {
                    println!(
                        "    - {}: {} / {} (env={}, 密钥{})",
                        mp.name,
                        mp.provider,
                        mp.model,
                        mp.api_key_env,
                        if mp.key_ready { "已就绪" } else { "未配置" }
                    );
                }
            }
            println!(
                "  持久化状态:          {}",
                if v.persisted {
                    "已保存至 config.json"
                } else {
                    "未持久化（仅本次会话）"
                }
            );
            println!(
                "  {}",
                p.dim("提示: 运行 `/model probe` 探测列表，或 `/model set` 交互配置并选号。")
            );
        }
        "probe" => {
            let cur = state.engine.get_provider_config_view();
            if cur.base_url.trim().is_empty() {
                println!("{}", p.yellow("当前未设置 base_url，请先运行 `/model set`。"));
                return;
            }
            println!(
                "{}",
                p.dim(&format!(
                    "正在向 {}/models 发起实时探测 ...",
                    cur.base_url.trim_end_matches('/')
                ))
            );
            let setup = ProviderModelSetupInput {
                update: cur.update_input(),
                apply_probe_context_window: true,
            };
            let result = state
                .engine
                .probe_and_apply_provider_config(setup, |probe| {
                    if !probe.reachable {
                        println!(
                            "{}",
                            p.red(&format!(
                                "探测失败: {}",
                                probe.error.as_deref().unwrap_or("未知网络错误")
                            ))
                        );
                        return ModelChoice::Skip;
                    }
                    println!(
                        "{} 探测成功，共 {} 个模型：",
                        p.green("✔"),
                        probe.models.len()
                    );
                    for (idx, m) in probe.models.iter().take(30).enumerate() {
                        let mark = if m.id == cur.model { " *" } else { "" };
                        println!("  {:>2}) {}{}", idx + 1, format_model_line(m), p.green(mark));
                    }
                    if probe.matched_model.is_some() {
                        ModelChoice::Auto
                    } else {
                        ModelChoice::Skip
                    }
                })
                .await;
            match result {
                Ok(outcome) => {
                    if let Some(view) = outcome.applied {
                        state.startup_key_hint = None;
                        println!(
                            "{} 已同步模型 `{}` 元数据并持久化至 config.json（窗口 {}）",
                            p.green("✔"),
                            view.model,
                            view.context_window_tokens
                                .map(format_token_count)
                                .unwrap_or_else(|| "未知".to_string())
                        );
                    }
                }
                Err(err) => println!("{}", p.yellow(&format!("元数据同步失败: {err}"))),
            }
        }
        "set" => {
            let cur = state.engine.get_provider_config_view();
            let Some(setup) = prompt_provider_setup(rl, &cur.update_input()) else {
                return;
            };
            let preferred_model = setup.update.model.clone();
            match probe_and_apply_with_picker(&state.engine, rl, &p, setup, &preferred_model, "").await
            {
                Ok(outcome) => {
                    if let Some(view) = outcome.applied {
                        state.startup_key_hint = None;
                        print_switched_config(&p, &view);
                    }
                }
                Err(err) => println!("{}", p.red(&format!("更新配置失败: {err}"))),
            }
        }
        _ => {
            println!(
                "{}",
                p.yellow(
                    "用法: /model [status | probe | set]（推荐直接 `/model probe` 或无参 `/model set` 交互探测选号）"
                )
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_first_arg_and_rest_handles_quotes_and_branch_arg() {
        assert_eq!(
            split_first_arg_and_rest("张某门诊").unwrap(),
            ("张某门诊".to_string(), None)
        );
        assert_eq!(
            split_first_arg_and_rest("张某门诊 visit-01").unwrap(),
            ("张某门诊".to_string(), Some("visit-01".to_string()))
        );
        assert_eq!(
            split_first_arg_and_rest("\"张某 门诊\" visit-02").unwrap(),
            ("张某 门诊".to_string(), Some("visit-02".to_string()))
        );
        assert!(split_first_arg_and_rest("\"未闭合").is_err());
    }

    #[test]
    fn parse_source_add_args_supports_quoted_and_space_windows_paths() {
        let tmp = std::env::temp_dir().join(format!("cos_cmd_src_{}", uuid::Uuid::new_v4()));
        let spaced = tmp.join("my medical books");
        std::fs::create_dir_all(&spaced).unwrap();

        let quoted = format!("\"{}\" books", spaced.display());
        let (p1, a1) = parse_source_add_args(&quoted).unwrap();
        assert_eq!(p1, spaced);
        assert_eq!(a1.as_deref(), Some("books"));

        let unquoted_no_alias = spaced.display().to_string();
        let (p2, a2) = parse_source_add_args(&unquoted_no_alias).unwrap();
        assert_eq!(p2, spaced);
        assert_eq!(a2, None);

        let unquoted_with_alias = format!("{} tcm", spaced.display());
        let (p3, a3) = parse_source_add_args(&unquoted_with_alias).unwrap();
        assert_eq!(p3, spaced);
        assert_eq!(a3.as_deref(), Some("tcm"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn repl_branch_delete_returns_active_branch_to_explicit_main_and_keeps_non_active_binding() {
        use crate::config::{AppConfig, ColorMode};
        use crate::provider::mock::MockProvider;

        let tmp = std::env::temp_dir().join(format!("cos_cmd_branch_{}", uuid::Uuid::new_v4()));
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let engine = ClinicalEngine::new(
            AppConfig {
                data_dir: Some(data_dir),
                ..AppConfig::default()
            },
            Arc::new(MockProvider::new()),
        );
        let case = engine.create_case("REPL删除分支").unwrap();
        engine.create_branch(&case.case_id, "visit-delete").unwrap();
        engine.create_branch(&case.case_id, "visit-keep").unwrap();
        let mut state = ReplState {
            engine,
            session_id: "sess-repl".to_string(),
            active_case_id: Some(case.case_id.clone()),
            active_case_name: Some(case.name.clone()),
            active_branch: Some("visit-delete".to_string()),
            show_thinking: false,
            palette: AnsiPalette::for_stdout(ColorMode::Never),
            startup_key_hint: None,
        };

        handle_branch_cmd("delete visit-delete", &mut state);
        assert_eq!(state.active_branch.as_deref(), Some("main"));
        assert!(!state
            .engine
            .list_branches(&case.case_id)
            .unwrap()
            .iter()
            .any(|b| b.name == "visit-delete"));

        state.engine.create_branch(&case.case_id, "visit-other").unwrap();
        state.active_branch = Some("visit-keep".to_string());
        handle_branch_cmd("delete visit-other", &mut state);
        assert_eq!(state.active_branch.as_deref(), Some("visit-keep"));
        assert!(state
            .engine
            .list_branches(&case.case_id)
            .unwrap()
            .iter()
            .all(|b| b.name != "visit-other"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn merge_proposal_form_fast_path_vs_required_editing() {
        use crate::engine::BranchPreview;
        use crate::ledger::{MergePreview, MergeProposalDraft};

        let base_preview = BranchPreview {
            preview: MergePreview {
                branch_name: "visit-20261216".to_string(),
                branch_head: "aaaa".repeat(10),
                main_head: "bbbb".repeat(10),
                merge_base: "bbbb".repeat(10),
                has_conflicts: false,
                conflict_paths: Vec::new(),
                diffs: Vec::new(),
                verify_report: None,
            },
            report: None,
            proposal_draft: None,
            main_history: Vec::new(),
            default_confirmed_by: "clinician".to_string(),
            default_occurred_at: "2026-12-16".to_string(),
        };

        // Empty summary requires interactive editing
        let empty_form = MergeProposalForm::from_preview(&base_preview);
        assert!(!empty_form.can_one_key_confirm());

        // Prefilled visit proposal supports one-key [Enter] confirm
        let mut with_draft = base_preview.clone();
        with_draft.proposal_draft = Some(MergeProposalDraft {
            kind: ClinicalKind::Visit,
            occurred_at: "2026-12-16".to_string(),
            corrects_commit: None,
            summary: "颈椎病初诊记录".to_string(),
            declared_at_head: "aaaa".repeat(10),
            claims: Vec::new(),
            updated_at: "2026-12-16T10:00:00Z".to_string(),
        });
        let ready_form = MergeProposalForm::from_preview(&with_draft);
        assert!(ready_form.can_one_key_confirm());

        let p = AnsiPalette::for_stdout(crate::config::ColorMode::Never);
        let card = render_merge_proposal_card(&ready_form, &p);
        assert!(card.contains("AI 预填过账提案卡"));
        assert!(card.contains("颈椎病初诊记录"));
        assert!(card.contains("clinician"));

        // Correction without corrects_commit forces edit path even with non-empty summary
        let mut corr_missing = with_draft;
        corr_missing.proposal_draft.as_mut().unwrap().kind = ClinicalKind::Correction;
        let corr_form = MergeProposalForm::from_preview(&corr_missing);
        assert!(!corr_form.can_one_key_confirm());

        assert_eq!(config_source_label(ConfigSource::SavedConfig), "本地 config.json 已保存");
        assert!(!config_source_label(ConfigSource::AutoDetectedEnv).contains("AutoDetected"));
    }
}

fn config_source_label(src: ConfigSource) -> &'static str {
    match src {
        ConfigSource::Explicit => "命令行/环境变量显式指定",
        ConfigSource::SavedConfig => "本地 config.json 已保存",
        ConfigSource::AutoDetectedEnv => "环境变量自动识别",
        ConfigSource::Unconfigured => "未配置",
    }
}

fn api_key_source_label(src: &str) -> &str {
    match src {
        "override" => "config.json 保存",
        "env" => "环境变量",
        "none" => "未配置",
        other => other,
    }
}

fn parse_provider_kind(raw: &str) -> Option<ProviderKind> {
    match raw.trim() {
        "1" | "openai-chat" => Some(ProviderKind::OpenAiChat),
        "2" | "anthropic-messages" => Some(ProviderKind::AnthropicMessages),
        "3" | "openai-responses" => Some(ProviderKind::OpenAiResponses),
        "mock" => Some(ProviderKind::Mock),
        _ => None,
    }
}
