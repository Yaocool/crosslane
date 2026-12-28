//! One recovery budget per actual source model, shared by all callers.
use super::*;

impl ModelState {
    pub(super) fn required_successes(&self, p: &Policy) -> usize {
        let r = &p.recovery;
        ((self.allowance as f64 * r.step_success_ratio).ceil() as usize)
            .max(r.min_success_per_step)
            .max(1)
    }

    fn should_increase(&self, now: u64, p: &Policy) -> bool {
        self.step_since
            .is_some_and(|at| now.saturating_sub(at) >= seconds(p.recovery.min_step_seconds))
            && self.successes.len() >= self.required_successes(p)
            && self
                .trials
                .values()
                .all(|t| t.inflight == 0 || t.verified > 0)
    }

    pub(super) fn allocate(
        &mut self,
        now: u64,
        p: &Policy,
        workers: &BTreeMap<String, Worker>,
        model: &str,
        calendar: &Calendar,
        allow_growth: bool,
    ) -> bool {
        let preferred = calendar.preferred(model);
        let mut changed = false;
        let mut candidates = Vec::new();
        self.next_critical = None;
        let mut in_use = 0usize;
        let mut awaiting_evidence = false;
        for (id, t) in &mut self.trials {
            let offered = t.budget > 0;
            t.budget = t.inflight;
            in_use = in_use.saturating_add(t.inflight);
            let Some(w) = workers.get(id).filter(|w| w.working() && w.handles(model)) else {
                continue;
            };
            if now < t.blocked_until {
                self.next_critical =
                    Some(t.blocked_until.min(self.next_critical.unwrap_or(u64::MAX)));
                continue;
            }
            if calendar.held_for_probe(&w.domain, model, id) {
                continue;
            }
            awaiting_evidence |= offered && t.verified == 0;
            let penalty = self
                .penalty
                .get(id)
                .copied()
                .unwrap_or_default()
                .min(w.extra);
            candidates.push((id.clone(), w.regular(p).saturating_sub(penalty)));
        }
        if candidates.is_empty() {
            if self.allowance != 0 {
                self.allowance = 0;
                self.reset_step();
                changed = true;
            }
            return changed;
        }

        // order is deterministic between reconciliations; an uncommitted
        // verification opportunity can follow a real, narrower service scope.
        candidates.sort_by_key(|(id, _)| {
            let t = &self.trials[id];
            (
                preferred.is_some_and(|ids| !ids.contains(id)),
                t.verified == 0,
                workers[id].active,
            )
        });
        let reset = seconds(p.recovery.recovery_reset_seconds);
        let complete = candidates.iter().all(|(id, slots)| {
            let t = &self.trials[id];
            t.verified >= *slots
                && t.verified_since
                    .is_some_and(|at| now.saturating_sub(at) >= reset)
        });
        let quiet = self
            .last_activity
            .is_some_and(|at| now.saturating_sub(at) >= reset);
        let all_committed = self.trials.values().all(|t| t.inflight == t.sent);
        if (complete && all_committed) || (quiet && in_use == 0) {
            // Retire completed trials before granting any slots. Quiet
            // periods revoke unused grants, they never prove new capacity.
            candidates.retain(|(id, slots)| {
                if self.trials[id].verified >= *slots {
                    self.trials.remove(id);
                    false
                } else {
                    true
                }
            });
            self.last_activity = None;
            self.allowance = candidates
                .iter()
                .map(|(id, _)| self.trials[id].verified)
                .fold(0, usize::saturating_add);
            self.reset_step();
            changed = true;
            if candidates.is_empty() {
                return changed;
            }
        }
        let ceiling = candidates
            .iter()
            .map(|(_, limit)| *limit)
            .fold(0, usize::saturating_add);
        if self.allowance == 0 {
            self.allowance = p.recovery.first_slots.min(ceiling);
            changed = true;
        } else if self.allowance > ceiling {
            self.allowance = ceiling;
            self.reset_step();
            changed = true;
        } else if allow_growth
            && !awaiting_evidence
            && self.allowance < ceiling
            && self.should_increase(now, p)
        {
            self.allowance = self
                .allowance
                .saturating_add(self.allowance.min(p.recovery.max_step))
                .min(ceiling);
            self.reset_step();
            changed = true;
        }

        let mut left = self.allowance.saturating_sub(in_use);
        // An uncommitted slot can follow the requesting service. A busy
        // slot can never be reassigned, even across overlapping scopes.
        for local in [true, false] {
            let tier = candidates
                .iter()
                .filter(|(id, _)| preferred.is_none_or(|ids| ids.contains(id)) == local);
            // Spend each allowance exactly once. Honor verified slots
            // first, then spread admissions before adding extra lanes.
            for (id, limit) in tier.clone() {
                let t = self.trials.get_mut(id).expect("listed trial");
                let grant = t.verified.min(*limit).saturating_sub(t.inflight).min(left);
                t.budget += grant;
                left -= grant;
            }
            for new_identity in [true, false] {
                for (id, limit) in tier.clone() {
                    if left == 0 {
                        break;
                    }
                    let t = self.trials.get_mut(id).expect("listed trial");
                    if (t.verified == 0) != new_identity {
                        continue;
                    }
                    let limit = if new_identity { 1 } else { *limit };
                    let grant = limit.saturating_sub(t.budget).min(left);
                    t.budget += grant;
                    left -= grant;
                }
            }
        }
        changed
    }
}
