use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::agent::normalize::normalize_history;
use crate::agent::parallel::{ToolExecResult, ToolExecutor};
use crate::attachments::AttachmentStore;
use crate::config::ReasoningEffort;
use crate::ledger::CaseId;
use crate::protocol::{ChatMessage, FinishReason, StreamEvent, TokenUsage, ToolCall};
use crate::provider::{ChatRequestOptions, Provider};
use crate::tools::{ToolContext, ToolRegistry};
use crate::transcript::{branch_scope, TranscriptRecord, TranscriptStore};

pub mod compact;
pub mod normalize;
pub mod parallel;

pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_REPEAT_WARNING_THRESHOLD: usize = 3;
const STEP_EVENT_CHANNEL_CAPACITY: usize = 128;

/// Configuration for [`AgentRuntime`].
///
/// Per `AGENTS.md` Principle 2 and `06-v0.2-plan.md` §3.3, there is deliberately NO
/// `max_tool_steps` hard cap. Repeated identical calls only emit a high-visibility
/// `StreamEvent::LoopWarning` banner for the human to decide whether to stop.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub tool_timeout: Duration,
    pub repeat_warning_threshold: usize,
    pub reasoning_effort: Option<ReasoningEffort>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            tool_timeout: DEFAULT_TOOL_TIMEOUT,
            repeat_warning_threshold: DEFAULT_REPEAT_WARNING_THRESHOLD,
            reasoning_effort: None,
        }
    }
}

/// Optional transcript persistence target attached to a single agent turn.
#[derive(Clone)]
pub struct AgentTranscriptTarget {
    pub store: TranscriptStore,
    pub case_id: Option<CaseId>,
    pub branch: Option<String>,
    pub session_id: String,
}

/// Outcome returned when [`AgentRuntime::run_turn`] finishes, is interrupted, or errors.
#[derive(Debug, Clone)]
pub struct AgentTurnOutcome {
    pub history: Vec<ChatMessage>,
    pub final_content: String,
    pub final_reasoning: String,
    pub finish_reason: Option<FinishReason>,
    pub interrupted_reason: Option<String>,
    pub error_message: Option<String>,
    pub tool_rounds: usize,
    pub loop_warnings_emitted: usize,
    pub last_usage: Option<TokenUsage>,
    pub total_usage: Option<TokenUsage>,
}

/// Streaming multi-turn tool loop runtime (`OpenAI Chat Completions` + deterministic tools).
#[derive(Clone)]
pub struct AgentRuntime {
    provider: Arc<dyn Provider>,
    executor: ToolExecutor,
    config: AgentConfig,
}

impl AgentRuntime {
    pub fn new(provider: Arc<dyn Provider>, config: AgentConfig) -> Self {
        let executor = ToolExecutor::new(config.tool_timeout);
        Self {
            provider,
            executor,
            config,
        }
    }

    pub fn with_default_config(provider: Arc<dyn Provider>) -> Self {
        Self::new(provider, AgentConfig::default())
    }

    /// Builds a runtime whose executor hard-rejects any non-read-only tool.
    pub fn new_read_only(provider: Arc<dyn Provider>, config: AgentConfig) -> Self {
        let executor = ToolExecutor::new_read_only(config.tool_timeout);
        Self {
            provider,
            executor,
            config,
        }
    }

    /// Execute a full streaming agent turn starting from `initial_history` (which should
    /// already end with the latest user message).
    ///
    /// Streams `ReasoningDelta`, `ContentDelta`, `ToolCallStarted`, `ToolCallResult`,
    /// `LoopWarning`, and exactly one final terminal event (`Done` / `Interrupted` / `Error`)
    /// to `out_tx` (unless cancelled or `out_tx` is closed).
    pub async fn run_turn(
        &self,
        initial_history: Vec<ChatMessage>,
        registry: &ToolRegistry,
        tool_ctx: &ToolContext,
        transcript: Option<&AgentTranscriptTarget>,
        out_tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> AgentTurnOutcome {
        let derived_key = transcript.map(|t| {
            let case = t.case_id.map(|cid| cid.to_string()).unwrap_or_else(|| "scratch".to_string());
            format!("{case}:{}:{}", branch_scope(t.branch.as_deref()), t.session_id)
        });
        self.run_turn_with_cache_key(
            initial_history,
            registry,
            tool_ctx,
            transcript,
            derived_key.as_deref(),
            out_tx,
            cancel,
        )
        .await
    }

    /// Same as [`AgentRuntime::run_turn`], with an explicit prompt cache routing key.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_turn_with_cache_key(
        &self,
        initial_history: Vec<ChatMessage>,
        registry: &ToolRegistry,
        tool_ctx: &ToolContext,
        transcript: Option<&AgentTranscriptTarget>,
        cache_key: Option<&str>,
        out_tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> AgentTurnOutcome {
        let mut history = normalize_history(&initial_history);
        let tool_defs = registry.definitions();
        let tool_choice = if tool_defs.is_empty() {
            None
        } else {
            Some("auto".to_string())
        };
        let attachments_dir = transcript
            .map(|t| AttachmentStore::new(t.store.data_dir()).dir().to_path_buf())
            .or_else(|| {
                tool_ctx
                    .transcript
                    .as_ref()
                    .map(|t| AttachmentStore::new(t.data_dir()).dir().to_path_buf())
            });
        let req_options = ChatRequestOptions {
            cache_key: cache_key
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            attachments_dir,
            reasoning_effort: self.config.reasoning_effort,
        };

        let mut total_reasoning = String::new();
        let mut last_content = String::new();
        let mut tool_rounds = 0usize;
        let mut loop_warnings_emitted = 0usize;
        let mut last_usage: Option<TokenUsage> = None;
        let mut total_usage: Option<TokenUsage> = None;

        // Track consecutive identical (tool_name, canonical_args) calls for warning-only watchdog.
        let mut last_batch_sig: Option<Vec<(String, String)>> = None;
        let mut consecutive_repeat_count = 0usize;

        loop {
            if cancel.is_cancelled() || out_tx.is_closed() {
                sync_transcript_best_effort(transcript);
                return AgentTurnOutcome {
                    history: normalize_history(&history),
                    final_content: last_content,
                    final_reasoning: total_reasoning,
                    finish_reason: None,
                    interrupted_reason: Some("请求已取消".to_string()),
                    error_message: None,
                    tool_rounds,
                    loop_warnings_emitted,
                    last_usage,
                    total_usage,
                };
            }

            // Tier 2 #6: always normalize history before each upstream LLM call.
            let outbound_messages = normalize_history(&history);
            let (step_tx, mut step_rx) = mpsc::channel(STEP_EVENT_CHANNEL_CAPACITY);
            let step_cancel = cancel.child_token();

            let provider = Arc::clone(&self.provider);
            let defs_clone = tool_defs.clone();
            let choice_clone = tool_choice.clone();
            let opts_clone = req_options.clone();
            let provider_cancel = step_cancel.clone();
            let provider_task = tokio::spawn(async move {
                provider
                    .stream_chat_with_options(
                        outbound_messages,
                        defs_clone,
                        choice_clone,
                        opts_clone,
                        step_tx,
                        provider_cancel,
                    )
                    .await;
            });

            let mut step_reasoning = String::new();
            let mut step_content = String::new();
            let mut completed_calls: Option<Vec<ToolCall>> = None;
            let mut step_terminal: Option<StreamEvent> = None;

            loop {
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        step_cancel.cancel();
                        break;
                    }
                    _ = out_tx.closed() => {
                        step_cancel.cancel();
                        break;
                    }
                    ev = step_rx.recv() => ev,
                };

                let Some(ev) = next else {
                    break;
                };

                if cancel.is_cancelled() || out_tx.is_closed() {
                    step_cancel.cancel();
                    break;
                }

                match ev {
                    StreamEvent::ReasoningDelta { text } => {
                        step_reasoning.push_str(&text);
                        total_reasoning.push_str(&text);
                        if !forward_event(&out_tx, &cancel, StreamEvent::ReasoningDelta { text })
                            .await
                        {
                            step_cancel.cancel();
                            break;
                        }
                    }
                    StreamEvent::ContentDelta { text } => {
                        step_content.push_str(&text);
                        if !forward_event(&out_tx, &cancel, StreamEvent::ContentDelta { text })
                            .await
                        {
                            step_cancel.cancel();
                            break;
                        }
                    }
                    StreamEvent::ToolCallCompleted { calls } => {
                        completed_calls = Some(calls);
                    }
                    StreamEvent::Usage { usage } => {
                        last_usage = Some(usage);
                        total_usage
                            .get_or_insert_with(TokenUsage::default)
                            .merge_add(&usage);
                        if !forward_event(&out_tx, &cancel, StreamEvent::Usage { usage }).await {
                            step_cancel.cancel();
                            break;
                        }
                    }
                    StreamEvent::Done { finish_reason } => {
                        step_terminal = Some(StreamEvent::Done { finish_reason });
                        break;
                    }
                    StreamEvent::Interrupted { reason } => {
                        step_terminal = Some(StreamEvent::Interrupted { reason });
                        break;
                    }
                    StreamEvent::Error { message } => {
                        step_terminal = Some(StreamEvent::Error { message });
                        break;
                    }
                    StreamEvent::ToolCallStarted { .. }
                    | StreamEvent::ToolCallResult { .. }
                    | StreamEvent::LoopWarning { .. }
                    | StreamEvent::Compacted { .. } => {}
                }
            }

            let _ = provider_task.await;

            if cancel.is_cancelled() || out_tx.is_closed() {
                sync_transcript_best_effort(transcript);
                return AgentTurnOutcome {
                    history: normalize_history(&history),
                    final_content: last_content,
                    final_reasoning: total_reasoning,
                    finish_reason: None,
                    interrupted_reason: Some("请求已取消".to_string()),
                    error_message: None,
                    tool_rounds,
                    loop_warnings_emitted,
                    last_usage,
                    total_usage,
                };
            }

            match step_terminal {
                Some(StreamEvent::Done {
                    finish_reason: FinishReason::ToolCalls,
                }) => {
                    let calls = completed_calls.unwrap_or_default();
                    if calls.is_empty() {
                        // Upstream signalled tool_calls without emitting any tool call items.
                        let reason = "上游声明 finish_reason=tool_calls 但未返回有效工具调用".to_string();
                        let _ = forward_event(
                            &out_tx,
                            &cancel,
                            StreamEvent::Interrupted {
                                reason: reason.clone(),
                            },
                        )
                        .await;
                        sync_transcript_best_effort(transcript);
                        return AgentTurnOutcome {
                            history: normalize_history(&history),
                            final_content: last_content,
                            final_reasoning: total_reasoning,
                            finish_reason: None,
                            interrupted_reason: Some(reason),
                            error_message: None,
                            tool_rounds,
                            loop_warnings_emitted,
                            last_usage,
                            total_usage,
                        };
                    }

                    tool_rounds += 1;

                    // Record assistant tool_calls turn in history & transcript.
                    history.push(ChatMessage::assistant_tool_calls(
                        step_content.clone(),
                        calls.clone(),
                    ));
                    append_assistant_turn_record(
                        transcript,
                        &step_reasoning,
                        &step_content,
                        &calls,
                    );

                    // Watchdog: detect consecutive identical (tool_name, canonical_args) calls.
                    // Warning-only banner; NEVER auto-aborts!
                    let current_sig = canonicalize_batch_signature(&calls);
                    if last_batch_sig.as_ref() == Some(&current_sig) {
                        consecutive_repeat_count += 1;
                    } else {
                        last_batch_sig = Some(current_sig);
                        consecutive_repeat_count = 1;
                    }

                    let threshold = self.config.repeat_warning_threshold.max(2);
                    if consecutive_repeat_count >= threshold {
                        loop_warnings_emitted += 1;
                        let primary_name = calls
                            .first()
                            .map(|c| c.function.name.clone())
                            .unwrap_or_else(|| "unknown".to_string());
                        let warning = StreamEvent::LoopWarning {
                            tool_name: primary_name.clone(),
                            repeat_count: consecutive_repeat_count,
                            message: format!(
                                "疑似重复调用告警：模型已连续 {consecutive_repeat_count} 次以完全相同参数调用 `{primary_name}`（系统不会自动中止，如需终止请按 `Ctrl+C` 或取消当前请求）。"
                            ),
                        };
                        let _ = forward_event(&out_tx, &cancel, warning).await;
                    }

                    // Notify frontend about every dispatched call in order.
                    for call in &calls {
                        let _ = forward_event(
                            &out_tx,
                            &cancel,
                            StreamEvent::ToolCallStarted {
                                call_id: call.id.clone(),
                                name: call.function.name.clone(),
                                arguments: call.function.arguments.clone(),
                            },
                        )
                        .await;
                    }

                    // Execute batch with read-parallel / write-exclusive locking & FuturesOrdered.
                    let results: Vec<ToolExecResult> = self
                        .executor
                        .execute_batch(calls, registry, tool_ctx, &cancel)
                        .await;

                    // Always append EVERY result (including synthetic aborted) to history & transcript
                    // so tool_call / tool_result pairing NEVER breaks (Tier 2 #5).
                    for res in results {
                        history.push(if res.attachments.is_empty() {
                            ChatMessage::tool_result(res.call_id.clone(), res.output.clone())
                        } else {
                            ChatMessage::tool_result_with_attachments(
                                res.call_id.clone(),
                                res.output.clone(),
                                res.attachments.clone(),
                            )
                        });
                        append_tool_result_record(transcript, &res);

                        if !cancel.is_cancelled() && !out_tx.is_closed() {
                            let _ = forward_event(
                                &out_tx,
                                &cancel,
                                StreamEvent::ToolCallResult {
                                    call_id: res.call_id,
                                    name: res.name,
                                    is_error: res.is_error,
                                    output: res.output,
                                },
                            )
                            .await;
                        }
                    }

                    if cancel.is_cancelled() || out_tx.is_closed() {
                        sync_transcript_best_effort(transcript);
                        return AgentTurnOutcome {
                            history: normalize_history(&history),
                            final_content: last_content,
                            final_reasoning: total_reasoning,
                            finish_reason: None,
                            interrupted_reason: Some("工具执行期间已取消（已补齐 aborted 回包）".to_string()),
                            error_message: None,
                            tool_rounds,
                            loop_warnings_emitted,
                            last_usage,
                            total_usage,
                        };
                    }

                    // Continue next iteration with updated history.
                    continue;
                }
                Some(StreamEvent::Done { finish_reason }) => {
                    last_content = step_content.clone();
                    history.push(ChatMessage::assistant(step_content.clone()));
                    append_assistant_turn_record(transcript, &step_reasoning, &step_content, &[]);
                    sync_transcript_best_effort(transcript);

                    let _ = forward_event(&out_tx, &cancel, StreamEvent::Done { finish_reason })
                        .await;
                    return AgentTurnOutcome {
                        history: normalize_history(&history),
                        final_content: last_content,
                        final_reasoning: total_reasoning,
                        finish_reason: Some(finish_reason),
                        interrupted_reason: None,
                        error_message: None,
                        tool_rounds,
                        loop_warnings_emitted,
                        last_usage,
                        total_usage,
                    };
                }
                Some(StreamEvent::Interrupted { reason }) => {
                    sync_transcript_best_effort(transcript);
                    let _ = forward_event(
                        &out_tx,
                        &cancel,
                        StreamEvent::Interrupted {
                            reason: reason.clone(),
                        },
                    )
                    .await;
                    return AgentTurnOutcome {
                        history: normalize_history(&history),
                        final_content: last_content,
                        final_reasoning: total_reasoning,
                        finish_reason: None,
                        interrupted_reason: Some(reason),
                        error_message: None,
                        tool_rounds,
                        loop_warnings_emitted,
                        last_usage,
                        total_usage,
                    };
                }
                Some(StreamEvent::Error { message }) => {
                    sync_transcript_best_effort(transcript);
                    let _ = forward_event(
                        &out_tx,
                        &cancel,
                        StreamEvent::Error {
                            message: message.clone(),
                        },
                    )
                    .await;
                    return AgentTurnOutcome {
                        history: normalize_history(&history),
                        final_content: last_content,
                        final_reasoning: total_reasoning,
                        finish_reason: None,
                        interrupted_reason: None,
                        error_message: Some(message),
                        tool_rounds,
                        loop_warnings_emitted,
                        last_usage,
                        total_usage,
                    };
                }
                _ => {
                    let reason = "上游流意外关闭且未返回终止事件".to_string();
                    sync_transcript_best_effort(transcript);
                    let _ = forward_event(
                        &out_tx,
                        &cancel,
                        StreamEvent::Interrupted {
                            reason: reason.clone(),
                        },
                    )
                    .await;
                    return AgentTurnOutcome {
                        history: normalize_history(&history),
                        final_content: last_content,
                        final_reasoning: total_reasoning,
                        finish_reason: None,
                        interrupted_reason: Some(reason),
                        error_message: None,
                        tool_rounds,
                        loop_warnings_emitted,
                        last_usage,
                        total_usage,
                    };
                }
            }
        }
    }
}

async fn forward_event(
    tx: &mpsc::Sender<StreamEvent>,
    cancel: &CancellationToken,
    event: StreamEvent,
) -> bool {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        _ = tx.closed() => false,
        res = tx.send(event) => res.is_ok(),
    }
}

fn canonicalize_batch_signature(calls: &[ToolCall]) -> Vec<(String, String)> {
    calls
        .iter()
        .map(|c| {
            let trimmed = c.function.arguments.trim();
            let canonical = match serde_json::from_str::<Value>(if trimmed.is_empty() {
                "{}"
            } else {
                trimmed
            }) {
                Ok(v) => canonicalize_json_value(&v).to_string(),
                Err(_) => trimmed.to_string(),
            };
            (c.function.name.clone(), canonical)
        })
        .collect()
}

fn canonicalize_json_value(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut sorted = BTreeMap::new();
            for (k, val) in map {
                sorted.insert(k.clone(), canonicalize_json_value(val));
            }
            let mut out = serde_json::Map::new();
            for (k, val) in sorted {
                out.insert(k, val);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_json_value).collect()),
        other => other.clone(),
    }
}

fn append_assistant_turn_record(
    transcript: Option<&AgentTranscriptTarget>,
    reasoning: &str,
    content: &str,
    calls: &[ToolCall],
) {
    let Some(target) = transcript else {
        return;
    };
    let serialized_calls: Vec<Value> = calls
        .iter()
        .filter_map(|c| serde_json::to_value(c).ok())
        .collect();
    let rec = TranscriptRecord::AssistantTurn {
        reasoning: if reasoning.is_empty() {
            None
        } else {
            Some(reasoning.to_string())
        },
        content: content.to_string(),
        tool_calls: serialized_calls,
        timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
    };
    if let Err(err) = target
        .store
        .append(target.case_id, target.branch.as_deref(), &target.session_id, &rec)
    {
        tracing::warn!(error = %err, "failed to append assistant_turn to transcript");
    }
}

fn append_tool_result_record(transcript: Option<&AgentTranscriptTarget>, res: &ToolExecResult) {
    let Some(target) = transcript else {
        return;
    };
    let rec = TranscriptRecord::ToolResult {
        call_id: res.call_id.clone(),
        tool_name: res.name.clone(),
        content: res.output.clone(),
        is_error: res.is_error,
        timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
    };
    if let Err(err) = target
        .store
        .append(target.case_id, target.branch.as_deref(), &target.session_id, &rec)
    {
        tracing::warn!(error = %err, "failed to append tool_result to transcript");
    }
}

fn sync_transcript_best_effort(transcript: Option<&AgentTranscriptTarget>) {
    let Some(target) = transcript else {
        return;
    };
    if let Err(err) = target.store.sync_session(target.case_id, target.branch.as_deref(), &target.session_id) {
        tracing::warn!(error = %err, "failed to sync_data on transcript");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ToolCallFunction;
    use futures::future::BoxFuture;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    struct UsageMockProvider {
        step: AtomicUsize,
        seen_cache_keys: Mutex<Vec<Option<String>>>,
    }

    impl Provider for UsageMockProvider {
        fn name(&self) -> &'static str {
            "usage-mock"
        }

        fn stream_chat<'a>(
            &'a self,
            _messages: Vec<ChatMessage>,
            _tx: mpsc::Sender<StreamEvent>,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }

        fn stream_chat_with_options<'a>(
            &'a self,
            _messages: Vec<ChatMessage>,
            _tools: Vec<crate::tools::ToolDefinitionSpec>,
            _tool_choice: Option<String>,
            options: ChatRequestOptions,
            tx: mpsc::Sender<StreamEvent>,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, ()> {
            let idx = self.step.fetch_add(1, Ordering::SeqCst);
            self.seen_cache_keys.lock().unwrap().push(options.cache_key);
            Box::pin(async move {
                if idx == 0 {
                    let _ = tx
                        .send(StreamEvent::ToolCallCompleted {
                            calls: vec![ToolCall {
                                id: "c1".into(),
                                kind: "function".into(),
                                function: ToolCallFunction {
                                    name: "calc".into(),
                                    arguments: "{\"expression\":\"1+1\"}".into(),
                                },
                            }],
                        })
                        .await;
                    let _ = tx
                        .send(StreamEvent::Usage {
                            usage: TokenUsage {
                                input_tokens: Some(100),
                                output_tokens: Some(20),
                                cache_read_tokens: Some(50),
                                cache_write_tokens: None,
                            },
                        })
                        .await;
                    let _ = tx
                        .send(StreamEvent::Done {
                            finish_reason: FinishReason::ToolCalls,
                        })
                        .await;
                } else {
                    let _ = tx
                        .send(StreamEvent::ContentDelta { text: "2".into() })
                        .await;
                    let _ = tx
                        .send(StreamEvent::Usage {
                            usage: TokenUsage {
                                input_tokens: Some(150),
                                output_tokens: Some(10),
                                cache_read_tokens: Some(90),
                                cache_write_tokens: Some(15),
                            },
                        })
                        .await;
                    let _ = tx
                        .send(StreamEvent::Done {
                            finish_reason: FinishReason::Stop,
                        })
                        .await;
                }
            })
        }
    }

    #[tokio::test]
    async fn agent_runtime_forwards_usage_tracks_last_and_total_and_passes_cache_key() {
        let provider = Arc::new(UsageMockProvider {
            step: AtomicUsize::new(0),
            seen_cache_keys: Mutex::new(Vec::new()),
        });
        let runtime = AgentRuntime::with_default_config(Arc::clone(&provider) as Arc<dyn Provider>);
        let ctx = ToolContext::default();
        let registry = ToolRegistry::for_context(&ctx);
        let (tx, mut rx) = mpsc::channel(32);

        let outcome = runtime
            .run_turn_with_cache_key(
                vec![ChatMessage::user("1+1")],
                &registry,
                &ctx,
                None,
                Some("scratch:sess-usage"),
                tx,
                CancellationToken::new(),
            )
            .await;

        let mut forwarded_usages = Vec::new();
        while let Some(ev) = rx.recv().await {
            if let StreamEvent::Usage { usage } = ev {
                forwarded_usages.push(usage);
            }
        }
        assert_eq!(forwarded_usages.len(), 2);
        assert_eq!(
            outcome.last_usage,
            Some(TokenUsage {
                input_tokens: Some(150),
                output_tokens: Some(10),
                cache_read_tokens: Some(90),
                cache_write_tokens: Some(15),
            })
        );
        assert_eq!(
            outcome.total_usage,
            Some(TokenUsage {
                input_tokens: Some(250),
                output_tokens: Some(30),
                cache_read_tokens: Some(140),
                cache_write_tokens: Some(15),
            })
        );
        assert_eq!(
            *provider.seen_cache_keys.lock().unwrap(),
            vec![
                Some("scratch:sess-usage".to_string()),
                Some("scratch:sess-usage".to_string()),
            ]
        );
    }
}
