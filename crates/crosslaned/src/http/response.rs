use std::collections::{BTreeMap, HashSet};

use crosslane_kiro::{KiroCitation, KiroEvent, UsageInfo};
use crosslane_translate::redaction::RedactionSession;
use crosslane_translate::{
    ClaudeContextEditStats, ClaudeServerToolEmission, ClaudeToolSearchTrace, ClaudeWebSearchTrace,
    KiroToolUse, WebSearchReplayCodec, WebSearchReplayError,
};
use serde_json::{json, Value};

mod tagged_summary;
use tagged_summary::TaggedSummary;
mod usage_observations;
pub(crate) use usage_observations::UsageSources;
use usage_observations::{NormalizedUsage, SuccessUsage};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiToolIdentity {
    pub kind: String,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionIterationUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Default)]
pub struct DecodedResponse {
    pub text: String,
    pub reasoning: String,
    pub(super) prior_thinking: Vec<RoundThinking>,
    /// Public text generated in the answer, never paired with a native signature.
    pub tagged_summary: String,
    pub reasoning_signature: Option<String>,
    pub redacted_thinking: Vec<String>,
    pub citations: Vec<KiroCitation>,
    pub tools: BTreeMap<String, ToolBuffer>,
    /// Cancelled calls remain private accounting evidence, never executable output.
    #[cfg(feature = "crs")]
    pub refused_tools: BTreeMap<String, ToolBuffer>,
    pub tool_searches: Vec<ClaudeToolSearchTrace>,
    pub web_searches: Vec<ClaudeWebSearchTrace>,
    /// Non-streaming order for proxy-executed server tools. Text produced
    /// before each server call must stay before that call; the final answer is
    /// rendered after the complete timeline.
    pub claude_server_events: Vec<ClaudeServerEvent>,
    /// Latest local checkpoint produced while resolving server tools.
    pub automatic_compaction: Option<crosslane_translate::ContextCompactionStats>,
    pub usage: UsageInfo,
    pub upstream_input_tokens: Option<u64>,
    pub(super) upstream_usage: UpstreamUsage,
    /// Kiro normally omits token/cache statistics. Local cache accounting uses
    /// the same tokenizer basis as input/output estimates, separately from credits.
    pub(super) cache_usage_estimated: bool,
    /// Local 1h share of `usage.cache_write_tokens`, for Claude's
    /// `cache_creation` breakdown. Zero when upstream reported the cache.
    pub(super) cache_write_1h_tokens: u64,
    pub(super) input_usage_adjusted: bool,
    pub(super) cumulative_usage_sources: Option<UsageSources>,
    pub upstream_context_usage_percentage: Option<f64>,
    /// Explicit Claude stop reason for proxy-managed server loops (for example
    /// `pause_turn`). When absent the ordinary tool/max/end inference applies.
    pub stop_reason: Option<String>,
    #[cfg(feature = "crs")]
    pub refusal_details: Option<Value>,
    /// Custom Claude stop sequence matched by the proxy response filter.
    pub stop_sequence: Option<String>,
}

/// A signature belongs only to its own generation. Keep the server-tool
/// position so JSON can emit the same block boundaries as the stream.
#[derive(Debug)]
pub(super) struct RoundThinking {
    before_event: usize,
    native: String,
    summary: String,
    signature: Option<String>,
    redacted: Vec<String>,
    /// A hidden automatic tool call has no server event to carry its text.
    pub(super) following_text: String,
}

impl DecodedResponse {
    pub(super) fn take_thinking(&mut self, before_event: usize) -> RoundThinking {
        RoundThinking {
            before_event,
            native: std::mem::take(&mut self.reasoning),
            summary: std::mem::take(&mut self.tagged_summary),
            signature: self.reasoning_signature.take(),
            redacted: std::mem::take(&mut self.redacted_thinking),
            following_text: String::new(),
        }
    }
}

fn append_thinking_blocks(
    content: &mut Vec<Value>,
    summary: &str,
    native: &str,
    signature: Option<&str>,
    redacted: &[String],
) {
    if !summary.is_empty() {
        content.push(json!({"type":"thinking","thinking":summary,"signature":""}));
    }
    if !native.is_empty() || signature.is_some() {
        content.push(json!({
            "type":"thinking","thinking":native,"signature":signature.unwrap_or_default()
        }));
    }
    for data in redacted {
        content.push(json!({"type":"redacted_thinking","data":data}));
    }
}

/// Metadata events can report different parts of one cumulative usage snapshot.
/// Keep the original input basis so later cache counters cannot replace it.
#[derive(Debug, Default)]
pub(super) struct UpstreamUsage {
    input_tokens: Option<u64>,
    uncached_input_tokens: Option<u64>,
    total_tokens: Option<u64>,
    pub(super) output_tokens: Option<u64>,
    cache_reported: bool,
    success: SuccessUsage,
}

impl DecodedResponse {
    pub fn has_upstream_cache_usage(&self) -> bool {
        !self.cache_usage_estimated
            && (self.upstream_usage.cache_reported
                || self.usage.cache_read_tokens > 0
                || self.usage.cache_write_tokens > 0)
    }

    /// Claude's per-TTL breakdown of cache writes. Present whenever the cache
    /// write count is local or non-zero; the two parts sum to the total.
    pub fn claude_cache_creation(&self) -> Value {
        let long = self
            .cache_write_1h_tokens
            .min(self.usage.cache_write_tokens);
        json!({
            "ephemeral_5m_input_tokens": self.usage.cache_write_tokens - long,
            "ephemeral_1h_input_tokens": long,
        })
    }

    /// Kiro success-path policy (D1): explicit zero input/output/cache values
    /// are placeholders, not measurements. The parser keeps raw observations
    /// for error ledgers; this only rewrites the normalized success view.
    /// A legitimate `uncachedInputTokens = 0` with positive cache is kept.
    pub fn normalize_kiro_zeros(&mut self) {
        if !self.upstream_usage.success.observed {
            return;
        }
        let usage = self.success_usage();
        self.upstream_input_tokens = usage.input;
        self.upstream_usage.output_tokens = usage.output;
        self.usage.input_tokens = usage.input.unwrap_or_default();
        self.usage.output_tokens = usage.output.unwrap_or_default();
        self.usage.cache_read_tokens = usage.read;
        self.usage.cache_write_tokens = usage.write;
        self.upstream_usage.cache_reported = usage.read > 0 || usage.write > 0;
        self.input_usage_adjusted = usage.adjusted;
    }

    fn success_usage(&self) -> NormalizedUsage {
        self.upstream_usage
            .success
            .normalized(self.has_generated_content())
    }

    /// Read-only view of `(has_upstream_cache_usage, upstream_input_tokens)`
    /// as they will be after `normalize_kiro_zeros` when `zero_fallback` is
    /// set. Lets streaming code inspect mid-round metadata without mutating
    /// or cloning the response.
    pub fn observed_upstream_usage(&self, zero_fallback: bool) -> (bool, Option<u64>, u64, u64) {
        if !zero_fallback || !self.upstream_usage.success.observed {
            return (
                self.has_upstream_cache_usage(),
                self.upstream_input_tokens,
                self.usage.cache_read_tokens,
                self.usage.cache_write_tokens,
            );
        }
        let usage = self.success_usage();
        (
            !self.cache_usage_estimated && (usage.read > 0 || usage.write > 0),
            usage.input,
            usage.read,
            usage.write,
        )
    }

    fn has_generated_content(&self) -> bool {
        !self.text.is_empty()
            || !self.reasoning.is_empty()
            || !self.tagged_summary.is_empty()
            || !self.tools.is_empty()
    }

    pub fn has_generated_output(&self) -> bool {
        self.has_generated_content() || self.usage.output_tokens > 0
    }

    pub fn token_usage_source(&self) -> &'static str {
        if let Some(sources) = self.cumulative_usage_sources {
            return if sources.input == UsageSources::UPSTREAM
                && sources.output == UsageSources::UPSTREAM
            {
                "server"
            } else {
                "estimated"
            };
        }
        if self.upstream_input_tokens.is_some()
            && self.upstream_usage.output_tokens.is_some()
            && !self.input_usage_adjusted
        {
            "server"
        } else {
            "estimated"
        }
    }

    pub fn cache_usage_source(&self) -> &'static str {
        if let Some(sources) = self.cumulative_usage_sources {
            return match sources.cache {
                UsageSources::UPSTREAM => "server",
                0 | UsageSources::UNREPORTED => "unreported",
                _ => "estimated",
            };
        }
        if self.has_upstream_cache_usage() {
            "server"
        } else if self.cache_usage_estimated {
            "estimated"
        } else {
            "unreported"
        }
    }

    pub(crate) fn usage_sources(&self) -> UsageSources {
        UsageSources {
            input: if self.input_usage_adjusted {
                UsageSources::ADJUSTED
            } else if self.upstream_input_tokens.is_some() {
                UsageSources::UPSTREAM
            } else if self.usage.input_tokens > 0 {
                UsageSources::LOCAL
            } else {
                UsageSources::UNREPORTED
            },
            output: if self.upstream_usage.output_tokens.is_some() {
                UsageSources::UPSTREAM
            } else if self.usage.output_tokens > 0 || self.has_generated_content() {
                UsageSources::LOCAL
            } else {
                UsageSources::UNREPORTED
            },
            cache: if self.cache_usage_estimated {
                UsageSources::LOCAL
            } else if self.has_upstream_cache_usage() {
                UsageSources::UPSTREAM
            } else {
                UsageSources::UNREPORTED
            },
        }
    }

    pub(crate) fn usage_field_states(&self) -> (u8, u8, u8) {
        let usage = &self.upstream_usage.success;
        (
            usage.present_fields,
            usage.zero_fields,
            usage.positive_fields,
        )
    }

    pub fn log_usage_accounting(&self, trace_id: &str) {
        tracing::info!(
            event = "proxy.usage.accounting",
            trace_id,
            token_usage_source = self.token_usage_source(),
            cache_usage_source = self.cache_usage_source(),
            input_tokens = self.usage.input_tokens,
            output_tokens = self.usage.output_tokens,
            cache_read_tokens = self.usage.cache_read_tokens,
            cache_write_tokens = self.usage.cache_write_tokens,
            "token and cache usage normalized independently of upstream credits"
        );
    }

    pub fn log_context_usage(&self, trace_id: &str, estimated_input_tokens: u64) {
        if self.upstream_input_tokens.is_some() || self.upstream_context_usage_percentage.is_some()
        {
            tracing::info!(
                event = "proxy.upstream.context_usage",
                trace_id,
                estimated_input_tokens,
                upstream_input_tokens = self.upstream_input_tokens,
                upstream_context_usage_percentage = self.upstream_context_usage_percentage,
                "upstream context accounting observed independently of local token estimates"
            );
        }
    }
    /// Removes buffered tool calls matching `predicate` in their stable map order.
    pub fn take_tool_uses_where(
        &mut self,
        mut predicate: impl FnMut(&ToolBuffer) -> bool,
    ) -> Vec<KiroToolUse> {
        let tools = std::mem::take(&mut self.tools);
        let mut selected = Vec::new();
        for (key, tool) in tools {
            if predicate(&tool) {
                selected.push(KiroToolUse {
                    tool_use_id: tool.id,
                    name: tool.name,
                    input: repair_json(&tool.input),
                });
            } else {
                self.tools.insert(key, tool);
            }
        }
        selected
    }
}

#[derive(Debug, Default)]
pub struct StopSequenceFilter {
    sequences: Vec<CompiledStopSequence>,
    pending: String,
    matched: Option<String>,
    visible_bytes: usize,
}

const THINKING_START_TAG: &str = "<thinking>";
const THINKING_END_TAG: &str = "</thinking>";

/// Normalizes Kiro's two thinking representations before protocol encoding.
///
/// Kiro usually emits `reasoningContentEvent`, but it can fall back to literal
/// `<thinking>...</thinking>` text inside `assistantResponseEvent`. Tags may be
/// split across arbitrary upstream chunks, so a small suffix must be retained
/// until the next event resolves it. When thinking was disabled for the actual
/// request, both representations are consumed without exposing their content.
#[derive(Debug)]
pub struct ThinkingContentFilter {
    enabled: bool,
    omit_summary: bool,
    tagged_summary: Option<TaggedSummary>,
    pending: String,
    in_tagged_thinking: bool,
    position: MarkdownPosition,
}

impl ThinkingContentFilter {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            omit_summary: false,
            tagged_summary: None,
            pending: String::new(),
            in_tagged_thinking: false,
            position: MarkdownPosition::default(),
        }
    }

    pub fn with_omitted_summary(mut self, omit_summary: bool) -> Self {
        self.omit_summary = omit_summary;
        self
    }

    pub fn for_payload(enabled: bool, payload: &crosslane_translate::KiroPayload) -> Self {
        let mut filter =
            Self::new(enabled).with_omitted_summary(payload.thinking_summary_omitted());
        if enabled && payload.mapped_summary_requested() {
            filter.tagged_summary = Some(TaggedSummary::default());
        }
        filter
    }

    pub fn push(&mut self, event: KiroEvent) -> Vec<KiroEvent> {
        match event {
            #[cfg(feature = "crs")]
            KiroEvent::MessageMetadata { usage }
                if super::crs::native_refusal_details(&usage).is_some() =>
            {
                self.pending.clear();
                self.in_tagged_thinking = false;
                self.tagged_summary = None;
                vec![KiroEvent::MessageMetadata { usage }]
            }
            KiroEvent::AssistantResponse { content } => {
                self.pending.push_str(&content);
                self.drain(false)
            }
            KiroEvent::Reasoning {
                mut content,
                mut signature,
                redacted_content,
            } => {
                if let Some(summary) = &mut self.tagged_summary {
                    summary.observe_native(&mut content, &mut signature);
                }
                let mut output = self.drain(false);
                if self.omit_summary {
                    // Claude display:omitted hides text, not the native
                    // signature needed to preserve multi-turn continuity.
                    content.clear();
                }
                if self.enabled
                    && (!content.is_empty() || signature.is_some() || redacted_content.is_some())
                {
                    output.push(KiroEvent::Reasoning {
                        content,
                        signature,
                        redacted_content,
                    });
                }
                output
            }
            event => {
                // A visible tool/citation ends the optional leading summary.
                // Metadata can be interleaved anywhere, even inside a tag.
                let end_prefix = self.tagged_summary.is_some()
                    && matches!(
                        event,
                        KiroEvent::ToolUse { .. } | KiroEvent::Citations { .. }
                    );
                let mut output = self.drain(end_prefix);
                output.push(event);
                output
            }
        }
    }

    pub fn finish(&mut self) -> Vec<KiroEvent> {
        self.drain(true)
    }

    fn drain(&mut self, finish: bool) -> Vec<KiroEvent> {
        let mut output = Vec::new();
        if let Some(summary) = &mut self.tagged_summary {
            if !summary.drain(&mut self.pending, finish, &mut output) {
                return output;
            }
        }
        loop {
            if self.in_tagged_thinking {
                if let Some(end) = self.pending.find(THINKING_END_TAG) {
                    let content = take_prefix(&mut self.pending, end + THINKING_END_TAG.len());
                    if self.enabled && !self.omit_summary {
                        push_text(&mut output, content);
                    }
                    self.in_tagged_thinking = false;
                    self.position = MarkdownPosition::default();
                    self.position.advance(THINKING_END_TAG);
                    continue;
                }
                // Retain only a possible closing-tag suffix, never the entire
                // reasoning body. Visible reasoning remains ordinary tagged
                // text; streaming must not invent native thinking signatures.
                let split = if finish {
                    self.pending.len()
                } else {
                    safe_prefix_len(&self.pending, THINKING_END_TAG)
                };
                let content = take_prefix(&mut self.pending, split);
                if self.enabled && !self.omit_summary {
                    push_text(&mut output, content);
                }
                if finish {
                    self.in_tagged_thinking = false;
                }
                break;
            }

            if let Some(start) = self.pending.find(THINKING_START_TAG) {
                let content = take_prefix(&mut self.pending, start);
                self.position.advance(&content);
                push_text(&mut output, content);
                let tag = take_prefix(&mut self.pending, THINKING_START_TAG.len());
                self.position.advance(&tag);
                if self.position.in_code() {
                    push_text(&mut output, tag);
                } else {
                    self.in_tagged_thinking = true;
                    if self.enabled && !self.omit_summary {
                        push_text(&mut output, tag);
                    }
                }
                continue;
            }
            let split = if finish {
                self.pending.len()
            } else {
                safe_prefix_len(&self.pending, THINKING_START_TAG)
            };
            if split > 0 {
                let content = take_prefix(&mut self.pending, split);
                self.position.advance(&content);
                push_text(&mut output, content);
            }
            break;
        }
        output
    }
}

fn safe_prefix_len(value: &str, delimiter: &str) -> usize {
    let max_retained = value.len().min(delimiter.len().saturating_sub(1));
    for retained in (1..=max_retained).rev() {
        let split = value.len() - retained;
        if value.is_char_boundary(split)
            && delimiter.as_bytes().starts_with(&value.as_bytes()[split..])
        {
            return split;
        }
    }
    value.len()
}

fn take_prefix(value: &mut String, end: usize) -> String {
    value.drain(..end).collect()
}

fn push_text(output: &mut Vec<KiroEvent>, content: String) {
    if !content.is_empty() {
        output.push(KiroEvent::AssistantResponse { content });
    }
}

#[derive(Debug)]
struct CompiledStopSequence {
    value: String,
    failure: Vec<usize>,
    state: usize,
}

impl CompiledStopSequence {
    fn new(value: String) -> Self {
        let bytes = value.as_bytes();
        let mut failure = vec![0; bytes.len()];
        let mut prefix = 0;
        for index in 1..bytes.len() {
            while prefix > 0 && bytes[index] != bytes[prefix] {
                prefix = failure[prefix - 1];
            }
            if bytes[index] == bytes[prefix] {
                prefix += 1;
            }
            failure[index] = prefix;
        }
        Self {
            value,
            failure,
            state: 0,
        }
    }

    fn advance(&mut self, byte: u8) -> bool {
        let bytes = self.value.as_bytes();
        while self.state > 0 && byte != bytes[self.state] {
            self.state = self.failure[self.state - 1];
        }
        if byte == bytes[self.state] {
            self.state += 1;
        }
        self.state == bytes.len()
    }

    fn reset(&mut self) {
        self.state = 0;
    }
}

impl StopSequenceFilter {
    pub fn new(sequences: &[String]) -> Self {
        let mut compiled = Vec::with_capacity(sequences.len());
        for sequence in sequences.iter().filter(|sequence| !sequence.is_empty()) {
            if compiled
                .iter()
                .any(|candidate: &CompiledStopSequence| candidate.value == *sequence)
            {
                continue;
            }
            compiled.push(CompiledStopSequence::new(sequence.clone()));
        }
        Self {
            sequences: compiled,
            pending: String::new(),
            matched: None,
            visible_bytes: 0,
        }
    }

    /// Returns the portion that is safe to publish. A suffix that could begin
    /// a stop sequence is retained until the next chunk resolves it.
    pub fn push(&mut self, text: &str) -> String {
        if self.matched.is_some() {
            return String::new();
        }
        if self.sequences.is_empty() {
            self.visible_bytes = self.visible_bytes.saturating_add(text.len());
            return text.into();
        }
        let pending_len = self.pending.len();
        self.pending.push_str(text);
        for (offset, byte) in text.bytes().enumerate() {
            let matched = self
                .sequences
                .iter_mut()
                .enumerate()
                .find_map(|(index, sequence)| sequence.advance(byte).then_some(index));
            if let Some(index) = matched {
                let sequence_len = self.sequences[index].value.len();
                let match_end = pending_len + offset + 1;
                let match_start = match_end.saturating_sub(sequence_len);
                let visible = self.pending[..match_start].to_owned();
                self.pending.clear();
                self.matched = Some(self.sequences[index].value.clone());
                self.visible_bytes = self.visible_bytes.saturating_add(visible.len());
                return visible;
            }
        }
        let retained = self
            .sequences
            .iter()
            .map(|sequence| sequence.state)
            .max()
            .unwrap_or_default();
        let split = self.pending.len().saturating_sub(retained);
        let visible = self.pending[..split].to_owned();
        self.pending = self.pending[split..].to_owned();
        self.visible_bytes = self.visible_bytes.saturating_add(visible.len());
        visible
    }

    pub fn finish(&mut self) -> String {
        for sequence in &mut self.sequences {
            sequence.reset();
        }
        if self.matched.is_some() {
            self.pending.clear();
            String::new()
        } else {
            let visible = std::mem::take(&mut self.pending);
            self.visible_bytes = self.visible_bytes.saturating_add(visible.len());
            visible
        }
    }

    pub fn matched(&self) -> Option<&str> {
        self.matched.as_deref()
    }

    pub fn visible_bytes(&self) -> usize {
        self.visible_bytes
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeServerEvent {
    ToolSearch {
        index: usize,
        preceding_text: String,
    },
    WebSearch {
        index: usize,
        preceding_text: String,
    },
}

#[derive(Debug, Default)]
pub struct ToolBuffer {
    pub id: String,
    pub name: String,
    pub input: String,
    pub complete: bool,
}

const MAX_CUMULATIVE_TOOL_INPUT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug)]
struct PendingToolXml {
    marker: &'static str,
    /// Only the closing-tag overlap and subsequently appended bytes need a
    /// new search. Offsets are bytes; matching ASCII tags preserves UTF-8.
    search_from: usize,
}

impl PendingToolXml {
    fn closing_tag(&self) -> &'static str {
        if self.marker == "<function_calls" {
            "</function_calls>"
        } else {
            "</tool_use>"
        }
    }
}

/// Holds split XML-like tool calls until they can be recovered or proven to be text.
#[derive(Debug)]
pub struct ToolLeakFilter {
    enabled: bool,
    #[cfg(feature = "crs")]
    tools_disabled: bool,
    #[cfg(feature = "crs")]
    native_claude_refusals: bool,
    #[cfg(feature = "crs")]
    terminal_refusal: bool,
    known_tools: HashSet<String>,
    tool_schemas: BTreeMap<String, Value>,
    position: MarkdownPosition,
    in_tagged_thinking: bool,
    pending: String,
    pending_xml: Option<PendingToolXml>,
    #[cfg(test)]
    closing_search_bytes: usize,
    recovered: Vec<KiroEvent>,
    structured: BTreeMap<String, (String, String)>,
    redaction: Option<RedactionSession>,
}

impl ToolLeakFilter {
    pub fn new(enabled: bool, known_tools: impl IntoIterator<Item = String>) -> Self {
        Self {
            enabled,
            #[cfg(feature = "crs")]
            tools_disabled: false,
            #[cfg(feature = "crs")]
            native_claude_refusals: false,
            #[cfg(feature = "crs")]
            terminal_refusal: false,
            known_tools: known_tools.into_iter().collect(),
            tool_schemas: BTreeMap::new(),
            position: MarkdownPosition::default(),
            in_tagged_thinking: false,
            pending: String::new(),
            pending_xml: None,
            #[cfg(test)]
            closing_search_bytes: 0,
            recovered: Vec::new(),
            structured: BTreeMap::new(),
            redaction: None,
        }
    }

    pub fn for_payload(enabled: bool, payload: &crosslane_translate::KiroPayload) -> Self {
        let mut filter = Self::new(enabled, std::iter::empty());
        #[cfg(feature = "crs")]
        {
            filter.tools_disabled = payload
                .model_request_intent
                .as_ref()
                .is_some_and(|intent| intent.crs_tool_choice_none);
        }
        for tool in payload
            .conversation_state
            .current_message
            .user_input_message
            .user_input_message_context
            .iter()
            .flat_map(|context| &context.tools)
            .filter_map(crosslane_translate::KiroTool::specification)
        {
            filter.known_tools.insert(tool.name.clone());
            filter
                .tool_schemas
                .insert(tool.name.clone(), tool.input_schema.json.clone());
        }
        filter
    }

    /// Native tool inputs are restored at the transport boundary. This session
    /// is used only for tool calls recovered later from assistant text.
    pub fn with_redaction(mut self, redaction: RedactionSession) -> Self {
        self.redaction = Some(redaction);
        self
    }

    #[cfg(feature = "crs")]
    pub fn set_native_claude_refusals(&mut self, enabled: bool) {
        self.native_claude_refusals = enabled;
    }

    pub fn push(&mut self, event: KiroEvent) -> Vec<KiroEvent> {
        #[cfg(feature = "crs")]
        if self.terminal_refusal
            && matches!(
                event,
                KiroEvent::AssistantResponse { .. }
                    | KiroEvent::ToolUse { .. }
                    | KiroEvent::Reasoning { .. }
                    | KiroEvent::TaggedSummary { .. }
                    | KiroEvent::Citations { .. }
            )
        {
            return Vec::new();
        }
        #[cfg(feature = "crs")]
        if let KiroEvent::MessageMetadata { usage } = &event {
            let metadata = usage
                .get("metadataEvent")
                .or_else(|| usage.get("messageMetadataEvent"))
                .unwrap_or(usage);
            if metadata["stopReason"] == "CONTENT_FILTERED" {
                if self.native_claude_refusals {
                    self.terminal_refusal = true;
                    self.pending.clear();
                    self.pending_xml = None;
                    self.recovered.clear();
                    self.structured.clear();
                    return vec![event];
                }
                return vec![
                    event,
                    KiroEvent::Error {
                        kind: "upstream_content_filtered".into(),
                        message: super::crs::CONTENT_FILTERED_ERROR.into(),
                    },
                ];
            }
        }
        #[cfg(feature = "crs")]
        if self.tools_disabled && matches!(&event, KiroEvent::ToolUse { .. }) {
            return vec![KiroEvent::Error {
                kind: "tool_choice_violation".into(),
                message: "upstream returned a new tool call while tool_choice=none".into(),
            }];
        }
        if !self.enabled {
            return vec![event];
        }
        match event {
            KiroEvent::AssistantResponse { content } => self.push_text(content),
            KiroEvent::ToolUse {
                id,
                name,
                input_delta,
                stop,
            } => {
                let buffer = self
                    .structured
                    .entry(id.clone())
                    .or_insert_with(|| (name.clone(), String::new()));
                if buffer.0.is_empty() {
                    buffer.0 = name.clone();
                }
                buffer.1.push_str(&input_delta);
                vec![KiroEvent::ToolUse {
                    id,
                    name,
                    input_delta,
                    stop,
                }]
            }
            other => vec![other],
        }
    }

    pub fn finish(mut self) -> Vec<KiroEvent> {
        #[cfg(feature = "crs")]
        if self.terminal_refusal {
            return Vec::new();
        }
        let mut output = Vec::new();
        if !self.pending.is_empty() {
            output.push(KiroEvent::AssistantResponse {
                content: std::mem::take(&mut self.pending),
            });
        }
        for mut event in self.recovered {
            if let KiroEvent::ToolUse {
                name, input_delta, ..
            } = &mut event
            {
                // Restore before comparing with native calls, which have
                // already been restored by the HTTP response adapter.
                let mut input = repair_json(input_delta);
                if let Some(redaction) = &self.redaction {
                    if redaction.tool_input_expansion_bound(&input)
                        > MAX_CUMULATIVE_TOOL_INPUT_BYTES
                    {
                        output.push(KiroEvent::Error {
                            kind: "tool_input_too_large".into(),
                            message: "restored tool input exceeded its expansion limit".into(),
                        });
                        continue;
                    }
                    redaction.restore_tool_input_for_tool(name, &mut input);
                    *input_delta = input.to_string();
                }
                if self.structured.values().any(|(seen_name, seen_input)| {
                    seen_name == name && repair_json(seen_input) == input
                }) {
                    continue;
                }
            }
            output.push(event);
        }
        output
    }

    fn push_text(&mut self, content: String) -> Vec<KiroEvent> {
        self.pending.push_str(&content);
        if self.pending.len() > 1024 * 1024 {
            // A bounded fallback must not forget that the following chunks
            // are still inside a code fence or in the middle of a line.
            // Do not resume speculative recovery after bypassing the tagged
            // thinking parser. Native tool events still pass through/deduplicate.
            self.known_tools.clear();
            self.tool_schemas.clear();
            self.pending_xml = None;
            self.position.advance(&self.pending);
            return vec![KiroEvent::AssistantResponse {
                content: std::mem::take(&mut self.pending),
            }];
        }
        let mut visible = String::new();
        let mut consumed = 0;
        loop {
            if let Some(mut candidate) = self.pending_xml.take() {
                let close = candidate.closing_tag();
                let closing_at = find_insensitive_from(&self.pending, close, candidate.search_from);
                #[cfg(test)]
                {
                    self.closing_search_bytes += closing_at
                        .map_or(self.pending.len(), |at| at + close.len())
                        - candidate.search_from;
                }
                let Some(start) = closing_at else {
                    candidate.search_from = self.pending.len().saturating_sub(close.len() - 1);
                    self.pending_xml = Some(candidate);
                    break;
                };
                let end = start + close.len();
                self.complete_tool_xml(consumed, end, candidate.marker, &mut visible);
                consumed = end;
                continue;
            }
            let Some((relative, marker)) = first_marker(&self.pending[consumed..]) else {
                let keep = marker_prefix_suffix(&self.pending[consumed..]);
                let split = self.pending.len().saturating_sub(keep);
                visible.push_str(&self.pending[consumed..split]);
                self.position.advance(&self.pending[consumed..split]);
                consumed = split;
                break;
            };
            let open = consumed + relative;
            visible.push_str(&self.pending[consumed..open]);
            self.position.advance(&self.pending[consumed..open]);
            self.position.finish_tick_run();
            if matches!(marker, THINKING_START_TAG | THINKING_END_TAG) {
                let end = open + marker.len();
                visible.push_str(&self.pending[open..end]);
                if marker == THINKING_END_TAG && self.in_tagged_thinking {
                    // Markdown inside reasoning must not carry code/inline
                    // state into the assistant's subsequent answer.
                    self.position = MarkdownPosition::default();
                }
                self.position.advance(&self.pending[open..end]);
                if marker == THINKING_END_TAG {
                    self.in_tagged_thinking = false;
                } else if !self.position.in_code() {
                    // Literal tags in Markdown examples do not open reasoning.
                    // Always accept the closing tag once reasoning has begun:
                    // its content can itself contain unfinished Markdown.
                    self.in_tagged_thinking = true;
                }
                consumed = end;
                continue;
            }
            if self.in_tagged_thinking || self.position.in_code() {
                // Display-only XML is not a candidate: waiting for its close
                // could swallow the end of a code/thinking block and a later
                // real call when the example intentionally omits that close.
                let end = open + marker.len();
                visible.push_str(&self.pending[open..end]);
                self.position.advance(&self.pending[open..end]);
                consumed = end;
                continue;
            }
            consumed = open;
            self.pending_xml = Some(PendingToolXml {
                marker,
                search_from: open + marker.len(),
            });
        }
        if consumed > 0 {
            self.pending.drain(..consumed);
            if let Some(candidate) = &mut self.pending_xml {
                candidate.search_from = candidate.search_from.saturating_sub(consumed);
            }
        }
        if visible.is_empty() {
            Vec::new()
        } else {
            vec![KiroEvent::AssistantResponse { content: visible }]
        }
    }

    fn complete_tool_xml(&mut self, open: usize, end: usize, marker: &str, visible: &mut String) {
        let xml = &self.pending[open..end];
        let recovered = (self.position.can_recover() && !self.in_tagged_thinking)
            .then(|| self.recover(xml))
            .flatten();
        if let Some(events) = recovered {
            self.recovered.extend(events);
            self.position.advance(marker);
        } else {
            visible.push_str(xml);
            self.position.advance(xml);
        }
    }

    // Recovery is atomic: malformed or unknown invocations preserve the whole
    // block as text, including any valid invocation that precedes them.
    fn recover(&self, xml: &str) -> Option<Vec<KiroEvent>> {
        let mut events = Vec::new();
        let outer_end = xml.find('>')?;
        let attributes = xml_attributes(&xml[..=outer_end])?;
        let function_calls = xml.to_ascii_lowercase().starts_with("<function_calls");
        let closing = if function_calls {
            "</function_calls>"
        } else {
            "</tool_use>"
        };
        let inner = xml.get(outer_end + 1..xml.len().checked_sub(closing.len())?)?;
        if !function_calls {
            let mut names = ["name", "tool", "function"]
                .into_iter()
                .filter_map(|key| attributes.get(key));
            let name = names.next()?.clone();
            if names.next().is_some() {
                return None;
            }
            if !self.known_tools.contains(&name) {
                return None;
            }
            let input = serde_json::from_str::<Value>(&decode_xml(inner.trim()))
                .ok()
                .filter(Value::is_object)?;
            return Some(vec![KiroEvent::ToolUse {
                id: format!("recovered_tool_{}", uuid::Uuid::new_v4().simple()),
                name,
                input_delta: input.to_string(),
                stop: true,
            }]);
        }
        let mut cursor = 0;
        while let Some(open) = find_insensitive_from(inner, "<invoke", cursor) {
            if !inner[cursor..open].trim().is_empty()
                || !inner
                    .as_bytes()
                    .get(open + "<invoke".len())
                    .is_some_and(u8::is_ascii_whitespace)
            {
                return None;
            }
            let tag_end = inner[open..].find('>').map(|index| open + index)?;
            let close = find_insensitive_from(inner, "</invoke>", tag_end)?;
            let name = xml_attributes(&inner[open..=tag_end])?.remove("name")?;
            if self.known_tools.contains(&name) {
                let input =
                    parse_parameters(&inner[tag_end + 1..close], self.tool_schemas.get(&name))?;
                events.push(KiroEvent::ToolUse {
                    id: format!("recovered_tool_{}", uuid::Uuid::new_v4().simple()),
                    name,
                    input_delta: input.to_string(),
                    stop: true,
                });
            } else {
                return None;
            }
            cursor = close + "</invoke>".len();
        }
        (!events.is_empty() && inner[cursor..].trim().is_empty()).then_some(events)
    }
}

/// Tracks only the start of each Markdown line, with bounded memory even for
/// very long code blocks. Fence runs and newlines may arrive in different SSE chunks.
#[derive(Debug)]
struct MarkdownPosition {
    fence: Option<(u8, usize)>,
    inline_ticks: Option<usize>,
    pending_ticks: usize,
    indent: usize,
    whitespace: bool,
    run: Option<(u8, usize)>,
    run_ended: bool,
    trailer_whitespace: bool,
}

impl Default for MarkdownPosition {
    fn default() -> Self {
        Self {
            fence: None,
            inline_ticks: None,
            pending_ticks: 0,
            indent: 0,
            whitespace: true,
            run: None,
            run_ended: false,
            trailer_whitespace: true,
        }
    }
}

impl MarkdownPosition {
    fn in_code(&self) -> bool {
        self.fence.is_some()
            || self.inline_ticks.is_some()
            || self.indent > 3
            || self.run.is_some_and(|(_, length)| length >= 3)
    }

    fn can_recover(&self) -> bool {
        !self.in_code() && self.whitespace
    }

    fn finish_tick_run(&mut self) {
        let length = std::mem::take(&mut self.pending_ticks);
        if length == 0 {
            return;
        }
        let fence_start = self.run == Some((b'`', length)) && length >= 3 && !self.run_ended;
        if !fence_start {
            match self.inline_ticks {
                Some(open) if open == length => self.inline_ticks = None,
                None => self.inline_ticks = Some(length),
                _ => {}
            }
        }
    }

    fn advance(&mut self, text: &str) {
        for byte in text.bytes() {
            if byte == b'`' && self.fence.is_none() {
                self.pending_ticks = self.pending_ticks.saturating_add(1);
            } else {
                self.finish_tick_run();
            }
            if byte == b'\n' {
                if let Some((marker, length)) = self.run.filter(|(_, length)| *length >= 3) {
                    match self.fence {
                        None => self.fence = Some((marker, length)),
                        Some((open, count))
                            if open == marker && length >= count && self.trailer_whitespace =>
                        {
                            self.fence = None
                        }
                        _ => {}
                    }
                }
                *self = Self {
                    fence: self.fence,
                    inline_ticks: self.inline_ticks,
                    ..Self::default()
                };
            } else if self.whitespace && matches!(byte, b' ' | b'\t' | b'\r') {
                self.indent = self
                    .indent
                    .saturating_add(if byte == b'\t' { 4 } else { 1 });
            } else if self.whitespace {
                self.whitespace = false;
                if self.indent <= 3 && self.inline_ticks.is_none() && matches!(byte, b'`' | b'~') {
                    self.run = Some((byte, 1));
                }
            } else if let Some((marker, length)) = &mut self.run {
                if !self.run_ended && byte == *marker {
                    *length = length.saturating_add(1);
                } else {
                    self.run_ended = true;
                    self.trailer_whitespace &= byte.is_ascii_whitespace();
                }
            }
        }
    }
}

fn first_marker(text: &str) -> Option<(usize, &'static str)> {
    let markers = [
        "<function_calls",
        "<tool_use",
        THINKING_START_TAG,
        THINKING_END_TAG,
    ];
    let bytes = text.as_bytes();
    for (index, _) in bytes.iter().enumerate().filter(|(_, byte)| **byte == b'<') {
        for marker in markers {
            if bytes
                .get(index..index + marker.len())
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(marker.as_bytes()))
                && (marker.ends_with('>')
                    || bytes
                        .get(index + marker.len())
                        .is_some_and(|byte| byte.is_ascii_whitespace() || *byte == b'>'))
            {
                return Some((index, marker));
            }
        }
    }
    None
}

fn marker_prefix_suffix(text: &str) -> usize {
    let mut longest = 0;
    for marker in [
        "<function_calls",
        "<tool_use",
        THINKING_START_TAG,
        THINKING_END_TAG,
    ] {
        let maximum = if marker.ends_with('>') {
            marker.len() - 1
        } else {
            marker.len()
        };
        for length in 1..=maximum.min(text.len()) {
            if text.as_bytes()[text.len() - length..]
                .eq_ignore_ascii_case(&marker.as_bytes()[..length])
            {
                longest = longest.max(length);
            }
        }
    }
    longest.min(text.len())
}

fn find_insensitive_from(text: &str, needle: &str, from: usize) -> Option<usize> {
    text.as_bytes()
        .get(from..)?
        .windows(needle.len())
        .position(|candidate| candidate.eq_ignore_ascii_case(needle.as_bytes()))
        .map(|index| from + index)
}

fn xml_attributes(tag: &str) -> Option<BTreeMap<String, String>> {
    let inner = tag.strip_prefix('<')?.strip_suffix('>')?;
    let element_end = inner.find(char::is_whitespace).unwrap_or(inner.len());
    let mut rest = &inner[element_end..];
    let mut attributes = BTreeMap::new();
    while !rest.trim().is_empty() {
        // Consume attributes as quoted tokens, never by searching inside
        // another attribute's value. Duplicate/malformed attributes fail closed.
        if !rest.starts_with(char::is_whitespace) {
            return None;
        }
        rest = rest.trim_start();
        let end = rest.find(|character: char| {
            !(character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | ':' | '.'))
        })?;
        if end == 0 {
            return None;
        }
        let name = rest[..end].to_ascii_lowercase();
        rest = rest[end..].trim_start().strip_prefix('=')?.trim_start();
        let quote = rest
            .chars()
            .next()
            .filter(|character| matches!(character, '\'' | '"'))?;
        rest = &rest[1..];
        let end = rest.find(quote)?;
        if attributes.insert(name, decode_xml(&rest[..end])).is_some() {
            return None;
        }
        rest = &rest[end + 1..];
    }
    Some(attributes)
}

fn parse_parameters(xml: &str, schema: Option<&Value>) -> Option<Value> {
    let mut map = serde_json::Map::new();
    let mut cursor = 0;
    while let Some(open) = find_insensitive_from(xml, "<parameter", cursor) {
        if !xml[cursor..open].trim().is_empty() {
            return None;
        }
        if !xml
            .as_bytes()
            .get(open + "<parameter".len())
            .is_some_and(u8::is_ascii_whitespace)
        {
            return None;
        }
        let tag_end = xml[open..].find('>').map(|index| open + index)?;
        let close = find_insensitive_from(xml, "</parameter>", tag_end)?;
        let name = xml_attributes(&xml[open..=tag_end])?.remove("name")?;
        if !map.contains_key(&name) {
            let value = decode_xml(&xml[tag_end + 1..close]);
            let string_parameter = match schema {
                Some(schema) => parameter_preserves_string(schema, Some(&name), schema, &mut 128)?,
                None => false,
            };
            map.insert(
                name,
                if string_parameter {
                    Value::String(value)
                } else {
                    coerce(&value)
                },
            );
        } else {
            return None;
        }
        cursor = close + "</parameter>".len();
    }
    xml[cursor..]
        .trim()
        .is_empty()
        .then_some(Value::Object(map))
}

/// Reads type hints, not a complete JSON Schema validator. References stay
/// local and traversal is bounded; unresolved/cyclic schemas fail recovery
/// closed instead of guessing a potentially destructive tool argument type.
fn parameter_preserves_string(
    schema: &Value,
    property: Option<&str>,
    root: &Value,
    remaining: &mut usize,
) -> Option<bool> {
    let hint = parameter_types(schema, property, root, remaining)?;
    (hint.string || hint.other).then_some(hint.specified && hint.string)
}

#[derive(Clone, Copy)]
struct XmlParameterTypes {
    string: bool,
    other: bool,
    specified: bool,
}

impl XmlParameterTypes {
    const ANY: Self = Self {
        string: true,
        other: true,
        specified: false,
    };
    const NONE: Self = Self {
        string: false,
        other: false,
        specified: true,
    };

    fn value(value: &Value) -> Self {
        Self {
            string: value.is_string(),
            other: !value.is_string(),
            specified: true,
        }
    }

    fn intersect(&mut self, hint: Self) {
        self.string &= hint.string;
        self.other &= hint.other;
        self.specified |= hint.specified;
    }

    fn union(&mut self, hint: Self) {
        self.string |= hint.string;
        self.other |= hint.other;
        self.specified |= hint.specified;
    }
}

fn parameter_types(
    schema: &Value,
    property: Option<&str>,
    root: &Value,
    remaining: &mut usize,
) -> Option<XmlParameterTypes> {
    *remaining = remaining.checked_sub(1)?;
    if let Some(allowed) = schema.as_bool() {
        return Some(if allowed {
            XmlParameterTypes::ANY
        } else {
            XmlParameterTypes::NONE
        });
    }
    schema.as_object()?;
    let mut hint = if let Some(name) = property {
        match schema
            .get("properties")
            .and_then(|properties| properties.get(name))
            .or_else(|| schema.get("additionalProperties"))
        {
            Some(schema) => parameter_types(schema, None, root, remaining)?,
            None => XmlParameterTypes::ANY,
        }
    } else {
        let mut hint = XmlParameterTypes::ANY;
        if let Some(kind) = schema.get("type") {
            let kinds = kind
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_else(|| std::slice::from_ref(kind));
            let mut declared = XmlParameterTypes::NONE;
            for kind in kinds {
                match kind.as_str()? {
                    "string" => declared.string = true,
                    "null" | "boolean" | "number" | "integer" | "array" | "object" => {
                        declared.other = true
                    }
                    _ => return None,
                }
            }
            hint.intersect(declared);
        }
        if let Some(values) = schema.get("enum") {
            let mut enumerated = XmlParameterTypes::NONE;
            for value in values.as_array()? {
                enumerated.union(XmlParameterTypes::value(value));
            }
            hint.intersect(enumerated);
        }
        if let Some(value) = schema.get("const") {
            hint.intersect(XmlParameterTypes::value(value));
        }
        hint
    };
    if let Some(reference) = schema.get("$ref") {
        let pointer = reference.as_str()?.strip_prefix('#')?;
        hint.intersect(parameter_types(
            root.pointer(pointer)?,
            property,
            root,
            remaining,
        )?);
    }
    for keyword in ["allOf", "anyOf", "oneOf"] {
        if let Some(branches) = schema.get(keyword) {
            let mut combined = if keyword == "allOf" {
                XmlParameterTypes::ANY
            } else {
                XmlParameterTypes {
                    specified: false,
                    ..XmlParameterTypes::NONE
                }
            };
            for branch in branches.as_array()? {
                let branch = parameter_types(branch, property, root, remaining)?;
                if keyword == "allOf" {
                    combined.intersect(branch);
                } else {
                    combined.union(branch);
                }
            }
            hint.intersect(combined);
        }
    }
    Some(hint)
}

fn coerce(value: &str) -> Value {
    serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.into()))
}

fn decode_xml(value: &str) -> String {
    value
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

impl DecodedResponse {
    pub fn stop_at_sequence(&mut self, visible_text: String, sequence: String) {
        self.text = visible_text;
        self.tools.clear();
        self.stop_reason = Some("stop_sequence".into());
        self.stop_sequence = Some(sequence);
    }

    pub fn push(&mut self, event: KiroEvent) -> Result<(), String> {
        #[cfg(feature = "crs")]
        if self.refusal_details.is_some()
            && matches!(
                event,
                KiroEvent::AssistantResponse { .. }
                    | KiroEvent::ToolUse { .. }
                    | KiroEvent::Reasoning { .. }
                    | KiroEvent::TaggedSummary { .. }
                    | KiroEvent::Citations { .. }
            )
        {
            return Ok(());
        }
        match event {
            KiroEvent::AssistantResponse { content } => {
                // Shared filters already classified this text. A second
                // string replacement here corrupts literal XML/code examples
                // and makes buffered output disagree with the SSE deltas.
                self.text.push_str(&content)
            }
            KiroEvent::Reasoning {
                content,
                signature,
                redacted_content,
            } => {
                self.reasoning.push_str(&content);
                if let Some(signature) = signature {
                    self.reasoning_signature
                        .get_or_insert_with(String::new)
                        .push_str(&signature);
                }
                if let Some(redacted) = redacted_content {
                    // Each opaque event is one complete block, as in SSE.
                    self.redacted_thinking.push(redacted);
                }
            }
            KiroEvent::TaggedSummary { content } => {
                // An oversized placeholder signature may already have been
                // flushed. It cannot sign this summary or later native text.
                if self.reasoning.is_empty() {
                    self.reasoning_signature = None;
                }
                self.tagged_summary.push_str(&content);
            }
            KiroEvent::Citations { citations } => self.citations.extend(citations),
            KiroEvent::ToolUse {
                id,
                name,
                input_delta,
                stop,
            } => {
                let current_bytes = self
                    .tools
                    .values()
                    .map(|tool| tool.input.len())
                    .sum::<usize>();
                if current_bytes.saturating_add(input_delta.len()) > MAX_CUMULATIVE_TOOL_INPUT_BYTES
                {
                    return Err("tool input exceeded the 16 MiB response limit".into());
                }
                let tool = self.tools.entry(id.clone()).or_insert_with(|| ToolBuffer {
                    id,
                    name: name.clone(),
                    input: String::new(),
                    complete: false,
                });
                if tool.name.is_empty() {
                    tool.name = name;
                }
                tool.input.push_str(&input_delta);
                tool.complete |= stop;
            }
            KiroEvent::MessageMetadata { usage } | KiroEvent::Usage { usage } => {
                #[cfg(feature = "crs")]
                if let Some(details) = super::crs::native_refusal_details(&usage) {
                    self.stop_reason = Some("refusal".into());
                    self.refusal_details = Some(details);
                    // A refused round may end after emitting a syntactically
                    // valid but incomplete tool input. Buffered calls have not
                    // run and must never be published or executed as results.
                    self.refused_tools.append(&mut self.tools);
                }
                self.upstream_input_tokens =
                    merge_usage(&mut self.usage, &mut self.upstream_usage, &usage);
            }
            KiroEvent::Error { message, .. } => return Err(message),
            KiroEvent::Other {
                event_type,
                payload,
            } => {
                if event_type == "contextUsageEvent" {
                    let body = payload.get("contextUsageEvent").unwrap_or(&payload);
                    self.upstream_context_usage_percentage = body
                        .get("contextUsagePercentage")
                        .or_else(|| body.get("percentage"))
                        .and_then(Value::as_f64)
                        .filter(|value| value.is_finite() && *value >= 0.0);
                }
            }
        }
        Ok(())
    }

    /// Finalize every tool by its JSON input, never by its name or presumed
    /// side effects. A missing stop event is harmless when the input is valid.
    /// Do not repair non-empty inputs here: unbuffered streams may already have
    /// sent those bytes, and guessing missing values can change a tool call.
    pub fn finalize_tool_inputs(&mut self) -> Result<(), String> {
        for tool in self.tools.values() {
            if !tool.input.trim().is_empty() && serde_json::from_str::<Value>(&tool.input).is_err()
            {
                return Err(format!("tool {} produced invalid JSON input", tool.name));
            }
        }
        for tool in self.tools.values_mut() {
            if tool.input.trim().is_empty() {
                tool.input = "{}".into();
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn claude_json(
        &self,
        id: &str,
        model: &str,
        max_tokens: u32,
        current_round_output_tokens: u64,
        compaction_summary: Option<&str>,
        web_search_replay: &WebSearchReplayCodec,
    ) -> Value {
        self.claude_json_with_context_management(
            id,
            model,
            max_tokens,
            current_round_output_tokens,
            compaction_summary,
            None,
            None,
            self.usage.input_tokens,
            &ClaudeContextEditStats::default(),
            web_search_replay,
        )
        .expect("test response replay encryption")
    }

    #[allow(clippy::too_many_arguments)]
    pub fn claude_json_with_context_management(
        &self,
        id: &str,
        model: &str,
        max_tokens: u32,
        current_round_output_tokens: u64,
        compaction_summary: Option<&str>,
        compaction_iteration: Option<CompactionIterationUsage>,
        auto_compaction_original_input_tokens: Option<u64>,
        effective_input_tokens: u64,
        context_edit_stats: &ClaudeContextEditStats,
        web_search_replay: &WebSearchReplayCodec,
    ) -> Result<Value, WebSearchReplayError> {
        let mut content = Vec::new();
        if let Some(summary) = compaction_summary {
            content.push(json!({"type":"compaction","content":summary}));
        }
        let mut prior = self.prior_thinking.iter().peekable();
        let mut append_prior = |content: &mut Vec<Value>, position| {
            while let Some(round) = prior.next_if(|round| round.before_event <= position) {
                append_thinking_blocks(
                    content,
                    &round.summary,
                    &round.native,
                    round.signature.as_deref(),
                    &round.redacted,
                );
                if !round.following_text.is_empty() {
                    content.push(json!({"type":"text","text":round.following_text}));
                }
            }
        };
        for (index, event) in self.claude_server_events.iter().enumerate() {
            append_prior(&mut content, index);
            match event {
                ClaudeServerEvent::ToolSearch {
                    index,
                    preceding_text,
                } => {
                    if !preceding_text.is_empty() {
                        content.push(json!({"type":"text","text":preceding_text}));
                    }
                    if let Some(search) = self.tool_searches.get(*index) {
                        append_tool_search_blocks(&mut content, search);
                    }
                }
                ClaudeServerEvent::WebSearch {
                    index,
                    preceding_text,
                } => {
                    if !preceding_text.is_empty() {
                        content.push(json!({"type":"text","text":preceding_text}));
                    }
                    if let Some(search) = self.web_searches.get(*index) {
                        append_web_search_blocks(&mut content, search, web_search_replay)?;
                    }
                }
            }
        }
        append_prior(&mut content, self.claude_server_events.len());
        append_thinking_blocks(
            &mut content,
            &self.tagged_summary,
            &self.reasoning,
            self.reasoning_signature.as_deref(),
            &self.redacted_thinking,
        );
        if self.claude_server_events.is_empty() {
            for search in &self.tool_searches {
                append_tool_search_blocks(&mut content, search);
            }
            for search in &self.web_searches {
                append_web_search_blocks(&mut content, search, web_search_replay)?;
            }
        }
        let citations = web_search_citations(&self.web_searches, &self.text, web_search_replay)?;
        let mut answer_text = self.text.clone();
        answer_text.push_str(&kiro_visible_references(&self.citations));
        if !answer_text.is_empty() {
            if citations.is_empty() {
                content.push(json!({"type":"text","text":answer_text}));
            } else {
                content.push(json!({
                    "type":"text",
                    "text":answer_text,
                    "citations":citations
                }));
            }
        }
        for tool in self.tools.values() {
            content.push(json!({
                "type":"tool_use",
                "id":tool.id,
                "name":tool.name,
                "input":repair_json(&tool.input)
            }));
        }
        let stop = if let Some(reason) = self.stop_reason.as_deref() {
            reason
        } else if !self.tools.is_empty() {
            "tool_use"
        } else if current_round_output_tokens >= u64::from(max_tokens) {
            "max_tokens"
        } else {
            "end_turn"
        };
        let uncached_input_tokens = self
            .usage
            .input_tokens
            .saturating_sub(self.usage.cache_read_tokens)
            .saturating_sub(self.usage.cache_write_tokens);
        let mut response = json!({
            "id":id,"type":"message","role":"assistant","content":content,
            "model":model,"stop_reason":stop,"stop_sequence":self.stop_sequence.as_deref(),
            "usage":{
                "input_tokens":uncached_input_tokens,
                "output_tokens":self.usage.output_tokens,
                "cache_creation_input_tokens":self.usage.cache_write_tokens,
                "cache_read_input_tokens":self.usage.cache_read_tokens,
                "cache_creation":self.claude_cache_creation()
            }
        });
        #[cfg(feature = "crs")]
        if let Some(details) = self.refusal_details.as_ref() {
            response["stop_details"] = details.clone();
        }
        if !self.web_searches.is_empty() {
            response["usage"]["server_tool_use"] = json!({
                "web_search_requests":self.web_searches.iter()
                    .filter(|search| search.executed)
                    .count()
            });
        }
        if let Some(compaction) = compaction_iteration {
            response["usage"]["iterations"] = json!([
                {
                    "type":"compaction",
                    "input_tokens":compaction.input_tokens,
                    "output_tokens":compaction.output_tokens
                },
                {
                    "type":"message",
                    "input_tokens":self.usage.input_tokens,
                    "output_tokens":self.usage.output_tokens
                }
            ]);
        }
        let mut applied_edits = context_edit_stats.applied_edits();
        if let Some(original_input_tokens) = auto_compaction_original_input_tokens {
            applied_edits.push(json!({
                    "type":"compact_20260112",
                    "reason":"model_mapping_overflow",
                    "original_input_tokens":original_input_tokens,
                    "compacted_input_tokens":effective_input_tokens
            }));
        }
        if !applied_edits.is_empty() {
            response["context_management"] = json!({"applied_edits":applied_edits});
        }
        Ok(response)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn openai_json(
        &self,
        id: &str,
        model: &str,
        created: i64,
        max_tokens: Option<u32>,
        current_round_output_tokens: u64,
        thinking_format: crosslane_core::config::ThinkingOutputFormat,
        tool_identities: &std::collections::HashMap<String, OpenAiToolIdentity>,
    ) -> Value {
        let tools = self
            .tools
            .values()
            .map(|tool| {
                let identity = tool_identities.get(&tool.name);
                let name = identity.map_or(tool.name.as_str(), |identity| identity.name.as_str());
                if identity.is_some_and(|identity| identity.kind == "custom") {
                    let input = custom_tool_input(&tool.input);
                    json!({"id":tool.id,"type":"custom","custom":{"name":name,"input":input}})
                } else {
                    json!({
                        "id":tool.id,"type":"function",
                        "function":{"name":name,"arguments":repair_json(&tool.input).to_string()}
                    })
                }
            })
            .collect::<Vec<_>>();
        let finish = if !tools.is_empty() {
            "tool_calls"
        } else if self.stop_reason.as_deref() == Some("max_tokens")
            || max_tokens.is_some_and(|maximum| current_round_output_tokens >= u64::from(maximum))
        {
            "length"
        } else {
            "stop"
        };
        let mut answer_text = self.text.clone();
        answer_text.push_str(&kiro_visible_references(&self.citations));
        // Chat exposes one text field and carries no per-round signatures.
        let reasoning = if self.prior_thinking.is_empty() {
            std::borrow::Cow::Borrowed(self.reasoning.as_str())
        } else {
            std::borrow::Cow::Owned(
                self.prior_thinking
                    .iter()
                    .map(|round| round.native.as_str())
                    .chain([self.reasoning.as_str()])
                    .collect::<String>(),
            )
        };
        let content = match thinking_format {
            crosslane_core::config::ThinkingOutputFormat::Claude if !reasoning.is_empty() => {
                let mut tagged = format!("<thinking>{}</thinking>", reasoning);
                tagged.push_str(&answer_text);
                json!(tagged)
            }
            _ if answer_text.is_empty() => Value::Null,
            _ => json!(answer_text),
        };
        let mut message = json!({
            "role":"assistant",
            "content":content,
            "tool_calls":tools
        });
        if thinking_format == crosslane_core::config::ThinkingOutputFormat::Openai
            && !reasoning.is_empty()
        {
            message["reasoning_content"] = json!(reasoning);
        }
        json!({
            "id":id,"object":"chat.completion","created":created,"model":model,
            "choices":[{"index":0,"message":message,"finish_reason":finish}],
            "usage":{
                "prompt_tokens":self.usage.input_tokens,
                "completion_tokens":self.usage.output_tokens,
                "total_tokens":self.usage.input_tokens.saturating_add(self.usage.output_tokens),
                "prompt_tokens_details":{
                    "cached_tokens":self.usage.cache_read_tokens,
                    "cache_write_tokens":self.usage.cache_write_tokens
                },
                "completion_tokens_details":{"reasoning_tokens":self.usage.reasoning_tokens}
            }
        })
    }
}

fn append_tool_search_blocks(content: &mut Vec<Value>, search: &ClaudeToolSearchTrace) {
    if search.emission != ClaudeServerToolEmission::ResultOnly {
        content.push(json!({
            "type":"server_tool_use",
            "id":search.id,
            "name":search.name,
            "input":search.input
        }));
    }
    if search.emission == ClaudeServerToolEmission::Pending {
        return;
    }
    let result = if let Some(error) = &search.error {
        json!({
            "type":"tool_search_tool_result_error",
            "error_code":error.code,
            "error_message":error.message
        })
    } else {
        json!({
            "type":"tool_search_tool_search_result",
            "tool_references":search.references.iter().map(|name| json!({
                "type":"tool_reference","tool_name":name
            })).collect::<Vec<_>>()
        })
    };
    content.push(json!({
        "type":"tool_search_tool_result",
        "tool_use_id":search.id,
        "content":result
    }));
}

fn append_web_search_blocks(
    content: &mut Vec<Value>,
    search: &ClaudeWebSearchTrace,
    web_search_replay: &WebSearchReplayCodec,
) -> Result<(), WebSearchReplayError> {
    if search.emission != ClaudeServerToolEmission::ResultOnly {
        content.push(json!({
            "type":"server_tool_use",
            "id":search.id,
            "name":"web_search",
            "input":search.input
        }));
    }
    if search.emission == ClaudeServerToolEmission::Pending {
        return Ok(());
    }
    let result = if let Some(error) = &search.error {
        json!({
            "type":"web_search_tool_result_error",
            "error_code":error.code
        })
    } else {
        Value::Array(
            search
                .results
                .iter()
                .map(|result| {
                    Ok(json!({
                        "type":"web_search_result",
                        "url":result.url,
                        "title":result.title,
                        "page_age":Value::Null,
                        "encrypted_content":web_search_replay.try_encrypt(result)?
                    }))
                })
                .collect::<Result<Vec<_>, WebSearchReplayError>>()?,
        )
    };
    content.push(json!({
        "type":"web_search_tool_result",
        "tool_use_id":search.id,
        "caller":{"type":"direct"},
        "content":result
    }));
    Ok(())
}

pub(crate) fn web_search_citations(
    searches: &[ClaudeWebSearchTrace],
    answer_text: &str,
    web_search_replay: &WebSearchReplayCodec,
) -> Result<Vec<Value>, WebSearchReplayError> {
    const MAX_CITATIONS: usize = 20;

    let mut seen = std::collections::HashSet::new();
    searches
        .iter()
        .filter(|search| search.emission != ClaudeServerToolEmission::Pending)
        .flat_map(|search| search.results.iter())
        // Kiro does not return Anthropic's internal citation alignment. Only
        // emit a structured citation when the answer explicitly includes the
        // exact source URL requested by the continuation prompt. This avoids
        // falsely attributing unused search results to the answer.
        .filter(|result| answer_text.contains(&result.url))
        .filter(|result| seen.insert(result.url.clone()))
        .take(MAX_CITATIONS)
        .map(|result| {
            let cited_text = if result.snippet.trim().is_empty() {
                result.title.chars().take(150).collect::<String>()
            } else {
                result.snippet.chars().take(150).collect::<String>()
            };
            Ok(json!({
                "type":"web_search_result_location",
                "url":result.url,
                "title":result.title,
                "encrypted_index":web_search_replay.try_encrypt(result)?,
                "cited_text":cited_text
            }))
        })
        .collect()
}

/// Kiro's target ranges identify positions in the generated answer, whereas
/// Claude's char/page/block locations address the original source document.
/// Without source coordinates and a trustworthy document-index mapping, a
/// native Claude citation would fabricate attribution. Keep these references
/// visible in both public protocols instead.
pub(crate) fn kiro_visible_references(citations: &[KiroCitation]) -> String {
    let mut seen = std::collections::HashSet::new();
    let citations = citations
        .iter()
        .filter(|citation| seen.insert(kiro_citation_key(citation)))
        .take(20)
        .collect::<Vec<_>>();
    format_visible_references(&citations)
}

pub(crate) fn kiro_citation_key(citation: &KiroCitation) -> String {
    format!(
        "{}\0{}\0{}",
        citation.kind,
        citation.link,
        citation.text.as_deref().unwrap_or_default()
    )
}

fn format_visible_references(citations: &[&KiroCitation]) -> String {
    if citations.is_empty() {
        return String::new();
    }
    let mut output = String::from("\n\nReferences:\n");
    for citation in citations {
        let default_label = match citation.kind.as_str() {
            "web" => "Web source",
            "code" => "Code reference",
            "document" => "Document source",
            _ => "Source",
        };
        let label = citation.text.as_deref().unwrap_or(default_label);
        let label = label.replace(['\r', '\n'], " ");
        let link = citation.link.replace(['\r', '\n'], "");
        output.push_str("- ");
        let label = label.trim();
        let link = link.trim();
        if !label.is_empty() {
            output.push_str(label);
        }
        if !label.is_empty() && !link.is_empty() {
            output.push_str(": ");
        }
        if !link.is_empty() {
            output.push_str(link);
        }
        output.push('\n');
    }
    output.pop();
    output
}

fn merge_usage(output: &mut UsageInfo, upstream: &mut UpstreamUsage, value: &Value) -> Option<u64> {
    if let Some(uncached) = find_number(value, &["uncachedInputTokens"]) {
        upstream.uncached_input_tokens = Some(uncached);
    }
    if let Some(input) = find_number(value, &["inputTokens", "input_tokens"]) {
        upstream.input_tokens = Some(input);
    }
    if let Some(total) = find_number(value, &["totalTokens", "total_tokens"]) {
        upstream.total_tokens = Some(total);
    }
    let cache_read = find_number(
        value,
        &[
            "cacheReadInputTokens",
            "cacheReadTokens",
            "cache_read_input_tokens",
            "cache_read_tokens",
        ],
    );
    let cache_write = find_number(
        value,
        &[
            "cacheWriteInputTokens",
            "cacheWriteTokens",
            "cache_creation_input_tokens",
            "cache_write_tokens",
        ],
    );
    upstream.success.observe(
        find_number(value, &["inputTokens", "input_tokens"]),
        find_number(value, &["uncachedInputTokens"]),
        find_number(value, &["totalTokens", "total_tokens"]),
        find_number(value, &["outputTokens", "output_tokens"]),
        cache_read,
        cache_write,
    );
    output.cache_read_tokens = cache_read.unwrap_or(output.cache_read_tokens);
    output.cache_write_tokens = cache_write.unwrap_or(output.cache_write_tokens);
    upstream.cache_reported |= cache_read.is_some() || cache_write.is_some();
    let cache_tokens = output
        .cache_read_tokens
        .saturating_add(output.cache_write_tokens);
    if let Some(tokens) = find_number(value, &["outputTokens", "output_tokens"]) {
        upstream.output_tokens = Some(tokens);
        output.output_tokens = tokens;
    }
    // Generic Kiro inputTokens includes the cached subsets. Only the explicit
    // uncachedInputTokens basis needs cache reads/writes added to it.
    let input = upstream
        .uncached_input_tokens
        .map(|uncached| uncached.saturating_add(cache_tokens))
        .or(upstream.input_tokens)
        .or_else(|| {
            upstream
                .total_tokens
                .zip(upstream.output_tokens)
                .map(|(total, output)| total.saturating_sub(output))
        })
        .map(|input| input.max(cache_tokens));
    // Cache-only metadata does not report the whole prompt. Leave it missing
    // so the shared fallback can estimate the remainder from the exact payload.
    output.input_tokens = input.unwrap_or_default();
    output.reasoning_tokens = reported_reasoning_tokens(value).unwrap_or(output.reasoning_tokens);
    if output.credits <= 0.0 {
        output.credits = find_float(
            value,
            &[
                "credits",
                "creditsConsumed",
                "creditsUsed",
                "creditUsage",
                "billedCredits",
                "usedCredits",
                "charge",
                "cost",
                "meteredUsage",
                "usage",
            ],
        )
        .filter(|credits| *credits > 0.0)
        .unwrap_or(output.credits);
    }
    input
}

pub(super) fn reported_reasoning_tokens(value: &Value) -> Option<u64> {
    find_number(value, &["reasoningTokens", "reasoning_tokens"])
}

fn find_number(value: &Value, keys: &[&str]) -> Option<u64> {
    find_valid_number(value, keys, |value| {
        let float = match value {
            Value::Number(number) => {
                if let Some(integer) = number.as_u64() {
                    return Some(integer);
                }
                number.as_f64()?
            }
            Value::String(text) => {
                if let Ok(integer) = text.parse::<u64>() {
                    return Some(integer);
                }
                text.parse::<f64>().ok()?
            }
            _ => return None,
        };
        (float.is_finite() && float >= 0.0 && float < u64::MAX as f64 && float.fract() == 0.0)
            .then_some(float as u64)
    })
}

fn find_float(value: &Value, keys: &[&str]) -> Option<f64> {
    find_valid_number(value, keys, |value| {
        match value {
            Value::Number(number) => number.as_f64(),
            Value::String(value) => value.parse().ok(),
            _ => None,
        }
        .filter(|number| number.is_finite() && *number >= 0.0)
    })
}

fn find_valid_number<T>(value: &Value, keys: &[&str], parse: fn(&Value) -> Option<T>) -> Option<T> {
    match value {
        Value::Object(map) => keys
            .iter()
            .filter_map(|key| map.get(*key))
            .find_map(parse)
            .or_else(|| {
                map.values()
                    .find_map(|child| find_valid_number(child, keys, parse))
            }),
        Value::Array(array) => array
            .iter()
            .find_map(|child| find_valid_number(child, keys, parse)),
        _ => None,
    }
}

pub fn repair_json(input: &str) -> Value {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return json!({});
    }
    serde_json::from_str(trimmed).unwrap_or_else(|_| {
        let mut repaired = normalize_partial_json(trimmed);
        let mut stack = Vec::new();
        let mut in_string = false;
        let mut escaped = false;
        for character in repaired.chars() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if character == '\\' {
                    escaped = true;
                } else if character == '"' {
                    in_string = false;
                }
                continue;
            }
            match character {
                '"' => in_string = true,
                '{' => stack.push('}'),
                '[' => stack.push(']'),
                '}' | ']' if stack.last() == Some(&character) => {
                    stack.pop();
                }
                _ => {}
            }
        }
        if in_string {
            repaired.push('"');
        }
        while repaired.ends_with(char::is_whitespace) {
            repaired.pop();
        }
        if repaired.ends_with(',') {
            repaired.pop();
        }
        repaired.extend(stack.into_iter().rev());
        serde_json::from_str(&repaired).unwrap_or_else(|_| json!({"raw":trimmed}))
    })
}

/// Unwrap the object schema used to expose a Responses custom tool to Kiro.
/// Models occasionally return a JSON string or use a different single field
/// despite the schema; preserve the intended free-form payload in those cases
/// instead of sending JSON quoting/wrapping back to the client.
pub fn custom_tool_input(input: &str) -> String {
    match repair_json(input) {
        Value::Object(map) => map
            .get("input")
            .and_then(Value::as_str)
            .or_else(|| {
                if map.len() == 1 {
                    map.values().next().and_then(Value::as_str)
                } else {
                    None
                }
            })
            .map(str::to_owned)
            .unwrap_or_else(|| input.to_owned()),
        Value::String(value) => value,
        _ => input.to_owned(),
    }
}

fn normalize_partial_json(input: &str) -> String {
    let characters = input.chars().collect::<Vec<_>>();
    let mut output = String::with_capacity(input.len());
    let mut in_string = false;
    let mut escaped = false;
    for (index, character) in characters.iter().copied().enumerate() {
        if in_string {
            match character {
                '\n' => output.push_str("\\n"),
                '\r' => output.push_str("\\r"),
                '\t' => output.push_str("\\t"),
                _ => output.push(character),
            }
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
            continue;
        }
        if character == '"' {
            in_string = true;
            output.push(character);
            continue;
        }
        if character == ','
            && characters[index + 1..]
                .iter()
                .find(|character| !character.is_whitespace())
                .is_some_and(|character| matches!(*character, '}' | ']'))
        {
            continue;
        }
        output.push(character);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovered_tools_restore_parameters_without_unmasking_assistant_text() {
        let secret = "ksk_synthetic-fallback-token";
        let session = RedactionSession::new();
        let marker = session.redact_text(secret, &[secret]);
        assert_ne!(marker, secret);
        let input = json!({"headers":{"Authorization":format!("Bearer {marker}")}});
        let mut filter = ToolLeakFilter::new(true, ["request".into()]).with_redaction(session);
        let mut events = filter.push(KiroEvent::AssistantResponse {
            content: format!(
                "Visible reference {marker}\n<tool_use name=\"request\">{input}</tool_use>"
            ),
        });
        events.extend(filter.finish());
        let visible: String = events
            .iter()
            .filter_map(|event| match event {
                KiroEvent::AssistantResponse { content } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert!(visible.contains(&marker));
        assert!(!visible.contains(secret));
        let restored = events
            .iter()
            .find_map(|event| match event {
                KiroEvent::ToolUse { input_delta, .. } => Some(repair_json(input_delta)),
                _ => None,
            })
            .expect("recovered call");
        assert_eq!(
            restored["headers"]["Authorization"],
            format!("Bearer {secret}")
        );
    }

    #[test]
    fn restored_fallback_calls_are_deduplicated_against_native_calls() {
        let secret = "ksk_synthetic-dedup-token";
        let session = RedactionSession::new();
        let marker = session.redact_text(secret, &[secret]);
        let mut filter = ToolLeakFilter::new(true, ["request".into()]).with_redaction(session);
        assert!(filter
            .push(KiroEvent::AssistantResponse {
                content: format!(
                    "<tool_use name=\"request\">{}</tool_use>",
                    json!({"token":marker})
                ),
            })
            .is_empty());
        let native = filter.push(KiroEvent::ToolUse {
            id: "native-tool".into(),
            name: "request".into(),
            input_delta: json!({"token":secret}).to_string(),
            stop: true,
        });
        assert_eq!(native.len(), 1);
        assert!(filter.finish().is_empty());
    }

    #[test]
    fn fallback_tools_cannot_restore_another_requests_markers() {
        let owner = RedactionSession::new();
        let secret = "ksk_synthetic-isolated-token";
        let marker = owner.redact_text(secret, &[secret]);
        let mut filter =
            ToolLeakFilter::new(true, ["request".into()]).with_redaction(RedactionSession::new());
        filter.push(KiroEvent::AssistantResponse {
            content: format!(
                "<tool_use name=\"request\">{}</tool_use>",
                json!({"token":marker})
            ),
        });
        let events = filter.finish();
        let KiroEvent::ToolUse { input_delta, .. } = &events[0] else {
            panic!("recovered call expected");
        };
        assert_eq!(repair_json(input_delta)["token"], marker);
        assert!(!input_delta.contains(secret));
    }

    #[cfg(feature = "crs")]
    #[test]
    fn none_rejects_new_upstream_tool_calls_even_when_leak_filter_is_disabled() {
        let request: crosslane_translate::ClaudeRequest = serde_json::from_value(json!({
            "model":"target","max_tokens":128,"tool_choice":{"type":"none"},
            "messages":[{"role":"user","content":"Reply directly."}]
        }))
        .unwrap();
        let payload = crosslane_translate::claude_to_kiro(
            &request,
            &crosslane_translate::TranslationOptions::new("target", "AI_EDITOR"),
        );
        for enabled in [false, true] {
            let mut filter = ToolLeakFilter::for_payload(enabled, &payload);
            let events = filter.push(KiroEvent::ToolUse {
                id: "unexpected".into(),
                name: "web_search".into(),
                input_delta: "{}".into(),
                stop: true,
            });
            assert!(
                matches!(&events[..], [KiroEvent::Error { kind, .. }] if kind == "tool_choice_violation")
            );
            assert!(filter.finish().is_empty());
        }
    }

    #[cfg(feature = "crs")]
    #[test]
    fn content_filtered_metadata_is_an_explicit_terminal_error() {
        for enabled in [false, true] {
            for usage in [
                json!({"stopReason":"CONTENT_FILTERED"}),
                json!({"metadataEvent":{"stopReason":"CONTENT_FILTERED"}}),
            ] {
                let mut filter = ToolLeakFilter::new(enabled, []);
                assert!(
                    matches!(&filter.push(KiroEvent::MessageMetadata { usage })[..],
                    [KiroEvent::MessageMetadata { .. }, KiroEvent::Error { kind, message }] if kind == "upstream_content_filtered" && message == super::super::crs::CONTENT_FILTERED_ERROR)
                );
            }
        }
    }

    fn replay_codec() -> WebSearchReplayCodec {
        WebSearchReplayCodec::from_key([0x5A; 32])
    }

    fn assistant_text(events: &[KiroEvent]) -> String {
        events
            .iter()
            .filter_map(|event| match event {
                KiroEvent::AssistantResponse { content } => Some(content.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn audit_decoded_text_preserves_literal_markup_at_every_chunk_boundary() {
        let text = "```xml\n<tool_use>示例</tool_use>\n```\nraw\0text";
        for split in text
            .char_indices()
            .map(|(index, _)| index)
            .chain([text.len()])
        {
            let mut decoded = DecodedResponse::default();
            for chunk in [&text[..split], &text[split..]] {
                decoded
                    .push(KiroEvent::AssistantResponse {
                        content: chunk.into(),
                    })
                    .unwrap();
            }
            assert_eq!(decoded.text, text, "split={split}");
        }
    }

    #[test]
    fn audit_thinking_state_survives_interleaved_metadata_at_every_boundary() {
        let text = "before <thinking>private reasoning</thinking>after";
        for (enabled, omitted) in [(false, false), (true, false), (true, true)] {
            for split in 0..=text.len() {
                let mut filter = ThinkingContentFilter::new(enabled).with_omitted_summary(omitted);
                let mut events = filter.push(KiroEvent::AssistantResponse {
                    content: text[..split].into(),
                });
                events.extend(filter.push(KiroEvent::Usage {
                    usage: json!({"inputTokens":1}),
                }));
                events.extend(filter.push(KiroEvent::AssistantResponse {
                    content: text[split..].into(),
                }));
                events.extend(filter.finish());
                assert_eq!(
                    assistant_text(&events),
                    if enabled && !omitted {
                        text
                    } else {
                        "before after"
                    },
                    "enabled={enabled}, omitted={omitted}, split={split}"
                );
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| matches!(event, KiroEvent::Usage { .. }))
                        .count(),
                    1
                );
            }
        }
    }

    #[test]
    fn audit_thinking_filter_preserves_markdown_examples_at_every_boundary() {
        for literal in ["`<thinking>`", "```xml\n<thinking>\n```", "    <thinking>"] {
            let text = format!("{literal}\nanswer <thinking>private</thinking>done");
            for split in 0..=text.len() {
                let mut filter = ThinkingContentFilter::new(false);
                let mut events = filter.push(KiroEvent::AssistantResponse {
                    content: text[..split].into(),
                });
                events.extend(filter.push(KiroEvent::AssistantResponse {
                    content: text[split..].into(),
                }));
                events.extend(filter.finish());
                assert_eq!(
                    assistant_text(&events),
                    format!("{literal}\nanswer done"),
                    "split={split}"
                );
            }
        }
    }

    #[test]
    fn audit_thinking_filter_bounds_pending_reasoning_and_streams_visible_text() {
        for enabled in [false, true] {
            let mut filter = ThinkingContentFilter::new(enabled);
            let mut events = filter.push(KiroEvent::AssistantResponse {
                content: "<thinking>".into(),
            });
            for _ in 0..32 {
                events.extend(filter.push(KiroEvent::AssistantResponse {
                    content: "x".repeat(1024),
                }));
                assert!(
                    filter.pending.len() < THINKING_END_TAG.len(),
                    "reasoning retained without bound"
                );
            }
            if enabled {
                assert_eq!(
                    assistant_text(&events),
                    format!("<thinking>{}", "x".repeat(32 * 1024))
                );
            }
            events.extend(filter.push(KiroEvent::AssistantResponse {
                content: "</thinking>answer".into(),
            }));
            events.extend(filter.finish());
            assert_eq!(
                assistant_text(&events),
                if enabled {
                    format!("<thinking>{}</thinking>answer", "x".repeat(32 * 1024))
                } else {
                    "answer".into()
                }
            );
        }
    }

    #[test]
    fn audit_tool_recovery_ignores_markdown_inside_tool_arguments() {
        let text = concat!(
            "<function_calls><invoke name=\"write_file\">",
            "<parameter name=\"content\">\n```xml\n</parameter></invoke></function_calls>\n",
            "<tool_use name=\"lookup\">{}</tool_use>"
        );
        for split in 0..=text.len() {
            let mut filter = ToolLeakFilter::new(true, ["write_file".into(), "lookup".into()]);
            let mut events = filter.push(KiroEvent::AssistantResponse {
                content: text[..split].into(),
            });
            events.extend(filter.push(KiroEvent::AssistantResponse {
                content: text[split..].into(),
            }));
            events.extend(filter.finish());
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, KiroEvent::ToolUse { .. }))
                    .count(),
                2,
                "argument opened a Markdown fence at split={split}"
            );
            assert_eq!(assistant_text(&events), "\n");
        }
    }

    #[test]
    fn audit_tool_recovery_resumes_after_incomplete_xml_examples() {
        for prefix in [
            "```xml\n<tool_use name=\"lookup\">\n```\n",
            "<thinking>\n<tool_use name=\"lookup\">example\n</thinking>\n",
        ] {
            let text = format!("{prefix}<tool_use name=\"lookup\">{{}}</tool_use>");
            for split in 0..=text.len() {
                let mut filter = ToolLeakFilter::new(true, ["lookup".into()]);
                let mut events = filter.push(KiroEvent::AssistantResponse {
                    content: text[..split].into(),
                });
                events.extend(filter.push(KiroEvent::AssistantResponse {
                    content: text[split..].into(),
                }));
                events.extend(filter.finish());
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| matches!(event, KiroEvent::ToolUse { .. }))
                        .count(),
                    1,
                    "example swallowed a real call at split={split}"
                );
                assert_eq!(assistant_text(&events), prefix);
            }
        }
    }

    #[test]
    fn audit_xml_parameters_preserve_strings_in_composed_schemas() {
        for property in [
            json!({"type":"string"}),
            json!({"type":["string","null"]}),
            json!({"enum":["true"]}),
            json!({"const":"true"}),
            json!({"anyOf":[{"type":"string"},{"type":"null"}]}),
            json!({"oneOf":[{"type":"string"},{"type":"boolean"}]}),
            json!({"allOf":[{"type":"string"},{"minLength":1}]}),
            json!({"$ref":"#/$defs/text"}),
        ] {
            let schema = json!({"type":"object", "$defs":{"text":{"type":"string"}},
                "properties":{"content":property}});
            let parsed = parse_parameters(
                "<parameter name=\"content\">true</parameter>",
                Some(&schema),
            )
            .unwrap();
            assert_eq!(parsed["content"], json!("true"), "{schema}");
        }
    }

    #[test]
    fn audit_xml_schema_resolution_is_local_bounded_and_handles_root_composition() {
        let xml =
            "<parameter name=\"content\">42</parameter><parameter name=\"count\">42</parameter>";
        let object = json!({"properties":{
            "content":{"$ref":"#/$defs/text"}, "count":{"type":"integer"}
        }});
        for schema in [
            json!({"$ref":"#/$defs/request", "$defs":{"request":object,"text":{"type":"string"}}}),
            json!({"allOf":[object], "$defs":{"text":{"type":"string"}}}),
        ] {
            assert_eq!(
                parse_parameters(xml, Some(&schema)),
                Some(json!({"content":"42","count":42}))
            );
        }
        for schema in [
            json!({"properties":{"content":{"$ref":"https://example.invalid/schema"}}}),
            json!({"properties":{"content":{"$ref":"#/$defs/missing"}}}),
            json!({"properties":{"content":{"$ref":"#/$defs/cycle"}}, "$defs":{
                "cycle":{"anyOf":[{"$ref":"#/$defs/cycle"},{"$ref":"#/$defs/cycle"}]}
            }}),
        ] {
            assert!(parse_parameters(xml, Some(&schema)).is_none());
        }
    }

    #[test]
    fn audit_xml_string_hints_respect_schema_intersections() {
        let xml = "<parameter name=\"content\">42</parameter>";
        for property in [
            json!({"type":"integer", "enum":["42",42]}),
            json!({"allOf":[{"type":["string","integer"]},{"type":"integer"}]}),
            json!({"$ref":"#/$defs/numeric", "anyOf":[{"type":"string"},{"type":"integer"}]}),
        ] {
            let schema =
                json!({"properties":{"content":property}, "$defs":{"numeric":{"type":"integer"}}});
            assert_eq!(
                parse_parameters(xml, Some(&schema)),
                Some(json!({"content":42})),
                "{schema}"
            );
        }
        let contradictory =
            json!({"properties":{"content":{"allOf":[{"type":"string"},{"type":"integer"}]}}});
        assert!(parse_parameters(xml, Some(&contradictory)).is_none());
    }

    #[test]
    fn tagged_thinking_is_normalized_across_chunk_boundaries() {
        let mut filter = ThinkingContentFilter::new(true);
        let mut events = filter.push(KiroEvent::AssistantResponse {
            content: "before <thin".into(),
        });
        events.extend(filter.push(KiroEvent::AssistantResponse {
            content: "king>hidden</think".into(),
        }));
        events.extend(filter.push(KiroEvent::AssistantResponse {
            content: "ing>after".into(),
        }));
        events.extend(filter.finish());

        assert_eq!(
            assistant_text(&events),
            "before <thinking>hidden</thinking>after"
        );
        assert!(events
            .iter()
            .all(|event| matches!(event, KiroEvent::AssistantResponse { .. })));
    }

    #[test]
    fn disabled_thinking_suppresses_native_and_tagged_reasoning() {
        let mut filter = ThinkingContentFilter::new(false);
        let mut events = filter.push(KiroEvent::AssistantResponse {
            content: "before <thinking>hidden</thinking>after".into(),
        });
        events.extend(filter.push(KiroEvent::Reasoning {
            content: "also hidden".into(),
            signature: None,
            redacted_content: None,
        }));
        events.extend(filter.finish());

        assert_eq!(
            events,
            vec![
                KiroEvent::AssistantResponse {
                    content: "before ".into()
                },
                KiroEvent::AssistantResponse {
                    content: "after".into()
                }
            ]
        );
    }

    #[test]
    fn omitted_thinking_hides_text_but_preserves_native_signatures() {
        let mut filter = ThinkingContentFilter::new(true).with_omitted_summary(true);
        let mut events = filter.push(KiroEvent::AssistantResponse {
            content: "<thinking>hidden tags</thinking>answer".into(),
        });
        events.extend(filter.push(KiroEvent::Reasoning {
            content: "hidden summary".into(),
            signature: Some("native-signature".into()),
            redacted_content: None,
        }));
        events.extend(filter.push(KiroEvent::Reasoning {
            content: "unsigned hidden summary".into(),
            signature: None,
            redacted_content: None,
        }));
        events.extend(filter.finish());
        assert_eq!(
            events,
            vec![
                KiroEvent::AssistantResponse {
                    content: "answer".into()
                },
                KiroEvent::Reasoning {
                    content: String::new(),
                    signature: Some("native-signature".into()),
                    redacted_content: None
                },
            ]
        );
    }

    #[test]
    fn incomplete_start_tag_is_preserved_as_text_on_finish() {
        let mut filter = ThinkingContentFilter::new(true);
        let mut events = filter.push(KiroEvent::AssistantResponse {
            content: "literal <thin".into(),
        });
        events.extend(filter.finish());

        let text = events
            .iter()
            .filter_map(|event| match event {
                KiroEvent::AssistantResponse { content } => Some(content.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(text, "literal <thin");
        assert!(events
            .iter()
            .all(|event| matches!(event, KiroEvent::AssistantResponse { .. })));
    }

    #[test]
    fn recovers_split_function_calls_and_keeps_visible_text() {
        let mut filter = ToolLeakFilter::new(true, ["write_file".into()]);
        let first = filter.push(KiroEvent::AssistantResponse {
            content:
                "Before\n<function_calls><invoke name=\"write_file\"><parameter name=\"path\">"
                    .into(),
        });
        let second = filter.push(KiroEvent::AssistantResponse {
            content: "/tmp/a.txt</parameter><parameter name=\"overwrite\">true</parameter>".into(),
        });
        let third = filter.push(KiroEvent::AssistantResponse {
            content: "</invoke></function_calls> after".into(),
        });
        assert_eq!(
            first,
            vec![KiroEvent::AssistantResponse {
                content: "Before\n".into()
            }]
        );
        assert!(second.is_empty());
        assert_eq!(
            third,
            vec![KiroEvent::AssistantResponse {
                content: " after".into()
            }]
        );
        let recovered = filter.finish();
        assert_eq!(recovered.len(), 1);
        match &recovered[0] {
            KiroEvent::ToolUse {
                name, input_delta, ..
            } => {
                assert_eq!(name, "write_file");
                assert_eq!(repair_json(input_delta)["path"], "/tmp/a.txt");
                assert_eq!(repair_json(input_delta)["overwrite"], true);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn fragmented_tool_xml_search_is_linear_and_preserves_arguments() {
        for size in [64, 128, 256, 512].map(|kib| kib * 1024) {
            let text = "x".repeat(size);
            let xml = format!(
                "<tool_use name=\"write_file\">{}</tool_use>",
                json!({"content":text})
            );
            let mut filter = ToolLeakFilter::new(true, ["write_file".into()]);
            for chunk in xml.as_bytes().chunks(256) {
                assert!(filter
                    .push(KiroEvent::AssistantResponse {
                        content: String::from_utf8(chunk.to_vec()).unwrap(),
                    })
                    .is_empty());
            }
            assert!(
                filter.closing_search_bytes
                    <= xml.len() + xml.len().div_ceil(256) * "</tool_use>".len(),
                "rescanned an accumulated prefix: {} bytes for {} input bytes",
                filter.closing_search_bytes,
                xml.len()
            );
            assert!(filter.pending.is_empty());
            let recovered = filter.finish();
            assert_eq!(recovered.len(), 1);
            let KiroEvent::ToolUse { input_delta, .. } = &recovered[0] else {
                panic!("missing recovered call")
            };
            assert_eq!(repair_json(input_delta)["content"], text);
        }
    }

    #[test]
    fn multiple_tool_xml_candidates_in_one_chunk_are_scanned_once() {
        let xml = "<tool_use name=\"lookup\">{\"q\":1}</tool_use>\n".repeat(512);
        let mut filter = ToolLeakFilter::new(true, ["lookup".into()]);
        let visible = filter.push(KiroEvent::AssistantResponse {
            content: xml.clone(),
        });
        assert_eq!(
            visible,
            vec![KiroEvent::AssistantResponse {
                content: "\n".repeat(512)
            }]
        );
        assert!(filter.closing_search_bytes <= xml.len());
        assert_eq!(filter.finish().len(), 512);
    }

    #[test]
    fn closing_tool_xml_search_handles_utf8_and_every_tag_split() {
        let prefix = "<tool_use name=\"lookup\">{\"q\":\"中文😀\"}";
        let close = "</ToOl_UsE>";
        for split in 0..=close.len() {
            let mut filter = ToolLeakFilter::new(true, ["lookup".into()]);
            for content in [prefix, &close[..split], &close[split..]] {
                assert!(filter
                    .push(KiroEvent::AssistantResponse {
                        content: content.into()
                    })
                    .is_empty());
            }
            let recovered = filter.finish();
            let [KiroEvent::ToolUse { input_delta, .. }] = recovered.as_slice() else {
                panic!("invalid recovery")
            };
            assert_eq!(repair_json(input_delta)["q"], "中文😀");
        }
    }

    #[test]
    #[ignore = "manual stream-parser scaling measurement"]
    fn performance_tool_xml_fragmentation() {
        for size in [64, 128, 256, 512].map(|kib| kib * 1024) {
            let xml = format!(
                "<tool_use name=\"write_file\">{}</tool_use>",
                json!({"content":"x".repeat(size)})
            );
            let started = std::time::Instant::now();
            let mut scanned = 0;
            for _ in 0..10 {
                let mut filter = ToolLeakFilter::new(true, ["write_file".into()]);
                for chunk in xml.as_bytes().chunks(256) {
                    filter.push(KiroEvent::AssistantResponse {
                        content: String::from_utf8(chunk.to_vec()).unwrap(),
                    });
                }
                scanned = filter.closing_search_bytes;
                assert_eq!(filter.finish().len(), 1);
            }
            println!("PERF tool_xml kib={} chunk_bytes=256 iterations=10 elapsed_us={} closing_search_bytes={scanned}", size / 1024, started.elapsed().as_micros());
        }
    }

    #[test]
    fn flushes_incomplete_marker_as_literal_text() {
        let mut filter = ToolLeakFilter::new(true, ["write_file".into()]);
        let visible = filter.push(KiroEvent::AssistantResponse {
            content: "Use <function_calls as literal text".into(),
        });
        assert_eq!(visible.len(), 1);
        let tail = filter.finish();
        assert_eq!(tail.len(), 1);
    }

    #[test]
    fn tool_leak_recovery_preserves_display_text_and_invalid_blocks_at_every_chunk_boundary() {
        let call = "<function_calls><invoke name=\"lookup\"><parameter name=\"query\">weather</parameter></invoke></function_calls>";
        for text in [
            format!("Example: {call}"),
            format!("`inline\n{call}\ncode`"),
            format!("Some ``inline\n{call}\ncode``"),
            format!("```xml\n{call}\n```"),
            format!("~~~~xml\n```\n{call}\n~~~~"),
            format!("    {call}"),
            call.replace("lookup", "undeclared"),
            call.replace("</parameter>", ""),
            call.replace("</function_calls>", "unparsed text</function_calls>"),
            "<function_calls>example only</function_calls>".into(),
            "<tool_use name=\"lookup\">invalid json</tool_use>".into(),
            "<tool_use name=\"lookup\">[]</tool_use>".into(),
            "<tool_use_example name=\"lookup\">{}</tool_use>".into(),
            "<tool_use description='example name=\"lookup\"'>{}</tool_use>".into(),
            "<tool_use name=\"lookup\" name=\"other\">{}</tool_use>".into(),
            "<tool_use name=\"lookup\" tool=\"other\">{}</tool_use>".into(),
            "<tool_use name=\"lookup\"invalid>{}</tool_use>".into(),
        ] {
            for split in 0..=text.len() {
                let mut filter = ToolLeakFilter::new(true, ["lookup".into()]);
                let mut events = Vec::new();
                for chunk in [&text[..split], &text[split..]] {
                    events.extend(filter.push(KiroEvent::AssistantResponse {
                        content: chunk.into(),
                    }));
                }
                events.extend(filter.finish());
                let visible: String = events
                    .into_iter()
                    .map(|event| match event {
                        KiroEvent::AssistantResponse { content } => content,
                        other => panic!("display text produced {other:?}: {text}, split={split}"),
                    })
                    .collect();
                assert_eq!(visible, text, "split={split}");
            }
        }
    }

    #[test]
    fn tool_leak_recovery_resumes_after_split_fence_and_requires_declared_tools() {
        let text = "```xml\n<tool_use name=\"lookup\">{}</tool_use>\n```\n  <tool_use name=\"lookup\">{\"q\":1}</tool_use>";
        for known in [vec![], vec!["lookup".into()]] {
            let mut filter = ToolLeakFilter::new(true, known.clone());
            let mut events = Vec::new();
            for character in text.chars() {
                events.extend(filter.push(KiroEvent::AssistantResponse {
                    content: character.to_string(),
                }));
            }
            events.extend(filter.finish());
            let tools = events
                .iter()
                .filter(|event| matches!(event, KiroEvent::ToolUse { .. }))
                .count();
            assert_eq!(tools, known.len());
            let visible = events
                .into_iter()
                .filter_map(|event| match event {
                    KiroEvent::AssistantResponse { content } => Some(content),
                    _ => None,
                })
                .collect::<String>();
            assert_eq!(
                visible,
                if known.is_empty() {
                    text
                } else {
                    "```xml\n<tool_use name=\"lookup\">{}</tool_use>\n```\n  "
                }
            );
        }
    }

    #[test]
    fn tool_leak_recovery_never_executes_xml_inside_tagged_thinking() {
        let text = "<thinking>\n<tool_use name=\"lookup\">{\"q\":\"example\"}</tool_use>\n</thinking>\nDone.";
        for split in 0..=text.len() {
            let mut filter = ToolLeakFilter::new(true, ["lookup".into()]);
            let mut events = Vec::new();
            for chunk in [&text[..split], &text[split..]] {
                events.extend(filter.push(KiroEvent::AssistantResponse {
                    content: chunk.into(),
                }));
            }
            events.extend(filter.finish());
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, KiroEvent::ToolUse { .. })),
                "thinking became executable at split {split}"
            );
            let visible: String = events
                .into_iter()
                .filter_map(|event| match event {
                    KiroEvent::AssistantResponse { content } => Some(content),
                    _ => None,
                })
                .collect();
            assert_eq!(visible, text);
        }
    }

    #[test]
    fn tool_recovery_resumes_after_thinking_and_literal_tags() {
        for example in [
            "```xml\n<thinking>\n```\n",
            "`<thinking>`\n",
            "    <thinking>\n",
            "<thinking>\n```xml\n<tool_use name=\"lookup\">{}</tool_use>\n</thinking>\n",
            "<thinking>\n`unfinished inline\n</thinking>\n",
        ] {
            let text = format!("{example}<tool_use name=\"lookup\">{{}}</tool_use>");
            for split in 0..=text.len() {
                let mut filter = ToolLeakFilter::new(true, ["lookup".into()]);
                let mut events = Vec::new();
                for chunk in [&text[..split], &text[split..]] {
                    events.extend(filter.push(KiroEvent::AssistantResponse {
                        content: chunk.into(),
                    }));
                }
                events.extend(filter.finish());
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| matches!(event, KiroEvent::ToolUse { .. }))
                        .count(),
                    1,
                    "recovery disabled by preceding text {example:?} at split {split}"
                );
                let visible: String = events
                    .into_iter()
                    .filter_map(|event| match event {
                        KiroEvent::AssistantResponse { content } => Some(content),
                        _ => None,
                    })
                    .collect();
                assert_eq!(visible, example);
            }
        }
    }

    #[test]
    fn tool_leak_recovery_preserves_declared_string_parameters_and_whitespace() {
        let request: crosslane_translate::ClaudeRequest = serde_json::from_value(json!({
            "model":"claude-opus-5", "max_tokens":1024,
            "messages":[{"role":"user","content":"write file"}],
            "tools":[{"name":"write_file", "input_schema":{"type":"object","properties":{
                "content":{"type":"string"}, "overwrite":{"type":"boolean"}
            }}}]
        }))
        .unwrap();
        let payload = crosslane_translate::claude_to_kiro(
            &request,
            &crosslane_translate::TranslationOptions::new("claude-opus-5", "AI_EDITOR"),
        );
        for content in ["true", "42", "  indented\n", "\n", "{\"text\":true}"] {
            let mut filter = ToolLeakFilter::for_payload(true, &payload);
            filter.push(KiroEvent::AssistantResponse { content: format!(
                "<function_calls><invoke name=\"write_file\"><parameter name=\"content\">{content}</parameter><parameter name=\"overwrite\">true</parameter></invoke></function_calls>") });
            let events = filter.finish();
            let KiroEvent::ToolUse { input_delta, .. } = &events[0] else {
                panic!("call not recovered");
            };
            let input: Value = serde_json::from_str(input_delta).unwrap();
            assert_eq!(input["content"], json!(content));
            assert_eq!(input["overwrite"], true);
        }
    }

    #[test]
    fn stop_sequence_filter_matches_across_chunks_without_leaking_the_sequence() {
        let mut filter = StopSequenceFilter::new(&["<END>".into(), "结束".into()]);
        assert_eq!(filter.push("hello <E"), "hello ");
        assert_eq!(filter.push("ND>ignored"), "");
        assert_eq!(filter.matched(), Some("<END>"));
        assert_eq!(filter.visible_bytes(), "hello ".len());
        assert_eq!(filter.finish(), "");

        let mut unicode = StopSequenceFilter::new(&["结束".into()]);
        assert_eq!(unicode.push("完成结"), "完成");
        assert_eq!(unicode.push("束ignored"), "");
        assert_eq!(unicode.matched(), Some("结束"));
    }

    #[test]
    fn stop_sequence_filter_uses_generation_order_and_resets_at_block_boundaries() {
        let mut earliest = StopSequenceFilter::new(&["abc".into(), "b".into()]);
        assert_eq!(earliest.push("abc"), "a");
        assert_eq!(earliest.matched(), Some("b"));

        let mut boundary = StopSequenceFilter::new(&["END".into()]);
        assert_eq!(boundary.push("E"), "");
        assert_eq!(boundary.finish(), "E");
        assert_eq!(boundary.push("ND"), "ND");
        assert_eq!(boundary.finish(), "");
        assert_eq!(boundary.matched(), None);
        assert_eq!(boundary.visible_bytes(), "END".len());
    }

    #[test]
    fn claude_response_truncates_and_reports_a_matched_stop_sequence() {
        let mut decoded = DecodedResponse {
            text: "before END after".into(),
            ..DecodedResponse::default()
        };
        decoded.stop_at_sequence("before ".into(), "END".into());
        let response = decoded.claude_json("msg", "model", 100, 1, None, &replay_codec());

        assert_eq!(response["content"][0]["text"], "before ");
        assert_eq!(response["stop_reason"], "stop_sequence");
        assert_eq!(response["stop_sequence"], "END");
    }

    #[test]
    fn response_format_and_stop_reason_use_config_and_current_round() {
        let decoded = DecodedResponse {
            text: "answer".into(),
            reasoning: "thought".into(),
            usage: UsageInfo {
                output_tokens: 100,
                reasoning_tokens: 7,
                ..UsageInfo::default()
            },
            ..DecodedResponse::default()
        };
        let claude = decoded.claude_json("msg", "model", 50, 10, None, &replay_codec());
        assert_eq!(claude["stop_reason"], "end_turn");
        let paused = DecodedResponse {
            stop_reason: Some("pause_turn".into()),
            ..DecodedResponse::default()
        }
        .claude_json("msg", "model", 50, 0, None, &replay_codec());
        assert_eq!(paused["stop_reason"], "pause_turn");
        let tagged = decoded.openai_json(
            "chat",
            "model",
            1,
            Some(50),
            10,
            crosslane_core::config::ThinkingOutputFormat::Claude,
            &std::collections::HashMap::new(),
        );
        assert_eq!(
            tagged["choices"][0]["message"]["content"],
            "<thinking>thought</thinking>answer"
        );
        assert!(tagged["choices"][0]["message"]
            .get("reasoning_content")
            .is_none());
        let openai = decoded.openai_json(
            "chat",
            "model",
            1,
            Some(50),
            10,
            crosslane_core::config::ThinkingOutputFormat::Openai,
            &std::collections::HashMap::new(),
        );
        assert_eq!(
            openai["choices"][0]["message"]["reasoning_content"],
            "thought"
        );
    }

    #[test]
    fn claude_response_preserves_tool_search_reference_blocks() {
        let decoded = DecodedResponse {
            tool_searches: vec![ClaudeToolSearchTrace {
                id: "srvtoolu_1".into(),
                name: "tool_search_tool_regex".into(),
                input: json!({"pattern":"github"}),
                references: vec!["mcp__github__list_issues".into()],
                error: None,
                requested_limit: 5,
                matched_count: 1,
                budget_truncated: false,
                emission: ClaudeServerToolEmission::Complete,
            }],
            ..DecodedResponse::default()
        };
        let response = decoded.claude_json("msg", "model", 100, 1, None, &replay_codec());
        assert_eq!(response["content"][0]["type"], "server_tool_use");
        assert_eq!(response["content"][1]["type"], "tool_search_tool_result");
        assert_eq!(
            response["content"][1]["content"]["tool_references"][0]["tool_name"],
            "mcp__github__list_issues"
        );
        assert_eq!(response["stop_reason"], "end_turn");
    }

    #[test]
    fn claude_response_uses_native_web_search_blocks_and_usage() {
        let decoded = DecodedResponse {
            text: "Tokio uses an async runtime: https://tokio.rs".into(),
            web_searches: vec![crosslane_translate::ClaudeWebSearchTrace::success(
                "srvtoolu_web".into(),
                "rust async",
                crosslane_translate::WebSearchResults {
                    query: "rust async".into(),
                    total_results: 1,
                    results: vec![crosslane_translate::WebSearchResult {
                        title: "Tokio".into(),
                        url: "https://tokio.rs".into(),
                        snippet: "runtime".into(),
                        published_date: None,
                    }],
                },
            )],
            ..DecodedResponse::default()
        };
        let response = decoded.claude_json("msg", "model", 100, 1, None, &replay_codec());
        assert_eq!(response["content"][0]["name"], "web_search");
        assert_eq!(response["content"][1]["type"], "web_search_tool_result");
        assert_eq!(
            response["content"][1]["content"][0]["url"],
            "https://tokio.rs"
        );
        assert_eq!(
            response["usage"]["server_tool_use"]["web_search_requests"],
            1
        );
        assert!(response["content"][1]["content"][0]["encrypted_content"]
            .as_str()
            .is_some_and(|value| value.starts_with("crosslane.v2.")));
        assert_eq!(
            response["content"][2]["citations"][0]["url"],
            "https://tokio.rs"
        );
    }

    #[test]
    fn web_search_does_not_cite_results_absent_from_the_answer() {
        let decoded = DecodedResponse {
            text: "The available results do not answer the question.".into(),
            web_searches: vec![ClaudeWebSearchTrace::success(
                "srvtoolu_web".into(),
                "rust async",
                crosslane_translate::WebSearchResults {
                    query: "rust async".into(),
                    total_results: 1,
                    results: vec![crosslane_translate::WebSearchResult {
                        title: "Tokio".into(),
                        url: "https://tokio.rs".into(),
                        snippet: "runtime".into(),
                        published_date: None,
                    }],
                },
            )],
            ..DecodedResponse::default()
        };
        let response = decoded.claude_json("msg", "model", 100, 1, None, &replay_codec());
        assert!(response["content"][2].get("citations").is_none());
    }

    #[test]
    fn targetless_kiro_citations_remain_visible_in_both_protocols() {
        let decoded = DecodedResponse {
            text: "Answer".into(),
            citations: vec![KiroCitation {
                text: Some("Example source".into()),
                link: "https://example.com/source".into(),
                target: json!({}),
                kind: "web".into(),
            }],
            ..DecodedResponse::default()
        };

        let claude = decoded.claude_json("msg", "model", 100, 1, None, &replay_codec());
        assert!(claude["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("Example source: https://example.com/source")));
        assert!(claude["content"][0].get("citations").is_none());

        let openai = decoded.openai_json(
            "chat",
            "model",
            1,
            Some(100),
            1,
            crosslane_core::config::ThinkingOutputFormat::Openai,
            &std::collections::HashMap::new(),
        );
        assert!(openai["choices"][0]["message"]["content"]
            .as_str()
            .is_some_and(|text| text.contains("Example source: https://example.com/source")));
    }

    #[test]
    fn kiro_answer_ranges_never_become_fabricated_source_coordinates() {
        let citations = [
            KiroCitation {
                text: Some("same".into()),
                link: "https://example.com/source".into(),
                target: json!({"range":{"start":0,"end":4}}),
                kind: "document".into(),
            },
            KiroCitation {
                text: Some("same".into()),
                link: "https://example.com/source".into(),
                target: json!({"range":{"start":5,"end":9}}),
                kind: "document".into(),
            },
        ];
        let decoded = DecodedResponse {
            text: "same same".into(),
            citations: citations.to_vec(),
            ..DecodedResponse::default()
        };
        let response = decoded.claude_json("msg", "model", 100, 1, None, &replay_codec());
        let text = response["content"][0]["text"]
            .as_str()
            .expect("answer text");
        assert_eq!(text.matches("https://example.com/source").count(), 1);
        assert!(response["content"][0].get("citations").is_none());
    }

    #[test]
    fn pending_and_resumed_server_tools_emit_only_the_protocol_phase_they_own() {
        let pending = DecodedResponse {
            web_searches: vec![ClaudeWebSearchTrace::pending(
                "srvtoolu_pending".into(),
                json!({"query":"rust"}),
            )],
            ..DecodedResponse::default()
        }
        .claude_json("msg", "model", 100, 1, None, &replay_codec());
        assert_eq!(pending["content"].as_array().map(Vec::len), Some(1));
        assert_eq!(pending["content"][0]["type"], "server_tool_use");
        assert_eq!(
            pending["usage"]["server_tool_use"]["web_search_requests"],
            0
        );

        let resumed = DecodedResponse {
            web_searches: vec![ClaudeWebSearchTrace::success(
                "srvtoolu_pending".into(),
                "rust",
                crosslane_translate::WebSearchResults::default(),
            )
            .result_only()],
            ..DecodedResponse::default()
        }
        .claude_json("msg", "model", 100, 1, None, &replay_codec());
        assert_eq!(resumed["content"].as_array().map(Vec::len), Some(1));
        assert_eq!(resumed["content"][0]["type"], "web_search_tool_result");
        assert_eq!(
            resumed["usage"]["server_tool_use"]["web_search_requests"],
            1
        );
    }

    #[test]
    fn server_tool_rounds_keep_thinking_and_redactions_in_order() {
        let mut first = DecodedResponse {
            reasoning: "first".into(),
            reasoning_signature: Some("first-sig".into()),
            redacted_thinking: vec!["opaque".into()],
            ..Default::default()
        };
        let decoded = DecodedResponse {
            prior_thinking: vec![first.take_thinking(0)],
            reasoning: "last".into(),
            reasoning_signature: Some("last-sig".into()),
            text: "answer".into(),
            web_searches: vec![ClaudeWebSearchTrace::success(
                "srvtoolu_web".into(),
                "news",
                crosslane_translate::WebSearchResults::default(),
            )],
            claude_server_events: vec![ClaudeServerEvent::WebSearch {
                index: 0,
                preceding_text: "searching".into(),
            }],
            ..Default::default()
        };
        let message = decoded.claude_json("msg", "model", 100, 1, None, &replay_codec());
        let blocks = &message["content"];
        assert_eq!(blocks[0]["signature"], "first-sig");
        assert_eq!(blocks[1]["data"], "opaque");
        assert_eq!(blocks[2]["text"], "searching");
        assert_eq!(blocks[3]["type"], "server_tool_use");
        assert_eq!(blocks[4]["type"], "web_search_tool_result");
        assert_eq!(blocks[5]["signature"], "last-sig");
        assert_eq!(blocks[6]["text"], "answer");
        let chat = decoded.openai_json(
            "chat",
            "model",
            1,
            Some(100),
            1,
            crosslane_core::config::ThinkingOutputFormat::Openai,
            &std::collections::HashMap::new(),
        );
        assert_eq!(
            chat["choices"][0]["message"]["reasoning_content"],
            "firstlast"
        );
    }

    #[test]
    fn nonstream_server_tools_preserve_pre_call_and_final_text_order() {
        let decoded = DecodedResponse {
            text: "final answer".into(),
            tool_searches: vec![ClaudeToolSearchTrace {
                id: "srvtoolu_tool".into(),
                name: "tool_search_tool_regex".into(),
                input: json!({"pattern":"web"}),
                references: vec!["web_search".into()],
                error: None,
                requested_limit: 5,
                matched_count: 1,
                budget_truncated: false,
                emission: ClaudeServerToolEmission::Complete,
            }],
            web_searches: vec![ClaudeWebSearchTrace::success(
                "srvtoolu_web".into(),
                "news",
                crosslane_translate::WebSearchResults::default(),
            )],
            claude_server_events: vec![
                ClaudeServerEvent::ToolSearch {
                    index: 0,
                    preceding_text: "finding a tool".into(),
                },
                ClaudeServerEvent::WebSearch {
                    index: 0,
                    preceding_text: "searching the web".into(),
                },
            ],
            ..DecodedResponse::default()
        };

        let response = decoded.claude_json("msg", "model", 100, 1, None, &replay_codec());
        let types = response["content"]
            .as_array()
            .expect("content")
            .iter()
            .map(|block| block["type"].as_str().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(
            types,
            [
                "text",
                "server_tool_use",
                "tool_search_tool_result",
                "text",
                "server_tool_use",
                "web_search_tool_result",
                "text"
            ]
        );
    }

    #[test]
    fn usage_is_independent_of_metadata_event_order_and_duplicate_snapshots() {
        for input in [
            json!({"inputTokens":100}),
            json!({"uncachedInputTokens":30}),
            json!({"totalTokens":120}),
        ] {
            let events = [
                input,
                json!({"cacheReadInputTokens":60}),
                json!({"cacheWriteInputTokens":10}),
                json!({"outputTokens":20}),
            ];
            for a in 0..4 {
                for b in 0..4 {
                    for c in 0..4 {
                        for d in 0..4 {
                            let order = [a, b, c, d];
                            if order.iter().copied().collect::<HashSet<_>>().len() != 4 {
                                continue;
                            }
                            let mut decoded = DecodedResponse::default();
                            for index in order.into_iter().chain(order) {
                                decoded
                                    .push(KiroEvent::Usage {
                                        usage: events[index].clone(),
                                    })
                                    .expect("usage");
                            }
                            assert_eq!(decoded.usage.input_tokens, 100, "{events:?} {order:?}");
                            assert_eq!(decoded.upstream_input_tokens, Some(100));
                            assert_eq!(decoded.usage.output_tokens, 20);
                            assert_eq!(decoded.usage.cache_read_tokens, 60);
                            assert_eq!(decoded.usage.cache_write_tokens, 10);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn usage_ignores_invalid_aliases_without_hiding_valid_counters() {
        let mut decoded = DecodedResponse::default();
        decoded
            .push(KiroEvent::Usage {
                usage: json!({
                    "inputTokens":"unavailable",
                    "cacheReadInputTokens":"NaN",
                    "cacheWriteInputTokens":1.5,
                    "creditsConsumed":"NaN",
                    "tokenUsage":{
                        "input_tokens":"100",
                        "cache_read_input_tokens":"60.0",
                        "cache_creation_input_tokens":10,
                        "outputTokens":20,
                        "creditsConsumed":"1.25"
                    }
                }),
            })
            .expect("usage");
        decoded
            .push(KiroEvent::Usage {
                usage: json!({
                    "cacheReadInputTokens":-1,
                    "cacheWriteInputTokens":"18446744073709551616",
                    "inputTokens":"inf"
                }),
            })
            .expect("invalid counters are ignored");
        assert_eq!(decoded.usage.input_tokens, 100);
        assert_eq!(decoded.usage.output_tokens, 20);
        assert_eq!(decoded.usage.cache_read_tokens, 60);
        assert_eq!(decoded.usage.cache_write_tokens, 10);
        assert_eq!(decoded.usage.credits, 1.25);
    }

    #[test]
    fn usage_preserves_exact_integer_strings_and_explicit_cache_zeroes() {
        let mut decoded = DecodedResponse::default();
        decoded
            .push(KiroEvent::Usage {
                usage: json!({
                    "inputTokens":"9007199254740993","cacheReadInputTokens":60,
                    "cacheWriteInputTokens":10
                }),
            })
            .expect("large integer");
        assert_eq!(decoded.usage.input_tokens, 9_007_199_254_740_993);
        decoded
            .push(KiroEvent::Usage {
                usage: json!({
                    "inputTokens":0,"cacheReadInputTokens":0,"cacheWriteInputTokens":0,
                    "outputTokens":0
                }),
            })
            .expect("explicit zero");
        assert_eq!(decoded.upstream_input_tokens, Some(0));
        assert_eq!(decoded.usage.input_tokens, 0);
        assert_eq!(decoded.usage.cache_read_tokens, 0);
        assert_eq!(decoded.usage.cache_write_tokens, 0);
    }

    #[test]
    fn kiro_zero_placeholders_are_unreported_on_the_success_path() {
        let mut decoded = DecodedResponse {
            text: "answer".into(),
            ..Default::default()
        };
        decoded
            .push(KiroEvent::Usage {
                usage: json!({"inputTokens":0,"outputTokens":0,
                    "cacheReadInputTokens":0,"cacheWriteInputTokens":0}),
            })
            .expect("zeros");
        // The parser keeps the raw observation for error ledgers.
        assert_eq!(decoded.upstream_input_tokens, Some(0));
        assert!(decoded.has_upstream_cache_usage());
        decoded.normalize_kiro_zeros();
        assert_eq!(decoded.upstream_input_tokens, None);
        assert!(!decoded.has_upstream_cache_usage());
        assert_eq!(decoded.upstream_usage.output_tokens, None);
    }

    #[test]
    fn positive_upstream_values_survive_zero_normalization() {
        let mut decoded = DecodedResponse::default();
        for usage in [
            json!({"inputTokens":6000,"outputTokens":20}),
            json!({"cacheReadInputTokens":0,"cacheWriteInputTokens":5000}),
        ] {
            decoded.push(KiroEvent::Usage { usage }).expect("usage");
        }
        decoded.normalize_kiro_zeros();
        assert_eq!(decoded.upstream_input_tokens, Some(6000));
        assert!(
            decoded.has_upstream_cache_usage(),
            "one positive side keeps the group"
        );
        assert_eq!(decoded.usage.cache_write_tokens, 5000);

        let mut legitimate = DecodedResponse::default();
        legitimate
            .push(KiroEvent::Usage {
                usage: json!({"uncachedInputTokens":0,"cacheReadInputTokens":800}),
            })
            .expect("usage");
        legitimate.normalize_kiro_zeros();
        assert_eq!(legitimate.upstream_input_tokens, Some(800));
        assert!(legitimate.has_upstream_cache_usage());
    }

    #[test]
    fn claude_usage_carries_a_cache_creation_breakdown_that_sums_to_the_total() {
        let mut decoded = DecodedResponse {
            text: "answer".into(),
            ..Default::default()
        };
        decoded.usage.input_tokens = 5000;
        decoded.usage.cache_write_tokens = 4000;
        decoded.cache_write_1h_tokens = 3000;
        let response = decoded.claude_json("msg", "model", 100, 20, None, &replay_codec());
        let usage = &response["usage"];
        assert_eq!(usage["cache_creation_input_tokens"], 4000);
        assert_eq!(usage["cache_creation"]["ephemeral_1h_input_tokens"], 3000);
        assert_eq!(usage["cache_creation"]["ephemeral_5m_input_tokens"], 1000);
        assert_eq!(usage["input_tokens"], 1000);
    }

    #[test]
    fn output_zero_without_content_is_kept() {
        let mut decoded = DecodedResponse::default();
        decoded
            .push(KiroEvent::Usage {
                usage: json!({"inputTokens":100,"outputTokens":0}),
            })
            .expect("usage");
        decoded.normalize_kiro_zeros();
        assert_eq!(decoded.upstream_usage.output_tokens, Some(0));
    }

    #[test]
    fn usage_preserves_total_input_across_separate_cache_events() {
        let mut decoded = DecodedResponse::default();
        for usage in [
            json!({"inputTokens":100,"outputTokens":20}),
            json!({"cacheReadInputTokens":60}),
            json!({"cacheWriteInputTokens":10}),
        ] {
            decoded.push(KiroEvent::Usage { usage }).expect("usage");
        }
        assert_eq!(decoded.usage.input_tokens, 100);
        assert_eq!(decoded.upstream_input_tokens, Some(100));
        assert_eq!(decoded.usage.cache_read_tokens, 60);
        assert_eq!(decoded.usage.cache_write_tokens, 10);
    }

    #[test]
    fn usage_recombines_uncached_input_and_later_cache_events() {
        let mut decoded = DecodedResponse::default();
        for usage in [
            json!({"uncachedInputTokens":30}),
            json!({"cacheReadInputTokens":60}),
            json!({"cacheWriteInputTokens":10}),
            json!({"outputTokens":20}),
        ] {
            decoded.push(KiroEvent::Usage { usage }).expect("usage");
        }
        assert_eq!(decoded.usage.input_tokens, 100);
        assert_eq!(decoded.upstream_input_tokens, Some(100));
        let response = decoded.claude_json("msg", "model", 100, 20, None, &replay_codec());
        assert_eq!(response["usage"]["input_tokens"], 30);
    }

    #[test]
    fn cache_only_usage_does_not_claim_a_reported_input_total() {
        let mut decoded = DecodedResponse::default();
        decoded
            .push(KiroEvent::Usage {
                usage: json!({"cacheReadInputTokens":60,"cacheWriteInputTokens":10}),
            })
            .expect("usage");
        assert_eq!(decoded.upstream_input_tokens, None);
        assert_eq!(decoded.usage.cache_read_tokens, 60);
        assert_eq!(decoded.usage.cache_write_tokens, 10);
    }

    #[test]
    fn usage_understands_kiro_cache_and_credit_fields() {
        let mut decoded = DecodedResponse::default();
        decoded
            .push(KiroEvent::MessageMetadata {
                usage: json!({"messageMetadataEvent":{"tokenUsage":{
                    "uncachedInputTokens":"10",
                    "cacheReadInputTokens":20,
                    "cacheWriteInputTokens":5,
                    "outputTokens":7,
                    "creditsConsumed":"1.25"
                }}}),
            })
            .expect("usage");
        assert_eq!(decoded.usage.input_tokens, 35);
        assert_eq!(decoded.usage.cache_read_tokens, 20);
        assert_eq!(decoded.usage.cache_write_tokens, 5);
        assert_eq!(decoded.usage.output_tokens, 7);
        assert_eq!(decoded.usage.credits, 1.25);
        let response = decoded.claude_json("msg", "model", 100, 7, None, &replay_codec());
        assert_eq!(response["usage"]["input_tokens"], 10);
        assert_eq!(response["usage"]["cache_read_input_tokens"], 20);
        assert_eq!(response["usage"]["cache_creation_input_tokens"], 5);
    }

    #[test]
    fn usage_does_not_add_cache_subsets_to_generic_total_input() {
        let mut decoded = DecodedResponse::default();
        decoded
            .push(KiroEvent::MessageMetadata {
                usage: json!({"messageMetadataEvent":{"tokenUsage":{
                    "inputTokens":100,
                    "cacheReadInputTokens":60,
                    "cacheWriteInputTokens":10,
                    "outputTokens":20
                }}}),
            })
            .expect("usage");

        assert_eq!(decoded.usage.input_tokens, 100);
        let response = decoded.claude_json("msg", "model", 100, 20, None, &replay_codec());
        assert_eq!(response["usage"]["input_tokens"], 30);
        assert_eq!(response["usage"]["cache_read_input_tokens"], 60);
        assert_eq!(response["usage"]["cache_creation_input_tokens"], 10);
    }

    #[test]
    fn claude_compaction_block_precedes_the_continued_response() {
        let decoded = DecodedResponse {
            text: "continued answer".into(),
            ..DecodedResponse::default()
        };
        let response = decoded.claude_json(
            "msg",
            "model",
            100,
            10,
            Some("compacted conversation summary"),
            &replay_codec(),
        );

        assert_eq!(response["content"][0]["type"], "compaction");
        assert_eq!(
            response["content"][0]["content"],
            "compacted conversation summary"
        );
        assert_eq!(response["content"][1]["type"], "text");
    }

    #[test]
    fn automatic_compaction_reports_original_and_effective_input_sizes() {
        let decoded = DecodedResponse {
            text: "continued answer".into(),
            usage: UsageInfo {
                // Internal Tool Search/continuation rounds accumulate here;
                // the applied edit must still report the first compacted
                // payload size passed separately below.
                input_tokens: 47_000,
                output_tokens: 100,
                ..UsageInfo::default()
            },
            ..DecodedResponse::default()
        };
        let response = decoded
            .claude_json_with_context_management(
                "msg",
                "source-large",
                100,
                100,
                Some("summary"),
                Some(CompactionIterationUsage {
                    input_tokens: 180_500,
                    output_tokens: 3_500,
                }),
                Some(180_000),
                23_000,
                &ClaudeContextEditStats::default(),
                &replay_codec(),
            )
            .expect("encrypt replay data");

        let edit = &response["context_management"]["applied_edits"][0];
        assert_eq!(edit["type"], "compact_20260112");
        assert_eq!(edit["reason"], "model_mapping_overflow");
        assert_eq!(edit["original_input_tokens"], 180_000);
        assert_eq!(edit["compacted_input_tokens"], 23_000);
        assert_eq!(response["usage"]["input_tokens"], 47_000);
        assert_eq!(response["usage"]["iterations"][0]["type"], "compaction");
        assert_eq!(response["usage"]["iterations"][0]["input_tokens"], 180_500);
        assert_eq!(response["usage"]["iterations"][1]["type"], "message");
    }

    #[test]
    fn custom_openai_tools_roundtrip_their_original_shape() {
        let mut decoded = DecodedResponse::default();
        decoded
            .push(KiroEvent::ToolUse {
                id: "call_1".into(),
                name: "shell_tool".into(),
                input_delta: r#"{"input":"echo ok"}"#.into(),
                stop: true,
            })
            .expect("tool");
        let registry = std::collections::HashMap::from([(
            "shell_tool".into(),
            OpenAiToolIdentity {
                kind: "custom".into(),
                name: "shell.tool".into(),
            },
        )]);
        let response = decoded.openai_json(
            "chat",
            "model",
            1,
            Some(10),
            1,
            crosslane_core::config::ThinkingOutputFormat::Openai,
            &registry,
        );
        let call = &response["choices"][0]["message"]["tool_calls"][0];
        assert_eq!(call["type"], "custom");
        assert_eq!(call["custom"]["name"], "shell.tool");
        assert_eq!(call["custom"]["input"], "echo ok");
    }

    #[test]
    fn custom_openai_tools_recover_common_schema_violations() {
        for (input, expected) in [
            (r#"{"input":"echo ok"}"#, "echo ok"),
            (r#"{"command":"echo ok"}"#, "echo ok"),
            (r#""echo ok""#, "echo ok"),
            (r#"{"left":"a","right":"b"}"#, r#"{"left":"a","right":"b"}"#),
            ("not json", "not json"),
        ] {
            assert_eq!(custom_tool_input(input), expected);
        }
    }

    #[test]
    fn rejects_invalid_tool_inputs_and_cumulative_tool_overflow() {
        assert_eq!(repair_json("{\"ok\":true,}"), json!({"ok":true}));
        assert_eq!(
            repair_json("{\"line\":\"one\ntwo\"}"),
            json!({"line":"one\ntwo"})
        );
        let mut truncated = DecodedResponse::default();
        truncated
            .push(KiroEvent::ToolUse {
                id: "write".into(),
                name: "write_file".into(),
                input_delta: r#"{"path":"/tmp/a""#.into(),
                stop: false,
            })
            .expect("buffer");
        assert!(truncated.finalize_tool_inputs().is_err());

        let mut oversized = DecodedResponse::default();
        assert!(oversized
            .push(KiroEvent::ToolUse {
                id: "large".into(),
                name: "read".into(),
                input_delta: "x".repeat(MAX_CUMULATIVE_TOOL_INPUT_BYTES + 1),
                stop: false,
            })
            .is_err());
    }

    #[test]
    fn finalizes_tool_inputs_without_inferring_side_effects() {
        for name in [
            "read",
            "Write",
            "write_file",
            "execute_command",
            "mcp__files__edit",
            "mcp__relayer__memory_list_editable_atoms",
        ] {
            for stop in [false, true] {
                for input in [
                    "",
                    " \n\t",
                    "{}",
                    r#" {"raw":"preserve me","items":[1,2]} "#,
                ] {
                    let mut decoded = DecodedResponse::default();
                    decoded
                        .push(KiroEvent::ToolUse {
                            id: "call".into(),
                            name: name.into(),
                            input_delta: input.into(),
                            stop,
                        })
                        .expect("buffer");
                    decoded.finalize_tool_inputs().expect("valid tool input");
                    assert_eq!(
                        decoded.tools["call"].input,
                        if input.trim().is_empty() { "{}" } else { input },
                        "name={name}, stop={stop}, input={input:?}"
                    );
                    assert_eq!(decoded.tools["call"].complete, stop);
                }
            }
        }
    }

    #[test]
    fn rejects_invalid_tool_inputs_uniformly_instead_of_guessing_missing_json() {
        for name in [
            "read",
            "write_file",
            "mcp__relayer__memory_list_editable_atoms",
        ] {
            for stop in [false, true] {
                for input in [
                    r#"{"path":"/tmp/a""#,
                    r#"{"path":"/tmp/a"#,
                    r#"{"ok":true,}"#,
                    "{\"line\":\"one\ntwo\"}",
                    "not JSON",
                ] {
                    let mut decoded = DecodedResponse::default();
                    decoded
                        .push(KiroEvent::ToolUse {
                            id: "call".into(),
                            name: name.into(),
                            input_delta: input.into(),
                            stop,
                        })
                        .expect("buffer");
                    assert_eq!(
                        decoded.finalize_tool_inputs().unwrap_err(),
                        format!("tool {name} produced invalid JSON input"),
                        "stop={stop}, input={input:?}"
                    );
                    assert_eq!(decoded.tools["call"].input, input);
                }
            }
        }
    }

    #[test]
    fn buffered_tool_extraction_partitions_in_stable_order() {
        let mut decoded = DecodedResponse::default();
        for (id, name) in [
            ("call_b", "search"),
            ("call_a", "shell"),
            ("call_c", "search"),
        ] {
            decoded.tools.insert(
                id.into(),
                ToolBuffer {
                    id: id.into(),
                    name: name.into(),
                    input: r#"{"command":"true"}"#.into(),
                    complete: true,
                },
            );
        }

        let selected = decoded.take_tool_uses_where(|tool| tool.name == "search");

        assert_eq!(
            selected
                .iter()
                .map(|tool| tool.tool_use_id.as_str())
                .collect::<Vec<_>>(),
            ["call_b", "call_c"]
        );
        assert_eq!(
            decoded.tools.keys().map(String::as_str).collect::<Vec<_>>(),
            ["call_a"]
        );
    }
}

#[cfg(test)]
mod review_regression_probes {
    use super::*;
    #[test]
    fn review_zero_tail_preserves_prior_positive_usage() {
        let mut response = DecodedResponse {
            text: "answer".into(),
            ..Default::default()
        };
        response.push(KiroEvent::Usage {usage:json!({"inputTokens":100,"outputTokens":20,"cacheReadInputTokens":40,"cacheWriteInputTokens":0})}).unwrap();
        response.push(KiroEvent::Usage {usage:json!({"inputTokens":0,"outputTokens":0,"cacheReadInputTokens":0,"cacheWriteInputTokens":0})}).unwrap();
        response.normalize_kiro_zeros();
        assert_eq!(
            (
                response.upstream_input_tokens,
                response.usage.output_tokens,
                response.usage.cache_read_tokens
            ),
            (Some(100), 20, 40),
            "late zero placeholders must not erase confirmed positive usage"
        );
    }
    #[test]
    fn review_zero_input_does_not_hide_valid_total() {
        let mut response = DecodedResponse {
            text: "answer".into(),
            ..Default::default()
        };
        response
            .push(KiroEvent::Usage {
                usage: json!({"inputTokens":0,"totalTokens":120,"outputTokens":20}),
            })
            .unwrap();
        response.normalize_kiro_zeros();
        assert_eq!(
            response.upstream_input_tokens,
            Some(100),
            "zero input must fall through to valid total minus output before local estimates"
        );
    }
}
