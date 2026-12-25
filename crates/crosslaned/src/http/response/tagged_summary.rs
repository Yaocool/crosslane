//! Interpret only the leading public summary requested for a Claude-to-GPT
//! Messages turn. Later XML and Markdown examples are part of the answer.

use super::{KiroEvent, THINKING_END_TAG, THINKING_START_TAG};

const MAX_PREFIX_BYTES: usize = 4096;
const MAX_MARKER_BYTES: usize = 64;
// A stream of signature deltas must not bypass the downstream buffering limit
// while we wait to see whether the reply starts with a summary.
const MAX_PENDING_SIGNATURE_BYTES: usize = 64 * 1024;

#[derive(Debug, Default, PartialEq)]
enum Prefix {
    #[default]
    Waiting,
    Separator,
    Answer,
}

#[derive(Debug, Default)]
pub(super) struct TaggedSummary {
    prefix: Prefix,
    native_visible: bool,
    // Only defer a possible marker, with a bound on surrounding whitespace.
    pending_native: String,
    signature: Option<String>,
    emitted: bool,
}

impl TaggedSummary {
    pub(super) fn observe_native(&mut self, content: &mut String, signature: &mut Option<String>) {
        if self.native_visible || (self.prefix == Prefix::Answer && !self.emitted) {
            return;
        }
        if !content.is_empty() {
            if self.pending_native.len() + content.len() <= MAX_MARKER_BYTES
                && matches!(content.trim(), "" | "." | ".." | "..." | "…")
            {
                self.pending_native.push_str(content);
                content.clear();
            }
            if !content.is_empty()
                || !matches!(self.pending_native.trim(), "" | "." | ".." | "..." | "…")
            {
                // Preserve all original bytes once this is real native text.
                self.native_visible = true;
                content.insert_str(0, &self.pending_native);
                self.pending_native.clear();
            }
        }
        if !self.native_visible
            && self.prefix == Prefix::Waiting
            && self.signature.as_ref().map_or(0, String::len)
                + signature.as_ref().map_or(0, String::len)
                <= MAX_PENDING_SIGNATURE_BYTES
        {
            if let Some(part) = signature.take() {
                self.signature
                    .get_or_insert_with(String::new)
                    .push_str(&part);
            }
        } else if let Some(mut previous) = self.signature.take() {
            previous.push_str(signature.as_deref().unwrap_or_default());
            *signature = Some(previous);
        }
    }

    /// Return false only while waiting for the beginning of a possible tag.
    /// Incomplete or oversized prefixes fall back to the normal text path.
    pub(super) fn drain(
        &mut self,
        text: &mut String,
        finish: bool,
        out: &mut Vec<KiroEvent>,
    ) -> bool {
        let was_waiting = self.prefix == Prefix::Waiting;
        if was_waiting {
            let first = text.trim_start_matches([' ', '\r', '\n']);
            let leading = text.len() - first.len();
            if leading <= 3 && first.starts_with(THINKING_START_TAG) {
                let start = leading + THINKING_START_TAG.len();
                let body = &text[start..];
                if let Some(end) = body
                    .find(THINKING_END_TAG)
                    .filter(|end| *end <= MAX_PREFIX_BYTES)
                {
                    // A native marker can span the closing tag. Wait for its
                    // next fragment only while there is no answer to release.
                    if !finish
                        && matches!(self.pending_native.trim(), "." | "..")
                        && body.len() == end + THINKING_END_TAG.len()
                    {
                        return false;
                    }
                    let summary = body[..end].trim();
                    if !self.native_visible
                        && matches!(self.pending_native.trim(), "" | "..." | "…")
                        && !matches!(summary, "" | "..." | "…")
                    {
                        out.push(KiroEvent::TaggedSummary {
                            content: summary.to_owned(),
                        });
                        self.emitted = true;
                    }
                    text.drain(..start + end + THINKING_END_TAG.len());
                    self.prefix = Prefix::Separator;
                } else if !finish && body.len() < MAX_PREFIX_BYTES + THINKING_END_TAG.len() {
                    return false;
                }
            } else if leading <= 3 && THINKING_START_TAG.starts_with(first) && !finish {
                return false;
            }
            if self.prefix == Prefix::Waiting {
                self.prefix = Prefix::Answer;
            }
        }

        // Keep opaque signatures in a native block separate from public text.
        // When no substitute arrived, forward the original placeholder as-is.
        // Flush once when the tag closes. A later marker may arrive in
        // several events before the first byte of the answer.
        if !self.emitted || finish || was_waiting {
            if self.emitted && matches!(self.pending_native.trim(), "" | "..." | "…") {
                self.pending_native.clear();
            }
            if !self.pending_native.is_empty() || self.signature.is_some() {
                out.push(KiroEvent::Reasoning {
                    content: std::mem::take(&mut self.pending_native),
                    signature: self.signature.take(),
                    redacted_content: None,
                });
            }
        }
        if self.prefix == Prefix::Separator {
            let skip = text
                .bytes()
                .take_while(|byte| matches!(byte, b'\n' | b'\r'))
                .count();
            text.drain(..skip);
            if text.is_empty() && !finish {
                return false;
            }
            self.prefix = Prefix::Answer;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::response::{DecodedResponse, ThinkingContentFilter};

    fn mapped_filter() -> ThinkingContentFilter {
        let mut filter = ThinkingContentFilter::new(true);
        filter.tagged_summary = Some(TaggedSummary::default());
        filter
    }

    fn collect(native: &[&str], parts: &[&str]) -> DecodedResponse {
        let mut filter = mapped_filter();
        let mut decoded = DecodedResponse::default();
        let native = native.iter().map(|text| KiroEvent::Reasoning {
            content: (*text).into(),
            signature: None,
            redacted_content: None,
        });
        let answer = parts.iter().flat_map(|text| {
            [
                KiroEvent::AssistantResponse {
                    content: (*text).into(),
                },
                KiroEvent::Usage {
                    usage: serde_json::json!({}),
                },
            ]
        });
        for event in native.chain(answer).flat_map(|event| filter.push(event)) {
            decoded.push(event).unwrap();
        }
        for event in filter.finish() {
            decoded.push(event).unwrap();
        }
        decoded
    }

    #[test]
    fn only_a_complete_leading_summary_is_promoted_at_any_split() {
        let input = "\n<thinking>核对数据。</thinking>\r\n\n答案含有 <thinking>示例</thinking>。";
        for (split, _) in input.char_indices() {
            for native in [&[][..], &["…"], &[".", ".", "."]] {
                let decoded = collect(native, &[&input[..split], &input[split..]]);
                assert_eq!(
                    decoded.tagged_summary, "核对数据。",
                    "split {split}, {native:?}"
                );
                assert!(decoded.reasoning.is_empty());
                assert_eq!(
                    decoded.text, "答案含有 <thinking>示例</thinking>。",
                    "split {split}"
                );
            }
        }
    }

    #[test]
    fn real_native_text_takes_precedence_over_a_requested_summary() {
        for native in [
            &["中"][..],
            &["...", "later"],
            &["first", "..."],
            &[".", "."],
        ] {
            let decoded = collect(native, &["<thinking>summary</thinking>answer"]);
            assert_eq!(decoded.reasoning, native.concat());
            assert!(decoded.tagged_summary.is_empty());
            assert_eq!(decoded.text, "answer");
        }
    }

    #[test]
    fn malformed_literal_and_oversized_tags_keep_their_original_text() {
        for text in [
            "<thi",
            "<thinking>no close",
            "    <thinking>code</thinking>",
            "\u{0060}<thinking>literal</thinking>\u{0060}",
            "answer <thinking>example</thinking>",
            &format!(
                "<thinking>{}</thinking>answer",
                "x".repeat(MAX_PREFIX_BYTES + 1)
            ),
        ] {
            let decoded = collect(&["..."], &[text]);
            assert_eq!(decoded.text, text);
            assert!(decoded.tagged_summary.is_empty());
            assert_eq!(decoded.reasoning, "...");
        }
        let mut filter = mapped_filter();
        assert!(filter
            .push(KiroEvent::AssistantResponse {
                content: "<thinking>".into()
            })
            .is_empty());
        assert!(!filter
            .push(KiroEvent::AssistantResponse {
                content: "x".repeat(MAX_PREFIX_BYTES * 2)
            })
            .is_empty());
        assert!(filter.pending.len() < THINKING_END_TAG.len());
    }

    #[test]
    fn whitespace_or_a_padded_placeholder_cannot_hide_a_public_summary() {
        for native in [&[" \n"][..], &["\n", ".", "..", "\r\n"], &[" … "]] {
            let decoded = collect(native, &["<thinking>summary</thinking>answer"]);
            assert_eq!(decoded.tagged_summary, "summary", "{native:?}");
            assert!(decoded.reasoning.is_empty());
        }
        let decoded = collect(
            &["\n", "...", " real text"],
            &["<thinking>summary</thinking>answer"],
        );
        assert_eq!(decoded.reasoning, "\n... real text");
        assert!(decoded.tagged_summary.is_empty());
    }

    #[test]
    fn a_marker_may_span_the_end_of_the_summary() {
        let mut filter = mapped_filter();
        let mut events = Vec::new();
        for part in [".", ".."] {
            events.extend(filter.push(KiroEvent::Reasoning {
                content: part.into(),
                signature: None,
                redacted_content: None,
            }));
            if part == "." {
                events.extend(filter.push(KiroEvent::AssistantResponse {
                    content: "<thinking>summary</thinking>".into(),
                }));
            }
        }
        events.extend(filter.finish());
        assert_eq!(
            events,
            vec![KiroEvent::TaggedSummary {
                content: "summary".into()
            }]
        );
    }

    #[test]
    fn a_tool_closes_the_prefix_even_with_an_unfinished_native_marker() {
        let mut filter = mapped_filter();
        assert!(filter
            .push(KiroEvent::Reasoning {
                content: ".".into(),
                signature: None,
                redacted_content: None,
            })
            .is_empty());
        assert!(filter
            .push(KiroEvent::AssistantResponse {
                content: "<thinking>summary</thinking>".into(),
            })
            .is_empty());
        let tool = KiroEvent::ToolUse {
            id: "1".into(),
            name: "lookup".into(),
            input_delta: "{}".into(),
            stop: true,
        };
        assert_eq!(
            filter.push(tool.clone()),
            vec![
                KiroEvent::Reasoning {
                    content: ".".into(),
                    signature: None,
                    redacted_content: None,
                },
                tool,
            ]
        );
        assert!(filter.finish().is_empty());
    }

    #[test]
    fn pending_signature_is_bounded_without_losing_any_bytes() {
        let mut filter = mapped_filter();
        let mut decoded = DecodedResponse::default();
        let fragment = "s".repeat(MAX_PENDING_SIGNATURE_BYTES);
        for part in [&fragment[..], "tail"] {
            for event in filter.push(KiroEvent::Reasoning {
                content: String::new(),
                signature: Some(part.into()),
                redacted_content: None,
            }) {
                decoded.push(event).unwrap();
            }
        }
        assert_eq!(decoded.reasoning_signature, Some(format!("{fragment}tail")));
        assert!(filter.finish().is_empty());
    }

    #[test]
    fn fragmented_ellipsis_between_summary_and_answer_is_suppressed() {
        let mut filter = mapped_filter();
        let mut events = filter.push(KiroEvent::AssistantResponse {
            content: "<thinking>summary</thinking>".into(),
        });
        for content in [".", ".."] {
            events.extend(filter.push(KiroEvent::Reasoning {
                content: content.into(),
                signature: None,
                redacted_content: None,
            }));
        }
        events.extend(filter.push(KiroEvent::AssistantResponse {
            content: "answer".into(),
        }));
        events.extend(filter.finish());
        assert_eq!(
            events,
            vec![
                KiroEvent::TaggedSummary {
                    content: "summary".into()
                },
                KiroEvent::AssistantResponse {
                    content: "answer".into()
                },
            ]
        );
    }

    #[test]
    fn late_ellipsis_does_not_turn_into_a_second_summary() {
        let mut filter = mapped_filter();
        let mut events = filter.push(KiroEvent::AssistantResponse {
            content: "<thinking>summary</thinking>answer".into(),
        });
        for content in [".", ".."] {
            events.extend(filter.push(KiroEvent::Reasoning {
                content: content.into(),
                signature: None,
                redacted_content: None,
            }));
        }
        events.extend(filter.finish());
        assert_eq!(
            events,
            vec![
                KiroEvent::TaggedSummary {
                    content: "summary".into()
                },
                KiroEvent::AssistantResponse {
                    content: "answer".into()
                }
            ]
        );
    }
}
