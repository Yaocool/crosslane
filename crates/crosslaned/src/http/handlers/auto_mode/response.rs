//! Inspect the exact tool IDs, restored names and arguments emitted to the
//! Claude Code client. Server-executed searches have a separate block type.
use std::collections::{HashMap, HashSet};

use axum::body::{to_bytes, Body, Bytes};
use axum::http::{header, StatusCode};
use axum::response::Response;
use crosslane_translate::ErrorFormat;
use futures::StreamExt;
use serde_json::Value;

use super::policy::{Call, MAX_ACTION_BYTES, MAX_CALLS};
use super::Review;
use crate::http::handlers::ApiError;

#[derive(Default)]
struct Calls {
    calls: Vec<Call>,
    fragments: HashMap<u64, (usize, String)>,
    closed: HashSet<u64>,
    buffered_bytes: usize,
    bytes: usize,
    invalid: bool,
}

impl Calls {
    fn add(&mut self, block: &Value, index: Option<u64>) {
        if block["type"] != "tool_use" {
            return;
        }
        let id = block["id"].as_str().unwrap_or_default();
        let name = block["name"].as_str().unwrap_or_default();
        self.bytes += id.len() + name.len() + block["input"].to_string().len();
        if self.calls.len() >= MAX_CALLS
            || id.is_empty()
            || id.len() > 256
            || self.calls.iter().any(|c| c.id == id)
        {
            self.invalid = true;
            return;
        }
        if self.invalid
            || self.bytes > MAX_ACTION_BYTES
            || name.is_empty()
            || !block["input"].is_object()
        {
            // Retain bounded IDs for explicit unavailable results without
            // retaining or ever classifying partial tool arguments.
            self.invalid = true;
            self.calls.push(Call {
                id: id.into(),
                name: String::new(),
                input: Value::Null,
            });
            return;
        }
        if let Some(index) = index {
            self.invalid |= self
                .fragments
                .insert(index, (self.calls.len(), String::new()))
                .is_some();
        }
        self.calls.push(Call {
            id: id.into(),
            name: name.into(),
            input: block["input"].clone(),
        });
    }

    fn event(&mut self, event: &Value) {
        let Some(index) = event["index"].as_u64() else {
            self.invalid = true;
            return;
        };
        // Keep tracking completed tool indices. A late fragment must never
        // leave a verdict for just the earlier prefix of the tool input.
        if self.closed.contains(&index) {
            self.invalid = true;
        }
        match event["type"].as_str() {
            Some("content_block_start") => self.add(&event["content_block"], Some(index)),
            _ if self.invalid => {}
            Some("content_block_delta") => {
                let Some((_, data)) = self.fragments.get_mut(&index) else {
                    return;
                };
                if let Some(part) = event["delta"]["partial_json"]
                    .as_str()
                    .filter(|_| event["delta"]["type"] == "input_json_delta")
                {
                    // Bound unparsed wire fragments separately. The initial
                    // {} will be replaced, not prepended to the final input.
                    self.buffered_bytes += part.len();
                    if self.buffered_bytes <= MAX_ACTION_BYTES {
                        data.push_str(part);
                    } else {
                        self.invalid = true;
                    }
                } else {
                    self.invalid = true;
                }
            }
            Some("content_block_stop") => {
                let Some((slot, data)) = self.fragments.remove(&index) else {
                    return;
                };
                self.closed.insert(index);
                self.buffered_bytes -= data.len();
                if data.is_empty() {
                    return;
                }
                let input = &mut self.calls[slot].input;
                if !input.as_object().is_some_and(|o| o.is_empty()) {
                    self.invalid = true;
                    return;
                }
                match serde_json::from_str::<Value>(&data) {
                    Ok(value) if value.is_object() => {
                        self.bytes += value.to_string().len() - "{}".len();
                        self.invalid |= self.bytes > MAX_ACTION_BYTES;
                        *input = value;
                    }
                    _ => self.invalid = true,
                }
            }
            _ => {}
        }
    }

    async fn results(&self, review: &Review, reason: &Value) -> Value {
        let valid = !self.invalid
            && self.fragments.is_empty()
            && (self.calls.is_empty() || reason == "tool_use");
        review.results(&self.calls, valid).await
    }
}

impl Review {
    pub(in crate::http::handlers) async fn complete(
        self: Box<Self>,
        response: Response,
    ) -> Result<Response, ApiError> {
        if !response.status().is_success() {
            return Ok(response);
        }
        let (mut parts, body) = response.into_parts();
        parts.headers.remove(header::CONTENT_LENGTH);
        let body = if parts
            .headers
            .get(header::CONTENT_TYPE)
            .is_some_and(|ct| ct.as_bytes().starts_with(b"text/event-stream"))
        {
            self.stream(body)
        } else {
            // This is the local, fully assembled Kiro JSON response. The
            // account has already been settled and released at this point.
            let invalid = || {
                ApiError::new(
                    StatusCode::BAD_GATEWAY,
                    "invalid local Messages response",
                    ErrorFormat::Claude,
                )
            };
            let bytes = to_bytes(body, usize::MAX).await.map_err(|_| invalid())?;
            let mut message: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            let mut calls = Calls::default();
            for block in message["content"].as_array().ok_or_else(invalid)? {
                calls.add(block, None);
            }
            message["safeguard_results"] = calls.results(&self, &message["stop_reason"]).await;
            Body::from(serde_json::to_vec(&message).map_err(|_| invalid())?)
        };
        Ok(Response::from_parts(parts, body))
    }

    fn stream(self: Box<Self>, body: Body) -> Body {
        Body::from_stream(async_stream::stream! {
            let mut calls = Calls::default();
            let mut delta = None;
            let mut stop = None;
            let mut upstream = body.into_data_stream();
            // Kiro's in-process encoder emits one complete event per chunk.
            // Forward text and tool deltas immediately. Hold only the two
            // terminal events until the producer has released its lease.
            while let Some(chunk) = upstream.next().await {
                let chunk = match chunk {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        yield Err(error);
                        return;
                    }
                };
                if chunk.starts_with(b"event: message_stop\n") && delta.is_some() {
                    calls.invalid |= stop.is_some();
                    stop = Some(chunk);
                    continue;
                }
                if chunk.starts_with(b"event: message_delta\n") {
                    calls.invalid |= delta.is_some();
                    delta = event_data(&chunk);
                    if delta.is_some() {
                        continue;
                    }
                    calls.invalid = true;
                }
                if chunk.starts_with(b"event: error\n") || chunk.starts_with(b"event: message_stop\n") {
                    calls.invalid = true;
                }
                if chunk.starts_with(b"event: content_block_start\n")
                    || (!calls.calls.is_empty() && chunk.starts_with(b"event: content_block_"))
                {
                    calls.invalid |= delta.is_some();
                    if let Some(event) = event_data(&chunk) {
                        calls.event(&event);
                    } else {
                        calls.invalid = true;
                    }
                }
                yield Ok(chunk);
            }
            drop(upstream);
            if let Some(mut event) = delta {
                if stop.is_some() && event["delta"].is_object() {
                    event["delta"]["safeguard_results"] =
                        calls.results(&self, &event["delta"]["stop_reason"]).await;
                }
                yield Ok(Bytes::from(format!("event: message_delta\ndata: {event}\n\n")));
            }
            if let Some(stop) = stop {
                yield Ok(stop);
            }
        })
    }
}

fn event_data(chunk: &[u8]) -> Option<Value> {
    let data = std::str::from_utf8(chunk).ok()?.split_once("\ndata: ")?.1;
    serde_json::from_str(data).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fragment(batch: &mut Calls, part: &str) {
        batch.event(&json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":part}}));
    }

    #[test]
    fn streamed_and_json_inputs_share_the_same_action_budget() {
        let tool = json!({"type":"tool_use","name":"Bash","id":"one","input":{}});
        let overhead = "Bash".len() + "one".len() + r#"{"command":""}"#.len();
        for extra in [0, 1] {
            let mut message = tool.clone();
            message["input"] = json!({"command":"a".repeat(MAX_ACTION_BYTES - overhead + extra)});
            let mut plain = Calls::default();
            plain.add(&message, None);
            let mut stream = Calls::default();
            stream.add(&tool, Some(2));
            let data = message["input"].to_string();
            fragment(&mut stream, &data[..10]);
            fragment(&mut stream, &data[10..]);
            stream.event(&json!({"type":"content_block_stop","index":2}));
            assert_eq!(plain.invalid, extra > 0);
            assert_eq!(stream.invalid, plain.invalid);
            if !stream.invalid {
                assert_eq!(stream.calls[0].input, plain.calls[0].input);
            }
        }
    }

    #[test]
    fn cannot_review_a_tool_with_input_after_block_stop() {
        let mut batch = Calls::default();
        batch.add(
            &json!({"type":"tool_use","name":"Bash","id":"one","input":{}}),
            Some(2),
        );
        batch.event(&json!({"type":"content_block_stop","index":2}));
        assert!(!batch.invalid);
        fragment(&mut batch, r#"{"command":"ls"}"#);
        assert!(batch.invalid);
    }

    #[test]
    fn streamed_inputs_are_bounded_after_json_normalization() {
        let mut batch = Calls::default();
        batch.add(
            &json!({"type":"tool_use","name":"Bash","id":"one","input":{}}),
            Some(2),
        );
        let compact = format!(r#"{{"values":[{}0]}}"#, "1e-5,".repeat(20_000));
        assert!(compact.len() < MAX_ACTION_BYTES);
        fragment(&mut batch, &compact);
        batch.event(&json!({"type":"content_block_stop","index":2}));
        assert!(batch.invalid);
    }

    #[test]
    fn ambiguous_or_oversized_tool_data_cannot_receive_a_verdict() {
        let tool = json!({"type":"tool_use","name":"Bash","id":"one","input":{}});
        let mut batch = Calls::default();
        batch.add(&json!({"type":"server_tool_use","id":"search"}), None);
        assert!(batch.calls.is_empty());
        batch.add(&tool, None);
        batch.add(&tool, None);
        assert!(batch.invalid);
        for fragment in [
            "{".to_string(),
            "[]".to_string(),
            "x".repeat(MAX_ACTION_BYTES),
        ] {
            let mut batch = Calls::default();
            batch.add(&tool, Some(2));
            batch.event(&json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":fragment}}));
            batch.event(&json!({"type":"content_block_stop","index":2}));
            assert!(batch.invalid);
            assert_eq!(batch.calls[0].id, "one");
        }
    }
}
