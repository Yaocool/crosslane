//! Authority for one service / key / failover rule. The grace clock belongs
//! to that whole scope. Demand, verified recovery and elective relief are
//! kept separately for each concrete source model.
use super::{
    coverage::Claim, ms, Attempt, Outcome, Target, TransferDecision, TransferInput, TransferPath,
};
use crate::catalog::ProofStatus;
use crosslane_core::config::{
    FailoverConfig, FailoverQualityConfig, FailoverWhen, PartialFailoverConfig, PartialMode,
    PartialTrigger, UntaggedConfig, UntaggedMode,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Authority {
    pub proof: crate::catalog::Proof,
    #[serde(default)]
    pub group_status: ProofStatus,
    pub rule: String,
    pub service: String,
    pub key: String,
    pub target: String,
    pub scope_version: u64,
    pub activated_ms: u64,
    quality_approved_ms: u64,
    #[serde(default)]
    quality_until_ms: Option<u64>,
    pub models: BTreeMap<String, Source>,
    #[serde(default)]
    authorized_sources: Vec<String>,
    pub opened_ms: Option<u64>,
    pub grace_until_ms: Option<u64>,
    pub epoch: u64,
    #[serde(default)]
    pub binding: u64,
    pub allow_probe: bool,
    quality: Option<FailoverQualityConfig>,
    // A member or authority change cannot turn a smaller set of identities
    // into new evidence of an outage.
    proof_after_ms: u64,
    proof_finished_ms: Option<u64>,
    contradicted: bool,
    require_positive: bool,
    had_positive: bool,
    proof_was_absent: bool,
    resume: Option<PartialFailoverConfig>,
    recovery_stable_seconds: u64,
    first_positive_ms: Option<u64>,
    grace_expired: bool,
    pub enabled: bool,
    explicitly_disabled: bool,
    // Keep watching a displaced automatic selector without retaining its
    // incident, grace or authority to send. Recheck the binding on return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadowed_model: Option<String>,
    reactivated_ms: Option<u64>,
    pub prior_full: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Source {
    #[serde(skip)]
    pub claim: Claim,
    pub stable_capacity: usize,
    pub demand: usize,
    pub capacity: usize,
    pub free: usize,
    pub pinned: usize,
    pub path: Option<TransferPath>,
    pub reason: String,
    pub approval: String,
    pub approved: bool,
    pub last_decision_ms: Option<u64>,
    pub last_class: Option<(String, bool)>,
    pub remaining: usize,
    pub gap: usize,
    pub extra: usize,
    pub impaired: bool,
    // Partial incidents can start and end independently for sibling
    // models sharing a rule. A healthy sibling cannot reapprove a probe.
    #[serde(default)]
    probe_approved: Option<bool>,
    #[serde(default)]
    pub retry_at_ms: u64,
    #[serde(default)]
    pub incident_ms: Option<u64>,
    #[serde(default)]
    pub first_success_ms: Option<u64>,
    #[serde(default)]
    pub last_send_ms: Option<u64>,
    #[serde(default)]
    pub last_success_ms: Option<u64>,
    #[serde(default)]
    pub first_available_ms: Option<u64>,
    #[serde(default)]
    pub return_send_ms: Option<u64>,
    #[serde(default)]
    pub return_success_ms: Option<u64>,
    #[serde(default)]
    available_targets: usize,
    // Do not persist a second copy of the account inventory. A targeted
    // dispatch may narrow the candidate set to one account for this user.
    #[serde(skip)]
    target_inventory: Option<Arc<Vec<String>>>,
    #[serde(skip)]
    background_inventory: bool,
    #[serde(default)]
    incident_quiet_ms: Option<u64>,
    pub restored_ms: Option<u64>,
    baseline: usize,
    baseline_demand: usize,
    recent: VecDeque<(u64, usize)>,
    stable_since_ms: Option<u64>,
    coverage_since_ms: Option<u64>,
    pub covered: bool,
    healthy_since_ms: Option<u64>,
    last_failure_ms: Option<u64>,
    idle_coverage_ms: Option<u64>,
    resume_since_ms: Option<u64>,
    pressure_since_ms: Option<u64>,
    quiet_since_ms: Option<u64>,
    rearm_ms: u64,
    step_ms: Option<u64>,
    after_reduction: bool,
    prior_capacity: usize,
}

impl TransferInput {
    pub(super) fn shortage_allowed(&self, rule: &FailoverConfig) -> bool {
        self.capacity_shortage
            && self.proof.status == ProofStatus::Present
            && (1..=self.proof.scope_size).contains(&self.proof.confirmed)
            && rule.partial.mode != PartialMode::Off
            && rule
                .partial
                .triggers
                .contains(&PartialTrigger::CapacityShortage)
            && (self.capacity > 0 || rule.partial.allow_zero_on_duty)
            && self.demand.saturating_sub(self.temporary) > self.capacity
    }
}

impl Authority {
    fn sources<'a>(input: &'a TransferInput, rule: &'a FailoverConfig) -> &'a [String] {
        if input.authorized_sources.is_empty() && !rule.claude_wildcard() {
            &rule.source_models
        } else {
            &input.authorized_sources
        }
    }

    pub(super) fn retain_source(&mut self, model: &str) {
        self.authorized_sources.retain(|m| m == model);
    }

    pub(super) fn tracks_model(&self, model: &str) -> bool {
        self.models.contains_key(model) || self.shadowed_model.as_deref() == Some(model)
    }

    pub fn new(input: &TransferInput, rule: &FailoverConfig, now: u64) -> Self {
        Self {
            rule: rule.name.clone(),
            service: input.attempt.service.clone(),
            key: input.attempt.key.clone(),
            target: input.target.clone(),
            authorized_sources: Self::sources(input, rule).to_owned(),
            scope_version: input.scope_version,
            activated_ms: now,
            quality_approved_ms: now,
            quality_until_ms: Some(now.saturating_add(ms(rule.partial.quality_window_seconds))),
            enabled: true,
            prior_full: rule.when == FailoverWhen::ClaudeGroupEmpty,
            allow_probe: rule.allow_recovery_probe,
            quality: rule.quality.clone(),
            ..Self::default()
        }
    }

    fn change(&mut self) {
        self.epoch = self.epoch.saturating_add(1);
    }

    // A larger rolling window may admit more comparative observations,
    // but cannot extend the initial acceptance of a target without samples.
    pub fn quality_deadline(&self, window: u64) -> u64 {
        self.quality_approved_ms
            .saturating_add(window)
            .min(self.quality_until_ms.unwrap_or(u64::MAX))
    }

    fn tighten_quality(&mut self, rule: &FailoverConfig) {
        let end = self.quality_deadline(ms(rule.partial.quality_window_seconds));
        if self.quality_until_ms != Some(end) {
            self.quality_until_ms = Some(end);
            self.change();
        }
    }

    pub fn probe_allowed(&self, model: &str) -> bool {
        self.allow_probe && self.models.get(model).and_then(|s| s.probe_approved) != Some(false)
    }

    fn revoke_probe(&mut self) {
        if self.allow_probe {
            self.allow_probe = false;
            for model in self.models.values_mut() {
                model.probe_approved = Some(false);
            }
            self.change();
        }
    }

    /// Revoke immediately on reload or unsafe time. Never preserve an unspent
    /// grace interval across an authorization change.
    pub fn invalidate(&mut self, now: u64, explicitly_disabled: bool) {
        self.enabled = false;
        self.explicitly_disabled = explicitly_disabled;
        self.shadowed_model = None;
        self.reactivated_ms = None;
        self.proof_after_ms = now;
        self.grace_until_ms = None;
        self.opened_ms = None;
        self.require_positive = true;
        self.models.clear();
        self.change();
    }

    pub fn needs_invalidation(&self) -> bool {
        self.enabled || self.explicitly_disabled || self.reactivated_ms.is_some()
    }

    pub fn reload(&mut self, cfg: &UntaggedConfig, now: u64) {
        for source in self.models.values_mut() {
            if source.claim.stale(now) {
                source.reset_recovery();
                source.claim = Claim::default();
            }
        }
        let rule = cfg
            .claude
            .failover
            .iter()
            .find(|r| r.name == self.rule && r.enabled);
        let eligible = rule.filter(|r| {
            cfg.executing()
                && r.service_ids.contains(&self.service)
                && r.api_key_ids.contains(&self.key)
        });
        if let Some(rule) = eligible {
            if self.enabled {
                self.tighten_quality(rule);
                if !rule.allow_recovery_probe {
                    self.revoke_probe();
                }
                self.expire(now, rule);
            } else if self.explicitly_disabled && self.reactivated_ms.is_none() {
                self.reactivated_ms = Some(now);
                self.change();
            }
        } else if self.enabled
            || self.shadowed_model.is_some()
            || self.reactivated_ms.is_some()
            || (rule.is_none() && !self.explicitly_disabled)
        {
            // Merely dropping a service/key, editing account tags, or going
            // through observe mode is not approval of a pure-GPT scope.
            self.invalidate(now, rule.is_none());
        }
    }

    pub fn restart(&mut self) {
        // Downtime is neither confirmed success nor continuous pressure.
        for source in self.models.values_mut() {
            source.reset_recovery();
            source.incident_quiet_ms = None;
            source.target_inventory = None;
            source.background_inventory = false;
            source.claim = Claim::default();
            source.clear_extra();
        }
    }

    pub fn expire(&mut self, now: u64, rule: &FailoverConfig) {
        if let (Some(first), Some(old)) = (self.first_positive_ms, self.grace_until_ms) {
            let next = old.min(first.saturating_add(ms(rule.recovery_grace_seconds)));
            if next < old {
                self.grace_until_ms = Some(next);
                self.change();
            }
            if !self.grace_expired && now >= next {
                self.grace_expired = true;
                self.change();
            }
        }
    }

    /// Post-grace overflow needs *both* the permission granted before the
    /// incident and the policy in force when the request is dispatched.
    pub fn resume_rule(&self, rule: &FailoverConfig) -> Option<FailoverConfig> {
        let old = self.resume.as_ref()?;
        let mut bounded = rule.clone();
        let p = &mut bounded.partial;
        p.max_inflight = p.max_inflight.min(old.max_inflight);
        p.max_share = p.max_share.min(old.max_share);
        p.safe_on_hold &= old.safe_on_hold;
        p.allow_zero_on_duty &= old.allow_zero_on_duty;
        p.triggers.retain(|trigger| old.triggers.contains(trigger));
        p.request_classes
            .retain(|class| old.request_classes.contains(class));
        p.min_quality_samples = p.min_quality_samples.max(old.min_quality_samples);
        p.quality_window_seconds = p.quality_window_seconds.min(old.quality_window_seconds);
        p.max_extra_cost_ratio = p.max_extra_cost_ratio.min(old.max_extra_cost_ratio);
        Some(bounded)
    }

    /// Update authoritative evidence even in the absence of client traffic.
    /// Catalog::proof applies the two independent, complete rounds. Neither
    /// occupancy nor a local 503 is allowed to synthesize that proof.
    pub fn observe(
        &mut self,
        cfg: &UntaggedConfig,
        rule: &FailoverConfig,
        input: &TransferInput,
        now: u64,
    ) -> Result<TransferPath, &'static str> {
        let proof = &input.proof;
        let full_enabled = rule.when == FailoverWhen::ClaudeGroupEmpty;
        if self.scope_version != input.scope_version
            || self.target != input.target
            || self.authorized_sources != Self::sources(input, rule)
            || self.prior_full != full_enabled
            || !self.enabled
        {
            let epoch = self.epoch.saturating_add(1);
            // The last Claude identity can leave an otherwise active pool.
            // The built-in policy may bootstrap the new membership from
            // two complete scans *after* this change. Manual approvals
            // still require a new positive unless explicitly re-enabled.
            let fresh_inventory = rule.automatic
                && self.enabled
                && self.scope_version != input.scope_version
                && self.target == input.target;
            let restored_selector = rule.automatic
                && self.shadowed_model.as_ref() == Some(&input.attempt.model)
                && self.scope_version == input.scope_version
                && self.target == input.target;
            let explicit_empty_start = rule.allow_empty_start
                && (fresh_inventory
                    || restored_selector
                    || (!self.enabled && self.explicitly_disabled));
            let earliest = self.reactivated_ms.unwrap_or(now);
            // An account/tag edit invalidates samples, but never refreshes
            // the TTL of the operator's earlier quality acceptance.
            let same_approval = self.quality == rule.quality
                && self.target == input.target
                && !self.explicitly_disabled;
            let mut next = Self::new(input, rule, now);
            if same_approval {
                next.quality_approved_ms = self.quality_approved_ms;
                next.quality_until_ms = self.quality_until_ms;
            }
            *self = next;
            self.epoch = epoch;
            self.binding = epoch;
            self.require_positive = !explicit_empty_start;
            self.proof_after_ms = earliest;
        }
        self.proof.clone_from(proof);
        self.group_status = input.group_status;
        if !rule.allow_recovery_probe {
            self.revoke_probe();
        }
        let previous_probe = self.allow_probe;
        if self.quality != rule.quality {
            self.quality.clone_from(&rule.quality);
            self.activated_ms = now;
            self.quality_approved_ms = now;
            self.quality_until_ms =
                Some(now.saturating_add(ms(rule.partial.quality_window_seconds)));
            self.resume = None;
            self.restart();
            self.change();
        }
        self.tighten_quality(rule);
        let complete = proof.scope_size != 0 && proof.confirmed == proof.scope_size;
        let present = proof.status == ProofStatus::Present;
        if present
            && (!self.require_positive
                || proof
                    .last_positive_ms
                    .is_some_and(|t| t >= self.proof_after_ms))
        {
            if !self.had_positive || self.require_positive {
                self.change();
            }
            self.had_positive = true;
            self.require_positive = false;
            if proof
                .last_positive_ms
                .is_some_and(|t| t >= self.proof_after_ms)
            {
                self.contradicted = false;
            }
        }
        let absent = full_enabled
            && complete
            && proof.status == ProofStatus::Absent
            && !self.require_positive
            && (self.had_positive || proof.seen_claude || rule.allow_empty_start)
            && proof
                .started_ms
                .zip(proof.finished_ms)
                .is_some_and(|(start, end)| {
                    start >= self.proof_after_ms && start <= end && end <= now
                })
            && proof.valid_until_ms.is_some_and(|t| t > now);
        if absent {
            self.proof_finished_ms = proof.finished_ms;
            self.contradicted = false;
        }
        let beginning = absent && !self.proof_was_absent;
        if beginning {
            if self.opened_ms.is_none() {
                self.opened_ms = Some(now);
                self.resume = (rule.partial.permits_resume() && rule.approved_quality().is_some())
                    .then(|| rule.partial.clone());
                self.recovery_stable_seconds = rule.recovery_stable_seconds;
                self.allow_probe &= rule.allow_recovery_probe;
                // Wildcard permissions are checked on each concrete request.
                // Never create a synthetic "*" incident or let an unused
                // model hold up recovery of the rest of the group.
                self.models.retain(|name, _| {
                    rule.matches_source(name)
                        && (rule.claude_wildcard() || self.authorized_sources.contains(name))
                });
                if rule.automatic {
                    self.models.entry(input.attempt.model.clone()).or_default();
                } else {
                    for name in self
                        .authorized_sources
                        .iter()
                        .filter(|m| rule.matches_source(m))
                    {
                        self.models.entry(name.clone()).or_default();
                    }
                }
                for state in self.models.values_mut() {
                    state.baseline_demand = state.peak(now);
                    state.incident_ms.get_or_insert(now);
                    state.incident_quiet_ms = None;
                }
            }
            for state in self.models.values_mut() {
                state.reset_recovery();
                state.restored_ms = None;
                state.clear_extra();
            }
        }
        if self.proof_was_absent != absent {
            self.proof_was_absent = absent;
            self.change();
        }
        if let Some(opened) = self.opened_ms {
            // The proof is shared by all source models. A broken scope
            // interrupts *every* stability window even if only one model
            // was requested during this dip. Keep the grace deadline.
            if !present || !complete {
                for model in self.models.values_mut() {
                    model.reset_recovery();
                }
            }
            // Positive evidence is acted on immediately even if the rest of
            // the directory scan is still incomplete.
            if self.first_positive_ms.is_none()
                && (present || proof.last_positive_ms.is_some_and(|t| t >= opened))
            {
                let first = proof
                    .first_positive_ms
                    .or(proof.last_positive_ms)
                    .unwrap_or(now)
                    .clamp(opened.min(now), now);
                self.first_positive_ms = Some(first);
                self.grace_until_ms = Some(first.saturating_add(ms(rule.recovery_grace_seconds)));
                self.change();
            }
            if self.resume.is_some()
                && (!rule.partial.permits_resume() || rule.approved_quality().is_none())
            {
                self.resume = None;
                self.change();
            }
            self.expire(now, rule);
            if !self.models.contains_key(&input.attempt.model) {
                if !rule.automatic
                    || (!rule.claude_wildcard()
                        && !self.authorized_sources.contains(&input.attempt.model))
                {
                    return Err("source_not_in_incident");
                }
                self.models
                    .entry(input.attempt.model.clone())
                    .or_default()
                    .incident_ms = Some(opened);
            }
        } else if input.member_loss || input.sustained_load || input.frozen || input.shared_failure
        {
            self.allow_probe &= rule.allow_recovery_probe;
        } else {
            self.allow_probe = rule.allow_recovery_probe;
        }

        let stable_seconds = self
            .recovery_stable_seconds
            .max(rule.recovery_stable_seconds);
        let model = self.models.entry(input.attempt.model.clone()).or_default();
        // A failed model does not suspend unrelated models listed in the
        // same rule. Keep the deadline after a quick capacity replacement.
        if let Some(at) = input.last_loss_ms {
            model.retry_at_ms = model
                .retry_at_ms
                .max(at.saturating_add(ms(cfg.claude.incident.retry_freeze_seconds)));
        }
        model.sample(input, now, self.opened_ms.is_some());
        if self.opened_ms.is_none() {
            model.observe_incident(input, rule, now);
        }
        model.probe_approved = Some(if model.impaired || model.incident_ms.is_some() {
            model.probe_approved.unwrap_or(previous_probe) && rule.allow_recovery_probe
        } else {
            rule.allow_recovery_probe
        });
        if self.opened_ms.is_some() {
            if !present || !complete || input.stable_capacity == 0 {
                model.reset_recovery();
            } else if model.recovered(input, stable_seconds, now) && model.restored_ms.is_none() {
                model.restored_ms = Some(now);
                self.change();
            }
        }
        if self.opened_ms.is_some()
            && !self.models.is_empty()
            && self.models.values().all(|s| {
                s.covered
                    || (self.grace_expired
                        && s.idle_coverage_ms
                            .is_some_and(|at| now.saturating_sub(at) >= ms(stable_seconds)))
            })
        {
            self.opened_ms = None;
            self.first_positive_ms = None;
            self.grace_until_ms = None;
            self.grace_expired = false;
            for source in self.models.values_mut() {
                source.close_incident();
            }
            self.change();
            return Err("incident_closed");
        }
        let model = &self.models[&input.attempt.model];
        // Only a real deficit with a currently verified exact source can use
        // this independent permission during discovery. It cannot establish
        // absence, reopen a full incident or authorize elective diversion.
        let shortage = self.opened_ms.is_none() && input.shortage_allowed(rule);
        if self.contradicted
            || ((!complete || self.require_positive) && !shortage)
            || proof.status == ProofStatus::Unknown
        {
            return Err("unverified_scope");
        }
        if absent {
            return Ok(TransferPath::Full);
        }
        if self.opened_ms.is_some() {
            if model.restored_ms.is_some() {
                if rule.automatic && input.shortage_allowed(rule) {
                    return Ok(TransferPath::Partial);
                }
                return Err("already_restored");
            }
            if self.grace_until_ms.is_some_and(|end| now < end) {
                return Ok(TransferPath::Grace);
            }
            let resume = model
                .resume_since_ms
                .zip(self.grace_until_ms)
                .is_some_and(|(ready, end)| input.arrived_ms >= ready.max(end));
            // A brief return of the directory alone is insufficient. Wait
            // for proven source success and apply the intersection of old
            // and current trigger permissions, even on a live policy edit.
            let authorized = self.resume.as_ref().is_some_and(|old| {
                let member = input.member_loss
                    && model.baseline > input.stable_capacity
                    && old.triggers.contains(&PartialTrigger::MemberLoss)
                    && rule.partial.triggers.contains(&PartialTrigger::MemberLoss);
                let shortage = input.shortage_allowed(rule)
                    && old.triggers.contains(&PartialTrigger::CapacityShortage);
                member || shortage
            });
            if authorized && resume && present && input.stable_capacity > 0 {
                return Ok(TransferPath::Resume);
            }
            return Err("recovery_not_authorized");
        }
        if !present {
            return Err("absent_unconfirmed");
        }
        Ok(TransferPath::Partial)
    }

    pub fn source_result(&mut self, attempt: &Attempt, outcome: Outcome, start: u64, now: u64) {
        if start < self.activated_ms {
            return;
        }
        let Some(source) = self.models.get_mut(&attempt.model) else {
            return;
        };
        if outcome == Outcome::Success {
            source.last_success_ms = Some(now);
            if source.return_send_ms.is_some_and(|at| start >= at) {
                source.return_success_ms.get_or_insert(now);
            }
        }
        if matches!(
            outcome,
            Outcome::Capacity { .. } | Outcome::Shared { .. } | Outcome::Failure
        ) {
            source.incident_quiet_ms = None;
        }
        if outcome == Outcome::Success
            && self.proof_was_absent
            && self.proof_finished_ms.is_some_and(|t| start >= t)
        {
            // A generation actually started after the all-negative proof
            // contradicts the catalog. A late old stream does not.
            self.proof_after_ms = now.saturating_add(1);
            self.contradicted = true;
            self.proof_was_absent = false;
            self.change();
            return;
        }
        // first_positive_ms fixes the incident deadline. The proof's
        // first positive belongs to the current uninterrupted return.
        // Late streams from a previous return cannot verify this one.
        if self.first_positive_ms.is_none_or(|t| t > start)
            || self.proof.status != ProofStatus::Present
            || self.proof.confirmed != self.proof.scope_size
            || self.proof.first_positive_ms.is_some_and(|at| start < at)
        {
            return;
        }
        match outcome {
            Outcome::Success if source.last_failure_ms.is_none_or(|t| start > t) => {
                source.healthy_since_ms.get_or_insert(now);
            }
            Outcome::Capacity { .. } | Outcome::Shared { .. } | Outcome::Failure => {
                source.reset_recovery();
                source.last_failure_ms = Some(now);
            }
            _ => {}
        }
    }
}

impl Source {
    fn close_incident(&mut self) {
        self.incident_ms = None;
        self.first_success_ms = None;
        self.incident_quiet_ms = None;
    }

    fn observe_incident(&mut self, input: &TransferInput, rule: &FailoverConfig, now: u64) {
        let proof = &input.proof;
        let absent = matches!(proof.status, ProofStatus::Pending | ProofStatus::Absent);
        let spike = rule.partial.triggers.contains(&PartialTrigger::DemandSpike)
            && input.demand.saturating_sub(input.temporary) > input.capacity;
        if input.member_loss
            || input.sustained_load
            || absent
            || spike
            || input.shortage_allowed(rule)
        {
            self.incident_ms.get_or_insert(now);
            self.incident_quiet_ms = None;
        } else if self.incident_ms.is_some() {
            // Keep a single alert through a brief apparent recovery. Do not
            // treat an unknown catalog or a capacity shortfall as recovery.
            if proof.status != ProofStatus::Present
                || proof.confirmed < proof.scope_size
                || input.frozen
                || input.stable_capacity < input.demand.max(1)
                || input.shared_failure
            {
                self.incident_quiet_ms = None;
            } else if now.saturating_sub(*self.incident_quiet_ms.get_or_insert(now))
                >= ms(rule.recovery_stable_seconds)
            {
                self.close_incident();
            }
        }
    }

    pub fn current_targets(&self, target: Option<&Target>, now: u64) -> usize {
        match (&self.target_inventory, target) {
            (Some(ids), Some(t)) => ids.iter().filter(|id| t.usable(id, now)).count(),
            _ => self.available_targets,
        }
    }

    pub fn observe_targets(
        &mut self,
        input: &TransferInput,
        target: Option<&Target>,
        now: u64,
    ) -> usize {
        if input.background || !self.background_inventory {
            let mut ids = input.target_identities.clone();
            ids.sort_unstable();
            ids.dedup();
            self.available_targets = ids.len();
            self.background_inventory = input.background;
            self.target_inventory = Some(Arc::new(ids));
        }
        self.available_targets = self.current_targets(target, now);
        self.available_targets
    }

    /// A background scan refreshes standing authorization, never pretends
    /// that a strict user just arrived or that a grant was just denied.
    pub fn report(
        &mut self,
        input: &TransferInput,
        now: u64,
        d: &TransferDecision,
        approval: &str,
    ) {
        if self
            .incident_ms
            .is_some_and(|t| self.first_available_ms.is_some_and(|at| at < t))
        {
            self.first_available_ms = None;
            self.return_send_ms = None;
            self.return_success_ms = None;
        }
        if self.incident_ms.is_some() && input.free > 0 && input.verified_source {
            self.first_available_ms.get_or_insert(now);
        }
        self.path = d.path;
        self.approval = approval.to_owned();
        self.approved = matches!(approval, "approved" | "limited_recovery");
        if input.background {
            if self.last_decision_ms.is_none() {
                self.reason.clone_from(&self.approval);
            }
            return;
        }
        self.reason = d.reason.to_owned();
        self.remaining = d.remaining;
        self.last_decision_ms = Some(now);
        // Background checks need the quality class that earned the relief,
        // including while pressure is still accumulating.
        let tracking_relief = self.extra > 0 || self.pressure_since_ms.is_some();
        if input.eligible
            && !input.attempt.class.is_empty()
            && !(tracking_relief && input.attempt.requires_shortage())
        {
            self.last_class = Some((input.attempt.class.clone(), input.attempt.streaming));
        }
    }

    pub fn claim_size(&self, now: u64) -> usize {
        self.baseline_demand.max(self.peak(now)).max(1)
    }

    fn peak(&self, now: u64) -> usize {
        self.recent
            .iter()
            .filter(|(sec, _)| now / 1000 < sec.saturating_add(60))
            .map(|(_, demand)| *demand)
            .max()
            .unwrap_or(0)
    }

    fn sample(&mut self, input: &TransferInput, now: u64, incident: bool) {
        self.demand = input.demand;
        self.pinned = input.pinned;
        self.prior_capacity = self.capacity;
        self.capacity = input.capacity;
        self.free = input.free;
        self.impaired = incident
            || input.member_loss
            || input.sustained_load
            || input.frozen
            || input.shared_failure;
        if !self.impaired && input.stable_capacity > 0 {
            self.baseline = input.stable_capacity;
        }
        if input.stable_capacity < self.stable_capacity || input.shared_failure {
            self.reset_recovery();
        }
        self.stable_capacity = input.stable_capacity;
        let sec = now / 1000;
        if let Some((_, demand)) = self.recent.back_mut().filter(|(s, _)| *s == sec) {
            *demand = (*demand).max(input.demand);
        } else {
            self.recent.push_back((sec, input.demand));
        }
        self.recent.retain(|(at, _)| sec < at.saturating_add(60));
    }

    fn reset_recovery(&mut self) {
        self.stable_since_ms = None;
        self.coverage_since_ms = None;
        self.covered = false;
        self.healthy_since_ms = None;
        self.resume_since_ms = None;
        self.idle_coverage_ms = None;
    }

    fn recovered(&mut self, input: &TransferInput, stable_seconds: u64, now: u64) -> bool {
        // restored_ms is a one-way no-reopen latch during this incident.
        // Closure, by contrast, needs all models to be covered *now*.
        self.covered = false;
        if !input.shared_failure
            && self.peak(now) == 0
            && self.stable_capacity >= self.baseline_demand.max(1)
        {
            self.idle_coverage_ms.get_or_insert(now);
        } else {
            self.idle_coverage_ms = None;
        }
        if input.shared_failure || self.healthy_since_ms.is_none() {
            return false;
        }
        if self.stable_capacity >= self.claim_size(now) {
            self.coverage_since_ms.get_or_insert(now);
        } else {
            self.coverage_since_ms = None;
        }
        let since = *self.stable_since_ms.get_or_insert(now);
        if now.saturating_sub(since) < ms(stable_seconds) {
            return false;
        }
        self.resume_since_ms.get_or_insert(now);
        self.covered = self
            .coverage_since_ms
            .is_some_and(|t| now.saturating_sub(t) >= ms(stable_seconds));
        self.covered
    }

    fn clear_extra(&mut self) {
        self.extra = 0;
        self.pressure_since_ms = None;
        self.quiet_since_ms = None;
        self.after_reduction = false;
        self.step_ms = None;
    }

    /// Published demand includes already transferred work. Existing transfers
    /// fill a newly widened gap before any elective share can be added.
    pub fn decide(
        &mut self,
        cfg: &UntaggedConfig,
        rule: &FailoverConfig,
        input: &TransferInput,
        now: u64,
        quality: bool,
        decision: &mut TransferDecision,
    ) {
        let p = &rule.partial;
        let used = decision.transferred;
        let need = input.demand.saturating_sub(input.temporary);
        let gap = need.saturating_sub(input.capacity);
        let ideal =
            need.saturating_sub((p.target_utilization * input.capacity as f64).floor() as usize);
        let room = ideal.saturating_sub(gap);
        let cap = input.demand.saturating_sub(input.pinned);
        let future = decision.path;
        let partial = matches!(future, Some(TransferPath::Partial | TransferPath::Resume));
        let member = p.triggers.contains(&PartialTrigger::MemberLoss) && input.member_loss;
        let shortage = partial && input.shortage_allowed(rule);
        let hot = p.triggers.contains(&PartialTrigger::SustainedLoad) && input.sustained_load;
        let trigger = shortage
            || member
            || hot
            || (p.triggers.contains(&PartialTrigger::DemandSpike)
                && !input.frozen
                && !input.member_loss);
        let taper = self.extra > 0
            && p.mode == PartialMode::Adaptive
            && (p.triggers.contains(&PartialTrigger::MemberLoss)
                || p.triggers.contains(&PartialTrigger::SustainedLoad));
        let eligible = partial
            && p.mode != PartialMode::Off
            && (trigger || taper)
            && (input.capacity > 0
                || shortage
                || (member && p.allow_zero_on_duty && input.local_vacancy))
            && (cfg.mode != UntaggedMode::Hold || p.safe_on_hold);
        if gap > self.gap {
            self.extra = self.extra.min(used.saturating_sub(gap));
            if input.capacity < self.prior_capacity {
                self.pressure_since_ms = None;
                self.quiet_since_ms = None;
            }
        }
        self.gap = gap;
        self.extra = self.extra.min(room);
        let adaptive = eligible
            && !shortage
            && future == Some(TransferPath::Partial)
            && p.mode == PartialMode::Adaptive
            && (member || hot || taper)
            && cfg.mode != UntaggedMode::Hold
            && !input.frozen
            && !input.native_waiting
            && !input.burst_ready
            && !input.shared_blocked
            && !input.shared_failure;
        if !adaptive || !quality || input.demand == 0 {
            self.clear_extra();
        } else if input.eligible && !input.attempt.requires_shortage() && cap > used {
            // Relief is shared by this source. Overflow-only traffic must
            // not earn proactive transfers for other classes on a mixed rule.
            let high = input.sustained_load
                && input.temporary == 0
                && need.saturating_sub(used)
                    > (p.target_utilization * input.capacity as f64).floor() as usize;
            if high {
                self.quiet_since_ms = None;
                if self.after_reduction {
                    self.after_reduction = false;
                    self.pressure_since_ms = None;
                    self.rearm_ms =
                        now.saturating_add(ms(cfg.claude.incident.optional_rearm_seconds));
                }
                if now >= self.rearm_ms {
                    let elapsed = now.saturating_sub(*self.pressure_since_ms.get_or_insert(now));
                    let ready = self
                        .step_ms
                        .is_none_or(|t| now.saturating_sub(t) >= ms(p.increase_every_seconds));
                    if elapsed >= ms(p.hold_seconds) && ready {
                        self.extra = self.extra.saturating_add(p.increase_by).min(room);
                        self.step_ms = Some(now);
                    }
                }
            } else {
                self.pressure_since_ms = None;
                if now >= self.rearm_ms && !input.sustained_load && gap <= used {
                    let elapsed = now.saturating_sub(*self.quiet_since_ms.get_or_insert(now));
                    let ready = self
                        .step_ms
                        .is_none_or(|t| now.saturating_sub(t) >= ms(p.decrease_every_seconds));
                    if elapsed >= ms(p.recover_seconds) && ready && self.extra > 0 {
                        self.extra = self.extra.saturating_sub(p.decrease_by);
                        self.step_ms = Some(now);
                        self.after_reduction = true;
                    }
                } else {
                    self.quiet_since_ms = None;
                }
            }
        }
        decision.gap = gap;
        decision.extra = self.extra;
        if !partial {
            decision.remaining = gap.min(cap).saturating_sub(used);
        } else {
            let quota = (input.demand as f64 * p.max_share).floor() as usize;
            decision.remaining = gap
                .saturating_add(self.extra)
                .min(cap)
                .min(quota)
                .saturating_sub(used);
            if !eligible {
                decision.remaining = 0;
                decision.reason = if p.mode == PartialMode::Observe {
                    "partial_observe"
                } else {
                    "partial_not_authorized"
                };
            }
        }
        // Never force a request away from a free ordinary slot merely because
        // some other branch could not be served.
        if input.source_faster
            || input.burst_ready
            || (input.free > 0 && self.extra <= used.saturating_sub(gap))
        {
            decision.remaining = 0;
            decision.reason = "primary_available";
        }
    }
}
