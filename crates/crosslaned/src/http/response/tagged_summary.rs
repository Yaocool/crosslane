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
    fn pending_is_placeholder(&self) -> bool {
        matches!(self.pending_native.trim(), "" | "..." | "…")
    }

    fn discard_placeholder(&mut self) {
        self.pending_native.clear();
        self.signature = None;
    }

    pub(super) fn observe_native(&mut self, content: &mut String, signature: &mut Option<String>) {
        if self.native_visible || (self.prefix != Prefix::Waiting && !self.emitted) {
            return;
        }
        if !content.is_empty() {
            // A signature ends the marker. Unsigned dots can still be the
            // beginning of real text split across several events.
            if self.signature.is_some()
                && self.pending_is_placeholder()
                && !content.trim().is_empty()
            {
                self.discard_placeholder();
            }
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
        // Kiro can send its placeholder and signature after the answer. The
        // signature cannot authenticate the public summary. Forwarding it on
        // its own would also make the last thinking block empty.
        if self.emitted && !self.native_visible && self.pending_is_placeholder() {
            if signature.is_some() || self.signature.is_some() {
                self.discard_placeholder();
            }
            *signature = None;
            return;
        }
        if !self.native_visible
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
                    let summary = body[..end].trim();
                    // At the end of a turn, a lone "." or ".." is native text.
                    let partial_marker = !self.pending_is_placeholder();
                    let has_native_text = self.native_visible || (finish && partial_marker);
                    if !has_native_text && !matches!(summary, "" | "..." | "…") {
                        // A split marker can straddle the tag and the first
                        // answer bytes. At the buffer limit release both the
                        // overview and answer, holding only the ambiguous dots.
                        if partial_marker && body.len() <= MAX_PREFIX_BYTES + THINKING_END_TAG.len()
                        {
                            return false;
                        }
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

        // Discard a complete placeholder together with its signature. Without
        // a substitute, preserve both. A later marker may span several events.
        if self.emitted && (was_waiting || finish) && self.pending_is_placeholder() {
            self.discard_placeholder();
        } else if (!self.emitted || finish)
            && (!self.pending_native.is_empty() || self.signature.is_some())
        {
            out.push(KiroEvent::Reasoning {
                content: std::mem::take(&mut self.pending_native),
                signature: self.signature.take(),
                redacted_content: None,
            });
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
        for answer in ["", "\nanswer"] {
            let mut filter = mapped_filter();
            let mut events = Vec::new();
            for part in [".", ".."] {
                events.extend(filter.push(KiroEvent::Reasoning {
                    content: part.into(),
                    signature: (part == "..").then(|| "placeholder".into()),
                    redacted_content: None,
                }));
                if part == "." {
                    events.extend(filter.push(KiroEvent::AssistantResponse {
                        content: format!("<thinking>summary</thinking>{answer}"),
                    }));
                }
            }
            events.extend(filter.finish());
            let mut expected = vec![KiroEvent::TaggedSummary {
                content: "summary".into(),
            }];
            if !answer.is_empty() {
                expected.push(KiroEvent::AssistantResponse {
                    content: "answer".into(),
                });
            }
            assert_eq!(events, expected);
        }
    }

    #[test]
    fn an_unfinished_marker_cannot_buffer_an_unbounded_answer() {
        let mut filter = mapped_filter();
        assert!(filter
            .push(KiroEvent::Reasoning {
                content: ".".into(),
                signature: None,
                redacted_content: None,
            })
            .is_empty());
        let answer = "a".repeat(MAX_PREFIX_BYTES);
        let events = filter.push(KiroEvent::AssistantResponse {
            content: format!("<thinking>summary</thinking>{answer}"),
        });
        assert_eq!(
            events,
            vec![
                KiroEvent::TaggedSummary {
                    content: "summary".into()
                },
                KiroEvent::AssistantResponse { content: answer },
            ]
        );
        assert!(filter.pending.is_empty());
        assert!(filter
            .push(KiroEvent::Reasoning {
                content: "..".into(),
                signature: Some("placeholder".into()),
                redacted_content: None,
            })
            .is_empty());
        assert!(filter.finish().is_empty());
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
    fn a_replacement_suppresses_only_the_placeholder_signature_at_any_position() {
        let reply = [
            KiroEvent::AssistantResponse {
                content: "<thinking>summary".into(),
            },
            KiroEvent::AssistantResponse {
                content: "</thinking>".into(),
            },
            KiroEvent::AssistantResponse {
                content: "answer".into(),
            },
        ];
        for position in 0..=reply.len() {
            for marker in ["", "…", "..."] {
                let mut filter = mapped_filter();
                let mut input = reply.to_vec();
                input.insert(
                    position,
                    KiroEvent::Reasoning {
                        content: marker.into(),
                        signature: Some("orphan".into()),
                        redacted_content: Some("opaque".into()),
                    },
                );
                input.push(KiroEvent::Reasoning {
                    content: String::new(),
                    signature: Some("tail".into()),
                    redacted_content: None,
                });
                let mut events: Vec<_> = input
                    .into_iter()
                    .flat_map(|event| filter.push(event))
                    .collect();
                events.extend(filter.finish());
                assert_eq!(events.len(), 3, "{position} {marker:?}: {events:?}");
                assert!(events.contains(&KiroEvent::Reasoning {
                    content: String::new(),
                    signature: None,
                    redacted_content: Some("opaque".into()),
                }));
                assert!(events.contains(&KiroEvent::TaggedSummary {
                    content: "summary".into()
                }));
                assert!(events.contains(&reply[2]));
            }
        }
    }

    #[test]
    fn a_signed_placeholder_does_not_contaminate_later_native_text_or_its_signature() {
        let reply = KiroEvent::AssistantResponse {
            content: "<thinking>summary</thinking>answer".into(),
        };
        for (reply_first, marker) in [(false, "..."), (false, ""), (true, "…"), (true, "")] {
            let mut filter = mapped_filter();
            let mut events = Vec::new();
            if reply_first {
                events.extend(filter.push(reply.clone()));
            }
            for (content, signature) in [
                (marker, Some("placeholder")),
                ("native", Some("real")),
                ("", Some("-tail")),
            ] {
                events.extend(filter.push(KiroEvent::Reasoning {
                    content: content.into(),
                    signature: signature.map(str::to_owned),
                    redacted_content: None,
                }));
            }
            if !reply_first {
                events.extend(filter.push(reply.clone()));
            }
            events.extend(filter.finish());
            let mut decoded = DecodedResponse::default();
            for event in events {
                decoded.push(event).unwrap();
            }
            assert_eq!(decoded.reasoning_signature.as_deref(), Some("real-tail"));
            assert_eq!(decoded.reasoning, "native");
            assert_eq!(
                decoded.tagged_summary,
                if reply_first { "summary" } else { "" }
            );
            assert_eq!(decoded.text, "answer");
        }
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
    fn a_flushed_placeholder_signature_cannot_be_reused_after_replacement() {
        let mut filter = mapped_filter();
        let mut decoded = DecodedResponse::default();
        for event in [
            KiroEvent::Reasoning {
                content: "...".into(),
                signature: Some("s".repeat(MAX_PENDING_SIGNATURE_BYTES + 1)),
                redacted_content: None,
            },
            KiroEvent::AssistantResponse {
                content: "<thinking>summary</thinking>answer".into(),
            },
            KiroEvent::Reasoning {
                content: "native".into(),
                signature: Some("real".into()),
                redacted_content: None,
            },
        ] {
            for item in filter.push(event) {
                decoded.push(item).unwrap();
            }
        }
        assert_eq!(decoded.tagged_summary, "summary");
        assert_eq!(decoded.reasoning, "native");
        assert_eq!(decoded.reasoning_signature.as_deref(), Some("real"));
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
