use super::*;
use crate::catalog::CatalogStatus;
use crosslane_core::config::{SchedulingScope, ServiceAccountTags};

fn tagged(id: &str, tags: &[&str]) -> Account {
    let mut a = account(id);
    a.tags = tags.iter().map(|s| s.to_string()).collect();
    a
}

fn scope_config() -> Config {
    let mut cfg = failover_config(4);
    cfg.proxy_service[0].account_tag = Some(ServiceAccountTags::One("a".into()));
    for tag in ["b", "private", "default"] {
        let mut service = cfg.proxy_service[0].clone();
        service.id = tag.into();
        service.account_tag = (tag != "default").then(|| ServiceAccountTags::One(tag.into()));
        cfg.proxy_service.push(service);
    }
    let policy = cfg.pool.untagged.as_mut().unwrap();
    policy.scope = SchedulingScope::Selected;
    policy.tags = vec!["a".into()];
    policy.claude.queue.capacity = 0;
    policy.claude.adaptive.manual_limit = 1;
    cfg
}

fn request(service: &str, model: &str) -> RouteRequest {
    RouteRequest {
        service: service.into(),
        key: "k".into(),
        source: model.into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn overlapping_services_share_one_identity_slot_and_rest_even_after_retagging() {
    let mut cfg = scope_config();
    let mut accounts = (0..4)
        .map(|i| tagged(&format!("acc{i}"), &["a", "b"]))
        .collect::<Vec<_>>();
    let pool = AccountPool::new(accounts.clone(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    for a in &accounts {
        sample(&pool, a, &[OPUS], scheduling_time_ms() - 50);
    }
    pool.reconcile_schedule().await;
    let first = routed(&pool, &accounts, OPUS, &request("svc", OPUS))
        .await
        .unwrap();
    first.commit().unwrap();
    assert_eq!(first.group(), Some(AccountGroup::Claude));
    let id = first.account_id();
    let selected = accounts.iter().find(|a| a.id == id).unwrap();
    let only = std::slice::from_ref(selected);
    // The second service matches via b, which is not itself in selected.
    assert!(routed(&pool, only, OPUS, &request("b", OPUS))
        .await
        .is_err());
    let view = pool.schedule_snapshot(OPUS).unwrap();
    assert_eq!(view["claude_accounts"], 4);
    assert_eq!(view["active"], 1);
    assert_eq!(view["scope"], "selected");
    first.finish(LeaseOutcome::Success);
    let second = routed(&pool, only, OPUS, &request("b", OPUS))
        .await
        .unwrap();
    second.commit().unwrap();
    second.finish(LeaseOutcome::Success);
    let key = identity_key(selected);
    // Recover an actual durable send intent into its mandatory rest.
    let rest = {
        let mut live = lock(&pool.scheduler.live);
        let rotation = &mut live.persistent.rotation;
        rotation.checkpoint_intent(&key);
        rotation.restart(scheduling_time_ms());
        rotation.view(&key, OPUS).rest_until_ms
    };
    assert!(rest > scheduling_time_ms());
    for service in ["svc", "b"] {
        assert!(routed(&pool, only, OPUS, &request(service, OPUS))
            .await
            .is_err());
    }
    let i = accounts.iter().position(|a| a.id == id).unwrap();
    accounts[i].tags = vec!["b".into()];
    pool.replace_accounts(accounts.clone()).await;
    pool.reconcile_schedule().await;
    assert!(routed(&pool, &accounts[i..=i], OPUS, &request("b", OPUS))
        .await
        .is_err());
    cfg.pool.untagged.as_mut().unwrap().tags.push("b".into());
    pool.apply_policy(&cfg);
    assert_eq!(pool.catalog_view(&accounts[i]).group, None);
    tokio::time::sleep(Duration::from_millis(5)).await;
    sample(&pool, &accounts[i], &[OPUS], scheduling_time_ms());
    pool.reconcile_schedule().await;
    assert_eq!(
        lock(&pool.scheduler.live)
            .rotation()
            .view(&key, OPUS)
            .rest_until_ms,
        rest
    );
    assert!(routed(&pool, &accounts[i..=i], OPUS, &request("b", OPUS))
        .await
        .is_err());
}

#[tokio::test]
async fn a_live_shift_and_rest_follow_the_identity_across_scope_changes() {
    let mut cfg = scope_config();
    cfg.pool
        .untagged
        .as_mut()
        .unwrap()
        .claude
        .adaptive
        .manual_limit = 2;
    let accounts = (0..4)
        .map(|i| tagged(&format!("both{i}"), &["a", "b"]))
        .collect::<Vec<_>>();
    let pool = AccountPool::new(accounts.clone(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    for a in &accounts {
        sample(&pool, a, &[OPUS, SONNET], scheduling_time_ms() - 50);
    }
    pool.reconcile_schedule().await;
    let first = routed(&pool, &accounts, OPUS, &request("svc", OPUS))
        .await
        .unwrap();
    first.commit().unwrap();
    let selected = accounts
        .iter()
        .find(|a| a.id == first.account_id())
        .unwrap();
    let only = std::slice::from_ref(selected);
    let key = identity_key(selected);
    let view = || lock(&pool.scheduler.live).rotation().view(&key, OPUS);
    let deadline = view().deadline_ms;
    let held = routed(&pool, only, SONNET, &request("b", SONNET))
        .await
        .unwrap();
    assert_eq!(view().active, 2);
    // Switching the matching tag keeps the same duty. The lower limit
    // must block the unsent second call, including on another model.
    let policy = cfg.pool.untagged.as_mut().unwrap();
    policy.tags = vec!["b".into()];
    policy.claude.adaptive.manual_limit = 1;
    pool.apply_policy(&cfg);
    assert_eq!(held.commit(), Err(PoolError::RouteChanged));
    drop(held);
    assert_eq!(view().deadline_ms, deadline);
    assert!(routed(&pool, only, SONNET, &request("b", SONNET))
        .await
        .is_err());
    cfg.pool.untagged.as_mut().unwrap().tags = vec!["private".into()];
    pool.apply_policy(&cfg);
    pool.reconcile_schedule().await;
    assert_eq!(view().phase, crate::rotation::Phase::Draining);
    assert!(routed(&pool, only, OPUS, &request("svc", OPUS))
        .await
        .is_err());
    first.finish(LeaseOutcome::Success);
    pool.reconcile_schedule().await;
    let rest = view().rest_until_ms;
    assert!(rest > scheduling_time_ms());
    let policy = cfg.pool.untagged.as_mut().unwrap();
    policy.tags = vec!["a".into()];
    policy.rotation.rest_minutes = 1;
    pool.apply_policy(&cfg);
    tokio::time::sleep(Duration::from_millis(5)).await;
    sample(&pool, selected, &[OPUS], scheduling_time_ms());
    pool.reconcile_schedule().await;
    assert_eq!(view().rest_until_ms, rest);
    for service in ["svc", "b"] {
        assert!(routed(&pool, only, OPUS, &request(service, OPUS))
            .await
            .is_err());
    }
}

#[tokio::test]
async fn reimporting_active_legacy_identities_cannot_reset_their_shared_slots() {
    let mut cfg = scope_config();
    cfg.pool.max_concurrent_per_account = 1;
    cfg.pool.max_queue_size = 0;
    cfg.pool.queue_full_wait_ms = 0;
    let mut accounts = (0..4)
        .map(|i| tagged(&format!("old{i}"), &["b"]))
        .collect::<Vec<_>>();
    let pool = AccountPool::new(accounts.clone(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    let mut old = vec![];
    for a in &accounts {
        pool.get(&a.id)
            .await
            .unwrap()
            .set_supported_models([OPUS.to_owned()])
            .await;
        let call = routed(&pool, std::slice::from_ref(a), OPUS, &request("b", OPUS))
            .await
            .unwrap();
        if !old.is_empty() {
            call.commit().unwrap();
            // A second round on the same legacy lease shares its slot.
            call.commit().unwrap();
        }
        old.push(call);
    }
    pool.replace_accounts(vec![]).await;
    for a in &mut accounts {
        a.id = format!("new-{}", a.id);
        a.tags.push("a".into());
    }
    pool.replace_accounts(accounts.clone()).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    for a in &accounts {
        sample(&pool, a, &[OPUS], scheduling_time_ms());
    }
    pool.reconcile_schedule().await;
    let snapshot = pool.schedule_snapshot(OPUS).unwrap();
    assert!(snapshot["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["active"] == 1));
    assert_eq!(
        snapshot["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["sent"] == 1)
            .count(),
        3
    );
    assert_eq!(old[0].commit(), Err(PoolError::RouteChanged));
    assert!(routed(&pool, &accounts, OPUS, &request("svc", OPUS))
        .await
        .is_err());
    drop(old);
    pool.reconcile_schedule().await;
    let next = routed(&pool, &accounts, OPUS, &request("svc", OPUS))
        .await
        .unwrap();
    next.commit().unwrap();
}

#[tokio::test]
async fn all_scope_never_broadens_services_or_ignores_explicit_inclusions_and_exclusions() {
    let mut cfg = scope_config();
    let p = cfg.pool.untagged.as_mut().unwrap();
    p.scope = SchedulingScope::All;
    p.tags.clear();
    let accounts = vec![tagged("a", &["a"]), tagged("b", &["b"]), account("global")];
    let pool = AccountPool::new(accounts.clone(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    for a in &accounts {
        sample(&pool, a, &[GPT], scheduling_time_ms() - 50);
    }
    pool.reconcile_schedule().await;
    for (service, id) in [("svc", "a"), ("b", "b"), ("default", "global")] {
        let req = request(service, GPT);
        let lease = routed(&pool, &accounts, GPT, &req).await.unwrap();
        assert_eq!(lease.group(), Some(AccountGroup::NonClaude));
        assert_eq!(lease.account_id(), id);
        lease.commit().unwrap();
    }
    let service = &mut cfg.proxy_service[0];
    service.account_ids.push("b".into());
    service.excluded_account_ids.push("a".into());
    pool.apply_policy(&cfg);
    let lease = routed(&pool, &accounts, GPT, &request("svc", GPT))
        .await
        .unwrap();
    assert_eq!(lease.account_id(), "b");
    cfg.proxy_service[0].excluded_account_ids.push("b".into());
    pool.apply_policy(&cfg);
    assert_eq!(lease.commit(), Err(PoolError::RouteChanged));
}

#[tokio::test]
async fn a_reconfigured_service_does_not_keep_the_old_tag_on_its_only_seat() {
    let mut cfg = scope_config();
    let accounts = (0..8)
        .map(|i| tagged(&format!("pool{i}"), &["a"]))
        .collect::<Vec<_>>();
    let pool = AccountPool::new(accounts.clone(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    for a in &accounts {
        sample(&pool, a, &[OPUS], scheduling_time_ms() - 50);
    }
    pool.reconcile_schedule().await;
    let first = pool.schedule_snapshot(OPUS).unwrap()["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["phase"] == "on_duty")
        .unwrap()["account_id"]
        .as_str()
        .unwrap()
        .to_owned();
    // Only the seat holder belongs to the old service. Keep all identities
    // in the scheduler, then replace the allowed set without a new shift.
    cfg.proxy_service[0].account_tag = Some(ServiceAccountTags::One("private".into()));
    cfg.proxy_service[0].account_ids = vec![first.clone()];
    pool.apply_policy(&cfg);
    let call = routed(&pool, &accounts, OPUS, &request("svc", OPUS))
        .await
        .unwrap();
    assert_eq!(call.account_id(), first);
    call.commit().unwrap();
    call.finish(LeaseOutcome::Success);
    cfg.proxy_service[0].account_tag = Some(ServiceAccountTags::One("a".into()));
    cfg.proxy_service[0].account_ids.clear();
    cfg.proxy_service[0]
        .excluded_account_ids
        .push(first.clone());
    pool.apply_policy(&cfg);
    pool.reconcile_schedule().await;
    let next = routed(&pool, &accounts, OPUS, &request("svc", OPUS))
        .await
        .unwrap();
    assert_ne!(next.account_id(), first);
    next.commit().unwrap();
}

#[tokio::test]
async fn a_revoked_service_releases_its_queue_ticket_before_the_task_wakes() {
    let mut cfg = scope_config();
    cfg.pool.untagged.as_mut().unwrap().claude.queue.capacity = 1;
    let accounts = (0..4)
        .map(|i| tagged(&format!("both{i}"), &["a", "b"]))
        .collect::<Vec<_>>();
    let pool = AccountPool::new(accounts.clone(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    for a in &accounts {
        sample(&pool, a, &[OPUS], scheduling_time_ms() - 50);
    }
    pool.reconcile_schedule().await;
    let busy = routed(&pool, &accounts, OPUS, &request("b", OPUS))
        .await
        .unwrap();
    busy.commit().unwrap();
    let (a, b) = (request("svc", OPUS), request("b", OPUS));
    let mut old = Box::pin(routed(&pool, &accounts, OPUS, &a));
    tokio::select! {
        biased;
        _ = &mut old => panic!("expected a queued request"),
        () = tokio::task::yield_now() => {}
    }
    assert_eq!(pool.queued(), 1);
    cfg.proxy_service[0].enabled = false;
    pool.apply_policy(&cfg);
    assert_eq!(pool.queued(), 0);
    let mut next = Box::pin(routed(&pool, &accounts, OPUS, &b));
    tokio::select! {
        biased;
        _ = &mut next => panic!("revoked waiter held the only queue place"),
        () = tokio::task::yield_now() => {}
    }
    assert_eq!(pool.queued(), 1);
    // Restoring access cannot resurrect the cancelled branch.
    cfg.proxy_service[0].enabled = true;
    pool.apply_policy(&cfg);
    busy.finish(LeaseOutcome::Success);
    assert_eq!(old.await.err(), Some(PoolError::RouteChanged));
    next.await.unwrap().commit().unwrap();
    assert_eq!(pool.queued(), 0);
}

#[tokio::test]
async fn a_legacy_waiter_cannot_inherit_a_different_owner_with_the_same_local_id() {
    let mut cfg = scope_config();
    cfg.pool.max_concurrent_per_account = 1;
    let accounts = [tagged("legacy", &["b"])];
    let pool = AccountPool::new(accounts.to_vec(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    let busy = routed(&pool, &accounts, "", &request("b", ""))
        .await
        .unwrap();
    let route = request("b", "");
    let mut pending = Box::pin(routed(&pool, &accounts, "", &route));
    tokio::select! {
        biased;
        _ = &mut pending => panic!("expected a legacy waiter"),
        () = tokio::task::yield_now() => {}
    }
    let mut other = tagged("new-owner", &["b"]);
    other.id.clone_from(&accounts[0].id);
    pool.replace_accounts(vec![other]).await;
    drop(busy);
    assert_eq!(pending.await.err(), Some(PoolError::RouteChanged));
    let fresh = routed(&pool, &accounts, "", &request("b", ""))
        .await
        .unwrap();
    fresh.commit().unwrap();
}

#[tokio::test]
async fn removing_only_the_selected_tag_frees_a_pinned_stream_wait() {
    let mut cfg = scope_config();
    cfg.pool.untagged.as_mut().unwrap().claude.queue.capacity = 1;
    let mut accounts = (0..4)
        .map(|i| tagged(&format!("both{i}"), &["a", "b"]))
        .collect::<Vec<_>>();
    let pool = AccountPool::new(accounts.clone(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    for a in &accounts {
        sample(&pool, a, &[OPUS], scheduling_time_ms() - 50);
    }
    pool.reconcile_schedule().await;
    let call = routed(&pool, &accounts, OPUS, &request("b", OPUS))
        .await
        .unwrap();
    let ticket = call.wait_for_stream().unwrap();
    call.finish(LeaseOutcome::Local);
    assert_eq!(pool.queued(), 1);
    let selected = accounts
        .iter_mut()
        .find(|a| a.id == call.account_id())
        .unwrap();
    selected.tags = vec!["a".into()];
    pool.replace_accounts(accounts.clone()).await;
    assert_eq!(pool.queued(), 0);
    assert!(call.try_rearm().await.is_err());
    drop(ticket);
    let other = routed(&pool, &accounts, OPUS, &request("svc", OPUS))
        .await
        .unwrap();
    other.commit().unwrap();
}

#[tokio::test]
async fn empty_start_requires_a_real_target_in_the_approved_service() {
    let cfg = scope_config();
    let mut observe = cfg.clone();
    observe.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe;
    let a = tagged("a", &["a", "b"]);
    let pool = AccountPool::new(vec![a.clone()], observe.pool.clone());
    pool.apply_policy(&observe);
    let now = scheduling_time_ms();
    for at in [now - 10_000, now - 10] {
        sample(&pool, &a, &[GPT], at);
    }
    pool.reconcile_schedule().await;
    pool.validate_policy(&cfg).unwrap();
    let mut denied = cfg.clone();
    denied.proxy_service[0]
        .excluded_account_ids
        .push(a.id.clone());
    assert!(pool.validate_policy(&denied).is_err());
    let mut disabled_key = cfg.clone();
    disabled_key.api_key[0].enabled = false;
    assert!(pool.validate_policy(&disabled_key).is_err());
    let mut wrong_target = cfg;
    wrong_target.model_mapping[0].target_models = vec!["gpt-5.6-luna".into()];
    assert!(pool.validate_policy(&wrong_target).is_err());
}

#[tokio::test]
async fn inventory_refresh_is_independent_of_the_callers_service_and_route() {
    let cfg = scope_config();
    let accounts = [tagged("both", &["a", "b"])];
    let pool = AccountPool::new(accounts.to_vec(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    let now = scheduling_time_ms();
    for at in [now - 10_000, now - 10] {
        sample(&pool, &accounts[0], &[GPT], at);
    }
    pool.reconcile_schedule().await;
    let approved =
        || pool.schedule_snapshot(OPUS).unwrap()["failover"]["scopes"][0]["approved"] == true;
    assert!(approved());
    let caller = request("b", GPT);
    caller.bind_policy(&cfg);
    caller.root.scope(pool.reconcile_schedule()).await;
    assert!(approved());
}

#[tokio::test]
async fn a_managed_root_cannot_gain_a_new_legacy_member_on_retry() {
    let cfg = scope_config();
    let mut accounts = [tagged("both", &["a", "b"]), tagged("other", &["private"])];
    let pool = AccountPool::new(accounts.to_vec(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    sample(&pool, &accounts[0], &[GPT], scheduling_time_ms() - 50);
    let req = request("b", GPT);
    let original = routed(&pool, &accounts, GPT, &req).await.unwrap();
    assert_eq!(original.account_id(), "both");
    drop(original);
    // A stream retry gets a new snapshot after tag reassignment.
    accounts[0].tags = vec!["a".into()];
    accounts[1].tags = vec!["b".into()];
    pool.replace_accounts(accounts.to_vec()).await;
    pool.get("other")
        .await
        .unwrap()
        .set_supported_models([GPT.to_owned()])
        .await;
    assert!(routed(&pool, &accounts, GPT, &req).await.is_err());
    let current = routed(&pool, &accounts, GPT, &request("b", GPT))
        .await
        .unwrap();
    assert_eq!(current.account_id(), "other");
    current.commit().unwrap();
}

#[tokio::test]
async fn tagged_transfer_is_limited_to_authorized_tags_and_respects_untagged_only() {
    let mut cfg = scope_config();
    cfg.pool.untagged.as_mut().unwrap().tags.push("b".into());
    let accounts = vec![tagged("a", &["a"]), tagged("b", &["b"])];
    let pool = AccountPool::new(accounts.clone(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    let now = scheduling_time_ms();
    for at in [now - 10_000, now - 10] {
        sample(&pool, &accounts[0], &[GPT], at);
        sample(&pool, &accounts[1], &[OPUS, GPT], at);
    }
    pool.reconcile_schedule().await;
    let lease = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert!(lease.transferred());
    assert_eq!(lease.account_id(), "a");
    drop(lease);
    cfg.pool.untagged.as_mut().unwrap().claude.failover[0].untagged_only = true;
    pool.apply_policy(&cfg);
    assert!(routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .is_err());
}

#[tokio::test]
async fn legacy_selection_outside_the_scope_still_intersects_the_service_before_reserving() {
    let cfg = scope_config();
    let accounts = [tagged("b", &["b"]), tagged("private", &["private"])];
    let pool = AccountPool::new(accounts.to_vec(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    pool.get("b")
        .await
        .unwrap()
        .set_supported_models([GPT.to_owned()])
        .await;
    pool.get("private")
        .await
        .unwrap()
        .set_supported_models([OPUS.to_owned()])
        .await;
    let mut req = request("b", OPUS);
    req.exact_model = true;
    // A pre-refresh snapshot still includes the other service's account.
    assert!(routed(&pool, &accounts, OPUS, &req).await.is_err());
    let lease = routed(&pool, &accounts, GPT, &request("b", GPT))
        .await
        .unwrap();
    assert_eq!(lease.account_id(), "b");
    assert!(!lease.protected());
    lease.commit().unwrap();
}

#[tokio::test]
async fn stopping_scheduling_cannot_revive_a_revoked_tagged_route() {
    let mut cfg = scope_config();
    let accounts = [tagged("outside", &["b"])];
    let pool = AccountPool::new(accounts.to_vec(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    pool.get("outside")
        .await
        .unwrap()
        .set_supported_models([OPUS.to_owned()])
        .await;
    let old = request("b", OPUS);
    let lease = routed(&pool, &accounts, OPUS, &old).await.unwrap();
    assert!(!lease.protected());
    cfg.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe;
    cfg.proxy_service[1]
        .excluded_account_ids
        .push("outside".into());
    pool.apply_policy(&cfg);
    assert_eq!(lease.commit(), Err(PoolError::RouteChanged));
    drop(lease);
    // The root was authorized while enforcing, before its first acquisition.
    cfg.pool.untagged = None;
    pool.apply_policy(&cfg);
    if let Ok(lease) = routed(&pool, &accounts, OPUS, &old).await {
        assert_eq!(lease.commit(), Err(PoolError::RouteChanged));
    }
}

#[tokio::test]
async fn lowering_the_global_limit_rechecks_unsent_legacy_leases_on_both_paths() {
    for mixed in [true, false] {
        let mut cfg = scope_config();
        cfg.pool.max_concurrent_per_account = 2;
        let accounts = [tagged("outside", &["b"]), tagged("scheduled", &["a"])];
        let pool = AccountPool::new(accounts.to_vec(), cfg.pool.clone());
        cfg.proxy_service[0].account_ids.push("outside".into());
        pool.apply_policy(&cfg);
        sample(&pool, &accounts[1], &[GPT], scheduling_time_ms() - 50);
        pool.get("outside")
            .await
            .unwrap()
            .set_supported_models([OPUS.to_owned()])
            .await;
        let first = routed(&pool, &accounts, OPUS, &request("b", OPUS))
            .await
            .unwrap();
        first.commit().unwrap();
        let service = if mixed { "svc" } else { "b" };
        let held = routed(&pool, &accounts, OPUS, &request(service, OPUS))
            .await
            .unwrap();
        assert_eq!(held.account_id(), "outside");
        assert_eq!(held.protected(), mixed);
        cfg.pool.max_concurrent_per_account = 1;
        pool.apply_policy(&cfg);
        assert_eq!(held.commit(), Err(PoolError::RouteChanged), "mixed={mixed}");
        drop(held);
        assert_eq!(pool.get("outside").await.unwrap().active(), 1);
        drop(first);
        let next = routed(&pool, &accounts, OPUS, &request(service, OPUS))
            .await
            .unwrap();
        next.commit().unwrap();
    }
}

#[tokio::test]
async fn an_untagged_only_rule_does_not_disable_an_unmanaged_authorized_original_model() {
    let mut cfg = scope_config();
    cfg.pool.untagged.as_mut().unwrap().claude.failover[0].untagged_only = true;
    cfg.proxy_service[0].account_tag = None;
    let accounts = [account("ordinary"), tagged("private", &["a"])];
    let pool = AccountPool::new(accounts.to_vec(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    pool.get("ordinary")
        .await
        .unwrap()
        .set_supported_models([OPUS.to_owned()])
        .await;
    let lease = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert_eq!(lease.account_id(), "ordinary");
    assert!(!lease.transferred());
    lease.commit().unwrap();
}

#[tokio::test]
async fn a_mixed_legacy_reservation_cannot_commit_after_entering_the_scope_without_evidence() {
    let mut cfg = scope_config();
    let accounts = [tagged("one", &["a"]), tagged("two", &["b"])];
    cfg.proxy_service[0].account_ids.push("two".into());
    let pool = AccountPool::new(accounts.to_vec(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    sample(&pool, &accounts[0], &[GPT], scheduling_time_ms() - 50);
    pool.get("two")
        .await
        .unwrap()
        .set_supported_models([OPUS.to_owned()])
        .await;
    let lease = routed(&pool, &accounts, OPUS, &request("svc", OPUS))
        .await
        .unwrap();
    assert_eq!(lease.account_id(), "two");
    assert_eq!(lease.group(), None);
    cfg.pool.untagged.as_mut().unwrap().tags.push("b".into());
    pool.apply_policy(&cfg);
    assert_eq!(pool.catalog_view(&accounts[1]).group, None);
    assert_eq!(lease.commit(), Err(PoolError::RouteChanged));
}

#[tokio::test]
async fn untagged_only_survives_a_tag_change_between_selection_and_send() {
    let mut cfg = failover_config(3);
    let policy = cfg.pool.untagged.as_mut().unwrap();
    policy.scope = SchedulingScope::All;
    policy.claude.failover[0].untagged_only = true;
    // The service keeps access even after a new tag, but the rule cannot.
    cfg.proxy_service[0].account_ids = (0..4).map(|i| format!("a{i}")).collect();
    let (pool, mut accounts) = seeded(&cfg, 4, 0).await;
    let lease = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    let selected = accounts
        .iter_mut()
        .find(|a| a.id == lease.account_id())
        .unwrap();
    selected.tags = vec!["new".into()];
    pool.replace_accounts(accounts).await;
    assert_eq!(lease.commit(), Err(PoolError::RouteChanged));
}

#[tokio::test]
async fn group_loss_only_routes_to_an_independently_ready_gpt_identity() {
    for ready in [true, false] {
        let mut cfg = failover_config(3);
        // Existing policies can retain the longer independent safeguards.
        let policy = cfg.pool.untagged.as_mut().unwrap();
        policy.catalog.confirmation_interval_seconds = 20;
        policy.claude.failover[0].absence_recheck_seconds = 5;
        policy.claude.failover[0].allow_empty_start = false;
        let mut accounts = vec![account("lost")];
        if ready {
            accounts.push(account("ready"));
        }
        let pool = AccountPool::new(accounts.clone(), cfg.pool.clone());
        pool.apply_policy(&cfg);
        let first = scheduling_time_ms() - 21_000;
        sample(&pool, &accounts[0], &[OPUS, GPT], first - 20);
        // sample() models a request that starts one millisecond before completion.
        for elapsed in [0, 5_000, 5_001] {
            for a in &accounts {
                sample(&pool, a, &[GPT], first + elapsed);
            }
            pool.reconcile_schedule().await;
            assert_eq!(
                pool.catalog_view(&accounts[0]).status,
                CatalogStatus::Pending
            );
            let preview = pool
                .preview_route(OPUS, &all_ids(&accounts), &transfer(OPUS))
                .await;
            assert_eq!(
                preview.transferred,
                ready && elapsed == 5_001,
                "{preview:?}"
            );
        }
        if ready {
            let lease = routed(&pool, &accounts, OPUS, &transfer(OPUS))
                .await
                .unwrap();
            assert_eq!(lease.account_id(), "ready");
            assert_eq!(lease.model(), GPT);
            lease.commit().unwrap();
        } else {
            sample(&pool, &accounts[0], &[GPT], first + 20_000);
            assert!(
                !pool
                    .preview_route(OPUS, &all_ids(&accounts), &transfer(OPUS))
                    .await
                    .transferred
            );
            sample(&pool, &accounts[0], &[GPT], first + 20_001);
            pool.reconcile_schedule().await;
            assert_eq!(
                pool.catalog_view(&accounts[0]).status,
                CatalogStatus::NonClaude
            );
            let lease = routed(&pool, &accounts, OPUS, &transfer(OPUS))
                .await
                .unwrap();
            assert_eq!(lease.account_id(), "lost");
            assert_eq!(lease.model(), GPT);
        }
    }
}

#[tokio::test]
async fn pending_tagged_member_cannot_take_claude_or_gpt_before_independent_confirmation() {
    let cfg = scope_config();
    let accounts = [tagged("both", &["a", "b"])];
    let a = &accounts[0];
    let pool = AccountPool::new(accounts.to_vec(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    let now = scheduling_time_ms();
    sample(&pool, a, &[OPUS, GPT], now - 400_000);
    sample(&pool, a, &[GPT], now - 301_000);
    sample(&pool, a, &[GPT], now - 300_000);
    assert_eq!(pool.catalog_view(a).status, CatalogStatus::Pending);
    assert_eq!(pool.catalog_view(a).confirmations, 1);
    for service in ["svc", "b"] {
        for model in [OPUS, GPT] {
            assert!(routed(&pool, &accounts, model, &request(service, model))
                .await
                .is_err());
        }
    }
    sample(&pool, a, &[GPT], now - 50);
    assert_eq!(pool.catalog_view(a).status, CatalogStatus::NonClaude);
    let lease = routed(&pool, &accounts, GPT, &request("b", GPT))
        .await
        .unwrap();
    assert_eq!(lease.group(), Some(AccountGroup::NonClaude));
    sample(&pool, a, &[OPUS, GPT], now - 10);
    assert_eq!(pool.catalog_view(a).status, CatalogStatus::Claude);
    assert_eq!(lease.commit(), Err(PoolError::RouteChanged));
}

#[tokio::test]
async fn extension_is_shared_across_tags_and_an_unrelated_standby_is_not_a_replacement() {
    use crosslane_core::config::ShortagePolicy;
    let mut cfg = scope_config();
    let p = cfg.pool.untagged.as_mut().unwrap();
    p.scope = SchedulingScope::All;
    p.tags.clear();
    p.rotation.shortage_policy = ShortagePolicy::Adaptive;
    p.rotation.allow_shift_extension = true;
    let accounts = vec![
        tagged("shared", &["a", "b"]),
        tagged("only-a", &["a"]),
        tagged("relief", &["a", "b"]),
    ];
    let pool = AccountPool::new(accounts.clone(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    sample(&pool, &accounts[0], &[OPUS], scheduling_time_ms() - 50);
    pool.reconcile_schedule().await;
    let key = identity_key(&accounts[0]);
    sample(&pool, &accounts[1], &[OPUS], scheduling_time_ms() - 10);
    lock(&pool.scheduler.live)
        .persistent
        .rotation
        .end_shift_for_test(&key, scheduling_time_ms());
    pool.reconcile_schedule().await;
    let snap = pool.schedule_snapshot(OPUS).unwrap();
    assert_eq!(snap["rotation"]["extended"], 1);
    assert!(snap["rotation"]["last_holder_at_risk_ms"].is_number());
    let busy = routed(&pool, &accounts, OPUS, &request("b", OPUS))
        .await
        .unwrap();
    assert_eq!(busy.account_id(), "shared");
    busy.commit().unwrap();
    assert!(routed(&pool, &accounts, OPUS, &request("svc", OPUS))
        .await
        .is_err());
    assert!(routed(&pool, &accounts, OPUS, &request("private", OPUS))
        .await
        .is_err());
    sample(&pool, &accounts[2], &[OPUS], scheduling_time_ms());
    pool.reconcile_schedule().await;
    let snap = pool.schedule_snapshot(OPUS).unwrap();
    assert_eq!(snap["rotation"]["extended"], 0);
    assert_eq!(snap["rotation"]["draining"], 1);
    let next = routed(&pool, &accounts, OPUS, &request("svc", OPUS))
        .await
        .unwrap();
    assert_eq!(next.account_id(), "relief");
    next.commit().unwrap();
    assert!(routed(&pool, &accounts, OPUS, &request("b", OPUS))
        .await
        .is_err());
    busy.finish(LeaseOutcome::Success);
    next.finish(LeaseOutcome::Success);
    let rest = lock(&pool.scheduler.live)
        .rotation()
        .view(&key, OPUS)
        .rest_until_ms;
    assert!(rest > scheduling_time_ms());
    for service in ["svc", "b"] {
        assert!(routed(&pool, &accounts[..1], OPUS, &request(service, OPUS))
            .await
            .is_err());
    }
}

#[tokio::test]
async fn emergency_singleton_shares_capacity_and_cannot_lend_the_other_tags_target() {
    use crosslane_core::config::{PartialMode, PartialTrigger, ShortagePolicy};
    let mut cfg = scope_config();
    let policy = cfg.pool.untagged.as_mut().unwrap();
    policy.scope = SchedulingScope::All;
    policy.tags.clear();
    policy.rotation.shortage_policy = ShortagePolicy::Adaptive;
    let f = &mut policy.claude.failover[0];
    f.service_ids.push("b".into());
    f.partial.mode = PartialMode::Overflow;
    f.partial.triggers = vec![PartialTrigger::CapacityShortage];
    f.partial.allow_zero_on_duty = true;
    let accounts = vec![tagged("shared", &["a", "b"]), tagged("backup", &["a"])];
    let pool = AccountPool::new(accounts.clone(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    let now = scheduling_time_ms();
    sample(&pool, &accounts[0], &[OPUS], now - 5);
    sample(&pool, &accounts[1], &[GPT], now - 5);
    pool.reconcile_schedule().await;
    let busy = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    busy.commit().unwrap();
    assert_eq!(busy.account_id(), "shared");
    let mut b = transfer(OPUS);
    b.service = "b".into();
    assert!(routed(&pool, &accounts, OPUS, &b).await.is_err());
    let pending = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    assert_eq!(pending.account_id(), "backup");
    cfg.pool.untagged.as_mut().unwrap().claude.failover[0]
        .partial
        .triggers = vec![PartialTrigger::MemberLoss];
    pool.apply_policy(&cfg);
    assert!(pending.commit().is_err());
    drop(pending);
    assert_eq!(pool.schedule_snapshot(OPUS).unwrap()["active"], 1);
    busy.finish(LeaseOutcome::Success);
    let next = routed(&pool, &accounts, OPUS, &b).await.unwrap();
    next.commit().unwrap();
    assert_eq!(next.account_id(), "shared");
    next.finish(LeaseOutcome::Success);
}

#[tokio::test]
async fn a_new_explicit_tagged_member_cannot_take_the_last_untagged_only_grace() {
    let mut cfg = failover_config(2);
    cfg.proxy_service[0].account_ids.push("tagged".into());
    let policy = cfg.pool.untagged.as_mut().unwrap();
    policy.scope = SchedulingScope::All;
    policy.rotation.shortage_policy = crosslane_core::config::ShortagePolicy::Adaptive;
    policy.rotation.allow_shift_extension = true;
    policy.claude.failover[0].untagged_only = true;
    let (pool, mut accounts) = seeded(&cfg, 1, 0).await;
    let key = identity_key(&accounts[0]);
    lock(&pool.scheduler.live)
        .persistent
        .rotation
        .end_shift_for_test(&key, scheduling_time_ms());
    pool.reconcile_schedule().await;
    let req = routed(&pool, &accounts, OPUS, &transfer(OPUS))
        .await
        .unwrap();
    req.commit().unwrap();
    for (relief, expected) in [(tagged("tagged", &["b"]), 1), (account("untagged"), 0)] {
        accounts.push(relief.clone());
        pool.replace_accounts(accounts.clone()).await;
        sample(
            &pool,
            &relief,
            &[OPUS, SONNET, GPT],
            scheduling_time_ms() - 1,
        );
        pool.reconcile_schedule().await;
        assert_eq!(
            lock(&pool.scheduler.live).rotation().report().extended,
            expected
        );
        let next = routed(&pool, &accounts, OPUS, &transfer(OPUS))
            .await
            .unwrap();
        assert_eq!(
            next.account_id(),
            if expected == 1 { "a0" } else { "untagged" }
        );
        next.commit().unwrap();
        next.finish(LeaseOutcome::Success);
    }
    req.finish(LeaseOutcome::Success);
}

fn capacity_defaults() -> Config {
    let mut cfg = failover_config(4);
    cfg.model_mapping.clear();
    let policy = cfg.pool.untagged.as_mut().unwrap();
    policy.claude.failover.clear();
    policy.transfer_target.clear();
    cfg.pool.capacity_failover.target_model = GPT.into();
    cfg
}

fn default_transfer() -> RouteRequest {
    RouteRequest {
        failover: Some("kiro-claude-capacity".into()),
        ..transfer(OPUS)
    }
}

async fn fail_only_target(
    cfg: &Config,
    had_claude: bool,
    outcome: LeaseOutcome,
) -> (AccountPool, [Account; 1]) {
    let accounts = [account("only")];
    let pool = AccountPool::new(accounts.to_vec(), cfg.pool.clone());
    pool.apply_policy(cfg);
    let now = scheduling_time_ms();
    if had_claude {
        sample(&pool, &accounts[0], &[OPUS, GPT], now - 50_000);
    }
    for at in [now - 30_000, now - 10] {
        sample(&pool, &accounts[0], &[GPT], at);
    }
    pool.reconcile_schedule().await;
    let first = routed(&pool, &accounts, OPUS, &default_transfer())
        .await
        .unwrap();
    assert!(first.transferred());
    first.commit().unwrap();
    first.finish(outcome);
    (pool, accounts)
}

#[tokio::test]
async fn a_cold_start_target_cooldown_keeps_the_authorized_source_retryable() {
    for outcome in [
        LeaseOutcome::Shared {
            retry_after_ms: 60_000,
        },
        LeaseOutcome::Region {
            retry_after_ms: 60_000,
        },
        LeaseOutcome::Capacity {
            retry_after_ms: 60_000,
        },
    ] {
        let (pool, accounts) = fail_only_target(&capacity_defaults(), false, outcome).await;
        let retry = routed(&pool, &accounts, OPUS, &default_transfer())
            .await
            .err();
        assert!(
            matches!(&retry, Some(PoolError::Unavailable(reason)) if reason != "model_unavailable"),
            "{outcome:?}: {retry:?}"
        );
        let unknown = "claude-never-advertised";
        let route = RouteRequest {
            source: unknown.into(),
            ..default_transfer()
        };
        assert_eq!(
            routed(&pool, &accounts, unknown, &route).await.err(),
            Some(PoolError::Unavailable("model_unavailable".into()))
        );
        assert_eq!(pool.queued(), 0);
    }
}

#[tokio::test]
async fn a_shared_outage_does_not_reveal_the_blocked_target_to_an_unauthorized_key() {
    let mut cfg = capacity_defaults();
    let shared = LeaseOutcome::Shared {
        retry_after_ms: 60_000,
    };
    let (pool, accounts) = fail_only_target(&cfg, true, shared).await;
    let strict = RouteRequest {
        target: None,
        require_original: true,
        class: String::new(),
        transfer_blocked: Some("original_required"),
        ..default_transfer()
    };
    assert_eq!(
        routed(&pool, &accounts, OPUS, &strict).await.err(),
        Some(PoolError::Unavailable("shared_unavailable".into()))
    );
    cfg.api_key[0].allowed_models = vec![OPUS.into()];
    pool.apply_policy(&cfg);
    let denied = RouteRequest {
        target: None,
        transfer_blocked: Some("target_unauthorized"),
        ..default_transfer()
    };
    assert_eq!(
        routed(&pool, &accounts, OPUS, &denied).await.err(),
        Some(PoolError::Unavailable("model_unavailable".into()))
    );
}

#[tokio::test]
async fn capacity_grant_rechecks_new_mapping_before_sending() {
    let mut cfg = capacity_defaults();
    cfg.model_mapping
        .push(crosslane_core::config::ModelMappingRule {
            name: "old".into(),
            source_models: vec!["claude*".into()],
            target_models: vec![GPT.into()],
            ..Default::default()
        });
    let (pool, accounts) = takeover(&cfg).await;
    let route = RouteRequest {
        capacity_routing: true,
        ..default_transfer()
    };
    let lease = routed(&pool, &accounts, OPUS, &route).await.unwrap();
    assert!(lease.transferred());
    cfg.model_mapping
        .push(crosslane_core::config::ModelMappingRule {
            name: "new".into(),
            source_models: vec![OPUS.into()],
            target_models: vec![SONNET.into()],
            priority: 10,
            ..Default::default()
        });
    pool.apply_policy(&cfg);
    assert!(
        lease.commit().is_err(),
        "an unsent grant cannot bypass a new mapping"
    );
}

#[tokio::test]
async fn automatic_capacity_starts_with_only_new_authorized_claude_models() {
    let future = ["claude-opus-9.2", "claude-future-7"];
    let mut cfg = capacity_defaults();
    cfg.api_key[0].allowed_models = vec![future[0].into(), future[1].into(), GPT.into()];
    let (pool, accounts) = takeover(&cfg).await;
    pool.validate_policy(&cfg).unwrap();
    for model in future {
        let request = RouteRequest {
            source: model.into(),
            ..default_transfer()
        };
        let lease = routed(&pool, &accounts, model, &request).await.unwrap();
        assert!(lease.transferred());
    }
    let denied = pool
        .preview_route(OPUS, &all_ids(&accounts), &default_transfer())
        .await;
    assert!(!denied.transferred && !denied.visible, "{denied:?}");
}

fn temporary_fallback() -> crosslane_core::config::ModelMappingRule {
    crosslane_core::config::ModelMappingRule {
        name: "temporary".into(),
        kind: "fallback".into(),
        source_models: vec![OPUS.into()],
        target_models: vec!["gpt-5.6-terra".into()],
        ..Default::default()
    }
}

#[tokio::test]
async fn default_capacity_can_recover_after_a_temporary_fallback_override() {
    let mut cfg = capacity_defaults();
    let (pool, accounts) = takeover(&cfg).await;
    let route = RouteRequest {
        capacity_routing: true,
        ..default_transfer()
    };
    let first = routed(&pool, &accounts, OPUS, &route).await.unwrap();
    assert!(first.transferred());
    cfg.model_mapping.push(temporary_fallback());
    pool.apply_policy(&cfg);
    assert_eq!(first.commit(), Err(PoolError::RouteChanged));
    drop(first);
    let temporary = RouteRequest {
        capacity_routing: true,
        failover: Some("temporary".into()),
        target: Some("gpt-5.6-terra".into()),
        ..default_transfer()
    };
    for request in [&route, &temporary] {
        assert!(
            !pool
                .preview_route(OPUS, &all_ids(&accounts), request)
                .await
                .transferred
        );
    }

    cfg.model_mapping.clear();
    pool.apply_policy(&cfg);
    assert_capacity_requires_fresh_rounds(&pool, &accounts, &route);
}

#[tokio::test]
async fn a_temporary_fallback_cannot_hide_a_revoked_source_or_target() {
    use super::super::policy::{PlanMode, Request};

    for retained in [OPUS, GPT] {
        let mut cfg = capacity_defaults();
        // A positive catalog can also trigger overflow before a seat is staffed.
        cfg.pool.capacity_failover.partial_mode = crosslane_core::config::PartialMode::Off;
        let (pool, accounts) = takeover(&cfg).await;
        let route = RouteRequest {
            capacity_routing: true,
            ..default_transfer()
        };
        let first = routed(&pool, &accounts, OPUS, &route).await.unwrap();
        assert!(first.transferred());
        drop(first);
        cfg.model_mapping.push(temporary_fallback());
        pool.apply_policy(&cfg);
        cfg.api_key[0].allowed_models = vec![retained.into(), "gpt-5.6-terra".into()];
        pool.apply_policy(&cfg);
        cfg.api_key[0].allowed_models.clear();
        cfg.model_mapping.clear();
        pool.apply_policy(&cfg);

        // Reinstalling the old ACL must not erase the intervening revocation.
        // A new positive observation and two subsequent rounds can recover it.
        let mut live = lock(&pool.scheduler.live);
        let policy = live.policy.clone();
        let cfg = policy.pool.untagged.as_ref().unwrap();
        let now = scheduling_time_ms();
        for (seconds, positive, expected) in [
            (1, false, false),
            (8, false, false),
            (9, true, false),
            (10, false, false),
            (17, false, true),
        ] {
            let at = now + seconds * 1_000;
            for (i, a) in accounts.iter().enumerate() {
                let key = live.inventory[&a.id].key.clone();
                let mut models = vec![GPT.into()];
                if positive && i == 0 {
                    models.push(OPUS.into());
                }
                assert!(live.persistent.catalog.record(
                    &key,
                    &cfg.catalog,
                    CatalogSample::upstream(at - 1, at, models).in_round(at),
                ));
            }
            let req = Request::new(&live, OPUS, &route, None, &HashSet::new());
            let rows = live.inventory(at, false);
            let input = live
                .plan(&req, &rows, at, PlanMode::Dispatch)
                .unwrap()
                .transfer
                .unwrap();
            let decision = live.persistent.failover.evaluate(cfg, at, &input);
            assert_eq!(
                decision.allowed, expected,
                "{retained} +{seconds}s {decision:?}"
            );
        }
    }
}

#[tokio::test]
async fn automatic_capacity_reactivation_retains_approval_while_waiting_for_new_evidence() {
    let cfg = capacity_defaults();
    let (pool, accounts) = takeover(&cfg).await;
    let lease = routed(&pool, &accounts, OPUS, &default_transfer())
        .await
        .unwrap();
    assert!(lease.transferred());
    drop(lease);
    let mut off = cfg.clone();
    off.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe;
    pool.apply_policy(&off);
    pool.apply_policy(&cfg);
    pool.reconcile_schedule().await;
    assert_capacity_requires_fresh_rounds(&pool, &accounts, &default_transfer());
}

fn assert_capacity_requires_fresh_rounds(
    pool: &AccountPool,
    accounts: &[Account],
    route: &RouteRequest,
) {
    let mut live = lock(&pool.scheduler.live);
    let cfg = live.policy.clone();
    let now = scheduling_time_ms();
    let request = super::super::policy::Request::new(&live, OPUS, route, None, &HashSet::new());
    assert!(!live.preview(&request, now).0.transferred);
    for at in [now + 1_000, now + 8_000] {
        for a in accounts {
            let key = live.inventory[&a.id].key.clone();
            assert!(live.persistent.catalog.record(
                &key,
                &cfg.pool.untagged.as_ref().unwrap().catalog,
                CatalogSample::upstream(at - 1, at, vec![GPT.into()]).in_round(at)
            ));
        }
        let (preview, _) = live.preview(&request, at + 1);
        assert_eq!(preview.transferred, at == now + 8_000, "{preview:?}");
    }
}

#[tokio::test]
async fn automatic_capacity_reload_persists_the_active_incident() {
    let cfg = capacity_defaults();
    let dir = tempfile::tempdir().unwrap();
    let accounts = vec![account("a")];
    let pool = AccountPool::new_persistent(accounts.clone(), &cfg, dir.path()).unwrap();
    let now = scheduling_time_ms();
    for at in [now - 10_000, now - 10] {
        sample(&pool, &accounts[0], &[GPT], at);
    }
    pool.reconcile_schedule().await;
    let lease = routed(&pool, &accounts, OPUS, &default_transfer())
        .await
        .unwrap();
    assert!(lease.transferred());
    drop(lease);
    lock(&pool.scheduler.live).changed();
    pool.prepare_policy(&cfg).await.unwrap();
    drop(pool);
    let (_writer, read) = Store::open(dir.path(), false).unwrap();
    let (_, state) = read.unwrap();
    assert_eq!(
        state.failover.snapshot(scheduling_time_ms()).scopes.len(),
        1
    );
}

#[tokio::test]
async fn automatic_capacity_can_activate_after_confirmed_claude_loss() {
    let cfg = capacity_defaults();
    let mut observe = cfg.clone();
    observe.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe;
    let a = account("a");
    let pool = AccountPool::new(vec![a.clone()], observe.pool.clone());
    pool.apply_policy(&observe);
    let now = scheduling_time_ms();
    sample(&pool, &a, &[OPUS, GPT], now - 50_000);
    sample(&pool, &a, &[GPT], now - 30_000);
    pool.reconcile_schedule().await;
    assert!(pool.validate_policy(&cfg).is_err());
    sample(&pool, &a, &[GPT], now - 10);
    pool.reconcile_schedule().await;
    assert!(pool.validate_policy(&failover_config(4)).is_err());
    pool.validate_policy(&cfg).unwrap();
    pool.apply_policy(&cfg);
    let lease = routed(&pool, &[a], OPUS, &default_transfer())
        .await
        .unwrap();
    assert!(lease.transferred());
}

#[tokio::test]
async fn automatic_capacity_uses_account_tags_for_selected_services() {
    let mut cfg = capacity_defaults();
    cfg.proxy_service[0].account_tag = Some(ServiceAccountTags::One("team".into()));
    let policy = cfg.pool.untagged.as_mut().unwrap();
    policy.scope = SchedulingScope::Selected;
    policy.tags = vec!["prod".into()];
    let a = tagged("shared", &["prod", "team"]);
    let mut accounts = vec![a.clone(), tagged("outside", &["team"])];
    let pool = AccountPool::new(accounts.clone(), cfg.pool.clone());
    pool.apply_policy(&cfg);
    assert!(!pool.service_fully_scheduled(&cfg.proxy_service[0]));
    accounts[1].enabled = false;
    pool.replace_accounts(accounts.clone()).await;
    assert!(pool.service_fully_scheduled(&cfg.proxy_service[0]));
    let now = scheduling_time_ms();
    for at in [now - 10_000, now - 10] {
        sample(&pool, &a, &[GPT], at);
    }
    pool.reconcile_schedule().await;
    let lease = routed(&pool, &accounts, OPUS, &default_transfer())
        .await
        .unwrap();
    assert!(lease.transferred());
}

#[tokio::test]
async fn automatic_grant_rechecks_the_service_boundary_before_send() {
    for transferred in [false, true] {
        let mut cfg = capacity_defaults();
        cfg.proxy_service[0].account_ids.push("outside".into());
        cfg.model_mapping
            .push(crosslane_core::config::ModelMappingRule {
                name: "old".into(),
                source_models: vec!["claude*".into()],
                target_models: vec![GPT.into()],
                ..Default::default()
            });
        let (pool, mut accounts) = if transferred {
            takeover(&cfg).await
        } else {
            seeded(&cfg, 2, 1).await
        };
        let service = &cfg.proxy_service[0];
        assert!(pool.service_fully_scheduled(service));
        let route = RouteRequest {
            capacity_routing: true,
            ..default_transfer()
        };
        let lease = routed(&pool, &accounts, OPUS, &route).await.unwrap();
        assert_eq!(lease.transferred(), transferred);
        // A newly imported manual member is absent from the frozen request IDs.
        accounts.push(tagged("outside", &["private"]));
        pool.replace_accounts(accounts).await;
        assert!(!pool.service_fully_scheduled(service));
        assert_eq!(
            lease.commit(),
            Err(PoolError::RouteChanged),
            "transfer={transferred}"
        );
    }
}

#[tokio::test]
async fn legacy_wildcard_is_rechecked_when_a_service_becomes_fully_managed() {
    for eligible in [false, true] {
        let mut cfg = capacity_defaults();
        cfg.proxy_service[0].account_ids.push("outside".into());
        cfg.model_mapping
            .push(crosslane_core::config::ModelMappingRule {
                name: "old".into(),
                source_models: vec!["claude*".into()],
                target_models: vec![GPT.into()],
                ..Default::default()
            });
        let (pool, accounts) = seeded(&cfg, 2, 1).await;
        let mut mixed = accounts.clone();
        mixed.push(tagged("outside", &["private"]));
        pool.replace_accounts(mixed).await;
        let service = &cfg.proxy_service[0];
        assert!(!pool.service_fully_scheduled(service));
        let route = RouteRequest {
            capacity_eligible: eligible,
            legacy_mapping: Some("old".into()),
            ..request("svc", OPUS)
        };
        let lease = routed(&pool, &accounts, GPT, &route).await.unwrap();
        pool.replace_accounts(accounts).await;
        assert!(pool.service_fully_scheduled(service));
        if eligible {
            assert_eq!(lease.commit(), Err(PoolError::RouteChanged));
        } else {
            lease.commit().unwrap();
        }
    }
}

#[tokio::test]
async fn gpt_only_activation_requires_a_reachable_winning_mapping() {
    use crosslane_core::config::ModelMappingRule;
    let mut cfg = capacity_defaults();
    cfg.model_mapping = vec![
        ModelMappingRule {
            name: "all-to-sonnet".into(),
            source_models: vec!["claude*".into()],
            target_models: vec![SONNET.into()],
            ..Default::default()
        },
        ModelMappingRule {
            name: "unavailable-backup".into(),
            kind: "fallback".into(),
            source_models: vec!["claude-sonnet*".into()],
            target_models: vec!["gpt-5.6-terra".into()],
            ..Default::default()
        },
        ModelMappingRule {
            name: "shadowed".into(),
            source_models: vec![OPUS.into()],
            target_models: vec!["claude-next-7".into()],
            priority: 1,
            ..Default::default()
        },
    ];
    let mut observe = cfg.clone();
    observe.pool.untagged.as_mut().unwrap().mode = UntaggedMode::Observe;
    let (pool, _) = takeover(&observe).await;
    assert!(
        pool.validate_policy(&cfg).is_err(),
        "no request can use the ready default target"
    );
    cfg.model_mapping[2].priority = -1;
    pool.validate_policy(&cfg).unwrap();
    cfg.api_key[0].allowed_models = vec!["claude-next*".into(), GPT.into()];
    assert!(
        pool.validate_policy(&cfg).is_err(),
        "the only viable rewrite requires access to Opus"
    );
}
