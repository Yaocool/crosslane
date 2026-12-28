use super::*;
use crosslane_core::config::RotationHandoff;

const OPUS: &str = "claude-opus-5";
const SONNET: &str = "claude-sonnet-5";

impl Rotation {
    // Advance the shift boundary without aging real catalogue timestamps
    // or advancing a pool's monotonic clock ahead of the process clock.
    pub(crate) fn end_shift_for_test(&mut self, id: &str, now: u64) {
        let w = self.workers.get_mut(id).unwrap();
        assert_eq!(w.phase, Phase::OnDuty);
        w.start = now - self.policy.work_ms();
        w.deadline = now;
        self.seats
            .iter_mut()
            .find(|s| s.holder.as_deref() == Some(id))
            .unwrap()
            .deadline = now;
        self.calendar.next_review = now;
    }
}

fn roster(count: usize) -> Vec<Member> {
    (0..count)
        .map(|n| Member {
            id: format!("member{n:03}"),
            models: vec![OPUS.into(), SONNET.into()],
            domain: "a".into(),
            ..Member::default()
        })
        .collect()
}

// Explicit historical policy for scenarios which depend on the original
// 180/150 strict calendar. Exercise the shipped defaults separately.
pub(crate) fn strict_rotation() -> RotationConfig {
    RotationConfig {
        active_minutes: 180,
        rest_minutes: 150,
        batch_interval_minutes: 30,
        shortage_policy: ShortagePolicy::Strict,
        prefer_continuity: false,
        allow_shift_extension: false,
        max_shift_extension_minutes: 30,
        ..Default::default()
    }
}

fn automatic() -> UntaggedConfig {
    let mut config = UntaggedConfig {
        mode: UntaggedMode::Enforce,
        rotation: strict_rotation(),
        ..Default::default()
    };
    config.claude.sustained_load.max_swaps_per_batch = 0;
    config
}

fn manual(size: usize, limit: usize) -> UntaggedConfig {
    let mut c = automatic();
    c.claude.size_mode = SizeMode::Fixed;
    c.claude.fixed_size = Some(size);
    c.claude.adaptive.mode = AdaptiveMode::Manual;
    c.claude.adaptive.manual_limit = limit;
    c.rotation.handoff = RotationHandoff::Batch;
    c
}

fn refresh(r: &mut Rotation, at: u64, cfg: &UntaggedConfig, list: &[Member]) {
    r.reconcile(at, cfg, 50, list, Pressure::default());
}

fn ready(r: &Rotation, list: &[Member]) -> Vec<usize> {
    list.iter()
        .enumerate()
        .filter_map(|(idx, m)| (r.view(&m.id, SONNET).ordinary != 0).then_some(idx))
        .collect()
}

fn serve(r: &mut Rotation, at: u64, m: &Member, model: &str, borrow: bool) -> Permit {
    let mut permit = r.reserve(at, &m.id, model, borrow).unwrap();
    assert!(r.start(at, &mut permit));
    permit
}

fn model_total(r: &Rotation, data: &[Member], model: &str) -> usize {
    data.iter().map(|m| r.view(&m.id, model).ordinary).sum()
}

fn drop_opus(data: &mut [Member], lost: &[usize]) {
    for &idx in lost {
        data[idx].models.retain(|m| m != OPUS);
    }
}

fn restore_opus(data: &mut [Member], lost: &[usize]) {
    for &idx in lost {
        data[idx].models = vec![OPUS.into(), SONNET.into()];
    }
}

fn trials(r: &mut Rotation, at: u64, data: &[Member], model: &str) -> Vec<Permit> {
    let mut batch = Vec::new();
    for user in data {
        let v = r.view(&user.id, model);
        if v.trial {
            for _ in v.active..v.ordinary {
                batch.push(serve(r, at, user, model, false));
            }
        }
    }
    batch
}

mod continuity;
mod defaults;
mod handoffs;
mod incidents;
mod ownership;
mod pressure;
mod roster;
mod short_shifts;
mod shortage;
