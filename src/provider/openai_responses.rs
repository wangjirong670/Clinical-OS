use std::collections::HashMap;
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
use crate::config::{AppConfig, ReasoningEffort};
use crate::protocol::{
    ChatMessage, Role, StreamEvent, TokenUsage, ToolCall, ToolCallFunction,
};
use crate::provider::http_util::{
    build_http_client, idle_timed_bytes_stream, send_event, send_with_pre_delta_retry,
    UpstreamStreamError,
};
use crate::provider::{finalize_provider_turn, ChatRequestOptions, Provider, ProviderFinish};
use crate::tools::ToolDefinitionSpec;

/// Errors returned when constructing [`OpenAiResponsesProvider`].
#[derive(Debug, Error)]
pub enum OpenAiResponsesError {
    #[error("base_url cannot be empty")]
    EmptyBaseUrl,
    #[error("model cannot be empty")]
    EmptyModel,
    #[error("failed to build HTTP client: {0}")]
    ClientBuild(#[from] reqwest::Error),
}

/// OpenAI Responses API streaming provider (`POST {base_url}/responses`).
#[derive(Debug, Clone)]
pub struct OpenAiResponsesProvider {
    client: reqwest::Client,
    base_url: String,
    model: String,
    api_key: Option<String>,
    idle_timeout: Duration,
}

impl OpenAiResponsesProvider {
    pub fn new(
        base_url: String,
        model: String,
        api_key: Option<String>,
        idle_timeout: Duration,
    ) -> Result<Self, OpenAiResponsesError> {
        if base_url.trim().is_empty() {
            return Err(OpenAiResponsesError::EmptyBaseUrl);
        }
        if model.trim().is_empty() {
            return Err(OpenAiResponsesError::EmptyModel);
        }
        let client = build_http_client(&base_url)?;
        Ok(Self::new_with_client(
            client,
            base_url,
            model,
            api_key,
            idle_timeout,
        ))
    }

    pub fn new_with_client(
        client: reqwest::Client,
        base_url: String,
        model: String,
        api_key: Option<String>,
        idle_timeout: Duration,
    ) -> Self {
        Self {
            client,
            base_url,
            model,
            api_key: api_key.filter(|k| !k.trim().is_empty()),
            idle_timeout,
        }
    }

    pub fn from_config(config: &AppConfig) -> Result<Self, OpenAiResponsesError> {
        Self::new(
            config.base_url.clone(),
            config.model.clone(),
            config.api_key.clone(),
            config.idle_timeout,
        )
    }

    pub fn endpoint_url(&self) -> String {
        format!("{}/responses", self.base_url.trim_end_matches('/'))
    }
}

impl Provider for OpenAiResponsesProvider {
    fn name(&self) -> &'static str {
        "openai-responses"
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
            let (instructions, input) =
                map_messages_to_responses_input(&messages, options.attachments_dir.as_deref());
            let mapped_tools = map_tools(&tools);
            let cache_key = options
                .cache_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let payload = ResponsesRequest {
                model: &self.model,
                instructions,
                input,
                stream: true,
                tools: mapped_tools,
                tool_choice: if tools.is_empty() {
                    None
                } else {
                    tool_choice.as_deref()
                },
                prompt_cache_key: cache_key,
                reasoning: options.reasoning_effort.map(ResponsesReasoning::from),
            };

            let Some(resp) = send_with_pre_delta_retry(
                || {
                    let mut req = self.client.post(&endpoint).json(&payload);
                    if let Some(key) = self.api_key.as_deref().filter(|k| !k.trim().is_empty()) {
                        req = req.bearer_auth(key);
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

#[derive(Serialize)]
struct ResponsesReasoning {
    effort: &'static str,
}

impl From<ReasoningEffort> for ResponsesReasoning {
    fn from(effort: ReasoningEffort) -> Self {
        Self {
            effort: effort.openai_wire_value(),
        }
    }
}

#[derive(Serialize)]
struct ResponsesRequest<'a> {
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    input: Vec<Value>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<ResponsesToolSpec>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ResponsesReasoning>,
}

#[derive(Serialize)]
struct ResponsesToolSpec {
    #[serde(rename = "type")]
    kind: &'static str,
    name: String,
    description: String,
    parameters: Value,
}

fn map_tools(tools: &[ToolDefinitionSpec]) -> Option<Vec<ResponsesToolSpec>> {
    if tools.is_empty() {
        return None;
    }
    Some(
        tools
            .iter()
            .map(|t| ResponsesToolSpec {
                kind: "function",
                name: t.function.name.clone(),
                description: t.function.description.clone(),
                parameters: t.function.parameters.clone(),
            })
            .collect(),
    )
}

fn map_messages_to_responses_input(
    messages: &[ChatMessage],
    attachments_dir: Option<&Path>,
) -> (Option<String>, Vec<Value>) {
    let mut system_parts = Vec::new();
    let mut input = Vec::new();

    for msg in messages {
        match msg.role {
            Role::System => {
                if !msg.content.trim().is_empty() {
                    system_parts.push(msg.content.as_str());
                }
            }
            Role::User => {
                let resolved = resolve_user_message_attachments(
                    &msg.content,
                    &msg.attachments,
                    attachments_dir,
                );
                if resolved.images.is_empty() {
                    input.push(json!({
                        "role": "user",
                        "content": resolved.text,
                    }));
                } else {
                    let mut parts = Vec::with_capacity(1 + resolved.images.len());
                    if !resolved.text.is_empty() {
                        parts.push(json!({
                            "type": "input_text",
                            "text": resolved.text,
                        }));
                    }
                    for img in resolved.images {
                        parts.push(json!({
                            "type": "input_image",
                            "image_url": format!("data:{};base64,{}", img.mime_type, img.base64),
                        }));
                    }
                    input.push(json!({
                        "role": "user",
                        "content": parts,
                    }));
                }
            }
            Role::Assistant => {
                let has_calls = msg.tool_calls.as_ref().is_some_and(|c| !c.is_empty());
                if !msg.content.is_empty() || !has_calls {
                    input.push(json!({
                        "role": "assistant",
                        "content": msg.content,
                    }));
                }
                if let Some(calls) = &msg.tool_calls {
                    for call in calls {
                        input.push(json!({
                            "type": "function_call",
                            "call_id": call.id,
                            "name": call.function.name,
                            "arguments": call.function.arguments,
                        }));
                    }
                }
            }
            Role::Tool => {
                if msg.attachments.is_empty() {
                    input.push(json!({
                        "type": "function_call_output",
                        "call_id": msg.tool_call_id.as_deref().unwrap_or(""),
                        "output": msg.content,
                    }));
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
                        input.push(json!({
                            "type": "function_call_output",
                            "call_id": msg.tool_call_id.as_deref().unwrap_or(""),
                            "output": combined_text,
                        }));
                    } else {
                        let mut parts = Vec::with_capacity(1 + images.len());
                        if !combined_text.is_empty() {
                            parts.push(json!({
                                "type": "input_text",
                                "text": combined_text,
                            }));
                        }
                        for img in images {
                            parts.push(json!({
                                "type": "input_image",
                                "image_url": format!("data:{};base64,{}", img.mime_type, img.base64),
                            }));
                        }
                        input.push(json!({
                            "type": "function_call_output",
                            "call_id": msg.tool_call_id.as_deref().unwrap_or(""),
                            "output": parts,
                        }));
                    }
                }
            }
        }
    }

    let instructions = if system_parts.is_empty() {
        None
    } else {
        Some(system_parts.join("\n\n"))
    };
    (instructions, input)
}

#[derive(Debug, Default)]
struct RespToolBuffer {
    item_id: String,
    call_id: String,
    name: String,
    arguments: String,
}

impl RespToolBuffer {
    fn into_tool_call(self, slot: usize) -> ToolCall {
        let id = if !self.call_id.trim().is_empty() {
            self.call_id
        } else if !self.item_id.trim().is_empty() {
            self.item_id
        } else {
            format!("call_idx_{slot}")
        };
        ToolCall {
            id,
            kind: "function".to_string(),
            function: ToolCallFunction {
                name: self.name,
                arguments: self.arguments,
            },
        }
    }
}

#[derive(Default)]
struct RespToolState {
    buffers: Vec<RespToolBuffer>,
    by_item_id: HashMap<String, usize>,
    by_output_index: HashMap<usize, usize>,
}

impl RespToolState {
    fn is_empty(&self) -> bool {
        self.buffers.is_empty()
    }

    fn locate_slot(&self, item_id: Option<&str>, output_index: Option<usize>) -> Option<usize> {
        if let Some(id) = item_id.filter(|s| !s.is_empty()) {
            if let Some(&slot) = self.by_item_id.get(id) {
                return Some(slot);
            }
        }
        if let Some(idx) = output_index {
            if let Some(&slot) = self.by_output_index.get(&idx) {
                return Some(slot);
            }
        }
        None
    }

    fn register_or_get(
        &mut self,
        item_id: Option<&str>,
        output_index: Option<usize>,
    ) -> usize {
        if let Some(slot) = self.locate_slot(item_id, output_index) {
            return slot;
        }
        let slot = self.buffers.len();
        self.buffers.push(RespToolBuffer {
            item_id: item_id.unwrap_or("").to_string(),
            ..Default::default()
        });
        if let Some(id) = item_id.filter(|s| !s.is_empty()) {
            self.by_item_id.insert(id.to_string(), slot);
        }
        if let Some(idx) = output_index {
            self.by_output_index.insert(idx, slot);
        }
        slot
    }

    fn into_tool_calls(self) -> Vec<ToolCall> {
        self.buffers
            .into_iter()
            .enumerate()
            .map(|(slot, buf)| buf.into_tool_call(slot))
            .collect()
    }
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
    let mut tool_state = RespToolState::default();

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
                if data == "[DONE]" {
                    let reason = if !tool_state.is_empty() {
                        "上游 Responses 流在收到 response.completed 前收到 [DONE]，已整批丢弃未完成工具调用".to_string()
                    } else if saw_visible_delta {
                        "上游 Responses 流在收到 response.completed 前收到 [DONE]".to_string()
                    } else {
                        "上游 Responses 流返回空响应".to_string()
                    };
                    let calls = tool_state.into_tool_calls();
                    let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, calls, None, saw_visible_delta, &reason).await;
                    return;
                }

                let val: Value = match serde_json::from_str(data) {
                    Ok(v) => v,
                    Err(err) => {
                        tracing::debug!(error = %err, "ignoring malformed Responses SSE JSON frame");
                        continue;
                    }
                };

                let ev_type = val
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or_else(|| sse.event.trim());

                match ev_type {
                    "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                        if let Some(text) = val
                            .get("delta")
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
                    "response.output_text.delta" => {
                        if let Some(text) = val
                            .get("delta")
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
                    "response.output_item.added" => {
                        if let Some(item) = val.get("item") {
                            if item.get("type").and_then(|v| v.as_str()) == Some("function_call") {
                                let item_id = item.get("id").and_then(|v| v.as_str());
                                let output_index = val
                                    .get("output_index")
                                    .and_then(|v| v.as_u64())
                                    .map(|n| n as usize);
                                let slot = tool_state.register_or_get(item_id, output_index);
                                let buf = &mut tool_state.buffers[slot];
                                if let Some(cid) = item.get("call_id").and_then(|v| v.as_str()) {
                                    if !cid.is_empty() {
                                        buf.call_id = cid.to_string();
                                    }
                                }
                                if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                                    if !name.is_empty() {
                                        buf.name = name.to_string();
                                    }
                                }
                                if let Some(args) = item.get("arguments").and_then(|v| v.as_str()) {
                                    if !args.is_empty() && buf.arguments.is_empty() {
                                        buf.arguments = args.to_string();
                                    }
                                }
                            }
                        }
                    }
                    "response.function_call_arguments.delta" => {
                        let item_id = val.get("item_id").and_then(|v| v.as_str());
                        let output_index = val
                            .get("output_index")
                            .and_then(|v| v.as_u64())
                            .map(|n| n as usize);
                        let delta = val.get("delta").and_then(|v| v.as_str()).unwrap_or("");
                        if !delta.is_empty() {
                            if let Some(slot) = tool_state.locate_slot(item_id, output_index) {
                                tool_state.buffers[slot].arguments.push_str(delta);
                            }
                        }
                    }
                    "response.function_call_arguments.done" => {
                        let item_id = val.get("item_id").and_then(|v| v.as_str());
                        let output_index = val
                            .get("output_index")
                            .and_then(|v| v.as_u64())
                            .map(|n| n as usize);
                        if let Some(slot) = tool_state.locate_slot(item_id, output_index) {
                            let buf = &mut tool_state.buffers[slot];
                            if let Some(args) = val.get("arguments").and_then(|v| v.as_str()) {
                                buf.arguments = args.to_string();
                            }
                            if let Some(name) = val
                                .get("name")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                            {
                                if buf.name.is_empty() {
                                    buf.name = name.to_string();
                                }
                            }
                        }
                    }
                    "response.output_item.done" => {
                        if let Some(item) = val.get("item") {
                            if item.get("type").and_then(|v| v.as_str()) == Some("function_call") {
                                let item_id = item.get("id").and_then(|v| v.as_str());
                                let output_index = val
                                    .get("output_index")
                                    .and_then(|v| v.as_u64())
                                    .map(|n| n as usize);
                                let slot = tool_state.register_or_get(item_id, output_index);
                                let buf = &mut tool_state.buffers[slot];
                                if buf.call_id.is_empty() {
                                    if let Some(cid) = item.get("call_id").and_then(|v| v.as_str())
                                    {
                                        buf.call_id = cid.to_string();
                                    }
                                }
                                if buf.name.is_empty() {
                                    if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                                        buf.name = name.to_string();
                                    }
                                }
                                if let Some(args) =
                                    item.get("arguments").and_then(|v| v.as_str())
                                {
                                    if !args.is_empty() {
                                        buf.arguments = args.to_string();
                                    }
                                }
                            }
                        }
                    }
                    "response.completed" => {
                        let usage = parse_responses_usage(&val);
                        let finish = if tool_state.is_empty() {
                            ProviderFinish::Stop
                        } else {
                            ProviderFinish::ToolCalls
                        };
                        let calls = tool_state.into_tool_calls();
                        let _ = finalize_provider_turn(tx, cancel, finish, calls, usage, saw_visible_delta, "").await;
                        return;
                    }
                    "response.incomplete" => {
                        let reason = val
                            .pointer("/response/incomplete_details/reason")
                            .and_then(|v| v.as_str());
                        let (finish, reason) = if reason == Some("content_filter") {
                            (
                                ProviderFinish::Refusal,
                                "上游 Responses 触发内容过滤 (content_filter)".to_string(),
                            )
                        } else {
                            (
                                ProviderFinish::Length,
                                "上游 Responses 达到输出上限 (incomplete)，已整批丢弃未完成工具调用"
                                    .to_string(),
                            )
                        };
                        let usage = parse_responses_usage(&val);
                        let calls = tool_state.into_tool_calls();
                        let _ = finalize_provider_turn(tx, cancel, finish, calls, usage, saw_visible_delta, &reason).await;
                        return;
                    }
                    "response.failed" | "error" => {
                        let msg = val
                            .pointer("/response/error/message")
                            .and_then(|v| v.as_str())
                            .or_else(|| val.pointer("/error/message").and_then(|v| v.as_str()))
                            .or_else(|| val.get("message").and_then(|v| v.as_str()))
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or("上游 Responses 流返回错误");
                        let reason = if saw_visible_delta || !tool_state.is_empty() {
                            format!("上游流内报错: {msg}")
                        } else {
                            msg.to_string()
                        };
                        let usage = parse_responses_usage(&val);
                        let calls = tool_state.into_tool_calls();
                        let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, calls, usage, saw_visible_delta, &reason).await;
                        return;
                    }
                    _ => {}
                }
            }
            Some(Err(EventStreamError::Transport(UpstreamStreamError::IdleTimeout))) => {
                let reason = if !tool_state.is_empty() {
                    "上游 Responses 流在工具调用传输期间空闲超时，已整批丢弃未执行".to_string()
                } else if saw_visible_delta {
                    "上游流式响应空闲超时".to_string()
                } else {
                    "等待上游流式响应超时".to_string()
                };
                let calls = tool_state.into_tool_calls();
                let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, calls, None, saw_visible_delta, &reason).await;
                return;
            }
            Some(Err(EventStreamError::Transport(UpstreamStreamError::Transport(err)))) => {
                let reason = if !tool_state.is_empty() {
                    format!("上游流在工具调用传输期间中断，已整批丢弃未执行: {err}")
                } else if saw_visible_delta {
                    format!("上游流式传输中断: {err}")
                } else {
                    format!("读取上游响应流失败: {err}")
                };
                let calls = tool_state.into_tool_calls();
                let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, calls, None, saw_visible_delta, &reason).await;
                return;
            }
            Some(Err(err)) => {
                let calls = tool_state.into_tool_calls();
                let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, calls, None, saw_visible_delta, &format!("上游 SSE 流解析异常: {err}")).await;
                return;
            }
            None => {
                let reason = if !tool_state.is_empty() {
                    "上游 Responses 流在工具调用完成前意外断开，已整批丢弃未执行".to_string()
                } else if saw_visible_delta {
                    "上游流在收到结束标记前意外断开".to_string()
                } else {
                    "上游返回空流且未收到结束标记".to_string()
                };
                let calls = tool_state.into_tool_calls();
                let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, calls, None, saw_visible_delta, &reason).await;
                return;
            }
        }
    }
}

fn parse_responses_usage(val: &Value) -> Option<TokenUsage> {
    let u = val.pointer("/response/usage")?;
    let usage = TokenUsage {
        input_tokens: u.get("input_tokens").and_then(|v| v.as_u64()),
        output_tokens: u.get("output_tokens").and_then(|v| v.as_u64()),
        cache_read_tokens: u
            .pointer("/input_tokens_details/cached_tokens")
            .and_then(|v| v.as_u64()),
        cache_write_tokens: None,
    };
    if usage.is_empty() {
        None
    } else {
        Some(usage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::header, response::IntoResponse, routing::post, Json, Router};
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    async fn capture_request_body(effort: Option<ReasoningEffort>) -> Value {
        let captured = Arc::new(Mutex::new(None::<Value>));
        let captured_srv = Arc::clone(&captured);
        let app = Router::new().route(
            "/responses",
            post(move |Json(body): Json<Value>| {
                let captured_srv = Arc::clone(&captured_srv);
                async move {
                    *captured_srv.lock().unwrap() = Some(body);
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        "data: {\"type\":\"response.completed\",\"response\":{}}\n\n",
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
            provider: crate::config::ProviderKind::OpenAiResponses,
            base_url: format!("http://{addr}"),
            model: "test-responses".to_string(),
            api_key: Some("test-key".to_string()),
            idle_timeout: Duration::from_secs(10),
            ..AppConfig::default()
        };
        let provider = OpenAiResponsesProvider::from_config(&cfg).unwrap();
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
    async fn reasoning_effort_maps_to_responses_reasoning_object_or_omits() {
        let none_body = capture_request_body(None).await;
        assert!(none_body.get("reasoning").is_none());

        assert_eq!(
            capture_request_body(Some(ReasoningEffort::Off)).await["reasoning"],
            json!({ "effort": "none" })
        );
        assert_eq!(
            capture_request_body(Some(ReasoningEffort::Low)).await["reasoning"],
            json!({ "effort": "low" })
        );
        assert_eq!(
            capture_request_body(Some(ReasoningEffort::Medium)).await["reasoning"],
            json!({ "effort": "medium" })
        );
        assert_eq!(
            capture_request_body(Some(ReasoningEffort::High)).await["reasoning"],
            json!({ "effort": "high" })
        );
    }
}
