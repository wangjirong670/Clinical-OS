use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use futures::stream::FuturesOrdered;
use futures::StreamExt;
use serde::Serialize;
use serde_json::Value;

use crate::plugins::PluginRegistry;
use crate::source::compute_sha256_hex;
use crate::tools::{Tool, ToolAccess, ToolContext, ToolOutput};

use super::client::McpClient;
use super::config::{
    discover_mcp_configs, McpConfigDiagnostic, McpConfigSource,
};
use super::spill;

pub const MCP_TOOL_NAME_MAX_LEN: usize = 64;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct McpServerSummary {
    pub name: String,
    pub source: String,
    pub transport: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub tools: Vec<String>,
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct McpSummary {
    pub initialized: bool,
    pub servers: Vec<McpServerSummary>,
    pub diagnostics: Vec<McpConfigDiagnostic>,
}

struct McpServerRuntime {
    summary: McpServerSummary,
    client: Option<Arc<McpClient>>,
}

#[derive(Default)]
struct ManagerState {
    initialized: bool,
    servers: Vec<McpServerRuntime>,
    tools: Arc<Vec<Arc<McpProxyTool>>>,
    diagnostics: Vec<McpConfigDiagnostic>,
}

/// Thin MCP lifecycle manager: discovers `.mcp.json`, connects servers in isolation,
/// snapshots exposed tools into a stable table, and cleanly shuts down all children.
pub struct McpManager {
    data_dir: Option<PathBuf>,
    state: Mutex<ManagerState>,
    reload_lock: tokio::sync::Mutex<()>,
}

impl McpManager {
    pub fn new(data_dir: Option<PathBuf>) -> Self {
        Self {
            data_dir,
            state: Mutex::new(ManagerState::default()),
            reload_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn data_dir(&self) -> Option<&std::path::Path> {
        self.data_dir.as_deref()
    }

    pub fn is_initialized(&self) -> bool {
        self.lock_state().initialized
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ManagerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn current_tools(&self) -> Arc<Vec<Arc<McpProxyTool>>> {
        Arc::clone(&self.lock_state().tools)
    }

    pub async fn ensure_initialized(&self, plugins: &PluginRegistry) {
        let _guard = self.reload_lock.lock().await;
        if self.lock_state().initialized {
            return;
        }
        self.do_reload(plugins).await;
    }

    pub async fn reload(&self, plugins: &PluginRegistry) {
        let _guard = self.reload_lock.lock().await;
        self.do_reload(plugins).await;
    }

    async fn do_reload(&self, plugins: &PluginRegistry) {
        let old = {
            let mut guard = self.lock_state();
            std::mem::take(&mut *guard)
        };
        for srv in old.servers {
            if let Some(client) = srv.client {
                client.shutdown().await;
            }
        }

        let outcome = discover_mcp_configs(self.data_dir.as_deref(), plugins);
        let diagnostics = outcome.diagnostics.clone();
        let mut servers: Vec<McpServerRuntime> = Vec::new();
        let mut tools_by_name: BTreeMap<String, Arc<McpProxyTool>> = BTreeMap::new();

        let mut ordered = FuturesOrdered::new();
        for cfg in outcome.servers {
            let cfg = Arc::new(cfg);
            let client = Arc::new(McpClient::new(Arc::clone(&cfg)));
            ordered.push_back(async move {
                let result = client.connect().await;
                (cfg, client, result)
            });
        }
        while let Some((cfg, client, result)) = ordered.next().await {
            match result {
                Ok(mut defs) => {
                    defs.sort_by(|a, b| a.name.cmp(&b.name));
                    let mut exposed = Vec::new();
                    for def in defs {
                        let tool_name = build_mcp_tool_name(&cfg.source, &cfg.name, &def.name);
                        if tools_by_name.contains_key(&tool_name) {
                            tracing::warn!(
                                tool = %tool_name,
                                server = %cfg.name,
                                "MCP 工具名冲突，按稳定顺序保留先注册者并跳过后者"
                            );
                            continue;
                        }
                        let read_only = cfg.read_only || def.read_only_hint;
                        let proxy = Arc::new(McpProxyTool {
                            name: tool_name.clone(),
                            description: def.description,
                            schema: def.input_schema,
                            server: cfg.name.clone(),
                            tool_name: def.name,
                            timeout: cfg.tool_timeout,
                            read_only_hint: read_only,
                            client: Arc::clone(&client),
                            data_dir: self.data_dir.clone(),
                        });
                        tools_by_name.insert(tool_name.clone(), proxy);
                        exposed.push(tool_name);
                    }
                    servers.push(McpServerRuntime {
                        summary: McpServerSummary {
                            name: cfg.name.clone(),
                            source: cfg.source.label(),
                            transport: cfg.transport_kind().to_string(),
                            status: "connected".to_string(),
                            error: None,
                            tools: exposed,
                            read_only: cfg.read_only,
                        },
                        client: Some(client),
                    });
                }
                Err(err) => {
                    let tail = client.stderr_tail();
                    let mut message = err.to_string();
                    if !tail.is_empty() {
                        message = format!("{message}（stderr 尾部: {tail}）");
                    }
                    tracing::warn!(server = %cfg.name, error = %message, "MCP server 连接失败，已隔离跳过");
                    servers.push(McpServerRuntime {
                        summary: McpServerSummary {
                            name: cfg.name.clone(),
                            source: cfg.source.label(),
                            transport: cfg.transport_kind().to_string(),
                            status: "error".to_string(),
                            error: Some(message),
                            tools: Vec::new(),
                            read_only: cfg.read_only,
                        },
                        client: None,
                    });
                    client.shutdown().await;
                }
            }
        }

        let tools = Arc::new(tools_by_name.into_values().collect());
        let mut guard = self.lock_state();
        *guard = ManagerState {
            initialized: true,
            servers,
            tools,
            diagnostics,
        };
    }

    pub fn summary(&self) -> McpSummary {
        let guard = self.lock_state();
        let mut servers: Vec<McpServerSummary> =
            guard.servers.iter().map(|s| s.summary.clone()).collect();
        for diag in &guard.diagnostics {
            let Some(name) = diag.server.as_deref() else {
                continue;
            };
            if servers.iter().any(|s| s.name == name) {
                continue;
            }
            servers.push(McpServerSummary {
                name: name.to_string(),
                source: diag.source.clone(),
                transport: "-".to_string(),
                status: "config_error".to_string(),
                error: Some(diag.message.clone()),
                tools: Vec::new(),
                read_only: false,
            });
        }
        McpSummary {
            initialized: guard.initialized,
            servers,
            diagnostics: guard.diagnostics.clone(),
        }
    }

    pub async fn shutdown_all(&self) {
        let _guard = self.reload_lock.lock().await;
        let old = {
            let mut guard = self.lock_state();
            std::mem::take(&mut *guard)
        };
        for srv in old.servers {
            if let Some(client) = srv.client {
                client.shutdown().await;
            }
        }
    }
}

/// Thin `Tool` adapter forwarding one MCP tool call over its server connection.
/// All MCP proxy tools are `ToolAccess::ReadOnly`: they never touch the case `BranchHandle`.
pub struct McpProxyTool {
    name: String,
    description: String,
    schema: Value,
    server: String,
    tool_name: String,
    timeout: Duration,
    read_only_hint: bool,
    client: Arc<McpClient>,
    data_dir: Option<PathBuf>,
}

impl McpProxyTool {
    /// Whether this MCP tool may be exposed to the read-only subagent registry
    /// (`annotations.readOnlyHint == true` or config `"read_only": true`).
    pub fn read_only_hint(&self) -> bool {        self.read_only_hint
    }

    pub fn server_name(&self) -> &str {
        &self.server
    }

    pub fn mcp_tool_name(&self) -> &str {
        &self.tool_name
    }
}

impl std::fmt::Debug for McpProxyTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpProxyTool")
            .field("name", &self.name)
            .field("server", &self.server)
            .field("tool_name", &self.tool_name)
            .field("read_only_hint", &self.read_only_hint)
            .finish()
    }
}

impl Tool for McpProxyTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        self.schema.clone()
    }

    fn timeout(&self) -> Option<Duration> {
        Some(self.timeout)
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            match self.client.call_tool(&self.tool_name, args, &ctx.cancel).await {
                Ok(result) => {
                    spill::format_tool_result(&result, &self.server, &self.tool_name, self.data_dir.as_deref())
                }
                Err(err) => ToolOutput::err(format!(
                    "MCP 工具 '{}'（server '{}', tool '{}'）调用失败: {err}",
                    self.name, self.server, self.tool_name
                )),
            }
        })
    }
}

pub fn sanitize_mcp_segment(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Stable & bounded MCP tool name:
/// - global: `mcp__<server>__<tool>`
/// - plugin: `mcp__plugin_<plugin>_<server>__<tool>`
/// Over 64 chars -> truncated prefix + 8-char sha256 suffix.
pub fn build_mcp_tool_name(source: &McpConfigSource, server_name: &str, tool_name: &str) -> String {
    let server = sanitize_mcp_segment(server_name);
    let tool = sanitize_mcp_segment(tool_name);
    let raw = match source {
        McpConfigSource::Global => format!("mcp__{server}__{tool}"),
        McpConfigSource::Plugin { plugin_name } => {
            format!("mcp__plugin_{}_{}__{}", sanitize_mcp_segment(plugin_name), server, tool)
        }
    };
    if raw.len() <= MCP_TOOL_NAME_MAX_LEN {
        return raw;
    }
    let hash = compute_sha256_hex(raw.as_bytes());
    let prefix_len = MCP_TOOL_NAME_MAX_LEN - 1 - 8;
    let mut end = prefix_len;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}_{}", &raw[..end], &hash[..8])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_naming_matches_contract_and_caps_at_64() {
        let global = build_mcp_tool_name(&McpConfigSource::Global, "pub med", "search.articles");
        assert_eq!(global, "mcp__pub_med__search_articles");

        let plugin = build_mcp_tool_name(
            &McpConfigSource::Plugin {
                plugin_name: "ortho-tcm".to_string(),
            },
            "pdf",
            "extract",
        );
        assert_eq!(plugin, "mcp__plugin_ortho-tcm_pdf__extract");

        let long = build_mcp_tool_name(
            &McpConfigSource::Global,
            &"s".repeat(80),
            &"t".repeat(80),
        );
        assert_eq!(long.len(), MCP_TOOL_NAME_MAX_LEN);
        assert!(long.starts_with("mcp__ssss"));
        // deterministic
        let long2 = build_mcp_tool_name(
            &McpConfigSource::Global,
            &"s".repeat(80),
            &"t".repeat(80),
        );
        assert_eq!(long, long2);
    }
}
