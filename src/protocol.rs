use serde::{Deserialize, Serialize};

use crate::config::ReasoningEffort;

/// Role of a message in the in-memory conversation history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

fn default_tool_call_type() -> String {
    "function".to_string()
}

/// Function call payload emitted by an assistant message.
/// `arguments` is kept as the raw JSON string so transport truncation (#1) and
/// model JSON-malformation self-healing (#2) are strictly distinguished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallFunction {
    pub name: String,
    #[serde(default)]
    pub arguments: String,
}

/// A single OpenAI-compatible tool call requested by the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type", default = "default_tool_call_type")]
    pub kind: String,
    pub function: ToolCallFunction,
}

/// Kind of an out-of-repo attachment referenced by a message or transcript record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Image,
    File,
    Folder,
}

/// Lightweight pointer to an out-of-repo attachment stored under `<data_dir>/attachments/`.
/// Never embeds base64 payloads or large file bodies so JSONL lines remain compact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentRef {
    pub id: String,
    pub filename: String,
    pub mime_type: String,
    pub sha256: String,
    pub bytes: u64,
    pub kind: AttachmentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_count: Option<usize>,
}

/// A single message sent to or retained in conversation history.
/// Multi-turn assistant messages store only final formal `content` (never reasoning).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: Role,
    #[serde(default)]
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentRef>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: content.into(),
            tool_calls: None,
            tool_call_id: None,
            attachments: Vec::new(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            tool_calls: None,
            tool_call_id: None,
            attachments: Vec::new(),
        }
    }

    pub fn user_with_attachments(
        content: impl Into<String>,
        attachments: Vec<AttachmentRef>,
    ) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            tool_calls: None,
            tool_call_id: None,
            attachments,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_calls: None,
            tool_call_id: None,
            attachments: Vec::new(),
        }
    }

    pub fn assistant_tool_calls(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_calls: Some(tool_calls),
            tool_call_id: None,
            attachments: Vec::new(),
        }
    }

    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
            attachments: Vec::new(),
        }
    }

    pub fn tool_result_with_attachments(
        tool_call_id: impl Into<String>,
        content: impl Into<String>,
        attachments: Vec<AttachmentRef>,
    ) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
            attachments,
        }
    }
}

/// Reason a completed turn terminated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
}

/// Token usage reported by an upstream LLM call.
/// Any field omitted by the upstream provider stays `None` (never fabricated).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
}

impl TokenUsage {
    /// Returns `true` when all usage counters are absent (`None`).
    pub fn is_empty(&self) -> bool {
        self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.cache_read_tokens.is_none()
            && self.cache_write_tokens.is_none()
    }

    /// Accumulates another [`TokenUsage`] into `self`, keeping missing fields `None`
    /// unless either side reported a value.
    pub fn merge_add(&mut self, other: &Self) {
        fn add_opt(acc: Option<u64>, val: Option<u64>) -> Option<u64> {
            match (acc, val) {
                (Some(a), Some(b)) => Some(a.saturating_add(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            }
        }
        self.input_tokens = add_opt(self.input_tokens, other.input_tokens);
        self.output_tokens = add_opt(self.output_tokens, other.output_tokens);
        self.cache_read_tokens = add_opt(self.cache_read_tokens, other.cache_read_tokens);
        self.cache_write_tokens = add_opt(self.cache_write_tokens, other.cache_write_tokens);
    }
}

/// Unified internal stream event and frontend SSE payload (`data: <json>\n\n`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    ReasoningDelta { text: String },
    ContentDelta { text: String },
    ToolCallCompleted { calls: Vec<ToolCall> },
    ToolCallStarted {
        call_id: String,
        name: String,
        arguments: String,
    },
    ToolCallResult {
        call_id: String,
        name: String,
        is_error: bool,
        output: String,
    },
    LoopWarning {
        tool_name: String,
        repeat_count: usize,
        message: String,
    },
    Usage { usage: TokenUsage },
    Compacted {
        epoch: u64,
        folded_messages: usize,
        kept_messages: usize,
        auto: bool,
        summary: String,
    },
    Done { finish_reason: FinishReason },
    Interrupted { reason: String },
    Error { message: String },
}

impl StreamEvent {
    /// Returns `true` if this event terminates a turn stream.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Done { .. } | Self::Interrupted { .. } | Self::Error { .. }
        )
    }
}

fn default_auto_compact_percent() -> u8 {
    80
}

/// Response body for `GET /api/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    pub ok: bool,
    pub provider: String,
    pub model: String,
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<u64>,
    #[serde(default = "default_auto_compact_percent")]
    pub auto_compact_percent: u8,
    #[serde(default)]
    pub input_modalities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_profile_id: Option<String>,
}

/// Request body for `POST /api/chat`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRequest {
    pub message: String,
}

/// Response body for `POST /api/reset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetResponse {
    pub ok: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stream_event_serializes_exact_json() {
        let cases = [
            (
                StreamEvent::ReasoningDelta {
                    text: "先排查禁忌症".to_string(),
                },
                json!({"type": "reasoning_delta", "text": "先排查禁忌症"}),
            ),
            (
                StreamEvent::ContentDelta {
                    text: "建议进一步评估".to_string(),
                },
                json!({"type": "content_delta", "text": "建议进一步评估"}),
            ),
            (
                StreamEvent::Usage {
                    usage: TokenUsage {
                        input_tokens: Some(120),
                        output_tokens: Some(45),
                        cache_read_tokens: Some(80),
                        cache_write_tokens: None,
                    },
                },
                json!({
                    "type": "usage",
                    "usage": {
                        "input_tokens": 120,
                        "output_tokens": 45,
                        "cache_read_tokens": 80
                    }
                }),
            ),
            (
                StreamEvent::Compacted {
                    epoch: 1,
                    folded_messages: 6,
                    kept_messages: 2,
                    auto: false,
                    summary: "摘要内容".to_string(),
                },
                json!({
                    "type": "compacted",
                    "epoch": 1,
                    "folded_messages": 6,
                    "kept_messages": 2,
                    "auto": false,
                    "summary": "摘要内容"
                }),
            ),
            (
                StreamEvent::Done {
                    finish_reason: FinishReason::Stop,
                },
                json!({"type": "done", "finish_reason": "stop"}),
            ),
            (
                StreamEvent::Done {
                    finish_reason: FinishReason::Length,
                },
                json!({"type": "done", "finish_reason": "length"}),
            ),
            (
                StreamEvent::Interrupted {
                    reason: "client disconnected".to_string(),
                },
                json!({"type": "interrupted", "reason": "client disconnected"}),
            ),
            (
                StreamEvent::Error {
                    message: "upstream 502".to_string(),
                },
                json!({"type": "error", "message": "upstream 502"}),
            ),
        ];

        for (event, expected) in cases {
            let actual = serde_json::to_value(&event).expect("serialize StreamEvent");
            assert_eq!(actual, expected);
            let round_trip: StreamEvent =
                serde_json::from_value(actual).expect("deserialize StreamEvent");
            assert_eq!(round_trip, event);
        }
    }

    #[test]
    fn role_and_http_dto_serialize_as_contract() {
        let msg = ChatMessage::assistant("ok");
        assert_eq!(
            serde_json::to_value(&msg).unwrap(),
            json!({"role": "assistant", "content": "ok"})
        );
        assert_eq!(
            serde_json::to_value(ChatMessage::system("sys")).unwrap(),
            json!({"role": "system", "content": "sys"})
        );
        assert_eq!(
            serde_json::to_value(ChatMessage::user("hi")).unwrap(),
            json!({"role": "user", "content": "hi"})
        );

        let health = HealthResponse {
            ok: true,
            provider: "mock".to_string(),
            model: "qwen4-35b-a3b-compact".to_string(),
            base_url: "http://127.0.0.1:8080/v1".to_string(),
            model_display_name: None,
            context_window_tokens: Some(1_048_576),
            auto_compact_percent: 80,
            input_modalities: Vec::new(),
            reasoning_effort: None,
            active_profile_id: None,
        };
        assert_eq!(
            serde_json::to_value(&health).unwrap(),
            json!({
                "ok": true,
                "provider": "mock",
                "model": "qwen4-35b-a3b-compact",
                "base_url": "http://127.0.0.1:8080/v1",
                "context_window_tokens": 1_048_576,
                "auto_compact_percent": 80,
                "input_modalities": []
            })
        );

        let unknown_window: HealthResponse = serde_json::from_value(json!({
            "ok": true,
            "provider": "openai-chat",
            "model": "deepseek-flash",
            "base_url": "https://api.deepseek.com/v1"
        }))
        .unwrap();
        assert_eq!(unknown_window.context_window_tokens, None);

        let req: ChatRequest = serde_json::from_str(r#"{"message":"胸痛两小时"}"#).unwrap();
        assert_eq!(req.message, "胸痛两小时");

        let reset = ResetResponse { ok: true };
        assert_eq!(serde_json::to_value(&reset).unwrap(), json!({"ok": true}));
    }

    #[test]
    fn stream_event_terminal_flag() {
        assert!(!StreamEvent::ReasoningDelta { text: "a".into() }.is_terminal());
        assert!(!StreamEvent::ContentDelta { text: "b".into() }.is_terminal());
        assert!(!StreamEvent::Usage {
            usage: TokenUsage::default()
        }
        .is_terminal());
        assert!(!StreamEvent::Compacted {
            epoch: 1,
            folded_messages: 4,
            kept_messages: 2,
            auto: true,
            summary: "s".into(),
        }
        .is_terminal());
        assert!(StreamEvent::Done {
            finish_reason: FinishReason::Stop
        }
        .is_terminal());
        assert!(StreamEvent::Interrupted {
            reason: "stop".into()
        }
        .is_terminal());
        assert!(StreamEvent::Error {
            message: "err".into()
        }
        .is_terminal());
    }
}
