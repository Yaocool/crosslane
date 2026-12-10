//! Lossless input partitioning for semantic checkpoints. Only the already
//! rendered, tool-free summary transcript is split; live tool JSON stays intact.

use std::collections::VecDeque;

use super::{
    credential_reference_ranges, encode_text_bounded, estimated_text_tokens, Arc,
    KiroHistoryMessage, KiroPayload, TokenCountCache,
};
use crate::sanitize_kiro_tool_history;

const MAX_SUMMARY_PARTS: usize = 16;
// Store content hashes and counts only. Large summaries revisit the same
// records during packing and verification, often exceeding the shared LRU.
const MAX_SUMMARY_CACHE_ENTRIES: usize = 4096;
const PART_INSTRUCTION: &str = "\n\nThis is a contiguous part of a larger conversation. Report the concrete facts and exact identifiers found in THIS part. Other facts and earlier work may occur in other parts: omit claims that they are absent, unknown, null, not provided, or only examples merely because they are not visible here. Do not request those facts again. Another model will consolidate all part summaries in chronological order. Only explicit later corrections or changed decisions supersede earlier facts; missing information in this part is not a correction.";

/// The full source is masked before any record can be split. Its token counts
/// are reusable throughout this partition attempt.
pub struct CompactionSummaryInput {
    payload: KiroPayload,
    tokenizer: TokenCountCache,
}

pub struct CompactionSummaryPart {
    pub payload: KiroPayload,
    pub input_tokens: usize,
}

impl TokenCountCache {
    /// Keeps the complete summary input when it fits. Otherwise packs whole
    /// messages and splits only an individually oversized rendered text at
    /// lossless UTF-8 token boundaries. Every input character and document is
    /// assigned to a part; exceeding a bound returns an error, never a prefix.
    pub async fn partition_compaction_summary(
        &self,
        payload: KiroPayload,
        maximum: usize,
    ) -> Result<Vec<KiroPayload>, String> {
        self.partition_compaction_summary_with_limits(payload, maximum, usize::MAX)
            .await
    }

    /// Enforce serialized bytes as well as estimated tokens before dispatch.
    pub async fn partition_compaction_summary_with_limits(
        &self,
        payload: KiroPayload,
        maximum: usize,
        maximum_bytes: usize,
    ) -> Result<Vec<KiroPayload>, String> {
        let input = self.prepare_compaction_summary(&payload);
        Ok(input
            .partition(maximum, maximum_bytes)
            .await?
            .into_iter()
            .map(|part| part.payload)
            .collect())
    }

    pub fn prepare_compaction_summary(&self, payload: &KiroPayload) -> CompactionSummaryInput {
        let payload = crate::prepare_redacted_kiro_payload(payload, &[]);
        let entries = payload
            .conversation_state
            .history
            .len()
            .saturating_add(2)
            .min(MAX_SUMMARY_CACHE_ENTRIES);
        let capacity = std::num::NonZeroUsize::new(entries).expect("includes summary framing");
        let tokenizer = if capacity > super::lock(&self.state).cache.cap() {
            Self::with_tokenizer(Arc::clone(&self.tokenizer), capacity)
        } else {
            self.clone()
        };
        CompactionSummaryInput { payload, tokenizer }
    }

    async fn summary_size(&self, payload: &KiroPayload) -> Result<(usize, usize), String> {
        let prepared = crate::prepare_redacted_kiro_payload(payload, &[]);
        let tokens = self.estimate_prepared_kiro_payload(&prepared).await?;
        Ok((tokens, payload_bytes(&prepared)?))
    }
}

impl CompactionSummaryInput {
    pub async fn input_tokens(&self) -> Result<usize, String> {
        self.tokenizer
            .estimate_prepared_kiro_payload(&self.payload)
            .await
    }

    pub async fn partition(
        self,
        maximum: usize,
        maximum_bytes: usize,
    ) -> Result<Vec<CompactionSummaryPart>, String> {
        let tokenizer = &self.tokenizer;
        let mut normalized = self.payload.clone();
        sanitize_kiro_tool_history(&mut normalized);
        let (input_tokens, bytes) = tokenizer.summary_size(&normalized).await?;
        if input_tokens <= maximum && bytes <= maximum_bytes {
            return Ok(vec![CompactionSummaryPart {
                payload: normalized,
                input_tokens,
            }]);
        }
        drop(normalized);
        let mut payload = self.payload;
        payload
            .conversation_state
            .current_message
            .user_input_message
            .content
            .push_str(PART_INSTRUCTION);
        let mut pending: VecDeque<_> =
            std::mem::take(&mut payload.conversation_state.history).into();
        let mut parts = Vec::new();
        let mut part = payload.clone();
        let (base_tokens, base_bytes) = tokenizer.summary_size(&payload).await?;
        let mut part_tokens = base_tokens;
        let mut part_bytes = base_bytes;
        while let Some(message) = pending.pop_front() {
            // Count each record once, including its worst-case alternating-role
            // framing. Recounting the entire growing chunk is quadratic for
            // conversations with many short messages.
            let mut candidate = payload.clone();
            candidate.conversation_state.history.push(message.clone());
            sanitize_kiro_tool_history(&mut candidate);
            let (candidate_tokens, candidate_bytes) = tokenizer.summary_size(&candidate).await?;
            let message_tokens = candidate_tokens.saturating_sub(base_tokens);
            let message_bytes = candidate_bytes
                .saturating_sub(base_bytes)
                .saturating_add(16);
            if part_tokens.saturating_add(message_tokens) <= maximum
                && part_bytes.saturating_add(message_bytes) <= maximum_bytes
            {
                // Keep the unnormalized records while packing so synthesized
                // role placeholders do not accumulate between attempts.
                part.conversation_state.history.push(message);
                part_tokens = part_tokens.saturating_add(message_tokens);
                part_bytes = part_bytes.saturating_add(message_bytes);
                continue;
            }
            if !part.conversation_state.history.is_empty() {
                sanitize_kiro_tool_history(&mut part);
                parts.push(part);
                if parts.len() >= MAX_SUMMARY_PARTS {
                    return Err("summary input exceeds the 16-part limit".into());
                }
                part = payload.clone();
                part_tokens = base_tokens;
                part_bytes = base_bytes;
                pending.push_front(message);
                continue;
            }

            let mut empty_message = message.clone();
            history_text_mut(&mut empty_message)?.clear();
            let mut overhead = payload.clone();
            overhead.conversation_state.history.push(empty_message);
            sanitize_kiro_tool_history(&mut overhead);
            let (overhead, overhead_bytes) = tokenizer.summary_size(&overhead).await?;
            // Also leave room for independently encoded fragment boundaries.
            let budget = maximum.saturating_sub(overhead).saturating_sub(32);
            let byte_budget = maximum_bytes
                .saturating_sub(overhead_bytes)
                .saturating_sub(32);
            if budget < 32 || byte_budget < 32 {
                return Err(
                    "summary instructions or an indivisible document exceed its model window"
                        .into(),
                );
            }
            let mut template = message;
            let content = std::mem::take(history_text_mut(&mut template)?);
            let fragments = tokenizer
                .split_summary_text_with_limits(content, budget, byte_budget)
                .await?;
            if fragments.len() < 2 {
                return Err("summary message cannot fit its model window".into());
            }
            let mut records = Vec::with_capacity(fragments.len());
            for (index, fragment) in fragments.into_iter().enumerate() {
                let mut record = template.clone();
                *history_text_mut(&mut record)? = fragment;
                if index > 0 {
                    if let Some(user) = &mut record.user_input_message {
                        user.documents.clear();
                    }
                }
                records.push(record);
            }
            for record in records.into_iter().rev() {
                pending.push_front(record);
            }
        }
        if !part.conversation_state.history.is_empty() {
            sanitize_kiro_tool_history(&mut part);
            parts.push(part);
        }
        if parts.is_empty() {
            return Err("summary instructions exceed its model window".into());
        }
        let count = parts.len();
        let output_budget = payload.max_output_tokens().unwrap_or(1024);
        let mut measured = Vec::with_capacity(count);
        for (index, mut part) in parts.into_iter().enumerate() {
            part.conversation_state.conversation_id = format!(
                "{}-part-{}",
                payload.conversation_state.conversation_id,
                index + 1
            );
            if let Some(config) = &mut part.inference_config {
                config.max_tokens = Some((output_budget / count as u32).max(128));
            }
            let (input_tokens, bytes) = tokenizer.summary_size(&part).await?;
            if input_tokens > maximum || bytes > maximum_bytes {
                return Err("normalized summary part exceeds its model window".into());
            }
            measured.push(CompactionSummaryPart {
                payload: part,
                input_tokens,
            });
        }
        Ok(measured)
    }
}

impl TokenCountCache {
    #[cfg(test)]
    async fn split_summary_text(
        &self,
        text: String,
        maximum: usize,
    ) -> Result<Vec<String>, String> {
        self.split_summary_text_with_limits(text, maximum, usize::MAX)
            .await
    }

    async fn split_summary_text_with_limits(
        &self,
        text: String,
        maximum: usize,
        maximum_bytes: usize,
    ) -> Result<Vec<String>, String> {
        let tokenizer = Arc::clone(&self.tokenizer);
        tokio::task::spawn_blocking(move || {
            let tokens = encode_text_bounded(&tokenizer, &text);
            let references = credential_reference_ranges(&text);
            let mut start = 0;
            let mut byte_start = 0;
            let mut parts = Vec::new();
            while start < tokens.len() {
                if parts.len() >= MAX_SUMMARY_PARTS {
                    return Err("summary text exceeds the 16-part limit".into());
                }
                let mut end = (start + maximum).min(tokens.len());
                let fragment = loop {
                    if end == start {
                        return Err(if references.is_empty() {
                            "summary token budget cannot hold one UTF-8 character"
                        } else {
                            "summary budget cannot hold an indivisible credential reference"
                        }
                        .into());
                    }
                    if let Ok(fragment) = tokenizer.decode(tokens[start..end].to_vec()) {
                        let byte_end = byte_start + fragment.len();
                        if references
                            .iter()
                            .any(|range| range.start < byte_end && byte_end < range.end)
                        {
                            end -= 1;
                            continue;
                        }
                        let estimate = estimated_text_tokens(&tokenizer, &fragment);
                        let bytes = serde_json::to_vec(&fragment)
                            .map_err(|error| error.to_string())?
                            .len()
                            .saturating_sub(2);
                        if bytes > maximum_bytes {
                            end = start
                                + ((end - start).saturating_mul(maximum_bytes) / bytes)
                                    .min(end - start - 1);
                            continue;
                        }
                        if estimate <= maximum {
                            break fragment;
                        }
                        end = end.saturating_sub(estimate - maximum).max(start);
                        continue;
                    }
                    end -= 1;
                };
                byte_start += fragment.len();
                parts.push(fragment);
                start = end;
            }
            Ok(parts)
        })
        .await
        .map_err(|error| error.to_string())?
    }
}

fn payload_bytes(prepared: &KiroPayload) -> Result<usize, String> {
    serde_json::to_vec(prepared)
        .map(|bytes| bytes.len())
        .map_err(|error| error.to_string())
}

fn history_text_mut(message: &mut KiroHistoryMessage) -> Result<&mut String, String> {
    if let Some(user) = &mut message.user_input_message {
        return Ok(&mut user.content);
    }
    if let Some(assistant) = &mut message.assistant_response_message {
        return Ok(&mut assistant.content);
    }
    Err("summary history record has no text".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{claude_to_kiro, compaction_summary_payload, ClaudeRequest, TranslationOptions};

    #[tokio::test]
    async fn partition_reuses_measured_source_records_beyond_the_shared_lru() {
        let cache = TokenCountCache::new(2).unwrap();
        let history: Vec<_> = (0..24)
            .map(|index| {
                serde_json::json!({"userInputMessage": {
                    "content": format!("Record {index}: {}", "work log ".repeat(100)),
                    "modelId": "summary", "origin": "CLI"
                }})
            })
            .collect();
        let payload = serde_json::from_value(serde_json::json!({"conversationState": {
            "chatTriggerType": "MANUAL", "conversationId": "fixture", "history": history,
            "currentMessage": {"userInputMessage": {
                "content": "Summarize.", "modelId": "summary", "origin": "CLI"
            }}
        }}))
        .unwrap();
        let input = cache.prepare_compaction_summary(&payload);
        let budget = input.input_tokens().await.unwrap() / 2;
        let local = input.tokenizer.clone();
        let misses = local.stats().misses;
        let parts = input.partition(budget, usize::MAX).await.unwrap();
        assert!(parts.len() > 1);
        // Only the new partition instructions require another long-text count.
        assert!(local.stats().misses <= misses + 1);
        for part in parts {
            assert_eq!(
                part.input_tokens,
                cache.estimate_kiro_payload(&part.payload).await.unwrap()
            );
            assert!(part.input_tokens <= budget);
        }
    }

    #[tokio::test]
    async fn source_credentials_are_masked_before_small_summary_parts_are_split() {
        let cache = TokenCountCache::new(32).unwrap();
        let secret = "opaqueP5m9Q2r7S4t6U8v3".repeat(30);
        let source = format!(
            "Before {}\npassword={secret}\nAfter {}",
            "background fact ".repeat(200),
            "later fact ".repeat(200)
        );
        let mut payload: KiroPayload = serde_json::from_value(serde_json::json!({
            "conversationState":{
                "chatTriggerType":"MANUAL", "conversationId":"fixture",
                "history":[{"userInputMessage":{
                    "content":source, "modelId":"model", "origin":"CLI"
                }}],
                "currentMessage":{"userInputMessage":{
                    "content":"Summarize the supplied source.", "modelId":"model", "origin":"CLI"
                }}
            }
        }))
        .unwrap();
        let session = crate::RedactionSession::new();
        payload.redaction_session = Some(session.clone());
        let prepared = crate::prepare_redacted_kiro_payload(&payload, &[]);
        let expected = &prepared.conversation_state.history[0]
            .user_input_message
            .as_ref()
            .unwrap()
            .content;
        let input = cache.prepare_compaction_summary(&payload);
        assert_eq!(
            input.input_tokens().await.unwrap(),
            cache.estimate_kiro_payload(&payload).await.unwrap()
        );
        let parts = input.partition(500, 3500).await.unwrap();
        assert!(parts.len() > 1);
        let mut joined = String::new();
        for part in parts {
            assert_eq!(
                part.input_tokens,
                cache.estimate_kiro_payload(&part.payload).await.unwrap()
            );
            assert!(part.input_tokens <= 500);
            let part = part.payload;
            let wire =
                serde_json::to_string(&crate::prepare_redacted_kiro_payload(&part, &[])).unwrap();
            assert!(wire.len() <= 3500);
            for fragment in [secret.as_str(), &secret[..64], &secret[64..128]] {
                assert!(
                    !wire.contains(fragment),
                    "a source credential fragment reached a summary part"
                );
            }
            for user in part
                .conversation_state
                .history
                .iter()
                .filter_map(|record| record.user_input_message.as_ref())
            {
                joined.push_str(&user.content);
            }
        }
        assert_eq!(&joined, expected);
        assert_eq!(credential_reference_ranges(&joined).len(), 1);
        assert_eq!(session.restore_text(&joined), source);
    }

    #[tokio::test]
    async fn summary_splits_preserve_whole_references_and_reject_an_indivisible_one() {
        let cache = TokenCountCache::new(16).unwrap();
        let session = crate::RedactionSession::new();
        let reference = session
            .redact_text("password=opaque-reference-fixture", &[])
            .strip_prefix("password=")
            .unwrap()
            .to_owned();
        let capsule = format!(
            "__CROSSLANE_CHECKPOINT_{}__",
            base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                b"\"capsule-fixture\""
            )
        );
        let source = format!(
            "{} {reference} {} {capsule} {}",
            "old fact ".repeat(20),
            "middle fact ".repeat(20),
            "new fact ".repeat(20)
        );
        let parts = cache.split_summary_text(source.clone(), 64).await.unwrap();
        assert!(parts.len() > 1);
        assert_eq!(parts.concat(), source);
        assert!(parts.iter().any(|part| part.contains(&reference)));
        assert!(parts.iter().any(|part| part.contains(&capsule)));
        let error = cache.split_summary_text(reference, 4).await.unwrap_err();
        assert!(
            error.contains("indivisible credential reference"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn oversized_current_source_is_partitioned_once_with_byte_and_token_limits() {
        let cache = TokenCountCache::new(16).unwrap();
        let current = format!("CURRENT_EARLY=alpha\n{}CURRENT_MIDDLE=beta; parameter=77 replaces 42\n{}CURRENT_LATE=gamma", " ".repeat(12_000), " log 雪🦀\n".repeat(400));
        let request: ClaudeRequest = serde_json::from_value(serde_json::json!({
            "model":"source", "max_tokens":64,
            "messages":[{"role":"user","content":"OLD_FACT=anchor; parameter=42"},
                {"role":"assistant","content":"ack"}, {"role":"user","content":current}]
        }))
        .unwrap();
        let source = claude_to_kiro(&request, &TranslationOptions::new("target", "AI_EDITOR"));
        let plan = cache
            .plan_kiro_compaction(&source, 6000, 0)
            .await
            .unwrap()
            .unwrap();
        let summary = compaction_summary_payload(&source, &plan, "target");
        let expected = summary
            .conversation_state
            .history
            .iter()
            .filter_map(|m| m.user_input_message.as_ref())
            .map(|m| m.content.as_str())
            .collect::<String>();
        let parts = cache
            .partition_compaction_summary_with_limits(summary, 6000, 6000)
            .await
            .unwrap();
        assert!(parts.len() > 1);
        let mut actual = String::new();
        for part in parts {
            assert!(cache.estimate_kiro_payload(&part).await.unwrap() <= 6000);
            assert!(payload_bytes(&part).unwrap() <= 6000);
            let instruction = &part
                .conversation_state
                .current_message
                .user_input_message
                .content;
            assert!(!instruction.contains("CURRENT_MIDDLE"));
            for user in part
                .conversation_state
                .history
                .iter()
                .filter_map(|m| m.user_input_message.as_ref())
            {
                actual.push_str(&user.content);
            }
        }
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn partitions_preserve_every_character_and_stay_within_the_window() {
        let cache = TokenCountCache::new(16).unwrap();
        let text = format!(
            "EARLY=cobalt-731\n{}MIDDLE=mango-482\n{}LATE=spruce-956",
            "雪人☃ e\u{301} 🦀 \"JSON\": [null, true] log\n".repeat(200),
            "事件日志 observation green\n".repeat(500)
        );
        let request: ClaudeRequest = serde_json::from_value(serde_json::json!({
            "model":"source", "max_tokens":64,
            "messages":[{"role":"user","content":text},
                {"role":"assistant","content":"SEED_READY"},
                {"role":"user","content":"Recall every exact identifier"}]
        }))
        .unwrap();
        let source = claude_to_kiro(&request, &TranslationOptions::new("target", "AI_EDITOR"));
        let plan = cache
            .plan_kiro_compaction(&source, 3000, 0)
            .await
            .unwrap()
            .unwrap();
        let summary = compaction_summary_payload(&source, &plan, "target");
        let expected = summary
            .conversation_state
            .history
            .iter()
            .filter_map(|message| message.user_input_message.as_ref())
            .map(|user| user.content.as_str())
            .collect::<String>();
        let parts = cache
            .partition_compaction_summary(summary, 3000)
            .await
            .unwrap();
        assert!(parts.len() > 1);
        let mut restored = String::new();
        for part in &parts {
            assert!(cache.estimate_kiro_payload(part).await.unwrap() <= 3000);
            for message in &part.conversation_state.history {
                if let Some(user) = &message.user_input_message {
                    restored.push_str(&user.content);
                }
            }
        }
        assert_eq!(restored, expected);
        assert_eq!(
            source.conversation_state.history[source.protected_history_messages]
                .user_input_message
                .as_ref()
                .unwrap()
                .content,
            text
        );
    }

    #[tokio::test]
    async fn utf8_splits_round_trip_and_excess_parts_return_an_error() {
        let cache = TokenCountCache::new(16).unwrap();
        let input = "雪☃🦀e\u{301}\n".repeat(40);
        let parts = cache.split_summary_text(input.clone(), 64).await.unwrap();
        assert_eq!(parts.concat(), input);
        for part in parts {
            assert!(cache.count(part).await.unwrap() <= 64);
        }
        assert!(cache
            .split_summary_text("word ".repeat(2000), 32)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn long_tool_results_keep_middle_facts_and_documents_are_attached_once() {
        let cache = TokenCountCache::new(16).unwrap();
        let result = format!(
            "TOOL_EARLY={}\n{}\nTOOL_MIDDLE={}\n{}\nTOOL_LATE={}",
            "cobalt",
            "log 雪☃ ".repeat(500),
            "mango",
            "log 🦀 ".repeat(500),
            "spruce"
        );
        let request: ClaudeRequest = serde_json::from_value(serde_json::json!({
            "model":"source", "max_tokens":64,
            "tools":[{"name":"Read","input_schema":{"type":"object"}}],
            "messages":[{"role":"user","content":"Read the receipt"},
                {"role":"assistant","content":[{"type":"tool_use","id":"read-1","name":"Read","input":{"file_path":"receipt.txt"}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"read-1","content":result}]},
                {"role":"assistant","content":"READ_DONE"},
                {"role":"user","content":"Recall the tool result facts"}]
        })).unwrap();
        let mut source = claude_to_kiro(&request, &TranslationOptions::new("target", "AI_EDITOR"));
        source.conversation_state.history[source.protected_history_messages]
            .user_input_message
            .as_mut()
            .unwrap()
            .documents
            .push(
                serde_json::from_value(serde_json::json!({
                    "format":"pdf", "name":"receipt.pdf", "source":{"bytes":"aGVsbG8="}
                }))
                .unwrap(),
            );
        let plan = cache
            .plan_kiro_compaction(&source, 2200, 0)
            .await
            .unwrap()
            .unwrap();
        let payload = compaction_summary_payload(&source, &plan, "target");
        let parts = cache
            .partition_compaction_summary(payload, 2200)
            .await
            .unwrap();
        assert!(parts.len() > 1);
        let text = parts
            .iter()
            .map(|p| serde_json::to_string(p).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        for fact in [
            "TOOL_EARLY=cobalt",
            "TOOL_MIDDLE=mango",
            "TOOL_LATE=spruce",
            "read-1",
            "receipt.txt",
        ] {
            assert!(text.contains(fact), "summary input lost {fact}");
        }
        assert!(!text.contains("\"toolUses\":"));
        assert!(!text.contains("\"toolResults\":"));
        let mut documents = 0;
        for part in &parts {
            assert!(cache.estimate_kiro_payload(part).await.unwrap() <= 2200);
            for message in &part.conversation_state.history {
                if let Some(user) = &message.user_input_message {
                    documents += user.documents.len();
                }
            }
        }
        assert_eq!(documents, 1);
        assert!(cache
            .partition_compaction_summary(parts[0].clone(), 32)
            .await
            .is_err());
    }
}
