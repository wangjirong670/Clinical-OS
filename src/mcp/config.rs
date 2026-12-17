use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use crate::plugins::PluginRegistry;

pub const DEFAULT_STARTUP_TIMEOUT_SECS: u64 = 15;
pub const DEFAULT_TOOL_TIMEOUT_SECS: u64 = 60;
pub const MCP_CONFIG_FILENAME: &str = ".mcp.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum McpConfigSource {
    Global,
    Plugin { plugin_name: String },
}

impl McpConfigSource {
    pub fn label(&self) -> String {
        match self {
            Self::Global => "global".to_string(),
            Self::Plugin { plugin_name } => format!("plugin:{plugin_name}"),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum McpTransportConfig {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<PathBuf>,
    },
    StreamableHttp {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

impl fmt::Debug for McpTransportConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdio {
                command,
                args,
                env,
                cwd,
            } => f
                .debug_struct("Stdio")
                .field("command", command)
                .field("args", args)
                .field("env_keys", &env.keys().collect::<Vec<_>>())
                .field("env", &redacted_map())
                .field("cwd", cwd)
                .finish(),
            Self::StreamableHttp { url, headers } => f
                .debug_struct("StreamableHttp")
                .field("url", url)
                .field("header_keys", &headers.keys().collect::<Vec<_>>())
                .field("headers", &redacted_map())
                .finish(),
        }
    }
}

fn redacted_map() -> &'static str {
    "[REDACTED]"
}

#[derive(Clone, PartialEq, Eq)]
pub struct McpServerConfig {
    pub name: String,
    pub source: McpConfigSource,
    pub origin_path: PathBuf,
    pub transport: McpTransportConfig,
    pub startup_timeout: Duration,
    pub tool_timeout: Duration,
    pub read_only: bool,
}

impl fmt::Debug for McpServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let transport_kind = match &self.transport {
            McpTransportConfig::Stdio { .. } => "stdio",
            McpTransportConfig::StreamableHttp { .. } => "streamable-http",
        };
        f.debug_struct("McpServerConfig")
            .field("name", &self.name)
            .field("source", &self.source)
            .field("origin_path", &self.origin_path)
            .field("transport_kind", &transport_kind)
            // Transport Debug redacts env/headers values.
            .field("transport", &self.transport)
            .field("startup_timeout", &self.startup_timeout)
            .field("tool_timeout", &self.tool_timeout)
            .field("read_only", &self.read_only)
            .finish()
    }
}

impl McpServerConfig {
    pub fn transport_kind(&self) -> &'static str {
        match &self.transport {
            McpTransportConfig::Stdio { .. } => "stdio",
            McpTransportConfig::StreamableHttp { .. } => "streamable-http",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpConfigDiagnostic {
    pub path: String,
    pub source: String,
    pub server: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Default)]
pub struct McpConfigOutcome {
    pub servers: Vec<McpServerConfig>,
    pub diagnostics: Vec<McpConfigDiagnostic>,
}

/// Discovers `.mcp.json` files in stable deterministic order:
/// 1. global `<data_dir>/.mcp.json` (if present)
/// 2. each loaded plugin's `<plugin_root>/.mcp.json` sorted by plugin name
pub fn discover_mcp_configs(
    data_dir: Option<&Path>,
    plugins: &PluginRegistry,
) -> McpConfigOutcome {
    let mut outcome = McpConfigOutcome::default();
    let mut seen_servers: BTreeSet<(String, String)> = BTreeSet::new();

    if let Some(dir) = data_dir {
        let path = dir.join(MCP_CONFIG_FILENAME);
        if path.is_file() {
            load_file(
                &path,
                McpConfigSource::Global,
                None,
                data_dir,
                &mut seen_servers,
                &mut outcome,
            );
        }
    }

    for (plugin_name, plugin) in plugins.plugins() {
        let path = plugin.root_dir.join(MCP_CONFIG_FILENAME);
        if path.is_file() {
            let source = McpConfigSource::Plugin {
                plugin_name: plugin_name.clone(),
            };
            load_file(
                &path,
                source,
                Some(plugin.root_dir.as_path()),
                data_dir,
                &mut seen_servers,
                &mut outcome,
            );
        }
    }

    outcome
}

fn load_file(
    path: &Path,
    source: McpConfigSource,
    plugin_root: Option<&Path>,
    data_dir: Option<&Path>,
    seen_servers: &mut BTreeSet<(String, String)>,
    outcome: &mut McpConfigOutcome,
) {
    let path_display = crate::source::display_clean_path(path);
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) => {
            outcome.diagnostics.push(McpConfigDiagnostic {
                path: path_display,
                source: source.label(),
                server: None,
                message: format!("读取 .mcp.json 失败: {err}"),
            });
            return;
        }
    };
    let root_value: Value = match serde_json::from_str(raw.trim_start_matches('\u{feff}')) {
        Ok(v) => v,
        Err(err) => {
            outcome.diagnostics.push(McpConfigDiagnostic {
                path: path_display,
                source: source.label(),
                server: None,
                message: format!("解析 .mcp.json 失败: {err}"),
            });
            return;
        }
    };
    let Some(top) = root_value.as_object() else {
        outcome.diagnostics.push(McpConfigDiagnostic {
            path: path_display,
            source: source.label(),
            server: None,
            message: "解析 .mcp.json 失败: 顶层必须是 JSON 对象".to_string(),
        });
        return;
    };

    let server_map = if let Some(v) = top.get("mcpServers") {
        match v.as_object() {
            Some(map) => map.clone(),
            None => {
                outcome.diagnostics.push(McpConfigDiagnostic {
                    path: path_display,
                    source: source.label(),
                    server: None,
                    message: "解析 .mcp.json 失败: mcpServers 必须是 JSON 对象".to_string(),
                });
                return;
            }
        }
    } else {
        top.clone()
    };

    // Calmly tolerate a bare top-level server map: skip obvious metadata keys.
    for (server_name, value) in server_map {
        if server_name == "mcpServers" {
            continue;
        }
        let trimmed_name = server_name.trim();
        if trimmed_name.is_empty() {
            outcome.diagnostics.push(McpConfigDiagnostic {
                path: path_display.clone(),
                source: source.label(),
                server: None,
                message: "server 名称不能为空".to_string(),
            });
            continue;
        }
        let source_label = source.label();
        if seen_servers.contains(&(source_label.clone(), trimmed_name.to_string())) {
            outcome.diagnostics.push(McpConfigDiagnostic {
                path: path_display.clone(),
                source: source_label,
                server: Some(trimmed_name.to_string()),
                message: format!(
                    "MCP server '{trimmed_name}' 在同一来源内重名，跳过后者"
                ),
            });
            continue;
        }
        match parse_server(trimmed_name, &value, &source, path, plugin_root, data_dir) {
            Ok(cfg) => {
                seen_servers.insert((source_label, trimmed_name.to_string()));
                outcome.servers.push(cfg);
            }
            Err(message) => {
                outcome.diagnostics.push(McpConfigDiagnostic {
                    path: path_display.clone(),
                    source: source.label(),
                    server: Some(trimmed_name.to_string()),
                    message,
                });
            }
        }
    }
}

fn parse_server(
    name: &str,
    value: &Value,
    source: &McpConfigSource,
    path: &Path,
    plugin_root: Option<&Path>,
    data_dir: Option<&Path>,
) -> Result<McpServerConfig, String> {
    let Some(obj) = value.as_object() else {
        return Err("server 配置必须是 JSON 对象".to_string());
    };

    let startup_timeout_sec = parse_timeout_sec(obj.get("startup_timeout_sec"), DEFAULT_STARTUP_TIMEOUT_SECS, "startup_timeout_sec")?;
    let tool_timeout_sec = parse_timeout_sec(obj.get("tool_timeout_sec"), DEFAULT_TOOL_TIMEOUT_SECS, "tool_timeout_sec")?;
    let read_only = match obj.get("read_only") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("read_only 必须是布尔值".to_string()),
    };

    let has_url = obj.get("url").map(|v| !v.is_null()).unwrap_or(false);
    let has_command = obj.get("command").map(|v| !v.is_null()).unwrap_or(false);

    let plugin_root_canon = plugin_root.map(|root| dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()));

    let transport = if has_url && has_command {
        return Err("server 配置不能同时声明 command 与 url".to_string());
    } else if let Some(url_val) = obj.get("url").filter(|v| !v.is_null()) {
        let raw_url = url_val
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "url 必须是非空字符串".to_string())?;
        if !(raw_url.starts_with("http://") || raw_url.starts_with("https://")) {
            return Err(format!(
                "Streamable HTTP url 必须以 http:// 或 https:// 开头: '{raw_url}'"
            ));
        }
        let url = match &plugin_root_canon {
            Some(root) => raw_url.replace("${CLAUDE_PLUGIN_ROOT}", &root.to_string_lossy()),
            None => raw_url.to_string(),
        };
        let headers = parse_string_map(obj.get("headers"), "headers")?;
        let mut expanded = BTreeMap::new();
        for (k, v) in headers {
            let expanded_val = expand_env_vars(&v, data_dir)
                .map_err(|err| format!("header '{k}' 变量展开失败: {err}"))?;
            expanded.insert(k, expanded_val);
        }
        McpTransportConfig::StreamableHttp {
            url,
            headers: expanded,
        }
    } else if let Some(cmd_val) = obj.get("command").filter(|v| !v.is_null()) {
        let raw_command = cmd_val
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "command 必须是非空字符串".to_string())?;
        let command = expand_plugin_root(raw_command, plugin_root_canon.as_deref());

        let args = match obj.get("args") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(arr)) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let s = item
                        .as_str()
                        .ok_or_else(|| "args 必须是字符串数组".to_string())?;
                    out.push(expand_plugin_root(s, plugin_root_canon.as_deref()));
                }
                out
            }
            Some(_) => return Err("args 必须是字符串数组".to_string()),
        };

        let raw_env = parse_string_map(obj.get("env"), "env")?;
        let mut env = BTreeMap::new();
        for (k, v) in raw_env {
            let with_root = expand_plugin_root(&v, plugin_root_canon.as_deref());
            let expanded = expand_env_vars(with_root.as_str(), data_dir)
                .map_err(|err| format!("env '{k}' 变量展开失败: {err}"))?;
            env.insert(k, expanded);
        }

        let cwd = match obj.get("cwd") {
            None | Some(Value::Null) => plugin_root_canon.clone(),
            Some(Value::String(raw)) if !raw.trim().is_empty() => {
                let expanded = expand_plugin_root(raw.trim(), plugin_root_canon.as_deref());
                let p = PathBuf::from(&expanded);
                if p.is_absolute() {
                    Some(p)
                } else if let Some(root) = plugin_root_canon.as_deref() {
                    Some(root.join(p))
                } else {
                    Some(p)
                }
            }
            Some(_) => return Err("cwd 必须是非空字符串".to_string()),
        };

        McpTransportConfig::Stdio {
            command,
            args,
            env,
            cwd,
        }
    } else {
        return Err("server 配置必须提供 command（stdio）或 url（streamable http）".to_string());
    };

    Ok(McpServerConfig {
        name: name.to_string(),
        source: source.clone(),
        origin_path: path.to_path_buf(),
        transport,
        startup_timeout: Duration::from_secs(startup_timeout_sec),
        tool_timeout: Duration::from_secs(tool_timeout_sec),
        read_only,
    })
}

fn parse_timeout_sec(value: Option<&Value>, default: u64, field: &str) -> Result<u64, String> {
    match value {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(n)) => {
            let secs = n
                .as_u64()
                .ok_or_else(|| format!("{field} 必须是非负整数秒"))?;
            if secs == 0 || secs > 86_400 {
                return Err(format!("{field} 必须在 1..=86400 秒之间"));
            }
            Ok(secs)
        }
        Some(_) => Err(format!("{field} 必须是非负整数秒")),
    }
}

fn parse_string_map(value: Option<&Value>, field: &str) -> Result<BTreeMap<String, String>, String> {
    match value {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(map)) => {
            let mut out = BTreeMap::new();
            for (k, v) in map {
                let s = v
                    .as_str()
                    .ok_or_else(|| format!("{field} 的值必须是字符串（键 '{k}'）"))?;
                out.insert(k.clone(), s.to_string());
            }
            Ok(out)
        }
        Some(_) => Err(format!("{field} 必须是 JSON 对象（字符串到字符串）")),
    }
}

fn expand_plugin_root(raw: &str, plugin_root: Option<&Path>) -> String {
    match plugin_root {
        Some(root) => raw.replace("${CLAUDE_PLUGIN_ROOT}", &root.to_string_lossy()),
        None => raw.to_string(),
    }
}

/// Expands `${ENV_VAR}` placeholders from process env, `./.env`, or `<data_dir>/.env`
/// (same lookup chain as API keys and `model_profiles`).
/// Referencing an unset (or empty) variable is a hard config error rather than
/// silently sending a literal `${SECRET}` placeholder or empty credential upstream.
pub fn expand_env_vars(raw: &str, data_dir: Option<&Path>) -> Result<String, String> {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            if let Some(rel_end) = raw[i + 2..].find('}') {
                let name = &raw[i + 2..i + 2 + rel_end];
                if is_valid_env_name(name) {
                    match crate::config::resolve_api_key_with_data_dir(name, data_dir) {
                        Some(val) if !val.is_empty() => out.push_str(&val),
                        Some(_) => {
                            return Err(format!(
                                "引用的环境变量 {name} 为空（拒绝把空凭证发往外部）"
                            ));
                        }
                        None => {
                            return Err(format!(
                                "引用的环境变量 {name} 未设置（拒绝把字面量占位符或空凭证发往外部）"
                            ));
                        }
                    }
                    i = i + 2 + rel_end + 1;
                    continue;
                }
            }
        }
        let ch = raw[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    Ok(out)
}

fn is_valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_var_expansion_succeeds_and_rejects_unset() {
        std::env::set_var("COS_MCP_CFG_TEST_TOKEN", "abc123");
        assert_eq!(
            expand_env_vars("Bearer ${COS_MCP_CFG_TEST_TOKEN}", None).unwrap(),
            "Bearer abc123"
        );
        let err = expand_env_vars("Bearer ${COS_MCP_CFG_TEST_UNSET_XYZ}", None).unwrap_err();
        assert!(err.contains("COS_MCP_CFG_TEST_UNSET_XYZ"));
        // Non-identifier braces stay literal.
        assert_eq!(expand_env_vars("${not a var}", None).unwrap(), "${not a var}");
    }

    #[test]
    fn env_var_expansion_falls_back_to_data_dir_dotenv() {
        let root = std::env::temp_dir().join(format!("cos-mcp-cfg-dotenv-{}", uuid::Uuid::new_v4()));
        let data_dir = root.join("data");
        let plugins_dir = root.join("plugins");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&plugins_dir).unwrap();
        fs::write(
            data_dir.join(".env"),
            "COS_MCP_CFG_DATA_DIR_TOKEN=from-data-dotenv\n",
        )
        .unwrap();
        fs::write(
            data_dir.join(".mcp.json"),
            r#"{
                "mcpServers": {
                    "srv": {
                        "command": "echo",
                        "env": { "TOKEN": "${COS_MCP_CFG_DATA_DIR_TOKEN}" }
                    }
                }
            }"#,
        )
        .unwrap();
        assert!(std::env::var_os("COS_MCP_CFG_DATA_DIR_TOKEN").is_none());

        let plugins = PluginRegistry::load(Some(&plugins_dir), false);
        let outcome = discover_mcp_configs(Some(&data_dir), &plugins);
        assert!(outcome.diagnostics.is_empty(), "{:?}", outcome.diagnostics);
        assert_eq!(outcome.servers.len(), 1);
        match &outcome.servers[0].transport {
            McpTransportConfig::Stdio { env, .. } => assert_eq!(
                env.get("TOKEN").map(String::as_str),
                Some("from-data-dotenv")
            ),
            other => panic!("unexpected transport: {other:?}"),
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plugin_mcp_json_expands_plugin_root_and_defaults_cwd() {
        let root = std::env::temp_dir().join(format!("cos-mcp-cfg-plugin-{}", uuid::Uuid::new_v4()));
        let plugin_dir = root.join("myplug");
        fs::create_dir_all(plugin_dir.join(".claude-plugin")).unwrap();
        fs::write(
            plugin_dir.join(".claude-plugin").join("plugin.json"),
            r#"{"name":"myplug"}"#,
        )
        .unwrap();
        fs::write(
            plugin_dir.join(".mcp.json"),
            r#"{
                "mcpServers": {
                    "special": {
                        "command": "${CLAUDE_PLUGIN_ROOT}/bin/server",
                        "args": ["--root", "${CLAUDE_PLUGIN_ROOT}"],
                        "cwd": "sub"
                    }
                }
            }"#,
        )
        .unwrap();

        let plugins = PluginRegistry::load(Some(&root), false);
        let outcome = discover_mcp_configs(None, &plugins);
        assert!(outcome.diagnostics.is_empty(), "{:?}", outcome.diagnostics);
        assert_eq!(outcome.servers.len(), 1);
        let cfg = &outcome.servers[0];
        assert_eq!(cfg.name, "special");
        assert_eq!(cfg.source.label(), "plugin:myplug");
        let canon_root = dunce::canonicalize(&plugin_dir).unwrap();
        match &cfg.transport {
            McpTransportConfig::Stdio {
                command,
                args,
                cwd,
                env,
            } => {
                assert_eq!(command, &format!("{}/bin/server", canon_root.to_string_lossy()));
                assert_eq!(args[1], canon_root.to_string_lossy());
                assert_eq!(cwd.as_deref(), Some(canon_root.join("sub").as_path()));
                assert!(env.is_empty());
            }
            other => panic!("unexpected transport: {other:?}"),
        }
        assert_eq!(cfg.startup_timeout, Duration::from_secs(DEFAULT_STARTUP_TIMEOUT_SECS));
        assert_eq!(cfg.tool_timeout, Duration::from_secs(DEFAULT_TOOL_TIMEOUT_SECS));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn debug_redacts_env_and_headers() {
        let cfg = McpServerConfig {
            name: "srv".to_string(),
            source: McpConfigSource::Global,
            origin_path: PathBuf::from(".mcp.json"),
            transport: McpTransportConfig::StreamableHttp {
                url: "http://127.0.0.1:1/mcp".to_string(),
                headers: BTreeMap::from([("Authorization".to_string(), "Bearer super-secret".to_string())]),
            },
            startup_timeout: Duration::from_secs(15),
            tool_timeout: Duration::from_secs(60),
            read_only: false,
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret"), "secret leaked in Debug: {dbg}");
        assert!(dbg.contains("[REDACTED]"));

        let stdio = McpServerConfig {
            name: "srv2".to_string(),
            source: McpConfigSource::Global,
            origin_path: PathBuf::from(".mcp.json"),
            transport: McpTransportConfig::Stdio {
                command: "echo".to_string(),
                args: vec!["hi".to_string()],
                env: BTreeMap::from([("API_KEY".to_string(), "sk-secret".to_string())]),
                cwd: None,
            },
            startup_timeout: Duration::from_secs(15),
            tool_timeout: Duration::from_secs(60),
            read_only: false,
        };
        let dbg2 = format!("{stdio:?}");
        assert!(!dbg2.contains("sk-secret"), "env leaked in Debug: {dbg2}");
        assert!(dbg2.contains("[REDACTED]"));
    }
}
