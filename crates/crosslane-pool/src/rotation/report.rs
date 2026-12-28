//! Wakeups and immutable scheduler diagnostics.
use super::*;

impl Rotation {
    pub(super) fn schedule_wake(&mut self) {
        let now = self.now;
        let mut next = self.demand.next;
        let mut schedule = |t: u64| {
            if t > now {
                next = next.min(t);
            }
        };
        let p = &self.policy;
        for w in self.workers.values() {
            schedule(w.load.next);
            if let Some(loan) = w.loan.filter(|l| l.sent && !l.reviewed) {
                schedule(loan.since.saturating_add(seconds(p.burst.max_busy_seconds)));
            }
            match w.phase {
                Phase::OnDuty => {
                    schedule(w.deadline);
                    schedule(
                        w.deadline
                            .saturating_sub(minutes(p.rotation.prepare_minutes)),
                    );
                    if let Some(t) = w.paused_since {
                        schedule(t.saturating_add(seconds(p.rotation.pause_recheck_seconds)));
                    }
                }
                Phase::Resting => schedule(w.rest_until),
                _ => {}
            }
        }
        if let Some(t) = self.calendar.next(now) {
            schedule(t);
        }
        if let Some(t) = self.faults.next(now) {
            schedule(t);
        }
        self.next_wake = (next > now).then_some(next);
    }

    pub fn next_wake_ms(&self) -> Option<u64> {
        self.next_wake
    }

    pub fn report(&self) -> Report {
        self.report_with_traffic(self.demand.traffic)
    }

    /// Operator snapshots must include just-committed sends even if the
    /// regular sampler has not run, and expire old sends while idle.
    pub(crate) fn report_at(&self, now: u64) -> Report {
        self.report_with_traffic(self.demand.traffic_at(now.max(self.now)))
    }

    fn report_with_traffic(&self, traffic: load::Traffic) -> Report {
        let p = &self.policy;
        let c = &self.calendar;
        let pressure = self.demand.measured.max(p.baseline);
        // Activation and live capacity warnings must count the same
        // committed prewarm floor as the staffing calculation.
        let required = p.required(pressure).max(p.prewarm);
        let incidents = self.faults.report(self.now);
        let mut result = Report {
            inventory: c.inventory,
            strict_ceiling: p.ceiling(c.inventory),
            emergency: c.emergency,
            inventory_recovering: c.recovery_since.is_some(),
            effective_rest_minutes: p.rest_ms(c) / MINUTE,
            reserve: if c.emergency {
                0
            } else {
                p.reserve(c.inventory)
            },
            groups: p.groups(),
            ceiling: c.ceiling,
            target: c.target,
            requested: c.requested,
            first_gap: c.forecast.gap,
            first_gap_ms: c.forecast.first_gap_ms,
            next_wake_ms: self.next_wake,
            pressure,
            required,
            hard_limit: p.hard,
            borrowed: self.surge.borrowed,
            waiting: self.pressure.waiting,
            forecast_reserve: c.forecast.min_spare,
            prebooked: self.seats.iter().filter(|s| s.prebooked.is_some()).count(),
            handoff_transition_pending: self.seats.iter().filter(|s| s.rephase).count(),
            triggered_overloads: incidents.iter().filter(|s| s.overload).count(),
            incidents,
            peak_100ms: self.demand.peak_100ms,
            peak_500ms: self.demand.peak_500ms,
            fast_peak: self.demand.fast,
            slow_p95: self.demand.slow,
            attempts_5s: traffic.attempts_5s,
            attempts_60s: traffic.attempts_60s,
            roots_5s: traffic.roots_5s,
            roots_60s: traffic.roots_60s,
            traffic_truncated: traffic.truncated,
            occupancy_window_seconds: p.adaptive.duration_window_seconds,
            occupancy_truncated: self.demand.occupancy_truncated,
            occupancy_samples: self.demand.occupancy_samples,
            occupancy_mean_ms: self.demand.occupancy_mean_ms,
            occupancy_p95_ms: self.demand.occupancy_p95_ms,
            refused_recently: self.demand.refused(self.now, p),
            missing_models: c.missing_models.clone(),
            next_shortage: c.forecast.first_gap_ms,
            ..Report::default()
        };
        let mut proven = 0usize;
        let mut last_available = None;
        for (id, w) in &self.workers {
            if w.protected() {
                result.active = result.active.saturating_add(w.active);
                result.sent = result.sent.saturating_add(w.sent);
            }
            if w.loan.is_some_and(|l| {
                l.sent && self.now.saturating_sub(l.since) >= seconds(p.burst.max_busy_seconds)
            }) {
                result.overdue_bursts += 1;
            }
            match w.phase {
                Phase::Standby if w.ready => result.standby += 1,
                Phase::Standby => {}
                Phase::Resting => result.resting += 1,
                Phase::Draining => {
                    result.draining += 1;
                    if self.now.saturating_sub(w.drain_since)
                        > minutes(p.rotation.drain_budget_minutes)
                    {
                        result.over_budget_drains += 1;
                    }
                }
                Phase::OnDuty => {
                    result.on_duty += 1;
                    if w.extension.is_some() {
                        result.extended += 1;
                        result.earliest_extension_end_ms = Some(
                            result
                                .earliest_extension_end_ms
                                .map_or(w.deadline, |t| t.min(w.deadline)),
                        );
                    }
                    *result.batches.entry(w.deadline).or_default() += 1;
                    if w.ready {
                        let mut stable = 0;
                        let mut ordinary = 0;
                        let mut burst = false;
                        for model in &w.models {
                            let v = self.view(id, model);
                            stable = stable.max(v.stable);
                            ordinary = ordinary.max(v.ordinary);
                            burst |= v.burst;
                        }
                        if ordinary > 0 {
                            result.available += 1;
                            last_available = Some(id);
                        }
                        result.ordinary = result.ordinary.saturating_add(ordinary);
                        result.burst += usize::from(burst);
                        proven = proven.saturating_add(stable);
                    }
                }
            }
        }
        if result.available == 1 && p.rotation.extension_minutes() > 0 && !p.hold && !self.retiring
        {
            result.last_holder_at_risk_ms = last_available.and_then(|id| self.last_holder_risk(id));
        }
        result.burst = result.burst.min(self.surge.remaining);
        result.covered = result.available >= c.target
            && c.target > 0
            && result.extended == 0
            && c.forecast.first_gap_ms.is_none()
            && if p.size_mode == SizeMode::Auto {
                proven >= required
            } else {
                c.target == c.requested
            };
        result
    }
}
