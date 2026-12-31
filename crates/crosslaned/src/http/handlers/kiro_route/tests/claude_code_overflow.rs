use super::*;
use crosslane_core::config::AdaptiveMode;
use crosslane_pool::{AccountLease, LeaseOutcome};

const CLI: &str = "claude-cli/2.1.300 (external, cli)";
const TOOL: &str = "mcp__example__repository__read_a_file_from_the_current_working_directory";

fn turn() -> Value {
    json!({
        "model":SOURCE, "max_tokens":1024,
        "metadata":{"user_id":r#"{"device_id":"test-device","session_id":"test-session"}"#},
        "system":[{"type":"text","text":"Read the project.","cache_control":{"type":"ephemeral"}}],
        "tools":[{"name":TOOL,"description":"Read a file","input_schema":{"type":"object"}}],
        "tool_choice":{"type":"auto"},
        "messages":[
            {"role":"user","content":"Read the README."},
            {"role":"assistant","content":[
                {"type":"text","text":"Checking the file."},
                {"type":"tool_use","id":"toolu_1","name":TOOL,"input":{"path":"README.md"}}
            ]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1",
                "content":[{"type":"text","text":"project contents"}]}]}
        ]
    })
}

#[test]
fn accepts_only_self_contained_client_tool_and_history_turns() {
    use super::super::claude_code::self_contained;
    let mut body = turn();
    assert!(self_contained(&body));
    let effort = json!({"role":"system","content":[],"output_config":{"effort":"low"}});
    body["messages"]
        .as_array_mut()
        .unwrap()
        .push(effort.clone());
    assert!(self_contained(&body));
    let mut single = prompt(SOURCE);
    single["messages"].as_array_mut().unwrap().insert(0, effort);
    assert!(!self_contained(&single));
    single["messages"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"role":"user","content":"Part one."}));
    // Kiro merges consecutive user messages, even across effort changes.
    assert!(!self_contained(&single));
    body["messages"][1]["content"][0] =
        json!({"type":"thinking","thinking":"check","signature":"s"});
    body["messages"][1]["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"tool_use","id":"toolu_2","name":"ToolSearch","input":{}}));
    assert!(!self_contained(&body));
    body["messages"][2]["content"].as_array_mut().unwrap().push(
        json!({"type":"tool_result","tool_use_id":"toolu_2","content":[{"type":"tool_reference","tool_name":TOOL}]})
    );
    assert!(self_contained(&body));
    for extra in [
        json!({"previous_response_id":"other"}),
        json!({"container":"external"}),
        json!({"tools":[{"type":"web_search_20250305","name":"web_search"}]}),
        json!({"tools":[{"type":"tool_search_tool_regex_20251119","name":"tool_search_tool_regex"}]}),
    ] {
        let mut body = turn();
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert!(!self_contained(&body), "{extra}");
    }
    for block in [
        json!({"type":"image","source":{}}),
        json!({"type":"document","source":{}}),
        json!({"type":"server_tool_use","id":"server"}),
        json!({"type":"compaction","content":"summary"}),
    ] {
        let mut body = turn();
        body["messages"][2]["content"][0]["content"][0] = block.clone();
        assert!(!self_contained(&body));
        body["messages"][2]["content"][0] = block;
        assert!(!self_contained(&body));
    }
    let mut orphan = turn();
    orphan["messages"][2]["content"][0]["tool_use_id"] = json!("missing");
    assert!(!self_contained(&orphan));
    let mut interrupted = turn();
    let messages = interrupted["messages"].as_array_mut().unwrap();
    messages.insert(2, json!({"role":"user","content":"Wait."}));
    messages.insert(3, json!({"role":"assistant","content":"OK."}));
    assert!(!self_contained(&interrupted));
    assert!(!self_contained(&prompt(SOURCE)));
}

async fn saturated(enabled: bool, status: u16) -> (Fixture, AccountLease) {
    let mut config = overflow_settings();
    config.pool.untagged.as_mut().unwrap().claude.queue.capacity = 0;
    hold_claude(config, enabled, status).await
}

async fn hold_claude(mut config: Config, enabled: bool, status: u16) -> (Fixture, AccountLease) {
    let policy = config.pool.untagged.as_mut().unwrap();
    policy.claude.adaptive.mode = AdaptiveMode::Manual;
    policy.claude.adaptive.manual_limit = 1;
    if enabled {
        policy.claude.failover[0]
            .partial
            .request_classes
            .push("claude_code".into());
    }
    let failover = policy.claude.failover.first().map(|rule| rule.name.clone());
    let fixture = Fixture::with_source(config, status, false).await;
    let route = RouteRequest {
        service: SERVICE.into(),
        key: KEY.into(),
        source: SOURCE.into(),
        failover,
        ..Default::default()
    };
    let ids = HashSet::from(["source".into(), "acc_route".into()]);
    let lease = fixture
        .state
        .pool()
        .acquire_routed(SOURCE, 0., &ids, &HashSet::new(), &route)
        .await
        .unwrap();
    assert_eq!(lease.account_id(), "source");
    lease.commit().unwrap();
    (fixture, lease)
}

async fn single_connection(mut config: Config, claude_code: bool) -> (Fixture, AccountLease) {
    config.upstream.pool.stream_max_connections = 1;
    config.upstream.pool.stream_pipelining = 1;
    let queue = &mut config.pool.untagged.as_mut().unwrap().claude.queue;
    queue.wait_ms = 10_000;
    queue.review_after_ms = 10;
    hold_claude(config, claude_code, 200).await
}

fn refresh_limits(fixture: &Fixture, input: u32, output: u32) {
    fixture.state.models.finish_refresh(vec![
        discovered_model(TARGET, TARGET, Some(input), Some(output)),
        discovered_model(SOURCE, SOURCE, Some(65_536), Some(4096)),
    ]);
}

async fn check_waiting_transfer(
    fixture: &Fixture,
    source: AccountLease,
    path: &str,
    body: Value,
    update_limits: impl FnOnce(),
    expected: &str,
) {
    use crosslane_translate::{claude_to_kiro, TranslationOptions};

    async fn wait_until(ready: impl Fn() -> bool) {
        while !ready() {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }

    let pool = fixture.state.pool();
    let client = fixture.state.kiro();
    let agent = if path == "/v1/messages" {
        CLI
    } else {
        "codex_cli_rs/0.147.0 (test)"
    };
    // Occupy the connection before starting the handler. Simulate a stale
    // free-slot observation at the scheduler, keeping the real transport busy.
    // This avoids racing the tokenizer or disk writes to claim the slot.
    let payload = claude_to_kiro(
        &serde_json::from_value(prompt(SOURCE)).unwrap(),
        &TranslationOptions::new(SOURCE, "AI_EDITOR"),
    );
    let held = client
        .generate(&source.account().await, &payload, None)
        .await
        .unwrap();
    let request = fixture.call_as(path, body, false, agent);
    tokio::pin!(request);
    tokio::select! {
        response = &mut request => panic!("{path} finished before the connection wait: {:?}", body_json(response).await),
        () = async {
            wait_until(|| pool.queued() > 0).await;
            pool.set_shared_load(1, 1, 0, 0);
            wait_until(|| client.stream_capacity().waiting == 1).await;
        } => {}
    }
    update_limits();
    drop(held);
    // Keep Claude busy until the transfer has either committed or returned
    // to the primary queue, so a free source cannot invalidate the test.
    let response = tokio::select! {
        biased;
        response = &mut request => response,
        () = wait_until(|| client.stream_capacity().waiting == 0 && pool.queued() > 0) => {
            drop(source);
            request.await
        }
    };
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{:?}",
        body_json(response).await
    );
    assert_eq!(fixture.wire_models().await, [SOURCE, expected], "{path}");
    assert_terminal_released(fixture).await;
    let keys = fixture.state.meter.list();
    assert_eq!(keys[0].usage.total_requests, 1);
    assert_eq!(keys[0].usage.by_kiro_model[expected].requests, 1);
}

#[tokio::test]
async fn mapped_only_capacity_reselects_the_same_primary_if_the_transfer_loses_its_window() {
    let mut config = capacity_with_legacy_mapping();
    config.pool.capacity_failover.source_models = vec![SOURCE.into()];
    config.pool.capacity_failover.target_model = TARGET.into();
    config.model_mapping[0].target_models = vec![TARGET.into()];
    config.model_mapping.push(ModelMappingRule {
        name: "specific".into(),
        source_models: vec!["claude-opus*".into()],
        target_models: vec![SOURCE.into()],
        ..Default::default()
    });
    for (path, body) in [
        ("/v1/messages", prompt("claude-opus-5")),
        ("/v1/chat/completions", prompt("claude-opus-5")),
        (
            "/v1/responses",
            json!({"model":"claude-opus-5","input":"hello","store":false,"max_output_tokens":32}),
        ),
    ] {
        let (fixture, source) = single_connection(config.clone(), false).await;
        check_waiting_transfer(
            &fixture,
            source,
            path,
            body,
            || refresh_limits(&fixture, 65_536, 16),
            SOURCE,
        )
        .await;
    }
}

#[tokio::test]
async fn waiting_transfer_rechecks_target_limits_before_posting() {
    for (input, output, limit_bytes, expected) in [
        (65_536, 2048, false, TARGET),
        (65_536, 64, false, SOURCE),
        (16, 4096, false, SOURCE),
        (65_536, 4096, true, SOURCE),
    ] {
        let (fixture, source) = single_connection(overflow_settings(), true).await;
        let (body, smaller_budget) = target_with_extra_controls(&fixture);
        check_waiting_transfer(
            &fixture,
            source,
            "/v1/messages",
            body,
            || {
                if limit_bytes {
                    fixture.state.config.replace(smaller_budget);
                } else {
                    refresh_limits(&fixture, input, output);
                }
            },
            expected,
        )
        .await;
    }
}

#[tokio::test]
async fn waiting_transfer_rechecks_openai_limits_and_preserves_omitted_output() {
    let chat = "/v1/chat/completions";
    let responses = "/v1/responses";
    let mut omitted = prompt(SOURCE);
    omitted.as_object_mut().unwrap().remove("max_tokens");
    for (path, body, input, output, expected) in [
        (chat, prompt(SOURCE), 65_536, 16, SOURCE),
        (
            responses,
            json!({"model":SOURCE,"input":"hello","store":false,"max_output_tokens":32}),
            65_536,
            16,
            SOURCE,
        ),
        (
            responses,
            json!({"model":SOURCE,"input":"hello","store":false}),
            1,
            4096,
            SOURCE,
        ),
        (chat, omitted, 65_536, 16, TARGET),
    ] {
        let (fixture, source) = single_connection(overflow_settings(), true).await;
        check_waiting_transfer(
            &fixture,
            source,
            path,
            body,
            || refresh_limits(&fixture, input, output),
            expected,
        )
        .await;
    }
}

#[tokio::test]
async fn overflow_preserves_tool_history_and_returns_to_claude_when_free() {
    for stream in [false, true] {
        let (fixture, lease) = saturated(true, 200).await;
        fixture.upstream.reset().await;
        let alias = crosslane_translate::tool_name(TOOL);
        let tool_event = event(
            "toolUseEvent",
            json!({
                "toolUseId":"toolu_next","name":alias,"input":"{}","stop":true
            }),
        );
        Mock::given(method("POST"))
            .and(path("/generateAssistantResponse"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/vnd.amazon.eventstream")
                    .set_body_bytes(tool_event),
            )
            .mount(&fixture.upstream)
            .await;
        let mut body = turn();
        body["stream"] = json!(stream);
        body["messages"].as_array_mut().unwrap().insert(
            2,
            json!({"role":"system","content":[],"output_config":{"effort":"low"}}),
        );
        body["safeguards"] = json!([{"type":"dangerous_tool_use","classifier_context":"test"}]);
        let response = fixture
            .call_as("/v1/messages", body.clone(), false, CLI)
            .await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let reply = std::str::from_utf8(&bytes).unwrap();
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert!(
            reply.contains(TOOL) && reply.contains("toolu_next") && reply.contains(SOURCE),
            "{reply}"
        );
        assert_eq!(fixture.wire_models().await, [TARGET]);
        let requests = fixture.upstream.received_requests().await.unwrap();
        let payload: Value = serde_json::from_slice(&requests[0].body).unwrap();
        let state = &payload["conversationState"];
        let history = state["history"].as_array().unwrap();
        assert!(history.iter().any(|m| m["userInputMessage"]["content"]
            .as_str()
            .is_some_and(|s| s.contains("Read the README."))));
        let call = history
            .iter()
            .find_map(|m| m.pointer("/assistantResponseMessage/toolUses/0"))
            .unwrap();
        assert_eq!(call["toolUseId"], "toolu_1");
        assert_eq!(call["input"]["path"], "README.md");
        assert_eq!(call["name"], alias);
        let context = &state["currentMessage"]["userInputMessage"]["userInputMessageContext"];
        assert_eq!(context["tools"][0]["toolSpecification"]["name"], alias);
        assert_eq!(context["toolResults"][0]["toolUseId"], "toolu_1");
        assert_eq!(
            context["toolResults"][0]["content"][0]["text"],
            "project contents"
        );
        assert!(!payload.to_string().contains("test-session"));
        lease.finish(LeaseOutcome::Success);
        body["stream"] = json!(false);
        let response = fixture.call_as("/v1/messages", body, false, CLI).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(fixture.wire_models().await, [TARGET, SOURCE]);
        let requests = fixture.upstream.received_requests().await.unwrap();
        let next: Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert!(state["conversationId"].is_string());
        assert_eq!(
            state["conversationId"],
            next["conversationState"]["conversationId"]
        );
    }
}

#[tokio::test]
async fn overflow_requires_opt_in_and_honors_strict_and_client_boundaries() {
    let (fixture, _lease) = saturated(false, 200).await;
    assert!(!fixture
        .call_as("/v1/messages", turn(), false, CLI)
        .await
        .status()
        .is_success());
    assert!(fixture.wire_models().await.is_empty());
    let (fixture, _lease) = saturated(true, 200).await;
    assert!(!fixture
        .call_as("/v1/messages", turn(), true, CLI)
        .await
        .status()
        .is_success());
    let mut oversized = turn();
    oversized["max_tokens"] = json!(4097); // target supports 4096
    assert!(!fixture
        .call_as("/v1/messages", oversized, false, CLI)
        .await
        .status()
        .is_success());
    assert_terminal_released(&fixture).await;
    let mut first = turn();
    first["messages"] = prompt(SOURCE)["messages"].take();
    first.as_object_mut().unwrap().remove("metadata");
    for user_agent in ["other", "claude-cli/"] {
        assert!(!fixture
            .call_as("/v1/messages", first.clone(), false, user_agent)
            .await
            .status()
            .is_success());
    }
    assert!(fixture.wire_models().await.is_empty());
    assert!(fixture
        .call_as("/v1/messages", first, false, CLI)
        .await
        .status()
        .is_success());
    let mut history = turn();
    history.as_object_mut().unwrap().remove("tools");
    history.as_object_mut().unwrap().remove("tool_choice");
    history["messages"][1]["content"] = json!("Read the file.");
    history["messages"][2]["content"] = json!("Summarize it.");
    // A relay may strip the Claude Code UA but retain the session metadata.
    assert!(fixture
        .call_as("/v1/messages", history, false, "relay")
        .await
        .status()
        .is_success());
    assert_eq!(fixture.wire_models().await, [TARGET, TARGET]);
}

#[tokio::test]
async fn relayed_compaction_and_server_tool_callers_never_leave_claude() {
    let (fixture, _lease) = saturated(true, 200).await;
    let mut summary = turn();
    summary["messages"][2]["content"].as_array_mut().unwrap().push(json!({
        "type":"text",
        "text":"Your task is to create a detailed summary of the conversation so far, return <summary>."
    }));
    let mut hosted = turn();
    hosted["messages"][1]["content"][1]["caller"] =
        json!({"type":"code_execution_20250825","tool_id":"srvtoolu_session"});
    for body in [summary, hosted] {
        let response = fixture.call_as("/v1/messages", body, false, "relay").await;
        assert!(!response.status().is_success());
        assert!(fixture.wire_models().await.is_empty());
    }
}

#[tokio::test]
async fn count_tokens_previews_claude_code_overflow_without_reserving_a_slot() {
    let (fixture, lease) = saturated(true, 200).await;
    let mut body = turn();
    body.as_object_mut().unwrap().remove("max_tokens");
    for (strict, max_tokens, expected) in [
        (false, None, TARGET),
        (true, None, SOURCE),
        (false, Some(4097), SOURCE),
    ] {
        let mut request = body.clone();
        if let Some(limit) = max_tokens {
            request["max_tokens"] = json!(limit);
        }
        let response = fixture
            .call_as("/v1/messages/count_tokens", request, strict, CLI)
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            fixture.state.stats.snapshot(Some(1)).recent_requests[0].kiro_model,
            expected
        );
        assert_terminal_released(&fixture).await;
    }
    lease.finish(LeaseOutcome::Success);
    let response = fixture
        .call_as("/v1/messages/count_tokens", body, false, CLI)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        fixture.state.stats.snapshot(Some(1)).recent_requests[0].kiro_model,
        SOURCE
    );
    assert!(fixture.wire_models().await.is_empty());
}

#[tokio::test]
async fn count_tokens_measures_retired_tool_history_as_sent() {
    let (fixture, source) = saturated(true, 200).await;
    let mut body = turn();
    // A Claude Code session can outlive the tool definitions it started with.
    body["messages"][1]["content"][1]["name"] = json!("previous_tool");
    for (index, expected) in [TARGET, SOURCE].into_iter().enumerate() {
        if expected == SOURCE {
            source.finish(LeaseOutcome::Success);
        }
        let count = fixture
            .call_as("/v1/messages/count_tokens", body.clone(), false, CLI)
            .await;
        assert_eq!(count.status(), StatusCode::OK);
        let tokens = body_json(count).await["input_tokens"].as_u64().unwrap();
        let response = fixture
            .call_as("/v1/messages", body.clone(), false, CLI)
            .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{:?}",
            body_json(response).await
        );
        let requests = fixture.upstream.received_requests().await.unwrap();
        let mut wire: Value = serde_json::from_slice(&requests[index].body).unwrap();
        assert_eq!(
            wire["conversationState"]["currentMessage"]["userInputMessage"]["modelId"],
            expected
        );
        assert!(wire.to_string().contains("archived_tool_call"));
        // Runtime omits the model ID from history. It is not a tokenized field.
        for item in wire["conversationState"]["history"].as_array_mut().unwrap() {
            if let Some(user) = item.get_mut("userInputMessage") {
                user["modelId"] = json!(expected);
            }
        }
        let sent = serde_json::from_value(wire).unwrap();
        let actual = fixture
            .state
            .tokenizer
            .estimate_prepared_kiro_payload(&sent)
            .await
            .unwrap();
        assert_eq!(tokens, actual as u64, "{expected}");
    }
}

#[tokio::test]
async fn count_tokens_previews_the_same_tool_result_edits_as_generation() {
    let (fixture, _source) = saturated(true, 200).await;
    refresh_limits(&fixture, 1024, 4096);
    let mut body = turn();
    // The pre-routing estimate triggers clearing, but the repeated text
    // tokenizes below the trigger and above the target's input window.
    body["messages"][2]["content"][0]["content"] = json!(" repeated".repeat(2048));
    body["context_management"] = json!({"edits":[{
        "type":"clear_tool_uses_20250919",
        "trigger":{"type":"input_tokens","value":3000},
        "keep":{"type":"tool_uses","value":0}
    }]});
    let count = fixture
        .call_as("/v1/messages/count_tokens", body.clone(), false, CLI)
        .await;
    assert_eq!(count.status(), StatusCode::OK);
    let estimate = body_json(count).await;
    let preview = fixture.state.stats.snapshot(Some(1)).recent_requests[0]
        .kiro_model
        .clone();
    let response = fixture.call_as("/v1/messages", body, false, CLI).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{:?}",
        body_json(response).await
    );
    assert_eq!(fixture.wire_models().await, [TARGET]);
    assert_eq!(preview, TARGET, "{estimate}");
    assert!(
        estimate["context_management"]["original_input_tokens"]
            .as_u64()
            .unwrap()
            > 1024
    );
    assert!(estimate["input_tokens"].as_u64().unwrap() < 1024);
}

#[tokio::test]
async fn count_tokens_falls_back_when_the_target_input_window_is_too_small() {
    let (fixture, _lease) = saturated(true, 200).await;
    fixture.state.models.finish_refresh(vec![
        discovered_model(TARGET, TARGET, Some(16), Some(4096)),
        discovered_model(SOURCE, SOURCE, Some(65_536), Some(4096)),
    ]);
    let mut counts = Vec::new();
    for strict in [false, true] {
        let response = fixture
            .call_as("/v1/messages/count_tokens", turn(), strict, CLI)
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert!(body["input_tokens"].as_u64().unwrap() > 16);
        counts.push(body);
        let stats = fixture.state.stats.snapshot(Some(1));
        let log = &stats.recent_requests[0];
        assert_eq!(log.kiro_model, SOURCE);
        assert!(log.model_mapping_rule.is_none());
    }
    assert_eq!(counts[0], counts[1]);
    assert_terminal_released(&fixture).await;
    assert!(fixture.wire_models().await.is_empty());
}

fn target_with_extra_controls(fixture: &Fixture) -> (Value, Config) {
    use crate::http::handlers::{claude_to_kiro, PreparedPayloadAccounting, TranslationOptions};

    let mut target = discovered_model(TARGET, TARGET, Some(65_536), Some(4096));
    target.additional_model_request_fields_schema = Some(json!({
        "properties":{"output_config":{"properties":{"effort":{"enum":["high"]}}}}
    }));
    fixture.state.models.finish_refresh(vec![
        target,
        discovered_model(SOURCE, SOURCE, Some(65_536), Some(4096)),
    ]);
    let mut body = turn();
    body["thinking"] = json!({"type":"adaptive"});
    let request = serde_json::from_value(body.clone()).unwrap();
    let source = claude_to_kiro(&request, &TranslationOptions::new(SOURCE, "AI_EDITOR"));
    let mut config = (*fixture.state.config.current()).clone();
    // Only the alternate model adds native thinking controls.
    config.context.max_upstream_payload_bytes =
        PreparedPayloadAccounting::new(&source).unwrap().bytes + 16;
    config.context.auto_compact_on_overflow = false;
    (body, config)
}

#[tokio::test]
async fn target_only_payload_overflow_uses_the_original_route_before_send() {
    let (fixture, lease) = saturated(true, 200).await;
    let (body, config) = target_with_extra_controls(&fixture);
    fixture.state.config.replace(config);
    let count = fixture
        .call_as("/v1/messages/count_tokens", body.clone(), false, CLI)
        .await;
    assert_eq!(count.status(), StatusCode::OK);
    assert_eq!(
        fixture.state.stats.snapshot(Some(1)).recent_requests[0].kiro_model,
        SOURCE
    );
    let response = fixture
        .call_as("/v1/messages", body.clone(), false, CLI)
        .await;
    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "{:?}",
        body_json(response).await
    );
    assert!(fixture.wire_models().await.is_empty());
    assert_terminal_released(&fixture).await;
    lease.finish(LeaseOutcome::Success);
    let response = fixture.call_as("/v1/messages", body, false, CLI).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(fixture.wire_models().await, [SOURCE]);
}

#[cfg(feature = "crs")]
#[tokio::test]
async fn count_tokens_omits_the_same_redaction_notice_as_generation() {
    use crosslane_core::config::DEFAULT_REQUEST_REDACTION_NOTICE_TEXT;
    let (fixture, _lease) = saturated(true, 200).await;
    let mut with_notice = turn();
    with_notice["messages"][1]["content"][0]["text"] = json!(format!(
        "Checking the file.\n\n{DEFAULT_REQUEST_REDACTION_NOTICE_TEXT}"
    ));
    let mut counts = Vec::new();
    for body in [turn(), with_notice] {
        let response = fixture
            .call_as("/v1/messages/count_tokens", body, false, CLI)
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        counts.push(body_json(response).await);
    }
    assert_eq!(counts[0], counts[1]);
    assert!(fixture.wire_models().await.is_empty());
}

#[tokio::test]
async fn parallel_calls_across_adjacent_messages_preserve_both_tool_pairs() {
    let (fixture, _lease) = saturated(true, 200).await;
    let mut body = turn();
    let messages = body["messages"].as_array_mut().unwrap();
    messages.insert(2, json!({"role":"assistant","content":[
        {"type":"tool_use","name":TOOL,"id":"toolu_2","input":{"path":"LICENSE"},"caller":{"type":"direct"}}
    ]}));
    messages.push(json!({"role":"user","content":[
        {"type":"tool_result","tool_use_id":"toolu_2","content":"license text"}
    ]}));
    let response = fixture.call_as("/v1/messages", body, false, CLI).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(fixture.wire_models().await, [TARGET]);
    let wire: Value = fixture.upstream.received_requests().await.unwrap()[0]
        .body_json()
        .unwrap();
    let state = &wire["conversationState"];
    let calls = &state["history"].as_array().unwrap().last().unwrap()["assistantResponseMessage"]
        ["toolUses"];
    let results =
        &state["currentMessage"]["userInputMessage"]["userInputMessageContext"]["toolResults"];
    for (index, id) in ["toolu_1", "toolu_2"].into_iter().enumerate() {
        assert_eq!(calls[index]["toolUseId"], id);
        assert_eq!(results[index]["toolUseId"], id);
    }
}

#[tokio::test]
async fn transferred_tool_turn_is_never_replayed_on_upstream_failure() {
    let (fixture, _lease) = saturated(true, 503).await;
    let response = fixture.call_as("/v1/messages", turn(), false, CLI).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(fixture.wire_models().await, [TARGET]);
    assert_terminal_released(&fixture).await;
}
