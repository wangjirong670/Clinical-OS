use std::time::Duration;

use futures::future::BoxFuture;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::ReasoningEffort;
use crate::protocol::{
    ChatMessage, FinishReason, Role, StreamEvent, ToolCall, ToolCallFunction,
};
use crate::provider::{ChatRequestOptions, Provider};
use crate::tools::ToolDefinitionSpec;

const DEFAULT_CHUNK_DELAY: Duration = Duration::from_millis(35);
const DEFAULT_SLOW_CHUNK_DELAY: Duration = Duration::from_millis(120);

/// Deterministic local mock provider for offline verification and unit/integration tests.
#[derive(Debug, Clone)]
pub struct MockProvider {
    chunk_delay: Duration,
    #[allow(dead_code)]
    slow_delay: Duration,
}

impl Default for MockProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl MockProvider {
    /// Creates a [`MockProvider`] with realistic interactive streaming delays (35ms normal, 120ms slow).
    pub fn new() -> Self {
        Self {
            chunk_delay: DEFAULT_CHUNK_DELAY,
            slow_delay: DEFAULT_SLOW_CHUNK_DELAY,
        }
    }

    /// Creates a [`MockProvider`] with a uniform per-chunk delay (use `Duration::ZERO` for fast unit tests).
    pub fn with_delay(delay: Duration) -> Self {
        Self {
            chunk_delay: delay,
            slow_delay: delay,
        }
    }

    /// Creates a [`MockProvider`] with distinct normal and slow-scenario delays.
    pub fn with_delays(chunk_delay: Duration, slow_delay: Duration) -> Self {
        Self {
            chunk_delay,
            slow_delay,
        }
    }
}

impl Provider for MockProvider {
    fn name(&self) -> &'static str {
        "mock"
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
        _tool_choice: Option<String>,
        options: ChatRequestOptions,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let effort = options.reasoning_effort;
            let history_turns = messages.len();
            let last_user = messages
                .iter()
                .rev()
                .find(|m| m.role == Role::User)
                .map(|m| m.content.as_str())
                .unwrap_or("");
            let lower = last_user.to_ascii_lowercase();

            if !tools.is_empty() && lower.contains("[tool-calc]") {
                if let Some(tool_msg) = messages.last().filter(|m| m.role == Role::Tool) {
                    if effort != Some(ReasoningEffort::Off) {
                        let _ = send_with_delay(
                            &tx,
                            &cancel,
                            self.chunk_delay,
                            StreamEvent::ReasoningDelta {
                                text: "已收到 calc 工具的确定性计算结果，整理结论。\n".to_string(),
                            },
                        )
                        .await;
                    }
                    let _ = send_with_delay(
                        &tx,
                        &cancel,
                        self.chunk_delay,
                        StreamEvent::ContentDelta {
                            text: format!("根据确定性算术工具复核：{}", tool_msg.content),
                        },
                    )
                    .await;
                    let _ = send_event(
                        &tx,
                        &cancel,
                        StreamEvent::Done {
                            finish_reason: FinishReason::Stop,
                        },
                    )
                    .await;
                    return;
                }

                if effort != Some(ReasoningEffort::Off) {
                    let _ = send_with_delay(
                        &tx,
                        &cancel,
                        self.chunk_delay,
                        StreamEvent::ReasoningDelta {
                            text: "调用 calc 工具精确计算 JOA 改善率。\n".to_string(),
                        },
                    )
                    .await;
                }
                let calls = vec![ToolCall {
                    id: "call_mock_calc_1".to_string(),
                    kind: "function".to_string(),
                    function: ToolCallFunction {
                        name: "calc".to_string(),
                        arguments: serde_json::json!({
                            "expression": "(3+4+2+2+1+3 - (2+2+1+1+1+2)) / (17 - 9) * 100",
                            "precision": 1
                        })
                        .to_string(),
                    },
                }];
                let _ = send_event(&tx, &cancel, StreamEvent::ToolCallCompleted { calls }).await;
                let _ = send_event(
                    &tx,
                    &cancel,
                    StreamEvent::Done {
                        finish_reason: FinishReason::ToolCalls,
                    },
                )
                .await;
                return;
            }

            let reasoning = match effort {
                None => Some(format!(
                    "正在审阅当前上下文（history_turns={history_turns}），整理临床沟通要点。\n"
                )),
                Some(ReasoningEffort::Off) => None,
                Some(ReasoningEffort::Low) => Some(format!(
                    "[reasoning_effort=low] 快速核对当前上下文（history_turns={history_turns}）并给出要点。\n"
                )),
                Some(ReasoningEffort::Medium) => Some(format!(
                    "[reasoning_effort=medium] 分步梳理当前上下文（history_turns={history_turns}），核对关键临床依据与不确定项。\n"
                )),
                Some(ReasoningEffort::High) => Some(format!(
                    "[reasoning_effort=high] 深度复核当前上下文（history_turns={history_turns}），逐项核查证据链、禁忌症与替代鉴别。\n"
                )),
            };
            if let Some(text) = reasoning {
                if !send_with_delay(
                    &tx,
                    &cancel,
                    self.chunk_delay,
                    StreamEvent::ReasoningDelta { text },
                )
                .await
                {
                    return;
                }
            }

            let effort_suffix = match effort {
                None => String::new(),
                Some(e) => format!("（reasoning_effort={}）", e.as_str()),
            };
            let content_chunks = [
                format!("【Mock 临床助手】已接收你的消息：「{last_user}」（history_turns={history_turns}）。\n"),
                format!("当前为离线 Mock 测试通道（`--provider mock`）{effort_suffix}。"),
            ];
            for chunk in content_chunks {
                if !send_with_delay(&tx, &cancel, self.chunk_delay, StreamEvent::ContentDelta { text: chunk }).await {
                    return;
                }
            }

            let _ = send_event(
                &tx,
                &cancel,
                StreamEvent::Done {
                    finish_reason: FinishReason::Stop,
                },
            )
            .await;
        })
    }
}

async fn sleep_or_cancel(delay: Duration, cancel: &CancellationToken) -> bool {
    if delay.is_zero() {
        return !cancel.is_cancelled();
    }
    tokio::select! {
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(delay) => true,
    }
}

async fn send_event(
    tx: &mpsc::Sender<StreamEvent>,
    cancel: &CancellationToken,
    event: StreamEvent,
) -> bool {
    if cancel.is_cancelled() {
        return false;
    }
    tokio::select! {
        _ = cancel.cancelled() => false,
        res = tx.send(event) => res.is_ok(),
    }
}

async fn send_with_delay(
    tx: &mpsc::Sender<StreamEvent>,
    cancel: &CancellationToken,
    delay: Duration,
    event: StreamEvent,
) -> bool {
    if !sleep_or_cancel(delay, cancel).await {
        return false;
    }
    send_event(tx, cancel, event).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn default_response_emits_reasoning_content_and_done() {
        let provider = MockProvider::with_delay(Duration::ZERO);
        let messages = vec![
            ChatMessage::user("第一轮：头晕两天"),
            ChatMessage::assistant("已记录头晕两天"),
            ChatMessage::user("第二轮：伴恶心"),
        ];
        let (tx, mut rx) = mpsc::channel(32);
        provider
            .stream_chat(messages, tx, CancellationToken::new())
            .await;

        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        assert!(events
            .iter()
            .any(|e| matches!(e, StreamEvent::ReasoningDelta { .. })));
        let content: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ContentDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(content.contains("第二轮：伴恶心"));
        assert!(content.contains("history_turns=3"));
        assert_eq!(
            events.last(),
            Some(&StreamEvent::Done {
                finish_reason: FinishReason::Stop
            })
        );
    }

    #[tokio::test]
    async fn stops_promptly_on_cancel() {
        let provider = MockProvider::with_delay(Duration::from_millis(50));
        let (tx, mut rx) = mpsc::channel(16);
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();

        let handle = tokio::spawn(async move {
            provider
                .stream_chat(vec![ChatMessage::user("测试取消")], tx, cancel_clone)
                .await;
        });

        let first = rx.recv().await.expect("should receive first delta");
        assert!(!first.is_terminal());
        cancel.cancel();

        tokio::time::timeout(Duration::from_millis(300), handle)
            .await
            .expect("provider should exit quickly after cancel")
            .expect("task join");
    }

    async fn collect_with_effort(effort: Option<ReasoningEffort>) -> (String, String) {
        let provider = MockProvider::with_delay(Duration::ZERO);
        let (tx, mut rx) = mpsc::channel(32);
        let opts = ChatRequestOptions {
            reasoning_effort: effort,
            ..ChatRequestOptions::default()
        };
        provider
            .stream_chat_with_options(
                vec![ChatMessage::user("颈椎病复诊")],
                Vec::new(),
                None,
                opts,
                tx,
                CancellationToken::new(),
            )
            .await;

        let mut reasoning = String::new();
        let mut content = String::new();
        while let Some(ev) = rx.recv().await {
            match ev {
                StreamEvent::ReasoningDelta { text } => reasoning.push_str(&text),
                StreamEvent::ContentDelta { text } => content.push_str(&text),
                _ => {}
            }
        }
        (reasoning, content)
    }

    #[tokio::test]
    async fn reasoning_effort_controls_mock_reasoning_and_content() {
        let (r_none, c_none) = collect_with_effort(None).await;
        assert!(r_none.contains("正在审阅当前上下文"));
        assert!(!c_none.contains("reasoning_effort="));

        let (r_off, c_off) = collect_with_effort(Some(ReasoningEffort::Off)).await;
        assert!(r_off.is_empty(), "Off must skip ReasoningDelta");
        assert!(c_off.contains("reasoning_effort=off"));

        let (r_low, c_low) = collect_with_effort(Some(ReasoningEffort::Low)).await;
        let (r_med, c_med) = collect_with_effort(Some(ReasoningEffort::Medium)).await;
        let (r_high, c_high) = collect_with_effort(Some(ReasoningEffort::High)).await;

        assert!(r_low.contains("reasoning_effort=low"));
        assert!(r_med.contains("reasoning_effort=medium"));
        assert!(r_high.contains("reasoning_effort=high"));
        assert_ne!(r_low, r_med);
        assert_ne!(r_med, r_high);
        assert!(c_low.contains("reasoning_effort=low"));
        assert!(c_med.contains("reasoning_effort=medium"));
        assert!(c_high.contains("reasoning_effort=high"));
    }
}
