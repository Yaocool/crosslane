//! End-to-end tests for the interactions between the catalog, rotation,
//! conditional routing, identity registry, waiters and durable state.
use super::*;
use crate::{AccountHealth, AccountLease};
use crosslane_core::account::{AuthMethod, Credentials};
use crosslane_core::config::{AccountGroup, AdaptiveMode, SizeMode, UntaggedMode};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use tokio::time::timeout;

const OPUS: &str = "claude-opus-5";
const SONNET: &str = "claude-sonnet-5";
const GPT: &str = "gpt-5.6-sol";

fn account(id: &str) -> Account {
    Account {
        id: id.into(),
        email: format!("{id}@example.test"),
        label: None,
        enabled: true,
        machine_id: "a".repeat(64),
        profile_arn: None,
        upstream_user_id: Some(format!("user-{id}")),
        credentials: Credentials {
            access_token: format!("not-for-checkpoints-{id}"),
            refresh_token: None,
            client_id: None,
            client_secret: None,
            region: "us-east-1".into(),
            expires_at: i64::MAX,
            auth_method: AuthMethod::Idc,
        },
        usage: None,
        subscription: None,
        tags: vec![],
        created_at: 0,
        credit_exhausted: false,
    }
}
fn fixed(size: usize, limit: usize) -> Config {
    let mut cfg = Config::default();
    let policy = cfg.pool.untagged.insert(UntaggedConfig {
        mode: UntaggedMode::Enforce,
        rotation: crate::rotation::strict_rotation(),
        ..Default::default()
    });
    policy.rotation.reserve_ratio = 0.0;
    let c = &mut policy.claude;
    c.size_mode = SizeMode::Fixed;
    c.fixed_size = Some(size);
    c.min_size = 1;
    c.adaptive.mode = AdaptiveMode::Manual;
    c.adaptive.manual_limit = limit;
    c.target_concurrency = limit;
    c.burst.enabled = false;
    c.queue.wait_ms = 1_500;
    cfg
}

fn sample(pool: &AccountPool, account: &Account, models: &[&str], at: u64) {
    let sample = CatalogSample::upstream(at - 1, at, models.iter().map(|v| (*v).into()).collect())
        .in_round(at);
    assert!(
        pool.record_catalog(account, sample),
        "catalog sample was discarded for {}",
        account.id
    );
}

async fn seeded(cfg: &Config, c: usize, g: usize) -> (AccountPool, Vec<Account>) {
    let accounts = (0..c + g)
        .map(|i| account(&format!("a{i}")))
        .collect::<Vec<_>>();
    let pool = AccountPool::new(accounts.clone(), cfg.pool.clone());
    pool.apply_policy(cfg);
    let now = scheduling_time_ms();
    for (i, a) in accounts.iter().enumerate() {
        let models: &[&str] = if i < c { &[OPUS, SONNET, GPT] } else { &[GPT] };
        sample(&pool, a, models, now - 50);
        pool.get(&a.id)
            .await
            .unwrap()
            .set_supported_models(models.iter().copied().map(str::to_string))
            .await;
    }
    pool.reconcile_schedule().await;
    (pool, accounts)
}
fn all_ids(accounts: &[Account]) -> HashSet<String> {
    accounts.iter().map(|a| a.id.clone()).collect()
}
async fn routed(
    pool: &AccountPool,
    accounts: &[Account],
    model: &str,
    route: &RouteRequest,
) -> Result<AccountLease, PoolError> {
    pool.acquire_routed(model, 0.0, &all_ids(accounts), &HashSet::new(), route)
        .await
}

#[tokio::test]
async fn maintenance_honors_subsecond_deadlines_and_observe_does_not_invent_sends() {
    let disabled = AccountPool::new(Vec::new(), PoolConfig::default());
    assert_eq!(disabled.next_schedule_delay(), Duration::from_secs(1));
    assert!(disabled.begin_proxy_request().is_none());

    let mut cfg = fixed(1, 1);
    let policy = cfg.pool.untagged.as_mut().unwrap();
    policy.mode = UntaggedMode::Observe;
    policy.claude.adaptive.sample_interval_ms = 250;
    let (pool, _) = seeded(&cfg, 4, 1).await;
    let delay = pool.next_schedule_delay();
    assert!(!delay.is_zero() && delay <= Duration::from_millis(250));
    assert!(pool.begin_proxy_request().is_some());
    let view = pool.schedule_snapshot(OPUS).unwrap();
    assert_eq!(view["qps"]["gateway_60s"], 1. / 60.);
    assert!(view["qps"]["claude_60s"].is_null());
    assert!(view["oldest_wait_ms"].is_null());
    lock(&pool.scheduler.live).quarantined = true;
    assert_eq!(pool.next_schedule_delay(), Duration::from_secs(1));
}

#[tokio::test]
async fn optional_observation_and_diagnostics_never_consume_a_slot_or_change_health() {
    let mut cfg = fixed(1, 1);
    cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe;
    let (pool, accounts) = seeded(&cfg, 4, 1).await;
    let id = &accounts[0].id;
    let state = pool.get(id).await.unwrap();
    state.cool_for(Duration::ZERO).await;
    let before = pool.schedule_snapshot(OPUS);
    for _ in 0..3 {
        let (preview, scores) = pool
            .explain_route(OPUS, &all_ids(&accounts), &RouteRequest::default())
            .await;
        assert!(preview.visible);
        assert_eq!(preview.capacity, 1);
        assert_eq!(scores.iter().filter(|s| s.eligible).count(), 4);
    }
    assert_eq!(state.health(), AccountHealth::Cooling);
    assert_eq!(
        pool.schedule_snapshot(OPUS).unwrap()["metrics"]["committed"],
        before.unwrap()["metrics"]["committed"]
    );
    let l = pool
        .acquire(OPUS, 0., std::slice::from_ref(id))
        .await
        .unwrap();
    assert!(!l.protected());
    let l2 = pool
        .acquire(OPUS, 0., std::slice::from_ref(id))
        .await
        .unwrap();
    assert_eq!(state.active(), 2);
    drop((l, l2));
    assert_eq!(state.active(), 0);
    cfg.pool.untagged = None;
    pool.apply_policy(&cfg);
    assert!(pool.schedule_snapshot(OPUS).is_none());
}

#[tokio::test]
async fn only_the_smaller_shift_is_assigned_and_other_group_is_not_capped() {
    let mut cfg = fixed(3, 2);
    cfg.pool.max_concurrent_per_account = 2;
    cfg.pool.untagged.as_mut().unwrap().claude.queue.capacity = 0;
    let (pool, accounts) = seeded(&cfg, 12, 1).await;
    let mut leases = vec![];
    let mut counts = HashMap::new();
    for i in 0..6 {
        let l = pool
            .acquire(if i % 2 == 0 { OPUS } else { SONNET }, 0., &[])
            .await
            .unwrap();
        assert_eq!(l.group(), Some(AccountGroup::Claude));
        *counts.entry(l.account_id()).or_insert(0) += 1;
        l.commit().unwrap();
        leases.push(l);
    }
    assert_eq!(counts.len(), 3);
    assert!(counts.values().all(|n| *n == 2));
    assert!(matches!(
        pool.acquire(OPUS, 0., &[]).await,
        Err(PoolError::QueueFull)
    ));
    for _ in 0..30 {
        let l = pool.acquire(GPT, 0., &[]).await.unwrap();
        assert_eq!(l.group(), Some(AccountGroup::NonClaude));
        assert_eq!(l.account_id(), "a12");
        l.commit().unwrap();
        leases.push(l);
    }
    let view = pool
        .preview_route(GPT, &all_ids(&accounts), &RouteRequest::default())
        .await;
    assert_eq!(view.group, Some(AccountGroup::NonClaude));
    assert_eq!(view.active, 30);
    drop(leases);
    assert!(lock(&pool.scheduler.live).attempts.is_empty());
    for a in &accounts {
        assert_eq!(pool.get(&a.id).await.unwrap().active(), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_arrivals_share_one_inventory_and_return_permits_exactly_once() {
    let mut cfg = Config::default();
    let policy = cfg.pool.untagged.insert(UntaggedConfig {
        mode: UntaggedMode::Enforce,
        ..Default::default()
    });
    policy.claude.queue.capacity = 0;
    let (pool, accounts) = seeded(&cfg, 120, 0).await;
    let snapshot = pool.schedule_snapshot(OPUS).unwrap();
    assert_eq!(snapshot["on_duty"], 32, "{}", snapshot["rotation"]);
    let start = Instant::now();
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..100 {
        let pool = pool.clone();
        tasks.spawn(async move {
            let lease = pool.acquire(OPUS, 0., &[]).await?;
            lease.commit()?;
            Ok::<_, PoolError>(lease)
        });
    }
    let mut leases = Vec::new();
    let mut counts = HashMap::new();
    while let Some(result) = tasks.join_next().await {
        match result.unwrap() {
            Ok(lease) => {
                *counts.entry(lease.account_id()).or_insert(0) += 1;
                leases.push(lease);
            }
            Err(PoolError::QueueFull) => {}
            Err(e) => panic!("unexpected error {e:?}"),
        }
    }
    eprintln!(
        "120 identities, 100 concurrent attempts, {} committed in {:?}",
        leases.len(),
        start.elapsed()
    );
    assert_eq!(counts.len(), 32);
    assert_eq!(leases.len(), 80);
    assert!(counts.values().all(|n| *n <= 3));
    assert_eq!(counts.values().filter(|n| **n == 3).count(), 16);
    for l in leases {
        l.finish(LeaseOutcome::Success);
        l.finish(LeaseOutcome::Cancelled);
    }
    for a in &accounts {
        assert_eq!(pool.get(&a.id).await.unwrap().active(), 0);
    }
    assert_eq!(pool.queued(), 0);
    let summary = pool.schedule_snapshot(OPUS).unwrap();
    let metrics = &summary["metrics"]["overall"];
    let c = &metrics["counts"];
    assert_eq!(c["arrivals"], 100, "{metrics}");
    assert_eq!(c["sent"], 80);
    assert_eq!(c["success"], 80);
    assert_eq!(c["queue_full"], 20);
    assert_eq!(metrics["occupancy"]["active"], 0);
}

async fn wait_for_queue(pool: &AccountPool, n: usize) {
    timeout(Duration::from_secs(2), async {
        while pool.queued() != n {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cancellation_and_queue_exhaustion_leave_no_ghost_waiter() {
    let mut cfg = fixed(1, 1);
    cfg.pool.untagged.as_mut().unwrap().claude.queue.capacity = 1;
    let (pool, _) = seeded(&cfg, 3, 0).await;
    let first = pool.acquire(OPUS, 0., &[]).await.unwrap();
    first.commit().unwrap();
    let pending = || {
        let pool = pool.clone();
        tokio::spawn(async move { pool.acquire(OPUS, 0., &[]).await })
    };
    let aborted = pending();
    wait_for_queue(&pool, 1).await;
    assert!(matches!(
        pool.acquire(OPUS, 0., &[]).await,
        Err(PoolError::QueueFull)
    ));
    aborted.abort();
    assert!(aborted.await.is_err());
    wait_for_queue(&pool, 0).await;
    let second = pending();
    wait_for_queue(&pool, 1).await;
    first.finish(LeaseOutcome::Success);
    let next = timeout(Duration::from_millis(500), second)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(next.account_id(), first.account_id());
    assert_eq!(pool.queued(), 0);
    assert_eq!(lock(&pool.scheduler.live).attempts.len(), 1);
    drop(next);
    assert!(lock(&pool.scheduler.live).attempts.is_empty());
}

#[tokio::test]
async fn one_root_one_budget_across_waiting_phases() {
    let root = RequestBudget::new();
    root.limit(Duration::from_millis(60));
    let other = root.clone();
    let (_r1, _r2) = tokio::join!(
        root.run_wait(tokio::time::sleep(Duration::from_millis(10))),
        other.run_wait(tokio::time::sleep(Duration::from_millis(12))),
    );
    let before = root.remaining().unwrap();
    assert!(before < Duration::from_millis(60));
    root.limit(Duration::from_secs(10));
    assert_eq!(before, root.remaining().unwrap());
    assert!(matches!(
        root.run_wait(std::future::pending::<()>()).await,
        Err(PoolError::QueueTimeout)
    ));
    assert!(root.expired());
    assert!(root.remaining().unwrap().is_zero());
    let clone = root.clone().scope(async { RequestBudget::default() }).await;
    assert_eq!(root.id, clone.id);
    assert!(clone.expired());
}

#[tokio::test]
async fn stale_reservations_cannot_commit_or_move_after_first_send() {
    let (pool, mut accounts) = seeded(&fixed(1, 2), 4, 1).await;
    let lease = pool.acquire(OPUS, 0., &[]).await.unwrap();
    let id = lease.account_id();
    let original = accounts.iter().find(|a| a.id == id).unwrap().clone();
    let mut changed = account("different");
    changed.id = id.clone();
    *accounts.iter_mut().find(|a| a.id == id).unwrap() = changed;
    pool.replace_accounts(accounts.clone()).await;
    assert_eq!(lease.commit(), Err(PoolError::RouteChanged));
    assert!(!lease.current_identity().await);
    drop(lease);
    assert_eq!(pool.get(&id).await.unwrap().active(), 0);
    assert!(!pool.record_catalog(
        &original,
        CatalogSample::upstream(10, 11, vec![OPUS.into()])
    ));
    let route = RouteRequest::default();
    let lease = routed(&pool, &accounts, OPUS, &route).await.unwrap();
    lease.commit().unwrap();
    assert_eq!(lease.commit(), Err(PoolError::RouteChanged));
    assert_eq!(route.root.locked_model().as_deref(), Some(OPUS));
    lease.finish(LeaseOutcome::Success);
    assert!(routed(&pool, &accounts, GPT, &route).await.is_err());
    lease.rearm(false).await.unwrap();
    lease.commit().unwrap();
    lease.finish(LeaseOutcome::Success);
}

#[tokio::test]
async fn terminal_denial_is_scoped_and_stale_success_cannot_restore_the_model() {
    let (pool, accounts) = seeded(&fixed(1, 2), 2, 1).await;
    let first = pool.acquire(OPUS, 0., &[]).await.unwrap();
    let late = pool.acquire(OPUS, 0., &[]).await.unwrap();
    let id = first.account_id();
    first.commit().unwrap();
    late.commit().unwrap();
    first.finish(LeaseOutcome::Unavailable {
        retry_after_ms: 10_000,
    });
    late.finish(LeaseOutcome::Success);
    let owner = accounts.iter().find(|a| a.id == id).unwrap();
    let view = pool.catalog_view(owner);
    assert!(view.blocked.iter().any(|m| m == OPUS), "{view:?}");
    assert!(!view.blocked.iter().any(|m| m == SONNET));
    let denied = pool.schedule_health().unwrap().denied;
    assert_eq!(
        denied[&crosslane_core::model_policy::model_key(OPUS)].as_slice(),
        std::slice::from_ref(&id)
    );
    tokio::time::sleep(Duration::from_millis(3)).await;
    sample(&pool, owner, &[SONNET, GPT], scheduling_time_ms());
    assert_eq!(pool.schedule_health().unwrap().denied, denied);
    assert!(pool
        .acquire(OPUS, 0., std::slice::from_ref(&id))
        .await
        .is_err());
    assert!(pool.acquire(GPT, 0., &[]).await.is_ok());
}

#[tokio::test]
async fn confirmed_model_or_region_throttle_does_not_spread_to_unrelated_paths() {
    let (pool, mut accounts) = seeded(&fixed(2, 2), 6, 2).await;
    accounts[7].credentials.region = "eu-west-1".into();
    pool.replace_accounts(accounts.clone()).await;
    tokio::time::sleep(Duration::from_millis(3)).await;
    sample(&pool, &accounts[7], &[GPT], scheduling_time_ms());
    let source = pool.acquire(OPUS, 0., &[]).await.unwrap();
    source.commit().unwrap();
    source.finish(LeaseOutcome::Shared {
        retry_after_ms: 15_000,
    });
    assert!(pool.acquire(OPUS, 0., &[]).await.is_err());
    assert!(pool.acquire(SONNET, 0., &[]).await.is_ok());
    let target = pool.acquire(GPT, 0., &["a6".into()]).await.unwrap();
    target.commit().unwrap();
    target.finish(LeaseOutcome::Region {
        retry_after_ms: 15_000,
    });
    assert!(pool.acquire(SONNET, 0., &[]).await.is_err());
    assert_eq!(pool.acquire(GPT, 0., &[]).await.unwrap().account_id(), "a7");
}

#[tokio::test]
async fn checkpoints_are_private_locked_and_survive_a_torn_latest_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = fixed(1, 2);
    cfg.pool.untagged.as_mut().unwrap().rotation.reserve_ratio = 1.0 / 11.0;
    let accounts = vec![account("one"), account("two"), account("three")];
    let pool = AccountPool::new_persistent(accounts.clone(), &cfg, dir.path()).unwrap();
    for a in &accounts {
        sample(&pool, a, &[OPUS, GPT], scheduling_time_ms() - 5);
    }
    pool.reconcile_schedule().await;
    assert!(AccountPool::new_persistent(accounts.clone(), &cfg, dir.path()).is_err());
    let active = pool.acquire(OPUS, 0., &[]).await.unwrap();
    active.commit().unwrap();
    active.finish(LeaseOutcome::Capacity {
        retry_after_ms: 60_000,
    });
    let owner = active.account_id();
    drop(active);
    pool.reconcile_schedule().await;
    let before = pool.schedule_snapshot(OPUS).unwrap();
    assert!(before["storage_error"].is_null(), "{before}");
    drop(pool);
    let path = dir.path().join("pool-rotation.json");
    let checkpoint = std::fs::read_to_string(&path).unwrap();
    assert!(!checkpoint.contains("not-for-checkpoints"));
    assert!(!checkpoint.contains("@example.test"));
    assert!(!checkpoint.contains("user-one"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    std::fs::write(&path, b"{").unwrap();
    let pool = AccountPool::new_persistent(accounts.clone(), &cfg, dir.path()).unwrap();
    let after = pool.schedule_snapshot(OPUS).unwrap();
    assert!(after["storage_error"].is_null(), "{after}");
    assert_eq!(after["checkpoint"], before["checkpoint"]);
    assert!(pool.acquire(OPUS, 0., &[owner]).await.is_err());
    drop(pool);
    std::fs::write(&path, b"{").unwrap();
    std::fs::remove_file(dir.path().join("pool-rotation.wal")).unwrap();
    let pool = AccountPool::new_persistent(accounts.clone(), &cfg, dir.path()).unwrap();
    assert_eq!(pool.schedule_snapshot(OPUS).unwrap()["mode"], "isolated");
    assert!(pool.acquire(OPUS, 0., &[]).await.is_err());
}

#[tokio::test]
async fn credential_replacement_fences_old_auth_errors_but_not_verified_capability() {
    let (pool, accounts) = seeded(&fixed(1, 2), 3, 0).await;
    let first = pool.acquire(OPUS, 0., &[]).await.unwrap();
    let late = pool.acquire(OPUS, 0., &[]).await.unwrap();
    first.commit().unwrap();
    late.commit().unwrap();
    let id = first.account_id();
    let row = accounts.iter().find(|a| a.id == id).unwrap();
    first.finish(LeaseOutcome::Auth { retry_after_ms: 0 });
    assert_eq!(pool.catalog_view(row).group, Some(AccountGroup::Claude));
    assert!(pool
        .acquire(OPUS, 0., std::slice::from_ref(&id))
        .await
        .is_err());
    pool.get(&id)
        .await
        .unwrap()
        .account
        .write()
        .await
        .credentials
        .access_token = "fresh-token".into();
    late.finish(LeaseOutcome::Auth {
        retry_after_ms: 60_000,
    });
    assert!(!first.credentials_match(row));
    let retry = pool
        .acquire(OPUS, 0., std::slice::from_ref(&id))
        .await
        .unwrap();
    retry.commit().unwrap();
    retry.finish(LeaseOutcome::Success);
}

#[tokio::test]
async fn duplicated_user_is_quarantined_independent_of_import_order_and_alias_upgrade() {
    for reverse in [false, true] {
        let cfg = fixed(1, 2);
        let mut entries = vec![account("one"), account("two")];
        entries[0].upstream_user_id = None;
        entries[1].email = entries[0].email.to_uppercase();
        if reverse {
            entries.reverse();
        }
        let pool = AccountPool::new(entries.clone(), cfg.pool);
        for (i, a) in entries.iter().enumerate() {
            sample(&pool, a, &[OPUS], scheduling_time_ms() - 20 + i as u64 * 5);
        }
        let view = pool.schedule_snapshot(OPUS).unwrap();
        assert!(view["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["reason"] == "duplicate_identity"));
        assert!(pool.acquire(OPUS, 0., &[]).await.is_err());
    }
    let (pool, mut entries) = seeded(&fixed(1, 2), 2, 0).await;
    let id = entries[0].upstream_user_id.clone().unwrap();
    entries[1].upstream_user_id = None;
    entries[1].email = "third@example.test".into();
    pool.replace_accounts(entries.clone()).await;
    pool.reconcile_identity(&entries[1], &id);
    assert!(pool.acquire(OPUS, 0., &[]).await.is_err());
    pool.replace_accounts(entries.clone()).await;
    assert!(pool.acquire(OPUS, 0., &[]).await.is_err());
}

#[tokio::test]
async fn upgrading_fallback_identity_in_a_different_region_needs_fresh_proof() {
    let mut a = account("legacy");
    a.upstream_user_id = None;
    let pool = AccountPool::new(vec![a.clone()], fixed(1, 1).pool);
    sample(&pool, &a, &[OPUS], scheduling_time_ms() - 10);
    a.upstream_user_id = Some("real".into());
    a.credentials.region = "eu-west-1".into();
    pool.replace_accounts(vec![a.clone()]).await;
    let view = pool.catalog_view(&a);
    assert!(view.seen_claude);
    assert_eq!(view.group, None);
    assert!(view.refresh_due);
}

#[tokio::test]
async fn reserved_before_crash_is_rested_and_standby_requires_revalidation() {
    for detached in [false, true] {
        check_crash_recovery(detached).await;
    }
}

async fn check_crash_recovery(detached: bool) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = fixed(1, 2);
    let accounts = (0..6)
        .map(|n| account(&format!("user{n}")))
        .collect::<Vec<_>>();
    let pool = AccountPool::new_persistent(accounts.clone(), &cfg, dir.path()).unwrap();
    for a in &accounts {
        sample(&pool, a, &[OPUS], scheduling_time_ms() - 5);
    }
    pool.reconcile_schedule().await;
    let lease = pool.acquire(OPUS, 0., &[]).await.unwrap();
    let id = lease.account_id();
    if detached {
        let waiting = lease.wait_for_stream().unwrap();
        lease.finish(LeaseOutcome::Local);
        pool.checkpoint_schedule().await;
        drop(waiting);
        lease.try_rearm().await.unwrap();
    }
    lease.commit().unwrap();
    // Simulate the last durable boundary without a graceful checkpoint.
    drop(lease);
    drop(pool);
    let pool = AccountPool::new_persistent(accounts.clone(), &cfg, dir.path()).unwrap();
    assert!(pool.catalog_view(&accounts[0]).refresh_due);
    assert!(pool.acquire(OPUS, 0., &[]).await.is_err());
    tokio::time::sleep(Duration::from_millis(3)).await;
    for a in &accounts {
        sample(&pool, a, &[OPUS], scheduling_time_ms());
    }
    pool.reconcile_schedule().await;
    let snapshot = pool.schedule_snapshot(OPUS).unwrap();
    let old = snapshot["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["account_id"] == id)
        .unwrap();
    assert_eq!(old["phase"], "resting", "{old}");
    assert_ne!(pool.acquire(OPUS, 0., &[]).await.unwrap().account_id(), id);
}

#[tokio::test]
async fn preflight_writer_conflict_is_retryable_and_does_not_affect_legacy() {
    let dir = tempfile::tempdir().unwrap();
    let a = account("first");
    let mut cfg = fixed(1, 1);
    cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe;
    let pool =
        AccountPool::new_persistent(vec![a.clone()], &Config::default(), dir.path()).unwrap();
    assert!(!dir.path().join("pool-rotation.json").exists());
    assert!(AccountPool::new_persistent(vec![a.clone()], &cfg, dir.path()).is_err());
    let owner =
        AccountPool::new_persistent(vec![a.clone()], &Config::default(), dir.path()).unwrap();
    assert!(pool.prepare_policy(&cfg).await.is_err());
    assert!(owner.prepare_policy(&cfg).await.is_err());
    assert!(pool.prepare_policy(&cfg).await.is_err());
    pool.apply_policy(&Config::default());
    assert!(!pool.scheduling_enabled());
    assert!(pool.acquire("", 0., &[]).await.is_ok());
    drop(owner);
    pool.prepare_policy(&cfg).await.unwrap();
    pool.apply_policy(&cfg);
    assert!(pool.scheduling_enabled());
    assert!(AccountPool::new_persistent(vec![a], &Config::default(), dir.path()).is_err());
}

#[tokio::test]
async fn account_and_stream_waiters_share_the_same_cap_and_cancellation_is_atomic() {
    let mut cfg = fixed(1, 1);
    cfg.pool.untagged.as_mut().unwrap().claude.queue.capacity = 1;
    let (pool, _) = seeded(&cfg, 3, 1).await;
    let lease = pool.acquire(OPUS, 0., &[]).await.unwrap();
    let stream = lease.wait_for_stream().unwrap();
    lease.finish(LeaseOutcome::Local);
    assert_eq!(pool.queued(), 1);
    tokio::time::sleep(Duration::from_millis(2)).await;
    assert!(
        pool.schedule_snapshot(OPUS).unwrap()["oldest_wait_ms"]
            .as_u64()
            .unwrap()
            >= 1
    );
    let next = pool.acquire(SONNET, 0., &[]).await.unwrap();
    assert!(matches!(next.wait_for_stream(), Err(PoolError::QueueFull)));
    assert!(matches!(
        pool.acquire(OPUS, 0., &[]).await,
        Err(PoolError::QueueFull)
    ));
    let native = pool.acquire(GPT, 0., &[]).await.unwrap();
    let nwait = native.wait_for_stream().unwrap();
    assert_eq!(pool.queued(), 1);
    drop((stream, nwait));
    assert_eq!(pool.queued(), 0);
    assert!(pool.schedule_snapshot(OPUS).unwrap()["oldest_wait_ms"].is_null());
    assert!(next.wait_for_stream().is_ok());
    assert_eq!(pool.queued(), 0);
}

#[tokio::test]
async fn diagnostic_probe_cannot_wait_borrow_or_activate_a_standby() {
    let (pool, accounts) = seeded(&fixed(1, 1), 4, 1).await;
    let busy = pool.acquire(OPUS, 0., &[]).await.unwrap();
    let owner = busy.account_id();
    let ids = accounts
        .iter()
        .filter(|a| a.id != owner)
        .map(|a| a.id.clone())
        .collect::<Vec<_>>();
    timeout(Duration::from_millis(250), async {
        for id in ids.iter().chain(std::iter::once(&owner)) {
            assert!(pool.try_probe(OPUS, id).await.is_err());
        }
    })
    .await
    .unwrap();
    assert_eq!(pool.queued(), 0);
    drop(busy);
    let probe = pool.try_probe(OPUS, &owner).await.unwrap();
    assert_eq!(probe.route().root.remaining(), Some(Duration::ZERO));
    assert!(probe.wait_for_stream().is_err());
    probe.commit().unwrap();
    assert_eq!(pool.schedule_snapshot(OPUS).unwrap()["on_duty"], 1);
}

#[tokio::test]
async fn losing_any_part_of_the_shift_never_raises_survivor_limits_or_moves_old_streams() {
    for lost in [1, 3, 5, 8, 9, 10] {
        let mut cfg = fixed(10, 2);
        cfg.pool.untagged.as_mut().unwrap().claude.queue.capacity = 0;
        let (pool, accounts) = seeded(&cfg, 24, 4).await;
        let mut running = Vec::new();
        for _ in 0..10 {
            let l = pool.acquire(OPUS, 0., &[]).await.unwrap();
            l.commit().unwrap();
            running.push(l);
        }
        let removed = running
            .iter()
            .take(lost)
            .map(AccountLease::account_id)
            .collect::<HashSet<_>>();
        assert_eq!(removed.len(), lost);
        for a in accounts.iter().filter(|a| removed.contains(&a.id)) {
            sample(&pool, a, &[GPT], scheduling_time_ms());
        }
        pool.reconcile_schedule().await;
        for _ in 0..25 {
            let Ok(l) = pool.acquire(OPUS, 0., &[]).await else {
                break;
            };
            assert!(!removed.contains(&l.account_id()));
            assert_eq!(l.model(), OPUS);
            l.commit().unwrap();
            running.push(l);
        }
        assert!(running.len() <= 20 + lost);
        for a in &accounts {
            let active = pool.get(&a.id).await.unwrap().active();
            assert!(active <= 2, "lost={lost}, id={}, active={active}", a.id);
            if removed.contains(&a.id) {
                assert_eq!(active, 1);
            }
        }
        drop(running);
        pool.reconcile_schedule().await;
        assert!(lock(&pool.scheduler.live).attempts.is_empty());
        assert_eq!(pool.queued(), 0);
    }
}

fn failover_config(max: usize) -> Config {
    use crosslane_core::config::{
        ApiKeyConfig, FailoverConfig, FailoverQualityConfig, FailoverWhen, ModelMappingRule,
        ProxyServiceConfig, TransferTargetConfig,
    };
    let mut cfg = fixed(1, 2);
    cfg.api_key = vec![ApiKeyConfig {
        name: "test".into(),
        id: Some("k".into()),
        key: "test-key".into(),
        enabled: true,
        ..Default::default()
    }];
    cfg.proxy_service = vec![ProxyServiceConfig {
        name: "service".into(),
        id: "svc".into(),
        api_key_ids: vec!["k".into()],
        host: "127.0.0.1".into(),
        port: 5544,
        ..Default::default()
    }];
    cfg.model_mapping = vec![ModelMappingRule {
        name: "sol".into(),
        kind: "alias".into(),
        source_models: vec!["fast".into()],
        target_models: vec![GPT.into()],
        target_account_group: Some(AccountGroup::NonClaude),
        ..Default::default()
    }];
    let c = cfg.pool.untagged.as_mut().unwrap();
    c.transfer_target = vec![TransferTargetConfig {
        model: GPT.into(),
        max_inflight: max,
        starts_per_second: 5,
        start_burst: 10,
        ..Default::default()
    }];
    c.claude.failover = vec![FailoverConfig {
        enabled: true,
        name: "backup".into(),
        service_ids: vec!["svc".into()],
        api_key_ids: vec!["k".into()],
        source_models: vec![OPUS.into(), SONNET.into()],
        target_mapping: "sol".into(),
        when: FailoverWhen::ClaudeGroupEmpty,
        allow_empty_start: true,
        quality: Some(FailoverQualityConfig {
            accepted: true,
            max_ttft_ms: 5_000,
            max_idle_ms: 10_000,
            max_duration_ms: 30_000,
            min_success_rate: 0.9,
            cost_ratio: 1.0,
        }),
        ..Default::default()
    }];
    cfg
}

fn transfer(model: &str) -> RouteRequest {
    RouteRequest {
        service: "svc".into(),
        key: "k".into(),
        source: model.into(),
        failover: Some("backup".into()),
        target: Some(GPT.into()),
        class: "messages:short".into(),
        ..Default::default()
    }
}

async fn takeover(cfg: &Config) -> (AccountPool, Vec<Account>) {
    let accounts = vec![account("a"), account("b"), account("c")];
    let pool = AccountPool::new(accounts.clone(), cfg.pool.clone());
    pool.apply_policy(cfg);
    let now = scheduling_time_ms();
    for at in [now - 10_000, now - 10] {
        for a in &accounts {
            sample(&pool, a, &[GPT], at);
        }
    }
    pool.reconcile_schedule().await;
    (pool, accounts)
}

#[tokio::test]
async fn whole_group_requires_full_scope_and_transfer_is_irreversible_after_commit() {
    let cfg = failover_config(3);
    let (pool, accounts) = takeover(&cfg).await;
    let full = transfer(OPUS);
    let preview = pool.preview_route(OPUS, &all_ids(&accounts), &full).await;
    assert!(preview.transferred, "{preview:?}");
    for strict_mode in [true, false] {
        let mut req = transfer(OPUS);
        if strict_mode {
            req.class.clear();
        } else {
            req.root.disable_transfer();
        }
        let strict = pool.preview_route(OPUS, &all_ids(&accounts), &req).await;
        assert!(!strict.transferred && !strict.visible);
    }
    assert!(routed(&pool, &accounts[..1], OPUS, &transfer(OPUS))
        .await
        .is_err());
    let lease = routed(&pool, &accounts, OPUS, &full).await.unwrap();
    assert!(lease.transferred());
    assert_eq!(lease.group(), Some(AccountGroup::NonClaude));
    assert_eq!(lease.model(), GPT);
    lease.commit().unwrap();
    lease.finish(LeaseOutcome::Success);
    assert_eq!(full.root.locked_model().as_deref(), Some(GPT));
    assert!(lease.rearm(true).await.is_err());
    assert!(routed(&pool, &accounts, OPUS, &full).await.is_err());
    assert_eq!(pool.schedule_snapshot(OPUS).unwrap()["transfers"], 0);
}

#[tokio::test]
async fn transfers_share_one_physical_budget_wait_without_replaying_and_cancel_safely() {
    let cfg = failover_config(1);
    let (pool, accounts) = takeover(&cfg).await;
    let a = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    let other = pool.clone();
    let copies = accounts.clone();
    let waiting =
        tokio::spawn(async move { routed(&other, &copies, SONNET, &transfer(SONNET)).await });
    wait_for_queue(&pool, 1).await;
    a.finish(LeaseOutcome::Local);
    let granted = timeout(Duration::from_millis(500), waiting)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    granted.commit().unwrap();
    assert_eq!(pool.schedule_snapshot(OPUS).unwrap()["transfers"], 1);
    let native = pool.acquire(GPT, 0., &[]).await.unwrap();
    assert!(!native.transferred());
    let view = pool.schedule_snapshot(OPUS).unwrap();
    assert_eq!(
        view["managed_inflight"],
        serde_json::json!({
            "total":1, "claude":0, "non_claude":1, "ungrouped":0, "transferred":1, "reserved":1,
        })
    );
    granted.finish(LeaseOutcome::Shared {
        retry_after_ms: 45_000,
    });
    assert_eq!(native.commit(), Err(PoolError::RouteChanged));
    assert!(routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .is_err());
    assert_eq!(pool.queued(), 0);
}

#[tokio::test]
async fn service_and_api_key_revocation_cancel_held_and_unsubmitted_work() {
    for reason in ["key", "scope", "mapping", "rule", "terms", "hold-off"] {
        let mut cfg = failover_config(4);
        let (pool, accounts) = takeover(&cfg).await;
        let req = transfer(OPUS);
        req.bind_policy(&cfg);
        let lease = routed(&pool, &accounts, OPUS, &req).await.unwrap();
        let earlier = transfer(OPUS);
        earlier.bind_policy(&cfg);
        match reason {
            "key" => cfg.api_key[0].key = "rotated-key".into(),
            "scope" => cfg.proxy_service[0]
                .excluded_account_ids
                .push(lease.account_id()),
            "mapping" => cfg.model_mapping[0].enabled = false,
            "terms" => {
                cfg.pool.untagged.as_mut().unwrap().claude.failover[0]
                    .quality
                    .as_mut()
                    .unwrap()
                    .cost_ratio = 1.1
            }
            "rule" => cfg.pool.untagged.as_mut().unwrap().claude.failover[0].enabled = false,
            _ => cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe,
        }
        pool.apply_policy(&cfg);
        assert_eq!(lease.commit(), Err(PoolError::RouteChanged), "{reason}");
        if matches!(reason, "key" | "terms") {
            assert!(routed(&pool, &accounts, OPUS, &earlier).await.is_err());
        }
        assert_eq!(
            pool.schedule_snapshot(OPUS).unwrap()["metrics"]["committed"],
            0
        );
    }
}

#[tokio::test]
async fn missing_all_checkpoints_is_not_a_clean_legacy_start() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = fixed(1, 2);
    let accounts = vec![account("one"), account("two"), account("three")];
    let pool = AccountPool::new_persistent(accounts.clone(), &cfg, dir.path()).unwrap();
    for a in &accounts {
        sample(&pool, a, &[OPUS], scheduling_time_ms() - 10);
    }
    pool.checkpoint_schedule().await;
    drop(pool);
    assert!(AccountPool::new_persistent(accounts.clone(), &Config::default(), dir.path()).is_err());
    for suffix in ["json", "wal", "seq"] {
        std::fs::remove_file(dir.path().join(format!("pool-rotation.{suffix}"))).unwrap();
    }
    let isolated =
        AccountPool::new_persistent(accounts.clone(), &Config::default(), dir.path()).unwrap();
    assert_eq!(
        isolated.schedule_health().unwrap().storage_error.as_deref(),
        Some("invalid_checkpoint")
    );
    assert!(isolated.acquire(OPUS, 0., &[]).await.is_err());
    assert!(AccountPool::new_persistent(accounts, &cfg, dir.path()).is_err());
}

#[tokio::test]
async fn delayed_model_denial_and_credentials_from_an_older_request_do_not_poison_replacement() {
    let (pool, accounts) = seeded(&fixed(1, 2), 4, 0).await;
    let old = pool.acquire(OPUS, 0., &[]).await.unwrap();
    let held = pool.acquire(OPUS, 0., &[]).await.unwrap();
    let id = old.account_id();
    let original = accounts.iter().find(|a| a.id == id).unwrap();
    old.commit_for(original).unwrap();
    pool.get(&id)
        .await
        .unwrap()
        .account
        .write()
        .await
        .credentials
        .access_token = "replacement".into();
    assert_eq!(held.commit_for(original), Err(PoolError::RouteChanged));
    drop(held);
    old.finish(LeaseOutcome::Unavailable {
        retry_after_ms: 60_000,
    });
    assert!(pool.schedule_health().unwrap().denied.is_empty());
    let current = pool.acquire(OPUS, 0., &[id]).await.unwrap();
    current.commit().unwrap();
    current.finish(LeaseOutcome::Success);
}

#[tokio::test]
async fn hot_activation_requires_coverage_and_disabled_policy_keeps_existing_obligations() {
    let cfg = fixed(1, 2);
    let legacy = Config::default();
    let pool = AccountPool::new(vec![account("a")], legacy.pool.clone());
    assert!(pool.prepare_policy(&cfg).await.is_err());
    assert!(!pool.scheduling_enabled());
    let mut observe = cfg.clone();
    observe.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe;
    let (pool, accounts) = seeded(&observe, 4, 1).await;
    let mut oversized = cfg.clone();
    oversized.pool.untagged.as_mut().unwrap().claude.fixed_size = Some(20);
    assert!(pool.prepare_policy(&oversized).await.is_err());
    assert!(!pool.scheduling_active());
    pool.prepare_policy(&cfg).await.unwrap();
    pool.apply_policy(&cfg);
    pool.reconcile_schedule().await;
    let active = pool.acquire(OPUS, 0., &[]).await.unwrap();
    active.commit().unwrap();
    let original = active.account_id();
    assert!(pool.prepare_policy(&legacy).await.is_err());
    pool.prepare_policy(&observe).await.unwrap();
    pool.apply_policy(&observe);
    pool.reconcile_schedule().await;
    assert!(pool.prepare_policy(&legacy).await.is_err());
    let retiring = pool.schedule_snapshot(OPUS).unwrap();
    assert_eq!(retiring["mode"], "retiring");
    assert_eq!(retiring["unknown_accounts"], 0);
    assert_eq!(retiring["claude_accounts"], 4);
    assert_eq!(retiring["non_claude_accounts"], 1);
    assert_eq!(
        retiring["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["released"] == true)
            .count(),
        4
    );
    let standby = accounts.iter().take(4).find(|a| a.id != original).unwrap();
    let available = pool
        .acquire(OPUS, 0., std::slice::from_ref(&standby.id))
        .await
        .unwrap();
    assert_eq!(available.group(), None);
    assert_eq!(available.account_id(), standby.id);
    drop(available);
    assert_eq!(pool.get(&original).await.unwrap().active(), 1);
    active.finish(LeaseOutcome::Success);
    assert!(pool.prepare_policy(&legacy).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_attempts_on_a_single_logical_request_do_not_send_two_transfers() {
    let cfg = failover_config(4);
    let (pool, accounts) = takeover(&cfg).await;
    let request = transfer(OPUS);
    let a = routed(&pool, &accounts, OPUS, &request).await.unwrap();
    let b = routed(&pool, &accounts, OPUS, &request).await;
    if let Ok(b) = b {
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let submit = |l: AccountLease| {
            let barrier = barrier.clone();
            tokio::spawn(async move {
                barrier.wait().await;
                let ok = l.commit().is_ok();
                if ok {
                    l.finish(LeaseOutcome::Success);
                }
                ok
            })
        };
        let (a, b) = tokio::join!(submit(a), submit(b));
        assert_ne!(a.unwrap(), b.unwrap());
    } else {
        a.commit().unwrap();
        a.finish(LeaseOutcome::Success);
    }
    let snapshot = pool.schedule_snapshot(OPUS).unwrap();
    assert_eq!(snapshot["metrics"]["committed"], 1);
    assert_eq!(snapshot["transfers"], 0);
    assert!(lock(&pool.scheduler.live).attempts.is_empty());
}

#[tokio::test]
async fn partial_loss_uses_real_deficit_only_and_target_outage_cannot_flood_survivors() {
    use crosslane_core::config::{PartialMode, PartialTrigger};
    let mut cfg = failover_config(10);
    let c = &mut cfg.pool.untagged.as_mut().unwrap().claude;
    c.fixed_size = Some(3);
    c.queue.capacity = 0;
    let rule = &mut c.failover[0];
    rule.partial.mode = PartialMode::Overflow;
    rule.partial.triggers = vec![PartialTrigger::MemberLoss];
    let (pool, accounts) = seeded(&cfg, 8, 3).await;
    let mut active = Vec::new();
    for _ in 0..6 {
        let l = routed(&pool, &accounts, OPUS, &transfer(OPUS))
            .await
            .unwrap();
        assert!(!l.transferred());
        l.commit().unwrap();
        active.push(l);
    }
    assert!(routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .is_err());
    let lost = active[0].account_id();
    // Only the affected model is removed. The identity still belongs to
    // Claude and can serve Sonnet, so whole-group fallback is impossible.
    let now = scheduling_time_ms();
    for a in &accounts[..8] {
        if a.id == lost || active.iter().all(|l| l.account_id() != a.id) {
            sample(&pool, a, &[SONNET, GPT], now);
        }
    }
    active.retain(|l| l.account_id() != lost);
    pool.reconcile_schedule().await;
    let mut strict = transfer(OPUS);
    strict.class.clear();
    assert!(routed(&pool, &accounts, OPUS, &strict).await.is_err());
    let preview = pool
        .preview_route(OPUS, &all_ids(&accounts), &transfer(OPUS))
        .await;
    assert!(
        preview.transferred,
        "{preview:?} {:?}",
        pool.schedule_health().unwrap().failover
    );
    let replacement = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(replacement.transferred());
    replacement.commit().unwrap();
    replacement.finish(LeaseOutcome::Shared {
        retry_after_ms: 40_000,
    });
    for _ in 0..20 {
        assert!(routed(&pool, &accounts, OPUS, &transfer(OPUS))
            .await
            .is_err());
    }
    for lease in &active {
        assert_eq!(pool.get(&lease.account_id()).await.unwrap().active(), 2);
    }
    let spare = active.pop().unwrap();
    spare.finish(LeaseOutcome::Success);
    let resumed = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(!resumed.transferred());
    assert_eq!(resumed.account_id(), spare.account_id());
    assert_eq!(pool.queued(), 0);
}

#[tokio::test]
async fn zero_queue_allowance_can_commit_an_immediate_persistent_seat() {
    let mut cfg = fixed(1, 1);
    cfg.pool.untagged.as_mut().unwrap().claude.queue.wait_ms = 0;
    let dir = tempfile::tempdir().unwrap();
    let accounts = vec![account("one"), account("two"), account("three")];
    let pool = AccountPool::new_persistent(accounts.clone(), &cfg, dir.path()).unwrap();
    for a in &accounts {
        sample(&pool, a, &[OPUS], scheduling_time_ms() - 5);
    }
    pool.reconcile_schedule().await;
    let writer = pool.scheduler.writer.lock().await;
    let denied = timeout(Duration::from_millis(300), pool.acquire(OPUS, 0., &[]))
        .await
        .unwrap();
    assert!(matches!(denied, Err(PoolError::QueueTimeout)));
    assert!(lock(&pool.scheduler.live).attempts.is_empty());
    drop(writer);
    let l = pool.acquire(OPUS, 0., &[]).await.unwrap();
    assert_eq!(l.route().root.waited_ms(), 0);
    l.commit().unwrap();
    assert!(matches!(
        pool.acquire(OPUS, 0., &[]).await,
        Err(PoolError::QueueTimeout)
    ));
    assert_eq!(pool.queued(), 0);
    l.finish(LeaseOutcome::Success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn persistent_full_roster_grants_and_checkpoints_a_fifty_request_wave() {
    let mut cfg = Config::default();
    cfg.pool.untagged = Some(UntaggedConfig {
        mode: UntaggedMode::Enforce,
        ..Default::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let accounts = (0..120)
        .map(|i| account(&format!("id{i}")))
        .collect::<Vec<_>>();
    let pool = AccountPool::new_persistent(accounts.clone(), &cfg, dir.path()).unwrap();
    let now = scheduling_time_ms();
    for a in &accounts {
        sample(
            &pool,
            a,
            &[
                OPUS,
                SONNET,
                GPT,
                "auto",
                "claude-haiku-4.5",
                "claude-haiku-5.5",
                "claude-opus-4.5",
                "claude-opus-4.6",
                "claude-opus-4.7",
                "claude-opus-4.8",
                "claude-opus-5.5",
                "claude-sonnet-4.5",
                "claude-sonnet-4.6",
                "claude-sonnet-5.5",
                "deepseek-3.2",
                "glm-5",
                "gpt-5.6-luna",
                "gpt-5.6-terra",
                "minimax-m2.1",
                "minimax-m2.5",
                "qwen3-coder-next",
            ],
            now - 5,
        );
    }
    pool.reconcile_schedule().await;
    let before = pool.schedule_snapshot(OPUS).unwrap();
    let start = Instant::now();
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..50 {
        let pool = pool.clone();
        tasks.spawn(async move {
            let lease = pool.acquire(OPUS, 0., &[]).await?;
            lease.commit()?;
            Ok::<_, PoolError>(lease)
        });
    }
    let mut leases = Vec::new();
    let mut counts = HashMap::new();
    let mut waits = Vec::new();
    while let Some(l) = tasks.join_next().await {
        let l = l.unwrap().unwrap();
        *counts.entry(l.account_id()).or_insert(0) += 1;
        waits.push(l.route().root.waited_ms());
        leases.push(l);
    }
    waits.sort_unstable();
    let duration = start.elapsed();
    assert_eq!(leases.len(), 50);
    assert!(counts.len() <= 32);
    assert!(counts.values().all(|n| *n <= 2));
    let after = pool.schedule_snapshot(OPUS).unwrap();
    assert!(after["checkpoint"].as_u64().unwrap() > before["checkpoint"].as_u64().unwrap());
    eprintln!("persistent 120 x 21, 50 in flight, {:?}, wait p95 {} ms, max {} ms, {} active identities, checkpoint {} bytes",
        duration, waits[47], waits[49], counts.len(),std::fs::metadata(dir.path().join("pool-rotation.json")).unwrap().len());
    for l in leases {
        l.finish(LeaseOutcome::Success);
    }
    pool.checkpoint_schedule().await;
    drop(pool);
    let restarted = AccountPool::new_persistent(accounts, &cfg, dir.path()).unwrap();
    assert!(restarted.schedule_health().unwrap().storage_error.is_none());
    assert!(lock(&restarted.scheduler.live)
        .persistent
        .active_identity
        .is_empty());
}

#[tokio::test]
async fn stream_wait_yields_capacity_but_survives_a_durable_checkpoint() {
    for (source, transfer_to_gpt) in [(OPUS, false), (GPT, false), (OPUS, true)] {
        let dir = tempfile::tempdir().unwrap();
        let cfg = if transfer_to_gpt {
            failover_config(3)
        } else {
            fixed(1, 2)
        };
        let accounts = vec![account("one"), account("two"), account("three")];
        let pool = AccountPool::new_persistent(accounts.clone(), &cfg, dir.path()).unwrap();
        let models = if source == OPUS && !transfer_to_gpt {
            vec![OPUS, GPT]
        } else {
            vec![GPT]
        };
        let now = scheduling_time_ms();
        for at in [now - 10_000, now - 5] {
            for account in &accounts {
                sample(&pool, account, &models, at);
            }
        }
        pool.reconcile_schedule().await;
        for cancelled in [true, false] {
            let request = if transfer_to_gpt {
                transfer(OPUS)
            } else {
                RouteRequest::default()
            };
            let lease = routed(&pool, &accounts, source, &request).await.unwrap();
            assert_eq!(lease.transferred(), transfer_to_gpt);
            let waiting = lease.wait_for_stream().unwrap();
            lease.finish(LeaseOutcome::Local);
            assert_eq!(pool.get(&lease.account_id()).await.unwrap().active(), 0);
            assert!(lock(&pool.scheduler.live).attempts.is_empty());
            pool.checkpoint_schedule().await;
            drop(waiting);
            // Simulate another writer between winning the stream and rearm.
            pool.checkpoint_schedule().await;
            assert_eq!(pool.queued(), 0);
            if !cancelled {
                lease.try_rearm().await.unwrap();
                lease.commit().unwrap();
                lease.finish(LeaseOutcome::Success);
            }
            drop(lease);
            pool.checkpoint_schedule().await;
            let live = lock(&pool.scheduler.live);
            assert!(live.stream_intents.is_empty());
            assert!(live.persistent.active_identity.is_empty());
            assert!(live.attempts.is_empty());
        }
    }
}

mod identity;
mod invariants;
mod load;
mod scopes;
mod transfer_scope;

#[tokio::test]
async fn legacy_send_checks_both_hot_activation_and_the_original_service_key() {
    let mut cfg = failover_config(2);
    let mut tagged = account("manual");
    tagged.tags.push("custom".into());
    cfg.proxy_service[0].account_ids.push(tagged.id.clone());
    let free = account("ordinary");
    let mut observe = cfg.clone();
    observe.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe;
    let accounts = [tagged.clone(), free.clone()];
    let pool = AccountPool::new(accounts.to_vec(), observe.pool.clone());
    pool.apply_policy(&observe);
    pool.get(&tagged.id)
        .await
        .unwrap()
        .set_supported_models([OPUS.to_owned()])
        .await;
    let route = RouteRequest {
        service: "svc".into(),
        key: "k".into(),
        source: OPUS.into(),
        ..Default::default()
    };
    route.bind_policy(&observe);
    let held = routed(&pool, &accounts[..1], OPUS, &route).await.unwrap();
    let waiting = pool.try_probe(OPUS, &free.id).await.unwrap();
    assert!(!held.protected() && !waiting.protected());
    pool.apply_policy(&cfg);
    assert_eq!(
        pool.commit_legacy(&waiting, &free),
        Err(PoolError::RouteChanged)
    );
    pool.commit_legacy(&held, &tagged).unwrap();
    assert!(!held.route().root.can_transfer());
    cfg.api_key[0].key = "rotated".into();
    pool.apply_policy(&cfg);
    assert_eq!(
        pool.commit_legacy(&held, &tagged),
        Err(PoolError::RouteChanged)
    );
    drop((held, waiting));
    assert_eq!(pool.get(&free.id).await.unwrap().active(), 0);
    assert_eq!(pool.get(&tagged.id).await.unwrap().active(), 0);
}

#[tokio::test]
async fn detected_clock_jump_cannot_clear_an_obligation_across_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = fixed(1, 2);
    let accounts = vec![account("one"), account("two"), account("three")];
    let open = || AccountPool::new_persistent(accounts.clone(), &cfg, dir.path()).unwrap();
    let pool = open();
    for a in &accounts {
        sample(&pool, a, &[OPUS], scheduling_time_ms() - 5);
    }
    pool.reconcile_schedule().await;
    let held = pool.acquire(OPUS, 0., &[]).await.unwrap();
    let id = held.account_id();
    let last_checkpoint = std::fs::read(dir.path().join("pool-rotation.json")).unwrap();
    {
        let now = scheduling_time_ms();
        let mut live = lock(&pool.scheduler.live);
        // A pause between samples is harmless. A real UTC step is not.
        assert!(live.check_clock(now - 69_000) >= now);
        assert!(!live.quarantined);
        live.verify_clock(now, now + 3 * 60 * 60 * 1000);
    }
    assert!(held.commit().is_err());
    pool.checkpoint_schedule().await;
    drop((held, pool));
    let marker = dir.path().join("pool-rotation.clock");
    assert!(marker.exists());
    let pool = open();
    assert_eq!(
        pool.schedule_health().unwrap().storage_error.as_deref(),
        Some("wall_clock_changed")
    );
    assert!(pool.acquire(OPUS, 0., &[]).await.is_err());
    pool.checkpoint_schedule().await;
    drop(pool);
    assert_eq!(
        std::fs::read(dir.path().join("pool-rotation.json")).unwrap(),
        last_checkpoint
    );
    // After an offline clock check only the marker is archived.
    std::fs::rename(marker, dir.path().join("verified.clock")).unwrap();
    let pool = open();
    assert!(pool.schedule_health().unwrap().storage_error.is_none());
    let view = pool.schedule_snapshot(OPUS).unwrap();
    assert!(view["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["account_id"] == id && row["phase"] == "resting"));
}

mod shortage;
