use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use eventsource_stream::{EventStreamError, Eventsource};
use futures::future::BoxFuture;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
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
use crate::think_parser::{ThinkSegment, ThinkTagParser};
use crate::tools::ToolDefinitionSpec;

/// Errors returned when constructing [`OpenAiChatProvider`].
#[derive(Debug, Error)]
pub enum OpenAiChatError {
    #[error("base_url cannot be empty")]
    EmptyBaseUrl,
    #[error("model cannot be empty")]
    EmptyModel,
    #[error("failed to build HTTP client: {0}")]
    ClientBuild(#[from] reqwest::Error),
}

/// OpenAI Chat Completions compatible streaming provider (local Strata & cloud APIs).
#[derive(Debug, Clone)]
pub struct OpenAiChatProvider {
    client: reqwest::Client,
    base_url: String,
    model: String,
    api_key: Option<String>,
    idle_timeout: Duration,
}

impl OpenAiChatProvider {
    /// Constructs a provider using a `reqwest::Client` configured for the target URL:
    /// - Loopback targets (`127.0.0.1`, `::1`, `localhost`) explicitly bypass system proxies (`no_proxy`).
    /// - Sets a 15s connect timeout and omits any short total request timeout (#22, #26).
    pub fn new(
        base_url: String,
        model: String,
        api_key: Option<String>,
        idle_timeout: Duration,
    ) -> Result<Self, OpenAiChatError> {
        if base_url.trim().is_empty() {
            return Err(OpenAiChatError::EmptyBaseUrl);
        }
        if model.trim().is_empty() {
            return Err(OpenAiChatError::EmptyModel);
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

    /// Constructs a provider with a caller-supplied [`reqwest::Client`] (useful for custom test harnesses).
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

    /// Constructs a provider from resolved [`AppConfig`].
    pub fn from_config(config: &AppConfig) -> Result<Self, OpenAiChatError> {
        Self::new(
            config.base_url.clone(),
            config.model.clone(),
            config.api_key.clone(),
            config.idle_timeout,
        )
    }

    /// Returns the configured endpoint URL (`{base_url}/chat/completions`).
    pub fn endpoint_url(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }
}

impl Provider for OpenAiChatProvider {
    fn name(&self) -> &'static str {
        "openai-chat"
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
            let stream = true;
            let mapped_messages =
                map_messages_to_openai_chat(&messages, options.attachments_dir.as_deref());
            let payload = ChatCompletionRequest {
                model: &self.model,
                messages: mapped_messages,
                stream,
                stream_options: stream.then_some(StreamOptions {
                    include_usage: true,
                }),
                tools: if tools.is_empty() {
                    None
                } else {
                    Some(tools.as_slice())
                },
                tool_choice: if tools.is_empty() {
                    None
                } else {
                    tool_choice.as_deref()
                },
                reasoning_effort: options
                    .reasoning_effort
                    .map(|effort| effort.openai_wire_value()),
            };

            let resp = match send_with_pre_delta_retry(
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
            {
                Some(resp) => resp,
                None => return,
            };

            let is_json = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|ct| ct.to_ascii_lowercase().contains("application/json"))
                .unwrap_or(false);

            if is_json {
                handle_non_streaming_json(resp, self.idle_timeout, &tx, &cancel).await;
                return;
            }

            handle_sse_stream(resp, self.idle_timeout, &tx, &cancel).await;
        })
    }
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Serialize)]
struct ChatCompletionRequest<'a> {
    model: &'a str,
    messages: Vec<Value>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'a [ToolDefinitionSpec]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'static str>,
}

fn map_messages_to_openai_chat(
    messages: &[ChatMessage],
    attachments_dir: Option<&Path>,
) -> Vec<Value> {
    let mut out = Vec::with_capacity(messages.len());
    let mut pending_tool_vision_parts: Vec<Value> = Vec::new();

    let flush_pending_vision = |out: &mut Vec<Value>, parts_buf: &mut Vec<Value>| {
        if parts_buf.is_empty() {
            return;
        }
        let mut parts = Vec::with_capacity(1 + parts_buf.len());
        parts.push(json!({
            "type": "text",
            "text": "[view_image 视觉观察，非客观验真源]",
        }));
        parts.append(parts_buf);
        out.push(json!({
            "role": "user",
            "content": parts,
        }));
    };

    for msg in messages {
        if msg.role != Role::Tool {
            flush_pending_vision(&mut out, &mut pending_tool_vision_parts);
        }

        match msg.role {
            Role::User => {
                let resolved = resolve_user_message_attachments(
                    &msg.content,
                    &msg.attachments,
                    attachments_dir,
                );
                if resolved.images.is_empty() {
                    out.push(json!({
                        "role": "user",
                        "content": resolved.text,
                    }));
                } else {
                    let mut parts = Vec::with_capacity(1 + resolved.images.len());
                    if !resolved.text.is_empty() {
                        parts.push(json!({
                            "type": "text",
                            "text": resolved.text,
                        }));
                    }
                    for img in resolved.images {
                        parts.push(json!({
                            "type": "image_url",
                            "image_url": {
                                "url": format!("data:{};base64,{}", img.mime_type, img.base64),
                            },
                        }));
                    }
                    out.push(json!({
                        "role": "user",
                        "content": parts,
                    }));
                }
            }
            Role::Tool => {
                let mut content_text = msg.content.clone();
                if !msg.attachments.is_empty() {
                    let (images, notes) = collect_inline_images(&msg.attachments, attachments_dir);
                    if !notes.is_empty() {
                        if !content_text.is_empty() {
                            content_text.push('\n');
                        }
                        content_text.push_str(&notes.join("\n"));
                    }
                    for img in images {
                        pending_tool_vision_parts.push(json!({
                            "type": "image_url",
                            "image_url": {
                                "url": format!("data:{};base64,{}", img.mime_type, img.base64),
                            },
                        }));
                    }
                }
                let mut obj = serde_json::Map::new();
                obj.insert("role".to_string(), Value::String("tool".to_string()));
                obj.insert("content".to_string(), Value::String(content_text));
                if let Some(call_id) = &msg.tool_call_id {
                    obj.insert("tool_call_id".to_string(), Value::String(call_id.clone()));
                }
                out.push(Value::Object(obj));
            }
            Role::System | Role::Assistant => {
                let mut obj = serde_json::Map::new();
                obj.insert(
                    "role".to_string(),
                    serde_json::to_value(msg.role).unwrap_or(Value::Null),
                );
                obj.insert("content".to_string(), Value::String(msg.content.clone()));
                if let Some(calls) = &msg.tool_calls {
                    obj.insert(
                        "tool_calls".to_string(),
                        serde_json::to_value(calls).unwrap_or(Value::Null),
                    );
                }
                if let Some(call_id) = &msg.tool_call_id {
                    obj.insert("tool_call_id".to_string(), Value::String(call_id.clone()));
                }
                out.push(Value::Object(obj));
            }
        }
    }

    flush_pending_vision(&mut out, &mut pending_tool_vision_parts);
    out
}

#[derive(Debug, Deserialize, Default)]
struct OpenAiUsage {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
    #[serde(default)]
    prompt_cache_hit_tokens: Option<u64>,
}

#[derive(Debug, Deserialize, Default)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
}

impl OpenAiUsage {
    fn into_token_usage(self) -> Option<TokenUsage> {
        let usage = TokenUsage {
            input_tokens: self.prompt_tokens,
            output_tokens: self.completion_tokens,
            cache_read_tokens: self
                .prompt_tokens_details
                .and_then(|d| d.cached_tokens)
                .or(self.prompt_cache_hit_tokens),
            cache_write_tokens: None,
        };
        if usage.is_empty() {
            None
        } else {
            Some(usage)
        }
    }
}

#[derive(Debug, Deserialize)]
struct NonStreamResponse {
    #[serde(default)]
    choices: Vec<NonStreamChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
    #[serde(default)]
    error: Option<UpstreamErrorPayload>,
}

#[derive(Debug, Deserialize)]
struct NonStreamChoice {
    #[serde(default)]
    message: Option<NonStreamMessage>,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct NonStreamMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<NonStreamToolCall>>,
}

#[derive(Debug, Deserialize)]
struct NonStreamToolCall {
    #[serde(default)]
    id: Option<String>,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    function: Option<NonStreamToolCallFunction>,
}

#[derive(Debug, Deserialize, Default)]
struct NonStreamToolCallFunction {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SseChunk {
    #[serde(default)]
    choices: Vec<SseChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
    #[serde(default)]
    error: Option<UpstreamErrorPayload>,
}

#[derive(Debug, Deserialize)]
struct SseChoice {
    #[serde(default)]
    delta: SseDelta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct SseDelta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<SseToolCallDelta>>,
}

#[derive(Debug, Deserialize, Default)]
struct SseToolCallDelta {
    #[serde(default)]
    index: usize,
    #[serde(default)]
    id: Option<String>,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    function: Option<SseToolCallFunctionDelta>,
}

#[derive(Debug, Deserialize, Default)]
struct SseToolCallFunctionDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Debug, Default)]
struct ToolCallBuffer {
    id: String,
    kind: String,
    name: String,
    arguments: String,
}

impl ToolCallBuffer {
    fn apply_delta(&mut self, delta: &SseToolCallDelta) {
        if let Some(id) = delta.id.as_deref().filter(|s| !s.is_empty()) {
            self.id = id.to_string();
        }
        if let Some(kind) = delta.kind.as_deref().filter(|s| !s.is_empty()) {
            self.kind = kind.to_string();
        }
        if let Some(func) = delta.function.as_ref() {
            if let Some(name) = func.name.as_deref().filter(|s| !s.is_empty()) {
                self.name = name.to_string();
            }
            if let Some(args) = func.arguments.as_deref() {
                self.arguments.push_str(args);
            }
        }
    }

    fn into_tool_call(self, index: usize) -> ToolCall {
        let id = if self.id.trim().is_empty() {
            format!("call_idx_{index}")
        } else {
            self.id
        };
        let kind = if self.kind.trim().is_empty() {
            "function".to_string()
        } else {
            self.kind
        };
        ToolCall {
            id,
            kind,
            function: ToolCallFunction {
                name: self.name,
                arguments: self.arguments,
            },
        }
    }
}

fn finalize_tool_call_buffers(buffers: BTreeMap<usize, ToolCallBuffer>) -> Vec<ToolCall> {
    buffers
        .into_iter()
        .map(|(index, buf)| buf.into_tool_call(index))
        .collect()
}

#[derive(Debug, Deserialize)]
struct UpstreamErrorPayload {
    #[serde(default)]
    message: Option<String>,
}

async fn handle_non_streaming_json(
    resp: reqwest::Response,
    idle_timeout: Duration,
    tx: &mpsc::Sender<StreamEvent>,
    cancel: &CancellationToken,
) {
    let mut body_bytes = Vec::new();
    let mut chunks = Box::pin(idle_timed_bytes_stream(resp.bytes_stream(), idle_timeout));
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = tx.closed() => return,
            next = chunks.next() => next,
        };
        match next {
            Some(Ok(chunk)) => body_bytes.extend_from_slice(&chunk),
            Some(Err(UpstreamStreamError::IdleTimeout)) => {
                let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, Vec::new(), None, false, "等待上游 JSON 响应超时").await;
                return;
            }
            Some(Err(UpstreamStreamError::Transport(err))) => {
                let reason = format!("读取上游 JSON 响应失败: {err}");
                let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, Vec::new(), None, false, &reason).await;
                return;
            }
            None => break,
        }
    }

    let parsed: NonStreamResponse = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(err) => {
            let reason = format!("解析上游 JSON 响应失败: {err}");
            let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, Vec::new(), None, false, &reason).await;
            return;
        }
    };

    let parsed_usage = parsed.usage.and_then(OpenAiUsage::into_token_usage);
    let Some(choice) = parsed.choices.into_iter().next() else {
        let detail = parsed
            .error
            .and_then(|e| e.message)
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| "上游 JSON 响应缺少 choices".to_string());
        let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, Vec::new(), parsed_usage, false, &detail).await;
        return;
    };

    let mut saw_visible_delta = false;
    let mut buffered_tool_calls: Vec<ToolCall> = Vec::new();
    if let Some(msg) = choice.message {
        let reasoning = msg
            .reasoning_content
            .filter(|s| !s.is_empty())
            .or_else(|| msg.reasoning.filter(|s| !s.is_empty()));
        if let Some(text) = reasoning {
            saw_visible_delta = true;
            if !send_event(tx, cancel, StreamEvent::ReasoningDelta { text }).await {
                return;
            }
        }

        if let Some(content) = msg.content.filter(|s| !s.is_empty()) {
            let mut parser = ThinkTagParser::new();
            let mut segments = parser.push_str(&content);
            segments.extend(parser.finish());
            if !emit_think_segments(tx, cancel, segments, &mut saw_visible_delta).await {
                return;
            }
        }

        if let Some(calls) = msg.tool_calls {
            for (idx, tc) in calls.into_iter().enumerate() {
                let id = tc
                    .id
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| format!("call_idx_{idx}"));
                let kind = tc
                    .kind
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "function".to_string());
                let func = tc.function.unwrap_or_default();
                buffered_tool_calls.push(ToolCall {
                    id,
                    kind,
                    function: ToolCallFunction {
                        name: func.name.unwrap_or_default(),
                        arguments: func.arguments.unwrap_or_default(),
                    },
                });
            }
        }
    }

    let (intent, reason) = match classify_finish_reason(choice.finish_reason.as_deref()) {
        FinishOutcome::None => (
            ProviderFinish::Stop,
            "上游非流式响应含未声明 finish_reason=tool_calls 的工具调用，已整批丢弃".to_string(),
        ),
        FinishOutcome::Done(finish) => (
            finish,
            match finish {
                ProviderFinish::Length => {
                    "上游达到长度上限导致 tool_calls 参数截断，已整批丢弃未执行".to_string()
                }
                _ => "上游返回 finish_reason=stop 但仍携带未完成的工具调用，已整批丢弃未执行"
                    .to_string(),
            },
        ),
        FinishOutcome::Other(raw) => (
            ProviderFinish::Error,
            format!("上游提前终止生成 (finish_reason={raw})"),
        ),
    };
    let _ = finalize_provider_turn(tx, cancel, intent, buffered_tool_calls, parsed_usage, saw_visible_delta, &reason).await;
}

async fn handle_sse_stream(
    resp: reqwest::Response,
    idle_timeout: Duration,
    tx: &mpsc::Sender<StreamEvent>,
    cancel: &CancellationToken,
) {
    let timed_bytes = idle_timed_bytes_stream(resp.bytes_stream(), idle_timeout);
    let mut sse_stream = Box::pin(timed_bytes.eventsource());

    let mut think_parser = ThinkTagParser::new();
    let mut saw_visible_delta = false;
    let mut tool_call_buffers: BTreeMap<usize, ToolCallBuffer> = BTreeMap::new();
    let mut latest_usage: Option<TokenUsage> = None;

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
                    tracing::debug!("skipping empty SSE data frame");
                    continue;
                }

                if data == "[DONE]" {
                    let tail = think_parser.finish();
                    if !emit_think_segments(tx, cancel, tail, &mut saw_visible_delta).await {
                        return;
                    }
                    let calls = finalize_tool_call_buffers(tool_call_buffers);
                    let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Stop, calls, latest_usage, saw_visible_delta, "流在收到 finish_reason=tool_calls 前收到 [DONE]，已整批丢弃未完成工具调用").await;
                    return;
                }

                let chunk: SseChunk = match serde_json::from_str(data) {
                    Ok(chunk) => chunk,
                    Err(err) => {
                        tracing::debug!(error = %err, "ignoring malformed/non-JSON SSE data frame");
                        continue;
                    }
                };

                if let Some(u) = chunk.usage.and_then(OpenAiUsage::into_token_usage) {
                    latest_usage = Some(u);
                }

                if chunk.choices.is_empty() {
                    if let Some(msg) = chunk
                        .error
                        .and_then(|e| e.message)
                        .filter(|m| !m.trim().is_empty())
                    {
                        let tail = think_parser.finish();
                        if !emit_think_segments(tx, cancel, tail, &mut saw_visible_delta).await {
                            return;
                        }
                        let reason = if saw_visible_delta || !tool_call_buffers.is_empty() {
                            format!("上游流内报错: {msg}")
                        } else {
                            msg
                        };
                        let calls = finalize_tool_call_buffers(tool_call_buffers);
                        let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, calls, latest_usage, saw_visible_delta, &reason).await;
                        return;
                    }
                    continue;
                }

                for choice in chunk.choices {
                    let reasoning = choice
                        .delta
                        .reasoning_content
                        .filter(|s| !s.is_empty())
                        .or_else(|| choice.delta.reasoning.filter(|s| !s.is_empty()));
                    if let Some(text) = reasoning {
                        saw_visible_delta = true;
                        if !send_event(tx, cancel, StreamEvent::ReasoningDelta { text }).await {
                            return;
                        }
                    }

                    if let Some(content) = choice.delta.content.filter(|s| !s.is_empty()) {
                        let segments = think_parser.push_str(&content);
                        if !emit_think_segments(tx, cancel, segments, &mut saw_visible_delta).await
                        {
                            return;
                        }
                    }

                    if let Some(tc_deltas) = choice.delta.tool_calls {
                        for tc_delta in tc_deltas {
                            tool_call_buffers
                                .entry(tc_delta.index)
                                .or_default()
                                .apply_delta(&tc_delta);
                        }
                    }

                    match classify_finish_reason(choice.finish_reason.as_deref()) {
                        FinishOutcome::None => {}
                        outcome => {
                            let tail = think_parser.finish();
                            if !emit_think_segments(tx, cancel, tail, &mut saw_visible_delta).await
                            {
                                return;
                            }
                            if latest_usage.is_none() {
                                latest_usage =
                                    await_trailing_usage(&mut sse_stream, tx, cancel).await;
                            }
                            let (intent, reason) = match outcome {
                                FinishOutcome::Done(ProviderFinish::Length) => (
                                    ProviderFinish::Length,
                                    "模型达到输出长度上限导致 tool_calls 参数被截断，已整批丢弃未执行"
                                        .to_string(),
                                ),
                                FinishOutcome::Done(ProviderFinish::Stop) => (
                                    ProviderFinish::Stop,
                                    "上游流在 finish_reason=stop 时仍携带未完成的工具调用，已整批丢弃未执行"
                                        .to_string(),
                                ),
                                FinishOutcome::Done(finish) => (finish, String::new()),
                                FinishOutcome::Other(raw) => (
                                    ProviderFinish::Error,
                                    format!("上游提前终止生成 (finish_reason={raw})"),
                                ),
                                FinishOutcome::None => unreachable!(),
                            };
                            let calls = finalize_tool_call_buffers(tool_call_buffers);
                            let _ = finalize_provider_turn(tx, cancel, intent, calls, latest_usage, saw_visible_delta, &reason).await;
                            return;
                        }
                    }
                }
            }
            Some(Err(EventStreamError::Transport(UpstreamStreamError::IdleTimeout))) => {
                let tail = think_parser.finish();
                if !emit_think_segments(tx, cancel, tail, &mut saw_visible_delta).await {
                    return;
                }
                let reason = if !tool_call_buffers.is_empty() {
                    "上游流式响应在 tool_calls 传输期间空闲超时，已整批丢弃未执行".to_string()
                } else if saw_visible_delta {
                    "上游流式响应空闲超时".to_string()
                } else {
                    "等待上游流式响应超时".to_string()
                };
                let calls = finalize_tool_call_buffers(tool_call_buffers);
                let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, calls, latest_usage, saw_visible_delta, &reason).await;
                return;
            }
            Some(Err(EventStreamError::Transport(UpstreamStreamError::Transport(err)))) => {
                let tail = think_parser.finish();
                if !emit_think_segments(tx, cancel, tail, &mut saw_visible_delta).await {
                    return;
                }
                let reason = if !tool_call_buffers.is_empty() {
                    format!("上游流在 tool_calls 传输期间中断，已整批丢弃未执行: {err}")
                } else if saw_visible_delta {
                    format!("上游流式传输中断: {err}")
                } else {
                    format!("读取上游响应流失败: {err}")
                };
                let calls = finalize_tool_call_buffers(tool_call_buffers);
                let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, calls, latest_usage, saw_visible_delta, &reason).await;
                return;
            }
            Some(Err(err)) => {
                let tail = think_parser.finish();
                if !emit_think_segments(tx, cancel, tail, &mut saw_visible_delta).await {
                    return;
                }
                let calls = finalize_tool_call_buffers(tool_call_buffers);
                let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, calls, latest_usage, saw_visible_delta, &format!("上游 SSE 流解析异常: {err}")).await;
                return;
            }
            None => {
                let tail = think_parser.finish();
                if !emit_think_segments(tx, cancel, tail, &mut saw_visible_delta).await {
                    return;
                }
                let reason = if !tool_call_buffers.is_empty() {
                    "上游流在 tool_calls 收到结束标记前意外断开，已整批丢弃未执行".to_string()
                } else if saw_visible_delta {
                    "上游流在收到结束标记前意外断开".to_string()
                } else {
                    "上游返回空流且未收到结束标记".to_string()
                };
                let calls = finalize_tool_call_buffers(tool_call_buffers);
                let _ = finalize_provider_turn(tx, cancel, ProviderFinish::Error, calls, latest_usage, saw_visible_delta, &reason).await;
                return;
            }
        }
    }
}

enum FinishOutcome {
    None,
    Done(ProviderFinish),
    Other(String),
}

/// Briefly drains immediate post-`finish_reason` SSE frames (up to 50ms total) so
/// cloud OpenAI/DeepSeek `choices: [], usage: {...}` chunks arriving right before `[DONE]`
/// are captured without stalling keep-open local endpoints.
async fn await_trailing_usage<S, E>(
    sse_stream: &mut S,
    tx: &mpsc::Sender<StreamEvent>,
    cancel: &CancellationToken,
) -> Option<TokenUsage>
where
    S: futures::Stream<Item = Result<eventsource_stream::Event, E>> + Unpin,
{
    let deadline = tokio::time::Instant::now() + Duration::from_millis(50);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let next_ev = tokio::select! {
            biased;
            _ = cancel.cancelled() => return None,
            _ = tx.closed() => return None,
            res = tokio::time::timeout(remaining, sse_stream.next()) => match res {
                Ok(item) => item,
                Err(_) => return None,
            }
        };
        match next_ev {
            Some(Ok(sse)) => {
                let data = sse.data.trim();
                if data.is_empty() {
                    continue;
                }
                if data == "[DONE]" {
                    return None;
                }
                if let Ok(chunk) = serde_json::from_str::<SseChunk>(data) {
                    if let Some(u) = chunk.usage.and_then(OpenAiUsage::into_token_usage) {
                        return Some(u);
                    }
                }
            }
            Some(Err(_)) | None => return None,
        }
    }
}

fn classify_finish_reason(raw: Option<&str>) -> FinishOutcome {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return FinishOutcome::None;
    };
    match trimmed {
        "stop" => FinishOutcome::Done(ProviderFinish::Stop),
        "length" => FinishOutcome::Done(ProviderFinish::Length),
        "tool_calls" | "function_call" => FinishOutcome::Done(ProviderFinish::ToolCalls),
        other => FinishOutcome::Other(other.to_string()),
    }
}

async fn emit_think_segments(
    tx: &mpsc::Sender<StreamEvent>,
    cancel: &CancellationToken,
    segments: Vec<ThinkSegment>,
    saw_visible_delta: &mut bool,
) -> bool {
    for seg in segments {
        let ev = match seg {
            ThinkSegment::Reasoning(text) if !text.is_empty() => {
                *saw_visible_delta = true;
                StreamEvent::ReasoningDelta { text }
            }
            ThinkSegment::Content(text) if !text.is_empty() => {
                *saw_visible_delta = true;
                StreamEvent::ContentDelta { text }
            }
            _ => continue,
        };
        if !send_event(tx, cancel, ev).await {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::FinishReason;
    use axum::body::Body;
    use axum::http::{header, HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::Router;
    use bytes::Bytes;
    use futures::StreamExt;
    use tokio::net::TcpListener;

    async fn spawn_mock_openai<F, Fut>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(HeaderMap, Bytes) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = axum::response::Response> + Send + 'static,
    {
        let handler = std::sync::Arc::new(handler);
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |headers: HeaderMap, body: Bytes| {
                let h = std::sync::Arc::clone(&handler);
                async move { h(headers, body).await }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}/v1"), handle)
    }

    async fn run_stream(
        provider: &OpenAiChatProvider,
        messages: Vec<ChatMessage>,
    ) -> Vec<StreamEvent> {
        let (tx, mut rx) = mpsc::channel(64);
        let cancel = CancellationToken::new();
        provider.stream_chat(messages, tx, cancel).await;
        let mut out = Vec::new();
        while let Some(ev) = rx.recv().await {
            out.push(ev);
        }
        out
    }

    #[tokio::test]
    async fn sse_handles_crlf_no_space_split_chunks_comments_null_content_and_timings() {
        let (base_url, server) = spawn_mock_openai(|headers, body| async move {
            assert!(headers.get(header::AUTHORIZATION).is_none());
            let req_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(req_json["stream"], true);

            let chunks = vec![
                Ok::<_, std::io::Error>(Bytes::from_static(b": ping\r\n\r\n")),
                Ok(Bytes::from_static(
                    b"data:{\"choices\":[{\"delta\":{\"content\":null,\"reasoning_content\":\"\xe6\x80\x9d\xe8\x80\x83\"},\"finish_reason\":null}],\"timings\":{\"predicted_n\":1}}\r\n\r\n",
                )),
                Ok(Bytes::from_static(b"data:   \n\n")),
                Ok(Bytes::from_static(b"data: not-json-diagnostic\n\n")),
                Ok(Bytes::from_static(b"data: {\"choices\":[{\"delta\":{\"content\":\"<thi")),
                Ok(Bytes::from_static(
                    b"nk>\xe5\x86\x85\xe8\x81\x94</think>\xe6\xad\xa3\xe6\x96\x87\"},\"finish_reason\":null}]}\n\n",
                )),
                Ok(Bytes::from_static(b"data:[DONE]\r\n\r\n")),
            ];

            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                Body::from_stream(futures::stream::iter(chunks)),
            )
                .into_response()
        })
        .await;

        let provider = OpenAiChatProvider::new(
            base_url,
            "qwen4-35b-a3b-compact".into(),
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let events = run_stream(&provider, vec![ChatMessage::user("胸痛")]).await;

        let reasoning: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ReasoningDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let content: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ContentDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(reasoning, "思考内联");
        assert_eq!(content, "正文");
        assert_eq!(
            events.last(),
            Some(&StreamEvent::Done {
                finish_reason: FinishReason::Stop
            })
        );
        server.abort();
    }

    #[tokio::test]
    async fn keep_open_sse_exits_immediately_on_finish_reason_length() {
        let (base_url, server) = spawn_mock_openai(|headers, _| async move {
            assert_eq!(
                headers.get(header::AUTHORIZATION).unwrap().to_str().unwrap(),
                "Bearer sk-test"
            );
            let stream = futures::stream::once(async {
                Ok::<_, std::io::Error>(Bytes::from_static(
                    b"data: {\"choices\":[{\"delta\":{\"content\":\"\xe5\x8d\x8a\xe6\x88\xaa\xe6\x96\x87\xe6\x9c\xac\"},\"finish_reason\":\"length\"}]}\n\n",
                ))
            })
            .chain(futures::stream::pending());

            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                Body::from_stream(stream),
            )
                .into_response()
        })
        .await;

        let provider = OpenAiChatProvider::new(
            base_url,
            "deepseek-flash".into(),
            Some("sk-test".into()),
            Duration::from_secs(10),
        )
        .unwrap();

        let events = tokio::time::timeout(
            Duration::from_millis(500),
            run_stream(&provider, vec![ChatMessage::user("hi")]),
        )
        .await
        .expect("keep-open SSE should return without waiting for EOF");

        assert_eq!(
            events,
            vec![
                StreamEvent::ContentDelta {
                    text: "半截文本".to_string()
                },
                StreamEvent::Done {
                    finish_reason: FinishReason::Length
                }
            ]
        );
        server.abort();
    }

    #[tokio::test]
    async fn non_sse_json_fallback_emits_deltas_and_done() {
        let (base_url, server) = spawn_mock_openai(|_, _| async move {
            let body = r#"{"choices":[{"message":{"reasoning_content":"推理","content":"<think>补充</think>结论"},"finish_reason":"stop"}]}"#;
            let stream = futures::stream::iter(body.as_bytes().chunks(25)).then(|chunk| async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok::<_, std::io::Error>(Bytes::from_static(chunk))
            });
            (
                [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
                Body::from_stream(stream),
            )
                .into_response()
        })
        .await;

        let provider = OpenAiChatProvider::new(
            base_url,
            "test-model".into(),
            None,
            Duration::from_millis(300),
        )
        .unwrap();
        let events = run_stream(&provider, vec![ChatMessage::user("hi")]).await;

        assert_eq!(
            events,
            vec![
                StreamEvent::ReasoningDelta {
                    text: "推理".to_string()
                },
                StreamEvent::ReasoningDelta {
                    text: "补充".to_string()
                },
                StreamEvent::ContentDelta {
                    text: "结论".to_string()
                },
                StreamEvent::Done {
                    finish_reason: FinishReason::Stop
                }
            ]
        );
        server.abort();
    }

    #[tokio::test]
    async fn empty_eof_partial_eof_non_2xx_and_heartbeat_reset_idle_timeout() {
        // 1. Empty EOF -> Error
        let (empty_url, s1) = spawn_mock_openai(|_, _| async move {
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                Body::empty(),
            )
                .into_response()
        })
        .await;
        let p1 = OpenAiChatProvider::new(empty_url, "m".into(), None, Duration::from_secs(5))
            .unwrap();
        let e1 = run_stream(&p1, vec![ChatMessage::user("hi")]).await;
        assert!(matches!(e1.as_slice(), [StreamEvent::Error { .. }]));
        s1.abort();

        // 2. Partial EOF without [DONE] -> Interrupted
        let (partial_url, s2) = spawn_mock_openai(|_, _| async move {
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                Body::from("data: {\"choices\":[{\"delta\":{\"content\":\"一半\"}}]}\n\n"),
            )
                .into_response()
        })
        .await;
        let p2 = OpenAiChatProvider::new(partial_url, "m".into(), None, Duration::from_secs(5))
            .unwrap();
        let e2 = run_stream(&p2, vec![ChatMessage::user("hi")]).await;
        assert!(matches!(
            e2.as_slice(),
            [
                StreamEvent::ContentDelta { .. },
                StreamEvent::Interrupted { .. }
            ]
        ));
        s2.abort();

        // 3. Non-2xx -> Error with HTTP status
        let (err_url, s3) = spawn_mock_openai(|_, _| async move {
            (StatusCode::BAD_GATEWAY, "upstream crashed hard").into_response()
        })
        .await;
        let p3 =
            OpenAiChatProvider::new(err_url, "m".into(), None, Duration::from_secs(5)).unwrap();
        let e3 = run_stream(&p3, vec![ChatMessage::user("hi")]).await;
        match e3.as_slice() {
            [StreamEvent::Error { message }] => {
                assert!(message.contains("502"));
                assert!(message.contains("upstream crashed hard"));
            }
            other => panic!("unexpected events: {other:?}"),
        }
        s3.abort();

        // 4. Comment heartbeats reset idle_timeout (#7 + #22), then stall triggers timeout
        let (hb_url, s4) = spawn_mock_openai(|_, _| async move {
            let stream = futures::stream::unfold(0u8, |step| async move {
                match step {
                    0..=3 => {
                        tokio::time::sleep(Duration::from_millis(60)).await;
                        Some((Ok::<_, std::io::Error>(Bytes::from_static(b": ping\n\n")), step + 1))
                    }
                    4 => Some((
                        Ok(Bytes::from_static(
                            b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
                        )),
                        5,
                    )),
                    5 => {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        Some((Ok(Bytes::from_static(b"data: [DONE]\n\n")), 6))
                    }
                    _ => None,
                }
            });
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                Body::from_stream(stream),
            )
                .into_response()
        })
        .await;
        let p4 =
            OpenAiChatProvider::new(hb_url, "m".into(), None, Duration::from_millis(120)).unwrap();
        let e4 = run_stream(&p4, vec![ChatMessage::user("hi")]).await;
        assert_eq!(
            e4,
            vec![
                StreamEvent::ContentDelta {
                    text: "ok".to_string()
                },
                StreamEvent::Interrupted {
                    reason: "上游流式响应空闲超时".to_string()
                }
            ]
        );
        s4.abort();
    }

    #[tokio::test]
    async fn cancel_drops_pending_upstream_sse_stream_immediately() {
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
        let dropped_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(dropped_tx)));

        let (url, server) = spawn_mock_openai(move |_, _| {
            let dropped_tx = std::sync::Arc::clone(&dropped_tx);
            async move {
                struct NotifyOnDrop(Option<tokio::sync::oneshot::Sender<()>>);
                impl Drop for NotifyOnDrop {
                    fn drop(&mut self) {
                        if let Some(tx) = self.0.take() {
                            let _ = tx.send(());
                        }
                    }
                }
                let guard = NotifyOnDrop(dropped_tx.lock().unwrap().take());
                let stream = futures::stream::once(async move {
                    let _keep = &guard;
                    Ok::<_, std::io::Error>(Bytes::from_static(
                        b"data: {\"choices\":[{\"delta\":{\"content\":\"start\"}}]}\n\n",
                    ))
                })
                .chain(futures::stream::pending());

                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    Body::from_stream(stream),
                )
                    .into_response()
            }
        })
        .await;

        let config = AppConfig {
            port: 3000,
            provider: crate::config::ProviderKind::OpenAiChat,
            base_url: url,
            model: "test-model".to_string(),
            api_key_env: "OPENAI_API_KEY".to_string(),
            api_key: Some("   ".to_string()),
            idle_timeout: Duration::from_secs(30),
            ..AppConfig::default()
        };
        let provider = OpenAiChatProvider::from_config(&config).unwrap();
        assert_eq!(provider.name(), "openai-chat");

        let (tx, mut rx) = mpsc::channel(16);
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();

        let task = tokio::spawn(async move {
            provider
                .stream_chat(vec![ChatMessage::user("hi")], tx, cancel_clone)
                .await;
        });

        let first = rx.recv().await.unwrap();
        assert_eq!(
            first,
            StreamEvent::ContentDelta {
                text: "start".to_string()
            }
        );

        cancel.cancel();
        tokio::time::timeout(Duration::from_millis(300), task)
            .await
            .expect("provider task should exit immediately on cancel")
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_millis(300), dropped_rx).await;
        server.abort();
    }

    #[tokio::test]
    async fn reasoning_effort_maps_to_top_level_field_or_omits() {
        use crate::config::ReasoningEffort;
        use std::sync::{Arc, Mutex};

        async fn capture(effort: Option<ReasoningEffort>) -> Value {
            let captured = Arc::new(Mutex::new(None::<Value>));
            let captured_srv = Arc::clone(&captured);
            let (url, server) = spawn_mock_openai(move |_headers, body: Bytes| {
                let captured_srv = Arc::clone(&captured_srv);
                async move {
                    let parsed: Value = serde_json::from_slice(&body).unwrap();
                    *captured_srv.lock().unwrap() = Some(parsed);
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    )
                        .into_response()
                }
            })
            .await;

            let cfg = AppConfig {
                provider: crate::config::ProviderKind::OpenAiChat,
                base_url: url,
                model: "test-chat".to_string(),
                api_key: Some("test-key".to_string()),
                idle_timeout: Duration::from_secs(10),
                ..AppConfig::default()
            };
            let provider = OpenAiChatProvider::from_config(&cfg).unwrap();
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
            server.abort();
            let body = captured.lock().unwrap().take().expect("captured body");
            body
        }

        assert!(capture(None).await.get("reasoning_effort").is_none());
        assert_eq!(capture(Some(ReasoningEffort::Off)).await["reasoning_effort"], "none");
        assert_eq!(capture(Some(ReasoningEffort::Low)).await["reasoning_effort"], "low");
        assert_eq!(
            capture(Some(ReasoningEffort::Medium)).await["reasoning_effort"],
            "medium"
        );
        assert_eq!(capture(Some(ReasoningEffort::High)).await["reasoning_effort"], "high");
    }
}
