use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::config::{McpServerConfig, McpTransportConfig};
use super::transport::McpError;
use super::transport_http::HttpTransport;
use super::transport_stdio::StdioTransport;

pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
const MAX_TOOL_LIST_PAGES: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub struct McpToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub read_only_hint: bool,
}

/// Thin pure-Rust JSON-RPC 2.0 MCP client (initialize / tools/list / tools/call).
pub struct McpClient {
    config: Arc<McpServerConfig>,
    conn: Mutex<Option<Arc<Connection>>>,
    connect_lock: tokio::sync::Mutex<()>,
    shutdown: AtomicBool,
}

struct Connection {
    transport: Arc<dyn super::transport::McpTransport>,
    next_id: AtomicU64,
}

impl Connection {
    fn new(transport: Arc<dyn super::transport::McpTransport>) -> Self {
        Self {
            transport,
            next_id: AtomicU64::new(1),
        }
    }

    async fn request_raw(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: &CancellationToken,
        handshake_deadline: Option<Instant>,
    ) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let fut = self
            .transport
            .request(id, method, params, cancel, handshake_deadline);
        let outcome = tokio::time::timeout(timeout, async {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(McpError::Cancelled),
                res = fut => res,
            }
        })
        .await;
        match outcome {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(err)) => {
                if matches!(err, McpError::Cancelled) {
                    notify_cancelled(self, id, "cancelled").await;
                }
                Err(err)
            }
            Err(_) => {
                notify_cancelled(self, id, "timeout").await;
                Err(McpError::Timeout(format!(
                    "MCP 请求 '{method}' 超时（{}s）",
                    timeout.as_secs()
                )))
            }
        }
    }

    async fn initialize(
        &self,
        startup_timeout: Duration,
        handshake_deadline: Option<Instant>,
    ) -> Result<(), McpError> {
        let params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "clinical-os",
                "version": env!("CARGO_PKG_VERSION"),
            },
        });
        let cancel = CancellationToken::new();
        let result = self
            .request_raw("initialize", params, startup_timeout, &cancel, handshake_deadline)
            .await?;
        let obj = result
            .as_object()
            .ok_or_else(|| McpError::Protocol("initialize 响应 result 不是 JSON 对象".to_string()))?;
        if !obj.get("protocolVersion").is_some_and(Value::is_string) {
            return Err(McpError::Protocol(
                "initialize 响应缺少 protocolVersion 字段".to_string(),
            ));
        }
        self.transport
            .notify("notifications/initialized", json!({}))
            .await?;
        Ok(())
    }

    async fn list_tools(&self, startup_timeout: Duration, deadline: Instant) -> Result<Vec<McpToolDef>, McpError> {
        let cancel = CancellationToken::new();
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOL_LIST_PAGES {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let result = self
                .request_raw("tools/list", params, startup_timeout, &cancel, Some(deadline))
                .await?;
            let items = result
                .get("tools")
                .and_then(Value::as_array)
                .ok_or_else(|| McpError::Protocol("tools/list 响应缺少 tools 数组".to_string()))?;
            for item in items {
                if let Some(def) = parse_tool_def(item) {
                    tools.push(def);
                }
            }
            let next = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match next {
                Some(next_cursor) if cursor.as_deref() != Some(next_cursor) => {
                    cursor = Some(next_cursor.to_string());
                }
                _ => return Ok(tools),
            }
        }
        Err(McpError::Protocol(format!(
            "tools/list 分页超过上限 {MAX_TOOL_LIST_PAGES} 页"
        )))
    }
}

fn parse_tool_def(item: &Value) -> Option<McpToolDef> {
    let obj = item.as_object()?;
    let name = obj.get("name")?.as_str()?.trim();
    if name.is_empty() {
        return None;
    }
    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let schema = match obj.get("inputSchema") {
        Some(s @ Value::Object(map)) if map.get("type").and_then(Value::as_str) == Some("object") => {
            s.clone()
        }
        _ => json!({ "type": "object", "properties": {} }),
    };
    let read_only_hint = obj
        .get("annotations")
        .and_then(|a| a.get("readOnlyHint"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(McpToolDef {
        name: name.to_string(),
        description,
        input_schema: schema,
        read_only_hint,
    })
}

async fn notify_cancelled(conn: &Connection, id: u64, reason: &str) {
    let payload = json!({ "requestId": id, "reason": reason });
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        conn.transport.notify("notifications/cancelled", payload),
    )
    .await;
}

impl McpClient {
    pub fn new(config: Arc<McpServerConfig>) -> Self {
        Self {
            config,
            conn: Mutex::new(None),
            connect_lock: tokio::sync::Mutex::new(()),
            shutdown: AtomicBool::new(false),
        }
    }

    pub fn config(&self) -> &McpServerConfig {
        &self.config
    }

    /// Establishes transport + handshake + paginated tools/list; stores the live connection.
    pub async fn connect(&self) -> Result<Vec<McpToolDef>, McpError> {
        let _guard = self.connect_lock.lock().await;
        let (conn, tools) = self.establish().await?;
        *self.conn.lock().unwrap_or_else(|e| e.into_inner()) = Some(conn);
        Ok(tools)
    }

    async fn establish(&self) -> Result<(Arc<Connection>, Vec<McpToolDef>), McpError> {
        let transport = self.build_transport()?;
        let conn = Arc::new(Connection::new(transport));
        let deadline = Instant::now() + self.config.startup_timeout;
        let startup_timeout = self.config.startup_timeout;
        let handshake = async {
            conn.initialize(startup_timeout, Some(deadline)).await?;
            conn.list_tools(startup_timeout, deadline).await
        };
        match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), handshake).await {
            Ok(Ok(tools)) => Ok((conn, tools)),
            Ok(Err(err)) => {
                conn.transport.close().await;
                Err(err)
            }
            Err(_) => {
                conn.transport.close().await;
                Err(McpError::Timeout(format!(
                    "MCP server '{}' 握手超时（{}s）",
                    self.config.name,
                    self.config.startup_timeout.as_secs()
                )))
            }
        }
    }

    fn build_transport(&self) -> Result<Arc<dyn super::transport::McpTransport>, McpError> {
        match &self.config.transport {
            McpTransportConfig::Stdio {
                command,
                args,
                env,
                cwd,
            } => {
                let transport = StdioTransport::spawn(command, args, env, cwd.as_ref())
                    .map_err(McpError::Transport)?;
                Ok(Arc::new(transport))
            }
            McpTransportConfig::StreamableHttp { url, headers } => {
                let transport = HttpTransport::new(url, headers).map_err(McpError::Transport)?;
                Ok(Arc::new(transport))
            }
        }
    }

    /// Returns a healthy connection, transparently reconnecting + re-handshaking once
    /// when the underlying transport is already closed (crash/disconnect detection).
    async fn connected_or_reconnect(&self) -> Result<Arc<Connection>, McpError> {
        if self.shutdown.load(Ordering::SeqCst) {
            return Err(McpError::Closed(format!(
                "MCP server '{}' 已停机",
                self.config.name
            )));
        }
        let existing = self
            .conn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(conn) = existing {
            if !conn.transport.is_closed() {
                return Ok(conn);
            }
        }
        let _guard = self.connect_lock.lock().await;
        if self.shutdown.load(Ordering::SeqCst) {
            return Err(McpError::Closed(format!(
                "MCP server '{}' 已停机",
                self.config.name
            )));
        }
        let existing = self
            .conn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(conn) = existing {
            if !conn.transport.is_closed() {
                return Ok(conn);
            }
            conn.transport.close().await;
            *self.conn.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        match self.establish().await {
            Ok((conn, _tools)) => {
                *self.conn.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&conn));
                Ok(conn)
            }
            Err(err) => Err(McpError::Closed(format!(
                "MCP server '{}' 自动重连失败: {err}",
                self.config.name
            ))),
        }
    }

    pub async fn call_tool(
        &self,
        tool: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        let conn = self.connected_or_reconnect().await?;
        let id = conn.next_id.fetch_add(1, Ordering::SeqCst);
        let params = json!({ "name": tool, "arguments": arguments });
        let fut = conn.transport.request(id, "tools/call", params, cancel, None);
        let timeout = self.config.tool_timeout;
        let outcome = tokio::time::timeout(timeout, async {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(McpError::Cancelled),
                res = fut => res,
            }
        })
        .await;
        match outcome {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(err)) => {
                if matches!(err, McpError::Cancelled) {
                    notify_cancelled(&conn, id, "cancelled").await;
                }
                Err(err)
            }
            Err(_) => {
                notify_cancelled(&conn, id, "timeout").await;
                Err(McpError::Timeout(format!(
                    "MCP 工具 '{tool}' 调用超时（{}s）",
                    timeout.as_secs()
                )))
            }
        }
    }

    pub fn stderr_tail(&self) -> String {
        self.conn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|c| c.transport.diagnostic_tail())
            .unwrap_or_default()
    }

    pub async fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _guard = self.connect_lock.lock().await;
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(conn) = conn {
            conn.transport.close().await;
        }
    }
}
