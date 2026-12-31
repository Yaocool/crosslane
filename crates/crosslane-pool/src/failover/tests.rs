use super::*;
use crate::catalog::{Catalog, CatalogSample, ProofStatus};
use crosslane_core::config::{
    FailoverWhen, PartialFailoverConfig, PartialMode, PartialTrigger, UntaggedMode,
};

const SOURCE: &str = "claude-opus-5";
const SECOND: &str = "claude-sonnet-5";
const TARGET: &str = "gpt-5.6-sol";
const START: u64 = 10_000;

fn settings() -> UntaggedConfig {
    let mut cfg = UntaggedConfig {
        mode: UntaggedMode::Enforce,
        ..Default::default()
    };
    cfg.claude.failover.push(FailoverConfig {
        name: "fallback".into(),
        enabled: true,
        service_ids: vec!["first".into(), "second".into()],
        api_key_ids: vec!["a".into(), "b".into()],
        source_models: vec![SOURCE.into(), SECOND.into()],
        when: FailoverWhen::ClaudeGroupEmpty,
        target_mapping: "sol".into(),
        quality: Some(FailoverQualityConfig {
            accepted: true,
            max_ttft_ms: 1000,
            max_idle_ms: 2000,
            max_duration_ms: 30_000,
            min_success_rate: 0.90,
            cost_ratio: 1.0,
        }),
        partial: PartialFailoverConfig {
            mode: PartialMode::Overflow,
            triggers: vec![PartialTrigger::MemberLoss, PartialTrigger::SustainedLoad],
            allow_zero_on_duty: true,
            ..Default::default()
        },
        ..Default::default()
    });
    cfg.transfer_target.push(TransferTargetConfig {
        model: TARGET.into(),
        ..Default::default()
    });
    cfg
}

fn present(at: u64) -> Proof {
    Proof {
        status: ProofStatus::Present,
        scope_size: 3,
        confirmed: 3,
        seen_claude: true,
        first_positive_ms: Some(at),
        last_positive_ms: Some(at),
        ..Default::default()
    }
}

fn absent(at: u64) -> Proof {
    Proof {
        status: ProofStatus::Absent,
        scope_size: 3,
        confirmed: 3,
        seen_claude: true,
        started_ms: Some(at - 6000),
        finished_ms: Some(at),
        valid_until_ms: Some(at + 900_000),
        ..Default::default()
    }
}

fn input() -> TransferInput {
    TransferInput {
        attempt: Attempt {
            root: 1,
            service: "first".into(),
            key: "a".into(),
            model: SOURCE.into(),
            class: "messages:short".into(),
            streaming: true,
            ..Default::default()
        },
        rule: "fallback".into(),
        target: TARGET.into(),
        scope_version: 7,
        proof: present(1),
        eligible: true,
        arrived_ms: START,
        available_identities: vec!["x".into(), "y".into()],
        target_identities: vec!["x".into(), "y".into()],
        demand: 50,
        capacity: 44,
        stable_capacity: 44,
        member_loss: true,
        ..Default::default()
    }
}

fn full() -> TransferInput {
    TransferInput {
        capacity: 0,
        stable_capacity: 0,
        proof: absent(START),
        ..input()
    }
}

#[test]
fn wildcard_capacity_does_not_track_unknown_names_while_claude_is_present() {
    let mut cfg = settings();
    cfg.claude.failover[0].automatic = true;
    cfg.claude.failover[0].source_models = vec!["claude*".into()];
    let mut ctrl = Failover::default();
    let mut q = full();
    q.proof = present(START);
    q.attempt.model = "claude-new-7".into();
    assert!(!ctrl.evaluate(&cfg, START, &q).allowed);
    assert!(ctrl.tracked_bindings(&q.rule).is_empty());
    q.proof = absent(START);
    assert!(ctrl.evaluate(&cfg, START, &q).allowed);
    assert_eq!(ctrl.tracked_bindings(&q.rule)[0].2, [q.attempt.model]);
}

#[test]
fn model_recheck_uses_the_earliest_live_exact_proof_in_the_binding() {
    use ProofStatus::{Pending, Present};

    let mut cfg = settings();
    let mut ctrl = Failover::default();
    let mut q = full();
    q.background = true;
    q.eligible = false;
    q.group_status = Present;
    q.proof = Proof {
        status: Pending,
        pending_since_ms: Some(START),
        ..present(START - 100)
    };
    let anchor = |c: &Failover| c.pending_model_recheck("fallback", "first", "a");
    // A shared authority with the same prefix has no exact-model proof.
    ctrl.evaluate(&cfg, START, &q);
    assert_eq!(anchor(&ctrl), None);
    cfg.claude.failover[0].automatic = true;
    ctrl.evaluate(&cfg, START, &q);
    assert_eq!(anchor(&ctrl), Some(START));
    assert_eq!(ctrl.pending_model_recheck("other", "first", "a"), None);
    assert_eq!(ctrl.pending_model_recheck("fallback", "second", "a"), None);
    assert_eq!(ctrl.pending_model_recheck("fallback", "first", "b"), None);

    q.attempt.model = SECOND.into();
    q.proof.pending_since_ms = Some(START - 1);
    ctrl.evaluate(&cfg, START, &q);
    assert_eq!(anchor(&ctrl), Some(START - 1));
    ctrl.invalidate_binding(START, "first", "a", "fallback", Some(SECOND), true);
    assert_eq!(anchor(&ctrl), Some(START));

    q.attempt.model = SOURCE.into();
    for (group, status, seen, at) in [
        (Pending, Pending, true, Some(START)),
        (Present, Present, true, Some(START)),
        (Present, Pending, false, Some(START)),
        (Present, Pending, true, None),
    ] {
        q.group_status = group;
        q.proof.status = status;
        q.proof.seen_claude = seen;
        q.proof.pending_since_ms = at;
        ctrl.evaluate(&cfg, START, &q);
        assert_eq!(anchor(&ctrl), None);
    }
}

fn send(ctrl: &mut Failover, cfg: &UntaggedConfig, q: &TransferInput, id: u64, now: u64) {
    let mut q = q.clone();
    q.attempt.root = id;
    q.arrived_ms = now;
    let d = ctrl.reserve(cfg, now, &q, id, "x");
    assert!(d.allowed, "reserve {id}: {d:?}");
    assert!(ctrl.commit(cfg, now, &q, id), "commit {id}");
}

fn add(
    ctrl: &mut Failover,
    cfg: &UntaggedConfig,
    id: u64,
    at: u64,
    model: &str,
    identity: &str,
) -> Attempt {
    let a = Attempt {
        root: id,
        model: model.into(),
        identity: identity.into(),
        arrived_ms: at,
        ..input().attempt
    };
    ctrl.track(cfg, at, id, a.clone());
    a
}

fn complete(ctrl: &mut Failover, cfg: &UntaggedConfig, id: u64, at: u64) {
    ctrl.progress(id, at);
    ctrl.finish(cfg, at, id, Outcome::Success);
}

#[test]
fn insufficient_proof_and_pure_gpt_boot_are_distinct() {
    let mut c = Failover::default();
    let mut cfg = settings();
    let mut q = full();
    q.proof.seen_claude = false;
    assert!(!c.evaluate(&cfg, START, &q).allowed);
    cfg.claude.failover[0].allow_empty_start = true;
    assert!(c.evaluate(&cfg, START, &q).allowed);
    for proof in [
        Proof::default(),
        Proof {
            confirmed: 1,
            ..absent(START)
        },
        Proof {
            valid_until_ms: Some(START),
            ..absent(START)
        },
        Proof {
            status: ProofStatus::Pending,
            ..absent(START)
        },
    ] {
        let mut c = Failover::default();
        q.proof = proof;
        assert!(!c.evaluate(&cfg, START, &q).allowed);
    }
}

#[test]
fn catalog_real_rounds_trigger_full_then_haiku_only_starts_single_grace() {
    let mut cfg = settings();
    cfg.claude.failover[0].partial.quality_window_seconds = 1200;
    let mut c = Failover::default();
    let mut q = full();
    let mut catalog = Catalog::default();
    let ids = vec!["a".to_string(), "x".to_string()];
    let mut apply = |first: u64, claude: &str| {
        for id in &ids {
            let name = if id == "a" { claude } else { TARGET };
            assert!(catalog.record(
                id,
                &cfg.catalog,
                CatalogSample::upstream(first, first + 10, vec![name.into()])
            ));
        }
        catalog.proof(&ids, &cfg.catalog, &cfg.claude.failover[0], first + 10)
    };
    q.proof = apply(1, SOURCE);
    assert!(!c.evaluate(&cfg, 11, &q).allowed);
    q.proof = apply(100, TARGET);
    assert!(!c.evaluate(&cfg, 110, &q).allowed);
    q.proof = apply(5110, TARGET);
    let d = c.evaluate(&cfg, 5120, &q);
    assert!(d.allowed);
    assert_eq!(d.path, Some(TransferPath::Full));
    q.proof = apply(6000, "claude-haiku-4.5");
    let d = c.evaluate(&cfg, 6010, &q);
    assert_eq!(d.path, Some(TransferPath::Grace));
    assert_eq!(d.grace_until_ms, Some(306_010));
    q.proof = apply(50_000, "claude-haiku-4.5");
    assert!(c.evaluate(&cfg, 306_009, &q).allowed);
    assert!(!c.evaluate(&cfg, 306_010, &q).allowed);
}

#[test]
fn evidence_shared_by_scan_but_permission_is_per_key_and_member_set() {
    let mut cfg = settings();
    cfg.claude.failover[0].allow_empty_start = true;
    let mut c = Failover::default();
    let mut q = full();
    assert!(c.evaluate(&cfg, START, &q).allowed);
    q.attempt.key = "b".into();
    q.proof = Proof {
        status: ProofStatus::Unknown,
        ..absent(START)
    };
    assert!(!c.evaluate(&cfg, START, &q).allowed);
    q.attempt.key = "a".into();
    q.scope_version += 1;
    q.proof = absent(START + 1);
    assert!(!c.evaluate(&cfg, START + 1, &q).allowed);
    q.proof = absent(START + 8000);
    assert!(!c.evaluate(&cfg, START + 8000, &q).allowed);
    q.proof = present(START + 9000);
    assert!(!c.evaluate(&cfg, START + 9000, &q).allowed);
    q.proof = absent(START + 16_000);
    assert!(c.evaluate(&cfg, START + 16_000, &q).allowed);
}

#[test]
fn unrelated_old_stream_does_not_recover_but_new_primary_success_contradicts_proof() {
    let cfg = settings();
    let mut c = Failover::default();
    let mut q = full();
    add(&mut c, &cfg, 10, START - 100, SOURCE, "a");
    assert!(c.evaluate(&cfg, START, &q).allowed);
    complete(&mut c, &cfg, 10, START + 1);
    assert!(c.evaluate(&cfg, START + 1, &q).allowed);
    add(&mut c, &cfg, 11, START + 2, SOURCE, "a");
    complete(&mut c, &cfg, 11, START + 3);
    assert!(!c.evaluate(&cfg, START + 3, &q).allowed);
    q.proof = absent(START + 6100);
    assert!(c.evaluate(&cfg, START + 6100, &q).allowed);
}

#[test]
fn absolute_deadline_survives_flapping_restarts_and_policy_widening() {
    let mut cfg = settings();
    cfg.claude.failover[0].partial.quality_window_seconds = 1200;
    let mut c = Failover::default();
    let mut q = full();
    assert!(c.evaluate(&cfg, START, &q).allowed);
    q.proof = present(11_000);
    assert_eq!(c.evaluate(&cfg, 12_000, &q).grace_until_ms, Some(311_000));
    q.proof = absent(20_000);
    assert_eq!(c.evaluate(&cfg, 20_000, &q).path, Some(TransferPath::Full));
    q.proof = present(40_000);
    cfg.claude.failover[0].recovery_grace_seconds = 600;
    assert_eq!(c.evaluate(&cfg, 41_000, &q).grace_until_ms, Some(311_000));
    let json = serde_json::to_vec(&c).unwrap();
    let mut saved: Failover = serde_json::from_slice(&json).unwrap();
    saved.restart(310_000);
    assert!(saved.evaluate(&cfg, 310_999, &q).allowed);
    assert!(!saved.evaluate(&cfg, 311_000, &q).allowed);
    q.proof = absent(320_000);
    assert!(saved.evaluate(&cfg, 320_000, &q).allowed);
    q.proof = present(330_000);
    assert!(!saved.evaluate(&cfg, 330_000, &q).allowed);
}

#[test]
fn shortened_grace_cannot_be_extended_and_unknown_observations_suspend_it() {
    let mut cfg = settings();
    let mut c = Failover::default();
    let mut q = full();
    assert!(c.evaluate(&cfg, START, &q).allowed);
    q.proof = present(20_000);
    assert!(c.evaluate(&cfg, 20_000, &q).allowed);
    q.proof.confirmed -= 1;
    assert!(!c.evaluate(&cfg, 25_000, &q).allowed);
    q.proof = present(30_000);
    cfg.claude.failover[0].recovery_grace_seconds = 10;
    c.tick(&cfg, 30_000);
    cfg.claude.failover[0].recovery_grace_seconds = 300;
    let d = c.evaluate(&cfg, 31_000, &q);
    assert_eq!(d.grace_until_ms, Some(30_000));
    assert!(!d.allowed);
}

#[test]
fn activation_requires_budget_quality_authority_and_compatible_request() {
    let mut c = Failover::default();
    let cfg = settings();
    let q = input();
    for f in 0..10 {
        let mut cfg = cfg.clone();
        let mut q = q.clone();
        match f {
            0 => cfg.transfer_target.clear(),
            1 => cfg.claude.failover[0].quality = None,
            2 => cfg.claude.failover[0].quality.as_mut().unwrap().accepted = false,
            3 => cfg.claude.failover[0].quality.as_mut().unwrap().cost_ratio = 2.0,
            4 => q.attempt.service = "other".into(),
            5 => q.attempt.key = "new".into(),
            6 => q.attempt.model = "unknown".into(),
            7 => q.eligible = false,
            8 => q.attempt.class.clear(),
            9 => cfg.claude.failover[0].enabled = false,
            _ => unreachable!(),
        }
        assert!(!c.reserve(&cfg, START, &q, 1, "x").allowed, "case {f}");
        assert_eq!(c.outstanding(TARGET), 0);
    }
}

#[test]
fn observe_and_hold_do_not_implicitly_authorize_partial_traffic() {
    let mut cfg = settings();
    let mut c = Failover::default();
    let q = input();
    cfg.mode = UntaggedMode::Observe;
    let d = c.evaluate(&cfg, START, &q);
    assert!(!d.allowed);
    assert_eq!(c.revision(), 0);
    assert_eq!(d.remaining, 6);
    assert_eq!(
        serde_json::to_string(&c).unwrap(),
        serde_json::to_string(&Failover::default()).unwrap()
    );
    cfg.mode = UntaggedMode::Hold;
    assert!(!c.evaluate(&cfg, START, &q).allowed);
    cfg.claude.failover[0].partial.safe_on_hold = true;
    assert!(c.evaluate(&cfg, START, &q).allowed);
    cfg.claude.failover[0].partial.mode = PartialMode::Observe;
    let projected = c.evaluate(&cfg, START, &q);
    assert!(!projected.allowed);
    assert_eq!(projected.reason, "partial_observe");
    assert_eq!(projected.remaining, 6);
    assert!(c.evaluate(&cfg, START, &full()).allowed);
}

#[test]
fn six_loss_scenarios_and_live_inflight_are_never_double_counted() {
    let cfg = settings();
    let mut c = Failover::default();
    let mut q = input();
    for (seats, gap) in [
        (32, 0),
        (29, 0),
        (22, 6),
        (16, 18),
        (6, 38),
        (3, 44),
        (0, 50),
    ] {
        q.capacity = 2 * seats;
        q.local_vacancy = seats == 0;
        let d = c.evaluate(&cfg, START, &q);
        assert_eq!((d.gap, d.remaining), (gap, gap));
    }
    q = input();
    for id in 1..=4 {
        send(&mut c, &cfg, &q, id, START);
    }
    assert_eq!(c.evaluate(&cfg, START, &q).remaining, 2);
    q.pinned = 46;
    assert!(!c.evaluate(&cfg, START, &q).allowed);
    q.pinned = 40;
    q.capacity = 32;
    assert_eq!(c.evaluate(&cfg, START, &q).remaining, 6);
    q.temporary = 14;
    assert_eq!(c.evaluate(&cfg, START, &q).remaining, 0);
    q.temporary = 0;
    q.free = 1;
    assert!(!c.evaluate(&cfg, START, &q).allowed);
}

#[test]
fn absence_of_on_duty_capacity_alone_cannot_change_models() {
    let cfg = settings();
    let mut c = Failover::default();
    let mut q = input();
    q.capacity = 0;
    assert!(!c.evaluate(&cfg, START, &q).allowed);
    q.local_vacancy = true;
    assert!(c.evaluate(&cfg, START, &q).allowed);
    q.proof.status = ProofStatus::Pending;
    assert!(!c.evaluate(&cfg, START, &q).allowed);
    q.proof = present(1);
    q.member_loss = false;
    assert!(!c.evaluate(&cfg, START, &q).allowed);
    q.capacity = 32;
    assert!(!c.evaluate(&cfg, START, &q).allowed);
    q.member_loss = true;
    q.burst_ready = true;
    assert!(!c.evaluate(&cfg, START, &q).allowed);
    q.burst_ready = false;
    q.shared_blocked = true;
    assert!(!c.evaluate(&cfg, START, &q).allowed);
}

#[test]
fn target_is_shared_by_keys_sources_services_and_modes_with_rolling_costs() {
    let mut cfg = settings();
    cfg.transfer_target[0].max_inflight = 24;
    let mut c = Failover::default();
    let mut q = input();
    for id in 1..=6 {
        send(&mut c, &cfg, &q, id, START);
    }
    q.capacity = 32;
    assert_eq!(c.evaluate(&cfg, START, &q).remaining, 12);
    for id in 7..=18 {
        send(&mut c, &cfg, &q, id, START);
    }
    q.capacity = 12;
    assert_eq!(c.evaluate(&cfg, START, &q).remaining, 6);
    let mut other = full();
    other.attempt.key = "b".into();
    other.attempt.model = SECOND.into();
    other.attempt.service = "second".into();
    for id in 19..=24 {
        send(&mut c, &cfg, &other, id, START);
    }
    assert!(!c.evaluate(&cfg, START, &q).allowed);
    assert_eq!(c.outstanding(TARGET), 24);
    c.finish(&cfg, START, 20, Outcome::Cancelled);
    assert_eq!(c.evaluate(&cfg, START, &q).remaining, 1);
    cfg.transfer_target[0].max_inflight = 10;
    assert!(!c.evaluate(&cfg, START, &other).allowed);
    assert_eq!(c.outstanding(TARGET), 23);
}

#[test]
fn fractional_and_per_rule_limits_apply_on_top_of_physical_budget() {
    let mut cfg = settings();
    cfg.claude.failover[0].partial.max_share = 0.5;
    cfg.claude.failover[0].partial.max_inflight = 26;
    let mut c = Failover::default();
    let mut q = input();
    q.demand = 1;
    q.capacity = 0;
    q.local_vacancy = true;
    assert_eq!(c.evaluate(&cfg, START, &q).remaining, 0);
    q.demand = 50;
    q.capacity = 6;
    assert_eq!(c.evaluate(&cfg, START, &q).remaining, 25);
    for id in 1..=25 {
        send(&mut c, &cfg, &q, id, START);
    }
    q.attempt.key = "b".into();
    assert_eq!(c.evaluate(&cfg, START, &q).remaining, 1);
}

#[test]
fn only_unsent_holds_can_return_tokens_and_only_once() {
    let mut cfg = settings();
    cfg.transfer_target[0].start_burst = 1;
    cfg.transfer_target[0].starts_per_second = 5;
    let mut c = Failover::default();
    let q = input();
    assert!(c.reserve(&cfg, START, &q, 1, "x").allowed);
    assert!(!c.reserve(&cfg, START, &q, 2, "x").allowed);
    c.cancel(1);
    c.cancel(1);
    assert!(c.reserve(&cfg, START, &q, 2, "x").allowed);
    assert!(c.commit(&cfg, START, &q, 2));
    assert!(!c.commit(&cfg, START, &q, 2));
    c.cancel(2);
    assert_eq!(c.outstanding(TARGET), 1);
    c.finish(&cfg, START, 2, Outcome::Failure);
    assert_eq!(c.outstanding(TARGET), 0);
    assert!(!c.evaluate(&cfg, START + 199, &q).allowed);
    assert!(c.evaluate(&cfg, START + 200, &q).allowed);
}

#[test]
fn reservations_revalidate_scope_membership_target_epoch_and_call_shape() {
    for case in 0..7 {
        let cfg = settings();
        let mut c = Failover::default();
        let q = input();
        assert!(c.reserve(&cfg, START, &q, 1, "x").allowed);
        let mut later = q.clone();
        match case {
            0 => later.attempt.key = "b".into(),
            1 => later.target_identities.remove(0).clear(),
            2 => later.eligible = false,
            3 => later.shared_failure = true,
            4 => later.scope_version += 1,
            5 => later.attempt.class = "chat:large".into(),
            6 => later.free = 1,
            _ => unreachable!(),
        }
        assert!(!c.commit(&cfg, START + 5, &later, 1), "case {case}");
        assert_eq!(c.outstanding(TARGET), 0);
    }
}

fn paused_until(c: &Failover, now: u64) -> u64 {
    let s = c.snapshot(now);
    assert_eq!(s.targets[0].status, "paused");
    s.targets[0].retry_at_ms.unwrap()
}

#[test]
fn distinct_root_failures_on_multiple_identities_pause_one_shared_target() {
    let mut c = Failover::default();
    let cfg = settings();
    let q = input();
    c.evaluate(&cfg, START, &q);
    let down = Outcome::Capacity { retry_after_ms: 0 };
    for id in 1..=3 {
        add(&mut c, &cfg, id, START, TARGET, "x");
        c.finish(&cfg, START, id, down);
    }
    assert_eq!(c.snapshot(START).targets[0].status, "warning");
    assert!(c.evaluate(&cfg, START, &q).allowed);
    let mut repeat = add(&mut c, &cfg, 5, START, TARGET, "y");
    c.finish(&cfg, START, 5, Outcome::Local);
    repeat.root = 3;
    c.track(&cfg, START, 6, repeat);
    c.finish(&cfg, START, 6, down);
    assert!(c.evaluate(&cfg, START, &q).allowed);
    add(&mut c, &cfg, 7, START, TARGET, "y");
    c.finish(&cfg, START, 7, down);
    assert!(paused_until(&c, START) >= START + 15_000);
    let mut other = full();
    other.attempt.key = "b".into();
    assert!(!c.evaluate(&cfg, START, &other).allowed);
}

#[test]
fn locally_blocked_transfer_identity_cannot_funnel_the_old_budget_to_the_last_target() {
    let mut c = Failover::default();
    let cfg = settings();
    let mut q = full();
    send(&mut c, &cfg, &q, 1, START);
    c.finish(
        &cfg,
        START + 1,
        1,
        Outcome::Capacity {
            retry_after_ms: 60_000,
        },
    );
    // A transfer-specific failure leaves both rows eligible for native GPT.
    q.attempt.root = 2;
    assert_eq!(c.evaluate(&cfg, START + 2, &q).remaining, 1);
    assert!(!c.reserve(&cfg, START + 2, &q, 2, "x").allowed);
    assert!(c.reserve(&cfg, START + 2, &q, 2, "y").allowed);
    assert!(c.commit(&cfg, START + 2, &q, 2));
    q.attempt.root = 3;
    assert!(!c.evaluate(&cfg, START + 500, &q).allowed);
    c.finish(
        &cfg,
        START + 501,
        2,
        Outcome::Capacity {
            retry_after_ms: 60_000,
        },
    );
    assert!(!c.evaluate(&cfg, START + 502, &q).allowed);
    assert!(paused_until(&c, START + 502) > START + 502);
}

#[test]
fn lost_identity_does_not_shift_old_transfers_to_the_last_target() {
    let mut c = Failover::default();
    let cfg = settings();
    let mut q = full();
    for id in 1..=10 {
        send(&mut c, &cfg, &q, id, START);
    }
    q.available_identities = vec!["y".into()];
    q.target_identities = q.available_identities.clone();
    assert!(!c.evaluate(&cfg, START, &q).allowed);
    assert_eq!(c.outstanding(TARGET), 10);
    for id in 1..=10 {
        complete(&mut c, &cfg, id, START + 200);
    }
    assert_eq!(c.evaluate(&cfg, START + 200, &q).remaining, 1);
    assert_eq!(c.snapshot(START + 200).targets[0].probe_successes, 0);
    q.available_identities.clear();
    assert!(!c.evaluate(&cfg, START + 300, &q).allowed);
    assert!(paused_until(&c, START + 300) > START);
}

#[test]
fn current_shared_fault_invalidates_pending_receipts_not_started_streams() {
    let cfg = settings();
    let mut c = Failover::default();
    let mut q = full();
    send(&mut c, &cfg, &q, 1, START);
    q.attempt.root = 2;
    assert!(c.reserve(&cfg, START, &q, 2, "y").allowed);
    q.shared_failure = true;
    assert!(!c.evaluate(&cfg, START + 100, &q).allowed);
    let until = paused_until(&c, START + 100);
    assert!(!c.commit(&cfg, START + 100, &q, 2));
    assert_eq!(c.outstanding(TARGET), 1);
    complete(&mut c, &cfg, 1, START + 200);
    assert_eq!(paused_until(&c, START + 200), until);
    c.tick(&cfg, until + 1);
    assert_eq!(paused_until(&c, until + 1), until);
    q.shared_failure = false;
    assert_eq!(c.evaluate(&cfg, until + 1, &q).remaining, 1);
}

#[test]
fn sudden_hanging_streams_pause_without_a_single_explicit_upstream_error() {
    let mut c = Failover::default();
    let cfg = settings();
    let q = full();
    for id in 1..=8 {
        send(&mut c, &cfg, &q, id, START);
    }
    for id in 1..=5 {
        complete(&mut c, &cfg, id, START + 100);
    }
    for id in 9..=108 {
        add(&mut c, &cfg, id, START + 1000, TARGET, "x");
    }
    c.tick(&cfg, START + 1001);
    let s = c.snapshot(START + 1001);
    let t = &s.targets[0];
    assert_eq!((t.slow_count, t.slow_total), (3, 8));
    assert_eq!(t.status, "warning");
    c.tick(&cfg, START + 1001);
    assert_eq!(c.snapshot(START + 1001).targets[0].status, "warning");
    // The hundred newer requests are still outside their own first-byte deadline.
    for id in 9..=108 {
        c.finish(&cfg, START + 1002, id, Outcome::Cancelled);
    }
    c.tick(&cfg, START + 2001);
    assert!(paused_until(&c, START + 2001) >= START + 17_001);
    assert_eq!(c.outstanding(TARGET), 3);
}

#[test]
fn early_heartbeat_preserves_the_real_deadline_for_consecutive_slow_samples() {
    let mut controller = Failover::default();
    let cfg = settings();
    for id in 1..=3 {
        send(&mut controller, &cfg, &full(), id, START);
    }
    controller.tick(&cfg, START + 1001);
    let due = controller.next_sample_ms(&cfg).unwrap();
    assert_eq!(due, START + 2001);
    controller.tick(&cfg, due - 1);
    assert_eq!(controller.next_sample_ms(&cfg), Some(due));
    assert_eq!(controller.snapshot(due - 1).targets[0].status, "warning");
    // Removing a target must not leave a permanently overdue wakeup.
    assert!(controller
        .next_sample_ms(&UntaggedConfig::default())
        .is_none());
    controller.tick(&cfg, due);
    assert!(paused_until(&controller, due) > due);
    assert!(controller.next_sample_ms(&cfg).is_none());
}

#[test]
fn idle_and_completion_deadlines_distinguish_progress_from_headers() {
    let cfg = settings();
    for streaming in [true, false] {
        let mut q = full();
        q.attempt.streaming = streaming;
        let mut c = Failover::default();
        for id in 1..=3 {
            send(&mut c, &cfg, &q, id, START);
            if streaming {
                c.progress(id, START + 100);
            }
        }
        let due = START + if streaming { 2101 } else { 30001 };
        c.tick(&cfg, due);
        assert_eq!(c.snapshot(due).targets[0].slow_count, 3);
        c.tick(&cfg, due + 1000);
        paused_until(&c, due + 1000);
    }
    let mut c = Failover::default();
    for id in 1..=3 {
        send(&mut c, &cfg, &full(), id, START);
    }
    for step in 0..25 {
        let now = START + 1000 * step;
        for id in 1..=3 {
            c.progress(id, now);
        }
        c.tick(&cfg, now);
    }
    assert!(c.target_accepting(&cfg, START + 25_000, TARGET));
}

#[test]
fn one_low_volume_hang_blocks_further_pressure_and_recovers_only_after_resolution() {
    let cfg = settings();
    let q = full();
    let mut c = Failover::default();
    send(&mut c, &cfg, &q, 1, START);
    c.tick(&cfg, START + 1100);
    assert_eq!(
        c.snapshot(START + 1100).scopes[0].approval,
        "target_unverified"
    );
    assert!(!c.evaluate(&cfg, START + 1100, &q).allowed);
    complete(&mut c, &cfg, 1, START + 1200);
    c.tick(&cfg, START + 2100);
    assert!(c.evaluate(&cfg, START + 2100, &q).allowed);
}

#[test]
fn real_probe_backoff_doubles_and_rate_never_accumulates_during_pause() {
    let mut cfg = settings();
    cfg.claude.failover[0].partial.quality_window_seconds = 1200;
    let q = full();
    let mut c = Failover::default();
    let mut now = START;
    send(&mut c, &cfg, &q, 1, now);
    c.finish(
        &cfg,
        now,
        1,
        Outcome::Shared {
            retry_after_ms: 40_000,
        },
    );
    for (i, delay) in [40_000, 30_000, 60_000, 120_000, 120_000]
        .into_iter()
        .enumerate()
    {
        let until = paused_until(&c, now);
        assert!((delay..=delay + 1000).contains(&(until - now)));
        assert!(!c.evaluate(&cfg, until - 1, &q).allowed);
        now = until;
        assert_eq!(c.evaluate(&cfg, now, &q).remaining, 1);
        let id = (2 + i) as u64;
        send(&mut c, &cfg, &q, id, now);
        assert!(!c.evaluate(&cfg, now, &q).allowed);
        // A bare HTTP success without useful content is not a successful stream.
        c.finish(&cfg, now, id, Outcome::Success);
    }
}

#[test]
fn only_terminal_successes_from_this_step_can_ramp_the_target() {
    let mut cfg = settings();
    cfg.claude.failover[0].quality.as_mut().unwrap().max_ttft_ms = 10_000;
    let q = full();
    let mut c = Failover::default();
    send(&mut c, &cfg, &q, 1, START);
    c.finish(&cfg, START, 1, Outcome::Shared { retry_after_ms: 0 });
    let t = paused_until(&c, START);
    send(&mut c, &cfg, &q, 2, t);
    c.tick(&cfg, t + 5000);
    assert_eq!(c.snapshot(t + 5000).targets[0].limit, 1);
    complete(&mut c, &cfg, 2, t + 5001);
    c.tick(&cfg, t + 5001);
    assert_eq!(c.snapshot(t + 5001).targets[0].limit, 2);
    send(&mut c, &cfg, &q, 3, t + 5001);
    send(&mut c, &cfg, &q, 4, t + 5001);
    complete(&mut c, &cfg, 3, t + 5100);
    c.tick(&cfg, t + 10_001);
    assert_eq!(c.snapshot(t + 10_001).targets[0].limit, 4);
    complete(&mut c, &cfg, 4, t + 10_002);
    assert_eq!(c.snapshot(t + 10_002).targets[0].probe_successes, 0);
    send(&mut c, &cfg, &q, 5, t + 10_002);
    complete(&mut c, &cfg, 5, t + 10_003);
    c.tick(&cfg, t + 15_001);
    c.tick(&cfg, t + 30_001);
    assert_eq!(c.snapshot(t + 30_001).targets[0].limit, 4);
    send(&mut c, &cfg, &q, 6, t + 30_001);
    complete(&mut c, &cfg, 6, t + 30_010);
    c.tick(&cfg, t + 30_010);
    assert_eq!(c.snapshot(t + 30_010).targets[0].limit, 8);
    c.tick(&cfg, t + 80_010);
    assert_eq!(c.snapshot(t + 80_010).targets[0].limit, 8);
}

#[test]
fn never_force_cross_model_validation_for_expired_low_traffic_quality() {
    let mut cfg = settings();
    let mut c = Failover::default();
    let q = full();
    let now = START + 300_001;
    assert!(c.evaluate(&cfg, START, &q).allowed);
    assert!(!c.evaluate(&cfg, now, &q).allowed);
    cfg.claude.failover[0].allow_recovery_probe = true;
    assert!(
        !c.evaluate(&cfg, now, &q).allowed,
        "probe approval cannot postdate incident"
    );
    let mut c = Failover::default();
    c.evaluate(&cfg, START, &q);
    assert_eq!(c.evaluate(&cfg, now, &q).remaining, 1);
    send(&mut c, &cfg, &q, 1, now);
    assert!(!c.evaluate(&cfg, now, &q).allowed);
    complete(&mut c, &cfg, 1, now + 20);
    assert_eq!(c.evaluate(&cfg, now + 20, &q).remaining, 0);
    assert_eq!(c.evaluate(&cfg, now + 200, &q).remaining, 1);
}

#[test]
fn target_native_queue_pressure_suspends_transfers_without_restricting_native() {
    let mut cfg = settings();
    cfg.claude.failover[0].partial.mode = PartialMode::Adaptive;
    let mut c = Failover::default();
    let mut q = full();
    q.native_waiting = true;
    c.evaluate(&cfg, START, &q);
    assert!(!c.evaluate(&cfg, START + 2000, &q).allowed);
    for id in 1..=100 {
        add(&mut c, &cfg, id, START + 2000, TARGET, "x");
    }
    assert_eq!(c.active.len(), 100);
    assert_eq!(c.outstanding(TARGET), 0);
}

fn prepare_quality(c: &mut Failover, cfg: &UntaggedConfig, q: &TransferInput) {
    let warm = TransferInput {
        member_loss: false,
        sustained_load: false,
        capacity: 64,
        stable_capacity: 64,
        ..q.clone()
    };
    c.evaluate(cfg, START, &warm);
    for i in 0..6 {
        let (model, identity) = if i < 3 { (SOURCE, "a") } else { (TARGET, "x") };
        let attempt = Attempt {
            root: i,
            model: model.into(),
            identity: identity.into(),
            arrived_ms: START,
            ..q.attempt.clone()
        };
        c.track(cfg, START, i, attempt);
    }
    for i in 0..3 {
        complete(c, cfg, i, START + 100);
        complete(c, cfg, i + 3, START + 100);
    }
}

#[test]
fn claude_code_cannot_build_proactive_relief_on_a_mixed_rule() {
    let mut cfg = settings();
    let partial = &mut cfg.claude.failover[0].partial;
    partial.mode = PartialMode::Adaptive;
    partial.min_quality_samples = 3;
    partial.triggers.push(PartialTrigger::CapacityShortage);
    partial.request_classes.push("claude_code".into());
    for (class, expected_extra) in [("messages:short", 2), ("claude_code:short", 0)] {
        let mut c = Failover::default();
        let mut q = input();
        q.attempt.class = class.into();
        q.capacity = 58;
        q.free = 8;
        q.sustained_load = true;
        prepare_quality(&mut c, &cfg, &q);
        c.evaluate(&cfg, START + 200, &q);
        let decision = c.evaluate(&cfg, START + 15_200, &q);
        assert_eq!(decision.extra, expected_extra, "{decision:?}");
        if expected_extra > 0 {
            // A different, overflow-only class without comparable samples
            // cannot erase relief already earned by validated text requests.
            q.attempt.class = "claude_code:long".into();
            let code = c.evaluate(&cfg, START + 15_201, &q);
            assert!(!code.allowed);
            assert_eq!(code.extra, expected_extra, "{code:?}");
            q.background = true;
            q.eligible = false;
            q.attempt.class.clear();
            let refresh = c.evaluate(&cfg, START + 15_202, &q);
            assert_eq!(refresh.extra, expected_extra, "{refresh:?}");
            q.background = false;
            q.eligible = true;
            q.attempt.class = class.into();
            let text = c.evaluate(&cfg, START + 15_203, &q);
            assert!(text.allowed, "{text:?}");
        }
    }
}

#[test]
fn adaptive_relief_waits_for_observed_heat_and_uses_one_bounded_step() {
    let mut cfg = settings();
    let mut c = Failover::default();
    cfg.claude.failover[0].partial.mode = PartialMode::Adaptive;
    cfg.claude.failover[0].partial.min_quality_samples = 3;
    let mut q = input();
    q.sustained_load = true;
    prepare_quality(&mut c, &cfg, &q);
    let now = START + 1000;
    for (elapsed, extra) in [
        (0, 0),
        (14999, 0),
        (15000, 2),
        (19999, 2),
        (20000, 4),
        (25000, 6),
        (30000, 8),
        (35000, 9),
    ] {
        let d = c.evaluate(&cfg, now + elapsed, &q);
        assert_eq!(
            (d.gap, d.extra, d.remaining),
            (6, extra, 6 + extra),
            "{d:?} at {elapsed}"
        );
    }
    for id in 10..25 {
        send(&mut c, &cfg, &q, id, now + 35_000);
    }
    q.capacity = 32;
    let d = c.evaluate(&cfg, now + 45_000, &q);
    assert_eq!((d.gap, d.extra, d.remaining), (18, 0, 3));
    q.frozen = true;
    assert_eq!(c.evaluate(&cfg, now + 90_000, &q).remaining, 3);
}

#[test]
fn adaptive_rollback_cannot_bounce_while_true_gap_is_still_immediate() {
    let mut cfg = settings();
    let mut c = Failover::default();
    cfg.claude.failover[0].partial.mode = PartialMode::Adaptive;
    cfg.claude.failover[0].partial.min_quality_samples = 3;
    let mut q = input();
    q.capacity = 58;
    q.free = 8;
    q.sustained_load = true;
    prepare_quality(&mut c, &cfg, &q);
    let now = START + 200;
    assert!(!c.evaluate(&cfg, now, &q).allowed);
    assert_eq!(c.evaluate(&cfg, now + 15_000, &q).extra, 2);
    assert_eq!(c.evaluate(&cfg, now + 20_000, &q).extra, 4);
    q.sustained_load = false;
    assert_eq!(c.evaluate(&cfg, now + 21_000, &q).extra, 4);
    assert_eq!(c.evaluate(&cfg, now + 80_999, &q).extra, 4);
    assert_eq!(c.evaluate(&cfg, now + 81_000, &q).extra, 2);
    q.sustained_load = true;
    assert_eq!(c.evaluate(&cfg, now + 82_000, &q).extra, 2);
    assert_eq!(c.evaluate(&cfg, now + 132_000, &q).extra, 2);
    q.capacity = 32;
    q.free = 0;
    let d = c.evaluate(&cfg, now + 133_000, &q);
    assert_eq!((d.gap, d.extra, d.remaining), (18, 0, 18));
}

#[test]
fn quality_must_be_comparable_by_class_protocol_and_service_for_relief() {
    let mut cfg = settings();
    let mut c = Failover::default();
    cfg.claude.failover[0].partial.mode = PartialMode::Adaptive;
    cfg.claude.failover[0].partial.min_quality_samples = 3;
    let mut q = input();
    q.sustained_load = true;
    prepare_quality(&mut c, &cfg, &q);
    for case in 0..3 {
        let mut q = q.clone();
        match case {
            0 => q.attempt.streaming = false,
            1 => q.attempt.class = "messages:long".into(),
            _ => q.attempt.service = "second".into(),
        }
        let at = START + 1000 + case * 30_000;
        c.evaluate(&cfg, at, &q);
        let d = c.evaluate(&cfg, at + 20_000, &q);
        assert_eq!((d.gap, d.extra, d.remaining), (6, 0, 6));
    }
    q.sustained_load = false;
    add(&mut c, &cfg, 57, START + 100_000, TARGET, "y");
    c.finish(&cfg, START + 100_001, 57, Outcome::Failure);
    assert_eq!(
        c.evaluate(&cfg, START + 100_002, &q).reason,
        "quality_unverified"
    );
}

#[test]
fn full_to_partial_requires_explicit_preapproval_true_source_success_and_new_arrival() {
    for (early, success, bound_by_share) in [
        (false, true, false),
        (true, false, false),
        (true, true, false),
        (true, true, true),
    ] {
        let mut cfg = settings();
        cfg.claude.failover[0].recovery_grace_seconds = 180;
        cfg.claude.failover[0].partial.resume_after_full = early;
        if bound_by_share {
            cfg.claude.failover[0].partial.max_share = 0.08;
        } else {
            cfg.claude.failover[0].partial.max_inflight = 4;
        }
        let mut c = Failover::default();
        let mut q = input();
        q.capacity = 64;
        q.stable_capacity = 64;
        q.member_loss = false;
        c.evaluate(&cfg, START - 1000, &q);
        for id in 1..=3 {
            send(&mut c, &cfg, &full(), id, START);
        }
        cfg.claude.failover[0].partial.resume_after_full = true;
        cfg.claude.failover[0].partial.max_inflight = 50;
        cfg.claude.failover[0].partial.max_share = 1.0;
        q.proof = present(START + 100);
        q.capacity = 12;
        q.stable_capacity = 12;
        q.member_loss = true;
        assert_eq!(
            c.evaluate(&cfg, START + 100, &q).path,
            Some(TransferPath::Grace)
        );
        add(&mut c, &cfg, 100, START + 200, SOURCE, "a");
        if success {
            complete(&mut c, &cfg, 100, START + 300)
        } else {
            c.finish(&cfg, START + 300, 100, Outcome::Success);
        }
        c.evaluate(&cfg, START + 301, &q);
        c.evaluate(&cfg, START + 120_301, &q);
        let end = START + 180_100;
        assert!(!c.evaluate(&cfg, end, &q).allowed, "old arrival");
        q.arrived_ms = end + 1;
        let d = c.evaluate(&cfg, end + 1, &q);
        assert_eq!(d.allowed, early && success, "{d:?}");
        if d.allowed {
            assert_eq!(d.path, Some(TransferPath::Resume));
            assert_eq!(d.remaining, 1);
            q.stable_capacity = 0;
            q.local_vacancy = true;
            assert!(!c.evaluate(&cfg, end + 2, &q).allowed);
        }
    }
}

#[test]
fn restored_source_cannot_reopen_partial_mode_on_same_incident_flicker() {
    let cfg = settings();
    let mut c = Failover::default();
    c.evaluate(&cfg, START, &full());
    let mut q = input();
    q.proof = present(START + 1);
    q.member_loss = false;
    q.capacity = 64;
    q.stable_capacity = 64;
    c.evaluate(&cfg, START + 2, &q);
    add(&mut c, &cfg, 300, START + 3, SOURCE, "a");
    complete(&mut c, &cfg, 300, START + 4);
    c.evaluate(&cfg, START + 5, &q);
    c.evaluate(&cfg, START + 120_005, &q);
    let mut dropped = input();
    dropped.proof = q.proof;
    assert!(!c.evaluate(&cfg, START + 120_006, &dropped).allowed);
    dropped.attempt.model = SECOND.into();
    assert_eq!(
        c.evaluate(&cfg, START + 120_007, &dropped).path,
        Some(TransferPath::Grace)
    );
}

#[test]
fn a_late_primary_from_an_earlier_return_cannot_close_a_flapping_incident() {
    let mut cfg = settings();
    cfg.claude.failover[0].source_models.truncate(1);
    cfg.claude.failover[0].partial.quality_window_seconds = 1200;
    let mut c = Failover::default();
    assert!(c.evaluate(&cfg, START, &full()).allowed);
    let mut q = input();
    q.proof = present(START + 100);
    q.capacity = 64;
    q.stable_capacity = 64;
    q.member_loss = false;
    let deadline = c.evaluate(&cfg, START + 100, &q).grace_until_ms;
    add(&mut c, &cfg, 40, START + 200, SOURCE, "a");
    let again = TransferInput {
        proof: absent(START + 10_000),
        ..full()
    };
    assert_eq!(
        c.evaluate(&cfg, START + 10_000, &again).path,
        Some(TransferPath::Full)
    );
    q.proof = present(START + 11_000);
    assert_eq!(
        c.evaluate(&cfg, START + 11_000, &q).grace_until_ms,
        deadline
    );
    complete(&mut c, &cfg, 40, START + 12_000);
    c.evaluate(&cfg, START + 12_001, &q);
    let still_open = c.evaluate(&cfg, START + 132_001, &q);
    assert_eq!(still_open.path, Some(TransferPath::Grace));
    assert_eq!(still_open.grace_until_ms, deadline);
    add(&mut c, &cfg, 41, START + 133_000, SOURCE, "a");
    complete(&mut c, &cfg, 41, START + 134_000);
    c.evaluate(&cfg, START + 134_001, &q);
    assert_eq!(
        c.evaluate(&cfg, START + 254_001, &q).reason,
        "incident_closed"
    );
}

#[test]
fn late_older_success_cannot_replace_newer_source_loss() {
    let cfg = settings();
    let mut c = Failover::default();
    let mut q = input();
    c.evaluate(&cfg, START, &full());
    q.proof = present(START + 100);
    q.stable_capacity = 64;
    c.evaluate(&cfg, START + 100, &q);
    add(&mut c, &cfg, 100, START + 200, SOURCE, "a");
    add(&mut c, &cfg, 101, START + 300, SOURCE, "a");
    c.finish(
        &cfg,
        START + 350,
        101,
        Outcome::Capacity { retry_after_ms: 0 },
    );
    complete(&mut c, &cfg, 100, START + 400);
    c.evaluate(&cfg, START + 500, &q);
    assert_eq!(
        c.evaluate(&cfg, START + 150_000, &q).path,
        Some(TransferPath::Grace)
    );
}

#[test]
fn same_model_retry_window_is_shared_per_service_and_paced_globally() {
    let cfg = settings();
    let mut c = Failover::default();
    for id in 1..=39 {
        let a = Attempt {
            root: id,
            key: if id <= 20 { "a".into() } else { "b".into() },
            ..input().attempt
        };
        c.track(&cfg, START, id, a);
        c.finish(&cfg, START, id, Outcome::Local);
    }
    let mut a = Attempt {
        root: 1,
        retry: true,
        ..input().attempt
    };
    assert!(c.retry_allowed(&cfg, START, &a));
    assert!(!c.retry_allowed(&cfg, START + 200, &a));
    a.root = 2;
    assert!(!c.retry_allowed(&cfg, START + 200, &a));
    add(&mut c, &cfg, 40, START + 200, SOURCE, "a");
    assert!(c.retry_allowed(&cfg, START + 200, &a));
    for id in 41..=60 {
        add(&mut c, &cfg, id, START + 200, SOURCE, "a");
    }
    a.root = 3;
    assert!(!c.retry_allowed(&cfg, START + 399, &a));
    assert!(c.retry_allowed(&cfg, START + 400, &a));
    a.root = 4;
    assert!(!c.retry_allowed(&cfg, START + 60_000, &a));
}

#[test]
fn recent_continuous_loss_and_restart_never_refill_retry_budget() {
    let cfg = settings();
    let mut c = Failover::default();
    let q = TransferInput {
        last_loss_ms: Some(START),
        ..input()
    };
    c.evaluate(&cfg, START, &q);
    for id in 1..=20 {
        add(&mut c, &cfg, id, START, SOURCE, "a");
        c.finish(&cfg, START, id, Outcome::Local);
    }
    let a = Attempt {
        root: 1,
        retry: true,
        ..q.attempt
    };
    assert!(!c.retry_allowed(&cfg, START + 9999, &a));
    assert!(c.retry_allowed(&cfg, START + 10_000, &a));
    let mut saved: Failover = serde_json::from_slice(&serde_json::to_vec(&c).unwrap()).unwrap();
    saved.restart(START + 11_000);
    assert!(!saved.retry_allowed(&cfg, START + 12_000, &a));
    assert!(!saved.retry_allowed(&cfg, START + 12_000, &Attempt { root: 2, ..a }));
}

#[test]
fn reactivation_requires_two_rounds_started_after_real_reapproval() {
    for mode in ["removed", "disabled", "key_changed", "observe", "retagged"] {
        let mut cfg = settings();
        cfg.claude.failover[0].allow_empty_start = true;
        let mut c = Failover::default();
        let mut q = full();
        q.proof.seen_claude = false;
        assert!(c.evaluate(&cfg, START, &q).allowed);
        let mut inactive = cfg.clone();
        match mode {
            "removed" => inactive.claude.failover.clear(),
            "disabled" => inactive.claude.failover[0].enabled = false,
            "key_changed" => inactive.claude.failover[0].api_key_ids = vec!["b".into()],
            "observe" => inactive.mode = UntaggedMode::Observe,
            "retagged" => q.scope_version += 1,
            _ => unreachable!(),
        }
        c.tick(&inactive, START + 1);
        c.tick(&cfg, START + 5000);
        q.proof = absent(START + 9000);
        q.proof.seen_claude = false;
        assert!(!c.evaluate(&cfg, START + 9000, &q).allowed, "{mode}");
        q.proof = absent(START + 11_000);
        q.proof.seen_claude = false;
        assert_eq!(
            c.evaluate(&cfg, START + 11_100, &q).allowed,
            matches!(mode, "removed" | "disabled"),
            "{mode}"
        );
    }
}

#[test]
fn old_stream_does_not_contradict_a_newer_pair_of_rounds() {
    let cfg = settings();
    let mut c = Failover::default();
    let mut q = full();
    c.evaluate(&cfg, START, &q);
    add(&mut c, &cfg, 100, START + 10, SOURCE, "a");
    q.proof = absent(START + 7000);
    c.evaluate(&cfg, START + 7000, &q);
    complete(&mut c, &cfg, 100, START + 7010);
    assert!(c.evaluate(&cfg, START + 7011, &q).allowed);
}

#[test]
fn time_rollback_blocks_reuse_of_grace_and_restarts_need_fresh_evidence() {
    let cfg = settings();
    let mut c = Failover::default();
    let mut q = full();
    c.evaluate(&cfg, START, &q);
    q.proof = present(START + 10);
    c.evaluate(&cfg, START + 10, &q);
    assert_eq!(c.evaluate(&cfg, START, &q).reason, "clock_rollback");
    c.restart(START);
    assert!(!c.evaluate(&cfg, START + 1000, &q).allowed);
    assert_eq!(c.snapshot(START + 1000).scopes[0].grace_until_ms, None);
    let mut c = Failover::default();
    let mut q = input();
    q.proof = present(START + 100);
    q.stable_capacity = 64;
    c.evaluate(&cfg, START, &full());
    c.evaluate(&cfg, START + 100, &q);
    add(&mut c, &cfg, 1, START + 200, SOURCE, "a");
    complete(&mut c, &cfg, 1, START + 250);
    c.evaluate(&cfg, START + 300, &q);
    c.restart(START + 115_000);
    assert_eq!(
        c.evaluate(&cfg, START + 120_300, &q).path,
        Some(TransferPath::Grace)
    );
}

#[test]
fn sparse_passive_signals_only_authorize_one_trial_after_quality_expires() {
    let cfg = settings();
    let mut c = Failover::default();
    let q = full();
    c.evaluate(&cfg, START, &q);
    let now = START + 300_001;
    add(&mut c, &cfg, 15, now, TARGET, "x");
    complete(&mut c, &cfg, 15, now + 1);
    assert_eq!(c.evaluate(&cfg, now + 1, &q).remaining, 1);
    send(&mut c, &cfg, &q, 1, now + 1);
    assert!(!c.evaluate(&cfg, now + 1, &q).allowed);
    complete(&mut c, &cfg, 1, now + 2);
    assert_eq!(c.evaluate(&cfg, now + 500, &q).remaining, 1);
    assert_eq!(c.evaluate(&cfg, now + 5001, &q).remaining, 2);
}

#[test]
fn changing_identity_does_not_renew_quality_or_reuse_old_completions() {
    let cfg = settings();
    let mut c = Failover::default();
    let mut q = input();
    c.evaluate(&cfg, START, &q);
    let now = START + 300_001;
    add(&mut c, &cfg, 15, now, TARGET, "x");
    q.scope_version += 1;
    q.proof = present(now + 1);
    assert!(!c.evaluate(&cfg, now + 1, &q).allowed);
    complete(&mut c, &cfg, 15, now + 2);
    assert!(!c.evaluate(&cfg, now + 2, &q).allowed);
    add(&mut c, &cfg, 16, now + 3, TARGET, "x");
    complete(&mut c, &cfg, 16, now + 4);
    assert_eq!(c.evaluate(&cfg, now + 4, &q).remaining, 1);
}

#[test]
fn sparse_observation_never_resets_another_rules_target_budget() {
    let mut cfg = settings();
    cfg.claude.failover[0].partial.mode = PartialMode::Observe;
    cfg.claude.failover[0].allow_recovery_probe = true;
    let mut c = Failover::default();
    let q = input();
    c.evaluate(&cfg, START, &q);
    let now = START + 300_001;
    assert!(!c.evaluate(&cfg, now, &q).allowed);
    let target = &c.snapshot(now).targets[0];
    assert_eq!(target.status, "healthy");
    assert_eq!(target.limit, 50);
}

#[test]
fn three_failures_remain_correlated_across_individual_account_cooldowns() {
    let cfg = settings();
    let mut c = Failover::default();
    let mut q = full();
    q.available_identities.extend(["z".into(), "w".into()]);
    c.evaluate(&cfg, START, &q);
    for (id, identity) in [(1, "x"), (2, "y"), (3, "z")] {
        add(&mut c, &cfg, id, START, TARGET, identity);
    }
    for (id, identity) in [(1, "x"), (2, "y"), (3, "z")] {
        c.finish(
            &cfg,
            START + id,
            id,
            Outcome::Capacity {
                retry_after_ms: 1000,
            },
        );
        q.available_identities.retain(|i| i != identity);
        q.target_identities.clone_from(&q.available_identities);
        c.evaluate(&cfg, START + id, &q);
        assert_eq!(c.snapshot(START + id).targets[0].failure_count, id as usize);
    }
    let t = paused_until(&c, START + 3);
    assert_eq!(c.evaluate(&cfg, t, &q).remaining, 1);
    assert_eq!(c.snapshot(t).targets[0].failure_count, 0);
}

#[test]
fn inventory_shrink_never_refills_a_spent_token() {
    let mut cfg = settings();
    cfg.transfer_target[0].start_burst = 1;
    let mut c = Failover::default();
    let mut q = full();
    send(&mut c, &cfg, &q, 1, START);
    complete(&mut c, &cfg, 1, START);
    q.available_identities = vec!["x".into()];
    assert!(!c.evaluate(&cfg, START, &q).allowed);
    assert!(!c.evaluate(&cfg, START + 199, &q).allowed);
    assert_eq!(c.evaluate(&cfg, START + 200, &q).remaining, 1);
}

#[test]
fn model_specific_throttle_on_primary_does_not_spread_to_unrelated_target() {
    let cfg = settings();
    let mut c = Failover::default();
    c.evaluate(&cfg, START, &input());
    add(&mut c, &cfg, 1, START, SOURCE, "a");
    c.finish(
        &cfg,
        START + 1,
        1,
        Outcome::Shared {
            retry_after_ms: 40_000,
        },
    );
    assert!(c.evaluate(&cfg, START + 20, &full()).allowed);
}

#[test]
fn retry_can_use_its_own_final_reserved_slot_and_token_once() {
    let mut cfg = settings();
    cfg.transfer_target[0].max_inflight = 1;
    cfg.transfer_target[0].start_burst = 1;
    cfg.claude.failover[0].partial.retry_ratio = 1.0;
    let mut c = Failover::default();
    let mut q = full();
    send(&mut c, &cfg, &q, 1, START);
    c.finish(&cfg, START, 1, Outcome::Failure);
    q.attempt.retry = true;
    assert!(c.reserve(&cfg, START + 200, &q, 2, "y").allowed);
    assert!(!c.target_accepting(&cfg, START + 200, TARGET));
    assert!(c.retry_allowed(&cfg, START + 200, &q.attempt));
    assert!(c.commit(&cfg, START + 200, &q, 2));
    assert!(!c.retry_allowed(&cfg, START + 400, &q.attempt));
}

#[test]
fn observation_and_incomplete_approval_leave_primary_retries_unchanged() {
    let mut cfg = settings();
    let mut c = Failover::default();
    let mut retry = input().attempt;
    retry.retry = true;
    cfg.claude.failover[0].when = FailoverWhen::Never;
    cfg.claude.failover[0].partial.mode = PartialMode::Observe;
    assert!(c.retry_allowed(&cfg, START, &retry));
    cfg.claude.failover[0].partial.mode = PartialMode::Overflow;
    cfg.claude.failover[0].quality = None;
    assert!(c.retry_allowed(&cfg, START, &retry));
    let mut cfg = settings();
    cfg.transfer_target.clear();
    assert!(c.retry_allowed(&cfg, START, &retry));
    cfg.transfer_target.push(TransferTargetConfig {
        model: "gpt-5.6-luna".into(),
        ..Default::default()
    });
    assert_eq!(
        c.evaluate(&cfg, START, &input()).reason,
        "unbudgeted_target"
    );
    assert!(c.retry_allowed(&cfg, START, &retry));
}

#[test]
fn failed_fast_responses_do_not_dilute_nonstream_completion_stalls() {
    let cfg = settings();
    let mut q = full();
    q.attempt.streaming = false;
    let mut c = Failover::default();
    for id in 1..=3 {
        send(&mut c, &cfg, &q, id, START);
    }
    for id in 4..=20 {
        let mut a = q.attempt.clone();
        a.root = id;
        a.model = TARGET.into();
        c.track(&cfg, START + 30_000, id, a);
        c.finish(&cfg, START + 30_001, id, Outcome::Failure);
    }
    c.tick(&cfg, START + 30_001);
    let state = &c.snapshot(START + 30_001).targets[0];
    assert_eq!((state.slow_count, state.slow_total), (3, 3));
    c.tick(&cfg, START + 31_001);
    paused_until(&c, START + 31_001);
}

#[test]
fn closed_latch_never_substitutes_for_current_stable_capacity() {
    let cfg = settings();
    let mut c = Failover::default();
    c.evaluate(&cfg, START, &full());
    let mut first = TransferInput {
        proof: present(START + 1),
        capacity: 64,
        stable_capacity: 64,
        member_loss: false,
        ..input()
    };
    c.evaluate(&cfg, START + 2, &first);
    add(&mut c, &cfg, 300, START + 3, SOURCE, "a");
    complete(&mut c, &cfg, 300, START + 4);
    c.evaluate(&cfg, START + 5, &first);
    c.evaluate(&cfg, START + 120_005, &first);
    let mut second = first.clone();
    second.attempt.model = SECOND.into();
    first.stable_capacity = 0;
    first.capacity = 0;
    first.member_loss = true;
    c.evaluate(&cfg, START + 120_006, &first);
    c.evaluate(&cfg, START + 120_007, &second);
    add(&mut c, &cfg, 301, START + 120_008, SECOND, "b");
    complete(&mut c, &cfg, 301, START + 120_009);
    c.evaluate(&cfg, START + 120_010, &second);
    let d = c.evaluate(&cfg, START + 240_010, &second);
    assert_eq!(d.reason, "already_restored");
    assert_eq!(
        c.evaluate(&cfg, START + 240_011, &first).reason,
        "already_restored"
    );
    assert!(c
        .snapshot(START + 240_011)
        .scopes
        .iter()
        .all(|s| s.opened_ms == Some(START)));
}

#[test]
fn partial_coverage_does_not_count_towards_full_stability_duration() {
    let mut cfg = settings();
    cfg.claude.failover[0].source_models = vec![SOURCE.into()];
    let mut c = Failover::default();
    c.evaluate(&cfg, START, &full());
    let mut q = TransferInput {
        proof: present(START + 1),
        ..input()
    };
    c.evaluate(&cfg, START + 2, &q);
    add(&mut c, &cfg, 1, START + 3, SOURCE, "a");
    complete(&mut c, &cfg, 1, START + 4);
    c.evaluate(&cfg, START + 5, &q);
    q.capacity = 64;
    q.stable_capacity = 64;
    q.member_loss = false;
    cfg.claude.failover[0].recovery_stable_seconds = 1;
    assert_eq!(
        c.evaluate(&cfg, START + 120_005, &q).path,
        Some(TransferPath::Grace)
    );
    assert_eq!(
        c.evaluate(&cfg, START + 121_005, &q).path,
        Some(TransferPath::Grace)
    );
    assert_eq!(
        c.evaluate(&cfg, START + 240_005, &q).reason,
        "incident_closed"
    );
}

#[test]
fn shared_recovery_claims_count_each_free_slot_once_but_keep_held_slots() {
    for (id, held, expected) in [("a", 0, 0), ("b", 0, 1), ("a", 1, 1)] {
        let cfg = settings();
        let mut c = Failover::default();
        let mut one = TransferInput {
            demand: 1,
            ..full()
        };
        c.evaluate(&cfg, START, &one);
        one.proof = present(START + 1);
        one.stable_capacity = 1;
        one.capacity = 1;
        one.stable_identities = vec![("a".into(), 1, 0)];
        let mut two = one.clone();
        two.attempt.model = SECOND.into();
        two.stable_identities = vec![(id.into(), 1 - held, held)];
        c.evaluate(&cfg, START + 1, &one);
        c.evaluate(&cfg, START + 1, &two);
        let s = c.snapshot(START + 1);
        assert_eq!(
            s.scopes
                .iter()
                .find(|m| m.model == SECOND)
                .unwrap()
                .stable_capacity,
            expected
        );
    }
}

#[test]
fn competing_service_recovery_leaves_scarce_identity_to_specific_model() {
    let cfg = settings();
    let mut c = Failover::default();
    let mut one = TransferInput {
        demand: 1,
        ..full()
    };
    c.evaluate(&cfg, START, &one);
    let mut two = one.clone();
    two.attempt.service = "second".into();
    c.evaluate(&cfg, START, &two);
    for q in [&mut one, &mut two] {
        q.proof = present(START + 1);
        q.capacity = 1;
        q.stable_capacity = 1;
        q.stable_identities = vec![("a".into(), 1, 0)];
    }
    one.stable_capacity = 2;
    one.stable_identities.push(("b".into(), 1, 0));
    c.evaluate(&cfg, START + 1, &one);
    c.evaluate(&cfg, START + 1, &two);
    assert_eq!(
        c.snapshot(START + 1)
            .scopes
            .iter()
            .find(|m| m.service == "second" && m.model == SOURCE)
            .unwrap()
            .stable_capacity,
        0
    );
    c.evaluate(&cfg, START + 2, &one);
    c.evaluate(&cfg, START + 2, &two);
    assert_eq!(
        c.snapshot(START + 2)
            .scopes
            .iter()
            .find(|m| m.service == "second" && m.model == SOURCE)
            .unwrap()
            .stable_capacity,
        1
    );
}

#[test]
fn token_and_backoff_wakeups_use_the_next_real_deadline() {
    let mut cfg = settings();
    cfg.transfer_target[0].start_burst = 1;
    cfg.transfer_target[0].starts_per_second = 3;
    let mut c = Failover::default();
    let q = full();
    send(&mut c, &cfg, &q, 1, START);
    for elapsed in [0, 1, 200, 333] {
        let d = c.evaluate(&cfg, START + elapsed, &q);
        assert_eq!(d.reason, "target_rate");
        assert_eq!(d.next_start_ms, Some(START + 334));
    }
    assert!(c.evaluate(&cfg, START + 334, &q).allowed);
    c.finish(
        &cfg,
        START + 335,
        1,
        Outcome::Shared {
            retry_after_ms: 60_000,
        },
    );
    let t = paused_until(&c, START + 335);
    let d = c.evaluate(&cfg, t - 1, &q);
    assert_eq!(d.reason, "target_paused");
    assert_eq!(d.next_start_ms, Some(t));
    assert_eq!(c.evaluate(&cfg, t, &q).next_start_ms, None);
}

#[test]
fn old_first_content_of_long_healthy_streams_cannot_dilute_a_new_stall() {
    let cfg = settings();
    let q = full();
    let mut c = Failover::default();
    for id in 1..=20 {
        send(&mut c, &cfg, &q, id, START);
    }
    for second in 1..=11 {
        for id in 1..=20 {
            c.progress(id, START + second * 1000);
        }
    }
    for id in 21..=23 {
        send(&mut c, &cfg, &q, id, START + 11_000);
    }
    c.tick(&cfg, START + 12_001);
    let state = &c.snapshot(START + 12_001).targets[0];
    assert_eq!((state.slow_count, state.slow_total), (3, 3));
    for id in 1..=20 {
        c.progress(id, START + 12_500);
    }
    c.tick(&cfg, START + 13_001);
    paused_until(&c, START + 13_001);
}

#[test]
fn aliases_and_spelling_only_reload_share_one_physical_budget() {
    let mut cfg = settings();
    cfg.transfer_target[0].max_inflight = 1;
    let mut c = Failover::default();
    let mut alias = full();
    alias.target = "gpt-5-6-sol".into();
    send(&mut c, &cfg, &alias, 1, START);
    assert_eq!(c.outstanding(TARGET), 1);
    assert_eq!(c.outstanding(&alias.target), 1);
    assert!(c.history(&cfg, &alias).is_some());
    assert_eq!(c.history(&cfg, &alias), c.history(&cfg, &full()));
    assert_eq!(c.preview(&cfg, START, &full()).reason, "target_full");
    cfg.transfer_target[0].model = alias.target.clone();
    c.tick(&cfg, START);
    assert_eq!(c.evaluate(&cfg, START, &alias).reason, "target_full");
    assert_eq!(c.snapshot(START).targets.len(), 1);
    c.finish(&cfg, START + 1, 1, Outcome::Success);
    add(&mut c, &cfg, 2, START + 2, "gpt-5_6-sol", "x");
    c.finish(&cfg, START + 2, 2, Outcome::Shared { retry_after_ms: 0 });
    paused_until(&c, START + 2);
    assert!(!c.evaluate(&cfg, START + 3, &full()).allowed);
    alias.target = "gpt-5.5-sol".into();
    assert_eq!(
        c.evaluate(&cfg, START + 4, &alias).reason,
        "unbudgeted_target"
    );
}

#[test]
fn background_status_updates_health_without_erasing_an_actual_grant() {
    let cfg = settings();
    let mut c = Failover::default();
    let mut q = full();
    let first = c.evaluate(&cfg, START, &q);
    assert!(first.allowed);
    q.background = true;
    q.eligible = false;
    q.attempt.class.clear();
    q.demand = 0;
    let background = c.evaluate(&cfg, START + 10, &q);
    assert!(!background.allowed);
    let state = &c.snapshot(START + 10).scopes[0];
    assert!(state.approved);
    assert_eq!(state.proof_status, ProofStatus::Absent);
    assert_eq!(state.scope_size, 3);
    assert_eq!(state.confirmed, 3);
    assert_eq!(state.approval, "approved");
    assert_eq!(state.last_decision_ms, Some(START));
    assert_eq!(state.reason, first.reason);
    assert_eq!(state.remaining, first.remaining);
    q.proof = Proof::default();
    c.evaluate(&cfg, START + 20, &q);
    let state = &c.snapshot(START + 20).scopes[0];
    assert!(!state.approved);
    assert_eq!(state.approval, "unverified_scope");
    assert_eq!(state.reason, first.reason);
    assert_eq!(state.remaining, first.remaining);
}

#[test]
fn policy_without_target_budget_can_only_be_observed() {
    let mut cfg = settings();
    cfg.transfer_target.clear();
    let mut c = Failover::default();
    let q = TransferInput {
        background: true,
        eligible: false,
        ..full()
    };
    assert!(!c.evaluate(&cfg, START, &q).allowed);
    let state = &c.snapshot(START).scopes[0];
    assert_eq!(state.approval, "unbudgeted_target");
    assert_eq!(state.last_decision_ms, None);
    assert!(!state.approved);
    assert_eq!(state.reason, "unbudgeted_target");
}

#[test]
fn one_local_gap_does_not_consume_another_scopes_shared_quota() {
    let mut cfg = settings();
    cfg.claude.failover[0].partial.max_inflight = 30;
    let q = TransferInput {
        demand: 2,
        capacity: 1,
        ..input()
    };
    let mut c = Failover::default();
    let first = c.evaluate(&cfg, START, &q);
    assert_eq!(
        (
            first.remaining,
            first.rule_remaining,
            first.shared_remaining
        ),
        (1, 30, 50)
    );
    send(&mut c, &cfg, &q, 1, START);
    let mut other = q.clone();
    other.attempt.key = "b".into();
    let second = c.preview(&cfg, START, &other);
    assert_eq!(
        (
            second.remaining,
            second.rule_remaining,
            second.shared_remaining
        ),
        (1, 29, 49)
    );
    let d = c.evaluate(&cfg, START, &full());
    assert_eq!(
        (d.remaining, d.rule_remaining, d.shared_remaining),
        (49, usize::MAX, 49)
    );
}

#[test]
fn a_target_inventory_change_cannot_clear_a_batch_of_pending_timeouts() {
    let cfg = settings();
    let mut q = full();
    let mut c = Failover::default();
    for id in 1..=3 {
        send(&mut c, &cfg, &q, id, START);
    }
    c.tick(&cfg, START + 1001);
    q.available_identities = vec!["x".into()];
    c.evaluate(&cfg, START + 1100, &q);
    c.tick(&cfg, START + 2001);
    paused_until(&c, START + 2001);
}

#[test]
fn quality_samples_roundtrip_without_mutating_the_source_projection() {
    let mut cfg = settings();
    cfg.claude.failover[0].partial.min_quality_samples = 3;
    cfg.claude.failover[0].partial.mode = PartialMode::Adaptive;
    let mut c = Failover::default();
    let q = TransferInput {
        sustained_load: true,
        ..input()
    };
    prepare_quality(&mut c, &cfg, &q);
    let baseline = serde_json::to_vec(&c).unwrap();
    let _ = c.preview(&cfg, START + 200, &q);
    assert_eq!(baseline, serde_json::to_vec(&c).unwrap());
    let mut restored: Failover = serde_json::from_slice(&baseline).unwrap();
    restored.restart(START + 200);
    assert!(restored.evaluate(&cfg, START + 401, &q).allowed);
    assert_eq!(restored.evaluate(&cfg, START + 15_402, &q).extra, 2);
}

#[test]
fn changing_the_rule_name_or_source_alias_cannot_reclaim_an_old_stream() {
    let mut c = Failover::default();
    let mut cfg = settings();
    cfg.claude.failover[0].partial.max_inflight = 2;
    let mut a = input();
    send(&mut c, &cfg, &a, 1, START);
    let mut b = a.clone();
    b.attempt.key = "b".into();
    send(&mut c, &cfg, &b, 2, START);
    cfg.claude.failover[0].name = "renamed".into();
    cfg.claude.failover[0].source_models[0] = "claude-opus-5-latest".into();
    a.rule = "renamed".into();
    a.attempt.model = "claude-opus-5-latest".into();
    c.tick(&cfg, START + 1);
    let d = c.evaluate(&cfg, START + 1, &a);
    assert_eq!((d.transferred, d.rule_remaining, d.remaining), (1, 0, 0));
    assert_eq!(c.snapshot(START + 1).scopes[0].transferred, 1);
    complete(&mut c, &cfg, 2, START + 2);
    assert_eq!(c.evaluate(&cfg, START + 2, &a).remaining, 1);
}

#[test]
fn alerts_see_a_settled_pause_or_expired_proof_before_the_next_scan() {
    let cfg = settings();
    let q = full();
    let mut c = Failover::default();
    send(&mut c, &cfg, &q, 1, START);
    let exp = q.proof.valid_until_ms.unwrap();
    assert_eq!(c.snapshot(exp).scopes[0].approval, "unverified_scope");
    c.finish(
        &cfg,
        START + 1,
        1,
        Outcome::Shared {
            retry_after_ms: 10_000,
        },
    );
    assert_eq!(c.snapshot(START + 1).scopes[0].approval, "target_paused");
    assert!(!c.snapshot(START + 1).scopes[0].approved);
}

#[test]
fn faster_primary_requires_verified_comparable_latency_and_a_known_release() {
    let mut cfg = settings();
    cfg.claude.failover[0].partial.min_quality_samples = 3;
    for (streaming, source_finish, expected) in
        [(true, 600, true), (false, 600, false), (false, 100, true)]
    {
        let mut c = Failover::default();
        let mut q = input();
        q.attempt.streaming = streaming;
        let warm = TransferInput {
            capacity: 64,
            stable_capacity: 64,
            member_loss: false,
            ..q.clone()
        };
        c.evaluate(&cfg, START, &warm);
        let sent = START + 500;
        for root in 1..=3 {
            // This service's previous 500 ms queue belongs to the historical
            // SLO, not to a new forecast with 50 ms of known waiting.
            c.track(
                &cfg,
                sent,
                root,
                Attempt {
                    root,
                    arrived_ms: START,
                    identity: "a".into(),
                    ..q.attempt.clone()
                },
            );
            c.track(
                &cfg,
                sent,
                root + 3,
                Attempt {
                    root: root + 3,
                    arrived_ms: sent,
                    identity: "x".into(),
                    model: TARGET.into(),
                    ..q.attempt.clone()
                },
            );
        }
        for root in 1..=3 {
            c.progress(root, sent + 100);
            c.finish(&cfg, sent + source_finish, root, Outcome::Success);
            c.progress(root + 3, sent + 300);
            c.finish(&cfg, sent + 400, root + 3, Outcome::Success);
        }
        let now = sent + 601;
        assert!(c.evaluate(&cfg, now, &q).allowed, "no speculative ETA");
        q.source_wait_ms = Some(50);
        let d = c.evaluate(&cfg, now, &q);
        assert_eq!(d.allowed, !expected, "{d:?}");
        if expected {
            assert_eq!(d.reason, "primary_faster");
            assert_eq!(d.next_start_ms, Some(now + 50));
        }
        q.source_wait_ms = Some(300);
        assert!(c.evaluate(&cfg, now, &q).allowed);
        q.source_wait_ms = Some(50);
        q.attempt.class = "messages:long".into();
        assert!(
            c.evaluate(&cfg, now, &q).allowed,
            "do not borrow evidence from a different class"
        );
        assert!(
            c.evaluate(
                &cfg,
                now,
                &TransferInput {
                    source_wait_ms: Some(1),
                    ..full()
                }
            )
            .allowed,
            "absent Claude cannot be predicted to release"
        );
    }
}

#[test]
fn sparse_or_impaired_primary_samples_never_delay_real_gap_transfers() {
    for impaired in [false, true] {
        let mut cfg = settings();
        cfg.claude.failover[0].partial.min_quality_samples = 3;
        let mut c = Failover::default();
        let q = TransferInput {
            source_wait_ms: Some(10),
            ..input()
        };
        let warm = TransferInput {
            capacity: 64,
            stable_capacity: 64,
            member_loss: false,
            ..q.clone()
        };
        c.evaluate(
            &cfg,
            START,
            &TransferInput {
                sustained_load: impaired,
                ..warm.clone()
            },
        );
        for id in 1..=3 {
            if id < 3 || impaired {
                add(&mut c, &cfg, id, START, SOURCE, "a");
            }
            add(&mut c, &cfg, id + 3, START, TARGET, "x");
        }
        c.evaluate(&cfg, START + 1, &warm);
        for id in 1..=3 {
            complete(&mut c, &cfg, id, START + 30);
            complete(&mut c, &cfg, id + 3, START + 100);
        }
        assert!(c.evaluate(&cfg, START + 110, &q).allowed);
    }
}

#[test]
fn background_counts_are_physical_and_narrowed_dispatch_does_not_fake_concentration() {
    let mut c = Failover::default();
    let cfg = settings();
    let mut q = full();
    q.background = true;
    q.eligible = false;
    q.target_identities
        .extend(["x".to_owned(), "unknown".to_owned()]);
    c.evaluate(&cfg, START, &q);
    assert_eq!(c.snapshot(START).scopes[0].available_targets, 2);
    let mut narrow = full();
    narrow.target_identities.clear();
    assert!(!c.evaluate(&cfg, START, &narrow).allowed);
    let scope = &c.snapshot(START).scopes[0];
    assert_eq!(scope.available_targets, 2);
    assert!(scope.approved);
    add(&mut c, &cfg, 1, START, TARGET, "x");
    c.finish(
        &cfg,
        START + 1,
        1,
        Outcome::Capacity {
            retry_after_ms: 1000,
        },
    );
    assert_eq!(c.snapshot(START + 1).scopes[0].available_targets, 1);
    c.evaluate(&cfg, START + 1, &q);
    let checkpoint = serde_json::to_vec(&c).unwrap();
    let restored: Failover = serde_json::from_slice(&checkpoint).unwrap();
    assert_eq!(restored.snapshot(START + 1).scopes[0].available_targets, 1);
    assert_eq!(c.snapshot(START + 1001).scopes[0].available_targets, 2);
}

#[test]
fn an_incident_survives_escalation_flapping_and_restart_and_counts_only_completed_transfers() {
    let mut c = Failover::default();
    let cfg = settings();
    let q = input();
    send(&mut c, &cfg, &q, 1, START);
    send(&mut c, &cfg, &q, 2, START);
    add(&mut c, &cfg, 9, START, TARGET, "x");
    complete(&mut c, &cfg, 9, START + 1);
    c.finish(&cfg, START + 1, 1, Outcome::Success); // a stream without any output
    assert_eq!(c.snapshot(START + 1).scopes[0].first_success_ms, None);
    let mut outage = full();
    outage.proof.status = ProofStatus::Pending;
    c.evaluate(&cfg, START + 2, &outage);
    outage.proof = absent(START + 3);
    c.evaluate(&cfg, START + 3, &outage);
    complete(&mut c, &cfg, 2, START + 4);
    let first = &c.snapshot(START + 4).scopes[0];
    assert_eq!(first.incident_ms, Some(START));
    assert_eq!(first.first_success_ms, Some(START + 4));
    assert_eq!(first.opened_ms, Some(START + 3));
    assert_eq!(c.snapshot(START + 4).scopes[1].first_success_ms, None);
    send(&mut c, &cfg, &outage, 3, START + 5);
    outage.proof = present(START + 6);
    c.evaluate(&cfg, START + 6, &outage);
    complete(&mut c, &cfg, 3, START + 7);
    outage.proof = absent(START + 8000);
    c.evaluate(&cfg, START + 8000, &outage);
    let mut restored: Failover = serde_json::from_slice(&serde_json::to_vec(&c).unwrap()).unwrap();
    restored.restart(START + 9000);
    let scope = &restored.snapshot(START + 9000).scopes[0];
    assert_eq!(scope.first_success_ms, Some(START + 4));
    assert_eq!(scope.incident_ms, Some(START));
}

#[test]
fn partial_incident_rearms_only_after_a_sustained_recovery() {
    let mut c = Failover::default();
    let mut cfg = settings();
    cfg.claude.failover[0].recovery_stable_seconds = 1;
    let mut q = input();
    send(&mut c, &cfg, &q, 1, START);
    complete(&mut c, &cfg, 1, START + 1);
    q.member_loss = false;
    q.stable_capacity = 60;
    q.capacity = 60;
    c.evaluate(&cfg, START + 2, &q);
    c.evaluate(&cfg, START + 500, &input());
    c.evaluate(&cfg, START + 600, &q);
    c.evaluate(&cfg, START + 1002, &q);
    assert_eq!(c.snapshot(START + 1002).scopes[0].incident_ms, Some(START));
    c.evaluate(&cfg, START + 1600, &q);
    let clean = &c.snapshot(START + 1600).scopes[0];
    assert_eq!(clean.incident_ms, None);
    assert_eq!(clean.first_success_ms, None);
    c.evaluate(&cfg, START + 1800, &input());
    assert_eq!(
        c.snapshot(START + 1800).scopes[0].incident_ms,
        Some(START + 1800)
    );
}

#[test]
fn a_revoked_service_or_mapping_cannot_reuse_a_grant_or_report_an_old_success() {
    let mut cfg = settings();
    cfg.claude.failover[0].allow_empty_start = true;
    let mut c = Failover::default();
    let mut q = full();
    send(&mut c, &cfg, &q, 1, START);
    assert!(c.reserve(&cfg, START, &q, 2, "y").allowed);
    c.invalidate_scope(START + 1, "first", "a", "fallback");
    assert!(c.snapshot(START + 1).scopes.is_empty());
    let rev = c.revision();
    c.tick(&cfg, START + 2);
    c.invalidate_scope(START + 2, "first", "a", "fallback");
    assert_eq!(rev, c.revision());
    q.proof = absent(START + 7000);
    assert!(!c.evaluate(&cfg, START + 7000, &q).allowed);
    assert!(!c.commit(&cfg, START + 7000, &q, 2));
    q.proof = present(START + 7001);
    c.evaluate(&cfg, START + 7001, &q);
    q.proof = absent(START + 13_002);
    assert!(c.evaluate(&cfg, START + 13_002, &q).allowed);
    complete(&mut c, &cfg, 1, START + 13_003);
    assert_eq!(c.snapshot(START + 13_003).scopes[0].first_success_ms, None);
}

#[test]
fn scoped_key_cannot_transfer_or_require_recovery_for_a_denied_sibling() {
    let mut c = Failover::default();
    let mut cfg = settings();
    cfg.claude.failover[0].recovery_stable_seconds = 1;
    let mut q = full();
    q.authorized_sources = vec![SOURCE.into()];
    send(&mut c, &cfg, &q, 1, START);
    complete(&mut c, &cfg, 1, START + 1);
    assert_eq!(c.snapshot(START + 1).scopes.len(), 1);
    let mut denied = q.clone();
    denied.attempt.model = SECOND.into();
    assert_eq!(
        c.evaluate(&cfg, START + 1, &denied).reason,
        "rule_unavailable"
    );
    q.proof = present(START + 2);
    q.stable_capacity = 60;
    q.capacity = 60;
    q.member_loss = false;
    c.evaluate(&cfg, START + 2, &q);
    add(&mut c, &cfg, 2, START + 3, SOURCE, "a");
    complete(&mut c, &cfg, 2, START + 4);
    c.evaluate(&cfg, START + 5, &q);
    assert_eq!(c.evaluate(&cfg, START + 1005, &q).reason, "incident_closed");
    let clean = &c.snapshot(START + 1005).scopes[0];
    assert!(clean.incident_ms.is_none() && clean.first_success_ms.is_none());
    // Even if a caller accidentally reuses the old scope version, a changed
    // list of allowed sources cannot reopen the old transfer.
    q.authorized_sources.push(SECOND.into());
    q.proof = absent(START + 7000);
    assert_eq!(
        c.evaluate(&cfg, START + 7000, &q).reason,
        "unverified_scope"
    );
}

#[test]
fn continuous_loss_does_not_lock_an_unaffected_sibling_in_the_same_rule() {
    let mut cfg = settings();
    cfg.claude.failover[0].partial.retry_ratio = 1.0;
    let mut c = Failover::default();
    let mut q = input();
    q.last_loss_ms = Some(START);
    c.evaluate(&cfg, START, &q);
    let mut failed = add(&mut c, &cfg, 1, START, SOURCE, "a");
    let mut sibling = add(&mut c, &cfg, 2, START, SECOND, "b");
    for id in 1..=2 {
        c.finish(&cfg, START, id, Outcome::Local);
    }
    failed.retry = true;
    sibling.retry = true;
    assert!(!c.retry_allowed(&cfg, START + 1, &failed));
    assert!(c.retry_allowed(&cfg, START + 1, &sibling));
}

#[test]
fn native_stalls_respect_the_applicable_key_and_service_instead_of_rule_order() {
    for strict in ["a", "b"] {
        for native in ["a", "b", "native-only"] {
            let mut cfg = settings();
            let mut c = Failover::default();
            let base = cfg.claude.failover.pop().unwrap();
            for key in ["a", "b"] {
                let mut rule = base.clone();
                rule.name = format!("fallback-{key}");
                rule.api_key_ids = vec![key.into()];
                if key != strict {
                    rule.quality.as_mut().unwrap().max_ttft_ms = 10_000;
                }
                let mut q = full();
                q.rule.clone_from(&rule.name);
                q.attempt.key = key.into();
                cfg.claude.failover.push(rule);
                assert!(c.evaluate(&cfg, START, &q).allowed);
            }
            for id in 1..=3 {
                c.track(
                    &cfg,
                    START,
                    id,
                    Attempt {
                        root: id,
                        key: native.into(),
                        model: TARGET.into(),
                        identity: "x".into(),
                        ..input().attempt
                    },
                );
            }
            c.tick(&cfg, START + 1001);
            let slow = native == strict || native == "native-only";
            assert_eq!(
                c.snapshot(START + 1001).targets[0].slow_count,
                if slow { 3 } else { 0 },
                "strict={strict} native={native}"
            );
            c.tick(&cfg, START + 2001);
            assert_eq!(c.snapshot(START + 2001).targets[0].status == "paused", slow);
        }
    }
}

#[test]
fn delayed_holds_cannot_bank_an_extra_burst_across_keys() {
    let mut cfg = settings();
    cfg.transfer_target[0].start_burst = 1;
    cfg.transfer_target[0].starts_per_second = 5;
    let mut c = Failover::default();
    let q = full();
    let mut other = q.clone();
    other.attempt.key = "b".into();
    other.attempt.root = 2;
    let at = START + 1_000;
    assert!(c.reserve(&cfg, START, &q, 1, "x").allowed);
    let busy = c.evaluate(&cfg, at, &other);
    assert!(!busy.allowed, "{busy:?}");
    assert_eq!(busy.reason, "target_rate");
    // The next start depends on the outstanding hold, not just a timer.
    assert_eq!(busy.next_start_ms, None);
    assert!(c.commit(&cfg, at, &q, 1));
    let spent = c.evaluate(&cfg, at, &other);
    assert!(!spent.allowed);
    assert_eq!(spent.next_start_ms, Some(at + 200));
    assert!(!c.evaluate(&cfg, at + 199, &other).allowed);
    assert!(c.evaluate(&cfg, at + 200, &other).allowed);
}

#[test]
fn tightening_a_burst_revalidates_the_total_before_delayed_commits() {
    let mut cfg = settings();
    cfg.transfer_target[0].start_burst = 2;
    let mut c = Failover::default();
    let q = full();
    let mut other = q.clone();
    other.attempt.root = 2;
    assert!(c.reserve(&cfg, START, &q, 1, "x").allowed);
    assert!(c.reserve(&cfg, START, &other, 2, "y").allowed);
    cfg.transfer_target[0].start_burst = 1;
    let ok = c.commit(&cfg, START + 800, &q, 1);
    let other_ok = c.commit(&cfg, START + 800, &other, 2);
    assert_ne!(ok, other_ok);
    assert_eq!(c.outstanding(TARGET), 1);
    assert!(!c.evaluate(&cfg, START + 800, &q).allowed);
}

#[test]
fn inconclusive_trials_back_off_without_erasing_previously_verified_capacity() {
    for outcome in [Outcome::Local, Outcome::Cancelled] {
        let mut c = Failover::default();
        let cfg = settings();
        let q = full();
        send(&mut c, &cfg, &q, 1, START);
        c.finish(&cfg, START, 1, Outcome::Shared { retry_after_ms: 0 });
        let at = paused_until(&c, START);
        send(&mut c, &cfg, &q, 2, at);
        c.finish(&cfg, at + 1, 2, outcome);
        let retry = paused_until(&c, at + 1);
        assert!(retry >= at + 15_001);
        assert!(!c.evaluate(&cfg, retry - 1, &q).allowed);
        send(&mut c, &cfg, &q, 3, retry);
        complete(&mut c, &cfg, 3, retry + 1);
        let step = retry + 5_000;
        assert_eq!(c.evaluate(&cfg, step, &q).remaining, 2);
        send(&mut c, &cfg, &q, 4, step);
        send(&mut c, &cfg, &q, 5, step);
        c.finish(&cfg, step + 1, 5, outcome);
        complete(&mut c, &cfg, 4, step + 2);
        let target = &c.snapshot(step + 2).targets[0];
        assert_eq!(target.status, "recovering");
        assert_eq!(target.probe_successes, 0);
        assert_eq!(target.limit, 1);
        assert_eq!(target.failure_count, 0);
        send(&mut c, &cfg, &q, 6, step + 2);
        complete(&mut c, &cfg, 6, step + 3);
        assert_eq!(c.evaluate(&cfg, step + 15_000, &q).remaining, 1);
        assert_eq!(c.evaluate(&cfg, step + 15_001, &q).remaining, 2);
    }
}

#[test]
fn compact_history_keeps_five_minutes_at_one_hundred_requests_per_second() {
    let cfg = settings();
    let mut c = Failover::default();
    let now = 1_798_339_000_000;
    let mut q = input();
    q.attempt.service = "svc_abc123abc123abc123abc123abc123ab".into();
    let r = &cfg.claude.failover[0];
    for id in 0..30_000 {
        let started = now + 10 * id;
        let mut a = q.attempt.clone();
        a.key = format!("api_abc123abc123abc123abc123abc123{:02}", id % 40);
        a.root = 1_234_567_890_000_000_000 + id;
        a.class = format!("messages:{}", id % 10);
        let mut t = quality::Timing::new(started);
        t.advance(started + 20 + id % 200, None);
        c.quality
            .record(&a, &t, Outcome::Success, started + 500, false);
        if id >= 24_000 {
            c.retries.original(started, &a, SOURCE, r);
        }
    }
    let json = serde_json::to_value(&c).unwrap();
    // Forty repeated sets of route labels are enough for 6,000 origins.
    assert_eq!(json["retries"]["origins"].as_array().unwrap().len(), 40);
    assert!(serde_json::to_vec(&json).unwrap().len() < 3_000_000);
    let restored: Failover = serde_json::from_value(json).unwrap();
    assert_eq!(
        serde_json::to_vec(&c).unwrap(),
        serde_json::to_vec(&restored).unwrap()
    );
}

#[test]
fn legacy_named_samples_and_retry_debits_survive_compact_snapshots() {
    let mut cfg = settings();
    let rule = &mut cfg.claude.failover[0];
    rule.partial.retry_ratio = 0.5;
    rule.partial.min_quality_samples = 1;
    let q = full();
    let mut c = Failover::default();
    assert!(c.evaluate(&cfg, START, &q).allowed);
    let bucket = names(&["first", TARGET, &q.attempt.class, "s"]);
    let mut json = serde_json::to_value(&c).unwrap();
    json["quality"]["buckets"][&bucket] = serde_json::json!({
        "samples": [{
            "root": 7, "at": START + 1, "started": START, "transferred": true,
            "first": null, "duration": 1, "idle": 0, "good": false, "cancelled": false
        }]
    });
    json["retries"]["origins"] = serde_json::json!({});
    for id in 1..=3 {
        json["retries"]["origins"][id.to_string()] = serde_json::json!({
            "at": START, "service": "first", "key": "a", "rule": "fallback",
            "source": SOURCE, "actual": SOURCE, "retry_ms": (id == 1).then_some(START + 1)
        });
    }
    let old: Failover = serde_json::from_value(json).unwrap();
    let mut restored: Failover =
        serde_json::from_slice(&serde_json::to_vec(&old).unwrap()).unwrap();
    let now = START + 1000;
    assert_eq!(
        restored.evaluate(&cfg, now, &q).reason,
        "quality_unverified"
    );
    let mut retry = Attempt {
        retry: true,
        root: 2,
        ..q.attempt
    };
    assert!(!restored.retry_allowed(&cfg, now, &retry));
    add(&mut restored, &cfg, 4, now, SOURCE, "a");
    retry.root = 1;
    assert!(!restored.retry_allowed(&cfg, now, &retry));
    retry.root = 2;
    assert!(restored.retry_allowed(&cfg, now, &retry));
}

#[test]
fn busy_class_keeps_the_entire_quality_window_and_fails_closed_if_truncated() {
    let cfg = settings();
    let mut c = Failover::default();
    let q = full();
    assert!(c.evaluate(&cfg, START, &q).allowed);
    let mut a = Attempt {
        model: TARGET.into(),
        ..q.attempt.clone()
    };
    for id in 0..30_000 {
        a.root = id;
        let at = START + 10 * id;
        let mut t = Timing::new(at);
        t.advance(at + 1, None);
        let result = if id < 6_000 {
            Outcome::Failure
        } else {
            Outcome::Success
        };
        c.quality.record(&a, &t, result, at + 2, false);
    }
    // The latest 41 seconds alone would be perfectly healthy. The full
    // five minutes contain 20% failures.
    assert_eq!(
        c.evaluate(&cfg, START + 300_000, &q).reason,
        "quality_unverified"
    );
    let stable = START + 360_000;
    assert!(c.evaluate(&cfg, stable, &q).allowed);
    c.tick(&cfg, stable);
    for id in 30_000..64_000 {
        a.root = id;
        let mut t = Timing::new(stable);
        t.advance(stable + 1, None);
        c.quality
            .record(&a, &t, Outcome::Success, stable + 2, false);
    }
    assert_eq!(
        c.evaluate(&cfg, stable + 2, &q).reason,
        "quality_unverified"
    );
    let mut restored: Failover = serde_json::from_slice(&serde_json::to_vec(&c).unwrap()).unwrap();
    assert_eq!(
        restored.evaluate(&cfg, stable + 3, &q).reason,
        "quality_unverified"
    );
}

#[test]
fn exhausted_quality_classes_cannot_promise_phantom_preview_capacity() {
    let mut c = Failover::default();
    let cfg = settings();
    let q = full();
    let mut a = Attempt {
        model: TARGET.into(),
        ..q.attempt.clone()
    };
    for id in 0..256 {
        a.root = id;
        a.class = format!("other-class-{id}");
        c.quality
            .record(&a, &Timing::new(START), Outcome::Failure, START, false);
    }
    assert!(!c.preview(&cfg, START, &q).allowed);
    assert_eq!(c.evaluate(&cfg, START, &q).reason, "quality_unverified");
}

#[test]
fn recovery_revalidates_a_reduced_target_limit() {
    let mut cfg = settings();
    let mut c = Failover::default();
    let q = full();
    send(&mut c, &cfg, &q, 1, START);
    c.finish(&cfg, START, 1, Outcome::Shared { retry_after_ms: 0 });
    let at = paused_until(&c, START);
    for (id, time) in [(2, at), (3, at + 5000)] {
        send(&mut c, &cfg, &q, id, time);
        complete(&mut c, &cfg, id, time + 1);
    }
    let change = at + 10_000;
    assert_eq!(c.evaluate(&cfg, change, &q).remaining, 4);
    cfg.transfer_target[0].max_inflight = 1;
    c.tick(&cfg, change);
    assert_eq!(c.snapshot(change).targets[0].limit, 1);
    send(&mut c, &cfg, &q, 4, change);
    complete(&mut c, &cfg, 4, change + 1);
    c.tick(&cfg, change + 5000);
    let t = &c.snapshot(change + 5000).targets[0];
    assert_eq!(t.limit, 1);
    assert!(!matches!(t.status, "trial" | "recovering"), "{t:?}");
}

#[test]
fn overlapping_failures_preserve_the_longest_identity_backoff_during_a_pause() {
    let cfg = settings();
    let mut c = Failover::default();
    let mut q = full();
    q.available_identities = vec!["x".into()];
    q.target_identities = q.available_identities.clone();
    send(&mut c, &cfg, &q, 1, START);
    send(&mut c, &cfg, &q, 2, START);
    c.finish(
        &cfg,
        START + 1,
        1,
        Outcome::Capacity {
            retry_after_ms: 15_000,
        },
    );
    let retry = paused_until(&c, START + 1);
    let revision = c.revision();
    c.finish(
        &cfg,
        START + 2,
        2,
        Outcome::Capacity {
            retry_after_ms: 60_000,
        },
    );
    assert!(c.revision() > revision);
    assert_eq!(paused_until(&c, START + 2), retry);
    let mut c: Failover = serde_json::from_slice(&serde_json::to_vec(&c).unwrap()).unwrap();
    assert!(!c.evaluate(&cfg, retry, &q).allowed);
    q.available_identities.push("y".into());
    q.target_identities.push("y".into());
    assert_eq!(c.evaluate(&cfg, retry + 1, &q).remaining, 1);
    assert!(!c.reserve(&cfg, retry + 1, &q, 3, "x").allowed);
    assert!(c.reserve(&cfg, retry + 1, &q, 3, "y").allowed);
}

#[test]
fn late_retry_after_survives_the_transition_from_pause_to_trial() {
    for outcome in [
        Outcome::Capacity {
            retry_after_ms: 60_000,
        },
        Outcome::Shared {
            retry_after_ms: 60_000,
        },
    ] {
        let cfg = settings();
        let mut c = Failover::default();
        let q = full();
        send(&mut c, &cfg, &q, 1, START);
        send(&mut c, &cfg, &q, 2, START);
        c.finish(&cfg, START + 1, 1, Outcome::Shared { retry_after_ms: 0 });
        let trial = paused_until(&c, START + 1);
        c.tick(&cfg, trial);
        assert_eq!(c.snapshot(trial).targets[0].status, "trial");
        // The other POST predates the pause, but its response gives a new
        // deadline relative to receipt. Only a shared error blocks y too.
        let now = trial + 1;
        c.finish(&cfg, now, 2, outcome);
        assert!(!c.reserve(&cfg, now, &q, 3, "x").allowed, "{outcome:?}");
        let shared = matches!(outcome, Outcome::Shared { .. });
        assert_eq!(c.reserve(&cfg, now, &q, 4, "y").allowed, !shared);
        c.cancel(4);
        assert!(!c.reserve(&cfg, now + 59_999, &q, 5, "x").allowed);
        let ready = if shared {
            paused_until(&c, now)
        } else {
            now + 60_000
        };
        assert!(ready >= now + 60_000);
        assert!(c.reserve(&cfg, ready, &q, 6, "x").allowed);
    }
}

#[test]
fn removing_a_target_during_a_post_cannot_erase_its_retry_after() {
    let mut cfg = settings();
    cfg.claude.failover[0].allow_empty_start = true;
    let mut off = cfg.clone();
    off.transfer_target.clear();
    off.claude.failover.clear();
    for outcome in [
        Outcome::Capacity {
            retry_after_ms: 60_000,
        },
        Outcome::Shared {
            retry_after_ms: 60_000,
        },
    ] {
        let mut c = Failover::default();
        let mut q = full();
        send(&mut c, &cfg, &q, 1, START);
        c.tick(&off, START + 1);
        c.finish(&off, START + 2, 1, outcome);
        c.tick(&cfg, START + 3);
        let now = START + 10_000;
        q.proof = absent(now);
        q.arrived_ms = now;
        assert!(!c.reserve(&cfg, now, &q, 2, "x").allowed, "{outcome:?}");
        assert_eq!(
            c.reserve(&cfg, now, &q, 3, "y").allowed,
            matches!(outcome, Outcome::Capacity { .. })
        );
    }
}

#[test]
fn identity_retry_after_cannot_lock_a_new_healthy_target_for_an_hour() {
    let cfg = settings();
    let mut c = Failover::default();
    let mut q = full();
    q.available_identities = vec!["x".into()];
    q.target_identities = q.available_identities.clone();
    c.evaluate(&cfg, START, &q);
    add(&mut c, &cfg, 1, START, TARGET, "x");
    c.finish(
        &cfg,
        START,
        1,
        Outcome::Capacity {
            retry_after_ms: 3_600_000,
        },
    );
    let retry = paused_until(&c, START);
    assert!((15_000..=16_000).contains(&(retry - START)), "{retry}");
    q.attempt.service = "second".into();
    q.available_identities.push("y".into());
    assert!(!c.evaluate(&cfg, retry - 1, &q).allowed);
    assert!(!c.evaluate(&cfg, retry, &q).allowed);
    q.target_identities = vec!["y".into()];
    assert_eq!(c.evaluate(&cfg, retry, &q).remaining, 1);
    assert!(c.reserve(&cfg, retry, &q, 2, "y").allowed);
}

#[test]
fn a_rate_increase_does_not_refill_elapsed_time_at_the_new_rate() {
    let mut cfg = settings();
    cfg.transfer_target[0].starts_per_second = 1;
    cfg.transfer_target[0].start_burst = 1;
    let mut c = Failover::default();
    let q = full();
    send(&mut c, &cfg, &q, 1, START);
    complete(&mut c, &cfg, 1, START);
    cfg.transfer_target[0].starts_per_second = 20;
    cfg.transfer_target[0].start_burst = 20;
    let change = START + 1000;
    c.tick(&cfg, change);
    assert_eq!(c.evaluate(&cfg, change, &q).remaining, 1);
    send(&mut c, &cfg, &q, 2, change);
    assert_eq!(
        c.evaluate(&cfg, change, &q).next_start_ms,
        Some(change + 50)
    );
    assert_eq!(c.evaluate(&cfg, change + 50, &q).remaining, 1);
}

#[test]
fn partial_incident_cannot_inherit_late_probe_approval_from_a_healthy_sibling() {
    let mut cfg = settings();
    cfg.claude.failover[0].recovery_stable_seconds = 1;
    let mut c = Failover::default();
    let q = input();
    assert!(c.evaluate(&cfg, START, &q).allowed);
    let now = START + 300_001;
    assert!(!c.evaluate(&cfg, now, &q).allowed);
    cfg.claude.failover[0].allow_recovery_probe = true;
    let mut healthy = TransferInput {
        background: true,
        member_loss: false,
        stable_capacity: 60,
        capacity: 60,
        ..q.clone()
    };
    healthy.attempt.model = SECOND.into();
    c.evaluate(&cfg, now + 1, &healthy);
    assert_eq!(c.evaluate(&cfg, now + 2, &q).reason, "quality_unverified");
    // This rule may use the new permission for a subsequent independent
    // outage. A momentary return of the failed model is not a new outage.
    healthy.attempt.model = SOURCE.into();
    c.evaluate(&cfg, now + 3, &healthy);
    assert_eq!(c.evaluate(&cfg, now + 4, &q).reason, "quality_unverified");
    c.evaluate(&cfg, now + 5, &healthy);
    c.evaluate(&cfg, now + 1005, &healthy);
    assert_eq!(c.evaluate(&cfg, now + 1006, &q).remaining, 1);
}

#[test]
fn a_spike_cannot_open_a_recovery_probe_after_it_started() {
    let mut cfg = settings();
    cfg.claude.failover[0].partial.triggers = vec![PartialTrigger::DemandSpike];
    let mut c = Failover::default();
    let q = TransferInput {
        member_loss: false,
        ..input()
    };
    assert!(c.evaluate(&cfg, START, &q).allowed);
    cfg.claude.failover[0].allow_recovery_probe = true;
    let now = START + 300_001;
    assert_eq!(c.evaluate(&cfg, now, &q).reason, "quality_unverified");
}

#[test]
fn widening_the_quality_window_cannot_resurrect_expired_acceptance() {
    for shorten_first in [false, true] {
        let mut cfg = settings();
        let mut c = Failover::default();
        let mut q = full();
        assert!(c.evaluate(&cfg, START, &q).allowed);
        let expiry = if shorten_first {
            cfg.claude.failover[0].partial.quality_window_seconds = 60;
            c.tick(&cfg, START + 1);
            START + 60_000
        } else {
            START + 300_000
        };
        assert_eq!(c.evaluate(&cfg, expiry, &q).reason, "quality_unverified");
        cfg.claude.failover[0].partial.quality_window_seconds = 1_200;
        c.tick(&cfg, expiry + 1);
        let mut c: Failover = serde_json::from_slice(&serde_json::to_vec(&c).unwrap()).unwrap();
        c.restart(expiry + 2);
        assert_eq!(
            c.evaluate(&cfg, expiry + 1000, &q).reason,
            "quality_unverified"
        );
        // A new, comparable passive success still allows a single trial.
        add(&mut c, &cfg, 1, expiry + 1000, TARGET, "x");
        complete(&mut c, &cfg, 1, expiry + 1010);
        q.attempt.root = 2;
        assert_eq!(c.evaluate(&cfg, expiry + 1010, &q).remaining, 1);
    }
}

#[test]
fn claude_code_is_scoped_to_real_shortage_even_under_a_mixed_rule() {
    let mut cfg = settings();
    let mut q = input();
    q.attempt.class = "claude_code:medium".into();
    q.capacity_shortage = true;
    cfg.claude.failover[0]
        .partial
        .triggers
        .push(PartialTrigger::CapacityShortage);
    let allowed = |cfg: &UntaggedConfig, q: &TransferInput| {
        Failover::default().evaluate(cfg, START, q).allowed
    };
    assert!(!allowed(&cfg, &q));
    cfg.claude.failover[0]
        .partial
        .request_classes
        .push("claude_code".into());
    assert!(allowed(&cfg, &q));
    q.capacity_shortage = false;
    assert!(!allowed(&cfg, &q)); // member_loss alone
    assert!(allowed(&cfg, &input()));
    let mut absent = full();
    absent.attempt.class.clone_from(&q.attempt.class);
    assert!(!allowed(&cfg, &absent));
    assert!(allowed(&cfg, &full()));
    q.capacity_shortage = true;
    q.burst_ready = true;
    assert!(!allowed(&cfg, &q));
    q.burst_ready = false;
    for revoke in [true, false] {
        let mut policy = cfg.clone();
        let mut ctrl = Failover::default();
        assert!(ctrl.reserve(&policy, START, &q, 1, "x").allowed);
        let mut later = q.clone();
        if revoke {
            policy.claude.failover[0].partial.request_classes.pop();
        } else {
            later.free = 1;
        }
        assert!(!ctrl.commit(&policy, START + 1, &later, 1));
        assert_eq!(ctrl.outstanding(TARGET), 0);
    }
}

#[test]
fn default_capacity_tracks_only_requested_models_and_allows_safe_tools_during_loss() {
    let mut cfg = settings();
    let rule = &mut cfg.claude.failover[0];
    rule.automatic = true;
    rule.partial.triggers = vec![PartialTrigger::CapacityShortage];
    rule.partial.request_classes.push("claude_code".into());
    let mut ctrl = Failover::default();
    let mut q = full();
    q.attempt.class = "claude_code:medium".into();
    assert!(ctrl.evaluate(&cfg, START, &q).allowed);
    assert_eq!(ctrl.snapshot(START).scopes.len(), 1);
    q.attempt.model = SECOND.into();
    assert!(ctrl.evaluate(&cfg, START, &q).allowed);
    assert_eq!(ctrl.snapshot(START).scopes.len(), 2);
    q.burst_ready = true;
    assert!(!ctrl.evaluate(&cfg, START, &q).allowed);
    q.burst_ready = false;
    q.attempt.model = "claude-other".into();
    assert!(!ctrl.evaluate(&cfg, START, &q).allowed);
}

#[test]
fn shortage_requires_confirmed_nonempty_positive_evidence() {
    let mut cfg = settings();
    cfg.claude.failover[0].partial.triggers = vec![PartialTrigger::CapacityShortage];
    let mut q = input();
    q.member_loss = false;
    q.capacity_shortage = true;
    for (scope, confirmed, allowed) in [(0, 0, false), (3, 0, false), (3, 2, true)] {
        q.proof.scope_size = scope;
        q.proof.confirmed = confirmed;
        assert_eq!(
            Failover::default().evaluate(&cfg, START, &q).allowed,
            allowed
        );
    }
}

#[test]
fn capacity_shortage_after_full_recovery_requires_both_permissions_and_real_source_success() {
    for (before, after, success, code_before) in [
        (true, true, true, false),
        (true, true, true, true),
        (true, true, false, false),
        (true, false, true, false),
        (false, true, true, false),
    ] {
        let mut cfg = settings();
        let f = &mut cfg.claude.failover[0];
        f.recovery_grace_seconds = 180;
        f.partial.resume_after_full = true;
        f.partial.max_inflight = 4;
        if before {
            f.partial.triggers = vec![PartialTrigger::CapacityShortage];
        }
        if code_before {
            f.partial.request_classes.push("claude_code".into());
        }
        let mut ctrl = Failover::default();
        let mut q = input();
        q.member_loss = false;
        q.capacity = 64;
        q.stable_capacity = 64;
        ctrl.evaluate(&cfg, START - 1000, &q);
        send(&mut ctrl, &cfg, &full(), 1, START);
        let partial = &mut cfg.claude.failover[0].partial;
        partial.max_inflight = 50;
        partial.triggers = vec![if after {
            PartialTrigger::CapacityShortage
        } else {
            PartialTrigger::MemberLoss
        }];
        q.capacity_shortage = true;
        q.capacity = 12;
        q.stable_capacity = 12;
        q.proof = present(START + 100);
        assert_eq!(
            ctrl.evaluate(&cfg, START + 100, &q).path,
            Some(TransferPath::Grace)
        );
        if success {
            add(&mut ctrl, &cfg, 100, START + 200, SOURCE, "a");
            complete(&mut ctrl, &cfg, 100, START + 300);
        }
        ctrl.evaluate(&cfg, START + 301, &q);
        ctrl.evaluate(&cfg, START + 120_301, &q);
        let end = START + 180_100;
        assert!(!ctrl.evaluate(&cfg, end, &q).allowed);
        q.arrived_ms = end + 1;
        let d = ctrl.evaluate(&cfg, end + 1, &q);
        assert_eq!(d.allowed, before && after && success, "{d:?}");
        if d.allowed {
            assert_eq!(d.path, Some(TransferPath::Resume));
            assert_eq!(d.remaining, 3);
            // A live edit cannot add a new class to a previous incident.
            q.attempt.class = "claude_code:medium".into();
            let partial = &mut cfg.claude.failover[0].partial;
            partial.request_classes = vec!["stateless_text".into(), "claude_code".into()];
            let code = ctrl.evaluate(&cfg, end + 2, &q);
            assert_eq!(code.allowed, code_before, "{code:?}");
            cfg.claude.failover[0].partial.request_classes.pop();
            assert!(!ctrl.evaluate(&cfg, end + 3, &q).allowed);
        }
    }
}

#[test]
fn automatic_capacity_requires_fresh_proof_after_last_claude_leaves_the_pool() {
    for (automatic, empty_start) in [(true, true), (false, true), (true, false)] {
        let mut cfg = settings();
        cfg.claude.failover[0].automatic = automatic;
        cfg.claude.failover[0].allow_empty_start = empty_start;
        let mut c = Failover::default();
        let mut q = input();
        c.evaluate(&cfg, START, &q);
        q = full();
        q.scope_version += 1;
        q.proof.seen_claude = false;
        assert!(!c.evaluate(&cfg, START + 1, &q).allowed);
        q.proof = absent(START + 9_000);
        q.proof.seen_claude = false;
        assert_eq!(
            c.evaluate(&cfg, START + 9_000, &q).allowed,
            automatic && empty_start
        );
    }
}

#[test]
fn restored_selector_cannot_extend_approval_or_bypass_a_changed_binding() {
    for (changed, empty_start) in [(false, true), (true, true), (false, false)] {
        let mut cfg = settings();
        cfg.claude.failover[0].automatic = true;
        cfg.claude.failover[0].allow_empty_start = empty_start;
        let mut c = Failover::default();
        let mut q = full();
        assert!(c.evaluate(&cfg, START, &q).allowed);
        let key = scope_key(&cfg, &q.attempt, &q.rule);
        let deadline = c.scopes[&key].quality_deadline(u64::MAX);
        c.invalidate_binding(START + 1, "first", "a", &q.rule, Some(SOURCE), true);
        if changed {
            q.scope_version += 1;
        }
        q.proof.seen_claude = false;
        assert!(!c.evaluate(&cfg, START + 2, &q).allowed);
        assert_eq!(c.scopes[&key].quality_deadline(u64::MAX), deadline);
        q.proof = absent(START + 9_000);
        q.proof.seen_claude = false;
        assert_eq!(
            c.evaluate(&cfg, START + 9_000, &q).allowed,
            !changed && empty_start
        );
    }
}

#[test]
fn mapped_scheduling_shares_target_tokens_across_overrides_without_mutating_previews() {
    let mut cfg = settings();
    cfg.transfer_target[0].start_burst = 1;
    cfg.transfer_target[0].starts_per_second = 1;
    cfg.claude.failover[0].automatic = true;
    cfg.claude.failover[0].source_models = vec!["claude*".into()];
    let mut override_rule = cfg.claude.failover[0].clone();
    override_rule.name = "sonnet".to_owned();
    override_rule.selector = Some(Box::new(crosslane_core::config::ModelMappingRule {
        kind: "fallback".to_owned(),
        name: "sonnet".to_owned(),
        source_models: vec!["claude-sonnet*".into()],
        target_models: vec![TARGET.to_owned()],
        ..Default::default()
    }));
    cfg.claude.failover.insert(0, override_rule);
    let mut c = Failover::default();
    let q = full();
    send(&mut c, &cfg, &q, 1, START);
    let mut custom = full();
    custom.attempt.model = SECOND.to_owned();
    custom.attempt.root = 2;
    custom.rule = "sonnet".to_owned();
    custom.group_status = ProofStatus::Present;
    let previous = serde_json::to_value(&c).unwrap();
    for _ in 0..3 {
        let diag = c.preview(&cfg, START + 100, &custom);
        assert_eq!(diag.reason, "target_rate");
        assert_eq!(diag.next_start_ms, Some(START + 1000));
    }
    assert_eq!(previous, serde_json::to_value(&c).unwrap());
    assert_eq!(c.evaluate(&cfg, START + 100, &custom).reason, "target_rate");
    assert_eq!(
        c.evaluate(&cfg, START + 1000, &custom).reason,
        "model_absent"
    );
    custom.rule = q.rule;
    assert_eq!(
        c.evaluate(&cfg, START + 1000, &custom).reason,
        "rule_unavailable"
    );
}

#[test]
fn mapped_scheduling_splits_a_legacy_authority_on_restart_without_resetting_the_budget() {
    let mut cfg = settings();
    cfg.transfer_target[0].start_burst = 1;
    cfg.transfer_target[0].starts_per_second = 1;
    let mut c = Failover::default();
    let mut q = full();
    send(&mut c, &cfg, &q, 1, START);
    complete(&mut c, &cfg, 1, START + 5);
    assert_eq!(c.scopes.len(), 1);
    assert_eq!(c.scopes.values().next().unwrap().models.len(), 2);
    let mut restored: Failover = serde_json::from_value(serde_json::to_value(c).unwrap()).unwrap();
    cfg.claude.failover[0].automatic = true;
    restored.restart(START + 10);
    restored.tick(&cfg, START + 11);
    assert_eq!(restored.scopes.len(), 2);
    q.authorized_sources = vec![SOURCE.to_owned()];
    let history = restored.history(&cfg, &q).unwrap();
    assert_eq!(history["first_transfer_success_ms"], START + 5);
    assert_eq!(restored.preview(&cfg, START + 12, &q).reason, "target_rate");
    restored.tick(&cfg, START + 13);
    assert_eq!(restored.scopes.len(), 2);
}

#[test]
fn primary_completion_cannot_confirm_a_different_fallback_rule_after_reload() {
    let mut cfg = settings();
    cfg.claude.failover[0].automatic = true;
    let mut c = Failover::default();
    let q = input();
    c.evaluate(&cfg, START, &q);
    add(&mut c, &cfg, 1, START + 1, SOURCE, "a");
    let mut override_rule = cfg.claude.failover[0].clone();
    override_rule.name = "new".into();
    cfg.claude.failover.insert(0, override_rule);
    let mut other = input();
    other.rule = "new".into();
    c.evaluate(&cfg, START + 1, &other);
    complete(&mut c, &cfg, 1, START + 5);
    assert!(c.history(&cfg, &other).unwrap()["last_primary_success_ms"].is_null());
    assert_eq!(
        c.history(&cfg, &q).unwrap()["last_primary_success_ms"],
        START + 5
    );
}
