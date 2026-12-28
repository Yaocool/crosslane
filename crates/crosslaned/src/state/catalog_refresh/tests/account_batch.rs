use super::*;
use crosslane_ipc::protocol::{method as rpc, Request, Response};
use crosslane_pool::{AccountHealth, TokenRefresher};
use serde_json::Value;

async fn three_accounts(server: &MockServer) -> (tempfile::TempDir, Arc<AppState>) {
    let (dir, state, mut account) = fixture(server, UntaggedMode::Enforce).await;
    let mut store = AccountStore::load(&state.paths.accounts_file)
        .await
        .unwrap();
    for i in 2..=3 {
        account.id = format!("acc_{i:08}");
        account.email = format!("user{i}@example.com");
        account.machine_id = i.to_string().repeat(64);
        account.credentials.access_token = format!("synthetic{i}");
        account.credentials.refresh_token = Some(format!("refresh{i}"));
        store.insert(account.clone()).unwrap();
    }
    store.save().await.unwrap();
    state.install_account_store(store).await;
    *crate::state::write_lock(&state.refresher) = TokenRefresher::new(300)
        .unwrap()
        .with_endpoint(format!("{}/refresh", server.uri()));
    (dir, state)
}

async fn batch(state: &Arc<AppState>, params: Value) -> Value {
    state
        .providers
        .reconcile(&state.config.current(), &state.paths.data_dir)
        .await
        .unwrap();
    match crate::admin::handlers::dispatch(
        state,
        Request::new(1, rpc::V2_ACCOUNT_REFRESH_BATCH, params),
    )
    .await
    {
        Response::Ok { result, .. } => result,
        Response::Err { error, .. } => panic!("{error:?}"),
    }
}

fn usage() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "subscriptionInfo":{"subscriptionType":"KIRO_PRO","subscriptionTitle":"Kiro Pro"},
        "usageBreakdownList":[{"resourceType":"CREDIT","currentUsage":5,"usageLimit":2000}]
    }))
}

async fn models(server: &MockServer, expected: u64) {
    Mock::given(method("POST"))
        .and(path("/management"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"models":[{"modelId":"claude-opus-5"}]})),
        )
        .expect(expected)
        .mount(server)
        .await;
}

async fn wait_for_two(server: &MockServer) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while server.received_requests().await.unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    })
    .await
    .expect("two jobs must start before either can write back");
}

#[tokio::test]
async fn status_batch_bounds_parallelism_deduplicates_and_recovers_without_token_or_inference() {
    let server = MockServer::start().await;
    let (_dir, state) = three_accounts(&server).await;
    let pool = state.pool();
    let first = pool.get("acc_00000001").await.unwrap();
    first.set_health(AccountHealth::Exhausted);
    first.account.write().await.credit_exhausted = true;
    pool.mark_banned("acc_00000002").await;
    Mock::given(method("GET"))
        .and(path("/management/getUsageLimits"))
        .respond_with(usage())
        .expect(3)
        .mount(&server)
        .await;
    models(&server, 3).await;
    let barrier = state.lock_runtime_accounts().await;
    let params = json!({"ids":["test@example.com","acc_00000001","missing","kiro/acc_00000003","user2@example.com"],
            "status_only":true,"concurrency":2});
    let (result, _) = tokio::join!(batch(&state, params), async {
        wait_for_two(&server).await;
        drop(barrier);
    });
    assert_eq!(result["succeeded"], 3, "{result}");
    assert_eq!(result["errors"].as_array().unwrap().len(), 1);
    assert_eq!(result["complete"], false);
    assert_eq!(result["results"][0][0]["recovered"], true);
    assert_eq!(result["results"][1][0]["id"], "acc_00000003");
    assert_eq!(server.received_requests().await.unwrap().len(), 6);
    assert_eq!(first.health(), AccountHealth::Available);
    assert_eq!(
        pool.get("acc_00000002").await.unwrap().health(),
        AccountHealth::Banned
    );
    let disk = AccountStore::load(&state.paths.accounts_file)
        .await
        .unwrap();
    for a in disk.all() {
        assert_eq!(a.usage.as_ref().unwrap().limit, 2000.0);
        assert_eq!(
            a.subscription.as_ref().unwrap().title.as_deref(),
            Some("Kiro Pro")
        );
        assert!(!a.credit_exhausted);
        assert!(a.credentials.access_token.starts_with("synthetic"));
        assert_eq!(
            pool.get(&a.id)
                .await
                .unwrap()
                .model_catalog()
                .await
                .unwrap()
                .ids,
            ["claude-opus-5"]
        );
    }
}

#[tokio::test]
async fn concurrent_token_writes_keep_other_accounts_status_and_isolate_failed_grants() {
    let server = MockServer::start().await;
    let (_dir, state) = three_accounts(&server).await;
    Mock::given(method("POST"))
        .and(path("/refresh"))
        .respond_with(|r: &wiremock::Request| {
            let request: Value = serde_json::from_slice(&r.body).unwrap();
            let old = request["refreshToken"].as_str().unwrap();
            if old == "refresh3" {
                return ResponseTemplate::new(403);
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "accessToken": format!("new-{old}"),
                "refreshToken": format!("rotated-{old}"),
                "expiresIn": 3600
            }))
        })
        .expect(3)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/management/getUsageLimits"))
        .respond_with(usage())
        .expect(2)
        .mount(&server)
        .await;
    let barrier = state.lock_config_mutation().await;
    let (result, _) = tokio::join!(
        batch(
            &state,
            json!({"provider":"kiro","all":true,"concurrency":2})
        ),
        async {
            wait_for_two(&server).await;
            drop(barrier);
        }
    );
    assert_eq!(result["succeeded"], 2, "{result}");
    assert_eq!(result["complete"], false);
    assert_eq!(result["errors"].as_array().unwrap().len(), 1);
    assert!(!result.to_string().contains("rotated-"));
    let disk = AccountStore::load(&state.paths.accounts_file)
        .await
        .unwrap();
    for (id, old) in [("acc_00000001", "refresh"), ("acc_00000002", "refresh2")] {
        let row = disk.find(id).unwrap();
        assert_eq!(row.credentials.access_token, format!("new-{old}"));
        assert_eq!(row.usage.as_ref().unwrap().limit, 2000.0);
        assert_eq!(
            state
                .pool()
                .get(id)
                .await
                .unwrap()
                .account
                .read()
                .await
                .credentials
                .access_token,
            row.credentials.access_token
        );
    }
    assert_eq!(
        disk.find("acc_00000003").unwrap().credentials.access_token,
        "synthetic3"
    );
}

#[tokio::test]
async fn model_failure_keeps_disk_only_quota_block_and_partial_plan() {
    let server = MockServer::start().await;
    let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
    let runtime = state.pool().get(&account.id).await.unwrap();
    runtime.account.write().await.credit_exhausted = true;
    Mock::given(method("GET"))
        .and(path("/management/getUsageLimits"))
        .respond_with(usage())
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/management"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&server)
        .await;
    let result = batch(&state, json!({"all":true,"status_only":true})).await;
    assert_eq!(result["complete"], false, "{result}");
    assert_eq!(result["results"][0][0]["usage_refreshed"], true);
    assert_eq!(result["results"][0][0]["recovered"], false);
    let disk = AccountStore::load(&state.paths.accounts_file)
        .await
        .unwrap();
    assert!(disk.find(&account.id).unwrap().credit_exhausted);
    assert!(runtime.account.read().await.subscription.is_some());
}

#[tokio::test]
async fn invalid_status_batches_never_rotate_tokens() {
    let server = MockServer::start().await;
    let (_dir, state, _) = fixture(&server, UntaggedMode::Enforce).await;
    for params in [
        json!({"all":true,"ids":["acc_00000001"]}),
        json!({"all":true,"status_only":true,"provider":"all"}),
        json!({"all":true,"concurrency":0}),
        json!({"all":true,"concurrency":9}),
        json!({"all":true,"statusOnly":true}),
        json!({}),
    ] {
        let response = crate::admin::handlers::dispatch(
            &state,
            Request::new(1, rpc::V2_ACCOUNT_REFRESH_BATCH, params),
        )
        .await;
        assert!(matches!(response, Response::Err { .. }));
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn scheduled_status_rechecks_a_changed_plan_and_rejects_late_old_catalog() {
    let server = MockServer::start().await;
    let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
    let pool = state.pool();
    let runtime = pool.get(&account.id).await.unwrap();
    runtime.account.write().await.subscription =
        Some(serde_json::from_value(json!({"kind":"free"})).unwrap());
    let old = runtime.account.read().await.clone();
    let started = Arc::new(Notify::new());
    let signal = started.clone();
    Mock::given(method("POST"))
        .and(path("/management"))
        .respond_with(move |_: &wiremock::Request| {
            signal.notify_one();
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(120))
                .set_body_json(json!({"models":[{"modelId":"gpt-5.6-sol"}]}))
        })
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    models(&server, 1).await;
    Mock::given(method("GET"))
        .and(path("/management/getUsageLimits"))
        .respond_with(usage())
        .expect(1)
        .mount(&server)
        .await;
    let (late, status) = tokio::join!(state.discover_account_models(&pool, &old), async {
        started.notified().await;
        crate::tasks::run_named(&state, "status_check")
            .await
            .unwrap()
    });
    assert!(late.is_err());
    assert_eq!(status["result"], "ok: 1 healthy, 0 failed");
    assert_eq!(
        runtime.model_catalog().await.unwrap().ids,
        ["claude-opus-5"]
    );
    assert_eq!(
        runtime
            .account
            .read()
            .await
            .subscription
            .as_ref()
            .unwrap()
            .title
            .as_deref(),
        Some("Kiro Pro")
    );
}

#[tokio::test]
async fn late_subscription_only_result_cannot_downgrade_a_newer_plan() {
    let server = MockServer::start().await;
    let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
    let started = Arc::new(Notify::new());
    let signal = started.clone();
    Mock::given(method("GET"))
        .and(path("/management/getUsageLimits"))
        .respond_with(move |_: &wiremock::Request| {
            signal.notify_one();
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(120))
                .set_body_json(json!({"subscriptionInfo":{"subscriptionTitle":"Free"}}))
        })
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/management/getUsageLimits"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"subscriptionInfo":{"subscriptionTitle":"Kiro Pro"}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let pool = state.pool();
    let (older, newer) = tokio::join!(
        crate::tasks::refresh_account_usage(&state, &pool, &account.id),
        async {
            started.notified().await;
            crate::tasks::refresh_account_usage(&state, &pool, &account.id).await
        }
    );
    assert!(older.is_err());
    assert!(newer.unwrap());
    let current = pool.get(&account.id).await.unwrap();
    assert_eq!(
        current
            .account
            .read()
            .await
            .subscription
            .as_ref()
            .unwrap()
            .title
            .as_deref(),
        Some("Kiro Pro")
    );
}

#[tokio::test]
async fn status_only_syncs_static_keys_without_claiming_verified_models() {
    let server = MockServer::start().await;
    let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
    let mut store = AccountStore::load(&state.paths.accounts_file)
        .await
        .unwrap();
    store.update(&account.id, |a| {
        a.credentials.auth_method = crosslane_core::account::AuthMethod::ApiKey;
        a.credentials.access_token = "ksk_mock_static".into();
        a.credentials.refresh_token = None;
        a.credentials.client_id = None;
        a.credentials.client_secret = None;
        a.profile_arn = None;
        a.credit_exhausted = true;
    });
    store.save().await.unwrap();
    state.install_account_store(store).await;
    Mock::given(method("GET"))
        .and(path("/management/getUsageLimits"))
        .respond_with(usage())
        .expect(1)
        .mount(&server)
        .await;
    let result = batch(&state, json!({"status_only":true,"all":true})).await;
    assert_eq!(result["succeeded"], 1, "{result}");
    let row = &result["results"][0][0];
    assert_eq!(row["refreshed"], false);
    assert_eq!(row["usage_refreshed"], true);
    assert_eq!(row["models_refreshed"], false);
    assert_eq!(row["recovered"], true);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn credential_commit_keeps_uid_bound_after_rotation_started() {
    let server = MockServer::start().await;
    let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
    let pool = state.pool();
    let runtime = pool.get(&account.id).await.unwrap();
    let mut creds = account.credentials.clone();
    creds.access_token = "rotated".into();
    let rotation = RefreshedCredentials::for_account(account.clone(), creds, None);
    Mock::given(method("GET"))
        .and(path("/management/getUsageLimits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "userInfo":{"userId":"same-owner"},"subscriptionInfo":{"subscriptionTitle":"Pro"}
        })))
        .mount(&server)
        .await;
    assert!(
        crate::tasks::refresh_account_usage(&state, &pool, &account.id)
            .await
            .unwrap()
    );
    state
        .persist_refreshed_credentials(&pool, rotation)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&runtime, &pool.get(&account.id).await.unwrap()));
    let disk = AccountStore::load(&state.paths.accounts_file)
        .await
        .unwrap();
    let fresh = disk.find(&account.id).unwrap();
    assert_eq!(fresh.upstream_user_id.as_deref(), Some("same-owner"));
    assert!(fresh.subscription.is_some());
    assert_eq!(fresh.credentials.access_token, "rotated");
}

#[tokio::test]
async fn background_token_refresh_starts_in_parallel_and_skips_disabled_accounts() {
    let server = MockServer::start().await;
    let (_dir, state) = three_accounts(&server).await;
    let mut store = AccountStore::load(&state.paths.accounts_file)
        .await
        .unwrap();
    for i in 1..=3 {
        store.update(&format!("acc_{i:08}"), |account| {
            account.enabled = i < 3;
            account.credentials.expires_at = 1;
        });
    }
    store.save().await.unwrap();
    state.install_account_store(store).await;
    Mock::given(method("POST"))
        .and(path("/refresh"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "accessToken":"new-for-test","expiresIn":3600
        })))
        .expect(2)
        .mount(&server)
        .await;
    let barrier = state.lock_config_mutation().await;
    let pool = state.pool();
    let (report, _) = tokio::join!(state.refresh_expiring_tokens(&pool), async {
        wait_for_two(&server).await;
        drop(barrier);
    });
    assert_eq!(
        (report.checked, report.eligible, report.refreshed.len()),
        (2, 2, 2)
    );
    assert!(report.failures.is_empty());
    let disk = AccountStore::load(&state.paths.accounts_file)
        .await
        .unwrap();
    let disabled = disk.find("acc_00000003").unwrap();
    assert!(!disabled.enabled);
    assert_eq!(disabled.credentials.access_token, "synthetic3");
}

#[tokio::test]
async fn failed_status_snapshot_reports_partial_results_without_a_false_save_receipt() {
    let server = MockServer::start().await;
    let (_dir, state, _) = fixture(&server, UntaggedMode::Enforce).await;
    Mock::given(method("GET"))
        .and(path("/management/getUsageLimits"))
        .respond_with(usage())
        .expect(1)
        .mount(&server)
        .await;
    models(&server, 1).await;
    // A directory in place of the fixture's account file causes a portable
    // storage error even for a privileged test runner.
    let path = &state.paths.accounts_file;
    std::fs::rename(path, path.with_extension("old")).unwrap();
    std::fs::create_dir(path).unwrap();
    let result = batch(&state, json!({"all":true,"status_only":true})).await;
    assert_eq!(result["complete"], false);
    assert_eq!(result["succeeded"], 0);
    let row = &result["results"][0][0];
    assert_eq!(row["persisted"], false);
    assert_eq!(row["usage_refreshed"], true);
    assert!(row["persistence_error"].is_string());
}

async fn wait_for_requests(server: &MockServer, count: usize) {
    tokio::time::timeout(Duration::from_secs(4), async {
        while server.received_requests().await.unwrap().len() < count {
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
    })
    .await
    .expect("expected mock calls");
}

async fn tokens(server: &MockServer, count: u64, delay: u64) {
    Mock::given(method("POST"))
        .and(path("/refresh"))
        .respond_with(move |r: &wiremock::Request| {
            let request: Value = serde_json::from_slice(&r.body).unwrap();
            let old = request["refreshToken"].as_str().unwrap();
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(delay))
                .set_body_json(json!({
                    "accessToken":format!("new-{old}"),
                    "refreshToken":format!("rotated-{old}"),"expiresIn":3600
                }))
        })
        .expect(count)
        .mount(server)
        .await;
}

#[tokio::test]
async fn queued_status_joins_a_completed_timer_scan_only_for_the_original_batch() {
    let server = MockServer::start().await;
    let (_dir, state) = three_accounts(&server).await;
    let pool = state.pool();
    Mock::given(method("GET"))
        .and(path("/management/getUsageLimits"))
        .respond_with(usage())
        .expect(7)
        .mount(&server)
        .await;
    // Establish the plan before racing the batch. Plan changes require
    // fresh evidence and must not reuse the preceding grant.
    crate::tasks::run_named(&state, "status_check")
        .await
        .unwrap();
    let accounts = pool.snapshot().await;
    let targets = state
        .refresh_targets(&pool, accounts.iter().map(|a| a.id.as_str()))
        .await;
    models(&server, 4).await;
    let round = scheduling_time_ms();
    for a in &accounts {
        state
            .discover_account_models_in(&pool, a, Some(round))
            .await
            .unwrap();
    }
    for a in &accounts {
        let status = crate::tasks::refresh_account_status(&state, &pool, &targets[&a.id], true)
            .await
            .unwrap();
        assert!(status.models_refreshed);
    }
    let next = state.refresh_target(&pool, &accounts[0].id).await.unwrap();
    let status = crate::tasks::refresh_account_status(&state, &pool, &next, true)
        .await
        .unwrap();
    assert!(status.models_refreshed);
}

#[tokio::test]
async fn overlapping_batches_join_the_timer_even_when_queued_and_upgrade_usage_to_models() {
    let server = MockServer::start().await;
    let (_dir, state) = three_accounts(&server).await;
    let pool = state.pool();
    let mut disk = AccountStore::load(&state.paths.accounts_file)
        .await
        .unwrap();
    for account in pool.snapshot().await {
        disk.update(&account.id, |a| {
            a.credentials.expires_at = crate::meter::now_secs() + 180
        });
    }
    disk.save().await.unwrap();
    state.install_account_store(disk).await;
    tokens(&server, 3, 0).await;
    models(&server, 3).await;
    Mock::given(method("GET"))
        .and(path("/management/getUsageLimits"))
        .respond_with(usage())
        .expect(3)
        .mount(&server)
        .await;
    // Start both batches while credentials are being persisted. Even the
    // third item in the serial batch must not rotate the new grant again.
    let held = state.lock_config_mutation().await;
    let timer = state.refresh_expiring_tokens(&pool);
    tokio::pin!(timer);
    tokio::select! {
        _ = wait_for_requests(&server, 3) => {}
        _ = &mut timer => panic!("timer did not wait for commit"),
    }
    let (report, tokens, status, sweep, _) = tokio::join!(
        timer,
        batch(
            &state,
            json!({"provider":"kiro","all":true,"concurrency":1})
        ),
        batch(
            &state,
            json!({"all":true,"status_only":true,"concurrency":2})
        ),
        crate::tasks::run_named(&state, "status_check"),
        async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(held);
        }
    );
    assert_eq!(report.refreshed.len(), 3);
    assert_eq!(tokens["succeeded"], 3, "{tokens}");
    assert_eq!(status["succeeded"], 3, "{status}");
    assert_eq!(sweep.unwrap()["result"], "ok: 3 healthy, 0 failed");
    for row in status["results"].as_array().unwrap() {
        assert_eq!(row[0]["models_refreshed"], true);
    }
    for account in pool.snapshot().await {
        assert_eq!(account.usage.unwrap().limit, 2000.0);
        assert!(!account.credentials.access_token.contains("rotated-"));
    }
    for request in server.received_requests().await.unwrap() {
        if request.method == "GET" {
            assert!(request.headers["authorization"]
                .to_str()
                .unwrap()
                .starts_with("Bearer new-"));
        }
    }
}

#[tokio::test]
async fn slow_status_cannot_delay_auth_repair_or_publish_the_old_plan() {
    let server = MockServer::start().await;
    let (_dir, state) = three_accounts(&server).await;
    let id = "acc_00000001";
    let pool = state.pool();
    let runtime = pool.get(id).await.unwrap();
    tokens(&server, 1, 0).await;
    models(&server, 1).await;
    Mock::given(method("GET")).and(path("/management/getUsageLimits"))
        .and(wiremock::matchers::header("authorization","Bearer synthetic"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(180)).set_body_json(json!({
            "subscriptionInfo":{"subscriptionTitle":"EXPIRED"},
            "usageBreakdownList":[{"resourceType":"CREDIT","currentUsage":10,"usageLimit":10}]
        }))).expect(1).mount(&server).await;
    Mock::given(method("GET"))
        .and(path("/management/getUsageLimits"))
        .and(wiremock::matchers::header(
            "authorization",
            "Bearer new-refresh",
        ))
        .respond_with(usage())
        .expect(1)
        .mount(&server)
        .await;
    let pending = batch(&state, json!({"ids":[id],"status_only":true}));
    tokio::pin!(pending);
    tokio::select! {
        _ = wait_for_requests(&server,1) => {}
        _ = &mut pending => panic!("expected status pending"),
    }
    // Stop polling status entirely. Token repair must make progress by itself.
    let repair = state.refresh_account_token_after_auth_failure(&pool, id, "synthetic");
    assert!(
        tokio::time::timeout(Duration::from_secs(3), repair)
            .await
            .unwrap()
            .unwrap()
            .changed
    );
    let result = pending.await;
    assert_eq!(result["succeeded"], 1, "{result}");
    assert_eq!(result["results"][0][0]["models_refreshed"], true);
    let account = runtime.account.read().await;
    assert_eq!(
        account.subscription.as_ref().unwrap().title.as_deref(),
        Some("Kiro Pro")
    );
    assert!(!account.credit_exhausted);
    assert_eq!(account.usage.as_ref().unwrap().limit, 2000.0);
}

#[tokio::test]
async fn late_writeback_keeps_newer_runtime_grant_and_exhaustion() {
    let server = MockServer::start().await;
    let (_dir, state, a) = fixture(&server, UntaggedMode::Enforce).await;
    let pool = state.pool();
    let runtime = pool.get(&a.id).await.unwrap();
    let mut disk = AccountStore::load(&state.paths.accounts_file)
        .await
        .unwrap();
    let mut live = runtime.account.write().await;
    live.subscription = Some(serde_json::from_value(json!({"kind":"free"})).unwrap());
    assert!(crate::state::merge_runtime_account(&mut disk, &live));
    live.credentials.access_token = "newer".into();
    drop(live);
    for _ in 0..state.config.current().pool.cooldown.quota_error_threshold {
        pool.record_quota_error(&a.id).await;
    }
    state
        .install_account_writeback(disk, HashSet::from([a.id.clone()]))
        .await;
    assert!(Arc::ptr_eq(&pool.get(&a.id).await.unwrap(), &runtime));
    let row = runtime.account.read().await;
    assert_eq!(row.credentials.access_token, "newer");
    assert!(row.credit_exhausted);
    assert_eq!(runtime.health(), AccountHealth::Exhausted);
}

#[tokio::test]
async fn queued_operations_do_not_follow_reimport_or_reuse_results_on_a_later_command() {
    let server = MockServer::start().await;
    let (_dir, state) = three_accounts(&server).await;
    let pool = state.pool();
    let id = "acc_00000001";
    tokens(&server, 2, 0).await;
    let old = state.refresh_target(&pool, id).await.unwrap();
    let queued = state.refresh_target(&pool, id).await.unwrap();
    assert!(
        state
            .refresh_target_token(&pool, &old, true, None)
            .await
            .unwrap()
            .changed
    );
    assert!(
        state
            .refresh_target_token(&pool, &queued, true, None)
            .await
            .unwrap()
            .changed
    );
    assert!(
        state
            .refresh_account_token(&pool, id, true)
            .await
            .unwrap()
            .changed
    );
    let target = state.refresh_target(&pool, id).await.unwrap();
    let mut disk = AccountStore::load(&state.paths.accounts_file)
        .await
        .unwrap();
    disk.update(id, |a| {
        a.credentials.access_token = "operator-import".into();
        a.email = "someone-else@example.com".into();
    });
    state.install_account_store(disk).await;
    assert!(state
        .refresh_target_token(&pool, &target, true, None)
        .await
        .is_err());
    assert!(
        crate::tasks::refresh_account_status(&state, &pool, &target, true)
            .await
            .is_err()
    );
    assert_eq!(
        pool.get(id)
            .await
            .unwrap()
            .account
            .read()
            .await
            .credentials
            .access_token,
        "operator-import"
    );
}

#[tokio::test]
async fn rejection_during_live_renewal_immediately_withdraws_the_old_bearer() {
    for success in [false, true] {
        let server = MockServer::start().await;
        let (_dir, state) = three_accounts(&server).await;
        let pool = state.pool();
        let id = "acc_00000001";
        let runtime = pool.get(id).await.unwrap();
        let sent = Arc::new(Notify::new());
        let started = sent.clone();
        Mock::given(method("POST"))
            .and(path("/refresh"))
            .respond_with(move |_: &wiremock::Request| {
                started.notify_one();
                if success {
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"accessToken":"renewed","expiresIn":3600}))
                } else {
                    ResponseTemplate::new(429)
                }
            })
            .expect(1)
            .mount(&server)
            .await;
        let refresh = state.refresh_account_token(&pool, id, true);
        tokio::pin!(refresh);
        // Poll until the issuer lock is held, without polling the issuer
        // response. The exact rejected token remains the current grant.
        let repair = state.refresh_account_token_after_auth_failure(&pool, id, "synthetic");
        tokio::pin!(repair);
        tokio::select! {
            biased;
            _ = sent.notified() => {}
            _ = &mut refresh => panic!("expected pending issuer request"),
        }
        assert_eq!(runtime.health(), AccountHealth::Available);
        assert!(futures::poll!(&mut repair).is_pending());
        assert_eq!(runtime.health(), AccountHealth::Refreshing);
        let (first, second) = tokio::join!(refresh, repair);
        if success {
            assert!(first.unwrap().changed);
            assert!(!second.unwrap().changed);
            assert_eq!(runtime.health(), AccountHealth::Available);
        } else {
            assert!(first.is_err() && second.is_err());
            assert_eq!(runtime.health(), AccountHealth::Banned);
        }
    }
}

#[tokio::test]
async fn a_timer_retries_model_discovery_when_plan_was_published_before_auth_repair() {
    let server = MockServer::start().await;
    let (_dir, state) = three_accounts(&server).await;
    let id = "acc_00000001";
    let pool = state.pool();
    let runtime = pool.get(id).await.unwrap();
    runtime.account.write().await.subscription =
        Some(serde_json::from_value(json!({"kind":"free"})).unwrap());
    tokens(&server, 1, 0).await;
    Mock::given(method("GET"))
        .and(path("/management/getUsageLimits"))
        .respond_with(usage())
        .expect(2)
        .mount(&server)
        .await;
    let sent = Arc::new(Notify::new());
    let started = sent.clone();
    Mock::given(method("POST"))
        .and(path("/management"))
        .respond_with(move |_: &wiremock::Request| {
            started.notify_one();
            ResponseTemplate::new(200).set_body_json(json!({"models":[{"modelId":"gpt-5.6-sol"}]}))
        })
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    models(&server, 1).await;
    let target = state.refresh_target(&pool, id).await.unwrap();
    let timer = crate::tasks::refresh_account_status(&state, &pool, &target, false);
    tokio::pin!(timer);
    tokio::select! {
        biased;
        _ = sent.notified() => {}
        _ = &mut timer => panic!("expected plan discovery on the old grant"),
    }
    assert!(
        state
            .refresh_account_token_after_auth_failure(&pool, id, "synthetic")
            .await
            .unwrap()
            .changed
    );
    let status = timer.await.unwrap();
    assert!(status.models_refreshed, "{:?}", status.error);
    assert_eq!(
        runtime.model_catalog().await.unwrap().ids,
        ["claude-opus-5"]
    );
}
