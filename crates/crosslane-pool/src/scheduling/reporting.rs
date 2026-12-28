//! Read-only snapshots. Previews clone the decision controller rather than
//! allocating a slot or starting a test generation.
use super::policy::{PlanMode, Request};
use super::*;
use crate::ScoreExplanation;
use crosslane_core::config::AccountGroup;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

impl Live {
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
        let decision = self.configured().and_then(|cfg| {
            plan.transfer.as_ref().map(|input| {
                let controller = if cfg.executing() {
                    &self.persistent.failover
                } else {
                    &self.shadow_failover
                };
                controller.preview(cfg, now, input)
            })
        });
        let mut reasons = plan.reasons.take().unwrap_or_default();
        if decision.as_ref().is_some_and(|d| d.allowed) {
            for c in &plan.targets {
                reasons.insert(c.id.clone(), "transfer_available");
            }
        }
        (plan.project(decision.as_ref()), reasons)
    }
}

impl AccountPool {
    /// Admin totals include both queues. A managed wait must never take a
    /// position from the independent legacy admission limit or vice versa.
    pub fn queued(&self) -> usize {
        let legacy = self.legacy_queued.load(Ordering::Relaxed);
        legacy.saturating_add(lock(&self.scheduler.live).waiting_requests().count())
    }

    pub fn scheduling_enabled(&self) -> bool {
        self.scheduler.enabled()
    }

    pub fn scheduling_active(&self) -> bool {
        self.scheduler.enabled() && lock(&self.scheduler.live).enforcing()
    }

    pub async fn explain_route(
        &self,
        model: &str,
        ids: &HashSet<String>,
        route: &RouteRequest,
    ) -> (RoutePreview, Vec<ScoreExplanation>) {
        let mut scores = self.explain_legacy(model).await;
        scores.retain(|s| ids.contains(&s.account_id));
        if !self.scheduler.enabled() {
            return (self.legacy_preview(model, ids).await, scores);
        }
        let live = lock(&self.scheduler.live);
        let req = Request::new(&live, model, route, Some(ids), &HashSet::new());
        let (preview, reasons) = live.preview(&req, scheduling_time_ms());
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
            return self.explain_legacy(model).await;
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
        let mut result = json!({
            "pending_accounts":pending,
            "refresh_seconds":policy.map(|cfg| cfg.catalog.refresh_seconds),
            "confirmation_interval_seconds":policy.map(|cfg| cfg.catalog.confirmation_interval_seconds),
            "absence_confirmations":policy.map(|cfg| cfg.catalog.absence_confirmations),
            "failover_preset":policy.and_then(|cfg| cfg.failover_preset),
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
