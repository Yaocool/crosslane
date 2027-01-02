//! Exercise live configuration, account discovery and the final wire model.
//! Every upstream endpoint is served by the local fixture, with invented IDs.
use super::*;
use crosslane_core::config::{
    AdaptiveMode, FailoverWhen, RotationConfig, ShortagePolicy, SizeMode, UntaggedMode,
};
use serde_json::{json, Value};

const SOURCE: &str = "claude-opus-5";
const OPUS_55: &str = "claude-opus-5.5";
// Deliberately absent from the static Kiro catalog.
const FUTURE: &str = "claude-opus-9.2";
const SONNET: &str = "claude-sonnet-5";
const WITHOUT_SONNET: usize = usize::MAX;
const TARGET: &str = "gpt-5.6-sol";
const TERRA: &str = "gpt-5.6-terra";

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

async fn configure(
    daemon: &Daemon,
    claude_count: usize,
    gpt_only: usize,
    confirmation_gaps: Option<(u64, u64)>,
) {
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
    if let Some((identity, group)) = confirmation_gaps {
        policy.catalog.confirmation_interval_seconds = identity;
        rule.absence_recheck_seconds = group;
    }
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
    timed_fixture(accounts, count, delay, Duration::ZERO, Arc::default()).await
}

type CatalogStarts = Arc<std::sync::Mutex<Vec<(Instant, usize)>>>;

async fn timed_fixture(
    accounts: usize,
    count: Arc<AtomicUsize>,
    generation_delay: Duration,
    catalog_delay: Duration,
    starts: CatalogStarts,
) -> (MockServer, Daemon, u16) {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ListAvailableModels"))
        .respond_with(move |request: &wiremock::Request| {
            starts
                .lock()
                .unwrap()
                .push((Instant::now(), account_index(request)));
            let inventory = count.load(Ordering::SeqCst);
            let ids = if inventory == WITHOUT_SONNET && account_index(request) == 0 {
                vec![SOURCE, FUTURE, "auto", TARGET, TERRA]
            } else if account_index(request)
                < if inventory == WITHOUT_SONNET {
                    1
                } else {
                    inventory
                }
            {
                vec![SOURCE, OPUS_55, FUTURE, SONNET, "auto", TARGET, TERRA]
            } else {
                vec![TARGET, TERRA]
            };
            let models = ids
                .into_iter()
                .map(|id| json!({"modelId":id,"creditMultiplier":1.0}))
                .collect::<Vec<_>>();
            ResponseTemplate::new(200)
                .set_delay(catalog_delay)
                .set_body_json(json!({"models":models}))
        })
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(generation_delay)
                .set_body_raw(
                    generation_body("pong"),
                    "application/vnd.amazon.eventstream",
                ),
        )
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

async fn posted_models(upstream: &MockServer) -> Vec<(usize, String)> {
    upstream
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|req| req.url.path() == "/generateAssistantResponse")
        .map(|req| {
            let data: Value = req.body_json().unwrap();
            let model = &data["conversationState"]["currentMessage"]["userInputMessage"]["modelId"];
            (account_index(&req), model.as_str().unwrap().to_owned())
        })
        .collect()
}

#[tokio::test]
async fn default_capacity_routing_preserves_the_old_map_across_loss_recovery_and_disable() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    let claude = Arc::new(AtomicUsize::new(1));
    let (upstream, daemon, port) = fixture(2, Arc::clone(&claude), Duration::ZERO).await;
    let mut cfg = read_config(&daemon).await;
    cfg.model_mapping
        .push(crosslane_core::config::ModelMappingRule {
            name: "old".into(),
            source_models: vec!["claude*".into()],
            target_models: vec![TERRA.into()],
            ..Default::default()
        });
    // Accelerate the normal catalog clock only. No operator-triggered
    // refresh is needed to discover loss, prove absence, or switch back.
    cfg.pool
        .untagged
        .get_or_insert_default()
        .catalog
        .refresh_seconds = 3;
    publish(&daemon, &cfg).await;
    until(&daemon, |s| {
        s["claude_accounts"] == 1 && s["non_claude_accounts"] == 1
    })
    .await;
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
    cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Enforce;
    publish(&daemon, &cfg).await;
    until(&daemon, |s| {
        s["on_duty"] == 1 && s["capacity_fallback_model"] == TERRA
    })
    .await;
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
    assert_eq!(generate(&daemon, port, FUTURE, false).await, 200);
    claude.store(0, Ordering::SeqCst);
    until(&daemon, |s| {
        s["failover"]["scopes"].as_array().is_some_and(|scopes| {
            scopes.iter().any(|row| {
                row["model"] == SOURCE && row["approved"] == true && row["proof_status"] == "absent"
            })
        })
    })
    .await;
    assert_ne!(generate(&daemon, port, SOURCE, true).await, 200);
    let models: Value = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}/v1/models"))
        .bearer_auth(daemon.api_key.as_ref().unwrap())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect::<Vec<_>>();
    assert!(ids.contains(&FUTURE), "{ids:?}");
    assert!(ids.iter().all(|id| !id.contains('*')));
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
    assert_eq!(generate(&daemon, port, FUTURE, false).await, 200);
    claude.store(1, Ordering::SeqCst);
    until(&daemon, |s| s["ordinary_slots"].as_u64().unwrap_or(0) > 0).await;
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
    assert_eq!(generate(&daemon, port, FUTURE, false).await, 200);
    cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe;
    publish(&daemon, &cfg).await;
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
    let calls = posted_models(&upstream).await;
    assert_eq!(
        calls.iter().map(|(_, m)| m.as_str()).collect::<Vec<_>>(),
        [TERRA, SOURCE, FUTURE, TERRA, TERRA, SOURCE, FUTURE, TERRA]
    );
    assert_eq!((calls[3].0, calls[4].0), (1, 1));
    daemon.stop().await;
}

#[tokio::test]
async fn default_capacity_skips_the_old_blanket_map_before_resolving_explicit_overrides() {
    use crosslane_core::config::ModelMappingRule;
    let _guard = HTTP_TEST_LOCK.lock().await;
    let (upstream, daemon, port) = fixture(2, Arc::new(AtomicUsize::new(1)), Duration::ZERO).await;
    let mut cfg = read_config(&daemon).await;
    cfg.model_mapping = vec![
        ModelMappingRule {
            name: "old".into(),
            source_models: vec!["claude*".into()],
            target_models: vec![TERRA.into()],
            ..Default::default()
        },
        ModelMappingRule {
            name: "specific".into(),
            source_models: vec![FUTURE.into()],
            target_models: vec![TARGET.into()],
            priority: 10,
            ..Default::default()
        },
    ];
    cfg.pool.untagged = Some(Default::default());
    publish(&daemon, &cfg).await;
    refresh(&daemon).await;
    until(&daemon, |s| {
        s["claude_accounts"] == 1 && s["non_claude_accounts"] == 1
    })
    .await;
    cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Enforce;
    publish(&daemon, &cfg).await;
    let preview =
        || {
            daemon.call("pool", json!({
        "model":FUTURE, "service_id":cfg.proxy_service[0].id, "api_key_id":cfg.api_key[0].id
    }))
        };
    let view = expect_ok(preview().await);
    assert_eq!(view["mapping_rule"], "specific");
    assert_eq!(view["mapped_model"], TARGET);
    assert_eq!(generate(&daemon, port, FUTURE, false).await, 200);
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
    cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe;
    publish(&daemon, &cfg).await;
    assert_eq!(expect_ok(preview().await)["mapping_rule"], "old");
    assert_eq!(generate(&daemon, port, FUTURE, false).await, 200);
    assert_eq!(
        posted_models(&upstream)
            .await
            .iter()
            .map(|(_, m)| m.as_str())
            .collect::<Vec<_>>(),
        [TARGET, SOURCE, TERRA]
    );
    daemon.stop().await;
}

#[tokio::test]
async fn default_capacity_tracks_service_membership_without_overriding_unmanaged_maps() {
    use crosslane_core::config::{SchedulingScope, ServiceAccountTags};
    let _guard = HTTP_TEST_LOCK.lock().await;
    let (upstream, daemon, port) = fixture(3, Arc::new(AtomicUsize::new(3)), Duration::ZERO).await;
    let mut cfg = read_config(&daemon).await;
    cfg.proxy_service[0].account_tag = Some(ServiceAccountTags::One("team".into()));
    cfg.model_mapping
        .push(crosslane_core::config::ModelMappingRule {
            name: "old".into(),
            source_models: vec!["claude*".into()],
            target_models: vec![TERRA.into()],
            ..Default::default()
        });
    let policy = cfg.pool.untagged.get_or_insert_default();
    policy.scope = SchedulingScope::Selected;
    policy.tags = vec!["prod".into()];
    expect_ok(
        daemon
            .call(
                "account.tag",
                json!({"ids":["acc_00000001"],"add":["prod"]}),
            )
            .await,
    );
    expect_ok(
        daemon
            .call(
                "account.tag",
                json!({"ids":["acc_00000002"],"add":["team"]}),
            )
            .await,
    );
    publish(&daemon, &cfg).await;
    refresh(&daemon).await;
    until(&daemon, |s| s["claude_accounts"] == 1).await;
    cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Enforce;
    publish(&daemon, &cfg).await;
    let scope = || daemon.call("config.show", json!({"include_capacity_scope":true}));
    assert_eq!(expect_ok(scope().await)["capacity_service_ids"], json!([]));
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
    assert_eq!(posted_models(&upstream).await, [(1, TERRA.into())]);
    let stats = expect_ok(
        daemon
            .call("stats", json!({"detail":true,"recent":5}))
            .await,
    );
    let route = &stats["stats"]["recent_requests"][0]["diagnostics"]["routing"];
    assert_eq!(route["sent_model"], TERRA, "{route}");
    assert_eq!(route["mapping_rule"], "old");
    assert_ne!(route["decision"], "unsent");
    expect_ok(
        daemon
            .call(
                "account.tag",
                json!({"ids":["acc_00000002"],"add":["prod"]}),
            )
            .await,
    );
    refresh(&daemon).await;
    until(&daemon, |s| s["claude_accounts"] == 2).await;
    assert_eq!(
        expect_ok(scope().await)["capacity_service_ids"],
        json!([cfg.proxy_service[0].id])
    );
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
    assert_eq!(
        posted_models(&upstream).await,
        [(1, TERRA.into()), (1, SOURCE.into())]
    );
    daemon.stop().await;
}

#[tokio::test]
async fn default_capacity_can_start_on_verified_terra_only_and_respects_key_permissions() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    let (upstream, daemon, port) = fixture(1, Arc::new(AtomicUsize::new(0)), Duration::ZERO).await;
    let mut cfg = read_config(&daemon).await;
    cfg.pool
        .untagged
        .get_or_insert_default()
        .catalog
        .refresh_seconds = 3;
    publish(&daemon, &cfg).await;
    let readiness = || daemon.call("pool", json!({"check_activation":true}));
    let pending = expect_ok(readiness().await);
    assert_eq!(pending["observing"], true);
    assert_eq!(pending["activation_ready"], false);
    // Match the CLI: wait for two complete independent catalog sweeps. A
    // single refresh RPC returning successfully cannot prove group loss.
    tokio::time::timeout(Duration::from_secs(20), async {
        while expect_ok(readiness().await)["activation_ready"] != true {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .expect("verified GPT-only activation");
    cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Enforce;
    publish(&daemon, &cfg).await;
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
    let recovery = explain(&daemon, &cfg, SOURCE, "recovered").await;
    assert_eq!(recovery["scenario_applied"], true, "{recovery}");
    assert_eq!(recovery["predicted_model"], SOURCE);
    assert_eq!(
        explain(&daemon, &cfg, SOURCE, "current").await["predicted_model"],
        TERRA
    );
    // Even without Claude history this is a proven, previously successful
    // transfer. A temporary target outage must not turn into a permanent 400.
    reject_target_once(&upstream, TERRA).await;
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 503);
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 503);
    cfg.api_key[0].allowed_models = vec![SOURCE.into()];
    publish(&daemon, &cfg).await;
    assert_ne!(generate(&daemon, port, SOURCE, false).await, 200);
    assert_eq!(
        posted_models(&upstream).await,
        [(0, TERRA.into()), (0, TERRA.into())]
    );
    daemon.stop().await;
}

#[tokio::test]
async fn default_capacity_only_spills_excess_and_returns_to_free_claude_slots() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    let (upstream, daemon, port) =
        fixture(2, Arc::new(AtomicUsize::new(1)), Duration::from_millis(650)).await;
    let mut cfg = read_config(&daemon).await;
    cfg.pool.untagged = Some(Default::default());
    cfg.pool.max_concurrent_per_account = 2;
    publish(&daemon, &cfg).await;
    refresh(&daemon).await;
    until(&daemon, |s| {
        s["claude_accounts"] == 1 && s["non_claude_accounts"] == 1
    })
    .await;
    cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Enforce;
    publish(&daemon, &cfg).await;
    until(&daemon, |s| s["ordinary_slots"] == 2).await;
    let (first, second, excess) = tokio::join!(
        generate(&daemon, port, FUTURE, false),
        generate(&daemon, port, FUTURE, false),
        async {
            until(&daemon, |s| s["managed_inflight"]["claude"] == 2).await;
            generate(&daemon, port, FUTURE, false).await
        }
    );
    assert_eq!((first, second, excess), (200, 200, 200));
    assert_eq!(generate(&daemon, port, FUTURE, false).await, 200);
    assert_eq!(
        posted_models(&upstream).await,
        [
            (0, FUTURE.into()),
            (0, FUTURE.into()),
            (1, TERRA.into()),
            (0, FUTURE.into())
        ]
    );
    daemon.stop().await;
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
async fn slow_unmanaged_catalog_does_not_block_the_managed_timer() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    let count = Arc::new(AtomicUsize::new(1));
    let (upstream, daemon, _) = fixture(2, Arc::clone(&count), Duration::ZERO).await;
    expect_ok(
        daemon
            .call(
                "account.tag",
                json!({"ids":["acc_00000002"],"add":["outside"]}),
            )
            .await,
    );
    let started = Arc::new(tokio::sync::Notify::new());
    let signal = Arc::clone(&started);
    Mock::given(method("GET"))
        .and(path("/ListAvailableModels"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer test-scheduling-1",
        ))
        .respond_with(move |_: &wiremock::Request| {
            signal.notify_one();
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(5))
                .set_body_json(json!({"models":[{"modelId":TERRA,"creditMultiplier":1.0}]}))
        })
        .with_priority(1)
        .mount(&upstream)
        .await;
    let mut cfg = read_config(&daemon).await;
    cfg.pool
        .untagged
        .get_or_insert_default()
        .catalog
        .refresh_seconds = 1;
    publish(&daemon, &cfg).await;
    tokio::time::timeout(Duration::from_secs(10), started.notified())
        .await
        .unwrap();
    until(&daemon, |s| s["claude_accounts"] == 1).await;
    count.store(0, Ordering::SeqCst);
    until_for(&daemon, Duration::from_secs(3), |s| {
        s["pending_accounts"] == 1
    })
    .await;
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
    // A longer, explicitly configured identity gap must keep newly
    // affected accounts out of the target pool until they are reverified.
    configure(&daemon, 6, 2, Some((20, 5))).await;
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
    // This policy explicitly requires a five-second end-to-start gap.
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
#[ignore = "real catalog clock, four automatic failover scenarios"]
async fn automatic_claude_loss_reaches_gpt_within_ten_seconds_without_manual_refresh() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    for (ready, mid_sweep, excluded) in [(2, true, 2), (2, false, 0), (0, false, 0), (0, true, 0)] {
        let original = 120 - ready;
        let claude = Arc::new(AtomicUsize::new(original));
        let starts = Arc::default();
        // Also cover positive responses in flight at the time of the loss.
        let catalog_delay = if mid_sweep {
            Duration::from_millis(200)
        } else {
            Duration::ZERO
        };
        let (upstream, daemon, port) = timed_fixture(
            120,
            Arc::clone(&claude),
            catalog_delay,
            catalog_delay,
            Arc::clone(&starts),
        )
        .await;
        if excluded > 0 {
            // Keep the last accounts in the scheduled pool but outside this
            // service. A scoped recheck cannot replace their regular scan.
            let mut cfg = read_config(&daemon).await;
            cfg.proxy_service[0].excluded_account_ids = (120 - excluded..120)
                .map(|i| format!("acc_{:08}", i + 1))
                .collect();
            publish(&daemon, &cfg).await;
        }
        configure(&daemon, original, ready, None).await;
        assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
        assert_eq!(generate(&daemon, port, "auto", false).await, 200);
        if mid_sweep {
            // Leave the first few accounts with a positive observation in
            // this sweep. They must be checked promptly in the next one.
            let target = starts.lock().unwrap().len() + 10;
            until_for(&daemon, Duration::from_secs(12), |_| {
                starts.lock().unwrap().len() >= target
            })
            .await;
        }
        // No config change or manual refresh after the upstream change.
        let removed = Instant::now();
        claude.store(0, Ordering::SeqCst);
        let budget = Duration::from_secs(10);
        until_for(&daemon, budget, |s| {
            // During a mixed sweep some accounts can finish both identity
            // checks before others get their first negative observation.
            s["claude_accounts"] == 0
                && s["pending_accounts"].as_u64().unwrap()
                    + s["non_claude_accounts"].as_u64().unwrap()
                    == 120
                && s["refresh_seconds"] == 5
                && s["confirmation_interval_seconds"] == 2
                && s["current_requests_per_second_limit"] == 80
        })
        .await;
        let detected = removed.elapsed();
        assert!(
            detected < Duration::from_secs(10),
            "detection took {detected:?}"
        );
        assert_eq!(generate(&daemon, port, SOURCE, false).await, 503);
        assert_ne!(generate(&daemon, port, "auto", false).await, 200);
        until_for(&daemon, budget.saturating_sub(removed.elapsed()), |s| {
            s["failover"]["scopes"][0]["approved"] == true
                && s["accounts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|a| a["group"] == "non_claude" && a["reason"] == "available")
        })
        .await;
        assert_ne!(generate(&daemon, port, SOURCE, true).await, 200);
        let before_transfer = Instant::now();
        assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
        let elapsed = removed.elapsed();
        eprintln!("Kiro mock, {original} lost / {ready} GPT-only, {excluded} excluded, mid-sweep={mid_sweep}, catalog delay {catalog_delay:?}, automatic detection {detected:?}, first GPT response {elapsed:?}");
        assert!(elapsed >= Duration::from_secs(if ready > 0 { 1 } else { 2 }));
        assert!(
            elapsed < budget,
            "first successful GPT response took {elapsed:?}"
        );
        // The approved source is the exact Claude ID. Loss of the auto
        // router must not widen that permission to another request.
        assert_ne!(generate(&daemon, port, "auto", false).await, 200);
        let requests = upstream.received_requests().await.unwrap();
        let pages = starts
            .lock()
            .unwrap()
            .iter()
            .map(|&(t, _)| t)
            .filter(|&t| t >= removed && t < before_transfer)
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
        assert!(pages[119].duration_since(pages[0]) >= Duration::from_millis(1400));
        let calls = requests
            .iter()
            .filter(|r| r.url.path() == "/generateAssistantResponse")
            .collect::<Vec<_>>();
        let expected_models = [SOURCE, "auto", TARGET];
        assert_eq!(calls.len(), expected_models.len());
        for (call, expected) in calls.iter().zip(expected_models) {
            let body: Value = call.body_json().unwrap();
            assert_eq!(
                body["conversationState"]["currentMessage"]["userInputMessage"]["modelId"],
                expected
            );
        }
        // A former Claude account may now qualify alongside a GPT-only
        // account. Independently check its wire observations before sending.
        let selected = account_index(calls[2]);
        assert!(selected < 120 - excluded);
        for outside in 120 - excluded..120 {
            assert!(
                starts
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|&(at, id)| { id == outside && at >= removed && at < before_transfer }),
                "regular refresh omitted account {outside}"
            );
        }
        if selected < original {
            let samples = starts.lock().unwrap();
            let mut checks = samples.iter().filter_map(|&(at, id)| {
                (id == selected && at >= removed && at + catalog_delay <= before_transfer)
                    .then_some(at)
            });
            let first = checks.next().unwrap();
            assert!(checks.any(|at| at >= first + catalog_delay + Duration::from_secs(2)));
        }
        daemon.stop().await;
    }
}

async fn reject_target_once(upstream: &MockServer, model: &str) {
    Mock::given(method("POST"))
        .and(path("/generateAssistantResponse"))
        .and(wiremock::matchers::body_partial_json(json!({
            "conversationState":{"currentMessage":{"userInputMessage":{"modelId":model}}}
        })))
        .respond_with(
            ResponseTemplate::new(503)
                .insert_header("retry-after", "120")
                .set_body_json(json!({"scope":"model","message":"service unavailable"})),
        )
        .with_priority(1)
        .expect(1)
        .mount(upstream)
        .await;
}

#[tokio::test]
async fn simultaneous_loss_stops_target_replays_and_lets_claude_return_independently() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    let claude = Arc::new(AtomicUsize::new(6));
    let (upstream, daemon, port) = fixture(8, Arc::clone(&claude), Duration::ZERO).await;
    configure(&daemon, 6, 2, None).await;
    reject_target_once(&upstream, TARGET).await;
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
        wave.spawn(async move {
            let response = request.send().await.unwrap();
            let status = response.status().as_u16();
            assert_eq!(status, 503, "{}", response.text().await.unwrap());
        });
    }
    while let Some(result) = wave.join_next().await {
        result.unwrap();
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

fn routing_map(
    name: &str,
    kind: &str,
    source: &str,
    target: &str,
) -> crosslane_core::config::ModelMappingRule {
    crosslane_core::config::ModelMappingRule {
        name: name.into(),
        kind: kind.into(),
        source_models: vec![source.into()],
        target_models: vec![target.into()],
        ..Default::default()
    }
}

async fn explain(daemon: &Daemon, cfg: &Config, model: &str, scenario: &str) -> Value {
    let output = expect_ok(
        daemon
            .call(
                "pool",
                json!({"model":model,"service_id":cfg.proxy_service[0].id,
        "api_key_id":cfg.api_key[0].id,"explain":true,"scenario":scenario}),
            )
            .await,
    );
    output["diagnostics"]["routing"].clone()
}

#[tokio::test]
async fn kiro_resolves_versions_with_and_without_scheduling_and_model_maps() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    let (upstream, daemon, port) = fixture(2, Arc::new(AtomicUsize::new(1)), Duration::ZERO).await;
    let mut cfg = read_config(&daemon).await;
    cfg.features.enable_model_fallback = false;
    const REQUEST: &str = "claude-opus-5.6";
    for mode in [
        None,
        Some(UntaggedMode::Observe),
        Some(UntaggedMode::Enforce),
    ] {
        cfg.pool.untagged = mode.map(|mode| crosslane_core::config::UntaggedConfig {
            mode,
            ..Default::default()
        });
        cfg.model_mapping.clear();
        publish(&daemon, &cfg).await;
        match mode {
            None => refresh(&daemon).await,
            Some(UntaggedMode::Observe) => {
                refresh(&daemon).await;
                until(&daemon, |s| {
                    s["claude_accounts"] == 1 && s["non_claude_accounts"] == 1
                })
                .await;
            }
            _ => until(&daemon, |s| s["on_duty"] == 1).await,
        }
        let before = posted_models(&upstream).await;
        assert_ne!(
            generate(&daemon, port, REQUEST, true).await,
            200,
            "{mode:?}"
        );
        assert_eq!(posted_models(&upstream).await, before);
        assert_eq!(
            generate(&daemon, port, "claude-opus-5-5", true).await,
            200,
            "{mode:?}"
        );
        assert_eq!(
            posted_models(&upstream).await.last(),
            Some(&(0, OPUS_55.into()))
        );
        for model in [REQUEST, "claude-opus-5-6", "opus5.6", "claude-5.6-opus"] {
            assert_eq!(
                generate(&daemon, port, model, false).await,
                200,
                "{mode:?} {model}"
            );
            assert_eq!(
                posted_models(&upstream).await.last(),
                Some(&(0, OPUS_55.into()))
            );
        }
        assert_eq!(
            generate(&daemon, port, "claude-opus-latest", false).await,
            200
        );
        assert_eq!(
            posted_models(&upstream).await.last(),
            Some(&(0, FUTURE.into()))
        );
        cfg.model_mapping = vec![
            routing_map("alias", "alias", "client-alias", REQUEST),
            routing_map("redirect", "replace", "claude-sonnet-*", REQUEST),
            routing_map("pin", "replace", REQUEST, SOURCE),
        ];
        publish(&daemon, &cfg).await;
        let resolution = expect_ok(
            daemon
                .call(
                    "models.resolve",
                    json!({
                        "model":"client-alias","service_id":cfg.proxy_service[0].id,
                        "api_key_id":cfg.api_key[0].id
                    }),
                )
                .await,
        );
        assert_eq!(resolution["mapped_model"], REQUEST, "{mode:?} {resolution}");
        assert_eq!(
            resolution["resolved_model"], OPUS_55,
            "{mode:?} {resolution}"
        );
        for (input, expected) in [
            ("client-alias", OPUS_55),
            (SONNET, OPUS_55),
            (REQUEST, SOURCE),
        ] {
            assert_eq!(
                generate(&daemon, port, input, false).await,
                200,
                "{mode:?} {input}"
            );
            assert_eq!(
                posted_models(&upstream).await.last(),
                Some(&(0, expected.into()))
            );
            let stats = expect_ok(
                daemon
                    .call("stats", json!({"detail":true,"recent":1}))
                    .await,
            );
            let row = &stats["stats"]["recent_requests"][0];
            assert_eq!(
                row["model_steps"][1]["reason"], "model_map",
                "{mode:?} {input}"
            );
            if expected == OPUS_55 {
                assert_eq!(
                    row["model_path"],
                    json!([input, REQUEST, OPUS_55]),
                    "{mode:?}"
                );
                assert_eq!(row["model_steps"][2]["reason"], "version_fallback");
            } else {
                assert_eq!(row["model_path"], json!([input, expected]), "{mode:?}");
            }
        }
    }
    cfg.model_mapping = vec![routing_map("old", "replace", "claude*", TERRA)];
    publish(&daemon, &cfg).await;
    let preview = explain(&daemon, &cfg, REQUEST, "current").await;
    assert_eq!(preview["scheduled_model"], OPUS_55, "{preview}");
    assert_eq!(preview["predicted_model"], OPUS_55, "{preview}");
    let shortage = explain(&daemon, &cfg, REQUEST, "shortage").await;
    assert_eq!(shortage["scheduled_model"], OPUS_55, "{shortage}");
    assert_eq!(shortage["predicted_model"], TERRA, "{shortage}");
    let before = posted_models(&upstream).await;
    assert_ne!(generate(&daemon, port, REQUEST, true).await, 200);
    assert_eq!(posted_models(&upstream).await, before);
    assert_eq!(generate(&daemon, port, REQUEST, false).await, 200);
    assert_eq!(
        posted_models(&upstream).await.last(),
        Some(&(0, OPUS_55.into()))
    );
    daemon.stop().await;
}

#[tokio::test]
async fn model_steps_keep_the_resolved_version_when_capacity_transfers_the_request() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    const REQUEST: &str = "claude-opus-5.6";
    const ALIAS: &str = "claude-sonnet-7.1";
    for input in [REQUEST, ALIAS] {
        let (upstream, daemon, port) =
            fixture(2, Arc::new(AtomicUsize::new(1)), Duration::from_millis(750)).await;
        let mut cfg = read_config(&daemon).await;
        cfg.pool.untagged = Some(Default::default());
        cfg.pool.max_concurrent_per_account = 2;
        cfg.model_mapping = vec![routing_map("to-opus", "replace", ALIAS, REQUEST)];
        publish(&daemon, &cfg).await;
        refresh(&daemon).await;
        until(&daemon, |s| {
            s["claude_accounts"] == 1 && s["non_claude_accounts"] == 1
        })
        .await;
        cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Enforce;
        publish(&daemon, &cfg).await;
        until(&daemon, |s| s["ordinary_slots"] == 2).await;
        let statuses = tokio::join!(
            generate(&daemon, port, OPUS_55, false),
            generate(&daemon, port, input, false),
            async {
                until(&daemon, |s| s["managed_inflight"]["claude"] == 2).await;
                generate(&daemon, port, input, false).await
            },
        );
        assert_eq!(statuses, (200, 200, 200));
        assert_eq!(
            posted_models(&upstream).await,
            [(0, OPUS_55.into()), (0, OPUS_55.into()), (1, TERRA.into())]
        );
        let stats = expect_ok(
            daemon
                .call("stats", json!({"detail":true,"recent":3}))
                .await,
        );
        let rows = stats["stats"]["recent_requests"].as_array().unwrap();
        for actual in [OPUS_55, TERRA] {
            let row = rows
                .iter()
                .find(|row| row["original_model"] == input && row["kiro_model"] == actual)
                .unwrap();
            let mut ids = vec![input];
            let mut reasons = vec!["request"];
            if input == ALIAS {
                ids.push(REQUEST);
                reasons.push("model_map");
                assert_eq!(row["model_steps"][1]["rule"], "to-opus");
            }
            ids.push(OPUS_55);
            reasons.push("version_fallback");
            if actual == TERRA {
                ids.push(TERRA);
                reasons.push("capacity_transfer");
                let last = row["model_steps"].as_array().unwrap().last().unwrap();
                assert_eq!(last["trigger"], "capacity_shortage");
                assert_eq!(last["rule"], row["diagnostics"]["routing"]["fallback_rule"]);
            }
            let steps = row["model_steps"].as_array().unwrap();
            assert_eq!(row["model_path"], json!(ids));
            assert_eq!(
                steps
                    .iter()
                    .map(|s| s["model"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ids
            );
            assert_eq!(
                steps
                    .iter()
                    .map(|s| s["reason"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                reasons
            );
            let trace = expect_ok(
                daemon
                    .call("logs.trace", json!({"trace_id":row["trace_id"]}))
                    .await,
            );
            assert_eq!(trace["diagnostics"]["model_steps"], row["model_steps"]);
            assert_eq!(trace["diagnostics"]["model_path"], row["model_path"]);
            assert_eq!(trace["diagnostics"]["routing"]["last_sent_model"], actual);
        }
        daemon.stop().await;
    }
}

#[tokio::test]
async fn mapped_scheduling_shares_sonnet_and_previews_without_consuming_budget() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    let (upstream, daemon, port) =
        fixture(2, Arc::new(AtomicUsize::new(1)), Duration::from_millis(750)).await;
    let mut cfg = read_config(&daemon).await;
    cfg.pool.untagged = Some(Default::default());
    cfg.pool.max_concurrent_per_account = 2;
    cfg.model_mapping = vec![
        routing_map("old", "replace", "claude*", TERRA),
        routing_map("opus-to-sonnet", "replace", "claude-opus*", SONNET),
    ];
    publish(&daemon, &cfg).await;
    refresh(&daemon).await;
    until(&daemon, |s| {
        s["claude_accounts"] == 1 && s["non_claude_accounts"] == 1
    })
    .await;
    cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Enforce;
    publish(&daemon, &cfg).await;
    until(&daemon, |s| s["ordinary_slots"] == 2).await;
    let current = explain(&daemon, &cfg, FUTURE, "current").await;
    assert_eq!(current["predicted_model"], SONNET, "{current}");
    assert_eq!(current["candidates"][0]["reason"], "capacity_override");
    for scenario in [
        "shortage",
        "model_absent",
        "group_absent",
        "shortage",
        "recovered",
    ] {
        let v = explain(&daemon, &cfg, FUTURE, scenario).await;
        assert_eq!(v["scheduled_model"], SONNET, "{v}");
        assert_eq!(
            v["predicted_model"],
            if scenario == "recovered" {
                SONNET
            } else {
                TERRA
            },
            "{v}"
        );
        assert!(v["sent_model"].is_null());
        assert_eq!(v["history"], current["history"]);
    }
    assert!(posted_models(&upstream).await.is_empty());
    assert_ne!(generate(&daemon, port, FUTURE, true).await, 200);
    let (a, b, c) = tokio::join!(
        generate(&daemon, port, SONNET, false),
        generate(&daemon, port, SOURCE, false),
        async {
            until(&daemon, |s| s["managed_inflight"]["claude"] == 2).await;
            generate(&daemon, port, FUTURE, false).await
        }
    );
    assert_eq!((a, b, c), (200, 200, 200));
    assert_eq!(generate(&daemon, port, FUTURE, false).await, 200);
    assert_eq!(
        posted_models(&upstream).await,
        [
            (0, SONNET.into()),
            (0, SONNET.into()),
            (1, TERRA.into()),
            (0, SONNET.into())
        ]
    );
    let logs = expect_ok(
        daemon
            .call("stats", json!({"detail":true,"recent":10}))
            .await,
    );
    let rows = logs["stats"]["recent_requests"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|v| v["diagnostics"]["routing"]["sent_model"] == TERRA)
        .unwrap_or_else(|| panic!("{rows:?}"));
    let routing = &row["diagnostics"]["routing"];
    assert_eq!(routing["mapping_rule"], "opus-to-sonnet");
    assert_eq!(routing["trigger"], "capacity_shortage");
    assert_eq!(routing["scheduled_model"], SONNET);
    assert_eq!(routing["decision"], "transfer");
    assert_eq!(routing["sends"][0]["model"], TERRA);
    let trace = expect_ok(
        daemon
            .call("logs.trace", json!({"trace_id":row["trace_id"]}))
            .await,
    );
    assert_eq!(trace["diagnostics"]["routing"]["sent_model"], TERRA);
    assert_eq!(
        trace["diagnostics"]["routing"]["trigger"],
        "capacity_shortage"
    );
    assert_eq!(logs["routing_recent"]["transfer"], 1);
    assert_eq!(logs["routing_recent"]["primary"], 3);
    assert_eq!(logs["routing_recent"]["attempts"], 4);
    assert_eq!(routing["attempts"], 1);
    assert_eq!(row["model_path"], json!([FUTURE, SONNET, TERRA]));
    daemon.stop().await;
}

#[tokio::test]
async fn mapped_scheduling_single_model_outage_custom_target_acl_and_recovery() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    let count = Arc::new(AtomicUsize::new(1));
    let (upstream, daemon, port) = fixture(2, Arc::clone(&count), Duration::ZERO).await;
    let mut cfg = read_config(&daemon).await;
    cfg.pool.untagged = Some(Default::default());
    cfg.model_mapping = vec![
        routing_map("old", "replace", "claude*", TERRA),
        routing_map("specific", "replace", "claude-opus*", SONNET),
        routing_map("sonnet-sol", "fallback", "claude-sonnet*", TARGET),
        routing_map("sibling", "direct", "claude-haiku*", TERRA),
    ];
    publish(&daemon, &cfg).await;
    until(&daemon, |s| {
        s["claude_accounts"] == 1 && s["non_claude_accounts"] == 1
    })
    .await;
    cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Enforce;
    publish(&daemon, &cfg).await;
    until(&daemon, |s| s["on_duty"] == 1).await;
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
    let lost = Instant::now();
    count.store(WITHOUT_SONNET, Ordering::SeqCst);
    until_for(&daemon, Duration::from_secs(10), |s| {
        s["failover"]["scopes"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|r| r["model"] == SONNET && r["proof_status"] == "absent")
        })
    })
    .await;
    let v = explain(&daemon, &cfg, SOURCE, "current").await;
    assert_eq!(v["trigger"], "model_absent", "{v}");
    assert_eq!(v["evidence"]["group_status"], "present");
    assert_eq!(v["predicted_model"], TARGET, "{v}");
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
    assert!(lost.elapsed() < Duration::from_secs(10));
    let bad = explain(&daemon, &cfg, "claude-typo-9", "current").await;
    assert!(bad["predicted_model"].is_null(), "{bad}");
    cfg.api_key[0].allowed_models = vec!["claude*".into(), TERRA.into()];
    publish(&daemon, &cfg).await;
    let blocked = explain(&daemon, &cfg, SOURCE, "current").await;
    assert_eq!(blocked["fallback_rule"], "sonnet-sol", "{blocked}");
    assert_eq!(blocked["trigger"], "model_absent", "{blocked}");
    assert_eq!(blocked["blocked_by"], "target_unauthorized", "{blocked}");
    assert!(blocked["fallback_model"].is_null());
    assert!(blocked["predicted_model"].is_null(), "{blocked}");
    assert_ne!(generate(&daemon, port, SOURCE, false).await, 200);
    count.store(1, Ordering::SeqCst);
    refresh(&daemon).await;
    let start = Instant::now();
    loop {
        if explain(&daemon, &cfg, FUTURE, "current").await["predicted_model"] == SONNET {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(15));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
    assert_eq!(
        posted_models(&upstream).await,
        [(0, SONNET.into()), (1, TARGET.into()), (0, SONNET.into())]
    );
    daemon.stop().await;
}

#[tokio::test]
async fn mapped_scheduling_direct_weighted_and_dormant_fallback() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    let (upstream, daemon, port) = fixture(2, Arc::new(AtomicUsize::new(1)), Duration::ZERO).await;
    let mut cfg = read_config(&daemon).await;
    cfg.pool.untagged = Some(Default::default());
    let mut weighted = routing_map("weighted", "loadbalance", "claude-opus*", SONNET);
    weighted
        .target_models
        .extend([SOURCE.to_owned(), "claude-haiku-5".to_owned()]);
    weighted.weights = Some(vec![3, 1, 0]);
    cfg.model_mapping = vec![
        routing_map("custom", "fallback", "claude-sonnet*", TARGET),
        routing_map("direct", "direct", FUTURE, TERRA),
        weighted,
    ];
    publish(&daemon, &cfg).await;
    refresh(&daemon).await;
    until(&daemon, |s| {
        s["claude_accounts"] == 1 && s["non_claude_accounts"] == 1
    })
    .await;
    let observed = explain(&daemon, &cfg, SOURCE, "shortage").await;
    assert_eq!(observed["decision"], "weighted", "{observed}");
    assert_eq!(observed["paths"].as_array().unwrap().len(), 2);
    for (path, expected) in observed["paths"]
        .as_array()
        .unwrap()
        .iter()
        .zip([SONNET, SOURCE])
    {
        assert_eq!(path["routing"]["decision"], "static", "{path}");
        assert_eq!(path["routing"]["predicted_model"], expected);
        assert!(path["routing"]["fallback_rule"].is_null());
    }
    assert_eq!(generate(&daemon, port, SONNET, false).await, 200);
    cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Enforce;
    publish(&daemon, &cfg).await;
    until(&daemon, |s| s["on_duty"] == 1).await;
    let v = explain(&daemon, &cfg, SOURCE, "shortage").await;
    assert_eq!(v["decision"], "weighted", "{v}");
    assert!(v["predicted_model"].is_null());
    assert_eq!(v["paths"].as_array().unwrap().len(), 2);
    assert_eq!(v["paths"][0]["weight"], 3);
    assert_eq!(v["paths"][0]["routing"]["predicted_model"], TARGET, "{v}");
    assert_eq!(v["paths"][1]["routing"]["predicted_model"], TERRA, "{v}");
    let direct = explain(&daemon, &cfg, FUTURE, "group_absent").await;
    assert_eq!(direct["decision"], "direct", "{direct}");
    assert!(direct["fallback_rule"].is_null());
    assert_eq!(generate(&daemon, port, FUTURE, false).await, 200);
    assert_ne!(generate(&daemon, port, FUTURE, true).await, 200);
    cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Hold;
    publish(&daemon, &cfg).await;
    assert_eq!(generate(&daemon, port, SONNET, false).await, 200);
    assert_eq!(
        posted_models(&upstream)
            .await
            .iter()
            .map(|(_, id)| id.as_str())
            .collect::<Vec<_>>(),
        [SONNET, TERRA, SONNET]
    );
    daemon.stop().await;
}

#[tokio::test]
async fn direct_keeps_authorization_and_strict_constraints_when_scheduling_is_off() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    let (upstream, daemon, port) = fixture(2, Arc::new(AtomicUsize::new(1)), Duration::ZERO).await;
    let mut cfg = read_config(&daemon).await;
    cfg.model_mapping = vec![routing_map("direct", "direct", SOURCE, TERRA)];
    cfg.pool.untagged = None;
    publish(&daemon, &cfg).await;
    refresh(&daemon).await;
    assert_eq!(generate(&daemon, port, SOURCE, false).await, 200);
    let stats = expect_ok(
        daemon
            .call("stats", json!({"detail":true,"recent":5}))
            .await,
    );
    let route = stats["stats"]["recent_requests"][0]["diagnostics"]["routing"].clone();
    let strict = generate(&daemon, port, SOURCE, true).await;
    cfg.api_key[0].allowed_models = vec![TERRA.into()];
    publish(&daemon, &cfg).await;
    let forbidden = generate(&daemon, port, SOURCE, false).await;
    assert!(
        strict != 200 && forbidden == 403,
        "strict={strict} forbidden={forbidden}"
    );
    assert_eq!(posted_models(&upstream).await.len(), 1);
    assert_eq!(route["sent_model"], TERRA, "{route}");
    assert_eq!(route["decision"], "direct");
    assert_eq!(route["sends"].as_array().unwrap().len(), 1);
    daemon.stop().await;
}

#[tokio::test]
async fn explicit_future_backup_is_available_for_gpt_only_activation_and_discovery() {
    let _guard = HTTP_TEST_LOCK.lock().await;
    for (input, selector) in [(FUTURE, FUTURE), (SONNET, "claude-opus-9*")] {
        let (upstream, daemon, port) =
            fixture(1, Arc::new(AtomicUsize::new(0)), Duration::ZERO).await;
        let mut cfg = read_config(&daemon).await;
        cfg.pool
            .untagged
            .get_or_insert_default()
            .catalog
            .refresh_seconds = 3;
        cfg.api_key[0].allowed_models = vec!["claude*".into(), TARGET.into()];
        cfg.model_mapping = vec![routing_map("custom", "fallback", selector, TARGET)];
        if input != FUTURE {
            cfg.model_mapping
                .push(routing_map("forward", "replace", input, FUTURE));
        }
        publish(&daemon, &cfg).await;
        tokio::time::timeout(Duration::from_secs(18), async {
            while expect_ok(daemon.call("pool", json!({"check_activation":true})).await)
                ["activation_ready"]
                != true
            {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        })
        .await
        .expect("explicit future source has a verified authorized GPT target");
        cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Enforce;
        publish(&daemon, &cfg).await;
        let models: Value = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/v1/models"))
            .bearer_auth(daemon.api_key.as_ref().unwrap())
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            models["data"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"] == input),
            "{models}"
        );
        assert_eq!(generate(&daemon, port, input, false).await, 200);
        assert_eq!(posted_models(&upstream).await, [(0, TARGET.into())]);
        daemon.stop().await;
    }
}
