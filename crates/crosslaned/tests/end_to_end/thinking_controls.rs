use super::*;
use serde_json::{json, Value};

async fn post_thinking_request(
    client: &reqwest::Client,
    daemon: &Daemon,
    port: u16,
    route: &str,
    request: &Value,
) -> reqwest::Response {
    client
        .post(format!("http://127.0.0.1:{port}/v1/{route}"))
        .bearer_auth(daemon.api_key.as_deref().unwrap())
        .header("x-api-key", daemon.api_key.as_deref().unwrap())
        .header("anthropic-version", "2023-06-01")
        .header(
            "user-agent",
            if route.starts_with("messages") {
                "claude-cli/2.1.235 (external, e2e)"
            } else {
                "codex_cli_rs/0.1.0"
            },
        )
        .json(request)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn thinking_markup_survives_interleaved_usage_across_http_protocols() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    let mock = MockServer::start().await;
    mount_context_alignment_models(&mock).await;
    let literal = "`<thinking>` example\n```xml\n<thinking>\n<tool_use>literal</tool_use>\n<tool_use name=\"example\">\n```\n";
    let text = format!("{literal}before <thinking>private reasoning</thinking>after");
    let mut upstream_body =
        event_stream_frame("assistantResponseEvent", json!({"content":literal}));
    for character in text[literal.len()..].chars() {
        upstream_body.extend(event_stream_frame(
            "assistantResponseEvent",
            json!({"content":character.to_string()}),
        ));
        upstream_body.extend(event_stream_frame("usageEvent", json!({"inputTokens":10})));
    }
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/vnd.amazon.eventstream")
                .set_body_bytes(upstream_body),
        )
        .expect(12)
        .mount(&mock)
        .await;
    let port = unused_tcp_port();
    let daemon =
        Daemon::start_http(port, &format!("{}/generateAssistantResponse", mock.uri())).await;
    import_context_alignment_account(&daemon, 0.0).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    for enabled in [false, true] {
        for stream in [false, true] {
            for route in ["messages", "chat/completions", "responses"] {
                let mut request = json!({"model":"source-large", "stream":stream});
                if route == "responses" {
                    request["input"] = json!("Explain the tags.");
                    request["max_output_tokens"] = json!(4096);
                    if enabled {
                        request["reasoning"] = json!({"effort":"high"});
                    }
                } else {
                    request["messages"] = json!([{"role":"user","content":"Explain the tags."}]);
                    request["max_tokens"] = json!(4096);
                    request["thinking"] = if enabled {
                        json!({"type":"enabled","budget_tokens":1024})
                    } else {
                        json!({"type":"disabled"})
                    };
                }
                let response = post_thinking_request(&client, &daemon, port, route, &request).await;
                let status = response.status();
                let body = response.text().await.unwrap();
                let context = format!("route={route}, stream={stream}, thinking={enabled}: {body}");
                assert_eq!(status, reqwest::StatusCode::OK, "{context}");
                let actual: String = if stream {
                    let events = body
                        .lines()
                        .filter_map(|line| line.strip_prefix("data: "))
                        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                        .collect::<Vec<_>>();
                    let complete = match route {
                        "messages" => events.iter().any(|event| event["type"] == "message_stop"),
                        "responses" => events
                            .iter()
                            .any(|event| event["type"] == "response.completed"),
                        _ => body.contains("data: [DONE]"),
                    };
                    assert!(complete, "{context}");
                    events
                        .iter()
                        .filter_map(|event| match route {
                            "messages" => event.pointer("/delta/text").and_then(Value::as_str),
                            "responses" => (event["type"] == "response.output_text.delta")
                                .then(|| event["delta"].as_str())
                                .flatten(),
                            _ => event
                                .pointer("/choices/0/delta/content")
                                .and_then(Value::as_str),
                        })
                        .collect()
                } else {
                    let response: Value = serde_json::from_str(&body).unwrap();
                    match route {
                        "messages" => response["content"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter_map(|block| block["text"].as_str())
                            .collect(),
                        "responses" => response["output"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter_map(|item| item["content"].as_array())
                            .flatten()
                            .filter_map(|block| block["text"].as_str())
                            .collect(),
                        _ => response["choices"][0]["message"]["content"]
                            .as_str()
                            .unwrap()
                            .to_owned(),
                    }
                };
                assert_eq!(
                    actual,
                    if enabled {
                        text.clone()
                    } else {
                        format!("{literal}before after")
                    },
                    "{context}"
                );
            }
        }
    }
    daemon.stop().await;
}

#[tokio::test]
async fn haiku_without_native_controls_succeeds_while_supported_models_keep_thinking() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ListAvailableModels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models":[
            {"modelId":"claude-haiku-4.5", "additionalModelRequestFieldsSchema":null},
            {"modelId":"claude-sonnet-4.6", "additionalModelRequestFieldsSchema":{
                "type":"object", "properties":{
                    "thinking":{"type":"object","properties":{
                        "type":{"enum":["adaptive","disabled"]},
                        "display":{"enum":["summarized","omitted"]}
                    }},
                    "output_config":{"properties":{"effort":{"enum":["low","medium","high","max"]}}}
                }
            }}
        ]})))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(|request: &wiremock::Request| {
            let payload: Value = serde_json::from_slice(&request.body).unwrap();
            let model = payload["conversationState"]["currentMessage"]["userInputMessage"]
                ["modelId"]
                .as_str()
                .unwrap();
            if model == "claude-haiku-4.5" && payload.get("additionalModelRequestFields").is_some()
            {
                // Match the real AmazonQ rejection, including null/empty objects.
                return ResponseTemplate::new(400).set_body_json(json!({
                    "message":"additionalModelRequestFields is not supported for this model",
                    "reason":"REQUEST_BODY_INVALID"
                }));
            }
            if model == "claude-sonnet-4.6" {
                assert_eq!(
                    payload["additionalModelRequestFields"]["thinking"]["type"],
                    "adaptive"
                );
                assert_eq!(
                    payload["additionalModelRequestFields"]["output_config"]["effort"],
                    "low"
                );
            }
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/vnd.amazon.eventstream")
                .set_body_bytes(generation_body("pong"))
        })
        .expect(12)
        .mount(&mock)
        .await;
    let port = unused_tcp_port();
    let daemon =
        Daemon::start_http(port, &format!("{}/generateAssistantResponse", mock.uri())).await;
    expect_ok(daemon.call("account.import", json!({"accounts":[{
        "id":"acc_55555555", "email":"thinking@example.com", "machine_id":"5".repeat(64),
        "credentials":{"access_token":"thinking-test-token", "region":"us-east-1",
            "expires_at":4_000_000_000i64, "auth_method":"idc"},
        "usage":{"current":0.0,"limit":100.0,"percent_used":0.0,"updated_at":1}, "created_at":1
    }]})).await);
    assert_eq!(
        expect_ok(daemon.call("models", json!({})).await)
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let client = reqwest::Client::new();
    for model in ["claude-haiku-4-5-20251001", "claude-sonnet-4-6"] {
        for stream in [false, true] {
            for route in ["messages", "chat/completions", "responses"] {
                let mut request = json!({"model":model,"stream":stream});
                if route == "responses" {
                    request["input"] = json!("Reply pong only");
                    request["max_output_tokens"] = json!(4096);
                    request["reasoning"] = json!({"effort":"low"});
                } else {
                    request["messages"] = json!([{"role":"user","content":"Reply pong only"}]);
                    request["max_tokens"] = json!(4096);
                    request["thinking"] = json!({"type":"enabled","budget_tokens":1024});
                }
                let response = post_thinking_request(&client, &daemon, port, route, &request).await;
                let status = response.status();
                let body = response.text().await.unwrap();
                assert_eq!(
                    status,
                    reqwest::StatusCode::OK,
                    "{route} {model} stream={stream}: {body}"
                );
                assert!(body.contains("pong"), "{body}");
                assert!(!body.contains("upstream_unavailable"), "{body}");
            }
        }
    }
    let requests = mock.received_requests().await.unwrap();
    let generations: Vec<Value> = requests
        .iter()
        .filter(|request| request.url.path() == "/generateAssistantResponse")
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect();
    assert_eq!(
        generations.len(),
        12,
        "No field-removal retries should be needed"
    );
    for (index, payload) in generations.iter().enumerate() {
        let expected_model = if index < 6 {
            "claude-haiku-4.5"
        } else {
            "claude-sonnet-4.6"
        };
        assert_eq!(
            payload["conversationState"]["currentMessage"]["userInputMessage"]["modelId"],
            expected_model
        );
        assert_eq!(
            payload.get("additionalModelRequestFields").is_some(),
            index >= 6
        );
    }
    daemon.stop().await;
}

const TERRA: &str = "gpt-5.6-terra";
const CLIENT_MODEL: &str = "claude-opus-5-6";

async fn mapped_terra(mock: &MockServer) -> (Daemon, u16) {
    let schema = json!({"properties":{"reasoning":{"properties":{"effort":{
        "enum":["none","low","medium","high","xhigh","max"]
    }}}}});
    mapped_kiro(
        mock,
        TERRA,
        schema,
        ModelMappingRule {
            name: "claude-to-terra".into(),
            source_models: vec!["claude-*".into()],
            target_models: vec![TERRA.into()],
            ..Default::default()
        },
    )
    .await
}

async fn mapped_kiro(
    mock: &MockServer,
    model: &str,
    schema: Value,
    rule: ModelMappingRule,
) -> (Daemon, u16) {
    Mock::given(method("GET"))
        .and(path("/ListAvailableModels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models":[
            {"modelId":model,"additionalModelRequestFieldsSchema":schema}
        ]})))
        .mount(mock)
        .await;
    let port = unused_tcp_port();
    let daemon =
        Daemon::start_http(port, &format!("{}/generateAssistantResponse", mock.uri())).await;
    model_policy::configure(&daemon, |config| config.model_mapping.push(rule)).await;
    expect_ok(
        daemon
            .call(
                "account.import",
                json!({"accounts":[{
                    "id":"acc_55555555", "email":"terra@example.com", "machine_id":"5".repeat(64),
                    "credentials":{"access_token":"terra-test-token","region":"us-east-1",
                        "expires_at":4_000_000_000i64,"auth_method":"idc"},
                    "subscription":{"kind":"pro"}, "created_at":1
                }]}),
            )
            .await,
    );
    let models = expect_ok(daemon.call("models", json!({})).await);
    assert_eq!(models[0]["modelId"], model);
    (daemon, port)
}

#[tokio::test]
async fn mapped_gpt_to_claude_thinking_uses_the_resolved_model_across_protocols() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    let mock = MockServer::start().await;
    let sonnet = "claude-sonnet-4.6";
    let schema = json!({"properties":{
        "thinking":{"properties":{
            "type":{"enum":["adaptive","disabled"]},
            "display":{"enum":["summarized","omitted"]}
        }},
        "output_config":{"properties":{"effort":{"enum":["low","medium","high","max"]}}}
    }});
    let (daemon, port) = mapped_kiro(
        &mock,
        sonnet,
        schema,
        ModelMappingRule {
            name: "gpt-to-claude".into(),
            source_models: vec!["gpt-*".into()],
            target_models: vec![sonnet.into()],
            ..Default::default()
        },
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(move |call: &wiremock::Request| {
            let wire: Value = serde_json::from_slice(&call.body).unwrap();
            let user = &wire["conversationState"]["currentMessage"]["userInputMessage"];
            let prompt = user["content"].as_str().unwrap();
            assert_eq!(user["modelId"], sonnet);
            assert!(!prompt.contains("<thinking>"));
            if prompt.ends_with("disabled") || prompt.ends_with("denied") {
                assert!(wire.get("additionalModelRequestFields").is_none());
            } else {
                assert_eq!(
                    wire["additionalModelRequestFields"],
                    json!({
                        "thinking":{"type":"adaptive","display":"summarized"},
                        "output_config":{"effort":"high"}
                    })
                );
            }
            // Send unsolicited text even on opt-out to exercise the response filter.
            let mut events = Vec::new();
            if !prompt.ends_with("empty") {
                let text = if prompt.ends_with("dots") {
                    "..."
                } else {
                    "native summary"
                };
                events.extend(event_stream_frame(
                    "reasoningContentEvent",
                    json!({
                        "text":text,"signature":"signed-by-upstream"
                    }),
                ));
            }
            events.extend(generation_body("answer"));
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/vnd.amazon.eventstream")
                .set_body_bytes(events)
        })
        .expect(48)
        .mount(&mock)
        .await;
    let client = reqwest::Client::new();
    let alias = "claude-sonnet-4-6";
    for (target, case) in [
        (sonnet, "native"),
        (sonnet, "hidden"),
        (alias, "native"),
        (alias, "dots"),
        (alias, "empty"),
        (alias, "hidden"),
        (alias, "disabled"),
        (alias, "denied"),
    ] {
        if target == alias && matches!(case, "native" | "denied") {
            model_policy::configure(&daemon, |config| {
                config.model_mapping.last_mut().unwrap().target_models = vec![target.into()];
                config.features.thinking_output_format =
                    crosslane_core::config::ThinkingOutputFormat::Openai;
                if case == "denied" {
                    config.model_thinking_mode.insert(sonnet.into(), false);
                }
            })
            .await;
        }
        for stream in [false, true] {
            for route in ["messages", "chat/completions", "responses"] {
                let request = mapped_gpt_request(route, case, stream);
                let response = post_thinking_request(&client, &daemon, port, route, &request).await;
                let status = response.status();
                let body = response.text().await.unwrap();
                let context = format!("{route} target={target} {case} stream={stream}: {body}");
                assert_eq!(status, 200, "{context}");
                assert!(
                    body.contains(TERRA) && !body.contains("claude-sonnet"),
                    "{context}"
                );
                assert!(body.contains("answer"), "{context}");
                assert_eq!(
                    body.contains("native summary"),
                    case == "native",
                    "{context}"
                );
                assert_eq!(
                    body.contains("..."),
                    case == "dots" && route != "responses",
                    "{context}"
                );
                assert_eq!(
                    body.contains("signed-by-upstream"),
                    route == "messages" && matches!(case, "native" | "dots" | "hidden"),
                    "{context}"
                );
                if case == "native" {
                    let expected = match route {
                        "messages" if stream => "thinking_delta",
                        "messages" => r#""thinking":"native summary""#,
                        "responses" if stream => "response.reasoning_summary_part.added",
                        "responses" => r#""type":"summary_text""#,
                        _ if target == sonnet => "<thinking>native summary",
                        _ => r#""reasoning_content":"native summary""#,
                    };
                    assert!(body.contains(expected), "{context}");
                } else if route == "responses" {
                    assert!(!body.contains(r#""type":"reasoning""#), "{context}");
                } else if route == "chat/completions" {
                    assert!(!body.contains("<thinking></thinking>"), "{context}");
                    if case == "hidden" {
                        assert!(
                            !body.contains("<thinking>") && !body.contains("reasoning_content"),
                            "{context}"
                        );
                    }
                }
            }
        }
    }
    daemon.stop().await;
}

fn mapped_gpt_request(route: &str, case: &str, stream: bool) -> Value {
    let effort = if case == "disabled" { "none" } else { "high" };
    if route == "responses" {
        let summary = if case == "hidden" { "none" } else { "auto" };
        return json!({"model":TERRA,"stream":stream,"store":false,"input":case,
            "reasoning":{"effort":effort,"summary":summary}});
    }
    let mut request = json!({"model":TERRA,"stream":stream,"max_tokens":4096,
        "messages":[{"role":"user","content":case}]});
    if case == "hidden" {
        request["thinking"] = json!({"type":"adaptive","display":"omitted"});
    } else if route.starts_with("messages") {
        request["thinking"] = if case == "disabled" {
            json!({"type":"disabled"})
        } else {
            json!({"type":"adaptive"})
        };
    } else {
        request["reasoning_effort"] = json!(effort);
    }
    request
}

#[tokio::test]
async fn direct_and_mapped_terra_count_tokens_include_the_hint_only_for_ordinary_generation() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    let mock = MockServer::start().await;
    let (daemon, port) = mapped_terra(&mock).await;
    let client = reqwest::Client::new();
    let prompts = [
        ("Please summarize this conversation.", false),
        (
            concat!(
                "Your task is to create a detailed summary of the conversation so far, ",
                "preserving requirements. Return <summary>...</summary>."
            ),
            true,
        ),
    ];
    for model in [CLIENT_MODEL, TERRA] {
        for (prompt, compaction) in prompts {
            let mut counts = Vec::new();
            for mode in ["disabled", "adaptive"] {
                let request = json!({"model":model, "max_tokens":8192,
                "messages":[{"role":"user","content":prompt}],
                "thinking":{"type":mode}});
                let response = post_thinking_request(
                    &client,
                    &daemon,
                    port,
                    "messages/count_tokens",
                    &request,
                )
                .await;
                let status = response.status();
                let body: Value = response.json().await.unwrap();
                assert_eq!(status, 200, "{body}");
                counts.push(body["input_tokens"].as_u64().unwrap());
            }
            if compaction {
                assert_eq!(counts[0], counts[1], "{prompt}");
            } else {
                assert!(counts[1] > counts[0], "{model} {prompt}: {counts:?}");
            }
        }
    }
    daemon.stop().await;
}

async fn terra_messages(daemon: &Daemon, port: u16, request: &Value, status: u16) -> String {
    let response = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .header("x-api-key", daemon.api_key.as_deref().unwrap())
        .header("anthropic-version", "2023-06-01")
        .header("user-agent", "claude-cli/2.1.235 (external, e2e)")
        .json(request)
        .send()
        .await
        .unwrap();
    assert!(!format!("{:?}", response.headers())
        .to_ascii_lowercase()
        .contains(TERRA));
    let actual = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(actual, status, "{body}");
    if request["model"] != TERRA {
        assert!(!body.to_ascii_lowercase().contains(TERRA), "{body}");
    }
    assert!(!body.contains("claude-to-terra"), "{body}");
    body
}

#[tokio::test]
async fn mapped_terra_thinking_round_trips_unsigned_native_summaries() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    let mock = MockServer::start().await;
    let (daemon, port) = mapped_terra(&mock).await;
    let mut events = event_stream_frame("reasoningContentEvent", json!({"text":"summary"}));
    events.extend(generation_body("answer"));
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/vnd.amazon.eventstream")
                .set_body_bytes(events),
        )
        .expect(3)
        .mount(&mock)
        .await;
    let mut request = json!({
        "model":CLIENT_MODEL,"max_tokens":8192,"thinking":{"type":"adaptive","display":"updates"},
        "output_config":{"effort":"high"},"messages":[{"role":"user","content":"first"}]
    });
    let body = terra_messages(&daemon, port, &request, 200).await;
    let result: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(result["model"], CLIENT_MODEL);
    assert_eq!(result["type"], "message");
    assert_eq!(result["stop_reason"], "end_turn");
    assert!(result.get("reasoning").is_none());
    assert_eq!(
        result["content"],
        json!([
            {"type":"thinking","thinking":"summary","signature":""},
            {"type":"text","text":"answer"}
        ])
    );
    request["messages"].as_array_mut().unwrap().extend([
        json!({"role":"assistant","content":result["content"]}),
        json!({"role":"user","content":"follow up"}),
    ]);
    request["stream"] = json!(true);
    let sse = terra_messages(&daemon, port, &request, 200).await;
    assert!(
        sse.contains(r#""thinking":"summary""#) && sse.contains("thinking_delta"),
        "{sse}"
    );
    assert!(!sse.contains("signature_delta") && !sse.contains("<thinking>"));
    let start = sse
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .find(|event| event["type"] == "message_start")
        .unwrap();
    assert_eq!(start["message"]["model"], CLIENT_MODEL);
    assert!(!sse.contains("reasoning_content"));
    request["thinking"] = json!({"type":"disabled"});
    let disabled = terra_messages(&daemon, port, &request, 200).await;
    assert!(!disabled.contains("summary") && !disabled.contains("thinking_delta"));
    let requests = mock.received_requests().await.unwrap();
    for (index, call) in requests.iter().filter(|r| r.method == "POST").enumerate() {
        let wire: Value = serde_json::from_slice(&call.body).unwrap();
        assert_eq!(
            wire["conversationState"]["currentMessage"]["userInputMessage"]["modelId"],
            TERRA
        );
        assert!(!wire["conversationState"]["history"]
            .to_string()
            .contains("summary"));
        let current = wire["conversationState"]["currentMessage"]["userInputMessage"]["content"]
            .as_str()
            .unwrap();
        assert_eq!(
            current.matches("<thinking>").count(),
            usize::from(index < 2)
        );
        if index < 2 {
            assert_eq!(
                wire["additionalModelRequestFields"],
                json!({"reasoning":{"effort":"high"}})
            );
        } else {
            assert!(wire.get("additionalModelRequestFields").is_none());
        }
    }
    daemon.stop().await;
}

#[tokio::test]
async fn mapped_terra_thinking_keeps_signatures_scoped_to_their_own_round() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    let mock = MockServer::start().await;
    let (daemon, port) = mapped_terra(&mock).await;
    model_policy::configure(&daemon, |config| config.features.auto_continue_rounds = 1).await;
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(|call: &wiremock::Request| {
            let wire: Value = serde_json::from_slice(&call.body).unwrap();
            let prompt = wire["conversationState"]["currentMessage"]["userInputMessage"]["content"]
                .as_str().unwrap();
            let mut frames = if prompt.ends_with("first turn") {
                let native = if prompt.ends_with("native first turn") { "first summary" } else { "..." };
                let mut frames = event_stream_frame("reasoningContentEvent",
                    json!({"text":native,"signature":"first-sig"}));
                frames.extend(event_stream_frame("assistantResponseEvent",
                    json!({"content":"<thinking>overview</thinking>"})));
                if prompt.ends_with("text before first turn") {
                    frames.extend(event_stream_frame("assistantResponseEvent",json!({"content":"working"})));
                }
                frames.extend(event_stream_frame("toolUseEvent",
                    json!({"toolUseId":"internal-step","name":"internal_step","input":"{}","stop":true})));
                frames
            } else {
                let mut frames = event_stream_frame("reasoningContentEvent",
                    json!({"text":"final summary","signature":"second-sig"}));
                frames.extend(event_stream_frame("assistantResponseEvent",json!({"content":"answer"})));
                frames
            };
            frames.extend(event_stream_frame("messageMetadataEvent", json!({
                "usage":{"inputTokens":100,"outputTokens":20,"creditsConsumed":0.01}
            })));
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/vnd.amazon.eventstream")
                .set_body_bytes(frames)
        })
        .expect(12)
        .mount(&mock).await;
    for (prompt, has_text) in [
        ("first turn", false),
        ("text before first turn", true),
        ("native first turn", false),
    ] {
        for stream in [false, true] {
            let request = json!({
                "model":CLIENT_MODEL,"max_tokens":8192,"stream":stream,
                "thinking":{"type":"adaptive"},"messages":[{"role":"user","content":prompt}]
            });
            let body = terra_messages(&daemon, port, &request, 200).await;
            let blocks = if stream {
                let mut blocks = Vec::new();
                for event in body
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .map(|line| serde_json::from_str::<Value>(line).unwrap())
                {
                    if event["type"] == "content_block_start" {
                        blocks.push(event["content_block"].clone());
                    } else if event["type"] == "content_block_delta" {
                        let i = event["index"].as_u64().unwrap() as usize;
                        for field in ["thinking", "signature", "text"] {
                            if let Some(part) = event["delta"][field].as_str() {
                                blocks[i][field] = json!(format!(
                                    "{}{part}",
                                    blocks[i][field].as_str().unwrap_or_default()
                                ));
                            }
                        }
                    }
                }
                Value::Array(blocks)
            } else {
                serde_json::from_str::<Value>(&body).unwrap()["content"].clone()
            };
            let first = if prompt == "native first turn" {
                json!({"type":"thinking","thinking":"first summary","signature":"first-sig"})
            } else {
                json!({"type":"thinking","thinking":"overview","signature":""})
            };
            let mut expected = vec![first];
            if has_text {
                expected.push(json!({"type":"text","text":"working"}));
            }
            expected.extend([
                json!({"type":"thinking","thinking":"final summary","signature":"second-sig"}),
                json!({"type":"text","text":"answer"}),
            ]);
            assert_eq!(blocks, Value::Array(expected), "{body}");
        }
    }
    daemon.stop().await;
}

#[tokio::test]
async fn mapped_gpt_errors_hide_the_kiro_target_in_all_protocols() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    let mock = MockServer::start().await;
    let sonnet = "claude-sonnet-4.6";
    let (daemon, port) = mapped_kiro(
        &mock,
        sonnet,
        Value::Null,
        ModelMappingRule {
            name: "gpt-to-claude".into(),
            source_models: vec!["gpt-*".into()],
            target_models: vec![sonnet.into()],
            ..Default::default()
        },
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(|call: &wiremock::Request| {
            let wire: Value = serde_json::from_slice(&call.body).unwrap();
            let message = json!({"message":"Invalid request for model claude-sonnet-4.6"});
            if wire["conversationState"]["currentMessage"]["userInputMessage"]["content"]
                .as_str()
                .unwrap()
                .ends_with("late")
            {
                let mut frames = event_stream_frame(
                    "assistantResponseEvent",
                    json!({"content":"partial answer"}),
                );
                frames.extend(event_stream_frame("validationError", message));
                return ResponseTemplate::new(200)
                    .insert_header("content-type", "application/vnd.amazon.eventstream")
                    .set_body_bytes(frames);
            }
            ResponseTemplate::new(400).set_body_json(message)
        })
        .expect(12)
        .mount(&mock)
        .await;
    let client = reqwest::Client::new();
    for stage in ["early", "late", "policy"] {
        if stage == "policy" {
            model_policy::configure(&daemon, |config| {
                config.models.disabled = vec![sonnet.into()]
            })
            .await;
        }
        for route in [
            "messages",
            "chat/completions",
            "responses",
            "messages/count_tokens",
        ] {
            if route == "messages/count_tokens" && stage != "policy" {
                continue;
            }
            for stream in [false, true] {
                if route == "messages/count_tokens" && stream {
                    continue;
                }
                let request = mapped_gpt_request(route, stage, stream);
                let response = post_thinking_request(&client, &daemon, port, route, &request).await;
                let body = response.text().await.unwrap();
                let context = format!("{route} {stage} stream={stream}: {body}");
                assert!(
                    body.contains("error") || body.contains("response.failed"),
                    "{context}"
                );
                assert!(!body.contains(sonnet), "{context}");
                if stage == "policy" {
                    assert!(body.contains("model_disabled"), "{context}");
                } else if stage == "late" && stream {
                    assert!(body.contains("partial answer"), "{context}");
                }
                if body.contains("Invalid request for model") {
                    assert!(
                        body.contains(&format!("Invalid request for model {TERRA}")),
                        "{context}"
                    );
                }
            }
        }
    }
    daemon.stop().await;
}

#[tokio::test]
async fn mapped_terra_errors_keep_the_client_model_in_json_and_sse() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    let mock = MockServer::start().await;
    let (daemon, port) = mapped_terra(&mock).await;
    let failure = "Invalid request for model GPT-5.6-Terra";
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"message":failure})))
        .mount(&mock)
        .await;
    for stream in [false, true] {
        let request = json!({
            "model":CLIENT_MODEL,"max_tokens":8192,"stream":stream,
            "thinking":{"type":"adaptive"},"messages":[{"role":"user","content":"test"}]
        });
        let status = if cfg!(feature = "crs") && stream {
            200
        } else {
            400
        };
        let body = terra_messages(&daemon, port, &request, status).await;
        assert!(
            body.contains("invalid_request_error") && body.contains(CLIENT_MODEL),
            "{body}"
        );
    }
    daemon.stop().await;
}

#[tokio::test]
async fn mapped_terra_thinking_preserves_short_text_and_opaque_content_separately() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    let mock = MockServer::start().await;
    let (daemon, port) = mapped_terra(&mock).await;
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(|call: &wiremock::Request| {
            let wire: Value = serde_json::from_slice(&call.body).unwrap();
            assert_eq!(
                wire["additionalModelRequestFields"],
                json!({"reasoning":{"effort":"high"}})
            );
            let mut frames = Vec::new();
            if wire["conversationState"]["currentMessage"]["userInputMessage"]["content"]
                .as_str()
                .unwrap()
                .ends_with("short")
            {
                frames.extend(event_stream_frame(
                    "reasoningContentEvent",
                    json!({"text":"...","signature":"opaque-signature"}),
                ));
            }
            for data in ["YWJj", "ZA=="] {
                frames.extend(event_stream_frame(
                    "reasoningContentEvent",
                    json!({"redactedContent":data}),
                ));
            }
            frames.extend(generation_body("answer"));
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/vnd.amazon.eventstream")
                .set_body_bytes(frames)
        })
        .mount(&mock)
        .await;
    for stream in [false, true] {
        for (content, display, visible) in [
            ("short", "summarized", true),
            ("short", "omitted", false),
            ("empty", "summarized", false),
        ] {
            let request = json!({
                "model":CLIENT_MODEL,"max_tokens":8192,"stream":stream,
                "thinking":{"type":"adaptive","display":display},"messages":[{"role":"user","content":content}]
            });
            let body = terra_messages(&daemon, port, &request, 200).await;
            assert_eq!(body.contains(r#""thinking":"...""#), visible, "{body}");
            assert_eq!(
                body.contains("opaque-signature"),
                content == "short",
                "{body}"
            );
            assert_eq!(body.matches("redacted_thinking").count(), 2, "{body}");
            assert!(
                body.contains(r#""data":"YWJj""#) && body.contains(r#""data":"ZA==""#),
                "{body}"
            );
            if content == "empty" {
                assert!(
                    !body.contains(r#""type":"thinking""#) && !body.contains("thinking_delta"),
                    "{body}"
                );
            }
            assert!(body.contains("answer"));
        }
    }
    daemon.stop().await;
}

#[tokio::test]
async fn mapped_terra_keeps_the_original_alias_on_late_stream_errors() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    let mock = MockServer::start().await;
    let (daemon, port) = mapped_terra(&mock).await;
    let mut events = event_stream_frame(
        "assistantResponseEvent",
        json!({"content":"partial answer"}),
    );
    events.extend(event_stream_frame(
        "validationError",
        json!({"message":"Invalid request for model gpt-5.6-terra"}),
    ));
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/vnd.amazon.eventstream")
                .set_body_bytes(events),
        )
        .mount(&mock)
        .await;
    let request = json!({
        "model":CLIENT_MODEL,"max_tokens":8192,"stream":true,
        "thinking":{"type":"adaptive"},"messages":[{"role":"user","content":"test"}]
    });
    let body = terra_messages(&daemon, port, &request, 200).await;
    assert!(
        body.contains("partial answer") && body.contains("event: error"),
        "{body}"
    );
    assert!(
        body.contains("Invalid request for model claude-opus-5-6"),
        "{body}"
    );
    daemon.stop().await;
}

// This order was observed on Terra. A client that only looks at the last
// thinking block must see the public summary even when the signature is last.
fn answer_with_late_marker() -> Vec<u8> {
    let mut frames = event_stream_frame("assistantResponseEvent", json!({"content":"最终回答"}));
    frames.extend(event_stream_frame(
        "reasoningContentEvent",
        json!({"text":"…","signature":"native-sig"}),
    ));
    frames.extend(event_stream_frame(
        "messageMetadataEvent",
        json!({"usage":{"inputTokens":100,"outputTokens":20}}),
    ));
    frames
}

#[tokio::test]
async fn direct_and_mapped_terra_thinking_use_a_public_summary_when_native_text_is_missing() {
    let _http_guard = HTTP_TEST_LOCK.lock().await;
    let mock = MockServer::start().await;
    let (daemon, port) = mapped_terra(&mock).await;
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(|call: &wiremock::Request| {
            let wire: Value = serde_json::from_slice(&call.body).unwrap();
            let current = &wire["conversationState"]["currentMessage"]["userInputMessage"];
            assert_eq!(current["modelId"], TERRA);
            let prompt = current["content"].as_str().unwrap();
            assert_eq!(
                wire["additionalModelRequestFields"],
                json!({"reasoning":{"effort":"high"}})
            );
            assert_eq!(prompt.matches("<thinking>").count(), 1);
            let mut frames = Vec::new();
            if prompt.ends_with("dots") {
                for part in [".", ".."] {
                    frames.extend(event_stream_frame(
                        "reasoningContentEvent",
                        json!({"text":part}),
                    ));
                }
                frames.extend(event_stream_frame(
                    "reasoningContentEvent",
                    json!({"signature":"native-sig"}),
                ));
            } else if prompt.ends_with("native") {
                if prompt.ends_with("signed-then-native") {
                    frames.extend(event_stream_frame(
                        "reasoningContentEvent",
                        json!({"text":"…","signature":"placeholder-sig"}),
                    ));
                }
                frames.extend(event_stream_frame(
                    "reasoningContentEvent",
                    json!({"text":"已有摘要","signature":"native-sig"}),
                ));
            } else if prompt.ends_with("alternate") {
                frames.extend(event_stream_frame(
                    "reasoningContentEvent",
                    json!({"text":"...","content":"已有摘要","signature":"native-sig"}),
                ));
            }
            for part in ["<thi", "nking>先比较输入", "和输出。</think", "ing>\n"] {
                frames.extend(event_stream_frame(
                    "assistantResponseEvent",
                    json!({"content":part}),
                ));
            }
            if prompt.ends_with("late") {
                frames.extend(answer_with_late_marker());
            } else {
                frames.extend(generation_body("最终回答"));
            }
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/vnd.amazon.eventstream")
                .set_body_bytes(frames)
        })
        .expect(24)
        .mount(&mock)
        .await;
    for model in [CLIENT_MODEL, TERRA] {
        check_terra_summary(&daemon, port, model).await;
    }
    daemon.stop().await;
}

async fn check_terra_summary(daemon: &Daemon, port: u16, model: &str) {
    for stream in [false, true] {
        for kind in [
            "late",
            "dots",
            "empty",
            "native",
            "alternate",
            "signed-then-native",
        ] {
            let request = json!({
                "model":model,"max_tokens":8192,"stream":stream,
                "thinking":{"type":"adaptive","display":"updates"},
                "messages":[{"role":"user","content":kind}]
            });
            let body = terra_messages(daemon, port, &request, 200).await;
            assert!(
                !body.contains("<thinking>")
                    && !body.contains("</thinking>")
                    && !body.contains("..."),
                "{body}"
            );
            assert!(!body.contains("placeholder-sig"), "{body}");
            let has_native = matches!(kind, "native" | "alternate" | "signed-then-native");
            let summary = if has_native {
                "已有摘要"
            } else {
                "先比较输入和输出。"
            };
            assert_eq!(body.contains("native-sig"), has_native, "{kind}: {body}");
            if stream {
                let events: Vec<Value> = body
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .map(|data| serde_json::from_str(data).unwrap())
                    .collect();
                let start = events
                    .iter()
                    .find(|event| event["type"] == "message_start")
                    .unwrap();
                assert_eq!(start["message"]["model"], model);
                let deltas = |field: &str| {
                    events
                        .iter()
                        .filter_map(|event| event["delta"][field].as_str())
                        .collect::<String>()
                };
                assert_eq!(deltas("thinking"), summary, "{body}");
                assert_eq!(deltas("text"), "最终回答", "{body}");
                assert_eq!(
                    events
                        .iter()
                        .filter(|e| e["content_block"]["type"] == "thinking")
                        .count(),
                    1,
                    "{body}"
                );
                assert_eq!(body.contains("signature_delta"), has_native, "{body}");
                if has_native {
                    let index = |field: &str| {
                        events
                            .iter()
                            .find(|event| event["delta"][field].is_string())
                            .unwrap()["index"]
                            .as_u64()
                            .unwrap()
                    };
                    assert_eq!(index("thinking"), index("signature"), "{body}");
                }
                assert!(body.contains("event: message_stop"));
            } else {
                let reply: Value = serde_json::from_str(&body).unwrap();
                assert_eq!(reply["model"], model);
                let blocks = reply["content"].as_array().unwrap();
                assert_eq!(
                    blocks[0],
                    json!({"type":"thinking","thinking":summary,"signature":if has_native {"native-sig"} else {""} })
                );
                assert_eq!(
                    blocks.last().unwrap(),
                    &json!({"type":"text","text":"最终回答"})
                );
                assert_eq!(blocks.len(), 2);
            }
        }
    }
}

#[tokio::test]
#[ignore = "requires CROSSLANE_CLAUDE_CODE_BIN with --bare and --output-format stream-json"]
async fn real_claude_code_keeps_the_mapped_summary_as_the_last_thinking_block() {
    check_claude_code_summary(CLIENT_MODEL).await;
}

#[tokio::test]
#[ignore = "requires CROSSLANE_CLAUDE_CODE_BIN with --bare and --output-format stream-json"]
async fn real_claude_code_keeps_the_direct_gpt_summary_as_the_last_thinking_block() {
    check_claude_code_summary(TERRA).await;
}

async fn check_claude_code_summary(model: &str) {
    let _guard = HTTP_TEST_LOCK.lock().await;
    let cli = std::env::var("CROSSLANE_CLAUDE_CODE_BIN").unwrap();
    let isolated = tempfile::tempdir().unwrap();
    let mock = MockServer::start().await;
    let (daemon, port) = mapped_terra(&mock).await;
    let mut frames = event_stream_frame(
        "assistantResponseEvent",
        json!({"content":"<thinking>先核对数据。</thinking>"}),
    );
    frames.extend(answer_with_late_marker());
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/vnd.amazon.eventstream")
                .set_body_bytes(frames),
        )
        .mount(&mock)
        .await;
    let mut command = Command::new(cli);
    command
        .env_clear()
        .current_dir(isolated.path())
        .env("HOME", isolated.path())
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("CLAUDE_CONFIG_DIR", isolated.path().join("config"))
        .env("ANTHROPIC_BASE_URL", format!("http://127.0.0.1:{port}"))
        .env("ANTHROPIC_API_KEY", daemon.api_key.as_deref().unwrap())
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env("DISABLE_AUTOUPDATER", "1")
        .args([
            "--bare",
            "-p",
            "--model",
            model,
            "--setting-sources",
            "",
            "--tools",
            "",
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
            "--no-session-persistence",
            "--max-turns",
            "1",
            "--verbose",
            "--output-format",
            "stream-json",
            "hi",
        ])
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(30), command.output())
        .await
        .unwrap()
        .unwrap();
    daemon.stop().await;
    assert!(output.status.success());
    let calls = mock.received_requests().await.unwrap();
    let call = calls
        .iter()
        .find(|r| r.url.path() == "/generateAssistantResponse")
        .unwrap();
    let wire: Value = call.body_json().unwrap();
    let input = &wire["conversationState"]["currentMessage"]["userInputMessage"];
    assert_eq!(input["modelId"], TERRA);
    assert!(
        wire["additionalModelRequestFields"]["reasoning"]["effort"].is_string(),
        "{model}"
    );
    assert!(
        input["content"].as_str().unwrap().contains("<thinking>"),
        "{model}"
    );
    let events: Vec<Value> = output
        .stdout
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .collect();
    let result = events.iter().find(|e| e["type"] == "result").unwrap();
    assert_eq!(result["is_error"], false);
    assert_eq!(result["result"], "最终回答");
    let thinking = events
        .iter()
        .filter(|value| value["type"] == "assistant")
        .flat_map(|m| m["message"]["content"].as_array().unwrap())
        .filter(|b| b["type"] == "thinking")
        .map(|b| b["thinking"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(thinking, ["先核对数据。"]);
}
