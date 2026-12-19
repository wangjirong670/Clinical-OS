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
use crate::plugins::PluginRegistry;
use crate::protocol::AttachmentRef;
use crate::provider::models_probe::ModelMetadata;
use crate::source::display_clean_path;

use super::attach::{attach_local_file, format_attachment_bytes, format_pending_attachments};
use super::render::{
    display_width, format_token_count, pad_right_display_width, render_branch_files,
    render_branch_preview, render_branches_list, render_cases_list, render_main_export,
    render_main_history, render_mcp_summary, render_merge_outcome, render_plugins_list,
    render_timeline, short_oid, AnsiPalette,
};
use super::repl::SlashHelper;

pub enum SlashOutcome {
    Continue,
    Exit,
    /// A user-typed slash entry resolved to a normal user-turn prompt (explicit skill call).
    RunTurn(String),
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
    /// Most recent successfully completed formal assistant reply (no reasoning/tool output).
    pub last_reply: Option<String>,
    /// Attachments staged in this terminal for the next turn (`/attach`, Ctrl+V, `@` local files).
    pub pending_attachments: Vec<AttachmentRef>,
}

/// Single yellow notice line for a successful case/session switch that dropped
/// staged-but-unsent attachments. `None` when there was nothing pending.
fn pending_attachments_cleared_notice(cleared: usize) -> Option<String> {
    (cleared > 0).then(|| format!("已切换病例/会话，已清空 {cleared} 个未发送的暂存附件。"))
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

    /// Clears per-turn caches (`last_reply` + `pending_attachments`) only after a
    /// successful session reset or case/session switch. Returns how many pending
    /// attachments were dropped.
    pub(crate) fn clear_turn_caches(&mut self) -> usize {
        self.last_reply = None;
        let cleared = self.pending_attachments.len();
        self.pending_attachments.clear();
        cleared
    }

    /// Success-path helper for `/case new|use|clear` and `/resume <id>`: clears
    /// both caches and returns the single yellow notice line to print when pending
    /// attachments were dropped. Never call this on a failure/read-only/list path
    /// or on `/branch` / `apply_final_binding`.
    pub(crate) fn clear_turn_caches_after_switch(&mut self) -> Option<String> {
        let cleared = self.clear_turn_caches();
        pending_attachments_cleared_notice(cleared).map(|notice| self.palette.yellow(&notice))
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
        "/copy" => handle_copy_cmd(state, write_clipboard_text),
        "/export" => handle_export_cmd(rest, state),
        "/attach" => handle_attach_cmd(rest, state),
        "/clear" | "/reset" => {
            state.engine.reset_session(
                state.active_case_id.as_deref(),
                state.active_branch.as_deref(),
                Some(&state.session_id),
            );
            state.mint_new_session();
            state.clear_turn_caches();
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
        "/timeline" => handle_timeline_cmd(state),
        "/plugins" => {
            let plugins = state.engine.list_plugins();
            println!("{}", render_plugins_list(&plugins, &state.palette));
        }
        "/mcp" => handle_mcp_cmd(rest, state).await,
        "/review" | "/diff" => handle_review_cmd(state),
        "/merge" => handle_merge_cmd(state, rl),
        "/context" => handle_context_cmd(state),
        "/doctor" => handle_doctor_cmd(state).await,
        "/clinician" => handle_clinician_cmd(rest, state),
        "/compact" => handle_compact_cmd(rest, state).await,
        "/resume" => handle_resume_cmd(rest, state),
        "/source" => handle_source_cmd(rest, state),
        "/model" => handle_model_cmd(rest, state, rl).await,
        other => {
            if let Some((name, task)) = parse_skill_slash_input(trimmed) {
                let registry = state.engine.load_plugin_registry();
                match resolve_skill_slash_invocation(&registry, &name, &task) {
                    SkillSlashOutcome::RunTurn(prompt) => return SlashOutcome::RunTurn(prompt),
                    SkillSlashOutcome::Rejected(message) => {
                        println!(
                            "{} 无法调用技能 `/{name}`: {message}",
                            state.palette.yellow("!")
                        );
                        println!(
                            "{}",
                            state.palette.dim(
                                "提示: 内置命令优先；技能需精确名称（`<plugin>:<skill>` 或全局唯一短名）。"
                            )
                        );
                    }
                }
            } else {
                println!(
                    "{} 未知命令 `{other}`，输入 `/help` 查看全部命令。",
                    state.palette.yellow("!")
                );
            }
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
                (
                    "/timeline",
                    "查看 main 临床时间线（按 Occurred-At 升序，区分当前有效与已冲正不生效）",
                ),
            ],
        ),
        (
            "真源与模型",
            &[
                ("/plugins", "列出已加载专科插件、技能与只读真源"),
                ("/mcp [reload]", "查看已连接 MCP Server 与工具清单，或重新发现连接"),
                ("/source [list|add <路径> [别名]|rm <别名>]", "管理持久化多目录只读真源（source:<别名>/...）"),
                ("/model [status|probe|set]", "查看、实时探测 /models 或交互切换模型"),
                (
                    "/doctor",
                    "只读体检：Provider 连通、只读真源、插件告警、CLINICIAN.md 与病例仓锁/单调性（不修不改）",
                ),
            ],
        ),
        (
            "会话控制",
            &[
                ("/context", "查看上下文窗口、自动压缩阈值与缓存命中率"),
                ("/compact [指令]", "手动阶梯折叠压缩早期对话"),
                ("/copy", "复制最近一条成功完成的助手回复到系统剪贴板"),
                (
                    "/export [输出路径]",
                    "导出当前病例 main 为确定性单份 Markdown（默认 data_dir/exports/<case_id 前 8 位>-main.md）",
                ),
                ("/clear  (别名 /reset)", "清空会话内存、新开会话并重载偏好与插件"),
                ("/resume [session_id]", "列出或恢复历史 JSONL 会话"),
                ("/thinking", "切换思考流展开/折叠（默认折叠）"),
                ("/help", "显示本帮助"),
                ("/exit  (别名 /quit)", "退出 Clinical-OS"),
            ],
        ),
        (
            "终端附件与 @ 引用（下一轮对话随消息发送）",
            &[
                (
                    "/attach [<本机文件路径>|clear]",
                    "暂存单个本机文件为下轮附件；无参数列出已暂存，clear 清空（含空格路径用双引号包裹）",
                ),
                (
                    "Ctrl+V / Alt+V",
                    "粘贴剪贴板图片（编码为 PNG 存入 <data_dir>/attachments/ 并暂存）；Windows Terminal/conhost 可能拦截 Ctrl+V，此时改用 Alt+V；剪贴板只有文本时保持原有粘贴（多行/行编辑不变）",
                ),
                (
                    "@<路径> 或 @\"<含空格路径>\"",
                    "本机文件（cwd 相对或绝对）；提交时自动暂存为附件（需 data_dir）。Tab 补全，目录以 / 结尾继续补全",
                ),
                (
                    "@primary:<相对路径>",
                    "主只读真源 --source-dir：对应 read_source(rel_path=\"<相对路径>\")",
                ),
                (
                    "@source:<别名>/<相对路径>",
                    "命名只读真源（/source add）：与 read_source 的 rel_path 写法一致",
                ),
                (
                    "@plugin:<插件名>/<相对路径>",
                    "插件只读真源（plugin sources）：与 read_source 的 rel_path 写法一致",
                ),
                (
                    "@case:<相对路径>",
                    "当前病例当前分支（无分支时 main）文件：对应 case_read(path=\"<相对路径>\")",
                ),
            ],
        ),
        (
            "偏好与技能",
            &[
                (
                    "/clinician [edit]",
                    "只读查看 CLINICIAN.md 路径/快照状态/内容；edit 用本机 $EDITOR 编辑（只写个人偏好，不写患者事实；不热更，需 /clear 或新会话生效）",
                ),
                (
                    "/<skill-name> [用户任务]",
                    "主动调用已加载专科技能（精确名称，如 <plugin>:<skill>；唯一短名亦可；Tab 可补全）",
                ),
            ],
        ),
    ];
    let col_width = groups
        .iter()
        .flat_map(|(_, items)| items.iter().map(|(cmd, _)| display_width(cmd)))
        .max()
        .unwrap_or(40)
        + 2;

    println!(
        "{}",
        p.bold("可用斜杠命令与终端引用（输入 / 或 @ 按 Tab 自动补全；行尾 `\\` 可多行续写）：")
    );
    for (title, items) in groups {
        println!("  {}", p.bold(title));
        for (cmd, desc) in *items {
            let padded = pad_right_display_width(cmd, col_width);
            println!("    {}{}", p.cyan(&padded), p.dim(desc));
        }
    }
    println!(
        "  {}",
        p.dim(
            "引用规则：@ 仅在行首或空白之后起始（name@example.com 不算）；含空格的路径用 @\"...\" 包住，引号内反斜杠原样保留；@source:/@plugin:/@case:/@primary: 只留在消息文本中由 read_source / case_read 读取，不复制进病例仓。"
        )
    );
}

async fn handle_doctor_cmd(state: &ReplState) {
    let report = super::doctor::collect_doctor_report(state).await;
    println!(
        "{}",
        super::doctor::render_doctor_report(&report, &state.palette)
    );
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

/// Thin injectable boundary around the OS clipboard for `/copy`.
fn write_clipboard_text(text: &str) -> Result<(), String> {
    let mut clipboard =
        arboard::Clipboard::new().map_err(|err| format!("无法打开系统剪贴板: {err}"))?;
    clipboard
        .set_text(text.to_string())
        .map_err(|err| format!("写入系统剪贴板失败: {err}"))
}

fn handle_copy_cmd(state: &ReplState, write_clipboard: impl FnOnce(&str) -> Result<(), String>) {
    let Some(reply) = state.last_reply.as_deref().filter(|text| !text.is_empty()) else {
        println!(
            "{}",
            state
                .palette
                .yellow("暂无可复制的助手回复（先完成一轮对话后再试）。")
        );
        return;
    };
    match write_clipboard(reply) {
        Ok(()) => println!(
            "{} 已复制最近一条助手回复（{} 字符）到系统剪贴板。",
            state.palette.green("✔"),
            reply.chars().count()
        ),
        Err(err) => println!("{}", state.palette.red(&format!("复制失败: {err}"))),
    }
}

fn unquote_export_path(raw: &str) -> &str {
    let trimmed = raw.trim();
    for quote in ['"', '\''] {
        if let Some(inner) = trimmed
            .strip_prefix(quote)
            .and_then(|text| text.strip_suffix(quote))
        {
            return inner.trim();
        }
    }
    trimmed
}

fn handle_export_cmd(rest: &str, state: &ReplState) {
    let p = &state.palette;
    let Some(case_id) = state.active_case_id.as_deref() else {
        println!(
            "{}",
            p.yellow("当前未绑定病例，无法导出 `main`（先用 `/case use <id>` 绑定病例）。")
        );
        return;
    };
    let snapshot = match state.engine.get_branch_files(case_id, "main") {
        Ok(snapshot) => snapshot,
        Err(err) => {
            println!("{}", p.red(&format!("读取病例 `main` 失败: {err}")));
            return;
        }
    };
    if snapshot.files.is_empty() {
        println!("{}", p.yellow("当前病例的 `main` 为空，暂无可导出内容。"));
        return;
    }

    let raw_path = rest.trim();
    let target = if raw_path.is_empty() {
        let Some(data_dir) = state.engine.current_config().data_dir else {
            println!(
                "{}",
                p.red("未配置 data_dir，无法确定默认导出路径；请显式指定输出路径。")
            );
            return;
        };
        let prefix: String = case_id.chars().take(8).collect();
        data_dir.join("exports").join(format!("{prefix}-main.md"))
    } else {
        PathBuf::from(unquote_export_path(raw_path))
    };

    if let Some(parent) = target.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        if let Err(err) = std::fs::create_dir_all(parent) {
            println!(
                "{}",
                p.red(&format!("创建导出目录 `{}` 失败: {err}", parent.display()))
            );
            return;
        }
    }
    let markdown = render_main_export(&snapshot);
    if let Err(err) = std::fs::write(&target, markdown.as_bytes()) {
        println!(
            "{}",
            p.red(&format!("写入导出文件 `{}` 失败: {err}", target.display()))
        );
        return;
    }
    let absolute = dunce::canonicalize(&target).unwrap_or(target);
    println!(
        "{} 已导出 `main` 共 {} 个文件 → {}",
        p.green("✔"),
        snapshot.files.len(),
        p.bold(&absolute.display().to_string())
    );
}

/// `/attach`: stage a local single file into `<data_dir>/attachments/` for the next turn.
fn handle_attach_cmd(rest: &str, state: &mut ReplState) {
    let p = state.palette;
    let arg = rest.trim();
    if arg.is_empty() {
        println!("{}", format_pending_attachments(&state.pending_attachments));
        println!(
            "{}",
            p.dim(
                "用法: /attach <本机文件路径> | /attach clear（含空格路径用双引号包裹；已暂存附件将在下一轮对话随消息发送）"
            )
        );
        return;
    }
    if arg.eq_ignore_ascii_case("clear") {
        let removed = state.pending_attachments.len();
        state.pending_attachments.clear();
        println!("{} 已清空暂存附件（{} 个）。", p.green("✔"), removed);
        return;
    }

    let raw_path = unquote_export_path(arg);
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let data_dir = state.engine.current_config().data_dir;
    match attach_local_file(
        &mut state.pending_attachments,
        data_dir.as_deref(),
        &cwd,
        raw_path,
    ) {
        Ok((att, newly)) => {
            if newly {
                println!(
                    "{} 已暂存附件 {}（{} · {}）；将在下一轮对话随消息发送（当前共 {} 个，/attach 查看，/attach clear 清空）。",
                    p.green("✔"),
                    p.bold(&att.filename),
                    att.mime_type,
                    format_attachment_bytes(att.bytes),
                    state.pending_attachments.len()
                );
            } else {
                println!(
                    "{} 附件 {} 已在暂存列表中（当前共 {} 个）。",
                    p.yellow("•"),
                    att.filename,
                    state.pending_attachments.len()
                );
            }
        }
        Err(message) => println!("{}", p.red(&format!("无法暂存附件: {message}"))),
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
                    if let Some(notice) = state.clear_turn_caches_after_switch() {
                        println!("{notice}");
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
                    if let Some(notice) = state.clear_turn_caches_after_switch() {
                        println!("{notice}");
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
            if let Some(notice) = state.clear_turn_caches_after_switch() {
                println!("{notice}");
            }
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

fn handle_timeline_cmd(state: &ReplState) {
    let Some(case_id) = state.active_case_id.as_deref() else {
        println!(
            "{}",
            state
                .palette
                .yellow("当前未绑定病例，无法查看临床时间线（先用 `/case use <id>` 绑定）。")
        );
        return;
    };
    match state.engine.timeline(case_id) {
        Ok(timeline) => println!("{}", render_timeline(&timeline, &state.palette)),
        Err(err) => println!(
            "{}",
            state.palette.red(&format!("读取临床时间线失败: {err}"))
        ),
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

const CLINICIAN_PREFERENCE_HINT: &str = "只写个人偏好，不写患者事实。";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClinicianSnapshotState {
    NotTaken,
    Loaded,
    Unloaded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClinicianView {
    path: Option<String>,
    exists: bool,
    snapshot: ClinicianSnapshotState,
    content: Option<String>,
    read_error: Option<String>,
}

fn collect_clinician_view(state: &ReplState) -> ClinicianView {
    let config = state.engine.current_config();
    let resolved = config.resolve_instructions_path();
    let info = state.engine.session_context_info(
        state.active_case_id.as_deref(),
        state.active_branch.as_deref(),
        Some(&state.session_id),
    );
    let snapshot = if !info.clinician_instructions_snapshot_taken {
        ClinicianSnapshotState::NotTaken
    } else if info.clinician_instructions_loaded {
        ClinicianSnapshotState::Loaded
    } else {
        ClinicianSnapshotState::Unloaded
    };
    match resolved {
        None => ClinicianView {
            path: None,
            exists: false,
            snapshot,
            content: None,
            read_error: None,
        },
        Some(path) => {
            let exists = path.exists();
            let (content, read_error) = if exists {
                match std::fs::read_to_string(&path) {
                    Ok(text) => (Some(text), None),
                    Err(err) => (None, Some(err.to_string())),
                }
            } else {
                (None, None)
            };
            ClinicianView {
                path: Some(display_clean_path(&path)),
                exists,
                snapshot,
                content,
                read_error,
            }
        }
    }
}

fn render_clinician_view(view: &ClinicianView, p: &AnsiPalette) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push(p.bold("CLINICIAN.md（医生个人偏好文件）"));
    match view.path.as_deref() {
        Some(path) => {
            lines.push(format!("  路径: {path}"));
            lines.push(format!(
                "  文件: {}",
                if view.exists {
                    p.green("存在")
                } else {
                    p.yellow("不存在（可用 /clinician edit 创建）")
                }
            ));
        }
        None => lines.push(format!(
            "  路径: {}（未配置 data_dir，也未通过 --instructions 指定）",
            p.dim("不可用")
        )),
    }
    lines.push(format!(
        "  当前会话快照: {}",
        match view.snapshot {
            ClinicianSnapshotState::Loaded => {
                p.green("已加载（本会话静态前缀快照，不随磁盘热更新）")
            }
            ClinicianSnapshotState::Unloaded => {
                p.yellow("未加载（本会话快照生成时文件缺失或为空）")
            }
            ClinicianSnapshotState::NotTaken => {
                p.dim("未加载（当前会话尚未生成快照；下一轮对话时读取）")
            }
        }
    ));
    lines.push(format!(
        "  提醒: {}",
        p.yellow("CLINICIAN.md 只写个人偏好，不写患者事实；本命令只读查看，不会更新会话快照。")
    ));
    if view.path.is_some() {
        if let Some(err) = view.read_error.as_deref() {
            lines.push(format!("  内容读取失败: {err}"));
        } else if let Some(content) = view.content.as_deref() {
            if content.trim().is_empty() {
                lines.push(format!("  内容: {}", p.dim("（文件为空）")));
            } else {
                lines.push("  ---- CLINICIAN.md 内容开始 ----".to_string());
                lines.push(content.trim_end_matches('\n').to_string());
                lines.push("  ---- CLINICIAN.md 内容结束 ----".to_string());
            }
        } else {
            lines.push(format!("  内容: {}", p.dim("（文件不存在，暂无内容）")));
        }
    }
    lines.join("\n")
}

fn handle_clinician_cmd(rest: &str, state: &ReplState) {
    let p = &state.palette;
    match rest.trim() {
        "" => {
            let view = collect_clinician_view(state);
            println!("{}", render_clinician_view(&view, p));
        }
        "edit" => edit_clinician_file(state),
        _ => println!("{}", p.yellow("用法: /clinician 或 /clinician edit")),
    }
}

/// Splits `$EDITOR` into program + args without invoking a shell.
/// Whitespace splits tokens; single/double quotes group them. Backslashes stay
/// literal so Windows paths keep their separators (only `\"` escapes a double quote).
fn parse_editor_command(raw: Option<&str>) -> Result<(String, Vec<String>), String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(
            "未设置（或为空）的环境变量 EDITOR；请先设置 $EDITOR，例如 `notepad`。".to_string(),
        );
    };
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else if q == '"' && ch == '\\' && chars.peek().is_some_and(|next| *next == '"') {
                    let _ = chars.next();
                    current.push('"');
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch.is_whitespace() {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                } else if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                    in_token = true;
                } else {
                    current.push(ch);
                    in_token = true;
                }
            }
        }
    }
    if let Some(q) = quote {
        return Err(format!("$EDITOR 中的引号 {q} 未闭合。"));
    }
    if in_token {
        tokens.push(current);
    }
    let Some((program, args)) = tokens.split_first() else {
        return Err("环境变量 EDITOR 为空；请设置 $EDITOR，例如 `notepad`。".to_string());
    };
    Ok((program.clone(), args.to_vec()))
}

/// Creates a hint-only placeholder when the preference file does not exist yet.
/// Returns `true` when a new file was created.
fn ensure_clinician_placeholder(path: &Path) -> Result<bool, String> {
    if path.exists() {
        return Ok(false);
    }
    if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("创建目录 `{}` 失败: {err}", parent.display()))?;
    }
    std::fs::write(path, format!("{CLINICIAN_PREFERENCE_HINT}\n"))
        .map_err(|err| format!("创建占位文件 `{}` 失败: {err}", path.display()))?;
    Ok(true)
}

/// Outcome of one editor invocation, abstracted so tests can inject it without
/// spawning a real process.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EditorRunOutcome {
    ExitedSuccess,
    ExitedNonZero(String),
    LaunchFailed(String),
}

/// Production launcher: run `$EDITOR` against the preference file.
fn launch_editor_process(program: &str, args: &[String], path: &Path) -> EditorRunOutcome {
    match std::process::Command::new(program)
        .args(args)
        .arg(path)
        .status()
    {
        Ok(status) if status.success() => EditorRunOutcome::ExitedSuccess,
        Ok(status) => EditorRunOutcome::ExitedNonZero(status.to_string()),
        Err(err) => EditorRunOutcome::LaunchFailed(err.to_string()),
    }
}

/// True when the saved placeholder carries no personal preference: blank content
/// or the hint-only placeholder.
fn clinician_placeholder_is_unwritten(content: &str) -> bool {
    let trimmed = content.trim();
    trimmed.is_empty() || trimmed == CLINICIAN_PREFERENCE_HINT
}

/// Deletes a placeholder ONLY when this invocation created it and the editor
/// saved neither preferences nor any other content. Returns `true` when the file
/// was removed; pre-existing files are never touched.
fn cleanup_clinician_placeholder(path: &Path, created_placeholder: bool) -> Result<bool, String> {
    if !created_placeholder {
        return Ok(false);
    }
    let content = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(format!("读取占位文件 `{}` 失败: {err}", path.display())),
    };
    if !clinician_placeholder_is_unwritten(&content) {
        return Ok(false);
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("删除空白占位文件 `{}` 失败: {err}", path.display())),
    }
}

/// Core of `/clinician edit`: ensure the placeholder, launch the editor (injected
/// for tests), report the editor outcome, then ALWAYS evaluate placeholder
/// cleanup for every editor outcome. Returns the editor outcome (`None` when no
/// editor was launched).
fn edit_clinician_file_with<F>(
    path: &Path,
    program: &str,
    p: &AnsiPalette,
    launch: F,
) -> Option<EditorRunOutcome>
where
    F: FnOnce(&Path) -> EditorRunOutcome,
{
    let created_placeholder = match ensure_clinician_placeholder(path) {
        Ok(created) => created,
        Err(err) => {
            println!("{}", p.red(&format!("准备 CLINICIAN.md 失败: {err}")));
            return None;
        }
    };
    if created_placeholder {
        println!(
            "{}",
            p.dim(&format!(
                "CLINICIAN.md 不存在，已创建只含偏好提示的占位文件: {}",
                display_clean_path(path)
            ))
        );
    }

    let outcome = launch(path);

    match &outcome {
        EditorRunOutcome::ExitedSuccess => println!("{}", p.green("编辑器已退出。")),
        EditorRunOutcome::ExitedNonZero(status) => println!(
            "{}",
            p.yellow(&format!("编辑器已退出（{status}），文件可能未保存。"))
        ),
        EditorRunOutcome::LaunchFailed(err) => println!(
            "{}",
            p.red(&format!(
                "启动编辑器 `{program}` 失败: {err}。请检查 $EDITOR 设置。"
            ))
        ),
    }

    // Cleanup runs after EVERY editor outcome (success, non-zero exit AND
    // launch/spawn error): no early return above may skip this check.
    match cleanup_clinician_placeholder(path, created_placeholder) {
        Ok(true) => println!("{}", p.dim("未写入个人偏好，已清理空白占位文件。")),
        Ok(false) => {}
        Err(err) => println!(
            "{}",
            p.red(&format!("清理 CLINICIAN.md 占位文件失败: {err}"))
        ),
    }

    if !matches!(&outcome, EditorRunOutcome::LaunchFailed(_)) {
        println!(
            "{}",
            p.yellow("注意: 当前会话快照不会热更，需 /clear 或新会话生效。")
        );
    }
    Some(outcome)
}

/// Resolves the preference path, parses the editor command (injectable for
/// tests), and runs the editor through the injected launcher.
fn edit_clinician_file_with_editor_env<F>(
    state: &ReplState,
    editor_env: Option<&str>,
    launch: F,
) -> Option<EditorRunOutcome>
where
    F: FnOnce(&str, &[String], &Path) -> EditorRunOutcome,
{
    let p = &state.palette;
    let Some(path) = state.engine.current_config().resolve_instructions_path() else {
        println!(
            "{}",
            p.red("无法确定 CLINICIAN.md 路径：未配置 data_dir，也未通过 --instructions 指定。")
        );
        return None;
    };
    let (program, args) = match parse_editor_command(editor_env) {
        Ok(parsed) => parsed,
        Err(err) => {
            println!("{}", p.red(&err));
            return None;
        }
    };
    edit_clinician_file_with(&path, &program, p, |target| launch(&program, &args, target))
}

fn edit_clinician_file(state: &ReplState) {
    let editor_env = std::env::var("EDITOR").ok();
    edit_clinician_file_with_editor_env(state, editor_env.as_deref(), |program, args, path| {
        launch_editor_process(program, args, path)
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SkillSlashOutcome {
    RunTurn(String),
    Rejected(String),
}

/// Splits a non-builtin slash line into the exact skill token and the optional task text.
/// The skill token ends at the first whitespace and is never fuzzy-matched.
pub(crate) fn parse_skill_slash_input(line: &str) -> Option<(String, String)> {
    let rest = line.trim().strip_prefix('/')?;
    let mut parts = rest.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or("");
    if name.is_empty() {
        return None;
    }
    let task = parts.next().unwrap_or("").trim();
    Some((name.to_string(), task.to_string()))
}

/// Wraps the exact skill body (same source as `read_skill`) plus the user's task into a
/// normal user-turn message that clearly states the user explicitly invoked this skill.
pub(crate) fn build_skill_invocation_prompt(
    qualified_name: &str,
    body: &str,
    task: &str,
) -> String {
    let task = task.trim();
    let mut prompt = String::new();
    prompt.push_str(&format!(
        "[用户主动调用技能 `{qualified_name}`]\n\n以下是该技能的完整 SKILL.md 正文：\n\n"
    ));
    prompt.push_str(body);
    if !body.ends_with('\n') {
        prompt.push('\n');
    }
    prompt.push_str("\n---\n\n");
    if task.is_empty() {
        prompt.push_str("用户任务:（未提供）\n");
    } else {
        prompt.push_str("用户任务:\n");
        prompt.push_str(task);
        prompt.push('\n');
    }
    prompt
}

pub(crate) fn resolve_skill_slash_invocation(
    registry: &PluginRegistry,
    name: &str,
    task: &str,
) -> SkillSlashOutcome {
    match registry.resolve_skill(name) {
        Ok(entry) => match entry.read_body() {
            Ok(body) => SkillSlashOutcome::RunTurn(build_skill_invocation_prompt(
                &entry.qualified_name,
                &body,
                task,
            )),
            Err(err) => SkillSlashOutcome::Rejected(format!(
                "读取技能 `{}` 正文失败: {err}",
                entry.qualified_name
            )),
        },
        Err(err) => SkillSlashOutcome::Rejected(err.to_string()),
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

    // `restore_session` treats a missing transcript file as an empty transcript and
    // still returns Ok, so verify the id exists in the current bucket first. A failed
    // `/resume` must not touch the current session id or cached turn state.
    match state.engine.list_sessions(
        state.active_case_id.as_deref(),
        state.active_branch.as_deref(),
    ) {
        Ok(sessions) if sessions.iter().any(|sid| sid == rest) => {}
        Ok(_) => {
            println!(
                "{}",
                state.palette.red(&format!(
                    "恢复会话失败: 未找到会话 `{rest}`（可用 /resume 查看可恢复列表）。"
                ))
            );
            return;
        }
        Err(err) => {
            println!("{}", state.palette.red(&format!("恢复会话失败: {err}")));
            return;
        }
    }

    match state.engine.restore_session(
        state.active_case_id.as_deref(),
        state.active_branch.as_deref(),
        rest,
    ) {
        Ok(res) => {
            state.session_id = res.session_id.clone();
            println!(
                "{} 已恢复会话 {}（共 {} 条日志记录）。",
                state.palette.green("✔"),
                state.palette.bold(&res.session_id),
                res.loaded.records.len()
            );
            if let Some(notice) = state.clear_turn_caches_after_switch() {
                println!("{notice}");
            }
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
        reasoning_effort: base.reasoning_effort,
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
                reasoning_effort: cfg.reasoning_effort,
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
    fn copy_command_writes_only_the_cached_reply_via_injected_clipboard() {
        use crate::config::{AppConfig, ColorMode};
        use crate::provider::mock::MockProvider;

        let engine = ClinicalEngine::new(AppConfig::default(), Arc::new(MockProvider::new()));
        let mut state = ReplState {
            engine,
            session_id: "sess-copy".to_string(),
            active_case_id: None,
            active_case_name: None,
            active_branch: None,
            show_thinking: false,
            palette: AnsiPalette::for_stdout(ColorMode::Never),
            startup_key_hint: None,
            last_reply: Some("正式回复第一行\n第二行".to_string()),
            pending_attachments: Vec::new(),
        };
        let written = std::cell::RefCell::new(Vec::<String>::new());
        handle_copy_cmd(&state, |text| {
            written.borrow_mut().push(text.to_string());
            Ok(())
        });
        assert_eq!(written.borrow().len(), 1);
        assert_eq!(written.borrow()[0], "正式回复第一行\n第二行");

        let before = state.last_reply.clone();
        handle_copy_cmd(&state, |_| Err("剪贴板不可用".to_string()));
        assert_eq!(state.last_reply, before);

        state.last_reply = None;
        let called = std::cell::Cell::new(false);
        handle_copy_cmd(&state, |_| {
            called.set(true);
            Ok(())
        });
        assert!(!called.get());
    }

    #[tokio::test]
    async fn slash_clear_resets_cached_last_reply() {
        use crate::config::{AppConfig, ColorMode};
        use crate::provider::mock::MockProvider;

        let engine = ClinicalEngine::new(AppConfig::default(), Arc::new(MockProvider::new()));
        let mut state = ReplState {
            engine,
            session_id: "sess-clear-copy".to_string(),
            active_case_id: None,
            active_case_name: None,
            active_branch: None,
            show_thinking: false,
            palette: AnsiPalette::for_stdout(ColorMode::Never),
            startup_key_hint: None,
            last_reply: Some("旧回复".to_string()),
            pending_attachments: vec![crate::protocol::AttachmentRef {
                id: format!("{}.txt", "a".repeat(64)),
                filename: "staged.txt".to_string(),
                mime_type: "text/plain".to_string(),
                sha256: "a".repeat(64),
                bytes: 3,
                kind: crate::protocol::AttachmentKind::File,
                file_count: None,
            }],
        };
        let mut rl = Editor::<SlashHelper, DefaultHistory>::new().unwrap();
        let outcome = handle_slash_command("/clear", &mut state, &mut rl).await;
        assert!(matches!(outcome, SlashOutcome::Continue));
        assert!(state.last_reply.is_none());
        assert!(state.pending_attachments.is_empty());
        assert_ne!(state.session_id, "sess-clear-copy");
    }

    #[tokio::test]
    async fn attach_command_stages_lists_clears_and_rejects_bad_inputs() {
        use crate::config::AppConfig;

        let tmp = std::env::temp_dir().join(format!("cos_cmd_attach_{}", uuid::Uuid::new_v4()));
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let spaced_file = tmp.join("检查 报告.txt");
        std::fs::write(&spaced_file, "WBC 6.5\n").unwrap();
        let mut state = clinician_test_state_with_config(AppConfig {
            data_dir: Some(data_dir.clone()),
            ..AppConfig::default()
        });
        let mut rl = Editor::<SlashHelper, DefaultHistory>::new().unwrap();

        // Quoted absolute path containing spaces.
        handle_slash_command(
            &format!("/attach \"{}\"", spaced_file.display()),
            &mut state,
            &mut rl,
        )
        .await;
        assert_eq!(state.pending_attachments.len(), 1);
        let staged = state.pending_attachments[0].clone();
        assert_eq!(staged.filename, "检查 报告.txt");
        assert!(data_dir.join("attachments").join(&staged.id).is_file());

        // Staging the same content again dedups instead of growing the list.
        handle_slash_command(
            &format!("/attach {}", spaced_file.display()),
            &mut state,
            &mut rl,
        )
        .await;
        assert_eq!(state.pending_attachments.len(), 1);

        // `/attach` only lists; it never clears or mutates.
        handle_slash_command("/attach", &mut state, &mut rl).await;
        assert_eq!(state.pending_attachments.len(), 1);

        // Directory and missing file never stage anything.
        handle_slash_command(
            &format!("/attach \"{}\"", tmp.display()),
            &mut state,
            &mut rl,
        )
        .await;
        assert_eq!(state.pending_attachments.len(), 1);
        handle_slash_command("/attach missing-file.pdf", &mut state, &mut rl).await;
        assert_eq!(state.pending_attachments.len(), 1);
        assert!(!data_dir.join("missing-file.pdf").exists());

        handle_slash_command("/attach clear", &mut state, &mut rl).await;
        assert!(state.pending_attachments.is_empty());
        handle_slash_command("/attach\n", &mut state, &mut rl).await;
        assert!(state.pending_attachments.is_empty());

        // No data_dir configured: readable error, nothing staged.
        let mut no_data = clinician_test_state_with_config(AppConfig::default());
        handle_slash_command(
            &format!("/attach \"{}\"", spaced_file.display()),
            &mut no_data,
            &mut rl,
        )
        .await;
        assert!(no_data.pending_attachments.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn export_test_state(tmp: &Path) -> ReplState {
        use crate::config::{AppConfig, ColorMode};
        use crate::provider::mock::MockProvider;

        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let engine = ClinicalEngine::new(
            AppConfig {
                data_dir: Some(data_dir),
                ..AppConfig::default()
            },
            Arc::new(MockProvider::new()),
        );
        let case = engine.create_case("导出测试病例").unwrap();
        engine.create_branch(&case.case_id, "visit-seed").unwrap();
        for (path, content) in [
            ("notes/z-last.md", "Z 原文\n"),
            ("notes/m-middle.md", "M 原文"),
            ("notes/a-first.md", "A 原文\n第二行\n"),
        ] {
            engine
                .write_branch_file(
                    &case.case_id,
                    "visit-seed",
                    path,
                    Some(content.to_string()),
                    false,
                    Some("seed main chart".to_string()),
                )
                .unwrap();
        }
        let preview = engine
            .preview_branch(&case.case_id, "visit-seed", false)
            .unwrap();
        engine
            .confirm_and_merge_branch(
                &case.case_id,
                "visit-seed",
                MergeBranchInput {
                    expected_branch_head: preview.preview.branch_head,
                    expected_main_head: preview.preview.main_head,
                    kind: "visit".to_string(),
                    occurred_at: "2026-12-18".to_string(),
                    corrects_commit: None,
                    subject: "EXPORT-TRAILER-SUBJECT-MARKER".to_string(),
                    body: Some("EXPORT-TRAILER-BODY-MARKER".to_string()),
                    confirmed_by: Some("export-tester".to_string()),
                    session_ref: Some("TRANSCRIPT-EXPORT-MARKER".to_string()),
                    acknowledge_unverified: false,
                    delete_branch: true,
                },
            )
            .unwrap();
        engine.create_branch(&case.case_id, "visit-dirty").unwrap();
        engine
            .write_branch_file(
                &case.case_id,
                "visit-dirty",
                "draft-only.md",
                Some("BRANCH-DRAFT-MARKER".to_string()),
                false,
                Some("draft only".to_string()),
            )
            .unwrap();
        ReplState {
            engine,
            session_id: "TRANSCRIPT-EXPORT-MARKER".to_string(),
            active_case_id: Some(case.case_id),
            active_case_name: Some(case.name),
            active_branch: Some("visit-dirty".to_string()),
            show_thinking: false,
            palette: AnsiPalette::for_stdout(ColorMode::Never),
            startup_key_hint: None,
            last_reply: None,
            pending_attachments: Vec::new(),
        }
    }

    #[tokio::test]
    async fn export_defaults_to_data_dir_and_contains_only_sorted_main_files() {
        let tmp = std::env::temp_dir().join(format!("cos_cmd_export_{}", uuid::Uuid::new_v4()));
        let mut state = export_test_state(&tmp);
        let case_id = state.active_case_id.clone().unwrap();

        let mut rl = Editor::<SlashHelper, DefaultHistory>::new().unwrap();
        let outcome = handle_slash_command("/export", &mut state, &mut rl).await;
        assert!(matches!(outcome, SlashOutcome::Continue));
        let default_path = state
            .engine
            .current_config()
            .data_dir
            .unwrap()
            .join("exports")
            .join(format!("{}-main.md", &case_id[..8]));
        let first = std::fs::read(&default_path).unwrap();
        let text = String::from_utf8(first.clone()).unwrap();

        assert_eq!(state.active_branch.as_deref(), Some("visit-dirty"));
        let a = text.find("## notes/a-first.md").unwrap();
        let m = text.find("## notes/m-middle.md").unwrap();
        let z = text.find("## notes/z-last.md").unwrap();
        assert!(a < m && m < z);
        assert!(text.contains("## notes/a-first.md\n\nA 原文\n第二行\n"));
        assert!(text.contains("## notes/m-middle.md\n\nM 原文\n"));
        assert!(text.contains("## notes/z-last.md\n\nZ 原文\n"));
        for forbidden in [
            "BRANCH-DRAFT-MARKER",
            "draft-only.md",
            "TRANSCRIPT-EXPORT-MARKER",
            "EXPORT-TRAILER-SUBJECT-MARKER",
            "EXPORT-TRAILER-BODY-MARKER",
            "Clinical-Kind",
            "Verified-Summary",
            "Confirmed-By",
            "overall_status",
            "report_sha256",
            "generated_at",
            "check_specs",
        ] {
            assert!(
                !text.contains(forbidden),
                "export leaked {forbidden}: {text}"
            );
        }
        let snapshot = state.engine.get_branch_files(&case_id, "main").unwrap();
        assert_eq!(snapshot.files.len(), 3);
        assert_eq!(text, render_main_export(&snapshot));

        handle_slash_command("/export", &mut state, &mut rl).await;
        assert_eq!(std::fs::read(&default_path).unwrap(), first);

        let explicit = tmp.join("custom").join("nested").join("chart archive.md");
        handle_slash_command(
            &format!("/export {}", explicit.display()),
            &mut state,
            &mut rl,
        )
        .await;
        assert_eq!(std::fs::read(&explicit).unwrap(), first);

        let quoted = tmp.join("quoted output.md");
        handle_slash_command(
            &format!("/export \"{}\"", quoted.display()),
            &mut state,
            &mut rl,
        )
        .await;
        assert_eq!(std::fs::read(&quoted).unwrap(), first);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn export_without_active_case_or_main_files_does_not_write() {
        use crate::config::{AppConfig, ColorMode};
        use crate::provider::mock::MockProvider;

        let tmp =
            std::env::temp_dir().join(format!("cos_cmd_export_empty_{}", uuid::Uuid::new_v4()));
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let engine = ClinicalEngine::new(
            AppConfig {
                data_dir: Some(data_dir.clone()),
                ..AppConfig::default()
            },
            Arc::new(MockProvider::new()),
        );
        let case = engine.create_case("空主账本").unwrap();
        let mut state = ReplState {
            engine,
            session_id: "sess-export-empty".to_string(),
            active_case_id: None,
            active_case_name: None,
            active_branch: None,
            show_thinking: false,
            palette: AnsiPalette::for_stdout(ColorMode::Never),
            startup_key_hint: None,
            last_reply: None,
            pending_attachments: Vec::new(),
        };
        let no_case_path = tmp.join("no-case.md");
        handle_export_cmd(no_case_path.to_str().unwrap(), &state);
        assert!(!no_case_path.exists());

        state.active_case_id = Some(case.case_id);
        state.active_case_name = Some(case.name);
        let empty_main_path = tmp.join("empty-main.md");
        handle_export_cmd(empty_main_path.to_str().unwrap(), &state);
        handle_export_cmd("", &state);
        assert!(!empty_main_path.exists());
        assert!(!data_dir.join("exports").exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }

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
            last_reply: None,
            pending_attachments: Vec::new(),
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

    fn clinician_test_state_with_config(config: crate::config::AppConfig) -> ReplState {
        use crate::config::ColorMode;
        use crate::provider::mock::MockProvider;

        let engine = ClinicalEngine::new(
            config,
            Arc::new(MockProvider::with_delay(std::time::Duration::ZERO)),
        );
        ReplState {
            engine,
            session_id: "sess-clinician".to_string(),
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

    async fn complete_mock_turn_for_snapshot(state: &ReplState) {
        use crate::engine::ChatTurnInput;

        let mut started = state
            .engine
            .start_chat_turn(ChatTurnInput {
                message: "偏好快照测试".to_string(),
                case_id: state.active_case_id.clone(),
                branch: state.active_branch.clone(),
                session_id: Some(state.session_id.clone()),
                enable_tools: Some(true),
                attachments: Vec::new(),
                reasoning_effort: None,
            })
            .unwrap();
        while started.rx.recv().await.is_some() {}
        let _ = started.done_rx.await;
    }

    #[tokio::test]
    async fn clinician_view_reports_snapshot_loaded_unloaded_without_hot_reload() {
        use crate::config::AppConfig;

        let tmp =
            std::env::temp_dir().join(format!("cos_cmd_clinician_snap_{}", uuid::Uuid::new_v4()));
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut state = clinician_test_state_with_config(AppConfig {
            data_dir: Some(data_dir.clone()),
            ..AppConfig::default()
        });

        // No snapshot yet, no file.
        let view = collect_clinician_view(&state);
        assert_eq!(view.snapshot, ClinicianSnapshotState::NotTaken);
        assert!(!view.exists);

        // First turn snapshots the missing file -> this session stays unloaded.
        complete_mock_turn_for_snapshot(&state).await;
        let view = collect_clinician_view(&state);
        assert_eq!(view.snapshot, ClinicianSnapshotState::Unloaded);
        assert!(!view.exists);

        // File appears mid-session: view shows disk content but must not hot-reload the snapshot.
        let path = data_dir.join("CLINICIAN.md");
        std::fs::write(&path, "偏好: 回答保持简练。").unwrap();
        let view = collect_clinician_view(&state);
        assert!(view.exists);
        assert_eq!(view.content.as_deref(), Some("偏好: 回答保持简练。"));
        assert_eq!(view.snapshot, ClinicianSnapshotState::Unloaded);
        let rendered = render_clinician_view(&view, &state.palette);
        assert!(rendered.contains("未加载"));
        assert!(!rendered.contains("已加载"));
        assert!(rendered.contains("偏好: 回答保持简练。"));

        // /clear semantics: old snapshot reset + new session id; next turn loads the updated file.
        state
            .engine
            .reset_session(None, None, Some(&state.session_id));
        state.mint_new_session();
        assert_eq!(
            collect_clinician_view(&state).snapshot,
            ClinicianSnapshotState::NotTaken
        );
        complete_mock_turn_for_snapshot(&state).await;
        let view = collect_clinician_view(&state);
        assert_eq!(view.snapshot, ClinicianSnapshotState::Loaded);
        let rendered = render_clinician_view(&view, &state.palette);
        assert!(rendered.contains("已加载"));
        assert!(rendered.contains("偏好: 回答保持简练。"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn clinician_view_uses_resolved_path_and_renders_missing_empty_and_content() {
        use crate::config::AppConfig;

        let tmp =
            std::env::temp_dir().join(format!("cos_cmd_clinician_path_{}", uuid::Uuid::new_v4()));
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let state = clinician_test_state_with_config(AppConfig {
            data_dir: Some(data_dir.clone()),
            ..AppConfig::default()
        });
        let view = collect_clinician_view(&state);
        let expected_default = display_clean_path(&data_dir.join("CLINICIAN.md"));
        assert_eq!(view.path.as_deref(), Some(expected_default.as_str()));
        assert!(!view.exists);
        let rendered = render_clinician_view(&view, &state.palette);
        assert!(rendered.contains(&expected_default));
        assert!(rendered.contains("不存在"));
        assert!(rendered.contains("文件不存在，暂无内容"));
        assert!(rendered.contains("只写个人偏好，不写患者事实"));

        std::fs::write(data_dir.join("CLINICIAN.md"), "  \n\t").unwrap();
        let view = collect_clinician_view(&state);
        assert!(view.exists);
        assert!(render_clinician_view(&view, &state.palette).contains("（文件为空）"));

        // Explicit --instructions wins over <data_dir>/CLINICIAN.md.
        let explicit = tmp.join("custom").join("PREF.md");
        std::fs::create_dir_all(explicit.parent().unwrap()).unwrap();
        std::fs::write(&explicit, "偏好：回复使用中文要点。").unwrap();
        let explicit_state = clinician_test_state_with_config(AppConfig {
            data_dir: Some(data_dir.clone()),
            instructions: Some(explicit.clone()),
            ..AppConfig::default()
        });
        let view = collect_clinician_view(&explicit_state);
        let expected_explicit = display_clean_path(&explicit);
        assert_eq!(view.path.as_deref(), Some(expected_explicit.as_str()));
        assert!(view.exists);
        assert_eq!(view.content.as_deref(), Some("偏好：回复使用中文要点。"));
        let rendered = render_clinician_view(&view, &explicit_state.palette);
        assert!(rendered.contains("偏好：回复使用中文要点。"));
        assert!(!rendered.contains(&expected_default));

        // Neither data_dir nor --instructions: no resolved path.
        let unconfigured = clinician_test_state_with_config(AppConfig::default());
        let view = collect_clinician_view(&unconfigured);
        assert!(view.path.is_none());
        let rendered = render_clinician_view(&view, &unconfigured.palette);
        assert!(rendered.contains("--instructions"));
        assert!(!rendered.contains("文件不存在，暂无内容"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn editor_command_tokenizer_and_placeholder_creation_never_launch_an_editor() {
        let (program, args) = parse_editor_command(Some("code --wait")).unwrap();
        assert_eq!(program, "code");
        assert_eq!(args, vec!["--wait"]);

        let (program, args) = parse_editor_command(Some(
            "\"C:\\Program Files\\Microsoft VS Code\\Code.exe\" --wait",
        ))
        .unwrap();
        assert_eq!(program, "C:\\Program Files\\Microsoft VS Code\\Code.exe");
        assert_eq!(args, vec!["--wait"]);

        let (program, args) = parse_editor_command(Some("vim -c 'set number' -f")).unwrap();
        assert_eq!(program, "vim");
        assert_eq!(args, vec!["-c", "set number", "-f"]);

        let (program, args) = parse_editor_command(Some("q -c \"say \\\"hi\\\"\" end")).unwrap();
        assert_eq!(program, "q");
        assert_eq!(args, vec!["-c", "say \"hi\"", "end"]);

        let (program, args) =
            parse_editor_command(Some("\\\\server\\share\\editor.exe --fast")).unwrap();
        assert_eq!(program, "\\\\server\\share\\editor.exe");
        assert_eq!(args, vec!["--fast"]);

        let missing = parse_editor_command(None).unwrap_err();
        assert!(missing.contains("EDITOR"));
        assert!(parse_editor_command(Some("   ")).is_err());
        assert!(parse_editor_command(Some("\"unclosed"))
            .unwrap_err()
            .contains("未闭合"));

        let tmp = std::env::temp_dir().join(format!(
            "cos_cmd_clinician_placeholder_{}",
            uuid::Uuid::new_v4()
        ));
        let path = tmp.join("nested").join("CLINICIAN.md");
        assert!(ensure_clinician_placeholder(&path).unwrap());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "只写个人偏好，不写患者事实。\n"
        );
        std::fs::write(&path, "已有偏好").unwrap();
        assert!(!ensure_clinician_placeholder(&path).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "已有偏好");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn write_test_skill_plugin(
        root: &Path,
        plugin: &str,
        skill_dir: &str,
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
        let dir = plugin_dir.join("skills").join(skill_dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {skill_name}\ndescription: 测试技能\n---\n{body}"),
        )
        .unwrap();
    }

    #[test]
    fn parse_skill_slash_input_splits_exact_name_from_user_task() {
        assert_eq!(
            parse_skill_slash_input("/alpha:unique 请评估 这名患者"),
            Some(("alpha:unique".to_string(), "请评估 这名患者".to_string()))
        );
        assert_eq!(
            parse_skill_slash_input("/unique"),
            Some(("unique".to_string(), String::new()))
        );
        assert_eq!(
            parse_skill_slash_input("/alpha:unique\t  多行\n任务 "),
            Some(("alpha:unique".to_string(), "多行\n任务".to_string()))
        );
        assert_eq!(parse_skill_slash_input("/"), None);
        assert_eq!(parse_skill_slash_input("/  没有名称"), None);
        assert_eq!(parse_skill_slash_input("alpha:unique"), None);
    }

    #[test]
    fn skill_invocation_prompt_contains_verbatim_body_then_user_task() {
        let body = "---\nname: unique\n---\n# 技能正文\n第一行";
        let prompt = build_skill_invocation_prompt("alpha:unique", body, "请完成查体评估");
        let header = prompt.find("[用户主动调用技能 `alpha:unique`]").unwrap();
        let body_pos = prompt.find(body).unwrap();
        let task_pos = prompt.rfind("请完成查体评估").unwrap();
        assert!(header < body_pos && body_pos < task_pos);
        assert!(prompt.contains("用户任务:\n请完成查体评估"));
        assert_eq!(prompt.matches("# 技能正文").count(), 1);

        let no_task = build_skill_invocation_prompt("alpha:unique", "BODY", "");
        assert!(no_task.contains("用户任务:（未提供）"));
        assert_eq!(no_task.matches("BODY").count(), 1);
    }

    #[test]
    fn skill_slash_resolution_is_exact_qualified_or_unique_short_and_rejects_ambiguous() {
        let tmp =
            std::env::temp_dir().join(format!("cos_cmd_skill_resolve_{}", uuid::Uuid::new_v4()));
        let plugins_root = tmp.join("plugins");
        write_test_skill_plugin(
            &plugins_root,
            "alpha",
            "shared",
            "shared",
            "ALPHA_SHARED_BODY",
        );
        write_test_skill_plugin(
            &plugins_root,
            "beta",
            "shared",
            "shared",
            "BETA_SHARED_BODY",
        );
        write_test_skill_plugin(
            &plugins_root,
            "alpha",
            "unique",
            "unique",
            "UNIQUE_SKILL_BODY\nsecond line",
        );
        let registry = PluginRegistry::load(Some(&plugins_root), true);

        let qualified =
            match resolve_skill_slash_invocation(&registry, "alpha:unique", "评估这名患者") {
                SkillSlashOutcome::RunTurn(prompt) => prompt,
                other => panic!("unexpected outcome: {other:?}"),
            };
        assert!(qualified.contains("[用户主动调用技能 `alpha:unique`]"));
        assert!(qualified.contains("UNIQUE_SKILL_BODY\nsecond line"));
        assert!(qualified.contains("用户任务:\n评估这名患者"));

        let short = match resolve_skill_slash_invocation(&registry, "unique", "") {
            SkillSlashOutcome::RunTurn(prompt) => prompt,
            other => panic!("unexpected outcome: {other:?}"),
        };
        assert!(short.contains("[用户主动调用技能 `alpha:unique`]"));
        assert!(short.contains("用户任务:（未提供）"));

        let ambiguous = match resolve_skill_slash_invocation(&registry, "shared", "任务") {
            SkillSlashOutcome::Rejected(message) => message,
            other => panic!("unexpected outcome: {other:?}"),
        };
        assert!(ambiguous.contains("alpha:shared"));
        assert!(ambiguous.contains("beta:shared"));

        // Prefix / fuzzy names are never resolved.
        for fuzzy in ["uniq", "alpha:uni", "shared:extra"] {
            assert!(matches!(
                resolve_skill_slash_invocation(&registry, fuzzy, ""),
                SkillSlashOutcome::Rejected(_)
            ));
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn slash_command_falls_back_to_skill_turn_and_keeps_builtin_priority() {
        use crate::config::AppConfig;

        let tmp =
            std::env::temp_dir().join(format!("cos_cmd_skill_slash_{}", uuid::Uuid::new_v4()));
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let plugins_root = data_dir.join("plugins");
        write_test_skill_plugin(
            &plugins_root,
            "alpha",
            "shared",
            "shared",
            "ALPHA_SHARED_BODY",
        );
        write_test_skill_plugin(
            &plugins_root,
            "beta",
            "shared",
            "shared",
            "BETA_SHARED_BODY",
        );
        write_test_skill_plugin(
            &plugins_root,
            "alpha",
            "unique",
            "unique",
            "UNIQUE_SKILL_BODY",
        );
        write_test_skill_plugin(&plugins_root, "alpha", "help", "help", "HELP_SKILL_BODY");
        let mut state = clinician_test_state_with_config(AppConfig {
            data_dir: Some(data_dir.clone()),
            ..AppConfig::default()
        });
        let mut rl = Editor::<SlashHelper, DefaultHistory>::new().unwrap();

        match handle_slash_command("/alpha:unique 请完成评估", &mut state, &mut rl).await {
            SlashOutcome::RunTurn(prompt) => {
                assert!(prompt.contains("[用户主动调用技能 `alpha:unique`]"));
                assert!(prompt.contains("UNIQUE_SKILL_BODY"));
                assert!(prompt.contains("请完成评估"));
            }
            _ => panic!("exact qualified skill should produce a normal user turn"),
        }
        match handle_slash_command("/unique", &mut state, &mut rl).await {
            SlashOutcome::RunTurn(prompt) => assert!(prompt.contains("UNIQUE_SKILL_BODY")),
            _ => panic!("globally unique short skill name should resolve"),
        }
        // Ambiguous short names and fuzzy/absent names never produce a turn.
        for line in ["/shared 任务", "/uniq", "/alpha:uni", "/missing"] {
            assert!(matches!(
                handle_slash_command(line, &mut state, &mut rl).await,
                SlashOutcome::Continue
            ));
        }
        // A loaded skill named `help` must not shadow the built-in command.
        assert!(matches!(
            handle_slash_command("/help", &mut state, &mut rl).await,
            SlashOutcome::Continue
        ));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ---- Phase 7.5 L2: cached turn-state cleanup on successful switches ----

    fn l2_pending_attachment() -> AttachmentRef {
        let sha256 = "a".repeat(64);
        AttachmentRef {
            id: format!("{sha256}.txt"),
            filename: "staged.txt".to_string(),
            mime_type: "text/plain".to_string(),
            sha256,
            bytes: 3,
            kind: crate::protocol::AttachmentKind::File,
            file_count: None,
        }
    }

    fn l2_state_with_config(config: crate::config::AppConfig, session_id: &str) -> ReplState {
        let mut state = clinician_test_state_with_config(config);
        state.session_id = session_id.to_string();
        state.last_reply = Some("上一轮正式回复".to_string());
        state.pending_attachments = vec![l2_pending_attachment()];
        state
    }

    fn l2_temp_data_dir(tag: &str) -> (PathBuf, PathBuf) {
        let tmp = std::env::temp_dir().join(format!("cos_cmd_l2_{tag}_{}", uuid::Uuid::new_v4()));
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        (tmp, data_dir)
    }

    fn data_dir_config(data_dir: &Path) -> crate::config::AppConfig {
        crate::config::AppConfig {
            data_dir: Some(data_dir.to_path_buf()),
            ..crate::config::AppConfig::default()
        }
    }

    #[test]
    fn switch_cleanup_helper_returns_exactly_one_yellow_notice_only_when_pending() {
        use crate::config::{AppConfig, ColorMode};

        assert_eq!(pending_attachments_cleared_notice(0), None);
        assert_eq!(
            pending_attachments_cleared_notice(2).as_deref(),
            Some("已切换病例/会话，已清空 2 个未发送的暂存附件。")
        );

        let palette = AnsiPalette::for_stdout(ColorMode::Always);
        let mut state = clinician_test_state_with_config(AppConfig::default());
        state.palette = palette;
        state.last_reply = Some("旧回复".to_string());
        state.pending_attachments = vec![l2_pending_attachment(), l2_pending_attachment()];

        let notice = state
            .clear_turn_caches_after_switch()
            .expect("pending attachments must produce a notice");
        assert!(state.last_reply.is_none());
        assert!(state.pending_attachments.is_empty());
        // Exactly one yellow line: one ANSI yellow wrapper, no embedded newline.
        assert_eq!(
            notice,
            palette.yellow("已切换病例/会话，已清空 2 个未发送的暂存附件。")
        );
        assert!(notice.starts_with("\u{1b}[33m"));
        assert!(notice.ends_with("\u{1b}[0m"));
        assert!(!notice.contains('\n'));
        assert_eq!(notice.matches("\u{1b}[33m").count(), 1);

        // Nothing pending => no notice, caches still cleared.
        state.last_reply = Some("旧回复".to_string());
        assert_eq!(state.clear_turn_caches_after_switch(), None);
        assert!(state.last_reply.is_none());
        assert!(state.pending_attachments.is_empty());
    }

    #[tokio::test]
    async fn slash_clear_and_reset_clear_cached_reply_pending_and_mint_new_session() {
        use crate::config::AppConfig;

        for line in ["/clear", "/reset"] {
            let mut state = l2_state_with_config(AppConfig::default(), "sess-before-reset");
            let mut rl = Editor::<SlashHelper, DefaultHistory>::new().unwrap();
            let outcome = handle_slash_command(line, &mut state, &mut rl).await;
            assert!(matches!(outcome, SlashOutcome::Continue));
            assert!(state.last_reply.is_none(), "{line} must clear last_reply");
            assert!(
                state.pending_attachments.is_empty(),
                "{line} must clear pending_attachments"
            );
            assert_ne!(state.session_id, "sess-before-reset", "{line}");
        }
    }

    #[tokio::test]
    async fn slash_case_new_success_clears_cached_turn_state_and_mints_session() {
        let (tmp, data_dir) = l2_temp_data_dir("case_new_ok");
        let mut state = l2_state_with_config(data_dir_config(&data_dir), "sess-before-new");
        let mut rl = Editor::<SlashHelper, DefaultHistory>::new().unwrap();

        handle_slash_command("/case new 新病例 visit-init", &mut state, &mut rl).await;

        let case_id = state.active_case_id.clone().expect("case must be bound");
        assert_eq!(state.active_case_name.as_deref(), Some("新病例"));
        assert_eq!(state.active_branch.as_deref(), Some("visit-init"));
        assert_ne!(state.session_id, "sess-before-new");
        assert!(state.last_reply.is_none());
        assert!(state.pending_attachments.is_empty());
        assert!(state.engine.find_case_repo(&case_id).is_ok());

        // `create_case` Ok followed by a branch-creation failure is still a successful
        // case switch: caches are cleared and the case stays bound [main read-only].
        let mut branch_fail =
            l2_state_with_config(data_dir_config(&data_dir), "sess-before-branch-fail");
        handle_slash_command("/case new 分支失败病例 main", &mut branch_fail, &mut rl).await;
        assert!(branch_fail.active_branch.is_none());
        assert!(branch_fail.active_case_id.is_some());
        assert!(branch_fail.last_reply.is_none());
        assert!(branch_fail.pending_attachments.is_empty());
        assert_ne!(branch_fail.session_id, "sess-before-branch-fail");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn slash_case_new_failures_keep_cached_reply_pending_and_session() {
        let (tmp, data_dir) = l2_temp_data_dir("case_new_fail");
        let mut rl = Editor::<SlashHelper, DefaultHistory>::new().unwrap();

        // Missing argument and malformed quoted argument.
        for line in ["/case new", "/case new \"unclosed"] {
            let mut state = l2_state_with_config(data_dir_config(&data_dir), "sess-new-fail");
            handle_slash_command(line, &mut state, &mut rl).await;
            assert_eq!(
                state.last_reply.as_deref(),
                Some("上一轮正式回复"),
                "{line}"
            );
            assert_eq!(state.pending_attachments.len(), 1, "{line}");
            assert_eq!(state.session_id, "sess-new-fail", "{line}");
            assert!(state.active_case_id.is_none(), "{line}");
        }

        // `create_case` Err (no data_dir configured).
        let mut state = l2_state_with_config(crate::config::AppConfig::default(), "sess-new-fail");
        handle_slash_command("/case new 无法创建", &mut state, &mut rl).await;
        assert_eq!(state.last_reply.as_deref(), Some("上一轮正式回复"));
        assert_eq!(state.pending_attachments.len(), 1);
        assert_eq!(state.session_id, "sess-new-fail");
        assert!(state.active_case_id.is_none());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn slash_case_use_success_paths_clear_caches_including_same_case_and_missing_branch() {
        let (tmp, data_dir) = l2_temp_data_dir("case_use_ok");
        let mut state = l2_state_with_config(data_dir_config(&data_dir), "sess-use-before");
        let case_a = state.engine.create_case("病例甲").unwrap();
        state
            .engine
            .create_branch(&case_a.case_id, "visit-a")
            .unwrap();
        let case_b = state.engine.create_case("病例乙").unwrap();
        state
            .engine
            .create_branch(&case_b.case_id, "visit-b")
            .unwrap();
        let mut rl = Editor::<SlashHelper, DefaultHistory>::new().unwrap();

        // Switch to another case (auto-picks its only working branch).
        handle_slash_command(
            &format!("/case use {}", case_b.case_id),
            &mut state,
            &mut rl,
        )
        .await;
        assert_eq!(
            state.active_case_id.as_deref(),
            Some(case_b.case_id.as_str())
        );
        assert_eq!(state.active_branch.as_deref(), Some("visit-b"));
        assert_ne!(state.session_id, "sess-use-before");
        assert!(state.last_reply.is_none());
        assert!(state.pending_attachments.is_empty());

        // Re-bind the same case (currently case_b) with explicit branch: still a new session.
        state.last_reply = Some("旧回复".to_string());
        state.pending_attachments = vec![l2_pending_attachment()];
        let before_same = state.session_id.clone();
        handle_slash_command(
            &format!("/case use {} visit-b", case_b.case_id),
            &mut state,
            &mut rl,
        )
        .await;
        assert_eq!(
            state.active_case_id.as_deref(),
            Some(case_b.case_id.as_str())
        );
        assert_eq!(state.active_branch.as_deref(), Some("visit-b"));
        assert_ne!(state.session_id, before_same);
        assert!(state.last_reply.is_none());
        assert!(state.pending_attachments.is_empty());

        // Re-bind the same case again without a branch arg: auto-picks its only
        // working branch, mints a new session, and clears caches.
        state.last_reply = Some("旧回复".to_string());
        state.pending_attachments = vec![l2_pending_attachment()];
        let before_same_auto = state.session_id.clone();
        handle_slash_command(
            &format!("/case use {}", case_b.case_id),
            &mut state,
            &mut rl,
        )
        .await;
        assert_eq!(
            state.active_case_id.as_deref(),
            Some(case_b.case_id.as_str())
        );
        assert_eq!(state.active_branch.as_deref(), Some("visit-b"));
        assert_ne!(state.session_id, before_same_auto);
        assert!(state.last_reply.is_none());
        assert!(state.pending_attachments.is_empty());

        // Switch to case_a; missing branch is still a successful case switch.
        state.last_reply = Some("旧回复".to_string());
        state.pending_attachments = vec![l2_pending_attachment()];
        let before_missing_branch = state.session_id.clone();
        handle_slash_command(
            &format!("/case use {} no-such-branch", case_a.case_id),
            &mut state,
            &mut rl,
        )
        .await;
        assert_eq!(
            state.active_case_id.as_deref(),
            Some(case_a.case_id.as_str())
        );
        assert!(state.active_branch.is_none());
        assert_ne!(state.session_id, before_missing_branch);
        assert!(state.last_reply.is_none());
        assert!(state.pending_attachments.is_empty());

        // Explicit `main` read-only view is also a successful switch.
        state.last_reply = Some("旧回复".to_string());
        state.pending_attachments = vec![l2_pending_attachment()];
        let before_main = state.session_id.clone();
        handle_slash_command(
            &format!("/case use {} main", case_a.case_id),
            &mut state,
            &mut rl,
        )
        .await;
        assert_eq!(
            state.active_case_id.as_deref(),
            Some(case_a.case_id.as_str())
        );
        assert_eq!(state.active_branch.as_deref(), Some("main"));
        assert_ne!(state.session_id, before_main);
        assert!(state.last_reply.is_none());
        assert!(state.pending_attachments.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn slash_case_use_failures_and_list_keep_cached_reply_pending_and_session() {
        let (tmp, data_dir) = l2_temp_data_dir("case_use_fail");
        let seed = clinician_test_state_with_config(data_dir_config(&data_dir));
        seed.engine.create_case("已存在病例").unwrap();
        let mut rl = Editor::<SlashHelper, DefaultHistory>::new().unwrap();

        for line in [
            "/case use nonexistent",
            "/case use deadbeef",
            "/case use \"unclosed",
            "/case use",
            "/case list",
            "/case",
        ] {
            let mut state = l2_state_with_config(data_dir_config(&data_dir), "sess-use-fail");
            handle_slash_command(line, &mut state, &mut rl).await;
            assert_eq!(
                state.last_reply.as_deref(),
                Some("上一轮正式回复"),
                "{line}"
            );
            assert_eq!(state.pending_attachments.len(), 1, "{line}");
            assert_eq!(state.session_id, "sess-use-fail", "{line}");
            assert!(state.active_case_id.is_none(), "{line}");
        }

        // Missing cases root (fresh data_dir) also retains everything on failure.
        let (tmp2, data_dir2) = l2_temp_data_dir("case_use_empty");
        let mut state = l2_state_with_config(data_dir_config(&data_dir2), "sess-use-empty");
        handle_slash_command("/case use deadbeef", &mut state, &mut rl).await;
        assert_eq!(state.last_reply.as_deref(), Some("上一轮正式回复"));
        assert_eq!(state.pending_attachments.len(), 1);
        assert_eq!(state.session_id, "sess-use-empty");
        assert!(state.active_case_id.is_none());

        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::remove_dir_all(&tmp2);
    }

    #[tokio::test]
    async fn slash_case_clear_clears_caches_and_unbinds_case() {
        let (tmp, data_dir) = l2_temp_data_dir("case_clear");
        let mut state = l2_state_with_config(data_dir_config(&data_dir), "sess-case-clear-before");
        let case = state.engine.create_case("待解绑病例").unwrap();
        state
            .engine
            .create_branch(&case.case_id, "visit-a")
            .unwrap();
        state.active_case_id = Some(case.case_id.clone());
        state.active_case_name = Some(case.name.clone());
        state.active_branch = Some("visit-a".to_string());
        let mut rl = Editor::<SlashHelper, DefaultHistory>::new().unwrap();

        handle_slash_command("/case clear", &mut state, &mut rl).await;
        assert!(state.active_case_id.is_none());
        assert!(state.active_case_name.is_none());
        assert!(state.active_branch.is_none());
        assert_ne!(state.session_id, "sess-case-clear-before");
        assert!(state.last_reply.is_none());
        assert!(state.pending_attachments.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn slash_resume_success_clears_caches_while_bad_id_and_list_keep_them() {
        let (tmp, data_dir) = l2_temp_data_dir("resume");
        let mut state = clinician_test_state_with_config(data_dir_config(&data_dir));
        state.session_id = "sess-target".to_string();
        complete_mock_turn_for_snapshot(&state).await;
        let saved = state.engine.list_sessions(None, None).unwrap();
        assert!(
            saved.iter().any(|sid| sid == "sess-target"),
            "mock turn must persist sess-target, got {saved:?}"
        );
        let mut rl = Editor::<SlashHelper, DefaultHistory>::new().unwrap();

        // Bare list, missing id, and invalid id are failures/list paths: keep everything.
        for line in ["/resume", "/resume bad-id", "/resume no/such"] {
            let mut probe = l2_state_with_config(data_dir_config(&data_dir), "sess-current");
            handle_slash_command(line, &mut probe, &mut rl).await;
            assert_eq!(
                probe.last_reply.as_deref(),
                Some("上一轮正式回复"),
                "{line}"
            );
            assert_eq!(probe.pending_attachments.len(), 1, "{line}");
            assert_eq!(probe.session_id, "sess-current", "{line}");
        }

        // Valid id: restored session, caches cleared.
        state.session_id = "sess-current".to_string();
        state.last_reply = Some("上一轮正式回复".to_string());
        state.pending_attachments = vec![l2_pending_attachment()];
        handle_slash_command("/resume sess-target", &mut state, &mut rl).await;
        assert_eq!(state.session_id, "sess-target");
        assert!(state.last_reply.is_none());
        assert!(state.pending_attachments.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn branch_commands_never_clear_cached_reply_pending_or_session() {
        let (tmp, data_dir) = l2_temp_data_dir("branch_keep");
        let mut state = l2_state_with_config(data_dir_config(&data_dir), "sess-branch");
        let case = state.engine.create_case("分支病例").unwrap();
        state
            .engine
            .create_branch(&case.case_id, "visit-a")
            .unwrap();
        state
            .engine
            .create_branch(&case.case_id, "visit-b")
            .unwrap();
        state.active_case_id = Some(case.case_id.clone());
        state.active_case_name = Some(case.name.clone());
        state.active_branch = Some("visit-a".to_string());
        let mut rl = Editor::<SlashHelper, DefaultHistory>::new().unwrap();

        for line in [
            "/branch new visit-c",
            "/branch use visit-b",
            "/branch use main",
            "/branch delete visit-c",
            "/branch list",
            "/branch use visit-a",
            "/branch delete visit-b",
        ] {
            handle_slash_command(line, &mut state, &mut rl).await;
            assert_eq!(
                state.last_reply.as_deref(),
                Some("上一轮正式回复"),
                "{line}"
            );
            assert_eq!(state.pending_attachments.len(), 1, "{line}");
            assert_eq!(state.session_id, "sess-branch", "{line}");
        }
        assert_eq!(state.active_branch.as_deref(), Some("visit-a"));

        // Deleting the active branch returns to main; caches and session still stay.
        state
            .engine
            .create_branch(&case.case_id, "visit-d")
            .unwrap();
        handle_slash_command("/branch use visit-d", &mut state, &mut rl).await;
        handle_slash_command("/branch delete visit-d", &mut state, &mut rl).await;
        assert_eq!(state.active_branch.as_deref(), Some("main"));
        assert_eq!(state.last_reply.as_deref(), Some("上一轮正式回复"));
        assert_eq!(state.pending_attachments.len(), 1);
        assert_eq!(state.session_id, "sess-branch");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ---- Phase 7.5 9b: /clinician edit placeholder cleanup on every outcome ----

    fn editor_tmp_path(tag: &str) -> (PathBuf, PathBuf) {
        let tmp = std::env::temp_dir().join(format!("cos_cmd_9b_{tag}_{}", uuid::Uuid::new_v4()));
        let path = tmp.join("nested").join("CLINICIAN.md");
        (tmp, path)
    }

    #[test]
    fn clinician_placeholder_is_unwritten_only_for_blank_or_hint() {
        assert!(clinician_placeholder_is_unwritten(""));
        assert!(clinician_placeholder_is_unwritten(" \r\n\t "));
        assert!(clinician_placeholder_is_unwritten(
            CLINICIAN_PREFERENCE_HINT
        ));
        assert!(clinician_placeholder_is_unwritten(&format!(
            "{CLINICIAN_PREFERENCE_HINT}\n"
        )));
        assert!(clinician_placeholder_is_unwritten(&format!(
            "  {CLINICIAN_PREFERENCE_HINT}  \n"
        )));
        assert!(!clinician_placeholder_is_unwritten(
            "偏好：回复保持简练。\n"
        ));
        assert!(!clinician_placeholder_is_unwritten(&format!(
            "{CLINICIAN_PREFERENCE_HINT}\n偏好：回复保持简练。\n"
        )));
    }

    #[test]
    fn clinician_editor_full_chain_invalid_editor_launch_failure_cleans_placeholder() {
        let (tmp, data_dir) = l2_temp_data_dir("9b_full_chain");
        let state = clinician_test_state_with_config(data_dir_config(&data_dir));
        let path = data_dir.join("CLINICIAN.md");
        assert!(!path.exists());

        // Full chain without spawning: resolve path -> parse `$EDITOR` -> ensure
        // placeholder -> injected launcher returns a spawn Err -> cleanup.
        let outcome = edit_clinician_file_with_editor_env(
            &state,
            Some("no-such-editor --wait"),
            |program, args, editor_path| {
                assert_eq!(program, "no-such-editor");
                assert_eq!(args, vec!["--wait".to_string()]);
                assert_eq!(editor_path, path.as_path());
                assert_eq!(
                    std::fs::read_to_string(editor_path).unwrap(),
                    format!("{CLINICIAN_PREFERENCE_HINT}\n"),
                    "placeholder must exist before the launch attempt"
                );
                EditorRunOutcome::LaunchFailed("program not found".to_string())
            },
        );
        assert!(matches!(outcome, Some(EditorRunOutcome::LaunchFailed(_))));
        assert!(
            !path.exists(),
            "placeholder must be cleaned after a launch failure"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn clinician_editor_missing_editor_env_never_creates_placeholder() {
        let (tmp, data_dir) = l2_temp_data_dir("9b_no_editor");
        let state = clinician_test_state_with_config(data_dir_config(&data_dir));
        let path = data_dir.join("CLINICIAN.md");
        let mut launched = false;

        let outcome = edit_clinician_file_with_editor_env(&state, None, |_, _, _| {
            launched = true;
            EditorRunOutcome::ExitedSuccess
        });
        assert!(outcome.is_none());
        assert!(!launched);
        assert!(!path.exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn clinician_editor_nonzero_exit_without_edits_cleans_created_placeholder() {
        let (tmp, path) = editor_tmp_path("nonzero");
        let p = AnsiPalette::for_stdout(crate::config::ColorMode::Never);
        assert!(!path.exists());
        let outcome = edit_clinician_file_with(&path, "fake-editor", &p, |editor_path| {
            assert_eq!(
                std::fs::read_to_string(editor_path).unwrap(),
                format!("{CLINICIAN_PREFERENCE_HINT}\n")
            );
            EditorRunOutcome::ExitedNonZero("exit status: 1".to_string())
        });
        assert_eq!(
            outcome,
            Some(EditorRunOutcome::ExitedNonZero(
                "exit status: 1".to_string()
            ))
        );
        assert!(
            !path.exists(),
            "placeholder must be cleaned after a non-zero editor exit"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn clinician_editor_success_without_edits_cleans_created_placeholder() {
        let (tmp, path) = editor_tmp_path("unchanged");
        let p = AnsiPalette::for_stdout(crate::config::ColorMode::Never);
        assert!(!path.exists());
        let outcome = edit_clinician_file_with(&path, "fake-editor", &p, |editor_path| {
            assert_eq!(
                std::fs::read_to_string(editor_path).unwrap(),
                format!("{CLINICIAN_PREFERENCE_HINT}\n")
            );
            EditorRunOutcome::ExitedSuccess
        });
        assert_eq!(outcome, Some(EditorRunOutcome::ExitedSuccess));
        assert!(
            !path.exists(),
            "unchanged hint-only placeholder must be cleaned after normal exit"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn clinician_editor_keeps_user_modified_content_for_every_outcome() {
        let p = AnsiPalette::for_stdout(crate::config::ColorMode::Never);
        let outcomes = [
            EditorRunOutcome::ExitedSuccess,
            EditorRunOutcome::ExitedNonZero("exit status: 1".to_string()),
            EditorRunOutcome::LaunchFailed("spawn failed".to_string()),
        ];
        for (idx, outcome) in outcomes.into_iter().enumerate() {
            let (tmp, path) = editor_tmp_path(&format!("modified_{idx}"));
            let saved = "偏好：回复保持简练，先给结论。\n";
            let expected_outcome = outcome.clone();
            let got = edit_clinician_file_with(&path, "fake-editor", &p, move |editor_path| {
                assert!(editor_path.is_file(), "placeholder created before editing");
                std::fs::write(editor_path, saved).unwrap();
                outcome
            });
            assert_eq!(got, Some(expected_outcome));
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                saved,
                "user-modified content must be kept ({idx})"
            );
            let _ = std::fs::remove_dir_all(&tmp);
        }
    }

    #[test]
    fn clinician_editor_never_deletes_preexisting_file_even_when_blank_or_hint() {
        let p = AnsiPalette::for_stdout(crate::config::ColorMode::Never);
        let cases = [
            (
                format!("{CLINICIAN_PREFERENCE_HINT}\n"),
                EditorRunOutcome::ExitedSuccess,
            ),
            (String::new(), EditorRunOutcome::ExitedSuccess),
            (
                format!("{CLINICIAN_PREFERENCE_HINT}\n"),
                EditorRunOutcome::ExitedNonZero("exit status: 1".to_string()),
            ),
            (
                " \n\t".to_string(),
                EditorRunOutcome::LaunchFailed("spawn failed".to_string()),
            ),
            (
                "已有偏好：回复简练。\n".to_string(),
                EditorRunOutcome::ExitedSuccess,
            ),
        ];
        for (idx, (content, outcome)) in cases.into_iter().enumerate() {
            let (tmp, path) = editor_tmp_path(&format!("preexisting_{idx}"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &content).unwrap();
            let expected_outcome = outcome.clone();
            let content_for_launch = content.clone();
            let got = edit_clinician_file_with(&path, "fake-editor", &p, move |editor_path| {
                assert_eq!(
                    std::fs::read_to_string(editor_path).unwrap(),
                    content_for_launch,
                    "pre-existing file must be handed to the editor untouched"
                );
                outcome
            });
            assert_eq!(got, Some(expected_outcome));
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                content,
                "pre-existing file must never be deleted or rewritten ({idx})"
            );
            // Direct guard: created_placeholder=false is always a no-op.
            assert!(!cleanup_clinician_placeholder(&path, false).unwrap());
            assert!(path.exists());
            let _ = std::fs::remove_dir_all(&tmp);
        }
    }
}

pub(crate) fn config_source_label(src: ConfigSource) -> &'static str {
    match src {
        ConfigSource::Explicit => "命令行/环境变量显式指定",
        ConfigSource::SavedConfig => "本地 config.json 已保存",
        ConfigSource::AutoDetectedEnv => "环境变量自动识别",
        ConfigSource::Unconfigured => "未配置",
    }
}

pub(crate) fn api_key_source_label(src: &str) -> &str {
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
