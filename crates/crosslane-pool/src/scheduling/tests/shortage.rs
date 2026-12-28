use super::*;

fn automatic() -> Config {
    let mut cfg = Config::default();
    cfg.pool.untagged = Some(UntaggedConfig {
        mode: UntaggedMode::Enforce,
        rotation: crate::rotation::strict_rotation(),
        ..Default::default()
    });
    cfg
}

#[tokio::test]
async fn depleted_seats_are_released_at_once_without_spending_replacements_on_short_shifts() {
    let cfg = automatic();
    let (pool, mut accounts) = seeded(&cfg, 120, 0).await;
    let mut running = Vec::new();
    for _ in 0..4 {
        let lease = pool.acquire(OPUS, 0., &[]).await.unwrap();
        lease.commit().unwrap();
        running.push(lease);
    }
    for (i, old) in accounts.iter_mut().enumerate() {
        if i % 2 == 0 {
            old.credit_exhausted = true;
        } else {
            old.usage = Some(crosslane_core::account::Usage {
                current: 1997.,
                limit: 2000.,
                overage_cap: None,
                percent_used: 99.85,
                next_reset_date: None,
                updated_at: 0,
            });
        }
    }
    let new: Vec<_> = (120..140).map(|i| account(&format!("a{i}"))).collect();
    accounts.extend(new.clone());
    pool.replace_accounts(accounts).await;
    let now = scheduling_time_ms();
    for a in &new {
        sample(&pool, a, &[OPUS, SONNET, GPT], now - 1);
    }
    pool.reconcile_schedule().await;
    let snapshot = pool.schedule_snapshot(OPUS).unwrap();
    let report = &snapshot["rotation"];
    assert_eq!(report["inventory"], 20);
    assert_eq!(report["available"], 9);
    assert_eq!(report["on_duty"], 9);
    assert_eq!(report["sent"], 4);
    assert_ne!(report["draining"], 0);
    let next = pool.acquire(OPUS, 0., &[]).await.unwrap();
    assert!(all_ids(&new).contains(&next.account_id()));
    next.commit().unwrap();
    next.finish(LeaseOutcome::Success);
    for lease in running {
        lease.finish(LeaseOutcome::Success);
    }
}

fn overflow() -> Config {
    use crosslane_core::config::{FailoverWhen, PartialMode, PartialTrigger};
    let mut cfg = failover_config(3);
    let c = &mut cfg.pool.untagged.as_mut().unwrap().claude;
    c.queue.capacity = 0;
    let rule = &mut c.failover[0];
    rule.when = FailoverWhen::Never;
    rule.allow_empty_start = false;
    rule.partial.mode = PartialMode::Overflow;
    rule.partial.triggers = vec![PartialTrigger::CapacityShortage];
    rule.partial.allow_zero_on_duty = true;
    cfg
}

#[tokio::test]
async fn a_singleton_can_only_use_authorized_overflow_at_the_final_cutoff() {
    let mut cfg = overflow();
    let p = cfg.pool.untagged.as_mut().unwrap();
    p.rotation.shortage_policy = crosslane_core::config::ShortagePolicy::Adaptive;
    p.rotation.prefer_continuity = true;
    p.rotation.allow_shift_extension = true;
    let (pool, accounts) = seeded(&cfg, 1, 1).await;
    let key = identity_key(&accounts[0]);
    lock(&pool.scheduler.live)
        .persistent
        .rotation
        .end_shift_for_test(&key, scheduling_time_ms());
    pool.reconcile_schedule().await;
    assert_eq!(
        pool.schedule_snapshot(OPUS).unwrap()["rotation"]["extended"],
        1
    );
    let old = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(!old.transferred());
    old.commit().unwrap();
    let pending = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(!pending.transferred());
    lock(&pool.scheduler.live)
        .persistent
        .rotation
        .end_shift_for_test(&key, scheduling_time_ms());
    pool.reconcile_schedule().await;
    assert!(pending.commit().is_err());
    drop(pending);
    let strict = RouteRequest {
        class: String::new(),
        ..transfer(OPUS)
    };
    assert!(routed(&pool, &accounts, OPUS, &strict).await.is_err());
    let first = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(first.transferred());
    first.commit().unwrap();
    first.finish(LeaseOutcome::Success);
    old.finish(LeaseOutcome::Success);
    assert_eq!(
        pool.schedule_snapshot(OPUS).unwrap()["rotation"]["resting"],
        1
    );
    let second = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(second.transferred());
    second.commit().unwrap();
    second.finish(LeaseOutcome::Shared {
        retry_after_ms: 60_000,
    });
    let result = timeout(
        Duration::from_secs(1),
        routed(&pool, &accounts, OPUS, &transfer(OPUS)),
    )
    .await
    .unwrap();
    assert!(result.is_err());
    assert_eq!(pool.queued(), 0);
    let live = lock(&pool.scheduler.live);
    assert!(live.attempts.is_empty());
    assert_eq!(live.rotation().report().extended, 0);
}

#[tokio::test]
async fn shortage_uses_verified_source_even_if_quota_is_gone_and_new_account_is_pending() {
    let cfg = overflow();
    let (pool, mut accounts) = seeded(&cfg, 2, 1).await;
    for a in &mut accounts[..2] {
        a.credit_exhausted = true;
    }
    pool.replace_accounts(accounts.clone()).await;
    pool.reconcile_schedule().await;
    let strict = RouteRequest {
        class: String::new(),
        ..transfer(OPUS)
    };
    assert!(routed(&pool, &accounts, OPUS, &strict).await.is_err());
    let first = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert_eq!(first.transfer_reason(), Some("capacity_shortage"));
    first.commit().unwrap();
    assert_eq!(first.account_id(), accounts[2].id);
    accounts.push(account("pending"));
    pool.replace_accounts(accounts.clone()).await;
    pool.reconcile_schedule().await;
    let second = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert_eq!(second.transfer_reason(), Some("capacity_shortage"));
    second.commit().unwrap();
    first.finish(LeaseOutcome::Success);
    second.finish(LeaseOutcome::Success);
    // The new account cannot supply an unavailable source model.
    sample(&pool, &accounts[3], &[SONNET], scheduling_time_ms() - 1);
    pool.reconcile_schedule().await;
    let mut cfg = cfg;
    cfg.pool.untagged.as_mut().unwrap().claude.failover[0]
        .partial
        .allow_zero_on_duty = false;
    pool.apply_policy(&cfg);
    assert!(routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .is_err());
}

#[tokio::test]
async fn a_banned_account_cannot_authorize_a_transfer_via_an_old_credit_flag() {
    let cfg = overflow();
    let (pool, mut accounts) = seeded(&cfg, 1, 1).await;
    accounts[0].credit_exhausted = true;
    pool.replace_accounts(accounts.clone()).await;
    pool.reconcile_schedule().await;
    let grant = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(grant.transferred());
    pool.mark_banned(&accounts[0].id).await;
    assert!(grant.commit().is_err());
    drop(grant);
    assert!(routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .is_err());
}

#[tokio::test]
async fn shortage_fills_only_the_gap_and_revalidates_recovery_before_commit() {
    let cfg = overflow();
    let (pool, accounts) = seeded(&cfg, 2, 1).await;
    let mut native = Vec::new();
    for _ in 0..2 {
        let l = routed(&pool, &accounts, OPUS, &transfer(OPUS))
            .await
            .unwrap();
        assert!(!l.transferred());
        l.commit().unwrap();
        native.push(l);
    }
    let moved = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(moved.transferred());
    native.pop().unwrap().finish(LeaseOutcome::Success);
    assert!(moved.commit().is_err());
    drop(moved);
    let next = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(!next.transferred());
    next.commit().unwrap();
    next.finish(LeaseOutcome::Success);
    native.pop().unwrap().finish(LeaseOutcome::Success);
}

#[tokio::test]
async fn shortage_needs_source_model_and_target_inside_the_same_authorized_scope() {
    use crosslane_core::config::{SchedulingScope, ServiceAccountTags};
    let mut cfg = overflow();
    cfg.pool.untagged.as_mut().unwrap().scope = SchedulingScope::All;
    cfg.proxy_service[0].account_tag = Some(ServiceAccountTags::One("a".into()));
    let mut accounts = vec![
        account("source"),
        account("restricted"),
        account("target"),
        account("other"),
    ];
    for (i, a) in accounts.iter_mut().enumerate() {
        a.tags = vec![if i == 0 || i == 2 { "a" } else { "b" }.into()];
        a.credit_exhausted = i < 2;
    }
    let pool = AccountPool::new(accounts.clone(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    let now = scheduling_time_ms();
    for (a, models) in accounts.iter().zip([[OPUS], [SONNET], [GPT], [GPT]]) {
        sample(&pool, a, &models, now - 5);
    }
    pool.reconcile_schedule().await;
    assert!(routed(&pool, &accounts, SONNET, &transfer(SONNET))
        .await
        .is_err());
    assert!(routed(&pool, &accounts[2..], OPUS, &transfer(OPUS))
        .await
        .is_err());
    let l = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert_eq!(l.account_id(), "target");
    accounts[2].tags = vec!["b".into()];
    pool.replace_accounts(accounts.clone()).await;
    assert!(l.commit().is_err());
    drop(l);
    assert!(routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .is_err());
}

#[tokio::test]
async fn concurrent_fifty_way_wave_after_bulk_depletion_obeys_ordinary_and_transfer_budgets() {
    use crosslane_core::config::{ClaudeConfig, ShortagePolicy};
    for (cap, expected) in [(50, 18), (5, 5)] {
        let mut cfg = overflow();
        let p = cfg.pool.untagged.as_mut().unwrap();
        p.rotation.shortage_policy = ShortagePolicy::Adaptive;
        p.transfer_target[0].max_inflight = cap;
        p.transfer_target[0].start_burst = 50;
        p.claude = ClaudeConfig {
            failover: std::mem::take(&mut p.claude.failover),
            ..Default::default()
        };
        p.claude.queue.capacity = 0;
        cfg.validate().unwrap();
        let (pool, mut accounts) = seeded(&cfg, 120, 2).await;
        for a in &mut accounts[..120] {
            a.credit_exhausted = true;
        }
        let new: Vec<_> = (0..20).map(|i| account(&format!("new{i}"))).collect();
        accounts.extend(new.clone());
        pool.replace_accounts(accounts.clone()).await;
        let now = scheduling_time_ms();
        for a in &new {
            sample(&pool, a, &[OPUS], now - 1);
        }
        pool.reconcile_schedule().await;
        let mut jobs = tokio::task::JoinSet::new();
        for _ in 0..50 {
            let pool = pool.clone();
            let accounts = accounts.clone();
            jobs.spawn(async move {
                let lease = routed(&pool, &accounts, OPUS, &transfer(OPUS)).await?;
                lease.commit()?;
                Ok::<_, PoolError>(lease)
            });
        }
        let mut primary = HashMap::new();
        let mut moved = 0;
        let mut denied = 0;
        let mut held = Vec::new();
        while let Some(job) = jobs.join_next().await {
            match job.unwrap() {
                Ok(lease) => {
                    if lease.transferred() {
                        assert_eq!(lease.model(), GPT);
                        moved += 1;
                    } else {
                        assert!(lease.account_id().starts_with("new"));
                        *primary.entry(lease.account_id()).or_insert(0) += 1;
                    }
                    held.push(lease);
                }
                Err(PoolError::QueueFull | PoolError::Unavailable(_)) => denied += 1,
                Err(e) => panic!("unexpected {e:?}"),
            }
        }
        assert_eq!(primary.len(), 16);
        assert!(primary.values().all(|n| *n == 2));
        assert_eq!(moved, expected);
        assert_eq!(denied, 18 - expected);
        for lease in held {
            lease.finish(LeaseOutcome::Success);
        }
        assert_eq!(
            pool.schedule_snapshot(OPUS).unwrap()["managed_inflight"]["total"],
            0
        );
    }
}

#[tokio::test]
async fn two_transfer_failures_during_replenishment_keep_new_calls_on_verified_claude() {
    use crosslane_core::config::{ShortagePolicy, SizeMode};
    let mut cfg = overflow();
    let p = cfg.pool.untagged.as_mut().unwrap();
    p.rotation.shortage_policy = ShortagePolicy::Adaptive;
    p.claude.size_mode = SizeMode::Auto;
    p.claude.fixed_size = None;
    cfg.validate().unwrap();
    let (pool, mut accounts) = seeded(&cfg, 20, 2).await;
    // Exhaust the on-duty identities in two waves, leaving four standbys.
    let original: Vec<_> = {
        let live = lock(&pool.scheduler.live);
        accounts
            .iter()
            .enumerate()
            .filter_map(|(i, a)| {
                (live.rotation().view(&identity_key(a), OPUS).ordinary > 0).then_some(i)
            })
            .collect()
    };
    assert_eq!(original.len(), 16);
    for wave in original.chunks(8) {
        for &i in wave {
            accounts[i].credit_exhausted = true;
        }
        pool.replace_accounts(accounts.clone()).await;
        pool.reconcile_schedule().await;
    }
    let mut held = Vec::new();
    for _ in 0..6 {
        let lease = routed(&pool, &accounts, OPUS, &transfer(OPUS))
            .await
            .unwrap();
        assert!(!lease.transferred());
        lease.commit().unwrap();
        held.push(lease);
    }
    let first = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(first.transferred());
    first.commit().unwrap();
    first.finish(LeaseOutcome::TransferFailure {
        retry_after_ms: 60_000,
    });
    let trial = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(trial.transferred());
    assert_ne!(first.account_id(), trial.account_id());
    trial.commit().unwrap();
    assert!(routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .is_err());
    trial.finish(LeaseOutcome::TransferFailure {
        retry_after_ms: 60_000,
    });
    let mut load = HashMap::new();
    for lease in &held {
        *load.entry(lease.account_id()).or_insert(0) += 1;
    }
    for wave in original.chunks(4) {
        for &i in wave {
            accounts[i].credit_exhausted = false;
        }
        pool.replace_accounts(accounts.clone()).await;
        pool.reconcile_schedule().await;
        let state = pool.schedule_health().unwrap();
        assert!(state.failover.targets[0].retry_at_ms.is_some());
        // Credits recovering is not permission to skip an earned rest.
        for _ in 0..8 {
            match routed(&pool, &accounts, OPUS, &transfer(OPUS)).await {
                Ok(lease) => {
                    assert!(!lease.transferred());
                    lease.commit().unwrap();
                    *load.entry(lease.account_id()).or_insert(0) += 1;
                    held.push(lease);
                }
                Err(PoolError::QueueFull | PoolError::Unavailable(_)) => break,
                Err(e) => panic!("unexpected {e:?}"),
            }
        }
        assert!(load.values().all(|&n| n <= 2));
        assert!(original
            .iter()
            .all(|&i| !load.contains_key(&accounts[i].id)));
    }
    assert_eq!(held.len(), 8);
    for lease in held {
        lease.finish(LeaseOutcome::Success);
    }
    assert!(lock(&pool.scheduler.live).attempts.is_empty());
    assert_eq!(pool.queued(), 0);
}

#[tokio::test]
async fn busy_last_claude_and_paused_gpt_share_one_bounded_wait_budget() {
    let mut cfg = overflow();
    let p = cfg.pool.untagged.as_mut().unwrap();
    p.rotation.shortage_policy = crosslane_core::config::ShortagePolicy::Adaptive;
    p.claude.queue.capacity = 3;
    p.claude.queue.wait_ms = 200;
    p.claude.queue.review_after_ms = 20;
    cfg.validate().unwrap();
    let (pool, accounts) = seeded(&cfg, 1, 1).await;
    let mut held = vec![];
    for _ in 0..2 {
        let l = routed(&pool, &accounts, OPUS, &transfer(OPUS))
            .await
            .unwrap();
        assert!(!l.transferred());
        l.commit().unwrap();
        held.push(l);
    }
    let gpt = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(gpt.transferred());
    gpt.commit().unwrap();
    gpt.finish(LeaseOutcome::Shared {
        retry_after_ms: 60_000,
    });
    let req = transfer(OPUS);
    let result = timeout(Duration::from_secs(2), routed(&pool, &accounts, OPUS, &req))
        .await
        .unwrap();
    assert!(matches!(result, Err(PoolError::QueueTimeout)));
    assert!(req.root.expired());
    assert_eq!(pool.queued(), 0);
    assert_eq!(lock(&pool.scheduler.live).attempts.len(), 2);
    for l in held {
        l.finish(LeaseOutcome::Success);
    }
    assert!(matches!(
        routed(&pool, &accounts, OPUS, &req).await,
        Err(PoolError::QueueTimeout)
    ));
    let fresh = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(!fresh.transferred());
}

#[tokio::test]
async fn simultaneous_outage_drains_the_queue_and_does_not_replay_or_block_native_gpt() {
    let mut cfg = overflow();
    let p = cfg.pool.untagged.as_mut().unwrap();
    p.rotation.shortage_policy = crosslane_core::config::ShortagePolicy::Adaptive;
    p.transfer_target[0].max_inflight = 1;
    p.claude.queue.capacity = 6;
    p.claude.queue.wait_ms = 5_000;
    cfg.validate().unwrap();
    let (pool, mut accounts) = seeded(&cfg, 2, 1).await;
    for a in &mut accounts[..2] {
        a.credit_exhausted = true;
    }
    pool.replace_accounts(accounts.clone()).await;
    pool.reconcile_schedule().await;
    let original = transfer(OPUS);
    let first = routed(&pool, &accounts, OPUS, &original).await.unwrap();
    first.commit().unwrap();
    let mut waiting = tokio::task::JoinSet::new();
    for _ in 0..6 {
        let (pool, accounts) = (pool.clone(), accounts.clone());
        waiting.spawn(async move { routed(&pool, &accounts, OPUS, &transfer(OPUS)).await });
    }
    wait_for_queue(&pool, 6).await;
    assert!(matches!(
        routed(&pool, &accounts, OPUS, &transfer(OPUS)).await,
        Err(PoolError::QueueFull)
    ));
    first.finish(LeaseOutcome::TransferFailure {
        retry_after_ms: 60_000,
    });
    timeout(Duration::from_secs(1), async {
        while let Some(result) = waiting.join_next().await {
            assert!(matches!(result.unwrap(), Err(PoolError::Unavailable(_))));
        }
    })
    .await
    .expect("no compatible slot can open before the queue deadline");
    assert_eq!(pool.queued(), 0);
    assert!(routed(&pool, &accounts, OPUS, &original).await.is_err());
    assert!(pool.schedule_health().unwrap().failover.targets[0]
        .retry_at_ms
        .is_some());
    let native = pool.acquire(GPT, 0., &[]).await.unwrap();
    assert!(!native.transferred());
    native.commit().unwrap();
    native.finish(LeaseOutcome::Success);
    assert!(routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .is_err());
    let restored = account("restored");
    accounts.push(restored.clone());
    pool.replace_accounts(accounts.clone()).await;
    sample(&pool, &restored, &[OPUS], scheduling_time_ms());
    pool.reconcile_schedule().await;
    let fresh = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(!fresh.transferred());
    fresh.commit().unwrap();
    fresh.finish(LeaseOutcome::Success);
    assert!(routed(&pool, &accounts, OPUS, &original).await.is_err());
    assert_eq!(pool.queued(), 0);
    assert!(lock(&pool.scheduler.live).attempts.is_empty());
}

#[tokio::test]
async fn consecutive_catalog_losses_reseat_healthy_standbys_before_the_confirmation_sweep() {
    use crosslane_core::config::ShortagePolicy;
    let mut cfg = automatic();
    let p = cfg.pool.untagged.as_mut().unwrap();
    p.rotation.shortage_policy = ShortagePolicy::Adaptive;
    p.claude.queue.capacity = 0;
    let (pool, accounts) = seeded(&cfg, 20, 0).await;
    let initial = {
        let live = lock(&pool.scheduler.live);
        accounts
            .iter()
            .filter(|a| live.rotation().view(&identity_key(a), OPUS).ordinary > 0)
            .collect::<Vec<_>>()
    };
    assert_eq!(initial.len(), 16);
    for (lost, expected) in initial.chunks(8).zip([10, 3]) {
        for a in lost {
            sample(&pool, a, &[GPT], scheduling_time_ms());
            assert!(pool.catalog_view(a).group.is_none());
        }
        pool.reconcile_schedule().await;
        let r = pool.schedule_health().unwrap().rotation;
        assert_eq!(r.target, expected);
        assert_eq!(r.available, expected, "ready standbys: {}", r.standby);
    }
    let mut held = vec![];
    for _ in 0..6 {
        let l = pool.acquire(OPUS, 0., &[]).await.unwrap();
        assert!(!initial.iter().any(|a| a.id == l.account_id()));
        l.commit().unwrap();
        held.push(l);
    }
    assert_eq!(pool.queued(), 0);
}

#[tokio::test]
async fn denied_claude_models_do_not_inflate_inventory_or_authorize_a_gpt_destination() {
    let mut cfg = automatic();
    cfg.pool.untagged.as_mut().unwrap().rotation.shortage_policy =
        crosslane_core::config::ShortagePolicy::Adaptive;
    let (pool, accounts) = seeded(&cfg, 20, 0).await;
    let lease = pool.acquire(OPUS, 0., &[]).await.unwrap();
    let old = accounts
        .iter()
        .find(|a| a.id == lease.account_id())
        .unwrap();
    lease.commit().unwrap();
    lease.finish(LeaseOutcome::Unavailable {
        retry_after_ms: 60_000,
    });
    pool.reconcile_schedule().await;
    assert_eq!(pool.schedule_health().unwrap().rotation.inventory, 20);
    let now = scheduling_time_ms();
    lock(&pool.scheduler.live).persistent.catalog.reject_model(
        &identity_key(old),
        SONNET,
        now,
        now + 60_000,
    );
    pool.reconcile_schedule().await;
    assert_eq!(pool.catalog_view(old).group, Some(AccountGroup::Claude));
    let h = pool.schedule_health().unwrap();
    assert_eq!(h.rotation.inventory, 19);
    assert_eq!(h.quota_accounts.len(), 19);
    assert_eq!(h.rotation.available, h.rotation.target);
}

#[tokio::test]
async fn small_activation_is_explicit_and_still_requires_a_verified_eligible_identity() {
    use crosslane_core::config::ShortagePolicy;
    let mut cfg = automatic();
    let mut observe = cfg.clone();
    observe.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe;
    let (pool, mut accounts) = seeded(&observe, 1, 0).await;
    assert!(pool.validate_policy(&cfg).is_err());
    cfg.pool.untagged.as_mut().unwrap().rotation.shortage_policy = ShortagePolicy::Adaptive;
    pool.validate_policy(&cfg).unwrap();
    accounts[0].credit_exhausted = true;
    pool.replace_accounts(accounts).await;
    assert!(pool.validate_policy(&cfg).is_err());
}

#[tokio::test]
async fn back_to_back_reloads_fence_grace_even_between_two_dispatches() {
    let mut cfg = overflow();
    let p = cfg.pool.untagged.as_mut().unwrap();
    p.rotation.shortage_policy = crosslane_core::config::ShortagePolicy::Adaptive;
    p.rotation.prefer_continuity = true;
    p.rotation.allow_shift_extension = true;
    let (pool, accounts) = seeded(&cfg, 1, 1).await;
    let key = identity_key(&accounts[0]);
    let cutoff = scheduling_time_ms();
    lock(&pool.scheduler.live)
        .persistent
        .rotation
        .end_shift_for_test(&key, cutoff);
    pool.reconcile_schedule().await;
    let old = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(!old.transferred());
    old.commit().unwrap();
    let tentative = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(!tentative.transferred());
    let mut tight = cfg.clone();
    tight.pool.max_concurrent_per_account = 1;
    tight
        .pool
        .untagged
        .as_mut()
        .unwrap()
        .rotation
        .max_shift_extension_minutes = 5;
    pool.apply_policy(&tight);
    pool.apply_policy(&cfg);
    assert!(tentative.commit().is_err());
    drop(tentative);
    pool.reconcile_schedule().await;
    {
        let live = lock(&pool.scheduler.live);
        let report = live.rotation().report();
        assert_eq!(report.earliest_extension_end_ms, Some(cutoff + 300_000));
        assert_eq!(report.ordinary, 1);
    }
    let overflow = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(overflow.transferred());
    overflow.commit().unwrap();
    overflow.finish(LeaseOutcome::Success);
    old.finish(LeaseOutcome::Success);
    let runtime = pool.get(&accounts[0].id).await.unwrap();
    runtime.begin_refresh();
    pool.reconcile_schedule().await;
    runtime.restore_health_after_refresh(true);
    pool.reconcile_schedule().await;
    let mut hold = cfg.clone();
    hold.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Hold;
    for _ in 0..3 {
        assert_eq!(
            lock(&pool.scheduler.live)
                .rotation()
                .report()
                .earliest_extension_end_ms,
            Some(cutoff + 300_000)
        );
        let next = routed(&pool, &accounts, OPUS, &transfer(OPUS))
            .await
            .unwrap();
        assert!(!next.transferred());
        next.commit().unwrap();
        next.finish(LeaseOutcome::Success);
    }
    pool.apply_policy(&hold);
    pool.apply_policy(&cfg);
    pool.reconcile_schedule().await;
    let report = lock(&pool.scheduler.live).rotation().report();
    assert_eq!((report.extended, report.resting), (0, 1));
    assert_eq!(pool.queued(), 0);
}

#[tokio::test]
async fn staggered_replacements_during_grace_invalidate_overflow_and_keep_target_backoff() {
    let mut cfg = overflow();
    let p = cfg.pool.untagged.as_mut().unwrap();
    p.rotation.shortage_policy = crosslane_core::config::ShortagePolicy::Adaptive;
    p.rotation.allow_shift_extension = true;
    p.rotation.prefer_continuity = true;
    let (pool, mut accounts) = seeded(&cfg, 1, 2).await;
    let mut sent = Vec::new();
    for wave in 0..2 {
        let incumbent = if wave == 0 {
            &accounts[0]
        } else {
            accounts.last().unwrap()
        };
        let key = identity_key(incumbent);
        lock(&pool.scheduler.live)
            .persistent
            .rotation
            .end_shift_for_test(&key, scheduling_time_ms());
        pool.reconcile_schedule().await;
        assert_eq!(lock(&pool.scheduler.live).rotation().report().extended, 1);
        for _ in 0..2 {
            let lease = routed(&pool, &accounts, OPUS, &transfer(OPUS))
                .await
                .unwrap();
            assert!(!lease.transferred());
            assert_eq!(lease.account_id(), incumbent.id);
            lease.commit().unwrap();
            sent.push(lease);
        }
        let moving = routed(&pool, &accounts, OPUS, &transfer(OPUS))
            .await
            .unwrap();
        assert!(moving.transferred());
        // A compatible new account appears after reservation, before send.
        let fresh = account(&format!("fresh-{wave}"));
        accounts.push(fresh.clone());
        pool.replace_accounts(accounts.clone()).await;
        sample(
            &pool,
            &fresh,
            &[OPUS, SONNET, GPT],
            scheduling_time_ms() - 1,
        );
        pool.reconcile_schedule().await;
        assert!(moving.commit().is_err());
        drop(moving);
        let live = lock(&pool.scheduler.live);
        assert_eq!(live.rotation().report().extended, 0);
        assert_eq!(live.rotation().view(&key, OPUS).ordinary, 0);
        assert_eq!(
            live.rotation().view(&identity_key(&fresh), OPUS).ordinary,
            2
        );
    }
    // Both previous holders are draining. Losing the new holder must not
    // reopen either of them, even if the destination itself goes down.
    accounts.last_mut().unwrap().credit_exhausted = true;
    pool.replace_accounts(accounts.clone()).await;
    pool.reconcile_schedule().await;
    let failed = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(failed.transferred());
    failed.commit().unwrap();
    failed.finish(LeaseOutcome::Shared {
        retry_after_ms: 60_000,
    });
    for grace in [5, 30, 2, 30] {
        cfg.pool
            .untagged
            .as_mut()
            .unwrap()
            .rotation
            .max_shift_extension_minutes = grace;
        pool.apply_policy(&cfg);
        assert!(routed(&pool, &accounts, OPUS, &transfer(OPUS))
            .await
            .is_err());
        assert!(pool.schedule_health().unwrap().failover.targets[0]
            .retry_at_ms
            .is_some());
    }
    for lease in sent {
        lease.finish(LeaseOutcome::Success);
    }
    accounts.last_mut().unwrap().credit_exhausted = false;
    pool.replace_accounts(accounts.clone()).await;
    pool.reconcile_schedule().await;
    assert!(routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .is_err());
    assert_eq!(pool.queued(), 0);
    assert!(lock(&pool.scheduler.live).attempts.is_empty());
}
