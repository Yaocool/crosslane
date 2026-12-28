//! The policy shipped for a newly enforced pool, including live upgrades
//! from a strict, three-hour shift.
use super::*;

fn shipped() -> UntaggedConfig {
    UntaggedConfig {
        mode: UntaggedMode::Enforce,
        ..Default::default()
    }
}

#[test]
fn default_staffing_and_staggered_handoff_follow_qualified_inventory() {
    for (count, target, rest) in [
        (0, 0, 30),
        (1, 1, 5),
        (2, 2, 5),
        (3, 2, 5),
        (4, 3, 5),
        (6, 5, 5),
        (8, 7, 5),
        (10, 9, 5),
        (12, 10, 5),
        (20, 18, 8),
        (24, 21, 10),
        (40, 25, 13),
        (60, 30, 15),
        (72, 32, 30),
        (120, 32, 30),
    ] {
        let data = roster(count);
        let mut r = Rotation::default();
        refresh(&mut r, 0, &shipped(), &data);
        let f = r.report();
        assert_eq!(
            (f.target, f.available, f.ordinary),
            (target, target, 2 * target),
            "{count} members"
        );
        assert_eq!(f.effective_rest_minutes, rest, "{count} members");
        assert_eq!(f.emergency, count > 0 && count < 72);
        assert_eq!(f.hard_limit, 3);
        if count == 120 {
            assert_eq!((f.strict_ceiling, f.reserve), (54, 12));
            assert_eq!(
                f.batches,
                BTreeMap::from([
                    (10 * MINUTE, 6),
                    (20 * MINUTE, 6),
                    (30 * MINUTE, 5),
                    (40 * MINUTE, 5),
                    (50 * MINUTE, 5),
                    (60 * MINUTE, 5)
                ])
            );
        }
    }
}

#[test]
fn singleton_grace_is_once_only_and_rest_starts_after_the_last_stream() {
    let data = roster(1);
    let cfg = shipped();
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let id = &data[0].id;
    assert_eq!(r.view(id, OPUS).deadline_ms, 60 * MINUTE);
    let call = serve(&mut r, 59 * MINUTE, &data[0], OPUS, false);
    refresh(&mut r, 60 * MINUTE, &cfg, &data);
    assert_eq!(r.report().extended, 1);
    let pending = r.reserve(61 * MINUTE, id, OPUS, false).unwrap();
    for t in [61, 72, 74] {
        refresh(&mut r, t * MINUTE, &cfg, &data);
        let v = r.view(id, OPUS);
        assert_eq!(v.deadline_ms, 75 * MINUTE);
        assert_eq!((v.ordinary, v.stable), (2, 0));
        assert!(r.reserve(t * MINUTE, id, OPUS, true).is_none());
    }
    refresh(&mut r, 75 * MINUTE, &cfg, &data);
    assert_eq!(r.report().draining, 1);
    assert!(!r.valid(75 * MINUTE, &pending));
    r.finish(75 * MINUTE, pending, Outcome::Cancelled);
    r.finish(80 * MINUTE, call, Outcome::Success);
    refresh(&mut r, 85 * MINUTE - 1, &cfg, &data);
    assert_eq!(r.view(id, OPUS).phase, Phase::Resting);
    refresh(&mut r, 85 * MINUTE, &cfg, &data);
    assert_eq!(r.report().available, 1);
}

#[test]
fn a_late_switch_to_the_default_policy_cannot_reopen_an_expired_strict_shift() {
    let mut data = roster(2);
    let old = automatic();
    let mut r = Rotation::default();
    refresh(&mut r, 0, &old, &data);
    let idx = ready(&r, &data)[0];
    let id = &data[idx].id.clone();
    data[1 - idx].eligible = false;
    refresh(&mut r, 10 * MINUTE, &old, &data);
    assert_eq!(r.view(id, OPUS).deadline_ms, 30 * MINUTE);
    refresh(&mut r, 31 * MINUTE, &shipped(), &data);
    assert_eq!(r.view(id, OPUS).phase, Phase::Resting);
    assert_eq!(r.view(id, OPUS).rest_until_ms, 180 * MINUTE);
    assert!(r.reserve(31 * MINUTE, id, OPUS, false).is_none());
}

#[test]
fn publishing_a_shorter_shift_blocks_new_sends_even_if_rolled_back_before_the_next_tick() {
    let data = roster(4);
    let old = manual(1, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &old, &data);
    let holder = &data[ready(&r, &data)[0]];
    let now = 70 * MINUTE;
    let call = serve(&mut r, now - 1, holder, OPUS, false);
    let pending = r.reserve(now - 1, &holder.id, OPUS, false).unwrap();
    assert!(r.tighten_extensions(now, Some(&shipped()), 50));
    assert!(!r.valid(now, &pending));
    r.tighten_extensions(now + 1, Some(&old), 50);
    refresh(&mut r, now + 2, &old, &data);
    assert!(!r.valid(now + 2, &pending));
    assert_eq!(r.view(&holder.id, OPUS).phase, Phase::Draining);
    r.finish(now + 2, pending, Outcome::Cancelled);
    r.finish(now + 3, call, Outcome::Success);
    assert_eq!(
        r.view(&holder.id, OPUS).rest_until_ms,
        now + 3 + 150 * MINUTE
    );
}

#[test]
fn a_more_permissive_grace_cannot_extend_a_late_tick_past_the_old_bound() {
    let data = roster(1);
    let mut earlier = shipped();
    earlier.rotation.max_shift_extension_minutes = 5;
    let mut r = Rotation::default();
    refresh(&mut r, 0, &earlier, &data);
    refresh(&mut r, 61 * MINUTE, &shipped(), &data);
    assert_eq!(r.report().earliest_extension_end_ms, Some(65 * MINUTE));
    refresh(&mut r, 65 * MINUTE, &shipped(), &data);
    assert_eq!(r.view(&data[0].id, OPUS).phase, Phase::Resting);
}

#[test]
fn small_default_pools_rotate_across_multiple_cycles_without_reusing_a_resting_member() {
    let cfg = shipped();
    for count in [2, 3, 4, 6, 8, 10, 12, 20, 24] {
        let data = roster(count);
        let mut r = Rotation::default();
        let mut served = BTreeSet::new();
        for step in 0..=480 {
            let now = step * 30 * SECOND;
            refresh(&mut r, now, &cfg, &data);
            let report = r.report();
            assert!(report.available > 0, "{count} members, step {step}");
            assert_eq!(report.ordinary, 2 * report.available);
            for (id, w) in &r.workers {
                if w.working() {
                    served.insert(id.clone());
                    assert!(w.start >= w.rest_until);
                    assert!(w.deadline > now);
                    assert!(w.deadline <= w.start + 75 * MINUTE);
                    if let Some(e) = w.extension {
                        assert!(w.deadline <= e.cutoff + 15 * MINUTE);
                        assert!(e.cutoff <= w.start + 60 * MINUTE);
                    } else {
                        assert!(w.deadline <= w.start + 60 * MINUTE);
                    }
                }
            }
        }
        assert_eq!(served.len(), count, "each eligible member must get a turn");
    }
}

#[test]
fn switching_a_full_roster_keeps_accrued_rests_and_counts_work_before_the_reload() {
    let data = roster(120);
    let old = automatic();
    let new = shipped();
    let mut r = Rotation::default();
    refresh(&mut r, 0, &old, &data);
    refresh(&mut r, 30 * MINUTE, &old, &data);
    let resting = data
        .iter()
        .find(|m| r.view(&m.id, OPUS).phase == Phase::Resting)
        .unwrap();
    let last = data
        .iter()
        .find(|m| r.view(&m.id, OPUS).deadline_ms == 180 * MINUTE)
        .unwrap();
    let call = serve(&mut r, 39 * MINUTE, last, OPUS, false);
    let pending = r.reserve(39 * MINUTE, &last.id, OPUS, false).unwrap();
    refresh(&mut r, 40 * MINUTE, &new, &data);
    assert_eq!(r.view(&resting.id, OPUS).rest_until_ms, 180 * MINUTE);
    assert_eq!(r.view(&last.id, OPUS).deadline_ms, 60 * MINUTE);
    assert!(r.valid(60 * MINUTE - 1, &pending));
    refresh(&mut r, 60 * MINUTE, &new, &data);
    assert!(!r.valid(60 * MINUTE, &pending));
    assert_eq!(r.view(&last.id, OPUS).phase, Phase::Draining);
    assert_eq!((r.report().available, r.report().extended), (32, 0));
    r.finish(60 * MINUTE, pending, Outcome::Cancelled);
    r.finish(61 * MINUTE, call, Outcome::Success);
    assert_eq!(r.view(&last.id, OPUS).rest_until_ms, 91 * MINUTE);
    assert_eq!(r.view(&resting.id, OPUS).rest_until_ms, 180 * MINUTE);
}

#[test]
fn crossing_the_cutoff_between_two_publications_keeps_the_authority_at_the_cutoff() {
    let cfg = shipped();
    let data = roster(1);
    let edge = 60 * MINUTE;
    for case in [
        "strict",
        "disabled",
        "hold",
        "shorter",
        "one_lane",
        "rolled_back",
    ] {
        let mut r = Rotation::default();
        refresh(&mut r, 0, &cfg, &data);
        let mut temporary = cfg.clone();
        match case {
            "strict" => temporary.rotation.shortage_policy = ShortagePolicy::Strict,
            "disabled" | "rolled_back" => temporary.rotation.allow_shift_extension = false,
            "hold" => temporary.mode = UntaggedMode::Hold,
            "shorter" => temporary.rotation.max_shift_extension_minutes = 5,
            "one_lane" => {
                temporary.claude.adaptive.mode = AdaptiveMode::Manual;
                temporary.claude.adaptive.manual_limit = 1;
            }
            _ => unreachable!(),
        }
        let rollback = if case == "rolled_back" {
            edge - 1
        } else {
            edge + 1
        };
        r.tighten_extensions(edge - 2, Some(&temporary), 50);
        r.tighten_extensions(rollback, Some(&cfg), 50);
        refresh(&mut r, edge + 2, &cfg, &data);
        let v = r.view(&data[0].id, OPUS);
        match case {
            "shorter" => assert_eq!(v.deadline_ms, edge + 5 * MINUTE),
            "one_lane" => assert_eq!(v.ordinary, 1),
            "rolled_back" => assert_eq!(v.deadline_ms, edge + 15 * MINUTE),
            _ => {
                assert_eq!(v.phase, Phase::Resting, "{case}");
                assert_eq!(r.report().extended, 0);
            }
        }
    }
}

#[test]
fn late_work_reduction_and_rollback_cannot_reinstate_an_expired_grace() {
    let cfg = shipped();
    let data = roster(1);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let mut tight = cfg.clone();
    tight.rotation.active_minutes = 45;
    tight.rotation.batch_interval_minutes = 5;
    let now = 61 * MINUTE;
    r.tighten_extensions(now, Some(&tight), 50);
    r.tighten_extensions(now + 1, Some(&cfg), 50);
    refresh(&mut r, now + 2, &cfg, &data);
    assert_eq!(r.view(&data[0].id, OPUS).phase, Phase::Resting);
    assert_eq!(r.report().extended, 0);
}

#[test]
fn a_published_work_cut_uses_the_new_rest_even_if_the_tick_is_late() {
    let data = roster(4);
    let edge = 70 * MINUTE;
    for old_rest in [5, 150] {
        let mut old = manual(1, 2);
        old.rotation.rest_minutes = old_rest;
        let mut next = old.clone();
        next.rotation = shipped().rotation;
        for (cfg, expected) in [(&next, 30), (&shipped(), 5)] {
            for delay in [0, 1, SECOND] {
                let mut r = Rotation::default();
                refresh(&mut r, 0, &old, &data);
                let id = &data[ready(&r, &data)[0]].id;
                r.tighten_extensions(edge, Some(cfg), 50);
                let mut saved: Rotation =
                    serde_json::from_slice(&serde_json::to_vec(&r).unwrap()).unwrap();
                saved.restart(edge + delay);
                assert_eq!(
                    saved.view(id, OPUS).rest_until_ms,
                    edge + delay + expected * MINUTE,
                    "restart, old={old_rest} delay={delay}"
                );
                refresh(&mut r, edge + delay, cfg, &data);
                assert_eq!(
                    r.view(id, OPUS).rest_until_ms,
                    edge + expected * MINUTE,
                    "live, old={old_rest} delay={delay}"
                );
            }
        }
    }
}

#[test]
fn a_stream_crossing_a_published_cut_rests_from_release_under_the_then_current_policy() {
    let data = roster(4);
    let mut old = manual(1, 2);
    old.rotation.rest_minutes = 5;
    let mut next = old.clone();
    next.rotation = shipped().rotation;
    let t = 70 * MINUTE;
    for end_before_rollback in [true, false] {
        let mut r = Rotation::default();
        refresh(&mut r, 0, &old, &data);
        let holder = &data[ready(&r, &data)[0]];
        let call = serve(&mut r, t - 1, holder, OPUS, false);
        r.tighten_extensions(t, Some(&next), 50);

        let mut saved: Rotation = serde_json::from_slice(&serde_json::to_vec(&r).unwrap()).unwrap();
        saved.restart(t + SECOND);
        assert_eq!(
            saved.view(&holder.id, OPUS).rest_until_ms,
            t + SECOND + 30 * MINUTE
        );

        if end_before_rollback {
            r.finish(t + SECOND, call.clone(), Outcome::Success);
        }
        r.tighten_extensions(t + 2 * SECOND, Some(&old), 50);
        refresh(&mut r, t + 3 * SECOND, &old, &data);
        if end_before_rollback {
            assert_eq!(
                r.view(&holder.id, OPUS).rest_until_ms,
                t + SECOND + 30 * MINUTE
            );
        } else {
            assert_eq!(r.view(&holder.id, OPUS).phase, Phase::Draining);
            r.finish(t + 4 * SECOND, call, Outcome::Success);
            assert_eq!(
                r.view(&holder.id, OPUS).rest_until_ms,
                t + 4 * SECOND + 5 * MINUTE
            );
        }
    }
}

#[test]
fn a_second_publication_in_the_same_millisecond_cannot_shorten_a_rest_already_due() {
    let data = roster(4);
    let mut old = manual(1, 2);
    old.rotation.rest_minutes = 5;
    let mut next = old.clone();
    next.rotation = shipped().rotation;
    let edge = 70 * MINUTE;
    for delay in [0, 1] {
        let mut r = Rotation::default();
        refresh(&mut r, 0, &old, &data);
        let id = &data[ready(&r, &data)[0]].id;
        r.tighten_extensions(edge, Some(&next), 50);
        r.tighten_extensions(edge, Some(&old), 50);
        refresh(&mut r, edge + delay, &old, &data);
        assert_eq!(r.view(id, OPUS).rest_until_ms, edge + 30 * MINUTE);
    }
}
