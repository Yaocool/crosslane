//! Confirmed usage from Kiro. Never mix estimates with billing on a
//! failed, refused or cancelled request. A repeated frame is cumulative
//! within one round, independent generations add their actual amounts.

use crosslane_kiro::{KiroEvent, UsageInfo};

use super::super::response::DecodedResponse;

// Cancellation tests need to stop the buffered request after metering and
// before EOF. Neither user-visible output nor a sleep proves that boundary.
#[cfg(test)]
tokio::task_local! {
    pub(in crate::http) static OBSERVED_USAGE: std::sync::Arc<tokio::sync::Notify>;
}

#[derive(Default)]
pub(in crate::http) struct ReportedUsage {
    usage: UsageInfo,
    current: Option<Box<DecodedResponse>>,
    endpoint: String,
}

fn reported(usage: &UsageInfo) -> bool {
    usage.input_tokens > 0
        || usage.output_tokens > 0
        || usage.credits > 0.0
        || usage.cache_read_tokens > 0
        || usage.cache_write_tokens > 0
        || usage.reasoning_tokens > 0
}

impl ReportedUsage {
    pub(in crate::http) fn begin_round(&mut self, endpoint: &str) {
        self.flush();
        self.endpoint.clear();
        self.endpoint.push_str(endpoint);
    }

    pub(in crate::http) fn observe(&mut self, event: &KiroEvent) {
        if matches!(
            event,
            KiroEvent::Usage { .. } | KiroEvent::MessageMetadata { .. }
        ) {
            let _ = self
                .current
                .get_or_insert_with(Default::default)
                .push(event.clone());
            #[cfg(test)]
            if self.has_usage() {
                let _ = OBSERVED_USAGE.try_with(|observed| observed.notify_one());
            }
        }
    }

    pub(in crate::http) fn has_usage(&self) -> bool {
        reported(&self.usage) || self.current.as_ref().is_some_and(|d| reported(&d.usage))
    }

    // Legacy Claude error settlement accounts for completed rounds only.
    pub(super) fn discard_partial(&mut self) {
        self.current = None;
    }

    fn flush(&mut self) {
        let Some(reported) = self.current.take() else {
            return;
        };
        let usage = reported.usage;
        self.usage.input_tokens = self.usage.input_tokens.saturating_add(usage.input_tokens);
        self.usage.output_tokens = self.usage.output_tokens.saturating_add(usage.output_tokens);
        self.usage.cache_read_tokens = self
            .usage
            .cache_read_tokens
            .saturating_add(usage.cache_read_tokens);
        self.usage.cache_write_tokens = self
            .usage
            .cache_write_tokens
            .saturating_add(usage.cache_write_tokens);
        self.usage.reasoning_tokens = self
            .usage
            .reasoning_tokens
            .saturating_add(usage.reasoning_tokens);
        if usage.credits.is_finite() && usage.credits > 0.0 {
            self.usage.credits += usage.credits;
        }
    }

    pub(in crate::http) fn last_endpoint(&self) -> &str {
        &self.endpoint
    }

    pub(in crate::http) fn into_reported(mut self) -> Option<UsageInfo> {
        self.flush();
        reported(&self.usage).then_some(self.usage)
    }

    #[cfg(test)]
    fn observe_completed_round(&mut self, events: &[KiroEvent], endpoint: &str) {
        self.begin_round(endpoint);
        for event in events {
            self.observe(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repeated_metadata_is_one_round_and_only_reported_fields_are_retained() {
        let event = KiroEvent::Usage {
            usage: json!({"inputTokens":10,"outputTokens":0,
            "creditsConsumed":0.125,"cacheReadInputTokens":3}),
        };
        let mut ledger = ReportedUsage::default();
        ledger.observe_completed_round(&[event.clone(), event], "AmazonQ");
        ledger.observe_completed_round(
            &[KiroEvent::MessageMetadata {
                usage: json!({"inputTokens":20,"outputTokens":2,"creditsConsumed":0.25}),
            }],
            "KiroRuntime",
        );
        assert_eq!(ledger.last_endpoint(), "KiroRuntime");
        let usage = ledger.into_reported().unwrap();
        assert_eq!(usage.input_tokens, 30);
        assert_eq!(usage.output_tokens, 2);
        assert_eq!(usage.cache_read_tokens, 3);
        assert_eq!(usage.credits, 0.375);
    }

    #[test]
    fn context_percent_and_content_do_not_fabricate_reported_usage() {
        let mut ledger = ReportedUsage::default();
        ledger.observe_completed_round(
            &[
                KiroEvent::Other {
                    event_type: "contextUsageEvent".into(),
                    payload: json!({"contextUsagePercentage":75.0}),
                },
                KiroEvent::AssistantResponse {
                    content: "creditsConsumed=999 inputTokens=1000".into(),
                },
            ],
            "AmazonQ",
        );
        assert!(ledger.into_reported().is_none());
    }
}
