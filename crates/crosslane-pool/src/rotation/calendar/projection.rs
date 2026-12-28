//! Time-ordered handoff simulation and sustainable per-scope capacity.
use super::*;

#[test]
fn paused_departure_consumes_shrink_before_early_retirement() {
    let mut r = Rotation::default();
    r.calendar.target = 1;
    for (id, ready, deadline) in [("paused", false, SECOND), ("live", true, 2 * SECOND)] {
        r.workers.insert(
            id.into(),
            Worker {
                phase: Phase::OnDuty,
                ready,
                deadline,
                ..Worker::default()
            },
        );
        r.seats.push(Seat {
            holder: Some(id.into()),
            deadline,
            ..Seat::default()
        });
    }
    let projection = r.forecast(1);
    assert_eq!(projection.first_gap_ms, Some(2 * SECOND));
    assert_eq!(projection.gap, 1);
}

impl Rotation {
    /// Forecast in time order, not by treating every inactive identity as
    /// ready now. A known rest can enter the calendar at its actual deadline.
    /// A currently draining call has no confirmed end and is unavailable.
    pub(super) fn forecast(&self, retire_early: usize) -> Forecast {
        self.projection(retire_early, None)
    }

    pub(super) fn projection(&self, retire_early: usize, replacement: Option<usize>) -> Forecast {
        let p = &self.policy;
        let now = self.now;
        let prep = minutes(p.rotation.prepare_minutes);
        let mut returns = BTreeMap::<u64, usize>::new();
        let mut ready = 0usize;
        let mut due = BTreeMap::<u64, (usize, usize)>::new();
        for w in self.workers.values().filter(|w| w.ready) {
            match w.phase {
                Phase::Standby => ready += 1,
                Phase::Resting => {
                    *returns
                        .entry(w.rest_until.saturating_add(prep))
                        .or_default() += 1
                }
                Phase::Draining | Phase::OnDuty => {}
            }
        }
        let target = self.calendar.target;
        let mut vacancies = 0usize;
        for (index, seat) in self.seats.iter().enumerate() {
            let entry = due.entry(seat.deadline).or_default();
            entry.0 += 1;
            if Some(index) == replacement {
                vacancies += 1;
                entry.1 += 1;
                if let Some(w) = seat.holder.as_ref().and_then(|id| self.workers.get(id)) {
                    if w.ready && w.sent == 0 {
                        *returns
                            .entry(now.saturating_add(p.return_delay(&self.calendar)))
                            .or_default() += 1;
                    }
                }
            } else if let Some(id) = &seat.holder {
                if self.workers[id].ready {
                    entry.1 += 1;
                }
            } else if !seat.relief
                || seat.deadline.saturating_sub(now) > minutes(p.rotation.near_handoff_minutes)
            {
                vacancies += 1;
                entry.1 += 1;
            }
        }
        let mut result = Forecast {
            min_spare: ready.saturating_sub(vacancies),
            ..Forecast::default()
        };
        if ready < vacancies {
            result.first_gap_ms = Some(now);
            result.gap = vacancies - ready;
        }
        ready = ready.saturating_sub(vacancies);
        let mut shrink = self.seats.len().saturating_sub(target);
        let mut advance = retire_early.min(shrink);
        let delay = p.return_delay(&self.calendar);
        let work = p.work_ms();
        let horizon = now
            .saturating_add(work.saturating_mul(p.groups() as u64))
            .max(
                returns
                    .last_key_value()
                    .map_or(0, |(&t, _)| t.saturating_add(work)),
            );
        // A very long pre-existing cooldown can extend beyond the configured
        // horizon. Bound work even for adversarial settings and keep the
        // unreconciled future explicitly uncertain.
        let budget = self
            .seats
            .len()
            .saturating_mul(p.groups().saturating_add(4))
            .max(16);
        for _ in 0..budget {
            let Some((at, (mut leaving, mut expected))) = due.pop_first() else {
                break;
            };
            if at > horizon {
                break;
            }
            // Earlier batches may already have consumed shrink by retiring
            // paused holders, without consuming any of the advance budget.
            let moved = advance.min(shrink).min(leaving).min(expected);
            advance -= moved;
            if moved > 0 {
                *returns.entry(now.saturating_add(delay)).or_default() += moved;
                expected -= moved;
                leaving -= moved;
                shrink -= moved;
            }
            let cut = shrink.min(leaving);
            shrink -= cut;
            let needed = leaving - cut;
            while returns.first_key_value().is_some_and(|(&t, _)| t <= at) {
                ready += returns.pop_first().expect("ready identity").1;
            }
            if ready < needed && result.first_gap_ms.is_none() {
                result.first_gap_ms = Some(at);
                result.gap = needed - ready;
                result.retire_at = (self.seats.len() > target).then_some(at.saturating_sub(delay));
            }
            let admitted = needed.min(ready);
            ready -= admitted;
            result.min_spare = result.min_spare.min(ready);
            if expected != 0 {
                *returns.entry(at.saturating_add(delay)).or_default() += expected;
            }
            if needed != 0 {
                let future = due.entry(at.saturating_add(work)).or_default();
                future.0 += needed;
                future.1 += admitted;
            }
        }
        result
    }

    pub(super) fn early_retirement(&mut self, needs: &mut Coverage) {
        let estimate = &self.calendar.forecast;
        if estimate.gap == 0
            || estimate.retire_at.is_none_or(|when| when > self.now)
            || self.pressure.waiting > 0
            || self.pressure.metrics_missing
        {
            return;
        }
        let max = estimate
            .gap
            .min(self.seats.len().saturating_sub(self.calendar.target));
        if max == 0 {
            return;
        }
        let after = self.forecast(max);
        if after.first_gap_ms.is_some_and(|at| {
            at < estimate.first_gap_ms.unwrap_or(0)
                || Some(at) == estimate.first_gap_ms && after.gap >= estimate.gap
        }) {
            return;
        }
        let mut spare = self
            .ordinary()
            .saturating_sub(self.demand.measured.max(self.policy.baseline));
        for _ in 0..max {
            let Some((index, id)) = self
                .seats
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.holder.as_ref().map(|id| (i, id)))
                .filter(|(_, id)| {
                    let w = &self.workers[*id];
                    w.working()
                        && w.active == 0
                        && w.extension.is_none()
                        && self.services_covered(id, None)
                        && !needs.protects(id, w)
                        && spare >= w.regular(&self.policy)
                })
                .min_by_key(|(_, id)| self.workers[*id].deadline)
            else {
                break;
            };
            let w = &self.workers[id];
            spare -= w.regular(&self.policy);
            needs.update(id, w, false);
            self.unseat(index, false);
            self.seats.swap_remove(index);
        }
    }
}

impl Rotation {
    /// Upper bound for closing a failover incident on this exact model and
    /// authorized identity set. The caller must still subtract incompatible
    /// work and match shared slots across services. This never gates ordinary
    /// dispatch. A currently healthy singleton can finish its own shift even
    /// when we cannot promise uninterrupted coverage.
    pub fn sustainable_capacity(&self, model: &str, allowed: &[String]) -> usize {
        if self.retiring
            || self.pressure.metrics_missing
            || self.calendar.target == 0
            || model.is_empty()
            || allowed.is_empty()
        {
            return 0;
        }
        let ids = allowed.iter().map(String::as_str).collect::<BTreeSet<_>>();
        self.renewable_for(model, ids.into_iter(), None)
    }

    // A heat swap leaves the current seat, model coverage and deadline
    // intact. Its verified standby is no longer available for a later
    // shift. Only a known, fully rested outgoing identity can replace it.
    pub(super) fn keeps_successors(&self, needs: &Coverage, from: &str, to: &str) -> bool {
        let old = &self.workers[from];
        needs.0.iter().filter(|n| n.matches(from, old)).all(|n| {
            let scope = self
                .workers
                .keys()
                .filter(|id| n.allowed.is_empty() || n.allowed.contains(*id))
                .map(String::as_str);
            let before = self.renewable_for(&n.model, scope.clone(), None);
            before == 0 || self.renewable_for(&n.model, scope, Some((to, old))) >= before
        })
    }

    fn renewable_for<'a>(
        &self,
        model: &str,
        scope: impl Iterator<Item = &'a str>,
        swap: Option<(&str, &Worker)>,
    ) -> usize {
        let p = &self.policy;
        let now = self.now;
        let prepare = minutes(p.rotation.prepare_minutes);
        let mut current = BTreeMap::new();
        let mut future = BTreeMap::new();
        let mut stock = 0usize;
        let mut serving = 0usize;
        let mut spare = BTreeMap::<u64, usize>::new();
        let mut promised = BTreeSet::new();
        for seat in &self.seats {
            if let Some(next) = seat.prebooked.as_deref() {
                promised.insert(next);
            }
        }
        for id in scope {
            let Some(w) = self.workers.get(id).filter(|w| w.ready) else {
                continue;
            };
            let actual = w.actual_model(model);
            if !w.handles(actual) {
                continue;
            }
            if w.working() {
                let stable = self.view(id, actual).stable;
                if stable > 0 {
                    current.insert(id, stable);
                    serving = serving.saturating_add(stable);
                    stock += 1;
                }
                continue;
            }
            if w.handoff_blocked
                || w.handoff_trials.iter().any(|m| m == actual)
                || self.faults.is_trial(id, actual)
                || self.calendar.guards.contains_key(&w.domain)
                || self.calendar.model_guard(&w.domain, actual).is_some()
            {
                continue;
            }
            // Keep normal drains in inventory, but do not invent a time at
            // which an open stream is certain to have completed.
            stock += 1;
            let at = match w.phase {
                Phase::Standby if w.active == 0 => {
                    if let Some((_, old)) = swap.filter(|(to, _)| *to == id) {
                        if old.sent != 0 || old.on_wire {
                            continue;
                        }
                        now.saturating_add(p.rest_ms(&self.calendar))
                            .saturating_add(prepare)
                    } else {
                        now
                    }
                }
                Phase::Resting => w.rest_until.saturating_add(prepare),
                _ => continue,
            };
            if promised.contains(id) {
                future.insert(id, at);
            } else {
                *spare.entry(at).or_default() += 1;
            }
        }
        let renewable = p.ceiling(stock).min(self.calendar.target);
        if serving == 0 || renewable == 0 {
            return 0;
        }
        // Same-deadline departures and activations are a single transaction.
        // Sorting by deadline also matches the roster's planned shrink order.
        let mut seats: Vec<_> = self.seats.iter().collect();
        seats.sort_by_key(|s| s.deadline);
        let cut = seats.len().saturating_sub(self.calendar.target);
        let mut minimum = serving.min(renewable.saturating_mul(p.base));
        let mut unassigned = 0usize;
        let mut at = 0;
        for (n, seat) in seats.iter().enumerate() {
            if at != seat.deadline {
                minimum = minimum.min(serving);
                at = seat.deadline;
                while spare.first_key_value().is_some_and(|(&t, _)| t <= at) {
                    unassigned += spare.pop_first().expect("available spare").1;
                }
            }
            let outgoing = seat
                .holder
                .as_deref()
                .and_then(|id| current.get(id))
                .copied()
                .unwrap_or(0);
            serving = serving.saturating_sub(outgoing);
            if n < cut {
                continue;
            }
            let replacement = if let Some(id) = seat.prebooked.as_deref() {
                future.remove(id).is_some_and(|ready| ready <= at)
            } else if outgoing > 0 && at.saturating_sub(now) > prepare && unassigned > 0 {
                // Outside the preparation window a verified unreserved
                // standby is sufficient. Inside, only a confirmed booking is.
                unassigned -= 1;
                true
            } else {
                false
            };
            if replacement {
                serving = serving.saturating_add(p.base);
            }
        }
        minimum.min(serving)
    }
}
