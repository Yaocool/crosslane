//! Negative evidence acts immediately. Positive evidence is narrower: only a
//! successful generation on the same identity, actual model and generation
//! may increase its own verified capacity.
mod ramp;
use super::*;

#[derive(Debug, Clone, Serialize)]
pub struct IncidentView {
    pub model: String,
    pub since_ms: Option<u64>,
    pub last_loss_ms: Option<u64>,
    pub baseline: usize,
    pub stable: usize,
    pub continuous: bool,
    pub overload: bool,
    pub frozen: bool,
    pub recovering: usize,
    pub approved: usize,
    pub step_successes: usize,
    pub retry_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Incidents {
    models: BTreeMap<String, ModelState>,
    #[serde(skip)]
    aliases: BTreeMap<String, Option<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ModelState {
    since: Option<u64>,
    last_loss: Option<u64>,
    frozen_until: u64,
    uncovered: bool,
    #[serde(skip)]
    inventory: usize,
    baseline: usize,
    stable: usize,
    before: BTreeMap<String, usize>,
    missing_ids: BTreeSet<String>,
    // Derived from the roster on restore; do not duplicate every
    // identity in the checkpoint once per model it supports.
    #[serde(skip)]
    capacity: BTreeMap<String, usize>,
    continuous: bool,
    recent: BTreeMap<String, u64>,
    trials: BTreeMap<String, Trial>,
    // A late pre-failure lease must stay invalid even after probation ends.
    epochs: BTreeMap<String, u64>,
    step: u64,
    step_since: Option<u64>,
    last_activity: Option<u64>,
    allowance: usize,
    #[serde(skip)]
    successes: BTreeSet<u64>,
    attempts: VecDeque<u64>,
    overloads: VecDeque<(u64, String)>,
    #[serde(default, skip_serializing_if = "OlderSamples::empty")]
    older_starts: OlderSamples,
    #[serde(default, skip_serializing_if = "OlderSamples::empty")]
    older_overloads: OlderSamples,
    overload_at: Option<u64>,
    last_overload: Option<u64>,
    last_good: Option<u64>,
    last_recovery: Option<u64>,
    penalty: BTreeMap<String, usize>,
    next_critical: Option<u64>,
}

/// The event history is bounded, but both sides of the overload ratio
/// must cover the same time span. Compact only displaced events. At an
/// edge bucket, keep starts until its last event and drop failures at its
/// first, so rounding cannot by itself trip the overload threshold.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct OlderSamples {
    total: usize,
    buckets: VecDeque<(u64, usize)>,
}

impl OlderSamples {
    fn empty(&self) -> bool {
        self.total == 0
    }

    fn record(&mut self, at: u64, window: u64, start: bool) {
        let width = window.div_ceil(MAX_ADAPTIVE_SAMPLES as u64).max(1);
        self.total += 1;
        if let Some((time, count)) = self.buckets.back_mut() {
            if *time / width == at / width {
                *count += 1;
                if start {
                    *time = at;
                }
                return;
            }
        }
        self.buckets.push_back((at, 1));
        // A live change to the sampling window may leave older, narrower
        // buckets. Merge the two oldest without dropping their counts.
        if self.buckets.len() > MAX_ADAPTIVE_SAMPLES {
            let (first, count) = self.buckets.pop_front().expect("over budget");
            let next = self.buckets.front_mut().expect("second bucket");
            if !start {
                next.0 = first;
            }
            next.1 += count;
        }
    }

    fn prune(&mut self, now: u64, window: u64) {
        while self
            .buckets
            .front()
            .is_some_and(|&(at, _)| now.saturating_sub(at) >= window)
        {
            self.total -= self.buckets.pop_front().expect("expired bucket").1;
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Trial {
    pending_directory: bool,
    failures: u32,
    blocked_until: u64,
    verified: usize,
    verified_since: Option<u64>,
    last_failure: Option<u64>,
    #[serde(skip)]
    inflight: usize,
    #[serde(skip)]
    sent: usize,
    #[serde(skip)]
    budget: usize,
}

impl Trial {
    fn reject(&mut self, now: u64, reason: Rejection, p: &Policy) {
        let recurrent = self.last_failure.is_some_and(|last| {
            now.saturating_sub(last) < seconds(p.recovery.recovery_reset_seconds)
        }) || self.inflight > 0
            || self.verified != 0;
        if !matches!(reason, Rejection::Directory) || recurrent {
            let wait = p
                .recovery
                .backoff_initial_seconds
                .saturating_mul(1u64 << self.failures.min(62))
                .min(p.recovery.backoff_max_seconds);
            self.blocked_until = self.blocked_until.max(now.saturating_add(seconds(wait)));
            self.failures = self.failures.saturating_add(1);
        }
        self.pending_directory = matches!(reason, Rejection::Upstream | Rejection::Overload);
        self.last_failure = Some(now);
        self.verified = 0;
        self.verified_since = None;
        self.budget = 0;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rejection {
    Directory,
    Upstream,
    Overload,
    Trial,
}

#[derive(Clone, Copy, Default, Debug)]
pub(super) struct Gate {
    pub epoch: u64,
    pub step: Option<u64>,
    pub ordinary: usize,
    pub stable: usize,
    pub next: u64,
    pub loss: bool,
    pub frozen: bool,
}

impl ModelState {
    fn frozen(&self, now: u64) -> bool {
        self.overload_at.is_some() || self.uncovered || now < self.frozen_until
    }

    fn missing(&self) -> bool {
        self.since.is_some()
            && (self.stable < self.baseline
                || self.stable == usize::MAX
                    && self.baseline == usize::MAX
                    && Self::total(self.capacity.values()) < Self::total(self.before.values()))
    }

    // Reports saturate, but a capacity comparison must still distinguish
    // two above-range totals when summing configured per-account limits.
    fn total<'a>(slots: impl Iterator<Item = &'a usize>) -> u128 {
        slots.map(|&n| n as u128).sum()
    }

    fn epoch(&self, id: &str) -> u64 {
        self.epochs.get(id).copied().unwrap_or_default()
    }

    fn current(&self, hold: &Reservation) -> bool {
        self.epoch(&hold.id) == hold.model_epoch
            && (self.trials.contains_key(&hold.id) == hold.trial_step.is_some()
                || hold.started.is_some() && !self.trials.contains_key(&hold.id))
    }

    fn bump(&mut self, id: &str) {
        let generation = self.epochs.entry(id.into()).or_default();
        *generation = generation.saturating_add(1);
    }

    fn scope_missing<'a>(&self, allowed: impl Iterator<Item = &'a String> + Clone) -> bool {
        if !allowed.clone().any(|id| self.missing_ids.contains(id)) {
            return false;
        }
        let current = Self::total(allowed.clone().filter_map(|id| self.capacity.get(id)));
        let before = Self::total(allowed.filter_map(|id| self.before.get(id)));
        current < before
    }

    fn reset_step(&mut self) {
        self.step = self.step.saturating_add(1);
        self.successes.clear();
        self.step_since = None;
    }

    fn prune(&mut self, now: u64, p: &Policy) {
        self.recent
            .retain(|_, last| now.saturating_sub(*last) < seconds(p.incident.loss_window_seconds));
        let window = seconds(p.adaptive.slow_window_seconds);
        self.older_starts.prune(now, window);
        self.older_overloads.prune(now, window);
        while self
            .attempts
            .front()
            .is_some_and(|&at| now.saturating_sub(at) >= window)
        {
            self.attempts.pop_front();
        }
        while self
            .overloads
            .front()
            .is_some_and(|&(at, _)| now.saturating_sub(at) >= window)
        {
            self.overloads.pop_front();
        }
    }

    fn loss(
        &mut self,
        now: u64,
        id: &str,
        duty: bool,
        repeated: bool,
        reason: Rejection,
        p: &Policy,
    ) {
        self.prune(now, p);
        if let Some(t) = self.trials.get_mut(id) {
            // A directory refresh confirming the same wire rejection may
            // arrive in a later tick. Charge one loss and one backoff.
            if reason == Rejection::Directory && std::mem::take(&mut t.pending_directory) {
                return;
            }
        }
        self.bump(id);
        let mut rollback = false;
        if duty {
            let open = self.missing();
            self.recent.insert(id.into(), now);
            self.missing_ids.insert(id.into());
            self.continuous |= repeated || open || self.recent.len() >= p.incident.loss_identities;
            if self.since.is_none() {
                self.since = Some(now);
                // Never replace a rolling failure's original baseline with
                // progressively smaller remaining membership.
                self.baseline = self.stable;
                self.before.clone_from(&self.capacity);
            }
            self.last_loss = Some(now);
            rollback = !self.trials.is_empty();
        }
        if reason != Rejection::Overload || self.continuous {
            self.frozen_until = self
                .frozen_until
                .max(now.saturating_add(seconds(p.incident.quiet_seconds)));
        }
        self.trials
            .entry(id.to_string())
            .or_default()
            .reject(now, reason, p);
        // Revoke unproven growth in this tranche. Unrelated healthy slots and
        // the other identities' earned capacity remain usable.
        if rollback {
            self.allowance = self
                .trials
                .values()
                .map(|t| t.verified)
                .fold(0, usize::saturating_add)
                .max(1);
            self.reset_step();
        }
    }

    fn regular(&self, id: &str, w: &Worker, p: &Policy) -> usize {
        let penalty = self
            .penalty
            .get(id)
            .copied()
            .unwrap_or_default()
            .min(w.extra);
        w.regular(p).saturating_sub(penalty)
    }

    fn refresh_capacity(&mut self, workers: &BTreeMap<String, Worker>, model: &str, p: &Policy) {
        self.stable = 0;
        self.capacity.retain(|id, _| {
            workers
                .get(id)
                .is_some_and(|w| w.working() && w.handles(model))
        });
        for (id, w) in workers
            .iter()
            .filter(|(_, w)| w.working() && w.handles(model))
        {
            let regular = self.regular(id, w, p);
            let slots = self
                .trials
                .get(id)
                .map_or(regular, |t| t.verified.min(regular));
            self.stable = self.stable.saturating_add(slots);
            if self.capacity.get(id) != Some(&slots) {
                self.capacity.insert(id.clone(), slots);
            }
        }
    }

    fn check_overload(
        &mut self,
        now: u64,
        workers: &BTreeMap<String, Worker>,
        model: &str,
        p: &Policy,
    ) -> bool {
        let a = &p.adaptive;
        let attempts = self.attempts.len() + self.older_starts.total;
        let overloads = self.overloads.len() + self.older_overloads.total;
        let recent = overloads >= a.minimum_overloads
            && attempts >= a.minimum_attempts
            && overloads as f64 >= attempts as f64 * a.overload_rate
            && self
                .overloads
                .front()
                .is_some_and(|(_, first)| self.overloads.iter().any(|(_, id)| id != first));
        if recent
            && self
                .overload_at
                .is_none_or(|at| now.saturating_sub(at) >= seconds(a.slow_window_seconds))
        {
            self.overload_at = Some(now);
            // Reduce only this model's extra slots. Other models on a shared
            // identity retain their existing ordinary capacity.
            let affected = workers
                .iter()
                .filter(|(_, w)| w.working() && w.handles(model));
            let step = (affected.clone().count() as f64 * a.scale_step_ratio).ceil() as usize;
            for (id, _) in affected
                .filter(|(id, w)| w.extra > self.penalty.get(*id).copied().unwrap_or(0))
                .take(step.max(1))
                .map(|(id, w)| (id.clone(), w.extra))
                .collect::<Vec<_>>()
            {
                *self.penalty.entry(id).or_default() += 1;
            }
            return true;
        }
        if let Some(at) = self.overload_at {
            let after = at.max(self.last_overload.unwrap_or(0));
            if !recent
                && self.last_good.is_some_and(|good| good > after)
                && now.saturating_sub(after) >= seconds(a.recovery_seconds)
                && self
                    .last_recovery
                    .is_none_or(|at| now.saturating_sub(at) >= seconds(a.scale_up_interval_seconds))
            {
                let count = workers
                    .values()
                    .filter(|w| w.working() && w.handles(model))
                    .count();
                let step = (count as f64 * a.scale_step_ratio).ceil() as usize;
                for value in self.penalty.values_mut().take(step.max(1)) {
                    *value = value.saturating_sub(1);
                }
                self.penalty.retain(|_, value| *value > 0);
                self.last_recovery = Some(now);
                if self.penalty.is_empty() {
                    self.overload_at = None;
                }
                return true;
            }
        }
        false
    }

    fn release(&mut self, id: &str, started: bool) {
        if let Some(t) = self.trials.get_mut(id) {
            t.inflight = t.inflight.saturating_sub(1);
            if started {
                t.sent = t.sent.saturating_sub(1);
            }
        }
    }
}

impl Incidents {
    fn reindex(&mut self) {
        self.aliases.clear();
        for model in self.models.keys() {
            self.aliases
                .entry(crosslane_core::model_policy::model_key(model))
                .and_modify(|m| *m = None)
                .or_insert_with(|| Some(model.clone()));
        }
    }

    pub fn knows(&self, model: &str) -> bool {
        self.models.contains_key(model)
    }

    pub fn canonical<'a>(&'a self, model: &'a str) -> &'a str {
        if model.is_empty() || self.models.contains_key(model) {
            return model;
        }
        let key = crosslane_core::model_policy::model_key(model);
        self.aliases
            .get(&key)
            .and_then(|candidate| candidate.as_deref())
            .unwrap_or(model)
    }

    pub fn loss(
        &mut self,
        now: u64,
        id: &str,
        model: &str,
        duty: bool,
        repeated: bool,
        p: &Policy,
    ) {
        let state = self.models.entry(model.to_string()).or_default();
        state.loss(now, id, duty, repeated, Rejection::Directory, p);
    }

    pub fn probation(&mut self, id: &str, model: &str) {
        let state = self.models.entry(model.to_string()).or_default();
        state.trials.entry(id.to_string()).or_default();
    }

    /// A newly seen identity in an already-failed scope needs verification
    /// too; changing IDs must not reset the ramp.
    pub fn returned(&mut self, id: &str, model: &str) {
        if let Some(state) = self.models.get_mut(model) {
            if let Some(t) = state.trials.get_mut(id) {
                t.pending_directory = false;
            }
            if state.since.is_some() && state.stable == 0 {
                state.trials.entry(id.to_string()).or_default();
            }
        }
    }

    pub fn after_cooldown(&self, id: &str, model: &str, w: &Worker, p: &Policy) -> usize {
        let mut limit = p.base.saturating_add(w.extra).min(p.hard);
        if let Some(state) = self.models.get(model) {
            // A recovery requiring new evidence is not a timed opening.
            if state.trials.contains_key(id) || state.since.is_some() && state.stable == 0 {
                return 0;
            }
            let penalty = state
                .penalty
                .get(id)
                .copied()
                .unwrap_or_default()
                .min(w.extra);
            limit = limit.saturating_sub(penalty);
        }
        if w.active < limit {
            limit
        } else {
            0
        }
    }

    pub fn gate(&self, now: u64, id: &str, model: &str, worker: &Worker, p: &Policy) -> Gate {
        let mut regular = worker.regular(p);
        let mut gate = Gate {
            ordinary: regular,
            stable: regular,
            ..Gate::default()
        };
        let Some(state) = self.models.get(model) else {
            return gate;
        };
        gate.epoch = state.epoch(id);
        gate.loss = state.missing();
        gate.frozen = state.frozen(now);
        if let Some(&penalty) = state.penalty.get(id) {
            regular = regular.saturating_sub(penalty.min(worker.extra));
            gate.ordinary = regular;
            gate.stable = regular;
        }
        let Some(t) = state.trials.get(id) else {
            return gate;
        };
        let additional = worker.active.saturating_sub(t.inflight);
        gate.step = Some(state.step);
        gate.next = t.blocked_until;
        gate.ordinary = if t.budget == 0 || t.blocked_until > now {
            0
        } else {
            regular.min(t.budget.saturating_add(additional))
        };
        gate.stable = t.verified.min(gate.ordinary);
        if t.verified == 0
            && self.models.values().any(|other| {
                other
                    .trials
                    .get(id)
                    .is_some_and(|candidate| candidate.inflight > 0 && candidate.verified == 0)
            })
        {
            gate.ordinary = gate.ordinary.min(worker.active);
        }
        gate
    }

    pub fn is_trial(&self, id: &str, model: &str) -> bool {
        self.models
            .get(model)
            .is_some_and(|s| s.trials.contains_key(id))
    }

    pub fn reserved(&mut self, hold: &Reservation) {
        if hold.trial_step.is_some() {
            if let Some(t) = self
                .models
                .get_mut(&hold.model)
                .and_then(|m| m.trials.get_mut(&hold.id))
            {
                t.inflight += 1;
            }
        }
    }

    pub fn current(&self, hold: &Reservation) -> bool {
        self.models
            .get(&hold.model)
            .is_some_and(|s| s.current(hold))
    }

    pub fn started(&mut self, now: u64, hold: &mut Reservation, p: &Policy) {
        let state = self.models.entry(hold.model.clone()).or_default();
        state.attempts.push_back(now);
        if state.attempts.len() > MAX_ADAPTIVE_SAMPLES {
            let at = state.attempts.pop_front().expect("sample over budget");
            state
                .older_starts
                .record(at, seconds(p.adaptive.slow_window_seconds), true);
        }
        if let Some(t) = state.trials.get_mut(&hold.id) {
            state.step_since.get_or_insert(now);
            state.last_activity = Some(now);
            t.pending_directory = false;
            t.sent += 1;
            hold.lane = t.sent;
        }
    }

    pub fn finished(
        &mut self,
        now: u64,
        hold: &Reservation,
        root: u64,
        result: Outcome,
        p: &Policy,
    ) -> bool {
        let Some(state) = self.models.get_mut(&hold.model) else {
            return false;
        };
        let mut changed = false;
        if hold.started.is_some() && state.current(hold) {
            match result {
                Outcome::Success => {
                    if hold.started > state.last_overload {
                        state.last_good = Some(now);
                    }
                    if hold.trial_step == Some(state.step) {
                        let trial = state.trials.get_mut(&hold.id).expect("validated trial");
                        // Evidence belongs to this sent lane. A slower
                        // sibling which hasn't completed proves nothing.
                        if trial.verified < hold.lane {
                            trial.verified = hold.lane;
                            trial.verified_since = Some(now);
                        }
                        if state.successes.len() < state.required_successes(p) {
                            state.successes.insert(root);
                        }
                        state.last_activity = Some(now);
                        changed = true;
                    }
                }
                Outcome::Overload | Outcome::Unavailable => {
                    if result == Outcome::Overload {
                        state.last_overload = Some(now);
                        state.overloads.push_back((now, hold.id.clone()));
                        if state.overloads.len() > MAX_ADAPTIVE_SAMPLES {
                            let (at, _) = state.overloads.pop_front().expect("sample over budget");
                            state.older_overloads.record(
                                at,
                                seconds(p.adaptive.slow_window_seconds),
                                false,
                            );
                        }
                    }
                    let reason = if result == Outcome::Overload {
                        Rejection::Overload
                    } else {
                        Rejection::Upstream
                    };
                    state.loss(now, &hold.id, true, false, reason, p);
                    changed = true;
                }
                Outcome::Failure | Outcome::Cancelled => {
                    if let Some(t) = state.trials.get_mut(&hold.id) {
                        // No valid terminal evidence. Do not consume one user
                        // after another trying to confirm the same account.
                        t.reject(now, Rejection::Trial, p);
                        state.bump(&hold.id);
                        state.allowance = state
                            .trials
                            .values()
                            .map(|t| t.verified)
                            .fold(0, usize::saturating_add)
                            .max(1);
                        state.reset_step();
                        changed = true;
                    }
                }
            }
        }
        if hold.trial_step.is_some() {
            state.release(&hold.id, hold.started.is_some());
        }
        changed
    }

    pub fn abandon(&mut self, hold: &Reservation) {
        if hold.trial_step.is_some() {
            if let Some(s) = self.models.get_mut(&hold.model) {
                s.release(&hold.id, hold.started.is_some());
            }
        }
    }

    pub fn evaluate(
        &mut self,
        now: u64,
        workers: &BTreeMap<String, Worker>,
        p: &Policy,
        pressure: Pressure,
        calendar: &Calendar,
        roster_changed: bool,
    ) -> bool {
        if roster_changed {
            for w in workers.values().filter(|w| w.working()) {
                for model in &w.models {
                    if !self.models.contains_key(model) {
                        self.models.insert(model.clone(), ModelState::default());
                    }
                }
            }
            self.reindex();
        }
        let mut changed = false;
        for (model, s) in &mut self.models {
            s.prune(now, p);
            if roster_changed {
                // Losing a qualified successor can remove sustainable
                // capacity even without a directory loss (e.g. a cooldown).
                // Stop new optional lanes only for the affected model.
                // This never creates a model-absence or transfer proof.
                let inventory = workers
                    .values()
                    .filter(|w| w.ready && w.handles(model))
                    .count();
                let lost = p.ceiling(inventory) < p.ceiling(s.inventory).min(calendar.requested);
                // Zero ready identities still means no successor. A brief
                // full pause must not unlock the first returning worker.
                let uncovered = inventory < p.groups();
                if s.since.is_none() && (lost || s.uncovered && !uncovered) {
                    s.uncovered = uncovered;
                    s.frozen_until = s
                        .frozen_until
                        .max(now.saturating_add(seconds(p.incident.quiet_seconds)));
                    changed = true;
                }
                s.inventory = inventory;
            }
            let adjusted = s.check_overload(now, workers, model, p);
            changed |= adjusted;
            let recovering = !s.trials.is_empty();
            if recovering {
                let allow_growth =
                    !pressure.metrics_missing && !pressure.shared_busy && s.overload_at.is_none();
                changed |= s.allocate(now, p, workers, model, calendar, allow_growth);
            }
            let previous = s.stable;
            if roster_changed || adjusted || recovering {
                s.refresh_capacity(workers, model, p);
            }
            if s.since.is_some() && (s.continuous || s.frozen_until > 0) {
                // Quiet time is measured from the latest relevant change,
                // not just from the first failure. Net-neutral handoffs and
                // unrelated model updates leave this clock untouched.
                let uncovered = calendar.forecast.first_gap_ms.is_some()
                    || workers
                        .values()
                        .filter(|w| w.ready && w.handles(model))
                        .take(p.groups())
                        .count()
                        < p.groups();
                if previous != s.stable || uncovered != s.uncovered {
                    s.uncovered = uncovered;
                    s.frozen_until = s
                        .frozen_until
                        .max(now.saturating_add(seconds(p.incident.quiet_seconds)));
                    changed = true;
                }
            }
            if s.since.is_some()
                && !s.missing()
                && !s.frozen(now)
                && !calendar
                    .scopes(model)
                    .any(|ids| s.scope_missing(ids.iter()))
            {
                s.since = None;
                s.frozen_until = 0;
                s.last_loss = None;
                s.baseline = 0;
                s.before.clear();
                s.missing_ids.clear();
                s.continuous = false;
                changed = true;
            }
        }
        changed
    }

    pub fn reprice(&mut self, workers: &BTreeMap<String, Worker>, p: &Policy) {
        for (model, s) in &mut self.models {
            s.refresh_capacity(workers, model, p);
        }
    }

    pub fn paused(&self, now: u64, model: &str) -> bool {
        self.models.get(model).is_some_and(|s| s.frozen(now))
    }

    pub fn any_open(&self) -> bool {
        self.models.values().any(|s| s.missing())
    }

    pub fn any_continuous(&self, now: u64) -> bool {
        self.models.values().any(|s| s.continuous && s.frozen(now))
    }

    pub fn continuous(&self, now: u64, model: &str) -> bool {
        self.models
            .get(model)
            .is_some_and(|s| s.continuous && s.frozen(now))
    }

    pub fn last_loss_ms(&self, model: &str) -> Option<u64> {
        self.models.get(model).and_then(|s| s.last_loss)
    }

    pub fn scoped_loss(&self, model: &str, allowed: &[String]) -> bool {
        let Some(s) = self.models.get(model) else {
            return false;
        };
        if allowed.is_empty() {
            return s.missing();
        }
        s.scope_missing(allowed.iter())
    }

    pub fn loss_for(&self, model: &str) -> bool {
        self.models.get(model).is_some_and(ModelState::missing)
    }

    pub fn next(&self, now: u64) -> Option<u64> {
        self.models
            .values()
            .flat_map(|s| [s.next_critical, Some(s.frozen_until)])
            .flatten()
            .filter(|t| *t > now)
            .min()
    }

    pub fn report(&self, now: u64) -> Vec<IncidentView> {
        self.models
            .iter()
            .filter(|(_, s)| {
                s.since.is_some()
                    || s.overload_at.is_some()
                    || !s.trials.is_empty()
                    || s.frozen(now)
            })
            .map(|(model, s)| IncidentView {
                model: model.clone(),
                since_ms: s.since,
                last_loss_ms: s.last_loss,
                baseline: s.baseline,
                stable: s.stable,
                continuous: s.continuous && s.frozen(now),
                overload: s.overload_at.is_some(),
                frozen: s.frozen(now),
                recovering: s.trials.len(),
                approved: s.allowance,
                step_successes: s.successes.len(),
                retry_at_ms: s.next_critical,
            })
            .collect()
    }

    pub fn restart(&mut self, workers: &BTreeMap<String, Worker>, p: &Policy) {
        self.reindex();
        for (model, s) in &mut self.models {
            s.refresh_capacity(workers, model, p);
            for trial in s.trials.values_mut() {
                trial.budget = 0;
                trial.inflight = 0;
                trial.sent = 0;
            }
            s.allowance = s
                .trials
                .values()
                .map(|t| t.verified)
                .fold(0, usize::saturating_add);
            s.reset_step();
        }
    }

    pub fn merge(&mut self, from: &str, to: &str) {
        for s in self.models.values_mut() {
            if let Some(epoch) = s.epochs.remove(from) {
                let current = s.epochs.entry(to.into()).or_default();
                *current = (*current).max(epoch);
            }
            if let Some(t) = s.trials.remove(from) {
                if let Some(other) = s.trials.get_mut(to) {
                    other.verified = 0;
                    other.verified_since = None;
                    other.blocked_until = other.blocked_until.max(t.blocked_until);
                    other.failures = other.failures.max(t.failures);
                    other.inflight += t.inflight;
                    other.sent += t.sent;
                    other.pending_directory |= t.pending_directory;
                    s.bump(to);
                    s.reset_step();
                } else {
                    s.trials.insert(to.into(), t);
                }
            }
            if s.missing_ids.remove(from) {
                s.missing_ids.insert(to.into());
            }
            for map in [&mut s.capacity, &mut s.before] {
                if let Some(n) = map.remove(from) {
                    let other = map.entry(to.into()).or_default();
                    *other = (*other).max(n);
                }
            }
            if let Some(at) = s.recent.remove(from) {
                let other = s.recent.entry(to.into()).or_default();
                *other = (*other).max(at);
            }
            if let Some(n) = s.penalty.remove(from) {
                let other = s.penalty.entry(to.into()).or_default();
                *other = (*other).max(n);
            }
            for (_, id) in &mut s.overloads {
                if id == from {
                    *id = to.into();
                }
            }
        }
    }
}
