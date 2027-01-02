use super::*;

#[test]
fn routing_retains_the_final_send_even_when_the_attempt_list_is_truncated() {
    let root = crate::RequestBudget::new();
    root.record_routing(serde_json::json!({"input_model":"original"}));
    for _ in 0..32 {
        root.record_legacy_send("original");
    }
    root.record_legacy_send("fallback");
    let route = root.routing().unwrap();
    assert_eq!(route["sent_model"], "original");
    assert_eq!(route["last_sent_model"], "fallback");
    assert_eq!(route["attempts"], 33);
    assert_eq!(route["truncated"], true);
    assert_eq!(route["sends"].as_array().unwrap().len(), 32);
}

#[tokio::test]
async fn a_valid_tool_continuation_after_an_account_retry_is_not_another_retry() {
    let mut cfg = failover_config(3);
    cfg.pool.untagged.as_mut().unwrap().claude.fixed_size = Some(2);
    let (pool, accounts) = seeded(&cfg, 6, 2).await;
    let primary = || {
        let mut r = transfer(OPUS);
        r.class.clear();
        r.target = None;
        r
    };
    // A 5% retry budget grants the twentieth root one extra attempt.
    for _ in 0..19 {
        let call = routed(&pool, &accounts, OPUS, &primary()).await.unwrap();
        call.commit().unwrap();
        call.finish(LeaseOutcome::Success);
    }
    let mut route = primary();
    let original = routed(&pool, &accounts, OPUS, &route).await.unwrap();
    original.commit().unwrap();
    original.finish(LeaseOutcome::Failure);
    route.retry = true;
    let retry = pool
        .acquire_routed(
            OPUS,
            0.,
            &all_ids(&accounts),
            &HashSet::from([original.account_id()]),
            &route,
        )
        .await
        .unwrap();
    assert_ne!(original.account_id(), retry.account_id());
    retry.rearm(false).await.unwrap();
    assert!(retry.retrying());
    retry.commit().expect("first retry with a valid budget");
    retry.finish(LeaseOutcome::ToolSuccess);
    // The tool result is a new generation, including after a stream wait
    // releases its original reservation. It must keep the same account.
    retry.rearm(false).await.unwrap();
    let ticket = retry.wait_for_stream().unwrap();
    retry.finish(LeaseOutcome::Local);
    drop(ticket);
    retry.try_rearm().await.unwrap();
    assert!(!retry.retrying());
    retry
        .commit()
        .expect("fresh continuation inherited the retry flag");
    retry.finish(LeaseOutcome::Success);
    retry.rearm(true).await.unwrap();
    assert!(retry.retrying());
    assert_eq!(retry.commit(), Err(PoolError::RouteChanged));
}

#[tokio::test]
async fn expired_account_and_stream_waiters_do_not_occupy_another_requests_place() {
    for stream in [false, true] {
        let mut cfg = fixed(1, 1);
        cfg.pool.untagged.as_mut().unwrap().claude.queue.capacity = 1;
        let (pool, _) = seeded(&cfg, 4, 0).await;
        let held = pool.acquire(OPUS, 0., &[]).await.unwrap();
        let mut pending = Box::pin(pool.acquire(OPUS, 0., &[]));
        let mut ticket = None;
        if stream {
            ticket = Some(held.wait_for_stream().unwrap());
            held.finish(LeaseOutcome::Local);
        } else {
            tokio::select! {
                biased;
                _ = &mut pending => panic!("expected a registered waiter"),
                () = tokio::task::yield_now() => {}
            }
        }
        assert_eq!(pool.queued(), 1);
        // Do not poll the old task between reloads. Expiration has already
        // happened even though its drop handler has not run yet.
        cfg.pool.untagged.as_mut().unwrap().claude.queue.wait_ms = 0;
        pool.apply_policy(&cfg);
        cfg.pool.untagged.as_mut().unwrap().claude.queue.wait_ms = 1_500;
        pool.apply_policy(&cfg);
        assert_eq!(pool.queued(), 0);
        let snapshot = pool.schedule_snapshot(OPUS).unwrap();
        assert_eq!(snapshot["queued"], 0);
        assert!(snapshot["oldest_wait_ms"].is_null());
        let second = if stream {
            Some(pool.acquire(OPUS, 0., &[]).await.unwrap())
        } else {
            None
        };
        let mut next = Box::pin(pool.acquire(OPUS, 0., &[]));
        tokio::select! {
            biased;
            _ = &mut next => panic!("expired ticket blocked a new waiter"),
            () = tokio::task::yield_now() => {}
        }
        assert_eq!(pool.queued(), 1);
        if !stream {
            assert_eq!(pending.await.err(), Some(PoolError::QueueTimeout));
        }
        drop(ticket);
        assert_eq!(pool.queued(), 1);
        drop(second);
        drop(held);
        drop(next.await.unwrap());
        assert_eq!(pool.queued(), 0);
    }
}

#[tokio::test]
async fn a_small_queue_can_give_each_competing_service_its_first_place() {
    let mut cfg = fixed(1, 1);
    let queue = &mut cfg.pool.untagged.as_mut().unwrap().claude.queue;
    queue.capacity = 2;
    queue.protected_per_other_scope = 2;
    cfg.proxy_service = ["svc_a", "svc_b"]
        .into_iter()
        .map(|id| crosslane_core::config::ProxyServiceConfig {
            id: id.into(),
            enabled: true,
            ..Default::default()
        })
        .collect();
    let (pool, accounts) = seeded(&cfg, 4, 0).await;
    let held = pool.acquire(OPUS, 0., &[]).await.unwrap();
    let route = |id: &str| RouteRequest {
        service: id.into(),
        ..Default::default()
    };
    let (a, b) = (route("svc_a"), route("svc_b"));
    let mut first = Box::pin(routed(&pool, &accounts, OPUS, &a));
    let mut second = Box::pin(routed(&pool, &accounts, OPUS, &b));
    tokio::select! {
        biased;
        _ = &mut first => panic!("first service rejected"),
        _ = &mut second => panic!("reserved place went unused"),
        () = tokio::task::yield_now() => {}
    }
    assert_eq!(pool.queued(), 2);
    drop(held);
    drop(first.await.unwrap());
    drop(second.await.unwrap());
    assert_eq!(pool.queued(), 0);

    // A rejected competitor gets a temporary claim on the next free
    // place. Its claim must expire along with the original wait budget.
    let held = pool.acquire(OPUS, 0., &[]).await.unwrap();
    let (a1, a2) = (route("svc_a"), route("svc_a"));
    let mut first = Box::pin(routed(&pool, &accounts, OPUS, &a1));
    let mut second = Box::pin(routed(&pool, &accounts, OPUS, &a2));
    tokio::select! {
        biased;
        _ = &mut first => panic!("service rejected without competition"),
        _ = &mut second => panic!("service rejected without competition"),
        () = tokio::task::yield_now() => {}
    }
    assert_eq!(
        routed(&pool, &accounts, OPUS, &route("svc_b")).await.err(),
        Some(PoolError::QueueFull)
    );
    cfg.pool.untagged.as_mut().unwrap().claude.queue.wait_ms = 0;
    pool.apply_policy(&cfg);
    cfg.pool.untagged.as_mut().unwrap().claude.queue.wait_ms = 1_500;
    pool.apply_policy(&cfg);
    assert_eq!(pool.queued(), 0);
    let (a3, a4) = (route("svc_a"), route("svc_a"));
    let mut third = Box::pin(routed(&pool, &accounts, OPUS, &a3));
    let mut fourth = Box::pin(routed(&pool, &accounts, OPUS, &a4));
    tokio::select! {
        biased;
        _ = &mut third => panic!("expired claim took capacity"),
        _ = &mut fourth => panic!("expired claim took capacity"),
        () = tokio::task::yield_now() => {}
    }
    assert_eq!(pool.queued(), 2);
    drop(held);
    drop(third.await.unwrap());
    drop(fourth.await.unwrap());
    assert_eq!(pool.queued(), 0);
}

#[tokio::test]
async fn a_saturated_managed_queue_does_not_consume_the_tagged_queue() {
    let mut cfg = fixed(1, 1);
    cfg.pool.untagged.as_mut().unwrap().claude.queue.capacity = 1;
    cfg.pool.max_concurrent_per_account = 1;
    cfg.pool.max_queue_size = 1;
    cfg.pool.queue_full_wait_ms = 0;
    let (pool, mut accounts) = seeded(&cfg, 4, 0).await;
    let mut manual = account("manual");
    manual.tags.push("manual".into());
    let manual_ids = [manual.id.clone()];
    let managed_ids = accounts.iter().map(|a| a.id.clone()).collect::<Vec<_>>();
    accounts.push(manual);
    pool.replace_accounts(accounts).await;
    let managed = pool.acquire(OPUS, 0., &managed_ids).await.unwrap();
    let manual = pool.acquire("", 0., &manual_ids).await.unwrap();
    assert!(!manual.protected());
    let mut old = Box::pin(pool.acquire(OPUS, 0., &managed_ids));
    let mut new = Box::pin(pool.acquire("", 0., &manual_ids));
    tokio::select! {
        biased;
        _ = &mut old => panic!("managed waiter rejected"),
        _ = &mut new => panic!("tagged waiter rejected"),
        () = tokio::task::yield_now() => {}
    }
    assert_eq!(pool.queued(), 2);
    drop(manual);
    drop(new.await.unwrap());
    assert_eq!(pool.queued(), 1);
    drop(managed);
    drop(old.await.unwrap());
    assert_eq!(pool.queued(), 0);
}

#[tokio::test]
async fn zero_capacity_preserves_registered_waiters_but_admits_no_new_waits() {
    let mut cfg = fixed(1, 1);
    let (pool, _) = seeded(&cfg, 4, 0).await;
    let first = pool.acquire(OPUS, 0., &[]).await.unwrap();
    first.commit().unwrap();
    let pending = {
        let pool = pool.clone();
        tokio::spawn(async move { pool.acquire(OPUS, 0., &[]).await })
    };
    wait_for_queue(&pool, 1).await;
    cfg.pool.untagged.as_mut().unwrap().claude.queue.capacity = 0;
    pool.apply_policy(&cfg);
    let newcomer = timeout(Duration::from_millis(400), pool.acquire(OPUS, 0., &[]))
        .await
        .expect("a new request must not wait");
    assert!(matches!(newcomer, Err(PoolError::QueueFull)));
    assert_eq!(pool.queued(), 1);
    assert_eq!(first.state.active(), 1);
    drop(first);
    let next = timeout(Duration::from_millis(400), pending)
        .await
        .expect("old waiter must get the released slot")
        .unwrap()
        .unwrap();
    assert_eq!(pool.queued(), 0);
    next.commit().unwrap();
    next.finish(LeaseOutcome::Success);
    assert!(pool.acquire(OPUS, 0., &[]).await.is_ok());
}

#[tokio::test]
async fn zero_wait_expires_registered_waiters_and_never_interrupts_a_running_send() {
    let mut cfg = fixed(1, 1);
    let (pool, _) = seeded(&cfg, 4, 0).await;
    let first = pool.acquire(OPUS, 0., &[]).await.unwrap();
    first.commit().unwrap();
    let pending = {
        let pool = pool.clone();
        tokio::spawn(async move { pool.acquire(OPUS, 0., &[]).await })
    };
    wait_for_queue(&pool, 1).await;
    cfg.pool.untagged.as_mut().unwrap().claude.queue.wait_ms = 0;
    pool.apply_policy(&cfg);
    let decision = timeout(Duration::from_millis(400), pending)
        .await
        .expect("waiting after the deadline")
        .unwrap();
    assert_eq!(decision.err(), Some(PoolError::QueueTimeout));
    assert_eq!(pool.queued(), 0);
    assert_eq!(first.state.active(), 1);
    first.finish(LeaseOutcome::Success);
}

#[tokio::test]
async fn local_wait_after_returning_a_slot_observes_even_a_transient_shorter_budget() {
    let mut cfg = fixed(1, 1);
    cfg.pool.untagged.as_mut().unwrap().claude.queue.wait_ms = 5_000;
    let (pool, _) = seeded(&cfg, 4, 0).await;
    let lease = pool.acquire(OPUS, 0., &[]).await.unwrap();
    let root = lease.route().root.clone();
    // Token refresh and retry backoff release the physical account first.
    lease.finish(LeaseOutcome::Local);
    drop(lease);
    let wait = root.run_wait(std::future::pending::<()>());
    tokio::pin!(wait);
    tokio::select! {
        biased;
        result = &mut wait => panic!("unexpected early wake: {result:?}"),
        () = tokio::task::yield_now() => {}
    }
    assert!(lock(&pool.scheduler.live).attempts.is_empty());
    assert_eq!(pool.queued(), 0);
    cfg.pool.untagged.as_mut().unwrap().claude.queue.wait_ms = 50;
    pool.apply_policy(&cfg);
    cfg.pool.untagged.as_mut().unwrap().claude.queue.wait_ms = 5_000;
    pool.apply_policy(&cfg);
    assert_eq!(
        timeout(Duration::from_millis(600), wait)
            .await
            .expect("the released lease must not detach the local wait budget"),
        Err(PoolError::QueueTimeout)
    );
    assert!(root.expired());
    let next = pool.acquire(OPUS, 0., &[]).await.unwrap();
    assert!(next.route().root.remaining().unwrap() > Duration::from_secs(4));
}

#[tokio::test]
async fn shortening_the_policy_cannot_renew_the_budget_of_a_detached_stream_waiter() {
    let mut cfg = fixed(1, 1);
    let (pool, _) = seeded(&cfg, 4, 0).await;
    let lease = pool.acquire(OPUS, 0., &[]).await.unwrap();
    let ticket = lease.wait_for_stream().unwrap();
    lease.finish(LeaseOutcome::Local);
    cfg.pool.untagged.as_mut().unwrap().claude.queue.wait_ms = 100;
    pool.apply_policy(&cfg);
    cfg.pool.untagged.as_mut().unwrap().claude.queue.wait_ms = 5_000;
    pool.apply_policy(&cfg);
    assert!(lease.route().root.remaining().unwrap() <= Duration::from_millis(100));
    drop(ticket);
    assert_eq!(pool.queued(), 0);
}

#[tokio::test]
async fn auto_shares_claude_slots_but_must_be_listed_and_cannot_use_a_gpt_only_account() {
    let mut cfg = fixed(1, 1);
    cfg.pool.untagged.as_mut().unwrap().claude.queue.capacity = 0;
    let accounts = [account("a"), account("b"), account("gpt")];
    let pool = AccountPool::new(accounts.to_vec(), cfg.pool.clone());
    let now = scheduling_time_ms();
    for a in &accounts[..2] {
        sample(&pool, a, &["auto", OPUS, GPT], now - 400);
    }
    sample(&pool, &accounts[2], &[GPT], now - 400);
    pool.reconcile_schedule().await;

    let auto = pool.acquire("auto", 0., &[]).await.unwrap();
    assert_eq!(auto.group(), Some(AccountGroup::Claude));
    assert_eq!(auto.model(), "auto");
    auto.commit().unwrap();
    assert!(pool.acquire(OPUS, 0., &[]).await.is_err());
    let gpt = pool.acquire(GPT, 0., &[]).await.unwrap();
    assert_eq!(gpt.account_id(), "gpt");
    auto.finish(LeaseOutcome::Success);
    let claude = pool.acquire(OPUS, 0., &[]).await.unwrap();
    assert_eq!(claude.account_id(), auto.account_id());
    assert!(pool.acquire("AUTO", 0., &[]).await.is_err());
    drop(claude);

    // A named model cannot stand in for the upstream's auto router.
    for a in &accounts[..2] {
        sample(&pool, a, &[OPUS, GPT], now - 300);
    }
    pool.reconcile_schedule().await;
    assert!(pool.acquire("auto", 0., &[]).await.is_err());
    assert!(pool.acquire(OPUS, 0., &[]).await.is_ok());
    for a in &accounts[..2] {
        sample(&pool, a, &["auto", GPT], now - 200);
    }
    pool.reconcile_schedule().await;
    let preview = pool
        .preview_route("auto", &all_ids(&accounts), &RouteRequest::default())
        .await;
    assert_eq!(preview.group, Some(AccountGroup::Claude));
    assert!(!preview.visible && !preview.transferred);
    assert!(pool.acquire("auto", 0., &[]).await.is_err());
    let snapshot = pool.schedule_snapshot("auto").unwrap();
    assert_eq!(snapshot["non_claude_accounts"], 1);
    assert_eq!(snapshot["unknown_accounts"], 2);
    assert!(snapshot["metrics"]["by_route"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| { row["labels"]["model"] != "auto" || row["labels"]["group"] == "claude" }));
}

#[tokio::test]
async fn losing_auto_with_claude_revokes_an_unsent_reservation_without_substituting_gpt() {
    let mut cfg = fixed(1, 2);
    cfg.pool.untagged.as_mut().unwrap().claude.queue.capacity = 0;
    let accounts = [account("a"), account("b"), account("gpt")];
    let pool = AccountPool::new(accounts.to_vec(), cfg.pool.clone());
    let now = scheduling_time_ms();
    for a in &accounts[..2] {
        sample(&pool, a, &["auto", OPUS, GPT], now - 30_000);
    }
    sample(&pool, &accounts[2], &[GPT], now - 30_000);
    pool.reconcile_schedule().await;
    let reserved = pool.acquire("auto", 0., &[]).await.unwrap();
    for a in &accounts[..2] {
        sample(&pool, a, &[GPT], now - 25_000);
    }
    pool.reconcile_schedule().await;
    assert!(reserved.commit().is_err());
    drop(reserved);
    assert_eq!(
        pool.schedule_snapshot("auto").unwrap()["pending_accounts"],
        2
    );
    for model in [OPUS, "auto"] {
        assert!(pool.acquire(model, 0., &[]).await.is_err());
    }
    assert_eq!(
        pool.acquire(GPT, 0., &[]).await.unwrap().account_id(),
        "gpt"
    );
    for a in &accounts[..2] {
        sample(&pool, a, &[GPT], now - 50);
    }
    pool.reconcile_schedule().await;
    let view = pool.schedule_snapshot("auto").unwrap();
    assert_eq!(view["pending_accounts"], 0);
    assert_eq!(view["non_claude_accounts"], 3);
    let incidents = view["rotation"]["incidents"].as_array().unwrap();
    for id in [OPUS, "auto"] {
        assert!(
            incidents
                .iter()
                .any(|incident| incident["model"] == id && incident["last_loss_ms"].is_number()),
            "{incidents:?}"
        );
    }
    // Fewer ready seats can freeze optional capacity for all siblings.
    // Only a real removal should create loss history and recovery trials.
    for incident in incidents.iter().filter(|incident| incident["model"] == GPT) {
        assert!(incident["last_loss_ms"].is_null(), "{incident:?}");
        assert_eq!(incident["continuous"], false);
        assert_eq!(incident["recovering"], 0);
    }
    assert!(pool.acquire("auto", 0., &[]).await.is_err());
    assert_eq!(pool.queued(), 0);
}

#[tokio::test]
async fn a_fresh_timestamp_does_not_establish_catalog_trust_for_unknown_models_or_duplicate_owners()
{
    let a = account("a");
    let pool = AccountPool::new(vec![a.clone()], fixed(1, 1).pool);
    let now = scheduling_time_ms();
    sample(&pool, &a, &["auto"], now - 30_000);
    let state = pool.schedule_health().unwrap();
    assert!(!state.ready);
    assert_eq!(state.unverified, 1);
    sample(&pool, &a, &[GPT], now - 25_000);
    assert_eq!(
        pool.schedule_snapshot("auto").unwrap()["pending_accounts"],
        1
    );
    sample(&pool, &a, &[GPT], now - 10);
    assert_eq!(
        pool.schedule_snapshot("auto").unwrap()["non_claude_accounts"],
        1
    );
    assert!(pool.schedule_health().unwrap().ready);
    let mut alias = a.clone();
    alias.id = "b".into();
    pool.replace_accounts(vec![a, alias]).await;
    let state = pool.schedule_health().unwrap();
    assert!(!state.ready);
    assert_eq!(state.unverified, 2);
}

#[tokio::test]
async fn feedback_during_an_account_write_preserves_throttling_only_for_the_same_grant() {
    for replaced in [false, true] {
        let mut cfg = fixed(1, 2);
        cfg.pool.untagged.as_mut().unwrap().claude.queue.capacity = 0;
        let (pool, accounts) = seeded(&cfg, 4, 0).await;
        let call = pool.acquire(OPUS, 0., &[]).await.unwrap();
        call.commit().unwrap();
        let id = call.account_id();
        let row = accounts.iter().find(|a| a.id == id).unwrap();
        let state = pool.get(&id).await.unwrap();
        let mut write = state.account.write().await;
        call.finish(LeaseOutcome::Capacity {
            retry_after_ms: 60_000,
        });
        if replaced {
            write.credentials.access_token.push_str("-renewed");
        }
        drop(write);
        let next = pool.acquire(OPUS, 0., std::slice::from_ref(&id)).await;
        assert_eq!(
            next.is_ok(),
            replaced,
            "a parallel credit write must not erase a real 429"
        );
        drop(next);
        assert_eq!(state.active(), 0);
        let live = lock(&pool.scheduler.live);
        assert!(live.attempts.is_empty());
        assert_eq!(
            live.persistent.cooldown.contains_key(&identity_key(row)),
            !replaced
        );
    }
}

#[tokio::test]
async fn version_resolution_uses_only_the_scoped_catalog_and_pins_one_version() {
    let request = "claude-opus-5.6";
    let lower = "claude-opus-5.5";
    for scheduled in [false, true] {
        let mut config = fixed(3, 1);
        if !scheduled {
            config.pool.untagged = None;
        }
        let accounts = [account("a"), account("b"), account("c")];
        let pool = AccountPool::new(accounts.to_vec(), config.pool);
        for (account, model) in accounts.iter().zip([OPUS, lower, request]) {
            let state = pool.get(&account.id).await.unwrap();
            if scheduled {
                sample(&pool, account, &[model], scheduling_time_ms() - 10);
                // An unverified account cache must never win over scheduling evidence.
                state.set_supported_models([request.into()]).await;
            } else {
                state.set_supported_models([model.into()]).await;
            }
        }
        pool.reconcile_schedule().await;
        assert_eq!(
            pool.resolve_kiro_model(request, &all_ids(&accounts), scheduled)
                .as_deref(),
            Some(request)
        );
        let scope = &accounts[..2];
        let primary = pool
            .resolve_kiro_model(request, &all_ids(scope), scheduled)
            .unwrap();
        assert_eq!(primary, lower);
        let route = RouteRequest {
            source: request.into(),
            resolved_primary: Some(primary.clone()),
            ..Default::default()
        };
        // The only 5.5 account may be off duty. A 5-only account
        // cannot count toward its capacity even then.
        let (view, scores) = pool.explain_route(&primary, &all_ids(scope), &route).await;
        assert!(view.visible && view.model == lower, "{view:?}");
        assert_eq!(
            scores.iter().find(|s| s.account_id == "a").unwrap().reason,
            "model_unavailable"
        );
        if !scheduled {
            let lease = routed(&pool, scope, &primary, &route).await.unwrap();
            assert_eq!(lease.account_id(), "b");
            assert_eq!(lease.model(), lower);
        }
    }
}

#[tokio::test]
async fn exact_model_is_enforced_for_tagged_and_mixed_scopes_through_commit() {
    for mixed in [false, true] {
        let mut tagged = account("tagged");
        tagged.tags.push("pinned".into());
        let mut accounts = vec![tagged];
        if mixed {
            accounts.push(account("managed"));
        }
        let pool = AccountPool::new(accounts.clone(), fixed(1, 1).pool);
        if mixed {
            sample(&pool, &accounts[1], &[GPT], scheduling_time_ms() - 10);
        }
        let state = pool.get("tagged").await.unwrap();
        let other = "claude-sonnet-4.6";
        state.set_supported_models([other.to_owned()]).await;
        let strict = RouteRequest {
            source: SONNET.to_owned(),
            exact_model: true,
            ..Default::default()
        };
        assert!(
            routed(&pool, &accounts, SONNET, &strict).await.is_err(),
            "accepted sibling version in mixed={mixed}"
        );
        assert!(routed(&pool, &accounts, SONNET, &RouteRequest::default())
            .await
            .is_ok());
        state.set_supported_models([SONNET.to_owned()]).await;
        let lease = routed(&pool, &accounts, SONNET, &strict).await.unwrap();
        assert_eq!(lease.model(), SONNET);
        state.set_supported_models([other.to_owned()]).await;
        let result = if lease.protected() {
            lease.commit()
        } else {
            pool.commit_legacy(&lease, &accounts[0])
        };
        assert!(
            matches!(result, Err(PoolError::RouteChanged)),
            "model changed while waiting, mixed={mixed}"
        );
    }
}

#[tokio::test]
async fn a_shorter_wait_interrupts_a_blocked_checkpoint_without_starting_a_send() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = fixed(1, 1);
    cfg.pool.untagged.as_mut().unwrap().claude.queue.wait_ms = 5000;
    let accounts = vec![account("a"), account("b")];
    let pool = AccountPool::new_persistent(accounts.clone(), &cfg, dir.path()).unwrap();
    for a in &accounts {
        sample(&pool, a, &[OPUS], scheduling_time_ms() - 5);
    }
    pool.reconcile_schedule().await;
    let writer = pool.scheduler.writer.lock().await;
    let acquire = pool.acquire(OPUS, 0., &[]);
    tokio::pin!(acquire);
    tokio::select! {
        biased;
        res = &mut acquire => panic!("unexpected early result: {:?}",res.err()),
        () = tokio::task::yield_now() => {}
    }
    assert_eq!(lock(&pool.scheduler.live).attempts.len(), 1);
    cfg.pool.untagged.as_mut().unwrap().claude.queue.wait_ms = 50;
    pool.apply_policy(&cfg);
    cfg.pool.untagged.as_mut().unwrap().claude.queue.wait_ms = 5000;
    pool.apply_policy(&cfg);
    let result = timeout(Duration::from_millis(600), acquire)
        .await
        .expect("still sleeping on the old write deadline");
    assert!(matches!(result, Err(PoolError::QueueTimeout)));
    assert!(lock(&pool.scheduler.live).attempts.is_empty());
    drop(writer);
    let first = pool.acquire(OPUS, 0., &[]).await.unwrap();
    first.commit().unwrap();
    first.finish(LeaseOutcome::Success);
}

#[tokio::test]
async fn legacy_rules_with_reused_display_names_bind_the_matching_rule_only() {
    use crosslane_core::config::ModelMappingRule;
    let mut cfg = fixed(1, 2);
    let alias = |source: &str| ModelMappingRule {
        name: "same".into(),
        kind: "alias".into(),
        source_models: vec![source.into()],
        target_models: vec![GPT.into()],
        ..Default::default()
    };
    cfg.model_mapping = vec![alias("first"), alias("second")];
    let (pool, accounts) = seeded(&cfg, 4, 1).await;
    let request = |name: &str| RouteRequest {
        source: name.into(),
        legacy_mapping: Some("same".into()),
        ..Default::default()
    };
    let first = routed(&pool, &accounts, GPT, &request("first"))
        .await
        .unwrap();
    let second = routed(&pool, &accounts, GPT, &request("second"))
        .await
        .unwrap();
    cfg.model_mapping[0].target_models = vec!["glm-5".into()];
    pool.apply_policy(&cfg);
    assert_eq!(first.commit(), Err(PoolError::RouteChanged));
    second.commit().unwrap();
    second.finish(LeaseOutcome::Success);
}
