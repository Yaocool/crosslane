use super::*;

#[test]
fn demand_uses_only_deduplicated_protected_work_and_latest_warmup() {
    let mut cfg = automatic();
    cfg.mode = UntaggedMode::Observe;
    cfg.claude.baseline_concurrency = 0;
    let mut data = roster(120);
    for m in &mut data[..30] {
        m.active = 1;
        m.sent = 1;
    }
    for m in &mut data[30..50] {
        m.present = false;
        m.active = 1;
        m.sent = 1;
    }
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    assert_eq!((r.report().pressure, r.report().target), (30, 19));
    for m in &mut data[..30] {
        m.active = 2;
        m.sent = 2;
    }
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    assert_eq!((r.report().pressure, r.report().target), (60, 38));
}

#[test]
fn fifty_plus_thirty_short_peak_obeys_one_shared_sixteen_lane_budget() {
    let mut r = Rotation::default();
    let mut cfg = automatic();
    cfg.claude.sustained_load.mode = SustainedLoadMode::Off;
    let data = roster(120);
    refresh(&mut r, 0, &cfg, &data);
    let duty = ready(&r, &data);
    let mut baseline = Vec::new();
    for &idx in duty.iter().chain(duty.iter().take(18)) {
        baseline.push(serve(&mut r, 1, &data[idx], OPUS, false));
    }
    assert_eq!(r.report().active, 50);
    for &idx in &duty[18..] {
        baseline.push(serve(&mut r, 2, &data[idx], SONNET, false));
    }
    assert_eq!(r.report().burst, 16);
    let mut temporary = Vec::new();
    for &idx in &duty[..16] {
        temporary.push(serve(&mut r, 3, &data[idx], SONNET, true));
    }
    assert_eq!(r.report().active, 80);
    assert_eq!(r.report().borrowed, 16);
    for &idx in &duty {
        assert!(r.reserve(3, &data[idx].id, OPUS, true).is_none());
    }
    r.finish(4, temporary.pop().unwrap(), Outcome::Success);
    assert_eq!(r.report().borrowed, 15);
    assert!(!r.view(&data[duty[15]].id, OPUS).burst);
    assert!(r.view(&data[duty[16]].id, OPUS).burst);
    for p in temporary {
        r.finish(5, p, Outcome::Success);
    }
    for p in baseline {
        r.finish(1000, p, Outcome::Success);
    }
    refresh(&mut r, 6000, &cfg, &data);
    assert_eq!(r.report().borrowed, 0);
    assert!(r.surge.since.is_some());
    refresh(&mut r, 60005, &cfg, &data);
    for &idx in &duty {
        serve(&mut r, 60005, &data[idx], OPUS, false);
        serve(&mut r, 60005, &data[idx], SONNET, false);
    }
    assert_eq!(r.report().burst, 16, "{:?}", r.report());
}

#[test]
fn uncommitted_burst_rolls_back_and_a_release_cannot_be_applied_twice() {
    let mut r = Rotation::default();
    let cfg = automatic();
    let data = roster(120);
    refresh(&mut r, 0, &cfg, &data);
    let user = &data[ready(&r, &data)[0]];
    let mut first = r.reserve(0, &user.id, OPUS, false).unwrap();
    let mut second = r.reserve(0, &user.id, SONNET, false).unwrap();
    let loan = r.reserve(0, &user.id, OPUS, true).unwrap();
    assert!(r.start(1, &mut second));
    assert!(r.start(1, &mut first));
    assert!(!r.start(1, &mut first));
    assert_eq!(r.report().active, 3);
    assert_eq!(r.report().sent, 2);
    r.finish(2, loan.clone(), Outcome::Cancelled);
    r.finish(2, loan, Outcome::Cancelled);
    assert_eq!(r.report().active, 2);
    assert!(r.view(&user.id, OPUS).burst);
    // A failed send never consumes the short peak cooldown.
    let mut second_borrow = r.reserve(10 * SECOND, &user.id, OPUS, true).unwrap();
    assert!(r.start(10 * SECOND, &mut second_borrow));
    r.finish(11 * SECOND, first, Outcome::Success);
    assert_eq!(r.report().borrowed, 0);
    assert!(!r.view(&user.id, OPUS).burst);
}

#[test]
fn retiring_burst_and_old_drains_are_charged_to_the_next_batch() {
    let mut cfg = automatic();
    cfg.rotation.handoff = RotationHandoff::Batch;
    cfg.rotation.near_handoff_minutes = 0;
    let mut r = Rotation::default();
    let data = roster(120);
    refresh(&mut r, 0, &cfg, &data);
    let old = ready(&r, &data);
    let edge = 180 * MINUTE;
    for &idx in &old[..4] {
        for _ in 0..2 {
            serve(&mut r, edge - 1, &data[idx], OPUS, false);
        }
        serve(&mut r, edge - 1, &data[idx], OPUS, true);
    }
    refresh(&mut r, edge, &cfg, &data);
    let new = ready(&r, &data);
    assert_eq!(r.report().borrowed, 4);
    assert_eq!(r.report().draining, 4);
    for &idx in &new {
        for _ in 0..2 {
            serve(&mut r, edge, &data[idx], SONNET, false);
        }
    }
    // 64 regular, 12 old (including 4 borrowed). Only 4 remain.
    assert_eq!(r.report().burst, 4);
    for &idx in &new[..4] {
        serve(&mut r, edge, &data[idx], OPUS, true);
    }
    assert_eq!(r.report().active, 80);
    assert_eq!(r.report().burst, 0);
}

#[test]
fn adaptive_amounts_increase_only_once_per_step_and_do_not_count_a_third_lane_twice() {
    let cfg = automatic();
    for (count, expected, extra) in [(60, 63, 16), (48, 63, 0)] {
        let mut r = Rotation::default();
        let mut data = roster(count);
        refresh(&mut r, 0, &cfg, &data);
        let duty = ready(&r, &data);
        for (i, &idx) in duty.iter().enumerate() {
            let earlier = i * 2;
            let demand = 50usize.saturating_sub(earlier).min(2);
            data[idx].sent = demand;
            data[idx].active = demand;
        }
        let pressure = Pressure {
            waiting: 50usize.saturating_sub(duty.len() * 2),
            ..Default::default()
        };
        r.reconcile(0, &cfg, 50, &data, pressure);
        let mut previous = duty.len() * 2;
        for n in 1..=8 {
            r.reconcile(n * 5 * SECOND, &cfg, 50, &data, pressure);
            let current = r.report().ordinary;
            assert!(current >= previous && current - previous <= duty.len().div_ceil(8));
            r.reconcile(n * 5 * SECOND, &cfg, 50, &data, pressure);
            assert_eq!(current, r.report().ordinary);
            previous = current;
        }
        for &idx in &duty {
            data[idx].active = r.view(&data[idx].id, OPUS).ordinary;
        }
        refresh(&mut r, 40 * SECOND + 1, &cfg, &data);
        let summary = r.report();
        assert_eq!(summary.ordinary, expected, "{summary:?}");
        assert_eq!(summary.burst, extra);
    }
}

#[test]
fn waiting_for_a_connection_does_not_raise_load_or_grant_an_extra_lane() {
    let mut cfg = automatic();
    cfg.claude.baseline_concurrency = 0;
    let mut data = roster(120);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let idx = ready(&r, &data)[0];
    data[idx].active = 2;
    let wait = Pressure {
        shared_busy: true,
        waiting: 100,
        ..Default::default()
    };
    for t in [0, 10, 60, 180, 300] {
        r.reconcile(t * SECOND, &cfg, 50, &data, wait);
    }
    let v = r.view(&data[idx].id, OPUS);
    assert_eq!(v.sent, 0);
    assert!(!v.burst && !v.hot && !v.watch);
    assert_eq!(v.short_mean, Some(0.0));
    assert_eq!(r.report().ordinary, 8);
}

#[test]
fn heat_is_weighted_by_elapsed_time_and_not_just_request_count() {
    let cfg = manual(2, 3);
    let mut data = roster(8);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let duty = ready(&r, &data);
    let (a, b) = (duty[0], duty[1]);
    data[a].sent = 1;
    data[b].sent = 2;
    for second in [0, 45, 60, 120, 300] {
        refresh(&mut r, second * SECOND, &cfg, &data);
        let (one, two) = (r.view(&data[a].id, OPUS), r.view(&data[b].id, OPUS));
        assert!(!one.hot && !one.watch);
        assert_eq!(two.watch, second >= 45);
        assert_eq!(two.hot, second >= 120);
        if second >= 60 {
            assert_eq!(one.short_mean, Some(0.5));
            assert_eq!(two.short_mean, Some(1.0));
        }
    }
    assert_eq!(r.view(&data[b].id, OPUS).full_ratio, Some(1.0));
    let id = data[b].id.clone();
    // A soft hot flag must not remove a legal remaining regular slot.
    assert!(r.reserve(300 * SECOND, &id, OPUS, false).is_some());
    assert_eq!(r.view(&id, OPUS).ordinary, 3);
}

#[test]
fn full_ratio_and_over_target_duration_are_measured_independently() {
    let cfg = manual(2, 3);
    let mut data = roster(8);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let duty = ready(&r, &data);
    let (a, b) = (duty[0], duty[1]);
    data[b].sent = 3;
    for minute in 0..5 {
        data[a].sent = 2;
        refresh(&mut r, minute * MINUTE, &cfg, &data);
        data[a].sent = 1;
        refresh(&mut r, minute * MINUTE + 48 * SECOND, &cfg, &data);
    }
    refresh(&mut r, 300 * SECOND, &cfg, &data);
    let (first, second) = (r.view(&data[a].id, OPUS), r.view(&data[b].id, OPUS));
    assert_eq!(first.full_ratio, Some(0.8));
    assert!(first.hot);
    assert_eq!(first.excess_ms, 0);
    assert!(second.hot);
    assert_eq!(second.excess_ms, 300 * SECOND);
    assert_eq!(second.over_target_ms, 300 * SECOND);
}

#[test]
fn exact_handoff_keeps_heat_and_unknown_metrics_never_cool_an_identity() {
    let cfg = manual(2, 2);
    let data = roster(8);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let user = &data[ready(&r, &data)[0]];
    let first = serve(&mut r, 0, user, OPUS, false);
    let other = serve(&mut r, 0, user, SONNET, false);
    r.finish(80 * SECOND, first, Outcome::Success);
    let second = serve(&mut r, 80 * SECOND, user, OPUS, false);
    refresh(&mut r, 120 * SECOND, &cfg, &data);
    assert!(r.view(&user.id, OPUS).hot);
    r.finish(120 * SECOND, second, Outcome::Success);
    r.finish(120 * SECOND, other, Outcome::Success);
    let missing = Pressure {
        metrics_missing: true,
        ..Default::default()
    };
    r.reconcile(121 * SECOND, &cfg, 50, &data, missing);
    r.reconcile(421 * SECOND, &cfg, 50, &data, missing);
    assert!(r.view(&user.id, OPUS).hot);
    refresh(&mut r, 422 * SECOND, &cfg, &data);
    assert!(r.view(&user.id, OPUS).hot);
    refresh(&mut r, 542 * SECOND, &cfg, &data);
    assert!(!r.view(&user.id, OPUS).hot);
}

#[test]
fn hold_disables_new_borrows_without_interrupting_active_streams() {
    let mut cfg = automatic();
    let data = roster(120);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let ids = ready(&r, &data);
    for &i in &ids[..2] {
        serve(&mut r, 0, &data[i], OPUS, false);
        serve(&mut r, 0, &data[i], OPUS, false);
    }
    let third = serve(&mut r, 0, &data[ids[0]], OPUS, true);
    let mut unsent = r.reserve(0, &data[ids[1]].id, OPUS, true).unwrap();
    cfg.mode = UntaggedMode::Hold;
    refresh(&mut r, 1, &cfg, &data);
    assert_eq!(r.report().on_duty, 32);
    assert_eq!(r.report().sent, 5);
    assert!(!r.start(1, &mut unsent));
    r.finish(1, unsent, Outcome::Cancelled);
    r.finish(2, third, Outcome::Success);
    assert_eq!(r.report().sent, 4);
    assert_eq!(r.report().burst, 0);
}

#[test]
fn transferred_latency_alone_cannot_increase_claude_allocation() {
    let data = roster(120);
    let cfg = automatic();
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    for n in 1..=150 {
        r.reconcile(
            n * SECOND,
            &cfg,
            50,
            &data,
            Pressure {
                diverted: 100,
                ..Default::default()
            },
        );
    }
    let report = r.report();
    assert_eq!(
        (report.target, report.ordinary, report.slow_p95),
        (32, 64, Some(0))
    );
}

#[test]
fn overload_requires_independent_identities_and_recovers_with_fresh_real_success() {
    let cfg = automatic();
    let data = roster(120);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let active = ready(&r, &data);
    let unaffected = &data[active[4]];
    let late = serve(&mut r, 0, &data[active[5]], OPUS, false);
    for n in 1..=97 {
        let request = serve(&mut r, n, unaffected, OPUS, false);
        r.finish(n, request, Outcome::Success);
    }
    for (index, &i) in active[..3].iter().enumerate() {
        let at = SECOND + index as u64;
        let request = serve(&mut r, at, &data[i], OPUS, false);
        r.finish(at, request, Outcome::Overload);
        refresh(&mut r, at, &cfg, &data);
        assert_eq!(r.report().triggered_overloads, usize::from(index == 2));
        if index == 0 {
            assert!(!r.view(&unaffected.id, OPUS).frozen);
        }
    }
    assert!(r.view(&unaffected.id, OPUS).frozen);
    assert!(!r.view(&unaffected.id, SONNET).frozen);
    r.finish(5 * SECOND, late, Outcome::Success);
    refresh(&mut r, 122 * SECOND, &cfg, &data);
    assert_eq!(r.report().triggered_overloads, 1);
    let fresh = serve(&mut r, 123 * SECOND, unaffected, OPUS, false);
    r.finish(124 * SECOND, fresh, Outcome::Success);
    refresh(&mut r, 124 * SECOND, &cfg, &data);
    assert_eq!(r.report().triggered_overloads, 0);
}

#[test]
fn soft_rebalance_replaces_at_most_one_hot_worker_and_drains_real_calls() {
    let mut cfg = automatic();
    cfg.claude.sustained_load.max_swaps_per_batch = 1;
    let mut data = roster(120);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let active = ready(&r, &data);
    for &i in &active[..4] {
        data[i].sent = 2;
        data[i].active = 2;
    }
    refresh(&mut r, 1, &cfg, &data);
    for t in [120, 121, 122, 240, 360] {
        refresh(&mut r, t * SECOND + 1, &cfg, &data);
        let report = r.report();
        assert_eq!((report.available, report.draining, report.sent), (32, 1, 8));
    }
    for &i in &active[..4] {
        data[i].sent = 0;
        data[i].active = 0;
    }
    refresh(&mut r, 361 * SECOND, &cfg, &data);
    assert_eq!((r.report().available, r.report().resting), (32, 1));
}

#[test]
fn configured_occupancy_windows_keep_attempts_distinct_from_unique_roots() {
    let data = roster(18);
    let mut cfg = manual(4, 2);
    cfg.claude.adaptive.duration_window_seconds = 60;
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let i = ready(&r, &data)[0];
    for (n, (root, duration)) in [(100, 100), (100, 200), (101, 300)].into_iter().enumerate() {
        let now = n as u64 * SECOND;
        let mut p = r.reserve(now, &data[i].id, OPUS, false).unwrap();
        r.set_root(&mut p, root);
        assert!(r.start(now, &mut p));
        r.finish(now + duration, p, Outcome::Success);
    }
    refresh(&mut r, 3 * SECOND, &cfg, &data);
    let report = r.report();
    assert_eq!(
        (
            report.roots_5s,
            report.roots_60s,
            report.attempts_5s,
            report.attempts_60s
        ),
        (2, 2, 3, 3)
    );
    assert_eq!(
        (
            report.occupancy_samples,
            report.occupancy_mean_ms,
            report.occupancy_p95_ms
        ),
        (3, Some(200), Some(300))
    );
    refresh(&mut r, 61 * SECOND, &cfg, &data);
    assert_eq!(
        (
            r.report().roots_5s,
            r.report().roots_60s,
            r.report().occupancy_samples
        ),
        (0, 1, 2)
    );
    refresh(&mut r, 63 * SECOND, &cfg, &data);
    assert_eq!(r.report().occupancy_samples, 0);
}

#[test]
fn five_minutes_of_one_hundred_completions_per_second_keep_the_early_slow_half() {
    let mut r = Rotation::default();
    let cfg = automatic();
    let data = roster(12);
    refresh(&mut r, 0, &cfg, &data);
    for n in 1..=30_000 {
        let at = SECOND + n * 10;
        let duration = if n <= 15_000 { 800 } else { 200 };
        r.demand.completed(at, at - duration);
    }
    refresh(&mut r, 301 * SECOND, &cfg, &data);
    let report = r.report();
    assert_eq!(report.occupancy_window_seconds, 300);
    assert!(!report.occupancy_truncated);
    assert_eq!(report.occupancy_samples, 30_000);
    assert_eq!(report.occupancy_mean_ms, Some(500));
    assert_eq!(report.occupancy_p95_ms, Some(800));
}

#[test]
fn duration_overflow_is_visible_until_the_evicted_samples_leave_the_window() {
    let mut r = Rotation::default();
    let cfg = automatic();
    let data = roster(12);
    refresh(&mut r, 0, &cfg, &data);
    for _ in 0..40_000 {
        r.demand.completed(SECOND, 0);
    }
    r.demand.completed(2 * SECOND, 0);
    refresh(&mut r, 3 * SECOND, &cfg, &data);
    let report = r.report();
    assert!(report.occupancy_truncated);
    assert!(report.occupancy_samples < 40_000);
    assert!(!report.traffic_truncated);
    let restarted: Rotation = serde_json::from_slice(&serde_json::to_vec(&r).unwrap()).unwrap();
    assert_eq!(restarted.report().occupancy_samples, 0);
    assert!(restarted.report().occupancy_mean_ms.is_none());
    refresh(&mut r, 301 * SECOND, &cfg, &data);
    let report = r.report();
    assert!(!report.occupancy_truncated);
    assert_eq!(report.occupancy_samples, 1);
    assert_eq!(report.occupancy_mean_ms, Some(2_000));
}

#[test]
fn preflight_rechecks_a_loan_that_crosses_the_near_handoff_boundary() {
    let data = roster(120);
    let mut cfg = automatic();
    cfg.rotation.handoff = RotationHandoff::Batch;
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let m = &data[ready(&r, &data)[0]];
    let t = 175 * MINUTE;
    refresh(&mut r, t - 1, &cfg, &data);
    serve(&mut r, t - 1, m, OPUS, false);
    serve(&mut r, t - 1, m, OPUS, false);
    let mut loan = r.reserve(t - 1, &m.id, OPUS, true).unwrap();
    assert!(r.valid(t - 1, &loan));
    assert!(!r.start(t, &mut loan));
    r.finish(t, loan, Outcome::Cancelled);
    assert_eq!(r.report().borrowed, 0);
}

#[test]
fn a_new_batch_cannot_double_scale_against_the_same_saturated_sample() {
    let data = roster(120);
    let cfg = automatic();
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let pressure = Pressure {
        waiting: 100,
        ..Default::default()
    };
    for at in [0, 5 * SECOND, 10 * SECOND, 15 * SECOND] {
        r.reconcile(at, &cfg, 50, &data, pressure);
    }
    assert!(r.report().target > 32);
    let before = r.report().ordinary;
    for at in [15 * SECOND + 1, 15 * SECOND + 900] {
        r.reconcile(at, &cfg, 50, &data, pressure);
        assert_eq!(r.report().ordinary, before);
    }
    r.reconcile(16 * SECOND, &cfg, 50, &data, pressure);
    assert!(r.report().ordinary > before);
}

#[test]
fn a_socket_owner_can_commit_the_final_loan_but_cannot_bypass_other_checks() {
    let data = roster(120);
    let cfg = automatic();
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let active = ready(&r, &data);
    let mut loans = Vec::new();
    for &i in &active[..4] {
        let m = &data[i];
        serve(&mut r, 1, m, OPUS, false);
        serve(&mut r, 1, m, OPUS, false);
        loans.push(r.reserve(1, &m.id, OPUS, true).unwrap());
    }
    let pressure = Pressure {
        shared_busy: true,
        ..Default::default()
    };
    r.reconcile(2, &cfg, 50, &data, pressure);
    assert!(!r.valid(2, &loans[0]));
    assert!(r.valid_with_stream(2, &loans[0]));
    assert!(r.start_with_stream(2, &mut loans[0]));
    assert!(!r.start_with_stream(2, &mut loans[0]));
    r.reconcile(
        3,
        &cfg,
        50,
        &data,
        Pressure {
            metrics_missing: true,
            ..pressure
        },
    );
    assert!(!r.valid_with_stream(3, &loans[1]));
    assert!(!r.start_with_stream(3, &mut loans[1]));
    r.reconcile(4, &cfg, 50, &data, pressure);
    assert!(!r.start_with_stream(5001, &mut loans[2]));
    let mut lower = cfg.clone();
    lower.mode = UntaggedMode::Hold;
    r.reconcile(5, &lower, 50, &data, pressure);
    assert!(!r.start_with_stream(5, &mut loans[3]));
}

#[test]
fn cooldown_hint_never_grants_a_slot_or_predicts_unverified_return() {
    let mut data = roster(20);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let active = ready(&r, &data);
    let standby = data.iter().position(|m| !r.blocked(&m.id)).unwrap();
    let eligible = active[0];
    let consent = active[1];
    let full = active[2];
    let p = serve(&mut r, 0, &data[consent], OPUS, false);
    r.finish(1, p, Outcome::Unavailable);
    for i in [eligible, consent, full, standby] {
        data[i].eligible = false;
        data[i].lost = i == consent;
    }
    data[full].active = 2;
    refresh(&mut r, 1, &cfg, &data);
    let hint = r.view(&data[eligible].id, OPUS);
    assert_eq!((hint.ordinary, hint.after_cooldown, hint.stable), (0, 2, 0));
    assert_eq!(r.view(&data[eligible].id, "unknown").after_cooldown, 0);
    assert_eq!(r.view(&data[eligible].id, "").after_cooldown, 0);
    assert!(r.reserve(1, &data[eligible].id, OPUS, false).is_none());
    for i in [consent, full, standby, active[3]] {
        assert_eq!(r.view(&data[i].id, OPUS).after_cooldown, 0);
    }
    refresh(&mut r, 16 * SECOND, &cfg, &data);
    assert_eq!(r.view(&data[eligible].id, OPUS).after_cooldown, 0);
}

#[test]
fn accelerating_rate_advances_review_without_opening_any_slots() {
    let cfg = automatic();
    let data = roster(120);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let before = r.report();
    for i in ready(&r, &data).into_iter().take(4) {
        let mut permit = r.reserve(1_000, &data[i].id, OPUS, false).unwrap();
        r.set_root(&mut permit, i as u64);
        assert!(r.start(1_000, &mut permit));
        r.finish(1_000, permit, Outcome::Success);
    }
    assert_eq!(r.report_at(1_000).roots_5s, 4);
    refresh(&mut r, 4_000, &cfg, &data);
    assert_eq!(r.calendar.last_review, 0);
    refresh(&mut r, 5_000, &cfg, &data);
    assert_eq!(r.calendar.last_review, 5_000);
    let after = r.report();
    assert_eq!(
        (after.target, after.ordinary, after.hard_limit),
        (before.target, before.ordinary, before.hard_limit)
    );
    assert_eq!(r.report_at(6_000).roots_5s, 0);
    assert_eq!(r.report_at(61_000).roots_60s, 0);
}

#[test]
fn truncated_traffic_cannot_trigger_review_and_is_marked_until_it_expires() {
    let mut r = Rotation::default();
    for id in 0..20_000 {
        r.demand.started(0, id);
    }
    assert!(r.report_at(1).traffic_truncated);
    assert!(!r.demand.traffic_at(1).accelerating());
    assert!(!r.report_at(MINUTE).traffic_truncated);
}

#[test]
fn more_than_one_sample_buffer_of_attempts_cannot_inflate_the_overload_rate() {
    let mut r = Rotation::default();
    let cfg = manual(2, 2);
    let data = roster(12);
    refresh(&mut r, 0, &cfg, &data);
    let mut hold = Reservation {
        id: String::new(),
        model: OPUS.to_owned(),
        generation: 1,
        model_epoch: 0,
        trial_step: None,
        started: None,
        lane: 0,
    };
    for n in 0..10_000 {
        let at = n * 5;
        hold.started = Some(at);
        r.faults.started(at, &mut hold, &r.policy);
        if n % 100 == 0 && n < 9_000 {
            hold.id = format!("err{n}");
            r.faults
                .finished(at, &hold, n, Outcome::Overload, &r.policy);
        }
    }
    refresh(&mut r, 50 * SECOND, &cfg, &data);
    assert_eq!(r.report().triggered_overloads, 0, "90/10000 is under 1%");
    let snapshot = serde_json::to_vec(&r).unwrap();
    let mut after: Rotation = serde_json::from_slice(&snapshot).unwrap();
    after.restart(50 * SECOND);
    refresh(&mut after, 50 * SECOND, &cfg, &data);
    assert_eq!(
        after.report().triggered_overloads,
        0,
        "retain the same denominator on restart"
    );
    // Once the entire measurement window has elapsed, older starts
    // must not dilute a new, genuine overload.
    for n in 0..100 {
        let at = 120 * SECOND;
        hold.started = Some(at);
        hold.id = format!("late{n}");
        after.faults.started(at, &mut hold, &after.policy);
        if n < 3 {
            after
                .faults
                .finished(at, &hold, n, Outcome::Overload, &after.policy);
        }
    }
    refresh(&mut after, 120 * SECOND, &cfg, &data);
    assert_eq!(
        after.report().triggered_overloads,
        1,
        "expired starts no longer count"
    );
    // These are terminal events for already started calls.
    hold.started = Some(50 * SECOND);
    for n in 0..10 {
        hold.id = format!("more{n}");
        r.faults
            .finished(50 * SECOND, &hold, n, Outcome::Overload, &r.policy);
    }
    refresh(&mut r, 50 * SECOND + 1, &cfg, &data);
    assert_eq!(r.report().triggered_overloads, 1, "100/10000 reaches 1%");
}

#[test]
fn soft_swap_cannot_reduce_a_shared_models_regular_capacity() {
    let mut cfg = manual(4, 2);
    cfg.claude.sustained_load.max_swaps_per_batch = 1;
    let mut data = roster(18);
    for user in &mut data {
        user.models = vec![SONNET.into()];
    }
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let active = ready(&r, &data);
    let i = active[0];
    restore_opus(&mut data, &active[..2]);
    data[i].sent = 2;
    data[i].active = 2;
    refresh(&mut r, 1, &cfg, &data);
    assert_eq!(model_total(&r, &data, OPUS), 4);
    refresh(&mut r, 120 * SECOND + 1, &cfg, &data);
    assert_eq!(model_total(&r, &data, OPUS), 4);
    assert!(r.view(&data[i].id, OPUS).hot);
    assert_eq!(r.report().draining, 0);
    let standby = (0..data.len())
        .filter(|j| !active.contains(j))
        .take(4)
        .collect::<Vec<_>>();
    restore_opus(&mut data, &standby);
    refresh(&mut r, 121 * SECOND, &cfg, &data);
    assert_eq!(model_total(&r, &data, OPUS), 4);
    assert_eq!(r.report().draining, 1);
    assert_eq!(
        standby
            .iter()
            .filter(|&&j| r.view(&data[j].id, OPUS).ordinary == 2)
            .count(),
        1
    );
}

#[test]
fn raising_the_regular_floor_does_not_stack_previous_extra_slots() {
    let mut cfg = automatic();
    cfg.claude.max_concurrent = 4;
    cfg.claude.adaptive.max_limit = 4;
    cfg.claude.adaptive.initial_limit = 3;
    let data = roster(12);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    assert_eq!(model_total(&r, &data, OPUS), 15);
    cfg.claude.adaptive.min_limit = 3;
    refresh(&mut r, SECOND, &cfg, &data);
    assert_eq!(model_total(&r, &data, OPUS), 15);
}

#[test]
fn completions_during_a_metrics_gap_do_not_count_as_verified_recovery() {
    let cfg = manual(4, 2);
    let data = roster(12);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let user = &data[ready(&r, &data)[0]];
    let first = serve(&mut r, 0, user, OPUS, false);
    let second = serve(&mut r, 0, user, SONNET, false);
    refresh(&mut r, 120 * SECOND, &cfg, &data);
    assert!(r.view(&user.id, OPUS).hot);
    let missing = Pressure {
        metrics_missing: true,
        ..Default::default()
    };
    r.reconcile(121 * SECOND, &cfg, 50, &data, missing);
    r.finish(122 * SECOND, first, Outcome::Success);
    r.finish(123 * SECOND, second, Outcome::Success);
    refresh(&mut r, 400 * SECOND, &cfg, &data);
    assert!(r.view(&user.id, OPUS).hot);
    refresh(&mut r, 520 * SECOND, &cfg, &data);
    assert!(!r.view(&user.id, OPUS).hot);
}

#[test]
fn dynamic_capacity_totals_do_not_wrap_with_an_unbounded_global_limit() {
    let mut cfg = automatic();
    let limit = i64::MAX as usize;
    cfg.claude.max_size = 0;
    cfg.claude.max_concurrent = limit;
    cfg.claude.adaptive.mode = AdaptiveMode::Manual;
    cfg.claude.adaptive.manual_limit = limit;
    let mut data = roster(12);
    let mut r = Rotation::default();
    r.reconcile(0, &cfg, 0, &data, Pressure::default());
    assert_eq!(r.report().available, 5);
    assert_eq!(r.report().ordinary, usize::MAX);
    assert_eq!(r.ordinary(), usize::MAX);
    let ids = ready(&r, &data);
    let scope = ids.iter().map(|&i| data[i].id.clone()).collect::<Vec<_>>();
    drop_opus(&mut data, &ids[..1]);
    r.reconcile(SECOND, &cfg, 0, &data, Pressure::default());
    assert!(r.has_loss(OPUS, &scope));
    assert!(r.has_loss(OPUS, &[]));
    restore_opus(&mut data, &ids[..1]);
    r.reconcile(2 * SECOND, &cfg, 0, &data, Pressure::default());
    assert_eq!(r.report().ordinary, usize::MAX);
}

#[test]
fn soft_swap_protects_the_only_successor_of_a_rare_model() {
    let mut cfg = manual(4, 2);
    cfg.claude.sustained_load.max_swaps_per_batch = 1;
    let mut data = roster(18);
    for user in &mut data {
        user.models = vec![SONNET.into()];
    }
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let active = ready(&r, &data);
    let i = active[0];
    let spare = (0..data.len()).find(|j| !active.contains(j)).unwrap();
    restore_opus(&mut data, &[i, spare]);
    data[i].sent = 2;
    data[i].active = 2;
    refresh(&mut r, 1, &cfg, &data);
    let all = data.iter().map(|m| m.id.clone()).collect::<Vec<_>>();
    assert_eq!(r.sustainable_capacity(OPUS, &all), 2);
    refresh(&mut r, 120 * SECOND + 1, &cfg, &data);
    assert_eq!(r.sustainable_capacity(OPUS, &all), 2);
    assert_eq!(r.report().draining, 0);
}
