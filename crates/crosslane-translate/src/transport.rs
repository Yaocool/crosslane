//! Shared preparation for Kiro transport and its input-budget estimates.

use crate::KiroPayload;

pub(crate) const CREDENTIAL_REFERENCE_HINT: &str = "[Gateway credential references]\nStrings beginning with __CROSSLANE_SECRET_ are opaque references to values held by the caller. Copy each reference exactly when using that value in tool arguments or checkpoints; the gateway restores it locally. Do not guess, rewrite, decode or validate the hidden value yourself. Environment variable references remain expressions for the tool to evaluate.\n\n";

// A public description of the approach, generated along with the answer.
// It must never ask for private reasoning or change the output token budget.
const SUMMARY_HINT: &str = "Begin this reply with <thinking> followed by a brief, public overview of your approach in the user's language (one sentence), then </thinking>. Do not include private reasoning, secrets or tool arguments. Put the actual answer or tool calls after the closing tag.\n\n";

pub(crate) fn strip_transport_hints(content: &mut String, credentials: bool, summary: bool) {
    let mut original = content.as_str();
    if credentials {
        original = original
            .strip_prefix(CREDENTIAL_REFERENCE_HINT)
            .unwrap_or(original);
    }
    if summary {
        original = original.strip_prefix(SUMMARY_HINT).unwrap_or(original);
    }
    if original.len() != content.len() {
        content.drain(..content.len() - original.len());
    }
}

/// Prepare an outgoing copy without changing the caller's source context.
/// Budgeting and dispatch must use this same transformation: short secrets,
/// schema alternatives and the reference hint can all expand the request.
pub fn prepare_redacted_kiro_payload(payload: &KiroPayload, known_secrets: &[&str]) -> KiroPayload {
    let mut prepared = payload.clone();
    let session = prepared.redaction_session.clone().unwrap_or_default();
    prepared.redaction_session = Some(session.clone());
    let summary = payload.thinking_enabled() && payload.mapped_summary_requested();
    let content = &mut prepared
        .conversation_state
        .current_message
        .user_input_message
        .content;
    // Remove our previous hint before matching remembered values. Otherwise a
    // credential equal to a word in the hint could mask the hint itself and
    // cause repeated preparation to prepend it again.
    strip_transport_hints(content, session.is_enabled(), summary);
    session.redact_payload(&mut prepared, known_secrets);
    let content = &mut prepared
        .conversation_state
        .current_message
        .user_input_message
        .content;
    if summary {
        content.insert_str(0, SUMMARY_HINT);
    }
    if !session.is_empty() {
        content.insert_str(0, CREDENTIAL_REFERENCE_HINT);
    }
    prepared
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RedactionSession;
    use serde_json::json;

    #[test]
    fn tagged_summary_is_specific_to_visible_gpt_messages_and_never_accumulates() {
        let request = serde_json::from_value(json!({
            "model":"claude-opus-5-6","max_tokens":4096,
            "thinking":{"type":"adaptive"},
            "messages":[{"role":"user","content":"first"}]
        }))
        .unwrap();
        let mut options = crate::TranslationOptions::new("gpt-5.6-terra", "AI_EDITOR");
        options.additional_model_request_fields_schema = Some(json!({
            "properties":{"reasoning":{"properties":{"effort":{"enum":["none","high"]}}}}
        }));
        let base = crate::claude_to_kiro(&request, &options);
        let content = |payload: &KiroPayload| {
            payload
                .conversation_state
                .current_message
                .user_input_message
                .content
                .clone()
        };
        let prepare = |payload: &KiroPayload| prepare_redacted_kiro_payload(payload, &[]);
        let prepared = prepare(&base);
        assert_eq!(content(&prepared), format!("{SUMMARY_HINT}first"));
        assert_eq!(content(&base), "first");
        assert_eq!(prepared.max_output_tokens(), base.max_output_tokens());
        assert_eq!(content(&prepare(&prepared)), content(&prepared));

        let mut denied = base.clone();
        crate::model::apply_adaptive_thinking(
            &mut denied,
            options.additional_model_request_fields_schema.as_ref(),
            false,
        );
        let mut native = base.clone();
        native
            .conversation_state
            .current_message
            .user_input_message
            .model_id = request.model.clone();
        let with_source = |model: &str| {
            let mut payload = base.clone();
            payload
                .model_request_intent
                .as_mut()
                .unwrap()
                .requested_model = model.into();
            payload
        };
        let direct = with_source("gpt-5.6-terra");
        assert_eq!(content(&prepare(&direct)), content(&prepared));
        assert_eq!(content(&prepare(&prepare(&direct))), content(&prepared));
        let qualified = with_source("kiro/GPT-5.6-TERRA");
        assert_eq!(content(&prepare(&qualified)), content(&prepared));
        let mapped_gpt = with_source("gpt-5.6-sol");
        assert_eq!(content(&prepare(&mapped_gpt)), content(&prepared));

        let unrelated = with_source("auto");
        let mut openai = direct.clone();
        openai
            .model_request_intent
            .as_mut()
            .unwrap()
            .crs_native_messages = false;
        let mut omitted = direct.clone();
        omitted
            .model_request_intent
            .as_mut()
            .unwrap()
            .thinking
            .as_mut()
            .unwrap()
            .display = Some("omitted".into());
        let mut unrequested = direct.clone();
        unrequested.model_request_intent.as_mut().unwrap().thinking = None;
        let mut unsupported = direct.clone();
        crate::model::apply_adaptive_thinking(&mut unsupported, None, true);
        let mut compaction = direct;
        compaction.restore_summary_secrets = true;
        for mut payload in [
            denied,
            native,
            unrelated,
            openai,
            omitted,
            unrequested,
            unsupported,
            compaction,
        ] {
            assert_eq!(content(&prepare(&payload)), "first");
            // A client can quote the instruction itself in an ordinary request.
            payload
                .conversation_state
                .current_message
                .user_input_message
                .content
                .insert_str(0, SUMMARY_HINT);
            assert_eq!(content(&prepare(&payload)), content(&payload));
        }
    }

    #[test]
    fn preparation_is_idempotent_and_preserves_private_source() {
        let mut source: KiroPayload = serde_json::from_value(json!({
            "conversationState": {
                "chatTriggerType":"MANUAL", "conversationId":"fixture",
                "currentMessage":{"userInputMessage":{
                    "content":"password=Strings", "modelId":"model", "origin":"CLI"
                }}
            }
        }))
        .unwrap();
        source.redaction_session = Some(RedactionSession::new());
        let once = prepare_redacted_kiro_payload(&source, &[]);
        let twice = prepare_redacted_kiro_payload(&once, &[]);
        assert_eq!(
            serde_json::to_value(&once).unwrap(),
            serde_json::to_value(&twice).unwrap()
        );
        let content = &once
            .conversation_state
            .current_message
            .user_input_message
            .content;
        assert_eq!(content.matches(CREDENTIAL_REFERENCE_HINT).count(), 1);
        assert!(!content.ends_with("password=Strings"));
        assert_eq!(
            source
                .conversation_state
                .current_message
                .user_input_message
                .content,
            "password=Strings"
        );
    }

    #[test]
    fn preparation_leaves_ordinary_content_unchanged() {
        let source: KiroPayload = serde_json::from_value(json!({
            "conversationState": {
                "chatTriggerType":"MANUAL", "conversationId":"fixture",
                "currentMessage":{"userInputMessage":{
                    "content":"Read file.txt", "modelId":"model", "origin":"CLI"
                }}
            }
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(prepare_redacted_kiro_payload(&source, &[])).unwrap(),
            serde_json::to_value(source).unwrap()
        );
    }
}
