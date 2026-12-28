//! Exercise live configuration, account discovery and the final wire model.
//! Every upstream endpoint is served by the local fixture, with invented IDs.
use super::*;
use crosslane_core::config::{
    AdaptiveMode, FailoverWhen, RotationConfig, ShortagePolicy, SizeMode, UntaggedMode,
};
use serde_json::{json, Value};

const SOURCE: &str = "claude-opus-5";
const TARGET: &str = "gpt-5.6-sol";

// Keep the historical strict policy independent of the current defaults.
const LEGACY_ROTATION: &str = r#"
active_minutes = 180
rest_minutes = 150
batch_interval_minutes = 30
shortage_policy = "strict"
prefer_continuity = false
allow_shift_extension = false
max_shift_extension_minutes = 30
"#;

async fn reload_text(daemon: &Daemon, raw: &str) -> Value {
    // Serialize the write and reload just as the CLI does. The background
    // file watcher must not race the explicit reload or a rejected update.
    let file = daemon.home().join("config.toml");
    let _lock = crosslane_store::atomic::lock_file_exclusive(&file)
        .await
        .unwrap();
    crosslane_store::atomic::write_bytes_atomically(&file, raw.as_bytes(), Some(0o600))
        .await
        .unwrap();
    expect_ok(daemon.call("config.reload", json!({})).await)
}

async fn publish(daemon: &Daemon, config: &Config) {
    let result = reload_text(daemon, &toml::to_string_pretty(config).unwrap()).await;
    assert_eq!(result["applied"], true, "{result}");
}

async fn read_config(daemon: &Daemon) -> Config {
    let text = tokio::fs::read_to_string(daemon.home().join("config.toml"))
        .await
        .unwrap();
    let mut cfg: Config = toml::from_str(&text).unwrap();
    cfg.proxy_service.first_mut().unwrap().skip_user_agent_check = true;
    cfg.api_key.first_mut().unwrap().skip_user_agent_check = true;
    cfg
}

async fn configure(daemon: &Daemon, claude_count: usize, gpt_only: usize) {
    let mut cfg = read_config(daemon).await;
    let example =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/examples/kiro-scheduling.toml");
    let sample: Config =
        toml::from_str(&tokio::fs::read_to_string(example).await.unwrap()).unwrap();
    let service = &cfg.proxy_service[0];
    let key_id = cfg.api_key[0].id.clone().unwrap();
    cfg.model_mapping = sample.model_mapping;
    let mapping = &mut cfg.model_mapping[0];
    mapping.service_ids = vec![service.id.clone()];
    mapping.api_key_ids = Some(vec![key_id.clone()]);
    let mut policy = sample.pool.untagged.unwrap();
    assert_eq!(
        policy.rotation,
        toml::from_str::<RotationConfig>(LEGACY_ROTATION).unwrap()
    );
    let claude = &mut policy.claude;
    claude.size_mode = SizeMode::Fixed;
    claude.fixed_size = Some(2);
    claude.min_size = 1;
    claude.baseline_concurrency = 3;
    claude.adaptive.mode = AdaptiveMode::Manual;
    claude.burst.enabled = false;
    let rule = &mut claude.failover[0];
    rule.enabled = true;
    rule.service_ids.clone_from(&mapping.service_ids);
    rule.api_key_ids = vec![key_id];
    rule.when = FailoverWhen::ClaudeGroupEmpty;
    rule.quality.as_mut().unwrap().accepted = true;
    cfg.pool.untagged = Some(policy);
    publish(daemon, &cfg).await;
    refresh(daemon).await;
    until(daemon, |s| {
        s["claude_accounts"] == claude_count && s["non_claude_accounts"] == gpt_only
    })
    .await;
    cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Enforce;
    let before = expect_ok(
        daemon
            .call("pool", json!({"provider":"kiro","model":SOURCE}))
            .await,
    );
    let latest = before["schedule"]["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["verified_at_ms"].as_u64())
        .max()
        .unwrap();
    publish(daemon, &cfg).await;
    // A paced sweep is no longer instantaneous. Wait for every account
    // before changing the upstream, not just for the first staffed seats.
    until_for(daemon, Duration::from_secs(35), |s| {
        s["on_duty"] == 2
            && s["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .all(|a| a["verified_at_ms"].as_u64().is_some_and(|at| at > latest))
    })
    .await;
}

async fn refresh(daemon: &Daemon) {
    let result = expect_ok(
        daemon
            .call(
                "v2.account.list",
                json!({"provider":"kiro","model_view":true,"refresh_models":true}),
            )
            .await,
    );
    assert_eq!(result["complete"], true);
}

async fn until(daemon: &Daemon, predicate: impl Fn(&Value) -> bool) {
    until_for(daemon, Duration::from_secs(20), predicate).await;
}

async fn until_for(daemon: &Daemon, timeout: Duration, predicate: impl Fn(&Value) -> bool) {
    let start = Instant::now();
    loop {
        let result = expect_ok(
            daemon
                .call("pool", json!({"provider":"kiro","model":SOURCE}))
                .await,
        );
        let s = &result["schedule"];
        if predicate(s) {
            return;
        }
        assert!(
            start.elapsed() < timeout,
            "last state: mode={} on_duty={} available={} ordinary_slots={} inflight={} queued={} claude={} unknown={} storage={} failover={}",
            s["mode"],
            s["on_duty"],
            s["rotation"]["available"],
            s["ordinary_slots"],
            s["managed_inflight"],
            s["queued"],
            s["claude_accounts"],
            s["unknown_accounts"],
            s["storage_error"],
            s["failover"]
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn chat_request(
    client: &reqwest::Client,
    daemon: &Daemon,
    port: u16,
    model: &str,
) -> reqwest::RequestBuilder {
    client
        .post(format!("http://127.0.0.1:{port}/v1/chat/completions"))
        .bearer_auth(daemon.api_key.as_ref().unwrap())
        .json(
            &json!({"model":model,"max_tokens":32,"messages":[{"role":"user","content":"hello"}]}),
        )
}

async fn generate(daemon: &Daemon, port: u16, model: &str, strict: bool) -> u16 {
    let mut request =
        chat_request(&reqwest::Client::new(), daemon, port, model).timeout(Duration::from_secs(10));
    if strict {
        request = request.header("X-Crosslane-Require-Original-Model", "true");
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap();
    if status == 200 {
        assert_eq!(body["choices"][0]["message"]["content"], "pong", "{body}");
        assert_eq!(body["model"], model);
    }
    status
}

fn account_index(request: &wiremock::Request) -> usize {
    request.headers["authorization"]
        .to_str()
        .unwrap()
        .strip_prefix("Bearer test-scheduling-")
        .unwrap()
        .parse()
        .unwrap()
}

async fn fixture(
    accounts: usize,
    count: Arc<AtomicUsize>,
    delay: Duration,
) -> (MockServer, Daemon, u16) {
    timed_fixture(accounts, count, delay, Arc::default()).await
}

async fn timed_fixture(
    accounts: usize,
    count: Arc<AtomicUsize>,
    delay: Duration,
    starts: Arc<std::sync::Mutex<Vec<Instant>>>,
) -> (MockServer, Daemon, u16) {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ListAvailableModels"))
        .respond_with(move |request: &wiremock::Request| {
            starts.lock().unwrap().push(Instant::now());
            let ids = if account_index(request) < count.load(Ordering::SeqCst) {
                vec![SOURCE, "claude-sonnet-5", "auto", TARGET]
            } else {
                vec![TARGET]
            };
            let models = ids
                .into_iter()
                .map(|id| json!({"modelId":id,"creditMultiplier":1.0}))
                .collect::<Vec<_>>();
            ResponseTemplate::new(200).set_body_json(json!({"models":models}))
        })
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(ResponseTemplate::new(200).set_delay(delay).set_body_raw(
            generation_body("pong"),
            "application/vnd.amazon.eventstream",
        ))
        .mount(&upstream)
        .await;
    let port = unused_tcp_port();
    let daemon = Daemon::start_http(
        port,
        &format!("{}/generateAssistantResponse", upstream.uri()),
    )
    .await;
    let accounts = (0..accounts)
        .map(|i| {
            json!({
                "id":format!("acc_{:08}",i+1), "email":format!("schedule-{i}@example.test"),
                "machine_id":format!("{:064x}",i+1),"upstream_user_id":format!("synthetic-{i}"),
                "credentials":{"access_token":format!("test-scheduling-{i}"),"region":"us-east-1",
                    "expires_at":4_000_000_000i64,"auth_method":"idc"},
                "subscription":{"kind":"pro"}, "created_at":i+1
            })
        })
        .collect::<Vec<_>>();
    expect_ok(
        daemon
            .call("account.import", json!({"accounts":accounts}))
            .await,
    );
    (upstream, daemon, port)
}

#[tokio::test]
async fn reload_from_explicit_strict_to_default_rotation_serves_a_single_claude_account() {
    async fn effective_rotation(daemon: &Daemon) -> RotationConfig {
        let shown = expect_ok(daemon.call("config.show", json!({})).await);
        serde_json::from_value(shown["effective_json"]["pool"]["untagged"]["rotation"].clone())
            .unwrap()
    }

    let _guard = HTTP_TEST_LOCK.lock().await;
    let (upstream, daemon, port) = fixture(1, Arc::new(AtomicUsize::new(1)), Duration::ZERO).await;
    let pid = daemon.child.id();
    let base = toml::to_string_pretty(&read_config(&daemon).await).unwrap();
    let legacy = |mode: &str| {
        format!(
            r#"{base}
[pool.untagged]
mode = "{mode}"
[pool.untagged.rotation]
{LEGACY_ROTATION}"#
        )
    };
    let result = reload_text(&daemon, &legacy("observe")).await;
    assert_eq!(result["applied"], true, "{result}");
    assert_eq!(
        effective_rotation(&daemon).await,
        toml::from_str::<RotationConfig>(LEGACY_ROTATION).unwrap()
    );
    refresh(&daemon).await;
    until(&daemon, |s| {
        s["claude_accounts"] == 1
            && s["rotation"]["inventory"] == 1
            && s["rotation"]["emergency"] == false
            && s["on_duty"] == 0
    })
    .await;
    let result = reload_text(&daemon, &legacy("enforce")).await;
    assert_eq!(result["applied"], false, "{result}");
    assert!(
        result["error"]
            .as_str()
            .is_some_and(|error| error.contains("activation_not_ready")),
        "{result}"
    );

    let minimal = format!("{base}\n[pool.scheduling]\nmode = \"auto\"\n");
    let result = reload_text(&daemon, &minimal).await;
    assert_eq!(result["applied"], true, "{result}");
    assert_eq!(result["needs_restart"], json!([]));
    let rotation = effective_rotation(&daemon).await;
    assert_eq!(
        (
            rotation.active_minutes,
            rotation.rest_minutes,
            rotation.batch_interval_minutes
        ),
        (60, 30, 10)
    );
    assert_eq!(rotation.shortage_policy, ShortagePolicy::Adaptive);
    assert!(rotation.prefer_continuity && rotation.allow_shift_extension);
    assert_eq!(rotation.max_shift_extension_minutes, 15);
    until(&daemon, |s| {
        s["rotation"]["emergency"] == true
            && s["on_duty"] == 1
            && s["rotation"]["effective_rest_minutes"] == 5
            && s["ordinary_slots"].as_u64().is_some_and(|count| count > 0)
    })
    .await;
    let before = expect_ok(
        daemon
            .call("pool", json!({"provider":"kiro","model":SOURCE}))
            .await,
    );
    let deadline = before["schedule"]["accounts"][0]["deadline_ms"]
        .as_u64()
        .unwrap();

    // Neither a rejected update nor reloading an equivalent policy can
    // retire the sole active identity or renew its shift.
    let invalid = format!("{minimal}batch_interval_minutes = 7\n");
    let result = reload_text(&daemon, &invalid).await;
    assert_eq!(result["applied"], false, "{result}");
    assert_eq!(effective_rotation(&daemon).await, rotation);
    let expanded = toml::from_str::<Config>(&minimal).unwrap();
    publish(&daemon, &expanded).await;
    assert_eq!(effective_rotation(&daemon).await, rotation);
    let after = expect_ok(
        daemon
            .call("pool", json!({"provider":"kiro","model":SOURCE}))
            .await,
    );
    assert_eq!(after["schedule"]["accounts"][0]["deadline_ms"], deadline);
    assert_eq!(daemon.child.id(), pid);
    assert_eq!(generate(&daemon, port, SOURCE, true).await, 200);
    let calls = upstream
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.url.path() == "/generateAssistantResponse")
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 1);
    assert_eq!(account_index(&calls[0]), 0);
    let body: Value = calls[0].body_json().unwrap();
    assert_eq!(
        body["conversationState"]["currentMessage"]["userInputMessage"]["modelId"],
        SOURCE
    );
    daemon.stop().await;
}

#[tokio::test]
async fn selected_scope_keeps_the_service_boundary_and_shows_pending_catalogs() {
    use crosslane_core::config::ServiceAccountTags;
    let _guard = HTTP_TEST_LOCK.lock().await;
    let claude = Arc::new(AtomicUsize::new(5));
    let (upstream, daemon, port) = fixture(6, Arc::clone(&claude), Duration::ZERO).await;
    let ids = (1..=4).map(|i| format!("acc_{i:08}")).collect::<Vec<_>>();
    expect_ok(
        daemon
            .call("account.tag", json!({"ids":ids, "add":["prod","team-a"]}))
            .await,
    );
    let mut cfg = read_config(&daemon).await;
    cfg.proxy_service[0].account_tag = Some(ServiceAccountTags::One("team-a".into()));
    for mode in ["observe", "auto"] {
        let raw = format!(
            r#"{}
[pool.scheduling]
mode = "{mode}"
scope = "selected"
tags = ["prod"]
pool_size = 1
baseline_concurrency = 1
active_minutes = 60
rest_minutes = 30
target_concurrency = 2
max_concurrency = 3
[pool.scheduling.catalog]
refresh_seconds = 2
"#,
            toml::to_string_pretty(&cfg).unwrap()
        );
        let reload = reload_text(&daemon, &raw).await;
        assert_eq!(reload["applied"], true, "{reload}");
        refresh(&daemon).await;
        until(&daemon, |s| {
            s["scope"] == "selected" && s["claude_accounts"] == 4 && s["on_duty"] == 1
        })
        .await;
    }
    let list = || daemon.call("v2.account.list", json!({"provider":"kiro"}));
    let accounts = expect_ok(list().await);
    let accounts = accounts["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 6);
    for row in accounts {
        let id = row["id"].as_str().unwrap();
        assert_eq!(
            row["details"]["scheduling_managed"],
            ids.iter().any(|i| i == id)
        );
        assert_eq!(
            row["details"]["claude_status"],
            if id == "acc_00000006" {
                "non_claude"
            } else {
                "claude"
            }
        );
    }
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
    // After the activation sweep only the scheduled tags need a fast scan.
    tokio::time::sleep(Duration::from_millis(1250)).await;
    let offset = upstream.received_requests().await.unwrap().len();
    claude.store(0, Ordering::SeqCst);
    until(&daemon, |s| s["pending_accounts"] == 4).await;
    let requests = upstream.received_requests().await.unwrap();
    let scanned = requests[offset..]
        .iter()
        .filter(|r| r.url.path() == "/ListAvailableModels")
        .map(account_index)
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(scanned, (0..4).collect());
    // Every account now advertises GPT. The two untagged ones are outside
    // this service and the four tagged ones must first clear confirmation.
    let accounts = expect_ok(list().await);
    assert_eq!(
        accounts["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| a["details"]["claude_status"] == "pending")
            .count(),
        4
    );
    assert_ne!(generate(&daemon, port, SOURCE, false).await, 200);
    assert_ne!(generate(&daemon, port, TARGET, false).await, 200);
    let calls = upstream
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path() == "/generateAssistantResponse")
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 1);
    assert!(account_index(&calls[0]) < 4);
    daemon.stop().await;
}

#[tokio::test]
async fn verified_loss_uses_an_authorized_target_once_and_recovery_prefers_claude() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    let claude = Arc::new(AtomicUsize::new(6));
    let (upstream, daemon, port) = fixture(8, Arc::clone(&claude), Duration::ZERO).await;
    configure(&daemon, 6, 2).await;
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
    assert_eq!(generate(&daemon, port, "kiro-fast", false).await, 200);
    let pool = expect_ok(
        daemon
            .call("pool", json!({"provider":"kiro","model":SOURCE}))
            .await,
    );
    let qps = &pool["schedule"]["qps"];
    assert!(qps["gateway_60s"].as_f64().unwrap() >= 2. / 60.);
    assert_eq!(qps["claude_60s"], 1. / 60.);
    assert!(pool["schedule"]["oldest_wait_ms"].is_null());
    let removed = Instant::now();
    claude.store(0, Ordering::SeqCst);
    refresh(&daemon).await;
    let detected = Instant::now();
    // A single sweep is insufficient and cannot silently switch models.
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 503);
    until(&daemon, |s| s["failover"]["scopes"][0]["approved"] == true).await;
    assert_ne!(generate(&daemon, port, SOURCE, true).await, 200);
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
    eprintln!(
        "Kiro mock, 6 lost Claude / 2 ready GPT: forced detection {:?}, first successful GPT response after detection {:?}",
        detected.duration_since(removed),
        detected.elapsed()
    );
    // The example explicitly requires a five-second end-to-start gap.
    assert!(removed.elapsed() >= Duration::from_secs(5));
    until(&daemon, |s| {
        s["failover"]["scopes"][0]["first_success_ms"].is_number()
    })
    .await;
    claude.store(6, Ordering::SeqCst);
    refresh(&daemon).await;
    until(&daemon, |s| s["ordinary_slots"].as_u64().unwrap_or(0) > 0).await;
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
    let calls = upstream
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|req| req.url.path() == "/generateAssistantResponse")
        .map(|req| {
            let data: Value = req.body_json().unwrap();
            let model = &data["conversationState"]["currentMessage"]["userInputMessage"]["modelId"];
            (account_index(&req) < 6, model.as_str().unwrap().to_owned())
        })
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        [
            (true, SOURCE.into()),
            (false, TARGET.into()),
            (false, TARGET.into()),
            (true, SOURCE.into())
        ]
    );
    daemon.stop().await;
}

#[tokio::test]
#[ignore = "real catalog clock, two automatic failover scenarios"]
async fn automatic_claude_loss_reaches_gpt_within_a_minute_without_manual_refresh() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    for ready in [2, 0] {
        let original = 120 - ready;
        let claude = Arc::new(AtomicUsize::new(original));
        let starts = Arc::default();
        let (upstream, daemon, port) = timed_fixture(
            120,
            Arc::clone(&claude),
            Duration::ZERO,
            Arc::clone(&starts),
        )
        .await;
        configure(&daemon, original, ready).await;
        assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
        assert_eq!(generate(&daemon, port, "auto", false).await, 200);
        // No config change or manual refresh after the upstream change.
        let removed = Instant::now();
        claude.store(0, Ordering::SeqCst);
        until_for(&daemon, Duration::from_secs(45), |s| {
            s["pending_accounts"] == original
                && s["refresh_seconds"] == 30
                && s["confirmation_interval_seconds"] == 20
                && s["current_requests_per_second_limit"] == 12
        })
        .await;
        let detected = removed.elapsed();
        assert_eq!(generate(&daemon, port, SOURCE, false).await, 503);
        assert_ne!(generate(&daemon, port, "auto", false).await, 200);
        until_for(&daemon, Duration::from_secs(35), |s| {
            s["failover"]["scopes"][0]["approved"] == true
                && s["accounts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|a| a["group"] == "non_claude" && a["reason"] == "available")
        })
        .await;
        assert_ne!(generate(&daemon, port, SOURCE, true).await, 200);
        assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
        let elapsed = removed.elapsed();
        eprintln!("Kiro mock, {original} lost / {ready} GPT-only, automatic detection {detected:?}, first GPT response {elapsed:?}");
        assert!(elapsed >= Duration::from_secs(if ready > 0 { 5 } else { 20 }));
        assert!(elapsed < Duration::from_secs(60));
        // The approved source is the exact Claude ID. Loss of the auto
        // router must not widen that permission to another request.
        assert_ne!(generate(&daemon, port, "auto", false).await, 200);
        let requests = upstream.received_requests().await.unwrap();
        let pages = starts
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|&t| t >= removed)
            .collect::<Vec<_>>();
        assert!(pages.len() >= 240);
        let peak = pages
            .iter()
            .enumerate()
            .map(|(i, start)| {
                pages[i..]
                    .iter()
                    .take_while(|&&t| t.duration_since(*start) < Duration::from_secs(1))
                    .count()
            })
            .max()
            .unwrap();
        eprintln!("ListAvailableModels: {} pages, peak {peak}/s", pages.len());
        // Measure at the mock, allowing for scheduler and loopback jitter.
        assert!(pages[119].duration_since(pages[0]) >= Duration::from_millis(9800));
        let calls = requests
            .iter()
            .filter(|r| r.url.path() == "/generateAssistantResponse")
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), 3);
        for (call, expected) in calls.iter().zip([SOURCE, "auto", TARGET]) {
            let body: Value = call.body_json().unwrap();
            assert_eq!(
                body["conversationState"]["currentMessage"]["userInputMessage"]["modelId"],
                expected
            );
        }
        assert!(ready == 0 || account_index(calls[2]) >= original);
        daemon.stop().await;
    }
}

#[tokio::test]
async fn simultaneous_loss_stops_target_replays_and_lets_claude_return_independently() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    let claude = Arc::new(AtomicUsize::new(6));
    let (upstream, daemon, port) = fixture(8, Arc::clone(&claude), Duration::ZERO).await;
    configure(&daemon, 6, 2).await;
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .and(wiremock::matchers::body_partial_json(json!({
            "conversationState":{"currentMessage":{"userInputMessage":{"modelId":TARGET}}}
        })))
        .respond_with(
            ResponseTemplate::new(503)
                .insert_header("retry-after", "120")
                .set_body_json(json!({"scope":"model","message":"service unavailable"})),
        )
        .with_priority(1)
        .expect(1)
        .mount(&upstream)
        .await;

    claude.store(0, Ordering::SeqCst);
    refresh(&daemon).await;
    until(&daemon, |s| s["failover"]["scopes"][0]["approved"] == true).await;
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 503);
    until(&daemon, |s| {
        let target = &s["failover"]["targets"][0];
        target["status"] == "paused" && target["inflight"] == 0
    })
    .await;

    // All calls enter after the explicit model-wide rejection. Neither a
    // second GPT identity nor a strict caller can bypass this cooldown.
    let mut wave = tokio::task::JoinSet::new();
    let client = reqwest::Client::new();
    for _ in 0..12 {
        let request = chat_request(&client, &daemon, port, SOURCE).timeout(Duration::from_secs(8));
        wave.spawn(async move { request.send().await.unwrap().status().as_u16() });
    }
    while let Some(result) = wave.join_next().await {
        assert_eq!(result.unwrap(), 503);
    }
    assert_eq!(generate(&daemon, port, SOURCE, true).await, 503);
    claude.store(6, Ordering::SeqCst);
    refresh(&daemon).await;
    until(&daemon, |s| s["ordinary_slots"].as_u64().unwrap_or(0) > 0).await;
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
    until(&daemon, |s| {
        s["failover"]["targets"][0]["status"] == "paused"
            && s["managed_inflight"]["total"] == 0
            && s["managed_inflight"]["reserved"] == 0
            && s["queued"] == 0
    })
    .await;
    let calls = upstream
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path() == "/generateAssistantResponse")
        .map(|r| {
            let data: Value = r.body_json().unwrap();
            data["conversationState"]["currentMessage"]["userInputMessage"]["modelId"].clone()
        })
        .collect::<Vec<_>>();
    assert_eq!(calls, [TARGET, SOURCE]);
    daemon.stop().await;
}

/// Use real elapsed time for the hold and the local queue deadline. The
/// ordinary suite covers the same limits with a deterministic virtual clock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "local load test with 18-second generations, run with --release --ignored"]
async fn one_hundred_qps_with_eighteen_second_generations() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    let (upstream, daemon, port) = fixture(
        120,
        Arc::new(AtomicUsize::new(120)),
        Duration::from_secs(18),
    )
    .await;
    let mut cfg = read_config(&daemon).await;
    // Fix the roster and per-account limit so all 100 slots stay full
    // until the 2 s admission deadline of even the last arrival has passed.
    let mut policy = toml::from_str::<Config>(include_str!(
        "../../../../docs/examples/kiro-scheduling-peak.toml"
    ))
    .unwrap()
    .pool
    .untagged
    .unwrap();
    assert_eq!(policy.rotation.shortage_policy, ShortagePolicy::Strict);
    assert!(!policy.rotation.prefer_continuity && !policy.rotation.allow_shift_extension);
    policy.claude.size_mode = SizeMode::Fixed;
    policy.claude.fixed_size = Some(50);
    policy.claude.adaptive.mode = AdaptiveMode::Manual;
    policy.claude.adaptive.manual_limit = 2;
    cfg.pool.untagged = Some(policy);
    publish(&daemon, &cfg).await;
    refresh(&daemon).await;
    until(&daemon, |s| {
        s["claude_accounts"] == 120 && s["rotation"]["covered"] == true
    })
    .await;
    cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Enforce;
    publish(&daemon, &cfg).await;
    until(&daemon, |s| s["ordinary_slots"] == 100).await;
    eprintln!("Kiro load test ready: 100 ordinary slots, 50 accounts");

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(35))
        .build()
        .unwrap();
    let mut calls = tokio::task::JoinSet::new();
    let started = tokio::time::Instant::now();
    for i in 0..200 {
        tokio::time::sleep_until(started + Duration::from_millis(10 * i)).await;
        let request = chat_request(&client, &daemon, port, SOURCE);
        calls.spawn(async move {
            let response = request.send().await.unwrap();
            let status = response.status().as_u16();
            if status == 503 {
                assert!(response.headers().contains_key("retry-after"));
                let error: Value = response.json().await.unwrap();
                assert_eq!(error["error"]["message"], "Service busy, please retry");
                return false;
            }
            let body: Value = response.json().await.unwrap();
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["choices"][0]["message"]["content"], "pong");
            true
        });
    }
    until(&daemon, |s| {
        s["managed_inflight"]["total"] == 100 && s["queued"] == 0
    })
    .await;
    eprintln!(
        "Kiro load test: 100 in flight, queue drained after {:?}",
        started.elapsed()
    );
    let mut completed = 0;
    while let Some(result) = calls.join_next().await {
        completed += usize::from(result.unwrap());
    }
    assert_eq!(completed, 100);
    let mut starts = [0usize; 120];
    for req in upstream.received_requests().await.unwrap() {
        if req.url.path() == "/generateAssistantResponse" {
            let body: Value = req.body_json().unwrap();
            assert_eq!(
                body["conversationState"]["currentMessage"]["userInputMessage"]["modelId"],
                SOURCE
            );
            starts[account_index(&req)] += 1;
        }
    }
    assert_eq!(starts.iter().sum::<usize>(), completed);
    assert_eq!(starts.iter().filter(|&&n| n == 2).count(), 50);
    eprintln!("Kiro load test: 100 served, 100 busy responses, two starts per active account");
    until(&daemon, |s| {
        s["managed_inflight"]["total"] == 0
            && s["managed_inflight"]["reserved"] == 0
            && s["queued"] == 0
            && s["storage_error"].is_null()
    })
    .await;
    daemon.stop().await;
}

#[tokio::test]
async fn manual_probe_needs_a_successful_terminal_response_even_in_legacy_mode() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ListAvailableModels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "models":[{"modelId":SOURCE}]
        })))
        .mount(&upstream)
        .await;
    let index = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(move |_: &wiremock::Request| {
            let reason = ["THROTTLED", "FAILED", "CONTENT_FILTERED", "END_TURN"]
                [index.fetch_add(1, Ordering::SeqCst)];
            let mut body =
                event_stream_frame("assistantResponseEvent", json!({"content":"partial text"}));
            body.extend(event_stream_frame(
                "messageMetadataEvent",
                json!({"messageMetadataEvent":{"stopReason":reason}}),
            ));
            ResponseTemplate::new(200).set_body_raw(body, "application/vnd.amazon.eventstream")
        })
        .expect(4)
        .mount(&upstream)
        .await;
    let daemon = Daemon::start_http(
        unused_tcp_port(),
        &format!("{}/generateAssistantResponse", upstream.uri()),
    )
    .await;
    expect_ok(
        daemon
            .call(
                "account.import",
                json!({"accounts":[{
                    "id":"acc_00000001","email":"probe@example.test","machine_id":"1".repeat(64),
                    "credentials":{"access_token":"fixture","region":"us-east-1",
                        "expires_at":4_000_000_000i64,"auth_method":"idc"},
                    "subscription":{"kind":"pro"},"created_at":1
                }]}),
            )
            .await,
    );
    for good in [false, false, false, true] {
        let result = expect_ok(
            daemon
                .call("account.probe", json!({"id":"acc_00000001"}))
                .await,
        );
        assert_eq!(result["probe"]["ok"], good, "{result}");
        assert_eq!(result["ok"], good);
    }
    daemon.stop().await;
}
