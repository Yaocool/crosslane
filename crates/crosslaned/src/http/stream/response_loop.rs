use super::super::handlers::{
    current_message_has_tool_results, empty_tool_result_disposition, EmptyToolResultDisposition,
};
use super::super::tool_names::{ClientToolNames, ToolNameTrace, TOOL_NAME_MISMATCH_CODE};
use super::CLIENT_CANCELLED_ERROR;
use super::{
    accumulate_usage, apply_stream_stop, auto_continue_payload, build_claude_state,
    classify_stream_failure, claude_initial_events, client_visible_event, event_is_tool_search,
    event_is_web_search, event_kind, finish_accounting, header, json, now_secs,
    prepend_pending_initial, record_account_scoped_stream_failure, repair_json,
    restore_tool_event_name, should_buffer_tool_event, sse, stream_event, stream_finish,
    tool_search_continue_payload_batch, web_search_continue_payload_batch,
    web_search_replay_failure, Body, Bytes, BytesMut, ClaudeToolSearchBudget, ClaudeWebSearchTrace,
    DecodedResponse, Decoder, EventStreamDecoder, HashSet, HeaderValue, Infallible, KiroEvent,
    KiroResponse, KiroToolUse, Response, StatusCode, StopSequenceFilter, StreamContext, StreamExt,
    StreamFailureDiagnostics, StreamFailureScope, StreamProtocol, ThinkingContentFilter,
    ToolLeakFilter, UpstreamStreamMetrics, Value,
};

const MAX_GUARDED_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_COALESCED_THINKING_BYTES: usize = 64 * 1024;
pub(super) const GUARDED_OUTPUT_LIMIT_ERROR: &str =
    "unconfirmed stream output exceeded the 16 MiB buffering limit";

enum GuardedFrame {
    Encoded(String),
    Thinking { index: u64, text: String },
}

/// Only filtered events that actually produce a frame may contribute to
/// client-visible progress. Hold their evidence alongside the retry buffer.
/// In particular, a prelude, a signature or an empty tool stop is not TTFT.
#[derive(Default)]
struct StreamProgress {
    pending: bool,
    pending_answer: bool,
    answered: bool,
}

impl StreamProgress {
    fn stage(&mut self, event: &KiroEvent, output: &[String], new_tool: bool) {
        if output.is_empty() {
            return;
        }
        let answer = match event {
            KiroEvent::AssistantResponse { content } => !content.trim().is_empty(),
            KiroEvent::ToolUse {
                name, input_delta, ..
            } => (new_tool && !name.trim().is_empty()) || !input_delta.trim().is_empty(),
            // The renderer only emits fresh citations as visible text.
            KiroEvent::Citations { .. } => true,
            KiroEvent::Reasoning { content, .. } | KiroEvent::TaggedSummary { content } => {
                self.pending |= !content.trim().is_empty();
                false
            }
            _ => false,
        };
        self.pending_answer |= answer;
        self.pending |= answer;
    }

    /// Run after the bridge has accepted the output. A blocked or cancelled
    /// send must not advance the target's first-output or stall timer.
    fn release(&mut self, delivered: bool) -> bool {
        if !delivered || !self.pending {
            return false;
        }
        self.answered |= std::mem::take(&mut self.pending_answer);
        self.pending = false;
        true
    }

    fn sent(&mut self, lease: &super::AccountLease, delivered: bool) {
        if self.release(delivered) && lease.route().streaming {
            lease.progress();
        }
    }
}

/// Reasoning preceding a valid tool-result answer must remain retryable.
/// Coalesce adjacent deltas without repeatedly encoding the growing prefix;
/// only a newly received frame is parsed, and rendering happens once at flush.
#[derive(Default)]
struct GuardedOutput {
    frames: Vec<GuardedFrame>,
    /// Charge the original wire size, including escaping and per-event
    /// overhead, so coalescing cannot bypass the limit with tiny fragments.
    wire_bytes: usize,
}

impl GuardedOutput {
    fn extend(&mut self, output: Vec<String>) -> Result<(), &'static str> {
        self.extend_limited(output, MAX_GUARDED_OUTPUT_BYTES)
    }

    fn extend_limited(&mut self, output: Vec<String>, limit: usize) -> Result<(), &'static str> {
        for frame in output {
            let bytes = self.wire_bytes.saturating_add(frame.len());
            if bytes > limit {
                return Err(GUARDED_OUTPUT_LIMIT_ERROR);
            }
            self.wire_bytes = bytes;
            if let Some((index, text)) = buffered_thinking_delta(&frame) {
                if let Some(GuardedFrame::Thinking {
                    index: previous,
                    text: pending,
                }) = self.frames.last_mut()
                {
                    if *previous == index
                        && pending.len().saturating_add(text.len()) <= MAX_COALESCED_THINKING_BYTES
                    {
                        pending.push_str(&text);
                        continue;
                    }
                }
                self.frames.push(GuardedFrame::Thinking { index, text });
            } else {
                self.frames.push(GuardedFrame::Encoded(frame));
            }
        }
        Ok(())
    }

    fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
}

impl IntoIterator for GuardedOutput {
    type Item = String;
    type IntoIter = std::vec::IntoIter<String>;

    fn into_iter(self) -> Self::IntoIter {
        self.frames
            .into_iter()
            .map(|frame| match frame {
                GuardedFrame::Encoded(frame) => frame,
                GuardedFrame::Thinking { index, text } => sse(&json!({
                    "type":"content_block_delta", "index":index,
                    "delta":{"type":"thinking_delta", "thinking":text}
                })),
            })
            .collect::<Vec<_>>()
            .into_iter()
    }
}

fn buffered_thinking_delta(frame: &str) -> Option<(u64, String)> {
    let encoded = frame
        .strip_prefix("event: content_block_delta\ndata: ")?
        .strip_suffix("\n\n")?;
    let value: Value = serde_json::from_str(encoded).ok()?;
    // Preserve any unfamiliar event or extension exactly as encoded.
    if value.as_object()?.len() != 3
        || value["type"] != "content_block_delta"
        || value["delta"].as_object()?.len() != 2
        || value["delta"]["type"] != "thinking_delta"
    {
        return None;
    }
    Some((
        value["index"].as_u64()?,
        value["delta"]["thinking"].as_str()?.to_owned(),
    ))
}

/// Keep empty attempts retryable without delaying valid visible output until
/// EOF. Returning the whole prefix preserves event order.
fn guard_tool_result_output(
    trace_id: &str,
    guarded: &mut bool,
    buffered: &mut GuardedOutput,
    confirms_valid_output: bool,
    output: Vec<String>,
) -> Result<Vec<String>, &'static str> {
    if !*guarded {
        return Ok(output);
    }
    if confirms_valid_output {
        *guarded = false;
        Ok(std::mem::take(buffered).into_iter().chain(output).collect())
    } else {
        buffered.extend(output).inspect_err(|_| {
            tracing::warn!(
                event = "proxy.stream.guard_limit",
                trace_id,
                buffered_bytes = buffered.wire_bytes,
                limit_bytes = MAX_GUARDED_OUTPUT_BYTES,
                "unconfirmed stream output exceeded the bounded retry buffer"
            );
        })?;
        Ok(Vec::new())
    }
}

#[allow(clippy::too_many_arguments)]
fn retry_mapped_model(
    locked: bool,
    current: &str,
    original: &str,
    fallback: Option<&str>,
    config: &crosslane_core::config::Config,
    service_id: &str,
    key_id: Option<&str>,
    remaining_percent: Option<f64>,
) -> (String, Option<String>) {
    if let Some(fallback) = fallback {
        return (fallback.to_owned(), None);
    }
    if locked {
        return (current.to_owned(), None);
    }
    let chosen = crosslane_translate::model::map_model_with_groups(
        original,
        &config.model_mapping,
        crosslane_translate::model::ModelMappingContext {
            provider_id: "kiro",
            service_id: Some(service_id),
            api_key_id: key_id,
            remaining_percent,
        },
        "",
        // This path is only used by an unbound legacy retry. A group cannot
        // be introduced after the account was selected.
        false,
    );
    (chosen.mapped, chosen.rule)
}

pub fn response(
    upstream: KiroResponse,
    protocol: StreamProtocol,
    mut context: StreamContext,
) -> Response {
    let mut prompt_cache_plan = context.state.prompt_cache.plan_accepted(
        &context.lease.account_id(),
        &context.kiro_model,
        context.prompt_cache.as_ref(),
        &context.cache_snapshot,
        &upstream,
        &context.payload,
    );
    let mut dispatched_at = upstream.dispatched_at();
    let mut effective_thinking = upstream.thinking_enabled();
    let mut redaction = upstream.redaction_session().clone();
    #[cfg(feature = "crs")]
    let (initial_endpoint, initial_response, initial_permit, mut frozen_payload) =
        upstream.into_parts_with_payload();
    #[cfg(not(feature = "crs"))]
    let (initial_endpoint, initial_response, initial_permit) = upstream.into_parts();
    #[cfg(feature = "crs")]
    let mut endpoint_key = initial_endpoint.key;
    let mut upstream_permit = Some(initial_permit);
    let mut source = Some(initial_response.bytes_stream());
    let mut endpoint = initial_endpoint.name.to_string();
    let mut keepalive = context.state.keepalive.subscribe();
    let upstream_config = context.state.runtime_config_snapshot().upstream;
    let configured_read_timeout_ms = upstream_config.stream_read_timeout_ms;
    let configured_pool_idle_timeout_ms = upstream_config
        .pool
        .keep_alive_idle_ms
        .saturating_sub(2_000)
        .max(1)
        .min(upstream_config.pool.keep_alive_max_ms.max(1));
    let bridge_trace_id = context.trace_id.clone();
    let bridge_request_id = context.request_id.clone();
    let bridge_user_agent = context.user_agent.clone();
    let request_budget = context.lease.route().root.clone();
    let graceful_cancel = cfg!(feature = "crs") || context.lease.policy_active();
    let downstream_cancel = tokio_util::sync::CancellationToken::new();
    let bridge_cancel = downstream_cancel.clone();
    tracing::info!(
        event = "proxy.stream.started",
        trace_id = %context.trace_id,
        request_id = %context.request_id,
        provider_id = "kiro",
        user_agent = %context.user_agent,
        protocol = protocol.as_str(),
        account_id = %context.lease.account_id(),
        endpoint,
        model = %context.model,
        model_path = %context.model_path, model_steps = %context.model_path.log_steps(),
        upstream_total_timeout = "disabled",
        upstream_connect_timeout_ms = 15_000u64,
        upstream_stream_slot_wait_timeout_ms = upstream_config.stream_slot_wait_timeout_ms,
        upstream_stream_read_timeout_ms = configured_read_timeout_ms,
        upstream_pool_idle_timeout_ms = configured_pool_idle_timeout_ms,
        "client stream response started"
    );
    // The generator owns the whole multi-round operation. Pin it once before
    // moving it through the cancellation bridge and the two task-local scopes.
    let mut stream = Box::pin(async_stream::stream! {
        let mut buffer = BytesMut::new();
        let mut decoder = EventStreamDecoder;
        let mut decoded = DecodedResponse::default();
        let mut stop_filter = StopSequenceFilter::new(&context.stop_sequences);
        let mut accumulated_usage = crosslane_kiro::UsageInfo::default();
        let mut reported = crate::http::handlers::reported_usage::ReportedUsage::default();
        let mut claude = build_claude_state(&context);
        claude.apply_prompt_cache_plan(&prompt_cache_plan, dispatched_at);
        let mut cache_ledger = crate::http::prompt_cache::CacheLedger::default();
        let zero_fallback = context.zero_fallback;
        // Set when the current round's transport reached EOF and decoded cleanly.
        let mut upstream_eof_observed = false;
        let mut accumulated_searches = std::mem::take(&mut context.resumed_tool_searches);
        let mut accumulated_web_searches = std::mem::take(&mut context.resumed_web_searches);
        let mut data_started = false;
        let mut failed = None;
        let mut pending_initial = if matches!(protocol, StreamProtocol::Claude) {
            match claude_initial_events(
                &mut claude,
                context.compaction_summary.as_deref(),
                &context.resumed_server_events,
                &accumulated_searches,
                &accumulated_web_searches,
            ) {
                Ok(events) => events,
                Err(error) => {
                    failed = Some(web_search_replay_failure(
                        &context.trace_id,
                        &context.request_id,
                        &context.user_agent,
                        &error,
                    ));
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        let created = now_secs();
        let mut stream_failure = None::<StreamFailureDiagnostics>;
        // Cancellation must unwind through the accounting tail. Dropping this
        // generator would release its reservation without settling seen usage.
        macro_rules! active_transport {
            ($rounds:lifetime, $work:expr) => {{
                tokio::select! {
                    biased;
                    _ = downstream_cancel.cancelled() => {
                        failed = Some(CLIENT_CANCELLED_ERROR.to_owned());
                        stream_failure = None;
                        break $rounds;
                    }
                    result = $work => result,
                }
            }};
        }
        // Refreshes, summaries and server tools can own internal state or
        // usage finalizers. Finish work already started before honoring the
        // disconnect, then prevent every following generation request.
        macro_rules! settled_work {
            ($rounds:lifetime, $work:expr) => {{
                if downstream_cancel.is_cancelled() {
                    failed = Some(CLIENT_CANCELLED_ERROR.to_owned());
                    stream_failure = None;
                    break $rounds;
                }
                let result = $work.await;
                if downstream_cancel.is_cancelled() {
                    failed = Some(CLIENT_CANCELLED_ERROR.to_owned());
                    stream_failure = None;
                    break $rounds;
                }
                result
            }};
        }
        let mut upstream_metrics = UpstreamStreamMetrics::new();
        let mut upstream_access_token = context.upstream_access_token.clone();
        let mut pre_data_retries = 0;
        let mut attempted_accounts = HashSet::new();
        let mut fallback_model = None::<String>;
        let mut accumulated_text = String::new();
        let mut payload = context.payload.clone();
        payload.redaction_session = Some(redaction.clone());
        let tool_names = match protocol {
            StreamProtocol::Claude => ClientToolNames::claude(&context.web_tool_names),
            StreamProtocol::OpenAi => ClientToolNames::openai(&context.openai_tools),
        };
        let client_has_tools = payload.conversation_state.current_message.user_input_message
            .user_input_message_context.as_ref().is_some_and(|context| !context.tools.is_empty());
        // Server calls must be emitted before client tool calls in mixed
        // turns, so buffering is mandatory whenever a server tool is active.
        // A pending Claude prelude also forces buffering: a tool event is not
        // a successful semantic boundary until its complete JSON validates.
        let buffer_tool_calls = context.buffer_tool_calls
            || context.tool_search.is_some()
            || context.web_search_max_rounds > 0
            || !pending_initial.is_empty()
            || !client_has_tools;
        #[cfg(feature = "crs")]
        let mut buffer_tool_calls = buffer_tool_calls;
        let mut auto_round = 0;
        let mut search_round = 0u32;
        let mut empty_tool_result_retries = 0u8;
        #[cfg(feature = "crs")]
        let mut isolated_empty_attempt = false;
        #[cfg(not(feature = "crs"))]
        let isolated_empty_attempt = false;
        #[cfg(feature = "crs")]
        let mut diagnostic_round = 0u64;
        let mut tool_search_operations = context.tool_search_operations;
        let mut web_search_round = accumulated_web_searches
            .iter()
            .filter(|search| search.executed)
            .count() as u32;
        let mut progress: StreamProgress;
        let mut pending_terminal = None;
        'rounds: loop {
            progress = StreamProgress::default();
            let mut feedback = crate::transport::RoundFeedback::default();
            if context.lease.policy_active() {
                reported.begin_round(&endpoint);
            }
            #[cfg(feature = "crs")]
            if endpoint_key == crosslane_kiro::endpoint::EndpointKey::Runtime
                && payload.requires_native_tool_termination()
            {
                // Native refusal metadata may follow a tool stop event. A
                // client must not execute that call before its terminal state
                // is known, even if ordinary tool delta buffering is disabled.
                buffer_tool_calls = true;
            }
            if downstream_cancel.is_cancelled() {
                failed = Some(CLIENT_CANCELLED_ERROR.to_owned());
                stream_failure = None;
                break 'rounds;
            }
            #[cfg(feature = "crs")]
            let mut event_diagnostics = {
                diagnostic_round = diagnostic_round.saturating_add(1);
                super::super::crs::KiroEventDiagnostics::new(
                    &context.trace_id,
                    &context.request_id,
                    &endpoint,
                    true,
                    diagnostic_round,
                )
            };
            // A Kiro round following tool output is not semantically complete
            // until it contains visible text, another tool call, or a terminal
            // reason. Buffer reasoning-only attempts, but release the guard as
            // soon as valid text appears so successful turns remain streaming.
            let tool_result_round = current_message_has_tool_results(&payload);
            // Hold a compaction prelude until this attempt produces valid
            // output. Empty ordinary attempts can then retry without emitting
            // duplicate boundaries or assistant blocks.
            let mut guards_tool_result_round = true;
            let mut guarded_output = GuardedOutput::default();
            let mut claude_checkpoint = guards_tool_result_round.then(|| claude.clone());
            let mut pending_initial_checkpoint =
                guards_tool_result_round.then(|| pending_initial.clone());
            if let Some(message) = failed.as_deref() {
                yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, message, None)));
                break 'rounds;
            }
            let mut leak_filter = ToolLeakFilter::for_payload(context.enable_tool_leak_filter, &payload)
                .with_redaction(redaction.clone());
            #[cfg(feature = "crs")]
            leak_filter.set_native_claude_refusals(matches!(protocol, StreamProtocol::Claude));
            let mut upstream_tool_names = std::collections::HashMap::new();
            let mut thinking_filter = ThinkingContentFilter::for_payload(context.thinking_allowed && effective_thinking, &payload);
            let mut visible_restorer =
                super::super::visible_restore::VisibleTextRestorer::new(redaction.clone());
            loop {
                // The bridge can resume the generator after cancellation.
                // Stop before reading another chunk, without starving the
                // keepalive branch during a long run of metadata-only frames.
                if downstream_cancel.is_cancelled() {
                    failed = Some(CLIENT_CANCELLED_ERROR.to_owned());
                    stream_failure = None;
                    break 'rounds;
                }
                tokio::select! {
                    _ = downstream_cancel.cancelled() => {
                        failed = Some(CLIENT_CANCELLED_ERROR.to_owned());
                        stream_failure = None;
                        break 'rounds;
                    },
                    chunk = source.as_mut().expect("active upstream stream").next() => match chunk {
                        Some(Ok(chunk)) => {
                            upstream_metrics.observe_chunk(chunk.len());
                            buffer.extend_from_slice(&chunk);
                            loop {
                                if downstream_cancel.is_cancelled() {
                                    failed = Some(CLIENT_CANCELLED_ERROR.to_owned());
                                    stream_failure = None;
                                    break 'rounds;
                                }
                                match decoder.decode(&mut buffer) {
                                    Ok(Some(event)) => {
                                        upstream_metrics.observe_event();
                                        feedback.observe(&event, &context.lease);
                                        if context.lease.policy_active() {
                                            reported.observe(&event);
                                        }
                                        #[cfg(feature = "crs")]
                                        event_diagnostics.observe(&event);
                                        tracing::trace!(
                                            trace_id = %context.trace_id,
                                            request_id = %context.request_id,
                                            event = event_kind(&event),
                                            "upstream stream event decoded"
                                        );
                                        if let KiroEvent::Error { kind, message } = &event {
                                            stream_failure = Some(
                                                StreamFailureDiagnostics::from_upstream_event(
                                                    &upstream_metrics,
                                                    buffer.len(),
                                                    configured_read_timeout_ms,
                                                ),
                                            );
                                            failed = Some(format!("{kind}: {message}"));
                                            break;
                                        }
                                        if feedback.failed_terminal() {
                                            failed = Some(feedback.terminal_message().into());
                                            break;
                                        }
                                        #[cfg(not(feature = "crs"))]
                                        if feedback.refused() {
                                            failed = Some("upstream content filtered".to_owned());
                                            break;
                                        }
                                        let events = leak_filter
                                            .push(event)
                                            .into_iter()
                                            .flat_map(|event| thinking_filter.push(event))
                                            .flat_map(|event| visible_restorer.push(event))
                                            .collect::<Vec<_>>();
                                        for mut event in events {
                                            restore_tool_event_name(&mut event, &mut upstream_tool_names);
                                            let internal_search = event_is_tool_search(
                                                &event,
                                                context.tool_search.as_deref(),
                                            );
                                            let internal_web_search = event_is_web_search(
                                                &event,
                                                context.web_search_max_rounds,
                                            );
                                            if !internal_search && !internal_web_search && client_has_tools {
                                                if let Err(message) = tool_names.restore_event(&mut event, &ToolNameTrace {
                                                    trace_id: &context.trace_id,
                                                    request_id: &context.request_id,
                                                    path: &context.path,
                                                    streaming: true,
                                                }) {
                                                    failed = Some(message.to_owned());
                                                    break;
                                                }
                                            }
                                            if matches!(&event, KiroEvent::Reasoning { .. } | KiroEvent::TaggedSummary { .. } | KiroEvent::Citations { .. } | KiroEvent::ToolUse { .. }) {
                                                let pending = stop_filter.finish();
                                                if !pending.is_empty() {
                                                    let confirms_valid_text = !pending.trim().is_empty();
                                                    let visible = KiroEvent::AssistantResponse { content: pending };
                                                    let output = stream_event(
                                                        &protocol,
                                                        &mut claude,
                                                        &visible,
                                                        created,
                                                        &context.model,
                                                        context.thinking_output_format,
                                                        &context.openai_tools,
                                                    );
                                                    progress.stage(&visible, &output, false);
                                                    let output = prepend_pending_initial(
                                                        &mut pending_initial,
                                                        output,
                                                    );
                                                    let output = match guard_tool_result_output(
                                                        &context.trace_id,
                                                        &mut guards_tool_result_round, &mut guarded_output,
                                                        confirms_valid_text, output,
                                                    ) {
                                                        Ok(output) => output,
                                                        Err(message) => {
                                                            // Keep the last observed delta in failure usage accounting.
                                                            let _ = decoded.push(event);
                                                            failed = Some(message.to_owned());
                                                            stream_failure = None;
                                                            yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, message, None)));
                                                            break 'rounds;
                                                        }
                                                    };
                                                    let released = !output.is_empty();
                                                    data_started |= released;
                                                    for data in output {
                                                        yield Ok::<Bytes, Infallible>(Bytes::from(data));
                                                    }
                                                    progress.sent(&context.lease, released && !downstream_cancel.is_cancelled());
                                                }
                                            }
                                            let visible_event = client_visible_event(
                                                &event,
                                                &mut stop_filter,
                                            );
                                            if !internal_search && !internal_web_search {
                                                if let Some(visible_event) = visible_event.as_ref().filter(|event| {
                                                    !should_buffer_tool_event(
                                                        event,
                                                        buffer_tool_calls,
                                                        &context.openai_tools,
                                                    )
                                                }) {
                                                    // Unbuffered ordinary tool arguments are already
                                                    // client-visible output and must keep streaming.
                                                    let confirms_valid_output = matches!(visible_event, KiroEvent::AssistantResponse { content } if !content.trim().is_empty())
                                                        || (!tool_result_round && (matches!(visible_event, KiroEvent::Reasoning { content, .. } | KiroEvent::TaggedSummary { content } if !content.trim().is_empty())
                                                            || matches!(visible_event, KiroEvent::ToolUse { .. })));
                                                    let new_tool = matches!(visible_event, KiroEvent::ToolUse { id, .. } if !claude.tool_indices.contains_key(id));
                                                    let output = stream_event(
                                                        &protocol,
                                                        &mut claude,
                                                        visible_event,
                                                        created,
                                                        &context.model,
                                                        context.thinking_output_format,
                                                        &context.openai_tools,
                                                    );
                                                    progress.stage(visible_event, &output, new_tool);
                                                    let output = prepend_pending_initial(
                                                        &mut pending_initial,
                                                        output,
                                                    );
                                                    let output = match guard_tool_result_output(
                                                        &context.trace_id,
                                                        &mut guards_tool_result_round, &mut guarded_output,
                                                        confirms_valid_output, output,
                                                    ) {
                                                        Ok(output) => output,
                                                        Err(message) => {
                                                            // Keep the last observed delta in failure usage accounting.
                                                            let _ = decoded.push(event);
                                                            failed = Some(message.to_owned());
                                                            stream_failure = None;
                                                            yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, message, None)));
                                                            break 'rounds;
                                                        }
                                                    };
                                                    let released = !output.is_empty();
                                                    data_started |= released;
                                                    for data in output {
                                                        yield Ok::<Bytes, Infallible>(Bytes::from(data));
                                                    }
                                                    progress.sent(&context.lease, released && !downstream_cancel.is_cancelled());
                                                }
                                            }
                                            if let Err(error) = decoded.push(event) {
                                                failed = Some(error);
                                                break;
                                            }
                                            claude.observe_usage(&decoded, &mut pending_initial);
                                            if stop_filter.matched().is_some() {
                                                break;
                                            }
                                        }
                                        if failed.is_some() || stop_filter.matched().is_some() {
                                            break;
                                        }
                                    }
                                    Ok(None) => break,
                                    Err(error) => {
                                        stream_failure = Some(
                                            StreamFailureDiagnostics::from_event_stream(
                                                "event_stream_decode",
                                                &error,
                                                &upstream_metrics,
                                                buffer.len(),
                                                configured_read_timeout_ms,
                                            ),
                                        );
                                        failed = Some(error.to_string());
                                        break;
                                    }
                                }
                            }
                            if failed.is_some() || stop_filter.matched().is_some() { break; }
                        }
                        Some(Err(error)) => {
                            stream_failure = Some(StreamFailureDiagnostics::from_http_body(
                                &error,
                                &upstream_metrics,
                                buffer.len(),
                                configured_read_timeout_ms,
                            ));
                            failed = Some(error.to_string());
                            break;
                        }
                        None => {
                            upstream_eof_observed = true;
                            if let Err(error) = decoder.decode_eof(&mut buffer) {
                                upstream_eof_observed = false;
                                stream_failure = Some(
                                    StreamFailureDiagnostics::from_event_stream(
                                        "event_stream_eof",
                                        &error,
                                        &upstream_metrics,
                                        buffer.len(),
                                        configured_read_timeout_ms,
                                    ),
                                );
                                failed = Some(error.to_string());
                            }
                            break;
                        },
                    },
                    heartbeat = keepalive.recv() => {
                        if heartbeat.is_ok() {
                            // Response headers are already committed when this
                            // body is polled. A ping is transport-only, so it
                            // deliberately does not flip `data_started`; a
                            // slow upstream can still be retried before its
                            // first semantic event.
                            let ping = match protocol {
                                StreamProtocol::Claude => sse(&json!({"type":"ping"})),
                                StreamProtocol::OpenAi => ": keepalive\n\n".into(),
                            };
                            yield Ok::<Bytes, Infallible>(Bytes::from(ping));
                        }
                    }
                }
            }
            // End the previous transport before any token refresh, server tool,
            // retry, or continuation can acquire another streaming slot.
            drop(source.take());
            drop(upstream_permit.take());
            feedback.notify_if_unavailable(&context.state, &context.lease, &context.kiro_model).await;
            if stop_filter.matched().is_none() {
                let mut events = Vec::new();
                for event in leak_filter.finish() {
                    events.extend(thinking_filter.push(event));
                }
                events.extend(thinking_filter.finish());
                let mut events = events
                    .into_iter()
                    .flat_map(|event| visible_restorer.push(event))
                    .collect::<Vec<_>>();
                events.extend(visible_restorer.finish());
                for mut event in events {
                    restore_tool_event_name(&mut event, &mut upstream_tool_names);
                    let internal_search =
                        event_is_tool_search(&event, context.tool_search.as_deref());
                    let internal_web_search =
                        event_is_web_search(&event, context.web_search_max_rounds);
                    if !internal_search && !internal_web_search && client_has_tools {
                        if let Err(message) = tool_names.restore_event(&mut event, &ToolNameTrace {
                            trace_id: &context.trace_id,
                            request_id: &context.request_id,
                            path: &context.path,
                            streaming: true,
                        }) {
                            failed = Some(message.to_owned());
                            break;
                        }
                    }
                    if matches!(
                        &event,
                        KiroEvent::Reasoning { .. }
                            | KiroEvent::TaggedSummary { .. }
                            | KiroEvent::Citations { .. }
                            | KiroEvent::ToolUse { .. }
                    ) {
                        let pending = stop_filter.finish();
                        if !pending.is_empty() {
                            let confirms_valid_text = !pending.trim().is_empty();
                            let visible = KiroEvent::AssistantResponse { content: pending };
                            let output = stream_event(
                                &protocol,
                                &mut claude,
                                &visible,
                                created,
                                &context.model,
                                context.thinking_output_format,
                                &context.openai_tools,
                            );
                            progress.stage(&visible, &output, false);
                            let output = prepend_pending_initial(&mut pending_initial, output);
                            let output = match guard_tool_result_output(
                                &context.trace_id,
                                &mut guards_tool_result_round, &mut guarded_output,
                                confirms_valid_text, output,
                            ) {
                                Ok(output) => output,
                                Err(message) => {
                                    // Keep the last observed delta in failure usage accounting.
                                    let _ = decoded.push(event);
                                    failed = Some(message.to_owned());
                                    stream_failure = None;
                                    yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, message, None)));
                                    break 'rounds;
                                }
                            };
                            let released = !output.is_empty();
                            data_started |= released;
                            for data in output {
                                yield Ok::<Bytes, Infallible>(Bytes::from(data));
                            }
                            progress.sent(&context.lease, released && !downstream_cancel.is_cancelled());
                        }
                    }
                    let visible_event = client_visible_event(&event, &mut stop_filter);
                    if !internal_search && !internal_web_search {
                        if let Some(visible_event) = visible_event.as_ref().filter(|event| {
                            !should_buffer_tool_event(
                                event,
                                buffer_tool_calls,
                                &context.openai_tools,
                            )
                        }) {
                            let confirms_valid_output = matches!(visible_event, KiroEvent::AssistantResponse { content } if !content.trim().is_empty())
                                || (!tool_result_round && (matches!(visible_event, KiroEvent::Reasoning { content, .. } | KiroEvent::TaggedSummary { content } if !content.trim().is_empty())
                                    || matches!(visible_event, KiroEvent::ToolUse { .. })));
                            let new_tool = matches!(visible_event, KiroEvent::ToolUse { id, .. } if !claude.tool_indices.contains_key(id));
                            let output = stream_event(
                                &protocol,
                                &mut claude,
                                visible_event,
                                created,
                                &context.model,
                                context.thinking_output_format,
                                &context.openai_tools,
                            );
                            progress.stage(visible_event, &output, new_tool);
                            let output = prepend_pending_initial(&mut pending_initial, output);
                            let output = match guard_tool_result_output(
                                &context.trace_id,
                                &mut guards_tool_result_round, &mut guarded_output,
                                confirms_valid_output, output,
                            ) {
                                Ok(output) => output,
                                Err(message) => {
                                    // Keep the last observed delta in failure usage accounting.
                                    let _ = decoded.push(event);
                                    failed = Some(message.to_owned());
                                    stream_failure = None;
                                    yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, message, None)));
                                    break 'rounds;
                                }
                            };
                            let released = !output.is_empty();
                            data_started |= released;
                            for data in output {
                                yield Ok::<Bytes, Infallible>(Bytes::from(data));
                            }
                            progress.sent(&context.lease, released && !downstream_cancel.is_cancelled());
                        }
                    }
                    if let Err(error) = decoded.push(event) {
                        failed = Some(error);
                        break;
                    }
                    claude.observe_usage(&decoded, &mut pending_initial);
                    if stop_filter.matched().is_some() {
                        break;
                    }
                }
            }
            // Buffered tool calls have not produced client-visible data yet.
            // Finalize them before committing the pending message/compaction
            // prelude so malformed tool JSON can still use the pre-data retry
            // path and cannot publish a failed compaction boundary.
            if failed.is_none() && stop_filter.matched().is_none() {
                if let Err(error) = decoded.finalize_tool_inputs() {
                    failed = Some(match tool_names.validate_decoded(&decoded, &ToolNameTrace {
                        trace_id: &context.trace_id,
                        request_id: &context.request_id,
                        path: &context.path,
                        streaming: true,
                    }) {
                        Ok(()) => error,
                        Err(message) => message.to_owned(),
                    });
                }
            }
            if failed.is_some() {
                #[cfg(feature = "crs")]
                event_diagnostics.log_summary(Some(&decoded), "failed");
                // Once semantic output has been emitted, neither replay the
                // attempt nor restore the pre-output protocol state.
                if !data_started {
                    if let Some(checkpoint) = claude_checkpoint.take() {
                        claude = checkpoint;
                    }
                    if let Some(checkpoint) = pending_initial_checkpoint.take() {
                        pending_initial = checkpoint;
                    }
                }
                let failure_text = failed.as_deref().unwrap_or_default().to_string();
                let failed_account_id = context.lease.account_id();
                let failure_details =
                    classify_stream_failure(&failure_text, stream_failure.as_ref());
                let protected = context.lease.protected();
                // The source and slot were dropped above. Release this
                // account before any auth refresh, backoff or account switch.
                // The lease keeps the old usage and logging identity.
                if failure_details.scope == StreamFailureScope::Proxy {
                    context.lease.finish(crosslane_pool::LeaseOutcome::Local);
                } else {
                    feedback.error(&context.lease, &crosslane_kiro::KiroError {
                        status: failure_details.upstream_status,
                        endpoint: if failure_details.scope == StreamFailureScope::Endpoint {
                            "transport"
                        } else {
                            "event-stream"
                        }.into(),
                        message: failure_text.clone(),
                    });
                }
                let is_auth = failure_details.is_auth_error();
                let is_quota = failure_details.is_quota_error();
                let is_throttle = failure_details.is_throttle_error();
                if crate::alerts::model_unavailable(&failure_text) && context.lease.current_grant().await {
                    context.state.model_alerts.unavailable("kiro", &failed_account_id, &context.kiro_model);
                }
                let is_model_unavailable = failure_details.is_model_unavailable();
                let is_model_capacity_error = is_throttle || is_model_unavailable;
                let is_request_rejection = failure_details.is_request_rejection();
                if is_model_capacity_error {
                    context.state.record_stream_overload();
                }
                let failure_diagnostics = stream_failure.clone().unwrap_or_default();
                let stream_failure_kind = if failure_diagnostics.kind.is_empty() {
                    "none"
                } else {
                    failure_diagnostics.kind
                };
                let transport_error_class = if failure_diagnostics.transport_class.is_empty() {
                    "none"
                } else {
                    failure_diagnostics.transport_class
                };
                tracing::warn!(
                    trace_id = %context.trace_id,
                    request_id = %context.request_id,
                    user_agent = %context.user_agent,
                    account_id = %failed_account_id,
                    endpoint,
                    model_path = %context.model_path, model_steps = %context.model_path.log_steps(),
                    data_started,
                    auth_error = is_auth,
                    quota_error = is_quota,
                    throttle_error = is_throttle,
                    model_unavailable = is_model_unavailable,
                    request_rejection = is_request_rejection,
                    error_code = failure_details.error_code,
                    error_stage = failure_details.error_stage,
                    failure_scope = failure_details.scope.as_str(),
                    account_error = failure_details.account_error(),
                    stream_failure_kind,
                    transport_error_class,
                    transport_timeout = failure_diagnostics.transport_timeout,
                    transport_decode = failure_diagnostics.transport_decode,
                    transport_body = failure_diagnostics.transport_body,
                    transport_connect = failure_diagnostics.transport_connect,
                    transport_error_chain = %failure_diagnostics.source_chain,
                    upstream_stream_elapsed_ms = failure_diagnostics.stream_elapsed_ms,
                    upstream_idle_ms = failure_diagnostics.upstream_idle_ms,
                    upstream_chunk_seen = failure_diagnostics.chunk_seen,
                    upstream_chunks = failure_diagnostics.chunks,
                    upstream_bytes = failure_diagnostics.bytes,
                    upstream_events = failure_diagnostics.events,
                    upstream_buffered_bytes = failure_diagnostics.buffered_bytes,
                    configured_stream_read_timeout_ms = failure_diagnostics.configured_read_timeout_ms,
                    error = %crosslane_translate::sanitize_error_message(&failure_text),
                    "upstream stream failed"
                );
                let config = context.state.config.current();
                // This budget includes same-account auth/model retries. Pool
                // size only bounds candidate switches; it cannot add retries.
                let retry_limit = if protected {
                    config.upstream.max_retries.min(1)
                } else {
                    config.upstream.max_retries
                };
                let retry_after = crosslane_kiro::client::retry_after_millis(&failure_text).unwrap_or_default();
                // A tagged account can use legacy retry limits. Confirmed
                // work or usage still belongs to this attempt and precludes
                // replay under a second account.
                let explicit_rejection = if protected {
                    !context.lease.transferred()
                        && !reported.has_usage() && feedback.rejected_before_output()
                        && auto_round == 0 && search_round == 0 && web_search_round == 0 && !tool_result_round
                        && (is_auth || is_quota || is_model_capacity_error)
                } else {
                    !feedback.failed_terminal()
                        && !reported.has_usage() && !feedback.upstream_work()
                };
                let may_switch = explicit_rejection && !isolated_empty_attempt
                    && (!is_quota || config.pool.auto_switch_on_quota_exhausted)
                    && !is_request_rejection
                    && failure_details.scope != StreamFailureScope::Proxy
                    && failure_details.error_code != TOOL_NAME_MISMATCH_CODE;
                let mut account_health_handled = protected && feedback.refused();
                if !data_started && pre_data_retries < retry_limit && may_switch && is_auth
                    && (!protected || retry_after == 0) {
                    // Protected calls quarantine the rejected token. Do not
                    // ban a newer credential installed by another refresh.
                    let mut disable_account = !protected;
                    let refresh = settled_work!('rounds, context.state
                        .refresh_rejected_token(&context.lease, &upstream_access_token));
                    if refresh.is_err() {
                        // The local deadline says nothing about credentials.
                        disable_account = false;
                        account_health_handled = true;
                    }
                    if matches!(refresh, Ok(Ok(_)))
                    {
                        tracing::info!(
                            trace_id = %context.trace_id,
                            request_id = %context.request_id,
                            account_id = %failed_account_id,
                            "stream account token refreshed"
                        );
                        let account = context.lease.account().await;
                        payload.profile_arn.clone_from(&account.profile_arn);
                        pre_data_retries += 1;
                        let next_snapshot = context.state.prompt_cache.snapshot(&account.id, &context.service_id, context.api_key_id.as_deref());
                        match active_transport!('rounds, context.state.retry_leased(&context.lease, &account, &payload)) {
                            Ok(retry) => {
                                prompt_cache_plan = context.state.prompt_cache.plan_accepted(&account.id, &context.kiro_model, context.prompt_cache.as_ref(), &next_snapshot, &retry, &payload);
                                claude.apply_prompt_cache_plan(&prompt_cache_plan, retry.dispatched_at());
                                context.cache_snapshot = next_snapshot;
                                upstream_eof_observed = false;
                                upstream_access_token = account.credentials.access_token.clone();
                                effective_thinking = retry.thinking_enabled();
                                redaction = retry.redaction_session().clone();
                                payload.redaction_session = Some(redaction.clone());
                                dispatched_at = retry.dispatched_at();
                                #[cfg(feature = "crs")]
                                let (next_endpoint, next_response, next_permit, next_frozen_payload) =
                                    retry.into_parts_with_payload();
                                #[cfg(not(feature = "crs"))]
                                let (next_endpoint, next_response, next_permit) = retry.into_parts();
                                #[cfg(feature = "crs")]
                                {
                                    endpoint_key = next_endpoint.key;
                                    frozen_payload = next_frozen_payload;
                                    isolated_empty_attempt = false;
                                }
                                endpoint = next_endpoint.name.to_string();
                                source = Some(next_response.bytes_stream());
                                upstream_metrics.reset();
                                stream_failure = None;
                                upstream_permit = Some(next_permit);
                                buffer.clear();
                                decoder = EventStreamDecoder;
                                decoded = DecodedResponse::default();
                                stop_filter = StopSequenceFilter::new(&context.stop_sequences);
                                failed = None;
                                tracing::info!(
                                    trace_id = %context.trace_id,
                                    request_id = %context.request_id,
                                    account_id = %failed_account_id,
                                    endpoint,
                                    retry = pre_data_retries,
                                    "retrying stream after token refresh"
                                );
                                continue 'rounds;
                            }
                            Err(error) => {
                                disable_account = !protected && error.is_auth();
                                account_health_handled |= protected && !disable_account;
                                stream_failure = None;
                                failed = Some(error.to_string());
                            }
                        }
                    }
                    if disable_account && context.state.pool().mark_lease_banned(&context.lease).await {
                        account_health_handled = true;
                        let account_name = if let Some(runtime) =
                            context.state.pool().get(&failed_account_id).await
                        {
                            runtime.account.read().await.display_name().to_owned()
                        } else {
                            failed_account_id.clone()
                        };
                        crate::alerts::emit_token_refresh_failure(
                            &context.state,
                            &failed_account_id,
                            &account_name,
                            "刷新后流式请求的上游认证仍然失败",
                        );
                    }
                }

                if !data_started
                    && !protected
                    && pre_data_retries < retry_limit
                    && may_switch
                    && is_model_capacity_error
                    && context.allow_model_fallback
                    && !context.lease.route().exact_model
                    && config.features.enable_model_fallback
                    && fallback_model.is_none()
                {
                    let account = context.lease.account().await;
                    if let Some(resolved) = super::super::handlers::find_model_fallback(
                        &context.state, &account, &context.kiro_model, &context.allowed_models,
                    ).await {
                        let mut candidate_payload = payload.clone();
                        let fallback_input_tokens = match settled_work!('rounds, super::super::handlers::truncate_context_if_requested(
                            &context.state, &mut candidate_payload, context.input_tokens, context.compact, &resolved,
                        )) {
                            Ok(tokens) => tokens,
                            Err(error) => {
                                failed = Some(error.clone());
                                yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &error, None)));
                                break 'rounds;
                            }
                        };
                        let fits_context = super::super::handlers::check_context_limit(
                            &context.state,
                            fallback_input_tokens,
                            context.compact,
                            &resolved,
                        )
                        .is_ok();
                        if !fits_context {
                            tracing::warn!(
                                trace_id = %context.trace_id,
                                request_id = %context.request_id,
                                user_agent = %context.user_agent,
                                fallback_model = %resolved,
                                input_tokens = context.input_tokens,
                                "skipping stream model fallback because its context window is too small"
                            );
                        }
                        if fits_context {
                            super::super::handlers::set_payload_model(&mut candidate_payload, &resolved);
                            let candidate_profile = context.state.prompt_cache.retry_profile(&context.state.tokenizer, context.prompt_cache.as_ref(), &candidate_payload).await;
                            pre_data_retries += 1;
                            let next_snapshot = context.state.prompt_cache.snapshot(&account.id, &context.service_id, context.api_key_id.as_deref());
                            // Record the dispatch decision even if the retry itself fails.
                            // Billing and response attribution stay on the accepted round.
                            let trigger = if is_model_unavailable { "model_unavailable" } else { "capacity" };
                            context.model_path.push(&resolved, "stream_fallback", None, Some(trigger));
                            tracing::info!(
                                event = "upstream.stream.model_fallback",
                                trace_id = %context.trace_id, request_id = %context.request_id,
                                model_path = %context.model_path, model_steps = %context.model_path.log_steps(),
                                "retrying stream with a fallback model"
                            );
                            match active_transport!('rounds, context.state.retry_leased(&context.lease, &account, &candidate_payload)) {
                                Ok(retry) => {
                                    context.input_tokens = fallback_input_tokens;
                                    fallback_model = Some(resolved.clone());
                                    context.mapped_model.clone_from(&resolved);
                                    context.kiro_model.clone_from(&resolved);
                                    context.prompt_cache = candidate_profile;
                                    payload = candidate_payload;
                                    prompt_cache_plan = context.state.prompt_cache.plan_accepted(&account.id, &context.kiro_model, context.prompt_cache.as_ref(), &next_snapshot, &retry, &payload);
                                    claude.apply_prompt_cache_plan(&prompt_cache_plan, retry.dispatched_at());
                                    context.cache_snapshot = next_snapshot;
                                    upstream_eof_observed = false;
                                    upstream_access_token =
                                        account.credentials.access_token.clone();
                                    effective_thinking = retry.thinking_enabled();
                                    redaction = retry.redaction_session().clone();
                                    payload.redaction_session = Some(redaction.clone());
                                    dispatched_at = retry.dispatched_at();
                                    #[cfg(feature = "crs")]
                                    let (next_endpoint, next_response, next_permit, next_frozen_payload) =
                                        retry.into_parts_with_payload();
                                    #[cfg(not(feature = "crs"))]
                                    let (next_endpoint, next_response, next_permit) = retry.into_parts();
                                    #[cfg(feature = "crs")]
                                    {
                                        endpoint_key = next_endpoint.key;
                                        frozen_payload = next_frozen_payload;
                                        isolated_empty_attempt = false;
                                    }
                                    endpoint = next_endpoint.name.to_string();
                                    source = Some(next_response.bytes_stream());
                                    upstream_metrics.reset();
                                    stream_failure = None;
                                    upstream_permit = Some(next_permit);
                                    buffer.clear();
                                    decoder = EventStreamDecoder;
                                    decoded = DecodedResponse::default();
                                    stop_filter =
                                        StopSequenceFilter::new(&context.stop_sequences);
                                    failed = None;
                                    continue 'rounds;
                                }
                                Err(error) => {
                                    stream_failure = None;
                                    failed = Some(error.to_string());
                                }
                            }
                        }
                    }
                }

                // Token refresh and model fallback dispatches can replace the
                // original stream failure. Reclassify the active error before
                // mutating health or deciding whether another account may run.
                let active_failure_text = failed.as_deref().unwrap_or_default();
                let failure_details =
                    classify_stream_failure(active_failure_text, stream_failure.as_ref());
                let is_quota = failure_details.is_quota_error();
                let is_request_rejection = failure_details.is_request_rejection();
                let may_switch = !isolated_empty_attempt
                    && explicit_rejection
                    && (!protected || (is_quota || failure_details.is_auth_error()
                            || failure_details.is_model_unavailable()
                            || failure_details.is_throttle_error()))
                    && (!is_quota || config.pool.auto_switch_on_quota_exhausted)
                    && !is_request_rejection
                    && failure_details.scope != StreamFailureScope::Proxy
                    && failure_details.error_code != TOOL_NAME_MISMATCH_CODE;
                if !account_health_handled {
                    record_account_scoped_stream_failure(
                        &context.state,
                        &context.trace_id,
                        &context.request_id,
                        &context.user_agent,
                        &context.lease,
                        failure_details,
                    )
                    .await;
                }
                attempted_accounts.insert(failed_account_id.clone());
                if !data_started && pre_data_retries < retry_limit && may_switch {
                    let exponent = pre_data_retries.min(5);
                    let delay_ms = 200u64.saturating_mul(1u64 << exponent).min(5_000);
                    if protected {
                        // Spend backoff before taking another account, with
                        // the same wall-time allowance as every local wait.
                        let jitter = rand::random::<u64>() % (1 + delay_ms / 4);
                        let delay = std::time::Duration::from_millis((delay_ms + jitter).max(retry_after));
                        let root = &context.lease.route().root;
                        if root.remaining().is_some_and(|left| left <= delay)
                            || active_transport!('rounds, root.run_wait(tokio::time::sleep(delay))).is_err()
                        {
                            if let Some(message) = failed.as_deref() {
                                yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, message, stream_failure.as_ref())));
                            }
                            break 'rounds;
                        }
                    }
                    // Keep the accepted round's attribution until a candidate
                    // response is accepted. A disconnect during selection or
                    // backoff still belongs to the previous account/model.
                    let (mut candidate_mapped_model, mut candidate_kiro_model,
                        mut candidate_input_tokens, mut candidate_payload) = (
                        context.mapped_model.clone(), context.kiro_model.clone(),
                        context.input_tokens, payload.clone(),
                    );
                    let (mapped_model, kiro_model, input_tokens, retry_payload) = (
                        &mut candidate_mapped_model, &mut candidate_kiro_model,
                        &mut candidate_input_tokens, &mut candidate_payload,
                    );
                    let (new_lease, account, retry_rule, used_default) = loop {
                        let mut retry_rule = None;
                        let mut used_default = false;
                        let pool = context.state.pool();
                        let candidate_ids = pool
                            .matching_account_ids(|account| {
                                context.account_ids.contains(&account.id)
                                    && !attempted_accounts.contains(&account.id)
                            })
                            .await;
                        if candidate_ids.is_empty() {
                            if let Some(message) = failed.as_deref() {
                                yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, message, stream_failure.as_ref())));
                            }
                            break 'rounds;
                        }
                        let mut route = context.lease.route().clone();
                        route.retry = true;
                        let new_lease = match active_transport!('rounds, pool
                            .acquire_routed(
                                kiro_model,
                                context.estimated_credits,
                                &context.account_ids,
                                &attempted_accounts,
                                &route,
                            ))
                        {
                            Ok(lease) => lease,
                            Err(error) => {
                                if context
                                    .state
                                    .pool()
                                    .all_matching_credit_exhausted_scoped(
                                        kiro_model,
                                        &context.account_ids,
                                    )
                                    .await
                                {
                                    crate::alerts::sync_service_quota(&context.state).await;
                                }
                                stream_failure = None;
                                failed = Some(error.to_string());
                                yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &error.to_string(), None)));
                                break 'rounds;
                            }
                        };
                        let account = new_lease.account().await;
                        let mut incompatible = false;
                        let catalog_bound = route.exact_catalog_match(kiro_model);
                        if protected || catalog_bound || new_lease.protected() {
                            // Catalog-bound tagged leases also retain their
                            // selected model. Only its spelling can differ on
                            // another tagged account. Never re-run a credit
                            // rule or fall back after the first accepted send.
                            let same_model = new_lease.model().eq_ignore_ascii_case(&context.kiro_model)
                                || (!protected && catalog_bound
                                    && crosslane_core::model_policy::model_key(new_lease.model())
                                        == crosslane_core::model_policy::model_key(&context.kiro_model));
                            incompatible = new_lease.protected() != protected
                                || new_lease.group() != context.lease.group()
                                || !same_model
                                || config.is_model_disabled(new_lease.model())
                                || !super::super::handlers::model_is_allowed(
                                    &context.allowed_models, "kiro", new_lease.model());
                            if !incompatible && new_lease.model() != kiro_model {
                                new_lease.model().clone_into(kiro_model);
                                super::super::handlers::set_payload_model(retry_payload, kiro_model);
                            }
                        } else if let Some(runtime) = context.state.pool().get(&account.id).await {
                            let remaining = account.usage.as_ref().and_then(|usage| {
                                crosslane_pool::remaining_credit_percent(usage, &config.pool)
                            });
                            (*mapped_model, retry_rule) = retry_mapped_model(
                                context.lock_model_mapping,
                                mapped_model,
                                &context.original_model,
                                fallback_model.as_deref(),
                                &config,
                                &context.service_id,
                                context.api_key_id.as_deref(),
                                remaining,
                            );
                            if let Some((resolved, defaulted)) = super::super::handlers::resolve_stream_retry_model(
                                &config, &runtime, &account, mapped_model,
                            ).await {
                                *kiro_model = resolved;
                                used_default = defaulted;
                            } else {
                                incompatible = true;
                            }
                            if !incompatible
                                && (config.is_model_disabled(mapped_model)
                                    || config.is_model_disabled(kiro_model)
                                    || (used_default && config.is_model_disabled(&config.features.default_model_id))
                                    || !super::super::handlers::model_is_allowed(
                                        &context.allowed_models, "kiro", kiro_model,
                                    ))
                            {
                                incompatible = true;
                                tracing::warn!(
                                    trace_id = %context.trace_id,
                                    request_id = %context.request_id,
                                    user_agent = %context.user_agent,
                                    account_id = %account.id,
                                    resolved_model = %kiro_model,
                                    "skipping stream retry account because the model is disabled or unauthorized"
                                );
                            }
                            let retry_input_tokens = if incompatible {
                                *input_tokens
                            } else {
                                // Update the wire request for every authorized choice,
                                // including IDs not in the static catalog.
                                super::super::handlers::set_payload_model(retry_payload, kiro_model);
                                match settled_work!('rounds, super::super::handlers::truncate_context_if_requested(
                                    &context.state, retry_payload, *input_tokens, context.compact, kiro_model,
                                )) {
                                    Ok(tokens) => tokens,
                                    Err(error) => {
                                        failed = Some(error.clone());
                                        yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &error, None)));
                                        break 'rounds;
                                    }
                                }
                            };
                            if !incompatible
                                && super::super::handlers::check_context_limit(
                                    &context.state,
                                    retry_input_tokens,
                                    context.compact,
                                    kiro_model,
                                )
                                .is_err()
                            {
                                incompatible = true;
                                tracing::warn!(
                                    trace_id = %context.trace_id,
                                    request_id = %context.request_id,
                                    user_agent = %context.user_agent,
                                    account_id = %account.id,
                                    resolved_model = %kiro_model,
                                    input_tokens = *input_tokens,
                                    "skipping stream retry account because resolved model context is too small"
                                );
                            }
                            if !incompatible {
                                *input_tokens = retry_input_tokens;
                            }
                        } else {
                            incompatible = true;
                        }
                        if incompatible {
                            attempted_accounts.insert(account.id);
                            drop(new_lease);
                            // A rejected candidate may have changed the version or
                            // truncated history. Reconsider the accepted round only.
                            mapped_model.clone_from(&context.mapped_model);
                            kiro_model.clone_from(&context.kiro_model);
                            retry_payload.clone_from(&payload);
                            continue;
                        }
                        break (new_lease, account, retry_rule, used_default);
                    };
                    let next_input_tokens = *input_tokens;
                    let next_cache_model = &candidate_kiro_model;
                    tracing::info!(
                        trace_id = %context.trace_id,
                        request_id = %context.request_id,
                        previous_account_id = %failed_account_id,
                        account_id = %account.id,
                        retry = pre_data_retries + 1,
                        "switching stream to another account"
                    );
                    retry_payload.profile_arn.clone_from(&account.profile_arn);
                    if !protected {
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    }
                    pre_data_retries += 1;
                    let next_profile = context.state.prompt_cache.retry_profile(&context.state.tokenizer, context.prompt_cache.as_ref(), retry_payload).await;
                    let next_snapshot = context.state.prompt_cache.snapshot_profile(&account.id, next_profile.as_ref());
                    let next_domain_payload = retry_payload.clone();
                    // Only the eligible candidate reaches dispatch. Keep the path even
                    // when the upstream rejects it before returning a stream.
                    if context.mapped_model != candidate_mapped_model {
                        context.model_path.push(&candidate_mapped_model, "account_retry", retry_rule.as_deref(), Some(failure_details.error_code));
                    }
                    if used_default {
                        context.model_path.push(&config.features.default_model_id, "default_model", None, Some("model_unavailable"));
                    }
                    context.model_path.resolve_with_trigger(&candidate_kiro_model, Some("account_retry"));
                    match active_transport!('rounds, context.state.generate_leased(&new_lease, &account, retry_payload)) {
                        Ok(retry) => {
                            let next_prompt_cache_plan = context.state.prompt_cache.plan_accepted(
                                &account.id, next_cache_model, next_profile.as_ref(), &next_snapshot, &retry, &next_domain_payload,
                            );
                            let mut next_claude = build_claude_state(&context);
                            next_claude.input_tokens = next_input_tokens;
                            next_claude.apply_prompt_cache_plan(&next_prompt_cache_plan, retry.dispatched_at());
                            let next_pending_initial = if matches!(protocol, StreamProtocol::Claude) {
                                match claude_initial_events(
                                    &mut next_claude,
                                    context.compaction_summary.as_deref(),
                                    &context.resumed_server_events,
                                    &accumulated_searches,
                                    &accumulated_web_searches,
                                ) {
                                    Ok(events) => events,
                                    Err(error) => {
                                        let message = web_search_replay_failure(
                                            &context.trace_id,
                                            &context.request_id,
                                            &context.user_agent,
                                            &error,
                                        );
                                        failed = Some(message.clone());
                                        yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &message, None)));
                                        break 'rounds;
                                    }
                                }
                            } else {
                                Vec::new()
                            };
                            context.lease = new_lease;
                            context.cache_snapshot = next_snapshot;
                            context.prompt_cache = next_profile;
                            prompt_cache_plan = next_prompt_cache_plan;
                            claude = next_claude;
                            pending_initial = next_pending_initial;
                            upstream_eof_observed = false;
                            {
                                if context.mapped_model != candidate_mapped_model {
                                    context.model_mapping_rule = retry_rule;
                                }
                                context.mapped_model = candidate_mapped_model;
                                context.kiro_model = candidate_kiro_model;
                                context.input_tokens = candidate_input_tokens;
                                payload = candidate_payload;
                            }
                            upstream_access_token = account.credentials.access_token.clone();
                            effective_thinking = retry.thinking_enabled();
                            redaction = retry.redaction_session().clone();
                            payload.redaction_session = Some(redaction.clone());
                            dispatched_at = retry.dispatched_at();
                            #[cfg(feature = "crs")]
                            let (next_endpoint, next_response, next_permit, next_frozen_payload) =
                                retry.into_parts_with_payload();
                            #[cfg(not(feature = "crs"))]
                            let (next_endpoint, next_response, next_permit) = retry.into_parts();
                            #[cfg(feature = "crs")]
                            {
                                endpoint_key = next_endpoint.key;
                                frozen_payload = next_frozen_payload;
                                isolated_empty_attempt = false;
                            }
                            endpoint = next_endpoint.name.to_string();
                            source = Some(next_response.bytes_stream());
                            upstream_metrics.reset();
                            stream_failure = None;
                            upstream_permit = Some(next_permit);
                            buffer.clear();
                            decoder = EventStreamDecoder;
                            decoded = DecodedResponse::default();
                            stop_filter = StopSequenceFilter::new(&context.stop_sequences);
                            failed = None;
                            continue 'rounds;
                        }
                        Err(error) => {
                            let message = error.to_string();
                            stream_failure = None;
                            record_account_scoped_stream_failure(
                                &context.state,
                                &context.trace_id,
                                &context.request_id,
                                &context.user_agent,
                                &new_lease,
                                classify_stream_failure(&message, None),
                            )
                            .await;
                            failed = Some(message);
                        }
                    }
                }
                if let Some(message) = failed.as_deref() {
                    yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, message, stream_failure.as_ref())));
                }
                break 'rounds;
            }
            let upstream_work = feedback.upstream_work();
            let complete = upstream_eof_observed && !feedback.refused()
                && decoded.stop_reason.as_deref() != Some("refusal")
                && (!decoded.text.trim().is_empty() || !decoded.tools.is_empty());
            if downstream_cancel.is_cancelled() {
                context.lease.finish(crosslane_pool::LeaseOutcome::Cancelled);
            } else if context.lease.protected() && complete && !progress.answered
                && stop_filter.matched().is_none()
            {
                let internal_tool = decoded.tools.values().any(|tool| {
                    (context.web_search_max_rounds > 0 && tool.name == "web_search")
                        || context.tool_search.as_ref().is_some_and(|catalog| catalog.is_search_tool(&tool.name))
                        || (!client_has_tools && auto_round < context.auto_continue_rounds)
                });
                if internal_tool {
                    // Release before the next operation. A private tool call
                    // alone does not demonstrate an answer to the user.
                    feedback.finish_internal_tool(&context.lease);
                } else {
                    // A short answer can be entirely withheld as a possible
                    // stop prefix. Client tools can also wait for validated
                    // JSON. These final rounds have no more upstream work.
                    pending_terminal = Some(feedback);
                }
            } else {
                feedback.finish(&context.lease, complete && progress.answered);
            }
            pre_data_retries = 0;
            if !pending_initial.is_empty() {
                let output = std::mem::take(&mut pending_initial);
                if guards_tool_result_round {
                    if let Err(message) = guard_tool_result_output(
                        &context.trace_id, &mut guards_tool_result_round, &mut guarded_output, false, output,
                    ) {
                        failed = Some(message.to_owned());
                        stream_failure = None;
                        yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, message, None)));
                        break 'rounds;
                    }
                } else {
                    data_started = true;
                    for data in output {
                        yield Ok::<Bytes, Infallible>(Bytes::from(data));
                    }
                }
            }
            decoded.log_context_usage(&context.trace_id, context.input_tokens);
            #[cfg(feature = "crs")]
            super::super::usage::observe_context_pressure(
                &context.state, &context.lease.account_id(), &payload, &decoded, context.input_tokens,
            );
            if zero_fallback {
                decoded.normalize_kiro_zeros();
            }
            super::super::usage::fill_missing_usage_with_input(&context.state, &mut decoded, &payload, cache_ledger.input_estimate(&prompt_cache_plan)).await;
            cache_ledger.settle_round(&prompt_cache_plan, Some(dispatched_at), &mut decoded);
            if !upstream_eof_observed {
                // A stop sequence left the body unread: account, never publish.
                cache_ledger.cancel_publication(crate::http::prompt_cache::SkipReason::NotEof);
            }
            upstream_eof_observed = false;
            if stop_filter.matched().is_some() {
                for data in std::mem::take(&mut guarded_output) {
                    yield Ok::<Bytes, Infallible>(Bytes::from(data));
                }
                break 'rounds;
            }
            #[cfg(feature = "crs")]
            if decoded.stop_reason.as_deref() == Some("refusal") {
                event_diagnostics.log_summary(Some(&decoded), "refusal");
                for data in std::mem::take(&mut guarded_output) {
                    yield Ok::<Bytes, Infallible>(Bytes::from(data));
                }
                break 'rounds;
            }
            let output_exhausted = context.max_tokens.is_some_and(|maximum| {
                accumulated_usage
                    .output_tokens
                    .saturating_add(decoded.usage.output_tokens)
                    >= u64::from(maximum)
            });
            let mut empty_disposition = empty_tool_result_disposition(
                &payload,
                &decoded,
                output_exhausted,
                empty_tool_result_retries,
            );
            if (context.lease.transferred() || upstream_work) && matches!(empty_disposition, EmptyToolResultDisposition::Retry) {
                empty_disposition = EmptyToolResultDisposition::Fail;
            }
            #[cfg(feature = "crs")]
            event_diagnostics.log_summary(
                Some(&decoded),
                match empty_disposition {
                    EmptyToolResultDisposition::Accept => "complete",
                    EmptyToolResultDisposition::Retry => "empty_retry",
                    EmptyToolResultDisposition::Fail => "empty_fail",
                },
            );
            match empty_disposition {
                EmptyToolResultDisposition::Accept => {
                    let released = !guarded_output.is_empty();
                    data_started |= released;
                    for data in std::mem::take(&mut guarded_output) {
                        yield Ok::<Bytes, Infallible>(Bytes::from(data));
                    }
                    progress.sent(&context.lease, released && !downstream_cancel.is_cancelled());
                }
                EmptyToolResultDisposition::Retry => {
                    #[cfg(feature = "crs")]
                    {
                        let account = context.lease.account().await;
                        if let Some(client) = super::super::crs::isolated_empty_retry_client(
                            context.state.kiro(),
                            &account,
                            &frozen_payload,
                            endpoint_key,
                            super::super::crs::EmptyRetryConditions {
                                claude_protocol: matches!(protocol, StreamProtocol::Claude),
                                semantic_started: data_started,
                                output_tokens: decoded.usage.output_tokens,
                                already_retried: empty_tool_result_retries > 0,
                            },
                        ) {
                            if let Some(checkpoint) = claude_checkpoint.take() {
                                claude = checkpoint;
                            }
                            if let Some(checkpoint) = pending_initial_checkpoint.take() {
                                pending_initial = checkpoint;
                            }
                            empty_tool_result_retries += 1;
                            accumulate_usage(&mut accumulated_usage, &decoded.usage);
                            decoded = DecodedResponse::default();
                            context.input_tokens = context.state.tokenizer
                                .estimate_kiro_payload(&frozen_payload)
                                .await
                                .map(|tokens| tokens as u64)
                                .unwrap_or(context.input_tokens);
                            let config = context.state.config.current();
                            let estimate = super::super::handlers::estimated_credits(
                                context.input_tokens,
                                frozen_payload.max_output_tokens().unwrap_or(
                                    super::super::handlers::DEFAULT_OUTPUT_TOKEN_ESTIMATE,
                                ),
                                &config.pool,
                            );
                            if let Err(error) = context.reservation.extend(estimate) {
                                let message = error.to_string();
                                failed = Some(message.clone());
                                yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &message, None)));
                                break 'rounds;
                            }
                            tracing::warn!(
                                trace_id = %context.trace_id,
                                request_id = %context.request_id,
                                account_id = %account.id,
                                previous_endpoint = endpoint,
                                endpoint = "KiroRuntime",
                                retry = empty_tool_result_retries,
                                "retrying empty assistant once through isolated Runtime"
                            );
                            super::super::crs::log_generation_request(
                                &frozen_payload,
                                &context.trace_id,
                                u32::from(empty_tool_result_retries),
                                "empty_assistant_runtime_retry",
                            );
                            let next_profile = if cache_ledger.is_initial() { context.state.prompt_cache.retry_profile(&context.state.tokenizer, context.prompt_cache.as_ref(), &frozen_payload).await } else { context.prompt_cache.clone() };
                            let next_snapshot = context.state.prompt_cache.snapshot_profile(&account.id, next_profile.as_ref());
                            match active_transport!('rounds, context.state.generate_runtime_isolated_with_client_leased(
                                &context.lease, &client, &account, &frozen_payload, endpoint_key,
                            )).unwrap_or_else(|| Err(crosslane_kiro::KiroError {
                                status: None,
                                endpoint: "KiroRuntime".into(),
                                message: "isolated Runtime retry became unavailable".into(),
                            })) {
                                Ok(next) => {
                                    if cache_ledger.is_initial() {
                                        prompt_cache_plan = context.state.prompt_cache.plan_accepted(&account.id, &context.kiro_model, next_profile.as_ref(), &next_snapshot, &next, &frozen_payload);
                                        claude.apply_prompt_cache_plan(&prompt_cache_plan, next.dispatched_at());
                                    }
                                    context.prompt_cache = next_profile;
                                    upstream_eof_observed = false;
                                    dispatched_at = next.dispatched_at();
                                    upstream_access_token = account.credentials.access_token.clone();
                                    effective_thinking = next.thinking_enabled();
                                    redaction = next.redaction_session().clone();
                                    payload.redaction_session = Some(redaction.clone());
                                    let (next_endpoint, next_response, next_permit, next_frozen_payload) =
                                        next.into_parts_with_payload();
                                    endpoint_key = next_endpoint.key;
                                    endpoint = next_endpoint.name.to_string();
                                    frozen_payload = next_frozen_payload;
                                    source = Some(next_response.bytes_stream());
                                    upstream_metrics.reset();
                                    stream_failure = None;
                                    upstream_permit = Some(next_permit);
                                    buffer.clear();
                                    decoder = EventStreamDecoder;
                                    stop_filter = StopSequenceFilter::new(&context.stop_sequences);
                                    isolated_empty_attempt = true;
                                    continue 'rounds;
                                }
                                Err(error) => {
                                    let message = error.to_string();
                                    stream_failure = None;
                                    record_account_scoped_stream_failure(
                                        &context.state, &context.trace_id, &context.request_id,
                                        &context.user_agent, &context.lease,
                                        classify_stream_failure(&message, None),
                                    ).await;
                                    failed = Some(message.clone());
                                    yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &message, None)));
                                    break 'rounds;
                                }
                            }
                        }
                    }
                    if let Some(checkpoint) = claude_checkpoint.take() {
                        claude = checkpoint;
                    }
                    if let Some(checkpoint) = pending_initial_checkpoint.take() {
                        pending_initial = checkpoint;
                    }
                    empty_tool_result_retries += 1;
                    tracing::warn!(
                        trace_id = %context.trace_id,
                        request_id = %context.request_id,
                        user_agent = %context.user_agent,
                        account_id = %context.lease.account_id(),
                        endpoint,
                        retry = empty_tool_result_retries,
                        "upstream returned no assistant output; retrying once"
                    );
                    accumulate_usage(&mut accumulated_usage, &decoded.usage);
                    decoded = DecodedResponse::default();
                    let budget_available =
                        super::super::handlers::apply_remaining_output_budget(
                            &mut payload,
                            context.max_tokens,
                            accumulated_usage.output_tokens,
                        );
                    debug_assert!(budget_available);
                    #[cfg(feature = "crs")]
                    if matches!(protocol, StreamProtocol::Claude) {
                        super::super::crs::clarify_tool_execution_boundary(&mut payload);
                    }
                    match settled_work!('rounds, super::super::handlers::validate_internal_continuation(
                        &context.state,
                        &mut payload,
                        context.compact,
                        &endpoint,
                        "empty assistant retry",
                        context.tool_search.is_some(),
                    ))
                    {
                        Ok(tokens) => context.input_tokens = tokens,
                        Err(error) => {
                            let message = error.to_string();
                            failed = Some(message.clone());
                            yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &message, None)));
                            break 'rounds;
                        }
                    }
                    let config = context.state.config.current();
                    let continuation_estimate = super::super::handlers::estimated_credits(
                        context.input_tokens,
                        payload
                            .max_output_tokens()
                            .or(context.max_tokens)
                            .unwrap_or(super::super::handlers::DEFAULT_OUTPUT_TOKEN_ESTIMATE),
                        &config.pool,
                    );
                    if let Err(error) = context.reservation.extend(continuation_estimate) {
                        let message = error.to_string();
                        failed = Some(message.clone());
                        yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &message, None)));
                        break 'rounds;
                    }
                    let account = context.lease.account().await;
                    #[cfg(feature = "crs")]
                    super::super::crs::log_generation_request(
                        &payload,
                        &context.trace_id,
                        u32::from(empty_tool_result_retries),
                        "empty_assistant_retry",
                    );
                    let next_profile = if cache_ledger.is_initial() { context.state.prompt_cache.retry_profile(&context.state.tokenizer, context.prompt_cache.as_ref(), &payload).await } else { context.prompt_cache.clone() };
                    let next_snapshot = context.state.prompt_cache.snapshot_profile(&account.id, next_profile.as_ref());
                    match active_transport!('rounds, context.state.retry_leased(&context.lease, &account, &payload)) {
                        Ok(next) => {
                            if cache_ledger.is_initial() {
                                prompt_cache_plan = context.state.prompt_cache.plan_accepted(&account.id, &context.kiro_model, next_profile.as_ref(), &next_snapshot, &next, &payload);
                                claude.apply_prompt_cache_plan(&prompt_cache_plan, next.dispatched_at());
                            }
                            context.prompt_cache = next_profile;
                            upstream_eof_observed = false;
                            upstream_access_token = account.credentials.access_token.clone();
                            effective_thinking = next.thinking_enabled();
                            redaction = next.redaction_session().clone();
                            payload.redaction_session = Some(redaction.clone());
                            dispatched_at = next.dispatched_at();
                            #[cfg(feature = "crs")]
                            let (next_endpoint, next_response, next_permit, next_frozen_payload) =
                                next.into_parts_with_payload();
                            #[cfg(not(feature = "crs"))]
                            let (next_endpoint, next_response, next_permit) = next.into_parts();
                            #[cfg(feature = "crs")]
                            {
                                endpoint_key = next_endpoint.key;
                                frozen_payload = next_frozen_payload;
                                isolated_empty_attempt = false;
                            }
                            endpoint = next_endpoint.name.to_string();
                            source = Some(next_response.bytes_stream());
                            upstream_metrics.reset();
                            stream_failure = None;
                            upstream_permit = Some(next_permit);
                            buffer.clear();
                            decoder = EventStreamDecoder;
                            stop_filter = StopSequenceFilter::new(&context.stop_sequences);
                            continue 'rounds;
                        }
                        Err(error) => {
                            let message = error.to_string();
                            stream_failure = None;
                            record_account_scoped_stream_failure(
                                &context.state,
                                &context.trace_id,
                                &context.request_id,
                                &context.user_agent,
                                &context.lease,
                                classify_stream_failure(&message, None),
                            )
                            .await;
                            failed = Some(message.clone());
                            yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &message, None)));
                            break 'rounds;
                        }
                    }
                }
                EmptyToolResultDisposition::Fail => {
                    if let Some(checkpoint) = claude_checkpoint.take() {
                        claude = checkpoint;
                    }
                    if let Some(checkpoint) = pending_initial_checkpoint.take() {
                        pending_initial = checkpoint;
                    }
                    let message =
                        "upstream returned no assistant output after a bounded retry";
                    tracing::error!(
                        trace_id = %context.trace_id,
                        request_id = %context.request_id,
                        user_agent = %context.user_agent,
                        account_id = %context.lease.account_id(),
                        endpoint,
                        "upstream repeated an empty assistant turn"
                    );
                    failed = Some(message.into());
                    yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, message, None)));
                    break 'rounds;
                }
            }
            let search_uses = context
                .tool_search
                .as_ref()
                .map(|catalog| {
                    decoded.take_tool_uses_where(|tool| catalog.is_search_tool(&tool.name))
                })
                .unwrap_or_default();
            if let Some(catalog) = context
                .tool_search
                .as_ref()
                .filter(|_| !search_uses.is_empty())
            {
                let max_tool_search_rounds = context
                    .state
                    .config
                    .current()
                    .features
                    .tool_search_max_rounds
                    .clamp(1, 8);
                let parallel_web_uses = if context.web_search_max_rounds > 0 {
                    decoded.take_tool_uses_where(|tool| tool.name == "web_search")
                } else {
                    Vec::new()
                };
                if search_round >= max_tool_search_rounds {
                    for search_use in &search_uses {
                        let mut trace = catalog.pending_trace(search_use);
                        trace.id = format!("srvtoolu_{}", uuid::Uuid::new_v4().simple());
                        if matches!(protocol, StreamProtocol::Claude) {
                            for data in claude.tool_search(&trace) {
                                yield Ok::<Bytes, Infallible>(Bytes::from(data));
                            }
                        }
                        accumulated_searches.push(trace);
                    }
                    for search_use in &parallel_web_uses {
                        let trace = ClaudeWebSearchTrace::pending(
                            format!("srvtoolu_{}", uuid::Uuid::new_v4().simple()),
                            search_use.input.clone(),
                        );
                        if matches!(protocol, StreamProtocol::Claude) {
                            match claude.web_search(&trace) {
                                Ok(events) => {
                                    for data in events {
                                        yield Ok::<Bytes, Infallible>(Bytes::from(data));
                                    }
                                }
                                Err(error) => {
                                    let message = web_search_replay_failure(
                                        &context.trace_id,
                                        &context.request_id,
                                        &context.user_agent,
                                        &error,
                                    );
                                    failed = Some(message.clone());
                                    yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &message, None)));
                                    break 'rounds;
                                }
                            }
                        }
                        accumulated_web_searches.push(trace);
                    }
                    if decoded.tools.is_empty() {
                        decoded.stop_reason = Some(
                            if output_exhausted { "max_tokens" } else { "pause_turn" }.into(),
                        );
                    }
                    break 'rounds;
                }
                if !decoded.tools.is_empty() || output_exhausted {
                    for search_use in &search_uses {
                        let mut trace = catalog.pending_trace(search_use);
                        trace.id = format!("srvtoolu_{}", uuid::Uuid::new_v4().simple());
                        if matches!(protocol, StreamProtocol::Claude) {
                            for data in claude.tool_search(&trace) {
                                yield Ok::<Bytes, Infallible>(Bytes::from(data));
                            }
                        }
                        accumulated_searches.push(trace);
                    }
                    for search_use in &parallel_web_uses {
                        let trace = ClaudeWebSearchTrace::pending(
                            format!("srvtoolu_{}", uuid::Uuid::new_v4().simple()),
                            search_use.input.clone(),
                        );
                        if matches!(protocol, StreamProtocol::Claude) {
                            match claude.web_search(&trace) {
                                Ok(events) => {
                                    for data in events {
                                        yield Ok::<Bytes, Infallible>(Bytes::from(data));
                                    }
                                }
                                Err(error) => {
                                    let message = web_search_replay_failure(
                                        &context.trace_id,
                                        &context.request_id,
                                        &context.user_agent,
                                        &error,
                                    );
                                    failed = Some(message.clone());
                                    yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &message, None)));
                                    break 'rounds;
                                }
                            }
                        }
                        accumulated_web_searches.push(trace);
                    }
                    if output_exhausted && decoded.tools.is_empty() {
                        decoded.stop_reason = Some("max_tokens".into());
                    }
                    break 'rounds;
                }
                let previous_search_count = accumulated_searches.len();
                let mut budget = match settled_work!('rounds, super::super::handlers::tool_search_budget_with_compaction(
                    &context.state,
                    &payload,
                    context.compact,
                ))
                {
                    Ok(budget) => budget,
                    Err(error) => {
                        failed = Some(error.clone());
                        yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &error, None)));
                        break 'rounds;
                    }
                };
                let mut loaded_names = super::super::handlers::loaded_tool_names(&payload);
                let mut searches = Vec::with_capacity(search_uses.len());
                for search_use in search_uses {
                    let mut outcome = if tool_search_operations
                        >= context.max_tool_search_operations
                    {
                        catalog.unavailable_outcome(
                            &search_use,
                            format!(
                                "Tool Search operation limit of {} was reached",
                                context.max_tool_search_operations
                            ),
                        )
                    } else {
                        tool_search_operations += 1;
                        match catalog
                            .search_with_budget_excluding_async(
                                search_use.clone(),
                                budget,
                                loaded_names.clone(),
                            )
                            .await
                        {
                            Ok(outcome) => outcome,
                            Err(error) => catalog.unavailable_outcome(&search_use, error),
                        }
                    };
                    outcome.trace.id = format!("srvtoolu_{}", uuid::Uuid::new_v4().simple());
                    let consumed_bytes = outcome.tools.iter()
                        .filter_map(|tool| serde_json::to_vec(tool).ok())
                        .map(|tool| tool.len()).sum::<usize>()
                        .saturating_add(outcome.documentation.iter().map(String::len).sum());
                    budget = ClaudeToolSearchBudget {
                        max_tools: budget.max_tools.saturating_sub(outcome.tools.len()),
                        max_bytes: budget.max_bytes.saturating_sub(consumed_bytes),
                    };
                    loaded_names.extend(outcome.tools.iter().filter_map(|tool| {
                        tool.specification().map(|tool| tool.name.clone())
                    }));
                    accumulated_searches.push(outcome.trace.clone());
                    searches.push((search_use, outcome));
                }
                let mut parallel_web_searches = Vec::with_capacity(parallel_web_uses.len());
                for search_use in parallel_web_uses {
                    let query = search_use.input.get("query").and_then(Value::as_str)
                        .unwrap_or_default().trim().to_owned();
                    let server_id = format!("srvtoolu_{}", uuid::Uuid::new_v4().simple());
                    let trace = if web_search_round >= context.web_search_max_rounds {
                        ClaudeWebSearchTrace::error(
                            server_id,
                            &query,
                            if context.web_search_client_limit { "max_uses_exceeded" } else { "unavailable" },
                            format!("web search is limited to {} uses", context.web_search_max_rounds),
                        )
                    } else if query.is_empty() {
                        ClaudeWebSearchTrace::error(
                            server_id,
                            &query,
                            "invalid_tool_input",
                            "web search query must not be empty".into(),
                        )
                    } else {
                        web_search_round += 1;
                        match settled_work!('rounds, super::super::handlers::execute_filtered_kiro_web_search(
                            &context.state,
                            &context.lease,
                            &query,
                            &context.web_search_domains,
                            Some(&redaction),
                        )) {
                            Ok(results) => ClaudeWebSearchTrace::success(server_id, &query, results),
                            Err(error) => {
                                let message = format!("web_search is not supported: {}", crosslane_translate::sanitize_error_message(&error.message));
                                failed = Some(message.clone());
                                yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &message, None)));
                                break 'rounds;
                            },
                        }
                    };
                    accumulated_web_searches.push(trace.clone());
                    parallel_web_searches.push((search_use, trace));
                }
                let documentation_tokens = match context
                    .state
                    .tokenizer
                    .count(searches.iter().flat_map(|(_, outcome)| outcome.documentation.iter())
                        .cloned().collect::<Vec<_>>().join("\n\n"))
                    .await
                {
                    Ok(tokens) => tokens as u64,
                    Err(error) => {
                        failed = Some(error.clone());
                        yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &error, None)));
                        break 'rounds;
                    }
                };
                tracing::info!(
                    trace_id = %context.trace_id,
                    request_id = %context.request_id,
                    account_id = %context.lease.account_id(),
                    endpoint,
                    search_round = search_round + 1,
                    search_count = searches.len(),
                    matched_tools = searches.iter().map(|(_, outcome)| outcome.trace.references.len()).sum::<usize>(),
                    result_truncated = searches.iter().any(|(_, outcome)| outcome.trace.budget_truncated),
                    search_error = searches.iter().any(|(_, outcome)| outcome.trace.error.is_some()),
                    "proxy Tool Search batch executed"
                );
                let round_text = std::mem::take(&mut decoded.text);
                accumulated_text.push_str(&round_text);
                payload = tool_search_continue_payload_batch(&payload, &round_text, &searches);
                empty_tool_result_retries = 0;
                if !parallel_web_searches.is_empty() {
                    if let Some(assistant) = payload.conversation_state.history.last_mut()
                        .and_then(|message| message.assistant_response_message.as_mut())
                    {
                        assistant.tool_uses.extend(parallel_web_searches.iter()
                            .map(|(tool_use, _)| tool_use.clone()));
                    }
                    for (tool_use, trace) in &parallel_web_searches {
                        crosslane_translate::resume_web_search_payload(&mut payload, tool_use, trace);
                    }
                }
                accumulate_usage(&mut accumulated_usage, &decoded.usage);
                decoded = DecodedResponse::default();
                let budget_available = super::super::handlers::apply_remaining_output_budget(
                    &mut payload,
                    context.max_tokens,
                    accumulated_usage.output_tokens,
                );
                debug_assert!(budget_available);

                if let Err(error) = super::super::handlers::prepare_kiro_payload(
                    &mut payload,
                    &endpoint,
                    "Tool Search",
                ) {
                    let error = error.to_string();
                    failed = Some(error.clone());
                    yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &error, None)));
                    break 'rounds;
                }

                let local_compaction = match settled_work!('rounds, super::super::handlers::compact_tool_search_continuation(
                    &context.state, &mut payload, context.compact,
                )) {
                    Ok(stats) => stats,
                    Err(error) => {
                        failed = Some(error.clone());
                        yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &error, None)));
                        break 'rounds;
                    }
                };
                if let Some(stats) = local_compaction {
                    tracing::info!(
                        trace_id = %context.trace_id,
                        request_id = %context.request_id,
                        compaction_reason = "tool_search_continuation_overflow",
                        compaction_mode = "extractive_fallback",
                        original_input_tokens = stats.original_tokens,
                        compacted_input_tokens = stats.compacted_tokens,
                        removed_messages = stats.removed_messages,
                        "Tool Search continuation history compacted locally"
                    );
                    context.compact = true;
                    context.auto_compaction_original_input_tokens.get_or_insert(stats.original_tokens as u64);
                    claude.auto_compaction_original_input_tokens = context.auto_compaction_original_input_tokens;
                    if let Some(summary) = stats.summary {
                        // Publish the checkpoint before the newly loaded tool
                        // references, preserving their client replay boundary.
                        if matches!(protocol, StreamProtocol::Claude) {
                            for data in claude.compaction(&summary) {
                                data_started = true;
                                yield Ok::<Bytes, Infallible>(Bytes::from(data));
                            }
                            // The boundary supersedes earlier tool references.
                            // Restore them with fresh paired server blocks so
                            // the next request can still load those tools.
                            for previous in &accumulated_searches[..previous_search_count] {
                                if previous.references.is_empty() {
                                    continue;
                                }
                                let mut replay = previous.clone();
                                replay.id = format!("srvtoolu_{}", uuid::Uuid::new_v4().simple());
                                replay.emission = crosslane_translate::ClaudeServerToolEmission::Complete;
                                for data in claude.tool_search(&replay) {
                                    yield Ok::<Bytes, Infallible>(Bytes::from(data));
                                }
                            }
                        }
                        if let Some((scope, source)) = &context.compaction_replay {
                            context.state.compaction_replay.remember(scope.clone(), *source, summary.clone());
                        }
                        context.compaction_summary = Some(summary);
                    }
                }
                if matches!(protocol, StreamProtocol::Claude) {
                    for (_, outcome) in &searches {
                        for data in claude.tool_search(&outcome.trace) {
                            data_started = true;
                            yield Ok::<Bytes, Infallible>(Bytes::from(data));
                        }
                    }
                    for (_, trace) in &parallel_web_searches {
                        match claude.web_search(trace) {
                            Ok(events) => {
                                for data in events {
                                    data_started = true;
                                    yield Ok::<Bytes, Infallible>(Bytes::from(data));
                                }
                            }
                            Err(error) => {
                                let message = web_search_replay_failure(
                                    &context.trace_id, &context.request_id, &context.user_agent, &error,
                                );
                                failed = Some(message.clone());
                                yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &message, None)));
                                break 'rounds;
                            }
                        }
                    }
                }

                let next_metrics = match super::super::handlers::payload_metrics(&context.state.tokenizer, &payload).await {
                    Ok(metrics) => metrics,
                    Err(error) => {
                        failed = Some(error.clone());
                        yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &error, None)));
                        break 'rounds;
                    }
                };
                let next_input_tokens = next_metrics.input_tokens;
                let next_tool_tokens = next_metrics.tool_tokens.saturating_add(documentation_tokens);
                let next_payload_bytes = next_metrics.bytes;
                let config = context.state.config.current();
                let max_loaded_tools = config
                    .context
                    .max_loaded_tools
                    .min(crosslane_translate::validate::MAX_TOOLS);
                let next_loaded_tools = payload.conversation_state.current_message
                    .user_input_message.user_input_message_context.as_ref()
                    .map_or(0, |context| context.tools.len());
                let budget_error = if next_loaded_tools > max_loaded_tools {
                    Some(format!(
                        "too many loaded tools after Tool Search: {next_loaded_tools} > {max_loaded_tools}"
                    ))
                } else if next_tool_tokens > u64::from(config.context.max_tool_input_tokens) {
                    Some(format!(
                        "loaded tool definitions are too large after Tool Search: {next_tool_tokens} estimated tokens > {}",
                        config.context.max_tool_input_tokens
                    ))
                } else if next_payload_bytes > config.context.max_upstream_payload_bytes {
                    Some(format!(
                        "translated upstream payload is too large after Tool Search: {next_payload_bytes} bytes > {}",
                        config.context.max_upstream_payload_bytes
                    ))
                } else {
                    None
                };
                if let Some(error) = budget_error {
                    failed = Some(error.clone());
                    yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &error, None)));
                    break 'rounds;
                }
                let model = payload.conversation_state.current_message.user_input_message.model_id.clone();
                if let Err(limit) = super::super::handlers::check_context_limit(
                    &context.state,
                    next_input_tokens,
                    context.compact,
                    &model,
                ) {
                    let error = format!(
                        "prompt is too long after Tool Search: {} tokens > {}",
                        limit.input_tokens, limit.maximum
                    );
                    failed = Some(error.clone());
                    yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &error, None)));
                    break 'rounds;
                }
                context.input_tokens = next_input_tokens;
                claude.input_tokens = next_input_tokens;
                let continuation_estimate = super::super::handlers::estimated_credits(
                    next_input_tokens,
                    payload.max_output_tokens().or(context.max_tokens).unwrap_or(super::super::handlers::DEFAULT_OUTPUT_TOKEN_ESTIMATE),
                    &config.pool,
                );
                if let Err(error) = context.reservation.extend(continuation_estimate) {
                    failed = Some(error.to_string());
                    yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &error.to_string(), None)));
                    break 'rounds;
                }
                let account = context.lease.account().await;
                match active_transport!('rounds, context.state.generate_leased(&context.lease, &account, &payload)) {
                    Ok(next) => {
                        upstream_access_token = account.credentials.access_token.clone();
                        effective_thinking = next.thinking_enabled();
                        redaction = next.redaction_session().clone();
                        payload.redaction_session = Some(redaction.clone());
                        dispatched_at = next.dispatched_at();
                        #[cfg(feature = "crs")]
                        let (next_endpoint, next_response, next_permit, next_frozen_payload) =
                            next.into_parts_with_payload();
                        #[cfg(not(feature = "crs"))]
                        let (next_endpoint, next_response, next_permit) = next.into_parts();
                        #[cfg(feature = "crs")]
                        {
                            endpoint_key = next_endpoint.key;
                            frozen_payload = next_frozen_payload;
                            isolated_empty_attempt = false;
                        }
                        endpoint = next_endpoint.name.to_string();
                        source = Some(next_response.bytes_stream());
                        upstream_metrics.reset();
                        stream_failure = None;
                        upstream_permit = Some(next_permit);
                        buffer.clear();
                        decoder = EventStreamDecoder;
                        search_round += 1;
                        continue 'rounds;
                    }
                    Err(error) => {
                        let message = error.to_string();
                        stream_failure = None;
                        record_account_scoped_stream_failure(
                            &context.state,
                            &context.trace_id,
                            &context.request_id,
                            &context.user_agent,
                            &context.lease,
                            classify_stream_failure(&message, None),
                        )
                        .await;
                        failed = Some(message.clone());
                        yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &message, None)));
                        break 'rounds;
                    }
                }
            }
            let search_uses = if context.web_search_max_rounds > 0 {
                decoded.take_tool_uses_where(|tool| tool.name == "web_search")
            } else {
                Vec::new()
            };
            if !search_uses.is_empty() {
                if !decoded.tools.is_empty() || output_exhausted {
                    for search_use in &search_uses {
                        let trace = ClaudeWebSearchTrace::pending(
                            format!("srvtoolu_{}", uuid::Uuid::new_v4().simple()),
                            search_use.input.clone(),
                        );
                        if matches!(protocol, StreamProtocol::Claude) {
                            match claude.web_search(&trace) {
                                Ok(events) => {
                                    for data in events {
                                        yield Ok::<Bytes, Infallible>(Bytes::from(data));
                                    }
                                }
                                Err(error) => {
                                    let message = web_search_replay_failure(
                                        &context.trace_id,
                                        &context.request_id,
                                        &context.user_agent,
                                        &error,
                                    );
                                    failed = Some(message.clone());
                                    yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &message, None)));
                                    break 'rounds;
                                }
                            }
                        }
                        accumulated_web_searches.push(trace);
                    }
                    if output_exhausted && decoded.tools.is_empty() {
                        decoded.stop_reason = Some("max_tokens".into());
                    }
                    break 'rounds;
                }
                let mut searches = Vec::with_capacity(search_uses.len());
                for search_use in search_uses {
                    let query = search_use.input.get("query").and_then(Value::as_str)
                        .unwrap_or_default().trim().to_owned();
                    let server_id = format!("srvtoolu_{}", uuid::Uuid::new_v4().simple());
                    let trace = if web_search_round >= context.web_search_max_rounds {
                        ClaudeWebSearchTrace::error(
                            server_id,
                            &query,
                            if context.web_search_client_limit { "max_uses_exceeded" } else { "unavailable" },
                            if context.web_search_client_limit {
                                format!("web search is limited to max_uses={}", context.web_search_max_rounds)
                            } else {
                                format!("web search reached the proxy safety limit of {} uses", context.web_search_max_rounds)
                            },
                        )
                    } else if query.is_empty() {
                        ClaudeWebSearchTrace::error(
                            server_id,
                            &query,
                            "invalid_tool_input",
                            "web search query must not be empty".into(),
                        )
                    } else {
                        web_search_round += 1;
                        match settled_work!('rounds, super::super::handlers::execute_filtered_kiro_web_search(
                            &context.state,
                            &context.lease,
                            &query,
                            &context.web_search_domains,
                            Some(&redaction),
                        )) {
                            Ok(results) => ClaudeWebSearchTrace::success(server_id, &query, results),
                            Err(error) => {
                                let message = format!("web_search is not supported: {}", crosslane_translate::sanitize_error_message(&error.message));
                                failed = Some(message.clone());
                                yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &message, None)));
                                break 'rounds;
                            },
                        }
                    };
                    if matches!(protocol, StreamProtocol::Claude) {
                        match claude.web_search(&trace) {
                            Ok(events) => {
                                for data in events {
                                    data_started = true;
                                    yield Ok::<Bytes, Infallible>(Bytes::from(data));
                                }
                            }
                            Err(error) => {
                                let message = web_search_replay_failure(
                                    &context.trace_id,
                                    &context.request_id,
                                    &context.user_agent,
                                    &error,
                                );
                                failed = Some(message.clone());
                                yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &message, None)));
                                break 'rounds;
                            }
                        }
                    }
                    accumulated_web_searches.push(trace.clone());
                    searches.push((search_use, trace));
                }
                tracing::info!(
                    trace_id = %context.trace_id,
                    request_id = %context.request_id,
                    account_id = %context.lease.account_id(),
                    endpoint,
                    web_search_round,
                    search_count = searches.len(),
                    result_count = searches.iter().map(|(_, trace)| trace.results.len()).sum::<usize>(),
                    search_error = searches.iter().any(|(_, trace)| trace.error.is_some()),
                    "proxy Kiro MCP web search batch executed"
                );
                let round_text = std::mem::take(&mut decoded.text);
                accumulated_text.push_str(&round_text);
                payload = web_search_continue_payload_batch(&payload, &round_text, &searches);
                empty_tool_result_retries = 0;
                accumulate_usage(&mut accumulated_usage, &decoded.usage);
                decoded = DecodedResponse::default();
                let budget_available = super::super::handlers::apply_remaining_output_budget(
                    &mut payload,
                    context.max_tokens,
                    accumulated_usage.output_tokens,
                );
                debug_assert!(budget_available);
                match settled_work!('rounds, super::super::handlers::validate_internal_continuation(
                    &context.state,
                    &mut payload,
                    context.compact,
                    &endpoint,
                    "Web Search",
                    context.tool_search.is_some(),
                ))
                {
                    Ok(tokens) => context.input_tokens = tokens,
                    Err(error) => {
                        let error = error.to_string();
                        failed = Some(error.clone());
                        yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &error, None)));
                        break 'rounds;
                    }
                }
                let config = context.state.config.current();
                let continuation_estimate = super::super::handlers::estimated_credits(
                    context.input_tokens,
                    payload.max_output_tokens().or(context.max_tokens).unwrap_or(super::super::handlers::DEFAULT_OUTPUT_TOKEN_ESTIMATE),
                    &config.pool,
                );
                if let Err(error) = context.reservation.extend(continuation_estimate) {
                    failed = Some(error.to_string());
                    yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &error.to_string(), None)));
                    break 'rounds;
                }
                let account = context.lease.account().await;
                match active_transport!('rounds, context.state.generate_leased(&context.lease, &account, &payload)) {
                    Ok(next) => {
                        upstream_access_token = account.credentials.access_token.clone();
                        effective_thinking = next.thinking_enabled();
                        redaction = next.redaction_session().clone();
                        payload.redaction_session = Some(redaction.clone());
                        dispatched_at = next.dispatched_at();
                        #[cfg(feature = "crs")]
                        let (next_endpoint, next_response, next_permit, next_frozen_payload) =
                            next.into_parts_with_payload();
                        #[cfg(not(feature = "crs"))]
                        let (next_endpoint, next_response, next_permit) = next.into_parts();
                        #[cfg(feature = "crs")]
                        {
                            endpoint_key = next_endpoint.key;
                            frozen_payload = next_frozen_payload;
                            isolated_empty_attempt = false;
                        }
                        endpoint = next_endpoint.name.to_string();
                        source = Some(next_response.bytes_stream());
                        upstream_metrics.reset();
                        stream_failure = None;
                        upstream_permit = Some(next_permit);
                        buffer.clear();
                        decoder = EventStreamDecoder;
                        continue 'rounds;
                    }
                    Err(error) => {
                        let message = error.to_string();
                        stream_failure = None;
                        record_account_scoped_stream_failure(
                            &context.state,
                            &context.trace_id,
                            &context.request_id,
                            &context.user_agent,
                            &context.lease,
                            classify_stream_failure(&message, None),
                        )
                        .await;
                        failed = Some(message.clone());
                        yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &message, None)));
                        break 'rounds;
                    }
                }
            }
            let should_continue = !client_has_tools
                && !decoded.tools.is_empty()
                && !output_exhausted
                && auto_round < context.auto_continue_rounds;
            if !should_continue {
                if output_exhausted && decoded.tools.is_empty() {
                    decoded.stop_reason = Some("max_tokens".into());
                }
                break 'rounds;
            }
            tracing::info!(
                trace_id = %context.trace_id,
                request_id = %context.request_id,
                account_id = %context.lease.account_id(),
                endpoint,
                round = auto_round + 1,
                "starting automatic stream continuation"
            );
            let tool_uses = decoded.tools.values().map(|tool| KiroToolUse {
                tool_use_id: tool.id.clone(),
                name: tool.name.clone(),
                input: repair_json(&tool.input),
            }).collect::<Vec<_>>();
            let round_text = std::mem::take(&mut decoded.text);
            accumulated_text.push_str(&round_text);
            // Usage was settled above. A hidden internal tool call does not
            // close the active SSE block, so close it before another signature.
            decoded.take_thinking(0);
            if let Some((index, "thinking")) = claude.block {
                claude.block = None;
                yield Ok::<Bytes, Infallible>(Bytes::from(sse(&json!({"type":"content_block_stop","index":index}))));
            }
            payload = auto_continue_payload(&payload, &round_text, tool_uses);
            empty_tool_result_retries = 0;
            decoded.tools.clear();
            accumulate_usage(&mut accumulated_usage, &decoded.usage);
            decoded.usage = crosslane_kiro::UsageInfo::default();
            let budget_available = super::super::handlers::apply_remaining_output_budget(
                &mut payload,
                context.max_tokens,
                accumulated_usage.output_tokens,
            );
            debug_assert!(budget_available);
            match settled_work!('rounds, super::super::handlers::validate_internal_continuation(
                &context.state,
                &mut payload,
                context.compact,
                &endpoint,
                "automatic continuation",
                context.tool_search.is_some(),
            ))
            {
                Ok(tokens) => context.input_tokens = tokens,
                Err(error) => {
                    let error = error.to_string();
                    failed = Some(error.clone());
                    yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &error, None)));
                    break 'rounds;
                }
            }
            let config = context.state.config.current();
            let continuation_estimate = super::super::handlers::estimated_credits(
                context.input_tokens,
                payload.max_output_tokens().or(context.max_tokens).unwrap_or(super::super::handlers::DEFAULT_OUTPUT_TOKEN_ESTIMATE),
                &config.pool,
            );
            if let Err(error) = context.reservation.extend(continuation_estimate) {
                failed = Some(error.to_string());
                yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &error.to_string(), None)));
                break 'rounds;
            }
            let account = context.lease.account().await;
            match active_transport!('rounds, context.state.generate_leased(&context.lease, &account, &payload)) {
                Ok(next) => {
                    upstream_access_token = account.credentials.access_token.clone();
                    effective_thinking = next.thinking_enabled();
                    redaction = next.redaction_session().clone();
                    payload.redaction_session = Some(redaction.clone());
                    dispatched_at = next.dispatched_at();
                    #[cfg(feature = "crs")]
                    let (next_endpoint, next_response, next_permit, next_frozen_payload) =
                        next.into_parts_with_payload();
                    #[cfg(not(feature = "crs"))]
                    let (next_endpoint, next_response, next_permit) = next.into_parts();
                    #[cfg(feature = "crs")]
                    {
                        endpoint_key = next_endpoint.key;
                        frozen_payload = next_frozen_payload;
                        isolated_empty_attempt = false;
                    }
                    endpoint = next_endpoint.name.to_string();
                    source = Some(next_response.bytes_stream());
                    upstream_metrics.reset();
                    stream_failure = None;
                    upstream_permit = Some(next_permit);
                    buffer.clear();
                    decoder = EventStreamDecoder;
                    auto_round += 1;
                }
                Err(error) => {
                    let message = error.to_string();
                    stream_failure = None;
                    record_account_scoped_stream_failure(
                        &context.state,
                        &context.trace_id,
                        &context.request_id,
                        &context.user_agent,
                        &context.lease,
                        classify_stream_failure(&message, None),
                    )
                    .await;
                    failed = Some(message.clone());
                    yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &message, None)));
                    break 'rounds;
                }
            }
        }
        // Cancellation and bounded-output failures can leave the round before
        // its normal EOF cleanup. Release the connection before accounting.
        drop(source.take());
        drop(upstream_permit.take());
        if !graceful_cancel && downstream_cancel.is_cancelled() {
            // Keep the legacy no-CRS disconnect behavior after any pending
            // credential refresh has completed. Do not estimate usage here.
            return;
        }
        // Mid-read disconnects and local framing failures skip the normal
        // transport terminal callback. Do not hold a permit through logging.
        if pending_terminal.is_none() {
            context.lease.finish(if failed.as_deref() == Some(CLIENT_CANCELLED_ERROR) {
                crosslane_pool::LeaseOutcome::Cancelled
            } else {
                crosslane_pool::LeaseOutcome::Local
            });
        }
        let trailing = stop_filter.finish();
        if failed.is_none() && !trailing.is_empty() {
            let visible = KiroEvent::AssistantResponse { content: trailing };
            let output = stream_event(
                &protocol,
                &mut claude,
                &visible,
                created,
                &context.model,
                context.thinking_output_format,
                &context.openai_tools,
            );
            progress.stage(&visible, &output, false);
            for data in prepend_pending_initial(&mut pending_initial, output) {
                yield Ok::<Bytes, Infallible>(Bytes::from(data));
            }
            progress.sent(&context.lease, !downstream_cancel.is_cancelled());
        }
        accumulated_text.push_str(&decoded.text);
        decoded.text = accumulated_text;
        decoded.tool_searches = accumulated_searches;
        decoded.web_searches = accumulated_web_searches;
        let current_round_output_tokens = decoded.usage.output_tokens;
        accumulate_usage(&mut decoded.usage, &accumulated_usage);
        cache_ledger.mark_cumulative(&mut decoded);
        apply_stream_stop(&mut decoded, &stop_filter);
        context.prompt_cache = None;
        if failed.is_none()
            && matches!(protocol, StreamProtocol::Claude)
            && !decoded.text.is_empty()
        {
            match claude.citations(&decoded.web_searches, &decoded.text) {
                Ok(events) => {
                    for data in events {
                        yield Ok::<Bytes, Infallible>(Bytes::from(data));
                    }
                }
                Err(error) => {
                    let message = web_search_replay_failure(
                        &context.trace_id,
                        &context.request_id,
                        &context.user_agent,
                        &error,
                    );
                    failed = Some(message.clone());
                    yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, &message, None)));
                }
            }
        }
        // Calls used for the legacy no-tools continuation stay upstream-only.
        // If that continuation ends with a tool call, never expose an undeclared
        // name (including a hash alias) to the client.
        if failed.is_none() && !client_has_tools {
            if let Err(message) = tool_names.restore_decoded(&mut decoded, &ToolNameTrace {
                trace_id: &context.trace_id,
                request_id: &context.request_id,
                path: &context.path,
                streaming: true,
            }) {
                failed = Some(message.to_owned());
                yield Ok::<Bytes, Infallible>(Bytes::from(context.error_event(&protocol, message, None)));
            }
        }
        // Custom tools are buffered individually so their JSON wrapper
        // can be removed. Use the same predicate as ingestion.
        if failed.is_none() && (buffer_tool_calls
            || context.openai_tools.values().any(|identity| identity.kind == "custom"))
        {
            for tool in decoded.tools.values() {
                let event = KiroEvent::ToolUse {
                    id: tool.id.clone(),
                    name: tool.name.clone(),
                    input_delta: tool.input.clone(),
                    stop: true,
                };
                if !should_buffer_tool_event(&event, buffer_tool_calls, &context.openai_tools) {
                    continue;
                }
                let new_tool = !claude.tool_indices.contains_key(&tool.id);
                let output = stream_event(
                    &protocol,
                    &mut claude,
                    &event,
                    created,
                    &context.model,
                    context.thinking_output_format,
                    &context.openai_tools,
                );
                progress.stage(&event, &output, new_tool);
                for data in output {
                    yield Ok::<Bytes, Infallible>(Bytes::from(data));
                }
                progress.sent(&context.lease, !downstream_cancel.is_cancelled());
            }
        }
        if let Some(feedback) = pending_terminal {
            if downstream_cancel.is_cancelled() {
                context.lease.finish(crosslane_pool::LeaseOutcome::Cancelled);
            } else {
                feedback.finish(&context.lease, failed.is_none() && progress.answered);
            }
        }
        if failed.is_none() {
            #[cfg(feature = "crs")]
            if matches!(protocol, StreamProtocol::Claude)
                && decoded.tools.is_empty()
            {
                for data in claude.redaction_notice(
                    context.redaction_notice.as_deref(),
                    &redaction,
                    super::claude_stop_reason(&decoded, context.max_tokens, current_round_output_tokens),
                    &context.state.redaction_notices,
                ) {
                    yield Ok::<Bytes, Infallible>(Bytes::from(data));
                }
            }
            if failed.is_some() || decoded.stop_reason.as_deref() == Some("refusal") {
                context.state.prompt_cache.abandon_request(
                    &context.trace_id, &prompt_cache_plan, &mut cache_ledger, &decoded,
                );
            } else {
                context.state.prompt_cache.finish_request(
                    &context.trace_id, &context.lease.account_id(), &prompt_cache_plan,
                    &mut cache_ledger, &mut decoded,
                );
            }
            for data in stream_finish(
                &protocol,
                &mut claude,
                &decoded,
                created,
                &context.model,
                context.max_tokens,
                current_round_output_tokens,
                context.thinking_output_format,
                context.include_usage_chunk,
            ) {
                yield Ok::<Bytes, Infallible>(Bytes::from(data));
            }
        }
        drop(upstream_permit);
        finish_accounting(
            context,
            endpoint,
            decoded,
            failed,
            stream_failure,
            &payload,
            reported,
        )
        .await;
    });
    // A bounded bridge supplies backpressure and ensures a client that stops
    // reading cannot hold an account lease forever.
    let (sender, receiver) = tokio::sync::mpsc::channel(16);
    #[cfg(feature = "crs")]
    let stats_attempt = crate::stats::RequestStatsAttempt::current();
    let bridge = async move {
        let mut forwarding = true;
        loop {
            let item = if forwarding {
                tokio::select! {
                    biased;
                    _ = sender.closed() => {
                        // A legacy stream also owns a shared connection. Stop
                        // idle reads promptly while letting refreshes settle.
                        bridge_cancel.cancel();
                        forwarding = false;
                        continue;
                    }
                    item = stream.next() => item,
                }
            } else {
                // Resume the generator through its accounting tail instead
                // of dropping the observed usage along with the client body.
                stream.next().await
            };
            let Some(item) = item else {
                break;
            };
            if !forwarding {
                continue;
            }
            match tokio::time::timeout(std::time::Duration::from_secs(30), sender.send(item)).await
            {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {
                    tracing::warn!(
                        trace_id = %bridge_trace_id,
                        request_id = %bridge_request_id,
                        user_agent = %bridge_user_agent,
                        "client disconnected before stream completed"
                    );
                    if graceful_cancel {
                        bridge_cancel.cancel();
                        forwarding = false;
                        continue;
                    }
                    break;
                }
                Err(_) => {
                    tracing::warn!(
                        trace_id = %bridge_trace_id,
                        request_id = %bridge_request_id,
                        user_agent = %bridge_user_agent,
                        "client stream write timed out"
                    );
                    if graceful_cancel {
                        bridge_cancel.cancel();
                        forwarding = false;
                        continue;
                    }
                    break;
                }
            }
        }
    };
    #[cfg(feature = "crs")]
    let bridge = crate::stats::RequestStatsAttempt::scope(stats_attempt, bridge);
    tokio::spawn(request_budget.scope(bridge));
    let receiver = futures::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|item| (item, receiver))
    });
    let mut response = Response::new(Body::from_stream(receiver));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    response
}

#[cfg(test)]
mod tests {
    use super::{
        guard_tool_result_output, retry_mapped_model, GuardedFrame, GuardedOutput, KiroEvent,
        StreamProgress, GUARDED_OUTPUT_LIMIT_ERROR,
    };
    use super::{json, sse, Value};
    use crosslane_core::config::{Config, ModelMappingRule};

    fn thinking(index: u64, text: &str) -> String {
        sse(
            &json!({"type":"content_block_delta","index":index,"delta":{"type":"thinking_delta","thinking":text}}),
        )
    }

    #[test]
    fn progress_waits_for_guard_release_and_ignores_empty_or_unrendered_events() {
        let mut progress = StreamProgress::default();
        let frames = [thinking(0, "visible")];
        for event in [
            KiroEvent::AssistantResponse {
                content: " ".into(),
            },
            KiroEvent::Reasoning {
                content: String::new(),
                signature: Some("signature".into()),
                redacted_content: None,
            },
            KiroEvent::ToolUse {
                id: "call".into(),
                name: "already sent".into(),
                input_delta: String::new(),
                stop: true,
            },
            KiroEvent::Usage { usage: json!({}) },
        ] {
            progress.stage(&event, &frames, false);
            assert!(!progress.release(true));
        }
        let summary = KiroEvent::TaggedSummary {
            content: "visible".into(),
        };
        progress.stage(&summary, &[], false);
        assert!(!progress.release(true));
        progress.stage(&summary, &frames, false);
        assert!(!progress.release(false));
        assert!(progress.release(true));
        assert!(!progress.answered);
        assert!(!progress.release(true));
        progress.stage(
            &KiroEvent::AssistantResponse {
                content: "answer".into(),
            },
            &frames,
            false,
        );
        assert!(!progress.release(false));
        assert!(!progress.answered);
        assert!(progress.release(true));
        assert!(progress.answered);
    }

    fn thinking_text(frame: &str) -> String {
        let value: Value = serde_json::from_str(
            frame
                .strip_prefix("event: content_block_delta\ndata: ")
                .unwrap()
                .trim(),
        )
        .unwrap();
        value["delta"]["thinking"].as_str().unwrap().to_owned()
    }

    #[test]
    fn reasoning_guard_coalesces_content_and_releases_in_order_on_confirmation() {
        let mut guarded = true;
        let mut buffer = GuardedOutput::default();
        let start = sse(&json!({"type":"message_start","message":{"id":"fixture"}}));
        assert!(guard_tool_result_output(
            "fixture",
            &mut guarded,
            &mut buffer,
            false,
            vec![start.clone()]
        )
        .unwrap()
        .is_empty());
        for _ in 0..8192 {
            assert!(guard_tool_result_output(
                "fixture",
                &mut guarded,
                &mut buffer,
                false,
                vec![thinking(0, "a\"中")]
            )
            .unwrap()
            .is_empty());
        }
        assert_eq!(buffer.frames.len(), 2);
        let GuardedFrame::Thinking { text, .. } = &buffer.frames[1] else {
            panic!("not coalesced")
        };
        assert_eq!(text, &"a\"中".repeat(8192));
        let visible = sse(
            &json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"done"}}),
        );
        let output = guard_tool_result_output(
            "fixture",
            &mut guarded,
            &mut buffer,
            true,
            vec![visible.clone()],
        )
        .unwrap();
        assert!(!guarded);
        assert!(buffer.is_empty());
        assert_eq!(output.len(), 3);
        assert_eq!(output[0], start);
        assert_eq!(thinking_text(&output[1]), "a\"中".repeat(8192));
        assert_eq!(output[2], visible);
    }

    #[test]
    fn reasoning_guard_preserves_signature_boundaries_extensions_and_block_indices() {
        let signature = sse(
            &json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"native"}}),
        );
        let extension = sse(
            &json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"extended","future":true}}),
        );
        let mut buffer = GuardedOutput::default();
        buffer
            .extend(vec![
                thinking(0, "one"),
                signature.clone(),
                thinking(0, "two"),
                extension.clone(),
                thinking(1, "three"),
            ])
            .unwrap();
        let output: Vec<_> = buffer.into_iter().collect();
        assert_eq!(output.len(), 5);
        assert_eq!(thinking_text(&output[0]), "one");
        assert_eq!(output[1], signature);
        assert_eq!(thinking_text(&output[2]), "two");
        assert_eq!(output[3], extension);
        assert_eq!(thinking_text(&output[4]), "three");
    }

    #[test]
    fn reasoning_guard_limit_counts_original_wire_bytes_even_when_coalesced() {
        let frame = thinking(0, "a");
        let limit = frame.len() * 2;
        let mut buffer = GuardedOutput::default();
        buffer
            .extend_limited(vec![frame.clone(), frame.clone()], limit)
            .unwrap();
        assert_eq!(buffer.frames.len(), 1);
        assert_eq!(buffer.wire_bytes, limit);
        assert_eq!(
            buffer.extend_limited(vec![frame], limit),
            Err(GUARDED_OUTPUT_LIMIT_ERROR)
        );
        let output: Vec<_> = buffer.into_iter().collect();
        assert_eq!(thinking_text(&output[0]), "aa");
    }

    #[test]
    fn reasoning_guard_bounds_coalesced_frame_size_and_can_discard_an_empty_attempt() {
        let mut buffer = GuardedOutput::default();
        for _ in 0..32 {
            buffer.extend(vec![thinking(0, &"x".repeat(4096))]).unwrap();
        }
        assert_eq!(buffer.frames.len(), 2);
        assert!(buffer.frames.iter().all(|frame| matches!(frame, GuardedFrame::Thinking { text, .. } if text.len() <= super::MAX_COALESCED_THINKING_BYTES)));
        let discarded = std::mem::take(&mut buffer);
        drop(discarded);
        assert!(buffer.is_empty());
        assert_eq!(buffer.wire_bytes, 0);
    }

    #[test]
    #[ignore = "manual reasoning-buffer scaling measurement"]
    fn performance_reasoning_guard_fragmentation() {
        let frame = thinking(0, "text");
        for count in [8192, 16384, 32768, 65536] {
            let started = std::time::Instant::now();
            let mut buffer = GuardedOutput::default();
            for _ in 0..count {
                buffer.extend(vec![frame.clone()]).unwrap();
            }
            let buffered_frames = buffer.frames.len();
            let input_bytes = buffer.wire_bytes;
            let rendered: Vec<_> = buffer.into_iter().collect();
            let rendered_bytes: usize = rendered.iter().map(String::len).sum();
            assert_eq!(
                rendered
                    .iter()
                    .map(|frame| thinking_text(frame))
                    .collect::<String>(),
                "text".repeat(count)
            );
            eprintln!(
                "PERF reasoning_guard deltas={count} elapsed_us={} original_sse_bytes={input_bytes} buffered_frames={buffered_frames} rendered_bytes={rendered_bytes}",
                started.elapsed().as_micros()
            );
        }
    }

    fn cross_provider_config() -> Config {
        Config {
            model_mapping: vec![ModelMappingRule {
                name: "mixed".into(),
                source_models: vec!["team".into()],
                target_models: vec!["copilot/gpt-test".into()],
                providers: vec!["kiro".into()],
                ..ModelMappingRule::default()
            }],
            ..Config::default()
        }
    }

    #[test]
    fn locked_stream_retry_keeps_the_selected_kiro_target() {
        let config = cross_provider_config();
        assert_eq!(
            retry_mapped_model(
                true,
                "claude-sonnet-test",
                "team",
                None,
                &config,
                "svc",
                None,
                None,
            ),
            ("claude-sonnet-test".into(), None)
        );
    }

    #[test]
    fn unlocked_stream_retry_reapplies_account_aware_mapping() {
        let config = cross_provider_config();
        assert_eq!(
            retry_mapped_model(false, "team", "team", None, &config, "svc", None, None,),
            ("copilot/gpt-test".into(), Some("mixed".into()))
        );
    }

    #[test]
    fn stream_retry_fallback_takes_precedence_over_a_locked_route() {
        let config = cross_provider_config();
        assert_eq!(
            retry_mapped_model(
                true,
                "claude-sonnet-test",
                "team",
                Some("claude-haiku-test"),
                &config,
                "svc",
                None,
                None,
            ),
            ("claude-haiku-test".into(), None)
        );
    }
}
