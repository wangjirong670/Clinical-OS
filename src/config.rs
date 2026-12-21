use std::env;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand, ValueEnum};
use luoyin_daemon::{
    CliProviderKind, CliReasoningEffort, DEFAULT_DAEMON_HOST, DEFAULT_DAEMON_PORT, DaemonConfig,
    DaemonProviderSpec,
};
use luoyin_runtime::{AgentConfig, ProviderConfig, ProviderKind, ReasoningEffort};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::distro::apply_clinical_defaults;

/// Clinical-OS home directory name (`~/.clinical-os/`).
pub const CLINICAL_HOME_DIR_NAME: &str = ".clinical-os";
pub const CLINICAL_CONFIG_FILENAME: &str = "config.json";

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("无效的 CLI 参数: {0}")]
    InvalidArgs(String),

    #[error("读取配置文件失败 ({path}): {source}")]
    ReadConfig {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("解析配置文件失败 ({path}): {source}")]
    ParseConfig {
        path: String,
        #[source]
        source: serde_json::Error,
    },

    #[error("写入配置文件失败 ({path}): {source}")]
    WriteConfig {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("无效的 Provider 配置: {0}")]
    InvalidProvider(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Text,
    Json,
    #[value(name = "stream-json")]
    StreamJson,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ColorMode {
    Auto,
    Always,
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigSource {
    Cli,
    ConfigFile,
    Env,
    Default,
}

#[derive(Debug, Subcommand)]
pub enum CliCommand {
    /// Start the headless HTTP/SSE JSON API backend (supports `--port 0`).
    Serve,
    /// Run the five-section read-only clinical environment diagnostics.
    Doctor,
    /// Inspect discovered `.mcp.json` servers and tools without starting a chat turn.
    Mcp,
    /// View dual timelines (`Occurred-At` event time vs `Confirmed-At` posting time) of a case ledger.
    Timeline {
        #[arg(long = "case", alias = "ledger")]
        ledger: String,
    },
    /// Export `refs/heads/main` of a case ledger as deterministic Markdown.
    Export {
        #[arg(long = "case", alias = "ledger")]
        ledger: String,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Manage clinical case ledgers (`list`, `new`, `show`).
    #[command(alias = "ledger")]
    Case {
        #[command(subcommand)]
        action: CaseCommand,
    },
    /// Manage Ring 3 working branches (`list`, `new`, `delete`, `files`, `diff`).
    Branch {
        #[command(subcommand)]
        action: BranchCommand,
    },
    /// Dry-run in-memory merge preview and deterministic verification on a working branch.
    Review {
        #[arg(long = "case", alias = "ledger")]
        ledger: String,
        #[arg(long)]
        branch: String,
        #[arg(long, default_value_t = false)]
        no_verify: bool,
    },
    /// Ring 0 human confirm-and-record merge onto `refs/heads/main` via `MainGate`.
    Merge {
        #[arg(long = "case", alias = "ledger")]
        ledger: String,
        #[arg(long)]
        branch: String,
        /// Posting kind (`entry`, `estimate-change`, or `correction`).
        #[arg(long, default_value = "entry")]
        kind: String,
        /// Business occurrence timestamp (RFC 3339 / ISO-8601).
        #[arg(long)]
        occurred_at: String,
        /// Commit subject line.
        #[arg(long)]
        subject: String,
        /// Optional multi-line body (mandatory for `correction` under ClinicalGatePolicy).
        #[arg(long)]
        body: Option<String>,
        /// Target main-chain commit OID when `--kind correction`.
        #[arg(long)]
        corrects_commit: Option<String>,
        /// Optional `X-Clinical-Encounter` value (`outpatient|follow-up|inpatient|emergency|consultation`).
        #[arg(long)]
        encounter: Option<String>,
        /// Human confirmer identifier (defaults to current OS username).
        #[arg(long)]
        confirmed_by: Option<String>,
        /// Optional extra `X-<Distro>-<Key>=<Value>` trailer (repeatable).
        #[arg(long = "trailer")]
        trailers: Vec<String>,
        /// Explicitly acknowledge non-empty `UNVERIFIED` yellow-light findings.
        #[arg(long, default_value_t = false)]
        ack_unverified: bool,
        /// Keep the working branch after merging into `main`.
        #[arg(long, default_value_t = false)]
        keep_branch: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum CaseCommand {
    /// List all case ledgers under `<data_dir>/ledgers/`.
    List,
    /// Create a new clinical case ledger (and optionally an initial working branch).
    #[command(alias = "create")]
    New {
        name: String,
        branch: Option<String>,
    },
    /// Show ledger details, working branches, and main-chain history.
    Show {
        #[arg(value_name = "LEDGER_ID")]
        ledger_id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum BranchCommand {
    /// List working branches of a case ledger.
    List {
        #[arg(long = "case", alias = "ledger")]
        ledger: String,
    },
    /// Create a new Ring 3 working branch.
    #[command(alias = "create")]
    New {
        #[arg(long = "case", alias = "ledger")]
        ledger: String,
        name: String,
    },
    /// Delete a non-`main` working branch.
    #[command(alias = "del")]
    Delete {
        #[arg(long = "case", alias = "ledger")]
        ledger: String,
        name: String,
    },
    /// List files on a branch (or read-only `main`).
    Files {
        #[arg(long = "case", alias = "ledger")]
        ledger: String,
        #[arg(long, default_value = "main")]
        branch: String,
    },
    /// Show structured diff of a working branch against `main`.
    Diff {
        #[arg(long = "case", alias = "ledger")]
        ledger: String,
        #[arg(long)]
        branch: String,
    },
}

#[derive(Debug, Parser)]
#[command(
    name = "clinical-os",
    version,
    about = "Clinical-OS v1.0 — Reference clinical distribution built on the LuoYin kernel"
)]
pub struct CliArgs {
    /// Loopback bind host for `serve` (default: 127.0.0.1).
    #[arg(long, env = "CLINICAL_OS_HOST", global = true)]
    pub host: Option<String>,

    /// TCP port for `serve` (`0` allocates an ephemeral OS port).
    #[arg(long, env = "CLINICAL_OS_PORT", global = true)]
    pub port: Option<u16>,

    /// Out-of-repo data directory storing ledgers/, transcripts/, attachments/, plugins/, CLINICIAN.md.
    #[arg(long, env = "CLINICAL_OS_DATA_DIR", global = true)]
    pub data_dir: Option<PathBuf>,

    /// Primary read-only verifiable source directory.
    #[arg(long, env = "CLINICAL_OS_SOURCE_DIR", global = true)]
    pub source_dir: Option<PathBuf>,

    /// LLM wire protocol (`mock`, `openai-chat`, `openai-responses`, `anthropic-messages`).
    #[arg(long, value_enum, global = true)]
    pub provider: Option<CliProviderKind>,

    /// Upstream model identifier.
    #[arg(long, global = true)]
    pub model: Option<String>,

    /// Upstream API base URL.
    #[arg(long, global = true)]
    pub base_url: Option<String>,

    /// Upstream API key.
    #[arg(long, global = true)]
    pub api_key: Option<String>,

    /// Optional max output tokens per completion.
    #[arg(long, global = true)]
    pub max_tokens: Option<u32>,

    /// Optional reasoning effort (`low`, `medium`, `high`).
    #[arg(long, value_enum, global = true)]
    pub reasoning_effort: Option<CliReasoningEffort>,

    /// Bind a case ledger (full UUID or unique 8-char prefix) for REPL or `-p`.
    #[arg(long = "case", alias = "ledger", global = true)]
    pub ledger: Option<String>,

    /// Bind a Ring 3 working branch for REPL or `-p`.
    #[arg(long, global = true)]
    pub branch: Option<String>,

    /// Resume or pin an explicit session ID.
    #[arg(long, global = true)]
    pub session: Option<String>,

    /// Headless single-turn prompt execution (`-p "..."` or `-p -` for stdin).
    #[arg(short = 'p', long = "prompt", global = true)]
    pub prompt: Option<String>,

    /// Output format for headless `-p` mode (`text`, `json`, `stream-json`).
    #[arg(long, value_enum, default_value_t = OutputFormat::Text, global = true)]
    pub output_format: OutputFormat,

    /// Emit machine-readable JSON for atomic subcommands.
    #[arg(long, global = true, default_value_t = false)]
    pub json: bool,

    /// Disable runtime tools for headless `-p` turn.
    #[arg(long, global = true, default_value_t = false)]
    pub no_tools: bool,

    /// Terminal ANSI color policy.
    #[arg(long, value_enum, default_value_t = ColorMode::Auto, global = true)]
    pub color: ColorMode,

    #[command(subcommand)]
    pub command: Option<CliCommand>,
}

/// Persisted lightweight clinical CLI defaults under `~/.clinical-os/config.json`.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct SavedCliConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Resolved startup configuration for Clinical-OS v1.0.
#[derive(Clone)]
pub struct AppConfig {
    pub host: String,
    pub port: u16,
    pub data_dir: Option<PathBuf>,
    pub source_dir: Option<PathBuf>,
    pub provider: ProviderKind,
    pub model: String,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub max_tokens: Option<u32>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub config_source: ConfigSource,
    pub color: ColorMode,
}

impl fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("data_dir", &self.data_dir)
            .field("source_dir", &self.source_dir)
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field(
                "api_key",
                &self
                    .api_key
                    .as_deref()
                    .filter(|k| !k.trim().is_empty())
                    .map(|_| "[REDACTED]"),
            )
            .field("max_tokens", &self.max_tokens)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("config_source", &self.config_source)
            .finish()
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            host: DEFAULT_DAEMON_HOST.to_string(),
            port: DEFAULT_DAEMON_PORT,
            data_dir: None,
            source_dir: None,
            provider: ProviderKind::Mock,
            model: "mock".to_string(),
            base_url: None,
            api_key: None,
            max_tokens: None,
            reasoning_effort: None,
            config_source: ConfigSource::Default,
            color: ColorMode::Auto,
        }
    }
}

pub fn clinical_home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .map(|h| h.join(CLINICAL_HOME_DIR_NAME))
}

pub fn default_config_file_path() -> Option<PathBuf> {
    clinical_home_dir().map(|d| d.join(CLINICAL_CONFIG_FILENAME))
}

pub fn load_saved_config(path: &Path) -> Result<Option<SavedCliConfig>, ConfigError> {
    if !path.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path).map_err(|source| ConfigError::ReadConfig {
        path: path.display().to_string(),
        source,
    })?;
    let parsed = serde_json::from_str(&raw).map_err(|source| ConfigError::ParseConfig {
        path: path.display().to_string(),
        source,
    })?;
    Ok(Some(parsed))
}

pub fn save_cli_config(path: &Path, cfg: &SavedCliConfig) -> Result<(), ConfigError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| ConfigError::WriteConfig {
            path: path.display().to_string(),
            source,
        })?;
    }
    let body = serde_json::to_string_pretty(cfg).map_err(|source| ConfigError::ParseConfig {
        path: path.display().to_string(),
        source,
    })?;
    fs::write(path, body).map_err(|source| ConfigError::WriteConfig {
        path: path.display().to_string(),
        source,
    })
}

pub fn provider_kind_label(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Mock => "mock",
        ProviderKind::OpenAiChat => "openai-chat",
        ProviderKind::OpenAiResponses => "openai-responses",
        ProviderKind::AnthropicMessages => "anthropic-messages",
    }
}

pub fn cli_provider_to_kind(kind: CliProviderKind) -> ProviderKind {
    match kind {
        CliProviderKind::Mock => ProviderKind::Mock,
        CliProviderKind::OpenAiChat => ProviderKind::OpenAiChat,
        CliProviderKind::OpenAiResponses => ProviderKind::OpenAiResponses,
        CliProviderKind::AnthropicMessages => ProviderKind::AnthropicMessages,
    }
}

pub fn default_base_url_for_provider(kind: ProviderKind) -> Option<&'static str> {
    match kind {
        ProviderKind::Mock => None,
        ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses => {
            Some("https://api.openai.com/v1")
        }
        ProviderKind::AnthropicMessages => Some("https://api.anthropic.com"),
    }
}

pub fn default_model_for_provider(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Mock => "mock",
        ProviderKind::OpenAiChat => "gpt-4.1-mini",
        ProviderKind::OpenAiResponses => "gpt-4.1-mini",
        ProviderKind::AnthropicMessages => "claude-sonnet-4-5",
    }
}

fn non_empty_env(names: &[&str]) -> Option<String> {
    for name in names {
        if let Ok(val) = env::var(name) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

impl AppConfig {
    /// Parse CLI arguments and load `.env` + `~/.clinical-os/config.json` + environment variables.
    pub fn load_cli_startup() -> Result<(CliArgs, Self, bool), ConfigError> {
        let _ = dotenvy::dotenv();
        if let Some(home_env) = clinical_home_dir().map(|h| h.join(".env")) {
            let _ = dotenvy::from_path(home_env);
        }

        let args = CliArgs::parse();
        let port_explicit = args.port.is_some();
        let saved = match default_config_file_path() {
            Some(path) => load_saved_config(&path)?,
            None => None,
        };
        let cfg = Self::resolve(&args, saved.as_ref());
        Ok((args, cfg, port_explicit))
    }

    pub fn resolve(args: &CliArgs, saved: Option<&SavedCliConfig>) -> Self {
        let host = args
            .host
            .clone()
            .unwrap_or_else(|| DEFAULT_DAEMON_HOST.to_string());
        let port = args.port.unwrap_or(DEFAULT_DAEMON_PORT);

        let data_dir = args
            .data_dir
            .clone()
            .or_else(|| saved.and_then(|s| s.data_dir.clone()))
            .or_else(|| clinical_home_dir().map(|h| h.join("data")));
        let source_dir = args
            .source_dir
            .clone()
            .or_else(|| saved.and_then(|s| s.source_dir.clone()));

        let env_deepseek_key = non_empty_env(&["DEEPSEEK_API_KEY"]);
        let env_openai_key = non_empty_env(&["OPENAI_API_KEY", "CLINICAL_OS_API_KEY"]);
        let env_anthropic_key = non_empty_env(&["ANTHROPIC_API_KEY"]);

        let (provider, config_source) = if let Some(cli_p) = args.provider {
            (cli_provider_to_kind(cli_p), ConfigSource::Cli)
        } else if let Some(saved_p) = saved.and_then(|s| s.provider) {
            (saved_p, ConfigSource::ConfigFile)
        } else if env_deepseek_key.is_some() || env_openai_key.is_some() {
            (ProviderKind::OpenAiChat, ConfigSource::Env)
        } else if env_anthropic_key.is_some() {
            (ProviderKind::AnthropicMessages, ConfigSource::Env)
        } else {
            (ProviderKind::Mock, ConfigSource::Default)
        };

        let api_key = args
            .api_key
            .clone()
            .or_else(|| saved.and_then(|s| s.api_key.clone()))
            .or_else(|| match provider {
                ProviderKind::Mock => None,
                ProviderKind::AnthropicMessages => {
                    env_anthropic_key.or_else(|| non_empty_env(&["CLINICAL_OS_API_KEY"]))
                }
                ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses => env_openai_key
                    .or(env_deepseek_key.clone())
                    .or_else(|| non_empty_env(&["CLINICAL_OS_API_KEY"])),
            });

        let base_url = args
            .base_url
            .clone()
            .or_else(|| saved.and_then(|s| s.base_url.clone()))
            .or_else(|| match provider {
                ProviderKind::Mock => None,
                ProviderKind::AnthropicMessages => non_empty_env(&[
                    "CLINICAL_OS_BASE_URL",
                    "ANTHROPIC_BASE_URL",
                ]),
                ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses => non_empty_env(&[
                    "CLINICAL_OS_BASE_URL",
                    "OPENAI_BASE_URL",
                    "DEEPSEEK_BASE_URL",
                ])
                .or_else(|| {
                    if env_deepseek_key.is_some() && non_empty_env(&["OPENAI_API_KEY"]).is_none() {
                        Some("https://api.deepseek.com/v1".to_string())
                    } else {
                        None
                    }
                }),
            })
            .or_else(|| default_base_url_for_provider(provider).map(ToOwned::to_owned));

        let model = args
            .model
            .clone()
            .or_else(|| {
                if provider == ProviderKind::Mock {
                    None
                } else {
                    saved
                        .and_then(|s| s.model.clone())
                        .or_else(|| {
                            non_empty_env(&["CLINICAL_OS_MODEL", "OPENAI_MODEL", "DEEPSEEK_MODEL"])
                        })
                }
            })
            .unwrap_or_else(|| {
                if provider == ProviderKind::Mock {
                    "mock".to_string()
                } else if base_url
                    .as_deref()
                    .is_some_and(|u| u.contains("deepseek.com"))
                {
                    "deepseek-chat".to_string()
                } else {
                    default_model_for_provider(provider).to_string()
                }
            });

        let max_tokens = args
            .max_tokens
            .or_else(|| saved.and_then(|s| s.max_tokens));
        let reasoning_effort = args
            .reasoning_effort
            .map(ReasoningEffort::from)
            .or_else(|| saved.and_then(|s| s.reasoning_effort));

        Self {
            host,
            port,
            data_dir,
            source_dir,
            provider,
            model,
            base_url,
            api_key,
            max_tokens,
            reasoning_effort,
            config_source,
            color: args.color,
        }
    }

    /// Validate remote provider requirements before constructing an upstream HTTP client.
    pub fn validate_provider(&self) -> Result<(), ConfigError> {
        if self.provider == ProviderKind::Mock {
            return Ok(());
        }
        let base_url = self.base_url.as_deref().map(str::trim).unwrap_or("");
        if base_url.is_empty() {
            return Err(ConfigError::InvalidProvider(
                "远程 Provider 缺少 base_url".to_string(),
            ));
        }
        let is_local = base_url.contains("127.0.0.1")
            || base_url.contains("localhost")
            || base_url.contains("[::1]");
        let has_key = self
            .api_key
            .as_deref()
            .map(str::trim)
            .is_some_and(|k| !k.is_empty());
        if !has_key && !is_local {
            return Err(ConfigError::InvalidProvider(format!(
                "Provider '{}' 缺少 API Key（请设置环境变量、`.env` 或运行 `/model set`）",
                provider_kind_label(self.provider)
            )));
        }
        Ok(())
    }

    /// Convert into a LuoYin [`DaemonConfig`] with Clinical-OS defaults pre-applied.
    pub fn to_daemon_config(&self) -> DaemonConfig {
        let provider_spec = match self.provider {
            ProviderKind::Mock => DaemonProviderSpec::Mock {
                model: self.model.clone(),
            },
            kind => DaemonProviderSpec::Remote(ProviderConfig {
                kind,
                base_url: self
                    .base_url
                    .clone()
                    .or_else(|| default_base_url_for_provider(kind).map(ToOwned::to_owned))
                    .unwrap_or_default(),
                api_key: self.api_key.clone().unwrap_or_default(),
                model: self.model.clone(),
                max_tokens: self.max_tokens,
                anthropic_version: None,
            }),
        };

        let mut cfg = DaemonConfig {
            host: self.host.clone(),
            port: self.port,
            data_dir: self.data_dir.clone(),
            source_dir: self.source_dir.clone(),
            provider: provider_spec,
            agent: AgentConfig {
                reasoning_effort: self.reasoning_effort,
                ..AgentConfig::default()
            },
            ..DaemonConfig::default()
        };
        apply_clinical_defaults(&mut cfg);
        cfg
    }
}
