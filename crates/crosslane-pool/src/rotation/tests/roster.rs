use super::*;

#[test]
fn measured_baseline_and_ceiling_across_inventory_sizes() {
    let cfg = automatic();
    for (count, spare, cap, duty) in [
        (120, 12, 54, 32),
        (100, 10, 45, 32),
        (89, 9, 40, 32),
        (80, 8, 36, 32),
        (72, 8, 32, 32),
        (60, 6, 27, 27),
        (48, 5, 21, 21),
        (40, 4, 18, 18),
        (36, 4, 16, 16),
        (30, 3, 13, 13),
        (2, 0, 1, 1),
        (1, 0, 0, 0),
        (0, 0, 0, 0),
    ] {
        let mut r = Rotation::default();
        refresh(&mut r, 0, &cfg, &roster(count));
        let out = r.report();
        assert_eq!(
            (out.inventory, out.reserve, out.ceiling, out.available),
            (count, spare, cap, duty)
        );
        assert_eq!(out.ordinary, duty * 2);
        assert_eq!(out.required, 63);
        assert_eq!(out.covered, duty == 32);
        assert_eq!(out.groups, 2);
        if count == 120 {
            assert_eq!(
                out.batches.values().copied().collect::<Vec<_>>(),
                [6, 6, 5, 5, 5, 5]
            );
        }
        if count == 48 {
            assert!(out.batches.values().all(|&n| n == 3 || n == 4));
        }
    }
}

#[test]
fn planned_population_respects_fixed_ratio_manual_and_preheat() {
    let mut cfg = manual(30, 1);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &roster(80));
    assert_eq!(r.report().ordinary, 30);
    refresh(&mut r, 150 * SECOND, &cfg, &roster(120));
    assert_eq!(r.report().available, 30);
    cfg.claude.size_mode = SizeMode::Ratio;
    cfg.claude.active_ratio = Some(0.35);
    let mut first = Rotation::default();
    refresh(&mut first, 0, &cfg, &roster(2));
    assert_eq!(first.report().target, 1);
    let mut preheat = automatic();
    preheat.claude.prewarm_concurrency = 80;
    let mut r = Rotation::default();
    refresh(&mut r, 0, &preheat, &roster(120));
    assert_eq!(r.report().target, 40);
    assert_eq!(r.report().ordinary, 80);
    assert_eq!(r.report().required, 80);
    let mut short = Rotation::default();
    refresh(&mut short, 0, &preheat, &roster(80));
    let report = short.report();
    assert_eq!(
        (report.ordinary, report.required, report.covered),
        (72, 80, false)
    );
    preheat.rotation.rest_minutes = 210;
    refresh(&mut r, 1, &preheat, &roster(120));
    assert_eq!(r.report().groups, 3);
    assert_eq!(r.report().ceiling, 36);
}

#[test]
fn old_limit_and_hard_ceiling_are_applied_before_burst() {
    let cfg = manual(4, 4);
    let mut r = Rotation::default();
    let data = roster(10);
    refresh(&mut r, 0, &cfg, &data);
    let user = &data[ready(&r, &data)[0]];
    let mut permits = (0..4)
        .map(|_| serve(&mut r, 1, user, OPUS, false))
        .collect::<Vec<_>>();
    r.reconcile(2, &cfg, 2, &data, Pressure::default());
    assert_eq!(r.view(&user.id, SONNET).ordinary, 2);
    while permits.len() > 1 {
        assert!(r.reserve(2, &user.id, SONNET, false).is_none());
        r.finish(2, permits.pop().unwrap(), Outcome::Success);
    }
    assert!(r.reserve(2, &user.id, SONNET, false).is_some());
    r.reconcile(3, &cfg, 0, &data, Pressure::default());
    assert_eq!(r.view(&user.id, SONNET).ordinary, 4);
    assert!(!r.view(&user.id, OPUS).burst);
}

#[test]
fn no_singleton_new_shift_but_last_existing_worker_keeps_original_cutoff() {
    let mut r = Rotation::default();
    let mut data = roster(2);
    let cfg = manual(1, 2);
    refresh(&mut r, 0, &cfg, &data);
    let active = ready(&r, &data)[0];
    data[1 - active].present = false;
    refresh(&mut r, 1, &cfg, &data);
    assert_eq!(r.report().ceiling, 0);
    assert_eq!(r.report().available, 1);
    assert_eq!(r.view(&data[active].id, OPUS).deadline_ms, 180 * MINUTE);
    refresh(&mut r, 180 * MINUTE, &cfg, &data);
    assert_eq!(r.report().available, 0);
    assert_eq!(r.report().resting, 1);
}

#[test]
fn shorter_work_and_hard_population_ceiling_drain_existing_calls() {
    let mut r = Rotation::default();
    let mut data = roster(60);
    let mut cfg = manual(10, 2);
    refresh(&mut r, 0, &cfg, &data);
    let owners = ready(&r, &data);
    let busy = owners[0];
    data[busy].active = 1;
    data[busy].sent = 1;
    cfg.claude.max_size = 2;
    refresh(&mut r, 10 * MINUTE, &cfg, &data);
    assert_eq!(r.report().available, 2);
    assert!(r.view(&data[busy].id, OPUS).ordinary > 0);
    cfg.rotation.active_minutes = 15;
    refresh(&mut r, 16 * MINUTE, &cfg, &data);
    assert_eq!(r.view(&data[busy].id, OPUS).phase, Phase::Draining);
    assert_eq!(r.report().resting, 9);
}

#[test]
fn retirement_preserves_exclusive_ownership_until_rest_ends() {
    let mut r = Rotation::default();
    let data = roster(18);
    let cfg = manual(4, 2);
    refresh(&mut r, 0, &cfg, &data);
    r.retire(MINUTE);
    let retired = Pressure {
        retiring: true,
        ..Default::default()
    };
    r.reconcile(MINUTE, &cfg, 50, &data, retired);
    assert!(r.has_obligations());
    assert_eq!(r.report().available, 4);
    r.reconcile(180 * MINUTE, &cfg, 50, &data, retired);
    assert_eq!(r.report().available, 0);
    assert_eq!(r.report().resting, 4);
    r.reconcile(330 * MINUTE, &cfg, 50, &data, retired);
    assert!(!r.has_obligations());
}

#[test]
fn held_seat_temporarily_unavailable_does_not_restart_the_shift() {
    let mut r = Rotation::default();
    let mut data = roster(24);
    let cfg = manual(4, 2);
    refresh(&mut r, 0, &cfg, &data);
    let idx = ready(&r, &data)[0];
    data[idx].eligible = false;
    data[idx].lost = false;
    refresh(&mut r, MINUTE, &cfg, &data);
    assert_eq!(r.report().on_duty, 4);
    assert_eq!(r.report().available, 3);
    assert!(!r.has_loss(OPUS, &[]));
    data[idx].eligible = true;
    refresh(&mut r, MINUTE + 1, &cfg, &data);
    assert_eq!(r.view(&data[idx].id, OPUS).deadline_ms, 180 * MINUTE);
    assert_eq!(r.report().available, 4);
    assert_eq!(r.report().resting, 0);
}

#[test]
fn selective_demand_protects_sole_source_and_performs_only_safe_one_for_one_swaps() {
    let mut r = Rotation::default();
    let mut data = roster(20);
    let cfg = manual(4, 2);
    for m in &mut data[1..] {
        m.models.remove(0);
    }
    refresh(&mut r, 0, &cfg, &data);
    let owner = r.view(&data[0].id, SONNET);
    assert_eq!(owner.rarity, 1);
    assert_eq!(r.view(&data[0].id, OPUS).rarity, 0);
    let standby = data.iter().find(|m| !r.blocked(&m.id)).unwrap();
    r.note_demand(1, SONNET, std::slice::from_ref(&standby.id));
    refresh(&mut r, 1, &cfg, &data);
    assert_eq!(r.report().available, 4);
    assert_eq!(r.view(&standby.id, SONNET).ordinary, 2);
    assert_eq!(r.view(&data[0].id, OPUS).ordinary, 2);
    assert_eq!(r.report().resting, 1);
}

#[test]
fn overlapping_model_stock_is_not_added_twice() {
    let mut data = roster(80);
    for user in &mut data[20..] {
        user.models.remove(0);
    }
    let mut r = Rotation::default();
    refresh(&mut r, 0, &manual(36, 2), &data);
    let report = r.report();
    assert_eq!(
        (report.inventory, report.ceiling, report.on_duty),
        (80, 36, 36)
    );
    assert_eq!(
        data.iter()
            .filter(|w| r.view(&w.id, OPUS).ordinary > 0)
            .count(),
        9
    );
}

#[test]
fn hold_refills_only_previously_approved_positions_after_total_outage() {
    let mut data = roster(32);
    let mut cfg = manual(4, 2);
    cfg.mode = UntaggedMode::Hold;
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let old = ready(&r, &data);
    assert_eq!(old.len(), 4);
    for m in &mut data {
        m.present = false;
    }
    refresh(&mut r, SECOND, &cfg, &data);
    assert_eq!(r.report().target, 0);
    for m in &mut data {
        m.present = true;
    }
    cfg.claude.fixed_size = Some(8);
    refresh(&mut r, 2 * SECOND, &cfg, &data);
    assert_eq!((r.report().on_duty, r.report().target), (4, 4));
    assert!(old
        .iter()
        .all(|&i| r.view(&data[i].id, OPUS).phase == Phase::Resting));
    refresh(&mut r, 5 * MINUTE, &cfg, &data);
    assert_eq!((r.report().on_duty, r.report().target), (4, 4));
}

#[test]
fn temporary_pauses_and_lower_inventory_allow_enough_relievers_to_meet_target() {
    let mut data = roster(72);
    let cfg = manual(32, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let old = ready(&r, &data);
    for &n in &old[..4] {
        data[n].eligible = false;
    }
    refresh(&mut r, SECOND, &cfg, &data);
    assert_eq!((r.report().target, r.report().available), (30, 28));
    refresh(&mut r, 16 * SECOND + 1, &cfg, &data);
    assert_eq!(
        (r.report().target, r.report().available, r.report().resting),
        (30, 30, 2)
    );
    for &n in &old[..4] {
        data[n].eligible = true;
    }
    refresh(&mut r, 17 * SECOND, &cfg, &data);
    assert!(r.report().available <= 32);
    assert_eq!(r.report().resting, 2);
}

#[test]
fn hold_obeys_a_lower_explicit_population_ceiling() {
    let data = roster(18);
    let mut cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    cfg.mode = UntaggedMode::Hold;
    cfg.claude.fixed_size = Some(2);
    refresh(&mut r, SECOND, &cfg, &data);
    assert_eq!((r.report().on_duty, r.report().target), (2, 2));
}

const INITIAL_SWEEP: Pressure = Pressure {
    bootstrap_pending: true,
    waiting: 0,
    diverted: 0,
    rejected: false,
    shared_busy: false,
    metrics_missing: false,
    retiring: false,
};

#[test]
fn partial_first_sweep_fills_baseline_without_changing_existing_seat_clocks() {
    let data = roster(120);
    for mode in [UntaggedMode::Enforce, UntaggedMode::Hold] {
        let mut cfg = automatic();
        cfg.mode = mode;
        let mut r = Rotation::default();
        r.reconcile(0, &cfg, 50, &[], INITIAL_SWEEP);
        r.reconcile(SECOND, &cfg, 50, &data[..2], INITIAL_SWEEP);
        let first = ready(&r, &data)[0];
        let original = r.view(&data[first].id, OPUS);
        assert_eq!(r.report().available, 1);
        assert_eq!(original.deadline_ms, SECOND + 30 * MINUTE);
        for (second, count, expected) in [(2, 8, 3), (3, 32, 14), (4, 72, 32)] {
            r.reconcile(second * SECOND, &cfg, 50, &data[..count], INITIAL_SWEEP);
            let v = r.view(&data[first].id, OPUS);
            assert_eq!(r.report().available, expected);
            assert_eq!(r.report().resting, 0);
            assert_eq!(v.generation, original.generation);
            assert_eq!(v.deadline_ms, original.deadline_ms);
        }
        refresh(&mut r, 5 * SECOND, &cfg, &data);
        let report = r.report();
        assert_eq!(report.available, 32);
        assert_eq!(
            report.batches.values().copied().collect::<Vec<_>>(),
            [6, 6, 5, 5, 5, 5]
        );
        refresh(&mut r, original.deadline_ms, &cfg, &data);
        assert_eq!(
            r.view(&data[first].id, OPUS).rest_until_ms,
            SECOND + 180 * MINUTE
        );
        assert_eq!(r.report().resting, 6);
    }
}

#[test]
fn closing_a_partial_sweep_is_durable_even_without_an_inventory_change() {
    let data = roster(120);
    let mut cfg = automatic();
    cfg.mode = UntaggedMode::Hold;
    let mut r = Rotation::default();
    r.reconcile(SECOND, &cfg, 50, &data[..8], INITIAL_SWEEP);
    assert!(r.reconcile(2 * SECOND, &cfg, 50, &data[..8], Pressure::default()));
    let mut restored: Rotation = serde_json::from_slice(&serde_json::to_vec(&r).unwrap()).unwrap();
    restored.restart(3 * SECOND);
    for at in [4, 5, 130] {
        restored.reconcile(at * SECOND, &cfg, 50, &data, INITIAL_SWEEP);
        assert_eq!(restored.report().available, 3);
    }
    refresh(&mut restored, 140 * SECOND, &cfg, &data);
    assert_eq!(restored.report().available, 3);
}

#[test]
fn new_hold_during_the_first_sweep_freezes_the_already_approved_population() {
    let data = roster(72);
    let mut cfg = automatic();
    let mut r = Rotation::default();
    r.reconcile(SECOND, &cfg, 50, &data[..8], INITIAL_SWEEP);
    cfg.mode = UntaggedMode::Hold;
    r.reconcile(2 * SECOND, &cfg, 50, &data, INITIAL_SWEEP);
    refresh(&mut r, 150 * SECOND, &cfg, &data);
    assert_eq!(r.report().available, 3);
}

#[test]
fn ratio_uses_the_full_initial_inventory_then_obeys_the_frozen_approval() {
    let data = roster(120);
    let mut cfg = automatic();
    cfg.mode = UntaggedMode::Hold;
    cfg.claude.size_mode = SizeMode::Ratio;
    cfg.claude.active_ratio = Some(0.35);
    let mut r = Rotation::default();
    r.reconcile(0, &cfg, 50, &data[..2], INITIAL_SWEEP);
    assert_eq!(r.report().available, 1);
    r.reconcile(SECOND, &cfg, 50, &data[..12], INITIAL_SWEEP);
    assert_eq!(r.report().available, 4);
    refresh(&mut r, 2 * SECOND, &cfg, &data[..72]);
    assert_eq!(r.report().available, 25);
    r.reconcile(3 * SECOND, &cfg, 50, &data, INITIAL_SWEEP);
    assert_eq!(r.report().available, 25);
}

#[test]
fn restart_during_initial_discovery_never_reopens_an_interrupted_worker() {
    let data = roster(72);
    let cfg = manual(12, 2);
    let mut r = Rotation::default();
    r.reconcile(SECOND, &cfg, 50, &data[..8], INITIAL_SWEEP);
    let originals = ready(&r, &data);
    let interrupted = &data[originals[0]].id;
    r.checkpoint_intent(interrupted);
    let mut restored: Rotation = serde_json::from_slice(&serde_json::to_vec(&r).unwrap()).unwrap();
    restored.restart(2 * SECOND);
    refresh(&mut restored, 3 * SECOND, &cfg, &data);
    assert_eq!(restored.report().available, 12);
    assert_eq!(
        restored.view(interrupted, OPUS).rest_until_ms,
        2 * SECOND + 150 * MINUTE
    );
    assert_eq!(restored.view(interrupted, OPUS).phase, Phase::Resting);
    assert!(restored
        .report()
        .batches
        .keys()
        .all(|&t| t == SECOND + 180 * MINUTE));
}
