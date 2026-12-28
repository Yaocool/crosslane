use super::*;

// A verification pause can coincide with shrink. A prior batch of paused
// holders consumes shrink budget without consuming any early-retirement budget.
#[test]
fn forecast_cannot_retire_more_than_the_remaining_shrink_budget() {
    let mut data = roster(120);
    let cfg = automatic();
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    for m in &mut data {
        m.eligible = false;
    }
    data.extend(roster(140).into_iter().skip(120));
    for t in [120, 135, 1800, 3600, 5400, 7200, 9000, 10800] {
        refresh(&mut r, t * SECOND, &cfg, &data);
        assert!(r.report().available <= 9);
    }
}

fn adaptive() -> UntaggedConfig {
    let mut c = automatic();
    c.rotation.shortage_policy = ShortagePolicy::Adaptive;
    c
}

#[test]
fn empty_discovery_does_not_trigger_a_spurious_recovery_window() {
    let mut r = Rotation::default();
    let cfg = adaptive();
    refresh(&mut r, 0, &cfg, &[]);
    assert!(!r.report().emergency);
    refresh(&mut r, SECOND, &cfg, &roster(120));
    let report = r.report();
    assert!(!report.emergency && !report.inventory_recovering);
    assert_eq!(report.available, 32);
    refresh(&mut r, 2 * SECOND, &cfg, &[]);
    assert!(r.report().emergency);
}

#[test]
fn new_accounts_replace_depleted_shifts_and_rotate_through_seven_hours() {
    for (policy, cases) in [
        (
            ShortagePolicy::Strict,
            &[(2, 1), (5, 2), (10, 4), (15, 6), (20, 9)][..],
        ),
        (
            ShortagePolicy::Adaptive,
            &[
                (5, 4),
                (10, 8),
                (15, 12),
                (20, 16),
                (30, 24),
                (40, 25),
                (60, 30),
            ][..],
        ),
    ] {
        for &(count, target) in cases {
            let mut cfg = automatic();
            cfg.rotation.shortage_policy = policy;
            let mut r = Rotation::default();
            let mut data = roster(120 + count);
            refresh(&mut r, 0, &cfg, &data[..120]);
            assert_eq!(r.report().available, 32);
            for m in &mut data[..120] {
                m.credit_blocked = true;
            }
            for minute in 2..=422 {
                let now = minute * MINUTE;
                refresh(&mut r, now, &cfg, &data);
                let f = r.report();
                assert_eq!(
                    (f.available, f.target, f.ordinary),
                    (target, target, target * 2),
                    "n={count}, {policy:?}, t={minute}"
                );
                assert_eq!(f.emergency, policy == ShortagePolicy::Adaptive);
                assert!(data[..120]
                    .iter()
                    .all(|m| r.view(&m.id, OPUS).ordinary == 0));
            }
        }
    }
}

#[test]
fn singleton_serves_but_never_skips_drain_or_earned_rest_on_reload_and_restart() {
    let data = roster(1);
    let mut cfg = adaptive();
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    assert_eq!(r.report().available, 1);
    assert!(!r.report().covered);
    let call = serve(&mut r, 179 * MINUTE, &data[0], OPUS, false);
    refresh(&mut r, 180 * MINUTE, &cfg, &data);
    assert_eq!(r.report().draining, 1);
    assert_eq!(r.report().available, 0);
    r.finish(185 * MINUTE, call, Outcome::Success);
    assert_eq!(r.view(&data[0].id, OPUS).rest_until_ms, 200 * MINUTE);
    let mut r: Rotation = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
    r.restart(186 * MINUTE);
    cfg.rotation.emergency_rest_minutes = 1;
    refresh(&mut r, 199 * MINUTE, &cfg, &data);
    assert_eq!(r.report().available, 0);
    refresh(&mut r, 200 * MINUTE, &cfg, &data);
    assert_eq!(r.report().available, 1);
}

#[test]
fn recovery_requires_continuous_inventory_and_does_not_reset_active_calls() {
    let cfg = adaptive();
    let mut r = Rotation::default();
    let mut data = roster(120);
    refresh(&mut r, 0, &cfg, &data);
    let old = ready(&r, &data);
    let first = old[0];
    let hold = serve(&mut r, SECOND, &data[first], OPUS, false);
    let deadline = r.view(&data[first].id, OPUS).deadline_ms;
    for (i, m) in data.iter_mut().enumerate() {
        m.credit_blocked = i != first;
    }
    refresh(&mut r, 2 * SECOND, &cfg, &data);
    assert_eq!(r.report().available, 1);
    assert_eq!(r.view(&data[first].id, OPUS).deadline_ms, deadline);
    assert_eq!(r.report().sent, 1);
    for m in &mut data {
        m.credit_blocked = true;
    }
    refresh(&mut r, 3 * SECOND, &cfg, &data);
    assert_eq!(
        (r.report().target, r.report().available, r.report().sent),
        (0, 0, 1)
    );
    let standby = (0..120).find(|idx| !old.contains(idx)).unwrap();
    data[standby].credit_blocked = false;
    refresh(&mut r, 4 * SECOND, &cfg, &data);
    assert_eq!(r.report().available, 1);
    for m in &mut data {
        m.credit_blocked = false;
    }
    refresh(&mut r, 5 * SECOND, &cfg, &data);
    assert!(r.report().inventory_recovering);
    assert_eq!(r.report().available, 25);
    for (i, m) in data.iter_mut().enumerate() {
        m.credit_blocked = i != standby;
    }
    refresh(&mut r, 90 * SECOND, &cfg, &data);
    assert!(r.report().emergency && !r.report().inventory_recovering);
    for m in &mut data {
        m.credit_blocked = false;
    }
    refresh(&mut r, 100 * SECOND, &cfg, &data);
    refresh(&mut r, 219 * SECOND, &cfg, &data);
    assert!(r.report().emergency);
    refresh(&mut r, 220 * SECOND, &cfg, &data);
    assert!(!r.report().emergency);
    assert_eq!(r.report().available, 32);
    assert_eq!(r.view(&data[first].id, OPUS).phase, Phase::Draining);
    r.finish(221 * SECOND, hold, Outcome::Success);
    assert_eq!(r.view(&data[first].id, OPUS).phase, Phase::Resting);
}

#[test]
fn a_trickle_of_new_identities_covers_demand_before_headroom_and_preserves_limits() {
    let mut cfg = adaptive();
    let data = roster(120);
    let mut r = Rotation::default();
    for (n, expect) in [
        (1, 1),
        (2, 2),
        (5, 4),
        (10, 8),
        (15, 12),
        (20, 16),
        (40, 25),
        (120, 25),
    ] {
        refresh(&mut r, n as u64 * 100, &cfg, &data[..n]);
        let f = r.report();
        assert_eq!(f.available, expect, "n={n}");
        assert_eq!(f.ordinary, expect * 2);
        assert!(f.emergency);
    }
    refresh(&mut r, 132 * SECOND, &cfg, &data);
    assert!(!r.report().emergency);
    refresh(&mut r, 142 * SECOND, &cfg, &data);
    assert!(r.report().target > 25);
    cfg.claude.max_size = 6;
    refresh(&mut r, 143 * SECOND, &cfg, &data);
    assert_eq!(r.report().available, 6);
    cfg.mode = UntaggedMode::Hold;
    refresh(&mut r, 144 * SECOND, &cfg, &data);
    assert!(!r.report().emergency);
    assert!(r.report().available <= 6);
}

#[test]
fn drops_and_resets_do_not_open_duplicate_seats_or_skip_old_rests() {
    for policy in [ShortagePolicy::Strict, ShortagePolicy::Adaptive] {
        let mut cfg = automatic();
        cfg.rotation.shortage_policy = policy;
        cfg.rotation.active_minutes = 60;
        cfg.rotation.rest_minutes = 30;
        cfg.rotation.batch_interval_minutes = 10;
        let mut data = roster(120);
        let mut r = Rotation::default();
        let mut rests = std::collections::BTreeMap::new();
        for step in 0..540 {
            let now = step * MINUTE;
            let live =
                [120, 108, 84, 60, 24, 12, 2, 1, 0, 1, 5, 20, 72, 120][(step / 9 % 14) as usize];
            for (i, m) in data.iter_mut().enumerate() {
                m.credit_blocked = i >= live;
            }
            if step == 155 || step == 245 {
                r.restart(now);
            }
            refresh(&mut r, now, &cfg, &data);
            let mut seen = BTreeSet::new();
            for s in &r.seats {
                if let Some(id) = &s.holder {
                    assert!(seen.insert(id));
                    let w = &r.workers[id];
                    assert_eq!(w.phase, Phase::OnDuty);
                    assert!(w.ready && w.deadline > now);
                    assert!(rests.get(id).is_none_or(|at| *at <= now));
                }
            }
            for (id, w) in &r.workers {
                if w.phase == Phase::Resting {
                    rests.insert(id.clone(), w.rest_until);
                }
                assert_eq!(w.phase == Phase::OnDuty, seen.contains(id));
            }
            let f = r.report();
            assert_eq!(f.on_duty, f.available);
            assert!(f.available <= live && f.ordinary <= f.available * 3);
            if f.target > 0 && f.standby > 0 && f.active == 0 {
                assert_ne!(f.available, 0, "t={step} {policy:?} {f:?}");
            }
        }
    }
}

#[test]
fn surviving_members_of_one_batch_do_not_all_rest_at_the_same_time() {
    let mut cfg = adaptive();
    cfg.rotation.handoff = RotationHandoff::Batch;
    let mut data = roster(120);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let keep = ready(&r, &data);
    for (i, a) in data.iter_mut().enumerate() {
        a.credit_blocked = !keep[..2].contains(&i);
    }
    for t in 1..=440 {
        refresh(&mut r, t * MINUTE, &cfg, &data);
        assert!(
            r.report().available >= 1,
            "lost all survivors at {t} minutes"
        );
    }
}

#[test]
fn last_unusable_holder_releases_the_prebooked_successor_before_the_old_cutoff() {
    let mut cfg = manual(1, 2);
    cfg.rotation.shortage_policy = ShortagePolicy::Adaptive;
    for pending in [true, false] {
        let mut r = Rotation::default();
        let mut data = roster(2);
        refresh(&mut r, 0, &cfg, &data);
        let old = ready(&r, &data)[0];
        let next = 1 - old;
        refresh(&mut r, 176 * MINUTE, &cfg, &data);
        assert!(r.prebooked(&data[next].id));
        data[old].present = pending;
        data[old].eligible = false;
        data[old].models.clear();
        data[old].lost = pending;
        refresh(&mut r, 179 * MINUTE, &cfg, &data);
        assert_eq!(ready(&r, &data), [next]);
        refresh(&mut r, 180 * MINUTE, &cfg, &data);
        assert_eq!(ready(&r, &data), [next]);
        assert!(r.view(&data[next].id, OPUS).deadline_ms <= 359 * MINUTE);
    }
}

#[test]
fn prebooked_successor_can_cover_a_service_that_lost_its_only_authorized_holder() {
    let mut cfg = manual(2, 2);
    cfg.rotation.shortage_policy = ShortagePolicy::Adaptive;
    cfg.rotation.reserve_ratio = 0.;
    let mut r = Rotation::default();
    let mut data = roster(4);
    refresh(&mut r, 0, &cfg, &data);
    refresh(&mut r, 176 * MINUTE, &cfg, &data);
    let old = r.seats[0].holder.clone().unwrap();
    let next = r.seats[0].prebooked.clone().unwrap();
    let scope = [old.clone(), next.clone()];
    r.note_service_demand(179 * MINUTE, OPUS, &scope, "isolated");
    let m = data.iter_mut().find(|m| m.id == old).unwrap();
    m.eligible = false;
    m.models.clear();
    m.lost = true;
    for minute in [179, 180] {
        refresh(&mut r, minute * MINUTE, &cfg, &data);
        assert!(
            r.view(&next, OPUS).ordinary > 0,
            "minute {minute}, {:?}",
            r.report()
        );
    }
}

#[test]
fn staggered_replenishment_does_not_strand_healthy_workers_at_the_old_handoff() {
    let cfg = adaptive();
    let mut data = roster(20);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    for minute in 1..=420 {
        if minute == 10 {
            for m in &mut data {
                if r.view(&m.id, OPUS).phase == Phase::OnDuty {
                    m.present = false;
                    m.lost = false;
                }
            }
        }
        // Return in waves just before, at and after the old batch cutoff.
        if let Some(count) = match minute {
            176 => Some(2),
            179 => Some(4),
            180 => Some(4),
            181 => Some(6),
            _ => None,
        } {
            for m in data.iter_mut().filter(|m| !m.present).take(count) {
                m.present = true;
                m.lost = true;
            }
        }
        refresh(&mut r, minute * MINUTE, &cfg, &data);
        let f = r.report();
        assert_eq!(f.inventory, data.iter().filter(|m| m.present).count());
        assert!(f.ordinary <= f.available * 2);
        if f.target > 0 && f.standby > 0 {
            assert!(f.available > 0, "minute {minute}, {f:?}");
        }
    }
    assert_eq!(r.report().available, 16);
}

#[test]
fn recovering_inventory_waits_for_available_workers_and_a_full_stability_window() {
    let mut cfg = adaptive();
    cfg.claude.baseline_concurrency = 8;
    let mut data = roster(16);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    assert_eq!(r.report().target, 5);
    // Simulate turnover across several shifts, leaving the complete stock
    // present with verified credit but only a couple of unencumbered IDs.
    for m in &mut data {
        m.credit_blocked = true;
    }
    refresh(&mut r, SECOND, &cfg, &data);
    for m in &mut data {
        m.credit_blocked = false;
    }
    let mut unencumbered = 0;
    for w in r.workers.values_mut().filter(|w| w.phase == Phase::Standby) {
        if unencumbered < 2 {
            unencumbered += 1;
        } else {
            w.rested(SECOND, 10 * MINUTE);
        }
    }
    refresh(&mut r, 2 * SECOND, &cfg, &data);
    refresh(&mut r, 5 * MINUTE, &cfg, &data);
    assert_eq!(r.report().available, 2);
    assert!(r.report().emergency && !r.report().inventory_recovering);
    refresh(&mut r, 11 * MINUTE, &cfg, &data);
    assert!(r.report().inventory_recovering);
    refresh(&mut r, 13 * MINUTE, &cfg, &data);
    assert!(!r.report().emergency);
    assert_eq!(r.report().available, 5);
}
