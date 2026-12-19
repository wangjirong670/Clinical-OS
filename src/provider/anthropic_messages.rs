use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use eventsource_stream::{EventStreamError, Eventsource};
use futures::future::BoxFuture;
use futures::StreamExt;
use serde::Serialize;
use serde_json::{json, Value};
use thiserror::Error;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::attachments::{collect_inline_images, resolve_user_message_attachments};
use crate::config::AppConfig;
use crate::protocol::{
    ChatMessage, Role, StreamEvent, TokenUsage, ToolCall, ToolCallFunction,
};
use crate::provider::http_util::{
    build_http_client, idle_timed_bytes_stream, send_event, send_with_pre_delta_retry,
    UpstreamStreamError,
};
use crate::provider::{finalize_provider_turn, ChatRequestOptions, Provider, ProviderFinish};
use crate::tools::ToolDefinitionSpec;

const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Errors returned when constructing [`AnthropicMessagesProvider`].
#[derive(Debug, Error)]
pub enum AnthropicMessagesError {
    #[error("base_url cannot be empty")]
    EmptyBaseUrl,
    #[error("model cannot be empty")]
    EmptyModel,
    #[error("failed to build HTTP client: {0}")]
    ClientBuild(#[from] reqwest::Error),
}

/// Anthropic Messages API streaming provider (`POST {base_url}/messages`).
#[derive(Debug, Clone)]
pub struct AnthropicMessagesProvider {
    client: reqwest::Client,
    base_url: String,
    model: String,
    api_key: Option<String>,
    idle_timeout: Duration,
    max_tokens: u32,
}

impl AnthropicMessagesProvider {
    pub fn new(
        base_url: String,
        model: String,
        api_key: Option<String>,
        idle_timeout: Duration,
        max_tokens: u32,
    ) -> Result<Self, AnthropicMessagesError> {
        if base_url.trim().is_empty() {
            return Err(AnthropicMessagesError::EmptyBaseUrl);
        }
        if model.trim().is_empty() {
            return Err(AnthropicMessagesError::EmptyModel);
        }
        let client = build_http_client(&base_url)?;
        Ok(Self::new_with_client(
            client,
            base_url,
            model,
            api_key,
            idle_timeout,
            max_tokens,
        ))
    }

    pub fn new_with_client(
        client: reqwest::Client,
        base_url: String,
        model: String,
        api_key: Option<String>,
        idle_timeout: Duration,
        max_tokens: u32,
    ) -> Self {
        Self {
            client,
            base_url,
            model,
            api_key: api_key.filter(|k| !k.trim().is_empty()),
            idle_timeout,
            max_tokens: max_tokens.max(1),
        }
    }

    pub fn from_config(
        config: &AppConfig,
        max_tokens: u32,
    ) -> Result<Self, AnthropicMessagesError> {
        Self::new(
            config.base_url.clone(),
            config.model.clone(),
            config.api_key.clone(),
            config.idle_timeout,
            max_tokens,
        )
    }

    pub fn endpoint_url(&self) -> String {
        format!("{}/messages", self.base_url.trim_end_matches('/'))
    }
}

impl Provider for AnthropicMessagesProvider {
    fn name(&self) -> &'static str {
        "anthropic-messages"
    }

    fn stream_chat<'a>(
        &'a self,
        messages: Vec<ChatMessage>,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        self.stream_chat_with_tools(messages, Vec::new(), None, tx, cancel)
    }

    fn stream_chat_with_tools<'a>(
        &'a self,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinitionSpec>,
        tool_choice: Option<String>,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        self.stream_chat_with_options(
            messages,
            tools,
            tool_choice,
            ChatRequestOptions::default(),
            tx,
            cancel,
        )
    }

    fn stream_chat_with_options<'a>(
        &'a self,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinitionSpec>,
        tool_choice: Option<String>,
        options: ChatRequestOptions,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let endpoint = self.endpoint_url();
            let (system, mapped_messages) =
                map_messages_to_anthropic(&messages, options.attachments_dir.as_deref());
            let mapped_tools = map_tools(&tools);
            let mapped_choice = if tools.is_empty() {
                None
            } else {
                map_tool_choice(tool_choice.as_deref())
            };

            // Deliberately ignore `options.reasoning_effort` and never inject `thinking`.
            // The core does not echo Anthropic's private signed thinking blocks back across
            // turns, so enabling extended thinking here would trigger HTTP 400 on multi-step
            // tool_use without model-specific hardcoding.
            let _ = options.reasoning_effort;

            let payload = AnthropicRequest {
                model: &self.model,
                max_tokens: self.max_tokens,
                system,
                messages: mapped_messages,
                stream: true,
                tools: mapped_tools,
                tool_choice: mapped_choice,
            };

            let Some(resp) = send_with_pre_delta_retry(
                || {
                    let mut req = self
                        .client
                        .post(&endpoint)
                        .header("anthropic-version", ANTHROPIC_VERSION)
                        .json(&payload);
                    if let Some(key) = self.api_key.as_deref().filter(|k| !k.trim().is_empty()) {
                        req = req.header("x-api-key", key);
                    }
                    req
                },
                self.idle_timeout,
                &tx,
                &cancel,
            )
            .await
            else {
                return;
            };

            handle_sse_stream(resp, self.idle_timeout, &tx, &cancel).await;
        })
    }
}

#[derive(Serialize, Clone, Copy)]
struct CacheControl {
    #[serde(rename = "type")]
    kind: &'static str,
}

const EPHEMERAL_CACHE: CacheControl = CacheControl { kind: "ephemeral" };

#[derive(Serialize)]
struct AnthropicSystemBlock {
    #[serde(rename = "type")]
    kind: &'static str,
    text: String,
    cache_control: CacheControl,
}

#[derive(Serialize)]
struct AnthropicRequest<'a> {
    model: &'a str,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<Vec<AnthropicSystemBlock>>,
    messages: Vec<AnthropicMessage>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<AnthropicToolSpec>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<Value>,
}

#[derive(Serialize)]
struct AnthropicMessage {
    role: &'static str,
    content: Vec<Value>,
}

#[derive(Serialize)]
struct AnthropicToolSpec {
    name: String,
    description: String,
    input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

fn map_tools(tools: &[ToolDefinitionSpec]) -> Option<Vec<AnthropicToolSpec>> {
    if tools.is_empty() {
        return None;
    }
    let mut specs: Vec<AnthropicToolSpec> = tools
        .iter()
        .map(|t| AnthropicToolSpec {
            name: t.function.name.clone(),
            description: t.function.description.clone(),
            input_schema: t.function.parameters.clone(),
            cache_control: None,
        })
        .collect();
    if let Some(last) = specs.last_mut() {
        last.cache_control = Some(EPHEMERAL_CACHE);
    }
    Some(specs)
}

fn map_tool_choice(choice: Option<&str>) -> Option<Value> {
    match choice.map(str::trim) {
        Some("auto") => Some(json!({ "type": "auto" })),
        Some("none") => Some(json!({ "type": "none" })),
        Some("required") => Some(json!({ "type": "any" })),
        _ => None,
    }
}

fn map_messages_to_anthropic(
    messages: &[ChatMessage],
    attachments_dir: Option<&Path>,
) -> (Option<Vec<AnthropicSystemBlock>>, Vec<AnthropicMessage>) {
    let mut system_parts = Vec::new();
    let mut out_messages: Vec<AnthropicMessage> = Vec::new();

    for msg in messages {
        let (role, mut blocks): (&'static str, Vec<Value>) = match msg.role {
            Role::System => {
                if !msg.content.trim().is_empty() {
                    system_parts.push(msg.content.as_str());
                }
                continue;
            }
            Role::User => {
                let resolved = resolve_user_message_attachments(
                    &msg.content,
                    &msg.attachments,
                    attachments_dir,
                );
                let mut blocks = Vec::with_capacity(1 + resolved.images.len());
                if !resolved.text.is_empty() || resolved.images.is_empty() {
                    blocks.push(json!({ "type": "text", "text": resolved.text }));
                }
                for img in resolved.images {
                    blocks.push(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": img.mime_type,
                            "data": img.base64,
                        },
                    }));
                }
                ("user", blocks)
            }
            Role::Assistant => {
                let mut blocks = Vec::new();
                if !msg.content.is_empty() {
                    blocks.push(json!({ "type": "text", "text": msg.content }));
                }
                if let Some(calls) = &msg.tool_calls {
                    for call in calls {
                        let input = serde_json::from_str::<Value>(&call.function.arguments)
                            .ok()
                            .filter(Value::is_object)
                            .unwrap_or_else(|| {
                                if call.function.arguments.trim().is_empty() {
                                    json!({})
                                } else {
                                    Value::String(call.function.arguments.clone())
                                }
                            });
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": call.id,
                            "name": call.function.name,
                            "input": input,
                        }));
                    }
                }
                if blocks.is_empty() {
                    continue;
                }
                ("assistant", blocks)
            }
            Role::Tool => {
                let tool_use_id = msg.tool_call_id.as_deref().unwrap_or("");
                if msg.attachments.is_empty() {
                    (
                        "user",
                        vec![json!({
                            "type": "tool_result",
                            "tool_use_id": tool_use_id,
                            "content": msg.content,
                        })],
                    )
                } else {
                    let (images, notes) = collect_inline_images(&msg.attachments, attachments_dir);
                    let mut combined_text = msg.content.clone();
                    if !notes.is_empty() {
                        if !combined_text.is_empty() {
                            combined_text.push('\n');
                        }
                        combined_text.push_str(&notes.join("\n"));
                    }
                    if images.is_empty() {
                        (
                            "user",
                            vec![json!({
                                "type": "tool_result",
                                "tool_use_id": tool_use_id,
                                "content": combined_text,
                            })],
                        )
                    } else {
                        let mut blocks = Vec::with_capacity(1 + images.len());
                        if !combined_text.is_empty() {
                            blocks.push(json!({
                                "type": "text",
                                "text": combined_text,
                            }));
                        }
                        for img in images {
                            blocks.push(json!({
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": img.mime_type,
                                    "data": img.base64,
                                },
                            }));
                        }
                        (
                            "user",
                            vec![json!({
                                "type": "tool_result",
                                "tool_use_id": tool_use_id,
                                "content": blocks,
                            })],
                        )
                    }
                }
            }
        };

        if let Some(last) = out_messages.last_mut() {
            if last.role == role {
                last.content.append(&mut blocks);
                continue;
            }
        }
        out_messages.push(AnthropicMessage {
            role,
            content: blocks,
        });
    }

    if out_messages.len() >= 2 {
        let target_idx = out_messages.len() - 2;
        if let Some(last_block) = out_messages[target_idx]
            .content
            .last_mut()
            .and_then(|v| v.as_object_mut())
        {
            last_block.insert("cache_control".to_string(), json!({ "type": "ephemeral" }));
        }
    }

    let system = if system_parts.is_empty() {
        None
    } else {
        Some(vec![AnthropicSystemBlock {
            kind: "text",
            text: system_parts.join("\n\n"),
            cache_control: EPHEMERAL_CACHE,
        }])
    };
    (system, out_messages)
}

#[derive(Debug)]
struct AnthropicToolBuffer {
    id: String,
    name: String,
    partial_json: String,
}

impl AnthropicToolBuffer {
    fn into_tool_call(self) -> ToolCall {
        ToolCall {
            id: self.id,
            kind: "function".to_string(),
            function: ToolCallFunction {
                name: self.name,
                arguments: self.partial_json,
            },
        }
    }
}

fn into_tool_calls(tool_blocks: BTreeMap<usize, AnthropicToolBuffer>) -> Vec<ToolCall> {
    tool_blocks
        .into_values()
        .map(AnthropicToolBuffer::into_tool_call)
        .collect()
}

async fn handle_sse_stream(
    resp: reqwest::Response,
    idle_timeout: Duration,
    tx: &mpsc::Sender<StreamEvent>,
    cancel: &CancellationToken,
) {
    let timed_bytes = idle_timed_bytes_stream(resp.bytes_stream(), idle_timeout);
    let mut sse_stream = Box::pin(timed_bytes.eventsource());

    let mut saw_visible_delta = false;
    let mut tool_blocks: BTreeMap<usize, AnthropicToolBuffer> = BTreeMap::new();
    let mut last_stop_reason: Option<String> = None;
    let mut usage: Option<TokenUsage> = None;

    loop {
        let next_ev = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = tx.closed() => return,
            item = sse_stream.next() => item,
        };

        match next_ev {
            Some(Ok(sse)) => {
                let data = sse.data.trim();
                if data.is_empty() {
                    continue;
                }

                let val: Value = match serde_json::from_str(data) {
                    Ok(v) => v,
                    Err(err) => {
                        tracing::debug!(error = %err, "ignoring malformed Anthropic SSE JSON frame");
                        continue;
                    }
                };

                let ev_type = val
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or_else(|| sse.event.trim());

                match ev_type {
                    "ping" | "content_block_stop" => {}
                    "message_start" => {
                        if let Some(u) = val.pointer("/message/usage") {
                            merge_anthropic_usage(&mut usage, u);
                        }
                    }
                    "content_block_start" => {
                        let index = val
                            .get("index")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as usize;
                        if let Some(cb) = val.get("content_block") {
                            match cb.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                                "thinking" => {
                                    if let Some(text) = cb
                                        .get("thinking")
                                        .and_then(|v| v.as_str())
                                        .filter(|s| !s.is_empty())
                                    {
                                        saw_visible_delta = true;
                                        if !send_event(
                                            tx,
                                            cancel,
                                            StreamEvent::ReasoningDelta {
                                                text: text.to_string(),
                                            },
                                        )
                                        .await
                                        {
                                            return;
                                        }
                                    }
                                }
                                "text" => {
                                    if let Some(text) = cb
                                        .get("text")
                                        .and_then(|v| v.as_str())
                                        .filter(|s| !s.is_empty())
                                    {
                                        saw_visible_delta = true;
                                        if !send_event(
                                            tx,
                                            cancel,
                                            StreamEvent::ContentDelta {
                                                text: text.to_string(),
                                            },
                                        )
                                        .await
                                        {
                                            return;
                                        }
                                    }
                                }
                                "tool_use" => {
                                    let id = cb
                                        .get("id")
                                        .and_then(|v| v.as_str())
                                        .filter(|s| !s.trim().is_empty())
                                        .map(str::to_string)
                                        .unwrap_or_else(|| format!("toolu_idx_{index}"));
                                    let name = cb
                                        .get("name")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    tool_blocks.insert(
                                        index,
                                        AnthropicToolBuffer {
                                            id,
                                            name,
                                            partial_json: String::new(),
                                        },
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                    "content_block_delta" => {
                        let index = val
                            .get("index")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as usize;
                        if let Some(delta) = val.get("delta") {
                            match delta.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                                "thinking_delta" => {
                                    if let Some(text) = delta
                                        .get("thinking")
                                        .and_then(|v| v.as_str())
                                        .filter(|s| !s.is_empty())
                                    {
                                        saw_visible_delta = true;
                                        if !send_event(
                                            tx,
                                            cancel,
                                            StreamEvent::ReasoningDelta {
                                                text: text.to_string(),
                                            },
                                        )
                                        .await
                                        {
                                            return;
                                        }
                                    }
                                }
                                "text_delta" => {
                                    if let Some(text) = delta
                                        .get("text")
                                        .and_then(|v| v.as_str())
                                        .filter(|s| !s.is_empty())
                                    {
                                        saw_visible_delta = true;
                                        if !send_event(
                                            tx,
                                            cancel,
                                            StreamEvent::ContentDelta {
                                                text: text.to_string(),
                                            },
                                        )
                                        .await
                                        {
                                            return;
                                        }
                                    }
                                }
                                "input_json_delta" => {
                                    if let Some(partial) =
                                        delta.get("partial_json").and_then(|v| v.as_str())
                                    {
                                        if let Some(buf) = tool_blocks.get_mut(&index) {
                                            buf.partial_json.push_str(partial);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    "message_delta" => {
                        if let Some(sr) = val
                            .pointer("/delta/stop_reason")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.trim().is_empty())
                        {
                            last_stop_reason = Some(sr.to_string());
                        }
                        if let Some(u) = val.get("usage") {
                            merge_anthropic_usage(&mut usage, u);
                        }
                    }
                    "message_stop" => {
                        let (intent, reason) = match last_stop_reason.as_deref() {
                            Some("tool_use") => (ProviderFinish::ToolCalls, String::new()),
                            Some("max_tokens") => (
                                ProviderFinish::Length,
                                "模型达到 max_tokens 上限导致 tool_use 参数被截断，已整批丢弃未执行"
                                    .to_string(),
                            ),
                            Some("end_turn") | Some("stop_sequence") | None => (
                                ProviderFinish::Stop,
                                "上游流在未声明 stop_reason=tool_use 时结束并包含工具调用，已整批丢弃未执行"
                                    .to_string(),
                            ),
                            Some("refusal") => (
                                ProviderFinish::Refusal,
                                "上游模型触发内容安全拒绝 (stop_reason=refusal)".to_string(),
                            ),
                            Some(other) => (
                                ProviderFinish::Error,
                                format!("上游提前终止生成 (stop_reason={other})"),
                            ),
                        };
                        let calls = into_tool_calls(tool_blocks);
                        let _ = finalize_provider_turn(tx, cancel, intent, calls, usage, saw_visible_delta, &reason).await;
                        return;
                    }
                    "error" => {
                        let msg = val
                            .pointer("/error/message")
                            .and_then(|v| v.as_str())
                            .or_else(|| val.get("message").and_then(|v| v.as_str()))
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or("上游 Anthropic 流返回错误");
                        let reason = if saw_visible_delta || !tool_blocks.is_empty() {
                            format!("上游流内报错: {msg}")
                        } else {
                            msg.to_string()
                        };
                        let calls = into_tool_calls(tool_blocks);
                        let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, calls, usage, saw_visible_delta, &reason).await;
                        return;
                    }
                    _ => {}
                }
            }
            Some(Err(EventStreamError::Transport(UpstreamStreamError::IdleTimeout))) => {
                let reason = if !tool_blocks.is_empty() {
                    "上游 Anthropic 流在 tool_use 传输期间空闲超时，已整批丢弃未执行".to_string()
                } else if saw_visible_delta {
                    "上游流式响应空闲超时".to_string()
                } else {
                    "等待上游流式响应超时".to_string()
                };
                let calls = into_tool_calls(tool_blocks);
                let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, calls, usage, saw_visible_delta, &reason).await;
                return;
            }
            Some(Err(EventStreamError::Transport(UpstreamStreamError::Transport(err)))) => {
                let reason = if !tool_blocks.is_empty() {
                    format!("上游流在 tool_use 传输期间中断，已整批丢弃未执行: {err}")
                } else if saw_visible_delta {
                    format!("上游流式传输中断: {err}")
                } else {
                    format!("读取上游响应流失败: {err}")
                };
                let calls = into_tool_calls(tool_blocks);
                let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, calls, usage, saw_visible_delta, &reason).await;
                return;
            }
            Some(Err(err)) => {
                let calls = into_tool_calls(tool_blocks);
                let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, calls, usage, saw_visible_delta, &format!("上游 SSE 流解析异常: {err}")).await;
                return;
            }
            None => {
                let reason = if !tool_blocks.is_empty() {
                    "上游 Anthropic 流在 tool_use 完成前意外断开，已整批丢弃未执行".to_string()
                } else if saw_visible_delta {
                    "上游流在收到 message_stop 前意外断开".to_string()
                } else {
                    "上游返回空流且未收到结束标记".to_string()
                };
                let calls = into_tool_calls(tool_blocks);
                let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, calls, usage, saw_visible_delta, &reason).await;
                return;
            }
        }
    }
}

fn merge_anthropic_usage(acc: &mut Option<TokenUsage>, u: &Value) {
    let incoming = TokenUsage {
        input_tokens: u.get("input_tokens").and_then(|v| v.as_u64()),
        output_tokens: u.get("output_tokens").and_then(|v| v.as_u64()),
        cache_read_tokens: u.get("cache_read_input_tokens").and_then(|v| v.as_u64()),
        cache_write_tokens: u
            .get("cache_creation_input_tokens")
            .and_then(|v| v.as_u64()),
    };
    if incoming.is_empty() {
        return;
    }
    let slot = acc.get_or_insert_with(TokenUsage::default);
    if incoming.input_tokens.is_some() {
        slot.input_tokens = incoming.input_tokens;
    }
    if incoming.output_tokens.is_some() {
        slot.output_tokens = incoming.output_tokens;
    }
    if incoming.cache_read_tokens.is_some() {
        slot.cache_read_tokens = incoming.cache_read_tokens;
    }
    if incoming.cache_write_tokens.is_some() {
        slot.cache_write_tokens = incoming.cache_write_tokens;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ReasoningEffort;
    use axum::{http::header, response::IntoResponse, routing::post, Json, Router};
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    async fn capture_request_body(effort: Option<ReasoningEffort>) -> Value {
        let captured = Arc::new(Mutex::new(None::<Value>));
        let captured_srv = Arc::clone(&captured);
        let app = Router::new().route(
            "/messages",
            post(move |Json(body): Json<Value>| {
                let captured_srv = Arc::clone(&captured_srv);
                async move {
                    *captured_srv.lock().unwrap() = Some(body);
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                    )
                        .into_response()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let cfg = AppConfig {
            provider: crate::config::ProviderKind::AnthropicMessages,
            base_url: format!("http://{addr}"),
            model: "claude-test".to_string(),
            api_key: Some("test-key".to_string()),
            idle_timeout: Duration::from_secs(10),
            ..AppConfig::default()
        };
        let provider = AnthropicMessagesProvider::from_config(&cfg, 4096).unwrap();
        let (tx, mut rx) = mpsc::channel(16);
        let opts = ChatRequestOptions {
            reasoning_effort: effort,
            ..ChatRequestOptions::default()
        };
        provider
            .stream_chat_with_options(
                vec![ChatMessage::user("hi")],
                Vec::new(),
                None,
                opts,
                tx,
                CancellationToken::new(),
            )
            .await;
        while rx.recv().await.is_some() {}
        srv.abort();
        let body = captured.lock().unwrap().take().expect("captured body");
        body
    }

    #[tokio::test]
    async fn reasoning_effort_never_injects_thinking_field() {
        for effort in [
            None,
            Some(ReasoningEffort::Off),
            Some(ReasoningEffort::Low),
            Some(ReasoningEffort::Medium),
            Some(ReasoningEffort::High),
        ] {
            let body = capture_request_body(effort).await;
            assert!(
                body.get("thinking").is_none(),
                "Anthropic request must never inject thinking for effort={effort:?}: {body}"
            );
        }
    }
}
