//! Conditional model routing, shared transfer budgets and fault isolation.
//!
//! The pool serializes decisions with actual account reservations. A decision
//! is advisory until an attempt has been reserved and committed. There is no
//! network access, sleeping or external lock in this controller.
mod coverage;
mod identity;
mod policy;
mod quality;
mod retry;
mod target;
#[cfg(test)]
mod tests;

use self::policy::Authority;
use self::quality::{Quality, Timing};
use self::retry::RetryBudget;
use self::target::{Completion, Judgment, Target};
use crate::catalog::{Proof, ProofStatus};
use crosslane_core::config::{
    FailoverConfig, FailoverQualityConfig, FailoverWhen, PartialMode, TransferTargetConfig,
    UntaggedConfig,
};
use crosslane_core::model_policy::model_key;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One original request, or one physical attempt of that request. Sources and
/// targets must already be canonical (including service aliases).
#[derive(Clone, Debug, Default)]
pub struct Attempt {
    pub root: u64,
    pub arrived_ms: u64,
    pub service: String,
    pub key: String,
    pub model: String,
    pub identity: String,
    pub streaming: bool,
    /// Comparable generation class and size. Empty for unknown / non-comparable
    /// work. Includes the protocol and context length band, never a prompt.
    pub class: String,
    pub retry: bool,
}

impl Attempt {
    fn requires_shortage(&self) -> bool {
        self.class.starts_with("claude_code:")
    }
}

/// Target-specific measurements for the final send check. No request content
/// is retained, and a new lease cannot inherit a previous model's estimates.
#[derive(Clone, Copy, Debug)]
pub struct TransferSize {
    pub input_tokens: u64,
    /// Omitted output limits stay unset. A credit estimate is not a request.
    pub max_output_tokens: Option<u32>,
    pub payload_bytes: usize,
}

/// One joint source/target snapshot. All sizes are actual usable slots or
/// demand counts in the same authorization intersection.
#[derive(Clone, Debug, Default)]
pub struct TransferInput {
    pub attempt: Attempt, // model is the original Claude model
    pub rule: String,
    pub target: String,
    /// Subset of this rule's sources permitted by the service and key.
    /// Empty means the caller has already narrowed the configured rule.
    pub authorized_sources: Vec<String>,
    /// Stable across unrelated reloads. Changes with authority, not health.
    pub scope_version: u64,
    pub proof: Proof,
    pub group_status: ProofStatus,
    pub model_status: ProofStatus,
    pub verified_source: bool,
    pub valid_scope: bool,
    pub known_model: bool,
    pub queued: usize,
    pub primary_sent: usize,
    pub primary_reserved: usize,
    pub transfer_sent: usize,
    pub transfer_reserved: usize,
    pub burst_slots: usize,
    pub next_catalog_check_ms: Option<u64>,
    pub catalog_valid_until_ms: Option<u64>,
    /// Verified scope, compatible payload, source + target authorized,
    /// allowed cost and quota. False for strict or background work.
    pub eligible: bool,
    /// Inventory-only refresh. It can never grant a user's request.
    pub background: bool,
    /// Original arrival time, used to reject old waiters on new grants.
    pub arrived_ms: u64,
    pub target_identities: Vec<String>, // authorized and currently usable
    pub available_identities: Vec<String>, // healthy target inventory across scopes
    pub demand: usize,                  // N including G and this request exactly once
    pub capacity: usize,                // M
    pub free: usize,                    // F (after prior waiters and strict reservations)
    pub stable_capacity: usize,         // confirmed sustainable M, incl handoff
    /// (physical identity, free stable slots, slots committed to this scope).
    pub stable_identities: Vec<(String, usize, usize)>,
    pub pinned: usize,     // P
    pub temporary: usize,  // Q
    pub member_loss: bool, // real, model-specific loss
    /// There is a trusted, explicitly authorized source for this exact model
    /// but usable slots in this service/key scope cannot meet the demand.
    pub capacity_shortage: bool,
    pub local_vacancy: bool, // §3.5 zero-on-duty exception verified
    pub sustained_load: bool,
    pub frozen: bool,              // freeze extra transfers; see §2.7
    pub last_loss_ms: Option<u64>, // most recent continuous loss for retry freeze
    pub burst_ready: bool,         // approved healthy primary burst would serve now
    pub native_waiting: bool,
    pub shared_blocked: bool, // no common capacity available
    pub shared_failure: bool, // confirmed target/endpoint/common failure
    pub source_faster: bool,  // credible earlier primary release + first content
    /// Earliest known compatible primary release within the remaining wait
    /// budget. An unverified provider ETA must never populate this field.
    pub source_wait_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferPath {
    Partial,
    Full,
    Grace,
    Resume,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct TransferDecision {
    pub allowed: bool,
    pub path: Option<TransferPath>,
    pub reason: &'static str,
    pub gap: usize,
    pub extra: usize,
    pub transferred: usize,
    pub remaining: usize,
    /// Physical slots intersected with start tokens, across every service.
    pub shared_remaining: usize,
    /// Partial quota shared by all keys and models of this rule. Full and
    /// grace paths have their own permission and use usize::MAX here.
    pub rule_remaining: usize,
    pub grace_until_ms: Option<u64>,
    /// Earliest useful re-evaluation, not a promise of a future slot.
    pub next_start_ms: Option<u64>,
    pub revision: u64,
}

/// Only a definitive upstream completion with useful content is Success.
/// Capacity errors include upstream 429, 503 and transport failures. A shared
/// outage is an explicit provider/target failure, never a local queue error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Success,
    Capacity { retry_after_ms: u64 },
    Shared { retry_after_ms: u64 },
    Failure,
    Cancelled,
    Local,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Failover {
    scopes: BTreeMap<String, Authority>,
    targets: BTreeMap<String, Target>,
    quality: Quality,
    retries: RetryBudget,
    // The persistent pool quarantines unresolved identities on restart.
    // A saved request can never be replayed or promoted by deserialization.
    #[serde(skip)]
    active: BTreeMap<u64, Active>,
    revision: u64,
    last_ms: u64,
    #[serde(skip)]
    pruned_ms: Option<u64>,
}

#[derive(Clone, Debug)]
struct Active {
    actual: Attempt,
    grant: Option<Grant>,
    limits: Option<FailoverQualityConfig>,
    timing: Option<Timing>,
    generation: u64,
    step: u64,
    healthy_primary: bool,
    // Resolve once on the physical send. A window boundary or new selector
    // must not turn an old success into a recovery of another policy.
    primary_scope: Option<(String, u64)>,
}

#[derive(Clone, Debug)]
struct Grant {
    scope: String,
    epoch: u64,
    binding: u64,
    incident_ms: Option<u64>,
    source: String,
    source_key: String,
    rule: String,
    path: TransferPath,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct FailoverSnapshot {
    pub revision: u64,
    pub scopes: Vec<FailoverScopeSnapshot>,
    pub targets: Vec<TransferTargetSnapshot>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct FailoverScopeSnapshot {
    pub rule: String,
    pub service: String,
    pub key: String,
    pub model: String,
    pub target: String,
    pub path: Option<TransferPath>,
    pub reason: String,
    pub last_decision_ms: Option<u64>,
    /// Standing permission and health, independent of whether a request is
    /// pending. Each actual request also needs its own payload checks.
    pub approved: bool,
    pub approval: String,
    pub proof_status: ProofStatus,
    pub group_status: ProofStatus,
    pub first_return_success_ms: Option<u64>,
    pub scope_size: usize,
    pub confirmed: usize,
    pub valid_until_ms: Option<u64>,
    pub current_verified: bool,
    /// Eligible physical identities, independent of transfer slot limits.
    pub available_targets: usize,
    /// First completed, useful transferred response for this source incident.
    pub first_success_ms: Option<u64>,
    /// Includes partial loss and unconfirmed absence, before Full is allowed.
    pub incident_ms: Option<u64>,
    pub opened_ms: Option<u64>,
    pub grace_until_ms: Option<u64>,
    pub gap: usize,
    pub extra: usize,
    pub transferred: usize,
    pub remaining: usize,
    pub stable_capacity: usize,
    pub demand: usize,
    pub capacity: usize,
    pub free: usize,
    pub pinned: usize,
    pub restored_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct TransferTargetSnapshot {
    pub model: String,
    pub status: &'static str,
    pub inflight: usize,
    pub limit: usize,
    pub tokens: usize,
    pub retry_at_ms: Option<u64>,
    pub generation: u64,
    pub probe_successes: usize,
    pub slow_count: usize,
    pub slow_total: usize,
    pub failure_count: usize,
}

fn names(parts: &[&str]) -> String {
    // Length prefixes avoid both delimiter aliasing and compound JSON keys.
    use std::fmt::Write;
    let mut out = String::new();
    for s in parts {
        let _ = write!(out, "{}:{}", s.len(), s);
    }
    out
}

fn ms(seconds: u64) -> u64 {
    seconds.saturating_mul(1000)
}

fn scope_key(cfg: &UntaggedConfig, a: &Attempt, rule: &str) -> String {
    if cfg
        .claude
        .failover
        .iter()
        .any(|r| r.automatic && r.name == rule)
    {
        names(&[&a.service, &a.key, rule, &a.model])
    } else {
        names(&[&a.service, &a.key, rule])
    }
}

fn matching<'a>(cfg: &'a UntaggedConfig, a: &Attempt) -> Option<&'a FailoverConfig> {
    cfg.claude.failover.iter().find(|r| {
        crosslane_translate::model::failover_matches(
            r,
            &a.model,
            crosslane_translate::model::ModelMappingContext {
                provider_id: "kiro",
                service_id: Some(&a.service),
                api_key_id: Some(&a.key),
                remaining_percent: None,
            },
        )
    })
}

fn target<'a>(cfg: &'a UntaggedConfig, model: &str) -> Option<&'a TransferTargetConfig> {
    cfg.transfer_target
        .iter()
        .find(|t| t.provider == "kiro" && t.model == model)
        .or_else(|| {
            let key = model_key(model);
            cfg.transfer_target
                .iter()
                .find(|t| t.provider == "kiro" && model_key(&t.model) == key)
        })
}

#[derive(Default)]
struct Used {
    rule: usize,
    target: usize,
    scope: usize,
}

impl Failover {
    fn retry_policy(&self, cfg: &UntaggedConfig, rule: &FailoverConfig, a: &Attempt) -> bool {
        !cfg.transfer_target.is_empty()
            && rule.approved_quality().is_some()
            && (rule.when == FailoverWhen::ClaudeGroupEmpty || rule.partial.mode.executing())
            && self
                .scopes
                .get(&scope_key(cfg, a, &rule.name))
                .is_none_or(|s| target(cfg, &s.target).is_some())
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Built-in coverage spans the whole installation. Maintain only
    /// service/key/model combinations that actually received a request.
    pub(crate) fn tracked_bindings(&self, rule: &str) -> Vec<(String, String, Vec<String>)> {
        self.scopes
            .values()
            // Follow displaced selectors so restoration starts a new proof
            // window even when no requests arrive. Revoked bindings stay out.
            .filter(|s| s.rule == rule && (!s.models.is_empty() || s.shadowed_model.is_some()))
            .map(|s| {
                (
                    s.service.clone(),
                    s.key.clone(),
                    s.models.keys().chain(&s.shadowed_model).cloned().collect(),
                )
            })
            .collect()
    }

    /// Only automatic rules have a model suffix. Seek directly to this
    /// binding's concrete models, skipping the old shared authority key.
    pub(crate) fn pending_model_recheck(
        &self,
        rule: &str,
        service: &str,
        key: &str,
    ) -> Option<u64> {
        use std::ops::Bound::{Excluded, Unbounded};

        let prefix = names(&[service, key, rule]);
        self.scopes
            .range::<str, _>((Excluded(prefix.as_str()), Unbounded))
            .take_while(|(name, _)| name.starts_with(&prefix))
            .filter(|(_, s)| {
                s.enabled
                    && !s.models.is_empty()
                    && s.group_status == ProofStatus::Present
                    && s.proof.status == ProofStatus::Pending
                    && s.proof.seen_claude
            })
            .filter_map(|(_, s)| s.proof.pending_since_ms)
            .min()
    }

    /// A disabled service, revoked key or missing mapping can prevent the
    /// scheduler from building even a background input. Such a missing
    /// binding is not operator approval of an empty-source startup.
    pub fn invalidate_scope(&mut self, now_ms: u64, service: &str, key: &str, rule: &str) {
        self.invalidate_binding(now_ms, service, key, rule, None, false);
    }

    pub(crate) fn invalidate_binding(
        &mut self,
        now_ms: u64,
        service: &str,
        key: &str,
        rule: &str,
        model: Option<&str>,
        shadowed: bool,
    ) {
        for scope in self.scopes.values_mut().filter(|s| {
            s.service == service
                && s.key == key
                && s.rule == rule
                && model.is_none_or(|m| s.tracks_model(m))
        }) {
            if scope.needs_invalidation() || (!shadowed && scope.shadowed_model.is_some()) {
                scope.invalidate(now_ms.max(self.last_ms), false);
                if shadowed {
                    scope.shadowed_model = model.map(str::to_owned);
                }
                self.revision = self.revision.saturating_add(1);
            }
        }
    }

    /// Restoration is allowed only after the pool has taken exclusive
    /// ownership of its durable state. Never grant a fresh bucket on restart.
    pub fn restart(&mut self, now_ms: u64) {
        let rollback = now_ms < self.last_ms;
        self.active.clear();
        for t in self.targets.values_mut() {
            t.restart(now_ms, rollback);
        }
        for s in self.scopes.values_mut() {
            if rollback {
                s.invalidate(self.last_ms, false);
            } else {
                s.restart();
            }
        }
        self.revision = self.revision.saturating_add(1);
        self.last_ms = self.last_ms.max(now_ms);
    }

    fn used(&self, input: &TransferInput, rule: &FailoverConfig, except: Option<u64>) -> Used {
        let mut used = Used::default();
        let source_key = model_key(&input.attempt.model);
        for (&id, a) in &self.active {
            let Some(g) = &a.grant else { continue };
            if Some(id) == except {
                continue;
            }
            // A rule rename or split cannot relabel an existing long stream
            // out of either the source demand or the new rule's quota.
            let same_source = a.actual.service == input.attempt.service
                && a.actual.key == input.attempt.key
                && g.source_key == source_key;
            used.target += usize::from(a.actual.model == input.target);
            used.rule += usize::from(
                g.rule == input.rule
                    || same_source
                    || (!rule.automatic
                        && rule.service_ids.contains(&a.actual.service)
                        && rule.api_key_ids.contains(&a.actual.key)
                        && (rule.matches_source(&g.source)
                            || rule
                                .source_models
                                .iter()
                                .any(|m| model_key(m) == g.source_key))),
            );
            used.scope += usize::from(same_source);
        }
        used
    }

    pub fn outstanding(&self, model: &str) -> usize {
        let model = self.target_key(model);
        self.active
            .values()
            .filter(|a| a.grant.is_some() && a.actual.model == model)
            .count()
    }

    /// A preview uses the new inventory in its plan. Only carry over
    /// identity deadlines, not the previous inventory's membership.
    pub(crate) fn transfer_in_backoff(&self, model: &str, identity: &str, now: u64) -> bool {
        self.targets
            .get(self.target_key(model))
            .is_some_and(|t| t.in_backoff(identity, now))
    }

    pub fn target_accepting(&self, cfg: &UntaggedConfig, now_ms: u64, model: &str) -> bool {
        let model = self.target_key(model);
        cfg.executing()
            && now_ms >= self.last_ms
            && target(cfg, model)
                .zip(self.targets.get(model))
                .is_some_and(|(limits, state)| {
                    state.limit(limits) > self.outstanding(model)
                        && state.tokens(limits, now_ms) > 0
                })
    }

    /// No state changes or side effects. In particular, a management query
    /// cannot acquire a trial slot or move the recovery clock.
    pub(crate) fn history(
        &self,
        cfg: &UntaggedConfig,
        input: &TransferInput,
    ) -> Option<serde_json::Value> {
        // Use the same physical target as admission, including aliases
        // retained across spelling-only configuration changes.
        let normalized = self.normalize(cfg, input);
        let input = normalized.as_ref();
        let source = self
            .scopes
            .get(&scope_key(cfg, &input.attempt, &input.rule))
            .filter(|auth| {
                auth.scope_version == input.scope_version
                    && auth.target == input.target
                    && auth.enabled
            })?
            .models
            .get(&input.attempt.model)?;
        Some(serde_json::json!({
            "last_decision_ms":source.last_decision_ms, "last_decision":source.last_decision_ms.map(|_| &source.reason),
            "incident_ms":source.incident_ms, "first_transfer_success_ms":source.first_success_ms,
            "last_primary_send_ms":source.last_send_ms, "last_primary_success_ms":source.last_success_ms,
            "first_available_ms":source.first_available_ms, "first_return_send_ms":source.return_send_ms,
            "first_return_success_ms":source.return_success_ms, "restored_ms":source.restored_ms
        }))
    }

    pub fn preview(
        &self,
        cfg: &UntaggedConfig,
        now_ms: u64,
        input: &TransferInput,
    ) -> TransferDecision {
        // Never clone unrelated scopes or the whole retry history while
        // holding the decision lock for an explanation request.
        let normalized = self.normalize(cfg, input);
        let input = normalized.as_ref();
        let key = scope_key(cfg, &input.attempt, &input.rule);
        if let Some(rule) = matching(cfg, &input.attempt) {
            if self.exceeds_wildcard_limit(rule, input, &key) {
                return TransferDecision {
                    reason: "model_unavailable",
                    ..Default::default()
                };
            }
        }
        let mut projection = Self {
            scopes: self
                .scopes
                .iter()
                .filter(|(name, s)| {
                    **name == key
                        || (!input.stable_identities.is_empty()
                            && s.models.values().any(|m| m.claim.active()))
                })
                .map(|(key, s)| (key.clone(), s.clone()))
                .collect(),
            targets: self
                .targets
                .get_key_value(&input.target)
                .map(|(key, t)| (key.clone(), t.clone()))
                .into_iter()
                .collect(),
            quality: self.quality.projection(input),
            active: self
                .active
                .iter()
                .filter(|(_, a)| a.grant.is_some())
                .map(|(&id, a)| (id, a.clone()))
                .collect(),
            revision: self.revision,
            last_ms: self.last_ms,
            ..Self::default()
        };
        projection.decide(cfg, now_ms, input, None)
    }

    pub fn evaluate(
        &mut self,
        cfg: &UntaggedConfig,
        now_ms: u64,
        input: &TransferInput,
    ) -> TransferDecision {
        if !cfg.executing() {
            return self.preview(cfg, now_ms, input);
        }
        self.decide(cfg, now_ms, input, None)
    }

    /// Update an in-memory observation controller. It must be separate from
    /// the durable controller; a shadow decision can never authorize a send.
    pub fn simulate(
        &mut self,
        cfg: &UntaggedConfig,
        now_ms: u64,
        input: &TransferInput,
    ) -> TransferDecision {
        let mut decision = self.decide(cfg, now_ms, input, None);
        decision.allowed = false;
        decision
    }

    fn exceeds_wildcard_limit(
        &self,
        rule: &FailoverConfig,
        input: &TransferInput,
        key: &str,
    ) -> bool {
        let a = &input.attempt;
        rule.claude_wildcard()
            && input.capacity == 0
            && !input.capacity_shortage
            && !self
                .scopes
                .get(key)
                .is_some_and(|s| s.tracks_model(&a.model))
            && (!input.eligible
                || input.proof.status != ProofStatus::Absent
                || self
                    .scopes
                    .values()
                    .filter(|s| s.service == a.service && s.key == a.key && s.rule == rule.name)
                    .count()
                    >= quality::MAX_CLASSES)
    }

    fn decide(
        &mut self,
        cfg: &UntaggedConfig,
        now: u64,
        input: &TransferInput,
        holding: Option<u64>,
    ) -> TransferDecision {
        let mut d = TransferDecision {
            revision: self.revision,
            ..Default::default()
        };
        if now < self.last_ms {
            d.reason = "clock_rollback";
            return d;
        }
        self.last_ms = now;
        let normalized = self.normalize(cfg, input);
        let input = normalized.as_ref();
        let a = &input.attempt;
        let Some(rule) = matching(cfg, a).filter(|r| {
            r.name == input.rule
                && (input.authorized_sources.is_empty()
                    || input.authorized_sources.contains(&a.model))
        }) else {
            d.reason = "rule_unavailable";
            return d;
        };
        let key = scope_key(cfg, a, &input.rule);
        // A wildcard makes the source name client-controlled. An unknown
        // name must not create a permanent background job on every typo.
        // During a confirmed outage, bound new names by the quality budget.
        // Existing incidents and sources with real capacity are unaffected.
        if self.exceeds_wildcard_limit(rule, input, &key) {
            d.reason = "model_unavailable";
            return d;
        }
        let used = self.used(input, rule, holding);
        let mut narrowed;
        let allocation = coverage::Claim::allocate(&self.scopes, &key, input, now);
        let input = if let Some((stable, _)) = &allocation {
            narrowed = input.clone();
            narrowed.stable_capacity = *stable;
            &narrowed
        } else {
            input
        };
        let first = !self.scopes.contains_key(&key);
        let auth = self
            .scopes
            .entry(key)
            .or_insert_with(|| Authority::new(input, rule, now));
        let before = auth.epoch;
        let incident = auth.models.get(&a.model).and_then(|s| s.incident_ms);
        let result = auth.observe(cfg, rule, input, now);
        let changed = first
            || before != auth.epoch
            || incident != auth.models.get(&a.model).and_then(|s| s.incident_ms);
        if let Some(source) = auth.models.get_mut(&a.model) {
            source.claim = allocation.map(|(_, claim)| claim).unwrap_or_default();
        }
        d.path = result.ok();
        let bounded = if d.path == Some(TransferPath::Resume) {
            auth.resume_rule(rule)
        } else {
            None
        };
        let rule = bounded.as_ref().unwrap_or(rule);
        d.grace_until_ms = auth.grace_until_ms;
        d.transferred = used.scope;
        let Some(limits) = target(cfg, &input.target) else {
            d.reason = "unbudgeted_target";
            if let Some(source) = auth.models.get_mut(&a.model) {
                source.observe_targets(input, None, now);
                source.decide(cfg, rule, input, now, false, &mut d);
                d.reason = "unbudgeted_target";
                d.remaining = 0;
                source.report(input, now, &d, "unbudgeted_target");
            }
            if changed {
                self.revision = self.revision.saturating_add(1);
                d.revision = self.revision;
            }
            return d;
        };
        let state = self.targets.entry(input.target.clone()).or_default();
        let stamp = state.stamp();
        state.observe(input, limits, &cfg.claude.recovery, now);
        let mut representative;
        let comparable = if let Some((class, streaming)) = auth
            .models
            .get(&a.model)
            .and_then(|s| s.last_class.as_ref())
            .filter(|_| input.background)
        {
            representative = a.clone();
            representative.class.clone_from(class);
            representative.streaming = *streaming;
            &representative
        } else {
            a
        };
        let wait = if input.background || d.path == Some(TransferPath::Full) {
            None
        } else {
            input.source_wait_ms
        };
        let quality = self.quality.assess(comparable, rule, auth, now, wait);
        let mut has_scope_target = false;
        if let Some(source) = auth.models.get_mut(&a.model) {
            has_scope_target = source.observe_targets(input, Some(state), now) > 0;
            // A shortage-only turn has its own quality checks below. Its
            // samples say nothing about proactive relief for other traffic.
            let preserve_relief = !input.background && a.requires_shortage();
            let elective = state.healthy()
                && rule.approved_quality().is_some()
                && (preserve_relief
                    || (!quality.source_faster
                        && (quality.optional || (!input.eligible && !input.background))));
            source.decide(cfg, rule, input, now, elective, &mut d);
        }
        d.rule_remaining = if matches!(d.path, Some(TransferPath::Partial | TransferPath::Resume)) {
            rule.partial.max_inflight.saturating_sub(used.rule)
        } else {
            usize::MAX
        };
        d.remaining = d.remaining.min(d.rule_remaining);
        let observe_only =
            d.path == Some(TransferPath::Partial) && rule.partial.mode == PartialMode::Observe;
        let has_target = input
            .target_identities
            .iter()
            .any(|id| state.usable(id, now));
        let approval = if let Err(reason) = result {
            reason
        } else if !cfg.executing() {
            "observe"
        } else if observe_only {
            "partial_observe"
        } else if d.path == Some(TransferPath::Partial)
            && (!rule.partial.mode.executing() || d.reason == "partial_not_authorized")
        {
            "partial_not_authorized"
        } else if rule.approved_quality().is_none() {
            "approval_incomplete"
        } else if state.retry_at_ms.is_some() {
            "target_paused"
        } else if input.shared_failure || input.shared_blocked {
            "shared_unavailable"
        } else if !has_scope_target {
            "target_unavailable"
        } else if state.limit(limits) == 0 {
            "target_unverified"
        } else if !quality.allowed {
            "quality_unverified"
        } else if quality.trial || matches!(state.status(), "trial" | "recovering") {
            "limited_recovery"
        } else {
            "approved"
        };
        let reject = if let Err(reason) = result {
            Some(reason)
        } else if input.background {
            Some(approval)
        } else if !input.eligible || !rule.partial.allows_request_class(&a.class) {
            Some("request_not_transferable")
        } else if !quality.allowed {
            Some("quality_unverified")
        } else if d.remaining == 0 {
            Some(if d.reason.is_empty() {
                "no_transfer_room"
            } else {
                d.reason
            })
        } else if a.requires_shortage()
            && !((match d.path {
                Some(TransferPath::Partial | TransferPath::Resume) => input.shortage_allowed(rule),
                Some(TransferPath::Full | TransferPath::Grace) => rule.automatic,
                None => false,
            }) && d.gap > d.transferred
                && input.free == 0
                && !input.burst_ready)
        {
            // Legacy Claude Code approvals cover partial shortages only.
            // The built-in policy also covers confirmed loss and recovery,
            // always after exhausting ordinary and burst slots.
            Some("request_not_transferable")
        } else if quality.source_faster {
            d.next_start_ms = wait.filter(|t| *t > 0).map(|t| now.saturating_add(t));
            Some("primary_faster")
        } else if state.retry_at_ms.is_some() {
            d.next_start_ms = state.retry_at_ms.filter(|t| *t > now);
            Some("target_paused")
        } else if input.shared_blocked || input.shared_failure {
            Some("shared_unavailable")
        } else if !has_target {
            Some("target_unavailable")
        } else if quality.trial && input.native_waiting {
            Some("native_waiting")
        } else {
            None
        };
        if let Some(reason) = reject {
            d.reason = reason;
            d.remaining = 0;
        } else {
            if quality.trial
                && state.can_start_trial()
                && used.target == 0
                && cfg.executing()
                && !observe_only
            {
                state.trial(now);
            }
            let available = state
                .limit(limits)
                .min(if quality.trial { 1 } else { usize::MAX });
            let tokens = state
                .tokens(limits, now)
                .saturating_add(usize::from(holding.is_some()));
            d.shared_remaining = available.saturating_sub(used.target).min(tokens);
            d.remaining = d.remaining.min(d.shared_remaining);
            if d.remaining == 0 {
                d.reason = if tokens == 0 {
                    d.next_start_ms = state.next_token_ms(limits, now);
                    "target_rate"
                } else {
                    "target_full"
                };
            } else if !cfg.executing() || observe_only {
                d.reason = "observe";
            } else {
                d.allowed = true;
                d.reason = match d.path {
                    Some(TransferPath::Partial) if d.gap <= d.transferred => "partial_relief",
                    Some(TransferPath::Partial) if input.shortage_allowed(rule) => {
                        "capacity_shortage"
                    }
                    Some(TransferPath::Partial) => "partial_gap",
                    Some(TransferPath::Full) if input.group_status == ProofStatus::Present => {
                        "model_absent"
                    }
                    Some(TransferPath::Full) => "claude_group_empty",
                    Some(TransferPath::Grace) => "recovery_grace",
                    Some(TransferPath::Resume) => "resume_gap",
                    None => unreachable!(),
                };
            }
        }
        if observe_only && input.eligible && !a.class.is_empty() {
            d.reason = "partial_observe";
            d.next_start_ms = None;
        }
        if changed || state.stamp() != stamp {
            self.revision = self.revision.saturating_add(1);
        }
        d.revision = self.revision;
        if let Some(s) = auth.models.get_mut(&a.model) {
            s.report(input, now, &d, approval);
        }
        d
    }

    /// Check and hold a start token, a target slot, and (if applicable) a
    /// partial-rule slot as one operation under the pool's decision lock.
    pub fn reserve(
        &mut self,
        cfg: &UntaggedConfig,
        now_ms: u64,
        input: &TransferInput,
        id: u64,
        identity: &str,
    ) -> TransferDecision {
        let normalized = self.normalize(cfg, input);
        let input = normalized.as_ref();
        let mut d = self.evaluate(cfg, now_ms, input);
        if !d.allowed {
            return d;
        }
        let scope = scope_key(cfg, &input.attempt, &input.rule);
        let auth = &self.scopes[&scope];
        let t = self
            .targets
            .get_mut(&input.target)
            .expect("evaluated target");
        if self.active.contains_key(&id)
            || !input.target_identities.iter().any(|s| s == identity)
            || !t.usable(identity, now_ms)
        {
            d.allowed = false;
            d.reason = "reservation_unavailable";
            return d;
        }
        let mut actual = input.attempt.clone();
        actual.arrived_ms = input.arrived_ms;
        actual.model = input.target.clone();
        actual.identity = identity.into();
        t.reserve();
        self.active.insert(
            id,
            Active {
                actual,
                generation: t.generation,
                step: t.step,
                timing: None,
                healthy_primary: false,
                primary_scope: None,
                limits: None,
                grant: Some(Grant {
                    scope,
                    epoch: auth.epoch,
                    binding: auth.binding,
                    incident_ms: auth.models[&input.attempt.model].incident_ms,
                    source: input.attempt.model.clone(),
                    source_key: model_key(&input.attempt.model),
                    rule: input.rule.clone(),
                    path: d.path.expect("approved path"),
                }),
            },
        );
        d
    }

    /// A reservation is provisional. All current permissions, target health
    /// and aggregate ceilings are checked again immediately before sending.
    pub fn commit(
        &mut self,
        cfg: &UntaggedConfig,
        now_ms: u64,
        input: &TransferInput,
        id: u64,
    ) -> bool {
        let normalized = self.normalize(cfg, input);
        let input = normalized.as_ref();
        let Some(held) = self.active.get(&id).filter(|x| x.timing.is_none()).cloned() else {
            return false;
        };
        let Some(grant) = &held.grant else {
            return false;
        };
        let a = &input.attempt;
        if !cfg.executing()
            || held.actual.root != a.root
            || grant.rule != input.rule
            || grant.source != a.model
            || grant.scope != scope_key(cfg, a, &input.rule)
            || held.actual.class != a.class
            || held.actual.retry != a.retry
            || held.actual.streaming != a.streaming
            || held.actual.arrived_ms != input.arrived_ms
            || held.actual.model != input.target
            || !input.target_identities.contains(&held.actual.identity)
        {
            self.cancel(id);
            return false;
        }
        let decision = self.decide(cfg, now_ms, input, Some(id));
        if !decision.allowed
            || decision.path != Some(grant.path)
            || self
                .scopes
                .get(&grant.scope)
                .is_none_or(|s| s.epoch != grant.epoch)
            || self.targets.get_mut(&input.target).is_none_or(|t| {
                t.generation != held.generation
                    || !t.usable(&held.actual.identity, now_ms)
                    || !t.commit_token()
            })
        {
            self.cancel(id);
            return false;
        }
        let rule = matching(cfg, a).expect("approved rule");
        let active = self.active.get_mut(&id).expect("reserved call");
        active.limits = rule.approved_quality().cloned();
        active.timing = Some(Timing::new(now_ms));
        active.step = self.targets[&input.target].step;
        self.retries.original(now_ms, a, &input.target, rule);
        true
    }

    pub fn cancel(&mut self, id: u64) {
        if self.active.get(&id).is_none_or(|a| a.timing.is_some()) {
            return;
        }
        if let Some(Active {
            actual,
            generation,
            grant: Some(_),
            ..
        }) = self.active.remove(&id)
        {
            if let Some(state) = self.targets.get_mut(&actual.model) {
                state.refund(generation);
            }
        }
    }

    /// Native requests have no source rule. Use this key's applicable
    /// deadlines if present. A native-only key can still provide comparable
    /// evidence for its service. Never pick one rule by map iteration order.
    fn native_limits(
        &self,
        cfg: &UntaggedConfig,
        attempt: &Attempt,
    ) -> Option<FailoverQualityConfig> {
        let mut limits: Option<FailoverQualityConfig> = None;
        let mut exact = false;
        for scope in self
            .scopes
            .values()
            .filter(|s| s.enabled && s.service == attempt.service && s.target == attempt.model)
        {
            let same_key = scope.key == attempt.key;
            if exact && !same_key {
                continue;
            }
            let Some(q) = cfg
                .claude
                .failover
                .iter()
                .find(|r| r.enabled && r.name == scope.rule)
                .and_then(FailoverConfig::approved_quality)
            else {
                continue;
            };
            if same_key && !exact {
                exact = true;
                limits = None;
            }
            let bound = limits.get_or_insert_with(|| q.clone());
            bound.max_ttft_ms = bound.max_ttft_ms.min(q.max_ttft_ms);
            bound.max_idle_ms = bound.max_idle_ms.min(q.max_idle_ms);
            bound.max_duration_ms = bound.max_duration_ms.min(q.max_duration_ms);
        }
        limits
    }

    /// Record real primary and native traffic. No synthetic request or
    /// implicit retry is ever created by the controller.
    pub fn track(&mut self, cfg: &UntaggedConfig, now_ms: u64, id: u64, mut attempt: Attempt) {
        if !cfg.executing() || self.active.contains_key(&id) {
            return;
        }
        self.normalize_attempt(cfg, &mut attempt);
        let source = matching(cfg, &attempt);
        let native = target(cfg, &attempt.model).is_some();
        if !native && source.is_none() {
            return;
        }
        if let Some(r) = source.filter(|r| self.retry_policy(cfg, r, &attempt)) {
            self.retries.original(now_ms, &attempt, &attempt.model, r);
        }
        let mut healthy_primary = false;
        let primary_scope = source.and_then(|r| {
            let key = scope_key(cfg, &attempt, &r.name);
            let scope = self.scopes.get_mut(&key)?;
            let data = scope.models.get_mut(&attempt.model)?;
            data.last_send_ms = Some(now_ms);
            if data.first_available_ms.is_some_and(|t| t <= now_ms) {
                data.return_send_ms.get_or_insert(now_ms);
            }
            healthy_primary = !data.impaired;
            Some((key, scope.binding))
        });
        let limits = if native && !attempt.class.is_empty() {
            self.native_limits(cfg, &attempt)
        } else {
            None
        };
        let (generation, step) = if native {
            let t = self.targets.entry(attempt.model.clone()).or_default();
            (t.generation, t.step)
        } else {
            (0, 0)
        };
        self.active.insert(
            id,
            Active {
                actual: attempt,
                grant: None,
                primary_scope,
                healthy_primary,
                timing: Some(Timing::new(now_ms)),
                limits,
                generation,
                step,
            },
        );
    }

    pub fn progress(&mut self, id: u64, now_ms: u64) {
        if let Some(active) = self.active.get_mut(&id) {
            if let Some(timing) = &mut active.timing {
                timing.advance(now_ms, active.limits.as_ref().map(|q| q.max_idle_ms));
            }
        }
    }

    /// A single terminal event owns accounting. A late event may release
    /// its own slot, but cannot authorize a newer recovery generation.
    pub fn finish(&mut self, cfg: &UntaggedConfig, now_ms: u64, id: u64, outcome: Outcome) {
        if self.active.get(&id).is_some_and(|a| a.timing.is_none()) {
            self.cancel(id);
            return;
        }
        let Some(a) = self.active.remove(&id) else {
            return;
        };
        let Some(timing) = a.timing else { return };
        let now = now_ms.max(timing.start);
        let attempt = &a.actual;
        let outcome = if outcome == Outcome::Success && attempt.streaming && timing.first.is_none()
        {
            Outcome::Failure
        } else {
            outcome
        };
        if let Some(grant) = a.grant.as_ref().filter(|_| outcome == Outcome::Success) {
            // A completed user transfer still counts during grace or after a
            // target pause. It cannot prove a new outage or a changed scope.
            if let Some(source) = self
                .scopes
                .get_mut(&grant.scope)
                .filter(|s| s.enabled && s.binding == grant.binding)
                .and_then(|s| s.models.get_mut(&grant.source))
                .filter(|m| {
                    m.incident_ms.is_some()
                        && m.incident_ms == grant.incident_ms
                        && m.first_success_ms.is_none()
                })
            {
                source.first_success_ms = Some(now);
                self.revision = self.revision.saturating_add(1);
            }
        }
        if let Some(t) = self.targets.get_mut(&attempt.model) {
            // Removing a target while its POST is in flight stops quality
            // sampling, but the upstream can still impose a retry deadline.
            let limits = target(cfg, &attempt.model);
            let stamp = t.stamp();
            if limits.is_some() && a.generation == t.generation {
                if let Some(q) = &a.limits {
                    if !matches!(outcome, Outcome::Local | Outcome::Cancelled) {
                        t.record_judgment(Judgment::measure(
                            attempt.root,
                            now,
                            &timing,
                            attempt.streaming,
                            q,
                            outcome == Outcome::Success,
                        ));
                    }
                }
                self.quality
                    .record(attempt, &timing, outcome, now, a.grant.is_some());
            }
            t.terminal(
                limits,
                &cfg.claude.recovery,
                Completion {
                    now,
                    root: attempt.root,
                    identity: &attempt.identity,
                    generation: a.generation,
                    step: a.step,
                    transferred: a.grant.is_some(),
                    outcome,
                    within_slo: a
                        .limits
                        .as_ref()
                        .is_some_and(|q| timing.met(attempt.streaming, now, q)),
                },
            );
            // An identity's Retry-After can extend during a shared pause
            // without advancing the target generation or its retry time.
            if stamp != t.stamp()
                || matches!(outcome, Outcome::Capacity { retry_after_ms } if retry_after_ms > 0)
            {
                self.revision = self.revision.saturating_add(1);
            }
        } else if let Some((scope, binding)) = &a.primary_scope {
            if let Some(s) = self
                .scopes
                .get_mut(scope)
                .filter(|s| s.enabled && s.binding == *binding)
            {
                let epoch = s.epoch;
                s.source_result(attempt, outcome, timing.start, now);
                if s.epoch != epoch {
                    self.revision = self.revision.saturating_add(1);
                }
                if a.healthy_primary && !s.models.get(&attempt.model).is_some_and(|m| m.impaired) {
                    self.quality.record(attempt, &timing, outcome, now, false);
                }
            }
        }
    }

    pub fn retry_allowed(&mut self, cfg: &UntaggedConfig, now_ms: u64, attempt: &Attempt) -> bool {
        if !cfg.executing() {
            return true;
        }
        let mut normalized = attempt.clone();
        self.normalize_attempt(cfg, &mut normalized);
        let attempt = &normalized;
        let Some((name, source, actual)) = self.retries.rule_for(attempt) else {
            return !matching(cfg, attempt).is_some_and(|r| self.retry_policy(cfg, r, attempt));
        };
        let Some(rule) = cfg.claude.failover.iter().find(|r| {
            r.name == name
                && r.enabled
                && r.service_ids.contains(&attempt.service)
                && r.api_key_ids.contains(&attempt.key)
                && r.matches_source(source)
        }) else {
            return false;
        };
        let reserved = self.active.values().any(|a| {
            a.actual.root == attempt.root
                && a.actual.model == actual
                && a.timing.is_none()
                && a.grant.is_some()
                && self.targets.get(actual).is_some_and(|state| {
                    a.generation == state.generation
                        && target(cfg, actual)
                            .is_some_and(|limits| state.limit(limits) >= self.outstanding(actual))
                })
        });
        if !self.retry_policy(cfg, rule, attempt)
            || now_ms < self.last_ms
            || self
                .active
                .values()
                .any(|a| a.timing.is_some() && a.actual.root == attempt.root)
            || self
                .scopes
                .get(&scope_key(cfg, attempt, name))
                .and_then(|s| s.models.get(source))
                .is_some_and(|m| m.retry_at_ms > now_ms)
            || (source != actual && !reserved && !self.target_accepting(cfg, now_ms, actual))
        {
            return false;
        }
        if self.retries.allow(cfg, rule, now_ms, attempt) {
            self.revision = self.revision.saturating_add(1);
            return true;
        }
        false
    }

    /// A concurrent request may have sampled a few milliseconds after the
    /// last timer tick. Wake at the actual deadline instead of skipping the
    /// following second, which would break consecutive slow observations.
    pub(crate) fn next_sample_ms(&self, cfg: &UntaggedConfig) -> Option<u64> {
        self.targets
            .iter()
            .filter(|(name, _)| target(cfg, name).is_some())
            .filter_map(|(_, state)| state.next_sample_ms())
            .min()
    }

    /// Background maintenance is explicitly separate from request dispatch.
    /// No network probe, wakeup, or cross-model request is initiated here.
    pub fn tick(&mut self, cfg: &UntaggedConfig, now_ms: u64) {
        if now_ms < self.last_ms {
            return;
        }
        self.last_ms = now_ms;
        // Before schema 9 automatic rules shared outage evidence between
        // models. Split restored authorities once, preserving their clocks,
        // target budgets, quality decisions and per-model recovery state.
        let old = self
            .scopes
            .iter()
            .filter(|(key, s)| {
                !s.models.is_empty()
                    && cfg
                        .claude
                        .failover
                        .iter()
                        .any(|r| r.automatic && r.name == s.rule)
                    && **key == names(&[&s.service, &s.key, &s.rule])
            })
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in old {
            let mut old = self.scopes.remove(&key).unwrap();
            for (model, source) in std::mem::take(&mut old.models) {
                let mut split = old.clone();
                let key = names(&[&split.service, &split.key, &split.rule, &model]);
                split.retain_source(&model);
                split.models.insert(model, source);
                self.scopes.entry(key).or_insert(split);
            }
            self.revision = self.revision.saturating_add(1);
        }
        for auth in self.scopes.values_mut() {
            let epoch = auth.epoch;
            auth.reload(cfg, now_ms);
            if auth.epoch != epoch {
                self.revision = self.revision.saturating_add(1);
            }
        }
        for (name, t) in &mut self.targets {
            let Some(limits) = target(cfg, name) else {
                continue;
            };
            let stamp = t.stamp();
            let failure_floor = t.failure_floor;
            let pending = self
                .active
                .values()
                .filter(|a| a.actual.model == *name && a.generation >= failure_floor)
                .filter_map(|a| {
                    Some(Judgment::measure(
                        a.actual.root,
                        now_ms,
                        a.timing.as_ref()?,
                        a.actual.streaming,
                        a.limits.as_ref()?,
                        false,
                    ))
                });
            t.sample(now_ms, limits, &cfg.claude.recovery, pending);
            t.advance(limits, &cfg.claude.recovery, now_ms);
            if stamp != t.stamp() {
                self.revision = self.revision.saturating_add(1);
            }
        }
        if self
            .pruned_ms
            .is_none_or(|t| now_ms.saturating_sub(t) >= 1000)
        {
            let q = cfg
                .claude
                .failover
                .iter()
                .map(|r| r.partial.quality_window_seconds)
                .max()
                .unwrap_or(0);
            let retry = cfg
                .claude
                .failover
                .iter()
                .map(|r| r.partial.retry_window_seconds)
                .max()
                .unwrap_or(0);
            self.quality.prune(now_ms, ms(q));
            self.retries.prune(now_ms, ms(retry));
            self.pruned_ms = Some(now_ms);
        }
    }

    pub fn snapshot(&self, now_ms: u64) -> FailoverSnapshot {
        let scopes = self
            .scopes
            .iter()
            .filter(|(_, s)| s.enabled)
            .flat_map(|(_, s)| {
                s.models.iter().map(move |(model, m)| {
                    let source = model_key(model);
                    let target = self.targets.get(&s.target);
                    let available_targets = m.current_targets(target, now_ms);
                    let approval = if !m.approved {
                        m.approval.as_str()
                    } else if target.is_some_and(|t| t.retry_at_ms.is_some()) {
                        "target_paused"
                    } else if available_targets == 0 {
                        "target_unavailable"
                    } else if target.is_some_and(|t| t.last_limit() == 0) {
                        "target_unverified"
                    } else if m.path == Some(TransferPath::Full)
                        && s.proof.valid_until_ms.is_none_or(|t| now_ms >= t)
                    {
                        "unverified_scope"
                    } else if m.path == Some(TransferPath::Grace)
                        && s.grace_until_ms.is_none_or(|t| now_ms >= t)
                    {
                        "recovery_not_authorized"
                    } else {
                        m.approval.as_str()
                    };
                    FailoverScopeSnapshot {
                        rule: s.rule.clone(),
                        service: s.service.clone(),
                        key: s.key.clone(),
                        model: model.clone(),
                        target: s.target.clone(),
                        path: m.path,
                        reason: m.reason.clone(),
                        last_decision_ms: m.last_decision_ms,
                        approved: matches!(approval, "approved" | "limited_recovery"),
                        approval: approval.to_owned(),
                        proof_status: s.proof.status,
                        scope_size: s.proof.scope_size,
                        confirmed: s.proof.confirmed,
                        valid_until_ms: s.proof.valid_until_ms,
                        current_verified: m.covered,
                        available_targets,
                        first_success_ms: m.first_success_ms,
                        group_status: s.group_status,
                        first_return_success_ms: m.return_success_ms,
                        incident_ms: m.incident_ms,
                        opened_ms: s.opened_ms,
                        grace_until_ms: s.grace_until_ms,
                        gap: m.gap,
                        extra: m.extra,
                        transferred: self
                            .active
                            .values()
                            .filter(|a| {
                                a.grant.as_ref().is_some_and(|g| {
                                    a.actual.service == s.service
                                        && a.actual.key == s.key
                                        && g.source_key == source
                                })
                            })
                            .count(),
                        remaining: m.remaining,
                        stable_capacity: m.stable_capacity,
                        demand: m.demand,
                        capacity: m.capacity,
                        free: m.free,
                        pinned: m.pinned,
                        restored_ms: m.restored_ms,
                    }
                })
            })
            .collect();
        let targets = self
            .targets
            .iter()
            .map(|(model, t)| TransferTargetSnapshot {
                model: model.clone(),
                status: t.status(),
                inflight: self.outstanding(model),
                limit: t.last_limit(),
                tokens: t.last_tokens(now_ms),
                retry_at_ms: t.retry_at_ms,
                generation: t.generation,
                probe_successes: t.successes(),
                slow_count: t.slow_count,
                slow_total: t.slow_total,
                failure_count: t.failures(),
            })
            .collect();
        FailoverSnapshot {
            revision: self.revision,
            scopes,
            targets,
        }
    }
}
