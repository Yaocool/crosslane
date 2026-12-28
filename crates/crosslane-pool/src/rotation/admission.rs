//! Model-scoped admission and final validation of single-use reservations.
use super::*;

impl Rotation {
    pub fn has_loss(&self, model: &str, allowed: &[String]) -> bool {
        self.faults
            .scoped_loss(self.faults.canonical(model), allowed)
    }

    pub fn last_loss_ms(&self, model: &str) -> Option<u64> {
        self.faults.last_loss_ms(self.faults.canonical(model))
    }

    pub fn prebooked(&self, id: &str) -> bool {
        self.seats
            .iter()
            .any(|seat| seat.prebooked.as_deref() == Some(id))
    }

    pub fn blocked(&self, id: &str) -> bool {
        self.workers
            .get(id)
            .is_some_and(|w| w.phase != Phase::Standby)
    }

    pub fn has_obligations(&self) -> bool {
        self.workers.values().any(|w| w.phase != Phase::Standby)
    }

    pub fn view(&self, id: &str, model: &str) -> MemberView {
        let model = self.faults.canonical(model);
        let Some(w) = self.workers.get(id) else {
            return MemberView {
                reason: "not_in_rotation",
                loss: self.faults.loss_for(model),
                frozen: self.faults.paused(self.now, model),
                continuous: self.faults.continuous(self.now, model),
                ..MemberView::default()
            };
        };
        let model = w.actual_model(model);
        let now = self.now;
        let p = &self.policy;
        let gate = self.faults.gate(now, id, model, w, p);
        let next = match w.phase {
            Phase::OnDuty => w.deadline,
            Phase::Resting => w.rest_until,
            Phase::Standby | Phase::Draining => self.next_wake.unwrap_or(0),
        };
        let reason = if !w.present {
            "removed"
        } else if w.phase != Phase::OnDuty {
            w.phase.as_str()
        } else if now >= w.deadline {
            "shift_expired"
        } else if !w.ready {
            "paused"
        } else if !w.handles(model) {
            "model_unavailable"
        } else if gate.step.is_some()
            && (gate.ordinary == 0 || self.calendar.held_for_probe(&w.domain, model, id))
        {
            "awaiting_verification"
        } else {
            "available"
        };
        let open = reason == "available";
        let frozen = gate.frozen || self.pressure.shared_busy || self.pressure.metrics_missing;
        let may_borrow = open
            && !frozen
            && !self.retiring
            && gate.step.is_none()
            && self.surge.can_grant(now, w, p);
        MemberView {
            phase: w.phase,
            deadline_ms: w.deadline,
            original_deadline_ms: w.extension.map(|e| e.cutoff),
            rest_until_ms: w.rest_until,
            next_check_ms: if gate.next > now {
                gate.next.min(next)
            } else {
                next
            },
            generation: w.generation,
            ordinary: if open { gate.ordinary } else { 0 },
            after_cooldown: if reason == "paused"
                && !model.is_empty()
                && w.handles(model)
                && !self.calendar.held_for_probe(&w.domain, model, id)
            {
                self.faults.after_cooldown(id, model, w, p)
            } else {
                0
            },
            // Grace can serve now, but it cannot prove that the capacity
            // needed to end a diversion will survive the next handoff.
            stable: if open && w.extension.is_none() {
                gate.stable
            } else {
                0
            },
            active: w.active,
            sent: w.sent,
            burst: may_borrow && !w.load.guarded(p),
            burst_last_resort: may_borrow && w.load.guarded(p),
            hot: w.load.hot && p.load.mode == SustainedLoadMode::Soft,
            watch: w.load.watch && p.load.mode == SustainedLoadMode::Soft,
            loss: gate.loss,
            frozen,
            continuous: self.faults.continuous(now, model),
            trial: gate.step.is_some(),
            excess_ms: w.load.excess_ms,
            rarity: w
                .unique
                .len()
                .saturating_sub(usize::from(w.unique.contains(model))),
            reason,
            short_mean: w.load.mean,
            full_ratio: w.load.full,
            full_ms: w.load.full_ms,
            over_target_ms: w.load.over_ms,
            starts: w.load.recent_starts(),
        }
    }

    /// Reserve under the same pool lock that picked this identity. A burst
    /// must be explicitly requested and is never inferred from a full slot.
    pub fn reserve(&mut self, now_ms: u64, id: &str, model: &str, burst: bool) -> Option<Permit> {
        self.now = self.now.max(now_ms);
        let view = self.view(id, model);
        if view.ordinary == 0
            || if burst {
                !(view.burst || view.burst_last_resort)
            } else {
                view.active >= view.ordinary
            }
        {
            return None;
        }
        let w = self.workers.get_mut(id)?;
        let actual = w.actual_model(model).to_owned();
        let gate = self.faults.gate(self.now, id, &actual, w, &self.policy);
        self.nonce = self.nonce.checked_add(1)?;
        let nonce = self.nonce;
        let hold = Reservation {
            id: id.into(),
            model: actual,
            generation: w.generation,
            model_epoch: gate.epoch,
            trial_step: gate.step,
            started: None,
            lane: 0,
        };
        w.held += 1;
        w.active += 1;
        if burst {
            w.loan = Some(Loan {
                nonce,
                since: self.now,
                base: self.policy.target,
                sent: false,
                reviewed: false,
            });
            self.surge.open(self.now);
        }
        self.faults.reserved(&hold);
        self.reservations.insert(nonce, hold);
        self.surge.update(
            self.now,
            &mut self.workers,
            &self.policy,
            self.pressure.waiting,
        );
        Some(Permit { nonce, root: None })
    }

    pub fn set_root(&self, permit: &mut Permit, root: u64) {
        permit.root = Some(root);
    }

    /// A loan may have become ordinary since reservation. Inspect the
    /// current identity assignment rather than its original admission.
    pub(crate) fn is_borrowed(&self, permit: &Permit) -> bool {
        self.reservations
            .get(&permit.nonce)
            .and_then(|hold| self.workers.get(&hold.id))
            .and_then(|w| w.loan)
            .is_some_and(|loan| loan.nonce == permit.nonce)
    }

    pub fn valid(&self, now_ms: u64, permit: &Permit) -> bool {
        self.check_reservation(now_ms, permit, false)
    }

    /// The transport already owns this stream. Its acquisition may have
    /// consumed the final free connection in the most recent snapshot.
    pub fn valid_with_stream(&self, now_ms: u64, permit: &Permit) -> bool {
        self.check_reservation(now_ms, permit, true)
    }

    fn check_reservation(&self, now_ms: u64, permit: &Permit, owns_stream: bool) -> bool {
        let Some(hold) = self.reservations.get(&permit.nonce) else {
            return false;
        };
        let Some(w) = self.workers.get(&hold.id) else {
            return false;
        };
        let now = self.now.max(now_ms);
        if hold.started.is_some()
            || !w.working()
            || !w.handles(&hold.model)
            || now >= w.deadline
            || w.generation != hold.generation
            || w.active > self.policy.hard
        {
            return false;
        }
        let gate = self
            .faults
            .gate(now, &hold.id, &hold.model, w, &self.policy);
        if gate.epoch != hold.model_epoch
            || gate.step != hold.trial_step
            || gate.step.is_some()
                && self
                    .calendar
                    .held_for_probe(&w.domain, &hold.model, &hold.id)
        {
            return false;
        }
        if w.active <= gate.ordinary {
            return true;
        }
        if w.extension.is_some() {
            return false;
        }
        // A release can move an unsent third reservation into an ordinary
        // lane. Only the *current* loan needs burst authorization, even if
        // an earlier reservation was itself originally a loan.
        let Some(loan) = w.loan else {
            return false;
        };
        let p = &self.policy;
        w.active == gate.ordinary.saturating_add(1)
            && gate.ordinary != 0
            && (loan.nonce != permit.nonce
                || (p.auto
                    && p.burst.enabled
                    && !gate.frozen
                    && (owns_stream || !self.pressure.shared_busy)
                    && !self.pressure.metrics_missing
                    && !self.retiring
                    && w.deadline.saturating_sub(now) > minutes(p.rotation.near_handoff_minutes)
                    && w.active <= p.burst.max_per_account
                    && self.surge.borrowed <= p.burst.max_extra_slots
                    && self
                        .surge
                        .since
                        .is_some_and(|t| now.saturating_sub(t) < p.burst.grant_window_ms)
                    && self
                        .workers
                        .values()
                        .filter(|w| w.protected())
                        .map(|w| w.regular(p).max(w.active))
                        .fold(0, usize::saturating_add)
                        <= p.burst.target_total))
    }

    pub fn start(&mut self, now_ms: u64, permit: &mut Permit) -> bool {
        self.start_reserved(now_ms, permit, false)
    }

    pub fn start_with_stream(&mut self, now_ms: u64, permit: &mut Permit) -> bool {
        self.start_reserved(now_ms, permit, true)
    }

    fn start_reserved(&mut self, now_ms: u64, permit: &mut Permit, owns_stream: bool) -> bool {
        if !self.check_reservation(now_ms, permit, owns_stream) {
            return false;
        }
        self.now = self.now.max(now_ms);
        let hold = self
            .reservations
            .get_mut(&permit.nonce)
            .expect("validated reservation");
        let w = self.workers.get_mut(&hold.id).expect("validated worker");
        hold.started = Some(self.now);
        w.started += 1;
        w.sent += 1;
        w.on_wire = true;
        if let Some(loan) = w.loan.as_mut().filter(|l| l.nonce == permit.nonce) {
            loan.sent = true;
            loan.since = self.now;
            self.surge.mark_sent();
            self.dirty = true;
        }
        w.load.started(self.now);
        // Individual events still own real slots during an observation
        // gap. They do not establish a complete occupancy timeline.
        if !self.pressure.metrics_missing {
            w.load.record(self.now, w.sent, &self.policy);
        }
        self.faults.started(self.now, hold, &self.policy);
        self.demand
            .started(self.now, permit.root.unwrap_or(permit.nonce));
        self.demand
            .record(self.now, self.committed(), self.pressure);
        true
    }

    /// Exactly-once release on all paths, including a canceled *unsent*
    /// reservation. A terminal from an old shift can return its own slot but
    /// cannot restore eligibility or advance a newer verification step.
    pub fn finish(&mut self, now_ms: u64, permit: Permit, result: Outcome) {
        let Some(hold) = self.reservations.remove(&permit.nonce) else {
            return;
        };
        self.now = self.now.max(now_ms);
        let now = self.now;
        let w = self
            .workers
            .get_mut(&hold.id)
            .expect("reserved identity retained");
        w.held = w.held.saturating_sub(1);
        w.active = w.active.saturating_sub(1);
        if let Some(started) = hold.started {
            self.demand.completed(now, started);
            w.started = w.started.saturating_sub(1);
            w.set_sent(now, w.sent.saturating_sub(1));
            if !self.pressure.metrics_missing {
                w.load.record(now, w.sent, &self.policy);
            }
        }
        self.dirty |= w.tick(now, self.policy.rest_ms(&self.calendar));
        if w.generation == hold.generation
            && w.working()
            && w.handles(&hold.model)
            && now < w.deadline
        {
            if hold.started.is_some() && self.faults.current(&hold) {
                if result == Outcome::Success {
                    self.calendar.verified(&hold.id, &hold.model);
                } else if matches!(result, Outcome::Overload | Outcome::Unavailable) {
                    w.load.failed(now);
                    self.calendar
                        .failed_probe(&hold.id, &w.domain, &hold.model, now, &self.policy);
                }
            }
            self.dirty |= self.faults.finished(
                now,
                &hold,
                permit.root.unwrap_or(permit.nonce),
                result,
                &self.policy,
            );
        } else {
            self.faults.abandon(&hold);
        }
        self.surge
            .update(now, &mut self.workers, &self.policy, self.pressure.waiting);
        self.demand.record(now, self.committed(), self.pressure);
    }
}
