use super::*;

#[test]
fn restart_and_serialized_checkpoint_do_not_clear_shifts_or_move_rest_earlier() {
    let mut data = roster(18);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let ids = ready(&r, &data);
    let unfinished = serve(&mut r, SECOND, &data[ids[0]], SONNET, false);
    let cancelled = r.reserve(SECOND, &data[ids[1]].id, OPUS, false).unwrap();
    data[ids[2]].present = false;
    refresh(&mut r, 2 * SECOND, &cfg, &data);
    let snapshot = serde_json::to_vec(&r).unwrap();
    let mut restored: Rotation = serde_json::from_slice(&snapshot).unwrap();
    restored.restart(30 * MINUTE);
    refresh(&mut restored, 30 * MINUTE, &cfg, &data);
    assert_eq!(
        restored.view(&data[ids[0]].id, OPUS).rest_until_ms,
        180 * MINUTE
    );
    assert_eq!(
        restored.view(&data[ids[1]].id, OPUS).deadline_ms,
        180 * MINUTE
    );
    assert_eq!(
        restored.view(&data[ids[2]].id, OPUS).rest_until_ms,
        2 * SECOND + 150 * MINUTE
    );
    assert!(!restored.valid(30 * MINUTE, &cancelled));
    assert_eq!(restored.report().active, 0);
    restored.finish(30 * MINUTE, unfinished, Outcome::Success);
    assert_eq!(restored.report().active, 0);
    assert_eq!(restored.report().available, 4);
}

#[test]
fn merging_a_fallback_id_keeps_live_accounting_and_stricter_rest_obligation() {
    let mut data = roster(12);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let ids = ready(&r, &data);
    let first = serve(&mut r, SECOND, &data[ids[0]], OPUS, false);
    let second = serve(&mut r, SECOND, &data[ids[1]], SONNET, false);
    let (from, to) = (data[ids[0]].id.clone(), data[ids[1]].id.clone());
    r.merge_identity(2 * SECOND, &from, &to);
    data[ids[0]].present = false;
    refresh(&mut r, 2 * SECOND, &cfg, &data);
    assert_eq!(r.view(&to, OPUS).phase, Phase::Draining);
    assert_eq!(r.view(&to, OPUS).active, 2);
    r.finish(3 * SECOND, first, Outcome::Success);
    assert_eq!(r.view(&to, OPUS).phase, Phase::Draining);
    r.finish(4 * SECOND, second, Outcome::Success);
    assert_eq!(r.view(&to, OPUS).rest_until_ms, 4 * SECOND + 150 * MINUTE);
}

#[test]
fn preflight_intent_fences_held_and_detached_leases_only_on_the_checkpoint() {
    let data = roster(18);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let ids = ready(&r, &data);
    let a = &data[ids[0]].id;
    let b = &data[ids[1]].id;
    let c = &data[ids[2]].id;
    let unsent = r.reserve(SECOND, a, OPUS, false).unwrap();
    let yielded = r.reserve(SECOND, b, OPUS, false).unwrap();
    r.finish(SECOND, yielded, Outcome::Cancelled);
    assert_eq!(r.view(b, OPUS).active, 0);
    let mut image = r.clone();
    image.checkpoint_intent(a);
    image.checkpoint_intent(b);
    let mut recovered: Rotation =
        serde_json::from_slice(&serde_json::to_vec(&image).unwrap()).unwrap();
    recovered.restart(10 * MINUTE);
    refresh(&mut recovered, 10 * MINUTE, &cfg, &data);
    assert_eq!(recovered.view(a, OPUS).rest_until_ms, 160 * MINUTE);
    assert_eq!(recovered.view(b, OPUS).rest_until_ms, 160 * MINUTE);
    assert_eq!(recovered.view(c, OPUS).phase, Phase::OnDuty);
    assert_eq!(recovered.view(c, OPUS).deadline_ms, 180 * MINUTE);
    assert!(r.valid(SECOND, &unsent));
    assert!(!r.workers[a].on_wire);
    assert!(!r.workers[b].on_wire);
}

#[test]
fn replayed_intents_recover_after_deserialization_but_do_not_change_existing_rest() {
    let mut data = roster(18);
    let cfg = manual(4, 2);
    let mut r = Rotation::default();
    refresh(&mut r, 0, &cfg, &data);
    let ids = ready(&r, &data);
    data[ids[0]].present = false;
    data[ids[0]].lost = false;
    refresh(&mut r, MINUTE, &cfg, &data);
    let resting = &data[ids[0]].id;
    let detached = &data[ids[1]].id;
    let mut restored: Rotation = serde_json::from_slice(&serde_json::to_vec(&r).unwrap()).unwrap();
    restored.checkpoint_intent(resting);
    restored.checkpoint_intent(detached);
    restored.restart(10 * MINUTE);
    assert_eq!(restored.view(resting, OPUS).rest_until_ms, 151 * MINUTE);
    assert_eq!(restored.view(detached, OPUS).rest_until_ms, 160 * MINUTE);
}
