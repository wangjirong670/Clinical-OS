use std::collections::HashSet;

use serde_json::json;
use uuid::Uuid;

use crate::protocol::{ChatMessage, Role};

/// Build a deterministic UUIDv5-tagged synthetic `"aborted"` tool_result payload
/// for a cancelled, timed-out, or crash-recovered `tool_call` (Tier 2 #5, #6).
pub fn synthetic_aborted_output(call_id: &str, reason: &str) -> String {
    let synthetic_id = Uuid::new_v5(
        &Uuid::NAMESPACE_OID,
        format!("clinical-os:aborted-tool:{call_id}").as_bytes(),
    );
    json!({
        "ok": false,
        "aborted": true,
        "call_id": call_id,
        "synthetic_id": synthetic_id.to_string(),
        "error": reason,
    })
    .to_string()
}

/// Normalize conversation history before sending to an upstream LLM provider (Tier 2 #6):
/// - Every `assistant` message carrying `tool_calls` MUST be immediately followed by matching
///   `tool` result messages for every `call_id`; any missing `call_id` gets a deterministic
///   UUIDv5 synthetic `"aborted"` `Role::Tool` inserted right after the assistant/existing results.
/// - Any orphan or duplicate `Role::Tool` message whose `tool_call_id` does not match an active
///   preceding `assistant.tool_calls` batch is removed.
pub fn normalize_history(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    let mut out = Vec::with_capacity(messages.len());
    let mut pending_call_ids: Vec<String> = Vec::new();
    let mut seen_call_ids: HashSet<String> = HashSet::new();

    let flush_missing = |out: &mut Vec<ChatMessage>,
                         pending: &mut Vec<String>,
                         seen: &mut HashSet<String>| {
        for call_id in pending.drain(..) {
            if !seen.contains(&call_id) {
                out.push(ChatMessage::tool_result(
                    call_id.clone(),
                    synthetic_aborted_output(
                        &call_id,
                        "aborted: tool call had no recorded result before next turn",
                    ),
                ));
            }
        }
        seen.clear();
    };

    for msg in messages {
        if msg.role == Role::Tool {
            if let Some(cid) = msg.tool_call_id.as_deref() {
                if pending_call_ids.iter().any(|p| p == cid) && seen_call_ids.insert(cid.to_string())
                {
                    out.push(msg.clone());
                }
            }
            continue;
        }

        if !pending_call_ids.is_empty() {
            flush_missing(&mut out, &mut pending_call_ids, &mut seen_call_ids);
        }

        if msg.role == Role::Assistant {
            if let Some(calls) = msg.tool_calls.as_ref().filter(|c| !c.is_empty()) {
                for call in calls {
                    pending_call_ids.push(call.id.clone());
                }
            }
        }

        out.push(msg.clone());
    }

    if !pending_call_ids.is_empty() {
        flush_missing(&mut out, &mut pending_call_ids, &mut seen_call_ids);
    }

    out
}

/// Trim oldest non-system history entries down to at most `max_non_system` messages,
/// removing `assistant(tool_calls)` + its paired `tool` outputs atomically so trimming
/// never leaves orphan `tool_call` or `tool_result` entries (Tier 2 #6).
pub fn trim_history_preserving_pairs(
    messages: &[ChatMessage],
    max_non_system: usize,
) -> Vec<ChatMessage> {
    let normalized = normalize_history(messages);
    let mut leading_system = Vec::new();
    let mut rest_start = 0usize;
    while rest_start < normalized.len() && normalized[rest_start].role == Role::System {
        leading_system.push(normalized[rest_start].clone());
        rest_start += 1;
    }

    let rest = &normalized[rest_start..];
    if rest.len() <= max_non_system {
        return normalized;
    }

    // Group non-system messages into atomic blocks:
    // an assistant message with tool_calls + all immediately following Role::Tool messages.
    let mut blocks: Vec<Vec<ChatMessage>> = Vec::new();
    let mut idx = 0usize;
    while idx < rest.len() {
        let msg = &rest[idx];
        let has_calls = msg.role == Role::Assistant
            && msg
                .tool_calls
                .as_ref()
                .map(|c| !c.is_empty())
                .unwrap_or(false);
        if has_calls {
            let mut block = vec![msg.clone()];
            idx += 1;
            while idx < rest.len() && rest[idx].role == Role::Tool {
                block.push(rest[idx].clone());
                idx += 1;
            }
            blocks.push(block);
        } else {
            blocks.push(vec![msg.clone()]);
            idx += 1;
        }
    }

    let mut total: usize = blocks.iter().map(Vec::len).sum();
    let mut drop_idx = 0usize;
    while total > max_non_system && drop_idx + 1 < blocks.len() {
        total -= blocks[drop_idx].len();
        drop_idx += 1;
    }

    let mut result = leading_system;
    for block in blocks.into_iter().skip(drop_idx) {
        result.extend(block);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ToolCall, ToolCallFunction};

    fn tc(id: &str, name: &str) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            kind: "function".to_string(),
            function: ToolCallFunction {
                name: name.to_string(),
                arguments: "{}".to_string(),
            },
        }
    }

    #[test]
    fn normalize_inserts_deterministic_aborted_for_missing_calls_and_drops_orphans() {
        let history = vec![
            ChatMessage::tool_result("orphan_before", "stale"),
            ChatMessage::user("帮我算分"),
            ChatMessage::assistant_tool_calls("", vec![tc("c1", "calc"), tc("c2", "date_diff")]),
            ChatMessage::tool_result("c1", r#"{"ok":true}"#),
            ChatMessage::tool_result("c1", r#"{"ok":true,"dup":true}"#),
            ChatMessage::tool_result("orphan_mid", "bogus"),
            ChatMessage::user("继续"),
        ];

        let norm1 = normalize_history(&history);
        let norm2 = normalize_history(&history);
        assert_eq!(norm1, norm2, "UUIDv5 synthetic aborted output must be deterministic");

        // Expected order: user, assistant(c1,c2), tool(c1), tool(c2 synthetic aborted), user
        assert_eq!(norm1.len(), 5);
        assert_eq!(norm1[0].role, Role::User);
        assert_eq!(norm1[1].role, Role::Assistant);
        assert_eq!(norm1[2].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(norm1[3].tool_call_id.as_deref(), Some("c2"));
        assert!(norm1[3].content.contains(r#""aborted":true"#));
        assert_eq!(norm1[4].role, Role::User);
    }

    #[test]
    fn trim_removes_tool_call_and_results_as_atomic_pair() {
        let history = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("u1"),
            ChatMessage::assistant_tool_calls("", vec![tc("c1", "calc")]),
            ChatMessage::tool_result("c1", "75.0"),
            ChatMessage::assistant("75分"),
            ChatMessage::user("u2"),
        ];

        // Allow at most 2 non-system messages -> keeps assistant("75分") + user("u2"),
        // drops u1 and the entire (assistant_tool_calls + tool_result) block atomically.
        let trimmed = trim_history_preserving_pairs(&history, 2);
        assert_eq!(trimmed.len(), 3);
        assert_eq!(trimmed[0].role, Role::System);
        assert_eq!(trimmed[1].content, "75分");
        assert_eq!(trimmed[2].content, "u2");
    }
}
