//! Rotation seats, future handoff feasibility and coverage constraints.
//!
//! Capacity lost because standby inventory shrank affects the next handoff;
//! it is not a reason to kill healthy current shifts. A replacement inherits
//! the seat's deadline, including a one-minute emergency replacement.
mod continuity;
mod placement;
mod projection;
mod shortage;

use super::*;
use rand::random;
use std::cmp::Reverse;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Seat {
    pub holder: Option<String>,
    pub deadline: u64,
    pub prebooked: Option<String>,
    pub(super) relief: bool,
    pub(super) rephase: bool,
    pub(super) last_relief: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Domain {
    domain: String,
    model: Option<String>,
    retry_at: u64,
    probe: Option<String>,
    failures: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Forecast {
    pub first_gap_ms: Option<u64>,
    pub gap: usize,
    pub min_spare: usize,
    pub retire_at: Option<u64>,
}

#[derive(Debug, Clone)]
struct Hint {
    model: String,
    ids: BTreeSet<String>,
    services: BTreeSet<String>,
    last: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Calendar {
    pub target: usize,
    pub requested: usize,
    pub inventory: usize,
    pub ceiling: usize,
    #[serde(default)]
    pub emergency: bool,
    #[serde(skip)]
    pub recovery_since: Option<u64>,
    pub last_rest_ms: u64,
    pub next_review: u64,
    #[serde(skip)]
    pub(super) last_review: u64,
    pub frozen_until: u64,
    pub forecast: Forecast,
    pub missing_models: Vec<String>,
    anchor: u64,
    initialized: bool,
    /// The first eligible identities may arrive before the initial sweep
    /// finishes. Keep the original seat clock while that roster fills in.
    /// Older checkpoints already contain approved schedules.
    #[serde(default)]
    pub(super) provisioning: bool,
    stable_ceiling: usize,
    /// Last approved population before temporary clipping by inventory.
    /// A total outage must not permanently reset a frozen roster to zero.
    approved: usize,
    grow_since: Option<u64>,
    shrink_since: Option<u64>,
    last_swap: Option<u64>,
    swaps: usize,
    guards: BTreeMap<String, Domain>,
    #[serde(skip)]
    hints: VecDeque<Hint>,
    #[serde(skip)]
    changed: bool,
    #[serde(skip)]
    pub pending: bool,
}

impl Calendar {
    fn requirements(
        &mut self,
        p: &Policy,
        now: u64,
        pressure: usize,
        workers: &BTreeMap<String, Worker>,
    ) -> (usize, usize, usize) {
        let inventory = workers.values().filter(|w| w.ready).count();
        let required = p.required(pressure);
        let requested = p.requested(inventory, required);
        let was_emergency = self.emergency;
        let strict = p.ceiling(inventory);
        let needed = requested.min(p.max_size);
        // A quota reset does not release a draining or resting worker. Count
        // it for future shifts, but do not declare the current shift restored.
        let short = needed > strict
            || was_emergency
                && workers
                    .values()
                    .filter(|w| w.working() || w.can_join())
                    .take(needed)
                    .count()
                    < needed;
        // An empty discovery snapshot (including a GPT-only installation)
        // has no Claude rotation to lose. Keep an existing incident open on
        // total loss and recognize a cold start with known depleted members.
        let known = self.initialized
            || inventory != 0
            || workers.values().any(|w| w.present && !w.models.is_empty());
        self.update_shortage(p, now, short && known);
        let ceiling = p.staffing_ceiling(inventory, pressure, self.emergency);
        (inventory, requested, ceiling)
    }

    pub fn restart(&mut self, now: u64) {
        self.recovery_since = None;
        self.next_review = now;
        self.grow_since = None;
        self.shrink_since = None;
    }

    pub fn scopes<'a>(&'a self, model: &'a str) -> impl Iterator<Item = &'a BTreeSet<String>> {
        self.hints
            .iter()
            .filter(move |h| h.model == model && !h.ids.is_empty())
            .map(|h| &h.ids)
    }

    pub fn preferred(&self, model: &str) -> Option<&BTreeSet<String>> {
        self.hints
            .iter()
            .rev()
            .find(|h| h.model == model && !h.ids.is_empty())
            .map(|h| &h.ids)
    }

    pub fn note(&mut self, now: u64, model: &str, allowed: &[String], service: &str) {
        if model.is_empty() || model.len() > 256 {
            return;
        }
        self.pending = true;
        let ids: BTreeSet<_> = allowed.iter().cloned().collect();
        if let Some(index) = self
            .hints
            .iter()
            .position(|h| h.model == model && h.ids == ids)
        {
            let mut hint = self.hints.remove(index).expect("hint found");
            hint.last = now;
            if !hint.services.contains(service) {
                hint.services.insert(service.to_owned());
            }
            self.hints.push_back(hint);
        } else {
            self.changed = true;
            if self.hints.len() >= 128 {
                self.hints.pop_front();
            }
            self.hints.push_back(Hint {
                model: model.into(),
                ids,
                services: BTreeSet::from([service.to_owned()]),
                last: now,
            });
        }
    }

    pub fn verified(&mut self, id: &str, model: &str) {
        let before = self.guards.len();
        self.guards.retain(|_, guard| {
            guard.probe.as_deref() != Some(id) || guard.model.as_deref().is_some_and(|m| m != model)
        });
        self.changed |= self.guards.len() != before;
    }

    pub fn merge(&mut self, from: &str, to: &str) {
        for h in &mut self.hints {
            if h.ids.remove(from) {
                h.ids.insert(to.into());
            }
        }
        for guard in self.guards.values_mut() {
            if guard.probe.as_deref() == Some(from) {
                guard.probe = Some(to.into());
            }
        }
        self.changed = true;
    }

    fn model_domain(domain: &str, model: &str) -> String {
        format!("{domain}\0{model}")
    }

    fn model_guard(&self, domain: &str, model: &str) -> Option<&Domain> {
        if self.guards.is_empty() {
            return None;
        }
        self.guards.get(&Self::model_domain(domain, model))
    }

    pub fn held_for_probe(&self, domain: &str, model: &str, id: &str) -> bool {
        self.model_guard(domain, model)
            .is_some_and(|g| g.probe.as_deref() != Some(id))
    }

    pub fn failed_probe(&mut self, id: &str, domain: &str, model: &str, now: u64, p: &Policy) {
        if self
            .model_guard(domain, model)
            .is_some_and(|g| g.probe.as_deref() == Some(id))
        {
            self.pause(id, domain, Some(model), now, p);
        }
        if self
            .guards
            .get(domain)
            .is_some_and(|g| g.probe.as_deref() == Some(id))
        {
            self.pause(id, domain, None, now, p);
        }
    }

    pub fn pause(&mut self, id: &str, domain: &str, model: Option<&str>, now: u64, p: &Policy) {
        let key = model.map_or_else(|| domain.to_owned(), |m| Self::model_domain(domain, m));
        let guard = self.guards.entry(key).or_default();
        guard.domain = domain.to_owned();
        guard.model = model.map(str::to_owned);
        self.changed = true;
        if guard.probe.as_deref() == Some(id) {
            guard.probe = None;
        }
        let delay = p
            .recovery
            .backoff_initial_seconds
            .saturating_mul(1u64 << guard.failures.min(62))
            .min(p.recovery.backoff_max_seconds);
        if guard.retry_at <= now {
            guard.failures = guard.failures.saturating_add(1);
            guard.retry_at = now.saturating_add(seconds(delay));
        }
    }

    pub fn next(&self, now: u64) -> Option<u64> {
        self.guards
            .values()
            .map(|g| g.retry_at)
            .chain(self.forecast.retire_at)
            .chain(Some(self.next_review))
            .filter(|&t| t > now)
            .min()
    }
}

/// A model can overlap arbitrarily with other capabilities. Count the
/// underlying identity once when sizing the cohort and use constraints only
/// for placement. This is not a sum of per-model capacities.
#[derive(Clone)]
struct Need {
    model: String,
    allowed: BTreeSet<String>,
    wanted: usize,
    working: usize,
    supply: usize,
    requested: bool,
}

impl Need {
    fn matches(&self, id: &str, w: &Worker) -> bool {
        w.handles(&self.model) && (self.allowed.is_empty() || self.allowed.contains(id))
    }
}

#[derive(Clone)]
struct Coverage(Vec<Need>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Selection<'a> {
    Book,
    Handoff,
    Successor(&'a str),
    Relief,
    Coverage(&'a str),
    SoftSwap(&'a str),
}

impl Coverage {
    fn new(r: &Rotation) -> Self {
        let mut supply = BTreeMap::<&str, usize>::new();
        for w in r.workers.values().filter(|w| w.ready) {
            for model in &w.models {
                *supply.entry(model).or_default() += 1;
            }
        }
        let mut needs: Vec<_> = supply
            .into_iter()
            .map(|(model, count)| {
                let provisional = r
                    .calendar
                    .target
                    .saturating_mul(count)
                    .div_ceil(r.calendar.inventory.max(1));
                let wanted = provisional.min(r.placement_limit(count)).max(1);
                Need {
                    model: model.to_string(),
                    allowed: BTreeSet::new(),
                    wanted,
                    working: 0,
                    supply: count,
                    requested: false,
                }
            })
            .collect();
        for hint in &r.calendar.hints {
            if hint.ids.is_empty() {
                if let Some(found) = needs.iter_mut().find(|n| n.model == hint.model) {
                    found.requested = true;
                    continue;
                }
            }
            let supply = r
                .workers
                .iter()
                .filter(|(id, w)| {
                    w.ready
                        && (hint.ids.is_empty() || hint.ids.contains(*id))
                        && w.handles(&hint.model)
                })
                .count();
            let wanted = r
                .calendar
                .target
                .saturating_mul(supply)
                .div_ceil(r.calendar.inventory.max(1))
                .min(r.placement_limit(supply))
                .max(1);
            needs.push(Need {
                model: hint.model.clone(),
                allowed: hint.ids.clone(),
                wanted,
                working: 0,
                supply,
                requested: true,
            });
        }

        let mut coverage = Self(needs);
        for (id, w) in r.workers.iter().filter(|(_, w)| w.working()) {
            coverage.update(id, w, true);
        }
        coverage
    }

    fn update(&mut self, id: &str, w: &Worker, add: bool) {
        for n in self.0.iter_mut().filter(|n| n.matches(id, w)) {
            if add {
                n.working += 1;
            } else {
                n.working = n.working.saturating_sub(1);
            }
        }
    }

    fn rank(&self, id: &str, w: &Worker) -> (Reverse<usize>, Reverse<usize>, usize) {
        let mut requested = 0;
        let mut benefit = 0;
        let mut surplus = 0;
        for n in self.0.iter().filter(|n| n.matches(id, w)) {
            if n.working == 0 && n.requested {
                requested += 1;
            }
            if n.working < n.wanted {
                benefit += 1 + 1000 / n.supply.max(1);
            } else {
                surplus += 1;
            }
        }
        (Reverse(requested), Reverse(benefit), surplus)
    }

    fn protects(&self, id: &str, w: &Worker) -> bool {
        self.0.iter().any(|n| n.working == 1 && n.matches(id, w))
    }

    fn preserves(&self, id: &str, w: &Worker, new_id: &str, new: &Worker, soft: bool) -> bool {
        // A necessary coverage repair may use surplus members. A voluntary
        // heat swap must preserve every model and authorized subset, even
        // when a second member would still be able to serve it.
        self.0
            .iter()
            .all(|n| (!soft && n.working != 1) || !n.matches(id, w) || n.matches(new_id, new))
    }
}

impl Worker {
    fn usage(&self, now: u64) -> u64 {
        self.shifts
            .iter()
            .map(|&(start, end)| end.saturating_sub(start.max(now.saturating_sub(DAY))))
            .sum()
    }

    pub(super) fn rested(&mut self, now: u64, rest_ms: u64) {
        self.phase = Phase::Resting;
        self.rest_until = self.rest_until.max(now.saturating_add(rest_ms));
        self.drain_since = 0;
        self.on_wire = false;
    }

    pub(super) fn leave(&mut self, now: u64, rest_ms: u64) {
        if self.phase != Phase::OnDuty {
            return;
        }
        self.shifts.push_back((self.start, self.deadline.min(now)));
        self.extension = None;
        self.published = None;
        self.generation = self.generation.saturating_add(1);
        self.extra = 0;
        self.paused_since = None;
        self.unique.clear();
        // An unsent reservation is invalidated at this transition; only
        // actual, still open upstream calls can delay the start of rest.
        if self.sent != 0 || self.on_wire {
            self.phase = Phase::Draining;
            self.drain_since = now;
        } else {
            self.rested(now.max(self.idle_since), rest_ms);
        }
    }

    pub(super) fn tick(&mut self, now: u64, rest_ms: u64) -> bool {
        while self
            .shifts
            .front()
            .is_some_and(|&(_, end)| now.saturating_sub(end) >= DAY)
        {
            self.shifts.pop_front();
        }
        if self.phase == Phase::Draining && self.sent == 0 && !self.on_wire {
            self.rested(now, rest_ms);
            return true;
        }
        if self.phase == Phase::Resting && now >= self.rest_until {
            self.phase = Phase::Standby;
            return true;
        }
        false
    }
}

impl Rotation {
    pub fn note_demand(&mut self, now_ms: u64, model: &str, allowed: &[String]) {
        self.note_service_demand(now_ms, model, allowed, "");
    }

    // A previous scope must not pin the only seat for the full demand
    // window after an ACL edit. Keep identical demand from other services.
    pub(crate) fn forget_service(&mut self, service: &str) {
        let before = self.calendar.hints.len();
        self.calendar.hints.retain_mut(|hint| {
            hint.services.remove(service);
            !hint.services.is_empty()
        });
        self.calendar.changed |= self.calendar.hints.len() != before;
    }

    pub(crate) fn note_service_demand(
        &mut self,
        now_ms: u64,
        model: &str,
        allowed: &[String],
        service: &str,
    ) {
        if model.len() > 256 {
            return;
        }
        self.calendar.note(
            now_ms.max(self.now),
            self.faults.canonical(model),
            allowed,
            service,
        );
    }

    pub fn handoff_due(&self, now: u64) -> bool {
        self.seats
            .iter()
            .any(|seat| seat.holder.is_some() && seat.deadline <= now)
    }

    fn schedule_review(&mut self) {
        let now = self.now;
        let prepare = minutes(self.policy.rotation.prepare_minutes);
        let pause = seconds(self.policy.rotation.pause_recheck_seconds);
        let periodic = now.saturating_add(seconds(self.policy.rotation.check_interval_seconds));
        self.calendar.last_review = now;
        self.calendar.next_review = self
            .seats
            .iter()
            .flat_map(|seat| [seat.deadline, seat.deadline.saturating_sub(prepare)])
            .chain(
                self.seats
                    .iter()
                    .filter(|_| self.calendar.emergency)
                    .map(|s| {
                        s.deadline
                            .saturating_sub(prepare)
                            .saturating_sub(self.policy.rest_ms(&self.calendar))
                    }),
            )
            .chain(
                self.workers
                    .values()
                    .filter_map(|w| w.paused_since.map(|t| t.saturating_add(pause))),
            )
            .chain(self.calendar.guards.values().map(|guard| guard.retry_at))
            .chain(self.calendar.forecast.retire_at)
            .chain(
                self.calendar
                    .recovery_since
                    .map(|t| t.saturating_add(self.policy.inventory_ms)),
            )
            .filter(|&time| time > now)
            .min()
            .unwrap_or(periodic)
            .min(periodic);
    }

    /// A publication can immediately end a duty, even on a checkpoint
    /// clone with no subsequent inventory tick. Use the same shortage
    /// calculation as the live calendar without activating any seats.
    pub(super) fn published_rest_ms(&self, p: &Policy, now: u64) -> u64 {
        let mut plan = Calendar {
            initialized: self.calendar.initialized,
            emergency: self.calendar.emergency,
            recovery_since: self.calendar.recovery_since,
            ..Default::default()
        };
        let pressure = self.demand.measured.max(p.baseline);
        (plan.inventory, plan.requested, plan.ceiling) =
            plan.requirements(p, now, pressure, &self.workers);
        plan.target = plan.requested.min(plan.ceiling);
        p.rest_ms(&plan)
    }

    /// Required, authorized and currently serving can differ. A reduced
    /// ceiling never shortens an existing shift on its own.
    fn size(&mut self, settings_changed: bool) -> bool {
        let (p, plan) = (&self.policy, &mut self.calendar);
        let now = self.now;
        let pressure = self.demand.measured.max(p.baseline);
        let was_emergency = plan.emergency;
        let (inventory, requested, ceiling) = plan.requirements(p, now, pressure, &self.workers);
        let cold = !plan.initialized;
        let first_sweep = cold || plan.provisioning;
        let mut changed =
            inventory != plan.inventory || settings_changed || was_emergency != plan.emergency;
        changed |= plan.emergency
            && p.rotation.prefer_continuity
            && (plan.requested != requested || plan.ceiling != ceiling);
        if inventory < plan.inventory {
            plan.frozen_until = now.saturating_add(p.inventory_ms);
        }
        if first_sweep || ceiling <= plan.stable_ceiling {
            plan.stable_ceiling = ceiling;
        } else {
            // One flapping identity may not reset the maturity clock of
            // every other new member. Previously approved vacancies are
            // refillable immediately, within the current sustainable bound.
            let mature = self
                .workers
                .values()
                .filter(|w| w.ready && now.saturating_sub(w.ready_since) >= p.inventory_ms)
                .count();
            let stable = plan
                .stable_ceiling
                .max(plan.approved)
                .max(p.staffing_ceiling(mature, pressure, plan.emergency))
                .min(ceiling);
            changed |= stable != plan.stable_ceiling;
            plan.stable_ceiling = stable;
        }

        // Replenishment can arrive one account at a time. Fill verified
        // demand now, but do not restore idle headroom on a brief rebound.
        let essential = p.essential(inventory, pressure).min(ceiling);
        if plan.emergency && !first_sweep {
            plan.stable_ceiling = plan.stable_ceiling.max(essential);
            plan.approved = plan.approved.max(essential);
        }
        plan.inventory = inventory;
        plan.ceiling = ceiling;
        plan.requested = requested;
        let mut desired = requested.min(plan.stable_ceiling);
        if plan.recovery_since.is_some() {
            desired = desired.min(essential.max(plan.target));
        }
        plan.approved = plan.approved.min(p.max_size);
        if p.size_mode == SizeMode::Fixed {
            plan.approved = plan.approved.min(p.fixed_size);
        }
        if first_sweep {
            // Keep the observed in-flight load for previews and complete
            // snapshots. Partial discovery may approve only the configured
            // roster, never a transient spike on the first few identities.
            let initial = if p.observing || (cold && !self.pressure.bootstrap_pending) {
                requested
            } else {
                p.requested(inventory, p.required(p.baseline))
            }
            .min(p.max_size);
            plan.target = initial.min(ceiling);
            plan.approved = plan.approved.max(plan.target);
            if cold && plan.target > 0 {
                plan.anchor = now;
                plan.initialized = true;
            }
            // A ratio computed from a partial denominator can look fully
            // staffed at every tick. It is final only at the hard ceiling
            // or when the caller closes this one discovery round.
            let complete_at = if p.size_mode == SizeMode::Ratio {
                p.max_size
            } else {
                initial
            };
            let pending =
                plan.initialized && self.pressure.bootstrap_pending && plan.approved < complete_at;
            changed |= pending != plan.provisioning;
            plan.provisioning = pending;
        } else if settings_changed && !p.hold {
            plan.target = desired;
            plan.approved = desired;
        } else if p.hold {
            plan.target = plan.approved.min(plan.stable_ceiling);
            plan.grow_since = None;
            plan.shrink_since = None;
        } else if p.size_mode != SizeMode::Auto {
            plan.target = desired;
            plan.approved = plan.approved.max(desired);
        } else {
            plan.target = plan
                .target
                .min(plan.stable_ceiling)
                .max(desired.min(plan.approved));
            let safe = !self.pressure.shared_busy
                && !self.pressure.metrics_missing
                && now >= plan.frozen_until
                && !self.faults.any_continuous(now);
            if desired > plan.target && safe {
                let since = *plan.grow_since.get_or_insert(now);
                if now.saturating_sub(since) >= p.grow_ms {
                    let batches = p.work_ms().div_ceil(p.rotation_ms()) as usize;
                    let step = desired.div_ceil(batches.max(1)).max(1);
                    plan.target = desired.min(plan.target.saturating_add(step));
                    plan.approved = plan.target;
                    plan.grow_since = None;
                }
            } else {
                plan.grow_since = None;
            }
            let can_shrink = safe
                && self.pressure.waiting == 0
                && self.pressure.diverted == 0
                && !self.demand.refused(now, p)
                && self.demand.slow.is_some()
                && !self.faults.any_open()
                && self.demand.last_scale_ms != Some(now);
            if desired < plan.target && can_shrink {
                let since = *plan.shrink_since.get_or_insert(now);
                if now.saturating_sub(since) >= p.shrink_ms {
                    plan.target = desired;
                    plan.approved = desired;
                    plan.shrink_since = None;
                }
            } else {
                plan.shrink_since = None;
            }
        }
        if was_emergency != plan.emergency {
            for seat in &mut self.seats {
                seat.rephase = true;
            }
        }
        changed
    }

    // A live handoff change takes effect only on new shifts. Rephase
    // incrementally if shortening all successors at once would create a gap.
    pub(super) fn rephase_handoffs(&mut self) {
        self.calendar.anchor = self.now;
        for seat in &mut self.seats {
            seat.rephase = true;
        }
    }

    fn apply_cadence(&mut self) {
        for i in 0..self.seats.len() {
            self.apply_seat_cadence(i);
        }
    }

    fn apply_seat_cadence(&mut self, i: usize) {
        let seat = &self.seats[i];
        if !seat.rephase || seat.holder.is_some() || seat.relief {
            return;
        }
        let nominal = seat.deadline;
        let next = self.vacancy_deadline(i);
        self.seats[i].deadline = next;
        if next != nominal && self.forecast(0).first_gap_ms.is_some() {
            self.seats[i].deadline = nominal;
            return;
        }
        self.seats[i].rephase = false;
        self.dirty = true;
    }

    fn vacancy_deadline(&self, index: usize) -> u64 {
        let p = &self.policy;
        let batches = p.work_ms().div_ceil(p.rotation_ms()).max(1);
        let first = self
            .calendar
            .anchor
            .saturating_add(p.rotation_ms().saturating_mul(1 + index as u64 % batches));
        if first > self.now {
            first
        } else {
            let cycles = (self.now - first) / p.work_ms() + 1;
            first.saturating_add(p.work_ms().saturating_mul(cycles))
        }
    }

    fn add_seats(&mut self, size: usize) {
        if self.calendar.emergency && self.seats.len() < size {
            self.add_staggered_seats(size);
            return;
        }
        while self.seats.len() < size {
            let deadline = self.vacancy_deadline(self.seats.len());
            self.seats.push(Seat {
                deadline,
                ..Seat::default()
            });
        }
    }

    // Only proposed, still-empty seats can be trimmed. Removing one of
    // these seats cannot require another identity at any handoff. Find
    // the greatest feasible prefix without retrying from zero per seat.
    fn fit_growth(&mut self, previously_approved: usize) {
        let mut low = self.seats.len();
        let mut high = self.calendar.target;
        self.add_seats(high);
        self.calendar.forecast = self.forecast(0);
        if low == 0
            || high <= low
            || self.calendar.forecast.first_gap_ms.is_none()
            || self.calendar.emergency
        {
            return;
        }
        while high - low > 1 {
            let mid = low + (high - low) / 2;
            self.seats.truncate(mid);
            self.add_seats(mid);
            if self.forecast(0).first_gap_ms.is_none() {
                low = mid;
            } else {
                high = mid;
            }
        }
        self.seats.truncate(low);
        self.calendar.target = low;
        // A temporary absence, such as an open drain, is not an
        // administrator lowering the frozen limit. Never erase an
        // earlier approval or count unverified expansion as approved.
        self.calendar.approved = self.calendar.approved.min(previously_approved.max(low));
        self.calendar.forecast = self.forecast(0);
    }

    fn unseat(&mut self, index: usize, relief: bool) {
        let seat = &mut self.seats[index];
        if let Some(old) = seat.holder.take() {
            if let Some(w) = self.workers.get_mut(&old) {
                // Dispatch closes at the absolute cutoff even if a delayed
                // timer reaches us later. A stream which crossed the cutoff
                // moves the rest start to its observed end.
                // If a reload and a late timer coincide, an already accrued
                // rest keeps the policy in force when it actually started.
                let start = w.deadline.max(w.idle_since);
                let rest = match w.published {
                    Some(bounds) if start <= self.now => bounds.rest_ms,
                    _ if start < self.now => self.calendar.last_rest_ms,
                    _ => self.policy.rest_ms(&self.calendar),
                };
                w.leave(w.deadline.min(self.now), rest);
                w.tick(self.now, rest);
            }
            self.demand.last_change_ms = Some(self.now);
            seat.relief = relief;
        }
        self.dirty = true;
    }

    /// A withdrawn holder must not occupy a future shift during shrink.
    /// Vacated positions are planned again from current inventory. Leave
    /// healthy deadlines, in-flight sends and all accrued rests untouched.
    pub(super) fn withdraw(&mut self, ids: &BTreeSet<&str>) {
        for i in (0..self.seats.len()).rev() {
            if self.seats[i]
                .holder
                .as_deref()
                .is_some_and(|id| ids.contains(id))
            {
                self.unseat(i, false);
                self.seats.swap_remove(i);
            }
        }
    }

    fn expire(&mut self) {
        let now = self.now;
        let work = self.policy.work_ms();
        let mut index = 0;
        while index < self.seats.len() {
            let seat = &mut self.seats[index];
            if let Some(w) = seat.holder.as_ref().and_then(|id| self.workers.get_mut(id)) {
                // A live change can close the gate immediately. It cannot
                // make time already worked count as rest retroactively.
                if w.extension.is_none() {
                    w.deadline = w.deadline.min(w.start.saturating_add(work).max(now));
                }
                seat.deadline = seat.deadline.min(w.deadline);
                if seat.deadline > now {
                    // Active policy and calendar now own the remaining duty.
                    w.published = None;
                }
            }
            if seat.deadline <= now {
                let next = seat
                    .deadline
                    .saturating_add(work.saturating_mul(1 + (now - seat.deadline) / work));
                let prepared = seat.prebooked.take();
                let rephase = seat.rephase;
                self.unseat(index, false);
                if self.seats.len() > self.calendar.target {
                    self.seats.swap_remove(index);
                    continue;
                }
                self.seats[index] = Seat {
                    deadline: next,
                    prebooked: prepared,
                    rephase,
                    ..Seat::default()
                };
            } else if seat
                .holder
                .as_ref()
                .is_some_and(|id| !self.workers[id].present)
            {
                self.unseat(index, true);
            }
            index += 1;
        }
        // A failed incumbent does not create a new seat if the sustainable
        // target already fell below the remaining healthy population.
        while self.seats.len() > self.calendar.target {
            let Some(index) = self.seats.iter().position(|s| s.holder.is_none()) else {
                break;
            };
            self.seats.swap_remove(index);
            self.dirty = true;
        }
    }

    fn shrink_hard(&mut self, hard_size: usize, needs: &mut Coverage) {
        while self.seats.len() > hard_size {
            let Some((index, _)) = self
                .seats
                .iter()
                .enumerate()
                .filter_map(|(i, seat)| seat.holder.as_ref().map(|id| (i, id)))
                .min_by_key(|(_, id)| {
                    let w = &self.workers[*id];
                    (
                        w.ready,
                        w.active != 0,
                        needs.protects(id, w),
                        w.active,
                        w.deadline,
                    )
                })
            else {
                break;
            };
            let id = self.seats[index].holder.as_ref().expect("occupied seat");
            if self.workers[id].working() {
                needs.update(id, &self.workers[id], false);
            }
            self.unseat(index, false);
            self.seats.swap_remove(index);
        }
    }

    pub(super) fn rotate(
        &mut self,
        settings_changed: bool,
        inventory_changed: bool,
        previous_base: usize,
    ) {
        let now = self.now;
        let stop = self.pressure.retiring || self.retiring;
        let old_target = self.calendar.target;
        let previously_approved = self.calendar.approved;
        let size_changed = if stop {
            self.calendar.target = 0;
            old_target != 0
        } else {
            self.size(settings_changed)
        };
        self.dirty |= size_changed;
        // A request can arrive before the first inventory snapshot. Resolve
        // aliases against its newly verified scope once. Never surface an
        // arbitrary, unknown client string as a model in reports or on disk.
        if self.calendar.pending {
            if let Some(hint) = self.calendar.hints.back_mut() {
                if !self.faults.knows(&hint.model) {
                    let matched = self
                        .workers
                        .iter()
                        .filter(|(id, _)| hint.ids.is_empty() || hint.ids.contains(*id))
                        .find_map(|(_, w)| {
                            let actual = w.actual_model(&hint.model);
                            w.handles(actual).then(|| actual.to_owned())
                        });
                    if let Some(actual) = matched {
                        hint.model = actual;
                    } else {
                        self.calendar.hints.pop_back();
                        self.calendar.pending = false;
                    }
                }
            }
        }
        // Recheck the forecast and prebooked identities at most once per
        // short rate window. All normal sizing/rotation guards still apply.
        let rising = !stop
            && self.demand.traffic.accelerating()
            && now.saturating_sub(self.calendar.last_review) >= 5 * SECOND;
        let due = self.calendar.next_review <= now
            || (stop || self.pressure.metrics_missing)
                && self.workers.values().any(|w| w.extension.is_some())
            || rising
            || self.calendar.pending
                && self
                    .calendar
                    .hints
                    .back()
                    .is_some_and(|h| self.faults.loss_for(&h.model))
                && self.immediate_gap()
            || self.seats.iter().any(|s| {
                s.holder.is_none()
                    || s.holder
                        .as_ref()
                        .is_some_and(|id| self.workers[id].paused_since.is_some())
            }) && (self.pressure.waiting > 0 || self.immediate_gap());
        while self
            .calendar
            .hints
            .front()
            .is_some_and(|h| now.saturating_sub(h.last) >= MINUTE)
        {
            self.calendar.hints.pop_front();
            self.calendar.changed = true;
        }
        if !size_changed
            && old_target == self.calendar.target
            && !self.calendar.changed
            && !inventory_changed
            && !due
            && !settings_changed
        {
            return;
        }
        self.calendar.changed = false;
        self.reconcile_extensions(stop, previous_base);
        self.expire();
        self.calendar.last_rest_ms = self.policy.rest_ms(&self.calendar);
        if stop {
            self.calendar.forecast = Forecast::default();
            self.schedule_review();
            return;
        }
        for guard in self.calendar.guards.values_mut() {
            if guard.probe.as_ref().is_some_and(|id| {
                self.workers.get(id).is_none_or(|w| {
                    !w.working() || guard.model.as_deref().is_some_and(|m| !w.handles(m))
                })
            }) {
                // A probe may rotate out without receiving a request.
                // Permit one new probe, never unblock a whole domain.
                guard.probe = None;
            }
            if guard.probe.is_none() && now >= guard.retry_at {
                if let Some(model) = guard.model.as_ref() {
                    guard.probe = self
                        .workers
                        .iter()
                        .find(|(id, w)| {
                            w.working()
                                && w.domain == guard.domain
                                && w.handles(model)
                                && self.faults.is_trial(id, model)
                        })
                        .map(|(id, _)| id.clone());
                }
            }
        }
        let mut needs = Coverage::new(self);
        let hard = if self.policy.size_mode == SizeMode::Fixed {
            self.policy.fixed_size.min(self.policy.max_size)
        } else {
            self.policy.max_size
        };
        self.shrink_hard(hard, &mut needs);
        if !self.calendar.emergency {
            self.apply_cadence();
        }
        let requested = self.calendar.target;
        self.fit_growth(previously_approved);
        if self.calendar.target != requested {
            needs = Coverage::new(self);
        }
        if old_target != self.calendar.target {
            self.demand.last_change_ms = Some(now);
            self.dirty = true;
        }
        self.early_retirement(&mut needs);
        self.stagger_last_handoff(&mut needs);
        self.prebook(&needs);
        if self.fill(&mut needs) {
            // A newly opened short slot can already be due for preparation.
            // Its first assignee cannot also be its own successor.
            self.prebook(&needs);
        }
        self.calendar.forecast = self.forecast(0);
        self.rebalance(&mut needs);
        self.mark_coverage(&needs);
        if self.dirty {
            self.calendar.forecast = self.forecast(0);
        }
        self.schedule_review();
    }
}
