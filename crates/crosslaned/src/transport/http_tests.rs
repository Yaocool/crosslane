//! Full request and transport coverage using the Kiro routing fixture.

use super::*;
use crosslane_pool::AccountHealth;
use std::time::Duration;

async fn chat(fixture: &Fixture, model: &str, stream: bool) -> (StatusCode, String) {
    chat_body(fixture, prompt(model), stream).await
}

async fn chat_response(
    fixture: &Fixture,
    mut body: Value,
    stream: bool,
) -> axum::response::Response {
    body["stream"] = json!(stream);
    let request = Request::post("/v1/chat/completions")
        .header(header::AUTHORIZATION, "Bearer sk-test-route")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::USER_AGENT, "codex_cli_rs/0.147.0 (test)")
        .body(Body::from(body.to_string()))
        .unwrap();
    router_for_service(
        fixture.state.clone(),
        fixture.state.config.current().proxy_service[0].clone(),
        true,
    )
    .oneshot(request)
    .await
    .unwrap()
}

async fn chat_body(fixture: &Fixture, body: Value, stream: bool) -> (StatusCode, String) {
    let response = chat_response(fixture, body, stream).await;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn only_delivered_stream_content_counts_as_first_output() {
    for stream in [false, true] {
        // A complete stop sequence hides the whole answer. Its valid prefix
        // is withheld until EOF and must count only when finally released.
        for (text, delivered) in [("END never shown", false), ("EN", true)] {
            let fixture = Fixture::new(settings(), 200, true).await;
            fixture.upstream.reset().await;
            let mut events = event("reasoningContentEvent", json!({"text":"private reasoning"}));
            events.extend(event(
                "assistantResponseEvent",
                json!({"content":"<thinking>private"}),
            ));
            events.extend(event(
                "assistantResponseEvent",
                json!({"content":format!("</thinking>{text}")}),
            ));
            Mock::given(method("POST"))
                .and(path("/generateAssistantResponse"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "application/vnd.amazon.eventstream")
                        .set_body_bytes(events),
                )
                .expect(1)
                .mount(&fixture.upstream)
                .await;
            let mut request = prompt(TARGET);
            request["thinking"] = json!({"type":"disabled"});
            request["stop"] = json!(["END"]);
            let (status, body) = chat_body(&fixture, request, stream).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(
                !body.contains("private") && !body.contains("never shown"),
                "{body}"
            );
            if delivered {
                assert!(body.contains("EN"), "{body}");
            }
            let report = fixture.state.pool().schedule_snapshot(TARGET).unwrap();
            let counts = &report["metrics"]["overall"]["counts"];
            assert_eq!(
                counts["first_content"],
                u64::from(stream && delivered),
                "{counts}"
            );
            assert_eq!(counts["success"], u64::from(delivered), "{counts}");
            idle(&fixture).await;
        }
    }
}

#[tokio::test]
async fn a_valid_buffered_tool_is_progress_only_after_validation_and_flush() {
    for stream in [false, true] {
        let mut config = settings();
        config.features.buffer_tool_calls = true;
        let fixture = Fixture::new(config, 200, true).await;
        fixture.upstream.reset().await;
        let events = event(
            "toolUseEvent",
            json!({
                "toolUseId":"client_call", "name":"lookup", "input":"{}", "stop":true
            }),
        );
        Mock::given(method("POST"))
            .and(path("/generateAssistantResponse"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/vnd.amazon.eventstream")
                    .set_body_bytes(events),
            )
            .expect(1)
            .mount(&fixture.upstream)
            .await;
        let mut request = prompt(TARGET);
        request["tools"] = json!([{"type":"function","function":{
            "name":"lookup","description":"test","parameters":{"type":"object","properties":{}}
        }}]);
        let (status, body) = chat_body(&fixture, request, stream).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("lookup"), "{body}");
        let report = fixture.state.pool().schedule_snapshot(TARGET).unwrap();
        let counts = &report["metrics"]["overall"]["counts"];
        assert_eq!(counts["first_content"], u64::from(stream), "{counts}");
        assert_eq!(counts["success"], 1, "{counts}");
        idle(&fixture).await;
    }
}

async fn native_available(fixture: &Fixture) -> bool {
    fixture
        .state
        .pool()
        .preview_route(
            TARGET,
            &HashSet::from(["acc_route".into()]),
            &RouteRequest {
                service: SERVICE.into(),
                key: KEY.into(),
                source: TARGET.into(),
                ..Default::default()
            },
        )
        .await
        .eligible
        > 0
}

async fn idle(fixture: &Fixture) {
    assert_eq!(
        fixture
            .state
            .pool()
            .get("acc_route")
            .await
            .unwrap()
            .active(),
        0
    );
    let streams = fixture.state.kiro().stream_capacity();
    assert_eq!((streams.active, streams.waiting), (0, 0));
}

#[tokio::test]
async fn legacy_stream_waiter_and_its_tool_cannot_send_after_enforcement_starts() {
    use crosslane_translate::{openai_to_kiro, TranslationOptions};

    for disabled in [false, true] {
        let mut enforcing = settings();
        enforcing.upstream.pool.stream_max_connections = 1;
        enforcing.upstream.pool.stream_pipelining = 1;
        let mut previous = enforcing.clone();
        previous.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe;
        let fixture = Fixture::new(previous.clone(), 200, true).await;
        let pool = fixture.state.pool();
        if disabled {
            previous.pool.untagged = None;
            pool.apply_policy(&previous);
            fixture.state.config.replace(previous);
        }
        let lease = pool
            .acquire_routed(
                TARGET,
                0.0,
                &HashSet::from(["acc_route".into()]),
                &HashSet::new(),
                &RouteRequest {
                    service: SERVICE.into(),
                    key: KEY.into(),
                    source: TARGET.into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(!lease.protected());
        let account = lease.account().await;
        let payload = openai_to_kiro(
            &serde_json::from_value(prompt(TARGET)).unwrap(),
            &TranslationOptions::new(TARGET, "CLI"),
        );
        let client = fixture.state.kiro();
        // Retain the first response until the legacy request has entered
        // the real connection queue, then publish the new policy.
        let held = client.generate(&account, &payload, None).await.unwrap();
        {
            let request = fixture.state.generate_leased(&lease, &account, &payload);
            tokio::pin!(request);
            assert!(futures::poll!(&mut request).is_pending());
            assert_eq!(client.stream_capacity().waiting, 1);
            client.configure_stream_sharing(enforcing.pool.untagged.as_ref());
            pool.apply_policy(&enforcing);
            fixture.state.config.replace(enforcing);
            drop(held);
            assert!(request.await.is_err_and(|err| err.is_unsent_route_change()));
        }
        let tool = fixture
            .state
            .web_search_leased(&lease, &account, "test", &Default::default(), false)
            .await;
        assert!(tool.is_err_and(|err| err.is_unsent_route_change()));
        drop(lease);
        assert_eq!(fixture.upstream.received_requests().await.unwrap().len(), 1);
        idle(&fixture).await;
    }
}

#[tokio::test]
async fn streamed_and_buffered_denials_never_restore_access_or_repeat_a_post() {
    for stream in [true, false] {
        for (reason, lost) in [
            ("Your access to this model is restricted.", true),
            ("This request was declined by policy.", false),
        ] {
            let fixture = Fixture::new(settings(), 200, true).await;
            fixture.upstream.reset().await;
            let mut body = event("assistantResponseEvent", json!({"content":"partial"}));
            body.extend(event(
                "messageMetadataEvent",
                json!({
                    "messageMetadataEvent":{"stopReason":"CONTENT_FILTERED",
                    "stopDetails":{"refusal":{"explanation":reason}}}
                }),
            ));
            Mock::given(method("POST"))
                .and(path("/generateAssistantResponse"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "application/vnd.amazon.eventstream")
                        .set_body_bytes(body),
                )
                .expect(1)
                .mount(&fixture.upstream)
                .await;
            let (status, response) = chat(&fixture, TARGET, stream).await;
            assert!(
                !status.is_success() || response.contains("error"),
                "{status}: {response}"
            );
            let report = fixture.state.pool().schedule_snapshot(TARGET).unwrap();
            assert_eq!(report["metrics"]["committed"], 1, "{report}");
            assert_eq!(
                report["metrics"]["overall"]["counts"]["success"], 0,
                "{report}"
            );
            assert_eq!(
                report["metrics"]["overall"]["counts"]["failed"], 1,
                "{report}"
            );
            assert_eq!(
                native_available(&fixture).await,
                !lost,
                "stream={stream} reason={reason}: {report}"
            );
            idle(&fixture).await;
        }
    }
}

#[tokio::test]
async fn cancellation_before_headers_releases_both_permits_and_does_not_replay() {
    let fixture = Fixture::new(settings(), 200, true).await;
    fixture.upstream.reset().await;
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .expect(1)
        .mount(&fixture.upstream)
        .await;
    let mut request = Box::pin(chat(&fixture, TARGET, true));
    tokio::select! {
        result = &mut request => panic!("generation returned before cancellation: {result:?}"),
        _ = async {
            while fixture.upstream.received_requests().await.unwrap().is_empty(){
                tokio::task::yield_now().await;
            }
        } => {},
        _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("no generation sent"),
    }
    assert_eq!(fixture.state.kiro().stream_capacity().active, 1);
    drop(request);
    idle(&fixture).await;
    let report = fixture.state.pool().schedule_snapshot(TARGET).unwrap();
    assert_eq!(
        report["metrics"]["overall"]["counts"]["cancelled_after_send"], 1,
        "{report}"
    );
}

#[tokio::test]
async fn failed_transfer_waits_for_a_fresh_token_without_removing_its_model() {
    let fixture = Fixture::new(settings(), 401, true).await;
    assert!(native_available(&fixture).await);
    let (status, _) = chat(&fixture, SOURCE, false).await;
    assert!(!status.is_success());
    assert_eq!(fixture.wire_models().await, [TARGET]);
    idle(&fixture).await;
    let runtime = fixture.state.pool().get("acc_route").await.unwrap();
    assert_ne!(runtime.health(), AccountHealth::Banned);
    assert!(!native_available(&fixture).await);
    runtime.account.write().await.credentials.access_token = "fixture-fresh-token".into();
    assert!(native_available(&fixture).await);
}

#[tokio::test]
async fn failed_calls_charge_only_explicit_cumulative_usage_even_before_first_content() {
    for (tagged, stream) in [(false, false), (false, true), (true, false), (true, true)] {
        for charged in [false, true] {
            let fixture = quota_fixture(tagged).await;
            let source = if tagged { TARGET } else { SOURCE };
            let mut body = Vec::new();
            if charged {
                for _ in 0..2 {
                    body.extend(event(
                        "messageMetadataEvent",
                        json!({"messageMetadataEvent":{
                            "usage":{"inputTokens":96,"outputTokens":12,"creditsConsumed":0.125}
                        }}),
                    ));
                }
            } else {
                body.extend(event(
                    "assistantResponseEvent",
                    json!({"content":"partial text"}),
                ));
            }
            body.extend(event(
                "serviceUnavailableError",
                json!({"message":"service unavailable"}),
            ));
            Mock::given(method("POST"))
                .and(path("/generateAssistantResponse"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "application/vnd.amazon.eventstream")
                        .set_body_bytes(body),
                )
                .expect(1)
                .mount(&fixture.upstream)
                .await;
            let (status, response) = chat(&fixture, source, stream).await;
            assert!(
                !status.is_success() || response.contains("error"),
                "{status}: {response}"
            );
            idle(&fixture).await;
            let keys = fixture.state.meter.list();
            assert_eq!(keys[0].reserved_credits, 0.);
            let usage = &keys[0].usage;
            let expected = if charged { (96, 12, 0.125) } else { (0, 0, 0.) };
            assert_eq!(
                (
                    usage.total_input_tokens,
                    usage.total_output_tokens,
                    usage.total_credits
                ),
                expected,
                "tagged={tagged} stream={stream} charged={charged}"
            );
            if charged {
                assert_eq!(usage.total_requests, 1);
                assert_eq!(usage.by_kiro_model[TARGET].requests, 1);
                assert_eq!(usage.by_original_model[source].requests, 1);
            }
        }
    }
}

async fn stalled_upstream(fixture: &Fixture) -> tokio::task::JoinHandle<()> {
    let mut frames = event(
        "usageEvent",
        json!({"inputTokens":17,"outputTokens":4,"creditsConsumed":0.5}),
    );
    frames.extend(event(
        "assistantResponseEvent",
        json!({"content":"first content"}),
    ));
    stalled_frames(fixture, frames).await
}

pub(super) async fn stalled_frames(
    fixture: &Fixture,
    frames: Vec<u8>,
) -> tokio::task::JoinHandle<()> {
    use bytes::Bytes;
    use futures::StreamExt;
    use std::convert::Infallible;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/generateAssistantResponse",
        listener.local_addr().unwrap()
    );
    let frames = Bytes::from(frames);
    let serve = axum::Router::new().route(
        "/generateAssistantResponse",
        axum::routing::post(move || {
            let frames = frames.clone();
            async move {
                let source = futures::stream::once(async move { Ok::<_, Infallible>(frames) })
                    .chain(futures::stream::pending());
                (
                    [(header::CONTENT_TYPE, "application/vnd.amazon.eventstream")],
                    Body::from_stream(source),
                )
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, serve).await.unwrap() });
    fixture.state.set_test_kiro(
        KiroClient::new(
            fixture.state.config.current().upstream.clone(),
            EndpointOverrides {
                amazonq_url: Some(endpoint.clone()),
                codewhisperer_url: Some(endpoint.clone()),
                runtime_url: Some(endpoint),
                management_url: Some(fixture.upstream.uri()),
                mcp_url: Some(fixture.upstream.uri()),
            },
        )
        .unwrap(),
    );
    server
}

#[tokio::test]
async fn terminal_collection_retains_the_final_event_but_preserves_protocol_errors() {
    use crosslane_kiro::event_stream::KiroEvent;

    let client = KiroClient::new(settings().upstream, EndpointOverrides::default()).unwrap();
    let mut frames = event("metadataEvent", json!({"stopReason":"SERVICE_UNAVAILABLE"}));
    frames.extend(event(
        "assistantResponseEvent",
        json!({"content":"ignored"}),
    ));
    let response = axum::http::Response::new(reqwest::Body::from(frames));
    let events = client
        .collect_events_until(response.into(), |_| true)
        .await
        .unwrap();
    assert!(matches!(&events[..], [KiroEvent::MessageMetadata { .. }]));
    let error_frame = event("throttlingError", json!({"message":"slow down"}));
    let response = axum::http::Response::new(reqwest::Body::from(error_frame));
    let error = client
        .collect_events_until(response.into(), |_| true)
        .await
        .unwrap_err();
    assert!(error.is_throttle());
}

#[tokio::test]
async fn dropping_an_idle_legacy_stream_releases_the_only_slot_after_enforce() {
    use futures::StreamExt;

    let mut config = settings();
    config.upstream.pool.stream_max_connections = 1;
    config.upstream.pool.stream_pipelining = 1;
    config.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe;
    let fixture = Fixture::new(config.clone(), 200, true).await;
    let server = stalled_upstream(&fixture).await;
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        chat_response(&fixture, prompt(TARGET), true),
    )
    .await
    .expect("initial response headers");
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();
    tokio::time::timeout(Duration::from_secs(5), body.next())
        .await
        .expect("initial response")
        .expect("response stream")
        .unwrap();
    let client = fixture.state.kiro();
    assert_eq!(client.stream_capacity().active, 1);
    config.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Enforce;
    client.configure_stream_sharing(config.pool.untagged.as_ref());
    fixture.state.pool().apply_policy(&config);
    fixture.state.config.replace(config);
    assert_eq!(client.stream_capacity().available(true), 0);
    drop(body);
    tokio::time::timeout(Duration::from_secs(2), async {
        while client.stream_capacity().active != 0
            || fixture
                .state
                .pool()
                .get("acc_route")
                .await
                .unwrap()
                .active()
                != 0
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("disconnect must release an old stream without waiting for the next heartbeat");
    assert_eq!(client.stream_capacity().available(true), 1);
    idle(&fixture).await;
    server.abort();
}

#[tokio::test]
async fn cancellation_after_metering_keeps_one_charge_and_closes_the_unfinished_call() {
    for stream in [false, true] {
        let fixture = Fixture::new(settings(), 200, true).await;
        let server = stalled_upstream(&fixture).await;
        let observed = Arc::new(tokio::sync::Notify::new());
        let mut request = Box::pin(crate::http::handlers::reported_usage::OBSERVED_USAGE.scope(
            Arc::clone(&observed),
            Box::pin(chat(&fixture, TARGET, stream)),
        ));
        tokio::select! {
            result = &mut request => panic!("unfinished response returned: {result:?}"),
            _ = observed.notified(), if !stream => {},
            _ = async {
                loop {
                    let report = fixture.state.pool().schedule_snapshot(TARGET).unwrap();
                    if report["metrics"]["overall"]["counts"]["first_content"] == 1 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }, if stream => {},
            _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("metered output not observed"),
        }
        assert_eq!(fixture.state.kiro().stream_capacity().active, 1);
        let report = fixture.state.pool().schedule_snapshot(TARGET).unwrap();
        assert_eq!(
            report["metrics"]["overall"]["counts"]["first_content"],
            u64::from(stream)
        );
        drop(request);
        tokio::time::timeout(Duration::from_secs(5), async {
            while fixture.state.meter.list()[0].usage.total_requests == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("settlement after cancellation");
        idle(&fixture).await;
        let keys = fixture.state.meter.list();
        assert_eq!(keys[0].reserved_credits, 0.);
        let usage = &keys[0].usage;
        assert_eq!(
            (
                usage.total_requests,
                usage.total_credits,
                usage.total_input_tokens,
                usage.total_output_tokens
            ),
            (1, 0.5, 17, 4),
            "stream={stream}"
        );
        let report = fixture.state.pool().schedule_snapshot(TARGET).unwrap();
        assert_eq!(report["metrics"]["committed"], 1);
        assert_eq!(
            report["metrics"]["overall"]["counts"]["cancelled_after_send"],
            1
        );
        server.abort();
    }
}

pub(super) async fn quota_fixture(tagged: bool) -> Fixture {
    let mut config = settings();
    config.pool.cooldown.quota_error_threshold = 1;
    if tagged {
        config.proxy_service[0].account_tag = Some(String::from("manual").into());
    }
    let fixture = Fixture::new(config, 200, true).await;
    // Exhaustion is persisted through the normal account store reload.
    let mut store = fixture.state.with_accounts(Clone::clone);
    if tagged {
        assert!(store.update("acc_route", |a| a.tags.push("manual".into())));
    }
    store.save().await.unwrap();
    fixture
        .state
        .apply_account_file_reload(store)
        .await
        .unwrap();
    fixture.state.pool().reconcile_schedule().await;
    fixture.upstream.reset().await;
    fixture
}

#[tokio::test]
async fn a_followup_generation_reports_http_quota_without_the_initial_dispatcher() {
    use crosslane_translate::{openai_to_kiro, TranslationOptions};

    for tagged in [false, true] {
        let fixture = quota_fixture(tagged).await;
        let pool = fixture.state.pool();
        let lease = pool
            .acquire_routed(
                TARGET,
                0.0,
                &HashSet::from(["acc_route".into()]),
                &HashSet::new(),
                &RouteRequest {
                    service: SERVICE.into(),
                    key: KEY.into(),
                    source: TARGET.into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let account = lease.account().await;
        let payload = openai_to_kiro(
            &serde_json::from_value(prompt(TARGET)).unwrap(),
            &TranslationOptions::new(TARGET, "CLI"),
        );
        Mock::given(method("POST"))
            .and(path("/generateAssistantResponse"))
            .respond_with(
                ResponseTemplate::new(402).set_body_json(json!({"reason":"USAGE_LIMIT_REACHED"})),
            )
            .expect(1)
            .mount(&fixture.upstream)
            .await;
        let result = fixture
            .state
            .generate_leased(&lease, &account, &payload)
            .await;
        assert!(result.is_err_and(|error| error.is_quota()));
        drop(lease);
        idle(&fixture).await;
        let runtime = pool.get("acc_route").await.unwrap();
        assert_eq!(
            runtime.health(),
            AccountHealth::Exhausted,
            "tagged={tagged}"
        );
        assert!(runtime.account.read().await.credit_exhausted);
    }
}

#[tokio::test]
async fn quota_in_an_accepted_body_has_the_same_scope_for_chat_and_streams() {
    for (tagged, stream) in [(false, false), (false, true), (true, false), (true, true)] {
        for metadata in [false, true] {
            let fixture = quota_fixture(tagged).await;
            let mut body = event("assistantResponseEvent", json!({"content":"partial"}));
            let error = if metadata {
                event(
                    "messageMetadataEvent",
                    json!({"stopReason":"USAGE_LIMIT_REACHED",
                           "usage":{"inputTokens":96,"outputTokens":12,"creditsConsumed":0.125}}),
                )
            } else {
                event(
                    "throttlingError",
                    json!({"reason":"USAGE_LIMIT_REACHED","message":"no more credits"}),
                )
            };
            body.extend(error);
            Mock::given(method("POST"))
                .and(path("/generateAssistantResponse"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "application/vnd.amazon.eventstream")
                        .set_body_bytes(body),
                )
                .expect(1)
                .mount(&fixture.upstream)
                .await;
            let (status, response) = chat(&fixture, TARGET, stream).await;
            assert!(
                !status.is_success() || response.contains("error"),
                "tagged={tagged} stream={stream} metadata={metadata} {status}: {response}"
            );
            idle(&fixture).await;
            let runtime = fixture.state.pool().get("acc_route").await.unwrap();
            assert_eq!(
                runtime.health(),
                AccountHealth::Exhausted,
                "tagged={tagged} stream={stream} metadata={metadata}"
            );
            assert!(runtime.account.read().await.credit_exhausted);
            assert_eq!(runtime.supported_models().await, vec![TARGET]);
            let keys = fixture.state.meter.list();
            let usage = &keys[0].usage;
            let expected = if metadata {
                (96, 12, 0.125)
            } else {
                (0, 0, 0.)
            };
            assert_eq!(
                (
                    usage.total_input_tokens,
                    usage.total_output_tokens,
                    usage.total_credits
                ),
                expected,
                "tagged={tagged} stream={stream} metadata={metadata}"
            );
        }
    }
}

#[tokio::test]
async fn tagged_account_recovers_only_after_a_successful_body() {
    for stream in [false, true] {
        for reason in ["FAILED", "CONTENT_FILTERED", "END_TURN"] {
            let fixture = quota_fixture(true).await;
            let runtime = fixture.state.pool().get("acc_route").await.unwrap();
            let owner = Arc::clone(&runtime);
            Mock::given(method("POST"))
                .and(path("/generateAssistantResponse"))
                .respond_with(move |_: &wiremock::Request| {
                    // A sibling request reported a failure after this one
                    // was sent. An HTTP 200 alone cannot clear its cooldown.
                    owner.set_health(AccountHealth::Cooling);
                    let mut body = event("assistantResponseEvent", json!({"content":"pong"}));
                    body.extend(event("messageMetadataEvent", json!({"stopReason":reason})));
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "application/vnd.amazon.eventstream")
                        .set_body_bytes(body)
                })
                .expect(1)
                .mount(&fixture.upstream)
                .await;
            let _ = chat(&fixture, TARGET, stream).await;
            idle(&fixture).await;
            let expected = if reason == "END_TURN" {
                AccountHealth::Available
            } else {
                AccountHealth::Cooling
            };
            assert_eq!(
                runtime.health(),
                expected,
                "stream={stream} reason={reason}"
            );
        }
    }
}

#[tokio::test]
async fn late_quota_errors_cannot_exhaust_a_replacement_grant() {
    for (tagged, stream) in [(false, false), (false, true), (true, false), (true, true)] {
        for accepted in [false, true] {
            let fixture = quota_fixture(tagged).await;
            let runtime = fixture.state.pool().get("acc_route").await.unwrap();
            let owner = Arc::clone(&runtime);
            Mock::given(method("POST"))
                .and(path("/generateAssistantResponse"))
                .respond_with(move |_: &wiremock::Request| {
                    // Replace the bearer after commit, before the old response.
                    owner
                        .account
                        .try_write()
                        .unwrap()
                        .credentials
                        .access_token
                        .push_str("-new");
                    if accepted {
                        ResponseTemplate::new(200)
                            .insert_header("content-type", "application/vnd.amazon.eventstream")
                            .set_body_bytes(event(
                                "messageMetadataEvent",
                                json!({"stopReason":"USAGE_LIMIT_REACHED"}),
                            ))
                    } else {
                        ResponseTemplate::new(402)
                            .set_body_json(json!({"reason":"USAGE_LIMIT_REACHED"}))
                    }
                })
                .expect(1)
                .mount(&fixture.upstream)
                .await;
            let (status, response) = chat(&fixture, TARGET, stream).await;
            assert!(
                !status.is_success() || response.contains("error"),
                "tagged={tagged} stream={stream} accepted={accepted} {status}: {response}"
            );
            idle(&fixture).await;
            assert_eq!(
                runtime.health(),
                AccountHealth::Available,
                "tagged={tagged} stream={stream} accepted={accepted}"
            );
            assert!(!runtime.account.read().await.credit_exhausted);
        }
    }
}

#[tokio::test]
async fn native_gpt_can_exceed_the_account_limit_but_not_shared_stream_capacity() {
    let mut config = settings();
    config.pool.max_concurrent_per_account = 3;
    config.upstream.pool.stream_max_connections = 4;
    let fixture = Fixture::new(config, 200, true).await;
    fixture.upstream.reset().await;
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .expect(4)
        .mount(&fixture.upstream)
        .await;
    let mut requests = Box::pin(futures::future::join_all(
        (0..5).map(|_| chat(&fixture, TARGET, true)),
    ));
    tokio::select! {
        result = &mut requests => panic!("unexpected completed requests: {result:?}"),
        _ = async {
            loop {
                let capacity = fixture.state.kiro().stream_capacity();
                if capacity.waiting == 1 && fixture.upstream.received_requests().await.unwrap().len() == 4 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } => {},
        _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("capacity: {:?}", fixture.state.kiro().stream_capacity()),
    }
    let runtime = fixture.state.pool().get("acc_route").await.unwrap();
    // The pending fifth request has already surrendered its account slot.
    assert_eq!(runtime.active(), 4);
    drop(requests);
    idle(&fixture).await;
    // Concurrent estimates are added and removed in a different order.
    assert!(fixture.state.meter.list()[0].reserved_credits.abs() <= f64::EPSILON);
}

#[tokio::test]
async fn hosted_tool_success_does_not_mask_generation_quality() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fixture = Fixture::new(settings(), 200, true).await;
    fixture.upstream.reset().await;
    let rounds = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(move |_: &wiremock::Request| {
            let body = if rounds.fetch_add(1, Ordering::SeqCst) == 0 {
                event(
                    "toolUseEvent",
                    json!({
                        "toolUseId":"search_call", "name":"crosslane_web_search",
                        "input":json!({"query":"fixture"}).to_string(), "stop":true
                    }),
                )
            } else {
                event("assistantResponseEvent", json!({"content":"summary"}))
            };
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/vnd.amazon.eventstream")
                .set_body_bytes(body)
        })
        .expect(2)
        .mount(&fixture.upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result":{"content":[{"type":"text","text":json!({
                "query":"fixture", "totalResults":1, "results":[{
                    "title":"source","url":"https://example.invalid","snippet":"text"
                }]
            }).to_string()}]}
        })))
        .expect(1)
        .mount(&fixture.upstream)
        .await;
    let (status, response) = fixture
        .call(
            "/v1/responses",
            json!({
                "model":TARGET, "input":"find a result", "tools":[{"type":"web_search"}]
            }),
            false,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let report = fixture.state.pool().schedule_snapshot(TARGET).unwrap();
    let counts = &report["metrics"]["overall"]["counts"];
    assert_eq!(counts["tool_success"], 1, "{counts}");
    assert_eq!(counts["success"], 2, "{counts}");
    assert_eq!(counts["first_content"], 0, "{counts}");
    assert_eq!(counts["failed"], 0, "{counts}");
    assert_eq!(counts["arrivals"], 1, "{counts}");
    idle(&fixture).await;
}
