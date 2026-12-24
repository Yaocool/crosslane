use super::*;
use serde_json::{json, Value};

async fn subscribe(daemon: &Daemon) -> MockServer {
    let webhook = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code":0})))
        .mount(&webhook)
        .await;
    model_policy::configure(daemon, |config| {
        config.webhook.push(
            serde_json::from_value(json!({
                "name":"ops","kind":"feishu","url":format!("{}/hook", webhook.uri()),
                "feishu_sign":"test-secret","events":["account-model-unavailable"]
            }))
            .unwrap(),
        );
    })
    .await;
    webhook
}

async fn refresh(daemon: &Daemon, provider: &str) -> Value {
    let accounts = expect_ok(
        daemon
            .call(
                "v2.account.list",
                json!({
                    "provider":provider, "model_view":true, "refresh_models":true
                }),
            )
            .await,
    );
    assert_eq!(accounts["complete"], true, "{accounts}");
    accounts["accounts"][0].clone()
}

async fn delivery(webhook: &MockServer, index: usize) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let requests = webhook.received_requests().await.unwrap();
            if let Some(request) = requests.get(index) {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                assert!(body["sign"].is_string());
                return body["card"].to_string();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("model alert delivery")
}

#[tokio::test]
async fn kiro_uses_only_complete_catalogs_and_alerts_on_replacements_and_recurrence() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    let upstream = MockServer::start().await;
    let phase = Arc::new(AtomicUsize::new(0));
    let current = phase.clone();
    Mock::given(method("GET")).and(path("/ListAvailableModels"))
        .respond_with(move |_: &wiremock::Request| {
            let ids = match current.load(Ordering::SeqCst) {
                0 => vec!["model-a", "model-b"],
                1 => return ResponseTemplate::new(503),
                2 => return ResponseTemplate::new(200).set_body_json(json!({"error":"missing catalog"})),
                3 => vec!["model-c", "model-a"],
                _ => vec![],
            };
            ResponseTemplate::new(200).set_body_json(json!({"models":ids.into_iter().map(|id| json!({"modelId":id})).collect::<Vec<_>>() }))
        }).mount(&upstream).await;
    let daemon = Daemon::start_http(
        unused_tcp_port(),
        &format!("{}/generateAssistantResponse", upstream.uri()),
    )
    .await;
    let webhook = subscribe(&daemon).await;
    let empty = refresh(&daemon, "all").await;
    assert!(empty.is_null());
    expect_ok(daemon.call("account.import", json!({"accounts":[{
        "id":"acc_11111111","email":"sample@example.com","machine_id":"1".repeat(64),
        "credentials":{"access_token":"fixture-only","region":"us-east-1","expires_at":4_000_000_000i64,"auth_method":"idc"},
        "subscription":{"kind":"pro"},"created_at":1
    }]})).await);
    assert_eq!(
        refresh(&daemon, "kiro").await["supported_models"],
        json!(["model-a", "model-b"])
    );
    for failure in [1, 2] {
        phase.store(failure, Ordering::SeqCst);
        assert_eq!(
            refresh(&daemon, "kiro").await["details"]["model_source"],
            "fallback"
        );
    }
    phase.store(3, Ordering::SeqCst);
    for _ in 0..2 {
        assert_eq!(
            refresh(&daemon, "kiro").await["supported_models"],
            json!(["model-a", "model-c"])
        );
    }
    let first = delivery(&webhook, 0).await;
    assert!(
        first.contains("kiro/acc_11111111") && first.contains("2 → 2"),
        "{first}"
    );
    assert_eq!(first.matches("model-b").count(), 1, "{first}");
    assert!(
        !first.contains("model-a") && !first.contains("model-c") && !first.contains("fixture-only")
    );
    phase.store(4, Ordering::SeqCst);
    let empty = refresh(&daemon, "kiro").await;
    assert_eq!(empty["details"]["model_source"], "upstream");
    assert_eq!(empty["supported_models"], json!([]));
    assert_eq!(expect_ok(daemon.call("models", json!({})).await), json!([]));
    let provider_models = expect_ok(
        daemon
            .call(
                "v2.models.list",
                json!({
                    "provider":"all", "refresh":true
                }),
            )
            .await,
    );
    assert_eq!(provider_models["models"], json!([]), "{provider_models}");
    let second = delivery(&webhook, 1).await;
    assert!(
        second.contains("2 → 0") && second.contains("model-a") && second.contains("model-c"),
        "{second}"
    );
    phase.store(0, Ordering::SeqCst);
    refresh(&daemon, "kiro").await;
    phase.store(3, Ordering::SeqCst);
    refresh(&daemon, "kiro").await;
    let third = delivery(&webhook, 2).await;
    assert!(
        third.contains("model-b") && !third.contains("model-c"),
        "{third}"
    );
    daemon.stop().await;
}

#[tokio::test]
async fn copilot_alerts_before_failover_without_confusing_catalog_and_request_health() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    let upstream = MockServer::start().await;
    for n in [1, 2] {
        Mock::given(method("GET"))
            .and(path("/user"))
            .and(header("authorization", format!("Bearer fixture-{n}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"id":n, "login":format!("sample-{n}")})),
            )
            .mount(&upstream)
            .await;
    }
    Mock::given(method("GET")).and(path("/copilot_internal/v2/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "token":"mock-api-token","expires_at":4_000_000_000i64,"endpoints":{"api":upstream.uri()}
        }))).mount(&upstream).await;
    let failures = Arc::new(AtomicUsize::new(0));
    let current = failures.clone();
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(move |_: &wiremock::Request| {
            if current.load(Ordering::SeqCst) == 1 {
                return ResponseTemplate::new(503);
            }
            ResponseTemplate::new(200).set_body_json(json!({"data":[
                {"id":"gpt-test","supported_endpoints":["/chat/completions"]}
            ]}))
        })
        .mount(&upstream)
        .await;
    let calls = Arc::new(AtomicUsize::new(0));
    let attempts = calls.clone();
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(move |_: &wiremock::Request| {
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                return ResponseTemplate::new(403).set_body_json(
                    json!({"error":{"code":"model_access_denied","message":"private-rejection"}}),
                );
            }
            ResponseTemplate::new(200).set_body_json(json!({"model":"gpt-test","choices":[
                {"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}
            ]}))
        })
        .mount(&upstream)
        .await;
    let port = unused_tcp_port();
    let daemon = Daemon::start_copilot(port, &upstream.uri()).await;
    let webhook = subscribe(&daemon).await;
    for n in [1, 2] {
        expect_ok(
            daemon
                .call(
                    "v2.account.importToken",
                    json!({"provider":"copilot","token":format!("fixture-{n}")}),
                )
                .await,
        );
    }
    let chat = || {
        reqwest::Client::new()
            .post(format!("http://127.0.0.1:{port}/v1/chat/completions"))
            .bearer_auth(daemon.api_key.as_deref().unwrap())
            .json(&json!({"model":"gpt-test","messages":[{"role":"user","content":"hello"}]}))
            .send()
    };
    let response = chat().await.unwrap();
    assert_eq!(response.status(), 200);
    response.bytes().await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let params = json!({"provider":"copilot","model_view":true});
    let listed = expect_ok(daemon.call("v2.account.list", params.clone()).await);
    let accounts = listed["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 2);
    assert!(accounts
        .iter()
        .all(|a| a["details"]["model_source"] == "upstream"));
    let rejected = accounts
        .iter()
        .find(|a| a["details"]["last_error"].is_string())
        .unwrap();
    let alert = delivery(&webhook, 0).await;
    assert!(alert.contains(rejected["id"].as_str().unwrap()) && alert.contains("gpt-test"));
    assert!(!alert.contains("private-rejection"));
    failures.store(1, Ordering::SeqCst);
    let stale = refresh(&daemon, "copilot").await;
    assert_eq!(stale["details"]["model_source"], "stale");
    assert!(stale["details"]["model_refresh_error"].is_string());
    let response = chat().await.unwrap();
    assert_eq!(response.status(), 200);
    response.bytes().await.unwrap();
    let listed = expect_ok(daemon.call("v2.account.list", params).await);
    assert!(listed["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .all(|a| a["details"]["model_source"] == "stale"));
    failures.store(0, Ordering::SeqCst);
    let fresh = refresh(&daemon, "copilot").await;
    assert_eq!(fresh["details"]["model_source"], "upstream");
    assert!(fresh["details"]["model_refresh_error"].is_null());
    assert_eq!(webhook.received_requests().await.unwrap().len(), 1);
    daemon.stop().await;
}

#[tokio::test]
async fn copilot_reports_request_failure_once_then_an_independent_catalog_loss() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    let upstream = MockServer::start().await;
    for (endpoint, body) in [
        ("/user", json!({"id":7,"login":"model-test"})),
        (
            "/copilot_internal/v2/token",
            json!({"token":"test-api-token","expires_at":4_000_000_000i64,"endpoints":{"api":upstream.uri()}}),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(endpoint))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&upstream)
            .await;
    }
    let phase = Arc::new(AtomicUsize::new(0));
    let current = phase.clone();
    Mock::given(method("GET")).and(path("/models"))
        .respond_with(move |_: &wiremock::Request| {
            let ids = match current.load(Ordering::SeqCst) {
                0 => vec!["gpt-test","gpt-other"],
                1 => return ResponseTemplate::new(500),
                _ => vec![],
            };
            ResponseTemplate::new(200).set_body_json(json!({"data":ids.into_iter().map(|id| json!({"id":id,"supported_endpoints":["/chat/completions"]})).collect::<Vec<_>>() }))
        }).mount(&upstream).await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(404).set_body_json(
            json!({"error":{"code":"model_not_found","message":"fixture-private-body"}}),
        ))
        .mount(&upstream)
        .await;
    let port = unused_tcp_port();
    let daemon = Daemon::start_copilot(port, &upstream.uri()).await;
    let webhook = subscribe(&daemon).await;
    expect_ok(
        daemon
            .call(
                "v2.account.importToken",
                json!({"provider":"copilot","token":"fixture-token"}),
            )
            .await,
    );
    assert_eq!(
        refresh(&daemon, "copilot").await["supported_models"],
        json!(["gpt-other", "gpt-test"])
    );
    // Only the machine-readable code identifies the failure. It must
    // survive the Chat-to-Messages bridge before alert classification.
    for _ in 0..2 {
        let response = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .bearer_auth(daemon.api_key.as_deref().unwrap())
            .header("anthropic-version", "2023-06-01")
            .json(&json!({"model":"copilot/gpt-test","max_tokens":32,"messages":[{"role":"user","content":"hello"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
        response.bytes().await.unwrap();
    }
    let first = delivery(&webhook, 0).await;
    assert!(
        first.contains("copilot/acc_") && !first.contains("fixture-private-body"),
        "{first}"
    );
    assert_eq!(first.matches("gpt-test").count(), 1, "{first}");
    phase.store(1, Ordering::SeqCst);
    assert_eq!(
        refresh(&daemon, "copilot").await["details"]["model_source"],
        "stale"
    );
    phase.store(2, Ordering::SeqCst);
    assert_eq!(
        refresh(&daemon, "copilot").await["supported_models"],
        json!([])
    );
    let second = delivery(&webhook, 1).await;
    assert!(
        second.contains("gpt-other") && !second.contains("gpt-test") && second.contains("2 → 0"),
        "{second}"
    );
    daemon.stop().await;
}
