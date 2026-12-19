use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use axum::http::StatusCode;
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::agent::compact::{
    build_compacted_history, compact_history, effective_context_tokens,
    split_history_for_compaction, DEFAULT_KEEP_RECENT_MESSAGES,
};
use crate::agent::normalize::{normalize_history, trim_history_preserving_pairs};
use crate::agent::{AgentConfig, AgentRuntime, AgentTranscriptTarget};
use crate::attachments::AttachmentStore;
use crate::config::{
    is_loopback_url, is_valid_provider_profile_id, resolve_api_key_with_data_dir, AppConfig,
    ConfigSource, ModelProfile, ProviderKind, ReasoningEffort, SavedConfig, SavedProviderProfile,
};
use crate::ledger::{
    BranchFileOp, BranchInfo, CaseId, CaseRepo, ClinicalKind, ConfirmMergeOutcome,
    ConfirmMergeRequest, LedgerError, LiveSourceSha256, MainCommitSummary, MainMonotonicityStatus,
    MergePreview, MergeProposalDraft, StaleLockFile, TimelineEntry, TreeFileEntry, VerifyReport,
};
use crate::mcp::{
    McpManager, McpProxyTool, McpServerSummary, McpSummary,
};
use crate::plugins::{PluginDiagnostic, PluginRegistry};
use crate::protocol::{
    AttachmentRef, ChatMessage, FinishReason, Role, StreamEvent, TokenUsage, ToolCall,
};
use crate::provider::models_probe::{probe_models, ModelMetadata, ProviderProbeResult};
use crate::provider::{build_provider_from_config, Provider};
use crate::source::{
    display_clean_path, validate_mount_alias, ReadLinesResult, SourceRoot,
};
use crate::tools::{ActiveCaseBinding, CompositeCheckEvaluator, ToolContext, ToolRegistry};
use crate::transcript::{
    branch_scope, LoadedTranscript, TranscriptError, TranscriptRecord, TranscriptStore,
};

pub const STREAM_CHANNEL_CAPACITY: usize = 256;
pub const DEFAULT_SESSION_KEY: &str = "__default__";

// CLI exit codes. `EngineError::classify` is the single place where an engine
// error is translated into (HTTP status, CLI exit code, stable error code).
pub const EXIT_OK: u8 = 0;
pub const EXIT_ERROR: u8 = 1;
pub const EXIT_CONFIG_OR_USAGE: u8 = 2;
pub const EXIT_VERIFICATION_FAILED: u8 = 3;
pub const EXIT_UNVERIFIED_ACK_REQUIRED: u8 = 4;
pub const EXIT_CONFLICT: u8 = 5;
pub const EXIT_NOT_FOUND: u8 = 6;
pub const EXIT_INTERRUPTED: u8 = 130;

pub fn build_session_key(case_id: Option<&str>, branch: Option<&str>, session_id: &str) -> String {
    let bucket = case_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("scratch");
    format!("{bucket}:{}:{session_id}", branch_scope(branch))
}

pub fn current_os_username() -> String {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local-operator".to_string())
}

pub fn sanitize_case_dir_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let mut out = String::new();
    for ch in trimmed.chars() {
        if ch.is_alphanumeric() || ch == '-' || ch == '_' || ('\u{4E00}'..='\u{9FFF}').contains(&ch)
        {
            out.push(ch);
        } else if ch.is_whitespace() {
            out.push('-');
        }
    }
    let cleaned = out.trim_matches('-').to_string();
    if cleaned.is_empty() {
        format!("case-{}", &uuid::Uuid::new_v4().to_string()[..8])
    } else {
        cleaned
    }
}

pub fn parse_compact_command(raw: &str) -> Option<Option<&str>> {
    let trimmed = raw.trim();
    if trimmed == "/compact" {
        return Some(None);
    }
    trimmed.strip_prefix("/compact").and_then(|rest| {
        if rest.starts_with(char::is_whitespace) {
            let arg = rest.trim();
            Some(if arg.is_empty() { None } else { Some(arg) })
        } else {
            None
        }
    })
}

/// Thin runtime-only system instruction for Clinical-OS agent loop.
/// Strictly obeys `AGENTS.md`: zero static clinical rules, zero rigid note templates.
pub fn build_thin_runtime_system_prompt_with_plugins(
    case_name: Option<&str>,
    branch_name: Option<&str>,
    source_display: Option<&str>,
    tool_names: &[String],
    clinician_instructions: Option<&str>,
    skills_index: Option<&str>,
) -> String {
    let has_plugin_author = tool_names.iter().any(|n| n == "plugin_author");

    let mut lines = Vec::new();
    lines.push("你是 Clinical-OS 内的临床认知助手。".to_string());
    match (case_name, branch_name) {
        (Some(cn), Some(bn)) => lines.push(format!(
            "当前病例「{cn}」工作分支 `{bn}`：工作分支内可自由读写病历与起草提案；`main` 主账本仅由人经「确认·留痕并合并」写入；合前门禁只核验 `proposal.claims` 中的主张快照。"
        )),
        (Some(cn), None) => lines.push(format!(
            "当前病例「{cn}」处于 main 只读态（禁止写入病历）；`main` 主账本仅由人经「确认·留痕并合并」写入；合前门禁只核验 `proposal.claims` 中的主张快照。"
        )),
        _ => lines.push("当前未绑定病例（纯问答模式，无病历写入权限）。".to_string()),
    }
    if let Some(root_disp) = source_display {
        lines.push(format!("只读真源路径：{root_disp}（只读）。"));
    }
    lines.push("权限红线：`sources/` 为只读真源，严禁手改。".to_string());
    if has_plugin_author {
        lines.push("专科插件：`plugin_author` 是插件写入入口；`sources/` 只能经 `import_source` 导入，不可手改。".to_string());
    }
    let has_mcp_tools = tool_names.iter().any(|n| n.starts_with("mcp__"));
    lines.push("观察边界：附件、图片及本机路径（read_attachment / view_image）仅作观察参考，严禁直接作为 verify_quote 确定性绿灯依据。".to_string());
    if has_mcp_tools {
        lines.push("观察边界：外部 MCP 工具（mcp__*）返回的文本/检索/OCR/图片结果仅作观察参考，严禁直接作为 verify_quote 确定性绿灯依据，也不得自动写入 sources/ 验真域。".to_string());
    }
    if let Some(skills_block) = skills_index.map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(String::new());
        lines.push(skills_block.to_string());
    }
    if let Some(pref) = clinician_instructions.map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(String::new());
        lines.push(
            "## 医生个人偏好（CLINICIAN.md，仅风格参考，不作为患者临床事实依据）".to_string(),
        );
        lines.push(pref.to_string());
    }
    lines.join("\n")
}

#[derive(Debug)]
pub enum EngineError {
    DataDirNotConfigured,
    SourceDirNotConfigured,
    InvalidInput { code: &'static str, message: String },
    NotFound { code: &'static str, message: String },
    Conflict { code: &'static str, message: String },
    Ledger(LedgerError),
    ProviderBuild(String),
    CompactionFailed(String),
    Io(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DataDirNotConfigured => {
                write!(f, "未配置 --data-dir 数据目录，无法访问病例仓或会话库")
            }
            Self::SourceDirNotConfigured => write!(f, "未配置 --source-dir 只读源目录"),
            Self::InvalidInput { message, .. }
            | Self::NotFound { message, .. }
            | Self::Conflict { message, .. }
            | Self::ProviderBuild(message)
            | Self::CompactionFailed(message)
            | Self::Io(message) => write!(f, "{message}"),
            Self::Ledger(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for EngineError {}

impl EngineError {
    /// Single source of truth for error classification:
    /// `(HTTP status, CLI exit code, stable error code)`.
    pub fn classify(&self) -> (StatusCode, u8, &'static str) {
        use StatusCode as S;
        match self {
            Self::DataDirNotConfigured => (S::SERVICE_UNAVAILABLE, EXIT_CONFIG_OR_USAGE, "data_dir_not_configured"),
            Self::SourceDirNotConfigured => (S::SERVICE_UNAVAILABLE, EXIT_CONFIG_OR_USAGE, "source_dir_not_configured"),
            Self::InvalidInput { code, .. } => (S::BAD_REQUEST, EXIT_CONFIG_OR_USAGE, *code),
            Self::NotFound { code, .. } => (S::NOT_FOUND, EXIT_NOT_FOUND, *code),
            Self::Conflict { code, .. } => (S::CONFLICT, EXIT_CONFLICT, *code),
            Self::Ledger(lerr) => match lerr {
                LedgerError::VerificationFailed(_) => (S::UNPROCESSABLE_ENTITY, EXIT_VERIFICATION_FAILED, "verification_failed_blocked"),
                LedgerError::UnverifiedRequiresAcknowledgement(_) => (S::PRECONDITION_REQUIRED, EXIT_UNVERIFIED_ACK_REQUIRED, "unverified_requires_ack"),
                LedgerError::BranchNotFound(_) | LedgerError::RefNotFound(_) => (S::NOT_FOUND, EXIT_NOT_FOUND, "not_found"),
                LedgerError::BranchAlreadyExists(_) | LedgerError::ReferenceOutOfDate { .. } | LedgerError::BranchHeadDrifted { .. } | LedgerError::MainHeadDrifted { .. } | LedgerError::MergeConflict(_) | LedgerError::CaseCollision { .. } => (S::CONFLICT, EXIT_CONFLICT, "conflict"),
                LedgerError::ProtectedMainBranch(_) | LedgerError::InvalidRefName(_) | LedgerError::InvalidPath(_) | LedgerError::InvalidTrailer(_) | LedgerError::InvalidCorrectionTarget(_) | LedgerError::MissingMergeBase(_) => (S::BAD_REQUEST, EXIT_CONFIG_OR_USAGE, "bad_request"),
                LedgerError::LockPermissionDenied { .. } | LedgerError::LockAlreadyExists { .. } => (S::LOCKED, EXIT_CONFLICT, "lock_conflict"),
                _ => (S::INTERNAL_SERVER_ERROR, EXIT_ERROR, "internal_error"),
            },
            Self::ProviderBuild(_) => (S::BAD_REQUEST, EXIT_CONFIG_OR_USAGE, "provider_build_failed"),
            Self::CompactionFailed(_) => (S::BAD_GATEWAY, EXIT_ERROR, "compaction_failed"),
            Self::Io(_) => (S::INTERNAL_SERVER_ERROR, EXIT_ERROR, "io_error"),
        }
    }
}

impl From<LedgerError> for EngineError {
    fn from(err: LedgerError) -> Self {
        Self::Ledger(err)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CaseSummary {
    pub case_id: String,
    pub name: String,
    pub main_head: String,
    pub branches: Vec<BranchInfo>,
    pub stale_locks: Vec<StaleLockFile>,
    pub main_monotonicity: MainMonotonicityStatus,
}

#[derive(Debug, Clone, Serialize)]
pub struct CaseDetail {
    pub case_id: String,
    pub name: String,
    pub main_head: String,
    pub branches: Vec<BranchInfo>,
    pub main_files: Vec<TreeFileEntry>,
    pub main_history: Vec<MainCommitSummary>,
    pub stale_locks: Vec<StaleLockFile>,
    pub main_monotonicity: MainMonotonicityStatus,
}

#[derive(Debug, Clone, Serialize)]
pub struct BranchSummary {
    pub name: String,
    pub full_ref: String,
    pub head_oid: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BranchFileContent {
    pub path: String,
    pub size: usize,
    pub content: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BranchFilesSnapshot {
    pub branch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_oid: Option<String>,
    pub read_only: bool,
    pub files: Vec<BranchFileContent>,
    pub proposal_draft: Option<MergeProposalDraft>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BranchPreview {
    pub preview: MergePreview,
    pub report: Option<VerifyReport>,
    pub proposal_draft: Option<MergeProposalDraft>,
    pub main_history: Vec<MainCommitSummary>,
    pub default_confirmed_by: String,
    pub default_occurred_at: String,
}

#[derive(Debug, Clone)]
pub struct MergeBranchInput {
    pub expected_branch_head: String,
    pub expected_main_head: String,
    pub kind: String,
    pub occurred_at: String,
    pub corrects_commit: Option<String>,
    pub subject: String,
    pub body: Option<String>,
    pub confirmed_by: Option<String>,
    pub session_ref: Option<String>,
    pub acknowledge_unverified: bool,
    pub delete_branch: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PluginSummary {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub skills: Vec<String>,
    pub has_sources: bool,
    pub has_mcp: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceStatus {
    pub ok: bool,
    pub data_dir: Option<String>,
    pub source_dir: Option<String>,
    pub source_file_count: usize,
    pub os_user: String,
    pub provider: String,
    pub model: String,
    pub base_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<u64>,
    pub auto_compact_percent: u8,
    pub input_modalities: Vec<String>,
    pub plugins: Vec<PluginSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<McpServerSummary>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceFileInfo {
    pub rel_path: String,
    pub size_bytes: usize,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceListResult {
    pub ok: bool,
    pub configured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    pub files: Vec<SourceFileInfo>,
}

#[derive(Debug, Clone)]
pub struct RestoredSession {
    pub session_id: String,
    pub loaded: LoadedTranscript,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompactSessionResult {
    pub compacted: bool,
    pub epoch: u64,
    pub folded_messages: usize,
    pub kept_messages: usize,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceMountEntry {
    pub alias: String,
    pub path: String,
    pub available: bool,
    pub file_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceMountsOverview {
    pub primary: Option<SourceMountEntry>,
    pub saved_mounts: Vec<SourceMountEntry>,
    pub plugin_mounts: Vec<SourceMountEntry>,
}

/// Deterministic single-file Markdown export of a case's `main` ledger.
#[derive(Debug, Clone, Serialize)]
pub struct MainExportResult {
    pub case_id: String,
    pub file_count: usize,
    pub filename: String,
    pub markdown: String,
}

/// Render a `main` files snapshot as one deterministic Markdown document.
/// Files are ordered by path; each body is kept verbatim under its own heading.
pub fn render_main_export(snapshot: &BranchFilesSnapshot) -> String {
    let mut files: Vec<_> = snapshot.files.iter().collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut out = String::from("# Clinical-OS · main\n");
    for file in files {
        out.push_str("\n---\n\n## ");
        out.push_str(&file.path);
        out.push_str("\n\n");
        out.push_str(&file.content);
        if !file.content.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// Machine-readable snapshot of one read-only `/doctor` run.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub provider: DoctorProviderSection,
    pub sources: SourceMountsOverview,
    pub plugins: DoctorPluginsSection,
    pub clinician: DoctorClinicianSection,
    pub cases: DoctorCasesSection,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorProviderSection {
    pub provider: ProviderKind,
    pub model: String,
    pub base_url: String,
    pub config_source: ConfigSource,
    pub has_api_key: bool,
    pub api_key_source: String,
    pub probe: ProviderProbeResult,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorPluginsSection {
    pub plugin_count: usize,
    pub skill_count: usize,
    pub diagnostics: Vec<PluginDiagnostic>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorClinicianSection {
    pub path: Option<String>,
    pub exists: bool,
    pub clinician_instructions_loaded: bool,
    pub clinician_instructions_snapshot_taken: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorCasesSection {
    pub cases: Vec<CaseSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Read-only snapshot of the human-authored `CLINICIAN.md` file and session snapshot state.
#[derive(Debug, Clone, Serialize)]
pub struct ClinicianInstructionsView {
    pub path: Option<String>,
    pub exists: bool,
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_error: Option<String>,
    pub clinician_instructions_loaded: bool,
    pub clinician_instructions_snapshot_taken: bool,
}

/// Result of a human-initiated `CLINICIAN.md` save/clear via the settings API.
#[derive(Debug, Clone, Serialize)]
pub struct UpdateClinicianInstructionsResult {
    pub path: String,
    pub exists: bool,
    pub cleared: bool,
    pub bytes: usize,
    pub requires_new_session: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelProfileStatus {
    pub name: String,
    pub provider: ProviderKind,
    pub model: String,
    pub api_key_env: String,
    pub key_ready: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderConfigView {
    pub has_api_key: bool,
    pub api_key_source: &'static str,
    pub api_key_env: String,
    pub config_source: ConfigSource,
    pub provider: ProviderKind,
    pub base_url: String,
    pub model: String,
    pub model_display_name: Option<String>,
    pub context_window_tokens: Option<u64>,
    pub max_tokens: u32,
    pub auto_compact_percent: u8,
    pub input_modalities: Vec<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub persisted: bool,
    pub model_profiles: Vec<ModelProfileStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_profile_id: Option<String>,
}

impl ProviderConfigView {
    pub fn from_config(cfg: &AppConfig) -> Self {
        let model_profiles = cfg
            .model_profiles
            .iter()
            .map(|(name, profile)| {
                let provider = profile.provider;
                let base_url = if profile.base_url.trim().is_empty() {
                    provider.default_base_url().to_string()
                } else {
                    profile.base_url.trim().to_string()
                };
                let api_key_env = if profile.api_key_env.trim().is_empty() {
                    provider.default_api_key_env().to_string()
                } else {
                    profile.api_key_env.trim().to_string()
                };
                let has_override = profile
                    .api_key_override
                    .as_deref()
                    .is_some_and(|k| !k.trim().is_empty());
                let env_ready =
                    resolve_api_key_with_data_dir(&api_key_env, cfg.data_dir.as_deref()).is_some();
                let key_ready = provider == ProviderKind::Mock
                    || is_loopback_url(&base_url)
                    || has_override
                    || env_ready;
                ModelProfileStatus {
                    name: name.clone(),
                    provider,
                    model: profile.model.clone(),
                    api_key_env,
                    key_ready,
                }
            })
            .collect();
        Self {
            has_api_key: cfg.has_api_key(),
            api_key_source: cfg.api_key_source(),
            api_key_env: cfg.api_key_env.clone(),
            config_source: cfg.config_source,
            provider: cfg.provider,
            base_url: cfg.base_url.clone(),
            model: cfg.model.clone(),
            model_display_name: cfg.model_display_name.clone(),
            context_window_tokens: cfg.context_window_tokens,
            max_tokens: cfg.max_tokens,
            auto_compact_percent: cfg.auto_compact_percent,
            input_modalities: cfg.input_modalities.clone(),
            reasoning_effort: cfg.reasoning_effort,
            persisted: cfg
                .data_dir
                .as_deref()
                .is_some_and(SavedConfig::exists),
            model_profiles,
            active_profile_id: cfg
                .effective_active_provider_profile()
                .map(str::to_string),
        }
    }

    /// Builds the update draft that mirrors this view (no API key is carried).
    pub fn update_input(&self) -> UpdateProviderConfigInput {
        UpdateProviderConfigInput {
            provider: self.provider,
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            model_display_name: self.model_display_name.clone(),
            api_key_env: Some(self.api_key_env.clone()),
            api_key: None,
            context_window_tokens: self.context_window_tokens,
            max_tokens: self.max_tokens,
            auto_compact_percent: self.auto_compact_percent,
            input_modalities: self.input_modalities.clone(),
            reasoning_effort: self.reasoning_effort,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProviderProbeInput {
    pub provider: ProviderKind,
    pub base_url: String,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub profile_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateProviderConfigInput {
    pub provider: ProviderKind,
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub model_display_name: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub context_window_tokens: Option<u64>,
    pub max_tokens: u32,
    pub auto_compact_percent: u8,
    #[serde(default)]
    pub input_modalities: Vec<String>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
}

fn default_profile_max_tokens() -> u32 {
    8192
}

fn default_profile_auto_compact_percent() -> u8 {
    80
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderProfileView {
    pub id: String,
    pub name: String,
    pub provider: ProviderKind,
    pub base_url: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_display_name: Option<String>,
    pub api_key_env: String,
    pub has_api_key: bool,
    pub has_saved_api_key: bool,
    pub api_key_source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<u64>,
    pub max_tokens: u32,
    pub auto_compact_percent: u8,
    pub input_modalities: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
}

impl ProviderProfileView {
    pub fn from_profile(id: &str, profile: &SavedProviderProfile, data_dir: Option<&Path>) -> Self {
        let effective_env = if profile.api_key_env.trim().is_empty() {
            profile.provider.default_api_key_env()
        } else {
            profile.api_key_env.trim()
        };
        let has_saved_api_key = profile
            .api_key_override
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty());
        let env_ready = resolve_api_key_with_data_dir(effective_env, data_dir).is_some();
        let api_key_source = if has_saved_api_key {
            "override"
        } else if env_ready {
            "env"
        } else {
            "none"
        };
        Self {
            id: id.to_string(),
            name: if profile.name.trim().is_empty() {
                id.to_string()
            } else {
                profile.name.clone()
            },
            provider: profile.provider,
            base_url: profile.base_url.clone(),
            model: profile.model.clone(),
            model_display_name: profile.model_display_name.clone(),
            api_key_env: effective_env.to_string(),
            has_api_key: has_saved_api_key || env_ready,
            has_saved_api_key,
            api_key_source,
            context_window_tokens: profile.context_window_tokens,
            max_tokens: profile.max_tokens,
            auto_compact_percent: profile.auto_compact_percent,
            input_modalities: profile.input_modalities.clone(),
            reasoning_effort: profile.reasoning_effort,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderProfilesListView {
    pub ok: bool,
    pub active_profile_id: Option<String>,
    pub profiles: Vec<ProviderProfileView>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpsertProviderProfileInput {
    pub name: String,
    pub provider: ProviderKind,
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub model_display_name: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: bool,
    #[serde(default)]
    pub context_window_tokens: Option<u64>,
    #[serde(default = "default_profile_max_tokens")]
    pub max_tokens: u32,
    #[serde(default = "default_profile_auto_compact_percent")]
    pub auto_compact_percent: u8,
    #[serde(default)]
    pub input_modalities: Vec<String>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub activate: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpsertProviderProfileResult {
    pub ok: bool,
    pub profile: ProviderProfileView,
    pub active_profile_id: Option<String>,
    pub provider_config: ProviderConfigView,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeleteProviderProfileResult {
    pub ok: bool,
    pub profile_id: String,
    pub deleted: bool,
    pub active_profile_id: Option<String>,
}

fn validate_provider_limits(
    auto_compact_percent: u8,
    context_window_tokens: Option<u64>,
    max_tokens: u32,
) -> Result<(), EngineError> {
    if !(10..=95).contains(&auto_compact_percent) {
        return Err(EngineError::InvalidInput {
            code: "invalid_auto_compact_percent",
            message: format!(
                "自动压缩阈值 ({auto_compact_percent}) 必须在 10..=95 之间"
            ),
        });
    }
    if let Some(win) = context_window_tokens {
        if win < 1024 {
            return Err(EngineError::InvalidInput {
                code: "invalid_context_window",
                message: "上下文窗口大小不能小于 1024 tokens".to_string(),
            });
        }
    }
    if max_tokens < 1 {
        return Err(EngineError::InvalidInput {
            code: "invalid_max_tokens",
            message: "最大输出 max_tokens 不能小于 1".to_string(),
        });
    }
    Ok(())
}

fn validate_profile_id(profile_id: &str) -> Result<(), EngineError> {
    if !is_valid_provider_profile_id(profile_id) {
        return Err(EngineError::InvalidInput {
            code: "invalid_profile_id",
            message: "profile_id 必须为 1..=64 位 ASCII 字母、数字、连字符或下划线".to_string(),
        });
    }
    Ok(())
}

fn apply_profile_to_config(
    base: &AppConfig,
    profile_id: &str,
    profile: &SavedProviderProfile,
) -> AppConfig {
    let base_url = {
        let trimmed = profile.base_url.trim();
        if trimmed.is_empty() && profile.provider == ProviderKind::Mock {
            ProviderKind::Mock.default_base_url().to_string()
        } else {
            trimmed.to_string()
        }
    };
    let model = {
        let trimmed = profile.model.trim();
        if trimmed.is_empty() && profile.provider == ProviderKind::Mock {
            "mock".to_string()
        } else {
            trimmed.to_string()
        }
    };
    let api_key_env = {
        let trimmed = profile.api_key_env.trim();
        if trimmed.is_empty() {
            profile.provider.default_api_key_env().to_string()
        } else {
            trimmed.to_string()
        }
    };
    let override_key = profile
        .api_key_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let api_key = override_key
        .clone()
        .or_else(|| resolve_api_key_with_data_dir(&api_key_env, base.data_dir.as_deref()));

    let mut next_config = base.clone();
    next_config.provider = profile.provider;
    next_config.config_source = if next_config.data_dir.is_some() {
        ConfigSource::SavedConfig
    } else {
        ConfigSource::Explicit
    };
    next_config.base_url = base_url;
    next_config.model = model;
    next_config.model_display_name = profile
        .model_display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    next_config.api_key_env = api_key_env;
    next_config.api_key_override = override_key;
    next_config.api_key = api_key;
    next_config.context_window_tokens = profile.context_window_tokens;
    next_config.max_tokens = profile.max_tokens;
    next_config.auto_compact_percent = profile.auto_compact_percent;
    next_config.input_modalities = profile
        .input_modalities
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    next_config.reasoning_effort = profile.reasoning_effort;
    next_config.active_provider_profile = Some(profile_id.to_string());
    next_config
}

fn save_provider_profiles_preserving_top_level(
    data_dir: &Path,
    next_config: &AppConfig,
) -> Result<(), EngineError> {
    let to_save = if next_config.config_source == ConfigSource::SavedConfig {
        SavedConfig::from_app_config(next_config)
    } else {
        match SavedConfig::load(data_dir) {
            Ok(Some(mut disk)) => {
                disk.provider_profiles = next_config.provider_profiles.clone();
                if disk
                    .active_provider_profile
                    .as_deref()
                    .is_some_and(|id| !disk.provider_profiles.contains_key(id))
                {
                    disk.active_provider_profile = None;
                }
                disk
            }
            Ok(None) => {
                let mut minimal = SavedConfig::from_app_config(next_config);
                minimal.provider = ProviderKind::OpenAiChat;
                minimal.base_url.clear();
                minimal.model.clear();
                minimal.model_display_name = None;
                minimal.api_key_env.clear();
                minimal.api_key_override = None;
                minimal.active_provider_profile = None;
                minimal
            }
            Err(err) => {
                return Err(EngineError::Io(format!("读取现有 config.json 失败: {err}")));
            }
        }
    };
    to_save
        .save(data_dir)
        .map_err(|err| EngineError::Io(format!("保存模型配置方案失败: {err}")))
}

/// Caller's model decision after the engine probes `/models`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelChoice {
    /// Keep the draft model; when it is empty, adopt the first model listed by the probe.
    Auto,
    /// Explicitly choose a model id (returned by the CLI picker).
    Pick(String),
    /// Do not apply or persist anything.
    Skip,
}

/// Input for [`ClinicalEngine::probe_and_apply_provider_config`].
#[derive(Debug, Clone)]
pub struct ProviderModelSetupInput {
    pub update: UpdateProviderConfigInput,
    /// When false, probe metadata must not overwrite an explicitly pinned context window.
    pub apply_probe_context_window: bool,
}

/// Outcome of the engine's single probe + apply entry.
#[derive(Debug, Clone)]
pub struct ProviderModelSetupOutcome {
    pub probe: ProviderProbeResult,
    pub applied: Option<ProviderConfigView>,
}

fn apply_model_metadata(update: &mut UpdateProviderConfigInput, meta: &ModelMetadata, apply_context_window: bool) {
    update.model = meta.id.clone();
    update.model_display_name = meta.display_name.clone();
    if apply_context_window {
        if let Some(win) = meta.context_window {
            update.context_window_tokens = Some(win);
        }
    }
    if let Some(max_out) = meta.max_output_tokens {
        update.max_tokens = max_out.clamp(1, u64::from(u32::MAX)) as u32;
    }
    if !meta.input_modalities.is_empty() {
        update.input_modalities = meta.input_modalities.clone();
    }
}

#[derive(Debug, Clone)]
pub struct ChatAttachmentRefInput {
    pub id: String,
    pub filename: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ChatTurnInput {
    pub message: String,
    pub case_id: Option<String>,
    pub branch: Option<String>,
    pub session_id: Option<String>,
    pub enable_tools: Option<bool>,
    pub attachments: Vec<ChatAttachmentRefInput>,
    pub reasoning_effort: Option<ReasoningEffort>,
}

pub struct StartedChatTurn {
    pub session_id: String,
    pub session_key: String,
    pub turn_id: u64,
    pub resolved_case_id: Option<String>,
    pub resolved_case_name: Option<String>,
    pub active_binding: Arc<RwLock<ActiveCaseBinding>>,
    pub cancel: CancellationToken,
    pub rx: mpsc::Receiver<StreamEvent>,
    pub done_rx: oneshot::Receiver<()>,
}

impl StartedChatTurn {
    pub fn final_binding(&self) -> ActiveCaseBinding {
        self.active_binding
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionContextInfo {
    pub session_id: String,
    pub case_id: Option<String>,
    pub context_window_tokens: Option<u64>,
    pub auto_compact_percent: u8,
    pub compaction_epoch: u64,
    pub message_count: usize,
    pub last_usage: Option<TokenUsage>,
    pub clinician_instructions_path: Option<String>,
    pub clinician_instructions_loaded: bool,
    /// Whether this session has already frozen its `CLINICIAN.md` snapshot.
    /// `false` means the file has not been read into this session yet.
    pub clinician_instructions_snapshot_taken: bool,
    pub plugins: Vec<PluginSummary>,
    pub source_file_count: usize,
}

#[derive(Debug, Clone)]
struct ActiveTurn {
    id: u64,
    cancel: CancellationToken,
}

#[derive(Debug, Default)]
struct SessionState {
    history: Vec<ChatMessage>,
    session_epoch: u64,
    compaction_epoch: u64,
    active_turn: Option<ActiveTurn>,
    clinician_instructions_snapshot: Option<Option<String>>,
    skills_index_snapshot: Option<Option<String>>,
    plugins_snapshot: Option<Arc<PluginRegistry>>,
    model_profiles_snapshot: Option<BTreeMap<String, ModelProfile>>,
    mcp_tools_snapshot: Option<Arc<Vec<Arc<McpProxyTool>>>>,
    last_usage: Option<TokenUsage>,
    context_window_tokens: Option<u64>,
}

pub struct CompactionSlot {
    pub session_key: String,
    pub turn_id: u64,
    pub session_epoch: u64,
    pub compaction_epoch: u64,
    pub history: Vec<ChatMessage>,
    pub cancel: CancellationToken,
}

#[derive(Debug, Default)]
struct SessionStore {
    by_key: HashMap<String, SessionState>,
    next_turn_id: u64,
}

pub struct EngineTurnGuard {
    engine: Arc<ClinicalEngine>,
    session_key: String,
    turn_id: u64,
}

impl Drop for EngineTurnGuard {
    fn drop(&mut self) {
        self.engine.release_turn(&self.session_key, self.turn_id);
    }
}

pub struct ClinicalEngine {
    runtime: RwLock<(AppConfig, Arc<dyn Provider>)>,
    config_write_lock: Mutex<()>,
    sessions: Mutex<SessionStore>,
    mcp: Arc<McpManager>,
}

impl ClinicalEngine {
    pub fn new(config: AppConfig, provider: Arc<dyn Provider>) -> Arc<Self> {
        let mcp = Arc::new(McpManager::new(config.data_dir.clone()));
        Arc::new(Self {
            runtime: RwLock::new((config, provider)),
            config_write_lock: Mutex::new(()),
            sessions: Mutex::new(SessionStore::default()),
            mcp,
        })
    }

    /// Discovers and connects all configured MCP servers once (lazy, idempotent).
    pub async fn ensure_mcp_initialized(&self) {
        let plugins = self.load_plugin_registry();
        self.mcp.ensure_initialized(&plugins).await;
    }

    /// Re-discovers `.mcp.json` configs and reconnects all MCP servers.
    /// Existing sessions keep their frozen tool snapshot; `/clear` or a new session picks up changes.
    pub async fn reload_mcp(&self) {
        let plugins = self.load_plugin_registry();
        self.mcp.reload(&plugins).await;
    }

    /// Gracefully shuts down all MCP child processes / HTTP sessions.
    pub async fn shutdown_mcp(&self) {
        self.mcp.shutdown_all().await;
    }

    pub fn mcp_summary(&self) -> McpSummary {
        self.mcp.summary()
    }

    fn read_runtime(&self) -> std::sync::RwLockReadGuard<'_, (AppConfig, Arc<dyn Provider>)> {
        self.runtime.read().unwrap_or_else(|poisoned| {
            tracing::warn!("runtime rwlock was poisoned; recovering inner state");
            poisoned.into_inner()
        })
    }

    pub fn current_config(&self) -> AppConfig {
        self.read_runtime().0.clone()
    }

    pub fn current_provider(&self) -> Arc<dyn Provider> {
        Arc::clone(&self.read_runtime().1)
    }

    pub fn update_provider(&self, config: AppConfig, provider: Arc<dyn Provider>) {
        let mut guard = self
            .runtime
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = (config, provider);
    }

    fn lock_config_write(&self) -> MutexGuard<'_, ()> {
        self.config_write_lock.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("config_write_lock mutex was poisoned; recovering inner state");
            poisoned.into_inner()
        })
    }

    fn lock_sessions(&self) -> MutexGuard<'_, SessionStore> {
        self.sessions.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("session mutex was poisoned; recovering inner state");
            poisoned.into_inner()
        })
    }

    pub fn history_snapshot(&self) -> Vec<ChatMessage> {
        self.lock_sessions()
            .by_key
            .get(DEFAULT_SESSION_KEY)
            .map(|s| s.history.clone())
            .unwrap_or_default()
    }

    pub fn session_history_snapshot(
        &self,
        case_id: Option<&str>,
        branch: Option<&str>,
        session_id: &str,
    ) -> Vec<ChatMessage> {
        let key = build_session_key(case_id, branch, session_id);
        self.lock_sessions()
            .by_key
            .get(&key)
            .map(|s| s.history.clone())
            .unwrap_or_default()
    }

    pub fn is_turn_active(&self) -> bool {
        self.lock_sessions()
            .by_key
            .values()
            .any(|s| s.active_turn.is_some())
    }

    pub fn session_epoch(&self) -> u64 {
        self.lock_sessions()
            .by_key
            .get(DEFAULT_SESSION_KEY)
            .map(|s| s.session_epoch)
            .unwrap_or(0)
    }

    pub fn release_turn(&self, session_key: &str, turn_id: u64) {
        let mut store = self.lock_sessions();
        if let Some(session) = store.by_key.get_mut(session_key) {
            if session.active_turn.as_ref().is_some_and(|t| t.id == turn_id) {
                session.active_turn = None;
            }
        }
    }

    pub(crate) fn commit_agent_history_and_release(
        &self,
        session_key: &str,
        turn_id: u64,
        epoch: u64,
        history: Vec<ChatMessage>,
        last_usage: Option<TokenUsage>,
    ) {
        let mut store = self.lock_sessions();
        if let Some(session) = store.by_key.get_mut(session_key) {
            if session.session_epoch == epoch {
                session.history = history;
                if let Some(usage) = last_usage {
                    session.last_usage = Some(usage);
                }
            }
            if session.active_turn.as_ref().is_some_and(|t| t.id == turn_id) {
                session.active_turn = None;
            }
        }
    }

    pub(crate) fn commit_agent_history_and_rebind(
        &self,
        old_session_key: &str,
        new_session_key: &str,
        turn_id: u64,
        history: Vec<ChatMessage>,
        last_usage: Option<TokenUsage>,
    ) {
        let mut store = self.lock_sessions();
        let (clin_snap, skills_snap, plugins_snap, profiles_snap, mcp_snap, ctx_win) =
            if let Some(old_session) = store.by_key.get_mut(old_session_key) {
                if old_session.active_turn.as_ref().is_some_and(|t| t.id == turn_id) {
                    old_session.active_turn = None;
                }
                (
                    old_session.clinician_instructions_snapshot.clone(),
                    old_session.skills_index_snapshot.clone(),
                    old_session.plugins_snapshot.clone(),
                    old_session.model_profiles_snapshot.clone(),
                    old_session.mcp_tools_snapshot.clone(),
                    old_session.context_window_tokens,
                )
            } else {
                (None, None, None, None, None, None)
            };

        let new_session = store.by_key.entry(new_session_key.to_string()).or_default();
        if new_session.active_turn.is_none() {
            new_session.history = history;
            if let Some(usage) = last_usage {
                new_session.last_usage = Some(usage);
            }
            if new_session.clinician_instructions_snapshot.is_none() {
                new_session.clinician_instructions_snapshot = clin_snap;
            }
            if new_session.skills_index_snapshot.is_none() {
                new_session.skills_index_snapshot = skills_snap;
            }
            if new_session.plugins_snapshot.is_none() {
                new_session.plugins_snapshot = plugins_snap;
            }
            if new_session.model_profiles_snapshot.is_none() {
                new_session.model_profiles_snapshot = profiles_snap;
            }
            if new_session.mcp_tools_snapshot.is_none() {
                new_session.mcp_tools_snapshot = mcp_snap;
            }
            if new_session.context_window_tokens.is_none() {
                new_session.context_window_tokens = ctx_win;
            }
        }
    }

    pub fn replace_history_for_session(
        &self,
        case_id: Option<&str>,
        branch: Option<&str>,
        session_id: String,
        history: Vec<ChatMessage>,
    ) {
        let key = build_session_key(case_id, branch, &session_id);
        let active_cancel = {
            let mut store = self.lock_sessions();
            let session = store.by_key.entry(key).or_default();
            let cancel = session.active_turn.take().map(|t| t.cancel);
            session.session_epoch += 1;
            session.compaction_epoch = 0;
            session.history = history;
            session.clinician_instructions_snapshot = None;
            session.skills_index_snapshot = None;
            session.plugins_snapshot = None;
            session.model_profiles_snapshot = None;
            session.mcp_tools_snapshot = None;
            session.last_usage = None;
            cancel
        };
        if let Some(cancel) = active_cancel {
            cancel.cancel();
        }
    }

    pub fn try_acquire_compaction_slot(
        &self,
        case_id: Option<&str>,
        branch: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<CompactionSlot, ()> {
        let key = match session_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(sid) => build_session_key(case_id, branch, sid),
            None => DEFAULT_SESSION_KEY.to_string(),
        };
        let mut store = self.lock_sessions();
        let next_id = store.next_turn_id + 1;
        let session = store.by_key.entry(key.clone()).or_default();
        if session.active_turn.is_some() {
            return Err(());
        }
        let cancel = CancellationToken::new();
        session.active_turn = Some(ActiveTurn {
            id: next_id,
            cancel: cancel.clone(),
        });
        let session_epoch = session.session_epoch;
        let compaction_epoch = session.compaction_epoch;
        let history = session.history.clone();
        store.next_turn_id = next_id;
        Ok(CompactionSlot {
            session_key: key,
            turn_id: next_id,
            session_epoch,
            compaction_epoch,
            history,
            cancel,
        })
    }

    fn commit_compaction_and_release(
        &self,
        session_key: &str,
        turn_id: u64,
        expected_session_epoch: u64,
        new_history: Vec<ChatMessage>,
    ) -> Option<u64> {
        let mut store = self.lock_sessions();
        let mut new_compaction_epoch = None;
        if let Some(session) = store.by_key.get_mut(session_key) {
            if session.session_epoch == expected_session_epoch {
                session.history = new_history;
                session.compaction_epoch += 1;
                session.last_usage = None;
                new_compaction_epoch = Some(session.compaction_epoch);
            }
            if session.active_turn.as_ref().is_some_and(|t| t.id == turn_id) {
                session.active_turn = None;
            }
        }
        new_compaction_epoch
    }

    fn apply_auto_compaction(
        &self,
        session_key: &str,
        expected_session_epoch: u64,
        new_history: Vec<ChatMessage>,
    ) -> Option<u64> {
        let mut store = self.lock_sessions();
        let session = store.by_key.get_mut(session_key)?;
        if session.session_epoch != expected_session_epoch {
            return None;
        }
        session.history = new_history;
        session.compaction_epoch += 1;
        session.last_usage = None;
        Some(session.compaction_epoch)
    }

    pub fn cases_root_dir(&self) -> Result<PathBuf, EngineError> {
        let cfg = self.current_config();
        let data_dir = cfg.data_dir.ok_or(EngineError::DataDirNotConfigured)?;
        let dir = data_dir.join("cases");
        fs::create_dir_all(&dir)
            .map_err(|err| EngineError::Io(format!("创建病例根目录 '{}' 失败: {err}", dir.display())))?;
        Ok(dir)
    }

    /// Resolve `<data_dir>/cases` for read-only lookups without creating anything on disk.
    #[allow(clippy::result_large_err)]
    fn cases_root_path(&self) -> Result<PathBuf, EngineError> {
        let cfg = self.current_config();
        let data_dir = cfg.data_dir.ok_or(EngineError::DataDirNotConfigured)?;
        Ok(data_dir.join("cases"))
    }

    pub fn transcript_store(&self) -> Result<TranscriptStore, EngineError> {
        let cfg = self.current_config();
        let data_dir = cfg.data_dir.ok_or(EngineError::DataDirNotConfigured)?;
        Ok(TranscriptStore::new(data_dir))
    }

    pub fn attachment_store(&self) -> Result<AttachmentStore, EngineError> {
        let cfg = self.current_config();
        let data_dir = cfg.data_dir.ok_or(EngineError::DataDirNotConfigured)?;
        Ok(AttachmentStore::new(data_dir))
    }

    pub fn load_plugin_registry(&self) -> PluginRegistry {
        let cfg = self.current_config();
        PluginRegistry::load(cfg.effective_plugins_dir().as_deref(), true)
    }

    pub fn open_source_root_with_plugins(
        &self,
        plugins: &PluginRegistry,
    ) -> Result<Option<SourceRoot>, EngineError> {
        let cfg = self.current_config();
        let mut valid_extra_roots = BTreeMap::new();
        for (alias, dir) in &cfg.source_mounts {
            match dunce::canonicalize(dir) {
                Ok(canon) if canon.is_dir() => {
                    valid_extra_roots.insert(alias.clone(), canon);
                }
                Ok(_) => {
                    tracing::warn!(
                        alias = %alias,
                        path = %dir.display(),
                        "持久化只读真源路径不是目录，已跳过该挂载项"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        alias = %alias,
                        path = %dir.display(),
                        error = %err,
                        "持久化只读真源目录不可用，已跳过该挂载项"
                    );
                }
            }
        }
        SourceRoot::from_mounts_with_sources(
            cfg.source_dir.as_deref(),
            valid_extra_roots,
            plugins.source_mounts().clone(),
        )
        .map_err(|err| EngineError::InvalidInput {
            code: "invalid_source_dir",
            message: format!("只读源目录不可用: {err}"),
        })
    }

    pub fn open_source_root(&self) -> Result<Option<SourceRoot>, EngineError> {
        let plugins = self.load_plugin_registry();
        self.open_source_root_with_plugins(&plugins)
    }

    pub fn list_source_mounts(&self) -> SourceMountsOverview {
        let cfg = self.current_config();
        let plugins_reg = self.load_plugin_registry();
        let inspect = |alias: String, dir: &Path| -> SourceMountEntry {
            match SourceRoot::new(dir) {
                Ok(root) => {
                    let count = root.list_text_files().map(|v| v.len()).unwrap_or(0);
                    SourceMountEntry {
                        alias,
                        path: display_clean_path(dir),
                        available: true,
                        file_count: count,
                        error: None,
                    }
                }
                Err(err) => SourceMountEntry {
                    alias,
                    path: display_clean_path(dir),
                    available: false,
                    file_count: 0,
                    error: Some(err.to_string()),
                },
            }
        };

        let primary = cfg
            .source_dir
            .as_deref()
            .map(|dir| inspect("(primary --source-dir)".to_string(), dir));
        let saved_mounts = cfg
            .source_mounts
            .iter()
            .map(|(alias, dir)| inspect(alias.clone(), dir))
            .collect();
        let plugin_mounts = plugins_reg
            .source_mounts()
            .iter()
            .map(|(name, dir)| inspect(name.clone(), dir))
            .collect();

        SourceMountsOverview {
            primary,
            saved_mounts,
            plugin_mounts,
        }
    }

    pub fn add_source_mount(
        &self,
        path: &Path,
        alias: Option<&str>,
    ) -> Result<SourceMountEntry, EngineError> {
        let data_dir = self
            .current_config()
            .data_dir
            .ok_or(EngineError::DataDirNotConfigured)?;
        let canon = dunce::canonicalize(path).map_err(|err| EngineError::InvalidInput {
            code: "invalid_source_dir",
            message: format!("真源目录 '{}' 无法访问或不存在: {err}", path.display()),
        })?;
        if !canon.is_dir() {
            return Err(EngineError::InvalidInput {
                code: "invalid_source_dir",
                message: format!("真源路径 '{}' 不是目录", display_clean_path(&canon)),
            });
        }

        let resolved_alias = match alias.map(str::trim).filter(|s| !s.is_empty()) {
            Some(explicit) => validate_mount_alias(explicit).map_err(|err| EngineError::InvalidInput {
                code: "invalid_source_alias",
                message: err.to_string(),
            })?,
            None => {
                let raw_name = canon
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .trim();
                let sanitized: String = raw_name
                    .chars()
                    .map(|c| {
                        if c.is_whitespace() || matches!(c, '/' | '\\' | ':' | '\0') {
                            '-'
                        } else {
                            c
                        }
                    })
                    .collect();
                validate_mount_alias(&sanitized).map_err(|_| EngineError::InvalidInput {
                    code: "invalid_source_alias",
                    message: "无法从目录名推导合法别名，请显式指定别名（例如 `/source add <路径> <别名>`）".to_string(),
                })?
            }
        };

        let _config_guard = self.lock_config_write();
        let mut next_config = self.current_config();
        if let Some(existing) = next_config.source_mounts.get(&resolved_alias) {
            return Err(EngineError::Conflict {
                code: "source_alias_conflict",
                message: format!(
                    "真源别名 `{resolved_alias}` 已挂载到 '{}'，请显式指定不同别名（如 `/source add <路径> <别名>`）",
                    display_clean_path(existing)
                ),
            });
        }
        next_config
            .source_mounts
            .insert(resolved_alias.clone(), canon.clone());

        let file_count = SourceRoot::new(&canon)
            .and_then(|r| r.list_text_files())
            .map(|v| v.len())
            .unwrap_or(0);

        SavedConfig::from_app_config(&next_config)
            .save(&data_dir)
            .map_err(|err| EngineError::Io(format!("保存真源挂载到 config.json 失败: {err}")))?;
        self.update_provider(next_config, self.current_provider());

        Ok(SourceMountEntry {
            alias: resolved_alias,
            path: display_clean_path(&canon),
            available: true,
            file_count,
            error: None,
        })
    }

    pub fn remove_source_mount(&self, alias: &str) -> Result<String, EngineError> {
        let trimmed = alias.trim();
        let _config_guard = self.lock_config_write();
        let data_dir = self
            .current_config()
            .data_dir
            .ok_or(EngineError::DataDirNotConfigured)?;
        let mut next_config = self.current_config();
        let Some(removed_path) = next_config.source_mounts.remove(trimmed) else {
            return Err(EngineError::NotFound {
                code: "source_alias_not_found",
                message: format!("未找到已挂载的真源别名 `{trimmed}`"),
            });
        };
        SavedConfig::from_app_config(&next_config)
            .save(&data_dir)
            .map_err(|err| EngineError::Io(format!("保存 config.json 失败: {err}")))?;
        self.update_provider(next_config, self.current_provider());
        Ok(display_clean_path(&removed_path))
    }

    pub fn set_show_thinking(&self, show: bool) -> Result<(), EngineError> {
        let _config_guard = self.lock_config_write();
        let mut next_config = self.current_config();
        next_config.show_thinking = Some(show);
        if let Some(data_dir) = next_config.data_dir.as_deref() {
            if SavedConfig::exists(data_dir) {
                SavedConfig::from_app_config(&next_config)
                    .save(data_dir)
                    .map_err(|err| EngineError::Io(format!("保存 config.json 失败: {err}")))?;
            }
        }
        self.update_provider(next_config, self.current_provider());
        Ok(())
    }

    pub fn list_plugins(&self) -> Vec<PluginSummary> {
        let reg = self.load_plugin_registry();
        reg.plugins()
            .values()
            .map(|p| PluginSummary {
                name: p.manifest.name.clone(),
                version: p.manifest.version.clone(),
                description: p.manifest.description.clone(),
                skills: p.skills.clone(),
                has_sources: p.has_sources,
                has_mcp: p.has_mcp,
            })
            .collect()
    }

    pub fn workspace_status(&self) -> WorkspaceStatus {
        let cfg = self.current_config();
        let provider = self.current_provider();
        let plugins_reg = self.load_plugin_registry();
        let source_file_count = self
            .open_source_root_with_plugins(&plugins_reg)
            .ok()
            .flatten()
            .and_then(|r| r.list_text_files().ok())
            .map(|v| v.len())
            .unwrap_or(0);
        let plugins: Vec<PluginSummary> = plugins_reg
            .plugins()
            .values()
            .map(|p| PluginSummary {
                name: p.manifest.name.clone(),
                version: p.manifest.version.clone(),
                description: p.manifest.description.clone(),
                skills: p.skills.clone(),
                has_sources: p.has_sources,
                has_mcp: p.has_mcp,
            })
            .collect();

        WorkspaceStatus {
            ok: true,
            data_dir: cfg.data_dir.as_ref().map(|p| display_clean_path(p)),
            source_dir: cfg.source_dir.as_ref().map(|p| display_clean_path(p)),
            source_file_count,
            os_user: current_os_username(),
            provider: provider.name().to_string(),
            model: cfg.model,
            base_url: cfg.base_url,
            model_display_name: cfg.model_display_name,
            context_window_tokens: cfg.context_window_tokens,
            auto_compact_percent: cfg.auto_compact_percent,
            input_modalities: cfg.input_modalities,
            plugins,
            mcp_servers: self.mcp.summary().servers,
        }
    }

    /// Locate a case repository by full UUID or unique UUID prefix (e.g., 8-char prefix).
    pub fn find_case_repo(&self, id_or_prefix: &str) -> Result<(String, CaseRepo), EngineError> {
        let raw = id_or_prefix.trim();
        if raw.is_empty() {
            return Err(EngineError::InvalidInput {
                code: "invalid_case_id",
                message: "case_id 不能为空".to_string(),
            });
        }

        let exact_id = raw.parse::<CaseId>().ok();
        let lower_prefix = raw.to_ascii_lowercase();
        if exact_id.is_none()
            && (raw.len() > 36 || !raw.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
        {
            return Err(EngineError::InvalidInput {
                code: "invalid_case_id",
                message: format!("无效的 case_id '{raw}'（需为完整 UUID 或十六进制短前缀）"),
            });
        }

        let root = self.cases_root_path()?;
        if !root.is_dir() {
            return Err(EngineError::NotFound {
                code: "case_not_found",
                message: format!("未找到病例仓 (case_id={raw})"),
            });
        }
        let entries = fs::read_dir(&root)
            .map_err(|err| EngineError::Io(format!("扫描病例目录失败: {err}")))?;

        let mut prefix_matches: Vec<(String, CaseRepo)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() || !path.join(".git").exists() {
                continue;
            }
            if let Ok(repo) = CaseRepo::open(&path) {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("case")
                    .to_string();
                if let Some(target_id) = exact_id {
                    if repo.case_id() == target_id {
                        return Ok((name, repo));
                    }
                } else {
                    let cid_str = repo.case_id().to_string().to_ascii_lowercase();
                    if cid_str.starts_with(&lower_prefix) {
                        prefix_matches.push((name, repo));
                    }
                }
            }
        }

        if exact_id.is_some() || prefix_matches.is_empty() {
            return Err(EngineError::NotFound {
                code: "case_not_found",
                message: format!("未找到病例仓 (case_id={raw})"),
            });
        }

        if prefix_matches.len() > 1 {
            let candidates: Vec<String> = prefix_matches
                .iter()
                .map(|(n, r)| format!("{} ({})", &r.case_id().to_string()[..8], n))
                .collect();
            return Err(EngineError::Conflict {
                code: "ambiguous_case_id",
                message: format!(
                    "case_id 前缀 '{raw}' 匹配到多个病例，请提供更长前缀: {}",
                    candidates.join(", ")
                ),
            });
        }

        Ok(prefix_matches.into_iter().next().unwrap())
    }

    pub fn parse_optional_case_id(
        &self,
        raw: Option<&str>,
    ) -> Result<Option<CaseId>, EngineError> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(None),
            Some(s) => {
                if let Ok(id) = s.parse::<CaseId>() {
                    Ok(Some(id))
                } else {
                    let (_, repo) = self.find_case_repo(s)?;
                    Ok(Some(repo.case_id()))
                }
            }
        }
    }

    pub fn list_cases(&self) -> Result<Vec<CaseSummary>, EngineError> {
        let root = self.cases_root_path()?;
        if !root.is_dir() {
            return Ok(Vec::new());
        }
        let mut cases = Vec::new();
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() || !path.join(".git").exists() {
                    continue;
                }
                if let Ok(repo) = CaseRepo::open(&path) {
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("case")
                        .to_string();
                    let main_head = repo
                        .main_head_oid()
                        .map(|o| o.to_string())
                        .unwrap_or_default();
                    let branches = repo.list_branches().unwrap_or_default();
                    cases.push(CaseSummary {
                        case_id: repo.case_id().to_string(),
                        name,
                        main_head,
                        branches,
                        stale_locks: repo.stale_lock_files().to_vec(),
                        main_monotonicity: repo.main_monotonicity().clone(),
                    });
                }
            }
        }
        cases.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(cases)
    }

    pub fn create_case(&self, name: &str) -> Result<CaseSummary, EngineError> {
        let root = self.cases_root_dir()?;
        let dir_name = sanitize_case_dir_name(name);
        let mut target = root.join(&dir_name);
        if target.exists() {
            target = root.join(format!("{dir_name}-{}", &uuid::Uuid::new_v4().to_string()[..6]));
        }

        let repo = CaseRepo::init(&target)?;
        let final_name = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&dir_name)
            .to_string();
        let main_head = repo
            .main_head_oid()
            .map(|o| o.to_string())
            .unwrap_or_default();

        Ok(CaseSummary {
            case_id: repo.case_id().to_string(),
            name: final_name,
            main_head,
            branches: repo.list_branches().unwrap_or_default(),
            stale_locks: repo.stale_lock_files().to_vec(),
            main_monotonicity: repo.main_monotonicity().clone(),
        })
    }

    pub fn get_case_detail(
        &self,
        id_or_prefix: &str,
        history_limit: usize,
    ) -> Result<CaseDetail, EngineError> {
        let (name, repo) = self.find_case_repo(id_or_prefix)?;
        let main_head = repo.main_head_oid()?.to_string();
        let branches = repo.list_branches().unwrap_or_default();
        let main_files = repo.list_main_files().unwrap_or_default();
        let main_history = repo
            .main_first_parent_history(history_limit)
            .unwrap_or_default();

        Ok(CaseDetail {
            case_id: repo.case_id().to_string(),
            name,
            main_head,
            branches,
            main_files,
            main_history,
            stale_locks: repo.stale_lock_files().to_vec(),
            main_monotonicity: repo.main_monotonicity().clone(),
        })
    }

    pub fn main_history(
        &self,
        id_or_prefix: &str,
        limit: usize,
    ) -> Result<Vec<MainCommitSummary>, EngineError> {
        let (_, repo) = self.find_case_repo(id_or_prefix)?;
        Ok(repo.main_first_parent_history(limit)?)
    }

    #[allow(clippy::result_large_err)]
    pub fn timeline(&self, id_or_prefix: &str) -> Result<Vec<TimelineEntry>, EngineError> {
        let (_, repo) = self.find_case_repo(id_or_prefix)?;
        Ok(repo.timeline()?)
    }

    #[allow(clippy::result_large_err)]
    pub fn export_main_markdown(&self, id_or_prefix: &str) -> Result<MainExportResult, EngineError> {
        let (_, repo) = self.find_case_repo(id_or_prefix)?;
        let canonical_id = repo.case_id().to_string();
        let snapshot = self.get_branch_files(&canonical_id, "main")?;
        let prefix: String = canonical_id.chars().take(8).collect();
        let filename = format!("{prefix}-main.md");
        let markdown = render_main_export(&snapshot);
        Ok(MainExportResult {
            case_id: canonical_id,
            file_count: snapshot.files.len(),
            filename,
            markdown,
        })
    }

    pub fn list_branches(&self, id_or_prefix: &str) -> Result<Vec<BranchInfo>, EngineError> {
        let (_, repo) = self.find_case_repo(id_or_prefix)?;
        Ok(repo.list_branches()?)
    }

    pub fn create_branch(
        &self,
        id_or_prefix: &str,
        branch_name: &str,
    ) -> Result<BranchSummary, EngineError> {
        let (_, repo) = self.find_case_repo(id_or_prefix)?;
        let main_oid = repo.main_head_oid()?;
        let handle = repo.create_branch(branch_name.trim(), main_oid)?;
        let head_oid = handle
            .head_oid()
            .map(|o| o.to_string())
            .unwrap_or_else(|_| main_oid.to_string());
        Ok(BranchSummary {
            name: handle.branch_name().to_string(),
            full_ref: handle.full_ref_name().as_bstr().to_string(),
            head_oid,
        })
    }

    pub fn delete_branch(
        &self,
        id_or_prefix: &str,
        branch: &str,
    ) -> Result<String, EngineError> {
        let (_, repo) = self.find_case_repo(id_or_prefix)?;
        let name = branch.trim();
        repo.delete_branch(name)?;
        Ok(name.to_string())
    }

    pub fn get_branch_files(
        &self,
        id_or_prefix: &str,
        branch: &str,
    ) -> Result<BranchFilesSnapshot, EngineError> {
        let (_, repo) = self.find_case_repo(id_or_prefix)?;
        if branch == "main" {
            let entries = repo.list_main_files()?;
            let mut files = Vec::new();
            for e in entries {
                let content = repo
                    .read_main_file(&e.path)
                    .ok()
                    .flatten()
                    .map(|b| String::from_utf8_lossy(&b).to_string())
                    .unwrap_or_default();
                let size = content.len();
                files.push(BranchFileContent {
                    path: e.path,
                    size,
                    content,
                });
            }
            return Ok(BranchFilesSnapshot {
                branch: "main".to_string(),
                head_oid: None,
                read_only: true,
                files,
                proposal_draft: None,
            });
        }

        let handle = repo.branch_handle(branch)?;
        let head_oid = handle.head_oid()?.to_string();
        let entries = handle.list_files()?;
        let mut files = Vec::new();
        for e in entries {
            let content = handle
                .read_file(&e.path)
                .ok()
                .flatten()
                .map(|b| String::from_utf8_lossy(&b).to_string())
                .unwrap_or_default();
            let size = content.len();
            files.push(BranchFileContent {
                path: e.path,
                size,
                content,
            });
        }
        let proposal_draft = handle.load_merge_proposal_draft().ok().flatten();
        Ok(BranchFilesSnapshot {
            branch: branch.to_string(),
            head_oid: Some(head_oid),
            read_only: false,
            files,
            proposal_draft,
        })
    }

    pub fn write_branch_file(
        &self,
        id_or_prefix: &str,
        branch: &str,
        path: &str,
        content: Option<String>,
        delete: bool,
        message: Option<String>,
    ) -> Result<String, EngineError> {
        let (_, repo) = self.find_case_repo(id_or_prefix)?;
        let handle = repo.branch_handle(branch)?;
        let expected_oid = handle.head_oid()?;
        let op = if delete {
            BranchFileOp::Delete {
                path: path.to_string(),
            }
        } else {
            BranchFileOp::Upsert {
                path: path.to_string(),
                content: content.unwrap_or_default().into_bytes(),
            }
        };
        let commit_msg = message
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| format!("draft: update {path}"));
        let new_oid = handle.commit_changes(expected_oid, &[op], &commit_msg)?;
        Ok(new_oid.to_string())
    }

    pub fn preview_branch(
        &self,
        id_or_prefix: &str,
        branch: &str,
        run_verification: bool,
    ) -> Result<BranchPreview, EngineError> {
        let (_, repo) = self.find_case_repo(id_or_prefix)?;
        let handle = repo.branch_handle(branch)?;
        let branch_head = handle.head_oid()?;
        let source_root = self.open_source_root()?;
        let live_source = source_root.as_ref().map(|r| r as &dyn LiveSourceSha256);
        let gate = repo.main_gate();
        let evaluator = CompositeCheckEvaluator::new(source_root.clone());

        // 1. Strictly in-memory dry-run merge + live re-evaluation of proposal.claims
        //    (ZERO disk objects and ZERO notes written by preview_merge).
        let preview = gate.preview_merge(branch, Some(branch_head), None, &evaluator, live_source)?;

        // 2. Optionally persist the authoritative note to refs/notes/clinical-verify.
        let report = if run_verification {
            Some(gate.run_verification(branch, branch_head, &evaluator, live_source)?)
        } else {
            preview.verify_report.clone()
        };

        let proposal_draft = handle.load_merge_proposal_draft().ok().flatten();
        let main_history = repo.main_first_parent_history(30).unwrap_or_default();

        Ok(BranchPreview {
            preview,
            report,
            proposal_draft,
            main_history,
            default_confirmed_by: current_os_username(),
            default_occurred_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        })
    }

    pub fn confirm_and_merge_branch(
        &self,
        id_or_prefix: &str,
        branch: &str,
        input: MergeBranchInput,
    ) -> Result<ConfirmMergeOutcome, EngineError> {
        let (_, mut repo) = self.find_case_repo(id_or_prefix)?;
        let expected_branch_head =
            gix::ObjectId::from_hex(input.expected_branch_head.trim().as_bytes()).map_err(|err| {
                EngineError::InvalidInput {
                    code: "invalid_oid",
                    message: format!("无效的 expected_branch_head: {err}"),
                }
            })?;
        let expected_main_head =
            gix::ObjectId::from_hex(input.expected_main_head.trim().as_bytes()).map_err(|err| {
                EngineError::InvalidInput {
                    code: "invalid_oid",
                    message: format!("无效的 expected_main_head: {err}"),
                }
            })?;
        let kind: ClinicalKind = input
            .kind
            .trim()
            .parse()
            .map_err(|err: LedgerError| EngineError::InvalidInput {
                code: "invalid_clinical_kind",
                message: err.to_string(),
            })?;

        let confirmed_by = input
            .confirmed_by
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(current_os_username);
        let session_ref = input
            .session_ref
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| "ui-manual".to_string());

        let mut gate_req = ConfirmMergeRequest::new(
            branch.to_string(),
            expected_branch_head,
            expected_main_head,
            kind,
            input.occurred_at.trim(),
            confirmed_by,
            session_ref.clone(),
            input.subject.trim(),
        );
        gate_req.corrects_commit = input
            .corrects_commit
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        gate_req.body = input
            .body
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        gate_req.acknowledge_unverified = input.acknowledge_unverified;
        gate_req.delete_branch = input.delete_branch;

        let cfg = self.current_config();
        let store = cfg.data_dir.as_ref().map(TranscriptStore::new);

        let source_root = self.open_source_root()?;
        let evaluator = CompositeCheckEvaluator::new(source_root.clone());
        let live_source = source_root.as_ref().map(|r| r as &dyn LiveSourceSha256);
        let outcome = repo
            .main_gate()
            .confirm_and_merge(gate_req, &evaluator, live_source)?;

        if let Ok(new_main_oid) = gix::ObjectId::from_hex(outcome.merge_commit_oid.as_bytes()) {
            let _ = repo.record_last_known_main(new_main_oid);
        }
        if let Some(st) = store.as_ref() {
            let _ = st.append_and_sync(
                Some(repo.case_id()),
                Some(branch),
                &session_ref,
                &TranscriptRecord::MergeEvent {
                    branch: branch.to_string(),
                    outcome: outcome.clone(),
                    timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
                },
            );
        }

        Ok(outcome)
    }

    pub fn list_sources(&self) -> Result<SourceListResult, EngineError> {
        let Some(root) = self.open_source_root()? else {
            return Ok(SourceListResult {
                ok: true,
                configured: false,
                root: None,
                files: Vec::new(),
            });
        };
        let rel_paths = root
            .list_text_files()
            .map_err(|err| EngineError::Io(err.to_string()))?;
        let mut files = Vec::new();
        for rel in rel_paths {
            if let Ok((bytes, sha256, norm_rel)) = root.read_raw_and_sha256(&rel) {
                files.push(SourceFileInfo {
                    rel_path: norm_rel,
                    size_bytes: bytes.len(),
                    sha256,
                });
            }
        }
        Ok(SourceListResult {
            ok: true,
            configured: true,
            root: Some(root.display_root().to_string()),
            files,
        })
    }

    pub fn get_source_context(
        &self,
        rel_path: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
    ) -> Result<ReadLinesResult, EngineError> {
        let root = self
            .open_source_root()?
            .ok_or(EngineError::SourceDirNotConfigured)?;
        root.read_lines(rel_path, start_line, end_line)
            .map_err(|err| EngineError::InvalidInput {
                code: "source_read_error",
                message: err.to_string(),
            })
    }

    pub fn list_sessions(&self, case_id_or_prefix: Option<&str>, branch: Option<&str>) -> Result<Vec<String>, EngineError> {
        let store = self.transcript_store()?;
        let case_id = self.parse_optional_case_id(case_id_or_prefix)?;
        let sessions = store
            .list_sessions(case_id, branch)
            .map_err(|err| EngineError::Io(err.to_string()))?;
        Ok(sessions)
    }

    pub fn latest_session_id(
        &self,
        case_id_or_prefix: Option<&str>,
        branch: Option<&str>,
    ) -> Result<Option<String>, EngineError> {
        let store = self.transcript_store()?;
        let case_id = self.parse_optional_case_id(case_id_or_prefix)?;
        store
            .latest_session_id(case_id, branch)
            .map_err(|err| EngineError::Io(err.to_string()))
    }

    pub fn load_session_transcript(
        &self,
        case_id_or_prefix: Option<&str>,
        branch: Option<&str>,
        session_id: &str,
    ) -> Result<LoadedTranscript, EngineError> {
        let store = self.transcript_store()?;
        let case_id = self.parse_optional_case_id(case_id_or_prefix)?;
        store
            .load_session(case_id, branch, session_id)
            .map_err(|err| EngineError::InvalidInput {
                code: "transcript_error",
                message: err.to_string(),
            })
    }

    pub fn restore_session(
        &self,
        case_id_or_prefix: Option<&str>,
        branch: Option<&str>,
        session_id: &str,
    ) -> Result<RestoredSession, EngineError> {
        let store = self.transcript_store()?;
        let case_id = self.parse_optional_case_id(case_id_or_prefix)?;
        let loaded = store
            .load_session(case_id, branch, session_id)
            .map_err(|err| EngineError::InvalidInput {
                code: "transcript_error",
                message: err.to_string(),
            })?;
        let restored_messages = reconstruct_chat_history_from_records(&loaded.records);
        let case_id_str = case_id.map(|id| id.to_string());
        self.replace_history_for_session(
            case_id_str.as_deref(),
            branch,
            session_id.to_string(),
            restored_messages,
        );
        Ok(RestoredSession {
            session_id: session_id.to_string(),
            loaded,
        })
    }

    /// Delete one out-of-repo JSONL session transcript and evict its in-memory slot.
    /// Never touches any Git repository, `main` branch, audit trail, or attachment store.
    pub fn delete_session(
        &self,
        case_id_or_prefix: Option<&str>,
        branch: Option<&str>,
        session_id: &str,
    ) -> Result<(), EngineError> {
        let transcript_store = self.transcript_store()?;
        let case_id = self.parse_optional_case_id(case_id_or_prefix)?;
        transcript_store
            .session_path(case_id, branch, session_id)
            .map_err(|err| match err {
                TranscriptError::InvalidSessionId(_) => EngineError::InvalidInput {
                    code: "invalid_session_id",
                    message: err.to_string(),
                },
                other => EngineError::Io(other.to_string()),
            })?;

        let canonical_case_id = case_id.map(|id| id.as_hyphenated_string());
        let session_key = build_session_key(canonical_case_id.as_deref(), branch, session_id);

        let mut sessions = self.lock_sessions();
        if sessions
            .by_key
            .get(&session_key)
            .is_some_and(|s| s.active_turn.is_some())
        {
            return Err(EngineError::Conflict {
                code: "active_turn_conflict",
                message: "当前会话已有正在生成的回复，请先停止或等待完成".to_string(),
            });
        }

        match transcript_store.delete_session(case_id, branch, session_id) {
            Ok(true) => {
                sessions.by_key.remove(&session_key);
                Ok(())
            }
            Ok(false) => Err(EngineError::NotFound {
                code: "session_not_found",
                message: format!("未找到会话 '{session_id}'"),
            }),
            Err(TranscriptError::InvalidSessionId(id)) => Err(EngineError::InvalidInput {
                code: "invalid_session_id",
                message: TranscriptError::InvalidSessionId(id).to_string(),
            }),
            Err(err) => Err(EngineError::Io(err.to_string())),
        }
    }

    pub fn reset_session(&self, case_id: Option<&str>, branch: Option<&str>, session_id: Option<&str>) {
        let target_sid = session_id.map(str::trim).filter(|s| !s.is_empty());
        let cancels: Vec<CancellationToken> = {
            let mut store = self.lock_sessions();
            if let Some(sid) = target_sid {
                let resolved_cid = case_id
                    .and_then(|c| self.find_case_repo(c).ok().map(|(_, r)| r.case_id().to_string()))
                    .or_else(|| case_id.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string));
                let key = build_session_key(resolved_cid.as_deref(), branch, sid);
                if let Some(session) = store.by_key.get_mut(&key) {
                    let cancel = session.active_turn.take().map(|t| t.cancel);
                    session.session_epoch += 1;
                    session.compaction_epoch = 0;
                    session.history.clear();
                    session.clinician_instructions_snapshot = None;
                    session.skills_index_snapshot = None;
                    session.plugins_snapshot = None;
                    session.model_profiles_snapshot = None;
                    session.mcp_tools_snapshot = None;
                    session.last_usage = None;
                    cancel.into_iter().collect()
                } else {
                    Vec::new()
                }
            } else {
                let mut out = Vec::new();
                let default_entry = store
                    .by_key
                    .entry(DEFAULT_SESSION_KEY.to_string())
                    .or_default();
                if let Some(active) = default_entry.active_turn.take() {
                    out.push(active.cancel);
                }
                default_entry.session_epoch += 1;
                default_entry.compaction_epoch = 0;
                default_entry.history.clear();
                default_entry.clinician_instructions_snapshot = None;
                default_entry.skills_index_snapshot = None;
                default_entry.plugins_snapshot = None;
                default_entry.model_profiles_snapshot = None;
                default_entry.mcp_tools_snapshot = None;
                default_entry.last_usage = None;

                for (key, session) in store.by_key.iter_mut() {
                    if key == DEFAULT_SESSION_KEY {
                        continue;
                    }
                    if let Some(active) = session.active_turn.take() {
                        out.push(active.cancel);
                    }
                    session.session_epoch += 1;
                    session.compaction_epoch = 0;
                    session.history.clear();
                    session.clinician_instructions_snapshot = None;
                    session.skills_index_snapshot = None;
                    session.plugins_snapshot = None;
                    session.model_profiles_snapshot = None;
                    session.mcp_tools_snapshot = None;
                    session.last_usage = None;
                }
                out
            }
        };
        for cancel in cancels {
            cancel.cancel();
        }
    }

    pub async fn compact_session(
        self: &Arc<Self>,
        case_id_or_prefix: Option<&str>,
        branch: Option<&str>,
        session_id: Option<&str>,
        instruction: Option<&str>,
    ) -> Result<CompactSessionResult, EngineError> {
        let case_id_parsed = self.parse_optional_case_id(case_id_or_prefix)?;
        let case_id_owned = case_id_parsed.map(|id| id.to_string());
        let session_id_str = session_id.map(str::trim).filter(|s| !s.is_empty());

        let slot = self
            .try_acquire_compaction_slot(case_id_owned.as_deref(), branch, session_id_str)
            .map_err(|()| EngineError::Conflict {
                code: "active_turn_conflict",
                message: "当前会话已有正在生成的回复，请先停止或等待完成".to_string(),
            })?;

        let _guard = EngineTurnGuard {
            engine: Arc::clone(self),
            session_key: slot.session_key.clone(),
            turn_id: slot.turn_id,
        };

        let active_provider = self.current_provider();
        let active_data_dir = self.current_config().data_dir;
        match compact_history(&active_provider, &slot.history, instruction, slot.cancel.clone())
            .await
        {
            Ok(outcome) if outcome.compacted => {
                let new_epoch = self
                    .commit_compaction_and_release(
                        &slot.session_key,
                        slot.turn_id,
                        slot.session_epoch,
                        outcome.history,
                    )
                    .unwrap_or(slot.compaction_epoch);

                if let (Some(data_dir), Some(sid)) = (active_data_dir.as_ref(), session_id_str) {
                    let store = TranscriptStore::new(data_dir);
                    let _ = store.append_and_sync(
                        case_id_parsed,
                        branch,
                        sid,
                        &TranscriptRecord::CompactionEvent {
                            epoch: new_epoch,
                            folded_messages: outcome.folded_messages,
                            kept_messages: outcome.kept_messages,
                            auto: false,
                            summary: outcome.summary.clone(),
                            timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
                        },
                    );
                }

                Ok(CompactSessionResult {
                    compacted: true,
                    epoch: new_epoch,
                    folded_messages: outcome.folded_messages,
                    kept_messages: outcome.kept_messages,
                    summary: outcome.summary,
                    message: None,
                })
            }
            Ok(outcome) => Ok(CompactSessionResult {
                compacted: false,
                epoch: slot.compaction_epoch,
                folded_messages: 0,
                kept_messages: outcome.kept_messages,
                summary: String::new(),
                message: outcome.message,
            }),
            Err(err) => Err(EngineError::CompactionFailed(err)),
        }
    }

    pub fn start_chat_turn(
        self: &Arc<Self>,
        req: ChatTurnInput,
    ) -> Result<StartedChatTurn, EngineError> {
        if req.message.trim().is_empty() && req.attachments.is_empty() {
            return Err(EngineError::InvalidInput {
                code: "empty_message",
                message: "请输入非空消息或附带附件".to_string(),
            });
        }

        if req.attachments.is_empty() {
            if let Some(instruction) =
                parse_compact_command(&req.message).map(|opt| opt.map(str::to_string))
            {
                return self.start_compact_turn(
                    req.case_id.as_deref(),
                    req.branch.as_deref(),
                    req.session_id.as_deref(),
                    instruction,
                );
            }
        }

        let case_id_param = req
            .case_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let branch_param = req
            .branch
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let (case_name, case_repo) = if let Some(cid) = case_id_param {
            let (name, repo) = self.find_case_repo(cid)?;
            (Some(name), Some(repo))
        } else {
            (None, None)
        };
        let canonical_case_id = case_repo.as_ref().map(|r| r.case_id().to_string());

        let branch_handle = if let Some(bname) = branch_param {
            if bname == "main" {
                None
            } else {
                let Some(repo) = case_repo.as_ref() else {
                    return Err(EngineError::InvalidInput {
                        code: "missing_case_id",
                        message: "指定工作分支前必须提供有效的 case_id".to_string(),
                    });
                };
                match repo.branch_handle(bname) {
                    Ok(h) => Some(h),
                    Err(err) => {
                        return Err(EngineError::InvalidInput {
                            code: "invalid_branch",
                            message: err.to_string(),
                        });
                    }
                }
            }
        } else {
            None
        };
        let branch_name = branch_handle
            .as_ref()
            .map(|h| h.branch_name().to_string());

        let cfg = self.current_config();
        let effective_reasoning_effort = req.reasoning_effort.or(cfg.reasoning_effort);
        let tools_enabled = req.enable_tools != Some(false)
            && (req.enable_tools == Some(true)
                || case_id_param.is_some()
                || cfg.data_dir.is_some()
                || cfg.source_dir.is_some());

        let raw_user_msg = req.message;

        let explicit_sid = req
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let (session_id, session_key) = match (canonical_case_id.as_deref(), explicit_sid) {
            (None, None) if cfg.data_dir.is_none() => {
                ("default".to_string(), DEFAULT_SESSION_KEY.to_string())
            }
            (cid_opt, Some(sid)) => {
                let key = build_session_key(cid_opt, branch_name.as_deref(), &sid);
                (sid, key)
            }
            (cid_opt, None) => {
                let sid = format!("sess-{}", &uuid::Uuid::new_v4().to_string()[..12]);
                let key = build_session_key(cid_opt, branch_name.as_deref(), &sid);
                (sid, key)
            }
        };

        let attachments: Vec<AttachmentRef> = if req.attachments.is_empty() {
            Vec::new()
        } else {
            let Some(data_dir) = cfg.data_dir.as_ref() else {
                return Err(EngineError::InvalidInput {
                    code: "data_dir_not_configured",
                    message: "当前未配置 --data-dir 数据目录，无法解析附件；请先启用 --data-dir"
                        .to_string(),
                });
            };
            let att_store = AttachmentStore::new(data_dir);
            let mut resolved = Vec::with_capacity(req.attachments.len());
            for item in &req.attachments {
                match att_store.describe_existing(item.id.trim(), item.filename.as_deref()) {
                    Ok(att) => resolved.push(att),
                    Err(err) => {
                        return Err(EngineError::InvalidInput {
                            code: "invalid_attachment",
                            message: format!("附件引用无效 ({}): {err}", item.id),
                        });
                    }
                }
            }
            resolved
        };

        let (
            turn_id,
            epoch,
            cancel,
            prior_history,
            cached_snapshot,
            cached_skills_snapshot,
            cached_plugins,
            cached_profiles_snapshot,
            cached_mcp_snapshot,
            should_auto_compact,
        ) = {
            let mut store = self.lock_sessions();
            let next_id = store.next_turn_id + 1;
            let session = store.by_key.entry(session_key.clone()).or_default();
            if session.active_turn.is_some() {
                return Err(EngineError::Conflict {
                    code: "active_turn_conflict",
                    message: "当前会话已有正在生成的回复，请先停止或等待完成".to_string(),
                });
            }

            let epoch = session.session_epoch;
            let cancel = CancellationToken::new();
            session.active_turn = Some(ActiveTurn {
                id: next_id,
                cancel: cancel.clone(),
            });
            session.context_window_tokens = cfg.context_window_tokens;
            let snapshot = session.clinician_instructions_snapshot.clone();
            let skills_snapshot = session.skills_index_snapshot.clone();
            let plugins_snapshot = session.plugins_snapshot.clone();
            let profiles_snapshot = session.model_profiles_snapshot.clone();
            let mcp_snapshot = session.mcp_tools_snapshot.clone();
            let prior_history = session.history.clone();

            let high_watermark_hit = session.context_window_tokens.is_some_and(|win| {
                let threshold = win.saturating_mul(u64::from(cfg.auto_compact_percent)) / 100;
                session
                    .last_usage
                    .as_ref()
                    .and_then(effective_context_tokens)
                    .is_some_and(|tok| tok >= threshold)
            });
            let can_fold =
                split_history_for_compaction(&prior_history, DEFAULT_KEEP_RECENT_MESSAGES).is_some();

            store.next_turn_id = next_id;
            (
                next_id,
                epoch,
                cancel,
                prior_history,
                snapshot,
                skills_snapshot,
                plugins_snapshot,
                profiles_snapshot,
                mcp_snapshot,
                high_watermark_hit && can_fold,
            )
        };

        let (clinician_instructions, plugins, skills_index, source_root, mcp_tools) =
            if tools_enabled {
            let clinician_instructions = match cached_snapshot {
                Some(snap) => snap,
                None => {
                    let loaded = cfg.load_clinician_instructions_once();
                    let mut store = self.lock_sessions();
                    if let Some(session) = store.by_key.get_mut(&session_key) {
                        session.clinician_instructions_snapshot = Some(loaded.clone());
                    }
                    loaded
                }
            };

            let plugins = match cached_plugins {
                Some(p) => p,
                None => {
                    let loaded = Arc::new(self.load_plugin_registry());
                    let mut store = self.lock_sessions();
                    if let Some(session) = store.by_key.get_mut(&session_key) {
                        session.plugins_snapshot = Some(Arc::clone(&loaded));
                    }
                    loaded
                }
            };

            let skills_index = match cached_skills_snapshot {
                Some(snap) => snap,
                None => {
                    let loaded = plugins.format_skills_index_prompt();
                    let mut store = self.lock_sessions();
                    if let Some(session) = store.by_key.get_mut(&session_key) {
                        session.skills_index_snapshot = Some(loaded.clone());
                    }
                    loaded
                }
            };

            let source_root = match self.open_source_root_with_plugins(&plugins) {
                Ok(r) => r,
                Err(err) => {
                    self.release_turn(&session_key, turn_id);
                    return Err(err);
                }
            };
            let mcp_tools = match cached_mcp_snapshot {
                Some(snap) => snap,
                None => {
                    let loaded = self.mcp.current_tools();
                    let mut store = self.lock_sessions();
                    if let Some(session) = store.by_key.get_mut(&session_key) {
                        session.mcp_tools_snapshot = Some(Arc::clone(&loaded));
                    }
                    loaded
                }
            };
            (clinician_instructions, plugins, skills_index, source_root, mcp_tools)
        } else {
            (
                None,
                Arc::new(PluginRegistry::empty()),
                None,
                None,
                Arc::new(Vec::new()),
            )
        };

        let transcript_store = cfg.data_dir.as_ref().map(TranscriptStore::new);
        let case_id_opt = case_repo.as_ref().map(|r| r.case_id());
        let transcript_branch = branch_name.as_deref();
        if let Some(store) = transcript_store.as_ref() {
            let path_exists = store
                .session_path(case_id_opt, transcript_branch, &session_id)
                .map(|p| p.exists())
                .unwrap_or(true);
            if !path_exists {
                let _ = store.append(
                    case_id_opt,
                    transcript_branch,
                    &session_id,
                    &TranscriptRecord::SessionMeta {
                        session_id: session_id.clone(),
                        case_id: case_id_opt.map(|id| id.to_string()),
                        created_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
                        model: Some(cfg.model.clone()),
                    },
                );
            }
            if !should_auto_compact {
                let _ = store.append(
                    case_id_opt,
                    transcript_branch,
                    &session_id,
                    &TranscriptRecord::UserMsg {
                        content: raw_user_msg.clone(),
                        timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
                        attachments: attachments.clone(),
                    },
                );
            }
        }

        let model_profiles = match cached_profiles_snapshot {
            Some(snap) => snap,
            None => {
                let loaded = cfg.model_profiles.clone();
                let mut store = self.lock_sessions();
                if let Some(session) = store.by_key.get_mut(&session_key) {
                    session.model_profiles_snapshot = Some(loaded.clone());
                }
                loaded
            }
        };

        let active_binding = Arc::new(RwLock::new(ActiveCaseBinding {
            case_id: canonical_case_id.clone(),
            case_name: case_name.clone(),
            case_repo: case_repo.clone(),
            branch: branch_handle.clone(),
        }));
        let cases_root = self.cases_root_dir().ok();
        let active_provider = self.current_provider();
        let mut tool_app_config = cfg.clone();
        tool_app_config.model_profiles = model_profiles;
        let tool_ctx = ToolContext {
            case_repo,
            branch: branch_handle,
            active_binding: Arc::clone(&active_binding),
            cases_root,
            source_root: source_root.clone(),
            transcript: transcript_store.clone(),
            plugins,
            plugins_dir: cfg.effective_plugins_dir(),
            cancel: cancel.clone(),
            provider: Some(Arc::clone(&active_provider)),
            app_config: Some(tool_app_config),
            skills_index: skills_index.clone(),
            subagent_depth: 0,
            mcp_tools,
        };
        let registry = if tools_enabled {
            ToolRegistry::for_context(&tool_ctx)
        } else {
            ToolRegistry::default()
        };
        let tool_names = registry.names();

        let sys_prompt = if tools_enabled
            && (!tool_names.is_empty()
                || clinician_instructions.is_some()
                || skills_index.is_some())
        {
            Some(build_thin_runtime_system_prompt_with_plugins(
                case_name.as_deref(),
                branch_name.as_deref(),
                source_root.as_ref().map(|r| r.display_root()),
                &tool_names,
                clinician_instructions.as_deref(),
                skills_index.as_deref(),
            ))
        } else {
            None
        };

        let transcript_target = transcript_store.map(|store| AgentTranscriptTarget {
            store,
            case_id: case_id_opt,
            branch: branch_name.clone(),
            session_id: session_id.clone(),
        });

        let (tx, rx) = mpsc::channel::<StreamEvent>(STREAM_CHANNEL_CAPACITY);
        let (done_tx, done_rx) = oneshot::channel::<()>();
        let runtime = AgentRuntime::new(
            Arc::clone(&active_provider),
            AgentConfig {
                reasoning_effort: effective_reasoning_effort,
                ..AgentConfig::default()
            },
        );
        let engine_for_task = Arc::clone(self);
        let turn_guard = EngineTurnGuard {
            engine: Arc::clone(self),
            session_key: session_key.clone(),
            turn_id,
        };
        let task_cancel = cancel.clone();
        let task_session_key = session_key.clone();
        let task_session_id = session_id.clone();
        let task_initial_case_id = canonical_case_id.clone();
        let task_initial_branch = branch_name.clone();
        let task_model_name = cfg.model.clone();

        tokio::spawn(async move {
            let _guard = turn_guard;
            let working_history = if should_auto_compact {
                match compact_history(
                    &active_provider,
                    &prior_history,
                    None,
                    task_cancel.child_token(),
                )
                .await
                {
                    Ok(comp) if comp.compacted => {
                        if let Some(new_epoch) = engine_for_task.apply_auto_compaction(
                            &task_session_key,
                            epoch,
                            comp.history.clone(),
                        ) {
                            if let Some(target) = transcript_target.as_ref() {
                                let _ = target.store.append_and_sync(
                                    target.case_id,
                                    target.branch.as_deref(),
                                    &target.session_id,
                                    &TranscriptRecord::CompactionEvent {
                                        epoch: new_epoch,
                                        folded_messages: comp.folded_messages,
                                        kept_messages: comp.kept_messages,
                                        auto: true,
                                        summary: comp.summary.clone(),
                                        timestamp: Utc::now()
                                            .to_rfc3339_opts(SecondsFormat::Secs, true),
                                    },
                                );
                            }
                            if !task_cancel.is_cancelled() {
                                let _ = tx
                                    .send(StreamEvent::Compacted {
                                        epoch: new_epoch,
                                        folded_messages: comp.folded_messages,
                                        kept_messages: comp.kept_messages,
                                        auto: true,
                                        summary: comp.summary,
                                    })
                                    .await;
                            }
                            comp.history
                        } else {
                            prior_history
                        }
                    }
                    Ok(_) => prior_history,
                    Err(err) => {
                        tracing::warn!(error = %err, "auto-compaction failed; continuing with full history");
                        prior_history
                    }
                }
            } else {
                prior_history
            };

            if should_auto_compact {
                if let Some(target) = transcript_target.as_ref() {
                    let _ = target.store.append(
                        target.case_id,
                        target.branch.as_deref(),
                        &target.session_id,
                        &TranscriptRecord::UserMsg {
                            content: raw_user_msg.clone(),
                            timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
                            attachments: attachments.clone(),
                        },
                    );
                }
            }

            if task_cancel.is_cancelled() || tx.is_closed() {
                return;
            }

            let working_history_len = working_history.len();
            let mut initial_messages = Vec::with_capacity(working_history_len + 2);
            if let Some(sys) = sys_prompt {
                initial_messages.push(ChatMessage::system(sys));
            }
            initial_messages.extend(working_history);
            initial_messages.push(if attachments.is_empty() {
                ChatMessage::user(raw_user_msg.clone())
            } else {
                ChatMessage::user_with_attachments(raw_user_msg.clone(), attachments)
            });

            let outcome = runtime
                .run_turn_with_cache_key(
                    initial_messages,
                    &registry,
                    &tool_ctx,
                    transcript_target.as_ref(),
                    Some(&task_session_key),
                    tx,
                    task_cancel.clone(),
                )
                .await;

            if outcome.finish_reason.is_some() && !task_cancel.is_cancelled() {
                let persisted_history: Vec<ChatMessage> = outcome
                    .history
                    .into_iter()
                    .skip_while(|m| m.role == Role::System)
                    .collect();
                let final_binding = tool_ctx.current_binding();
                let final_case_id = final_binding
                    .case_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let final_branch_name = final_binding.branch.as_ref().map(|b| b.branch_name().to_string());
                let final_branch = final_branch_name.as_deref();
                let scope_changed = final_case_id.is_some()
                    && (final_case_id != task_initial_case_id.as_deref()
                        || branch_scope(final_branch) != branch_scope(task_initial_branch.as_deref()));
                if scope_changed {
                    let new_session_key = build_session_key(final_case_id, final_branch, &task_session_id);
                    engine_for_task.commit_agent_history_and_rebind(
                        &task_session_key,
                        &new_session_key,
                        turn_id,
                        persisted_history,
                        outcome.last_usage,
                    );
                    if let (Some(target), Some(new_repo)) =
                        (transcript_target.as_ref(), final_binding.case_repo.as_ref())
                    {
                        let needs_meta = target
                            .store
                            .load_session(Some(new_repo.case_id()), final_branch, &task_session_id)
                            .map(|loaded| {
                                !loaded
                                    .records
                                    .iter()
                                    .any(|r| matches!(r, TranscriptRecord::SessionMeta { .. }))
                            })
                            .unwrap_or(true);
                        if needs_meta {
                            let _ = target.store.append_and_sync(
                                Some(new_repo.case_id()),
                                final_branch,
                                &task_session_id,
                                &TranscriptRecord::SessionMeta {
                                    session_id: task_session_id.clone(),
                                    case_id: Some(new_repo.case_id().to_string()),
                                    created_at: Utc::now()
                                        .to_rfc3339_opts(SecondsFormat::Secs, true),
                                    model: Some(task_model_name),
                                },
                            );
                        }
                    }
                } else {
                    engine_for_task.commit_agent_history_and_release(
                        &task_session_key,
                        turn_id,
                        epoch,
                        persisted_history,
                        outcome.last_usage,
                    );
                }
            } else {
                engine_for_task.release_turn(&task_session_key, turn_id);
            }
            let _ = done_tx.send(());
        });

        Ok(StartedChatTurn {
            session_id,
            session_key,
            turn_id,
            resolved_case_id: canonical_case_id,
            resolved_case_name: case_name,
            active_binding,
            cancel,
            rx,
            done_rx,
        })
    }

    fn start_compact_turn(
        self: &Arc<Self>,
        case_id: Option<&str>,
        branch: Option<&str>,
        session_id: Option<&str>,
        instruction: Option<String>,
    ) -> Result<StartedChatTurn, EngineError> {
        let case_id_parsed = self.parse_optional_case_id(case_id)?;
        let canonical_case_id = case_id_parsed.map(|id| id.to_string());
        let task_branch = branch.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let sid_opt = session_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let slot = self
            .try_acquire_compaction_slot(canonical_case_id.as_deref(), task_branch.as_deref(), sid_opt.as_deref())
            .map_err(|()| EngineError::Conflict {
                code: "active_turn_conflict",
                message: "当前会话已有正在生成的回复，请先停止或等待完成".to_string(),
            })?;

        let (tx, rx) = mpsc::channel::<StreamEvent>(STREAM_CHANNEL_CAPACITY);
        let (done_tx, done_rx) = oneshot::channel::<()>();
        let engine_for_task = Arc::clone(self);
        let turn_guard = EngineTurnGuard {
            engine: Arc::clone(self),
            session_key: slot.session_key.clone(),
            turn_id: slot.turn_id,
        };
        let task_cancel = slot.cancel.clone();
        let task_session_key = slot.session_key.clone();
        let task_sid = sid_opt.clone();

        tokio::spawn(async move {
            let _guard = turn_guard;
            match compact_history(
                &engine_for_task.current_provider(),
                &slot.history,
                instruction.as_deref(),
                task_cancel.clone(),
            )
            .await
            {
                Ok(outcome) if outcome.compacted => {
                    if let Some(new_epoch) = engine_for_task.commit_compaction_and_release(
                        &task_session_key,
                        slot.turn_id,
                        slot.session_epoch,
                        outcome.history,
                    ) {
                        if let (Some(data_dir), Some(sid)) = (
                            engine_for_task.current_config().data_dir.as_ref(),
                            task_sid.as_deref(),
                        ) {
                            let store = TranscriptStore::new(data_dir);
                            let _ = store.append_and_sync(
                                case_id_parsed,
                                task_branch.as_deref(),
                                sid,
                                &TranscriptRecord::CompactionEvent {
                                    epoch: new_epoch,
                                    folded_messages: outcome.folded_messages,
                                    kept_messages: outcome.kept_messages,
                                    auto: false,
                                    summary: outcome.summary.clone(),
                                    timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
                                },
                            );
                        }
                        if !task_cancel.is_cancelled() {
                            let _ = tx
                                .send(StreamEvent::Compacted {
                                    epoch: new_epoch,
                                    folded_messages: outcome.folded_messages,
                                    kept_messages: outcome.kept_messages,
                                    auto: false,
                                    summary: outcome.summary,
                                })
                                .await;
                            let _ = tx
                                .send(StreamEvent::Done {
                                    finish_reason: FinishReason::Stop,
                                })
                                .await;
                        }
                    }
                }
                Ok(outcome) => {
                    engine_for_task.release_turn(&task_session_key, slot.turn_id);
                    if !task_cancel.is_cancelled() {
                        let _ = tx
                            .send(StreamEvent::ContentDelta {
                                text: outcome
                                    .message
                                    .unwrap_or_else(|| "当前对话较短，无需压缩".to_string()),
                            })
                            .await;
                        let _ = tx
                            .send(StreamEvent::Done {
                                finish_reason: FinishReason::Stop,
                            })
                            .await;
                    }
                }
                Err(err) => {
                    engine_for_task.release_turn(&task_session_key, slot.turn_id);
                    if !task_cancel.is_cancelled() {
                        let _ = tx.send(StreamEvent::Error { message: err }).await;
                    }
                }
            }
            let _ = done_tx.send(());
        });

        let active_binding = Arc::new(RwLock::new(ActiveCaseBinding {
            case_id: canonical_case_id.clone(),
            ..Default::default()
        }));

        Ok(StartedChatTurn {
            session_id: sid_opt.unwrap_or_else(|| "default".to_string()),
            session_key: slot.session_key,
            turn_id: slot.turn_id,
            resolved_case_id: canonical_case_id,
            resolved_case_name: None,
            active_binding,
            cancel: slot.cancel,
            rx,
            done_rx,
        })
    }

    pub fn session_context_info(
        &self,
        case_id: Option<&str>,
        branch: Option<&str>,
        session_id: Option<&str>,
    ) -> SessionContextInfo {
        let cfg = self.current_config();
        let canonical_case_id = case_id.and_then(|c| {
            self.find_case_repo(c)
                .ok()
                .map(|(_, r)| r.case_id().to_string())
                .or_else(|| Some(c.to_string()))
        });
        let sid_str = session_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("default");
        let key = if session_id.is_some() || canonical_case_id.is_some() {
            build_session_key(canonical_case_id.as_deref(), branch, sid_str)
        } else {
            DEFAULT_SESSION_KEY.to_string()
        };

        let (compaction_epoch, message_count, last_usage, cached_instr, cached_plugins) = {
            let store = self.lock_sessions();
            if let Some(s) = store.by_key.get(&key) {
                (
                    s.compaction_epoch,
                    s.history.len(),
                    s.last_usage.clone(),
                    s.clinician_instructions_snapshot.clone(),
                    s.plugins_snapshot.clone(),
                )
            } else {
                (0, 0, None, None, None)
            }
        };

        let instr_path = cfg.resolve_instructions_path();
        let clinician_instructions_snapshot_taken = cached_instr.is_some();
        let clinician_instructions_loaded = match cached_instr {
            Some(opt) => opt.is_some(),
            None => cfg.load_clinician_instructions_once().is_some(),
        };
        let plugins_reg = cached_plugins
            .as_deref()
            .cloned()
            .unwrap_or_else(|| self.load_plugin_registry());
        let source_file_count = self
            .open_source_root_with_plugins(&plugins_reg)
            .ok()
            .flatten()
            .and_then(|r| r.list_text_files().ok())
            .map(|v| v.len())
            .unwrap_or(0);
        let plugins = plugins_reg
            .plugins()
            .values()
            .map(|p| PluginSummary {
                name: p.manifest.name.clone(),
                version: p.manifest.version.clone(),
                description: p.manifest.description.clone(),
                skills: p.skills.clone(),
                has_sources: p.has_sources,
                has_mcp: p.has_mcp,
            })
            .collect();

        SessionContextInfo {
            session_id: sid_str.to_string(),
            case_id: canonical_case_id,
            context_window_tokens: cfg.context_window_tokens,
            auto_compact_percent: cfg.auto_compact_percent,
            compaction_epoch,
            message_count,
            last_usage,
            clinician_instructions_path: instr_path.map(|p| display_clean_path(&p)),
            clinician_instructions_loaded,
            clinician_instructions_snapshot_taken,
            plugins,
            source_file_count,
        }
    }

    /// Collects the five read-only health groups without mutating configuration, ledgers,
    /// `<data_dir>/cases`, or lock files.
    pub async fn collect_doctor_report(
        &self,
        case_id: Option<&str>,
        branch: Option<&str>,
        session_id: Option<&str>,
    ) -> DoctorReport {
        let view = self.get_provider_config_view();
        let probe = self
            .probe_provider_models(ProviderProbeInput {
                provider: view.provider,
                base_url: view.base_url.clone(),
                api_key_env: Some(view.api_key_env.clone()),
                api_key: None,
                model: Some(view.model.clone()),
                profile_id: None,
            })
            .await;
        let provider = DoctorProviderSection {
            provider: view.provider,
            model: view.model,
            base_url: view.base_url,
            config_source: view.config_source,
            has_api_key: view.has_api_key,
            api_key_source: view.api_key_source.to_string(),
            probe,
        };

        let sources = self.list_source_mounts();

        let registry = self.load_plugin_registry();
        let plugins = DoctorPluginsSection {
            plugin_count: registry.plugins().len(),
            skill_count: registry.skills().count(),
            diagnostics: registry.diagnostics().to_vec(),
        };

        let config = self.current_config();
        let resolved = config.resolve_instructions_path();
        let exists = resolved.as_deref().is_some_and(|path| path.exists());
        let path = resolved.as_deref().map(display_clean_path);
        let info = self.session_context_info(case_id, branch, session_id);
        let clinician = DoctorClinicianSection {
            path,
            exists,
            clinician_instructions_loaded: info.clinician_instructions_loaded,
            clinician_instructions_snapshot_taken: info.clinician_instructions_snapshot_taken,
        };

        let cases = match self.list_cases() {
            Ok(cases) => DoctorCasesSection { cases, error: None },
            Err(err) => DoctorCasesSection {
                cases: Vec::new(),
                error: Some(err.to_string()),
            },
        };

        DoctorReport {
            provider,
            sources,
            plugins,
            clinician,
            cases,
        }
    }

    /// Reads the human-authored `CLINICIAN.md` file alongside session snapshot truth.
    pub fn read_clinician_instructions(
        &self,
        case_id: Option<&str>,
        branch: Option<&str>,
        session_id: Option<&str>,
    ) -> ClinicianInstructionsView {
        let config = self.current_config();
        let resolved = config.resolve_instructions_path();
        let info = self.session_context_info(case_id, branch, session_id);
        match resolved {
            None => ClinicianInstructionsView {
                path: None,
                exists: false,
                content: None,
                read_error: None,
                clinician_instructions_loaded: info.clinician_instructions_loaded,
                clinician_instructions_snapshot_taken: info.clinician_instructions_snapshot_taken,
            },
            Some(path) => {
                let exists = path.exists();
                let (content, read_error) = if exists {
                    match fs::read_to_string(&path) {
                        Ok(text) => (Some(text), None),
                        Err(err) => (None, Some(err.to_string())),
                    }
                } else {
                    (None, None)
                };
                ClinicianInstructionsView {
                    path: Some(display_clean_path(&path)),
                    exists,
                    content,
                    read_error,
                    clinician_instructions_loaded: info.clinician_instructions_loaded,
                    clinician_instructions_snapshot_taken: info
                        .clinician_instructions_snapshot_taken,
                }
            }
        }
    }

    /// Saves or clears the human-authored `CLINICIAN.md` file from a human settings UI.
    /// Never hot-reloads any active session's Prompt Cache static prefix snapshot.
    #[allow(clippy::result_large_err)]
    pub fn write_clinician_instructions(
        &self,
        content: &str,
    ) -> Result<UpdateClinicianInstructionsResult, EngineError> {
        let config = self.current_config();
        let path = config
            .resolve_instructions_path()
            .ok_or(EngineError::DataDirNotConfigured)?;
        let display_path = display_clean_path(&path);

        if content.trim().is_empty() {
            if path.exists() {
                fs::remove_file(&path).map_err(|err| {
                    EngineError::Io(format!("删除 CLINICIAN.md `{display_path}` 失败: {err}"))
                })?;
            }
            return Ok(UpdateClinicianInstructionsResult {
                path: display_path,
                exists: false,
                cleared: true,
                bytes: 0,
                requires_new_session: true,
            });
        }

        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|err| {
                EngineError::Io(format!("创建目录 `{}` 失败: {err}", parent.display()))
            })?;
        }
        fs::write(&path, content.as_bytes()).map_err(|err| {
            EngineError::Io(format!("写入 CLINICIAN.md `{display_path}` 失败: {err}"))
        })?;
        Ok(UpdateClinicianInstructionsResult {
            path: display_path,
            exists: true,
            cleared: false,
            bytes: content.len(),
            requires_new_session: true,
        })
    }

    pub fn get_provider_config_view(&self) -> ProviderConfigView {
        let cfg = self.current_config();
        ProviderConfigView::from_config(&cfg)
    }

    pub async fn probe_provider_models(
        &self,
        req: ProviderProbeInput,
    ) -> ProviderProbeResult {
        let current = self.current_config();
        let requested_profile_id = req
            .profile_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let saved_profile =
            requested_profile_id.and_then(|id| current.provider_profiles.get(id));

        let effective_env = req
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                saved_profile
                    .filter(|profile| profile.provider == req.provider)
                    .map(|profile| profile.api_key_env.trim())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| req.provider.default_api_key_env());

        let explicit_key = req
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let profile_saved_key = saved_profile.and_then(|profile| {
            let profile_env = {
                let trimmed = profile.api_key_env.trim();
                if trimmed.is_empty() {
                    profile.provider.default_api_key_env()
                } else {
                    trimmed
                }
            };
            if effective_env != profile_env && req.provider != profile.provider {
                return None;
            }
            profile
                .api_key_override
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });

        let allow_active_fallback = requested_profile_id.is_none()
            || requested_profile_id == current.effective_active_provider_profile();

        let resolved_key = explicit_key
            .or(profile_saved_key)
            .or_else(|| resolve_api_key_with_data_dir(effective_env, current.data_dir.as_deref()))
            .or_else(|| {
                if allow_active_fallback
                    && (effective_env == current.api_key_env || req.provider == current.provider)
                {
                    current
                        .api_key_override
                        .clone()
                        .or_else(|| current.api_key.clone())
                } else {
                    None
                }
            });

        let target_model = req
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        probe_models(
            req.provider,
            req.base_url.trim(),
            resolved_key.as_deref(),
            target_model,
        )
        .await
    }

    /// Single probe + apply + persist entry for provider/model configuration.
    /// `choose` only resolves the model choice from the probe result.
    pub async fn probe_and_apply_provider_config<F>(
        &self,
        mut setup: ProviderModelSetupInput,
        choose: F,
    ) -> Result<ProviderModelSetupOutcome, EngineError>
    where
        F: FnOnce(&ProviderProbeResult) -> ModelChoice,
    {
        let probe = self
            .probe_provider_models(ProviderProbeInput {
                provider: setup.update.provider,
                base_url: setup.update.base_url.clone(),
                api_key_env: setup.update.api_key_env.clone(),
                api_key: setup.update.api_key.clone(),
                model: (!setup.update.model.trim().is_empty())
                    .then(|| setup.update.model.trim().to_string()),
                profile_id: None,
            })
            .await;
        let picked_id = match choose(&probe) {
            ModelChoice::Skip => return Ok(ProviderModelSetupOutcome { probe, applied: None }),
            ModelChoice::Auto if setup.update.model.trim().is_empty() => {
                probe.models.first().map(|m| m.id.clone()).unwrap_or_default()
            }
            ModelChoice::Auto => setup.update.model.trim().to_string(),
            ModelChoice::Pick(id) => id.trim().to_string(),
        };
        let meta = probe
            .models
            .iter()
            .find(|m| m.id == picked_id)
            .cloned()
            .or_else(|| probe.matched_model.clone().filter(|m| m.id == picked_id));
        let current = self.current_config();
        let changed =
            current.provider != setup.update.provider || current.model.trim() != picked_id;
        setup.update.model = picked_id;
        if changed {
            setup.update.model_display_name = None;
            if setup.apply_probe_context_window {
                setup.update.context_window_tokens = None;
            }
            setup.update.input_modalities.clear();
        }
        if let Some(meta) = meta {
            apply_model_metadata(&mut setup.update, &meta, setup.apply_probe_context_window);
        }
        let view = self.update_provider_config(setup.update)?;
        Ok(ProviderModelSetupOutcome { probe, applied: Some(view) })
    }

    pub fn update_provider_config(
        &self,
        req: UpdateProviderConfigInput,
    ) -> Result<ProviderConfigView, EngineError> {
        validate_provider_limits(
            req.auto_compact_percent,
            req.context_window_tokens,
            req.max_tokens,
        )?;

        let _config_guard = self.lock_config_write();
        let current = self.current_config();
        let base_url = {
            let trimmed = req.base_url.trim();
            if trimmed.is_empty() && req.provider == ProviderKind::Mock {
                ProviderKind::Mock.default_base_url().to_string()
            } else {
                trimmed.to_string()
            }
        };
        let model = {
            let trimmed = req.model.trim();
            if trimmed.is_empty() && req.provider == ProviderKind::Mock {
                "mock".to_string()
            } else {
                trimmed.to_string()
            }
        };
        let api_key_env = req
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| req.provider.default_api_key_env())
            .to_string();

        let explicit_key = req
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let (api_key_override, api_key) = if let Some(k) = explicit_key {
            (Some(k.clone()), Some(k))
        } else if current.api_key_override.is_some()
            && (api_key_env == current.api_key_env || req.provider == current.provider)
        {
            (
                current.api_key_override.clone(),
                current.api_key_override.clone(),
            )
        } else {
            (
                None,
                resolve_api_key_with_data_dir(&api_key_env, current.data_dir.as_deref()),
            )
        };

        let mut next_config = current;
        next_config.provider = req.provider;
        next_config.config_source = if next_config.data_dir.is_some() {
            ConfigSource::SavedConfig
        } else {
            ConfigSource::Explicit
        };
        next_config.base_url = base_url;
        next_config.model = model;
        next_config.model_display_name = req
            .model_display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        next_config.api_key_env = api_key_env;
        next_config.api_key_override = api_key_override;
        next_config.api_key = api_key;
        next_config.context_window_tokens = req.context_window_tokens;
        next_config.max_tokens = req.max_tokens;
        next_config.auto_compact_percent = req.auto_compact_percent;
        next_config.input_modalities = req
            .input_modalities
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        next_config.reasoning_effort = req.reasoning_effort;
        next_config.active_provider_profile = None;

        next_config
            .validate()
            .map_err(|err| EngineError::InvalidInput {
                code: "invalid_config",
                message: err.to_string(),
            })?;

        let next_provider = build_provider_from_config(&next_config)
            .map_err(|err| EngineError::ProviderBuild(format!("初始化 Provider 失败: {err}")))?;

        if let Some(data_dir) = next_config.data_dir.as_deref() {
            let saved = SavedConfig::from_app_config(&next_config);
            saved
                .save(data_dir)
                .map_err(|err| EngineError::Io(format!("保存模型配置失败: {err}")))?;
        }

        self.update_provider(next_config.clone(), next_provider);
        Ok(ProviderConfigView::from_config(&next_config))
    }

    pub fn list_provider_profiles(&self) -> ProviderProfilesListView {
        let cfg = self.current_config();
        let profiles = cfg
            .provider_profiles
            .iter()
            .map(|(id, profile)| {
                ProviderProfileView::from_profile(id, profile, cfg.data_dir.as_deref())
            })
            .collect();
        ProviderProfilesListView {
            ok: true,
            active_profile_id: cfg
                .effective_active_provider_profile()
                .map(str::to_string),
            profiles,
        }
    }

    pub fn upsert_provider_profile(
        &self,
        profile_id: &str,
        req: UpsertProviderProfileInput,
    ) -> Result<UpsertProviderProfileResult, EngineError> {
        let _config_guard = self.lock_config_write();
        let current = self.current_config();
        let data_dir = current
            .data_dir
            .clone()
            .ok_or(EngineError::DataDirNotConfigured)?;
        validate_profile_id(profile_id)?;

        let name = req.name.trim();
        if name.is_empty() || name.chars().count() > 128 {
            return Err(EngineError::InvalidInput {
                code: "invalid_profile_name",
                message: "配置名称不能为空且不能超过 128 个字符".to_string(),
            });
        }
        validate_provider_limits(
            req.auto_compact_percent,
            req.context_window_tokens,
            req.max_tokens,
        )?;

        let base_url = {
            let trimmed = req.base_url.trim();
            if trimmed.is_empty() && req.provider == ProviderKind::Mock {
                ProviderKind::Mock.default_base_url().to_string()
            } else {
                trimmed.to_string()
            }
        };
        let model = {
            let trimmed = req.model.trim();
            if trimmed.is_empty() && req.provider == ProviderKind::Mock {
                "mock".to_string()
            } else {
                trimmed.to_string()
            }
        };
        let api_key_env = req
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| req.provider.default_api_key_env())
            .to_string();

        let existing_override = current
            .provider_profiles
            .get(profile_id)
            .and_then(|p| p.api_key_override.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let api_key_override = if req.clear_api_key {
            None
        } else if let Some(k) = req
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(k.to_string())
        } else {
            existing_override
        };

        let profile = SavedProviderProfile {
            name: name.to_string(),
            provider: req.provider,
            base_url,
            model,
            model_display_name: req
                .model_display_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            api_key_env,
            api_key_override,
            context_window_tokens: req.context_window_tokens,
            max_tokens: req.max_tokens,
            auto_compact_percent: req.auto_compact_percent,
            input_modalities: req
                .input_modalities
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            reasoning_effort: req.reasoning_effort,
        };

        let is_currently_active =
            current.effective_active_provider_profile() == Some(profile_id);
        let should_activate = req.activate || is_currently_active;

        let next_config = if should_activate {
            let mut next_config = apply_profile_to_config(&current, profile_id, &profile);
            next_config
                .provider_profiles
                .insert(profile_id.to_string(), profile.clone());
            next_config.active_provider_profile = Some(profile_id.to_string());
            next_config
                .validate()
                .map_err(|err| EngineError::InvalidInput {
                    code: "invalid_config",
                    message: err.to_string(),
                })?;
            let next_provider = build_provider_from_config(&next_config).map_err(|err| {
                EngineError::ProviderBuild(format!("初始化 Provider 失败: {err}"))
            })?;
            SavedConfig::from_app_config(&next_config)
                .save(&data_dir)
                .map_err(|err| EngineError::Io(format!("保存模型配置方案失败: {err}")))?;
            self.update_provider(next_config.clone(), next_provider);
            next_config
        } else {
            let candidate = apply_profile_to_config(&current, profile_id, &profile);
            candidate
                .validate_structural()
                .map_err(|err| EngineError::InvalidInput {
                    code: "invalid_config",
                    message: err.to_string(),
                })?;
            let mut next_config = current;
            next_config
                .provider_profiles
                .insert(profile_id.to_string(), profile.clone());
            save_provider_profiles_preserving_top_level(&data_dir, &next_config)?;
            self.update_provider(next_config.clone(), self.current_provider());
            next_config
        };

        Ok(UpsertProviderProfileResult {
            ok: true,
            profile: ProviderProfileView::from_profile(profile_id, &profile, Some(&data_dir)),
            active_profile_id: next_config
                .effective_active_provider_profile()
                .map(str::to_string),
            provider_config: ProviderConfigView::from_config(&next_config),
        })
    }

    pub fn activate_provider_profile(
        &self,
        profile_id: &str,
    ) -> Result<ProviderConfigView, EngineError> {
        let _config_guard = self.lock_config_write();
        let current = self.current_config();
        let data_dir = current
            .data_dir
            .clone()
            .ok_or(EngineError::DataDirNotConfigured)?;
        validate_profile_id(profile_id)?;

        let Some(profile) = current.provider_profiles.get(profile_id).cloned() else {
            return Err(EngineError::NotFound {
                code: "profile_not_found",
                message: format!("未找到模型配置方案 `{profile_id}`"),
            });
        };

        let next_config = apply_profile_to_config(&current, profile_id, &profile);
        validate_provider_limits(
            next_config.auto_compact_percent,
            next_config.context_window_tokens,
            next_config.max_tokens,
        )?;
        next_config
            .validate()
            .map_err(|err| EngineError::InvalidInput {
                code: "invalid_config",
                message: err.to_string(),
            })?;
        let next_provider = build_provider_from_config(&next_config)
            .map_err(|err| EngineError::ProviderBuild(format!("初始化 Provider 失败: {err}")))?;

        SavedConfig::from_app_config(&next_config)
            .save(&data_dir)
            .map_err(|err| EngineError::Io(format!("保存模型配置方案失败: {err}")))?;
        self.update_provider(next_config.clone(), next_provider);
        Ok(ProviderConfigView::from_config(&next_config))
    }

    pub fn delete_provider_profile(
        &self,
        profile_id: &str,
    ) -> Result<DeleteProviderProfileResult, EngineError> {
        let _config_guard = self.lock_config_write();
        let mut next_config = self.current_config();
        let data_dir = next_config
            .data_dir
            .clone()
            .ok_or(EngineError::DataDirNotConfigured)?;
        validate_profile_id(profile_id)?;

        if next_config.provider_profiles.remove(profile_id).is_none() {
            return Err(EngineError::NotFound {
                code: "profile_not_found",
                message: format!("未找到模型配置方案 `{profile_id}`"),
            });
        }
        if next_config.active_provider_profile.as_deref() == Some(profile_id) {
            next_config.active_provider_profile = None;
        }

        save_provider_profiles_preserving_top_level(&data_dir, &next_config)?;
        self.update_provider(next_config.clone(), self.current_provider());

        Ok(DeleteProviderProfileResult {
            ok: true,
            profile_id: profile_id.to_string(),
            deleted: true,
            active_profile_id: next_config
                .effective_active_provider_profile()
                .map(str::to_string),
        })
    }
}

/// Rebuild normalized `Vec<ChatMessage>` from persisted out-of-repo JSONL records
/// (formal content + tool calls/results only; never re-injects prior reasoning blocks).
pub fn reconstruct_chat_history_from_records(records: &[TranscriptRecord]) -> Vec<ChatMessage> {
    let mut raw = Vec::new();
    for rec in records {
        match rec {
            TranscriptRecord::UserMsg {
                content,
                attachments,
                ..
            } => {
                if attachments.is_empty() {
                    raw.push(ChatMessage::user(content.clone()));
                } else {
                    raw.push(ChatMessage::user_with_attachments(
                        content.clone(),
                        attachments.clone(),
                    ));
                }
            }
            TranscriptRecord::AssistantTurn {
                content,
                tool_calls,
                ..
            } => {
                if tool_calls.is_empty() {
                    raw.push(ChatMessage::assistant(content.clone()));
                } else {
                    let parsed_calls: Vec<ToolCall> = tool_calls
                        .iter()
                        .filter_map(|v| serde_json::from_value::<ToolCall>(v.clone()).ok())
                        .collect();
                    if parsed_calls.is_empty() {
                        raw.push(ChatMessage::assistant(content.clone()));
                    } else {
                        raw.push(ChatMessage::assistant_tool_calls(
                            content.clone(),
                            parsed_calls,
                        ));
                    }
                }
            }
            TranscriptRecord::ToolResult {
                call_id, content, ..
            } => {
                raw.push(ChatMessage::tool_result(call_id.clone(), content.clone()));
            }
            TranscriptRecord::CompactionEvent {
                kept_messages,
                summary,
                ..
            } => {
                let normalized = normalize_history(&raw);
                let kept = trim_history_preserving_pairs(&normalized, *kept_messages);
                raw = build_compacted_history(summary, kept);
            }
            TranscriptRecord::SessionMeta { .. }
            | TranscriptRecord::MergeEvent { .. } => {}
        }
    }
    normalize_history(&raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::mock::MockProvider;

    #[test]
    fn find_case_repo_supports_unique_short_prefix_and_rejects_ambiguous() {
        let tmp = std::env::temp_dir().join(format!("cos_engine_prefix_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let cfg = AppConfig {
            data_dir: Some(tmp.clone()),
            ..AppConfig::default()
        };
        let engine = ClinicalEngine::new(cfg, Arc::new(MockProvider::new()));
        let c1 = engine.create_case("病例甲").unwrap();
        let prefix8 = &c1.case_id[..8];
        let (_, found) = engine.find_case_repo(prefix8).unwrap();
        assert_eq!(found.case_id().to_string(), c1.case_id);
        let (_, exact) = engine.find_case_repo(&c1.case_id).unwrap();
        assert_eq!(exact.case_id().to_string(), c1.case_id);
        assert!(matches!(
            engine.find_case_repo("not-a-hex-id!"),
            Err(EngineError::InvalidInput { .. })
        ));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn unknown_context_window_never_triggers_auto_compaction() {
        let cfg = AppConfig {
            provider: ProviderKind::Mock,
            context_window_tokens: None,
            auto_compact_percent: 10,
            ..AppConfig::default()
        };
        let engine = ClinicalEngine::new(cfg, Arc::new(MockProvider::with_delay(std::time::Duration::ZERO)));

        // Seed large prior usage and enough turns that would normally exceed 128k * 10%.
        {
            let key = build_session_key(None, None, "sess-unknown-win");
            let mut store = engine.lock_sessions();
            let st = store.by_key.entry(key).or_default();
            st.history = vec![
                ChatMessage::user("u1"),
                ChatMessage::assistant("a1"),
                ChatMessage::user("u2"),
                ChatMessage::assistant("a2"),
                ChatMessage::user("u3"),
                ChatMessage::assistant("a3"),
            ];
            st.last_usage = Some(TokenUsage {
                input_tokens: Some(500_000),
                output_tokens: Some(1_000),
                cache_read_tokens: None,
                cache_write_tokens: None,
            });
        }

        let mut started = engine
            .start_chat_turn(ChatTurnInput {
                message: "u4".to_string(),
                session_id: Some("sess-unknown-win".to_string()),
                ..Default::default()
            })
            .unwrap();
        let mut saw_compacted = false;
        while let Some(ev) = started.rx.recv().await {
            if matches!(ev, StreamEvent::Compacted { .. }) {
                saw_compacted = true;
            }
        }
        let _ = started.done_rx.await;
        assert!(
            !saw_compacted,
            "unknown context_window_tokens (None) must never guess 128k or auto-compact"
        );
    }

    #[test]
    fn named_source_mounts_persist_across_provider_updates_and_verify_quote() {
        let tmp = std::env::temp_dir().join(format!("cos_engine_multisrc_{}", uuid::Uuid::new_v4()));
        let data_dir = tmp.join("data");
        let dir_a = tmp.join("骨伤指南");
        let dir_b = tmp.join("针灸共识");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        fs::write(dir_a.join("book.md"), "颈椎病推拿需先排查脊髓压迫禁忌症。\n").unwrap();
        fs::write(dir_b.join("book.md"), "风池、肩井穴常用于颈肩部经筋调理。\n").unwrap();

        let cfg = AppConfig {
            provider: ProviderKind::Mock,
            data_dir: Some(data_dir.clone()),
            ..AppConfig::default()
        };
        let engine = ClinicalEngine::new(cfg, Arc::new(MockProvider::new()));

        let m1 = engine.add_source_mount(&dir_a, None).unwrap();
        assert_eq!(m1.alias, "骨伤指南");
        assert_eq!(m1.file_count, 1);

        let m2 = engine.add_source_mount(&dir_b, Some("acup")).unwrap();
        assert_eq!(m2.alias, "acup");
        assert_eq!(m2.file_count, 1);

        // Updating provider config must preserve persisted `sources` in config.json.
        engine
            .update_provider_config(UpdateProviderConfigInput {
                provider: ProviderKind::Mock,
                base_url: "https://api.deepseek.com/v1".to_string(),
                model: "mock".to_string(),
                model_display_name: None,
                api_key_env: None,
                api_key: None,
                context_window_tokens: Some(64_000),
                max_tokens: 4096,
                auto_compact_percent: 80,
                input_modalities: vec!["text".to_string()],
                reasoning_effort: None,
            })
            .unwrap();

        let reloaded = SavedConfig::load(&data_dir).unwrap().unwrap();
        assert_eq!(reloaded.sources.len(), 2);
        assert!(reloaded.sources.contains_key("骨伤指南"));
        assert!(reloaded.sources.contains_key("acup"));

        // Verify quote works deterministically across both named source mounts.
        let src_root = engine.open_source_root().unwrap().unwrap();
        let files = src_root.list_text_files().unwrap();
        assert_eq!(
            files,
            vec![
                "source:acup/book.md".to_string(),
                "source:骨伤指南/book.md".to_string(),
            ]
        );
        let q1 = crate::source::quote::verify_quote(
            &src_root,
            "source:骨伤指南/book.md",
            "颈椎病推拿需先排查脊髓压迫禁忌症。",
            None,
        );
        let q2 = crate::source::quote::verify_quote(
            &src_root,
            "source:acup/book.md",
            "风池、肩井穴常用于颈肩部经筋调理。",
            None,
        );
        assert_eq!(q1.status, crate::ledger::CheckStatus::Pass);
        assert_eq!(q2.status, crate::ledger::CheckStatus::Pass);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn read_only_case_lookups_do_not_create_cases_root_and_create_case_still_works() {
        let tmp = std::env::temp_dir().join(format!("cos_engine_nocases_{}", uuid::Uuid::new_v4()));
        let data_dir = tmp.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let cfg = AppConfig {
            data_dir: Some(data_dir.clone()),
            ..AppConfig::default()
        };
        let engine = ClinicalEngine::new(cfg, Arc::new(MockProvider::new()));
        let cases_dir = data_dir.join("cases");
        let missing_hex = "0123456789abcdef";

        // Empty data_dir: read-only lookups succeed / report NotFound and never create <data_dir>/cases.
        assert!(engine.list_cases().unwrap().is_empty());
        assert!(
            !cases_dir.exists(),
            "list_cases must not create <data_dir>/cases"
        );

        match engine.find_case_repo(missing_hex) {
            Err(EngineError::NotFound { code, message }) => {
                assert_eq!(code, "case_not_found");
                assert_eq!(message, format!("未找到病例仓 (case_id={missing_hex})"));
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
        assert!(
            !cases_dir.exists(),
            "find_case_repo must not create <data_dir>/cases"
        );

        // A valid full UUID that is not present behaves the same; invalid input is still rejected first.
        let missing_uuid = uuid::Uuid::new_v4().to_string();
        assert!(matches!(
            engine.find_case_repo(&missing_uuid),
            Err(EngineError::NotFound { .. })
        ));
        assert!(matches!(
            engine.find_case_repo("not-a-hex-id!"),
            Err(EngineError::InvalidInput { .. })
        ));
        assert!(
            !cases_dir.exists(),
            "read-only lookups must leave <data_dir>/cases absent"
        );

        // create_case still creates the cases root on demand and the created case is usable.
        let created = engine.create_case("新建病例").unwrap();
        assert!(
            cases_dir.is_dir(),
            "create_case must create <data_dir>/cases"
        );
        let listed = engine.list_cases().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].case_id, created.case_id);
        let (name, repo) = engine.find_case_repo(&created.case_id[..8]).unwrap();
        assert_eq!(name, created.name);
        assert_eq!(repo.case_id().to_string(), created.case_id);
        assert_eq!(engine.list_cases().unwrap().len(), 1);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn read_only_case_lookups_do_not_create_a_missing_data_dir() {
        let tmp = std::env::temp_dir().join(format!("cos_engine_nodata_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let data_dir = tmp.join("never-created-data");
        let cfg = AppConfig {
            data_dir: Some(data_dir.clone()),
            ..AppConfig::default()
        };
        let engine = ClinicalEngine::new(cfg, Arc::new(MockProvider::new()));

        assert!(engine.list_cases().unwrap().is_empty());
        assert!(matches!(
            engine.find_case_repo("0123456789abcdef"),
            Err(EngineError::NotFound { .. })
        ));
        assert!(
            !data_dir.join("cases").exists(),
            "read-only lookups must not create <data_dir>/cases"
        );
        assert!(
            !data_dir.exists(),
            "read-only lookups must not create the data dir itself"
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
