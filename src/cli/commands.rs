use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use luoyin_daemon::{
    DaemonEngine, MergeBranchInput, ProbeProviderInput, UpdateProviderConfigInput,
};
use luoyin_ledger::CheckStatus;
use luoyin_runtime::{AttachmentRef, ProviderKind, SkillLookupError};
use uuid::Uuid;

use crate::config::provider_kind_label;
use crate::distro::{
    ALLOWED_CLINICAL_ENCOUNTERS, TRAILER_CLINICAL_ENCOUNTER, collect_doctor_report,
};

use super::attach::{attach_local_file, format_pending_attachments};
use super::doctor::render_doctor_report;
use super::render::{
    AnsiPalette, render_branch_files, render_branch_preview, render_branches_list,
    render_ledger_detail, render_ledgers_list, render_main_history, render_merge_outcome,
    render_plugins_list, render_timeline,
};

/// Result of executing one `/` slash command inside the clinical REPL.
pub enum SlashOutcome {
    Continue,
    Exit,
    /// Expand a `/<skill>` invocation into a user chat prompt sent to the model.
    SendPrompt(String),
}

/// Active interactive REPL state backed by a [`DaemonEngine`].
pub struct ReplState {
    pub engine: Arc<DaemonEngine>,
    pub active_ledger_id: Option<String>,
    pub active_ledger_name: Option<String>,
    pub active_branch: Option<String>,
    pub session_id: String,
    pub pending_attachments: Vec<AttachmentRef>,
    pub last_assistant_reply: Option<String>,
    pub palette: AnsiPalette,
}

impl ReplState {
    pub fn new(
        engine: Arc<DaemonEngine>,
        active_ledger_id: Option<String>,
        active_ledger_name: Option<String>,
        active_branch: Option<String>,
        session_id: String,
        palette: AnsiPalette,
    ) -> Self {
        Self {
            engine,
            active_ledger_id,
            active_ledger_name,
            active_branch,
            session_id,
            pending_attachments: Vec::new(),
            last_assistant_reply: None,
            palette,
        }
    }

    pub fn prompt_label(&self) -> String {
        let mut parts = Vec::new();
        if let Some(name) = self.active_ledger_name.as_deref() {
            parts.push(name.to_string());
        } else if let Some(id) = self.active_ledger_id.as_deref() {
            parts.push(id.chars().take(8).collect());
        }
        if let Some(br) = self.active_branch.as_deref() {
            parts.push(br.to_string());
        }
        let att = if self.pending_attachments.is_empty() {
            String::new()
        } else {
            format!(" 📎{}", self.pending_attachments.len())
        };
        if parts.is_empty() {
            format!("clinical-os{att}> ")
        } else {
            format!("clinical-os [{}]{att}> ", parts.join("/"))
        }
    }

    pub fn clear_pending_attachments(&mut self) {
        if !self.pending_attachments.is_empty() {
            let n = self.pending_attachments.len();
            self.pending_attachments.clear();
            println!(
                "{}",
                self.palette.dim(&format!("（已清空 {n} 个暂存附件）"))
            );
        }
    }
}

/// Dispatch a `/...` slash command (including `/<skill>` invocations).
pub async fn handle_slash_command(line: &str, state: &mut ReplState) -> SlashOutcome {
    let trimmed = line.trim();
    let without_slash = trimmed.strip_prefix('/').unwrap_or(trimmed);
    let (cmd, rest) = split_first_arg_and_rest(without_slash);
    let cmd_lower = cmd.to_ascii_lowercase();

    match cmd_lower.as_str() {
        "help" | "h" | "?" => print_help(&state.palette),
        "exit" | "quit" | "q" => return SlashOutcome::Exit,
        "clear" | "reset" => {
            state.engine.reset_session(
                state.active_ledger_id.as_deref(),
                state.active_branch.as_deref(),
                Some(&state.session_id),
            );
            state.session_id = Uuid::new_v4().to_string();
            state.clear_pending_attachments();
            println!("{}", state.palette.green("✓ 已开启新会话并清空对话上下文"));
        }
        "compact" => {
            let instruction = (!rest.is_empty()).then_some(rest);
            match state.engine.compact_session(
                state.active_ledger_id.as_deref(),
                state.active_branch.as_deref(),
                Some(&state.session_id),
                instruction,
            ) {
                Ok(res) if res.compacted => println!(
                    "{}",
                    state.palette.green(&format!(
                        "✓ 已压缩会话（epoch={}，折叠 {} 条，保留 {} 条）",
                        res.epoch, res.folded_messages, res.kept_messages
                    ))
                ),
                Ok(res) => println!(
                    "{}",
                    state
                        .palette
                        .dim(res.message.as_deref().unwrap_or("暂无需压缩"))
                ),
                Err(err) => eprintln!("{}", state.palette.red(&format!("压缩失败: {err}"))),
            }
        }
        "doctor" => {
            let report = collect_doctor_report(
                &state.engine,
                state.active_ledger_id.as_deref(),
                state.active_branch.as_deref(),
                Some(&state.session_id),
            )
            .await;
            println!("{}", render_doctor_report(&report, &state.palette));
        }
        "mcp" => handle_mcp_cmd(rest, state).await,
        "plugins" => {
            let ws = state.engine.workspace_status();
            println!("{}", render_plugins_list(&ws.plugins, &state.palette));
        }
        "model" => handle_model_cmd(rest, state).await,
        "source" => handle_source_cmd(rest, state),
        "case" | "ledger" => handle_case_cmd(rest, state),
        "branch" => handle_branch_cmd(rest, state),
        "files" => handle_files_cmd(state),
        "history" => handle_history_cmd(state),
        "timeline" => handle_timeline_cmd(state),
        "export" => handle_export_cmd(rest, state),
        "review" => handle_review_cmd(state),
        "merge" => handle_merge_cmd(state),
        "attach" => handle_attach_cmd(rest, state),
        "copy" => handle_copy_cmd(state),
        "clinician" => handle_clinician_cmd(rest, state),
        _ => return handle_skill_slash_cmd(cmd, rest, state),
    }

    SlashOutcome::Continue
}

pub fn print_help(p: &AnsiPalette) {
    println!(
        "{}",
        p.bold(&format!(
            "Clinical-OS v{} (LuoYin Kernel) 常用交互命令:",
            env!("CARGO_PKG_VERSION")
        ))
    );
    let items = [
        (
            "/case [list|new <名> [分支]|use <id> [分支]|clear]",
            "管理或切换当前病例账本（别名 /ledger）",
        ),
        (
            "/branch [list|new <名>|use <名>|del <名>]",
            "管理 Ring 3 工作分支",
        ),
        (
            "/files | /history | /timeline | /export [路径]",
            "查看分支文件、主链历史、双时间轴或导出 Markdown",
        ),
        (
            "/review | /merge",
            "干跑验真预览 / Ring 0 人类确认·留痕落印合入 main",
        ),
        (
            "/source [list|add <目录> [别名]|rm <别名>]",
            "挂载或管理只读真源目录（支持 @source: 补全）",
        ),
        (
            "/model [status|probe|set <kind> <model> [url] [key]|profiles|use <id>]",
            "查看、探测、热切模型或切换已保存 Profile",
        ),
        (
            "/attach [<本机路径>|clear]",
            "暂存下一轮观察域附件（同时支持 Ctrl+V/Alt+V 贴图与 @路径）",
        ),
        ("/copy", "复制最近一条助手回复到剪贴板"),
        (
            "/clinician [edit]",
            "查看或用 $EDITOR 编辑个人偏好 CLINICIAN.md",
        ),
        ("/doctor", "五段式只读环境体检（不写配置、不清锁）"),
        (
            "/plugins | /mcp [reload]",
            "查看专科 Plugin 与 MCP 观察总线工具",
        ),
        (
            "/<skill> [任务说明]",
            "主动点名调用已加载专科 Skill（支持 Tab 补全）",
        ),
        (
            "/compact [焦点] | /clear | /exit",
            "手动派生压缩、清空会话或退出",
        ),
    ];
    for (cmd, desc) in items {
        println!("  {}  {}", p.cyan(cmd), desc);
    }
}

async fn handle_mcp_cmd(rest: &str, state: &mut ReplState) {
    if rest.trim().eq_ignore_ascii_case("reload") {
        state.engine.reload_mcp().await;
        println!("{}", state.palette.green("✓ 已重载 MCP 观察总线"));
    }
    let ws = state.engine.workspace_status();
    println!(
        "MCP enabled={}  tools={}",
        ws.mcp_enabled, ws.mcp_tool_count
    );
    for w in &ws.mcp_warnings {
        println!("  {}", state.palette.yellow(&format!("⚠ {w}")));
    }
}

async fn handle_model_cmd(rest: &str, state: &mut ReplState) {
    let (sub, tail) = split_first_arg_and_rest(rest);
    match sub.to_ascii_lowercase().as_str() {
        "" | "status" => {
            let view = state.engine.provider_config_view();
            println!(
                "provider={}  model={}  base_url={}  api_key={}",
                state.palette.cyan(provider_kind_label(view.kind)),
                state.palette.bold(&view.model),
                view.base_url.as_deref().unwrap_or("-"),
                view.api_key_masked.as_deref().unwrap_or("(none)")
            );
        }
        "probe" => match state
            .engine
            .probe_provider(ProbeProviderInput::default())
            .await
        {
            Ok(res) => {
                println!(
                    "reachable={}  models={}",
                    if res.reachable {
                        state.palette.green("true")
                    } else {
                        state.palette.yellow("false")
                    },
                    res.models.len()
                );
                if let Some(m) = res.matched_model {
                    println!("  matched: {}", state.palette.green(&m.id));
                }
                if let Some(e) = res.error {
                    println!("  error: {}", state.palette.yellow(&e));
                }
            }
            Err(err) => eprintln!("{}", state.palette.red(&format!("探测失败: {err}"))),
        },
        "profiles" => match state.engine.list_provider_profiles() {
            Ok(snap) => {
                if snap.profiles.is_empty() {
                    println!("{}", state.palette.dim("（暂无已保存 Provider Profile）"));
                } else {
                    for p in snap.profiles {
                        let mark = if p.is_active { " *" } else { "" };
                        println!(
                            "  {}{}  kind={}  model={}  key={}",
                            state.palette.cyan(p.profile_id.as_deref().unwrap_or("-")),
                            mark,
                            provider_kind_label(p.kind),
                            p.model,
                            p.api_key_masked.as_deref().unwrap_or("(none)")
                        );
                    }
                }
            }
            Err(err) => eprintln!(
                "{}",
                state.palette.red(&format!("读取 Profile 失败: {err}"))
            ),
        },
        "use" => {
            let pid = tail.trim();
            if pid.is_empty() {
                eprintln!("用法: /model use <profile_id>");
                return;
            }
            match state.engine.activate_provider_profile(pid) {
                Ok(view) => println!(
                    "{}",
                    state.palette.green(&format!(
                        "✓ 已切换到 Profile '{}' ({} / {})",
                        pid,
                        provider_kind_label(view.kind),
                        view.model
                    ))
                ),
                Err(err) => eprintln!("{}", state.palette.red(&format!("切换失败: {err}"))),
            }
        }
        "set" => {
            let parts: Vec<&str> = tail.split_whitespace().collect();
            if parts.len() < 2 {
                eprintln!(
                    "用法: /model set <mock|openai-chat|openai-responses|anthropic-messages> <model> [base_url] [api_key]"
                );
                return;
            }
            let kind = match parts[0].to_ascii_lowercase().as_str() {
                "mock" => ProviderKind::Mock,
                "openai-chat" | "openai_chat" => ProviderKind::OpenAiChat,
                "openai-responses" | "openai_responses" => ProviderKind::OpenAiResponses,
                "anthropic-messages" | "anthropic_messages" | "anthropic" => {
                    ProviderKind::AnthropicMessages
                }
                other => {
                    eprintln!("未知 Provider 类型 '{other}'");
                    return;
                }
            };
            let input = UpdateProviderConfigInput {
                kind,
                model: Some(parts[1].to_string()),
                base_url: parts.get(2).map(|s| (*s).to_string()),
                api_key: parts.get(3).map(|s| (*s).to_string()),
                clear_api_key: false,
                max_tokens: None,
                anthropic_version: None,
                reasoning_effort: None,
            };
            match state.engine.update_active_provider_config(input) {
                Ok(view) => println!(
                    "{}",
                    state.palette.green(&format!(
                        "✓ 已热切至 {} / {}",
                        provider_kind_label(view.kind),
                        view.model
                    ))
                ),
                Err(err) => eprintln!("{}", state.palette.red(&format!("热切失败: {err}"))),
            }
        }
        _ => eprintln!("用法: /model [status|probe|set|profiles|use <id>]"),
    }
}

fn handle_source_cmd(rest: &str, state: &mut ReplState) {
    let (sub, tail) = split_first_arg_and_rest(rest);
    match sub.to_ascii_lowercase().as_str() {
        "" | "list" => {
            let ov = state.engine.list_source_mounts();
            println!(
                "primary: {}",
                ov.primary_root.as_deref().unwrap_or("（未设置）")
            );
            for m in ov.saved_mounts {
                println!(
                    "  source:{} -> {} ({} files)",
                    m.alias, m.path, m.file_count
                );
            }
            for m in ov.plugin_mounts {
                println!(
                    "  plugin:{} -> {} ({} files)",
                    m.alias, m.path, m.file_count
                );
            }
        }
        "add" => {
            let Some((raw_path, alias)) = parse_source_add_args(tail) else {
                eprintln!("用法: /source add <目录路径> [别名]");
                return;
            };
            match state
                .engine
                .add_source_mount(Path::new(&raw_path), alias.as_deref())
            {
                Ok(m) => println!(
                    "{}",
                    state.palette.green(&format!(
                        "✓ 已挂载只读真源 source:{} -> {} ({} files)",
                        m.alias, m.path, m.file_count
                    ))
                ),
                Err(err) => eprintln!("{}", state.palette.red(&format!("挂载失败: {err}"))),
            }
        }
        "rm" | "remove" | "del" => {
            let alias = tail.trim();
            if alias.is_empty() {
                eprintln!("用法: /source rm <别名>");
                return;
            }
            match state.engine.remove_source_mount(alias) {
                Ok(removed) => println!(
                    "{}",
                    state.palette.green(&format!("✓ 已卸载 source:{removed}"))
                ),
                Err(err) => eprintln!("{}", state.palette.red(&format!("卸载失败: {err}"))),
            }
        }
        _ => eprintln!("用法: /source [list|add <目录> [别名]|rm <别名>]"),
    }
}

fn handle_case_cmd(rest: &str, state: &mut ReplState) {
    let (sub, tail) = split_first_arg_and_rest(rest);
    match sub.to_ascii_lowercase().as_str() {
        "" | "list" => match state.engine.list_ledgers() {
            Ok(list) => println!("{}", render_ledgers_list(&list, &state.palette)),
            Err(err) => eprintln!("{}", state.palette.red(&format!("列出病例账本失败: {err}"))),
        },
        "new" | "create" => {
            let (name, branch_tail) = split_first_arg_and_rest(tail);
            if name.is_empty() {
                eprintln!("用法: /case new <病例名称> [初始工作分支]");
                return;
            }
            match state.engine.create_ledger(name) {
                Ok(summary) => {
                    let mut bound_branch = None;
                    let init_branch = branch_tail.trim();
                    if !init_branch.is_empty() {
                        match state.engine.create_branch(&summary.ledger_id, init_branch) {
                            Ok(_) => bound_branch = Some(init_branch.to_string()),
                            Err(err) => eprintln!(
                                "{}",
                                state
                                    .palette
                                    .yellow(&format!("账本已建，但创建分支失败: {err}"))
                            ),
                        }
                    }
                    state.active_ledger_id = Some(summary.ledger_id.clone());
                    state.active_ledger_name = Some(summary.name.clone());
                    state.active_branch = bound_branch.clone();
                    state.clear_pending_attachments();
                    println!(
                        "{}",
                        state.palette.green(&format!(
                            "✓ 已创建并绑定病例账本 {} ({}){}",
                            summary.name,
                            summary.ledger_id,
                            bound_branch
                                .map(|b| format!(" · 分支 {b}"))
                                .unwrap_or_default()
                        ))
                    );
                }
                Err(err) => eprintln!("{}", state.palette.red(&format!("创建失败: {err}"))),
            }
        }
        "use" => {
            let (id, branch_tail) = split_first_arg_and_rest(tail);
            if id.is_empty() {
                eprintln!("用法: /case use <ledger_id_or_prefix> [branch]");
                return;
            }
            match state.engine.get_ledger_detail(id, 20) {
                Ok(detail) => {
                    let branch =
                        (!branch_tail.trim().is_empty()).then(|| branch_tail.trim().to_string());
                    state.active_ledger_id = Some(detail.ledger_id.clone());
                    state.active_ledger_name = Some(detail.name.clone());
                    state.active_branch = branch;
                    state.clear_pending_attachments();
                    println!("{}", render_ledger_detail(&detail, &state.palette));
                }
                Err(err) => eprintln!("{}", state.palette.red(&format!("切换账本失败: {err}"))),
            }
        }
        "clear" => {
            state.active_ledger_id = None;
            state.active_ledger_name = None;
            state.active_branch = None;
            state.clear_pending_attachments();
            println!("{}", state.palette.green("✓ 已解除病例账本绑定"));
        }
        _ => eprintln!("用法: /case [list|new <名> [分支]|use <id> [分支]|clear]"),
    }
}

fn handle_branch_cmd(rest: &str, state: &mut ReplState) {
    let Some(ledger_id) = state.active_ledger_id.clone() else {
        eprintln!("请先用 `/case new` 或 `/case use` 绑定一个病例账本。");
        return;
    };
    let (sub, tail) = split_first_arg_and_rest(rest);
    match sub.to_ascii_lowercase().as_str() {
        "" | "list" => match state.engine.list_branches(&ledger_id) {
            Ok(list) => println!("{}", render_branches_list(&list, &state.palette)),
            Err(err) => eprintln!("{}", state.palette.red(&format!("列出分支失败: {err}"))),
        },
        "new" | "create" => {
            let name = tail.trim();
            if name.is_empty() {
                eprintln!("用法: /branch new <分支名>");
                return;
            }
            match state.engine.create_branch(&ledger_id, name) {
                Ok(_) => {
                    state.active_branch = Some(name.to_string());
                    println!(
                        "{}",
                        state
                            .palette
                            .green(&format!("✓ 已创建并切换到工作分支 '{name}'"))
                    );
                }
                Err(err) => eprintln!("{}", state.palette.red(&format!("创建分支失败: {err}"))),
            }
        }
        "use" => {
            let name = tail.trim();
            if name.is_empty() {
                eprintln!("用法: /branch use <分支名>");
                return;
            }
            state.active_branch = Some(name.to_string());
            println!(
                "{}",
                state
                    .palette
                    .green(&format!("✓ 当前工作分支已切换为 '{name}'"))
            );
        }
        "del" | "delete" => {
            let name = tail.trim();
            if name.is_empty() {
                eprintln!("用法: /branch del <分支名>");
                return;
            }
            match state.engine.delete_branch(&ledger_id, name) {
                Ok(_) => {
                    if state.active_branch.as_deref() == Some(name) {
                        state.active_branch = None;
                    }
                    println!("{}", state.palette.green(&format!("✓ 已删除分支 '{name}'")));
                }
                Err(err) => eprintln!("{}", state.palette.red(&format!("删除分支失败: {err}"))),
            }
        }
        _ => eprintln!("用法: /branch [list|new <名>|use <名>|del <名>]"),
    }
}

fn handle_files_cmd(state: &ReplState) {
    let Some(ledger_id) = state.active_ledger_id.as_deref() else {
        eprintln!("请先绑定一个病例账本。");
        return;
    };
    let branch = state.active_branch.as_deref().unwrap_or("main");
    match state.engine.get_branch_files(ledger_id, branch) {
        Ok(snap) => println!("{}", render_branch_files(&snap, &state.palette)),
        Err(err) => eprintln!("{}", state.palette.red(&format!("读取分支文件失败: {err}"))),
    }
}

fn handle_history_cmd(state: &ReplState) {
    let Some(ledger_id) = state.active_ledger_id.as_deref() else {
        eprintln!("请先绑定一个病例账本。");
        return;
    };
    match state.engine.get_ledger_detail(ledger_id, 30) {
        Ok(detail) => println!(
            "{}",
            render_main_history(&detail.main_history, &state.palette)
        ),
        Err(err) => eprintln!("{}", state.palette.red(&format!("读取主链历史失败: {err}"))),
    }
}

fn handle_timeline_cmd(state: &ReplState) {
    let Some(ledger_id) = state.active_ledger_id.as_deref() else {
        eprintln!("请先绑定一个病例账本。");
        return;
    };
    match state.engine.get_dual_timeline(ledger_id) {
        Ok(tl) => println!("{}", render_timeline(&tl, &state.palette)),
        Err(err) => eprintln!("{}", state.palette.red(&format!("投影双时间轴失败: {err}"))),
    }
}

fn handle_export_cmd(rest: &str, state: &ReplState) {
    let Some(ledger_id) = state.active_ledger_id.as_deref() else {
        eprintln!("请先绑定一个病例账本。");
        return;
    };
    match state.engine.export_main_markdown(ledger_id) {
        Ok(exported) => {
            let target = if !rest.trim().is_empty() {
                PathBuf::from(unquote_path(rest.trim()))
            } else if let Ok(data_dir) = state.engine.data_dir() {
                data_dir.join("exports").join(&exported.filename)
            } else {
                PathBuf::from(&exported.filename)
            };
            if let Some(parent) = target.parent() {
                let _ = fs::create_dir_all(parent);
            }
            match fs::write(&target, &exported.markdown) {
                Ok(_) => println!(
                    "{}",
                    state.palette.green(&format!(
                        "✓ 已导出 main 快照 ({} 个文件) -> {}",
                        exported.file_count,
                        target.display()
                    ))
                ),
                Err(err) => eprintln!("{}", state.palette.red(&format!("写入导出文件失败: {err}"))),
            }
        }
        Err(err) => eprintln!("{}", state.palette.red(&format!("导出失败: {err}"))),
    }
}

fn handle_review_cmd(state: &ReplState) {
    let Some(ledger_id) = state.active_ledger_id.as_deref() else {
        eprintln!("请先绑定一个病例账本。");
        return;
    };
    let Some(branch) = state.active_branch.as_deref() else {
        eprintln!("请先切换到一个 Ring 3 工作分支（`/branch use <分支名>`）。");
        return;
    };
    match state.engine.preview_branch(ledger_id, branch, true) {
        Ok(preview) => println!("{}", render_branch_preview(&preview, &state.palette)),
        Err(err) => eprintln!("{}", state.palette.red(&format!("预演验真失败: {err}"))),
    }
}

fn handle_merge_cmd(state: &mut ReplState) {
    let Some(ledger_id) = state.active_ledger_id.clone() else {
        eprintln!("请先绑定一个病例账本。");
        return;
    };
    let Some(branch) = state.active_branch.clone() else {
        eprintln!("请先切换到一个 Ring 3 工作分支。");
        return;
    };

    let preview = match state.engine.preview_branch(&ledger_id, &branch, true) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("{}", state.palette.red(&format!("预演验真失败: {err}")));
            return;
        }
    };
    println!("{}", render_branch_preview(&preview, &state.palette));

    if preview.preview.has_conflicts {
        eprintln!("{}", state.palette.red("存在合并冲突，已中止落印。"));
        return;
    }
    let Some(report) = preview.report.as_ref() else {
        eprintln!("{}", state.palette.red("缺少验真报告，已中止落印。"));
        return;
    };
    if report.overall_status == CheckStatus::Fail {
        eprintln!(
            "{}",
            state
                .palette
                .red("🔴 FAIL 红灯硬阻断：存在确定性校验错误，禁止合入 main。")
        );
        return;
    }

    let needs_ack = report.overall_status == CheckStatus::Unverified && !report.is_no_checks();
    let ack_unverified = if needs_ack {
        let Some(ans) = prompt_with_default(
            "🟡 存在未验证项，是否明确知情并强制确认·留痕合入？(yes/no)",
            "no",
        ) else {
            println!("检测到输入结束，已中止落印。");
            return;
        };
        if !matches!(ans.to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("已取消落印。");
            return;
        }
        true
    } else {
        false
    };

    let default_kind = preview
        .proposal_draft
        .as_ref()
        .map(|d| d.kind.as_str())
        .unwrap_or("entry");
    let Some(kind) = prompt_with_default(
        "Posting-Kind (entry | estimate-change | correction)",
        default_kind,
    ) else {
        println!("检测到输入结束，已中止落印。");
        return;
    };

    let default_occurred = preview
        .proposal_draft
        .as_ref()
        .map(|d| d.occurred_at.as_str())
        .unwrap_or(&preview.default_occurred_at);
    let Some(occurred_at) =
        prompt_with_default("业务发生时间 Occurred-At (RFC 3339)", default_occurred)
    else {
        println!("检测到输入结束，已中止落印。");
        return;
    };

    let default_subject = preview
        .proposal_draft
        .as_ref()
        .map(|d| d.summary.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("clinical record update");
    let Some(subject) = prompt_with_default("主链提交主题 Subject", default_subject) else {
        println!("检测到输入结束，已中止落印。");
        return;
    };

    let corrects_commit = if kind.trim() == "correction" {
        let default_target = preview
            .proposal_draft
            .as_ref()
            .and_then(|d| d.corrects_commit.as_deref())
            .unwrap_or("");
        let Some(target) =
            prompt_with_default("被冲正的 main 提交 OID (Corrects-Commit)", default_target)
        else {
            println!("检测到输入结束，已中止落印。");
            return;
        };
        (!target.trim().is_empty()).then_some(target)
    } else {
        None
    };

    let body_prompt = if kind.trim() == "correction" {
        "红字冲正客观依据 Body（ClinicalGatePolicy 必填）"
    } else {
        "补充说明 Body（可选，留空跳过）"
    };
    let Some(body_raw) = prompt_with_default(body_prompt, "") else {
        println!("检测到输入结束，已中止落印。");
        return;
    };
    let body = (!body_raw.trim().is_empty()).then_some(body_raw);

    let encounter_prompt = format!(
        "可选临床就诊类型 {TRAILER_CLINICAL_ENCOUNTER} ({}；留空跳过)",
        ALLOWED_CLINICAL_ENCOUNTERS.join("|")
    );
    let Some(encounter) = prompt_with_default(&encounter_prompt, "") else {
        println!("检测到输入结束，已中止落印。");
        return;
    };
    let mut extra_trailers = Vec::new();
    if !encounter.trim().is_empty() {
        extra_trailers.push((
            TRAILER_CLINICAL_ENCOUNTER.to_string(),
            encounter.trim().to_string(),
        ));
    }

    let Some(confirmed_by) = prompt_with_default(
        "确认·留痕操作人 Confirmed-By",
        &preview.default_confirmed_by,
    ) else {
        println!("检测到输入结束，已中止落印。");
        return;
    };

    let Some(final_confirm) =
        prompt_with_default("最终确认：不可回滚落印合入 main？(yes/no)", "no")
    else {
        println!("检测到输入结束，已中止落印。");
        return;
    };
    if !matches!(final_confirm.to_ascii_lowercase().as_str(), "y" | "yes") {
        println!("已取消落印。");
        return;
    }

    let input = MergeBranchInput {
        expected_branch_head: preview.preview.branch_head,
        expected_main_head: preview.preview.main_head,
        kind,
        occurred_at,
        corrects_commit,
        subject,
        body,
        confirmed_by: Some(confirmed_by),
        session_ref: Some(state.session_id.clone()),
        extra_trailers,
        acknowledge_unverified: ack_unverified,
        delete_branch: true,
    };

    match state
        .engine
        .confirm_and_merge_branch(&ledger_id, &branch, input)
    {
        Ok(outcome) => {
            if outcome.branch_deleted {
                state.active_branch = None;
            }
            println!("{}", render_merge_outcome(&outcome, &state.palette));
        }
        Err(err) => eprintln!("{}", state.palette.red(&format!("落印失败: {err}"))),
    }
}

fn handle_attach_cmd(rest: &str, state: &mut ReplState) {
    let arg = rest.trim();
    if arg.is_empty() {
        println!("{}", format_pending_attachments(&state.pending_attachments));
        return;
    }
    if arg.eq_ignore_ascii_case("clear") {
        state.clear_pending_attachments();
        return;
    }
    let data_dir = state.engine.data_dir().ok();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match attach_local_file(
        &mut state.pending_attachments,
        data_dir.as_deref(),
        &cwd,
        arg,
    ) {
        Ok((att, added)) => {
            let verb = if added {
                "已暂存"
            } else {
                "已在暂存列表"
            };
            println!(
                "{}",
                state
                    .palette
                    .green(&format!("✓ {verb}: {} ({} B)", att.filename, att.bytes))
            );
        }
        Err(err) => eprintln!("{}", state.palette.red(&format!("暂存附件失败: {err}"))),
    }
}

fn handle_copy_cmd(state: &ReplState) {
    let Some(text) = state.last_assistant_reply.as_deref() else {
        println!("{}", state.palette.dim("尚无最近助手回复可复制。"));
        return;
    };
    match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text.to_string())) {
        Ok(_) => println!(
            "{}",
            state.palette.green(&format!(
                "✓ 已复制最近回复到剪贴板（{} 字符）",
                text.chars().count()
            ))
        ),
        Err(err) => eprintln!("{}", state.palette.red(&format!("写入剪贴板失败: {err}"))),
    }
}

fn handle_clinician_cmd(rest: &str, state: &ReplState) {
    let view = state.engine.read_operator_instructions(
        state.active_ledger_id.as_deref(),
        state.active_branch.as_deref(),
        Some(&state.session_id),
    );
    if rest.trim().eq_ignore_ascii_case("edit") {
        let Some(path) = view.path.as_deref() else {
            eprintln!("未配置 data_dir 或 CLINICIAN.md 已禁用。");
            return;
        };
        let editor = std::env::var("VISUAL")
            .or_else(|_| std::env::var("EDITOR"))
            .unwrap_or_else(|_| {
                if cfg!(windows) {
                    "notepad".to_string()
                } else {
                    "vi".to_string()
                }
            });
        if let Some(parent) = Path::new(path).parent() {
            let _ = fs::create_dir_all(parent);
        }
        match Command::new(&editor).arg(path).status() {
            Ok(st) if st.success() => println!(
                "{}",
                state.palette.green(
                    "✓ CLINICIAN.md 编辑完成（需 `/clear` 或新会话生效，绝不破坏当前 Prompt Cache）"
                )
            ),
            Ok(st) => eprintln!("编辑器退出码: {st}"),
            Err(err) => eprintln!("启动编辑器 '{editor}' 失败: {err}"),
        }
        return;
    }

    println!(
        "CLINICIAN.md  exists={}  snapshot_taken={}  path={}",
        view.exists,
        view.snapshot_taken,
        view.path.as_deref().unwrap_or("-")
    );
    if view.content.trim().is_empty() {
        println!(
            "{}",
            state
                .palette
                .dim("（内容为空；运行 `/clinician edit` 编辑个人临床偏好）")
        );
    } else {
        println!("---\n{}\n---", view.content);
    }
}

fn handle_skill_slash_cmd(skill_query: &str, rest: &str, state: &ReplState) -> SlashOutcome {
    let registry = state.engine.load_plugin_registry();
    match registry.lookup_skill(skill_query) {
        Ok(entry) => match entry.read_body() {
            Ok(body) => {
                let prompt = if rest.trim().is_empty() {
                    format!("[Skill: {}]\n{}\n", entry.qualified_name, body.trim())
                } else {
                    format!(
                        "[Skill: {}]\n{}\n\n用户任务:\n{}",
                        entry.qualified_name,
                        body.trim(),
                        rest.trim()
                    )
                };
                println!(
                    "{}",
                    state
                        .palette
                        .cyan(&format!("⚡ 调用专科 Skill: {}", entry.qualified_name))
                );
                SlashOutcome::SendPrompt(prompt)
            }
            Err(err) => {
                eprintln!("{}", state.palette.red(&format!("读取 Skill 失败: {err}")));
                SlashOutcome::Continue
            }
        },
        Err(SkillLookupError::Ambiguous { candidates, .. }) => {
            eprintln!(
                "{}",
                state.palette.yellow(&format!(
                    "Skill 名称 '/{skill_query}' 存在歧义，请改用完整名: {candidates}"
                ))
            );
            SlashOutcome::Continue
        }
        Err(SkillLookupError::NotFound { .. } | SkillLookupError::EmptyName { .. }) => {
            eprintln!(
                "{}",
                state.palette.yellow(&format!(
                    "未知命令 '/{skill_query}'，输入 `/help` 查看可用命令。"
                ))
            );
            SlashOutcome::Continue
        }
    }
}

fn prompt_with_default(label: &str, default: &str) -> Option<String> {
    if default.is_empty() {
        print!("{label}: ");
    } else {
        print!("{label} [{default}]: ");
    }
    let _ = io::stdout().flush();
    let mut buf = String::new();
    match io::stdin().read_line(&mut buf) {
        Ok(0) | Err(_) => None,
        Ok(_) => {
            let trimmed = buf.trim();
            if trimmed.is_empty() {
                Some(default.to_string())
            } else {
                Some(trimmed.to_string())
            }
        }
    }
}

pub fn split_first_arg_and_rest(input: &str) -> (&str, &str) {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return ("", "");
    }
    match trimmed.find(char::is_whitespace) {
        Some(idx) => (&trimmed[..idx], trimmed[idx..].trim_start()),
        None => (trimmed, ""),
    }
}

fn unquote_path(raw: &str) -> &str {
    raw.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(raw)
}

fn parse_source_add_args(raw: &str) -> Option<(String, Option<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(after_quote) = trimmed.strip_prefix('"') {
        let end = after_quote.find('"')?;
        let path = after_quote[..end].to_string();
        let rest = after_quote[end + 1..].trim();
        let alias = (!rest.is_empty()).then(|| rest.to_string());
        return Some((path, alias));
    }
    let (path, rest) = split_first_arg_and_rest(trimmed);
    let alias = (!rest.is_empty()).then(|| rest.to_string());
    Some((path.to_string(), alias))
}
