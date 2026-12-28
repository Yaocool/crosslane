use super::*;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

struct StreamingServer {
    url: String,
    task: JoinHandle<()>,
}

impl StreamingServer {
    async fn start(
        content_type: &str,
        first: &str,
        remaining: Vec<String>,
        interval: Duration,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let content_type = content_type.to_owned();
        let first = first.to_owned();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let count = socket.read(&mut buf).await.unwrap();
                if count == 0 {
                    return;
                }
                request.extend_from_slice(&buf[..count]);
            }
            let header = format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\n\r\n");
            socket.write_all(header.as_bytes()).await.unwrap();
            for (index, chunk) in std::iter::once(first).chain(remaining).enumerate() {
                if index > 0 {
                    tokio::time::sleep(interval).await;
                }
                let wire = format!("{:x}\r\n{chunk}\r\n", chunk.len());
                if socket.write_all(wire.as_bytes()).await.is_err() {
                    return;
                }
                socket.flush().await.unwrap();
            }
            // Keeping the transport open exposes an idle read or OAuth total
            // deadline even when response headers and a body prefix arrived.
            std::future::pending::<()>().await;
        });
        Self { url, task }
    }
}

impl Drop for StreamingServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test]
async fn usable_catalog_does_not_wait_for_refresh_or_missing_account_catalogs() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    mount_account_exchange(&server, "github-token").await;
    let provider = mock_provider(&server, directory.path()).await;
    let account = provider
        .import_token("github-token".into(), None)
        .await
        .unwrap();
    let mut unrelated = provider.accounts.read().await[0].clone();
    unrelated.id = "acc_unrelated_missing_catalog".into();
    provider.accounts.write().await.push(unrelated);
    provider
        .model_cache
        .write()
        .await
        .accounts
        .get_mut(&account.id)
        .unwrap()
        .updated_at = now_secs() - provider.settings.model_cache_ttl_secs - 1;
    let _refresh = provider.model_refresh.lock().await;
    let models = tokio::time::timeout(Duration::from_secs(1), provider.models(false))
        .await
        .expect("usable catalog must not queue behind background refresh")
        .unwrap();
    assert_eq!(models[0].id, "gpt-test");
    server.verify().await;
}

#[tokio::test]
async fn model_refresh_overlaps_account_queries() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    mount_account_exchange(&server, "github-token").await;
    let provider = mock_provider(&server, directory.path()).await;
    let first = provider
        .import_token("github-token".into(), None)
        .await
        .unwrap();
    let mut second = provider.accounts.read().await[0].clone();
    second.id = "acc_second".into();
    second.github_user_id += 1;
    provider.accounts.write().await.push(second.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut handlers = tokio::task::JoinSet::new();
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let barrier = barrier.clone();
            handlers.spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let count = socket.read(&mut buf).await.unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&buf[..count]);
                }
                // Neither query completes until both are in flight.
                barrier.wait().await;
                let body = json!({"data":[{"id":"gpt-test","capabilities":{"supported_endpoints":["/chat/completions"]}}]}).to_string();
                let wire = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                socket.write_all(wire.as_bytes()).await.unwrap();
            });
        }
        while let Some(result) = handlers.join_next().await {
            result.unwrap();
        }
    });
    let upstream = StreamingServer { url, task };
    let mut token = provider.token_cache.read().await[&first.id].clone();
    token.endpoint = upstream.url.clone();
    for id in [&first.id, &second.id] {
        provider
            .token_cache
            .write()
            .await
            .insert(id.clone(), token.clone());
    }
    let models = tokio::time::timeout(Duration::from_secs(2), provider.models(true))
        .await
        .expect("catalog queries must overlap")
        .unwrap();
    assert_eq!(models[0].id, "gpt-test");
}

#[test]
fn model_refresh_concurrency_is_configurable_and_rejects_zero() {
    let mut config = ProviderConfig::default();
    assert_eq!(
        CopilotSettings::from_config(&config).model_refresh_concurrency,
        32
    );
    config
        .settings
        .insert("model_refresh_concurrency".into(), json!(64));
    let settings = CopilotSettings::from_config(&config);
    assert_eq!(settings.model_refresh_concurrency, 64);
    settings.validate().unwrap();
    for value in [json!(0), json!(-1), json!(1.5), json!("64"), Value::Null] {
        config
            .settings
            .insert("model_refresh_concurrency".into(), value);
        assert!(CopilotSettings::from_config(&config)
            .validate()
            .unwrap_err()
            .message
            .contains("model_refresh_concurrency"));
    }
}

#[tokio::test]
async fn model_refresh_scales_to_large_pools_with_the_configured_bound() {
    for (configured, account_count) in [(None, 65), (Some(64), 65), (Some(3), 11)] {
        let server = MockServer::start().await;
        let directory = tempfile::tempdir().unwrap();
        mount_account_exchange(&server, "github-token").await;
        let provider = mock_provider_with_settings(&server, directory.path(), |settings| {
            if let Some(value) = configured {
                settings.model_refresh_concurrency = value;
            }
        })
        .await;
        let first = provider
            .import_token("github-token".into(), None)
            .await
            .unwrap();
        let template = provider.accounts.read().await[0].clone();
        let accounts = (0..account_count)
            .map(|index| {
                let mut account = template.clone();
                account.id = format!("acc_{index:08x}");
                account.github_user_id += index as u64;
                account
            })
            .collect::<Vec<_>>();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(Semaphore::new(0));
        let (count, in_flight, maximum, arrival, gate) = (
            calls.clone(),
            active.clone(),
            peak.clone(),
            entered.clone(),
            release.clone(),
        );
        let task = tokio::spawn(async move {
            let mut handlers = tokio::task::JoinSet::new();
            for _ in 0..account_count {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (count, in_flight, maximum, arrival, gate) = (
                    count.clone(),
                    in_flight.clone(),
                    maximum.clone(),
                    arrival.clone(),
                    gate.clone(),
                );
                handlers.spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0; 1024];
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        let count = socket.read(&mut buf).await.unwrap();
                        assert!(count > 0);
                        request.extend_from_slice(&buf[..count]);
                    }
                    let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    maximum.fetch_max(current, Ordering::SeqCst);
                    count.fetch_add(1, Ordering::SeqCst);
                    arrival.notify_one();
                    gate.acquire().await.unwrap().forget();
                    let body = json!({"data":[{"id":"gpt-test","capabilities":{"supported_endpoints":["/chat/completions"]}}]}).to_string();
                    let wire = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    socket.write_all(wire.as_bytes()).await.unwrap();
                });
            }
            while let Some(result) = handlers.join_next().await {
                result.unwrap();
            }
        });
        let upstream = StreamingServer { url, task };
        let mut token = provider.token_cache.read().await[&first.id].clone();
        token.endpoint = upstream.url.clone();
        for account in &accounts {
            provider
                .token_cache
                .write()
                .await
                .insert(account.id.clone(), token.clone());
        }
        *provider.accounts.write().await = accounts;
        let bound = provider
            .settings
            .model_refresh_concurrency
            .min(account_count);
        let refresh = provider.models(true);
        tokio::pin!(refresh);
        tokio::time::timeout(Duration::from_secs(2), async {
            while calls.load(Ordering::SeqCst) < bound {
                tokio::select! {
                    result = &mut refresh => panic!("refresh completed before the first wave: {result:?}"),
                    _ = entered.notified() => {}
                }
            }
        }).await.expect("configured concurrency must be reachable");
        // Keep polling discovery with a full wave blocked. An implementation
        // that starts more than the configured number would reach the server.
        tokio::select! {
            result = &mut refresh => panic!("refresh completed before release: {result:?}"),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
        assert_eq!(calls.load(Ordering::SeqCst), bound);
        release.add_permits(account_count);
        let models = tokio::time::timeout(Duration::from_secs(5), &mut refresh)
            .await
            .expect("all accounts must finish discovery")
            .unwrap();
        assert_eq!(models[0].id, "gpt-test");
        assert_eq!(calls.load(Ordering::SeqCst), account_count);
        assert_eq!(peak.load(Ordering::SeqCst), bound);
        assert_eq!(
            provider.model_cache.read().await.accounts.len(),
            account_count
        );
    }
}

#[tokio::test]
async fn catalog_older_than_max_stale_is_not_used_for_requests() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    mount_account_exchange(&server, "github-token").await;
    let provider = mock_provider(&server, directory.path()).await;
    let account = provider
        .import_token("github-token".into(), None)
        .await
        .unwrap();
    server.verify().await;
    server.reset().await;
    provider
        .model_cache
        .write()
        .await
        .accounts
        .get_mut(&account.id)
        .unwrap()
        .updated_at = now_secs() - provider.settings.model_max_stale_secs;
    assert!(provider.models(false).await.is_err());
    assert!(provider
        .routing_snapshot(
            &Default::default(),
            "gpt-test",
            ProviderProtocol::OpenAiChat
        )
        .await
        .is_none());
}

#[tokio::test]
async fn oauth_refresh_deadline_covers_the_body_and_releases_the_account_lock() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    mount_account_exchange(&server, "github-token").await;
    let mut provider = mock_provider_with_settings(&server, directory.path(), |settings| {
        settings.oauth_refresh_timeout_ms = 100;
        settings.stream_read_timeout_ms = 5_000;
    })
    .await;
    provider
        .import_token("github-token".into(), None)
        .await
        .unwrap();
    let slow = StreamingServer::start("application/json", "{", vec![], Duration::ZERO).await;
    provider.settings.oauth_base = slow.url.clone();
    provider.token_cache.write().await.clear();
    let mut account = provider.accounts.read().await[0].clone();
    account.credentials.github_expires_at = Some(now_secs() - 1);
    account.credentials.github_refresh_token = Some("fake-refresh-token".into());
    provider.accounts.write().await[0] = account.clone();
    let error = tokio::time::timeout(Duration::from_secs(2), provider.api_token(&account))
        .await
        .expect("OAuth body must have a total deadline")
        .unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::Transport);
    assert!(error.retryable);
    let refresh_lock = provider.refresh_locks.lock().await[&account.id].clone();
    assert!(
        refresh_lock.try_lock().is_ok(),
        "failed refresh must release singleflight lock"
    );
}

#[tokio::test]
async fn idle_stream_times_out_and_releases_its_account_slot() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let provider = mock_provider_with_settings(&server, directory.path(), |settings| {
        settings.stream_read_timeout_ms = 100;
    })
    .await;
    let slow = StreamingServer::start(
        "text/event-stream",
        "data: first\n\n",
        vec![],
        Duration::ZERO,
    )
    .await;
    let slot = Arc::new(Semaphore::new(1));
    let permit = Arc::clone(&slot).acquire_owned().await.unwrap();
    let response = provider.http.get(&slow.url).send().await.unwrap();
    let response = response_from_reqwest(response, "acc_test".into(), permit);
    let ProviderResponseBody::Stream(mut stream) = response.body else {
        panic!("stream body");
    };
    assert!(stream.next().await.unwrap().is_ok());
    let error = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("idle stream must stop")
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::Transport);
    assert!(error.retryable);
    assert_eq!(slot.available_permits(), 1);
}

#[tokio::test]
async fn progressing_stream_can_outlive_the_idle_deadline() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let provider = mock_provider_with_settings(&server, directory.path(), |settings| {
        settings.stream_read_timeout_ms = 500;
    })
    .await;
    let slow = StreamingServer::start(
        "text/event-stream",
        "data: first\n\n",
        (0..7).map(|index| format!("data: {index}\n\n")).collect(),
        Duration::from_millis(100),
    )
    .await;
    let response = provider.http.get(&slow.url).send().await.unwrap();
    let mut stream = response.bytes_stream();
    let started = Instant::now();
    let mut received = Vec::new();
    while !String::from_utf8_lossy(&received).contains("data: 6\n\n") {
        let chunk = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        received.extend_from_slice(&chunk);
    }
    assert!(started.elapsed() > Duration::from_millis(500));
}

#[tokio::test]
async fn account_queue_timeout_cancels_the_waiter_without_affecting_health() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    mount_account_exchange(&server, "github-token").await;
    let provider = mock_provider_with_settings(&server, directory.path(), |settings| {
        settings.max_concurrent_per_account = 1;
        settings.account_queue_wait_timeout_ms = 100;
    })
    .await;
    let account = provider
        .import_token("github-token".into(), None)
        .await
        .unwrap();
    let (_, permit, _, _) = provider
        .acquire_account(&[], "gpt-test", ProviderProtocol::OpenAiChat, false, None)
        .await
        .unwrap();
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        provider.acquire_account(&[], "gpt-test", ProviderProtocol::OpenAiChat, false, None),
    )
    .await
    .expect("account admission must be bounded")
    .unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::Overloaded);
    assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!error.account_error);
    assert!(provider
        .account(&account.id)
        .await
        .unwrap()
        .last_error
        .is_none());
    drop(permit);
    assert!(provider
        .acquire_account(&[], "gpt-test", ProviderProtocol::OpenAiChat, false, None)
        .await
        .is_ok());
}

#[tokio::test]
async fn failed_forced_exchange_keeps_the_usable_cached_token_for_requests() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    mount_account_exchange(&server, "github-token").await;
    let provider = mock_provider(&server, dir.path()).await;
    provider
        .import_token("github-token".into(), None)
        .await
        .unwrap();
    let account = provider.accounts.read().await[0].clone();
    let old = provider.api_token(&account).await.unwrap();
    server.reset().await;
    let sent = Arc::new(tokio::sync::Notify::new());
    let started = sent.clone();
    Mock::given(method("GET"))
        .and(path("/copilot_internal/v2/token"))
        .respond_with(move |_: &wiremock::Request| {
            started.notify_one();
            ResponseTemplate::new(503)
        })
        .expect(1)
        .mount(&server)
        .await;
    let refresh = provider.refresh_account(&account.id);
    tokio::pin!(refresh);
    tokio::select! {
        biased;
        _ = sent.notified() => {}
        _ = &mut refresh => panic!("expected an issuer request"),
    }
    let in_use = tokio::time::timeout(Duration::from_millis(500), provider.api_token(&account))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old.issued_at, in_use.issued_at);
    assert!(refresh.await.is_err());
    assert_eq!(
        provider.api_token(&account).await.unwrap().issued_at,
        old.issued_at
    );
}

#[tokio::test]
async fn overlapping_exchanges_and_late_catalogs_respect_the_new_grant() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    mount_account_exchange(&server, "github-token").await;
    let provider = mock_provider(&server, dir.path()).await;
    provider
        .import_token("github-token".into(), None)
        .await
        .unwrap();
    let account = provider.accounts.read().await[0].clone();
    server.reset().await;
    let sent = Arc::new(tokio::sync::Notify::new());
    let started = sent.clone();
    Mock::given(method("GET"))
        .and(path("/models"))
        .and(header("authorization", "Bearer copilot-api-token"))
        .respond_with(move |_: &wiremock::Request| {
            started.notify_one();
            ResponseTemplate::new(200).set_body_json(json!({"data":[{"id":"old-model"}]}))
        })
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/copilot_internal/v2/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "token":"next-token","expires_at":now_secs()+3600,"endpoints":{"api":server.uri()}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .and(header("authorization", "Bearer next-token"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"data":[{"id":"new-model"}]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let prior = provider.models(true);
    tokio::pin!(prior);
    tokio::select! {
        biased;
        _ = sent.notified() => {}
        _ = &mut prior => panic!("scheduled discovery did not start"),
    }
    let batch_start = Instant::now();
    let (first, second) = tokio::join!(
        provider.refresh_account_since(&account.id, batch_start),
        provider.api_token_since(&account, Some(batch_start))
    );
    first.unwrap();
    assert_eq!(second.unwrap().token, "next-token");
    prior.await.unwrap();
    assert_eq!(
        provider.accounts.read().await[0].supported_models,
        ["new-model"]
    );
    assert_eq!(
        provider.model_cache.read().await.accounts[&account.id].models[0].id,
        "new-model"
    );
}

#[tokio::test]
async fn a_late_401_retries_with_the_completed_renewal_without_another_exchange() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    mount_account_exchange(&server, "github-token").await;
    let provider = mock_provider(&server, dir.path()).await;
    provider
        .import_token("github-token".into(), None)
        .await
        .unwrap();
    let account = provider.accounts.read().await[0].clone();
    server.reset().await;
    let sent = Arc::new(tokio::sync::Notify::new());
    let started = sent.clone();
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer copilot-api-token"))
        .respond_with(move |_: &wiremock::Request| {
            started.notify_one();
            ResponseTemplate::new(401)
        })
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/copilot_internal/v2/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "token":"next-token","expires_at":now_secs()+3600,"endpoints":{"api":server.uri()}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer next-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"choices":[]})))
        .expect(1)
        .mount(&server)
        .await;
    let request = provider.execute(ProviderRequest {
        original_model: None,
        protocol: ProviderProtocol::OpenAiChat,
        model: "gpt-test".into(),
        path: "/v1/chat/completions".into(),
        headers: HeaderMap::new(),
        body: bytes::Bytes::from_static(
            br#"{"model":"gpt-test","messages":[{"role":"user","content":"hi"}]}"#,
        ),
        trace_id: "delayed-auth".into(),
        service_id: "svc-test".into(),
        account_pool: None,
        continuation_account: None,
        api_key_id: None,
        client_context: Default::default(),
    });
    tokio::pin!(request);
    tokio::select! {
        biased;
        _ = sent.notified() => {}
        _ = &mut request => panic!("expected a request using old credentials"),
    }
    provider
        .api_token_since(&account, Some(Instant::now()))
        .await
        .unwrap();
    assert_eq!(request.await.unwrap().status, StatusCode::OK);
}
