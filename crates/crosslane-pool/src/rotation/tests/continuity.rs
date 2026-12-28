use super::*;

fn enable(mut cfg: UntaggedConfig) -> UntaggedConfig {
    cfg.rotation.shortage_policy = ShortagePolicy::Adaptive;
    cfg.rotation.prefer_continuity = true;
    cfg.rotation.allow_shift_extension = true;
    cfg
}

#[test]
fn ten_accounts_keep_a_spare_and_rotate_without_extra_lanes() {
    let data = roster(10);
    for (prefer, target, minutes) in [(false, 8, 15), (true, 9, 5)] {
        let mut cfg = enable(automatic());
        cfg.rotation.prefer_continuity = prefer;
        let mut r = Rotation::default();
        for t in 0..=425 {
            refresh(&mut r, t * MINUTE, &cfg, &data);
            let f = r.report();
            assert_eq!(
                (f.target, f.available, f.ordinary),
                (target, target, 2 * target),
                "t={t}"
            );
            assert_eq!(f.effective_rest_minutes, minutes);
            assert_eq!(f.extended, 0);
        }
    }
}

#[test]
fn singleton_closes_at_the_absolute_end_then_drains_and_takes_the_entire_rest() {
    let data = roster(1);
    let mut cfg = enable(automatic());
    let mut r = Rotation::default();
    let id = &data[0].id;
    refresh(&mut r, 0, &cfg, &data);
    let cutoff = 180 * MINUTE;
    let stop = 210 * MINUTE;
    assert_eq!(r.report().last_holder_at_risk_ms, Some(cutoff));
    let stream = serve(&mut r, cutoff - 1, &data[0], OPUS, false);
    refresh(&mut r, cutoff, &cfg, &data);
    let pending = r.reserve(cutoff, id, SONNET, false).unwrap();
    for t in [cutoff, cutoff + 10 * MINUTE, stop - 1] {
        r.reconcile(
            t,
            &cfg,
            50,
            &data,
            Pressure {
                waiting: 400,
                ..Default::default()
            },
        );
        let view = r.view(id, OPUS);
        assert_eq!(view.original_deadline_ms, Some(cutoff));
        assert_eq!(view.deadline_ms, stop);
        assert_eq!(view.ordinary, 2);
        assert_eq!(view.stable, 0);
        assert_eq!(r.report().earliest_extension_end_ms, Some(stop));
        assert!(!view.burst && !view.burst_last_resort);
        assert!(r.valid(t, &pending));
        assert!(r.reserve(t, id, OPUS, true).is_none());
        assert!(r.reserve(t, id, OPUS, false).is_none());
    }
    assert!(!r.valid(stop, &pending));
    assert!(r.reserve(stop, id, OPUS, false).is_none());
    refresh(&mut r, stop, &cfg, &data);
    assert_eq!((r.report().draining, r.report().extended), (1, 0));
    r.finish(stop, pending, Outcome::Success);
    r.finish(stop + 2 * MINUTE, stream, Outcome::Success);
    let resume = stop + 7 * MINUTE;
    cfg.rotation.min_emergency_rest_minutes = 1;
    refresh(&mut r, resume - 1, &cfg, &data);
    assert_eq!(r.view(id, OPUS).rest_until_ms, resume);
    assert_eq!(r.report().available, 0);
    refresh(&mut r, resume, &cfg, &data);
    assert_eq!((r.report().available, r.report().extended), (1, 0));
}

#[test]
fn reload_restart_and_a_higher_limit_cannot_renew_the_same_shift() {
    let data = roster(1);
    let mut cfg = enable(manual(1, 1));
    cfg.rotation.max_shift_extension_minutes = 10;
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    cfg.claude.adaptive.manual_limit = 3;
    refresh(&mut r, 180 * MINUTE, &cfg, &data);
    assert_eq!(r.report().ordinary, 1);
    let mut r: Rotation = serde_json::from_slice(&serde_json::to_vec(&r).unwrap()).unwrap();
    r.restart(183 * MINUTE);
    cfg.rotation.max_shift_extension_minutes = 30;
    cfg.rotation.active_minutes = 360;
    refresh(&mut r, 184 * MINUTE, &cfg, &data);
    let v = r.view(&data[0].id, OPUS);
    assert_eq!(v.deadline_ms, 190 * MINUTE);
    assert_eq!(v.ordinary, 1);
    cfg.rotation.max_shift_extension_minutes = 5;
    refresh(&mut r, 188 * MINUTE, &cfg, &data);
    let v = r.view(&data[0].id, OPUS);
    assert_eq!(v.phase, Phase::Resting);
    assert_eq!(v.rest_until_ms, 193 * MINUTE);
}

#[test]
fn successful_handoff_needs_a_healthy_idle_replacement_with_the_right_scopes_and_models() {
    let mut data = roster(2);
    data[0].services = vec![1, 2];
    data[1].services = vec![1];
    let cfg = enable(manual(1, 2));
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data[..1]);
    let old = &data[0].id.clone();
    let new = &data[1].id.clone();
    let now = 180 * MINUTE;
    refresh(&mut r, now - 1, &cfg, &data);
    refresh(&mut r, now, &cfg, &data);
    assert_eq!(r.report().extended, 1);
    assert_eq!(ready(&r, &data), vec![0]);
    assert!(!r.report().covered);
    assert_eq!(r.sustainable_capacity(OPUS, &[old.clone(), new.clone()]), 0);
    let stream = serve(&mut r, now, &data[0], OPUS, false);
    let pending = r.reserve(now, old, OPUS, false).unwrap();
    data[1].services.push(2);
    data[1].handoff_blocked = true;
    refresh(&mut r, now + 1, &cfg, &data);
    assert_eq!(ready(&r, &data), vec![0]);
    r.note_service_demand(now + 2, OPUS, &[old.clone(), new.clone()], "a");
    data[1].handoff_blocked = false;
    drop_opus(&mut data, &[1]);
    refresh(&mut r, now + 2, &cfg, &data);
    assert_eq!(ready(&r, &data), vec![0]);
    // An unrelated catalogue loss can put the recovering model on probation.
    // Use a fresh verified identity rather than granting a trial free capacity.
    data[1] = roster(3).pop().unwrap();
    data[1].services = vec![1, 2];
    data[1].active = 1;
    let new = &data[1].id.clone();
    r.forget_service("a");
    r.note_service_demand(now + 3, OPUS, &[old.clone(), new.clone()], "a");
    refresh(&mut r, now + 3, &cfg, &data);
    assert!(r.valid(now + 3, &pending));
    data[1].active = 0;
    refresh(&mut r, now + 4, &cfg, &data);
    assert_eq!(ready(&r, &data), vec![1]);
    assert!(!r.valid(now + 4, &pending));
    assert_eq!(r.view(old, OPUS).phase, Phase::Draining);
    assert_eq!(r.view(new, OPUS).original_deadline_ms, None);
    assert!(r.view(new, SONNET).stable > 0);
    assert_eq!(r.view(new, OPUS).deadline_ms, now + 4 + 180 * MINUTE);
    r.finish(now + 5, pending, Outcome::Success);
    r.finish(now + 6, stream, Outcome::Success);
    assert_eq!(r.view(old, OPUS).phase, Phase::Resting);
}

#[test]
fn withdrawal_freeze_retirement_or_loss_of_metrics_closes_an_extension_promptly() {
    for cause in 0..7 {
        let mut data = roster(1);
        let mut cfg = enable(automatic());
        let mut r = Rotation::default();
        refresh(&mut r, 0, &cfg, &data);
        let t = 180 * MINUTE;
        refresh(&mut r, t, &cfg, &data);
        let pending = r.reserve(t, &data[0].id, OPUS, false).unwrap();
        let mut pressure = Pressure::default();
        match cause {
            0 => cfg.rotation.allow_shift_extension = false,
            1 => cfg.rotation.shortage_policy = ShortagePolicy::Strict,
            2 => cfg.mode = UntaggedMode::Hold,
            3 => data[0].credit_blocked = true,
            4 => data[0].eligible = false,
            5 => pressure.metrics_missing = true,
            _ => {
                r.retire(t + 1);
                pressure.retiring = true;
            }
        }
        r.reconcile(t + 1, &cfg, 50, &data, pressure);
        assert!(!r.valid(t + 1, &pending), "cause {cause}");
        assert_eq!(r.report().extended, 0);
        assert_eq!(r.view(&data[0].id, OPUS).phase, Phase::Resting);
    }
}

#[test]
fn waves_of_recovery_fill_vacancies_without_recalling_an_off_duty_identity() {
    let data = roster(120);
    let cfg = enable(automatic());
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data[..1]);
    let t = 180 * MINUTE;
    refresh(&mut r, t, &cfg, &data[..1]);
    let stream = serve(&mut r, t, &data[0], OPUS, false);
    for (delta, count) in [
        (1, 3),
        (2, 10),
        (3, 1),
        (4, 20),
        (5, 120),
        (70, 10),
        (71, 120),
        (190, 120),
        (191, 120),
    ] {
        let now = t + delta * SECOND;
        refresh(&mut r, now, &cfg, &data[..count]);
        let f = r.report();
        assert_eq!(f.extended, 0);
        assert_eq!(f.sent, 1);
        assert_eq!(r.view(&data[0].id, OPUS).phase, Phase::Draining);
        assert_eq!(f.emergency, delta < 191);
        assert!(f.ordinary <= f.available * 2);
        if count == 1 || delta == 70 {
            // All nine previously serving peers left at second 3. When
            // only the original ten return, the first is still draining
            // and the nine must still finish their own rests.
            assert_eq!(f.available, 0);
            assert_eq!(f.standby, 0);
            for m in &data[1..count] {
                let v = r.view(&m.id, OPUS);
                assert_eq!(v.phase, Phase::Resting);
                assert!(v.rest_until_ms > now);
            }
        } else {
            assert!(f.available > 0, "delta={delta} n={count}");
        }
    }
    let now = t + 192 * SECOND;
    r.finish(now, stream, Outcome::Success);
    let end = r.view(&data[0].id, OPUS).rest_until_ms;
    assert_eq!(end, now + 150 * MINUTE);
    for minute in 1..=390 {
        let at = now + minute * MINUTE;
        refresh(&mut r, at, &cfg, &data);
        let f = r.report();
        // Return from 25 essential seats in two observed growth steps (6+1).
        let target = if minute < 3 { 31 } else { 32 };
        assert_eq!(
            (f.target, f.available, f.extended),
            (target, target, 0),
            "minute={minute}"
        );
        if at < end {
            assert_eq!(r.view(&data[0].id, OPUS).phase, Phase::Resting);
        }
    }
    assert_eq!(r.report().handoff_transition_pending, 0);
}

#[test]
fn effective_rest_changes_with_uncovered_demand_and_never_lengthens_a_short_rest() {
    let data = roster(10);
    let mut cfg = enable(manual(13, 1));
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    assert_eq!(r.report().effective_rest_minutes, 11);
    cfg.claude.fixed_size = Some(18);
    refresh(&mut r, SECOND, &cfg, &data);
    assert_eq!(r.report().effective_rest_minutes, 5);
    cfg.rotation.rest_minutes = 2;
    refresh(&mut r, 2 * SECOND, &cfg, &data);
    assert_eq!(r.report().effective_rest_minutes, 2);
    cfg.rotation.allow_shift_extension = false;
    refresh(&mut r, 3 * SECOND, &cfg, &data);
    assert_eq!(r.report().target, 9);
    cfg.rotation.prefer_continuity = false;
    refresh(&mut r, 4 * SECOND, &cfg, &data);
    assert_eq!(r.report().target, 8);
}

#[test]
fn losing_the_other_seat_during_grace_does_not_retire_the_last_healthy_holder() {
    let mut data = roster(2);
    let cfg = enable(automatic());
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let idx = data
        .iter()
        .position(|m| r.view(&m.id, OPUS).deadline_ms == 90 * MINUTE)
        .unwrap();
    let cutoff = 90 * MINUTE;
    refresh(&mut r, cutoff, &cfg, &data);
    assert_eq!(r.report().extended, 1);
    data[1 - idx].eligible = false;
    for delta in [1, 2 * SECOND, MINUTE, 29 * MINUTE] {
        refresh(&mut r, cutoff + delta, &cfg, &data);
        assert_eq!(ready(&r, &data), vec![idx]);
        assert_eq!(
            r.view(&data[idx].id, OPUS).deadline_ms,
            cutoff + 30 * MINUTE
        );
    }
    refresh(&mut r, cutoff + 30 * MINUTE, &cfg, &data);
    assert_eq!(r.report().available, 0);
}

#[test]
fn short_shifts_never_renew_across_late_ticks_or_forever_flapping_spares() {
    let mut data = roster(2);
    let mut cfg = enable(manual(1, 1));
    cfg.rotation.active_minutes = 1;
    cfg.rotation.prepare_minutes = 0;
    cfg.rotation.near_handoff_minutes = 0;
    cfg.rotation.min_emergency_rest_minutes = 1;
    cfg.rotation.rest_minutes = 1;
    cfg.rotation.drain_budget_minutes = 0;
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data[..1]);
    let id = data[0].id.clone();
    for t in [MINUTE + 754, MINUTE + SECOND, 90 * SECOND, 2 * MINUTE - 1] {
        data[1].eligible = !data[1].eligible;
        data[1].handoff_trials = vec![OPUS.into()];
        refresh(&mut r, t, &cfg, &data);
        let v = r.view(&id, OPUS);
        assert_eq!(v.original_deadline_ms, Some(MINUTE));
        assert_eq!(v.deadline_ms, 2 * MINUTE);
        assert_eq!(r.report().last_holder_at_risk_ms, Some(2 * MINUTE));
    }
    refresh(&mut r, 2 * MINUTE + 600, &cfg, &data[..1]);
    assert_eq!(r.view(&id, OPUS).rest_until_ms, 3 * MINUTE);
    assert_eq!(r.report().extended, 0);
    for t in 3..=45 {
        refresh(&mut r, t * MINUTE, &cfg, &data[..1]);
        let v = r.view(&id, OPUS);
        assert_eq!(
            v.phase,
            if t % 3 == 2 {
                Phase::Resting
            } else {
                Phase::OnDuty
            },
            "t={t}"
        );
        assert_eq!(v.original_deadline_ms.is_some(), t % 3 == 1);
    }
}

#[test]
fn an_unsent_extra_lane_cannot_cross_the_grace_boundary() {
    let data = roster(1);
    let mut cfg = enable(automatic());
    cfg.claude.adaptive.initial_limit = 3;
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let t = 180 * MINUTE;
    let id = &data[0].id;
    let calls = [
        serve(&mut r, t - 1, &data[0], OPUS, false),
        serve(&mut r, t - 1, &data[0], OPUS, false),
    ];
    let mut extra = r.reserve(t - 1, id, OPUS, false).unwrap();
    refresh(&mut r, t, &cfg, &data);
    assert_eq!(r.view(id, OPUS).ordinary, 2);
    assert!(!r.start(t, &mut extra));
    r.finish(t, extra, Outcome::Success);
    assert_eq!(r.view(id, OPUS).sent, 2);
    for delta in 1..=90 {
        r.reconcile(
            t + delta * SECOND,
            &cfg,
            50,
            &data,
            Pressure {
                waiting: 100,
                ..Default::default()
            },
        );
        assert_eq!(r.view(id, OPUS).ordinary, 2);
        assert!(r.reserve(t + delta * SECOND, id, OPUS, true).is_none());
    }
    for c in calls {
        r.finish(t + 91 * SECOND, c, Outcome::Success);
    }
}

#[test]
fn token_refresh_pauses_a_grace_without_renewing_or_losing_it() {
    let mut data = roster(1);
    let cfg = enable(automatic());
    let mut r = Rotation::default();
    let t = 180 * MINUTE;
    refresh(&mut r, 0, &cfg, &data);
    refresh(&mut r, t, &cfg, &data);
    let pending = r.reserve(t, &data[0].id, OPUS, false).unwrap();
    for i in 1..=30 {
        data[0].refreshing = i % 2 == 1;
        data[0].eligible = !data[0].refreshing;
        data[0].handoff_blocked = data[0].refreshing;
        refresh(&mut r, t + i * MINUTE, &cfg, &data);
        let v = r.view(&data[0].id, OPUS);
        assert!(!r.valid(t + i * MINUTE, &pending));
        assert_eq!(v.deadline_ms, t + 30 * MINUTE);
        assert_eq!(v.ordinary, if i % 2 == 1 || i == 30 { 0 } else { 2 });
        assert_eq!(v.stable, 0);
    }
    assert_eq!(r.report().resting, 1);
}

#[test]
fn rapid_policy_changes_and_restart_cannot_erase_an_intermediate_restriction() {
    let data = roster(1);
    let cfg = enable(manual(1, 3));
    let mut r = Rotation::default();
    let t = 180 * MINUTE;
    refresh(&mut r, 0, &cfg, &data);
    refresh(&mut r, t, &cfg, &data);
    let mut short = cfg.clone();
    short.rotation.max_shift_extension_minutes = 5;
    assert!(r.tighten_extensions(t + 1, Some(&short), 1));
    assert!(!r.tighten_extensions(t + 2, Some(&cfg), 50));
    let mut saved: Rotation = serde_json::from_slice(&serde_json::to_vec(&r).unwrap()).unwrap();
    saved.restart(t + 3);
    for live in [&mut r, &mut saved] {
        refresh(live, t + 4, &cfg, &data);
        assert_eq!(live.report().ordinary, 1);
        assert_eq!(
            live.report().earliest_extension_end_ms,
            Some(t + 5 * MINUTE)
        );
        short.rotation.allow_shift_extension = false;
        assert!(live.tighten_extensions(t + 5, Some(&short), 50));
        assert!(!live.tighten_extensions(t + 6, Some(&cfg), 50));
        refresh(live, t + 7, &cfg, &data);
        assert_eq!(live.report().resting, 1);
    }
}

#[test]
fn simultaneous_busy_survivors_can_stagger_without_lifting_any_limit() {
    let mut data = roster(6);
    let cfg = enable(manual(2, 1));
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let active = ready(&r, &data);
    assert_eq!(active.len(), 2);
    let mut calls = vec![];
    for (i, m) in data.iter_mut().enumerate() {
        if active.contains(&i) {
            calls.push(serve(&mut r, 179 * MINUTE, m, OPUS, false));
        } else {
            m.credit_blocked = true;
        }
    }
    refresh(&mut r, 179 * MINUTE, &cfg, &data);
    refresh(&mut r, 180 * MINUTE, &cfg, &data);
    let f = r.report();
    assert_eq!(f.extended, 2);
    assert_eq!(f.batches.len(), 2);
    for c in calls {
        r.finish(181 * MINUTE, c, Outcome::Success);
    }
    for t in 181..=430 {
        refresh(&mut r, t * MINUTE, &cfg, &data);
        let f = r.report();
        assert!((1..=2).contains(&f.available), "t={t}");
        assert_eq!(f.ordinary, f.available);
        assert!(active
            .iter()
            .all(|&i| r.view(&data[i].id, OPUS).ordinary <= 1));
    }
}

#[test]
fn handoff_preserves_auto_only_where_it_was_verified() {
    let cfg = enable(manual(1, 2));
    let edge = 180 * MINUTE;
    for (old_auto, trial, successor_auto, extend) in [
        (false, false, false, false),
        (true, false, false, true),
        (true, true, false, false),
        (true, false, true, false),
    ] {
        let mut data = roster(2);
        if old_auto {
            data[0].models.push("auto".into());
        }
        if trial {
            data[0].handoff_trials.push("auto".into());
        }
        if successor_auto {
            data[1].models.push("auto".into());
        }
        let mut r = Rotation::default();
        refresh(&mut r, 0, &cfg, &data[..1]);
        refresh(&mut r, edge - 1, &cfg, &data);
        assert_eq!(r.prebooked(&data[1].id), !extend);
        refresh(&mut r, edge, &cfg, &data);
        assert_eq!(r.report().extended, usize::from(extend));
        if extend {
            // A fresh catalogue does not make an unverified trial a successor.
            data[1].models.push("auto".into());
            data[1].handoff_trials.push("auto".into());
            refresh(&mut r, edge + 1, &cfg, &data);
            assert_eq!(ready(&r, &data), [0]);
            data[1].handoff_trials.clear();
            refresh(&mut r, edge + 2, &cfg, &data);
            assert_eq!(r.report().extended, 0);
        }
        assert_eq!(ready(&r, &data), [1]);
    }
}

#[test]
fn simultaneous_handoffs_retain_only_the_last_verified_auto_holder() {
    let cfg = enable(manual(4, 2));
    let mut data = roster(10);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let old = ready(&r, &data);
    assert_eq!(old.len(), 4);
    for &i in &old {
        data[i].models.push("auto".into());
    }
    let edge = 180 * MINUTE;
    refresh(&mut r, edge - 1, &cfg, &data);
    refresh(&mut r, edge, &cfg, &data);
    assert_eq!(r.report().extended, 1);
    assert_eq!(r.report().available, 4);
    assert_eq!(model_total(&r, &data, "auto"), 2);
    assert_eq!(
        old.iter()
            .filter(|&&i| r.view(&data[i].id, OPUS).phase == Phase::Resting)
            .count(),
        3
    );
}

#[test]
fn auto_cannot_substitute_for_verified_claude_handoff_eligibility() {
    let cfg = enable(manual(1, 2));
    let mut data = roster(1);
    data[0].models.push("auto".into());
    data[0].handoff_trials = vec![OPUS.into(), SONNET.into()];
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    refresh(&mut r, 180 * MINUTE, &cfg, &data);
    assert_eq!(r.report().extended, 0);
    assert_eq!(r.view(&data[0].id, "auto").phase, Phase::Resting);

    let cfg = enable(manual(2, 2));
    let mut data = roster(6);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let holders = ready(&r, &data);
    // A peer covers the named models. The candidate itself must still
    // provide one of them before it can take over for the auto holder.
    for (index, member) in data.iter_mut().enumerate() {
        if index != holders[1] {
            member.models.push("auto".into());
        }
        if !holders.contains(&index) {
            member.handoff_trials = vec![OPUS.into(), SONNET.into()];
        }
    }
    refresh(&mut r, 1, &cfg, &data);
    assert!(r.last_holder_risk(&data[holders[0]].id).is_some());
}

#[test]
fn auto_coverage_in_another_service_cannot_release_the_last_local_holder() {
    let cfg = enable(manual(2, 2));
    let mut data = roster(6);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let old = ready(&r, &data);
    for m in &mut data {
        m.services = vec![1, 2];
    }
    for (service, &i) in old.iter().enumerate() {
        data[i].services = vec![service + 1];
        data[i].models.push("auto".into());
    }
    let edge = 180 * MINUTE;
    refresh(&mut r, edge - 1, &cfg, &data);
    refresh(&mut r, edge, &cfg, &data);
    assert_eq!(r.report().extended, 2);
    let spare = (0..data.len()).find(|i| !old.contains(i)).unwrap();
    data[spare].models.push("auto".into());
    refresh(&mut r, edge + 1, &cfg, &data);
    assert_eq!(r.report().extended, 0);
    assert_eq!(r.view(&data[spare].id, "auto").ordinary, 2);
}
