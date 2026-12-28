//! Registration, completion and physical-account histories must agree even
//! when the local row has no stable upstream user ID yet.
use super::*;
use crate::catalog::ProofStatus;

fn fallback(id: &str) -> Account {
    let mut a = account(id);
    a.upstream_user_id = None;
    a
}

#[tokio::test]
async fn only_explicit_probes_can_inspect_a_disabled_legacy_account() {
    let mut a = account("manual");
    a.tags.push("manual".to_owned());
    let pool = AccountPool::new(vec![a.clone()], Config::default().pool);
    let ordinary = pool.acquire("", 0., &[]).await.unwrap();
    let prior = a.clone();
    a.enabled = false;
    pool.replace_accounts(vec![a.clone()]).await;
    assert_eq!(ordinary.commit_for(&prior), Err(PoolError::RouteChanged));
    assert_eq!(ordinary.commit_for(&a), Err(PoolError::RouteChanged));
    drop(ordinary);
    assert!(pool.acquire("", 0., &[]).await.is_err());
    let probe = pool.try_probe(OPUS, &a.id).await.unwrap();
    probe
        .commit_for(&a)
        .expect("explicit probe on a disabled legacy account");
    pool.apply_policy(&fixed(1, 1));
    assert_eq!(probe.commit_for(&a), Err(PoolError::RouteChanged));
}

#[tokio::test]
async fn an_already_selected_tagged_account_is_rechecked_before_dispatch() {
    let mut a = account("manual");
    a.tags.push("manual".to_owned());
    let cfg = fixed(1, 1);
    let pool = AccountPool::new(vec![a.clone()], cfg.pool.clone());
    pool.apply_policy(&cfg);
    let lease = pool.acquire("", 0., &[]).await.unwrap();
    assert!(!lease.protected());
    for health in [
        AccountHealth::Banned,
        AccountHealth::Exhausted,
        AccountHealth::Cooling,
    ] {
        lease.state.set_health(health);
        assert_eq!(
            lease.commit_for(&a),
            Err(PoolError::RouteChanged),
            "{health:?}"
        );
    }
    lease.state.set_health(AccountHealth::Available);
    lease.state.account.write().await.credit_exhausted = true;
    assert_eq!(lease.commit_for(&a), Err(PoolError::RouteChanged));
    assert!(!lease.current_grant().await);
}

#[tokio::test]
async fn direct_legacy_commit_verifies_the_owner_and_captures_the_sending_grant() {
    let mut a = account("manual");
    a.tags.push("manual".to_owned());
    let pool = AccountPool::new(vec![a.clone()], Config::default().pool);
    let lease = pool.acquire("", 0., &[]).await.unwrap();
    lease.commit_for(&a).unwrap();
    assert!(lease.current_grant().await);
    a.credentials.access_token.push_str("-fresh");
    pool.replace_accounts(vec![a.clone()]).await;
    assert!(!lease.current_grant().await);
    lease.commit().unwrap();
    assert!(lease.current_grant().await);
    pool.replace_accounts(vec![]).await;
    assert_eq!(lease.commit_for(&a), Err(PoolError::RouteChanged));
    assert_eq!(lease.commit(), Err(PoolError::RouteChanged));
}

#[tokio::test]
async fn a_success_resets_the_cooldown_before_the_next_isolated_error() {
    let mut cfg = Config::default();
    cfg.pool.cooldown.max_error_count = 2;
    cfg.pool.cooldown.error_cooldown_ms = 0;
    cfg.pool.cooldown.cooldown_ms = 60_000;
    let a = account("manual");
    let pool = AccountPool::new(vec![a.clone()], cfg.pool);
    let state = pool.get(&a.id).await.unwrap();
    pool.record_error(&a.id).await;
    pool.record_error(&a.id).await;
    assert_eq!(state.scheduling_health(true), AccountHealth::Cooling);
    pool.record_success(&a.id).await;
    assert_eq!(state.health(), AccountHealth::Available);
    pool.record_error(&a.id).await;
    assert_eq!(state.scheduling_health(true), AccountHealth::Available);
    for health in [AccountHealth::Banned, AccountHealth::Exhausted] {
        state.set_health(health);
        pool.record_success(&a.id).await;
        pool.record_error(&a.id).await;
        assert_eq!(state.health(), health);
    }
}

#[tokio::test]
async fn quota_feedback_and_recovery_cannot_clear_other_health_or_replace_the_owner() {
    let mut cfg = Config::default();
    cfg.pool.cooldown.quota_error_threshold = 1;
    let a = account("manual");
    let pool = AccountPool::new(vec![a.clone()], cfg.pool);
    let state = pool.get(&a.id).await.unwrap();
    pool.mark_banned(&a.id).await;
    pool.record_quota_error(&a.id).await;
    assert_eq!(state.health(), AccountHealth::Banned);
    assert!(state.account.read().await.credit_exhausted);
    state.account.write().await.credit_exhausted = false;
    let revision = state.quota_revision();
    for status in [
        AccountHealth::Banned,
        AccountHealth::Cooling,
        AccountHealth::Refreshing,
    ] {
        state.set_health(status);
        assert!(!pool.recover_quota_if(&state, revision, |_| true).await);
        assert_eq!(state.health(), status);
    }
    state.set_health(AccountHealth::Exhausted);
    pool.replace_accounts(vec![]).await;
    pool.replace_accounts(vec![a.clone()]).await;
    pool.mark_banned(&a.id).await;
    assert!(!pool.recover_quota_if(&state, revision, |_| true).await);
    assert_eq!(
        pool.get(&a.id).await.unwrap().health(),
        AccountHealth::Banned
    );
    assert!(pool.reset_health(&a.id).await);
    assert_eq!(
        pool.get(&a.id).await.unwrap().health(),
        AccountHealth::Available
    );
}

#[tokio::test]
async fn quota_threshold_counts_each_physical_generation_once() {
    let mut cfg = fixed(1, 1);
    cfg.pool.cooldown.quota_error_threshold = 2;
    let mut a = account("manual");
    a.tags.push("manual".to_owned());
    let pool = AccountPool::new(vec![a.clone()], cfg.pool.clone());
    pool.apply_policy(&cfg);
    let lease = pool.acquire("", 0., &[]).await.unwrap();
    pool.commit_legacy(&lease, &a).unwrap();
    assert!(!pool.record_lease_quota_error(&lease).await);
    assert!(!pool.record_lease_quota_error(&lease).await);
    assert_eq!(lease.state.health(), AccountHealth::Cooling);
    lease.state.set_health(AccountHealth::Available);
    pool.commit_legacy(&lease, &a).unwrap();
    assert!(pool.record_lease_quota_error(&lease).await);
    assert_eq!(lease.state.health(), AccountHealth::Exhausted);
}

#[tokio::test]
async fn legacy_feedback_follows_the_grant_and_never_a_reused_local_id() {
    for enabled in [false, true] {
        let mut cfg = if enabled {
            fixed(1, 1)
        } else {
            Config::default()
        };
        cfg.pool.cooldown.quota_error_threshold = 1;
        let mut a = account("manual");
        a.tags.push("manual".to_owned());
        let pool = AccountPool::new(vec![a.clone()], cfg.pool.clone());
        pool.apply_policy(&cfg);
        pool.get(&a.id)
            .await
            .unwrap()
            .set_supported_models([GPT.into()])
            .await;
        let lease = pool.acquire(GPT, 0., &[]).await.unwrap();
        assert!(!lease.protected());
        pool.commit_legacy(&lease, &a).unwrap();
        assert!(lease.current_grant().await);

        a.credentials.access_token.push_str("-renewed");
        pool.replace_accounts(vec![a.clone()]).await;
        assert!(lease.current_identity().await);
        assert!(!pool.record_lease_quota_error(&lease).await);
        assert!(!lease.current_grant().await);
        pool.record_lease_error(&lease).await;
        assert!(!pool.mark_lease_banned(&lease).await);
        assert_eq!(lease.state.health(), AccountHealth::Available);
        lease.state.set_health(AccountHealth::Cooling);
        assert!(!pool.record_lease_success(&lease).await);
        assert_eq!(lease.state.health(), AccountHealth::Cooling);
        lease.state.set_health(AccountHealth::Available);
        pool.commit_legacy(&lease, &a).unwrap();
        assert!(lease.current_grant().await);
        pool.record_lease_error(&lease).await;
        assert_eq!(lease.state.health(), AccountHealth::Cooling);
        assert!(pool.record_lease_success(&lease).await);
        assert_eq!(lease.state.health(), AccountHealth::Available);

        let mut replacement = account("replacement");
        replacement.id.clone_from(&a.id);
        replacement.tags.clone_from(&a.tags);
        pool.replace_accounts(vec![replacement]).await;
        assert!(!lease.current_identity().await);
        assert!(!lease.current_grant().await);
        pool.record_lease_error(&lease).await;
        assert!(!pool.mark_lease_banned(&lease).await);
        assert_eq!(pool.commit_legacy(&lease, &a), Err(PoolError::RouteChanged));
        assert_eq!(
            pool.get(&a.id).await.unwrap().health(),
            AccountHealth::Available
        );
    }
}

#[tokio::test]
async fn replacing_an_unbound_grant_revokes_cached_models_and_both_absence_rounds() {
    let cfg = failover_config(3);
    let rule = &cfg.pool.untagged.as_ref().unwrap().claude.failover[0];
    let a = fallback("one");
    let pool = AccountPool::new(vec![a.clone()], cfg.pool.clone());
    pool.apply_policy(&cfg);
    let ids = [identity_key(&a)];
    let now = scheduling_time_ms();
    sample(
        &pool,
        &a,
        &[GPT],
        now - rule.absence_recheck_seconds * 1_000 - 50,
    );
    sample(&pool, &a, &[GPT], now - 5);
    assert_eq!(pool.catalog_proof(&ids, rule).status, ProofStatus::Absent);
    let old = pool.get(&a.id).await.unwrap();
    old.set_supported_models([GPT.into()]).await;
    let mut replacement = a.clone();
    replacement.credentials.access_token = "new-grant".into();
    pool.replace_accounts(vec![replacement.clone()]).await;
    let state = pool.get(&a.id).await.unwrap();
    assert!(!Arc::ptr_eq(&old, &state));
    assert!(!state.has_model_cache().await);
    assert_eq!(pool.catalog_view(&replacement).group, None);
    assert!(pool.catalog_view(&replacement).refresh_due);
    assert_eq!(pool.catalog_proof(&ids, rule).status, ProofStatus::Unknown);
    tokio::time::sleep(Duration::from_millis(3)).await;
    let at = scheduling_time_ms();
    assert!(!pool.record_catalog(&a, CatalogSample::upstream(at - 1, at, vec![GPT.into()])));
    sample(&pool, &replacement, &[GPT], at);
    assert_eq!(pool.catalog_proof(&ids, rule).status, ProofStatus::Pending);
    assert_eq!(
        pool.catalog_view(&replacement).group,
        Some(AccountGroup::NonClaude)
    );

    // Deleting first or assigning a different local ID must not resurrect
    // the previous catalog just because the same email was imported again.
    pool.replace_accounts(vec![]).await;
    replacement.id = "imported".into();
    pool.replace_accounts(vec![replacement.clone()]).await;
    assert_eq!(pool.catalog_view(&replacement).group, None);
}

#[tokio::test]
async fn normal_oauth_rotation_keeps_history_but_discards_old_management_results() {
    let a = fallback("one");
    let pool = AccountPool::new(vec![a.clone()], fixed(1, 1).pool);
    sample(&pool, &a, &[OPUS], scheduling_time_ms() - 10);
    let state = pool.get(&a.id).await.unwrap();
    // The refresher installs the grant on this Arc before persisting it.
    let mut current = a.clone();
    current.credentials.access_token = "rotated".into();
    *state.account.write().await = current.clone();
    pool.replace_accounts(vec![current.clone()]).await;
    assert!(Arc::ptr_eq(&state, &pool.get(&a.id).await.unwrap()));
    let now = scheduling_time_ms();
    assert!(!pool.record_catalog(&a, CatalogSample::upstream(now - 1, now, vec![GPT.into()])));
    pool.reconcile_identity(&a, "wrong-owner");
    assert_eq!(
        pool.catalog_view(&current).group,
        Some(AccountGroup::Claude)
    );
    assert_eq!(
        lock(&pool.scheduler.live).inventory[&a.id].key,
        identity_key(&a)
    );

    current.created_at += 1;
    pool.replace_accounts(vec![current.clone()]).await;
    let view = pool.catalog_view(&current);
    assert_eq!(view.group, None);
    assert!(view.seen_claude && view.refresh_due);
}

#[tokio::test]
async fn a_verified_duplicate_without_email_cannot_escape_via_its_local_id() {
    let a = account("verified");
    let mut b = fallback("legacy");
    b.email = "  ".into();
    let rows = vec![b.clone(), a.clone()];
    let pool = AccountPool::new(rows.clone(), fixed(1, 1).pool);
    for item in &rows {
        sample(&pool, item, &[GPT], scheduling_time_ms() - 20);
    }
    // The account store declines to persist an already-bound UID on b.
    pool.reconcile_identity(&b, a.upstream_user_id.as_deref().unwrap());
    pool.replace_accounts(rows).await;
    {
        let live = lock(&pool.scheduler.live);
        assert!(live
            .inventory
            .values()
            .all(|row| row.duplicate && row.key == identity_key(&a)));
        assert_eq!(live.persistent.aliases[&identity_key(&b)], identity_key(&a));
    }
    tokio::time::sleep(Duration::from_millis(3)).await;
    sample(&pool, &b, &[GPT], scheduling_time_ms());
    assert!(pool.acquire(GPT, 0., &[]).await.is_err());
    pool.replace_accounts(vec![a.clone()]).await;
    assert_eq!(pool.catalog_view(&a).group, None);
    assert!(pool.catalog_view(&a).refresh_due);
    tokio::time::sleep(Duration::from_millis(3)).await;
    sample(&pool, &a, &[GPT], scheduling_time_ms());
    assert!(pool.acquire(GPT, 0., &[]).await.is_ok());
}

#[tokio::test]
async fn an_unscanned_email_must_not_inherit_a_deleted_uids_old_catalog() {
    let a = account("prior");
    let mut b = fallback("new");
    let pool = AccountPool::new(vec![a.clone()], fixed(1, 1).pool);
    sample(&pool, &a, &[GPT], scheduling_time_ms() - 20);
    pool.replace_accounts(vec![b.clone()]).await;
    b.upstream_user_id.clone_from(&a.upstream_user_id);
    *pool.get(&b.id).await.unwrap().account.write().await = b.clone();
    pool.reconcile_identity(&b, b.upstream_user_id.as_deref().unwrap());
    assert_eq!(pool.catalog_view(&b).group, None);
    assert!(pool.catalog_view(&b).refresh_due);
}

#[tokio::test]
async fn upgrading_a_fallback_keeps_live_slots_shift_clock_and_model_denials() {
    for blank in [false, true] {
        let mut rows = vec![fallback("one"), fallback("two"), fallback("three")];
        if blank {
            for a in &mut rows {
                a.email.clear();
            }
        }
        let pool = AccountPool::new(rows.clone(), fixed(1, 2).pool);
        for a in &rows {
            sample(&pool, a, &[OPUS, SONNET], scheduling_time_ms() - 10);
        }
        pool.reconcile_schedule().await;
        let lease = pool.acquire(OPUS, 0., &[]).await.unwrap();
        lease.commit().unwrap();
        let a = rows
            .iter_mut()
            .find(|a| a.id == lease.account_id())
            .unwrap();
        let old = identity_key(a);
        let now = scheduling_time_ms();
        let deadline = {
            let mut live = lock(&pool.scheduler.live);
            live.persistent
                .catalog
                .reject_model(&old, SONNET, now, now + 60_000);
            live.persistent.rotation.view(&old, OPUS).deadline_ms
        };
        assert!(deadline > now);
        a.upstream_user_id = Some("newly-verified".into());
        let runtime = pool.get(&a.id).await.unwrap();
        *runtime.account.write().await = a.clone();
        pool.reconcile_identity(a, "newly-verified");
        let new = identity_key(a);
        assert!(pool.catalog_view(a).blocked.iter().any(|m| m == SONNET));
        {
            let live = lock(&pool.scheduler.live);
            assert_eq!(live.persistent.aliases[&old], new);
            assert_eq!(
                live.persistent.rotation.view(&new, OPUS).deadline_ms,
                deadline
            );
            assert!(!live.persistent.rotation.blocked(&old));
            assert!(live.attempts.values().all(|r| r.identity == new));
            let occupancy = live.inventory(now, false);
            let row = occupancy.iter().find(|r| r.id == a.id).unwrap();
            assert_eq!((row.active, row.sent), (1, 1));
        }
        assert!(lease.current_identity().await);
        lease.finish(LeaseOutcome::Success);
        assert!(lease.model_healthy());
        assert_eq!(runtime.active(), 0);
    }
}

#[tokio::test]
async fn stream_wait_checkpoint_follows_email_upgrade_and_restarts_with_rest() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = fixed(1, 2);
    let mut rows = vec![fallback("one"), fallback("two"), fallback("three")];
    let pool = AccountPool::new_persistent(rows.clone(), &cfg, dir.path()).unwrap();
    for a in &rows {
        sample(&pool, a, &[OPUS], scheduling_time_ms() - 10);
    }
    pool.reconcile_schedule().await;
    let lease = pool.acquire(OPUS, 0., &[]).await.unwrap();
    let wait = lease.wait_for_stream().unwrap();
    lease.finish(LeaseOutcome::Local);
    let a = rows
        .iter_mut()
        .find(|r| r.id == lease.account_id())
        .unwrap();
    let old = identity_key(a);
    a.upstream_user_id = Some("verified-while-waiting".into());
    let new = identity_key(a);
    pool.replace_accounts(rows.clone()).await;
    pool.checkpoint_schedule().await;
    {
        let live = lock(&pool.scheduler.live);
        assert!(live.persistent.active_identity.contains_key(&new));
        assert!(!live.persistent.active_identity.contains_key(&old));
    }
    // Reopen the last write-ahead checkpoint without a graceful shutdown.
    drop((wait, lease, pool));
    let restarted = AccountPool::new_persistent(rows, &cfg, dir.path()).unwrap();
    let live = lock(&restarted.scheduler.live);
    assert!(live.persistent.rotation.view(&new, OPUS).rest_until_ms > scheduling_time_ms());
}

#[tokio::test]
async fn ambiguous_owners_do_not_supply_capacity_or_empty_start_evidence() {
    let cfg = failover_config(3);
    let rule = &cfg.pool.untagged.as_ref().unwrap().claude.failover[0];
    let mut observe = cfg.clone();
    observe.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe;
    let (pool, mut accounts) = takeover(&observe).await;
    let identities = accounts.iter().map(identity_key).collect::<Vec<_>>();
    assert_eq!(
        pool.catalog_proof(&identities, rule).status,
        ProofStatus::Absent
    );
    pool.validate_policy(&cfg).unwrap();
    let mut duplicate = accounts[0].clone();
    duplicate.id = "second-id".into();
    accounts.push(duplicate);
    pool.replace_accounts(accounts.clone()).await;
    pool.reconcile_schedule().await;
    let snapshot = pool.schedule_snapshot(OPUS).unwrap();
    assert_eq!(snapshot["non_claude_accounts"], 2);
    assert_eq!(snapshot["unknown_accounts"], 2);
    assert!(pool.catalog_view(&accounts[0]).group.is_none());
    assert_eq!(
        pool.catalog_proof(&identities, rule).status,
        ProofStatus::Unknown
    );
    assert!(pool.validate_policy(&cfg).is_err());
    accounts.pop();
    pool.replace_accounts(accounts).await;
    assert_eq!(
        pool.catalog_proof(&identities, rule).status,
        ProofStatus::Unknown
    );
}

#[tokio::test]
async fn one_member_shift_keeps_its_cap_and_live_grant_during_proactive_renewal() {
    use wiremock::{Mock, MockServer, ResponseTemplate};
    for (seconds, rejected, available) in
        [(180, false, true), (-1, false, false), (180, true, false)]
    {
        let server = MockServer::start().await;
        let signal = Arc::new(tokio::sync::Notify::new());
        let started = signal.clone();
        Mock::given(wiremock::matchers::method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                started.notify_one();
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "accessToken":"renewed","expiresIn":3600
                }))
            })
            .expect(1)
            .mount(&server)
            .await;
        let mut cfg = fixed(1, 1);
        cfg.pool.untagged.as_mut().unwrap().claude.queue.capacity = 0;
        cfg.pool.untagged.as_mut().unwrap().rotation.shortage_policy =
            crosslane_core::config::ShortagePolicy::Adaptive;
        let (pool, accounts) = seeded(&cfg, 1, 0).await;
        drop(
            pool.acquire(OPUS, 0., &[])
                .await
                .expect("one adaptive seat"),
        );
        let id = &accounts[0].id;
        let runtime = pool.get(id).await.unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        {
            let mut a = runtime.account.write().await;
            a.credentials.client_id = Some("client".into());
            a.credentials.client_secret = Some("secret".into());
            a.credentials.refresh_token = Some("refresh".into());
            a.credentials.expires_at = now + seconds;
        }
        let old = runtime.account.read().await.clone();
        let refresher = crate::TokenRefresher::new(300)
            .unwrap()
            .with_endpoint(server.uri());
        let pending = async {
            if rejected {
                refresher
                    .refresh_after_auth_failure_and_persist(
                        &pool,
                        id,
                        &old.credentials.access_token,
                        || async { Ok(None) },
                        |_| async { Ok(()) },
                    )
                    .await
                    .unwrap()
                    .changed
            } else {
                refresher.refresh_account(&pool, id, false).await.unwrap()
            }
        };
        tokio::pin!(pending);
        tokio::select! {
            biased;
            _ = signal.notified() => {}
            _ = &mut pending => panic!("expected request before publication"),
        }
        pool.reconcile_schedule().await;
        let lease = pool.acquire(OPUS, 0., &[]).await;
        if available {
            let lease = lease.unwrap();
            assert!(lease.renewing_usable_token(&old, now));
            lease.commit_for(&old).unwrap();
            assert!(pool.acquire(OPUS, 0., &[]).await.is_err());
            assert!(pending.await);
            assert_eq!(runtime.active(), 1);
            assert!(pool.acquire(OPUS, 0., &[]).await.is_err());
            drop(lease);
        } else {
            assert_eq!(runtime.health(), AccountHealth::Refreshing);
            assert!(lease.is_err());
            assert!(pending.await);
        }
        let fresh = pool.acquire(OPUS, 0., &[]).await.unwrap();
        assert_eq!(fresh.account().await.credentials.access_token, "renewed");
        assert!(fresh.commit_for(&old).is_err());
    }
}
