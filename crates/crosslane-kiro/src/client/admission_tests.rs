use super::*;
use crosslane_core::config::{UntaggedConfig, UntaggedMode};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Default)]
struct Guard {
    service: &'static str,
    legacy: bool,
    claude: bool,
    transferred: bool,
    immediate: bool,
    retry: bool,
    deny: bool,
    deny_after: Option<usize>,
    deny_wait: bool,
    budget: Option<Duration>,
    expire: tokio::sync::Notify,
    waited_ms: u64,
    blocked: AtomicBool,
    waiting: AtomicUsize,
    commits: AtomicUsize,
    rate_limits: AtomicUsize,
    cancelled: Mutex<Vec<(u16, u64)>>,
}

struct Wait<'a>(&'a AtomicUsize);

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        assert!(self.0.fetch_sub(1, Ordering::AcqRel) > 0);
    }
}

impl GenerationAdmission for Guard {
    fn protected(&self) -> bool {
        !self.legacy
    }
    fn service(&self) -> &str {
        self.service
    }
    fn claude_account(&self) -> bool {
        self.claude
    }
    fn transferred(&self) -> bool {
        self.transferred
    }
    fn immediate_only(&self) -> bool {
        self.immediate
    }
    fn retry(&self) -> bool {
        self.retry
    }
    fn blocked(&self) {
        self.blocked.store(true, Ordering::Release);
    }
    fn remaining(&self) -> Option<Duration> {
        self.budget
    }
    fn wait_until_expired(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(budget) = self.budget {
                let _ = tokio::time::timeout(budget, self.expire.notified()).await;
            } else {
                self.expire.notified().await;
            }
        })
    }
    fn waited_ms(&self) -> u64 {
        self.waited_ms
    }
    fn waiting(&self) -> Result<Box<dyn Send + '_>, KiroError> {
        if self.deny_wait {
            return Err(KiroError::stream_slot_timeout(0));
        }
        self.waiting.fetch_add(1, Ordering::AcqRel);
        Ok(Box::new(Wait(&self.waiting)))
    }
    fn max_duration(&self) -> Option<Duration> {
        None
    }
    fn record_429(&self) {
        self.rate_limits.fetch_add(1, Ordering::Relaxed);
    }
    fn cancelled_rejection(&self, status: u16, retry_after_ms: u64) {
        self.cancelled
            .lock()
            .unwrap()
            .push((status, retry_after_ms));
    }
    fn commit(&self, withdrawn: bool) -> BoxFuture<'_, Result<(), KiroError>> {
        Box::pin(async move {
            assert_eq!(self.waiting.load(Ordering::Acquire), 0);
            assert_eq!(withdrawn, self.blocked.load(Ordering::Acquire));
            let previous = self.commits.fetch_add(1, Ordering::Relaxed);
            if self.deny || self.deny_after.is_some_and(|count| previous >= count) {
                Err(KiroError::unsent_route_change())
            } else {
                Ok(())
            }
        })
    }
}

#[tokio::test]
async fn legacy_generation_keeps_fifo_and_fences_every_endpoint_retry() {
    for revoke in [false, true] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/amazon/generateAssistantResponse"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/codewhisperer/generateAssistantResponse"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let client = test_client(&server);
        let guard = Guard {
            legacy: true,
            // A legacy wait must not ask for a protected queue position.
            deny_wait: true,
            budget: Some(Duration::ZERO),
            deny_after: revoke.then_some(1),
            ..Default::default()
        };
        let held = hold_all_streams(&client).await;
        let account = account(AuthMethod::Idc);
        let payload = payload();
        let request = client.generate_with_admission(&account, &payload, None, Some(&guard));
        tokio::pin!(request);
        assert!(futures::poll!(&mut request).is_pending());
        assert_eq!(client.stream_capacity().waiting, 1);
        assert!(!guard.blocked.load(Ordering::Acquire));
        assert_eq!(guard.commits.load(Ordering::Acquire), 0);
        drop(held);
        let result = request.await;
        if revoke {
            assert!(result.is_err_and(|err| err.is_unsent_route_change()));
        } else {
            assert_eq!(result.unwrap().endpoint.key, EndpointKey::Codewhisperer);
        }
        assert_eq!(guard.commits.load(Ordering::Acquire), 2);
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            if revoke { 1 } else { 2 }
        );
        assert_eq!(client.stream_capacity().active, 0);
        assert_eq!(client.stream_capacity().waiting, 0);
    }
}

#[tokio::test]
async fn legacy_tools_and_isolated_generations_cannot_bypass_the_final_fence() {
    let server = MockServer::start().await;
    let client = test_client(&server);
    let guard = Guard {
        legacy: true,
        deny: true,
        ..Default::default()
    };
    let mut account = account(AuthMethod::Social);
    // Pass MCP request validation so both transports actually reach the
    // final authorization check, without contacting an upstream endpoint.
    account.profile_arn =
        Some("arn:aws:codewhisperer:us-east-1:123456789012:profile/test-profile".into());
    let result = client
        .web_search_with_admission(&account, "hello", &Default::default(), Some(&guard))
        .await;
    assert!(result.is_err_and(|err| err.is_unsent_route_change()));
    assert_eq!(guard.commits.load(Ordering::Acquire), 1);
    #[cfg(feature = "crs")]
    {
        let result = client
            .generate_isolated_with_admission(
                &account,
                &payload(),
                EndpointKey::Amazonq,
                Some(&guard),
            )
            .await;
        assert!(result.is_err_and(|err| err.is_unsent_route_change()));
        assert_eq!(guard.commits.load(Ordering::Acquire), 2);
    }
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(client.stream_capacity().active, 0);
}

fn enforce() -> UntaggedConfig {
    UntaggedConfig {
        mode: UntaggedMode::Enforce,
        ..Default::default()
    }
}

#[tokio::test]
async fn optional_transfers_neither_discover_profiles_nor_wait_for_streams() {
    let server = MockServer::start().await;
    let client = test_client(&server);
    client.configure_stream_sharing(Some(&enforce()));
    let guard = Guard {
        transferred: true,
        immediate: true,
        ..Default::default()
    };
    let mut idc = account(AuthMethod::Idc);
    idc.profile_arn = None;
    let error = client
        .profile_arn(&idc, guard.immediate_only())
        .await
        .unwrap_err();
    assert!(error.is_unsent_route_change());
    let held = hold_all_streams(&client).await;
    let mut call = Box::pin(
        client
            .stream_slots
            .acquire(Some(&guard), Duration::from_secs(30)),
    );
    assert!(
        matches!(futures::poll!(&mut call), std::task::Poll::Ready(Err(error)) if error.is_unsent_route_change())
    );
    assert_eq!(guard.waiting.load(Ordering::Acquire), 0);
    assert_eq!(client.stream_capacity().waiting, 0);
    assert_eq!(guard.commits.load(Ordering::Acquire), 0);
    assert!(server.received_requests().await.unwrap().is_empty());
    drop(held);
}

#[tokio::test]
async fn a_denied_wait_never_spawns_a_runtime_profile_fetch() {
    let server = MockServer::start().await;
    let mut client = test_client(&server);
    client.overrides.management_url = Some(server.uri());
    // An accidentally started task would remain visible in profile_fetches.
    client.short_slots = Arc::new(tokio::sync::Semaphore::new(0));
    client.configure_stream_sharing(Some(&enforce()));
    let mut idc = account(AuthMethod::Idc);
    idc.profile_arn = None;
    for guard in [
        Guard {
            claude: true,
            deny_wait: true,
            ..Default::default()
        },
        Guard {
            claude: true,
            budget: Some(Duration::ZERO),
            ..Default::default()
        },
    ] {
        let result = client
            .generate_with_admission(&idc, &payload(), Some(EndpointKey::Runtime), Some(&guard))
            .await;
        assert!(result.is_err_and(|error| error.is_local_overload()));
        assert!(client.profile_fetches.is_empty());
        assert_eq!(guard.commits.load(Ordering::Relaxed), 0);
        assert_eq!(guard.waiting.load(Ordering::Acquire), 0);
        assert_eq!(client.stream_capacity().active, 0);
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_pending_prerequisite_releases_its_queue_ticket_on_budget_revocation() {
    let guard = Guard {
        claude: true,
        budget: Some(Duration::from_secs(30)),
        ..Default::default()
    };
    let call = local_wait::<()>(Some(&guard), std::future::pending());
    tokio::pin!(call);
    assert!(futures::poll!(&mut call).is_pending());
    assert!(guard.blocked.load(Ordering::Acquire));
    assert_eq!(guard.waiting.load(Ordering::Acquire), 1);
    guard.expire.notify_one();
    let error = tokio::time::timeout(Duration::from_secs(1), call)
        .await
        .expect("must not wait for the old deadline")
        .unwrap_err();
    assert!(error.is_local_overload());
    assert!(!error.message.contains("30000 ms"));
    assert_eq!(guard.waiting.load(Ordering::Acquire), 0);
    assert_eq!(guard.commits.load(Ordering::Acquire), 0);
}

#[tokio::test]
async fn wait_limit_denies_without_leaving_a_stream_ticket() {
    let server = MockServer::start().await;
    let client = test_client(&server);
    client.configure_stream_sharing(Some(&enforce()));
    let held = hold_all_streams(&client).await;
    let guard = Guard {
        claude: true,
        deny_wait: true,
        ..Default::default()
    };
    let error = client
        .generate_with_admission(&account(AuthMethod::Social), &payload(), None, Some(&guard))
        .await
        .err()
        .expect("queue must reject without waiting");
    assert!(error.is_local_overload());
    assert_eq!(client.stream_capacity().waiting, 0);
    assert_eq!(guard.commits.load(Ordering::Relaxed), 0);
    assert!(server.received_requests().await.unwrap().is_empty());
    drop(held);
    assert_eq!(client.stream_capacity().active, 0);
}

#[tokio::test]
async fn denied_after_stream_release_makes_no_request_and_leaks_no_slot() {
    let server = MockServer::start().await;
    let client = test_client(&server);
    client.configure_stream_sharing(Some(&enforce()));
    let guard = Guard {
        deny: true,
        ..Default::default()
    };
    let held = hold_all_streams(&client).await;
    let account = account(AuthMethod::Social);
    let payload = payload();
    let request = client.generate_with_admission(&account, &payload, None, Some(&guard));
    tokio::pin!(request);
    assert!(futures::poll!(&mut request).is_pending());
    assert!(guard.blocked.load(Ordering::Acquire));
    assert_eq!(guard.waiting.load(Ordering::Acquire), 1);
    assert_eq!(client.stream_capacity().waiting, 1);
    drop(held);
    let error = request
        .await
        .err()
        .expect("must not send a revoked reservation");
    assert!(error.is_unsent_route_change() && error.is_local_overload());
    assert!(!error.is_retriable());
    assert!(text_is_local_overload(&error.to_string()));
    assert_eq!(guard.commits.load(Ordering::Acquire), 1);
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(client.stream_capacity().active, 0);
    assert_eq!(client.stream_capacity().waiting, 0);
}

#[tokio::test]
async fn protected_send_cannot_retry_another_endpoint_without_a_new_permit() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    let client = test_client(&server);
    let guard = Guard {
        budget: Some(Duration::ZERO),
        ..Default::default()
    };
    let error = client
        .generate_with_admission(&account(AuthMethod::Social), &payload(), None, Some(&guard))
        .await
        .err()
        .unwrap();
    assert_eq!(error.status, Some(401));
    assert_eq!(guard.commits.load(Ordering::Acquire), 1);
    assert_eq!(client.stream_capacity().active, 0);
}

#[tokio::test]
async fn guarded_redirect_cannot_replay_a_generation_or_a_tool() {
    let server = MockServer::start().await;
    let other = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", other.uri()))
        .expect(2)
        .mount(&server)
        .await;
    let client = test_client(&server);
    let guard = Guard::default();
    let mut account = account(AuthMethod::Social);
    account.profile_arn =
        Some("arn:aws:codewhisperer:us-east-1:123456789012:profile/test-profile".into());
    let error = client
        .generate_with_admission(&account, &payload(), None, Some(&guard))
        .await
        .err()
        .unwrap();
    assert_eq!(error.status, Some(307));
    let error = client
        .web_search_with_admission(
            &account,
            "hello",
            &crosslane_translate::RedactionSession::default(),
            Some(&guard),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.status, Some(307));
    assert_eq!(guard.commits.load(Ordering::Acquire), 2);
    assert!(other.received_requests().await.unwrap().is_empty());
    assert_eq!(client.stream_capacity().active, 0);
}

#[tokio::test]
async fn guarded_response_keeps_its_stream_until_the_body_is_dropped() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(Vec::new()))
        .expect(1)
        .mount(&server)
        .await;
    let client = test_client(&server);
    client.configure_stream_sharing(Some(&enforce()));
    let guard = Guard {
        claude: true,
        ..Default::default()
    };
    let response = client
        .generate_with_admission(&account(AuthMethod::Social), &payload(), None, Some(&guard))
        .await
        .unwrap();
    assert_eq!(guard.commits.load(Ordering::Acquire), 1);
    assert_eq!(client.stream_capacity().claude_active, 1);
    let (_, body, permit) = response.into_parts();
    drop(body);
    assert_eq!(client.stream_capacity().active, 1);
    drop(permit);
    assert_eq!(client.stream_capacity().active, 0);
}

#[tokio::test]
async fn normalized_rate_limit_status_is_not_an_actual_http_429() {
    for status in [403, 429] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(status).set_body_json(json!({"message":"rate exceeded"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = test_client(&server);
        let guard = Guard::default();
        let error = client
            .generate_with_admission(&account(AuthMethod::Social), &payload(), None, Some(&guard))
            .await
            .err()
            .unwrap();
        assert_eq!(error.status, Some(429));
        assert_eq!(
            guard.rate_limits.load(Ordering::Acquire),
            usize::from(status == 429)
        );
    }
}

#[tokio::test]
async fn protected_cooldown_uses_the_longest_hint_without_extending_caller_waits() {
    let server = MockServer::start().await;
    let escaped = '"'.to_string().repeat(2_200);
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("x-amzn-kiro-ratelimit-retry-after", "400000")
                .insert_header("retry-after", "601")
                .set_body_json(json!({
                    "message":escaped, "Message":escaped, "__type":escaped, "_type":escaped,
                    "reason":escaped, "scope":"region", "limitScope":escaped,
                    "retryAfterMilliseconds":500_000
                })),
        )
        .expect(1)
        .mount(&server)
        .await;
    let client = test_client(&server);
    let error = client
        .generate_with_admission(
            &account(AuthMethod::Social),
            &payload(),
            None,
            Some(&Guard::default()),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.cooldown_ms(), Some(601_000));
    assert_eq!(error.retry_after_ms(), Some(300_000));
    assert_eq!(
        serde_json::from_str::<Value>(&error.message).unwrap()["scope"],
        "region"
    );
}

#[test]
fn retry_after_handles_http_date_and_delay_seconds_without_overflow() {
    let start = time::OffsetDateTime::UNIX_EPOCH;
    assert_eq!(
        http_retry_after_ms("Thu, 01 Jan 1970 00:01:01 GMT", start),
        Some(61_000)
    );
    assert_eq!(
        http_retry_after_ms("Wed, 31 Dec 1969 23:59:59 GMT", start),
        Some(0)
    );
    assert_eq!(http_retry_after_ms(" 12 ", start), Some(12_000));
    assert_eq!(http_retry_after_ms("18446744073709551615", start), None);
    assert_eq!(http_retry_after_ms("-123", start), None);
}

fn stalled_rejection(status: u16) -> Response {
    let stream = futures::stream::pending::<Result<Bytes, std::io::Error>>();
    http::Response::builder()
        .status(status)
        .header("retry-after", "45")
        .body(reqwest::Body::wrap_stream(stream))
        .unwrap()
        .into()
}

#[tokio::test]
async fn numeric_diagnostics_do_not_establish_http_status() {
    for code in [401, 402, 403, 413, 422, 429] {
        for message in [
            format!(r#"{{"retryAfterMilliseconds":{code}}}"#),
            format!("error sending request for url (http://127.0.0.1:{code}/runtime)"),
            format!("stream ended with incomplete event message ({code} bytes remaining)"),
        ] {
            assert!(!text_is_auth_error(&message), "{message}");
            assert!(!text_is_quota_error(&message), "{message}");
            assert!(!text_is_request_rejection(&message), "{message}");
            assert!(!text_is_throttle_error(&message), "{message}");
        }
    }
    for label in [
        "402",
        "HTTP 402",
        "HTTP/1.1 402",
        "returned Some(402)",
        r#"{"statusCode":402}"#,
    ] {
        assert!(text_is_quota_error(label), "{label}");
    }
    let guard = Guard::default();
    let response = http::Response::builder()
        .status(429)
        .header("x-amzn-kiro-ratelimit-retry-after", "402")
        .body(reqwest::Body::from("busy"))
        .unwrap()
        .into();
    let error = response_error(response, "Runtime", RejectionSource::Generation(&guard)).await;
    assert!(error.is_throttle());
    assert!(!error.is_quota());
    assert_eq!(error.cooldown_ms(), Some(402));
}

#[tokio::test]
async fn repeated_retry_headers_keep_the_longest_valid_cooldown() {
    let guard = Guard::default();
    for (name, first, last) in [
        ("retry-after", "1", "61"),
        ("retry-after", "not-a-date", "61"),
        ("x-amzn-kiro-ratelimit-retry-after", "1000", "61000"),
        ("x-amzn-kiro-ratelimit-retry-after", "61000", "1000"),
    ] {
        let response = http::Response::builder()
            .status(429)
            .header(name, first)
            .header(name, last)
            .body(reqwest::Body::from(r#"{"retryAfterMilliseconds":5000}"#))
            .unwrap()
            .into();
        let error = response_error(response, "Runtime", RejectionSource::Generation(&guard)).await;
        assert_eq!(error.cooldown_ms(), Some(61_000), "{name}: {first}, {last}");
    }
}

#[tokio::test]
async fn stalled_rejection_diagnostics_cannot_pin_a_guarded_request() {
    let guard = Guard::default();
    let error = tokio::time::timeout(
        REJECTION_BODY_TIMEOUT + Duration::from_secs(1),
        response_error(
            stalled_rejection(429),
            "Runtime",
            RejectionSource::Generation(&guard),
        ),
    )
    .await
    .expect("header rejection must outlive a stalled body");
    assert!(error.is_throttle());
    assert_eq!(error.cooldown_ms(), Some(45_000));
    assert!(guard.cancelled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancellation_preserves_rejection_headers_without_double_feedback() {
    let guard = Guard::default();
    for (status, source) in [
        (429, RejectionSource::Generation(&guard)),
        (503, RejectionSource::Generation(&guard)),
        (503, RejectionSource::Tool(&guard)),
        (401, RejectionSource::Tool(&guard)),
    ] {
        let mut reading = Box::pin(response_error(stalled_rejection(status), "test", source));
        assert!(futures::poll!(&mut reading).is_pending());
        drop(reading);
    }
    assert_eq!(
        *guard.cancelled.lock().unwrap(),
        [(429, 45_000), (503, 45_000), (401, 45_000)]
    );
}

#[tokio::test]
async fn timed_out_waiter_does_not_occupy_a_released_stream_until_polled() {
    let slots = Arc::new(StreamSlots::new(1));
    slots.configure(1, Some(&enforce()));
    let held = slots.acquire(None, Duration::ZERO).await.unwrap();
    let guard = Guard::default();
    let mut stale = Box::pin(slots.acquire(Some(&guard), Duration::from_millis(20)));
    let mut fresh = Box::pin(slots.acquire(Some(&guard), Duration::from_secs(10)));
    assert!(futures::poll!(&mut stale).is_pending());
    assert!(futures::poll!(&mut fresh).is_pending());
    tokio::time::sleep(Duration::from_millis(30)).await;
    // Simulate an overloaded executor: the stale future has not been
    // polled again, even after both its deadline and the transport release.
    drop(held);
    assert_eq!(slots.capacity().native_waiting, 1);
    let slot = tokio::time::timeout(Duration::from_secs(1), fresh)
        .await
        .unwrap()
        .unwrap();
    assert!(slot.1);
    assert!(stale.await.is_err_and(|error| error.is_local_overload()));
    assert_eq!(slots.capacity().active, 1);
    drop(slot);
    assert_eq!(slots.capacity().waiting, 0);
    assert_eq!(guard.waiting.load(Ordering::Acquire), 0);
}

#[tokio::test]
async fn shorter_reload_expires_prior_wait_for_claude_and_transfers_only() {
    let slots = Arc::new(StreamSlots::new(1));
    let mut config = enforce();
    slots.configure(1, Some(&config));
    let held = slots.acquire(None, Duration::ZERO).await.unwrap();
    let claude = Guard {
        claude: true,
        waited_ms: 150,
        ..Default::default()
    };
    let transfer = Guard {
        transferred: true,
        waited_ms: 150,
        ..Default::default()
    };
    let native = Guard {
        waited_ms: 150,
        ..Default::default()
    };
    let wait = Duration::from_secs(30);
    let mut a = Box::pin(slots.acquire(Some(&claude), wait));
    let mut b = Box::pin(slots.acquire(Some(&transfer), wait));
    let mut c = Box::pin(slots.acquire(Some(&native), wait));
    assert!(futures::poll!(&mut a).is_pending());
    assert!(futures::poll!(&mut b).is_pending());
    assert!(futures::poll!(&mut c).is_pending());
    config.claude.queue.wait_ms = 100;
    slots.configure(1, Some(&config));
    // Removing expired tickets must not depend on the waiter being polled.
    assert_eq!(slots.capacity().waiting, 1);
    assert_eq!(slots.capacity().native_waiting, 1);
    for mut expired in [a, b] {
        assert!(
            matches!(futures::poll!(&mut expired), std::task::Poll::Ready(Err(error)) if error.is_local_overload())
        );
    }
    assert_eq!(claude.waiting.load(Ordering::Acquire), 0);
    assert_eq!(transfer.waiting.load(Ordering::Acquire), 0);
    assert!(futures::poll!(&mut c).is_pending());
    drop(held);
    assert!(c.await.unwrap().1);
    assert_eq!(slots.capacity().active, 0);
}

#[tokio::test]
async fn a_shorter_stream_timer_survives_a_subsequent_increase() {
    let slots = Arc::new(StreamSlots::new(1));
    let mut config = enforce();
    slots.configure(1, Some(&config));
    let held = slots.acquire(None, Duration::ZERO).await.unwrap();
    let guard = Guard {
        claude: true,
        ..Default::default()
    };
    let mut blocked = Box::pin(slots.acquire(Some(&guard), Duration::from_secs(30)));
    assert!(futures::poll!(&mut blocked).is_pending());
    config.claude.queue.wait_ms = 50;
    slots.configure(1, Some(&config));
    config.claude.queue.wait_ms = 5_000;
    slots.configure(1, Some(&config));
    let error = tokio::time::timeout(Duration::from_secs(1), blocked)
        .await
        .expect("a waiting task must reset its existing timer")
        .err()
        .expect("the tightened deadline must not be renewed");
    assert!(error.is_local_overload());
    assert!(error.message.contains("50 ms"), "{error}");
    assert_eq!(slots.capacity().waiting, 0);
    assert_eq!(guard.waiting.load(Ordering::Acquire), 0);
    drop(held);
    assert_eq!(slots.capacity().active, 0);
}

#[tokio::test]
async fn zero_capacity_preserves_existing_stream_waiters_until_their_deadline() {
    for disable_by_time in [false, true] {
        let slots = Arc::new(StreamSlots::new(1));
        let mut config = enforce();
        slots.configure(1, Some(&config));
        let held = slots.acquire(None, Duration::ZERO).await.unwrap();
        let claude = Guard {
            claude: true,
            ..Default::default()
        };
        let transferred = Guard {
            transferred: true,
            ..Default::default()
        };
        let native = Guard::default();
        let wait = Duration::from_secs(30);
        let mut a = Box::pin(slots.acquire(Some(&claude), wait));
        let mut b = Box::pin(slots.acquire(Some(&transferred), wait));
        let mut c = Box::pin(slots.acquire(Some(&native), wait));
        assert!(futures::poll!(&mut a).is_pending());
        assert!(futures::poll!(&mut b).is_pending());
        assert!(futures::poll!(&mut c).is_pending());
        if disable_by_time {
            config.claude.queue.wait_ms = 0;
        } else {
            config.claude.queue.capacity = 0;
        }
        slots.configure(1, Some(&config));
        assert!(futures::poll!(&mut c).is_pending());
        assert_eq!(
            slots.capacity().waiting,
            if disable_by_time { 1 } else { 3 }
        );
        assert_eq!(slots.capacity().active, 1);
        let mut denied = Box::pin(slots.acquire(Some(&claude), wait));
        assert!(
            matches!(futures::poll!(&mut denied), std::task::Poll::Ready(Err(error)) if error.is_local_overload())
        );
        if disable_by_time {
            for mut cancelled in [a, b] {
                assert!(
                    matches!(futures::poll!(&mut cancelled), std::task::Poll::Ready(Err(error)) if error.is_local_overload())
                );
            }
            drop(held);
            assert!(c.await.unwrap().1);
        } else {
            assert!(futures::poll!(&mut a).is_pending());
            assert!(futures::poll!(&mut b).is_pending());
            drop(held);
            tokio::join!(
                async { assert!(a.await.unwrap().1) },
                async { assert!(b.await.unwrap().1) },
                async { assert!(c.await.unwrap().1) }
            );
        }
        assert_eq!(claude.waiting.load(Ordering::Acquire), 0);
        assert_eq!(transferred.waiting.load(Ordering::Acquire), 0);
        assert_eq!(slots.capacity().waiting, 0);
        assert_eq!(slots.capacity().active, 0);
        assert!(!slots.acquire(Some(&claude), wait).await.unwrap().1);
    }
}

#[tokio::test]
async fn cancellation_and_expired_budget_do_not_leave_phantom_waiters() {
    let slots = Arc::new(StreamSlots::new(1));
    slots.configure(1, Some(&enforce()));
    let held = slots.acquire(None, Duration::ZERO).await.unwrap();
    let guard = Guard {
        budget: Some(Duration::ZERO),
        ..Default::default()
    };
    let error = slots
        .acquire(Some(&guard), Duration::from_secs(60))
        .await
        .err()
        .unwrap();
    assert!(error.is_local_overload());
    assert!(!error.is_unsent_route_change());
    assert_eq!(slots.capacity().waiting, 0);
    assert_eq!(guard.waiting.load(Ordering::Acquire), 0);
    let other = Guard::default();
    let mut first = Box::pin(slots.acquire(Some(&other), Duration::from_secs(60)));
    let mut second = Box::pin(slots.acquire(Some(&other), Duration::from_secs(60)));
    assert!(futures::poll!(&mut first).is_pending());
    assert!(futures::poll!(&mut second).is_pending());
    assert_eq!(slots.capacity().native_waiting, 2);
    assert_eq!(other.waiting.load(Ordering::Acquire), 2);
    drop(held);
    // The selected waiter is cancelled after its wake but before polling.
    drop(first);
    assert_eq!(other.waiting.load(Ordering::Acquire), 1);
    let (_, waited) = tokio::time::timeout(Duration::from_millis(100), second)
        .await
        .unwrap()
        .unwrap();
    assert!(waited);
    assert_eq!(other.waiting.load(Ordering::Acquire), 0);
    assert_eq!(slots.capacity().waiting, 0);
    assert_eq!(slots.capacity().active, 0);
}

#[tokio::test]
async fn weighted_service_round_robin_and_native_priority_are_respected() {
    let slots = Arc::new(StreamSlots::new(1));
    let mut cfg = enforce();
    cfg.shared.claude_weight = 2;
    cfg.shared.non_claude_weight = 1;
    slots.configure(1, Some(&cfg));
    let held = slots.acquire(None, Duration::ZERO).await.unwrap();
    let c1 = Guard {
        service: "a",
        claude: true,
        ..Default::default()
    };
    let c2 = Guard {
        service: "b",
        claude: true,
        ..Default::default()
    };
    let transfer = Guard {
        transferred: true,
        ..Default::default()
    };
    let native = Guard::default();
    let retry = Guard {
        retry: true,
        claude: true,
        ..Default::default()
    };
    let guards = [&c1, &c1, &c2, &transfer, &native, &c2, &retry];
    let mut pending = Vec::new();
    for guard in guards {
        let mut waiter = Box::pin(slots.acquire(Some(guard), Duration::from_secs(1)));
        assert!(futures::poll!(&mut waiter).is_pending());
        pending.push(Some(waiter));
    }
    assert_eq!(slots.capacity().native_waiting, 1);
    drop(held);
    for expected in [0, 2, 4, 1, 5, 3, 6] {
        for (index, waiter) in pending.iter_mut().enumerate() {
            if index != expected {
                if let Some(future) = waiter {
                    assert!(
                        futures::poll!(future).is_pending(),
                        "slot jumped to {index} before {expected}"
                    );
                }
            }
        }
        let slot = pending[expected].take().unwrap().await.unwrap();
        assert_eq!(slots.capacity().active, 1);
        drop(slot);
    }
    assert_eq!(slots.capacity().active, 0);
}

#[tokio::test]
async fn mixed_burst_drains_old_streams_before_granting_the_new_limit() {
    use futures::stream::FuturesUnordered;

    // Three streams already sent before a shift and capacity reduction.
    let slots = Arc::new(StreamSlots::new(3));
    let mut old = Vec::new();
    for _ in 0..3 {
        old.push(slots.acquire(None, Duration::ZERO).await.unwrap());
    }
    let mut cfg = enforce();
    cfg.shared.reserved_claude_streams = 1;
    cfg.claude.queue.capacity = 100;
    slots.configure(2, Some(&cfg));
    let guards: Vec<_> = (0..100)
        .map(|i| Guard {
            service: if i % 3 == 0 { "a" } else { "b" },
            claude: i % 4 < 2,
            transferred: i % 4 == 2,
            retry: i % 9 == 0,
            ..Default::default()
        })
        .collect();
    let mut queued = FuturesUnordered::new();
    for (index, guard) in guards.iter().enumerate() {
        let mut wait = Box::pin(slots.acquire(Some(guard), Duration::from_secs(30)));
        assert!(futures::poll!(&mut wait).is_pending());
        // Cancel one in ten while old requests are still draining.
        if index % 10 != 0 {
            queued.push(async move { (guard, wait.await.unwrap()) });
        }
    }
    assert_eq!(slots.capacity().waiting, 90);
    drop(old.pop());
    assert_eq!(slots.capacity().active, 2);
    assert!(futures::poll!(queued.next()).is_pending());
    drop(old.pop());
    let (first, slot) = tokio::time::timeout(Duration::from_secs(1), queued.next())
        .await
        .unwrap()
        .unwrap();
    assert!(first.claude && !first.retry);
    assert_eq!(slots.capacity().active, 2);
    assert_eq!(slots.capacity().claude_active, 1);
    drop(old);
    drop(slot);
    let mut served = 1;
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some((_, slot)) = queued.next().await {
            assert!(slot.1);
            let current = slots.capacity();
            assert!(current.active <= current.limit);
            assert!(current.active - current.claude_active <= 1);
            served += 1;
        }
    })
    .await
    .expect("no orphaned winners after cancellation");
    assert_eq!(served, 90);
    assert_eq!(slots.capacity().active, 0);
    assert_eq!(slots.capacity().waiting, 0);
    assert!(guards
        .iter()
        .all(|g| g.waiting.load(Ordering::Acquire) == 0));
}

#[tokio::test]
async fn reserved_streams_are_exclusive_and_hot_reload_keeps_old_occupancy() {
    let server = MockServer::start().await;
    let mut old = test_client(&server);
    old.upstream.pool.stream_max_connections = 2;
    old.upstream.pool.stream_pipelining = 1;
    let mut cfg = enforce();
    cfg.shared.reserved_claude_streams = 1;
    old.configure_stream_sharing(Some(&cfg));
    let native = Guard::default();
    let claude = Guard {
        claude: true,
        ..Default::default()
    };
    let a = old
        .stream_slots
        .acquire(Some(&native), Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(old.stream_capacity().available(false), 0);
    assert_eq!(old.stream_capacity().available(true), 1);
    assert!(old
        .stream_slots
        .acquire(Some(&native), Duration::ZERO)
        .await
        .is_err());
    let b = old
        .stream_slots
        .acquire(Some(&claude), Duration::ZERO)
        .await
        .unwrap();
    let mut next = test_client(&server);
    next.upstream.pool.stream_max_connections = 1;
    next.upstream.pool.stream_pipelining = 1;
    next.inherit_stream_slots(&old);
    next.configure_stream_sharing(Some(&cfg));
    assert_eq!(next.stream_capacity().active, 2);
    assert_eq!(next.stream_capacity().available(true), 0);
    drop(a);
    assert_eq!(next.stream_capacity().available(true), 0);
    drop(b);
    assert_eq!(next.stream_capacity().available(true), 1);
    assert_eq!(next.stream_capacity().available(false), 1);
    assert_eq!(next.stream_capacity().reserved_claude, 0);
    cfg.mode = UntaggedMode::Observe;
    next.configure_stream_sharing(Some(&cfg));
    assert_eq!(next.stream_capacity().available(false), 1);
}
