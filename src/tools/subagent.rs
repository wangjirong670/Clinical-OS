use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::{
    ActiveCaseBinding, Tool, ToolAccess, ToolContext, ToolOutput, ToolRegistry,
};
use crate::agent::{AgentConfig, AgentRuntime};
use crate::config::{
    is_loopback_url, resolve_api_key_with_data_dir, ModelProfile, ProviderKind,
};
use crate::protocol::{ChatMessage, FinishReason, StreamEvent};
use crate::provider::{build_provider_from_config, Provider};

const SUBAGENT_TIMEOUT: Duration = Duration::from_secs(300);
const SUBAGENT_MAX_CONTENT_BYTES: usize = 24 * 1024;
const SUBAGENT_EVENT_CHANNEL_CAPACITY: usize = 64;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubagentArgs {
    task: String,
    #[serde(default)]
    model: Option<String>,
}

struct ResolvedSubagentProvider {
    provider: Arc<dyn Provider>,
    model: String,
    provider_name: String,
    profile: Option<String>,
}

/// Single synchronous read-only subagent primitive.
///
/// Runs an isolated `AgentRuntime` with an empty history and a strictly read-only
/// tool registry. It has no write/merge capability and cannot spawn nested subagents.
pub struct SubagentTool {
    description: String,
}

impl SubagentTool {
    pub fn new(profile_names: Vec<String>) -> Self {
        let base = "在独立只读上下文中执行子任务（翻查大部头真源、汇总旧案历史或独立审稿等），仅向主会话返回浓缩结果；子 Agent 无病历/插件写入与合并权限，不可递归派生子代理，不共享主会话历史。";
        let description = if profile_names.is_empty() {
            base.to_string()
        } else {
            format!(
                "{base}可选 model 参数：config.json 的 model_profiles 名称（{}）或当前 Provider 下的模型 ID；省略则继承主模型。",
                profile_names.join(", ")
            )
        };
        Self { description }
    }
}

impl Tool for SubagentTool {
    fn name(&self) -> &str {
        "subagent"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn timeout(&self) -> Option<Duration> {
        Some(SUBAGENT_TIMEOUT)
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task": {
                    "type": "string",
                    "description": "交给只读子 Agent 的自包含任务说明（背景与目标须交代清楚）。"
                },
                "model": {
                    "type": "string",
                    "description": "可选：config.json 中已配置的 model_profiles 名称，或当前 Provider/网关下的模型 ID；省略则继承当前主模型。"
                }
            },
            "required": ["task"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let parsed: SubagentArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("subagent 参数格式错误: {e}")),
            };
            let task = parsed.task.trim();
            if task.is_empty() {
                return ToolOutput::err("subagent 需要提供非空的 task 任务说明");
            }
            if ctx.subagent_depth != 0 {
                return ToolOutput::err("subagent 不可递归调用：当前已处于子 Agent 上下文。");
            }

            let resolved = match resolve_provider(ctx, parsed.model.as_deref()) {
                Ok(r) => r,
                Err(e) => return ToolOutput::err(e),
            };

            let parent_binding = ctx.current_binding();
            let sub_binding = ActiveCaseBinding {
                case_id: parent_binding.case_id.clone(),
                case_name: parent_binding.case_name.clone(),
                case_repo: parent_binding.case_repo.clone(),
                branch: parent_binding.branch.clone(),
            };
            let sub_cancel = ctx.cancel.child_token();
            let sub_ctx = ToolContext {
                case_repo: sub_binding.case_repo.clone(),
                branch: sub_binding.branch.clone(),
                active_binding: Arc::new(RwLock::new(sub_binding.clone())),
                cases_root: None,
                source_root: ctx.source_root.clone(),
                transcript: ctx.transcript.clone(),
                plugins: ctx.plugins.clone(),
                plugins_dir: None,
                cancel: sub_cancel.clone(),
                provider: None,
                app_config: None,
                skills_index: ctx.skills_index.clone(),
                subagent_depth: ctx.subagent_depth.saturating_add(1),
                mcp_tools: ctx.mcp_tools.clone(),
            };

            let registry = ToolRegistry::read_only_for_context(&sub_ctx);
            let sys_prompt = build_subagent_system_prompt(
                &sub_binding,
                ctx.source_root.as_ref().map(|r| r.display_root()),
                ctx.skills_index.as_deref(),
            );
            let initial_history = vec![
                ChatMessage::system(sys_prompt),
                ChatMessage::user(task.to_string()),
            ];

            let (ev_tx, mut ev_rx) = mpsc::channel::<StreamEvent>(SUBAGENT_EVENT_CHANNEL_CAPACITY);
            let drain = tokio::spawn(async move { while ev_rx.recv().await.is_some() {} });
            let runtime = AgentRuntime::new_read_only(
                Arc::clone(&resolved.provider),
                AgentConfig::default(),
            );
            let outcome = runtime
                .run_turn(
                    initial_history,
                    &registry,
                    &sub_ctx,
                    None,
                    ev_tx,
                    sub_cancel.clone(),
                )
                .await;
            let _ = drain.await;

            if ctx.cancel.is_cancelled() {
                return ToolOutput::err("子 Agent 执行被父会话取消");
            }
            if let Some(err) = outcome.error_message {
                return ToolOutput::err(format!(
                    "子 Agent 执行失败（tool_rounds={}）：{err}",
                    outcome.tool_rounds
                ));
            }
            if let Some(reason) = outcome.interrupted_reason {
                return ToolOutput::err(format!(
                    "子 Agent 执行被中断（tool_rounds={}）：{reason}",
                    outcome.tool_rounds
                ));
            }
            let Some(finish_reason) = outcome.finish_reason else {
                return ToolOutput::err(format!(
                    "子 Agent 未返回终态结果（tool_rounds={}）",
                    outcome.tool_rounds
                ));
            };

            let content = outcome.final_content;
            let total_bytes = content.len();
            let (bounded, truncated) = truncate_utf8_bytes(&content, SUBAGENT_MAX_CONTENT_BYTES);
            let returned_bytes = bounded.len();
            let usage = outcome
                .total_usage
                .map(|u| serde_json::to_value(u).unwrap_or_else(|_| json!({})))
                .unwrap_or_else(|| json!({}));

            ToolOutput::ok_json(json!({
                "ok": true,
                "model": resolved.model,
                "provider": resolved.provider_name,
                "profile": resolved.profile,
                "tool_rounds": outcome.tool_rounds,
                "finish_reason": finish_reason_label(finish_reason),
                "usage": usage,
                "truncated": truncated,
                "total_bytes": total_bytes,
                "returned_bytes": returned_bytes,
                "content": bounded,
            }))
        })
    }
}

fn resolve_provider(
    ctx: &ToolContext,
    target: Option<&str>,
) -> Result<ResolvedSubagentProvider, String> {
    let target = target.map(str::trim).filter(|s| !s.is_empty());

    let Some(target) = target else {
        let Some(provider) = ctx.provider.clone() else {
            return Err("当前上下文无可用 Provider，无法启动只读子 Agent".to_string());
        };
        let model = ctx
            .app_config
            .as_ref()
            .map(|c| c.model.clone())
            .unwrap_or_default();
        let provider_name = provider.name().to_string();
        return Ok(ResolvedSubagentProvider {
            provider,
            model,
            provider_name,
            profile: None,
        });
    };

    if let Some(profile) = ctx
        .app_config
        .as_ref()
        .and_then(|cfg| cfg.model_profiles.get(target))
    {
        return build_from_profile(ctx, target, profile);
    }

    let Some(base_cfg) = ctx.app_config.clone() else {
        return Err(format!(
            "未找到 model profile '{target}'，且当前上下文缺少 app_config，无法按模型 ID 覆写"
        ));
    };
    let mut cfg = base_cfg;
    cfg.model = target.to_string();
    if cfg.provider != ProviderKind::Mock {
        if cfg.base_url.trim().is_empty() {
            return Err(format!("模型 '{target}' 覆写失败：当前 Provider 的 base_url 为空"));
        }
        if !is_loopback_url(&cfg.base_url) && !cfg.has_api_key() {
            return Err(format!(
                "模型 '{target}' 覆写失败：当前 Provider 缺少 API Key（env={}）",
                cfg.api_key_env
            ));
        }
    }
    let provider = build_provider_from_config(&cfg)
        .map_err(|e| format!("按模型 ID '{target}' 构造 Provider 失败: {e}"))?;
    let provider_name = provider.name().to_string();
    Ok(ResolvedSubagentProvider {
        provider,
        model: cfg.model,
        provider_name,
        profile: None,
    })
}

fn build_from_profile(
    ctx: &ToolContext,
    profile_name: &str,
    profile: &ModelProfile,
) -> Result<ResolvedSubagentProvider, String> {
    let Some(mut cfg) = ctx.app_config.clone() else {
        return Err(format!(
            "model profile '{profile_name}' 缺少运行所需的 app_config 上下文"
        ));
    };
    cfg.provider = profile.provider;
    let base_url = if profile.base_url.trim().is_empty() {
        profile.provider.default_base_url().to_string()
    } else {
        profile.base_url.trim().to_string()
    };
    cfg.base_url = base_url;

    let model = profile.model.trim().to_string();
    if model.is_empty() {
        return Err(format!("model profile '{profile_name}' 缺少 model 字段"));
    }
    cfg.model = model;

    let env_name = if profile.api_key_env.trim().is_empty() {
        profile.provider.default_api_key_env().to_string()
    } else {
        profile.api_key_env.trim().to_string()
    };
    cfg.api_key_env = env_name.clone();

    let override_key = profile
        .api_key_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let env_key = resolve_api_key_with_data_dir(&env_name, cfg.data_dir.as_deref());
    cfg.api_key_override = override_key.clone();
    cfg.api_key = override_key.or(env_key);

    if let Some(max_tokens) = profile.max_tokens {
        cfg.max_tokens = max_tokens.max(1);
    }

    if cfg.provider != ProviderKind::Mock && !is_loopback_url(&cfg.base_url) && !cfg.has_api_key()
    {
        return Err(format!(
            "model profile '{profile_name}' 缺少 API Key：请设置环境变量 {env_name}（或在 config.json 的该 profile 中配置 api_key_override）"
        ));
    }

    let provider = build_provider_from_config(&cfg)
        .map_err(|e| format!("按 model profile '{profile_name}' 构造 Provider 失败: {e}"))?;
    let provider_name = provider.name().to_string();
    Ok(ResolvedSubagentProvider {
        provider,
        model: cfg.model,
        provider_name,
        profile: Some(profile_name.to_string()),
    })
}

fn build_subagent_system_prompt(
    binding: &ActiveCaseBinding,
    source_display: Option<&str>,
    skills_index: Option<&str>,
) -> String {
    let mut lines = Vec::new();
    lines.push(
        "你是 Clinical-OS 中由主会话派发的只读子 Agent（独立上下文，不共享主会话历史）。"
            .to_string(),
    );
    match (binding.case_name.as_deref(), binding.branch.as_ref()) {
        (Some(name), Some(branch)) => lines.push(format!(
            "当前只读病例快照：病例「{name}」工作分支 `{}`（仅可只读查看该分支文件、`branch_diff` 与提案草稿，无写入权限）。",
            branch.branch_name()
        )),
        (Some(name), None) => {
            lines.push(format!("当前只读病例快照：病例「{name}」（main 只读）。"))
        }
        _ => lines.push("当前未绑定病例（纯只读模式）。".to_string()),
    }
    lines.push(
        "权限边界：仅拥有只读工具；无法写入工作分支、病例仓、插件目录或 main，无法经 MainGate 合并，不可递归派生子 Agent。"
            .to_string(),
    );
    if let Some(root_disp) = source_display {
        lines.push(format!("只读真源路径：{root_disp}（只读）。"));
    }
    lines.push(
        "观察边界：附件、图片及本机路径（read_attachment / view_image）仅作观察参考，严禁直接作为 verify_quote 确定性绿灯依据。"
            .to_string(),
    );
    if let Some(skills_block) = skills_index.map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(String::new());
        lines.push(skills_block.to_string());
    }
    lines.join("\n")
}

fn finish_reason_label(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Stop => "stop",
        FinishReason::Length => "length",
        FinishReason::ToolCalls => "tool_calls",
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> (&str, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (&s[..end], true)
}
