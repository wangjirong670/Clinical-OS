use std::fmt;
use std::time::Instant;

use futures::future::BoxFuture;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub enum McpError {
    Closed(String),
    Cancelled,
    Timeout(String),
    Transport(String),
    Http {
        status: u16,
        message: String,
        retryable: bool,
    },
    JsonRpc {
        code: i64,
        message: String,
    },
    Protocol(String),
}

impl McpError {
    pub fn is_retryable_handshake(&self) -> bool {
        match self {
            Self::Transport(_) => true,
            Self::Http { retryable, .. } => *retryable,
            _ => false,
        }
    }
}

impl fmt::Display for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed(msg) => write!(f, "MCP 连接已关闭: {msg}"),
            Self::Cancelled => write!(f, "MCP 请求已取消"),
            Self::Timeout(msg) => write!(f, "MCP 请求超时: {msg}"),
            Self::Transport(msg) => write!(f, "MCP 传输错误: {msg}"),
            Self::Http {
                status, message, ..
            } => write!(f, "MCP HTTP 错误 {status}: {message}"),
            Self::JsonRpc { code, message } => write!(f, "MCP JSON-RPC 错误 {code}: {message}"),
            Self::Protocol(msg) => write!(f, "MCP 协议错误: {msg}"),
        }
    }
}

impl std::error::Error for McpError {}

/// Thin JSON-RPC 2.0 transport abstraction shared by stdio and Streamable HTTP.
pub trait McpTransport: Send + Sync {
    /// Sends a JSON-RPC request and resolves to the matching `result` value.
    /// When `handshake_deadline` is `Some`, transports may apply bounded handshake retries
    /// within that shared deadline.
    fn request<'a>(
        &'a self,
        id: u64,
        method: &'a str,
        params: Value,
        cancel: &'a CancellationToken,
        handshake_deadline: Option<Instant>,
    ) -> BoxFuture<'a, Result<Value, McpError>>;

    /// Sends a JSON-RPC notification (no response expected).
    fn notify<'a>(
        &'a self,
        method: &'a str,
        params: Value,
    ) -> BoxFuture<'a, Result<(), McpError>>;

    fn is_closed(&self) -> bool;

    fn close<'a>(&'a self) -> BoxFuture<'a, ()>;

    /// Recent stderr tail for stdio diagnostics (empty for HTTP).
    fn diagnostic_tail(&self) -> String {
        String::new()
    }
}

pub fn id_matches(id_value: &Value, expected: u64) -> bool {
    match id_value {
        Value::Number(n) => n.as_u64() == Some(expected),
        Value::String(s) => s == &expected.to_string(),
        _ => false,
    }
}

/// Extracts a JSON-RPC response matching `expected_id` from a single object or batch array.
/// Returns `None` for unrelated messages (notifications, other ids, server requests).
pub fn extract_jsonrpc_response(
    message: &Value,
    expected_id: Option<u64>,
) -> Option<Result<Value, McpError>> {
    match message {
        Value::Array(items) => items
            .iter()
            .find_map(|item| extract_jsonrpc_response(item, expected_id)),
        Value::Object(obj) => {
            if obj.contains_key("method") {
                return None;
            }
            let id_val = obj.get("id")?;
            if let Some(expected) = expected_id {
                if !id_matches(id_val, expected) {
                    return None;
                }
            }
            if let Some(err) = obj.get("error") {
                let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
                let message = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown JSON-RPC error")
                    .to_string();
                return Some(Err(McpError::JsonRpc { code, message }));
            }
            match obj.get("result") {
                Some(result) => Some(Ok(result.clone())),
                None => Some(Err(McpError::Protocol(
                    "JSON-RPC 响应同时缺少 result 与 error 字段".to_string(),
                ))),
            }
        }
        _ => None,
    }
}
