//! Inventory pressure changes the number of seats, never a worker's limit or
//! its admission rights. This roster is shared by all authorized services.
use super::*;

impl Policy {
    pub(super) fn essential(&self, count: usize, pressure: usize) -> usize {
        if self.size_mode == SizeMode::Auto {
            pressure
                .max(self.prewarm)
                .div_ceil(self.target)
                .max(self.min_size)
        } else {
            self.requested(count, 0)
        }
    }

    pub(super) fn staffing_ceiling(&self, count: usize, pressure: usize, emergency: bool) -> usize {
        let strict = self.ceiling(count);
        if !emergency || count == 0 {
            return strict;
        }
        // Release reserve first. Going beyond the normal number of shifts
        // is for actual demand, not the headroom in target_utilization.
        let demand = self.essential(count, pressure).max(count / self.groups());
        let mut emergency_limit =
            (count as f64 * self.rotation.emergency_active_ratio).round() as usize;
        if self.rotation.prefer_continuity {
            // Use extra inventory only to meet essential demand. Round down
            // so this boost alone cannot consume the final standby.
            emergency_limit = emergency_limit.max(count.saturating_mul(9) / 10);
        }
        strict
            .max(demand.min(emergency_limit.max(1)))
            .min(count)
            .min(self.max_size)
    }
}

impl Calendar {
    pub(super) fn update_shortage(&mut self, policy: &Policy, now: u64, short: bool) {
        if !policy.adaptive_rotation() || short {
            self.emergency = policy.adaptive_rotation() && short;
            self.recovery_since = None;
        } else if self.emergency {
            let since = *self.recovery_since.get_or_insert(now);
            if now.saturating_sub(since) >= policy.inventory_ms {
                self.emergency = false;
                self.recovery_since = None;
            }
        }
    }
}

impl Rotation {
    /// A sudden drop can leave only members of the same normal batch.
    /// Arrange one idle volunteer's full rest before the final cutoff.
    /// Never shorten an in-flight turn, evict the last holder of a scope,
    /// or extend a duty to bridge a gap that has become unavoidable.
    pub(super) fn stagger_last_handoff(&mut self, needs: &mut Coverage) {
        if !self.calendar.emergency
            || self.calendar.inventory < 2
            || self.pressure.metrics_missing
            || self.pressure.waiting != 0
        {
            return;
        }
        let rest = self.policy.rest_ms(&self.calendar);
        let mut first = u64::MAX;
        let mut last = 0;
        for w in self.workers.values().filter(|w| w.ready) {
            if !w.working() {
                return;
            }
            first = first.min(w.deadline);
            last = last.max(w.deadline);
        }
        let ready = self.now.saturating_add(rest);
        if last.saturating_sub(first) >= rest
            || first < ready
            || first > ready.saturating_add(minutes(self.policy.rotation.prepare_minutes))
            || first >= self.now.saturating_add(self.policy.work_ms())
        {
            return;
        }
        let Some(index) = self.seats.iter().position(|s| {
            s.holder.as_ref().is_some_and(|id| {
                let w = &self.workers[id];
                w.working()
                    && w.extension.is_none()
                    && self.services_covered(id, None)
                    && w.active == 0
                    && !needs.protects(id, w)
                    && w.models.iter().all(|m| !self.faults.is_trial(id, m))
            })
        }) else {
            return;
        };
        let id = self.seats[index].holder.as_ref().expect("selected holder");
        needs.update(id, &self.workers[id], false);
        self.unseat(index, false);
        self.seats[index] = Seat {
            deadline: self.now.saturating_add(self.policy.work_ms()),
            ..Seat::default()
        };
    }

    pub(super) fn placement_limit(&self, count: usize) -> usize {
        if self.calendar.emergency {
            count
        } else {
            self.policy.ceiling(count)
        }
    }

    /// Distribute new positions over a full work period. Avoid a synchronized
    /// cutoff even with two identities or a normal batch handoff. Do not move
    /// a live holder's deadline when the inventory changes.
    pub(super) fn add_staggered_seats(&mut self, size: usize) {
        let work = self.policy.work_ms();
        let mut open = (1..=size).collect::<BTreeSet<_>>();
        for seat in &self.seats {
            let left = seat.deadline.saturating_sub(self.now).min(work);
            let slot = ((left as u128 * size as u128).div_ceil(work as u128) as usize).max(1);
            let used = open.range(slot..).next().or_else(|| open.last()).copied();
            if let Some(i) = used {
                open.remove(&i);
            }
        }
        for slot in open {
            let delay = (work as u128 * slot as u128 / size as u128) as u64;
            self.seats.push(Seat {
                deadline: self.now.saturating_add(delay.max(1)),
                ..Seat::default()
            });
        }
    }
}
