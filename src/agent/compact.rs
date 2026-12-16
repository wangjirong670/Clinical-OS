use std::sync::Arc;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::agent::normalize::normalize_history;
use crate::protocol::{AttachmentKind, ChatMessage, Role, StreamEvent, TokenUsage};
use crate::provider::Provider;

/// Number of recent non-system messages preserved verbatim after compaction.
pub const DEFAULT_KEEP_RECENT_MESSAGES: usize = 2;

/// Minimum non-system messages required before compaction is worthwhile.
pub const MIN_MESSAGES_TO_COMPACT: usize = 5;

pub const DERIVED_SUMMARY_USER_PREFIX: &str =
    "[上下文已阶梯折叠 · 派生摘要，非临床账本事实；引用临床事实与引文时必须回读 main/工作分支或只读真源]";

pub const DERIVED_SUMMARY_ASSISTANT_ACK: &str =
    "已接收上述派生对话摘要；后续涉及患者临床事实、时间窗或文献原文时，我将回读病例账本或只读真源核验。";

#[derive(Debug, Clone)]
pub struct CompactionOutcome {
    pub compacted: bool,
    pub history: Vec<ChatMessage>,
    pub folded_messages: usize,
    pub kept_messages: usize,
    pub summary: String,
    pub message: Option<String>,
}

/// Computes effective prompt token count across OpenAI (cached included in `input_tokens`)
/// and Anthropic (`input_tokens` excludes `cache_read` and `cache_write`).
pub fn effective_context_tokens(usage: &TokenUsage) -> Option<u64> {
    let input = usage.input_tokens?;
    if let Some(cw) = usage.cache_write_tokens {
        return Some(
            input
                .saturating_add(usage.cache_read_tokens.unwrap_or(0))
                .saturating_add(cw),
        );
    }
    if let Some(cr) = usage.cache_read_tokens {
        if cr > input {
            return Some(input.saturating_add(cr));
        }
    }
    Some(input)
}

/// Rebuilds working memory from a derived summary plus kept tail messages.
pub fn build_compacted_history(summary: &str, kept_tail: Vec<ChatMessage>) -> Vec<ChatMessage> {
    let mut out = Vec::with_capacity(2 + kept_tail.len());
    out.push(ChatMessage::user(format!(
        "{DERIVED_SUMMARY_USER_PREFIX}\n\n{summary}"
    )));
    out.push(ChatMessage::assistant(DERIVED_SUMMARY_ASSISTANT_ACK));
    out.extend(kept_tail);
    out
}

/// Splits non-system history into `(to_fold, kept_tail)` without ever breaking an
/// `assistant(tool_calls)` + `Role::Tool` batch. Returns `None` if history is too short.
pub fn split_history_for_compaction(
    history: &[ChatMessage],
    keep_recent: usize,
) -> Option<(Vec<ChatMessage>, Vec<ChatMessage>)> {
    let normalized = normalize_history(history);
    let non_system: Vec<ChatMessage> = normalized
        .into_iter()
        .filter(|m| m.role != Role::System)
        .collect();

    if non_system.len() < MIN_MESSAGES_TO_COMPACT {
        return None;
    }

    let mut blocks: Vec<Vec<ChatMessage>> = Vec::new();
    let mut idx = 0usize;
    while idx < non_system.len() {
        let msg = &non_system[idx];
        let has_calls = msg.role == Role::Assistant
            && msg.tool_calls.as_ref().is_some_and(|c| !c.is_empty());
        if has_calls {
            let mut block = vec![msg.clone()];
            idx += 1;
            while idx < non_system.len() && non_system[idx].role == Role::Tool {
                block.push(non_system[idx].clone());
                idx += 1;
            }
            blocks.push(block);
        } else {
            blocks.push(vec![msg.clone()]);
            idx += 1;
        }
    }

    let mut kept_count = 0usize;
    let mut split_block_idx = blocks.len();
    for i in (0..blocks.len()).rev() {
        split_block_idx = i;
        kept_count += blocks[i].len();
        if kept_count >= keep_recent {
            break;
        }
    }

    if split_block_idx == 0 {
        return None;
    }

    let mut to_fold = Vec::new();
    for block in blocks.iter().take(split_block_idx) {
        to_fold.extend(block.iter().cloned());
    }
    let mut kept = Vec::new();
    for block in blocks.iter().skip(split_block_idx) {
        kept.extend(block.iter().cloned());
    }
    if to_fold.is_empty() {
        return None;
    }
    Some((to_fold, kept))
}

fn format_messages_for_summary(messages: &[ChatMessage]) -> String {
    let mut lines = Vec::with_capacity(messages.len());
    for (idx, msg) in messages.iter().enumerate() {
        let role = match msg.role {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        };
        let mut entry = format!("[#{} {}]", idx + 1, role);
        if let Some(cid) = &msg.tool_call_id {
            entry.push_str(&format!(" (call_id={cid})"));
        }
        if !msg.content.trim().is_empty() {
            entry.push(' ');
            entry.push_str(msg.content.trim());
        }
        if !msg.attachments.is_empty() {
            let notes: Vec<String> = msg
                .attachments
                .iter()
                .map(|att| {
                    let short_sha = &att.sha256[..att.sha256.len().min(8)];
                    match att.kind {
                        AttachmentKind::Image => format!(
                            "[附带图片观察（非客观校验绿灯依据）: {}, sha256={short_sha}]",
                            att.filename
                        ),
                        AttachmentKind::File => format!(
                            "[附带文件材料: {}, sha256={short_sha}, bytes={}]",
                            att.filename, att.bytes
                        ),
                        AttachmentKind::Folder => format!(
                            "[附带文件夹: {}, files={}, sha256={short_sha}, bytes={}]",
                            att.filename,
                            att.file_count.unwrap_or(0),
                            att.bytes
                        ),
                    }
                })
                .collect();
            entry.push(' ');
            entry.push_str(&notes.join(" "));
        }
        if let Some(calls) = msg.tool_calls.as_ref().filter(|c| !c.is_empty()) {
            let names: Vec<String> = calls
                .iter()
                .map(|c| format!("{}({})", c.function.name, c.function.arguments))
                .collect();
            entry.push_str(&format!(" [tool_calls: {}]", names.join("; ")));
        }
        lines.push(entry);
    }
    lines.join("\n")
}

/// Runs a single pure-text LLM summarization pass (`tools = []`) over older turns.
/// Failures NEVER overwrite the caller's history.
pub async fn compact_history(
    provider: &Arc<dyn Provider>,
    history: &[ChatMessage],
    instruction: Option<&str>,
    cancel: CancellationToken,
) -> Result<CompactionOutcome, String> {
    let Some((to_fold, kept)) = split_history_for_compaction(history, DEFAULT_KEEP_RECENT_MESSAGES)
    else {
        let non_sys_len = history.iter().filter(|m| m.role != Role::System).count();
        return Ok(CompactionOutcome {
            compacted: false,
            history: history.to_vec(),
            folded_messages: 0,
            kept_messages: non_sys_len,
            summary: String::new(),
            message: Some("当前对话较短，无需压缩".to_string()),
        });
    };

    let folded_messages = to_fold.len();
    let kept_messages = kept.len();
    let transcript_text = format_messages_for_summary(&to_fold);

    let mut sys = String::from(
        "你是 Clinical-OS 的对话上下文压缩器。请将历史对话浓缩为简洁、高保真的中文工作摘要，\
         重点保留：1) 用户核心诉求与当前工作进度；2) 已查阅的病例文件/只读源名称与关键工具计算结论；\
         3) 尚未解决的问题与下一步待办。严禁编造对话中未出现的数据；摘要仅作派生视图，后续仍需回读病例账本或原源核验。",
    );
    if let Some(focus) = instruction.map(str::trim).filter(|s| !s.is_empty()) {
        sys.push_str(&format!("\n用户额外聚焦要求：{focus}"));
    }

    let prompt = format!(
        "请总结以下待折叠的历史对话（共 {folded_messages} 条）：\n\n{transcript_text}"
    );
    let (tx, mut rx) = mpsc::channel(64);
    let provider_clone = Arc::clone(provider);
    let cancel_clone = cancel.clone();
    let task = tokio::spawn(async move {
        provider_clone
            .stream_chat(
                vec![ChatMessage::system(sys), ChatMessage::user(prompt)],
                tx,
                cancel_clone,
            )
            .await;
    });

    let mut summary = String::new();
    let mut err_msg: Option<String> = None;
    while let Some(ev) = rx.recv().await {
        match ev {
            StreamEvent::ContentDelta { text } => summary.push_str(&text),
            StreamEvent::Error { message } => err_msg = Some(message),
            StreamEvent::Interrupted { reason } => err_msg = Some(reason),
            _ => {}
        }
    }
    let _ = task.await;

    if let Some(err) = err_msg {
        return Err(err);
    }
    let trimmed = summary.trim().to_string();
    if trimmed.is_empty() {
        return Err("上下文压缩未生成有效摘要".to_string());
    }

    Ok(CompactionOutcome {
        compacted: true,
        history: build_compacted_history(&trimmed, kept),
        folded_messages,
        kept_messages,
        summary: trimmed,
        message: None,
    })
}
