//! Kiro's scheduled Claude cohort. All methods are synchronous and use the
//! caller's monotonic wall-clock projection. The pool serializes decisions
//! across services; no account locks or I/O are taken here.
//!
//! A seat owns its deadline; an identity owns its rest obligation. They must
//! not be conflated when a seat changes hands before its scheduled handoff.
mod admission;
mod calendar;
mod lifecycle;
mod load;
mod recovery;
mod report;

use crosslane_core::config::{
    AdaptiveMode, BurstConfig, ClaudeAdaptiveConfig, ClaudeConfig, IncidentConfig, RecoveryConfig,
    RotationConfig, ShortagePolicy, SizeMode, SustainedLoadConfig, SustainedLoadMode,
    UntaggedConfig, UntaggedMode, MAX_ADAPTIVE_SAMPLES,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use calendar::{Calendar, Seat};
use load::{DemandWindow, Load, Loan, Surge};
use recovery::Incidents;

const SECOND: u64 = 1_000;
const MINUTE: u64 = 60 * SECOND;
const DAY: u64 = 1440 * MINUTE;

fn seconds(n: u64) -> u64 {
    n.saturating_mul(SECOND)
}

fn minutes(n: u64) -> u64 {
    n.saturating_mul(MINUTE)
}

/// One row per upstream identity, even when several local IDs refer to it.
/// `active` includes pending reservations; only `sent` feeds load history.
#[derive(Debug, Clone)]
pub struct Member {
    pub id: String,
    pub models: Vec<String>,
    /// Still listed after losing the protected group. These are evidence
    /// against a loss incident only, never candidate or handoff capacity.
    pub retained_models: Vec<String>,
    pub domain: String,
    pub active: usize,
    pub sent: usize,
    /// False for a permanent departure, e.g. after a tag change.
    pub present: bool,
    /// A temporary pause does not reset the shift clock.
    pub eligible: bool,
    /// Confirmed credit protection/exhaustion. Release this seat without
    /// treating the directory as absent or waiting for a transient pause.
    pub credit_blocked: bool,
    /// Ephemeral service membership for handoffs only. Dispatch always
    /// revalidates the real service, key and account restriction.
    pub services: Vec<usize>,
    pub handoff_blocked: bool,
    /// A token rotation temporarily fences dispatch, without forfeiting an
    /// already approved grace period or moving its deadline.
    pub refreshing: bool,
    pub handoff_trials: Vec<String>,
    /// A trusted directory update can confirm a removed model or identity.
    /// Eligibility alone (e.g. a cooldown) never proves a model loss.
    pub lost: bool,
}

impl Default for Member {
    fn default() -> Self {
        Self {
            id: String::new(),
            models: Vec::new(),
            retained_models: Vec::new(),
            domain: String::new(),
            active: 0,
            sent: 0,
            present: true,
            eligible: true,
            credit_blocked: false,
            services: Vec::new(),
            handoff_blocked: false,
            refreshing: false,
            handoff_trials: Vec::new(),
            lost: true,
        }
    }
}

/// Only include demand from the protected group, never native GPT load.
#[derive(Debug, Default, Clone, Copy)]
pub struct Pressure {
    pub waiting: usize,
    pub diverted: usize,
    pub rejected: bool,
    pub shared_busy: bool,
    pub metrics_missing: bool,
    /// First inventory sweep is still collecting results. A prior approved
    /// rotation always takes precedence, including on process restart.
    pub bootstrap_pending: bool,
    pub retiring: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Standby,
    OnDuty,
    Draining,
    Resting,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standby => "standby",
            Self::OnDuty => "on_duty",
            Self::Draining => "draining",
            Self::Resting => "resting",
        }
    }
}

/// A read-only view. Ordinary is the *total*, including reservations.
/// Zero means no assignments, never unlimited. Stable excludes trial slots.
#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct MemberView {
    pub phase: Phase,
    pub deadline_ms: u64,
    pub original_deadline_ms: Option<u64>,
    pub rest_until_ms: u64,
    pub next_check_ms: u64,
    pub generation: u64,
    pub ordinary: usize,
    /// ETA only. Requires a separate, confirmed individual cooldown
    /// deadline and revalidation at wakeup. This is never an admission.
    pub after_cooldown: usize,
    pub stable: usize,
    pub active: usize,
    pub sent: usize,
    pub burst: bool,
    pub burst_last_resort: bool,
    pub hot: bool,
    pub watch: bool,
    pub loss: bool,
    pub frozen: bool,
    pub continuous: bool,
    pub trial: bool,
    pub excess_ms: u64,
    pub rarity: usize,
    pub reason: &'static str,
    pub short_mean: Option<f64>,
    pub full_ratio: Option<f64>,
    pub full_ms: u64,
    pub over_target_ms: u64,
    pub starts: usize,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct Report {
    pub inventory: usize,
    pub strict_ceiling: usize,
    pub emergency: bool,
    pub inventory_recovering: bool,
    pub effective_rest_minutes: u64,
    pub extended: usize,
    pub earliest_extension_end_ms: Option<u64>,
    pub last_holder_at_risk_ms: Option<u64>,
    pub reserve: usize,
    pub groups: usize,
    pub ceiling: usize,
    pub target: usize,
    pub requested: usize,
    pub on_duty: usize,
    pub available: usize,
    pub ordinary: usize,
    pub burst: usize,
    pub borrowed: usize,
    pub draining: usize,
    pub resting: usize,
    pub standby: usize,
    pub pressure: usize,
    pub required: usize,
    pub hard_limit: usize,
    pub first_gap: usize,
    pub first_gap_ms: Option<u64>,
    pub next_wake_ms: Option<u64>,
    pub active: usize,
    pub sent: usize,
    pub waiting: usize,
    pub forecast_reserve: usize,
    pub prebooked: usize,
    pub handoff_transition_pending: usize,
    pub over_budget_drains: usize,
    pub overdue_bursts: usize,
    pub triggered_overloads: usize,
    pub incidents: Vec<recovery::IncidentView>,
    pub batches: BTreeMap<u64, usize>,
    pub peak_100ms: usize,
    pub peak_500ms: usize,
    pub slow_p95: Option<usize>,
    pub fast_peak: usize,
    pub attempts_5s: usize,
    pub attempts_60s: usize,
    pub roots_5s: usize,
    pub roots_60s: usize,
    pub traffic_truncated: bool,
    pub occupancy_window_seconds: u64,
    pub occupancy_truncated: bool,
    pub occupancy_samples: usize,
    pub occupancy_mean_ms: Option<u64>,
    pub occupancy_p95_ms: Option<u64>,
    pub refused_recently: bool,
    pub covered: bool,
    pub missing_models: Vec<String>,
    pub next_shortage: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Only a complete, valid generation, never just response headers.
    Success,
    Cancelled,
    /// An actual upstream overload, never a local queue timeout.
    Overload,
    /// Confirmed access or availability error on this particular model.
    Unavailable,
    /// Other completed failure, not evidence of an entitlement change.
    Failure,
}

/// Lease-local proof of a reservation. A clone cannot start or finish a
/// second request; only the entry with this nonce owns resources.
#[derive(Debug, Clone)]
pub struct Permit {
    nonce: u64,
    root: Option<u64>,
}

#[derive(Debug, Clone)]
struct Reservation {
    id: String,
    model: String,
    generation: u64,
    model_epoch: u64,
    trial_step: Option<u64>,
    started: Option<u64>,
    lane: usize,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Extension {
    cutoff: u64,
    limit: usize,
}

/// Limits in force at a duty boundary when a config publication and
/// the inventory tick are separate transactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct ShiftBounds {
    grace_end: u64,
    limit: usize,
    rest_ms: u64,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Worker {
    present: bool,
    ready: bool,
    ready_since: u64,
    models: Vec<String>,
    // A stale catalogue cannot authorize sends. Keep only its previous
    // membership to recognize a real disappearance on the next refresh.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    stale_models: Vec<String>,
    domain: String,
    phase: Phase,
    generation: u64,
    start: u64,
    deadline: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    extension: Option<Extension>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    published: Option<ShiftBounds>,
    drain_since: u64,
    rest_until: u64,
    paused_since: Option<u64>,
    /// Re-evaluated from this reconciliation only. A trusted empty
    /// directory can justify relief before it authorizes any new group.
    #[serde(skip)]
    catalog_lost: bool,
    #[serde(skip)]
    services: Vec<usize>,
    #[serde(skip)]
    handoff_blocked: bool,
    #[serde(skip)]
    refreshing: bool,
    #[serde(skip)]
    handoff_trials: Vec<String>,
    /// Previous completed shifts, trimmed to the last 24 hours.
    shifts: VecDeque<(u64, u64)>,
    load: Load,
    loan: Option<Loan>,
    rearm_at: u64,
    extra: usize,
    /// If the last checkpoint was taken during a real call, do not
    /// resurrect an apparently empty account after an unclean restart.
    on_wire: bool,
    #[serde(skip)]
    active: usize,
    #[serde(skip)]
    sent: usize,
    /// Only a locally observed end may establish a pre-reconcile rest.
    /// Crash recovery always uses the more conservative restart boundary.
    #[serde(skip)]
    idle_since: u64,
    #[serde(skip)]
    seen: bool,
    #[serde(skip)]
    held: usize,
    #[serde(skip)]
    started: usize,
    #[serde(skip)]
    unique: BTreeSet<String>,
    /// Alias lookup is rebuilt only when the verified directory changes.
    #[serde(skip)]
    aliases: BTreeMap<String, Option<usize>>,
}

impl Worker {
    fn working(&self) -> bool {
        self.phase == Phase::OnDuty && self.ready
    }

    fn handles(&self, model: &str) -> bool {
        model.is_empty() || self.models.iter().any(|m| m == model)
    }

    fn can_join(&self) -> bool {
        self.phase == Phase::Standby && self.ready
    }

    fn set_sent(&mut self, now: u64, sent: usize) {
        if self.sent > 0 && sent == 0 {
            self.idle_since = now;
        }
        self.sent = sent;
        self.on_wire = sent > 0;
    }

    fn protected(&self) -> bool {
        self.held > 0
            || self.present && self.active > 0
            || matches!(self.phase, Phase::OnDuty | Phase::Draining)
    }

    fn regular(&self, policy: &Policy) -> usize {
        if self.working() {
            let regular = policy.base.saturating_add(self.extra).min(policy.hard);
            self.extension.map_or(regular, |e| regular.min(e.limit))
        } else {
            0
        }
    }

    fn reindex(&mut self) {
        self.aliases.clear();
        for (index, value) in self.models.iter().enumerate() {
            self.aliases
                .entry(crosslane_core::model_policy::model_key(value))
                .and_modify(|candidate| {
                    if candidate.is_some_and(|i| self.models[i] != *value) {
                        *candidate = None;
                    }
                })
                .or_insert(Some(index));
        }
    }

    /// Use exact aliases only. Version fallback is a separate, authorized
    /// route and must never open a blocked model through a sibling.
    fn actual_model<'a>(&'a self, model: &'a str) -> &'a str {
        if self.handles(model) {
            return model;
        }
        let key = crosslane_core::model_policy::model_key(model);
        match self.aliases.get(&key) {
            Some(Some(index)) => &self.models[*index],
            Some(None) => self
                .models
                .iter()
                .find(|m| m.eq_ignore_ascii_case(model))
                .map_or(model, String::as_str),
            None => model,
        }
    }
}

/// Only retain policy fields used by the synchronous controller. Do not
/// store a copy of service IDs, key IDs or failover credentials on disk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Policy {
    rotation: RotationConfig,
    adaptive: ClaudeAdaptiveConfig,
    load: SustainedLoadConfig,
    burst: BurstConfig,
    incident: IncidentConfig,
    recovery: RecoveryConfig,
    hold: bool,
    observing: bool,
    size_mode: SizeMode,
    fixed_size: usize,
    ratio: f64,
    auto: bool,
    hard: usize,
    base: usize,
    target: usize,
    min_size: usize,
    max_size: usize,
    baseline: usize,
    prewarm: usize,
    grow_ms: u64,
    shrink_ms: u64,
    inventory_ms: u64,
    pressure_ms: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self::new(&UntaggedConfig::default(), 0)
    }
}

impl Policy {
    fn new(cfg: &UntaggedConfig, global_max: usize) -> Self {
        let c = &cfg.claude;
        let adaptive = &c.adaptive;
        let hold = cfg.mode == UntaggedMode::Hold;
        let auto = !hold && adaptive.mode == AdaptiveMode::Auto;
        let hard = cfg.effective_hard_limit(global_max);
        let base = if auto {
            adaptive.min_limit.min(hard)
        } else {
            hard
        };
        Self {
            rotation: cfg.rotation.clone(),
            adaptive: adaptive.clone(),
            load: c.sustained_load.clone(),
            burst: c.burst.clone(),
            incident: c.incident.clone(),
            recovery: c.recovery.clone(),
            hold,
            observing: !cfg.executing(),
            size_mode: c.size_mode,
            fixed_size: c.fixed_size.unwrap_or_default(),
            ratio: c.active_ratio.unwrap_or_default(),
            auto,
            hard,
            base,
            target: c.target_concurrency.min(hard).max(1),
            min_size: c.min_size,
            max_size: if c.max_size == 0 {
                usize::MAX
            } else {
                c.max_size
            },
            baseline: if c.size_mode == SizeMode::Auto {
                c.baseline_concurrency
            } else {
                0
            },
            prewarm: if c.size_mode == SizeMode::Auto {
                c.prewarm_concurrency
            } else {
                0
            },
            grow_ms: seconds(c.grow_after_seconds),
            shrink_ms: minutes(c.shrink_after_minutes),
            inventory_ms: seconds(c.inventory_stable_seconds),
            pressure_ms: seconds(c.pressure_window_seconds),
        }
    }

    fn plan_changed(&self, old: &Self) -> bool {
        self.size_mode != old.size_mode
            || self.fixed_size != old.fixed_size
            || self.ratio != old.ratio
            || self.target != old.target
            || self.min_size != old.min_size
            || self.max_size != old.max_size
            || self.baseline > old.baseline
            || self.prewarm > old.prewarm
            || self.groups() != old.groups()
            || self.rotation.reserve_ratio != old.rotation.reserve_ratio
            || self.rotation.shortage_policy != old.rotation.shortage_policy
            || self.rotation.emergency_active_ratio != old.rotation.emergency_active_ratio
            || self.rotation.prefer_continuity != old.rotation.prefer_continuity
            || self.adaptive.target_utilization != old.adaptive.target_utilization
    }

    fn work_ms(&self) -> u64 {
        minutes(self.rotation.active_minutes).max(1)
    }

    fn rotation_ms(&self) -> u64 {
        minutes(self.rotation.handoff_interval_minutes()).max(1)
    }

    fn rest_ms(&self, c: &Calendar) -> u64 {
        let r = &self.rotation;
        if !c.emergency || !self.adaptive_rotation() {
            return minutes(r.rest_minutes);
        }
        let normal = r.rest_minutes.min(r.emergency_rest_minutes);
        if !r.prefer_continuity {
            return minutes(normal);
        }
        let floor = r.min_emergency_rest_minutes.min(normal);
        if c.inventory <= c.target || c.ceiling == 0 {
            return minutes(floor);
        }
        // Shorten only new rests, in proportion to the uncovered plan.
        // One full roster's worth of missing seats reaches the floor.
        let gap = c.requested.saturating_sub(c.ceiling).min(c.ceiling);
        let reduction = (u128::from(normal - floor) * gap as u128 / c.ceiling as u128) as u64;
        minutes(normal - reduction)
    }

    fn adaptive_rotation(&self) -> bool {
        self.rotation.shortage_policy == ShortagePolicy::Adaptive && !self.hold
    }

    fn return_delay(&self, calendar: &Calendar) -> u64 {
        self.rest_ms(calendar)
            .saturating_add(minutes(self.rotation.drain_budget_minutes))
            .saturating_add(minutes(self.rotation.prepare_minutes))
    }

    fn groups(&self) -> usize {
        self.rotation.groups()
    }

    fn reserve(&self, count: usize) -> usize {
        self.rotation.reserve(count)
    }

    fn ceiling(&self, count: usize) -> usize {
        ((count - self.reserve(count)) / self.groups()).min(self.max_size)
    }

    fn required(&self, pressure: usize) -> usize {
        self.adaptive.required(pressure)
    }

    fn requested(&self, count: usize, required: usize) -> usize {
        match self.size_mode {
            SizeMode::Fixed => self.fixed_size,
            SizeMode::Ratio => ((count as f64 * self.ratio).floor() as usize).max(1),
            SizeMode::Auto => {
                ClaudeConfig::auto_size(required, self.prewarm, self.target, self.min_size)
            }
        }
    }
}

/// A persisted rotation can be handed to a new owner only after the old
/// process has fenced its sends. Call `restart` before the first reconcile.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Rotation {
    now: u64,
    workers: BTreeMap<String, Worker>,
    seats: Vec<Seat>,
    calendar: Calendar,
    faults: Incidents,
    demand: DemandWindow,
    surge: Surge,
    nonce: u64,
    retiring: bool,
    #[serde(default)]
    policy: Policy,
    #[serde(skip)]
    reservations: BTreeMap<u64, Reservation>,
    #[serde(skip)]
    pressure: Pressure,
    #[serde(skip)]
    next_wake: Option<u64>,
    #[serde(skip)]
    dirty: bool,
}

impl Rotation {
    /// Advance the calendar using a single, deduplicated identity snapshot.
    /// The return value marks a durable transition (separate from periodic
    /// checkpoints of rolling metrics).
    pub fn reconcile(
        &mut self,
        now_ms: u64,
        cfg: &UntaggedConfig,
        global_max: usize,
        members: &[Member],
        pressure: Pressure,
    ) -> bool {
        self.now = self.now.max(now_ms);
        let now = self.now;
        let p = Policy::new(cfg, global_max);
        let changed = self.policy != p;
        if changed {
            self.tighten_policy(now, Some(&p));
        }
        let plan_changed = p.plan_changed(&self.policy);
        // A later freeze must use the roster already approved at the mode
        // boundary. Neither a reconfiguration nor retirement restarts sizing.
        if self.calendar.provisioning
            && (plan_changed || p.hold != self.policy.hold || pressure.retiring)
        {
            self.calendar.provisioning = false;
            self.dirty = true;
        }
        if p.work_ms() != self.policy.work_ms() || p.rotation_ms() != self.policy.rotation_ms() {
            self.rephase_handoffs();
        }
        // Extra lanes are relative to the floor. A higher configured
        // floor absorbs an already approved lane before adding capacity.
        if p.base > self.policy.base {
            let increase = p.base - self.policy.base;
            for w in self.workers.values_mut() {
                w.extra = w.extra.saturating_sub(increase);
            }
        }
        let previous_base = self.policy.base;
        self.policy = p;
        self.retiring = pressure.retiring;
        self.pressure = pressure;
        let inventory_changed = self.sync_members(members, changed);
        self.dirty |= inventory_changed || changed;
        let mut overdue = false;
        for w in self.workers.values_mut() {
            if let Some(loan) = w.loan.as_mut().filter(|l| l.sent && !l.reviewed) {
                if now.saturating_sub(loan.since) >= seconds(self.policy.burst.max_busy_seconds) {
                    loan.reviewed = true;
                    overdue = true;
                }
            }
        }
        self.demand.record(now, self.committed(), pressure);
        if changed || overdue || self.demand.next <= now {
            self.demand.sample(now, &self.policy, self.ordinary());
        }
        self.rotate(
            plan_changed,
            inventory_changed || changed || overdue,
            previous_base,
        );
        self.calendar.pending = false;
        self.dirty |= self.faults.evaluate(
            now,
            &self.workers,
            &self.policy,
            pressure,
            &self.calendar,
            changed || self.dirty,
        );
        self.adjust();
        self.surge
            .update(now, &mut self.workers, &self.policy, pressure.waiting);
        self.schedule_wake();
        std::mem::take(&mut self.dirty)
    }

    fn sync_members(&mut self, members: &[Member], settings_changed: bool) -> bool {
        let now = self.now;
        let p = &self.policy;
        let rest = self.calendar.last_rest_ms;
        let mut changed = false;
        let mut withdrawals = BTreeSet::new();
        for w in self.workers.values_mut() {
            w.seen = false;
        }
        for m in members {
            // Omission of a previous participant is a withdrawal, not
            // evidence that an upstream model has disappeared.
            if !m.present && !self.workers.contains_key(&m.id) {
                continue;
            }
            let w = if let Some(w) = self.workers.get_mut(&m.id) {
                w
            } else {
                self.workers.entry(m.id.clone()).or_default()
            };
            let present = m.present && !w.seen;
            // Keep the exact remaining models for incident accounting. A GPT
            // sibling alone cannot occupy an adaptive Claude seat after every
            // Claude model was explicitly rejected.
            let catalog_lost = present
                && m.lost
                && (m.models.is_empty()
                    || (p.adaptive_rotation()
                        && !m.models.iter().any(|id| crate::catalog::is_claude(id))));
            let ready =
                present && m.eligible && !m.credit_blocked && !m.models.is_empty() && !catalog_lost;
            let duty = w.phase == Phase::OnDuty;
            if duty && m.credit_blocked && !self.retiring {
                withdrawals.insert(m.id.as_str());
            }
            let before = w.ready;
            if w.services != m.services
                || w.handoff_blocked != m.handoff_blocked
                || w.refreshing != m.refreshing
                || w.handoff_trials != m.handoff_trials
            {
                w.services.clone_from(&m.services);
                w.handoff_blocked = m.handoff_blocked;
                w.refreshing = m.refreshing;
                w.handoff_trials.clone_from(&m.handoff_trials);
                changed = true;
            }
            changed |= w.catalog_lost != catalog_lost;
            w.catalog_lost = catalog_lost;
            let catalog_changed = w.models != m.models;
            let resolving_stale = !w.stale_models.is_empty() && (m.lost || !present || ready);
            if w.present != present
                || before != ready
                || catalog_changed
                || resolving_stale
                || w.domain != m.domain
            {
                changed = true;
                // A temporary pause can coincide with an independent update
                // to the verified catalogue. Compare exact model membership
                // even if the identity was already paused, and never treat a
                // pause with the same catalogue as a model disappearance.
                if w.present
                    && m.lost
                    && !w.seen
                    && (!present || catalog_changed || resolving_stale)
                {
                    let all_lost = !present || m.models.is_empty();
                    let repeated = duty
                        && self.seats.iter().any(|s| {
                            s.holder.as_ref() == Some(&m.id)
                                && s.last_relief.is_some_and(|t| {
                                    now.saturating_sub(t)
                                        < seconds(p.incident.relief_recheck_seconds)
                                })
                        });
                    if repeated && all_lost {
                        self.calendar.pause(&m.id, &w.domain, None, now, p);
                    }
                    let previous = if resolving_stale {
                        &w.stale_models
                    } else {
                        &w.models
                    };
                    for model in previous {
                        if (all_lost || !m.models.contains(model))
                            && !m.retained_models.contains(model)
                        {
                            if repeated && !all_lost {
                                self.calendar.pause(&m.id, &w.domain, Some(model), now, p);
                            }
                            self.faults.loss(now, &m.id, model, duty, repeated, p);
                        }
                    }
                }
                if ready {
                    for model in &m.models {
                        if !before || !w.handles(model) {
                            self.faults.returned(&m.id, model);
                        }
                    }
                }
                if !ready && before {
                    w.generation = w.generation.saturating_add(1);
                    if duty {
                        w.paused_since.get_or_insert(now);
                    }
                }
                if ready && !before {
                    w.ready_since = now;
                    w.paused_since = None;
                }
                w.domain.clone_from(&m.domain);
                if resolving_stale {
                    w.stale_models.clear();
                }
                if catalog_changed {
                    if present && !m.lost && m.models.is_empty() {
                        w.stale_models = std::mem::take(&mut w.models);
                    }
                    w.models.clone_from(&m.models);
                    w.reindex();
                }
                w.present = present;
                w.ready = ready;
            }
            changed |= p.rotation.allow_shift_extension
                && w.phase == Phase::Standby
                && w.active != 0
                && m.active == 0
                && w.held == 0;
            w.active = m.active.max(w.held);
            w.set_sent(now, m.sent.max(w.started));
            w.active = w.active.max(w.sent);
            w.seen = true;
        }
        for w in self.workers.values_mut() {
            if !w.seen {
                if w.present {
                    changed = true;
                    w.present = false;
                    w.stale_models.clear();
                    w.ready = false;
                    w.generation = w.generation.saturating_add(1);
                }
                w.set_sent(now, w.started);
                w.active = w.held;
            }
            changed |= w.tick(now, rest);
            if settings_changed {
                w.extra = w.extra.min(p.hard.saturating_sub(p.base));
            }
            if self.pressure.metrics_missing {
                w.load.gap(now);
            } else {
                w.load.record(now, w.sent, p);
                if w.load.next <= now || settings_changed {
                    changed |= w.load.evaluate(now, p);
                }
            }
        }
        if !withdrawals.is_empty() {
            self.withdraw(&withdrawals);
            changed = true;
        }
        changed
    }

    pub fn has_continuous_loss(&self, model: &str) -> bool {
        self.faults
            .continuous(self.now, self.faults.canonical(model))
    }

    fn committed(&self) -> usize {
        self.workers
            .values()
            .filter(|w| w.working() || self.policy.observing && w.ready)
            .map(|w| w.sent)
            .fold(0, usize::saturating_add)
    }

    fn ordinary(&self) -> usize {
        self.workers
            .values()
            .map(|w| w.regular(&self.policy))
            .fold(0, usize::saturating_add)
    }

    fn adjust(&mut self) {
        let now = self.now;
        let p = &self.policy;
        if self.retiring
            || !p.auto
            || !self.demand.reliable
            || self.pressure.metrics_missing
            || self.pressure.shared_busy
            || self
                .demand
                .last_change_ms
                .is_some_and(|at| at >= self.demand.sampled_at)
        {
            self.demand.low_since = None;
            return;
        }
        let actual = self.ordinary();
        let count = self.workers.values().filter(|w| w.working()).count();
        let goal = p
            .required(self.demand.measured.max(p.baseline))
            .max(count.saturating_mul(p.base))
            .min(count.saturating_mul(p.hard));
        let step = ((count as f64 * p.adaptive.scale_step_ratio).ceil() as usize).max(1);
        let interval = seconds(p.adaptive.scale_up_interval_seconds);
        let due = self
            .demand
            .last_scale_ms
            .is_none_or(|at| now.saturating_sub(at) >= interval);
        let mut delta = 0;
        if actual < goal && due && self.demand.saturated {
            // Level first, then convert existing loans to ordinary capacity
            // before granting another identity a fresh third lane.
            let mut order: Vec<_> = self
                .workers
                .iter()
                .filter(|(id, w)| {
                    w.working()
                        && w.extension.is_none()
                        && w.regular(p) < p.hard
                        && !w.load.guarded(p)
                        && w.models
                            .iter()
                            .all(|m| !self.faults.paused(now, m) && !self.faults.is_trial(id, m))
                })
                .map(|(id, w)| (w.extra, w.loan.is_none(), w.load.excess_ms, id.clone()))
                .collect();
            order.sort_unstable();
            for (_, _, _, id) in order.into_iter().take(step.min(goal - actual)) {
                self.workers.get_mut(&id).expect("selected worker").extra += 1;
                delta += 1;
            }
        }
        if actual > goal
            && self.demand.slow.is_some()
            && self.pressure.waiting == 0
            && self.pressure.diverted == 0
            && !self.demand.refused(now, p)
            && !self.faults.any_open()
            && !self.faults.any_continuous(now)
        {
            let low = self.demand.low_since.get_or_insert(now);
            if due && now.saturating_sub(*low) >= seconds(p.adaptive.scale_down_after_seconds) {
                let mut order: Vec<_> = self
                    .workers
                    .values_mut()
                    .filter(|w| w.working() && w.extra > 0 && w.active < w.regular(p))
                    .collect();
                order.sort_unstable_by_key(|w| (std::cmp::Reverse(w.extra), w.active));
                for w in order.into_iter().take(step.min(actual - goal)) {
                    w.extra -= 1;
                    delta += 1;
                }
            }
        } else {
            self.demand.low_since = None;
        }
        if delta != 0 {
            self.demand.last_scale_ms = Some(now);
            self.faults.reprice(&self.workers, p);
            self.dirty = true;
        }
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::strict_rotation;
