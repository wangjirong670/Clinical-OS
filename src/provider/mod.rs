use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::{AppConfig, ProviderKind, ReasoningEffort};
use crate::protocol::{ChatMessage, FinishReason, StreamEvent, TokenUsage, ToolCall};
use crate::tools::ToolDefinitionSpec;

use self::http_util::send_event;

pub mod anthropic_messages;
pub mod http_util;
pub mod mock;
pub mod models_probe;
pub mod openai_chat;
pub mod openai_responses;

/// Protocol-independent terminal intent passed to [`finalize_provider_turn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderFinish {
    ToolCalls,
    Stop,
    Length,
    Refusal,
    Error,
}

/// The only terminal dispatcher shared by all providers.
///
/// `reason` explains a non-normal ending (and a discarded tool batch).
/// Returns `false` when the receiver is closed or the turn is cancelled.
pub async fn finalize_provider_turn(
    tx: &mpsc::Sender<StreamEvent>,
    cancel: &CancellationToken,
    finish: ProviderFinish,
    pending_tools: Vec<ToolCall>,
    usage: Option<TokenUsage>,
    saw_visible_delta: bool,
    reason: &str,
) -> bool {
    let has_tools = !pending_tools.is_empty();
    if finish == ProviderFinish::ToolCalls
        && has_tools
        && !send_event(
            tx,
            cancel,
            StreamEvent::ToolCallCompleted {
                calls: pending_tools,
            },
        )
        .await
    {
        return false;
    }
    if let Some(usage) = usage.filter(|u| !u.is_empty()) {
        if !send_event(tx, cancel, StreamEvent::Usage { usage }).await {
            return false;
        }
    }
    let terminal = match finish {
        ProviderFinish::ToolCalls => StreamEvent::Done {
            finish_reason: FinishReason::ToolCalls,
        },
        ProviderFinish::Stop if !has_tools => StreamEvent::Done {
            finish_reason: FinishReason::Stop,
        },
        ProviderFinish::Length if !has_tools => StreamEvent::Done {
            finish_reason: FinishReason::Length,
        },
        ProviderFinish::Refusal | ProviderFinish::Error if !has_tools && !saw_visible_delta => {
            StreamEvent::Error {
                message: reason.to_string(),
            }
        }
        ProviderFinish::Stop | ProviderFinish::Length | ProviderFinish::Refusal | ProviderFinish::Error => {
            StreamEvent::Interrupted {
                reason: reason.to_string(),
            }
        }
    };
    send_event(tx, cancel, terminal).await
}

/// Builds the concrete [`Provider`] implementation from a validated [`AppConfig`].
pub fn build_provider_from_config(config: &AppConfig) -> Result<Arc<dyn Provider>, String> {
    match config.provider {
        ProviderKind::Mock => Ok(Arc::new(mock::MockProvider::new())),
        ProviderKind::OpenAiChat => openai_chat::OpenAiChatProvider::from_config(config)
            .map(|p| Arc::new(p) as Arc<dyn Provider>)
            .map_err(|err| err.to_string()),
        ProviderKind::OpenAiResponses => {
            openai_responses::OpenAiResponsesProvider::from_config(config)
                .map(|p| Arc::new(p) as Arc<dyn Provider>)
                .map_err(|err| err.to_string())
        }
        ProviderKind::AnthropicMessages => {
            anthropic_messages::AnthropicMessagesProvider::from_config(config, config.max_tokens)
                .map(|p| Arc::new(p) as Arc<dyn Provider>)
                .map_err(|err| err.to_string())
        }
    }
}

/// Optional per-request provider hints (e.g. prompt cache routing key, attachment directory,
/// and optional reasoning effort level).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatRequestOptions {
    pub cache_key: Option<String>,
    pub attachments_dir: Option<PathBuf>,
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Abstraction over an LLM streaming backend (`mock`, `openai-chat`,
/// `openai-responses`, and `anthropic-messages`).
///
/// # Streaming Contract
/// - Implementations stream `StreamEvent::ReasoningDelta` and `StreamEvent::ContentDelta`
///   frames through `tx` (bounded channel; callers should observe backpressure naturally).
/// - Unless `cancel` is triggered or `tx` is closed (receiver dropped), the provider **MUST**
///   emit exactly one terminal event before returning:
///   - `StreamEvent::Done { finish_reason }` on normal completion (`stop` or `length`),
///   - `StreamEvent::Interrupted { reason }` if the stream ended prematurely after visible deltas, or
///   - `StreamEvent::Error { message }` if an error occurred before any visible delta was sent.
/// - Implementations should `tokio::select!` with `cancel.cancelled()` and `tx.closed()` so
///   upstream HTTP streams are dropped promptly on client abort or server reset.
/// - Input `messages` contain only formal conversation messages (`system`, `user`, `assistant`
///   content); prior reasoning tokens are never fed back into subsequent turns.
pub trait Provider: Send + Sync {
    /// Returns the static identifier of this provider (e.g. `"mock"`, `"openai-chat"`).
    fn name(&self) -> &'static str;

    /// Streams a chat completion for `messages` into `tx` until completion or cancellation.
    fn stream_chat<'a>(
        &'a self,
        messages: Vec<ChatMessage>,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, ()>;

    /// Streams a chat completion with OpenAI-compatible function tool definitions
    /// and optional `tool_choice` (`"auto"`, `"none"`, etc.).
    fn stream_chat_with_tools<'a>(
        &'a self,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinitionSpec>,
        tool_choice: Option<String>,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        let _ = (tools, tool_choice);
        self.stream_chat(messages, tx, cancel)
    }

    /// Streams a chat completion with tools and per-request [`ChatRequestOptions`].
    /// Defaults to ignoring `options` and delegating to [`Provider::stream_chat_with_tools`].
    fn stream_chat_with_options<'a>(
        &'a self,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinitionSpec>,
        tool_choice: Option<String>,
        options: ChatRequestOptions,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        let _ = options;
        self.stream_chat_with_tools(messages, tools, tool_choice, tx, cancel)
    }
}
