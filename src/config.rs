use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{ArgMatches, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum, parser::ValueSource};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::{Host, Url};

/// Supported LLM provider backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    /// OpenAI Chat Completions compatible endpoint (e.g. DeepSeek cloud API or local Strata).
    #[value(name = "openai-chat")]
    #[serde(rename = "openai-chat")]
    OpenAiChat,
    /// OpenAI Responses API endpoint (`POST {base_url}/responses`).
    #[value(name = "openai-responses")]
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    /// Anthropic Messages API endpoint (`POST {base_url}/messages`).
    #[serde(rename = "anthropic-messages")]
    AnthropicMessages,
    /// Deterministic local mock provider for offline verification and edge-case reproduction.
    #[value(name = "mock")]
    #[serde(rename = "mock")]
    Mock,
}

impl ProviderKind {
    /// Returns the canonical kebab-case identifier of the provider.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai-chat",
            Self::OpenAiResponses => "openai-responses",
            Self::AnthropicMessages => "anthropic-messages",
            Self::Mock => "mock",
        }
    }

    /// Returns the default API base URL when `--base-url` / `CLINICAL_OS_BASE_URL` is omitted.
    pub const fn default_base_url(&self) -> &'static str {
        match self {
            Self::OpenAiChat | Self::Mock => "https://api.deepseek.com/v1",
            Self::OpenAiResponses => "https://api.openai.com/v1",
            Self::AnthropicMessages => "https://api.anthropic.com/v1",
        }
    }

    /// Returns the default API key env var name when `--api-key-env` / `CLINICAL_OS_API_KEY_ENV` is omitted.
    pub const fn default_api_key_env(&self) -> &'static str {
        match self {
            Self::OpenAiChat | Self::Mock => "DEEPSEEK_API_KEY",
            Self::OpenAiResponses => "OPENAI_API_KEY",
            Self::AnthropicMessages => "ANTHROPIC_API_KEY",
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Optional model reasoning effort level passed through to providers that support it.
///
/// `None` (default / omitted) leaves upstream behavior untouched and omits provider fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Off,
    Low,
    Medium,
    High,
}

impl ReasoningEffort {
    /// Returns the canonical lowercase config/API identifier.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    /// Returns the OpenAI wire value (`off` maps to `"none"`).
    pub const fn openai_wire_value(&self) -> &'static str {
        match self {
            Self::Off => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

impl fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ReasoningEffort {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            other => Err(format!(
                "无效的 reasoning_effort '{other}'，可选值：off | low | medium | high"
            )),
        }
    }
}

/// Errors produced when validating runtime configuration.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error(
        "尚未配置模型或 API Key：请设置环境变量（如 DEEPSEEK_API_KEY / ANTHROPIC_API_KEY / OPENAI_API_KEY）、在数据目录配置 config.json（或 .env），或在交互式终端中运行 /model set；离线测试请显式传入 --provider mock"
    )]
    NotConfigured,
    #[error(
        "使用 {provider} 访问非本地地址 {base_url} 时缺少 API Key：请设置环境变量 {api_key_env}（或在当前目录 / 数据目录 .env 中配置），或改用 --provider mock / 本地地址"
    )]
    MissingApiKey {
        provider: ProviderKind,
        base_url: String,
        api_key_env: String,
    },
    #[error("base_url 不能为空")]
    EmptyBaseUrl,
    #[error("model 不能为空")]
    EmptyModel,
    #[error("auto_compact_percent ({0}) 必须在 10..=95 之间")]
    InvalidAutoCompactPercent(u8),
}

pub const CONFIG_FILENAME: &str = "config.json";
const LEGACY_PROVIDER_CONFIG_FILENAME: &str = "provider_config.json";

/// Returns `true` when `id` is 1..=64 ASCII chars matching `[a-zA-Z0-9_-]`.
pub fn is_valid_provider_profile_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Provenance of the active provider/model configuration at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConfigSource {
    Explicit,
    SavedConfig,
    AutoDetectedEnv,
    Unconfigured,
}

pub fn default_model_for_provider(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::OpenAiChat => "deepseek-flash",
        ProviderKind::Mock => "mock",
        ProviderKind::OpenAiResponses | ProviderKind::AnthropicMessages => "",
    }
}

/// Output format for headless `-p` execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Text,
    Json,
    #[value(name = "stream-json")]
    StreamJson,
}

/// ANSI color mode for CLI output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ColorMode {
    Auto,
    Always,
    Never,
}

/// Deterministic and server subcommands for `clinical-os`.
#[derive(Debug, Clone, Subcommand)]
pub enum CliCommand {
    /// 启动本地纯 HTTP/SSE JSON API 后端服务（供独立桌面 GUI 或外部客户端连接，支持 `--port 0`）。
    Serve,
    /// Manage clinical case repositories (0 LLM calls).
    Case {
        #[command(subcommand)]
        action: CaseCommand,
    },
    /// Manage working branches inside a case repository (0 LLM calls).
    Branch {
        #[command(subcommand)]
        action: BranchCommand,
    },
    /// Run in-memory dry-run merge preview & three-light verification (0 LLM calls).
    Review {
        /// Target case UUID or unique short prefix.
        #[arg(long = "case", value_name = "CASE_ID")]
        case_id: String,
        /// Working branch name to review.
        #[arg(long, value_name = "BRANCH")]
        branch: String,
        /// Skip re-running verification specs and inspect existing note/diff only.
        #[arg(long)]
        no_verify: bool,
    },
    /// Confirm·record and dual-parent merge a working branch into main via MainGate (0 LLM calls).
    Merge {
        /// Target case UUID or unique short prefix.
        #[arg(long = "case", value_name = "CASE_ID")]
        case_id: String,
        /// Working branch name to merge.
        #[arg(long, value_name = "BRANCH")]
        branch: String,
        /// Accounting kind: visit | estimate-change | correction.
        #[arg(long, value_name = "KIND")]
        kind: String,
        /// Clinical occurrence timestamp (ISO-8601 / RFC3339 or YYYY-MM-DD).
        #[arg(long = "occurred-at", value_name = "ISO_TIME")]
        occurred_at: String,
        /// Posting subject / summary line.
        #[arg(long, value_name = "TEXT")]
        subject: String,
        /// Optional posting body / correction rationale.
        #[arg(long, value_name = "TEXT")]
        body: Option<String>,
        /// Required when `--kind correction`: target commit OID on main first-parent chain.
        #[arg(long = "corrects-commit", value_name = "OID")]
        corrects_commit: Option<String>,
        /// Optional operator name (defaults to local OS username).
        #[arg(long = "confirmed-by", value_name = "NAME")]
        confirmed_by: Option<String>,
        /// Explicitly acknowledge yellow-light UNVERIFIED checks (never fail-open).
        #[arg(long = "ack-unverified")]
        ack_unverified: bool,
        /// Keep the working branch ref after merging (default deletes branch ref).
        #[arg(long = "keep-branch")]
        keep_branch: bool,
        /// Optional session reference recorded in merge trailers / transcript.
        #[arg(long = "session-ref", value_name = "SESSION_ID")]
        session_ref: Option<String>,
    },
    /// List loaded specialty plugins, skills, and read-only source mounts (0 LLM calls).
    Plugins,
    /// List discovered MCP servers, connection status, exposed tools, and diagnostics (0 LLM calls).
    Mcp,
    /// Show main ledger first-parent posting history (0 LLM calls).
    History {
        /// Target case UUID or unique short prefix.
        #[arg(long = "case", value_name = "CASE_ID")]
        case_id: String,
        /// Maximum number of commits to show.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Project main ledger postings into a read-only clinical timeline (0 LLM calls).
    Timeline {
        /// Target case UUID or unique short prefix.
        #[arg(long = "case", value_name = "CASE_ID")]
        case_id: String,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum CaseCommand {
    /// List all case repositories in `<data_dir>/cases`.
    List,
    /// Create a new case repository.
    Create {
        /// Human-readable case name / label.
        name: String,
    },
    /// Show detailed status, main files, branches, and posting history of a case.
    Show {
        /// Case UUID or unique short prefix.
        id: String,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum BranchCommand {
    /// List active branches for a case.
    List {
        /// Target case UUID or unique short prefix.
        #[arg(long = "case", value_name = "CASE_ID")]
        case_id: String,
    },
    /// Create a new working branch from current main HEAD.
    Create {
        /// Target case UUID or unique short prefix.
        #[arg(long = "case", value_name = "CASE_ID")]
        case_id: String,
        /// Working branch name (cannot be `main`).
        name: String,
    },
    /// Delete a working branch ref and its leftover merge-proposal draft.
    Delete {
        /// Target case UUID or unique short prefix.
        #[arg(long = "case", value_name = "CASE_ID")]
        case_id: String,
        /// Working branch name (cannot be `main`).
        name: String,
    },
    /// List files and contents on a branch (defaults to read-only `main`).
    Files {
        /// Target case UUID or unique short prefix.
        #[arg(long = "case", value_name = "CASE_ID")]
        case_id: String,
        /// Branch name (defaults to `main`).
        #[arg(long, value_name = "BRANCH")]
        branch: Option<String>,
    },
}

/// Command-line arguments with environment variable fallbacks (CLI takes precedence).
#[derive(Debug, Clone, Parser)]
#[command(
    name = "clinical-os",
    version,
    about = "Clinical-OS local clinical operating system runtime & CLI"
)]
pub struct CliArgs {
    /// Local port to bind on 127.0.0.1 (`0` binds an ephemeral free port in `serve` mode).
    #[arg(long, global = true, env = "CLINICAL_OS_PORT", default_value_t = 3000)]
    pub port: u16,

    /// Provider backend to use (omit to auto-detect from `config.json` or API key env).
    #[arg(long, global = true, env = "CLINICAL_OS_PROVIDER", value_enum)]
    pub provider: Option<ProviderKind>,

    /// Base URL for the upstream provider endpoint.
    /// Defaults by `--provider` when omitted:
    /// `openai-chat` -> `https://api.deepseek.com/v1`,
    /// `openai-responses` -> `https://api.openai.com/v1`,
    /// `anthropic-messages` -> `https://api.anthropic.com/v1`.
    #[arg(long, global = true, env = "CLINICAL_OS_BASE_URL")]
    pub base_url: Option<String>,

    /// Model identifier sent to the provider (defaults by provider or probed via `/models`).
    #[arg(long, global = true, env = "CLINICAL_OS_MODEL")]
    pub model: Option<String>,

    /// Name of the environment variable containing the API key.
    /// Defaults by `--provider` when omitted (`DEEPSEEK_API_KEY` / `OPENAI_API_KEY` / `ANTHROPIC_API_KEY`).
    #[arg(long, global = true, env = "CLINICAL_OS_API_KEY_ENV")]
    pub api_key_env: Option<String>,

    /// Maximum output tokens (required by Anthropic Messages; omitted on OpenAI protocols).
    #[arg(long, global = true, env = "CLINICAL_OS_MAX_TOKENS", default_value_t = 8192)]
    pub max_tokens: u32,

    /// Per-frame streaming idle timeout in seconds.
    #[arg(long, global = true, env = "CLINICAL_OS_IDLE_TIMEOUT_SECS", default_value_t = 120)]
    pub idle_timeout_secs: u64,

    /// Directory for case git repositories and out-of-repo JSONL transcripts.
    #[arg(long, global = true, env = "CLINICAL_OS_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// In-place read-only directory containing local medical textbooks/guidelines.
    #[arg(long, global = true, env = "CLINICAL_OS_SOURCE_DIR")]
    pub source_dir: Option<PathBuf>,

    /// Optional clinician personal preference file (`CLINICIAN.md`).
    /// Defaults to `<data_dir>/CLINICIAN.md` when omitted.
    #[arg(long, global = true, env = "CLINICAL_OS_INSTRUCTIONS")]
    pub instructions: Option<PathBuf>,

    /// Optional directory containing standard specialty plugins (`.claude-plugin/plugin.json`).
    /// Defaults to `<data_dir>/plugins` when omitted.
    #[arg(long, global = true, env = "CLINICAL_OS_PLUGINS_DIR")]
    pub plugins_dir: Option<PathBuf>,

    /// Nominal model context window in tokens (omitted/`None` means unknown; disables auto-compaction).
    #[arg(long, global = true, env = "CLINICAL_OS_CONTEXT_WINDOW")]
    pub context_window: Option<u64>,

    /// Auto-compaction threshold percentage (10..=95; defaults to 80).
    #[arg(long, global = true, env = "CLINICAL_OS_AUTO_COMPACT_PERCENT", default_value_t = 80)]
    pub auto_compact_percent: u8,

    /// Headless one-shot prompt execution (non-interactive).
    #[arg(short = 'p', long = "print", value_name = "PROMPT")]
    pub prompt: Option<String>,

    /// Bind a clinical case (full UUID or unique short prefix) for headless/REPL sessions.
    #[arg(long = "case", value_name = "CASE_ID")]
    pub case: Option<String>,

    /// Bind a working branch (or `main` read-only) for headless/REPL sessions.
    #[arg(long = "branch", value_name = "BRANCH")]
    pub branch: Option<String>,

    /// Explicit session ID for headless/REPL conversation continuity.
    #[arg(long = "session", value_name = "SESSION_ID")]
    pub session: Option<String>,

    /// Continue the most recent saved session in the current case/scratch bucket.
    #[arg(long = "continue")]
    pub continue_session: bool,

    /// Resume a specific saved session ID from disk JSONL transcript.
    #[arg(long = "resume", value_name = "SESSION_ID")]
    pub resume: Option<String>,

    /// Output format for headless `-p` mode (`text`, `json`, or `stream-json`).
    #[arg(long = "output-format", value_enum, default_value_t = OutputFormat::Text)]
    pub output_format: OutputFormat,

    /// ANSI color output mode (`auto`, `always`, `never`).
    #[arg(long = "color", global = true, value_enum, default_value_t = ColorMode::Auto)]
    pub color: ColorMode,

    /// Emit structured JSON output for deterministic CLI subcommands.
    #[arg(long = "json", global = true)]
    pub json: bool,

    /// Optional CLI subcommand; when omitted enters headless (`-p`/piped stdin) or interactive REPL.
    #[command(subcommand)]
    pub command: Option<CliCommand>,
}

/// Resolved runtime configuration used across server and provider modules.
#[derive(Clone)]
pub struct AppConfig {
    pub port: u16,
    pub provider: ProviderKind,
    pub config_source: ConfigSource,
    pub base_url: String,
    pub model: String,
    pub model_display_name: Option<String>,
    pub api_key_env: String,
    pub api_key: Option<String>,
    pub api_key_override: Option<String>,
    pub idle_timeout: Duration,
    pub data_dir: Option<PathBuf>,
    pub source_dir: Option<PathBuf>,
    pub source_mounts: BTreeMap<String, PathBuf>,
    pub instructions: Option<PathBuf>,
    pub plugins_dir: Option<PathBuf>,
    pub context_window_tokens: Option<u64>,
    pub max_tokens: u32,
    pub auto_compact_percent: u8,
    pub input_modalities: Vec<String>,
    pub show_thinking: Option<bool>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub model_profiles: BTreeMap<String, ModelProfile>,
    pub provider_profiles: BTreeMap<String, SavedProviderProfile>,
    pub active_provider_profile: Option<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            port: 3000,
            provider: ProviderKind::Mock,
            config_source: ConfigSource::Explicit,
            base_url: ProviderKind::Mock.default_base_url().to_string(),
            model: "deepseek-flash".to_string(),
            model_display_name: None,
            api_key_env: ProviderKind::Mock.default_api_key_env().to_string(),
            api_key: None,
            api_key_override: None,
            idle_timeout: Duration::from_secs(120),
            data_dir: None,
            source_dir: None,
            source_mounts: BTreeMap::new(),
            instructions: None,
            plugins_dir: None,
            context_window_tokens: None,
            max_tokens: 8192,
            auto_compact_percent: 80,
            input_modalities: Vec::new(),
            show_thinking: None,
            reasoning_effort: None,
            model_profiles: BTreeMap::new(),
            provider_profiles: BTreeMap::new(),
            active_provider_profile: None,
        }
    }
}

impl fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppConfig")
            .field("port", &self.port)
            .field("provider", &self.provider)
            .field("config_source", &self.config_source)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("model_display_name", &self.model_display_name)
            .field("api_key_env", &self.api_key_env)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field(
                "api_key_override",
                &self.api_key_override.as_ref().map(|_| "[REDACTED]"),
            )
            .field("idle_timeout", &self.idle_timeout)
            .field("data_dir", &self.data_dir)
            .field("source_dir", &self.source_dir)
            .field("source_mounts", &self.source_mounts)
            .field("instructions", &self.instructions)
            .field("plugins_dir", &self.plugins_dir)
            .field("context_window_tokens", &self.context_window_tokens)
            .field("max_tokens", &self.max_tokens)
            .field("auto_compact_percent", &self.auto_compact_percent)
            .field("input_modalities", &self.input_modalities)
            .field("show_thinking", &self.show_thinking)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("model_profiles", &self.model_profiles)
            .field("provider_profiles", &self.provider_profiles)
            .field("active_provider_profile", &self.active_provider_profile)
            .finish()
    }
}

/// User-saved switchable main provider/model profile stored under `provider_profiles`
/// in `<data_dir>/config.json`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedProviderProfile {
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_saved_provider")]
    pub provider: ProviderKind,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_display_name: Option<String>,
    #[serde(default)]
    pub api_key_env: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<u64>,
    #[serde(default = "default_saved_max_tokens")]
    pub max_tokens: u32,
    #[serde(default = "default_saved_auto_compact_percent")]
    pub auto_compact_percent: u8,
    #[serde(default)]
    pub input_modalities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
}

impl fmt::Debug for SavedProviderProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SavedProviderProfile")
            .field("name", &self.name)
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("model_display_name", &self.model_display_name)
            .field("api_key_env", &self.api_key_env)
            .field(
                "api_key_override",
                &self.api_key_override.as_ref().map(|_| "[REDACTED]"),
            )
            .field("context_window_tokens", &self.context_window_tokens)
            .field("max_tokens", &self.max_tokens)
            .field("auto_compact_percent", &self.auto_compact_percent)
            .field("input_modalities", &self.input_modalities)
            .field("reasoning_effort", &self.reasoning_effort)
            .finish()
    }
}

/// Auxiliary model profile declared under `model_profiles` in `<data_dir>/config.json`,
/// e.g. a different model family used by the read-only `subagent` tool.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProfile {
    #[serde(default = "default_saved_provider")]
    pub provider: ProviderKind,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub api_key_env: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
}

impl fmt::Debug for ModelProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelProfile")
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key_env", &self.api_key_env)
            .field(
                "api_key_override",
                &self.api_key_override.as_ref().map(|_| "[REDACTED]"),
            )
            .field("max_tokens", &self.max_tokens)
            .finish()
    }
}

fn default_saved_max_tokens() -> u32 {
    8192
}

fn default_saved_auto_compact_percent() -> u8 {
    80
}

fn default_saved_provider() -> ProviderKind {
    ProviderKind::OpenAiChat
}

/// Persisted unified configuration stored in `<data_dir>/config.json`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedConfig {
    #[serde(default = "default_saved_provider")]
    pub provider: ProviderKind,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_display_name: Option<String>,
    #[serde(default)]
    pub api_key_env: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<u64>,
    #[serde(default = "default_saved_max_tokens")]
    pub max_tokens: u32,
    #[serde(default = "default_saved_auto_compact_percent")]
    pub auto_compact_percent: u8,
    #[serde(default)]
    pub input_modalities: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sources: BTreeMap<String, PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_thinking: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_profiles: BTreeMap<String, ModelProfile>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_profiles: BTreeMap<String, SavedProviderProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_provider_profile: Option<String>,
}

impl fmt::Debug for SavedConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SavedConfig")
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("model_display_name", &self.model_display_name)
            .field("api_key_env", &self.api_key_env)
            .field(
                "api_key_override",
                &self.api_key_override.as_ref().map(|_| "[REDACTED]"),
            )
            .field("context_window_tokens", &self.context_window_tokens)
            .field("max_tokens", &self.max_tokens)
            .field("auto_compact_percent", &self.auto_compact_percent)
            .field("input_modalities", &self.input_modalities)
            .field("sources", &self.sources)
            .field("show_thinking", &self.show_thinking)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("model_profiles", &self.model_profiles)
            .field("provider_profiles", &self.provider_profiles)
            .field("active_provider_profile", &self.active_provider_profile)
            .finish()
    }
}

impl SavedConfig {
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join(CONFIG_FILENAME)
    }

    pub fn exists(data_dir: &Path) -> bool {
        Self::path(data_dir).is_file()
    }

    /// Returns `true` when this saved config contains a completed provider/model setup
    /// rather than only persisted `sources` / `show_thinking` preferences.
    pub fn has_model_config(&self) -> bool {
        self.provider == ProviderKind::Mock
            || (!self.base_url.trim().is_empty() && !self.model.trim().is_empty())
    }

    pub fn from_app_config(config: &AppConfig) -> Self {
        Self {
            provider: config.provider,
            base_url: config.base_url.clone(),
            model: config.model.clone(),
            model_display_name: config.model_display_name.clone(),
            api_key_env: config.api_key_env.clone(),
            api_key_override: config
                .api_key_override
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            context_window_tokens: config.context_window_tokens.map(|w| w.max(1)),
            max_tokens: config.max_tokens,
            auto_compact_percent: config.auto_compact_percent,
            input_modalities: config.input_modalities.clone(),
            sources: config.source_mounts.clone(),
            show_thinking: config.show_thinking,
            reasoning_effort: config.reasoning_effort,
            model_profiles: config.model_profiles.clone(),
            provider_profiles: config.provider_profiles.clone(),
            active_provider_profile: config
                .effective_active_provider_profile()
                .map(str::to_string),
        }
    }

    /// Loads `<data_dir>/config.json`, transparently migrating any legacy `provider_config.json`
    /// once and removing the legacy file so only a single config source remains on disk.
    pub fn load(data_dir: &Path) -> Result<Option<Self>, String> {
        let path = Self::path(data_dir);
        if path.exists() {
            let raw = std::fs::read_to_string(&path)
                .map_err(|err| format!("读取 {} 失败: {err}", path.display()))?;
            let parsed: Self = serde_json::from_str(&raw)
                .map_err(|err| format!("解析 {} 失败: {err}", path.display()))?;
            return Ok(Some(parsed));
        }

        let legacy_path = data_dir.join(LEGACY_PROVIDER_CONFIG_FILENAME);
        if legacy_path.exists() {
            let raw = std::fs::read_to_string(&legacy_path)
                .map_err(|err| format!("读取旧配置 {} 失败: {err}", legacy_path.display()))?;
            let parsed: Self = serde_json::from_str(&raw)
                .map_err(|err| format!("解析旧配置 {} 失败: {err}", legacy_path.display()))?;
            parsed.save(data_dir)?;
            let _ = std::fs::remove_file(&legacy_path);
            return Ok(Some(parsed));
        }

        Ok(None)
    }

    pub fn save(&self, data_dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(data_dir)
            .map_err(|err| format!("创建数据目录 {} 失败: {err}", data_dir.display()))?;
        let target_path = Self::path(data_dir);
        let mut json = serde_json::to_string_pretty(self)
            .map_err(|err| format!("序列化 {CONFIG_FILENAME} 失败: {err}"))?;
        json.push('\n');
        let tmp_path = data_dir.join(format!(
            ".{CONFIG_FILENAME}.{}.{}.tmp",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let write_then_rename = || -> std::io::Result<()> {
            let mut file = std::fs::File::create(&tmp_path)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp_path, &target_path)
        };
        write_then_rename().map_err(|err| {
            let _ = std::fs::remove_file(&tmp_path);
            format!("写入 {} 失败: {err}", target_path.display())
        })
    }
}

impl AppConfig {
    /// Builds an [`AppConfig`] from parsed CLI arguments and resolves the API key
    /// along the fallback chain (`env` -> `./.env` -> `<data_dir>/.env`).
    pub fn from_cli(args: CliArgs) -> Self {
        let data_dir_ref = args.data_dir.clone();
        Self::from_cli_with_key_lookup(args, |env_name| {
            resolve_api_key_with_data_dir(env_name, data_dir_ref.as_deref())
        })
    }

    fn from_cli_with_key_lookup<F>(args: CliArgs, mut key_lookup: F) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        let CliArgs {
            port,
            provider,
            base_url,
            model,
            api_key_env,
            idle_timeout_secs,
            data_dir,
            source_dir,
            instructions,
            plugins_dir,
            context_window,
            max_tokens,
            auto_compact_percent,
            ..
        } = args;
        let mut config = AppConfig {
            port,
            idle_timeout: Duration::from_secs(idle_timeout_secs),
            data_dir,
            source_dir,
            instructions,
            plugins_dir,
            context_window_tokens: context_window.map(|w| w.max(1)),
            max_tokens: max_tokens.max(1),
            auto_compact_percent,
            ..AppConfig::default()
        };

        if let Some(provider) = provider {
            config.provider = provider;
            config.config_source = ConfigSource::Explicit;
            config.base_url = base_url
                .unwrap_or_else(|| provider.default_base_url().to_string());
            config.model = model
                .unwrap_or_else(|| default_model_for_provider(provider).to_string());
            config.api_key_env = api_key_env
                .unwrap_or_else(|| provider.default_api_key_env().to_string());
            config.api_key = key_lookup(&config.api_key_env);
            return config;
        }

        // Priority 3: auto-detect known API keys when no explicit provider & no saved config.
        let env_candidates = [
            (ProviderKind::OpenAiChat, "DEEPSEEK_API_KEY", "deepseek-flash"),
            (ProviderKind::AnthropicMessages, "ANTHROPIC_API_KEY", ""),
            (ProviderKind::OpenAiResponses, "OPENAI_API_KEY", ""),
        ];
        for (provider, env_name, default_model) in env_candidates {
            if let Some(found_key) = key_lookup(env_name) {
                let api_key_env = api_key_env
                    .clone()
                    .unwrap_or_else(|| env_name.to_string());
                config.provider = provider;
                config.config_source = ConfigSource::AutoDetectedEnv;
                config.base_url = base_url
                    .clone()
                    .unwrap_or_else(|| provider.default_base_url().to_string());
                config.model = model
                    .clone()
                    .unwrap_or_else(|| default_model.to_string());
                config.api_key = if api_key_env == env_name {
                    Some(found_key)
                } else {
                    key_lookup(&api_key_env)
                };
                config.api_key_env = api_key_env;
                return config;
            }
        }

        // Priority 4: genuinely unconfigured (never silently fall back to Mock).
        let explicit_env = api_key_env.unwrap_or_default();
        config.provider = ProviderKind::OpenAiChat;
        config.config_source = ConfigSource::Unconfigured;
        config.base_url = base_url.unwrap_or_default();
        config.model = model.unwrap_or_default();
        config.api_key = if explicit_env.is_empty() {
            None
        } else {
            key_lookup(&explicit_env)
        };
        config.api_key_env = explicit_env;
        config
    }

    /// Applies a persisted [`SavedConfig`] onto `self`, resolving `api_key`
    /// from `api_key_override` first, otherwise from `api_key_env`.
    pub fn apply_saved_config(&mut self, saved: SavedConfig) {
        let data_dir = self.data_dir.clone();
        self.apply_saved_config_with_lookup(saved, |env_name| {
            resolve_api_key_with_data_dir(env_name, data_dir.as_deref())
        });
    }

    fn apply_saved_config_with_lookup<F>(&mut self, saved: SavedConfig, mut key_lookup: F)
    where
        F: FnMut(&str) -> Option<String>,
    {
        self.provider = saved.provider;
        self.config_source = ConfigSource::SavedConfig;
        self.base_url = saved.base_url;
        self.model = saved.model;
        self.model_display_name = saved
            .model_display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        self.api_key_env = saved.api_key_env;
        let override_key = saved
            .api_key_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        self.api_key_override = override_key.clone();
        self.api_key = override_key.or_else(|| key_lookup(&self.api_key_env));
        self.context_window_tokens = saved.context_window_tokens.map(|w| w.max(1));
        self.max_tokens = saved.max_tokens.max(1);
        self.auto_compact_percent = saved.auto_compact_percent.clamp(10, 95);
        self.input_modalities = saved.input_modalities;
        self.source_mounts = saved.sources;
        self.show_thinking = saved.show_thinking;
        self.reasoning_effort = saved.reasoning_effort;
        self.model_profiles = saved.model_profiles;
        self.provider_profiles = saved.provider_profiles;
        self.active_provider_profile = saved
            .active_provider_profile
            .filter(|id| self.provider_profiles.contains_key(id));
    }

    /// Returns the active provider profile ID only when it exists in `self.provider_profiles`.
    pub fn effective_active_provider_profile(&self) -> Option<&str> {
        self.active_provider_profile
            .as_deref()
            .filter(|id| self.provider_profiles.contains_key(*id))
    }

    /// Returns `"override"`, `"env"`, or `"none"` describing where the active `api_key` comes from.
    pub fn api_key_source(&self) -> &'static str {
        if self
            .api_key_override
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty())
        {
            "override"
        } else if self
            .api_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty())
        {
            "env"
        } else {
            "none"
        }
    }

    pub fn has_api_key(&self) -> bool {
        self.api_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty())
    }

    /// Merges CLI arguments with an optional persisted `SavedConfig`.
    /// Priority: Explicit CLI/env > `SavedConfig` > Auto-detected API key env > Unconfigured.
    pub fn merge_cli_and_saved_config(
        args: CliArgs,
        matches: &ArgMatches,
        saved: Option<SavedConfig>,
    ) -> Self {
        let data_dir = args.data_dir.clone();
        Self::merge_cli_and_saved_config_with_lookup(args, matches, saved, |env_name| {
            resolve_api_key_with_data_dir(env_name, data_dir.as_deref())
        })
    }

    fn merge_cli_and_saved_config_with_lookup<F>(
        args: CliArgs,
        matches: &ArgMatches,
        saved: Option<SavedConfig>,
        mut key_lookup: F,
    ) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        let is_explicit = |id: &str| {
            matches
                .value_source(id)
                .is_some_and(|src| src != ValueSource::DefaultValue)
        };

        // Always start from CLI/env resolution (Priority 1 if --provider set, else Priority 3/4).
        let mut config = Self::from_cli_with_key_lookup(args.clone(), &mut key_lookup);

        if let Some(saved_cfg) = saved {
            if is_explicit("provider") || !saved_cfg.has_model_config() {
                // Keep persistent source mounts and UI preferences when overriding provider
                // or when config.json only persisted sources / show_thinking before model setup.
                config.source_mounts = saved_cfg.sources;
                config.show_thinking = saved_cfg.show_thinking;
                config.model_profiles = saved_cfg.model_profiles;
                config.provider_profiles = saved_cfg.provider_profiles;
                config.active_provider_profile = None;
            } else {
                config.apply_saved_config_with_lookup(saved_cfg, &mut key_lookup);
                let mut cli_overrode_endpoint = false;
                if is_explicit("base_url") {
                    if let Some(url) = args.base_url {
                        config.base_url = url;
                        cli_overrode_endpoint = true;
                    }
                }
                if is_explicit("model") {
                    if let Some(m) = args.model {
                        config.model = m;
                        config.model_display_name = None;
                        cli_overrode_endpoint = true;
                    }
                }
                if is_explicit("api_key_env") {
                    if let Some(env_name) = args.api_key_env {
                        config.api_key_env = env_name;
                        config.api_key_override = None;
                        config.api_key = key_lookup(&config.api_key_env);
                        cli_overrode_endpoint = true;
                    }
                }
                if cli_overrode_endpoint {
                    config.active_provider_profile = None;
                }
                if is_explicit("context_window") {
                    if let Some(win) = args.context_window {
                        config.context_window_tokens = Some(win.max(1));
                    }
                }
                if is_explicit("max_tokens") {
                    config.max_tokens = args.max_tokens.max(1);
                }
                if is_explicit("auto_compact_percent") {
                    config.auto_compact_percent = args.auto_compact_percent;
                }
            }
        }
        config
    }

    /// Parses CLI arguments using `ArgMatches`, loads `<data_dir>/config.json` (migrating legacy
    /// `provider_config.json` if needed), and validates structural invariants
    /// (deferring missing-API-key/unconfigured enforcement so 0-LLM subcommands and REPL work).
    /// Also returns whether `--port` / `CLINICAL_OS_PORT` was explicitly provided.
    pub fn load_cli_startup() -> Result<(CliArgs, Self, bool), String> {
        let matches = CliArgs::command().get_matches();
        let mut args = CliArgs::from_arg_matches(&matches).map_err(|e| e.to_string())?;
        let port_explicit = matches
            .value_source("port")
            .is_some_and(|src| src != ValueSource::DefaultValue);
        let data_dir = Self::resolve_effective_data_dir(args.data_dir.clone());
        if args.data_dir.is_none() {
            args.data_dir = Some(data_dir.clone());
        }
        let saved = SavedConfig::load(&data_dir)?;
        let mut config = Self::merge_cli_and_saved_config(args.clone(), &matches, saved);
        if config.data_dir.is_none() {
            config.data_dir = Some(data_dir);
        }
        config.validate_structural().map_err(|e| e.to_string())?;
        Ok((args, config, port_explicit))
    }

    /// Resolves the path to the optional `CLINICIAN.md` file:
    /// explicit `--instructions` takes precedence, otherwise `<data_dir>/CLINICIAN.md`.
    pub fn resolve_instructions_path(&self) -> Option<PathBuf> {
        if let Some(path) = self.instructions.as_ref() {
            return Some(path.clone());
        }
        self.data_dir.as_ref().map(|dir| dir.join("CLINICIAN.md"))
    }

    /// Reads the optional clinician preference file once.
    /// Returns `None` silently if unconfigured, missing, unreadable, or blank.
    pub fn load_clinician_instructions_once(&self) -> Option<String> {
        let path = self.resolve_instructions_path()?;
        let raw = std::fs::read_to_string(&path).ok()?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    /// Resolves the specialty plugins root directory:
    /// explicit `--plugins-dir` takes precedence, otherwise `<data_dir>/plugins`.
    pub fn effective_plugins_dir(&self) -> Option<PathBuf> {
        if let Some(path) = self.plugins_dir.as_ref() {
            return Some(path.clone());
        }
        self.data_dir.as_ref().map(|dir| dir.join("plugins"))
    }

    /// Resolve default persistent application data directory when `--data-dir` is unset:
    /// defaults to `~/.clinical-os` (`%USERPROFILE%\.clinical-os` on Windows, `$HOME/.clinical-os` on Unix).
    pub fn resolve_default_data_dir() -> PathBuf {
        #[cfg(windows)]
        let home_var = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME"));
        #[cfg(not(windows))]
        let home_var = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE"));

        if let Ok(home) = home_var {
            let trimmed = home.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join(".clinical-os");
            }
        }
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            let trimmed = local_app_data.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("Clinical-OS");
            }
        }
        PathBuf::from(".clinical-os-data")
    }

    /// Resolve effective data directory from an optional explicit override or the default `~/.clinical-os`.
    pub fn resolve_effective_data_dir(explicit: Option<PathBuf>) -> PathBuf {
        explicit.unwrap_or_else(Self::resolve_default_data_dir)
    }

    /// Validates structural config invariants without requiring an API key yet.
    pub fn validate_structural(&self) -> Result<(), ConfigError> {
        if !(10..=95).contains(&self.auto_compact_percent) {
            return Err(ConfigError::InvalidAutoCompactPercent(
                self.auto_compact_percent,
            ));
        }
        if self.config_source == ConfigSource::Unconfigured {
            return Ok(());
        }
        if self.provider != ProviderKind::Mock {
            if self.base_url.trim().is_empty() {
                return Err(ConfigError::EmptyBaseUrl);
            }
            if self.config_source != ConfigSource::AutoDetectedEnv && self.model.trim().is_empty() {
                return Err(ConfigError::EmptyModel);
            }
        }
        Ok(())
    }

    /// Validates startup configuration invariants:
    /// - Unconfigured mode is rejected with `ConfigError::NotConfigured`.
    /// - All HTTP providers (`openai-chat`, `openai-responses`, `anthropic-messages`) require
    ///   non-empty `base_url` and `model`.
    /// - Non-loopback URLs require a resolved API key.
    /// - Loopback URLs (`127.0.0.1`, `::1`, `localhost`) allow missing API keys.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.config_source == ConfigSource::Unconfigured {
            return Err(ConfigError::NotConfigured);
        }
        self.validate_structural()?;
        if self.provider != ProviderKind::Mock {
            if self.model.trim().is_empty() {
                return Err(ConfigError::EmptyModel);
            }
            let has_key = self
                .api_key
                .as_deref()
                .is_some_and(|k| !k.trim().is_empty());
            if !is_loopback_url(&self.base_url) && !has_key {
                return Err(ConfigError::MissingApiKey {
                    provider: self.provider,
                    base_url: self.base_url.clone(),
                    api_key_env: self.api_key_env.clone(),
                });
            }
        }
        Ok(())
    }

    /// Returns the fixed loopback socket address `127.0.0.1:<port>`.
    pub fn bind_addr(&self) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), self.port)
    }
}

impl From<CliArgs> for AppConfig {
    fn from(args: CliArgs) -> Self {
        Self::from_cli(args)
    }
}

/// Resolves an API key from `std::env::var(var_name)`, falling back to `./.env` in the
/// current working directory ONLY when the process environment variable is unset or empty.
pub fn resolve_api_key(var_name: &str) -> Option<String> {
    resolve_api_key_with_data_dir(var_name, None)
}

/// Resolves an API key in strict order:
/// 1) process environment variable `var_name`,
/// 2) `./.env` in the current working directory,
/// 3) `<data_dir>/.env` (e.g. `~/.clinical-os/.env`) when `data_dir` is provided.
pub fn resolve_api_key_with_data_dir(var_name: &str, data_dir: Option<&Path>) -> Option<String> {
    let mut paths = vec![PathBuf::from(".env")];
    if let Some(dir) = data_dir {
        paths.push(dir.join(".env"));
    }
    resolve_api_key_with_dotenv_paths(var_name, &paths, |name| std::env::var(name).ok())
}

#[cfg(test)]
fn resolve_api_key_with_dotenv_path<F>(
    var_name: &str,
    dotenv_path: &Path,
    env_lookup: F,
) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    resolve_api_key_with_dotenv_paths(var_name, &[dotenv_path.to_path_buf()], env_lookup)
}

fn resolve_api_key_with_dotenv_paths<F>(
    var_name: &str,
    dotenv_paths: &[PathBuf],
    mut env_lookup: F,
) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    let name = var_name.trim();
    if name.is_empty() {
        return None;
    }

    if let Some(val) = env_lookup(name).filter(|v| !v.trim().is_empty()) {
        return Some(val);
    }

    for dotenv_path in dotenv_paths {
        let Ok(contents) = std::fs::read_to_string(dotenv_path) else {
            continue;
        };
        // Read-only parse: dotenvy's iterator never mutates the process environment.
        // Later entries override earlier ones, matching `.env` conventions.
        let mut resolved: Option<String> = None;
        for entry in dotenvy::from_read_iter(contents.trim_start_matches('\u{feff}').as_bytes()) {
            if let Ok((key, value)) = entry {
                if key == name {
                    resolved = (!value.trim().is_empty()).then_some(value);
                }
            }
        }
        if let Some(val) = resolved {
            return Some(val);
        }
    }
    None
}

/// Returns `true` if `url` targets loopback (`localhost` or a loopback IP such as `127.0.0.1` /
/// `::1`). Used to disable system proxies and allow keyless local backends (#25/#26).
pub fn is_loopback_url(url: &str) -> bool {
    let Ok(parsed) = Url::parse(url.trim()) else {
        return false;
    };
    match parsed.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip).is_loopback(),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip).is_loopback(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_temp_path(label: &str) -> std::path::PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "clinical_os_config_test_{}_{}_{}.env",
            std::process::id(),
            label,
            id
        ))
    }

    #[test]
    fn provider_kind_parses_and_formats() {
        assert_eq!(ProviderKind::OpenAiChat.as_str(), "openai-chat");
        assert_eq!(ProviderKind::OpenAiResponses.as_str(), "openai-responses");
        assert_eq!(
            ProviderKind::AnthropicMessages.as_str(),
            "anthropic-messages"
        );
        assert_eq!(ProviderKind::Mock.as_str(), "mock");
        assert_eq!(ProviderKind::OpenAiChat.to_string(), "openai-chat");
        assert_eq!(
            ProviderKind::OpenAiResponses.to_string(),
            "openai-responses"
        );
        assert_eq!(
            ProviderKind::AnthropicMessages.to_string(),
            "anthropic-messages"
        );
        assert_eq!(ProviderKind::Mock.to_string(), "mock");
        for kind in [
            ProviderKind::OpenAiChat,
            ProviderKind::OpenAiResponses,
            ProviderKind::AnthropicMessages,
            ProviderKind::Mock,
        ] {
            let json_val = serde_json::to_value(kind).unwrap();
            assert_eq!(json_val, serde_json::json!(kind.as_str()));
            let parsed: ProviderKind = serde_json::from_value(json_val).unwrap();
            assert_eq!(parsed, kind);
        }
    }

    #[test]
    fn cli_defaults_and_precedence() {
        let args = CliArgs::try_parse_from(["clinical-os"]).expect("default args parse");
        assert_eq!(args.max_tokens, 8192);
        assert_eq!(args.provider, None);
        assert_eq!(args.model, None);
        assert_eq!(args.context_window, None);
        let unconfigured_cfg = AppConfig::from_cli_with_key_lookup(args, |_| None);
        assert_eq!(unconfigured_cfg.port, 3000);
        assert_eq!(unconfigured_cfg.config_source, ConfigSource::Unconfigured);
        assert_eq!(unconfigured_cfg.validate().unwrap_err(), ConfigError::NotConfigured);

        let mock_cfg = AppConfig::from_cli_with_key_lookup(
            CliArgs::try_parse_from(["clinical-os", "--provider", "mock"])
                .expect("explicit mock args parse"),
            |_| None,
        );
        assert_eq!(mock_cfg.provider, ProviderKind::Mock);
        assert_eq!(mock_cfg.config_source, ConfigSource::Explicit);
        assert_eq!(mock_cfg.model, "mock");
        assert_eq!(mock_cfg.context_window_tokens, None);

        let resp_cfg = AppConfig::from_cli_with_key_lookup(
            CliArgs::try_parse_from(["clinical-os", "--provider", "openai-responses"])
                .expect("responses args parse"),
            |_| None,
        );
        assert_eq!(resp_cfg.base_url, "https://api.openai.com/v1");
        assert_eq!(resp_cfg.api_key_env, "OPENAI_API_KEY");
        assert_eq!(resp_cfg.model, "");

        let ant_args = CliArgs::try_parse_from([
            "clinical-os",
            "--provider",
            "anthropic-messages",
            "--max-tokens",
            "4096",
        ])
        .expect("anthropic args parse");
        assert_eq!(ant_args.max_tokens, 4096);
        let ant_cfg = AppConfig::from_cli_with_key_lookup(ant_args, |_| None);
        assert_eq!(ant_cfg.base_url, "https://api.anthropic.com/v1");
        assert_eq!(ant_cfg.api_key_env, "ANTHROPIC_API_KEY");

        let custom = CliArgs::try_parse_from([
            "clinical-os",
            "--port",
            "4100",
            "--provider",
            "openai-chat",
            "--base-url",
            "http://127.0.0.1:9000/v1",
            "--model",
            "qwen4-35b-a3b-compact",
            "--api-key-env",
            "CUSTOM_KEY",
            "--idle-timeout-secs",
            "45",
        ])
        .expect("custom args parse");
        let custom_cfg = AppConfig::from_cli_with_key_lookup(custom, |_| None);
        assert_eq!(custom_cfg.port, 4100);
        assert_eq!(custom_cfg.provider, ProviderKind::OpenAiChat);
        assert_eq!(custom_cfg.base_url, "http://127.0.0.1:9000/v1");
        assert_eq!(custom_cfg.model, "qwen4-35b-a3b-compact");
        assert_eq!(custom_cfg.api_key_env, "CUSTOM_KEY");
        assert_eq!(custom_cfg.idle_timeout, Duration::from_secs(45));
    }

    #[test]
    fn dotenv_is_parsed_from_std_only_with_dotenvy_and_never_touches_process_env() {
        let path = unique_temp_path("dotenvy");
        std::fs::write(
            &path,
            "\u{feff}BOM_KEY = \"sk-bom-123\"\n# DeepSeek key\nDEEPSEEK_API_KEY = \"sk-quoted-123\"\nSINGLE='sk-single'\nexport CLINICAL_OS_DOTENV_READONLY_PROBE=sk-exp\nEMPTY=\n",
        )
        .expect("write temp .env");
        for (key, expected) in [("DEEPSEEK_API_KEY", "sk-quoted-123"), ("SINGLE", "sk-single")] {
            assert_eq!(
                resolve_api_key_with_dotenv_path(key, &path, |_| None),
                Some(expected.to_string())
            );
        }
        assert_eq!(
            resolve_api_key_with_dotenv_path("BOM_KEY", &path, |_| None),
            Some("sk-bom-123".to_string())
        );
        assert!(std::env::var_os("CLINICAL_OS_DOTENV_READONLY_PROBE").is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn resolve_api_key_prefers_process_env_over_dotenv_fallback() {
        let dotenv_path = unique_temp_path("fallback");
        std::fs::write(&dotenv_path, "DEEPSEEK_API_KEY=\"sk-from-dotenv\"\nEMPTY_KEY=\"  \"\n")
            .expect("write temp .env");

        // Process env wins when set and non-empty.
        assert_eq!(
            resolve_api_key_with_dotenv_path("DEEPSEEK_API_KEY", &dotenv_path, |_| {
                Some("sk-from-env".to_string())
            }),
            Some("sk-from-env".to_string())
        );

        // Falls back to .env when process env is missing or whitespace.
        assert_eq!(
            resolve_api_key_with_dotenv_path("DEEPSEEK_API_KEY", &dotenv_path, |_| None),
            Some("sk-from-dotenv".to_string())
        );
        assert_eq!(
            resolve_api_key_with_dotenv_path("DEEPSEEK_API_KEY", &dotenv_path, |_| {
                Some("   ".to_string())
            }),
            Some("sk-from-dotenv".to_string())
        );

        // Empty value in .env resolves to None.
        assert_eq!(
            resolve_api_key_with_dotenv_path("EMPTY_KEY", &dotenv_path, |_| None),
            None
        );
        assert_eq!(
            resolve_api_key_with_dotenv_path("MISSING_KEY", &dotenv_path, |_| None),
            None
        );
        assert_eq!(
            resolve_api_key_with_dotenv_path("  ", &dotenv_path, |_| Some("secret".into())),
            None
        );

        let _ = std::fs::remove_file(&dotenv_path);
    }

    #[test]
    fn validate_enforces_api_key_for_remote_openai_chat_only() {
        let mut cfg = AppConfig {
            port: 3000,
            provider: ProviderKind::OpenAiChat,
            base_url: "https://api.deepseek.com/v1".to_string(),
            model: "deepseek-flash".to_string(),
            api_key_env: "DEEPSEEK_API_KEY".to_string(),
            api_key: None,
            idle_timeout: Duration::from_secs(120),
            ..AppConfig::default()
        };

        let err = cfg.validate().unwrap_err();
        assert_eq!(
            err,
            ConfigError::MissingApiKey {
                provider: ProviderKind::OpenAiChat,
                base_url: "https://api.deepseek.com/v1".to_string(),
                api_key_env: "DEEPSEEK_API_KEY".to_string(),
            }
        );

        // Non-empty API key passes for remote endpoint.
        cfg.api_key = Some("sk-remote".to_string());
        assert!(cfg.validate().is_ok());

        // Loopback endpoint allows missing API key (Strata compatibility).
        cfg.base_url = "http://127.0.0.1:8080/v1".to_string();
        cfg.api_key = None;
        assert!(cfg.validate().is_ok());

        // Remote OpenAiResponses and AnthropicMessages also require API key.
        cfg.provider = ProviderKind::OpenAiResponses;
        cfg.base_url = "https://api.openai.com/v1".to_string();
        cfg.api_key_env = "OPENAI_API_KEY".to_string();
        cfg.api_key = None;
        assert_eq!(
            cfg.validate().unwrap_err(),
            ConfigError::MissingApiKey {
                provider: ProviderKind::OpenAiResponses,
                base_url: "https://api.openai.com/v1".to_string(),
                api_key_env: "OPENAI_API_KEY".to_string(),
            }
        );

        cfg.provider = ProviderKind::AnthropicMessages;
        cfg.base_url = "https://api.anthropic.com/v1".to_string();
        cfg.api_key_env = "ANTHROPIC_API_KEY".to_string();
        assert_eq!(
            cfg.validate().unwrap_err(),
            ConfigError::MissingApiKey {
                provider: ProviderKind::AnthropicMessages,
                base_url: "https://api.anthropic.com/v1".to_string(),
                api_key_env: "ANTHROPIC_API_KEY".to_string(),
            }
        );

        // Mock provider ignores missing API key even with default remote base_url.
        cfg.provider = ProviderKind::Mock;
        cfg.base_url = "https://api.deepseek.com/v1".to_string();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn loopback_urls_return_true() {
        for url in [
            "http://127.0.0.1:8080/v1",
            "https://127.0.0.1/v1",
            "http://127.0.0.1",
            "http://127.0.0.2:8080/v1",
            "http://localhost:8080/v1",
            "https://localhost/v1",
            "HTTP://LOCALHOST:3000/api",
            "http://[::1]:8080/v1",
            "https://[::1]/v1",
            "http://[::1]",
            "http://user:pass@localhost:8080/v1",
            "http://127.0.0.1?query=1",
            "http://localhost#frag",
        ] {
            assert!(is_loopback_url(url), "expected loopback for {url:?}");
        }
        for url in ["https://api.openai.com/v1", "https://api.deepseek.com/v1", ""] {
            assert!(!is_loopback_url(url), "expected non-loopback for {url:?}");
        }
    }

    #[test]
    fn clinician_instructions_and_context_window_defaults_and_loading() {
        let def = AppConfig::default();
        assert_eq!(def.context_window_tokens, None);
        assert!(def.resolve_instructions_path().is_none());
        assert!(def.load_clinician_instructions_once().is_none());

        let tmp = unique_temp_path("clinician_md");
        std::fs::create_dir_all(&tmp).unwrap();
        let data_clinician = tmp.join("CLINICIAN.md");
        std::fs::write(&data_clinician, "  偏好正文  ").unwrap();

        let cfg = AppConfig {
            data_dir: Some(tmp.clone()),
            ..AppConfig::default()
        };
        assert_eq!(cfg.resolve_instructions_path(), Some(data_clinician));
        assert_eq!(
            cfg.load_clinician_instructions_once().as_deref(),
            Some("偏好正文")
        );

        // Explicit --instructions overrides <data_dir>/CLINICIAN.md; missing file -> None silently.
        let explicit_missing = tmp.join("custom.md");
        let cfg_override = AppConfig {
            data_dir: Some(tmp.clone()),
            instructions: Some(explicit_missing.clone()),
            ..AppConfig::default()
        };
        assert_eq!(cfg_override.resolve_instructions_path(), Some(explicit_missing));
        assert!(cfg_override.load_clinician_instructions_once().is_none());

        assert_eq!(cfg.effective_plugins_dir(), Some(tmp.join("plugins")));
        let custom_plugins = tmp.join("custom-plugins");
        let cfg_plugins = AppConfig {
            data_dir: Some(tmp.clone()),
            plugins_dir: Some(custom_plugins.clone()),
            ..AppConfig::default()
        };
        assert_eq!(cfg_plugins.effective_plugins_dir(), Some(custom_plugins));

        let default_dir = AppConfig::resolve_default_data_dir();
        assert!(
            default_dir.ends_with(".clinical-os") || default_dir.ends_with("Clinical-OS"),
            "unexpected default dir: {default_dir:?}"
        );
        let explicit_dir = tmp.join("explicit-data");
        assert_eq!(
            AppConfig::resolve_effective_data_dir(Some(explicit_dir.clone())),
            explicit_dir
        );
        assert_eq!(AppConfig::resolve_effective_data_dir(None), default_dir);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn saved_config_migrates_legacy_provider_config_and_removes_old_file() {
        let tmp = unique_temp_path("migrate_cfg");
        std::fs::create_dir_all(&tmp).unwrap();
        let legacy_path = tmp.join("provider_config.json");
        std::fs::write(
            &legacy_path,
            r#"{
  "provider": "openai-chat",
  "base_url": "https://api.deepseek.com/v1",
  "model": "deepseek-flash",
  "api_key_env": "DEEPSEEK_API_KEY",
  "context_window_tokens": 1048576,
  "max_tokens": 8192,
  "auto_compact_percent": 75,
  "input_modalities": ["text", "image"]
}"#,
        )
        .unwrap();

        let loaded = SavedConfig::load(&tmp).unwrap().expect("migrated config");
        assert_eq!(loaded.provider, ProviderKind::OpenAiChat);
        assert_eq!(loaded.context_window_tokens, Some(1_048_576));
        assert_eq!(loaded.auto_compact_percent, 75);
        assert!(loaded.sources.is_empty());
        assert!(SavedConfig::path(&tmp).is_file(), "config.json must exist");
        assert!(!legacy_path.exists(), "legacy provider_config.json must be removed");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_api_key_chain_checks_cwd_and_data_dir_dotenv_and_auto_detects_priority() {
        let tmp = unique_temp_path("key_chain");
        let cwd_env = tmp.join("cwd.env");
        let data_env = tmp.join("data.env");
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(&cwd_env, "OPENAI_API_KEY=\"sk-cwd-openai\"\n").unwrap();
        std::fs::write(&data_env, "DEEPSEEK_API_KEY=\"sk-data-ds\"\nOPENAI_API_KEY=\"sk-data-openai\"\n").unwrap();

        let paths = vec![cwd_env.clone(), data_env.clone()];
        assert_eq!(
            resolve_api_key_with_dotenv_paths("OPENAI_API_KEY", &paths, |_| None),
            Some("sk-cwd-openai".to_string())
        );
        assert_eq!(
            resolve_api_key_with_dotenv_paths("DEEPSEEK_API_KEY", &paths, |_| None),
            Some("sk-data-ds".to_string())
        );

        // Priority 3: DeepSeek -> Anthropic -> OpenAI
        let matches = CliArgs::command().get_matches_from(["clinical-os"]);
        let args = CliArgs::from_arg_matches(&matches).unwrap();
        let ds_cfg = AppConfig::merge_cli_and_saved_config_with_lookup(
            args.clone(),
            &matches,
            None,
            |k| (k == "DEEPSEEK_API_KEY").then(|| "sk-ds".to_string()),
        );
        assert_eq!(ds_cfg.config_source, ConfigSource::AutoDetectedEnv);
        assert_eq!(ds_cfg.provider, ProviderKind::OpenAiChat);
        assert_eq!(ds_cfg.model, "deepseek-flash");

        let ant_cfg = AppConfig::merge_cli_and_saved_config_with_lookup(
            args.clone(),
            &matches,
            None,
            |k| (k == "ANTHROPIC_API_KEY").then(|| "sk-ant".to_string()),
        );
        assert_eq!(ant_cfg.config_source, ConfigSource::AutoDetectedEnv);
        assert_eq!(ant_cfg.provider, ProviderKind::AnthropicMessages);
        assert_eq!(ant_cfg.model, "");

        let oai_cfg = AppConfig::merge_cli_and_saved_config_with_lookup(
            args,
            &matches,
            None,
            |k| (k == "OPENAI_API_KEY").then(|| "sk-oai".to_string()),
        );
        assert_eq!(oai_cfg.config_source, ConfigSource::AutoDetectedEnv);
        assert_eq!(oai_cfg.provider, ProviderKind::OpenAiResponses);
        assert_eq!(oai_cfg.model, "");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn unconfigured_source_mount_persists_without_locking_next_startup() {
        let tmp = unique_temp_path("unconfigured_source_mount");
        let data_dir = tmp.join("data");
        let book_dir = tmp.join("针灸学");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&book_dir).unwrap();

        let matches = CliArgs::command().get_matches_from([
            "clinical-os",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ]);
        let args = CliArgs::from_arg_matches(&matches).unwrap();
        let initial_cfg =
            AppConfig::merge_cli_and_saved_config_with_lookup(args.clone(), &matches, None, |_| {
                None
            });
        assert_eq!(initial_cfg.config_source, ConfigSource::Unconfigured);

        let engine = crate::engine::ClinicalEngine::new(
            initial_cfg,
            std::sync::Arc::new(crate::provider::mock::MockProvider::new()),
        );
        let mounted = engine.add_source_mount(&book_dir, None).unwrap();
        assert_eq!(mounted.alias, "针灸学");

        // Reloading config.json without any env keys keeps Unconfigured and passes structural check.
        let reloaded_saved = SavedConfig::load(&data_dir).unwrap().expect("config.json");
        assert!(!reloaded_saved.has_model_config());
        let next_unconfigured = AppConfig::merge_cli_and_saved_config_with_lookup(
            args.clone(),
            &matches,
            Some(reloaded_saved.clone()),
            |_| None,
        );
        next_unconfigured
            .validate_structural()
            .expect("unconfigured + mounted sources must not lock up startup");
        assert_eq!(next_unconfigured.config_source, ConfigSource::Unconfigured);
        assert_eq!(next_unconfigured.source_mounts.len(), 1);
        assert!(next_unconfigured.source_mounts.contains_key("针灸学"));

        // Reloading with an auto-detected env key preserves AutoDetectedEnv and keeps sources.
        let next_auto = AppConfig::merge_cli_and_saved_config_with_lookup(
            args,
            &matches,
            Some(reloaded_saved),
            |k| (k == "OPENAI_API_KEY").then(|| "sk-oai".to_string()),
        );
        next_auto
            .validate_structural()
            .expect("auto-detected env + mounted sources must validate cleanly");
        assert_eq!(next_auto.config_source, ConfigSource::AutoDetectedEnv);
        assert_eq!(next_auto.provider, ProviderKind::OpenAiResponses);
        assert_eq!(next_auto.source_mounts.len(), 1);
        assert!(next_auto.source_mounts.contains_key("针灸学"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn reasoning_effort_serde_wire_values_and_saved_config_compat() {
        assert_eq!(ReasoningEffort::Off.as_str(), "off");
        assert_eq!(ReasoningEffort::Off.openai_wire_value(), "none");
        assert_eq!(ReasoningEffort::Low.as_str(), "low");
        assert_eq!(ReasoningEffort::Low.openai_wire_value(), "low");
        assert_eq!(ReasoningEffort::Medium.as_str(), "medium");
        assert_eq!(ReasoningEffort::Medium.openai_wire_value(), "medium");
        assert_eq!(ReasoningEffort::High.as_str(), "high");
        assert_eq!(ReasoningEffort::High.openai_wire_value(), "high");

        assert_eq!(serde_json::to_string(&ReasoningEffort::Off).unwrap(), r#""off""#);
        assert_eq!(
            serde_json::from_str::<ReasoningEffort>(r#""high""#).unwrap(),
            ReasoningEffort::High
        );
        assert_eq!("medium".parse::<ReasoningEffort>().unwrap(), ReasoningEffort::Medium);
        assert_eq!("OFF".parse::<ReasoningEffort>().unwrap(), ReasoningEffort::Off);
        assert!("invalid".parse::<ReasoningEffort>().is_err());

        // Legacy config.json without `reasoning_effort` must deserialize cleanly as None.
        let legacy: SavedConfig = serde_json::from_str(
            r#"{
  "provider": "openai-responses",
  "base_url": "https://api.openai.com/v1",
  "model": "o3",
  "api_key_env": "OPENAI_API_KEY"
}"#,
        )
        .unwrap();
        assert_eq!(legacy.reasoning_effort, None);
        let serialized_none = serde_json::to_value(&legacy).unwrap();
        assert!(serialized_none.get("reasoning_effort").is_none());

        // Persistence round-trip via SavedConfig -> config.json -> SavedConfig -> AppConfig.
        let tmp = unique_temp_path("reasoning_effort_roundtrip");
        std::fs::create_dir_all(&tmp).unwrap();
        let cfg = AppConfig {
            provider: ProviderKind::OpenAiResponses,
            base_url: "https://api.openai.com/v1".to_string(),
            model: "o3".to_string(),
            api_key_env: "OPENAI_API_KEY".to_string(),
            reasoning_effort: Some(ReasoningEffort::High),
            ..AppConfig::default()
        };
        let saved = SavedConfig::from_app_config(&cfg);
        assert_eq!(saved.reasoning_effort, Some(ReasoningEffort::High));
        saved.save(&tmp).unwrap();
        let raw = std::fs::read_to_string(SavedConfig::path(&tmp)).unwrap();
        let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(val["reasoning_effort"], "high");

        let reloaded = SavedConfig::load(&tmp).unwrap().expect("config.json");
        assert_eq!(reloaded.reasoning_effort, Some(ReasoningEffort::High));
        let mut applied = AppConfig::default();
        applied.apply_saved_config_with_lookup(reloaded, |_| None);
        assert_eq!(applied.reasoning_effort, Some(ReasoningEffort::High));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn provider_profile_id_validation() {
        assert!(is_valid_provider_profile_id("a"));
        assert!(is_valid_provider_profile_id("deepseek-main_01"));
        assert!(is_valid_provider_profile_id(&"x".repeat(64)));

        assert!(!is_valid_provider_profile_id(""));
        assert!(!is_valid_provider_profile_id(&"x".repeat(65)));
        assert!(!is_valid_provider_profile_id("bad.id"));
        assert!(!is_valid_provider_profile_id("bad id"));
        assert!(!is_valid_provider_profile_id("bad/id"));
        assert!(!is_valid_provider_profile_id("模型"));
    }

    #[test]
    fn provider_profiles_backward_compat_debug_redaction_and_cli_merge() {
        // 1. Old config.json without provider_profiles / active_provider_profile loads cleanly.
        let legacy: SavedConfig = serde_json::from_str(
            r#"{
  "provider": "openai-chat",
  "base_url": "https://api.deepseek.com/v1",
  "model": "deepseek-chat",
  "api_key_env": "DEEPSEEK_API_KEY"
}"#,
        )
        .unwrap();
        assert!(legacy.provider_profiles.is_empty());
        assert_eq!(legacy.active_provider_profile, None);
        let serialized_legacy = serde_json::to_value(&legacy).unwrap();
        assert!(serialized_legacy.get("provider_profiles").is_none());
        assert!(serialized_legacy.get("active_provider_profile").is_none());

        // 2. Debug output redacts api_key_override in SavedProviderProfile, SavedConfig, and AppConfig.
        let secret = "sk-super-secret-profile-key-999";
        let profile = SavedProviderProfile {
            name: "DeepSeek".to_string(),
            provider: ProviderKind::OpenAiChat,
            base_url: "https://api.deepseek.com/v1".to_string(),
            model: "deepseek-chat".to_string(),
            model_display_name: Some("DeepSeek Chat".to_string()),
            api_key_env: "DEEPSEEK_API_KEY".to_string(),
            api_key_override: Some(secret.to_string()),
            context_window_tokens: Some(131072),
            max_tokens: 8192,
            auto_compact_percent: 80,
            input_modalities: vec!["text".to_string()],
            reasoning_effort: Some(ReasoningEffort::Medium),
        };
        assert!(!format!("{profile:?}").contains(secret));
        assert!(format!("{profile:?}").contains("[REDACTED]"));

        let mut profiles = BTreeMap::new();
        profiles.insert("deepseek-main".to_string(), profile);

        // 3. Dangling active_provider_profile is safely treated as None.
        let dangling_cfg = AppConfig {
            provider: ProviderKind::OpenAiChat,
            base_url: "https://api.deepseek.com/v1".to_string(),
            model: "deepseek-chat".to_string(),
            provider_profiles: profiles.clone(),
            active_provider_profile: Some("does-not-exist".to_string()),
            ..AppConfig::default()
        };
        assert_eq!(dangling_cfg.effective_active_provider_profile(), None);
        let saved_dangling = SavedConfig::from_app_config(&dangling_cfg);
        assert_eq!(saved_dangling.active_provider_profile, None);
        assert!(!format!("{saved_dangling:?}").contains(secret));
        assert!(!format!("{dangling_cfg:?}").contains(secret));

        let mut applied_dangling = AppConfig::default();
        applied_dangling.apply_saved_config_with_lookup(
            SavedConfig {
                active_provider_profile: Some("missing".to_string()),
                ..saved_dangling.clone()
            },
            |_| None,
        );
        assert_eq!(applied_dangling.active_provider_profile, None);
        assert!(applied_dangling.provider_profiles.contains_key("deepseek-main"));

        // 4. CLI merge behavior:
        //    a) no override keeps provider_profiles and active_provider_profile
        let saved_active = SavedConfig {
            active_provider_profile: Some("deepseek-main".to_string()),
            ..saved_dangling.clone()
        };
        let matches_plain = CliArgs::command()
            .try_get_matches_from(["clinical-os"])
            .unwrap();
        let args_plain = CliArgs::from_arg_matches(&matches_plain).unwrap();
        let merged_plain = AppConfig::merge_cli_and_saved_config_with_lookup(
            args_plain,
            &matches_plain,
            Some(saved_active.clone()),
            |_| None,
        );
        assert_eq!(
            merged_plain.effective_active_provider_profile(),
            Some("deepseek-main")
        );

        //    b) explicit --provider preserves provider_profiles, clears active_provider_profile
        let matches_prov = CliArgs::command()
            .try_get_matches_from(["clinical-os", "--provider", "mock"])
            .unwrap();
        let args_prov = CliArgs::from_arg_matches(&matches_prov).unwrap();
        let merged_prov = AppConfig::merge_cli_and_saved_config_with_lookup(
            args_prov,
            &matches_prov,
            Some(saved_active.clone()),
            |_| None,
        );
        assert_eq!(merged_prov.active_provider_profile, None);
        assert!(merged_prov.provider_profiles.contains_key("deepseek-main"));

        //    c) explicit --model / --base-url / --api-key-env preserves profiles & unbinds active
        for argv in [
            vec!["clinical-os", "--model", "override-model"],
            vec!["clinical-os", "--base-url", "http://127.0.0.1:9999/v1"],
            vec!["clinical-os", "--api-key-env", "OTHER_API_KEY"],
        ] {
            let m = CliArgs::command().try_get_matches_from(argv).unwrap();
            let a = CliArgs::from_arg_matches(&m).unwrap();
            let merged = AppConfig::merge_cli_and_saved_config_with_lookup(
                a,
                &m,
                Some(saved_active.clone()),
                |_| None,
            );
            assert_eq!(merged.active_provider_profile, None);
            assert!(merged.provider_profiles.contains_key("deepseek-main"));
        }

        // 5. Manually authored provider_profiles entry missing `name` deserializes safely.
        let missing_name: SavedConfig = serde_json::from_str(
            r#"{
  "provider": "mock",
  "provider_profiles": {
    "hand-edited": {
      "provider": "openai-chat",
      "base_url": "https://api.deepseek.com/v1",
      "model": "deepseek-chat"
    }
  }
}"#,
        )
        .unwrap();
        assert_eq!(missing_name.provider_profiles["hand-edited"].name, "");
    }
}
