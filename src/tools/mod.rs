pub mod attachment_tools;
pub mod calc;
pub mod case_tools;
pub mod date_diff;
pub mod plugin_tools;
pub mod skill_tools;
pub mod source_tools;
pub mod subagent;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::config::AppConfig;
use crate::ledger::{
    BranchHandle, CaseRepo, CheckEvaluator, CheckKind, CheckResult, CheckSpec, CheckStatus,
};
use crate::plugins::PluginRegistry;
use crate::protocol::AttachmentRef;
use crate::provider::Provider;
use crate::source::quote::verify_quote;
use crate::source::SourceRoot;
use crate::transcript::TranscriptStore;

/// Concurrency & permission classification for deterministic tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolAccess {
    /// Concurrent execution under async `RwLock` read lock.
    ReadOnly,
    /// Exclusive execution under async `RwLock` write lock (bound to `BranchHandle`).
    WriteBranch,
}

/// Structured result returned by a `Tool::execute` invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentRef>,
}

impl ToolOutput {
    pub fn ok_json(value: Value) -> Self {
        Self {
            content: serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string()),
            is_error: false,
            attachments: Vec::new(),
        }
    }

    pub fn ok_with_attachments(value: Value, attachments: Vec<AttachmentRef>) -> Self {
        Self {
            content: serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string()),
            is_error: false,
            attachments,
        }
    }

    pub fn err(message: impl Into<String>) -> Self {
        Self {
            content: serde_json::json!({ "error": message.into() }).to_string(),
            is_error: true,
            attachments: Vec::new(),
        }
    }
}

/// Dynamic active case/branch binding shared across tools during a turn.
///
/// Type-level invariant: `MainGate` is NEVER held here or anywhere in `ToolContext`.
#[derive(Clone, Default)]
pub struct ActiveCaseBinding {
    pub case_id: Option<String>,
    pub case_name: Option<String>,
    pub case_repo: Option<CaseRepo>,
    pub branch: Option<BranchHandle>,
}

/// Runtime context supplied to tool execution.
#[derive(Clone, Default)]
pub struct ToolContext {
    pub case_repo: Option<CaseRepo>,
    pub branch: Option<BranchHandle>,
    pub active_binding: Arc<RwLock<ActiveCaseBinding>>,
    pub cases_root: Option<PathBuf>,
    pub source_root: Option<SourceRoot>,
    pub transcript: Option<TranscriptStore>,
    pub plugins: Arc<PluginRegistry>,
    pub plugins_dir: Option<PathBuf>,
    pub cancel: CancellationToken,
    pub provider: Option<Arc<dyn Provider>>,
    pub app_config: Option<AppConfig>,
    pub skills_index: Option<String>,
    pub subagent_depth: u8,
    pub mcp_tools: Arc<Vec<Arc<crate::mcp::McpProxyTool>>>,
}

impl ToolContext {
    /// Return the live active case/branch binding (preferring `active_binding` once populated,
    /// falling back to static `case_repo`/`branch` fields for unit test compatibility).
    pub fn current_binding(&self) -> ActiveCaseBinding {
        let guard = self
            .active_binding
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if guard.case_repo.is_some() || guard.case_id.is_some() || guard.branch.is_some() {
            return guard.clone();
        }
        ActiveCaseBinding {
            case_id: self.case_repo.as_ref().map(|r| r.case_id().to_string()),
            case_name: None,
            case_repo: self.case_repo.clone(),
            branch: self.branch.clone(),
        }
    }

    pub fn current_case_repo(&self) -> Option<CaseRepo> {
        self.current_binding().case_repo
    }

    pub fn current_branch(&self) -> Option<BranchHandle> {
        self.current_binding().branch
    }

    pub fn update_binding(&self, next: ActiveCaseBinding) {
        let mut guard = self
            .active_binding
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = next;
    }

}

/// Unified deterministic tool interface.
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn access(&self) -> ToolAccess;
    fn parameters_schema(&self) -> Value;
    fn timeout(&self) -> Option<Duration> {
        None
    }
    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput>;
}

/// OpenAI Chat Completions tool definition schema (`tools` request field).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolDefinitionSpec {
    #[serde(rename = "type")]
    pub kind: String,
    pub function: ToolFunctionSpec,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolFunctionSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// Registry of active tools scoped by runtime mode.
///
/// - When `cases_root` (`data_dir`) is configured, stably registers `case_workspace`,
///   `case_read`, `case_write`, and `case_edit` (preserving `BTreeMap` order for Prompt Cache),
///   with runtime enforcement via `ActiveCaseBinding`.
/// - Without `cases_root`, scopes `case_read` / `case_write` / `case_edit` by static binding.
/// - `MainGate` is NEVER registered in `ToolRegistry`.
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn for_context(ctx: &ToolContext) -> Self {
        let mut reg = Self::default();
        reg.register(Arc::new(source_tools::SearchSourceTool));
        reg.register(Arc::new(source_tools::ReadSourceTool));
        reg.register(Arc::new(source_tools::VerifyQuoteTool));
        reg.register(Arc::new(source_tools::ListSourcesTool));
        reg.register(Arc::new(calc::CalcTool));
        reg.register(Arc::new(date_diff::DateDiffTool));
        reg.register(Arc::new(date_diff::CurrentTimeTool));

        let binding = ctx.current_binding();
        if ctx.cases_root.is_some() {
            reg.register(Arc::new(case_tools::CaseWorkspaceTool));
            reg.register(Arc::new(case_tools::CaseReadTool));
            reg.register(Arc::new(case_tools::CaseWriteTool));
            reg.register(Arc::new(case_tools::CaseEditTool));
        } else {
            if binding.case_repo.is_some() {
                reg.register(Arc::new(case_tools::CaseReadTool));
            }
            if binding.branch.is_some() {
                reg.register(Arc::new(case_tools::CaseWriteTool));
                reg.register(Arc::new(case_tools::CaseEditTool));
            }
        }
        if ctx.plugins.has_skills() {
            reg.register(Arc::new(skill_tools::ReadSkillTool));
        }
        if ctx.plugins_dir.is_some() {
            reg.register(Arc::new(plugin_tools::PluginAuthorTool));
        }
        reg.register(Arc::new(attachment_tools::ReadAttachmentTool));
        reg.register(Arc::new(attachment_tools::ViewImageTool));
        if ctx.provider.is_some() && ctx.subagent_depth == 0 {
            let profile_names: Vec<String> = ctx
                .app_config
                .as_ref()
                .map(|cfg| cfg.model_profiles.keys().cloned().collect())
                .unwrap_or_default();
            reg.register(Arc::new(subagent::SubagentTool::new(profile_names)));
        }
        for tool in ctx.mcp_tools.iter() {
            reg.register(Arc::clone(tool) as Arc<dyn Tool>);
        }
        reg
    }

    /// Builds the type-level read-only tool set for isolated subagents.
    ///
    /// Only pure read-only tools are ever registered; write tools (`case_workspace`,
    /// `case_write`, `case_edit`, `plugin_author`), `subagent`, and `MainGate` are
    /// physically excluded.
    pub fn read_only_for_context(ctx: &ToolContext) -> Self {
        let mut reg = Self::default();
        reg.register(Arc::new(source_tools::SearchSourceTool));
        reg.register(Arc::new(source_tools::ReadSourceTool));
        reg.register(Arc::new(source_tools::VerifyQuoteTool));
        reg.register(Arc::new(source_tools::ListSourcesTool));
        reg.register(Arc::new(calc::CalcTool));
        reg.register(Arc::new(date_diff::DateDiffTool));
        reg.register(Arc::new(date_diff::CurrentTimeTool));
        reg.register(Arc::new(attachment_tools::ReadAttachmentTool));
        reg.register(Arc::new(attachment_tools::ViewImageTool));
        if ctx.current_binding().case_repo.is_some() {
            reg.register(Arc::new(case_tools::CaseReadTool));
        }
        if ctx.plugins.has_skills() {
            reg.register(Arc::new(skill_tools::ReadSkillTool));
        }
        for tool in ctx.mcp_tools.iter() {
            if tool.read_only_hint() {
                reg.register(Arc::clone(tool) as Arc<dyn Tool>);
            }
        }
        let all_read_only = reg
            .tools
            .values()
            .all(|t| t.access() == ToolAccess::ReadOnly);
        debug_assert!(all_read_only, "read_only_for_context must only register ReadOnly tools");
        reg.tools.retain(|_, t| t.access() == ToolAccess::ReadOnly);
        reg
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name().to_string(), tool);
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.get(name)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    pub fn definitions(&self) -> Vec<ToolDefinitionSpec> {
        self.tools
            .values()
            .map(|t| ToolDefinitionSpec {
                kind: "function".to_string(),
                function: ToolFunctionSpec {
                    name: t.name().to_string(),
                    description: t.description().to_string(),
                    parameters: t.parameters_schema(),
                },
            })
            .collect()
    }
}

/// Composite deterministic `CheckEvaluator` bridging `MainGate::run_verification`
/// with `src/source/` and `src/tools/` (`calc`, `date_diff`, `verify_quote`).
#[derive(Debug, Default, Clone)]
pub struct CompositeCheckEvaluator {
    pub source_root: Option<SourceRoot>,
}

impl CompositeCheckEvaluator {
    pub fn new(source_root: Option<SourceRoot>) -> Self {
        Self { source_root }
    }
}

impl CheckEvaluator for CompositeCheckEvaluator {
    fn evaluate(&self, spec: &CheckSpec) -> CheckResult {
        match spec {
            CheckSpec::VerifyQuote {
                id,
                rel_path,
                quote,
                expected_sha256,
            } => {
                let Some(resolved_root) = self.source_root.as_ref() else {
                    return CheckResult {
                        spec_id: id.clone(),
                        kind: CheckKind::VerifyQuote,
                        status: CheckStatus::Unverified,
                        source_rel_path: Some(rel_path.clone()),
                        source_sha256: None,
                        detail: "未配置只读源目录（--source-dir 或插件 sources/），无法核验引文".into(),
                        context_excerpt: None,
                    };
                };
                let v = verify_quote(resolved_root, rel_path, quote, expected_sha256.as_deref());
                let context_excerpt = v.format_context_excerpt();
            CheckResult {
                spec_id: id.clone(),
                kind: CheckKind::VerifyQuote,
                status: v.status,
                source_rel_path: Some(v.rel_path),
                source_sha256: v.source_sha256,
                detail: v.detail,
                context_excerpt,
            }
        }
            CheckSpec::Calc {
                id,
                expression,
                expected_result,
                precision,
            } => match calc::evaluate_calc_expression(expression, *precision) {
                Ok(eval) => {
                    let matches_expected = match expected_result {
                        Some(exp) => match exp.trim().parse::<f64>() {
                            Ok(exp_val) => (eval.value - exp_val).abs() < 1e-9,
                            Err(_) => eval.formatted == exp.trim(),
                        },
                        None => true,
                    };
                    if matches_expected {
                        CheckResult {
                            spec_id: id.clone(),
                            kind: CheckKind::Calc,
                            status: CheckStatus::Pass,
                            source_rel_path: None,
                            source_sha256: None,
                            detail: format!("{} = {}", eval.expression, eval.formatted),
                            context_excerpt: None,
                        }
                    } else {
                        CheckResult {
                            spec_id: id.clone(),
                            kind: CheckKind::Calc,
                            status: CheckStatus::Fail,
                            source_rel_path: None,
                            source_sha256: None,
                            detail: format!(
                                "算式 {} 计算结果为 {}，与预期 {} 不符",
                                eval.expression,
                                eval.formatted,
                                expected_result.as_deref().unwrap_or("")
                            ),
                            context_excerpt: None,
                        }
                    }
                }
                Err(e) => CheckResult {
                    spec_id: id.clone(),
                    kind: CheckKind::Calc,
                    status: CheckStatus::Fail,
                    source_rel_path: None,
                    source_sha256: None,
                    detail: format!("算式 '{expression}' 无法求值: {e}"),
                    context_excerpt: None,
                },
            },
            CheckSpec::DateDiff {
                id,
                occurred_at,
                reference_date,
                window_days,
                window_range,
            } => {
                let range_arr = window_range.map(|(a, b)| [a, b]);
                match date_diff::evaluate_date_diff(
                    occurred_at,
                    Some(reference_date.as_str()),
                    *window_days,
                    range_arr,
                ) {
                    Ok(eval) => CheckResult {
                        spec_id: id.clone(),
                        kind: CheckKind::DateDiff,
                        status: CheckStatus::Pass,
                        source_rel_path: None,
                        source_sha256: None,
                        detail: format!(
                            "{} -> {} : {}",
                            eval.occurred_date, eval.reference_date, eval.status_label
                        ),
                        context_excerpt: None,
                    },
                    Err(e) => CheckResult {
                        spec_id: id.clone(),
                        kind: CheckKind::DateDiff,
                        status: CheckStatus::Fail,
                        source_rel_path: None,
                        source_sha256: None,
                        detail: format!("日期差计算失败: {e}"),
                        context_excerpt: None,
                    },
                }
            }
            CheckSpec::Custom {
                id,
                name,
                source_rel_path,
                ..
            } => CheckResult {
                spec_id: id.clone(),
                kind: CheckKind::Custom,
                status: CheckStatus::Unverified,
                source_rel_path: source_rel_path.clone(),
                source_sha256: None,
                detail: format!("未知自定义校验 '{name}'，诚实标为 UNVERIFIED"),
                context_excerpt: None,
            },
        }
    }
}
