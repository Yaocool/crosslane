//! Admission, prewarming and durable sends under contention.
use super::*;

#[tokio::test]
async fn an_unsent_transfer_can_release_or_start_the_next_token_both_wake_waiters() {
    for send in [false, true] {
        let mut cfg = failover_config(4);
        let c = cfg.pool.untagged.as_mut().unwrap();
        c.transfer_target[0].start_burst = 1;
        c.transfer_target[0].starts_per_second = 10;
        // Neither case should wait for the periodic queue review.
        c.claude.queue.review_after_ms = 3_000;
        c.claude.queue.wait_ms = 4_000;
        let (pool, accounts) = takeover(&cfg).await;
        let first = routed(&pool, &accounts, OPUS, &transfer(OPUS))
            .await
            .unwrap();
        let other = pool.clone();
        let pending =
            tokio::spawn(async move { routed(&other, &accounts, SONNET, &transfer(SONNET)).await });
        wait_for_queue(&pool, 1).await;
        let started = scheduling_time_ms();
        if send {
            first.commit().unwrap();
        } else {
            first.finish(LeaseOutcome::Local);
        }
        let second = timeout(Duration::from_secs(1), pending)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if send {
            assert!(scheduling_time_ms() >= started + 100);
        }
        second.commit().unwrap();
        assert!(second.transferred());
        assert_eq!(pool.queued(), 0);
        second.finish(LeaseOutcome::Success);
        first.finish(LeaseOutcome::Success);
    }
}

#[tokio::test]
async fn cancelled_checkpoint_wait_drops_the_writer_queue_and_unflushed_lease() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = fixed(1, 1);
    let accounts = vec![account("a"), account("b")];
    let pool = AccountPool::new_persistent(accounts.clone(), &cfg, dir.path()).unwrap();
    for a in &accounts {
        sample(&pool, a, &[OPUS], scheduling_time_ms() - 5);
    }
    pool.reconcile_schedule().await;
    let writer = pool.scheduler.writer.lock().await;
    let references = Arc::strong_count(&pool.scheduler);
    for _ in 0..8 {
        let acquire = pool.acquire(OPUS, 0., &[]);
        tokio::pin!(acquire);
        tokio::select! {
            biased;
            result = &mut acquire => panic!("a new send needs its checkpoint: {:?}",result.err()),
            () = tokio::task::yield_now() => {}
        }
        assert_eq!(lock(&pool.scheduler.live).attempts.len(), 1);
    }
    assert!(lock(&pool.scheduler.live).attempts.is_empty());
    assert_eq!(Arc::strong_count(&pool.scheduler), references);
    drop(writer);
    pool.reconcile_schedule().await;
    assert!(lock(&pool.scheduler.live)
        .persistent
        .active_identity
        .is_empty());
    let lease = pool.acquire(OPUS, 0., &[]).await.unwrap();
    lease.commit().unwrap();
    lease.finish(LeaseOutcome::Success);
}

#[test]
fn short_dispatch_trains_keep_only_recent_intents_until_a_full_checkpoint() {
    let cfg = fixed(2, 2);
    let mut live = Live::new(&cfg, Durable::default(), 0);
    live.durable = live.revision;
    let now = scheduling_time_ms();
    live.persistent.active_identity = [
        ("never_flushed".into(), 0),
        ("recent".into(), now - 999),
        ("expired".into(), now - 1_000),
    ]
    .into();
    live.checkpoint_intents(now, false);
    assert_eq!(
        live.persistent.active_identity,
        [("recent".into(), now - 999)].into()
    );
    live.changed();
    live.checkpoint_intents(now, false);
    assert!(live.persistent.active_identity.is_empty());
    live.durable = live.revision;
    live.persistent
        .active_identity
        .insert("recent".into(), now - 1);
    live.checkpoint_intents(now, true);
    assert!(live.persistent.active_identity.is_empty());
}

#[tokio::test]
async fn one_hundred_in_flight_respect_prewarm_inventory_and_ordinary_limits() {
    // One full generation holds each permit throughout the wave. This is
    // simultaneous demand, independent of the arrival rate.
    // Retain the strict-policy wave and exercise the same pool sizes on
    // the default adaptive calendar, including a live singleton.
    for (total, prewarm, strict, adaptive) in [
        (120, 0, 32, 32),
        (120, 100, 50, 50),
        (60, 100, 27, 50),
        (40, 100, 18, 36),
        (24, 0, 10, 21),
        (12, 0, 5, 10),
        (4, 0, 1, 3),
        (2, 0, 1, 2),
        (1, 0, 0, 1),
    ] {
        for (legacy, seats) in [(true, strict), (false, adaptive)] {
            let mut cfg = Config::default();
            let policy = cfg.pool.untagged.insert(UntaggedConfig {
                mode: UntaggedMode::Enforce,
                ..Default::default()
            });
            if legacy {
                policy.rotation.shortage_policy = crosslane_core::config::ShortagePolicy::Strict;
                policy.rotation.prefer_continuity = false;
                policy.rotation.allow_shift_extension = false;
            }
            policy.claude.prewarm_concurrency = prewarm;
            policy.claude.queue.capacity = 0;
            let (pool, _) = seeded(&cfg, total, 0).await;
            let mut held = Vec::new();
            let mut counts = HashMap::new();
            for _ in 0..100 {
                match pool.acquire(OPUS, 0., &[]).await {
                    Ok(l) => {
                        l.commit().unwrap();
                        let count = counts.entry(l.account_id()).or_insert(0);
                        *count += 1;
                        assert!(*count <= 3);
                        held.push(l);
                    }
                    Err(
                        PoolError::QueueFull
                        | PoolError::Unavailable(_)
                        | PoolError::NoAvailableAccount(_),
                    ) => {}
                    Err(e) => panic!("unexpected result for {total} accounts: {e}"),
                }
            }
            assert_eq!(counts.len(), seats, "{total} accounts, strict={legacy}");
            let summary = pool.schedule_snapshot(OPUS).unwrap();
            assert_eq!(summary["managed_inflight"]["total"], held.len());
            assert_eq!(summary["managed_inflight"]["claude"], held.len());
            assert_eq!(summary["managed_inflight"]["reserved"], 0);
            let ordinary = (seats * 2).min(100);
            assert!(
                held.len() >= ordinary,
                "{total} accounts, {} held",
                held.len()
            );
            assert!(held.len() <= (ordinary + seats.min(16)).min(100));
            if total == 120 {
                assert_eq!(held.len(), if prewarm == 0 { 80 } else { 100 });
                if prewarm == 100 {
                    assert!(counts.values().all(|n| *n == 2));
                }
            }
            assert_eq!(pool.queued(), 0);
            for l in held {
                l.finish(LeaseOutcome::Success);
            }
            assert!(lock(&pool.scheduler.live).attempts.is_empty());
        }
    }
}

#[tokio::test]
async fn settling_previous_credits_does_not_invalidate_a_pinned_send() {
    let (pool, _) = seeded(&fixed(1, 2), 3, 0).await;
    let lease = pool.acquire(OPUS, 0., &[]).await.unwrap();
    let state = pool.get(&lease.account_id()).await.unwrap();
    let pinned = state.account.read().await;
    let writer = state.account.write();
    tokio::pin!(writer);
    tokio::select! {
        biased;
        _ = &mut writer => panic!("pinned read must block a writer"),
        () = tokio::task::yield_now() => {}
    }
    // A new read would be refused by Tokio because the writer is queued.
    assert!(state.account.try_read().is_err());
    {
        let mut live = lock(&pool.scheduler.live);
        let id = *live.attempts.keys().next().unwrap();
        live.commit(scheduling_time_ms(), id, &state, &pinned)
            .unwrap();
    }
    drop(pinned);
    drop(writer.await);
    assert!(lease.route().root.committed());
    lease.finish(LeaseOutcome::Success);

    // A genuine credential change before the read guard must still win.
    let next = pool.acquire(OPUS, 0., &[]).await.unwrap();
    let old = next.account().await;
    state
        .account
        .write()
        .await
        .credentials
        .access_token
        .push('x');
    assert_eq!(next.commit_for(&old), Err(PoolError::RouteChanged));
    assert!(!next.route().root.committed());
}
