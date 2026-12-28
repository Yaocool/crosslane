//! Fair selection, reservations and coverage-preserving substitutions.
use super::*;

impl Rotation {
    /// Prebooking the next shift is intentionally a different operation from
    /// activating an emergency replacement. Only activation starts its clock.
    pub(super) fn select(
        &self,
        index: usize,
        needs: &Coverage,
        purpose: Selection<'_>,
    ) -> Option<String> {
        let seat = &self.seats[index];
        let prepared = seat.prebooked.as_deref();
        let soft = matches!(purpose, Selection::SoftSwap(_));
        let own_booking = matches!(
            purpose,
            Selection::Book | Selection::Handoff | Selection::Successor(_)
        );
        let p = &self.policy;
        let now = self.now;
        let taken = self
            .seats
            .iter()
            .enumerate()
            .filter_map(|(j, seat)| {
                if index == j && own_booking {
                    None
                } else {
                    seat.prebooked.as_deref()
                }
            })
            .collect::<BTreeSet<_>>();
        self.workers
            .iter()
            .filter(|(id, w)| {
                if !w.can_join()
                    || taken.contains(id.as_str())
                    || w.active != 0 && !matches!(purpose, Selection::Handoff)
                {
                    return false;
                }
                if self
                    .calendar
                    .guards
                    .get(&w.domain)
                    .is_some_and(|g| now < g.retry_at || g.probe.is_some() || soft)
                {
                    return false;
                }
                if let Selection::Successor(old_id) = purpose {
                    return self.can_take_over(old_id, id, w, needs);
                }
                if let Selection::Coverage(old_id) | Selection::SoftSwap(old_id) = purpose {
                    let old = &self.workers[old_id];
                    if !needs.preserves(old_id, old, id, w, soft) {
                        return false;
                    }
                    if soft
                        && (w.load.guarded(p)
                            || old.regular(p) > p.base
                            || w.models.iter().any(|m| {
                                self.faults.is_trial(id, m)
                                    || self.calendar.model_guard(&w.domain, m).is_some()
                            }))
                    {
                        return false;
                    }
                    if !soft
                        && (w.active >= p.base
                            || !needs.0.iter().any(|n| {
                                n.requested
                                    && n.working < n.wanted
                                    && n.matches(id, w)
                                    && !n.matches(old_id, old)
                                    && !self.faults.is_trial(id, &n.model)
                                    && self
                                        .calendar
                                        .model_guard(&w.domain, &n.model)
                                        .is_none_or(|g| g.retry_at <= now && g.probe.is_none())
                            }))
                    {
                        return false;
                    }
                }
                true
            })
            .min_by_key(|(id, w)| {
                let trials = w
                    .models
                    .iter()
                    .filter(|m| self.faults.is_trial(id, m))
                    .count();
                (
                    self.calendar.guards.contains_key(&w.domain)
                        || w.models
                            .iter()
                            .any(|m| self.calendar.model_guard(&w.domain, m).is_some()),
                    trials == w.models.len(),
                    // Old-path calls may still be finishing at activation.
                    // Prefer an identity with a real opening, then preserve
                    // model coverage and distribute work over idle members.
                    w.active >= p.base,
                    needs.rank(id, w),
                    w.active,
                    trials,
                    prepared != Some(id.as_str()),
                    w.usage(now),
                    random::<u64>(),
                )
            })
            .map(|(id, _)| id.clone())
    }

    pub(super) fn install(&mut self, index: usize, id: String, needs: &mut Coverage) {
        let p = &self.policy;
        let now = self.now;
        let seat = &mut self.seats[index];
        let w = self.workers.get_mut(&id).expect("selected worker");
        debug_assert!(w.can_join());
        if let Some(guard) = self.calendar.guards.get_mut(&w.domain) {
            guard.probe = Some(id.clone());
            for model in &w.models {
                self.faults.probation(&id, model);
            }
        }
        if !self.calendar.guards.is_empty() {
            for model in &w.models {
                let key = Calendar::model_domain(&w.domain, model);
                if let Some(guard) = self.calendar.guards.get_mut(&key) {
                    if guard.retry_at <= now && guard.probe.is_none() {
                        guard.probe = Some(id.clone());
                    }
                    self.faults.probation(&id, model);
                }
            }
        }
        w.start = now;
        w.extension = None;
        w.deadline = seat.deadline.min(now.saturating_add(p.work_ms()));
        w.phase = Phase::OnDuty;
        w.generation = w.generation.saturating_add(1);
        w.extra = if p.auto {
            p.adaptive.initial_limit.min(p.hard).saturating_sub(p.base)
        } else {
            0
        };
        w.paused_since = None;
        needs.update(&id, w, true);
        if !seat.relief || seat.prebooked.as_ref() == Some(&id) {
            seat.prebooked = None;
        }
        seat.holder = Some(id);
        seat.last_relief = seat.relief.then_some(now);
        seat.relief = false;
        self.demand.last_change_ms = Some(now);
        self.dirty = true;
    }

    pub(super) fn prebook(&mut self, coverage: &Coverage) {
        // Prepare upcoming handoffs first, so an ordinary gap cannot steal
        // the designated successor. At the deadline the same candidate is
        // revalidated by select(), even if it was already prebooked.
        let mut indices = (0..self.seats.len()).collect::<Vec<_>>();
        indices.sort_unstable_by_key(|&i| self.seats[i].deadline);
        let cut = self.seats.len().saturating_sub(self.calendar.target);
        let prep = minutes(self.policy.rotation.prepare_minutes);
        let mut upcoming = coverage.clone();
        for (position, index) in indices.into_iter().enumerate() {
            let s = &self.seats[index];
            if s.deadline.saturating_sub(self.now) > prep {
                break;
            }
            if let Some(id) = s.holder.as_ref().filter(|id| self.workers[*id].working()) {
                upcoming.update(id, &self.workers[id], false);
            }
            let new = if position < cut
                || s.holder
                    .as_ref()
                    .is_some_and(|id| self.workers[id].extension.is_some())
            {
                None
            } else if let Some(id) = s.holder.as_ref().filter(|id| {
                self.policy.rotation.extension_minutes() > 0 && self.workers[*id].working()
            }) {
                self.select(index, coverage, Selection::Successor(id))
            } else {
                self.select(index, &upcoming, Selection::Book)
            };
            if let Some(id) = &new {
                upcoming.update(id, &self.workers[id], true);
            }
            if new != s.prebooked {
                self.seats[index].prebooked = new;
                self.dirty = true;
            }
        }
    }

    pub(super) fn immediate_gap(&self) -> bool {
        if !self.calendar.pending {
            return false;
        }
        let Some(hint) = self.calendar.hints.back() else {
            return false;
        };
        let mut possible = false;
        for (id, w) in &self.workers {
            if !w.ready
                || !w.handles(&hint.model)
                || (!hint.ids.is_empty() && !hint.ids.contains(id))
            {
                continue;
            }
            if w.working() && self.view(id, &hint.model).ordinary > w.active {
                return false;
            }
            possible |= w.can_join();
        }
        possible
    }

    // A prebooking can bridge a loss for the entire pool or a single
    // authorized service. Revalidate the successor, including all guards,
    // before starting a new shift instead of a very short relief.
    fn early_successor(&self, index: usize, needs: &Coverage, empty: bool) -> Option<String> {
        let s = &self.seats[index];
        if !self.policy.adaptive_rotation()
            || !(s.relief
                || s.holder
                    .as_ref()
                    .is_some_and(|id| self.workers[id].catalog_lost))
        {
            return None;
        }
        self.select(index, needs, Selection::Book).filter(|id| {
            empty
                || needs
                    .0
                    .iter()
                    .any(|n| n.requested && n.working == 0 && n.matches(id, &self.workers[id]))
        })
    }

    pub(super) fn fill(&mut self, needs: &mut Coverage) -> bool {
        let now = self.now;
        let prepare = minutes(self.policy.rotation.prepare_minutes);
        let mut prepare_successor = false;
        let pause = seconds(self.policy.rotation.pause_recheck_seconds);
        let near = minutes(self.policy.rotation.near_handoff_minutes);
        let mut candidates: Vec<usize> = (0..self.seats.len())
            .filter(|&idx| {
                self.seats[idx].holder.as_ref().is_none_or(|id| {
                    let w = &self.workers[id];
                    w.extension.is_none()
                        && w.paused_since.is_some_and(|t| {
                            now.saturating_sub(t) >= pause
                                || (w.catalog_lost && self.policy.adaptive_rotation())
                        })
                })
            })
            .collect();
        // Existing delivery commitments precede incidental gaps.
        candidates.sort_by_key(|&idx| {
            let s = &self.seats[idx];
            // When shrinking, the earliest cutoffs will disappear. Spend
            // replacements on the surviving positions first.
            let order = if self.seats.len() > self.calendar.target {
                u64::MAX - s.deadline
            } else {
                s.deadline
            };
            (s.prebooked.is_none(), s.relief, order)
        });
        for i in candidates {
            let s = &self.seats[i];
            if s.deadline <= now {
                continue;
            }
            if self.seats.len() > self.calendar.target
                && self.workers.values().filter(|w| w.working()).count() >= self.calendar.target
            {
                break;
            }
            let substitute = s.holder.is_some() || s.relief;
            if substitute && s.deadline.saturating_sub(now) <= near {
                let available = self.ordinary();
                if let Some(id) = self.early_successor(i, needs, available == 0) {
                    self.unseat(i, true);
                    self.seats[i] = Seat {
                        deadline: now.saturating_add(self.policy.work_ms()),
                        relief: true,
                        rephase: true,
                        ..Seat::default()
                    };
                    self.install(i, id, needs);
                    continue;
                }
                let wanted = self
                    .demand
                    .measured
                    .max(self.policy.baseline)
                    .max(self.committed().saturating_add(self.pressure.waiting));
                let needed = self.immediate_gap()
                    || needs
                        .0
                        .iter()
                        .any(|need| need.requested && need.working == 0);
                if (!needed && available >= wanted)
                    || self.projection(0, Some(i)).first_gap_ms.is_some()
                {
                    continue;
                }
            }
            let purpose = if substitute {
                Selection::Relief
            } else {
                Selection::Handoff
            };
            let Some(id) = self.select(i, needs, purpose) else {
                continue;
            };
            if s.holder.is_some() {
                self.unseat(i, true);
            }
            self.install(i, id, needs);
            let occupied = &self.seats[i];
            prepare_successor |=
                occupied.prebooked.is_none() && occupied.deadline.saturating_sub(now) <= prepare;
        }
        prepare_successor
    }

    pub(super) fn rebalance(&mut self, needs: &mut Coverage) {
        let now = self.now;
        let p = &self.policy;
        if self.calendar.forecast.first_gap_ms.is_some()
            || self.seats.len() != self.calendar.target
            || self.seats.iter().any(|s| s.holder.is_none())
        {
            return;
        }
        // A model-specific loss may leave a full roster able to serve only
        // sibling models. Filling that proven gap is a necessary replacement,
        // not an optional heat-management swap or a limit increase.
        let urgent = needs.0.iter().any(|n| {
            n.requested
                && n.supply > 0
                && (n.working == 0
                    || n.working < n.wanted
                        && self.faults.loss_for(&n.model)
                        && self
                            .calendar
                            .hints
                            .back()
                            .is_some_and(|h| h.model == n.model && h.ids == n.allowed)
                        && self.immediate_gap())
        });
        if self
            .calendar
            .last_swap
            .is_none_or(|t| now.saturating_sub(t) >= p.rotation_ms())
        {
            self.calendar.swaps = 0;
        }
        if !urgent
            && (p.hold
                || self.pressure.metrics_missing
                || self.pressure.shared_busy
                || self.faults.any_continuous(now)
                || self.calendar.swaps >= p.load.max_swaps_per_batch
                || p.load.mode != SustainedLoadMode::Soft
                || self.calendar.forecast.min_spare <= p.reserve(self.calendar.inventory)
                || now < self.calendar.frozen_until)
        {
            return;
        }
        let mut options = self
            .seats
            .iter()
            .enumerate()
            .filter_map(|(idx, s)| {
                let id = s.holder.as_ref()?;
                let w = &self.workers[id];
                let near =
                    w.deadline.saturating_sub(now) <= minutes(p.rotation.near_handoff_minutes);
                if !w.working() || w.extension.is_some() || near || (!urgent && !w.load.hot) {
                    return None;
                }
                Some((idx, id, w))
            })
            .collect::<Vec<_>>();
        options
            .sort_by_key(|(_, _, w)| (urgent && w.active > 0, !w.load.hot, w.active, w.deadline));
        let replacement = options.into_iter().find_map(|(i, id, _)| {
            let purpose = if urgent {
                Selection::Coverage(id)
            } else {
                Selection::SoftSwap(id)
            };
            let new_id = self.select(i, needs, purpose)?;
            let after = self.projection(0, Some(i));
            if after.first_gap_ms.is_some()
                || !urgent
                    && (after.min_spare < p.reserve(self.calendar.inventory)
                        || !self.keeps_successors(needs, id, &new_id))
            {
                return None;
            }
            Some((i, id.clone(), new_id))
        });
        let Some((i, old, new)) = replacement else {
            return;
        };
        needs.update(&old, &self.workers[&old], false);
        self.unseat(i, true);
        self.install(i, new, needs);
        self.calendar.swaps += 1;
        self.calendar.last_swap = Some(now);
    }

    pub(super) fn mark_coverage(&mut self, needs: &Coverage) {
        self.calendar.missing_models = needs
            .0
            .iter()
            .filter(|n| n.working == 0 || n.supply < self.policy.groups())
            .map(|n| n.model.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        for (id, w) in &mut self.workers {
            w.unique.clear();
            if w.working() {
                for n in &needs.0 {
                    if n.working == 1 && n.matches(id, w) {
                        w.unique.insert(n.model.clone());
                    }
                }
            }
        }
    }
}
