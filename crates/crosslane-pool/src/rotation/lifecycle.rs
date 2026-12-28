//! Exit from enforcement, crash recovery and identity upgrades.
use super::*;

impl Rotation {
    /// Capture each published restriction, even if another reload arrives
    /// before the next request or calendar tick. Never create a new shift here.
    pub(crate) fn tighten_extensions(
        &mut self,
        now: u64,
        cfg: Option<&UntaggedConfig>,
        global_max: usize,
    ) -> bool {
        if !self.workers.values().any(|w| w.extension.is_some()) {
            return false;
        }
        let now = now.max(self.now);
        let next = cfg
            .filter(|c| c.executing())
            .map(|c| Policy::new(c, global_max));
        let mut changed = false;
        for seat in &mut self.seats {
            let Some(w) = seat.holder.as_ref().and_then(|id| self.workers.get_mut(id)) else {
                continue;
            };
            let Some(e) = &mut w.extension else { continue };
            let old = (w.deadline, e.limit);
            let end = next
                .as_ref()
                .filter(|p| p.adaptive_rotation())
                .map_or(now, |p| {
                    e.limit = e.limit.min(p.base);
                    e.cutoff
                        .min(w.start.saturating_add(p.work_ms()))
                        .saturating_add(minutes(p.rotation.extension_minutes()))
                });
            w.deadline = w.deadline.min(end.max(now));
            seat.deadline = w.deadline;
            changed |= old != (w.deadline, e.limit);
        }
        if changed {
            self.calendar.next_review = now;
            self.dirty = true;
        }
        changed
    }

    /// Freeze enrollment. Active seats retain their *original* cutoffs and
    /// remain exclusively owned until all their calls and rests are over.
    pub fn retire(&mut self, now_ms: u64) {
        self.now = self.now.max(now_ms);
        self.retiring = true;
        self.calendar.target = 0;
        self.calendar.provisioning = false;
        self.calendar.next_review = self.now;
        self.seats.retain(|s| s.holder.is_some());
        for seat in &mut self.seats {
            seat.prebooked = None;
            if let Some(w) = seat.holder.as_ref().and_then(|id| self.workers.get_mut(id)) {
                if w.extension.is_some() {
                    w.deadline = w.deadline.min(self.now);
                    seat.deadline = w.deadline;
                }
            }
        }
        self.dirty = true;
    }

    /// Apply a durable send intent on a checkpoint copy or before restart.
    /// The stream waiter temporarily releases its reservation, and transient
    /// reservation counts are never serialized. Neither condition clears the
    /// intent. Existing rest obligations keep their original deadline.
    pub fn checkpoint_intent(&mut self, id: &str) {
        if let Some(worker) = self
            .workers
            .get_mut(id)
            .filter(|w| matches!(w.phase, Phase::OnDuty | Phase::Draining))
        {
            worker.on_wire = true;
            if let Some(loan) = worker.loan.as_mut() {
                loan.sent = true;
                self.surge.mark_sent();
            }
        }
    }

    pub fn restart(&mut self, now_ms: u64) {
        self.now = self.now.max(now_ms);
        let now = self.now;
        let rest = self.calendar.last_rest_ms;
        self.reservations.clear();
        self.faults.restart(&self.workers, &self.policy);
        self.demand.gap(now);
        self.calendar.restart(now);
        for w in self.workers.values_mut() {
            w.ready_since = now;
            w.sent = 0;
            w.active = 0;
            w.started = 0;
            w.held = 0;
            w.load.gap(now);
            w.reindex();
            if w.phase == Phase::Draining
                || w.phase == Phase::OnDuty && (w.on_wire || now >= w.deadline)
            {
                w.leave(now, rest);
                w.rested(now, rest);
            } else {
                w.tick(now, rest);
            }
            w.on_wire = false;
            w.generation = w.generation.saturating_add(1);
        }
        for seat in &mut self.seats {
            if seat.holder.as_ref().is_some_and(|id| {
                self.workers
                    .get(id)
                    .is_none_or(|w| w.phase != Phase::OnDuty)
            }) {
                seat.holder = None;
                seat.relief = true;
            }
        }
        self.dirty = true;
    }

    /// Upgrade a fallback account identity to the verified upstream ID.
    /// If both names already have obligations, conservatively discharge both
    /// shifts and retain the stricter rest. Never duplicate a reservation.
    pub fn merge_identity(&mut self, now_ms: u64, from: &str, to: &str) {
        if from == to {
            return;
        }
        let Some(mut old) = self.workers.remove(from) else {
            return;
        };
        self.now = self.now.max(now_ms);
        let now = self.now;
        let collision = self.workers.contains_key(to);
        for seat in &mut self.seats {
            if seat.holder.as_deref() == Some(from) {
                seat.holder = Some(to.into());
            }
            if collision && seat.holder.as_deref() == Some(to) {
                seat.holder = None;
                seat.relief = true;
            }
            if seat.prebooked.as_deref() == Some(from) {
                seat.prebooked = None;
            }
        }
        for hold in self.reservations.values_mut() {
            if hold.id == from {
                hold.id = to.into();
            }
        }
        if let Some(mut other) = self.workers.remove(to) {
            let rest = self.calendar.last_rest_ms;
            old.leave(now, rest);
            other.leave(now, rest);
            old.generation = old.generation.max(other.generation).saturating_add(1);
            old.sent = old.sent.saturating_add(other.sent);
            old.active = old.active.saturating_add(other.active);
            old.started += other.started;
            old.held += other.held;
            old.rest_until = old.rest_until.max(other.rest_until);
            old.rearm_at = old.rearm_at.max(other.rearm_at);
            old.shifts.extend(other.shifts);
            old.shifts.make_contiguous().sort_unstable();
            old.load.hot |= other.load.hot;
            old.load.watch |= other.load.watch;
            old.load.gap(now);
            old.on_wire |= other.on_wire;
            if old.sent > 0 || old.on_wire {
                old.phase = Phase::Draining;
                old.drain_since = now;
            } else if old.rest_until > now {
                old.phase = Phase::Resting;
            }
        }
        self.workers.insert(to.into(), old);
        self.faults.merge(from, to);
        self.calendar.merge(from, to);
        self.calendar.next_review = now;
        self.dirty = true;
    }
}
