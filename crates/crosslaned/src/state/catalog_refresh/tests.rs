use std::time::Duration;

use crosslane_core::config::{Config, Endpoint, FailoverConfig, UntaggedConfig, UntaggedMode};
use crosslane_core::paths::Paths;
use crosslane_kiro::endpoint::EndpointOverrides;
use crosslane_kiro::KiroClient;
use crosslane_pool::catalog::{CatalogStatus, ProofStatus};
use crosslane_pool::RefreshedCredentials;
use crosslane_store::accounts::AccountStore;
use crosslane_store::config_loader::ConfigHandle;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;

mod account_batch;

async fn fixture(
    server: &MockServer,
    mode: UntaggedMode,
) -> (tempfile::TempDir, Arc<AppState>, Account) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::from_env_values(dir.path().to_str(), None, None, None);
    crosslane_store::bootstrap::ensure_layout(&paths)
        .await
        .unwrap();
    let mut store = AccountStore::load(&paths.accounts_file).await.unwrap();
    let account: Account = serde_json::from_value(json!({
        "id":"acc_00000001", "email":"test@example.com", "created_at":1,
        "machine_id":"a".repeat(64),
        "profile_arn":"arn:aws:codewhisperer:us-east-1:123456789012:profile/enterprise",
        "credentials":{"auth_method":"idc", "region":"us-east-1", "expires_at":i64::MAX,
            "access_token":"synthetic", "refresh_token":"refresh", "client_id":"test", "client_secret":"test"}
    })).unwrap();
    store.insert(account.clone()).unwrap();
    store.save().await.unwrap();
    let mut cfg = Config::default();
    cfg.pool.untagged = Some(UntaggedConfig {
        mode,
        ..Default::default()
    });
    cfg.upstream.preferred_endpoint = Some(Endpoint::Runtime);
    let url = server.uri();
    let client = KiroClient::new(
        cfg.upstream.clone(),
        EndpointOverrides {
            management_url: Some(format!("{url}/management")),
            runtime_url: Some(format!("{url}/runtime")),
            amazonq_url: Some(format!("{url}/q/generateAssistantResponse")),
            codewhisperer_url: Some(format!("{url}/code/generateAssistantResponse")),
            mcp_url: Some(format!("{url}/mcp")),
        },
    )
    .unwrap();
    let state = Arc::new(AppState::new(paths, ConfigHandle::new(cfg), store));
    state.set_test_kiro(client);
    (dir, state, account)
}

#[tokio::test]
async fn late_usage_response_cannot_rebind_a_replaced_grant() {
    let server = MockServer::start().await;
    let started = Arc::new(Notify::new());
    let invoked = Arc::clone(&started);
    Mock::given(method("GET"))
        .and(path("/management/getUsageLimits"))
        .respond_with(move |_: &wiremock::Request| {
            invoked.notify_one();
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(80))
                .set_body_json(json!({
                    "userInfo": {"email":"test@example.com", "userId":"superseded-user"},
                    "usageBreakdownList":[{"resourceType":"CREDIT","currentUsage":47,"usageLimit":100}]
                }))
        })
        .expect(1)
        .mount(&server)
        .await;
    let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
    let pool = state.pool();
    let runtime = pool.get(&account.id).await.unwrap();
    let (response, _) = tokio::join!(
        crate::tasks::refresh_account_usage(&state, &pool, &account.id),
        async {
            tokio::time::timeout(Duration::from_secs(5), started.notified())
                .await
                .unwrap();
            runtime.account.write().await.credentials.access_token = "replacement".into();
        }
    );
    assert!(response.unwrap_err().to_string().contains("superseded"));
    let current = runtime.account.read().await;
    assert!(current.upstream_user_id.is_none());
    assert!(current.usage.is_none());
    assert!(state.authoritative_usage(&account.id).is_none());
}

#[tokio::test]
async fn late_usage_cannot_clear_a_quota_rejection_that_arrived_after_the_check_started() {
    let server = MockServer::start().await;
    let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
    let pool = state.pool();
    let invoked = Arc::new(Notify::new());
    let started = invoked.clone();
    Mock::given(method("GET"))
        .and(path("/management/getUsageLimits"))
        .respond_with(move |_: &wiremock::Request| {
            invoked.notify_one();
            ResponseTemplate::new(200).set_body_json(json!({
                "usageBreakdownList":[{"resourceType":"CREDIT","currentUsage":1,"usageLimit":100}]
            }))
        })
        .expect(1)
        .mount(&server)
        .await;
    let pending = crate::tasks::refresh_account_usage(&state, &pool, &account.id);
    tokio::pin!(pending);
    tokio::select! {
        biased;
        _ = started.notified() => {},
        result = &mut pending => panic!("usage finished early: {result:?}"),
    }
    for _ in 0..state.config.current().pool.cooldown.quota_error_threshold {
        pool.record_quota_error(&account.id).await;
    }
    assert!(pending.await.is_err());
    let runtime = pool.get(&account.id).await.unwrap();
    assert!(runtime.account.read().await.credit_exhausted);
    assert!(state.authoritative_usage(&account.id).is_none());
}

#[tokio::test]
async fn older_usage_response_cannot_overwrite_a_more_recent_exhaustion() {
    let server = MockServer::start().await;
    let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
    let pool = state.pool();
    let invoked = Arc::new(Notify::new());
    let started = invoked.clone();
    let calls = AtomicU64::new(0);
    Mock::given(method("GET"))
        .and(path("/management/getUsageLimits"))
        .respond_with(move |_: &wiremock::Request| {
            let current = if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                invoked.notify_one();
                1
            } else {
                100
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "usageBreakdownList":[{"resourceType":"CREDIT","currentUsage":current,"usageLimit":100}]
            }))
        })
        .expect(2)
        .mount(&server)
        .await;
    let pending = crate::tasks::refresh_account_usage(&state, &pool, &account.id);
    tokio::pin!(pending);
    tokio::select! {
        biased;
        _ = started.notified() => {},
        result = &mut pending => panic!("usage finished early: {result:?}"),
    }
    let runtime = pool.get(&account.id).await.unwrap();
    assert!(
        crate::tasks::refresh_account_usage(&state, &pool, &account.id)
            .await
            .unwrap()
    );
    assert!(runtime.account.read().await.credit_exhausted);
    let older = pending.await;
    assert!(runtime.account.read().await.credit_exhausted);
    assert_eq!(
        state
            .authoritative_usage(&account.id)
            .unwrap()
            .usage
            .current,
        100.0
    );
    assert!(older.is_err());
}

#[tokio::test]
async fn health_recheck_uses_the_uid_bound_by_the_same_quota_response() {
    let server = MockServer::start().await;
    let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
    let runtime = state.pool().get(&account.id).await.unwrap();
    runtime.set_health(crosslane_pool::AccountHealth::Exhausted);
    runtime.account.write().await.credit_exhausted = true;
    Mock::given(method("GET"))
        .and(path("/management/getUsageLimits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "userInfo":{"userId":"first-uid"},
            "usageBreakdownList":[{"resourceType":"CREDIT","currentUsage":1,"usageLimit":100}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/management"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"models":[{"modelId":"gpt-5.6-sol"}]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let result = crate::tasks::run_named(&state, "health_recheck")
        .await
        .unwrap();
    assert_eq!(
        runtime.account.read().await.upstream_user_id.as_deref(),
        Some("first-uid")
    );
    assert_eq!(result["result"], "ok: recovered 1");
    assert_eq!(runtime.health(), crosslane_pool::AccountHealth::Available);
}

#[tokio::test]
async fn quota_recovery_does_not_undo_a_ban_or_a_newer_quota_rejection() {
    use crosslane_pool::AccountHealth;
    for ban in [true, false] {
        let server = MockServer::start().await;
        let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
        let pool = state.pool();
        let runtime = pool.get(&account.id).await.unwrap();
        runtime.set_health(AccountHealth::Exhausted);
        runtime.account.write().await.credit_exhausted = true;
        Mock::given(method("GET"))
            .and(path("/management/getUsageLimits"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "usageBreakdownList":[{"resourceType":"CREDIT","currentUsage":1,"usageLimit":100}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let started = Arc::new(Notify::new());
        let invoked = started.clone();
        Mock::given(method("POST"))
            .and(path("/management"))
            .respond_with(move |_: &wiremock::Request| {
                invoked.notify_one();
                ResponseTemplate::new(200)
                    .set_body_json(json!({"models":[{"modelId":"gpt-5.6-sol"}]}))
            })
            .expect(1)
            .mount(&server)
            .await;
        let pending = crate::tasks::run_named(&state, "health_recheck");
        tokio::pin!(pending);
        tokio::select! {
            biased;
            _ = started.notified() => {},
            result = &mut pending => panic!("expected discovery during recheck: {result:?}"),
        }
        let expected = if ban {
            pool.mark_banned(&account.id).await;
            AccountHealth::Banned
        } else {
            for _ in 0..state.config.current().pool.cooldown.quota_error_threshold {
                pool.record_quota_error(&account.id).await;
            }
            AccountHealth::Exhausted
        };
        assert_eq!(pending.await.unwrap()["result"], "ok: recovered 0");
        assert_eq!(runtime.health(), expected);
        assert_eq!(runtime.account.read().await.credit_exhausted, !ban);
    }
}

#[tokio::test]
async fn refresh_commit_does_not_overwrite_an_external_credential_replacement() {
    let server = MockServer::start().await;
    for new_principal in [true, false] {
        let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
        let pool = state.pool();
        let mut credentials = account.credentials.clone();
        credentials.refresh_token = Some("stale-rotation".into());
        let rotated = RefreshedCredentials::for_account(account.clone(), credentials, None);
        let mut disk = AccountStore::load(&state.paths.accounts_file)
            .await
            .unwrap();
        disk.update(&account.id, |target| {
            if new_principal {
                target.email = "replacement@example.com".into();
            } else {
                target.credentials.refresh_token = Some("externally-rotated".into());
            }
        });
        disk.save().await.unwrap();
        assert!(state
            .persist_refreshed_credentials(&pool, rotated)
            .await
            .is_err());
        let persisted = AccountStore::load(&state.paths.accounts_file)
            .await
            .unwrap();
        let runtime = pool.get(&account.id).await.unwrap();
        let current = runtime.account.read().await;
        let target = disk.find(&account.id).unwrap();
        for value in [&*current, persisted.find(&account.id).unwrap()] {
            assert_eq!(value.email, target.email);
            assert_eq!(
                value.credentials.refresh_token,
                target.credentials.refresh_token
            );
        }
    }
}

#[tokio::test]
async fn joined_discovery_performs_one_fetch_and_supplies_one_round() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/management"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(20))
                .set_body_json(json!({"models":[{"modelId":"gpt-5.6-sol"}]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
    let pool = state.pool();
    let (first, second) = tokio::join!(
        state.discover_account_models_in(&pool, &account, Some(1)),
        state.discover_account_models_in(&pool, &account, Some(2))
    );
    assert_eq!(first.unwrap().len(), 1);
    assert_eq!(second.unwrap().len(), 1);
    let view = pool.catalog_view(&account);
    assert_eq!(view.status, CatalogStatus::NonClaude);
    let proof = pool.catalog_proof(&[identity_key(&account)], &FailoverConfig::default());
    assert_eq!(proof.status, ProofStatus::Pending);
    assert!(proof.pending_since_ms.is_some());
    assert!(!view.refresh_due);
}

#[tokio::test]
async fn a_manual_leader_and_queued_timer_member_share_one_real_observation() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/management"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(40))
                .set_body_json(json!({"models":[{"modelId":"gpt-5.6-sol"}]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
    let pool = state.pool();
    let manual = state.discover_account_models(&pool, &account);
    tokio::pin!(manual);
    assert!(futures::poll!(&mut manual).is_pending());
    let slot = state.catalog_refresh.reserve(
        &account,
        state.catalog_refresh.revision(),
        Some(scheduling_time_ms()),
    );
    manual.await.unwrap();
    let observed = pool.catalog_view(&account).verified_at_ms;
    state
        .discover_reserved(&pool, &account, slot)
        .await
        .unwrap();
    assert_eq!(pool.catalog_view(&account).verified_at_ms, observed);
    let proof = pool.catalog_proof(&[identity_key(&account)], &FailoverConfig::default());
    assert_eq!(proof.status, ProofStatus::Pending);
    assert_eq!(proof.pending_since_ms, observed);
}

#[tokio::test]
async fn rotation_reload_preserves_pending_catalog_throttle_and_scoped_cooldown() {
    let server = MockServer::start().await;
    let started = Arc::new(Notify::new());
    let invoked = Arc::clone(&started);
    Mock::given(method("POST"))
        .and(path("/management"))
        .respond_with(move |_: &wiremock::Request| {
            invoked.notify_one();
            ResponseTemplate::new(429).insert_header("Retry-After", "601")
        })
        .expect(1)
        .mount(&server)
        .await;
    let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
    let pool = state.pool();
    let refresh = &state.catalog_refresh;
    let revision = refresh.revision();
    let sweep = refresh.wait();
    tokio::pin!(sweep);
    let now = scheduling_time_ms();
    let ids = HashSet::from([account.id.clone()]);
    assert_eq!(refresh.claim_scoped(&ids, now, 15_000).len(), 1);
    let pending = state.discover_account_models(&pool, &account);
    tokio::pin!(pending);
    tokio::select! {
        biased;
        _ = started.notified() => {},
        result = &mut pending => panic!("discovery finished early: {result:?}"),
    }

    let mut next = state.runtime_config_snapshot();
    let rotation = &mut next.pool.untagged.as_mut().unwrap().rotation;
    rotation.active_minutes += 60;
    rotation.allow_shift_extension = false;
    state.apply_config_transaction(&next).await.unwrap();
    assert_eq!(
        state.runtime_config_snapshot().pool.untagged,
        next.pool.untagged
    );
    assert_eq!(refresh.revision(), revision);
    assert!(futures::poll!(&mut sweep).is_pending());
    assert!(refresh.claim_scoped(&ids, now + 1, 15_000).is_empty());
    let error = pending.await.unwrap_err();
    assert_eq!(error.status, Some(429));
    assert_eq!(error.cooldown_ms(), Some(601_000));
    assert!(!refresh.retry_ready(&account, now + 600_000));
    assert!(state
        .discover_account_models(&pool, &account)
        .await
        .is_err());

    // A simultaneous catalog policy change must still fence old results.
    let policy = next.pool.untagged.as_mut().unwrap();
    policy.rotation.active_minutes -= 60;
    policy.catalog.refresh_seconds += 1;
    state.apply_config_transaction(&next).await.unwrap();
    assert_ne!(refresh.revision(), revision);
    assert!(futures::poll!(&mut sweep).is_ready());
    assert!(!refresh.retry_ready(&account, now + 600_000));
}

#[tokio::test]
async fn two_throttled_accounts_reduce_the_page_rate_without_marking_claude_absent() {
    let server = MockServer::start().await;
    let (_dir, state, first) = fixture(&server, UntaggedMode::Enforce).await;
    let mut other = first.clone();
    other.id = "acc_00000002".into();
    other.email = "other@example.com".into();
    other.credentials.access_token = "other".into();
    let pool = state.pool();
    pool.replace_accounts(vec![first.clone(), other.clone()])
        .await;
    Mock::given(method("POST"))
        .and(path("/management"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "120"))
        .expect(2)
        .mount(&server)
        .await;
    let now = scheduling_time_ms();
    let mut ids = Vec::new();
    let rate = crosslane_core::config::CatalogConfig::DEFAULT_RATE;
    for (account, limit) in [(&first, rate), (&other, rate / 2)] {
        ids.push(identity_key(account));
        assert!(pool.record_catalog(
            account,
            CatalogSample::upstream(now - 20, now - 10, vec!["claude-opus-5".into()])
        ));
        assert!(state
            .discover_account_models_in(&pool, account, Some(now))
            .await
            .is_err());
        assert_eq!(state.kiro().catalog_requests_per_second(), limit);
        assert!(!state.catalog_refresh.retry_ready(account, now + 119_999));
        assert!(state.discover_account_models(&pool, account).await.is_err());
    }
    assert_eq!(
        pool.catalog_proof(&ids, &FailoverConfig::default()).status,
        ProofStatus::Present
    );
}

#[tokio::test]
async fn repeated_scoped_reads_never_rescan_a_healthy_peer_during_throttle() {
    use wiremock::matchers::header;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/management"))
        .and(header("authorization", "Bearer synthetic"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"models":[{"modelId":"gpt-5.6-sol"}]})),
        )
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/management"))
        .and(header("authorization", "Bearer throttled"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "601"))
        .expect(1)
        .mount(&server)
        .await;
    let (_dir, state, a) = fixture(&server, UntaggedMode::Enforce).await;
    let mut b = a.clone();
    b.id = "acc_00000002".into();
    b.email = "second@example.com".into();
    b.credentials.access_token = "throttled".into();
    let ids = HashSet::from([a.id.clone(), b.id.clone()]);
    let pool = state.pool();
    pool.replace_accounts(vec![a.clone(), b.clone()]).await;
    for _ in 0..100 {
        let _guard = state.models.begin_refresh().unwrap();
        crate::tasks::refresh_models_scoped(&state, &ids)
            .await
            .unwrap();
    }
    // Even once the short list-request throttle resets, the successful
    // member is cached and the failed one is still under Retry-After.
    state.catalog_refresh.reconfigure();
    let _guard = state.models.begin_refresh().unwrap();
    crate::tasks::refresh_models_scoped(&state, &ids)
        .await
        .unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    assert!(!state.catalog_refresh.retry_ready(&b, scheduling_time_ms()));
    // A genuine independent confirmation round still hits the upstream.
    tokio::time::sleep(Duration::from_millis(3)).await;
    state
        .discover_account_models_in(&pool, &a, Some(2))
        .await
        .unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn slow_full_discovery_preserves_a_newer_scoped_price_and_other_accounts() {
    use wiremock::matchers::header;
    let server = MockServer::start().await;
    let (_dir, state, first) = fixture(&server, UntaggedMode::Enforce).await;
    let mut other = first.clone();
    other.id = "acc_00000002".into();
    other.email = "other@example.com".into();
    other.credentials.access_token = "other".into();
    let pool = state.pool();
    pool.replace_accounts(vec![first.clone(), other]).await;
    let calls = Arc::new(AtomicU64::new(0));
    Mock::given(method("POST"))
        .and(header("authorization", "Bearer synthetic"))
        .respond_with(move |_: &wiremock::Request| {
            let price = 1 + calls.fetch_add(1, Ordering::Relaxed);
            ResponseTemplate::new(200).set_body_json(json!({
                "models":[{"modelId":"gpt-5.6-sol", "rateMultiplier":price}]
            }))
        })
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(header("authorization", "Bearer other"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(200))
                .set_body_json(
                    json!({"models":[{"modelId":"claude-sonnet-5","rateMultiplier":1}]}),
                ),
        )
        .expect(1)
        .mount(&server)
        .await;

    let earlier = crate::tasks::refresh_models_for(&state, Some("kiro"));
    tokio::pin!(earlier);
    let runtime = pool.get(&first.id).await.unwrap();
    tokio::select! {
        end = &mut earlier => panic!("expected a second outstanding fetch: {end:?}"),
        _ = async {
            while !runtime.has_model_cache().await {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        } => {}
    }
    let _guard = state.models.begin_refresh().unwrap();
    crate::tasks::refresh_models_scoped(&state, &HashSet::from([first.id]))
        .await
        .unwrap();
    assert_eq!(
        state.models.resolve("gpt-5.6-sol").unwrap().rate_multiplier,
        Some(2.0)
    );
    earlier.await.unwrap();
    assert_eq!(
        state
            .models
            .rate_multipliers("claude-sonnet-5", "gpt-5.6-sol"),
        [Some(1.), Some(2.)]
    );
}

#[tokio::test]
async fn a_finished_member_removed_before_publication_cannot_repopulate_the_cache() {
    let server = MockServer::start().await;
    let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"models":[{"modelId":"claude-sonnet-5"}]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let revision = state.catalog_refresh.revision();
    let scan = state.models.start_scan();
    let result = state
        .discover_account_models(&state.pool(), &account)
        .await
        .unwrap();
    // The individual lookup succeeded. A different member of the same
    // sweep is still pending when the account store changes.
    let mut next = state.with_accounts(Clone::clone);
    next.remove(&account.id).unwrap();
    state.install_account_store(next).await;
    state.publish_model_catalog(revision, scan, result, false);
    assert!(state.models.resolve("claude-sonnet-5").is_none());
    assert!(!state.models.get(u64::MAX).1);
}

#[tokio::test]
async fn tagged_discovery_cannot_publish_after_the_account_is_removed() {
    let server = MockServer::start().await;
    let (_dir, state, mut account) = fixture(&server, UntaggedMode::Enforce).await;
    account.tags.push("manual".into());
    let pool = state.pool();
    pool.replace_accounts(vec![account]).await;
    let started = Arc::new(Notify::new());
    let invoked = started.clone();
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            invoked.notify_one();
            ResponseTemplate::new(200).set_body_json(json!({"models":[{"modelId":"old-model"}]}))
        })
        .expect(1)
        .mount(&server)
        .await;
    let pending = crate::tasks::refresh_models_for(&state, Some("kiro"));
    tokio::pin!(pending);
    tokio::select! {
        biased;
        _ = started.notified() => {},
        result = &mut pending => panic!("discovery finished early: {result:?}"),
    }
    pool.replace_accounts(Vec::new()).await;
    assert!(pending.await.is_err());
    assert!(state.models.resolve("old-model").is_none());
}

#[tokio::test]
async fn superseded_response_never_overwrites_catalog_or_its_routing_cache() {
    for credential_change in [true, false] {
        let server = MockServer::start().await;
        let started = Arc::new(Notify::new());
        let invoked = Arc::clone(&started);
        Mock::given(method("POST"))
            .and(path("/management"))
            .respond_with(move |_: &wiremock::Request| {
                invoked.notify_one();
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(80))
                    .set_body_json(json!({"models":[{"modelId":"gpt-5.6-sol"}]}))
            })
            .expect(1)
            .mount(&server)
            .await;
        let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
        let pool = state.pool();
        let runtime = pool.get(&account.id).await.unwrap();
        let (response, _) = tokio::join!(
            state.discover_account_models_in(&pool, &account, Some(1)),
            async {
                tokio::time::timeout(Duration::from_secs(5), started.notified())
                    .await
                    .unwrap();
                if credential_change {
                    runtime.account.write().await.credentials.access_token = "replacement".into();
                } else {
                    state.catalog_refresh.reconfigure();
                }
            }
        );
        assert_eq!(response.unwrap_err().endpoint, "catalog");
        assert_eq!(pool.catalog_view(&account).status, CatalogStatus::Unknown);
        assert!(!runtime.has_model_cache().await);
    }
}

#[tokio::test]
async fn invalid_or_failed_catalog_is_not_an_empty_catalog() {
    for (response, source, status) in [
        (
            ResponseTemplate::new(401),
            CatalogSource::Unauthorized,
            CatalogStatus::Unauthorized,
        ),
        (
            ResponseTemplate::new(429),
            CatalogSource::Fallback,
            CatalogStatus::Unknown,
        ),
        (
            ResponseTemplate::new(200).set_body_json(json!({"modelCount":0})),
            CatalogSource::Invalid,
            CatalogStatus::Unknown,
        ),
        (
            ResponseTemplate::new(200)
                .set_body_json(json!({"models":[], "error":{"message":"forbidden"}})),
            CatalogSource::Invalid,
            CatalogStatus::Unknown,
        ),
        (
            ResponseTemplate::new(200)
                .set_body_json(json!({"models":[], "__type":"AccessDeniedException"})),
            CatalogSource::Invalid,
            CatalogStatus::Unknown,
        ),
        (
            ResponseTemplate::new(200).set_body_json(json!({"models":[]})),
            CatalogSource::Upstream,
            CatalogStatus::Empty,
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/management"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
        let pool = state.pool();
        let result = state
            .discover_account_models_in(&pool, &account, Some(1))
            .await;
        assert_eq!(result.is_ok(), source == CatalogSource::Upstream);
        let view = pool.catalog_view(&account);
        assert_eq!(view.source, source);
        assert_eq!(view.status, status);
        assert!(view.group.is_none());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn repeated_page_token_never_publishes_partial_models() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/management"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "models":[{"modelId":"gpt-5.6-sol"}], "nextToken":"same"
        })))
        .expect(2)
        .mount(&server)
        .await;
    let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
    let pool = state.pool();
    assert!(state
        .discover_account_models_in(&pool, &account, Some(1))
        .await
        .is_err());
    let view = pool.catalog_view(&account);
    assert_eq!(view.source, CatalogSource::Invalid);
    assert!(view.models.is_empty() && view.group.is_none());
}

#[tokio::test]
async fn upstream_retry_after_is_not_shortened_to_the_one_request_retry_cap() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/management"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "601"))
        .expect(1)
        .mount(&server)
        .await;
    let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
    let pool = state.pool();
    let now = scheduling_time_ms();
    let error = state
        .discover_account_models_in(&pool, &account, Some(1))
        .await
        .unwrap_err();
    assert_eq!(error.cooldown_ms(), Some(601_000));
    assert!(!state.catalog_refresh.retry_ready(&account, now + 600_999));
}

#[tokio::test]
async fn retry_after_survives_email_to_uid_promotion_without_cross_account_leak() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/management"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "601"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/management/getUsageLimits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "userInfo": {"email":"test@example.com", "userId":"verified-user"},
            "usageBreakdownList":[{"resourceType":"CREDIT","currentUsage":1,"usageLimit":100}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
    let pool = state.pool();
    let before = scheduling_time_ms();
    let error = state
        .discover_account_models_in(&pool, &account, Some(1))
        .await
        .unwrap_err();
    assert_eq!(error.cooldown_ms(), Some(601_000));
    assert!(
        crate::tasks::refresh_account_usage(&state, &pool, &account.id)
            .await
            .unwrap()
    );
    let runtime = pool.get(&account.id).await.unwrap();
    let mut verified = runtime.account.read().await.clone();
    assert_eq!(verified.upstream_user_id.as_deref(), Some("verified-user"));
    assert_ne!(identity_key(&account), identity_key(&verified));
    let retry = state
        .discover_account_models_in(&pool, &verified, Some(2))
        .await
        .unwrap_err();
    assert!(retry.message.contains("backoff"));
    verified.credentials.access_token = "new-token".into();
    let refresh = &state.catalog_refresh;
    assert!(!refresh.retry_ready(&verified, before + 600_999));
    assert!(refresh.retry_ready(&verified, scheduling_time_ms() + 601_000));
    verified.created_at += 1;
    verified.upstream_user_id = Some("different-user".into());
    assert!(refresh.retry_ready(&verified, before + 1));
}

#[tokio::test]
async fn late_throttle_during_uid_promotion_preserves_only_cooldown() {
    let server = MockServer::start().await;
    let started = Arc::new(Notify::new());
    let invoked = Arc::clone(&started);
    Mock::given(method("POST"))
        .and(path("/management"))
        .respond_with(move |_: &wiremock::Request| {
            invoked.notify_one();
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "601")
                .set_delay(Duration::from_millis(80))
        })
        .expect(1)
        .mount(&server)
        .await;
    let (_dir, state, account) = fixture(&server, UntaggedMode::Enforce).await;
    let pool = state.pool();
    let runtime = pool.get(&account.id).await.unwrap();
    let before = scheduling_time_ms();
    let (response, _) = tokio::join!(
        state.discover_account_models_in(&pool, &account, Some(1)),
        async {
            tokio::time::timeout(Duration::from_secs(5), started.notified())
                .await
                .unwrap();
            runtime.account.write().await.upstream_user_id = Some("verified-user".into());
            let current = runtime.account.read().await.clone();
            pool.reconcile_identity(&current, "verified-user");
        }
    );
    assert!(response.unwrap_err().message.contains("superseded"));
    let current = runtime.account.read().await.clone();
    assert!(!state
        .catalog_refresh
        .retry_ready(&current, before + 600_999));
    assert_eq!(pool.catalog_view(&current).status, CatalogStatus::Unknown);
    assert!(runtime.model_catalog().await.is_none());
}

#[tokio::test]
async fn observe_retains_legacy_fallback_without_making_it_evidence() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/management"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    let (_dir, state, account) = fixture(&server, UntaggedMode::Observe).await;
    let pool = state.pool();
    for _ in 0..2 {
        let models = state
            .discover_account_models(&pool, &account)
            .await
            .unwrap();
        assert!(!models.is_empty());
        assert_eq!(pool.catalog_view(&account).source, CatalogSource::Fallback);
        assert!(pool.catalog_view(&account).group.is_none());
    }
}

#[test]
fn parallel_success_does_not_erase_a_concurrent_throttle() {
    let refresh = CatalogRefresh::default();
    let key = FetchKey {
        identity: "uid".into(),
        local_generation: "pending:a".into(),
        provisional: false,
        binding: [1; 32],
        plan: PlanKey::default(),
        revision: 1,
    };
    let mut error = KiroError {
        endpoint: "models".into(),
        status: Some(429),
        message: json!({"retryAfterMilliseconds":601_000}).to_string(),
    };
    refresh.failed(&key, 100, &error);
    refresh.succeeded(&key, 101);
    assert!(refresh.blocked(&key, 102));
    error.status = Some(401);
    error.message.clear();
    refresh.failed(&key, 103, &error);
    let rotated = FetchKey {
        binding: [2; 32],
        ..key
    };
    assert!(refresh.blocked(&rotated, 601_099));
    assert!(!refresh.blocked(&rotated, 601_100));
    refresh.succeeded(&rotated, 601_100);
    assert!(lock(&refresh.retries).is_empty());
}

#[test]
fn retry_after_outlives_bearer_rotation_but_unauthorized_can_be_rechecked() {
    let refresh = CatalogRefresh::default();
    let original = FetchKey {
        identity: "a".into(),
        local_generation: "pending:a".into(),
        provisional: false,
        binding: [1; 32],
        plan: PlanKey::default(),
        revision: 1,
    };
    let replacement = FetchKey {
        binding: [2; 32],
        ..original.clone()
    };
    let mut error = KiroError {
        endpoint: "models".into(),
        status: Some(401),
        message: String::new(),
    };
    refresh.failed(&original, 100, &error);
    assert!(refresh.blocked(&original, 101));
    assert!(!refresh.blocked(&replacement, 101));
    error.status = Some(429);
    error.message = json!({"retryAfterMilliseconds":601_000}).to_string();
    refresh.failed(&replacement, 200, &error);
    assert!(refresh.blocked(&original, 601_199));
    assert!(refresh.blocked(&replacement, 601_199));
    assert!(!refresh.blocked(&replacement, 601_200));
}

#[tokio::test]
async fn local_wait_does_not_shrink_global_admission_or_reset_on_unrelated_reload() {
    let server = MockServer::start().await;
    let (_dir, state, _account) = fixture(&server, UntaggedMode::Enforce).await;
    let mut config = state.runtime_config_snapshot();
    config.server.adaptive.enabled = true;
    state.config.replace(config.clone());
    state.apply_runtime_config(&config).await;
    state.admission.set_maximum(300);
    state.adaptive_feedback.record_success(10);
    assert_eq!(state.adjust_admission(None, 4).await, 300);
    config.tasks.stats_persist_interval_ms += 1;
    state.apply_runtime_config(&config).await;
    assert_eq!(state.admission.maximum(), 300);
    assert_eq!(
        state.adaptive_feedback.take_if_ready(1).unwrap().attempts,
        1
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn failed_first_policy_preflight_preserves_legacy_and_allows_retry() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::from_env_values(dir.path().to_str(), None, None, None);
    crosslane_store::bootstrap::ensure_layout(&paths)
        .await
        .unwrap();
    let store = AccountStore::load(&paths.accounts_file).await.unwrap();
    let legacy = Config::default();
    let state = Arc::new(AppState::new(
        paths,
        ConfigHandle::new(legacy.clone()),
        store,
    ));
    let lock = std::fs::File::open(state.paths.data_dir.join("pool-rotation.lock")).unwrap();
    lock.try_lock_shared().unwrap();
    let mut next = legacy.clone();
    next.pool.untagged = Some(UntaggedConfig::default());
    next.features.enable_model_fallback = !legacy.features.enable_model_fallback;
    next.claude_code.auto_mode.max_concurrency = 1;
    assert!(state.apply_config_transaction(&next).await.is_err());
    assert_eq!(
        state.config.current().claude_code.auto_mode,
        legacy.claude_code.auto_mode
    );
    #[cfg(feature = "claude-code-auto-mode")]
    assert_eq!(
        state.auto_mode_reviews.maximum(),
        legacy.claude_code.auto_mode.max_concurrency
    );
    assert!(state.runtime_config_snapshot().pool.untagged.is_none());
    assert_eq!(
        state.config.current().features.enable_model_fallback,
        legacy.features.enable_model_fallback
    );
    drop(lock);
    state.apply_config_transaction(&legacy).await.unwrap();
    assert!(state.pool().schedule_snapshot("").is_none());
    state.apply_config_transaction(&next).await.unwrap();
    assert!(state.runtime_config_snapshot().pool.untagged.is_some());
    #[cfg(feature = "claude-code-auto-mode")]
    assert_eq!(state.auto_mode_reviews.maximum(), 1);
    assert!(state.paths.data_dir.join("pool-rotation.seq").is_file());
}
