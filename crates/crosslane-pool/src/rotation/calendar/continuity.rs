//! The worker owns a single absolute grace period. A successor starts a
//! fresh shift and never inherits the old worker's grace or reservations.
use super::*;

impl Rotation {
    fn verified_for_handoff(&self, id: &str, w: &Worker, model: &str) -> bool {
        let model = w.actual_model(model);
        !self.calendar.guards.contains_key(&w.domain)
            && w.handles(model)
            && !w.handoff_trials.iter().any(|m| m == model)
            && !self.faults.is_trial(id, model)
            && self.calendar.model_guard(&w.domain, model).is_none()
    }

    fn healthy_for_handoff(&self, id: &str, worker: &Worker) -> bool {
        worker.models.iter().any(|model| {
            crate::catalog::is_claude(model) && self.verified_for_handoff(id, worker, model)
        })
    }

    pub(super) fn can_take_over(
        &self,
        old_id: &str,
        id: &str,
        w: &Worker,
        needs: &Coverage,
    ) -> bool {
        let old = &self.workers[old_id];
        let serves = |model: &str| self.verified_for_handoff(id, w, model);
        if w.handoff_blocked
            || !old
                .models
                .iter()
                .any(|model| crate::catalog::is_claude(model) && serves(model))
        {
            return false;
        }
        // The last holder of a service cannot be relieved by a disjoint
        // tag, even between requests or after the recent-demand hint ages out.
        if !self.services_covered(old_id, Some((id, w))) {
            return false;
        }
        needs.0.iter().all(|n| {
            !n.requested
                || n.working != 1
                || !n.matches(old_id, old)
                || n.matches(id, w) && serves(&n.model)
        })
    }

    pub(super) fn services_covered(
        &self,
        old_id: &str,
        successor: Option<(&str, &Worker)>,
    ) -> bool {
        if self.policy.rotation.extension_minutes() == 0 {
            return true;
        }
        let old = &self.workers[old_id];
        // Preserve an existing auto route even after the last demand hint
        // expires. It cannot qualify either worker as healthy Claude capacity.
        old.models
            .iter()
            .filter(|m| {
                crate::catalog::is_claude_or_auto(m) && self.verified_for_handoff(old_id, old, m)
            })
            .all(|model| {
                let covers = |service: Option<&usize>| {
                    let supports = |id: &str, w: &Worker| {
                        service.is_none_or(|s| w.services.contains(s))
                            && self.verified_for_handoff(id, w, model)
                    };
                    successor.is_some_and(|(id, w)| supports(id, w))
                        || self.workers.iter().any(|(other, peer)| {
                            other != old_id
                                && peer.working()
                                && !peer.handoff_blocked
                                && peer.deadline > self.now
                                && supports(other, peer)
                        })
                };
                if old.services.is_empty() {
                    covers(None)
                } else {
                    old.services.iter().all(|s| covers(Some(s)))
                }
            })
    }

    // A ready standby in another service, or in probation for the only
    // model, is not a replacement. Use the same test for warnings and grants.
    pub(in crate::rotation) fn last_holder_risk(&self, id: &str) -> Option<u64> {
        let index = self
            .seats
            .iter()
            .position(|s| s.holder.as_deref() == Some(id))?;
        let needs = Coverage::new(self);
        self.select(index, &needs, Selection::Successor(id))
            .is_none()
            .then_some(self.workers[id].deadline)
    }

    pub(super) fn reconcile_extensions(&mut self, stop: bool, previous_base: usize) {
        let now = self.now;
        let work = self.policy.work_ms();
        let grace = if stop || self.policy.hold || self.pressure.metrics_missing {
            0
        } else {
            minutes(self.policy.rotation.extension_minutes())
        };
        let mut due = Vec::new();
        for (index, seat) in self.seats.iter().enumerate() {
            if let Some(id) = &seat.holder {
                let w = &self.workers[id];
                if w.extension.is_some() || (grace != 0 && w.deadline <= now) {
                    due.push((w.deadline, index, id.clone()));
                }
            }
        }
        if due.is_empty() {
            return;
        }
        due.sort_unstable();
        let mut needs = Coverage::new(self);
        // A paused seat is not a working replacement. Counting vacancies
        // here could retire the last healthy holder just as its peers fail.
        let mut shrink = self
            .workers
            .iter()
            .filter(|(id, w)| w.working() && !w.handoff_blocked && self.healthy_for_handoff(id, w))
            .count()
            .saturating_sub(self.calendar.target);
        let mut granted = false;
        for (_, index, id) in due {
            let w = &self.workers[&id];
            let cutoff = w.extension.map_or(w.deadline, |e| e.cutoff);
            let end = cutoff
                .min(w.start.saturating_add(work))
                .saturating_add(grace)
                .min(w.published.map_or(u64::MAX, |b| b.grace_end));
            let expired = w.extension.is_some() && now >= w.deadline;
            let refreshing = w.present && w.refreshing && w.extension.is_some();
            let redundant =
                shrink > 0 && !needs.protects(&id, w) && self.services_covered(&id, None);
            let retire = redundant
                || grace == 0
                || expired
                || now >= end
                || !(w.working() || refreshing)
                || !self.healthy_for_handoff(&id, w);
            if retire {
                if w.working() {
                    if !w.handoff_blocked && self.healthy_for_handoff(&id, w) {
                        shrink = shrink.saturating_sub(1);
                    }
                    needs.update(&id, w, false);
                }
                if w.deadline > now {
                    // A policy tightening takes effect now, never retroactively.
                    self.workers.get_mut(&id).unwrap().deadline = now;
                    self.seats[index].deadline = now;
                }
                continue;
            }

            if let Some(next) = self.select(index, &needs, Selection::Successor(&id)) {
                if w.working() {
                    needs.update(&id, w, false);
                }
                let extended = w.extension.is_some();
                self.unseat(index, false);
                self.seats[index] = Seat {
                    deadline: if extended { now } else { cutoff }.saturating_add(work),
                    rephase: extended || self.seats[index].rephase,
                    ..Seat::default()
                };
                if !extended && !self.calendar.emergency {
                    self.apply_seat_cadence(index);
                }
                self.install(index, next, &mut needs);
                continue;
            }

            let w = self.workers.get_mut(&id).unwrap();
            let prior_limit = w.published.map_or(previous_base, |b| b.limit);
            let limit = self.policy.base.min(prior_limit).min(
                w.extension
                    .map_or_else(|| w.regular(&self.policy), |e| e.limit),
            );
            let deadline = if w.extension.is_some() {
                w.deadline.min(end)
            } else {
                end
            };
            if w.extension.is_none_or(|e| limit != e.limit) || deadline != w.deadline {
                granted |= w.extension.is_none();
                w.extension = Some(Extension { cutoff, limit });
                w.extra = 0;
                w.deadline = deadline;
                self.seats[index].deadline = deadline;
                self.seats[index].prebooked = None;
                self.seats[index].rephase = true;
                self.dirty = true;
            }
        }
        if granted {
            self.spread_extensions(&needs);
        }
    }

    // A formerly busy batch may have lost every spare before it could
    // stagger its last handoff. Shorten ONE redundant grace period once,
    // leaving time to drain and rest before the final holder has to stop.
    fn spread_extensions(&mut self, needs: &Coverage) {
        let mut ends = self
            .workers
            .values()
            .filter(|w| w.working())
            .map(|w| w.deadline);
        let Some(first) = ends.next() else { return };
        let (first, last) = ends.fold((first, first), |(a, b), t| (a.min(t), b.max(t)));
        let rest = self.policy.rest_ms(&self.calendar);
        if last.saturating_sub(first) >= rest || last <= self.now.saturating_add(rest) {
            return;
        }
        let candidate = self
            .seats
            .iter()
            .enumerate()
            .filter_map(|(idx, s)| {
                let id = s.holder.as_ref()?;
                let w = &self.workers[id];
                (w.working()
                    && w.extension.is_some()
                    && !needs.protects(id, w)
                    && self.services_covered(id, None))
                .then_some((w.active, idx))
            })
            .min();
        if let Some((_, idx)) = candidate {
            let seat = &mut self.seats[idx];
            let w = self.workers.get_mut(seat.holder.as_ref().unwrap()).unwrap();
            let margin = (last - self.now - rest).div_ceil(2);
            w.deadline = w.deadline.min(last - rest - margin);
            seat.deadline = w.deadline;
        }
    }
}
