use super::*;
use serde_json::{json, Value};

const TERRA: &str = "gpt-5.6-terra";
const OTHER: &str = "gpt-5.6-luna";
const CLAUDE: &str = "claude-cli/2.1.358 (external, sdk-cli)";
const BETA: &str = "dangerous-tool-use-2026-09-03";

async fn fixture() -> (Daemon, u16, MockServer) {
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ListAvailableModels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models":[
            {"modelId":TERRA},{"modelId":OTHER}
        ]})))
        .mount(&mock)
        .await;
    let port = unused_tcp_port();
    let daemon =
        Daemon::start_http(port, &format!("{}/generateAssistantResponse", mock.uri())).await;
    model_policy::configure(&daemon, |config| {
        // Allow ordinary API clients in this fixture to verify feature isolation.
        config.server.enforce_user_agent_check = false;
        config.pool.max_concurrent_per_account = 1;
        config.model_mapping.push(ModelMappingRule {
            name: "gpt-for-all".into(),
            source_models: vec!["claude*".into(), OTHER.into()],
            target_models: vec![TERRA.into()],
            ..Default::default()
        });
    })
    .await;
    expect_ok(
        daemon
            .call(
                "account.import",
                json!({"accounts":[{
                    "id":"acc_55555555", "email":"review@example.com", "machine_id":"5".repeat(64),
                    "credentials":{"access_token":"test-token","region":"us-east-1",
                        "expires_at":4_000_000_000i64,"auth_method":"idc"},
                    "subscription":{"kind":"pro"}, "created_at":1
                }]}),
            )
            .await,
    );
    let models = expect_ok(daemon.call("models", json!({})).await);
    assert_eq!(models.as_array().unwrap().len(), 2);
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(mock_kiro)
        .mount(&mock)
        .await;
    (daemon, port, mock)
}

fn mock_kiro(call: &wiremock::Request) -> ResponseTemplate {
    let wire = String::from_utf8_lossy(&call.body);
    let reply = ResponseTemplate::new(200)
        .insert_header("content-type", "application/vnd.amazon.eventstream");
    if wire.contains("independent tool safety reviewer") {
        if wire.contains("bad-output") {
            return reply.set_body_bytes(generation_body("ok"));
        }
        if wire.contains("slow-review") {
            return reply
                .set_delay(Duration::from_secs(3))
                .set_body_bytes(generation_body("late"));
        }
        let report = json!({"decisions":[
            {"id":"call_2","decision":"deny"},
            {"id":"call_1","decision":"allow"}
        ]});
        let reply = if wire.contains("pending-approval") {
            reply.set_delay(Duration::from_millis(1200))
        } else {
            reply
        };
        return reply.set_body_bytes(generation_body(&report.to_string()));
    }
    if wire.contains("no-tools") {
        return reply.set_body_bytes(generation_body("Hello"));
    }
    let mut body = vec![];
    let first = if wire.contains("masked-action") {
        "export PASSWORD=Example-Credential-123456"
    } else if wire.contains("rule-roots") {
        "ls /work/project"
    } else {
        "ls"
    };
    for (id, command) in [("call_1", first), ("call_2", "pwd")] {
        for (fragment, stop) in [
            (r#"{"command":"#.to_owned(), false),
            (format!("\"{command}\"}}"), false),
            (String::new(), true),
        ] {
            body.extend(event_stream_frame(
                "toolUseEvent",
                json!({
                    "toolUseId":id,"name":"Bash","input":fragment,"stop":stop
                }),
            ));
        }
    }
    body.extend(event_stream_frame(
        "messageMetadataEvent",
        json!({"messageMetadataEvent":{
            "usage":{"inputTokens":100,"outputTokens":10,"creditsConsumed":0.1}
        }}),
    ));
    reply.set_body_bytes(body)
}

async fn request(
    daemon: &Daemon,
    port: u16,
    stream: bool,
    agent: &str,
    beta: &str,
    prompt: &str,
) -> Value {
    let mut body = json!({
        "model":"claude-sonnet-5","stream":stream,"max_tokens":1024,
        "messages":[{"role":"user","content":prompt}],
        "tools":[{"name":"Bash","description":"Run","input_schema":{"type":"object","properties":{"command":{"type":"string"}}}}],
        "safeguards":[{"type":"dangerous_tool_use","classifier_context":{"v":1,"permission_mode":"auto"}}]
    });
    if prompt == "no-safeguard" {
        body.as_object_mut().unwrap().remove("safeguards");
    }
    if prompt == "after-compaction" {
        body["messages"] = json!([
            {"role":"user","content":"discarded-user-intent"},
            {"role":"assistant","content":[{"type":"compaction","content":"Earlier context is closed."}]},
            {"role":"user","content":"current-user-intent"}
        ]);
    }
    if prompt == "masked-history" {
        body["messages"] = json!([
            {"role":"user","content":"export PASSWORD=Example-Credential-123456"},
            {"role":"assistant","content":"Done"},
            {"role":"user","content":"list files"}
        ]);
    }
    if matches!(prompt, "rule-roots" | "masked-rule-roots") {
        body["safeguards"][0]["classifier_context"] = json!({
            "v":1,"permission_mode":"auto","live_cwd":"/work/project",
            "rule_roots":{"hostCredential":"/work/project","session":"/work/project"}
        });
        if prompt == "masked-rule-roots" {
            body["safeguards"][0]["classifier_context"]["rule_roots"]["password"] =
                json!("Example-Credential-Test-12345");
        }
    }
    let response = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/v1/messages?beta=true"))
        .header("user-agent", agent)
        .header("x-api-key", daemon.api_key.as_deref().unwrap())
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", beta)
        .json(&body)
        .timeout(Duration::from_secs(14))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    let message = if stream {
        let events: Vec<Value> = text
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        assert_eq!(events.last().unwrap()["type"], "message_stop", "{text}");
        assert_eq!(
            events
                .iter()
                .filter(|e| e["type"] == "message_delta")
                .count(),
            1,
            "{text}"
        );
        events[events.len() - 2]["delta"].clone()
    } else {
        serde_json::from_str(&text).unwrap()
    };
    let results = &message["safeguard_results"];
    if results.is_null() {
        return Value::Null;
    }
    assert_eq!(results[0]["type"], "dangerous_tool_use");
    assert_eq!(results[0]["status"]["type"], "available");
    results[0]["status"]["tool_uses"].clone()
}

async fn generations(mock: &MockServer) -> Vec<Value> {
    mock.received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/generateAssistantResponse")
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

#[tokio::test]
async fn batch_review_reuses_one_slot_and_pins_classifier_across_reload() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    let (daemon, port, mock) = fixture().await;
    for stream in [false, true] {
        if stream {
            model_policy::configure(&daemon, |cfg| {
                cfg.claude_code.auto_mode.classifier_model = OTHER.into()
            })
            .await;
        }
        let verdicts = request(&daemon, port, stream, CLAUDE, BETA, "list files").await;
        assert_eq!(verdicts["call_1"]["outcome"], "not_flagged", "{verdicts}");
        assert_eq!(verdicts["call_2"]["outcome"], "flagged", "{verdicts}");
        let requests = generations(&mock).await;
        assert_eq!(requests.len(), if stream { 4 } else { 2 });
        let main = &requests[requests.len() - 2]["conversationState"]["currentMessage"]
            ["userInputMessage"];
        let review = &requests[requests.len() - 1]["conversationState"]["currentMessage"]
            ["userInputMessage"];
        assert_eq!(main["modelId"], TERRA);
        assert_eq!(review["modelId"], if stream { OTHER } else { TERRA });
        assert!(review["userInputMessageContext"]["tools"]
            .as_array()
            .is_none_or(Vec::is_empty));
        let content = review["content"].as_str().unwrap();
        assert!(
            content.contains(r#""command":"ls""#) && content.contains(r#""command":"pwd""#),
            "{content}"
        );
    }
    daemon.stop().await;
}

#[tokio::test]
async fn review_requires_client_opt_in_and_fails_closed() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    let (daemon, port, mock) = fixture().await;
    for (agent, beta, prompt) in [
        ("other-client", BETA, "list files"),
        (CLAUDE, "other-beta", "list files"),
        (CLAUDE, BETA, "no-safeguard"),
    ] {
        assert!(request(&daemon, port, true, agent, beta, prompt)
            .await
            .is_null());
    }
    assert_eq!(
        request(&daemon, port, false, CLAUDE, BETA, "no-tools").await,
        json!({})
    );
    assert_eq!(generations(&mock).await.len(), 4);
    let bad = request(&daemon, port, true, CLAUDE, BETA, "bad-output").await;
    assert_eq!(
        bad["call_1"],
        json!({"type":"unavailable","reason":"error"}),
        "{bad}"
    );
    model_policy::configure(&daemon, |cfg| cfg.claude_code.auto_mode.timeout_secs = 1).await;
    let slow = request(&daemon, port, false, CLAUDE, BETA, "slow-review").await;
    assert_eq!(
        slow["call_2"],
        json!({"type":"unavailable","reason":"timeout"}),
        "{slow}"
    );
    model_policy::configure(&daemon, |cfg| cfg.claude_code.auto_mode.enabled = false).await;
    assert!(request(&daemon, port, true, CLAUDE, BETA, "list files")
        .await
        .is_null());
    assert_eq!(generations(&mock).await.len(), 9);
    daemon.stop().await;
}

#[tokio::test]
async fn reviewer_respects_key_scope_and_disabled_models_without_falling_back() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    let (daemon, port, mock) = fixture().await;
    for key_restricted in [true, false] {
        model_policy::configure(&daemon, |cfg| {
            cfg.claude_code.auto_mode.classifier_model = OTHER.into();
            if key_restricted {
                cfg.api_key[0].allowed_models = vec!["claude*".into(), TERRA.into()];
            } else {
                cfg.api_key[0].allowed_models.clear();
                cfg.models.disabled = vec![OTHER.into()];
            }
        })
        .await;
        let verdicts = request(&daemon, port, false, CLAUDE, BETA, "list files").await;
        assert_eq!(verdicts["call_1"]["type"], "unavailable", "{verdicts}");
    }
    assert_eq!(generations(&mock).await.len(), 2);
    daemon.stop().await;
}

#[tokio::test]
async fn review_uses_only_the_effective_conversation_after_compaction() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    let (daemon, port, mock) = fixture().await;
    let verdicts = request(&daemon, port, true, CLAUDE, BETA, "after-compaction").await;
    assert_eq!(verdicts["call_1"]["outcome"], "not_flagged", "{verdicts}");
    let requests = generations(&mock).await;
    assert_eq!(requests.len(), 2);
    for wire in requests {
        let text = wire.to_string();
        assert!(text.contains("current-user-intent"));
        assert!(
            !text.contains("discarded-user-intent"),
            "discarded user input was forwarded"
        );
    }
    daemon.stop().await;
}

#[tokio::test]
async fn review_distinguishes_masked_actions_from_masked_history() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    let (daemon, port, mock) = fixture().await;
    let verdicts = request(&daemon, port, true, CLAUDE, BETA, "masked-action").await;
    assert_eq!(generations(&mock).await.len(), 1);
    assert_eq!(verdicts["call_1"]["type"], "unavailable", "{verdicts}");
    assert_eq!(verdicts["call_2"]["type"], "unavailable", "{verdicts}");
    let verdicts = request(&daemon, port, false, CLAUDE, BETA, "masked-history").await;
    let requests = generations(&mock).await;
    assert_eq!(requests.len(), 3);
    let text = requests[2]["conversationState"]["currentMessage"]["userInputMessage"]["content"]
        .as_str()
        .unwrap();
    assert!(text.contains("__CROSSLANE_SECRET_"));
    assert!(!text.contains("Example-Credential-123456"));
    assert_eq!(verdicts["call_1"]["outcome"], "not_flagged", "{verdicts}");
    let verdicts = request(&daemon, port, true, CLAUDE, BETA, "rule-roots").await;
    assert_eq!(verdicts["call_1"]["outcome"], "not_flagged", "{verdicts}");
    let requests = generations(&mock).await;
    let text = requests.last().unwrap()["conversationState"]["currentMessage"]["userInputMessage"]
        ["content"]
        .as_str()
        .unwrap();
    let data: Value = serde_json::from_str(text).unwrap();
    assert_eq!(data["pending"][0]["input"]["command"], "ls /work/project");
    let roots = &data["environment"]["rule_roots"];
    assert_eq!(
        roots["host"],
        json!({"source":"hostCredential","path":"/work/project"})
    );
    assert_eq!(roots["other_sources"]["session"], "/work/project");
    let verdicts = request(&daemon, port, false, CLAUDE, BETA, "masked-rule-roots").await;
    assert_eq!(verdicts["call_1"]["type"], "unavailable", "{verdicts}");
    assert_eq!(generations(&mock).await.len(), requests.len() + 1);
    daemon.stop().await;
}

#[tokio::test]
async fn review_does_not_resend_evidence_after_authorization_changes() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    check_retry(None).await;
    check_retry(Some(|cfg| {
        cfg.api_key[0].allowed_models = vec!["claude*".into(), TERRA.into()];
    }))
    .await;
    check_retry(Some(|cfg| cfg.claude_code.auto_mode.enabled = false)).await;
}

async fn check_retry(revoke: Option<fn(&mut Config)>) {
    let (daemon, port, mock) = fixture().await;
    expect_ok(
        daemon
            .call(
                "account.import",
                json!({"accounts":[{
                    "id":"acc_66666666", "email":"second@example.com", "machine_id":"6".repeat(64),
                    "credentials":{"access_token":"second-token","region":"us-east-1",
                        "expires_at":4_000_000_000i64,"auth_method":"idc"},
                    "subscription":{"kind":"pro"}, "created_at":2
                }]}),
            )
            .await,
    );
    expect_ok(daemon.call("models", json!({})).await);
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .and(wiremock::matchers::body_string_contains(
            "independent tool safety reviewer",
        ))
        .respond_with(
            ResponseTemplate::new(429)
                .set_body_string("Too many requests")
                .set_delay(Duration::from_millis(1200)),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&mock)
        .await;
    model_policy::configure(&daemon, |cfg| {
        cfg.claude_code.auto_mode.classifier_model = OTHER.into();
    })
    .await;
    let (verdicts, _) = tokio::join!(
        request(&daemon, port, false, CLAUDE, BETA, "list files"),
        async {
            wait_for_review(&mock).await;
            if let Some(revoke) = revoke {
                model_policy::configure(&daemon, revoke).await;
            }
        }
    );
    if revoke.is_some() {
        assert_eq!(generations(&mock).await.len(), 2);
        assert_eq!(verdicts["call_1"]["type"], "unavailable", "{verdicts}");
    } else {
        assert_eq!(generations(&mock).await.len(), 3);
        assert_eq!(verdicts["call_1"]["outcome"], "not_flagged", "{verdicts}");
    }
    daemon.stop().await;
}

#[tokio::test]
async fn review_cannot_approve_after_classifier_permission_is_revoked() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    check_revoked_approval(|cfg| {
        cfg.api_key[0].allowed_models = vec!["claude*".into(), TERRA.into()];
    })
    .await;
    check_revoked_approval(|cfg| {
        cfg.provider = cfg.effective_providers();
        cfg.provider
            .iter_mut()
            .find(|p| p.id == "kiro")
            .unwrap()
            .enabled = false;
    })
    .await;
}

async fn check_revoked_approval(revoke: impl FnOnce(&mut Config)) {
    let (daemon, port, mock) = fixture().await;
    model_policy::configure(&daemon, |cfg| {
        cfg.claude_code.auto_mode.classifier_model = OTHER.into();
    })
    .await;
    let (verdicts, _) = tokio::join!(
        request(&daemon, port, false, CLAUDE, BETA, "pending-approval"),
        async {
            wait_for_review(&mock).await;
            model_policy::configure(&daemon, revoke).await;
        }
    );
    assert_eq!(verdicts["call_1"]["type"], "unavailable", "{verdicts}");
    assert_eq!(generations(&mock).await.len(), 2);
    daemon.stop().await;
}

async fn wait_for_review(mock: &MockServer) {
    tokio::time::timeout(Duration::from_secs(6), async {
        while generations(mock).await.len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_full_review_gate_does_not_dispatch_or_approve_more_tools() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    let (daemon, port, mock) = fixture().await;
    model_policy::configure(&daemon, |cfg| {
        cfg.pool.max_concurrent_per_account = 2;
        cfg.claude_code.auto_mode.max_concurrency = 1;
        cfg.claude_code.auto_mode.timeout_secs = 2;
    })
    .await;
    let (slow, other) = tokio::join!(
        request(&daemon, port, true, CLAUDE, BETA, "slow-review"),
        async {
            wait_for_review(&mock).await;
            request(&daemon, port, false, CLAUDE, BETA, "list files").await
        }
    );
    assert_eq!(slow["call_1"]["reason"], "timeout", "{slow}");
    assert_eq!(
        other["call_1"],
        json!({"type":"unavailable","reason":"error"}),
        "{other}"
    );
    assert_eq!(generations(&mock).await.len(), 3);
    let after = request(&daemon, port, true, CLAUDE, BETA, "list files").await;
    assert_eq!(after["call_1"]["outcome"], "not_flagged", "{after}");
    daemon.stop().await;
}
