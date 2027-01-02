//! Read-only snapshots. Previews clone the decision controller rather than
//! allocating a slot or starting a test generation.
use super::policy::{PlanMode, Request};
use super::*;
use crate::ScoreExplanation;
use crosslane_core::config::{AccountGroup, ProxyServiceConfig, SchedulingScope};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

impl policy::Plan {
    /// Change only the primary in this disposable plan. Never mint a target
    /// identity, relax a payload check, or change a shared target budget.
    fn simulate(&mut self, scenario: RouteScenario, now: u64) -> bool {
        use crate::catalog::ProofStatus::{Absent, Present};
        let Some(input) = &mut self.transfer else {
            return false;
        };
        if !input.valid_scope || input.proof.scope_size == 0 {
            return false;
        }
        let known_for_group = || {
            input.known_model
                || crosslane_kiro::catalog::static_claude_ids()
                    .iter()
                    .any(|m| policy::equivalent(m, &input.attempt.model))
        };
        match scenario {
            RouteScenario::Current => return false,
            RouteScenario::Shortage if !input.verified_source => return false,
            RouteScenario::Shortage => {
                input.capacity_shortage = true;
                // Simulate one excess request without erasing the observed
                // roster or converting a real approval into a zero-seat case.
                input.demand = input.demand.max(
                    input
                        .capacity
                        .saturating_add(input.temporary)
                        .saturating_add(1),
                );
            }
            RouteScenario::ModelAbsent | RouteScenario::GroupAbsent => {
                if !input.known_model
                    && !(scenario == RouteScenario::GroupAbsent && known_for_group())
                {
                    return false;
                }
                input.model_status = Absent;
                input.group_status = if scenario == RouteScenario::GroupAbsent {
                    Absent
                } else {
                    Present
                };
                input.proof.status = Absent;
                input.proof.confirmed = input.proof.scope_size;
                input.proof.started_ms = Some(now);
                input.proof.finished_ms = Some(now);
                input.proof.valid_until_ms = Some(now.saturating_add(1));
                input.proof.first_positive_ms = None;
                input.proof.pending_since_ms = None;
                input.capacity_shortage = false;
                input.capacity = 0;
                self.preview.absent = true;
            }
            RouteScenario::Recovered => {
                if !input.verified_source && !known_for_group() {
                    return false;
                }
                input.capacity_shortage = false;
                input.capacity = input.capacity.max(input.demand.max(1));
                input.free = 1;
                input.source_wait_ms = Some(0);
                input.proof.status = Present;
                input.proof.confirmed = input.proof.scope_size;
                input.group_status = Present;
                input.model_status = Present;
                input.proof.started_ms = None;
                input.proof.finished_ms = None;
                input.proof.pending_since_ms = None;
                input.proof.renewal_due = false;
                input.proof.first_positive_ms = Some(now);
                input.proof.last_positive_ms = Some(now);
                input.proof.valid_until_ms = None;
                input.member_loss = false;
                input.sustained_load = false;
                self.preview.absent = false;
                self.preview.eligible = 1;
                self.preview.visible = true;
                self.preview.reason = "available".into();
                self.preview.capacity = input.capacity;
                self.preview.group = Some(AccountGroup::Claude);
                // Keep the source and history visible, with no transfer.
                self.targets.clear();
                return true;
            }
        }
        input.free = 0;
        input.source_wait_ms = None;
        input.burst_ready = false;
        input.burst_slots = 0;
        input.stable_capacity = 0;
        input.stable_identities.clear();
        self.normal.clear();
        self.preview.capacity = input.capacity;
        self.preview.eligible = 0;
        self.preview.reason = "at_capacity".into();
        if let Some(reasons) = &mut self.reasons {
            for reason in reasons.values_mut() {
                if *reason == "available" {
                    *reason = "at_capacity"
                }
            }
        }
        true
    }

    pub(super) fn diagnosis(
        &self,
        req: &Request,
        now: u64,
        generation: u64,
        decision: Option<&crate::failover::TransferDecision>,
    ) -> Value {
        use crate::catalog::ProofStatus::Absent;
        let input = self.transfer.as_ref();
        let transfer = decision.is_some_and(|d| d.allowed) && !self.targets.is_empty();
        let primary = !transfer && (!self.normal.is_empty() || self.preview.reason == "available");
        let trigger = input.and_then(|i| {
            if i.proof.status == Absent {
                Some(if i.group_status == Absent {
                    "claude_group_empty"
                } else {
                    "model_absent"
                })
            } else if i.capacity_shortage && i.free == 0 && !i.burst_ready {
                Some("capacity_shortage")
            } else if i.member_loss {
                Some("member_loss")
            } else {
                None
            }
        });
        let blocked = (!transfer && (!primary || trigger.is_some())).then(|| {
            req.route
                .transfer_blocked
                .unwrap_or_else(|| decision.map_or(self.preview.reason.as_str(), |d| d.reason))
        });
        let mut value = json!({
            "sampled_at_ms":now,"policy_generation":generation,
            "input_model":req.route.source, "mapping_rule":req.route.legacy_mapping.as_ref().or(req.route.mapping.as_ref()),
            "scheduled_model":req.model, "fallback_model":req.route.target, "fallback_rule":req.route.failover,
            "trigger":trigger, "blocked_by":blocked, "sent_model":null,
            "decision":if transfer {"transfer"} else if primary {"primary"} else {"blocked"},
            "reason":decision.map_or(self.preview.reason.as_str(),|d|d.reason)
        });
        if let Some(i) = input {
            value["evidence"] = json!({"model_status":i.model_status,"group_status":i.group_status,
                "proof":i.proof, "rounds":if i.proof.status==Absent {2} else {u8::from(i.proof.pending_since_ms.is_some())},
                "next_check_ms":i.next_catalog_check_ms,"catalog_valid_until_ms":i.catalog_valid_until_ms, "valid_scope":i.valid_scope,"verified_source":i.verified_source,"known_model":i.known_model});
            value["capacity"] = json!({"ordinary":i.capacity,"free":i.free,"burst_ready":i.burst_ready,
                "active":i.primary_sent,"reserved":i.primary_reserved,"burst_slots":i.burst_slots,
                "queued":i.queued,"demand":i.demand,"gap":decision.map(|d|d.gap),
                "transfer_sent":i.transfer_sent,"transfer_reserved":i.transfer_reserved,
                "transferred":decision.map(|d|d.transferred),"remaining":decision.map(|d|d.remaining),
                "next_start_ms":decision.and_then(|d|d.next_start_ms)});
        }
        value
    }
}

impl Live {
    /// An automatic rule may supersede a service's static mapping only
    /// when all its enabled Kiro accounts participate in the schedule.
    pub(super) fn service_fully_scheduled(&self, service: &ProxyServiceConfig) -> bool {
        let Some(policy) = self.configured() else {
            return false;
        };
        if policy.scope == SchedulingScope::All
            || (policy.scope == SchedulingScope::Untagged
                && service.uses_global_account_pool()
                && service.account_ids.is_empty())
        {
            return true;
        }
        let mut any = false;
        for (id, row) in &self.inventory {
            let account = &row.info;
            if account.enabled && service.includes_provider_account("kiro", id, &account.tags) {
                if !policy.includes(&account.tags) {
                    return false;
                }
                any = true;
            }
        }
        any
    }

    /// Count physical sends, excluding reversible reservations and queue
    /// entries. This is instance-wide, independent of the requested model.
    fn managed_inflight(&self) -> Value {
        if !self.enforcing() && !self.retiring() && self.attempts.is_empty() {
            return Value::Null;
        }
        let (mut claude, mut other, mut ungrouped, mut transferred) =
            (0usize, 0usize, 0usize, 0usize);
        for a in self.attempts.values().filter(|a| a.sent_ms.is_some()) {
            match a.group {
                Some(AccountGroup::Claude) => claude += 1,
                Some(AccountGroup::NonClaude) => other += 1,
                None => ungrouped += 1,
            }
            transferred += usize::from(a.transfer);
        }
        let total = claude + other + ungrouped;
        json!({
            "total":total, "claude":claude, "non_claude":other, "ungrouped":ungrouped,
            "transferred":transferred, "reserved":self.attempts.len() - total,
        })
    }

    pub(super) fn preview(
        &self,
        req: &Request,
        now: u64,
    ) -> (RoutePreview, HashMap<String, &'static str>) {
        self.preview_scenario(req, now, RouteScenario::Current, false)
    }

    fn preview_scenario(
        &self,
        req: &Request,
        now: u64,
        scenario: RouteScenario,
        detail: bool,
    ) -> (RoutePreview, HashMap<String, &'static str>) {
        let rows = self.inventory(now, false);
        let mut plan = match self.plan(req, &rows, now, PlanMode::Explain) {
            Ok(plan) => plan,
            Err(_) => {
                return (
                    RoutePreview {
                        model: req.model.clone(),
                        reason: "policy_changed".into(),
                        ..Default::default()
                    },
                    HashMap::new(),
                )
            }
        };
        if detail {
            let had_primary = !plan.normal.is_empty();
            self.protect_waiters(req, &mut plan, &rows, now);
            if had_primary && plan.normal.is_empty() {
                plan.preview.reason = "at_capacity".into();
            }
        }
        let applied = plan.simulate(scenario, now);
        let controller = if self.enforcing() {
            &self.persistent.failover
        } else {
            &self.shadow_failover
        };
        let decision = self.configured().and_then(|cfg| {
            plan.transfer.as_ref().map(|input| {
                if applied && scenario == RouteScenario::Recovered {
                    crate::failover::TransferDecision {
                        reason: "primary_available",
                        ..Default::default()
                    }
                } else {
                    let mut d = controller.preview(cfg, now, input);
                    if d.allowed
                        && (d.remaining <= plan.prior_scope
                            || d.rule_remaining <= plan.prior_rule
                            || d.shared_remaining <= plan.prior_transfers)
                    {
                        d.allowed = false;
                        d.remaining = 0;
                        d.reason = "earlier_waiter";
                    }
                    d
                }
            })
        });
        // Admission checks the identity again in reserve(). A read-only
        // preview must apply the same backoff before reporting candidates.
        if let Some(input) = &plan.transfer {
            plan.targets.retain(|target| {
                if controller.transfer_in_backoff(&input.target, &target.identity, now) {
                    if let Some(reasons) = &mut plan.reasons {
                        reasons.insert(target.id.clone(), "transfer_backoff");
                    }
                    return false;
                }
                true
            });
        }
        if detail {
            let mut routing = plan.diagnosis(req, now, self.policy_generation, decision.as_ref());
            routing["scenario"] = json!(scenario);
            routing["scenario_applied"] = applied.into();
            if applied
                && matches!(
                    scenario,
                    RouteScenario::ModelAbsent
                        | RouteScenario::GroupAbsent
                        | RouteScenario::Recovered
                )
            {
                // A projected deadline permits evaluation on the clone only.
                routing["evidence"]["proof"]["valid_until_ms"] = Value::Null;
                routing["evidence"]["next_check_ms"] = Value::Null;
                routing["evidence"]["catalog_valid_until_ms"] = Value::Null;
            }
            if applied && scenario == RouteScenario::Recovered {
                routing["capacity"]["remaining"] = Value::Null;
            }
            if let (Some(input), Some(cfg)) = (&plan.transfer, self.configured()) {
                routing["history"] = json!(controller.history(cfg, input));
            }
            plan.preview.diagnostics = Some(routing);
        }
        let mut reasons = plan.reasons.take().unwrap_or_default();
        if decision.as_ref().is_some_and(|d| d.allowed) {
            for c in &plan.targets {
                reasons.insert(c.id.clone(), "transfer_available");
            }
        }
        (
            if applied && scenario == RouteScenario::Recovered {
                plan.preview
            } else {
                plan.project(decision.as_ref())
            },
            reasons,
        )
    }
}

impl AccountPool {
    /// Admin totals include both queues. A managed wait must never take a
    /// position from the independent legacy admission limit or vice versa.
    pub fn queued(&self) -> usize {
        let legacy = self.legacy_queued.load(Ordering::Relaxed);
        legacy.saturating_add(lock(&self.scheduler.live).waiting_requests().count())
    }

    /// The legacy queue has no service/key attribution. Expose only
    /// matching managed work on scoped admin requests.
    pub fn scoped_queued(&self, service: &str, key: &str) -> usize {
        lock(&self.scheduler.live)
            .waiting_requests()
            .filter(|req| {
                (service.is_empty() || req.route.service == service)
                    && (key.is_empty() || req.route.key == key)
            })
            .count()
    }

    pub fn policy_generation(&self) -> u64 {
        lock(&self.scheduler.live).policy_generation
    }

    pub fn scheduling_enabled(&self) -> bool {
        self.scheduler.enabled()
    }

    pub fn scheduling_active(&self) -> bool {
        self.scheduler.enabled() && lock(&self.scheduler.live).enforcing()
    }

    /// Resolve once across this service's current catalogs. A busy account
    /// still advertises its version, so queue pressure cannot change the ID.
    /// The scheduler then measures capacity for that single version.
    pub fn resolve_kiro_model(
        &self,
        model: &str,
        ids: &HashSet<String>,
        scheduled: bool,
    ) -> Option<String> {
        let models = lock(&self.scheduler.live).catalog_ids(model, ids.iter(), scheduled);
        crosslane_translate::model::resolve_dynamic_model(model, &models)
    }

    /// Preserve discovered names when a service temporarily loses Claude.
    /// The serving layer still checks visibility and the key's model ACL.
    pub fn claude_source_ids(&self, ids: &HashSet<String>) -> Vec<String> {
        let live = lock(&self.scheduler.live);
        let mut sources = std::collections::BTreeSet::new();
        for row in ids.iter().filter_map(|id| live.inventory.get(id)) {
            if row.info.enabled && live.manages(&row.info.tags) {
                sources.extend(live.persistent.catalog.last_claude_ids(&row.key));
            }
        }
        sources.into_iter().cloned().collect()
    }

    pub fn service_fully_scheduled(&self, service: &ProxyServiceConfig) -> bool {
        lock(&self.scheduler.live).service_fully_scheduled(service)
    }

    pub async fn explain_route(
        &self,
        model: &str,
        ids: &HashSet<String>,
        route: &RouteRequest,
    ) -> (RoutePreview, Vec<ScoreExplanation>) {
        self.explain_scenario(model, ids, route, RouteScenario::Current)
            .await
    }

    pub async fn explain_scenario(
        &self,
        model: &str,
        ids: &HashSet<String>,
        route: &RouteRequest,
        scenario: RouteScenario,
    ) -> (RoutePreview, Vec<ScoreExplanation>) {
        let mut scores = self.explain_legacy(model, route).await;
        scores.retain(|s| ids.contains(&s.account_id));
        if !self.scheduler.enabled() {
            return (self.legacy_preview(model, ids).await, scores);
        }
        let live = lock(&self.scheduler.live);
        let req = Request::new(&live, model, route, Some(ids), &HashSet::new());
        let (preview, reasons) = live.preview_scenario(&req, scheduling_time_ms(), scenario, true);
        if live.enforcing()
            || live.retiring()
            || route.group.is_some()
            || route.failover.is_some()
            || live.quarantined
        {
            for score in &mut scores {
                let reason = reasons
                    .get(&score.account_id)
                    .copied()
                    .unwrap_or("not_authorized");
                score.eligible =
                    matches!(reason, "available" | "transfer_available" | "at_capacity");
                score.reason = reason.to_owned();
                if !score.eligible {
                    score.score = f64::INFINITY;
                }
            }
        }
        (preview, scores)
    }

    pub async fn explain(&self, model: &str) -> Vec<ScoreExplanation> {
        if !self.scheduler.enabled() {
            return self.explain_legacy(model, &RouteRequest::default()).await;
        }
        let ids = self
            .accounts
            .read()
            .await
            .keys()
            .cloned()
            .collect::<HashSet<_>>();
        self.explain_route(model, &ids, &RouteRequest::default())
            .await
            .1
    }

    /// Only administrative IDs and aggregate statistics. No credentials,
    /// email addresses, user prompts or upstream identity material.
    pub fn schedule_snapshot(&self, model: &str) -> Option<Value> {
        if !self.scheduler.enabled() {
            return None;
        }
        let live = lock(&self.scheduler.live);
        let now = scheduling_time_ms();
        let rows = live.inventory(now, false);
        let report = live.rotation().report_at(now);
        let measured =
            (live.enforcing() || live.retiring()) && !live.quarantined && !report.traffic_truncated;
        let mut queued = self.legacy_queued.load(Ordering::Relaxed);
        let mut oldest_wait_ms = None;
        for req in live.waiting_requests() {
            queued = queued.saturating_add(1);
            oldest_wait_ms = oldest_wait_ms.max(req.route.root.current_wait_ms());
        }
        let mode = if live.quarantined {
            "isolated"
        } else if live.retiring() {
            "retiring"
        } else {
            match live.configured()?.mode {
                crosslane_core::config::UntaggedMode::Observe => "observe",
                crosslane_core::config::UntaggedMode::Enforce => "enforce",
                crosslane_core::config::UntaggedMode::Hold => "hold",
            }
        };
        let current = if live.enforcing() || live.retiring() {
            &live.persistent.failover
        } else {
            &live.shadow_failover
        };
        let fault = current.snapshot(now);
        let mut claude = 0;
        let mut other = 0;
        let mut unknown = 0;
        let mut pending = 0;
        let mut accounts = Vec::new();
        for row in rows {
            if !row.managed && !live.persistent.rotation.blocked(&row.key) {
                continue;
            }
            let view = live.rotation().view(&row.key, model);
            // A released identity is routed by the legacy selector but
            // its verified catalog still describes the same capabilities.
            let group = if row.released && row.managed {
                row.catalog.group
            } else {
                row.group()
            };
            match group {
                Some(AccountGroup::Claude) => claude += 1,
                Some(AccountGroup::NonClaude) => other += 1,
                None => {
                    unknown += 1;
                    pending +=
                        usize::from(row.catalog.status == crate::catalog::CatalogStatus::Pending);
                }
            }
            let reason = if !row.ready() {
                row.reason
            } else if row.released {
                "legacy"
            } else if row.group() == Some(AccountGroup::Claude) {
                view.reason
            } else if live.persistent.rotation.blocked(&row.key) {
                "prior_rotation"
            } else if row.group().is_none() {
                "catalog_unverified"
            } else {
                "available"
            };
            accounts.push(json!({
                "account_id":row.id,"group":group,"released":row.released,"catalog":row.catalog.status,"catalog_source":row.catalog.source,
                "health":format!("{:?}",row.health).to_ascii_lowercase(),
                "confirmations":row.catalog.confirmations,
                "verified_at_ms":row.catalog.verified_at_ms,"valid_until_ms":row.catalog.valid_until_ms,
                "phase":if row.released { "legacy" } else { view.phase.as_str() },"deadline_ms":view.deadline_ms,"rest_until_ms":view.rest_until_ms,
                "original_deadline_ms":view.original_deadline_ms,"extended":view.original_deadline_ms.is_some(),
                "active":row.active,"sent":row.sent,"ordinary":view.ordinary,"stable":view.stable,
                "unlimited":row.group()==Some(AccountGroup::NonClaude),"burst":view.burst,
                "watch":view.watch,"hot":view.hot,"trial":view.trial,"frozen":view.frozen,"loss":view.loss,
                "mean":view.short_mean,"full_ratio":view.full_ratio,"continuous_full_ms":view.full_ms,
                "over_target_ms":view.over_target_ms,"excess_ms":view.excess_ms,"starts":view.starts,
                "reason":reason,
            }));
        }
        let metrics = live.metrics.clone();
        let policy = live.configured().or(live.persistent.last_enforced.as_ref());
        let capacity = live
            .configured()
            .and_then(|cfg| cfg.claude.failover.iter().find(|r| r.automatic));
        let mut result = json!({
            "pending_accounts":pending,
            "refresh_seconds":policy.map(|cfg| cfg.catalog.refresh_seconds),
            "confirmation_interval_seconds":policy.map(|cfg| cfg.catalog.confirmation_interval_seconds),
            "absence_confirmations":policy.map(|cfg| cfg.catalog.absence_confirmations),
            "failover_preset":policy.and_then(|cfg| cfg.failover_preset),
            "capacity_fallback_model":capacity.map(|_| &live.policy.pool.capacity_failover.target_model),
            "capacity_fallback_when":capacity.map(|r| r.when),
            "capacity_fallback_triggers":capacity.filter(|r| r.partial.mode.executing()).map(|r| &r.partial.triggers),
            "scope":policy.map(|cfg| cfg.scope), "tags":policy.map(|cfg| &cfg.tags),
            "mode":mode,"claude_accounts":claude,"non_claude_accounts":other,"unknown_accounts":unknown,
            "on_duty":report.on_duty,"resting":report.resting,"draining":report.draining,
            "ordinary_slots":report.ordinary,"active":report.active,"queued":queued,
            "oldest_wait_ms":oldest_wait_ms, "managed_inflight":live.managed_inflight(),
            "transfers":live.attempts.values().filter(|a|a.transfer).count(),
            "rotation":report,"failover":fault,"accounts":accounts,"storage_error":live.storage_error,
            "checkpoint":live.durable,"policy_generation":live.policy_generation,
            "shared":{"claude_available":live.shared.claude,"other_available":live.shared.other,
                "waiting":live.shared.waiting,"native_waiting":live.shared.native_waiting}
        });
        drop(live);
        let (gateway_5s, gateway_60s) = lock(&self.scheduler.gateway).qps(scheduling_time_ms());
        result["qps"] = json!({
            "gateway_5s":gateway_5s, "gateway_60s":gateway_60s,
            "claude_5s":measured.then_some(report.roots_5s as f64 / 5.),
            "claude_60s":measured.then_some(report.roots_60s as f64 / 60.)
        });
        result["metrics"] = metrics.snapshot(now);
        Some(result)
    }
}

/// A compact operator view without account credentials, service secrets or
/// the actual input. Never advance a handoff to produce a notification.
#[derive(Default)]
pub struct ScheduleHealth {
    pub at_ms: u64,
    pub enforcing: bool,
    pub storage_error: Option<String>,
    pub known_claude: bool,
    pub ready: bool,
    pub unverified: usize,
    pub preparation_ms: u64,
    pub rotation: crate::rotation::Report,
    pub failover: crate::failover::FailoverSnapshot,
    pub denied: BTreeMap<String, Vec<String>>,
    /// Distinct eligible Claude identities and their local IDs, used only
    /// for joining authoritative upstream quota observations in the daemon.
    pub quota_accounts: BTreeMap<String, String>,
    pub regions: Vec<String>,
    pub models: Vec<String>,
}

impl AccountPool {
    pub fn schedule_health(&self) -> Option<ScheduleHealth> {
        if !self.scheduler.enabled() {
            return None;
        }
        let live = lock(&self.scheduler.live);
        let now = scheduling_time_ms();
        let mut health = ScheduleHealth {
            at_ms: now,
            enforcing: live.enforcing(),
            storage_error: live.storage_error.clone(),
            preparation_ms: live
                .active_policy()
                .map_or(0, |c| c.rotation.prepare_minutes.saturating_mul(60_000)),
            rotation: live.rotation().report(),
            failover: live.persistent.failover.snapshot(now),
            regions: live
                .persistent
                .region_backoff
                .iter()
                .filter(|(_, t)| **t > now)
                .map(|(r, _)| r.clone())
                .collect(),
            models: live
                .persistent
                .model_backoff
                .iter()
                .filter(|(_, t)| **t > now)
                .map(|(r, _)| r.clone())
                .collect(),
            ..Default::default()
        };
        for row in live
            .inventory(now, false)
            .into_iter()
            .filter(|row| row.enabled && row.managed)
        {
            health.known_claude |= row.catalog.seen_claude;
            use crate::catalog::CatalogStatus;
            let trusted = matches!(
                row.catalog.status,
                CatalogStatus::Claude
                    | CatalogStatus::NonClaude
                    | CatalogStatus::Pending
                    | CatalogStatus::Empty
            ) && row.catalog.verified_at_ms.is_some()
                && row.catalog.valid_until_ms.is_some_and(|end| end > now);
            health.ready |= trusted;
            health.unverified += usize::from(!trusted);
            if trusted
                && row.group() == Some(AccountGroup::Claude)
                && (row.ready() || row.reason == "updating")
                && !row.credit_blocked
                && row
                    .catalog
                    .models
                    .iter()
                    .any(|id| crate::catalog::is_claude(id) && !row.catalog.blocked.contains(id))
            {
                health
                    .quota_accounts
                    .insert(row.key.clone(), row.id.clone());
            }
            for model in live.persistent.catalog.unresolved_denials(&row.key) {
                health
                    .denied
                    .entry(model.clone())
                    .or_default()
                    .push(row.id.clone());
            }
        }
        Some(health)
    }
}
