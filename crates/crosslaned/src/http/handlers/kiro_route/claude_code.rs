//! Only client-managed Messages turns can move between Kiro models. Session
//! hints are fine when the client supplies the conversation on every turn.
use std::collections::HashSet;

use crosslane_translate::context::is_claude_code_compaction_turn;
use serde_json::Value;

/// Inspect the wire envelope before normalization. Normal Messages validation
/// still checks schemas, IDs, allowed callers and generation options.
pub(super) fn self_contained(body: &Value) -> bool {
    let Some(messages) = body["messages"].as_array() else {
        return false;
    };
    let tools = body["tools"].as_array().map_or(&[][..], Vec::as_slice);
    // An effort change can insert a system message between or after turns.
    // It neither starts a turn nor makes a plain prompt a conversation.
    let mut turns = messages.iter().rev().filter(|m| m["role"] != "system");
    let Some(last) = turns.next() else {
        return false;
    };
    if last["role"] != "user"
        // Adjacent user messages are one turn, including across system records.
        || (tools.is_empty() && !turns.any(|m| m["role"] == "assistant"))
        || is_claude_code_compaction_turn(&last["content"], body["tool_choice"]["type"].as_str())
        || tools.iter().any(|tool| {
            !tool["name"].is_string() || (tool.get("type").is_some() && tool["type"] != "custom")
        })
    {
        return false;
    }
    // Do not accept opaque server state, hosted tools or future extensions
    // whose semantics could disappear during translation.
    const FIELDS: &[&str] = &[
        "model",
        "messages",
        "max_tokens",
        "temperature",
        "top_p",
        "top_k",
        "stop_sequences",
        "stream",
        "system",
        "tools",
        "tool_choice",
        "thinking",
        "output_config",
        "cache_control",
        "service_tier",
        "metadata",
        "conversation_id",
        "conversationId",
        "context_management",
        "safeguards",
    ];
    if !body
        .as_object()
        .is_some_and(|obj| obj.keys().all(|k| FIELDS.contains(&k.as_str())))
        || !body.get("system").is_none_or(|v| text_blocks(v, false))
    {
        return false;
    }

    // Keep parallel tool calls intact. An orphaned result or pending call
    // might depend on another session, so leave those on the original model.
    let mut pending = HashSet::new();
    let mut previous_role = None;
    for message in messages {
        let role = message["role"].as_str();
        // Translation merges adjacent same-role messages across system
        // records. A parallel call can span several assistant messages.
        if !matches!(role, Some("user" | "assistant" | "system"))
            || (role == Some("assistant") && previous_role == Some("user") && !pending.is_empty())
        {
            return false;
        }
        if role != Some("system") {
            previous_role = role;
        }
        let content = &message["content"];
        if content.is_string() {
            continue;
        }
        let Some(blocks) = content.as_array() else {
            return false;
        };
        for block in blocks {
            match (role, block["type"].as_str()) {
                (_, Some("text")) | (Some("assistant"), Some("thinking" | "redacted_thinking")) => {
                }
                (Some("assistant"), Some("tool_use")) => {
                    if block
                        .get("caller")
                        .is_some_and(|caller| caller["type"] != "direct")
                        || !block["id"].as_str().is_some_and(|id| pending.insert(id))
                    {
                        return false;
                    }
                }
                (Some("user"), Some("tool_result")) => {
                    if !block["tool_use_id"]
                        .as_str()
                        .is_some_and(|id| pending.remove(id))
                        || !block.get("content").is_none_or(|v| text_blocks(v, true))
                    {
                        return false;
                    }
                }
                _ => return false,
            }
        }
    }
    pending.is_empty()
}

fn text_blocks(content: &Value, allow_tool_reference: bool) -> bool {
    content.is_string()
        || content.as_array().is_some_and(|blocks| {
            blocks.iter().all(|block| {
                block["type"] == "text"
                    || (allow_tool_reference && block["type"] == "tool_reference")
            })
        })
}
