use super::*;
use serde_json::json;

fn error(status: Option<u16>, message: &str) -> KiroError {
    KiroError {
        status,
        endpoint: if status.is_some() {
            "KiroRuntime"
        } else {
            "event-stream"
        }
        .into(),
        message: message.to_owned(),
    }
}

#[test]
fn transfer_backoff_preserves_specific_rejections_and_native_traffic() {
    let terminal = KiroEvent::MessageMetadata {
        usage: json!({"stopReason":"FAILED","retryAfterMilliseconds":73_000}),
    };
    let mut native = RoundFeedback::default();
    native.observe_event(&terminal);
    assert_eq!(native.conclusion(true), LeaseOutcome::Failure);
    let mut moved = RoundFeedback::default();
    moved.observe_generation_event(&terminal, true);
    assert_eq!(
        moved.conclusion(true),
        LeaseOutcome::TransferFailure {
            retry_after_ms: 73_000
        }
    );
    for status in [408, 500, 502, 504] {
        let e = error(Some(status), "internal upstream error");
        assert_eq!(generation_rejection(&e, false), LeaseOutcome::Failure);
        assert_eq!(
            generation_rejection(&e, true),
            LeaseOutcome::TransferFailure { retry_after_ms: 0 }
        );
    }
    for (status, message, expected) in [
        (500, "credits exhausted", LeaseOutcome::Failure),
        (
            500,
            "ValidationException: tool schema request too large",
            LeaseOutcome::Failure,
        ),
        (
            502,
            "model access denied",
            LeaseOutcome::Unavailable { retry_after_ms: 0 },
        ),
        (
            503,
            r#"{"scope":"model"}"#,
            LeaseOutcome::Shared { retry_after_ms: 0 },
        ),
        (
            429,
            r#"{"scope":"region"}"#,
            LeaseOutcome::Region { retry_after_ms: 0 },
        ),
    ] {
        assert_eq!(
            generation_rejection(&error(Some(status), message), true),
            expected
        );
    }
}

#[test]
fn recovery_requires_successful_terminal_output() {
    let mut feedback = RoundFeedback::default();
    for event in [
        KiroEvent::Other {
            event_type: "ping".into(),
            payload: json!({}),
        },
        KiroEvent::Usage {
            usage: json!({"credits":1}),
        },
        KiroEvent::MessageMetadata {
            usage: json!({"stopReason":"END_TURN"}),
        },
        KiroEvent::AssistantResponse {
            content: "  ".into(),
        },
        KiroEvent::TaggedSummary {
            content: String::new(),
        },
    ] {
        assert!(!feedback.observe_event(&event));
        assert_eq!(feedback.conclusion(true), LeaseOutcome::Failure);
    }
    assert!(feedback.observe_event(&KiroEvent::Reasoning {
        content: "considering".into(),
        signature: None,
        redacted_content: None,
    }));
    assert_eq!(feedback.conclusion(true), LeaseOutcome::Failure);
    assert!(feedback.observe_event(&KiroEvent::AssistantResponse {
        content: "hello".into()
    }));
    assert_eq!(feedback.conclusion(false), LeaseOutcome::Failure);
    assert_eq!(feedback.conclusion(true), LeaseOutcome::Success);
}

#[test]
fn content_policy_and_lost_model_rights_have_different_outcomes_even_after_text() {
    for (explanation, expected) in [
        (
            "Your access to this model is restricted.",
            LeaseOutcome::Unavailable { retry_after_ms: 0 },
        ),
        (
            "This request was declined by content policy.",
            LeaseOutcome::Failure,
        ),
    ] {
        let mut feedback = RoundFeedback::default();
        feedback.observe_event(&KiroEvent::AssistantResponse {
            content: "partial".into(),
        });
        assert!(!feedback.observe_event(&KiroEvent::MessageMetadata {
            usage: json!({"metadataEvent":{"stopReason":"CONTENT_FILTERED","stopDetails":{
                "refusal":{"explanation":explanation}
            }}}),
        }));
        assert!(feedback.refused());
        assert_eq!(feedback.conclusion(true), expected);
        assert_eq!(feedback.conclusion(false), expected);
    }
}

#[test]
fn retry_requires_an_explicit_rejection_before_even_buffered_output() {
    let rejection = KiroEvent::Error {
        kind: "throttlingError".into(),
        message: "rate limited".into(),
    };
    let mut feedback = RoundFeedback::default();
    assert!(!feedback.rejected_before_output());
    feedback.observe_event(&rejection);
    assert!(feedback.rejected_before_output());

    for event in [
        KiroEvent::Reasoning {
            content: "internal".into(),
            signature: None,
            redacted_content: None,
        },
        KiroEvent::Reasoning {
            content: String::new(),
            signature: Some("not a visible token".into()),
            redacted_content: None,
        },
        KiroEvent::AssistantResponse {
            content: "buffered".into(),
        },
        KiroEvent::Usage {
            usage: json!({"stopReason":"CONTENT_FILTERED"}),
        },
    ] {
        let mut feedback = RoundFeedback::default();
        feedback.observe_event(&event);
        feedback.observe_event(&rejection);
        assert!(!feedback.rejected_before_output());
        assert_eq!(feedback.conclusion(true), LeaseOutcome::Failure);
    }
}

#[test]
fn terminal_metadata_errors_after_content_override_success() {
    let mut feedback = RoundFeedback::default();
    feedback.observe_event(&KiroEvent::AssistantResponse {
        content: "partial".into(),
    });
    assert!(!feedback.observe_event(&KiroEvent::MessageMetadata {
        usage: json!({
            "stopReason":"SERVICE_UNAVAILABLE", "scope":"model", "retryAfterMilliseconds":45_000
        })
    }));
    assert!(feedback.failed_terminal());
    assert_eq!(
        feedback.conclusion(true),
        LeaseOutcome::Shared {
            retry_after_ms: 45_000
        }
    );
}

#[test]
fn malformed_or_incomplete_tool_calls_do_not_recover_a_model() {
    let mut feedback = RoundFeedback::default();
    assert!(feedback.observe_event(&KiroEvent::ToolUse {
        id: "id".into(),
        name: "tool".into(),
        input_delta: "{".into(),
        stop: false,
    }));
    assert_eq!(feedback.conclusion(false), LeaseOutcome::Failure);
    feedback.observe_event(&KiroEvent::Error {
        kind: "MODEL_ACCESS_REVOKED".into(),
        message: "not entitled".into(),
    });
    assert!(feedback.refused());
    assert_eq!(
        feedback.conclusion(false),
        LeaseOutcome::Unavailable { retry_after_ms: 0 }
    );
}

#[test]
fn local_admission_auth_quota_and_access_denials_do_not_trip_a_shared_breaker() {
    assert_eq!(
        rejection(&KiroError::stream_slot_timeout(0)),
        LeaseOutcome::Local
    );
    assert_eq!(
        rejection(&KiroError::unsent_route_change()),
        LeaseOutcome::Local
    );
    for err in [
        error(Some(403), "Access denied"),
        error(Some(401), "token expired"),
        error(Some(401), "model access denied because token expired"),
    ] {
        assert_eq!(
            rejection(&err),
            LeaseOutcome::Auth { retry_after_ms: 0 },
            "{err}"
        );
    }
    for err in [
        error(Some(429), "USAGE_LIMIT_REACHED"),
        error(Some(400), "bad request"),
        error(Some(500), "internal error"),
        KiroError::event_decode_error(std::io::Error::other("truncated event")),
        error(None, "CONTENT_FILTERED: refused"),
    ] {
        assert_eq!(rejection(&err), LeaseOutcome::Failure, "{err}");
    }
    for err in [
        error(Some(400), "MODEL_NOT_FOUND"),
        error(Some(403), "Your access to this model is restricted"),
        error(None, "MODEL_ACCESS_DENIED"),
    ] {
        assert_eq!(
            rejection(&err),
            LeaseOutcome::Unavailable { retry_after_ms: 0 },
            "{err}"
        );
    }
}

#[test]
fn network_diagnostics_are_not_credential_or_model_rejections() {
    for path in [
        "authentication",
        "quota",
        "model_access_denied",
        "model_not_found",
    ] {
        let error = KiroError {
            status: None,
            endpoint: "KiroRuntime".into(),
            message: format!("error sending request for url (https://example.test/{path}/)"),
        };
        assert_eq!(
            rejection(&error),
            LeaseOutcome::Capacity { retry_after_ms: 0 }
        );
    }
}

#[test]
fn numeric_retry_delay_keeps_the_scope_of_a_throttle_event() {
    let message = r#"throttlingError: {"scope":"region","retryAfterMilliseconds":402}"#;
    assert_eq!(
        rejection(&error(None, message)),
        LeaseOutcome::Region {
            retry_after_ms: 402
        }
    );
    let mut feedback = RoundFeedback::default();
    feedback.observe_event(&KiroEvent::MessageMetadata {
        usage: json!({"stopReason":"RATE_LIMITED","retryAfterMilliseconds":402}),
    });
    assert_eq!(
        feedback.conclusion(false),
        LeaseOutcome::Capacity {
            retry_after_ms: 402
        }
    );
}

#[test]
fn explicit_failure_scope_and_long_cooldowns_survive_both_transports() {
    let regional = json!({"scope":"REGION","retryAfterMilliseconds":654_321}).to_string();
    for err in [
        error(Some(503), &regional),
        error(None, &format!("serviceUnavailableError: {regional}")),
        error(None, &format!("throttlingError: {regional}")),
    ] {
        assert_eq!(
            rejection(&err),
            LeaseOutcome::Region {
                retry_after_ms: 654_321
            }
        );
    }
    assert_eq!(
        rejection(&error(Some(429), r#"{"limitScope":"model"}"#)),
        LeaseOutcome::Shared { retry_after_ms: 0 }
    );
    for err in [
        error(
            Some(429),
            r#"{"scope":"account","retryAfterMilliseconds":2048}"#,
        ),
        error(
            None,
            r#"serviceUnavailableError: {"retryAfterMilliseconds":2048}"#,
        ),
    ] {
        assert_eq!(
            rejection(&err),
            LeaseOutcome::Capacity {
                retry_after_ms: 2048
            }
        );
    }
}
