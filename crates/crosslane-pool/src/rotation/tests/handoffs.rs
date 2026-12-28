use super::*;

#[test]
fn staggered_boundaries_and_rest_start_at_real_end() {
    let mut r = Rotation::default();
    let data = roster(20);
    let mut cfg = manual(4, 2);
    refresh(&mut r, 0, &cfg, &data);
    let owners = ready(&r, &data);
    let user = &data[owners[0]];
    let hold = serve(&mut r, 179 * MINUTE, user, OPUS, false);
    let mut unsent = r.reserve(179 * MINUTE, &user.id, OPUS, false).unwrap();
    assert!(!r.start(180 * MINUTE, &mut unsent));
    refresh(&mut r, 180 * MINUTE, &cfg, &data);
    assert_eq!(r.view(&user.id, OPUS).phase, Phase::Draining);
    assert_eq!(r.report().available, 4);
    assert!(ready(&r, &data).iter().all(|i| !owners.contains(i)));
    r.finish(181 * MINUTE, unsent, Outcome::Cancelled);
    assert_eq!(r.view(&user.id, OPUS).phase, Phase::Draining);
    r.finish(195 * MINUTE, hold.clone(), Outcome::Success);
    r.finish(210 * MINUTE, hold, Outcome::Success);
    assert_eq!(r.view(&user.id, OPUS).rest_until_ms, 345 * MINUTE);
    cfg.rotation.rest_minutes = 1;
    refresh(&mut r, 345 * MINUTE - 1, &cfg, &data);
    assert!(r.blocked(&user.id));
    refresh(&mut r, 345 * MINUTE, &cfg, &data);
    assert!(!r.blocked(&user.id));
}

#[test]
fn batch_long_drains_do_not_open_phantom_handoffs() {
    let mut r = Rotation::default();
    let mut data = roster(120);
    let cfg = manual(54, 2);
    refresh(&mut r, 0, &cfg, &data);
    let original = ready(&r, &data);
    for &idx in &original {
        data[idx].active = 1;
        data[idx].sent = 1;
    }
    refresh(&mut r, 180 * MINUTE, &cfg, &data);
    assert_eq!(r.report().draining, 54);
    assert_eq!(r.report().available, 54);
    for idx in original {
        data[idx].active = 0;
        data[idx].sent = 0;
    }
    refresh(&mut r, 211 * MINUTE, &cfg, &data);
    assert_eq!(r.report().resting, 54);
    refresh(&mut r, 360 * MINUTE, &cfg, &data);
    assert_eq!(r.report().available, 12);
    assert_eq!(r.report().first_gap, 42);
    refresh(&mut r, 361 * MINUTE, &cfg, &data);
    assert_eq!(r.report().available, 54);
    assert_eq!(r.report().inventory, 120);
}

#[test]
fn earlier_retirement_only_when_the_next_shift_would_be_short() {
    let mut r = Rotation::default();
    let cfg = automatic();
    let mut data = roster(72);
    refresh(&mut r, 0, &cfg, &data);
    let active = ready(&r, &data);
    for (_, member) in data
        .iter_mut()
        .enumerate()
        .filter(|(i, _)| !active.contains(i))
        .take(24)
    {
        member.present = false;
    }
    refresh(&mut r, 1, &cfg, &data);
    let plan = r.report();
    assert_eq!((plan.target, plan.available, plan.first_gap), (21, 32, 5));
    assert_eq!(plan.first_gap_ms, Some(180 * MINUTE));
    refresh(&mut r, 10 * MINUTE, &cfg, &data);
    assert_eq!(r.report().available, 27);
    for t in [30, 60, 90, 120, 150, 180, 210, 240, 270, 300, 330, 360] {
        refresh(&mut r, t * MINUTE, &cfg, &data);
        assert!(
            r.report().available >= 21,
            "at minute {t}: {:?}",
            r.report()
        );
    }
}

#[test]
fn near_handoff_does_not_consume_a_replacement_for_one_minute_when_coverage_suffices() {
    let mut r = Rotation::default();
    let mut data = roster(120);
    let cfg = manual(32, 2);
    refresh(&mut r, 0, &cfg, &data);
    refresh(&mut r, 175 * MINUTE, &cfg, &data);
    assert_eq!(r.report().prebooked, 32);
    let old = ready(&r, &data);
    for &i in &old[..5] {
        data[i].present = false;
    }
    refresh(&mut r, 179 * MINUTE, &cfg, &data);
    assert_eq!(r.report().available, 27);
    refresh(&mut r, 180 * MINUTE, &cfg, &data);
    assert_eq!(r.report().available, 32);
}

#[test]
fn last_minute_gap_can_use_a_spare_but_never_its_own_booked_successor() {
    let mut data = roster(18);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    refresh(&mut r, 175 * MINUTE, &cfg, &data);
    let expected = data
        .iter()
        .filter(|m| r.prebooked(&m.id))
        .map(|m| m.id.clone())
        .collect::<Vec<_>>();
    assert_eq!(expected.len(), 4);
    let old = ready(&r, &data);
    data[old[0]].present = false;
    r.reconcile(
        179 * MINUTE,
        &cfg,
        50,
        &data,
        Pressure {
            waiting: 8,
            ..Default::default()
        },
    );
    assert_eq!((r.report().available, r.report().prebooked), (4, 4));
    for id in &expected {
        assert!(r.prebooked(id));
        assert_eq!(r.view(id, OPUS).phase, Phase::Standby);
    }
    let relief = ready(&r, &data)
        .into_iter()
        .find(|i| !old.contains(i))
        .unwrap();
    assert_eq!(r.view(&data[relief].id, OPUS).deadline_ms, 180 * MINUTE);
    assert!(r.handoff_due(180 * MINUTE));
    refresh(&mut r, 180 * MINUTE, &cfg, &data);
    assert_eq!(r.view(&data[relief].id, OPUS).phase, Phase::Resting);
    for id in &expected {
        assert_eq!(r.view(id, OPUS).phase, Phase::OnDuty);
    }
}

/// Advance only at a handoff, preparation, stream completion or return to
/// standby. No assumption of an average request duration is used.
fn simulate_week(inventory: usize, drain_minutes: u64, pattern: RotationHandoff) -> (usize, usize) {
    let mut data = roster(inventory);
    let mut cfg = manual(32, 2);
    cfg.rotation.handoff = pattern;
    let mut r = Rotation::default();
    let mut now = 0;
    refresh(&mut r, now, &cfg, &data);
    let mut finish = vec![0u64; inventory];
    let mut min_active = 32;
    let mut min_spare = inventory;
    while now < 7 * DAY {
        let next = r
            .seats
            .iter()
            .flat_map(|s| [s.deadline, s.deadline.saturating_sub(5 * MINUTE)])
            .chain(finish.iter().copied().flat_map(|t| [t, t + 150 * MINUTE]))
            .filter(|&t| t > now)
            .min()
            .unwrap();
        for (i, m) in data.iter_mut().enumerate() {
            let w = &r.workers[&m.id];
            if w.phase == Phase::OnDuty && w.deadline == next {
                finish[i] = next + drain_minutes * MINUTE;
            }
            m.sent = usize::from(finish[i] > next);
            m.active = m.sent;
        }
        now = next;
        refresh(&mut r, now, &cfg, &data);
        let current = r.workers.values().filter(|w| w.working()).count();
        let free = r.workers.values().filter(|w| w.can_join()).count();
        min_active = min_active.min(current);
        min_spare = min_spare.min(free);
        let mut assigned = BTreeSet::new();
        for id in r
            .seats
            .iter()
            .flat_map(|s| [s.holder.as_ref(), s.prebooked.as_ref()])
            .flatten()
        {
            assert!(assigned.insert(id));
        }
        assert!(current <= 32);
        for (i, m) in data.iter().enumerate() {
            let w = &r.workers[&m.id];
            if w.working() {
                assert!(finish[i] == 0 || now >= finish[i] + 150 * MINUTE);
                assert!(w.deadline > now && w.deadline <= w.start + 180 * MINUTE);
            }
        }
    }
    (min_active, min_spare)
}

#[test]
fn seven_day_drains_and_rests_match_the_staggered_and_batch_handoff_examples() {
    for (c, drain, batch, staggered, spare) in [
        (120, 15, 32, 32, 56),
        (80, 31, 16, 32, 10),
        (72, 15, 32, 32, 8),
        (72, 31, 8, 32, 2),
        (72, 65, 8, 28, 0),
    ] {
        assert_eq!(
            simulate_week(c, drain, RotationHandoff::Batch).0,
            batch,
            "batch {c}/{drain}"
        );
        assert_eq!(
            simulate_week(c, drain, RotationHandoff::Staggered),
            (staggered, spare),
            "staggered {c}/{drain}"
        );
    }
}

#[test]
fn sustainable_capacity_deduplicates_scope_and_checks_each_handoff() {
    let data = roster(20);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let all: Vec<_> = data.iter().map(|m| m.id.clone()).collect();
    assert_eq!(r.sustainable_capacity(OPUS, &all), 8);
    assert_eq!(r.sustainable_capacity("opus5", &all), 8);
    assert_eq!(r.sustainable_capacity(OPUS, &[]), 0);
    let mut scope = ready(&r, &data)
        .iter()
        .map(|&i| data[i].id.clone())
        .collect::<Vec<_>>();
    assert_eq!(r.sustainable_capacity(OPUS, &scope), 0);
    let next = data.iter().find(|m| !r.blocked(&m.id)).unwrap();
    scope.extend([next.id.clone(), next.id.clone()]);
    assert_eq!(r.sustainable_capacity(OPUS, &scope), 2);
    refresh(&mut r, 176 * MINUTE, &cfg, &data);
    assert_eq!(r.sustainable_capacity(OPUS, &all), 8);
    let mut uncovered = all
        .iter()
        .filter(|id| !r.prebooked(id))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(r.sustainable_capacity(OPUS, &uncovered), 0);
    uncovered.push(all.iter().find(|id| r.prebooked(id)).unwrap().clone());
    assert_eq!(r.sustainable_capacity(OPUS, &uncovered), 2);
    refresh(&mut r, 180 * MINUTE, &cfg, &data);
    assert_eq!(r.sustainable_capacity(OPUS, &all), 8);
}

#[test]
fn eligible_rare_model_and_unknown_return_time_do_not_imply_continued_service() {
    let mut data = roster(12);
    drop_opus(&mut data, &(1..12).collect::<Vec<_>>());
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let ids: Vec<_> = data.iter().map(|m| m.id.clone()).collect();
    assert_eq!(r.view(&data[0].id, OPUS).ordinary, 2);
    assert_eq!(r.sustainable_capacity(OPUS, &ids), 0);
    assert_eq!(r.sustainable_capacity(SONNET, &ids), 8);
    let active = ready(&r, &data);
    for &n in &active {
        data[n].active = 1;
        data[n].sent = 1;
    }
    refresh(&mut r, 180 * MINUTE, &cfg, &data);
    let draining_and_current = data
        .iter()
        .filter(|m| r.blocked(&m.id))
        .map(|m| m.id.clone())
        .collect::<Vec<_>>();
    assert_eq!(r.sustainable_capacity(SONNET, &draining_and_current), 0);
    for &n in &active {
        data[n].active = 0;
        data[n].sent = 0;
    }
    refresh(&mut r, 181 * MINUTE, &cfg, &data);
    assert!(r.sustainable_capacity(SONNET, &draining_and_current) > 0);
}

#[test]
fn a_prepared_candidate_without_proven_access_cannot_close_an_outage() {
    let mut data = roster(12);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let ids: Vec<_> = data.iter().map(|m| m.id.clone()).collect();
    let spares = data
        .iter()
        .enumerate()
        .filter_map(|(i, m)| (!r.blocked(&m.id)).then_some(i))
        .collect::<Vec<_>>();
    drop_opus(&mut data, &spares);
    refresh(&mut r, SECOND, &cfg, &data);
    restore_opus(&mut data, &spares);
    refresh(&mut r, 2 * SECOND, &cfg, &data);
    assert_eq!(r.sustainable_capacity(OPUS, &ids), 0);
    refresh(&mut r, 176 * MINUTE, &cfg, &data);
    assert_eq!(r.report().prebooked, 4);
    assert_eq!(r.sustainable_capacity(OPUS, &ids), 0);
    assert_eq!(r.sustainable_capacity(SONNET, &ids), 8);
    assert_eq!(model_total(&r, &data, OPUS), 8);
}

#[test]
fn changed_handoff_profile_applies_to_successors_and_never_extends_current_shifts() {
    let data = roster(120);
    let mut cfg = manual(32, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    cfg.rotation.handoff = RotationHandoff::Staggered;
    refresh(&mut r, 60 * MINUTE, &cfg, &data);
    assert_eq!(r.report().batches, BTreeMap::from([(180 * MINUTE, 32)]));
    assert_eq!(r.report().handoff_transition_pending, 32);
    refresh(&mut r, 180 * MINUTE, &cfg, &data);
    assert_eq!(r.report().handoff_transition_pending, 0);
    assert_eq!(r.report().batches.len(), 6);
    let cutoffs = r.report().batches;
    cfg.rotation.handoff = RotationHandoff::Batch;
    refresh(&mut r, 200 * MINUTE, &cfg, &data);
    assert_eq!(r.report().batches, cutoffs);
    for dt in cutoffs.keys() {
        refresh(&mut r, *dt, &cfg, &data);
    }
    assert_eq!(r.report().handoff_transition_pending, 0);
    assert_eq!(r.report().batches, BTreeMap::from([(380 * MINUTE, 32)]));
}

#[test]
fn a_successor_that_drops_the_only_requested_model_is_replaced_before_handoff() {
    let mut data = roster(16);
    let cfg = manual(1, 2);
    let mut r = Rotation::default();
    r.note_demand(0, "opus5", &[]);
    refresh(&mut r, 0, &cfg, &data);
    assert!(r.report().missing_models.is_empty());
    r.note_demand(175 * MINUTE, OPUS, &[]);
    refresh(&mut r, 175 * MINUTE, &cfg, &data);
    let booked = data.iter().position(|m| r.prebooked(&m.id)).unwrap();
    drop_opus(&mut data, &[booked]);
    refresh(&mut r, 175 * MINUTE + 1, &cfg, &data);
    assert!(!r.prebooked(&data[booked].id));
    assert_eq!(r.report().prebooked, 1);
    refresh(&mut r, 180 * MINUTE, &cfg, &data);
    assert_eq!(model_total(&r, &data, OPUS), 2);
    assert_eq!(r.view(&data[booked].id, OPUS).phase, Phase::Standby);
}

#[test]
fn an_arbitrary_unknown_client_label_is_never_saved_or_reported() {
    let data = roster(12);
    let mut r = Rotation::default();
    let client = "arbitrary-request-data";
    r.note_demand(0, client, &[]);
    refresh(&mut r, 0, &manual(4, 2), &data);
    assert!(!serde_json::to_string(&r.report()).unwrap().contains(client));
    assert!(!serde_json::to_string(&r).unwrap().contains(client));
}
