//! Transfer inputs must describe the actual source scope, independent of
//! healthy standby inventory or unrelated models in the same rule.
use super::*;
use crate::failover::TransferInput;
use crosslane_core::config::{PartialMode, PartialTrigger};

fn member_only(size: usize) -> Config {
    let mut cfg = failover_config(10);
    let c = &mut cfg.pool.untagged.as_mut().unwrap().claude;
    c.fixed_size = Some(size);
    c.queue.capacity = 0;
    c.failover[0].partial.mode = PartialMode::Overflow;
    c.failover[0].partial.triggers = vec![PartialTrigger::MemberLoss];
    cfg
}

fn candidate(pool: &AccountPool, model: &str) -> TransferInput {
    let live = lock(&pool.scheduler.live);
    let now = scheduling_time_ms();
    let req = policy::Request::new(&live, model, &transfer(model), None, &HashSet::new());
    live.plan(
        &req,
        &live.inventory(now, false),
        now,
        policy::PlanMode::Dispatch,
    )
    .unwrap()
    .transfer
    .unwrap()
}

async fn fill(pool: &AccountPool, accounts: &[Account], n: usize) -> Vec<AccountLease> {
    let mut active = Vec::new();
    for _ in 0..n {
        let lease = routed(pool, accounts, OPUS, &transfer(OPUS)).await.unwrap();
        assert!(!lease.transferred());
        lease.commit().unwrap();
        active.push(lease);
    }
    active
}

#[tokio::test]
async fn preview_excludes_a_backed_off_transfer_identity_without_disabling_native_gpt() {
    let (pool, accounts) = takeover(&failover_config(3)).await;
    let failed = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    let blocked = failed.account_id();
    failed.commit().unwrap();
    failed.finish(LeaseOutcome::TransferFailure {
        retry_after_ms: 60_000,
    });

    let (preview, scores) = pool
        .explain_route(OPUS, &all_ids(&accounts), &transfer(OPUS))
        .await;
    assert!(preview.transferred);
    assert_eq!(preview.eligible, accounts.len() - 1);
    for score in scores {
        assert_eq!(score.eligible, score.account_id != blocked, "{score:?}");
        if score.account_id == blocked {
            assert_eq!(score.reason, "transfer_backoff");
        }
    }
    let next = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert_ne!(next.account_id(), blocked);
    let native = pool.acquire(GPT, 0., &[blocked]).await.unwrap();
    assert!(!native.transferred());
    native.commit().unwrap();
}

#[tokio::test]
async fn a_blocked_standby_cannot_authorize_a_spike_transfer() {
    let (pool, accounts) = seeded(&member_only(1), 6, 2).await;
    let active = fill(&pool, &accounts, 2).await;
    let standby = accounts[..6]
        .iter()
        .find(|a| a.id != active[0].account_id())
        .unwrap();
    let now = scheduling_time_ms();
    lock(&pool.scheduler.live).persistent.catalog.reject_model(
        &identity_key(standby),
        OPUS,
        now,
        now + 60_000,
    );
    pool.reconcile_schedule().await;
    assert!(pool.catalog_view(standby).blocked.iter().any(|m| m == OPUS));
    let input = candidate(&pool, OPUS);
    assert_eq!((input.capacity, input.free, input.demand), (2, 0, 3));
    assert!(!input.member_loss);
    assert_eq!(input.last_loss_ms, None);
    assert!(routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .is_err());
}

#[tokio::test]
async fn active_denials_count_for_the_rare_model_only_and_only_a_wave_freezes_retries() {
    let (pool, accounts) = seeded(&member_only(3), 8, 2).await;
    let mut active = fill(&pool, &accounts, 6).await;
    // Keep every standby usable for Sonnet but none able to replace Opus.
    let now = scheduling_time_ms();
    for a in accounts[..8]
        .iter()
        .filter(|a| active.iter().all(|l| l.account_id() != a.id))
    {
        sample(&pool, a, &[SONNET, GPT], now);
    }
    pool.reconcile_schedule().await;
    for wave in [false, true] {
        let failed = active.pop().unwrap();
        failed.finish(LeaseOutcome::Unavailable {
            retry_after_ms: 60_000,
        });
        active.retain(|l| l.account_id() != failed.account_id());
        pool.reconcile_schedule().await;
        let input = candidate(&pool, OPUS);
        assert!(input.member_loss);
        assert_eq!(input.last_loss_ms.is_some(), wave);
        let other = candidate(&pool, SONNET);
        assert!(!other.member_loss);
        assert_eq!(other.last_loss_ms, None);
        let backup = routed(&pool, &accounts, OPUS, &transfer(OPUS))
            .await
            .unwrap();
        assert!(backup.transferred());
        backup.commit().unwrap();
        backup.finish(LeaseOutcome::Success);
    }
}

#[tokio::test]
async fn successful_relief_ends_member_loss_even_before_the_old_denial_expires() {
    let (pool, accounts) = seeded(&member_only(2), 8, 2).await;
    let mut active = fill(&pool, &accounts, 4).await;
    let failed = active.pop().unwrap();
    let old = accounts
        .iter()
        .find(|a| a.id == failed.account_id())
        .unwrap();
    failed.finish(LeaseOutcome::Unavailable {
        retry_after_ms: 60_000,
    });
    for lease in active {
        lease.finish(LeaseOutcome::Success);
    }
    pool.reconcile_schedule().await;
    let active = fill(&pool, &accounts, 4).await;
    assert!(active.iter().all(|l| l.account_id() != old.id));
    assert!(pool.catalog_view(old).blocked.iter().any(|m| m == OPUS));
    let input = candidate(&pool, OPUS);
    assert_eq!((input.capacity, input.free, input.demand), (4, 0, 5));
    assert!(!input.member_loss);
    assert!(routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .is_err());
}

#[tokio::test]
async fn aggregate_source_capacity_is_saturating() {
    let mut cfg = member_only(3);
    cfg.pool.max_concurrent_per_account = 0;
    let policy = &mut cfg.pool.untagged.as_mut().unwrap().claude;
    policy.max_concurrent = i64::MAX as usize;
    policy.adaptive.manual_limit = i64::MAX as usize;
    let (pool, _) = seeded(&cfg, 8, 2).await;
    let input = candidate(&pool, OPUS);
    assert_eq!(input.capacity, usize::MAX);
    assert_eq!(input.free, usize::MAX);
}
