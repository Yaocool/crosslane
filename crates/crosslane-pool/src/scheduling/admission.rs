//! A single queue for protected requests. Each wakeup re-evaluates the
//! original permission intersection under the same lock as the slot grant.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use super::lease::Binding;
use super::policy::{Choice, Plan, PlanMode, Request};
use super::{
    lock, next_id, scheduling_time_ms, Inventory, Live, RoutePreview, RouteRequest, WaitGuard,
};
use crate::failover::TransferPath;
use crate::{AccountLease, AccountPool, PoolError};
use crosslane_core::config::UntaggedConfig;

pub(super) struct Waiting {
    pub request: Arc<Request>,
}

impl Waiting {
    pub(super) fn current(&self, live: &Live) -> bool {
        !self.request.route.root.expired()
            && self.request.valid(live)
            && self.request.has_authorized_member(live)
    }
}

/// Dropping the pending future always removes the one queue entry, including
/// cancellation before a wakeup has been polled.
struct Waiter<'a> {
    pool: &'a AccountPool,
    branch: u64,
    clock: Option<WaitGuard>,
}
impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        if self.clock.take().is_some() {
            let mut live = lock(&self.pool.scheduler.live);
            if let Some(i) = live
                .queue
                .iter()
                .position(|w| w.request.branch == self.branch)
            {
                if let Some(w) = live.queue.remove(i) {
                    live.metrics.denied(scheduling_time_ms(), &w.request, None);
                }
            }
            drop(live);
            self.pool.notify.notify_waiters();
        }
    }
}

pub(super) struct StreamTicket {
    pool: AccountPool,
    id: u64,
}

impl Drop for StreamTicket {
    fn drop(&mut self) {
        if lock(&self.pool.scheduler.live)
            .stream_waiting
            .remove(&self.id)
            .is_some()
        {
            self.pool.notify.notify_waiters();
        }
    }
}

impl AccountPool {
    pub(super) fn stream_wait(&self, req: Arc<Request>) -> Result<WaitGuard, PoolError> {
        let mut live = lock(&self.scheduler.live);
        if !req.valid(&live) || !req.has_authorized_member(&live) {
            return Err(PoolError::RouteChanged);
        }
        live.claim_wait(&req)?;
        let id = next_id();
        let mut guard = req.route.root.waiting();
        live.stream_waiting.insert(id, req);
        guard.1 = Some(StreamTicket {
            pool: self.clone(),
            id,
        });
        Ok(guard)
    }
}

pub(super) struct Grant {
    pub id: u64,
    pub choice: Choice,
    pub reason: Option<&'static str>,
    pub required: u64,
}

enum Decision {
    Granted(Grant),
    Wait(Duration),
    Rejected(PoolError),
}

impl Live {
    pub(super) fn waiting_requests(&self) -> impl Iterator<Item = &Arc<Request>> {
        self.queue
            .iter()
            .map(|waiter| &waiter.request)
            .chain(self.stream_waiting.values())
            .filter(|req| !req.route.root.expired())
    }

    // A shorter deadline is final even if a busy executor has not yet
    // polled the old task. Free its place before admitting another waiter.
    fn expire_waiters(&mut self, now: u64) {
        self.queue.retain(|waiter| {
            if waiter.request.route.root.expired() {
                self.metrics
                    .denied(now, &waiter.request, Some(&PoolError::QueueTimeout));
                false
            } else {
                true
            }
        });
        self.stream_waiting
            .retain(|_, req| !req.route.root.expired());
    }

    // A revoked service cannot keep a queue place until its task is polled.
    // Recheck only on policy or membership changes, not on each admission.
    pub(super) fn recheck_waiters(&mut self, now: u64) {
        if self.queue.is_empty() && self.stream_waiting.is_empty() {
            return;
        }
        self.expire_waiters(now);
        let serving = self.active_policy().is_some();
        let mut queue = std::mem::take(&mut self.queue);
        queue.retain(|waiter| {
            if serving && waiter.current(self) {
                return true;
            }
            self.metrics
                .denied(now, &waiter.request, Some(&PoolError::RouteChanged));
            false
        });
        self.queue = queue;
        let mut streams = std::mem::take(&mut self.stream_waiting);
        streams.retain(|_, req| {
            if serving && req.valid(self) && req.has_authorized_member(self) {
                return true;
            }
            // Wake a blocked transport too. It has not sent any bytes.
            req.route.root.limit(Duration::ZERO);
            false
        });
        self.stream_waiting = streams;
    }

    pub(super) fn active_policy(&self) -> Option<&UntaggedConfig> {
        self.configured()
            .filter(|cfg| cfg.executing())
            .or(self.persistent.last_enforced.as_ref())
    }

    fn claim_wait(&mut self, req: &Request) -> Result<(), PoolError> {
        let now = scheduling_time_ms();
        self.expire_waiters(now);
        let cfg = self
            .active_policy()
            .ok_or(PoolError::RouteChanged)?
            .claude
            .queue
            .clone();
        let budget = req.route.root.remaining().unwrap_or_default();
        if budget.is_zero() || req.probe {
            return Err(PoolError::QueueTimeout);
        }
        let service = &req.route.service;
        let total = self.queue.len() + self.stream_waiting.len();
        let same = self
            .queue
            .iter()
            .map(|w| &w.request)
            .chain(self.stream_waiting.values())
            .filter(|w| &w.route.service == service)
            .count();
        let competing = total != same
            || self
                .contender
                .as_ref()
                .is_some_and(|(other, until)| other != service && *until > now);
        if total >= cfg.capacity
            || competing
                && same
                    >= cfg
                        .capacity
                        .saturating_sub(cfg.protected_per_other_scope)
                        .max(1)
        {
            if same == 0 && total > 0 && cfg.capacity > 1 && cfg.protected_per_other_scope > 0 {
                self.contender = Some((
                    service.clone(),
                    now.saturating_add(budget.as_millis() as u64),
                ));
            }
            return Err(PoolError::QueueFull);
        }
        if self
            .contender
            .as_ref()
            .is_some_and(|(other, until)| other == service || *until <= now)
        {
            self.contender = None;
        }
        Ok(())
    }

    fn manage(&self, req: &Request) -> bool {
        if self.quarantined {
            return self.storage_error.as_deref() == Some("invalid_checkpoint")
                || req.route.group.is_some()
                || req.route.failover.is_some()
                || req.ids.keys().any(|id| {
                    self.inventory.get(id).is_none_or(|r| {
                        self.manages(&r.info.tags)
                            || r.duplicate
                            || self.persistent.rotation.blocked(&r.key)
                    })
                });
        }
        let restricted = req.route.group.is_some() || req.route.failover.is_some();
        if !self.enforcing() && !self.retiring() {
            return false;
        }
        restricted
            || req.ids.keys().any(|id| {
                self.inventory.get(id).is_some_and(|row| {
                    self.manages(&row.info.tags) || self.persistent.rotation.blocked(&row.key)
                })
            })
    }

    pub(super) fn protect_waiters(
        &self,
        req: &Request,
        plan: &mut Plan,
        rows: &Inventory,
        now: u64,
    ) {
        if self.queue.is_empty() || (plan.normal.is_empty() && plan.targets.is_empty()) {
            return;
        }
        let current = self
            .queue
            .iter()
            .position(|w| w.request.branch == req.branch);
        let this_service = &req.route.service;
        let mut held = HashMap::<String, usize>::new();
        // A release often frees one lane for a full queue. Once that lane
        // is spoken for, another plan cannot restore ordinary capacity.
        let mut left = plan
            .normal
            .iter()
            .fold(0usize, |total, c| total.saturating_add(c.free));
        // Distinct scopes share a physical target, but their individual
        // deficits and partial limits must not be debited twice.
        let mut prior_grants: Vec<&Request> = Vec::new();
        let reserved = self
            .attempts
            .values()
            .any(|a| a.request.branch == req.branch);
        for (i, waiting) in self.queue.iter().enumerate() {
            if left == 0 && plan.transfer.is_none() {
                break;
            }
            let prior = &waiting.request;
            if prior.branch == req.branch
                || prior.route.retry && !req.route.retry
                || !waiting.current(self)
                || reserved && prior.branch > req.branch
            {
                continue;
            }
            if let Some(position) = current {
                let preferred = if prior.route.retry != req.route.retry {
                    !prior.route.retry
                } else if &prior.route.service == this_service {
                    i < position
                } else if self.last_served.as_ref() == Some(this_service) {
                    true
                } else if self.last_served.as_ref() == Some(&prior.route.service) {
                    false
                } else {
                    i < position
                };
                if !preferred {
                    continue;
                }
            }
            let Ok(earlier) = self.plan(prior, rows, now, PlanMode::Dispatch) else {
                continue;
            };
            if !reserved && !earlier.targets.is_empty() {
                if let (Some(cfg), Some(own), Some(other)) = (
                    self.configured(),
                    plan.transfer.as_ref(),
                    earlier.transfer.as_ref(),
                ) {
                    if super::policy::equivalent(&own.target, &other.target) && other.eligible {
                        let allowed = self.persistent.failover.preview(cfg, now, other);
                        let prior_scope = prior_grants
                            .iter()
                            .filter(|q| prior.demand_matches(q))
                            .count();
                        let prior_rule = prior_grants
                            .iter()
                            .filter(|q| q.route.failover == prior.route.failover)
                            .count();
                        if allowed.allowed
                            && allowed.remaining > prior_scope
                            && allowed.rule_remaining > prior_rule
                            && allowed.shared_remaining > prior_grants.len()
                        {
                            prior_grants.push(prior);
                            plan.prior_transfers += 1;
                            plan.prior_rule +=
                                usize::from(req.route.failover == prior.route.failover);
                            plan.prior_scope += usize::from(req.demand_matches(prior));
                            continue;
                        }
                    }
                }
            }
            // A waiter consumes exactly one compatible lane. Prefer an
            // alternative which leaves the only eligible lane to this scope.
            let candidate = earlier
                .normal
                .iter()
                .filter(|c| {
                    prior.only.as_ref().is_none_or(|id| id == &c.id)
                        && held.get(&c.id).copied().unwrap_or(0) < c.free
                })
                .min_by_key(|c| plan.normal.iter().any(|own| own.id == c.id));
            if let Some(c) = candidate {
                let occupied = held.entry(c.id.clone()).or_default();
                *occupied += 1;
                if plan
                    .normal
                    .iter()
                    .any(|own| own.id == c.id && *occupied <= own.free)
                {
                    left = left.saturating_sub(1);
                }
            }
        }
        if held.is_empty() {
            return;
        }
        let mut held_ordinary = 0;
        plan.normal.retain_mut(|c| {
            let reserved = held.get(&c.id).copied().unwrap_or_default().min(c.free);
            if !c.burst && c.group == Some(crosslane_core::config::AccountGroup::Claude) {
                held_ordinary += reserved;
            }
            c.free -= reserved;
            if c.free == 0 {
                plan.waiting_possible = true;
            }
            c.free > 0
        });
        if let Some(input) = plan.transfer.as_mut() {
            input.free = input.free.saturating_sub(held_ordinary);
            if input.free == 0 && input.source_wait_ms == Some(0) {
                input.source_wait_ms = None;
            }
            input.burst_slots = plan
                .normal
                .iter()
                .filter(|c| c.burst && !c.last_resort)
                .map(|c| c.free)
                .sum();
            input.burst_ready = input.burst_slots > 0;
        }
    }

    fn try_grant(
        &mut self,
        req: &Arc<Request>,
        rows: &Inventory,
        plan: &mut Plan,
        now: u64,
    ) -> Option<Grant> {
        let policy = Arc::clone(&self.policy);
        let cfg = policy.pool.untagged.as_ref();
        let id = next_id();
        if req.route.transfer_blocked.is_some() && !req.route.auxiliary {
            // A denied destination is never sampled as a target outage.
            req.route
                .root
                .record_routing(plan.diagnosis(req, now, self.policy_generation, None));
        } else if let (Some(cfg), Some(input)) =
            (cfg.filter(|cfg| cfg.executing()), plan.transfer.as_ref())
        {
            let decision = self.persistent.failover.evaluate(cfg, now, input);
            self.check_fault_revision();
            let priority = decision.remaining > plan.prior_scope
                && decision.rule_remaining > plan.prior_rule
                && decision.shared_remaining > plan.prior_transfers;
            if !req.route.auxiliary && !input.background {
                let mut route = plan.diagnosis(req, now, self.policy_generation, Some(&decision));
                if decision.allowed && !priority {
                    route["blocked_by"] = "earlier_waiter".into();
                    route["decision"] = "waiting".into();
                }
                req.route.root.record_routing(route);
            }
            if decision.allowed && priority {
                for target in &plan.targets {
                    let decision =
                        self.persistent
                            .failover
                            .reserve(cfg, now, input, id, &target.identity);
                    self.check_fault_revision();
                    if decision.allowed {
                        if self.reserve(id, req, rows, target, true, now) {
                            return Some(Grant {
                                id,
                                choice: target.clone(),
                                reason: Some(decision.reason),
                                required: self.revision,
                            });
                        }
                        self.persistent.failover.cancel(id);
                    }
                }
            }
            // A cooldown can remove every target before admission, even for
            // a proven full transfer that previously served this model.
            // Keep that failure retryable without queueing a missing target.
            let unavailable = decision.path == Some(TransferPath::Full)
                && matches!(
                    decision.reason,
                    "target_paused" | "shared_unavailable" | "target_unavailable"
                );
            if input.eligible
                && !decision.allowed
                && plan.normal.is_empty()
                && (!plan.targets.is_empty() || unavailable)
            {
                plan.preview.reason = decision.reason.into();
            }
            if !plan.targets.is_empty() && input.eligible {
                if decision.allowed && !priority
                    || decision.reason == "target_full"
                    // An unsent reservation owns the last token. Its commit
                    // starts the refill clock, cancellation releases it now.
                    || decision.reason == "target_rate" && decision.next_start_ms.is_none()
                    || decision.reason == "shared_unavailable"
                        && !input.shared_failure
                        && input.shared_blocked
                {
                    plan.waiting_possible = true;
                }
                if let Some(next) = decision.next_start_ms {
                    plan.wake_at(next, now);
                }
            }
        }
        for choice in &plan.normal {
            if req.only.as_ref().is_some_and(|id| id != &choice.id) {
                continue;
            }
            if self.reserve(id, req, rows, choice, false, now) {
                return Some(Grant {
                    id,
                    choice: choice.clone(),
                    reason: None,
                    required: self.revision,
                });
            }
        }
        None
    }

    fn rejected(&mut self, req: &Request, error: PoolError) -> Decision {
        if req.route.group == Some(crosslane_core::config::AccountGroup::Claude)
            || super::policy::protected_request(&req.model)
        {
            self.rejected = true;
        }
        self.metrics.rejected += 1;
        Decision::Rejected(error)
    }

    fn decide(&mut self, req: &Arc<Request>, queued: bool, immediate: bool) -> Decision {
        let now = scheduling_time_ms();
        let now = self.check_clock(now);
        if self.quarantined {
            return Decision::Rejected(super::storage_unavailable());
        }
        let Some(cfg) = self.active_policy() else {
            return Decision::Rejected(PoolError::RouteChanged);
        };
        let timing = cfg.claude.queue.clone();
        self.budgets
            .bind(&req.route.root, Duration::from_millis(timing.wait_ms));
        if req.route.root.expired() {
            return self.rejected(req, PoolError::QueueTimeout);
        }
        if queued && !self.queue.iter().any(|w| w.request.branch == req.branch) {
            return Decision::Rejected(PoolError::RouteChanged);
        }
        let rows = if req.probe {
            self.drain_feedback(None);
            if self.waiting_requests().next().is_some() || self.shared.waiting > 0 {
                return Decision::Rejected(PoolError::Unavailable("business_waiting".into()));
            }
            self.inventory(now, false)
        } else {
            self.refresh(now, Some(req))
        };
        let mut plan = match self.plan(req, &rows, now, PlanMode::Dispatch) {
            Ok(plan) => plan,
            Err(err) => return Decision::Rejected(err),
        };
        if req.probe {
            plan.normal.retain(|c| {
                !c.burst && !c.trial && !self.rotation().view(&c.identity, &c.model).trial
            });
            if plan.normal.is_empty() {
                return Decision::Rejected(PoolError::Unavailable(plan.preview.reason));
            }
        }
        self.protect_waiters(req, &mut plan, &rows, now);
        if immediate {
            if let Some(input) = plan.transfer.as_mut() {
                input.shared_blocked = false;
            }
        }
        if let Some(grant) = self.try_grant(req, &rows, &mut plan, now) {
            if !req.probe {
                self.last_served = Some(req.route.service.clone());
            }
            self.queue.retain(|w| w.request.branch != req.branch);
            return Decision::Granted(grant);
        }
        if req.probe {
            return Decision::Rejected(PoolError::Unavailable("probe_not_ready".into()));
        }
        if plan.preview.reason == "exhausted" {
            return Decision::Rejected(PoolError::CreditsExhausted);
        }
        if plan.preview.absent
            && req.route.group.is_none()
            && req.route.failover.is_none()
            && req.route.mapping.is_none()
            && !req.route.root.committed()
            && !req.route.retry
        {
            return Decision::Rejected(PoolError::NoAvailableAccount(req.model.clone()));
        }
        let budget = req.route.root.remaining().unwrap_or_default();
        let wake = plan
            .wake_ms
            .map(|at| Duration::from_millis(at.saturating_sub(now)))
            .filter(|d| !d.is_zero() && *d < budget);
        if immediate
            || !(plan.waiting_possible
                || (wake.is_some() && (plan.preview.visible || !plan.targets.is_empty())))
        {
            return self.rejected(req, PoolError::Unavailable(plan.preview.reason));
        }
        if budget.is_zero() {
            return self.rejected(req, PoolError::QueueTimeout);
        }
        if !queued {
            if let Err(error) = self.claim_wait(req) {
                return self.rejected(req, error);
            }
            self.queue.push_back(Waiting {
                request: Arc::clone(req),
            });
            self.metrics.queued += 1;
        }
        let review = Duration::from_millis(timing.review_after_ms.max(1));
        Decision::Wait(budget.min(review).min(wake.unwrap_or(budget)))
    }
}

impl AccountPool {
    /// A manual generation may test the selected account only. It cannot
    /// grow the rotation, borrow slots or join a business queue.
    pub async fn try_probe(&self, model: &str, id: &str) -> Result<AccountLease, PoolError> {
        let request = {
            let live = lock(&self.scheduler.live);
            let ids = [id.to_owned()].into_iter().collect();
            let mut req = Request::new(
                &live,
                model,
                &RouteRequest::default(),
                Some(&ids),
                &HashSet::new(),
            );
            if !live.manage(&req) {
                let row = live.inventory.get(id).ok_or(PoolError::RouteChanged)?;
                if !live.reserve_legacy_slot(row) {
                    return Err(PoolError::QueueFull);
                }
                return Ok(AccountLease {
                    state: Arc::clone(&row.state),
                    scheduler: Arc::clone(&self.scheduler),
                    sent_grant: Default::default(),
                    account_id: id.to_owned(),
                    notify: Arc::clone(&self.notify),
                    model: model.to_owned(),
                    route: req.route,
                    binding: None,
                    policy_active: live.enforcing(),
                    probe: true,
                });
            }
            req.probe = true;
            req.only = Some(id.to_owned());
            Arc::new(req)
        };
        let lease = self.acquire_request(request, false).await?;
        lease.route.root.limit(Duration::ZERO);
        Ok(lease)
    }

    pub async fn acquire_routed(
        &self,
        model: &str,
        estimated_credits: f64,
        allowed_ids: &HashSet<String>,
        excluded_ids: &HashSet<String>,
        route: &RouteRequest,
    ) -> Result<AccountLease, PoolError> {
        self.acquire_with_policy(
            model,
            estimated_credits,
            Some(allowed_ids),
            excluded_ids,
            route,
        )
        .await
    }

    pub(crate) async fn acquire_with_policy(
        &self,
        model: &str,
        _estimate: f64,
        ids: Option<&HashSet<String>>,
        excluded: &HashSet<String>,
        route: &RouteRequest,
    ) -> Result<AccountLease, PoolError> {
        let mut legacy_scope = None;
        let request = if self.scheduler.enabled() || route.root.guarded() {
            let live = lock(&self.scheduler.live);
            let guarded = live.guarding();
            if guarded {
                route.bind_authority(&live.policy, true);
            }
            let mut req = Request::new(&live, model, route, ids, excluded);
            let check_acl = guarded || route.root.guarded();
            if check_acl && !req.valid(&live) {
                return Err(PoolError::RouteChanged);
            }
            // Freeze before choosing a queue. An authorization change may
            // leave only legacy candidates on a later attempt of this root.
            let scoped = check_acl && !route.service.is_empty();
            if scoped || live.manage(&req) {
                req.route.root.bind_members(&mut req.ids);
            }
            if scoped && req.ids.is_empty() && ids.is_some_and(|ids| !ids.is_empty()) {
                return Err(PoolError::RouteChanged);
            }
            if live.manage(&req) {
                Some(Arc::new(req))
            } else {
                // A service can select only legacy accounts even while other
                // tags are scheduled. Never widen the checked intersection
                // back to a stale caller snapshot on this path.
                if scoped {
                    legacy_scope = Some(
                        req.ids
                            .keys()
                            .filter(|id| !excluded.contains(*id))
                            .cloned()
                            .collect(),
                    );
                }
                None
            }
        } else {
            None
        };
        if let Some(req) = request {
            return self.acquire_request(req, false).await;
        }
        if route.group.is_some() || route.failover.is_some() {
            return Err(PoolError::RouteChanged);
        }
        let narrowed = legacy_scope
            .or_else(|| ids.map(|all| all.difference(excluded).cloned().collect::<HashSet<_>>()));
        let mut lease = self.acquire_legacy(model, narrowed.as_ref(), route).await?;
        if route.exact_catalog_match(model) && !model.is_empty() {
            if let Some(cache) = lease.state.supported_models.read().await.as_ref() {
                lease.model = crosslane_translate::model::resolve_model_alias(model, &cache.ids)
                    .ok_or(PoolError::RouteChanged)?;
            } else if route.catalog_selected(model) {
                return Err(PoolError::RouteChanged);
            }
        }
        Ok(lease)
    }

    pub(super) async fn acquire_request(
        &self,
        req: Arc<Request>,
        immediate: bool,
    ) -> Result<AccountLease, PoolError> {
        let mut waiting = Waiter {
            pool: self,
            branch: req.branch,
            clock: None,
        };
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let decision = {
                let mut live = lock(&self.scheduler.live);
                let decision = live.decide(&req, waiting.clock.is_some(), immediate);
                if let Decision::Rejected(error) = &decision {
                    let before = live.queue.len();
                    live.queue.retain(|w| w.request.branch != req.branch);
                    // A previously pruned timeout was already counted.
                    if waiting.clock.is_none() || live.queue.len() != before {
                        live.metrics.denied(scheduling_time_ms(), &req, Some(error));
                    }
                }
                if matches!(decision, Decision::Wait(_)) && waiting.clock.is_none() {
                    waiting.clock = Some(req.route.root.waiting());
                }
                decision
            };
            match decision {
                Decision::Rejected(e) => {
                    if !immediate && lock(&self.scheduler.live).pending_clock_fault.is_some() {
                        self.scheduler.preserve_clock_fault().await;
                    }
                    return Err(e);
                }
                Decision::Wait(duration) => {
                    let _elapsed = tokio::time::timeout(duration, notified).await;
                }
                Decision::Granted(grant) => {
                    drop(waiting);
                    let lease = {
                        let live = lock(&self.scheduler.live);
                        let reservation = &live.attempts[&grant.id];
                        AccountLease {
                            state: Arc::clone(&reservation.state),
                            scheduler: Arc::clone(&self.scheduler),
                            sent_grant: Default::default(),
                            account_id: grant.choice.id,
                            notify: Arc::clone(&self.notify),
                            model: grant.choice.model,
                            route: req.route.clone(),
                            policy_active: true,
                            probe: req.probe,
                            binding: Some(Binding::new(
                                self.clone(),
                                req.clone(),
                                grant.choice.group,
                                grant.id,
                                grant.reason,
                            )),
                        }
                    };
                    // The RAII lease already owns the reservation before any
                    // awaiting operation. Cancellation cannot leak a permit.
                    if req.route.root.expired() {
                        return Err(PoolError::QueueTimeout);
                    }
                    if self.scheduler.dir.is_some()
                        && grant.required > lock(&self.scheduler.live).durable
                    {
                        if immediate {
                            // The transport already holds a scarce stream.
                            // Never park it behind filesystem I/O.
                            return Err(PoolError::RouteChanged);
                        }
                        if req.route.root.remaining() == Some(Duration::ZERO) {
                            // No resource queueing. The immediately acquired
                            // reservation must still commit its own intent.
                            tokio::time::timeout(
                                Duration::from_secs(2),
                                self.scheduler.persist(grant.required, false, None, true),
                            )
                            .await
                            .map_err(|_| super::storage_unavailable())??;
                        } else {
                            let save = self.scheduler.flush(grant.required, false);
                            req.route.root.run_wait(save).await??;
                        }
                    }
                    if req.route.root.expired() {
                        return Err(PoolError::QueueTimeout);
                    }
                    return Ok(lease);
                }
            }
        }
    }

    pub async fn preview_route(
        &self,
        model: &str,
        ids: &HashSet<String>,
        route: &RouteRequest,
    ) -> RoutePreview {
        if !self.scheduler.enabled() {
            return self.legacy_preview(model, ids).await;
        }
        let live = lock(&self.scheduler.live);
        let req = Request::new(&live, model, route, Some(ids), &HashSet::new());
        live.preview(&req, scheduling_time_ms()).0
    }

    pub(super) async fn legacy_preview(&self, model: &str, ids: &HashSet<String>) -> RoutePreview {
        let mut view = RoutePreview {
            model: model.to_owned(),
            absent: true,
            reason: "model_unavailable".into(),
            ..Default::default()
        };
        let maximum = self.config().max_concurrent_per_account;
        for id in ids {
            let Some(state) = self.get(id).await else {
                continue;
            };
            let models = state.supported_models().await;
            if crosslane_translate::model::resolve_model_alias(model, &models).is_none() {
                continue;
            }
            view.absent = false;
            view.visible = true;
            view.capacity =
                view.capacity
                    .saturating_add(if maximum == 0 { usize::MAX } else { maximum });
            view.active = view.active.saturating_add(state.active());
            view.eligible += 1;
            view.reason = "available".into();
        }
        view
    }
}
