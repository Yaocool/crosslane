//! Small, homogeneous inventories expose one-seat gaps hidden by a larger
//! reserve. Times are deliberately independent of the timer's arrival phase.
use super::*;

fn timing(cfg: &mut UntaggedConfig, active: u64, rest: u64) {
    let r = &mut cfg.rotation;
    r.active_minutes = active;
    r.rest_minutes = rest;
    r.batch_interval_minutes = (active / 6).max(1);
    r.prepare_minutes = (active / 6).min(5);
    r.near_handoff_minutes = r.prepare_minutes;
    r.drain_budget_minutes = active.saturating_sub(rest + r.prepare_minutes).min(15);
}

#[test]
fn a_late_timer_does_not_defer_an_idle_two_member_handoff() {
    let mut cfg = manual(1, 2);
    timing(&mut cfg, 1, 1);
    let data = roster(2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let first = &data[ready(&r, &data)[0]].id;
    for i in 1..=20 {
        let jitter = if i % 2 == 0 { 50 } else { 850 };
        refresh(&mut r, i * MINUTE + jitter, &cfg, &data);
        assert_eq!(r.report().available, 1, "late timer at minute {i}");
        if i % 2 == 1 {
            assert_eq!(r.view(first, OPUS).rest_until_ms, (i + 1) * MINUTE);
        } else {
            assert_eq!(r.view(first, OPUS).phase, Phase::OnDuty);
        }
    }
}

#[test]
fn a_call_ending_before_the_late_timer_still_rests_from_the_real_end() {
    let mut cfg = manual(1, 2);
    timing(&mut cfg, 1, 1);
    let data = roster(2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let first = &data[ready(&r, &data)[0]];
    let call = serve(&mut r, MINUTE - 1, first, OPUS, false);
    r.finish(MINUTE + 200, call, Outcome::Success);
    refresh(&mut r, MINUTE + 900, &cfg, &data);
    assert_eq!(r.view(&first.id, OPUS).rest_until_ms, 2 * MINUTE + 200);
    refresh(&mut r, 2 * MINUTE + 199, &cfg, &data);
    assert_eq!(r.report().available, 0);
    refresh(&mut r, 2 * MINUTE + 200, &cfg, &data);
    assert_eq!(r.view(&first.id, OPUS).phase, Phase::OnDuty);
}

#[test]
fn a_shortened_shift_never_backdates_an_already_active_identitys_rest() {
    let mut cfg = manual(1, 2);
    timing(&mut cfg, 10, 5);
    let data = roster(4);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let first = &data[ready(&r, &data)[0]].id;
    timing(&mut cfg, 1, 1);
    refresh(&mut r, 6 * MINUTE, &cfg, &data);
    assert_eq!(r.view(first, OPUS).rest_until_ms, 7 * MINUTE);
}

#[test]
fn a_partial_recovery_fills_each_sustainable_seat_and_keeps_the_hold_ceiling() {
    let mut cfg = manual(5, 2);
    timing(&mut cfg, 10, 5);
    cfg.mode = UntaggedMode::Hold;
    let mut data = roster(12);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let old = ready(&r, &data);
    let leaving = data
        .iter()
        .enumerate()
        .filter_map(|(i, _)| (!old.contains(&i)).then_some(i))
        .take(4)
        .collect::<Vec<_>>();
    for &i in &leaving {
        data[i].eligible = false;
        data[i].lost = false;
    }
    let calls = old
        .iter()
        .map(|&i| serve(&mut r, 9 * MINUTE, &data[i], OPUS, false))
        .collect::<Vec<_>>();
    refresh(&mut r, 10 * MINUTE, &cfg, &data);
    assert_eq!((r.report().available, r.report().draining), (3, 5));
    for &i in &leaving {
        data[i].eligible = true;
    }
    refresh(&mut r, 10 * MINUTE + 1, &cfg, &data);
    assert_eq!(r.report().available, 3);
    assert!(!r.reconcile(10 * MINUTE + 2, &cfg, 50, &data, Pressure::default()));
    // Eight identities are usable within the next handoff horizon.
    let mut calls = calls.into_iter();
    r.finish(11 * MINUTE, calls.next().unwrap(), Outcome::Success);
    refresh(&mut r, 11 * MINUTE, &cfg, &data);
    assert_eq!(r.report().available, 4);
    for call in calls {
        r.finish(12 * MINUTE, call, Outcome::Success);
    }
    refresh(&mut r, 12 * MINUTE, &cfg, &data);
    assert_eq!(r.report().available, 5);
    assert_eq!(r.report().resting, 5);
    assert!(r.report().first_gap_ms.is_none());
}

#[test]
fn ordinary_handoff_prefers_an_idle_standby_over_one_with_existing_work() {
    let mut cfg = manual(1, 2);
    timing(&mut cfg, 10, 5);
    let mut data = roster(4);
    let mut r = Rotation::default();
    let mut active = BTreeSet::new();
    for at in [0, 10, 20] {
        refresh(&mut r, at * MINUTE, &cfg, &data);
        active.insert(ready(&r, &data)[0]);
    }
    assert_eq!(active.len(), 3);
    let busy = (0..4).find(|i| !active.contains(i)).unwrap();
    data[busy].active = 2;
    data[busy].sent = 2;
    refresh(&mut r, 30 * MINUTE, &cfg, &data);
    assert_ne!(ready(&r, &data)[0], busy);
}

#[test]
fn the_first_short_batch_gets_a_real_successor_even_if_preparation_starts_at_activation() {
    let data = roster(12);
    let mut cfg = manual(4, 2);
    timing(&mut cfg, 30, 15);
    cfg.rotation.handoff = RotationHandoff::Staggered;
    assert_eq!(
        cfg.rotation.prepare_minutes,
        cfg.rotation.batch_interval_minutes
    );
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let ids = data.iter().map(|m| m.id.clone()).collect::<Vec<_>>();
    assert_eq!(r.report().prebooked, 1);
    assert_eq!(r.sustainable_capacity(OPUS, &ids), 8);
    let booked = data.iter().find(|m| r.prebooked(&m.id)).unwrap();
    refresh(&mut r, 5 * MINUTE, &cfg, &data);
    assert_eq!(r.view(&booked.id, OPUS).phase, Phase::OnDuty);
    assert_eq!(r.report().prebooked, 1);
}

#[test]
fn small_inventories_reach_their_formula_limit_through_repeated_budgeted_drains() {
    // Keep long drain budgets in some short schedules. One minute on and
    // one minute off still takes 17 groups with 15 minutes of allowed drain.
    for (active, rest, prepare, drain) in [
        (1u64, 1u64, 0, 0),
        (1, 1, 0, 15),
        (10, 5, 1, 4),
        (10, 5, 5, 15),
        (30, 15, 5, 10),
        (30, 15, 5, 15),
        (60, 30, 5, 15),
        (180, 150, 5, 15),
    ] {
        let groups = 1 + (rest + prepare + drain).div_ceil(active) as usize;
        for count in [0usize, 1, 2, 3, 4, 6, 8, 12, 24, 40] {
            let reserve = count.div_ceil(10).min(count.saturating_sub(2));
            let ceiling = (count - reserve) / groups;
            for mode in [RotationHandoff::Staggered, RotationHandoff::Batch] {
                let mut cfg = automatic();
                timing(&mut cfg, active, rest);
                cfg.rotation.prepare_minutes = prepare;
                cfg.rotation.drain_budget_minutes = drain;
                cfg.rotation.handoff = mode;
                let mut r = Rotation::default();
                let mut data = roster(count);
                let mut end = vec![0; count];
                let mut now = 0;
                refresh(&mut r, now, &cfg, &data);
                let report = r.report();
                assert_eq!(
                    (
                        report.groups,
                        report.reserve,
                        report.ceiling,
                        report.available
                    ),
                    (groups, reserve, ceiling, ceiling)
                );
                if ceiling == 0 {
                    assert!(!r.has_obligations());
                    continue;
                }
                while now < (groups as u64 + 2) * active * MINUTE {
                    let next = r
                        .seats
                        .iter()
                        .flat_map(|s| [s.deadline, s.deadline.saturating_sub(prepare * MINUTE)])
                        .chain(end.iter().flat_map(|&t| [t, t + rest * MINUTE]))
                        .filter(|&t| t > now)
                        .min()
                        .unwrap();
                    for (m, finished) in data.iter_mut().zip(&mut end) {
                        let w = &r.workers[&m.id];
                        if w.working() && w.deadline == next {
                            *finished = next + drain * MINUTE;
                        }
                        m.active = usize::from(*finished > next);
                        m.sent = m.active;
                    }
                    now = next;
                    refresh(&mut r, now, &cfg, &data);
                    let mut occupied = BTreeSet::new();
                    let mut working = 0;
                    for seat in &r.seats {
                        for id in [seat.holder.as_ref(), seat.prebooked.as_ref()]
                            .into_iter()
                            .flatten()
                        {
                            assert!(occupied.insert(id));
                        }
                    }
                    for (m, &finished) in data.iter().zip(&end) {
                        let w = &r.workers[&m.id];
                        if w.working() {
                            assert!(finished == 0 || now >= finished + rest * MINUTE);
                            assert!(w.deadline > now && w.deadline <= w.start + active * MINUTE);
                            working += 1;
                        }
                    }
                    assert_eq!(working, ceiling, "inventory {count}, {mode:?} {active}/{rest} prep {prepare}, drain {drain}, now {now}");
                }
            }
        }
    }
}

#[test]
fn losing_the_only_successor_preserves_ordinary_slots_without_a_third_lane() {
    let mut cfg = automatic();
    timing(&mut cfg, 10, 5);
    cfg.rotation.handoff = RotationHandoff::Batch;
    let mut data = roster(2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let i = ready(&r, &data)[0];
    for _ in 0..2 {
        serve(&mut r, 0, &data[i], OPUS, false);
    }
    assert!(r.view(&data[i].id, OPUS).burst);
    data[1 - i].eligible = false;
    data[1 - i].lost = false;
    for t in [1, 5, 10, 150] {
        refresh(&mut r, t * SECOND, &cfg, &data);
        let v = r.view(&data[i].id, OPUS);
        assert_eq!(v.ordinary, 2);
        assert!(!v.burst && !v.burst_last_resort);
        assert!(!r.has_loss(OPUS, &[]));
    }
    data[1 - i].eligible = true;
    refresh(&mut r, 151 * SECOND, &cfg, &data);
    assert!(r.view(&data[i].id, OPUS).frozen);
    refresh(&mut r, 271 * SECOND, &cfg, &data);
    assert!(!r.view(&data[i].id, OPUS).frozen);
}

#[test]
fn outstanding_legacy_calls_share_the_burst_budget_after_the_identity_returns() {
    let mut cfg = automatic();
    cfg.claude.burst.target_total = 11;
    let mut data = roster(12);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let i = ready(&r, &data)[0];
    let standby = data.iter().position(|m| !r.blocked(&m.id)).unwrap();
    for _ in 0..2 {
        serve(&mut r, 0, &data[i], OPUS, false);
    }
    assert!(r.view(&data[i].id, OPUS).burst);
    data[standby].active = 1;
    data[standby].sent = 1;
    refresh(&mut r, SECOND, &cfg, &data);
    assert_eq!(r.report().active, 3);
    assert!(!r.view(&data[i].id, OPUS).burst);
    data[standby].active = 0;
    data[standby].sent = 0;
    refresh(&mut r, 2 * SECOND, &cfg, &data);
    assert!(r.view(&data[i].id, OPUS).burst);
}

#[test]
fn a_new_rest_duration_cannot_rewrite_rest_already_due_before_the_reload() {
    let mut cfg = manual(1, 2);
    timing(&mut cfg, 10, 5);
    let data = roster(4);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let first = &data[ready(&r, &data)[0]].id;
    cfg.rotation.rest_minutes = 1;
    refresh(&mut r, 10 * MINUTE + 100, &cfg, &data);
    assert_eq!(r.view(first, OPUS).rest_until_ms, 15 * MINUTE);
}

#[test]
fn an_unsent_third_reservation_keeps_its_ordinary_lane_after_a_new_borrow() {
    let cfg = automatic();
    let data = roster(4);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let worker = &data[ready(&r, &data)[0]];
    let first = serve(&mut r, 1, worker, OPUS, false);
    let _other = serve(&mut r, 1, worker, OPUS, false);
    let mut pending = r.reserve(2, &worker.id, OPUS, true).unwrap();
    assert!(r.is_borrowed(&pending));
    assert!(!r.is_borrowed(&first));
    r.finish(3, first, Outcome::Success);
    assert!(!r.is_borrowed(&pending));
    assert_eq!(r.report().borrowed, 0);
    let mut next = r.reserve(4, &worker.id, OPUS, true).unwrap();
    assert!(r.is_borrowed(&next));
    assert!(!r.is_borrowed(&pending));
    assert!(r.start(5, &mut pending));
    assert_eq!(r.report().borrowed, 1);
    assert!(r.start(6, &mut next));
    assert_eq!(r.report().sent, 3);
    assert!(r.reserve(7, &worker.id, OPUS, true).is_none());
}

#[test]
fn changing_prewarm_grows_only_within_verified_stock_and_keeps_original_shifts() {
    let mut cfg = automatic();
    timing(&mut cfg, 30, 15);
    cfg.claude.baseline_concurrency = 4;
    cfg.claude.prewarm_concurrency = 20;
    let data = roster(40);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let original = r.report();
    assert_eq!((original.target, original.ordinary), (10, 20));
    let deadlines = ready(&r, &data)
        .into_iter()
        .map(|i| (i, r.view(&data[i].id, OPUS).deadline_ms))
        .collect::<Vec<_>>();
    cfg.claude.prewarm_concurrency = 32;
    refresh(&mut r, SECOND, &cfg, &data);
    assert_eq!(r.report().available, 16);
    cfg.claude.prewarm_concurrency = 48;
    refresh(&mut r, 2 * SECOND, &cfg, &data);
    assert_eq!(r.report().available, 18);
    assert!(!r.report().covered);
    assert_eq!(r.report().sent, 0);
    for (i, deadline) in deadlines {
        assert_eq!(r.view(&data[i].id, OPUS).deadline_ms, deadline);
    }
}

#[test]
fn long_streams_and_changing_inventory_keep_exclusive_ownership_across_short_shifts() {
    let mut cfg = automatic();
    timing(&mut cfg, 1, 1);
    cfg.claude.sustained_load.max_swaps_per_batch = 1;
    let mut data = roster(12);
    let mut r = Rotation::default();
    let mut calls: Vec<(u64, Permit)> = Vec::new();
    let mut saw_drain = false;
    let mut saw_recovery = false;
    // Vary event phase and long-call distribution independently of which
    // equally qualified identities the randomized selector chooses.
    for step in 0..720u64 {
        let now = step * SECOND + (step * 137) % 950;
        let mut pending = Vec::new();
        for (end, call) in calls.drain(..) {
            if end <= now {
                r.finish(now, call, Outcome::Success);
            } else {
                pending.push((end, call));
            }
        }
        calls = pending;
        for (i, m) in data.iter_mut().enumerate() {
            m.lost = false;
            m.eligible = match step {
                115..=127 | 357..=365 => false,
                247..=309 => i < 2,
                420.. => true,
                _ => !(i as u64 + step / 17).is_multiple_of(5),
            };
        }
        refresh(&mut r, now, &cfg, &data);
        let mut booked = BTreeSet::new();
        for seat in &r.seats {
            for id in [seat.holder.as_ref(), seat.prebooked.as_ref()]
                .into_iter()
                .flatten()
            {
                assert!(booked.insert(id));
            }
        }
        for (i, m) in data.iter().enumerate() {
            let w = &r.workers[&m.id];
            if w.working() {
                assert!(m.eligible);
                assert!(w.start >= w.rest_until);
                assert!(now < w.deadline && w.deadline <= w.start + MINUTE);
            } else {
                assert!(r.reserve(now, &m.id, OPUS, false).is_none());
            }
            let v = r.view(&m.id, OPUS);
            assert!(v.active <= 3);
            if v.phase == Phase::Draining {
                saw_drain = true;
                assert!(v.sent > 0);
            }
            if matches!(v.phase, Phase::Resting | Phase::Standby) {
                assert_eq!(v.active, 0);
            }
            if (i as u64 + step).is_multiple_of(3) && (v.active < v.ordinary || v.burst) {
                let permit = serve(&mut r, now, m, OPUS, v.active >= v.ordinary);
                let duration = [7, 23, 95][((step / 3 + i as u64) % 3) as usize];
                calls.push((now + duration * SECOND, permit));
            }
        }
        let report = r.report();
        assert_eq!(report.active, calls.len());
        assert_eq!(report.sent, calls.len());
        assert!(report.available <= 5);
        if step > 600 && report.available > 0 {
            saw_recovery = true;
        }
    }
    assert!(saw_drain && saw_recovery);
    for (_, p) in calls {
        r.finish(900 * SECOND, p, Outcome::Success);
    }
    refresh(&mut r, 1000 * SECOND, &cfg, &data);
    assert_eq!(r.report().active, 0);
    assert_eq!(r.report().available, 5);
}

#[test]
fn a_short_full_cooldown_cannot_unlock_a_third_slot_on_the_only_returning_worker() {
    let mut cfg = automatic();
    timing(&mut cfg, 10, 5);
    cfg.rotation.handoff = RotationHandoff::Batch;
    let mut data = roster(2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let i = ready(&r, &data)[0];
    for m in &mut data {
        m.lost = false;
        m.eligible = false;
    }
    refresh(&mut r, SECOND, &cfg, &data);
    data[i].eligible = true;
    refresh(&mut r, 2 * SECOND, &cfg, &data);
    refresh(&mut r, 150 * SECOND, &cfg, &data);
    for _ in 0..2 {
        serve(&mut r, 150 * SECOND, &data[i], OPUS, false);
    }
    let v = r.view(&data[i].id, OPUS);
    assert_eq!(v.ordinary, 2);
    assert!(v.frozen && !v.burst && !v.burst_last_resort);
    assert!(!r.has_loss(OPUS, &[]));
    data[1 - i].eligible = true;
    refresh(&mut r, 151 * SECOND, &cfg, &data);
    assert!(r.view(&data[i].id, OPUS).frozen);
    refresh(&mut r, 271 * SECOND, &cfg, &data);
    assert!(!r.view(&data[i].id, OPUS).frozen);
}
