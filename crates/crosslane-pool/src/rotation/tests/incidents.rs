use super::*;

#[test]
fn partial_loss_is_specific_to_the_model_authorized_scope_and_identity() {
    let mut data = roster(12);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let ids = ready(&r, &data);
    drop_opus(&mut data, &ids[0..1]);
    refresh(&mut r, 1, &cfg, &data);
    let failed = std::slice::from_ref(&data[ids[0]].id);
    let healthy = std::slice::from_ref(&data[ids[1]].id);
    assert!(r.has_loss(OPUS, failed));
    assert!(!r.has_loss(OPUS, healthy));
    assert!(!r.has_loss(SONNET, failed));
    assert_eq!(r.last_loss_ms(OPUS), Some(1));
    assert_eq!(r.last_loss_ms(SONNET), None);
    assert_eq!(model_total(&r, &data, OPUS), 6);
    assert_eq!(model_total(&r, &data, SONNET), 8);
    assert!(!r.view(&data[ids[1]].id, SONNET).frozen);
    refresh(&mut r, 2, &cfg, &data);
    assert_eq!(r.last_loss_ms(OPUS), Some(1));
    assert!(!r.view(&data[ids[1]].id, OPUS).continuous);
    // Slow continuing losses also belong to the same incident.
    drop_opus(&mut data, &ids[1..2]);
    refresh(&mut r, 12 * SECOND, &cfg, &data);
    let incident = &r.report().incidents[0];
    assert!(incident.continuous);
    assert_eq!(incident.since_ms, Some(1));
    assert_eq!((incident.baseline, incident.stable), (8, 4));
    data[ids[2]].present = false;
    data[ids[2]].lost = false;
    refresh(&mut r, 13 * SECOND, &cfg, &data);
    assert_eq!(r.last_loss_ms(OPUS), Some(12 * SECOND));
    assert!(!r.has_loss(OPUS, std::slice::from_ref(&data[ids[2]].id)));
}

#[test]
fn exactly_ten_seconds_with_an_intervening_verified_replacement_is_not_a_wave() {
    let mut data = roster(20);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let ids = ready(&r, &data);
    data[ids[0]].present = false;
    refresh(&mut r, SECOND, &cfg, &data);
    assert_eq!(r.report().available, 4);
    assert!(!r.has_loss(OPUS, &[]));
    // The original service may be narrower than the replacement's scope.
    assert!(r.has_loss(OPUS, std::slice::from_ref(&data[ids[0]].id)));
    data[ids[1]].present = false;
    refresh(&mut r, 11 * SECOND, &cfg, &data);
    assert!(!r.view(&data[ids[2]].id, OPUS).continuous);
    data[ids[2]].present = false;
    refresh(&mut r, 11 * SECOND + 1, &cfg, &data);
    assert!(r.view(&data[ids[3]].id, OPUS).continuous);
}

#[test]
fn recovered_sixteen_share_one_ramp_across_all_keys_and_require_terminal_success() {
    let mut data = roster(60);
    let cfg = manual(22, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let ids = ready(&r, &data);
    let affected = &ids[..16];
    drop_opus(&mut data, affected);
    refresh(&mut r, SECOND, &cfg, &data);
    assert_eq!(model_total(&r, &data, OPUS), 12);
    assert_eq!(model_total(&r, &data, SONNET), 44);
    restore_opus(&mut data, affected);
    refresh(&mut r, 2 * SECOND, &cfg, &data);
    let mut t = 2 * SECOND;
    for step in [1usize, 2, 4, 8, 12, 16, 20, 24, 28, 32] {
        assert_eq!(model_total(&r, &data, OPUS), 12 + step);
        let active = trials(&mut r, t, &data, OPUS);
        assert_eq!(active.len(), step);
        refresh(&mut r, t + 10 * SECOND, &cfg, &data);
        assert_eq!(model_total(&r, &data, OPUS), 12 + step);
        assert!(trials(&mut r, t + 10 * SECOND, &data, OPUS).is_empty());
        t += 20 * SECOND;
        for p in active {
            r.finish(t, p, Outcome::Success);
        }
        refresh(&mut r, t, &cfg, &data);
    }
    refresh(&mut r, t + 120 * SECOND, &cfg, &data);
    assert!(!r.has_loss(OPUS, &[]));
    assert_eq!(model_total(&r, &data, OPUS), 44);
    assert_eq!(r.report().incidents.len(), 0);
}

#[test]
fn retrying_a_root_cannot_fill_an_entire_recovery_step() {
    let mut data = roster(60);
    let cfg = manual(22, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let ids = ready(&r, &data);
    drop_opus(&mut data, &ids[..16]);
    refresh(&mut r, SECOND, &cfg, &data);
    restore_opus(&mut data, &ids[..16]);
    for step in [1, 2, 4] {
        let now = step * 10 * SECOND;
        refresh(&mut r, now, &cfg, &data);
        let active = trials(&mut r, now, &data, OPUS);
        assert_eq!(active.len() as u64, step);
        for mut permit in active {
            r.set_root(&mut permit, 100 + step);
            r.finish(now + SECOND, permit, Outcome::Success);
        }
    }
    for t in [45, 46, 48, 49] {
        refresh(&mut r, t * SECOND, &cfg, &data);
        assert_eq!(model_total(&r, &data, OPUS), 16);
    }
    let p = trials(&mut r, 50 * SECOND, &data, OPUS).pop().unwrap();
    r.finish(51 * SECOND, p, Outcome::Success);
    refresh(&mut r, 52 * SECOND, &cfg, &data);
    assert_eq!(model_total(&r, &data, OPUS), 20);
}

#[test]
fn a_late_success_cannot_clear_recurring_loss_or_fill_the_next_step() {
    let mut data = roster(60);
    let cfg = manual(22, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let ids = ready(&r, &data);
    let affected = &ids[..16];
    drop_opus(&mut data, affected);
    refresh(&mut r, SECOND, &cfg, &data);
    restore_opus(&mut data, affected);
    refresh(&mut r, 2 * SECOND, &cfg, &data);
    let p = trials(&mut r, 2 * SECOND, &data, OPUS).pop().unwrap();
    drop_opus(&mut data, affected);
    refresh(&mut r, 12 * SECOND, &cfg, &data);
    restore_opus(&mut data, affected);
    refresh(&mut r, 13 * SECOND, &cfg, &data);
    assert_eq!(model_total(&r, &data, OPUS), 12);
    r.finish(22 * SECOND, p, Outcome::Success);
    refresh(&mut r, 22 * SECOND, &cfg, &data);
    assert_eq!(model_total(&r, &data, OPUS), 12);
    refresh(&mut r, 27 * SECOND, &cfg, &data);
    assert_eq!(model_total(&r, &data, OPUS), 13);
    assert_eq!(r.report().incidents[0].step_successes, 0);
}

#[test]
fn thirty_second_catalog_flaps_do_not_fully_reopen_the_pool() {
    let mut data = roster(16);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let ids = ready(&r, &data);
    for wave in 0..4 {
        let lost = (1 + wave * 60) * SECOND;
        drop_opus(&mut data, &ids);
        refresh(&mut r, lost, &cfg, &data);
        assert_eq!(model_total(&r, &data, OPUS), 0);
        restore_opus(&mut data, &ids);
        refresh(&mut r, lost + 30 * SECOND, &cfg, &data);
        // Early returns share a single verification lane. Repeated
        // withdrawals eventually outlast the next 30-second return.
        assert_eq!(model_total(&r, &data, OPUS), usize::from(wave < 3));
        assert_eq!(model_total(&r, &data, SONNET), 8);
    }
    refresh(&mut r, 241 * SECOND, &cfg, &data);
    assert_eq!(model_total(&r, &data, OPUS), 1);
}

#[test]
fn upstream_failure_is_local_and_cancelled_trial_does_not_advance_the_ramp() {
    let mut r = Rotation::default();
    let data = roster(16);
    let cfg = manual(4, 2);
    refresh(&mut r, 0, &cfg, &data);
    let user = &data[ready(&r, &data)[0]];
    let first = serve(&mut r, 0, user, OPUS, false);
    let mut old = r.reserve(0, &user.id, OPUS, false).unwrap();
    r.finish(1, first, Outcome::Unavailable);
    assert!(!r.start(1, &mut old));
    r.finish(1, old, Outcome::Cancelled);
    refresh(&mut r, 15 * SECOND, &cfg, &data);
    assert_eq!(r.view(&user.id, OPUS).ordinary, 0);
    assert_eq!(r.view(&user.id, SONNET).ordinary, 2);
    refresh(&mut r, 15 * SECOND + 1, &cfg, &data);
    let trial = serve(&mut r, 15 * SECOND + 1, user, OPUS, false);
    r.finish(16 * SECOND, trial, Outcome::Cancelled);
    refresh(&mut r, 45 * SECOND, &cfg, &data);
    assert_eq!(r.view(&user.id, OPUS).ordinary, 0);
    refresh(&mut r, 46 * SECOND, &cfg, &data);
    assert_eq!(r.view(&user.id, OPUS).ordinary, 1);
}

#[test]
fn a_second_failed_replacement_does_not_exhaust_the_rotation_stock() {
    let mut data = roster(80);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let original = ready(&r, &data);
    data[original[0]].present = false;
    refresh(&mut r, SECOND, &cfg, &data);
    let spare = ready(&r, &data)
        .into_iter()
        .find(|idx| !original.contains(idx))
        .unwrap();
    assert_eq!(r.view(&data[spare].id, OPUS).deadline_ms, 180 * MINUTE);
    data[spare].present = false;
    refresh(&mut r, 2 * SECOND, &cfg, &data);
    for t in 3..23 {
        refresh(&mut r, 2 * SECOND + t, &cfg, &data);
        assert_eq!((r.report().available, r.report().resting), (3, 2));
    }
    let distinct = data.iter().position(|m| !r.blocked(&m.id)).unwrap();
    data[distinct].domain = "independent".into();
    refresh(&mut r, 3 * SECOND, &cfg, &data);
    assert_eq!(r.view(&data[distinct].id, OPUS).ordinary, 2);
    assert_eq!(r.report().available, 4);
    assert_eq!(r.report().resting, 2);
}

#[test]
fn aliases_are_exact_and_permissions_from_adjacent_versions_never_reactivate_a_model() {
    let mut data = roster(16);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let id = ready(&r, &data)[0];
    assert_eq!(r.view(&data[id].id, "OPUS5").ordinary, 2);
    assert_eq!(r.view(&data[id].id, "claude-opus-5.5").ordinary, 0);
    assert!(r
        .reserve(0, &data[id].id, "claude-opus-5.5", false)
        .is_none());
    let mut hold = r.reserve(0, &data[id].id, "OPUS5", false).unwrap();
    drop_opus(&mut data, &[id]);
    data[id].models.push("claude-opus-5.5".into());
    refresh(&mut r, 1, &cfg, &data);
    assert!(!r.start(1, &mut hold));
    assert_eq!(r.view(&data[id].id, "OPUS5").ordinary, 0);
    assert_eq!(r.view(&data[id].id, "claude-opus-5.5").ordinary, 2);
}

#[test]
fn delayed_directory_confirmation_does_not_double_charge_a_wire_rejection() {
    let mut data = roster(16);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let i = ready(&r, &data)[0];
    let request = serve(&mut r, 0, &data[i], OPUS, false);
    r.finish(SECOND, request, Outcome::Unavailable);
    drop_opus(&mut data, &[i]);
    refresh(&mut r, 2 * SECOND, &cfg, &data);
    restore_opus(&mut data, &[i]);
    refresh(&mut r, 3 * SECOND, &cfg, &data);
    assert_eq!(r.last_loss_ms(OPUS), Some(SECOND));
    assert_eq!(r.view(&data[i].id, OPUS).next_check_ms, 16 * SECOND);
    refresh(&mut r, 16 * SECOND, &cfg, &data);
    assert_eq!(r.view(&data[i].id, OPUS).ordinary, 1);
    assert!(!r.view(&data[i].id, OPUS).continuous);
}

#[test]
fn preincident_permits_never_regain_authority_after_probation_finishes() {
    let data = roster(16);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let i = ready(&r, &data)[0];
    let first = serve(&mut r, 0, &data[i], OPUS, false);
    let old = r.reserve(0, &data[i].id, OPUS, false).unwrap();
    r.finish(SECOND, first, Outcome::Unavailable);
    refresh(&mut r, 16 * SECOND, &cfg, &data);
    // A real lease goes stale while preflight is still in progress.
    let probe = serve(&mut r, 16 * SECOND, &data[i], OPUS, false);
    r.finish(17 * SECOND, probe, Outcome::Success);
    let mut lower = cfg.clone();
    lower.claude.adaptive.manual_limit = 1;
    refresh(&mut r, 140 * SECOND, &lower, &data);
    assert!(!r.view(&data[i].id, OPUS).trial);
    refresh(&mut r, 141 * SECOND, &cfg, &data);
    assert!(!r.valid(141 * SECOND, &old));
    r.finish(142 * SECOND, old, Outcome::Cancelled);
    assert_eq!(r.view(&data[i].id, OPUS).active, 0);
}

#[test]
fn pending_sibling_does_not_prove_second_lane_and_sparse_idle_revokes_unverified_slots() {
    let mut data = roster(16);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let i = ready(&r, &data)[0];
    drop_opus(&mut data, &[i]);
    refresh(&mut r, 100, &cfg, &data);
    restore_opus(&mut data, &[i]);
    refresh(&mut r, SECOND, &cfg, &data);
    let probe = serve(&mut r, SECOND, &data[i], OPUS, false);
    r.finish(2 * SECOND, probe, Outcome::Success);
    refresh(&mut r, 11 * SECOND, &cfg, &data);
    assert_eq!(r.view(&data[i].id, OPUS).ordinary, 2);
    let one = serve(&mut r, 11 * SECOND, &data[i], OPUS, false);
    let two = serve(&mut r, 11 * SECOND, &data[i], OPUS, false);
    r.finish(12 * SECOND, one, Outcome::Success);
    refresh(&mut r, 13 * SECOND, &cfg, &data);
    assert_eq!(r.view(&data[i].id, OPUS).stable, 1);
    r.finish(14 * SECOND, two, Outcome::Cancelled);
    refresh(&mut r, 140 * SECOND, &cfg, &data);
    let view = r.view(&data[i].id, OPUS);
    assert_eq!((view.stable, view.ordinary), (0, 1));
    assert!(view.trial);
}

#[test]
fn outside_scope_replacement_cannot_clear_active_narrow_service_loss() {
    let mut data = roster(20);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let i = ready(&r, &data)[0];
    data[i].present = false;
    refresh(&mut r, SECOND, &cfg, &data);
    let scope = std::slice::from_ref(&data[i].id);
    for t in [50, 100, 150] {
        r.note_demand(t * SECOND, OPUS, scope);
        refresh(&mut r, t * SECOND, &cfg, &data);
    }
    assert!(!r.has_loss(OPUS, &[]));
    assert!(r.has_loss(OPUS, scope));
}

#[test]
fn a_real_narrow_request_can_use_only_uncommitted_shared_recovery_capacity() {
    let mut data = roster(16);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let ids = ready(&r, &data);
    drop_opus(&mut data, &ids);
    refresh(&mut r, 1, &cfg, &data);
    restore_opus(&mut data, &ids);
    refresh(&mut r, 2, &cfg, &data);
    let first = ids
        .iter()
        .copied()
        .find(|&i| r.view(&data[i].id, OPUS).ordinary > 0)
        .unwrap();
    let other = ids.iter().copied().find(|&i| i != first).unwrap();
    let p = serve(&mut r, 2, &data[first], OPUS, false);
    r.note_demand(3, "opus5", std::slice::from_ref(&data[other].id));
    refresh(&mut r, 3, &cfg, &data);
    assert_eq!(r.view(&data[other].id, OPUS).ordinary, 0);
    r.finish(4, p, Outcome::Success);
    refresh(&mut r, 4, &cfg, &data);
    assert_eq!(r.view(&data[other].id, OPUS).ordinary, 1);
    assert_eq!(model_total(&r, &data, OPUS), 1);
    assert!(r.has_loss("opus5", &[]));
    assert_eq!(r.last_loss_ms("opus5"), Some(1));
}

#[test]
fn model_only_wave_refills_compatible_seats_even_while_optional_swaps_are_frozen() {
    let mut data = roster(32);
    let mut cfg = manual(4, 2);
    cfg.mode = UntaggedMode::Hold;
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let original = ready(&r, &data);
    let ids = data.iter().map(|m| m.id.clone()).collect::<Vec<_>>();
    drop_opus(&mut data, &original);
    r.note_demand(1, OPUS, &ids);
    refresh(&mut r, 1, &cfg, &data);
    assert_eq!(model_total(&r, &data, OPUS), 2);
    assert_eq!(model_total(&r, &data, SONNET), 8);
    let first = data
        .iter()
        .find(|m| r.view(&m.id, OPUS).ordinary > 0)
        .unwrap();
    assert!(r.view(&first.id, OPUS).continuous);
    serve(&mut r, 1, first, OPUS, false);
    serve(&mut r, 1, first, OPUS, false);
    r.note_demand(2, OPUS, &ids);
    refresh(&mut r, 2, &cfg, &data);
    assert_eq!(model_total(&r, &data, OPUS), 4);
    assert_eq!(r.report().on_duty, 4);
    assert!(r.report().resting <= 2);
}

#[test]
fn missing_scope_cannot_resume_bursts_until_coverage_and_capacity_are_quiet() {
    let mut data = roster(20);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let ids = ready(&r, &data);
    let first = &ids[..2];
    drop_opus(&mut data, first);
    refresh(&mut r, SECOND, &cfg, &data);
    restore_opus(&mut data, first);
    refresh(&mut r, 116 * SECOND, &cfg, &data);
    let trial = trials(&mut r, 116 * SECOND, &data, OPUS).pop().unwrap();
    r.finish(119 * SECOND, trial, Outcome::Success);
    refresh(&mut r, 119 * SECOND, &cfg, &data);
    refresh(&mut r, 122 * SECOND, &cfg, &data);
    assert!(r.has_continuous_loss(OPUS));
    assert!(!r.has_continuous_loss(SONNET));
    refresh(&mut r, 239 * SECOND, &cfg, &data);
    assert!(!r.has_continuous_loss(OPUS));
}

#[test]
fn repeated_model_only_relief_failures_do_not_consume_a_whole_domain() {
    let mut data = roster(32);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let original = ready(&r, &data);
    let scope = data.iter().map(|m| m.id.clone()).collect::<Vec<_>>();
    drop_opus(&mut data, &original);
    r.note_demand(SECOND, OPUS, &scope);
    refresh(&mut r, SECOND, &cfg, &data);
    let relief = data
        .iter()
        .position(|m| r.view(&m.id, OPUS).ordinary > 0)
        .unwrap();
    drop_opus(&mut data, &[relief]);
    for at in 2..17 {
        r.note_demand(at * SECOND, OPUS, &scope);
        refresh(&mut r, at * SECOND, &cfg, &data);
        assert_eq!(model_total(&r, &data, OPUS), 0);
        assert_eq!(model_total(&r, &data, SONNET), 8);
        assert_eq!(r.report().resting, 1);
    }
    refresh(&mut r, 17 * SECOND + 1, &cfg, &data);
    assert_eq!(model_total(&r, &data, OPUS), 1);
    let probe = data
        .iter()
        .find(|m| r.view(&m.id, OPUS).ordinary > 0)
        .unwrap();
    let wrong = serve(&mut r, 18 * SECOND, probe, SONNET, false);
    r.finish(19 * SECOND, wrong, Outcome::Success);
    refresh(&mut r, 20 * SECOND, &cfg, &data);
    assert_eq!(model_total(&r, &data, OPUS), 1);
    let attempt = serve(&mut r, 21 * SECOND, probe, OPUS, false);
    r.finish(22 * SECOND, attempt, Outcome::Success);
    refresh(&mut r, 27 * SECOND, &cfg, &data);
    assert_eq!(model_total(&r, &data, OPUS), 2);
}

#[test]
fn a_verified_partial_catalog_drop_during_cooldown_only_rechecks_the_lost_model() {
    let mut data = roster(16);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let i = ready(&r, &data)[0];
    data[i].eligible = false;
    refresh(&mut r, SECOND, &cfg, &data);
    assert_eq!(r.last_loss_ms(OPUS), None);
    assert_eq!(r.last_loss_ms(SONNET), None);
    drop_opus(&mut data, &[i]);
    refresh(&mut r, 2 * SECOND, &cfg, &data);
    assert_eq!(r.last_loss_ms(OPUS), Some(2 * SECOND));
    assert_eq!(r.last_loss_ms(SONNET), None);
    restore_opus(&mut data, &[i]);
    refresh(&mut r, 3 * SECOND, &cfg, &data);
    assert_eq!(r.view(&data[i].id, OPUS).after_cooldown, 0);
    assert_eq!(r.view(&data[i].id, SONNET).after_cooldown, 2);
    data[i].eligible = true;
    refresh(&mut r, 4 * SECOND, &cfg, &data);
    assert!(r.view(&data[i].id, OPUS).trial);
    assert!(!r.view(&data[i].id, SONNET).trial);
}

#[test]
fn stale_updates_do_not_authorize_a_loss_or_erase_future_evidence_on_restart() {
    let mut data = roster(16);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let ids = ready(&r, &data);
    for &i in &ids[..3] {
        data[i].eligible = false;
        data[i].models.clear();
        data[i].lost = false;
    }
    refresh(&mut r, SECOND, &cfg, &data);
    assert_eq!(r.last_loss_ms(OPUS), None);
    assert_eq!(r.view(&data[ids[0]].id, OPUS).after_cooldown, 0);
    let mut r: Rotation = serde_json::from_slice(&serde_json::to_vec(&r).unwrap()).unwrap();
    r.restart(2 * SECOND);
    refresh(&mut r, 2 * SECOND, &cfg, &data);
    assert_eq!(r.last_loss_ms(OPUS), None);
    for &i in &ids[..3] {
        data[i].lost = true;
    }
    restore_opus(&mut data, &ids[1..3]);
    drop_opus(&mut data, &ids[1..2]);
    data[ids[1]].eligible = true;
    data[ids[2]].eligible = true;
    refresh(&mut r, 3 * SECOND, &cfg, &data);
    assert_eq!(r.last_loss_ms(OPUS), Some(3 * SECOND));
    assert_eq!(r.last_loss_ms(SONNET), Some(3 * SECOND));
    assert!(r.view(&data[ids[0]].id, SONNET).trial);
    assert!(r.view(&data[ids[1]].id, OPUS).trial);
    assert!(!r.view(&data[ids[1]].id, SONNET).trial);
    assert!(!r.view(&data[ids[2]].id, OPUS).trial);
    refresh(&mut r, 4 * SECOND, &cfg, &data);
    assert_eq!(r.last_loss_ms(OPUS), Some(3 * SECOND));
}
