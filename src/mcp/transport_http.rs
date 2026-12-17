use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use eventsource_stream::Eventsource;
use futures::future::BoxFuture;
use futures::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use reqwest::StatusCode;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::provider::http_util::build_http_client;

use super::transport::{extract_jsonrpc_response, McpError, McpTransport};

const SESSION_HEADER: &str = "Mcp-Session-Id";
const HANDSHAKE_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(250), Duration::from_millis(1000)];
const MAX_ERROR_BODY_BYTES: usize = 4 * 1024;
const MAX_JSON_BODY_BYTES: usize = 16 * 1024 * 1024;

pub struct HttpTransport {
    client: reqwest::Client,
    url: String,
    headers: BTreeMap<String, String>,
    session_id: Mutex<Option<String>>,
    closed: AtomicBool,
}

impl HttpTransport {
    pub fn new(url: &str, headers: &BTreeMap<String, String>) -> Result<Self, String> {
        let client = build_http_client(url)
            .map_err(|err| format!("构建 MCP HTTP 客户端失败 ({url}): {err}"))?;
        Ok(Self {
            client,
            url: url.to_string(),
            headers: headers.clone(),
            session_id: Mutex::new(None),
            closed: AtomicBool::new(false),
        })
    }

    fn decorate(&self, builder: reqwest::RequestBuilder, include_accept: bool) -> reqwest::RequestBuilder {
        let mut b = builder;
        for (k, v) in &self.headers {
            b = b.header(k.as_str(), v.as_str());
        }
        if let Some(sid) = self
            .session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            b = b.header(SESSION_HEADER, sid);
        }
        if include_accept {
            b = b
                .header(CONTENT_TYPE, "application/json")
                .header(ACCEPT, "application/json, text/event-stream");
        }
        b
    }

    fn store_session_header(&self, resp: &reqwest::Response) {
        if let Some(sid) = resp
            .headers()
            .get(SESSION_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            *self.session_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(sid.to_string());
        }
    }

    async fn send_once(
        &self,
        payload: &Value,
        expected_id: Option<u64>,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(McpError::Closed("MCP HTTP 传输已关闭".to_string()));
        }
        let body = serde_json::to_string(payload)
            .map_err(|err| McpError::Protocol(format!("序列化 JSON-RPC 消息失败: {err}")))?;
        let builder = self
            .decorate(self.client.post(&self.url), true)
            .body(body);
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(McpError::Cancelled),
            res = builder.send() => res.map_err(|err| McpError::Transport(format!("请求 MCP HTTP 端点失败: {err}")))?,
        };
        self.store_session_header(&resp);
        let status = resp.status();
        if status == StatusCode::ACCEPTED {
            if expected_id.is_some() {
                return Err(McpError::Protocol(
                    "MCP HTTP 请求收到 202 Accepted 但未返回 JSON-RPC 响应".to_string(),
                ));
            }
            return Ok(Value::Null);
        }
        if !status.is_success() {
            let body = read_bounded_body(resp, MAX_ERROR_BODY_BYTES, cancel).await;
            let message = body.unwrap_or_default();
            let retryable = matches!(
                status,
                StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            );
            return Err(McpError::Http {
                status: status.as_u16(),
                message,
                retryable,
            });
        }
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if content_type.contains("text/event-stream") {
            if expected_id.is_none() {
                return Ok(Value::Null);
            }
            return read_sse_response(resp, expected_id.unwrap(), cancel).await;
        }
        let text = read_bounded_body(resp, MAX_JSON_BODY_BYTES, cancel)
            .await
            .map_err(|msg| McpError::Transport(format!("读取 MCP 响应体失败: {msg}")))?;
        if expected_id.is_none() {
            return Ok(Value::Null);
        }
        if text.trim().is_empty() {
            return Err(McpError::Protocol(
                "MCP HTTP 响应体为空，缺少 JSON-RPC 响应".to_string(),
            ));
        }
        let parsed: Value = serde_json::from_str(&text)
            .map_err(|err| McpError::Protocol(format!("解析 MCP JSON 响应失败: {err}")))?;
        extract_jsonrpc_response(&parsed, expected_id).unwrap_or_else(|| {
            Err(McpError::Protocol(
                "MCP JSON 响应中未找到匹配的请求 id".to_string(),
            ))
        })
    }
}

async fn read_bounded_body(
    resp: reqwest::Response,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<String, String> {
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("已取消".to_string()),
            ev = stream.next() => ev,
        };
        match next {
            Some(Ok(bytes)) => {
                let remaining = limit.saturating_sub(buf.len());
                if remaining == 0 {
                    break;
                }
                buf.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
            }
            Some(Err(err)) => return Err(err.to_string()),
            None => break,
        }
    }
    Ok(String::from_utf8_lossy(&buf).to_string())
}

async fn read_sse_response(
    resp: reqwest::Response,
    expected_id: u64,
    cancel: &CancellationToken,
) -> Result<Value, McpError> {
    let mut stream = Box::pin(resp.bytes_stream().eventsource());
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(McpError::Cancelled),
            ev = stream.next() => ev,
        };
        match next {
            Some(Ok(event)) => {
                let data = event.data.trim();
                if data.is_empty() {
                    continue;
                }
                let parsed: Value = match serde_json::from_str(data) {
                    Ok(v) => v,
                    Err(err) => {
                        tracing::debug!(error = %err, "跳过无法解析的 MCP SSE 事件数据");
                        continue;
                    }
                };
                if let Some(res) = extract_jsonrpc_response(&parsed, Some(expected_id)) {
                    return res;
                }
                tracing::debug!("忽略 MCP SSE 心跳或无关通知事件");
            }
            Some(Err(err)) => {
                return Err(McpError::Transport(format!("读取 MCP SSE 事件流失败: {err}")));
            }
            None => break,
        }
    }
    Err(McpError::Protocol(
        "MCP SSE 事件流已结束但未收到匹配的 JSON-RPC 响应".to_string(),
    ))
}

impl McpTransport for HttpTransport {
    fn request<'a>(
        &'a self,
        id: u64,
        method: &'a str,
        params: Value,
        cancel: &'a CancellationToken,
        handshake_deadline: Option<Instant>,
    ) -> BoxFuture<'a, Result<Value, McpError>> {
        Box::pin(async move {
            let payload = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            });
            let mut retry_idx = 0usize;
            loop {
                let attempt = self.send_once(&payload, Some(id), cancel);
                let result = match handshake_deadline {
                    Some(deadline) => {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            return Err(McpError::Timeout(
                                "MCP 握手超过 startup_timeout 总时限".to_string(),
                            ));
                        }
                        match tokio::time::timeout(remaining, attempt).await {
                            Ok(res) => res,
                            Err(_) => {
                                return Err(McpError::Timeout(
                                    "MCP 握手超过 startup_timeout 总时限".to_string(),
                                ));
                            }
                        }
                    }
                    None => attempt.await,
                };
                match result {
                    Ok(value) => return Ok(value),
                    Err(err) => {
                        let Some(deadline) = handshake_deadline else {
                            return Err(err);
                        };
                        if !err.is_retryable_handshake() || retry_idx >= HANDSHAKE_RETRY_DELAYS.len() {
                            return Err(err);
                        }
                        let delay = HANDSHAKE_RETRY_DELAYS[retry_idx];
                        retry_idx += 1;
                        if Instant::now() + delay >= deadline {
                            return Err(err);
                        }
                        tracing::debug!(error = %err, delay_ms = delay.as_millis(), "MCP HTTP 握手瞬时失败，阶梯退避后重试");
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(McpError::Cancelled),
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                }
            }
        })
    }

    fn notify<'a>(
        &'a self,
        method: &'a str,
        params: Value,
    ) -> BoxFuture<'a, Result<(), McpError>> {
        Box::pin(async move {
            let payload = json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params,
            });
            let cancel = CancellationToken::new();
            match tokio::time::timeout(Duration::from_secs(10), self.send_once(&payload, None, &cancel))
                .await
            {
                Ok(res) => res.map(|_| ()),
                Err(_) => Err(McpError::Timeout("MCP HTTP 通知超时".to_string())),
            }
        })
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.closed.swap(true, Ordering::SeqCst) {
                return;
            }
            let has_session = self
                .session_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some();
            if has_session {
                // Best-effort DELETE to end the remote session; `decorate` carries the session header.
                let builder = self.decorate(self.client.delete(&self.url), false);
                let _ = tokio::time::timeout(Duration::from_secs(2), builder.send()).await;
                self.session_id
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
            }
        })
    }
}
