use std::sync::Arc;
use std::time::Duration;

use futures::stream::FuturesOrdered;
use futures::StreamExt;
use serde_json::{json, Value};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::agent::normalize::synthetic_aborted_output;
use crate::protocol::{AttachmentRef, ToolCall};
use crate::tools::{ToolAccess, ToolContext, ToolRegistry};

/// Outcome of executing a single `ToolCall` in a batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolExecResult {
    pub call_id: String,
    pub name: String,
    pub is_error: bool,
    pub output: String,
    pub aborted: bool,
    pub attachments: Vec<AttachmentRef>,
}

/// Concurrent read / exclusive write tool execution pool (Tier 2 #2, #3, #4, #5, #7, #8).
///
/// - `ReadOnly` tools acquire a shared `RwLock::read()` guard and execute concurrently.
/// - `WriteBranch` tools acquire an exclusive `RwLock::write()` guard and serialize safely.
/// - Results are always drained through `FuturesOrdered` so history order strictly matches
///   the model's emitted `tool_calls` order.
#[derive(Clone)]
pub struct ToolExecutor {
    rw_lock: Arc<RwLock<()>>,
    tool_timeout: Duration,
    read_only_only: bool,
}

impl ToolExecutor {
    pub fn new(tool_timeout: Duration) -> Self {
        Self {
            rw_lock: Arc::new(RwLock::new(())),
            tool_timeout,
            read_only_only: false,
        }
    }

    /// Executor hardened for read-only subagents: any non-`ReadOnly` tool is
    /// rejected before execution as a second type-level isolation belt.
    pub fn new_read_only(tool_timeout: Duration) -> Self {
        Self {
            rw_lock: Arc::new(RwLock::new(())),
            tool_timeout,
            read_only_only: true,
        }
    }

    /// Execute a batch of `ToolCall`s with read-parallel / write-exclusive locking,
    /// returning one `ToolExecResult` per input `ToolCall` in the exact emitted order.
    pub async fn execute_batch(
        &self,
        calls: Vec<ToolCall>,
        registry: &ToolRegistry,
        ctx: &ToolContext,
        cancel: &CancellationToken,
    ) -> Vec<ToolExecResult> {
        let mut ordered = FuturesOrdered::new();

        for call in calls {
            let rw_lock = Arc::clone(&self.rw_lock);
            let tool_timeout = self.tool_timeout;
            let read_only_only = self.read_only_only;
            let cancel = cancel.clone();
            let tool_opt = registry.get(&call.function.name).cloned();
            let ctx = ctx.clone();

            ordered.push_back(async move {
                let call_id = call.id.clone();
                let name = call.function.name.clone();

                // Tier 2 #5: aborted before dispatch -> synthesize matching aborted output.
                if cancel.is_cancelled() {
                    return ToolExecResult {
                        output: synthetic_aborted_output(
                            &call_id,
                            "aborted before tool dispatch (cancelled)",
                        ),
                        call_id,
                        name,
                        is_error: true,
                        aborted: true,
                        attachments: Vec::new(),
                    };
                }

                // Tier 2 #7 & #8: policy/permission denial vs unknown tool name -> feed back error.
                let Some(tool) = tool_opt else {
                    let msg = classify_missing_tool_error(&name, &ctx, read_only_only);
                    warn!(tool = %name, call_id = %call_id, reason = %msg, "tool call rejected before execution");
                    return ToolExecResult {
                        call_id,
                        name,
                        is_error: true,
                        output: json!({
                            "ok": false,
                            "error": msg,
                        })
                        .to_string(),
                        aborted: false,
                        attachments: Vec::new(),
                    };
                };

                if read_only_only && tool.access() != ToolAccess::ReadOnly {
                    let msg = format!(
                        "工具 '{name}' 非只读工具，已被只读 Subagent 执行器硬拦截（子 Agent 无写入/合并/递归权限）。"
                    );
                    warn!(tool = %name, call_id = %call_id, "non-read-only tool rejected by read-only executor");
                    return ToolExecResult {
                        call_id,
                        name,
                        is_error: true,
                        output: json!({
                            "ok": false,
                            "error": msg,
                        })
                        .to_string(),
                        aborted: false,
                        attachments: Vec::new(),
                    };
                }

                let effective_timeout = tool.timeout().unwrap_or(tool_timeout);

                // Tier 2 #2 & #3: normalize whitespace-only arguments to `{}` and require JSON Object.
                let parsed_args = match parse_and_validate_arguments(&name, &call.function.arguments)
                {
                    Ok(v) => v,
                    Err(err_msg) => {
                        warn!(tool = %name, call_id = %call_id, error = %err_msg, "tool arguments rejected; feeding back for model self-correction");
                        return ToolExecResult {
                            call_id,
                            name,
                            is_error: true,
                            output: json!({
                                "ok": false,
                                "error": err_msg,
                            })
                            .to_string(),
                            aborted: false,
                            attachments: Vec::new(),
                        };
                    }
                };

                // Tier 2 #4: ReadOnly -> shared read lock (parallel), WriteBranch -> exclusive write lock.
                match tool.access() {
                    ToolAccess::ReadOnly => {
                        let _guard = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                return ToolExecResult {
                                    output: synthetic_aborted_output(
                                        &call_id,
                                        "aborted while waiting for read lock (cancelled)",
                                    ),
                                    call_id,
                                    name,
                                    is_error: true,
                                    aborted: true,
                                    attachments: Vec::new(),
                                };
                            }
                            guard = rw_lock.read() => guard,
                        };
                        run_single_tool(tool.as_ref(), call_id, name, parsed_args, &ctx, effective_timeout, &cancel).await
                    }
                    ToolAccess::WriteBranch => {
                        let _guard = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                return ToolExecResult {
                                    output: synthetic_aborted_output(
                                        &call_id,
                                        "aborted while waiting for branch write lock (cancelled)",
                                    ),
                                    call_id,
                                    name,
                                    is_error: true,
                                    aborted: true,
                                    attachments: Vec::new(),
                                };
                            }
                            guard = rw_lock.write() => guard,
                        };
                        run_single_tool(tool.as_ref(), call_id, name, parsed_args, &ctx, effective_timeout, &cancel).await
                    }
                }
            });
        }

        let mut results = Vec::new();
        while let Some(res) = ordered.next().await {
            results.push(res);
        }
        results
    }
}

async fn run_single_tool(
    tool: &dyn crate::tools::Tool,
    call_id: String,
    name: String,
    args: Value,
    ctx: &ToolContext,
    tool_timeout: Duration,
    cancel: &CancellationToken,
) -> ToolExecResult {
    if cancel.is_cancelled() {
        return ToolExecResult {
            output: synthetic_aborted_output(&call_id, "aborted before tool execution (cancelled)"),
            call_id,
            name,
            is_error: true,
            aborted: true,
            attachments: Vec::new(),
        };
    }

    let child_cancel = cancel.child_token();
    let mut call_ctx = ctx.clone();
    call_ctx.cancel = child_cancel.clone();

    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            child_cancel.cancel();
            ToolExecResult {
                output: synthetic_aborted_output(&call_id, "aborted during tool execution (cancelled)"),
                call_id,
                name,
                is_error: true,
                aborted: true,
                attachments: Vec::new(),
            }
        }
        timed = tokio::time::timeout(tool_timeout, tool.execute(args, &call_ctx)) => {
            match timed {
                Ok(out) => ToolExecResult {
                    call_id,
                    name,
                    is_error: out.is_error,
                    output: out.content,
                    aborted: false,
                    attachments: out.attachments,
                },
                Err(_) => {
                    child_cancel.cancel();
                    ToolExecResult {
                        output: synthetic_aborted_output(
                            &call_id,
                            &format!("aborted: tool '{name}' timed out after {}s", tool_timeout.as_secs()),
                        ),
                        call_id,
                        name,
                        is_error: true,
                        aborted: true,
                        attachments: Vec::new(),
                    }
                }
            }
        }
    }
}

/// Normalize empty/whitespace-only arguments to `{}` (Tier 2 #3) and ensure
/// the payload parses as a top-level JSON Object (Tier 2 #2, #3).
pub fn parse_and_validate_arguments(tool_name: &str, raw_arguments: &str) -> Result<Value, String> {
    let trimmed = raw_arguments.trim();
    let effective = if trimmed.is_empty() { "{}" } else { trimmed };

    let parsed: Value = serde_json::from_str(effective).map_err(|err| {
        format!(
            "工具 '{tool_name}' 参数 JSON 解析失败: {err}。请检查 JSON 语法并重新调用该工具。"
        )
    })?;

    if !parsed.is_object() {
        return Err(format!(
            "工具 '{tool_name}' 参数顶层必须是 JSON Object，当前收到 {}。请以 JSON 对象格式重新调用。",
            json_type_name(&parsed)
        ));
    }

    Ok(parsed)
}

fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn classify_missing_tool_error(name: &str, ctx: &ToolContext, read_only_only: bool) -> String {
    if read_only_only {
        match name {
            "case_write" | "case_edit" | "case_workspace" | "plugin_author" => {
                return format!(
                    "工具 '{name}' 在只读 Subagent 上下文中不可用：子 Agent 仅拥有只读工具权限，无法写入工作分支、病历、插件目录或合并 main。"
                );
            }
            "subagent" => {
                return "工具 'subagent' 不可在只读 Subagent 内递归调用（子 Agent 无递归派发权限）。"
                    .to_string();
            }
            _ => {}
        }
    }
    let binding = ctx.current_binding();
    match name {
        "case_write" | "case_edit" => {
            if binding.case_repo.is_none() {
                format!(
                    "工具 '{name}' 在当前纯问答模式下已禁用（未打开病例仓且无工作分支权限）。请仅使用只读工具或提示用户先打开病例并创建工作分支。"
                )
            } else {
                format!(
                    "工具 '{name}' 在当前上下文已禁用（未切换到非 main 工作分支；模型类型级无法直接写入 main）。请提示用户创建或切换工作分支。"
                )
            }
        }
        "case_read" => {
            "工具 'case_read' 在当前纯问答模式下已禁用（尚未打开病例仓）。".to_string()
        }
        "confirm_and_merge" | "main_gate" | "merge_main" | "merge_to_main" => {
            format!(
                "工具 '{name}' 禁止由模型调用：主账本 main 仅允许人类通过 CLI 或本地客户端执行「确认·留痕并合并」（不变量 1 & 3）。"
            )
        }
        _ => format!("unsupported tool call: {name}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_whitespace_arguments_normalize_to_empty_object() {
        assert_eq!(parse_and_validate_arguments("t", "").unwrap(), json!({}));
        assert_eq!(
            parse_and_validate_arguments("t", "   \n\t  ").unwrap(),
            json!({})
        );
    }

    #[test]
    fn non_object_and_malformed_json_return_readable_errors() {
        let err_arr = parse_and_validate_arguments("calc", "[1, 2]").unwrap_err();
        assert!(err_arr.contains("JSON Object"));
        assert!(err_arr.contains("array"));

        let err_scalar = parse_and_validate_arguments("calc", "42").unwrap_err();
        assert!(err_scalar.contains("number"));

        let err_bad = parse_and_validate_arguments("calc", r#"{"expression": "1+2""#).unwrap_err();
        assert!(err_bad.contains("JSON 解析失败"));
    }
}
