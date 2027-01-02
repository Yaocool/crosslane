//! Exactly one reservation per physical attempt. A reservation is reversible
//! until commit; the rest of the root is locked to the chosen model after it.
use super::policy::{Choice, PlanMode, Request};
use super::{lock, scheduling_time_ms, Inventory, LeaseOutcome, Live, RouteRequest};
use crate::{failover, rotation, AccountLease, AccountPool, AccountState, PoolError};
use crosslane_core::account::Account;
use crosslane_core::config::{AccountGroup, UntaggedConfig};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// A tagged account may lose the exact wire model while waiting for a
/// connection. Never resolve to a different family member at this point.
fn exact_model_current(
    route: &RouteRequest,
    state: &AccountState,
    account: &Account,
    model: &str,
) -> bool {
    model.is_empty()
        || !route.exact_catalog_match(model)
        || state.supported_models.try_read().is_ok_and(|cache| {
            cache.as_ref().map_or_else(
                || {
                    !route.catalog_selected(model)
                        && crate::pool::can_serve_subscription(account, model)
                },
                |models| models.ids.iter().any(|id| id == model),
            )
        })
}

pub(super) struct Reservation {
    pub state: Arc<AccountState>,
    pub request: Arc<Request>,
    pub account_id: String,
    pub identity: String,
    pub model: String,
    pub group: Option<AccountGroup>,
    pub transfer: bool,
    pub trial: bool,
    pub sent_ms: Option<u64>,
    pub progress_ms: Option<u64>,
    pub http_429: bool,
    token: Option<[u8; 32]>,
    pub permit: Option<rotation::Permit>,
    profile: String,
}

/// The physical slot is returned at completion. A concurrent account writer
/// may temporarily prevent us from checking which grant owns the result.
pub(super) struct Feedback {
    pub reservation: Reservation,
    id: u64,
    at: u64,
    outcome: LeaseOutcome,
}

pub(crate) struct SentGrant {
    token: [u8; 32],
    profile: String,
    quota_reported: bool,
}

impl SentGrant {
    fn new(token: [u8; 32], profile: String) -> Self {
        Self {
            token,
            profile,
            quota_reported: false,
        }
    }

    fn matches(&self, account: &Account) -> bool {
        super::inventory::token_fingerprint(account) == self.token
            && super::inventory::profile_fingerprint(account) == self.profile
    }
}

pub(crate) struct Binding {
    pool: AccountPool,
    request: Arc<Request>,
    group: Option<AccountGroup>,
    current: Mutex<Option<u64>>,
    stream_intent: Mutex<Option<u64>>,
    retry: AtomicBool,
    reason: Option<&'static str>,
    transfer_size: Option<failover::TransferSize>,
}

impl Binding {
    pub(super) fn new(
        pool: AccountPool,
        request: Arc<Request>,
        group: Option<AccountGroup>,
        id: u64,
        reason: Option<&'static str>,
    ) -> Self {
        let retry = AtomicBool::new(request.route.retry);
        Self {
            pool,
            request,
            group,
            current: Mutex::new(Some(id)),
            stream_intent: Mutex::new(None),
            reason,
            transfer_size: None,
            retry,
        }
    }

    fn owns(&self, live: &Live, lease: &AccountLease) -> bool {
        let id = &lease.account_id;
        let Some(original) = self.request.ids.get(id) else {
            return false;
        };
        live.inventory.get(id).is_some_and(|row| {
            Arc::ptr_eq(&row.state, &lease.state)
                && (original == &row.key
                    || (!row.duplicate
                        && !live.persistent.identity_conflict.contains(original)
                        && live.persistent.aliases.get(original) == Some(&row.key)))
        })
    }

    // The stream ticket is dropped before commit. Keep the intent on this
    // binding across that gap, including a concurrent periodic checkpoint.
    // Reacquisition must still pass every permission and capacity check.
    fn pin_stream_intent(&self) -> Result<(), PoolError> {
        if self.group.is_none() || self.pool.scheduler.dir.is_none() {
            return Ok(());
        }
        let mut pin = lock(&self.stream_intent);
        if pin.is_none() {
            let id = (*lock(&self.current)).ok_or(PoolError::RouteChanged)?;
            let mut live = lock(&self.pool.scheduler.live);
            let identity = live
                .attempts
                .get(&id)
                .filter(|a| a.sent_ms.is_none())
                .ok_or(PoolError::RouteChanged)?
                .identity
                .clone();
            live.stream_intents.insert(id, identity);
            *pin = Some(id);
        }
        Ok(())
    }

    fn unpin_stream_intent(&self) {
        if let Some(id) = lock(&self.stream_intent).take() {
            lock(&self.pool.scheduler.live).stream_intents.remove(&id);
        }
    }
}

impl Drop for Binding {
    fn drop(&mut self) {
        self.unpin_stream_intent();
    }
}

impl Live {
    pub(super) fn reserve(
        &mut self,
        id: u64,
        request: &Arc<Request>,
        rows: &Inventory,
        c: &Choice,
        transfer: bool,
        now: u64,
    ) -> bool {
        let Some(row) = rows.iter().find(|r| r.id == c.id && r.key == c.identity) else {
            return false;
        };
        let limit = if !row.managed || row.released {
            self.policy.pool.max_concurrent_per_account
        } else {
            0
        };
        let mut permit = if c.group == Some(AccountGroup::Claude) {
            let Some(mut permit) =
                self.persistent
                    .rotation
                    .reserve(now, &c.identity, &c.model, c.burst)
            else {
                return false;
            };
            self.persistent
                .rotation
                .set_root(&mut permit, request.route.root.id);
            Some(permit)
        } else {
            None
        };
        if !row.state.try_acquire_slot(limit) {
            if let Some(permit) = permit.take() {
                self.persistent
                    .rotation
                    .finish(now, permit, rotation::Outcome::Cancelled);
            }
            return false;
        }
        row.state.mark_used_now();
        // A checkpoint must already own the send intent before a transport
        // can commit it. An intent covers overlapping attempts on this identity.
        if c.group.is_some() && !self.persistent.active_identity.contains_key(&c.identity) {
            // Zero denotes a new, unflushed intent. If it is cancelled
            // before the writer takes a snapshot, do not resurrect it.
            self.persistent
                .active_identity
                .insert(c.identity.clone(), 0);
            self.revision = self.revision.saturating_add(1);
        }
        self.attempts.insert(
            id,
            Reservation {
                state: Arc::clone(&row.state),
                request: Arc::clone(request),
                account_id: c.id.clone(),
                identity: c.identity.clone(),
                model: c.model.clone(),
                group: c.group,
                transfer,
                trial: c.trial,
                sent_ms: None,
                progress_ms: None,
                http_429: false,
                token: None,
                permit,
                profile: self.inventory[&row.id].info.profile.clone(),
            },
        );
        self.metrics.acquired(now, &self.attempts[&id]);
        true
    }

    // The count includes this unsent reservation. A reload may lower the
    // cap while the transport is waiting for credentials or a connection.
    fn over_legacy_limit(&self, active: usize) -> bool {
        let limit = self.policy.pool.max_concurrent_per_account;
        limit != 0 && active > limit
    }

    fn checked_inventory(
        &mut self,
        now: u64,
        id: u64,
        owner: &Arc<AccountState>,
        account: &Account,
    ) -> Result<Inventory, PoolError> {
        let rows = self.refresh_for(now, None, Some((owner, account)));
        let a = self.attempts.get(&id).ok_or(PoolError::RouteChanged)?;
        let req = &a.request;
        let row = rows
            .iter()
            .find(|r| {
                r.id == a.account_id && r.key == a.identity && Arc::ptr_eq(&r.state, &a.state)
            })
            .ok_or(PoolError::RouteChanged)?;
        if self.quarantined
            || a.sent_ms.is_some()
            || !row.ready()
            || self.model_backoff(&a.model, now).is_some()
            || !req.valid(self)
            || !super::policy::model_allowed(&self.policy, &req.route, &a.model)
            || !Arc::ptr_eq(owner, &a.state)
            || !self.inventory[&row.id].matches(account)
            || !req.authorized(self, row)
            // A legacy reservation and an unverified scheduled catalog
            // both have no group. Only the first may be sent ungrouped.
            || (a.group.is_none() && row.managed && !row.released)
            || row.group() != a.group
            || self.inventory[&row.id].info.profile != a.profile
        {
            return Err(PoolError::RouteChanged);
        }
        if req.route.root.expired() {
            return Err(PoolError::QueueTimeout);
        }
        if let Some(permit) = &a.permit {
            if !self.persistent.rotation.valid_with_stream(now, permit) {
                return Err(PoolError::RouteChanged);
            }
        } else if self.persistent.rotation.blocked(&a.identity) {
            return Err(PoolError::RouteChanged);
        }
        if a.group.is_some() {
            let listed = a.model.is_empty() || row.catalog.models.contains(&a.model);
            if !listed
                || row.catalog.blocked.contains(&a.model)
                || (!a.trial && row.catalog.trials.contains(&a.model))
                || (!a.transfer && self.requested_group(req, &rows) != a.group)
            {
                return Err(PoolError::RouteChanged);
            }
        } else if self.over_legacy_limit(row.active)
            || !exact_model_current(&req.route, owner, account, &a.model)
        {
            return Err(PoolError::RouteChanged);
        }
        Ok(rows)
    }

    pub(super) fn commit(
        &mut self,
        now: u64,
        id: u64,
        owner: &Arc<AccountState>,
        account: &tokio::sync::RwLockReadGuard<'_, Account>,
    ) -> Result<(), PoolError> {
        let now = self.check_clock(now);
        if self.quarantined {
            return Err(super::storage_unavailable());
        }
        let rows = self.checked_inventory(now, id, owner, account)?;
        let a = self.attempts.get(&id).ok_or(PoolError::RouteChanged)?;
        let req = Arc::clone(&a.request);
        let transfer = a.transfer;
        let model = a.model.clone();
        let group = a.group;
        let token = super::inventory::token_fingerprint(account);
        let mut attempt = req.attempt(&a.identity);
        // Use the scheduled ID for policy history and retry accounting.
        // An exact wire alias is still recorded separately on the lease.
        if !transfer && req.route.failover.is_none() {
            attempt.model.clone_from(&model);
        }
        let policy = Arc::clone(&self.policy);
        let Some(cfg) = policy
            .pool
            .untagged
            .as_ref()
            .filter(|p| p.executing())
            .or(self.persistent.last_enforced.as_ref())
        else {
            return Err(PoolError::RouteChanged);
        };
        let input = if transfer {
            let mut plan = self.plan(&req, &rows, now, PlanMode::Dispatch)?;
            self.protect_waiters(&req, &mut plan, &rows, now);
            let Some(mut input) = plan.transfer else {
                return Err(PoolError::RouteChanged);
            };
            // The connection permit has already been acquired by this call.
            input.shared_blocked = false;
            Some(input)
        } else {
            None
        };
        let ok = req
            .route
            .root
            .commit(&model, group, transfer, req.route.auxiliary, || {
                if attempt.retry && !self.persistent.failover.retry_allowed(cfg, now, &attempt) {
                    return false;
                }
                let Some(slot) = self.attempts.get_mut(&id) else {
                    return false;
                };
                if let Some(input) = input {
                    if !self.persistent.failover.commit(cfg, now, &input, id) {
                        return false;
                    }
                } else {
                    if let Some(permit) = &mut slot.permit {
                        if !self.persistent.rotation.start_with_stream(now, permit) {
                            return false;
                        }
                    }
                    self.persistent.failover.track(cfg, now, id, attempt);
                }
                slot.token = Some(token);
                slot.sent_ms = Some(now);
                true
            });
        self.check_fault_revision();
        if ok {
            self.metrics.sent(now, &self.attempts[&id]);
            self.metrics.committed += 1;
            self.metrics.transferred += u64::from(transfer);
            Ok(())
        } else {
            Err(PoolError::RouteChanged)
        }
    }

    fn finish(&mut self, now: u64, id: u64, outcome: LeaseOutcome) {
        let Some(a) = self.attempts.remove(&id) else {
            return;
        };
        a.state.release_slot();
        a.state.mark_used_now();
        if a.sent_ms.is_some() {
            if let Some(last) = self.persistent.active_identity.get_mut(&a.identity) {
                *last = now;
            }
        }
        let outcome = if a.sent_ms.is_none() {
            LeaseOutcome::Local
        } else if a.request.route.streaming
            && a.progress_ms.is_none()
            && outcome == LeaseOutcome::Success
        {
            LeaseOutcome::Failure
        } else {
            outcome
        };
        self.metrics.terminal(now, &a, outcome, a.http_429);
        self.pending_feedback.push_back(Feedback {
            reservation: a,
            id,
            at: now,
            outcome,
        });
        self.drain_feedback(None);
    }

    /// Never block the decision lock on a writer. Keep evidence in completion
    /// order until its owner can be verified, using the original time for
    /// Retry-After. The next dispatch or the periodic tick retries the check.
    pub(super) fn drain_feedback(&mut self, pinned: Option<(&Arc<AccountState>, &Account)>) {
        for _ in 0..self.pending_feedback.len() {
            let mut result = self.pending_feedback.pop_front().expect("pending result");
            if !matches!(
                result.outcome,
                LeaseOutcome::Local | LeaseOutcome::Cancelled | LeaseOutcome::ToolSuccess
            ) {
                match self.feedback_owner(&result.reservation, pinned) {
                    None => {
                        self.pending_feedback.push_back(result);
                        continue;
                    }
                    Some(false) => result.outcome = LeaseOutcome::Cancelled,
                    Some(true) => {}
                }
            }
            self.apply_feedback(result);
        }
    }

    fn feedback_owner(
        &self,
        a: &Reservation,
        pinned: Option<(&Arc<AccountState>, &Account)>,
    ) -> Option<bool> {
        let Some(row) = self.inventory.get(&a.account_id).filter(|row| {
            row.key == a.identity
                && row.info.profile == a.profile
                && Arc::ptr_eq(&row.state, &a.state)
        }) else {
            return Some(false);
        };
        let guard;
        let current = match pinned {
            Some((owner, current)) if Arc::ptr_eq(owner, &row.state) => current,
            _ => {
                guard = row.state.account.try_read().ok()?;
                &guard
            }
        };
        Some(a.token == Some(super::inventory::token_fingerprint(current)) && row.matches(current))
    }

    fn apply_feedback(&mut self, result: Feedback) {
        let Feedback {
            reservation: a,
            at: now,
            id,
            outcome,
        } = result;
        if let Some(permit) = a.permit {
            let result = match outcome {
                LeaseOutcome::Success => rotation::Outcome::Success,
                LeaseOutcome::Failure
                | LeaseOutcome::Auth { .. }
                | LeaseOutcome::TransferFailure { .. } => rotation::Outcome::Failure,
                LeaseOutcome::Capacity { .. }
                | LeaseOutcome::Shared { .. }
                | LeaseOutcome::Region { .. } => rotation::Outcome::Overload,
                LeaseOutcome::Unavailable { .. } => rotation::Outcome::Unavailable,
                LeaseOutcome::ToolSuccess | LeaseOutcome::Local | LeaseOutcome::Cancelled => {
                    rotation::Outcome::Cancelled
                }
            };
            self.persistent.rotation.finish(now, permit, result);
        }
        if let Some(started) = a.sent_ms {
            let cfg = self
                .policy
                .pool
                .untagged
                .as_ref()
                .or(self.persistent.last_enforced.as_ref());
            let result = match outcome {
                LeaseOutcome::Success => failover::Outcome::Success,
                LeaseOutcome::Failure
                | LeaseOutcome::Auth { .. }
                | LeaseOutcome::Unavailable { .. } => failover::Outcome::Failure,
                LeaseOutcome::ToolSuccess | LeaseOutcome::Local => failover::Outcome::Local,
                LeaseOutcome::Cancelled => failover::Outcome::Cancelled,
                LeaseOutcome::TransferFailure { retry_after_ms } if a.transfer => {
                    let backoff = cfg.map_or(15_000, |p| {
                        p.claude
                            .recovery
                            .backoff_initial_seconds
                            .saturating_mul(1_000)
                    });
                    failover::Outcome::Capacity {
                        retry_after_ms: retry_after_ms.max(backoff),
                    }
                }
                LeaseOutcome::TransferFailure { .. } => failover::Outcome::Failure,
                LeaseOutcome::Capacity { retry_after_ms } => {
                    failover::Outcome::Capacity { retry_after_ms }
                }
                LeaseOutcome::Region { .. } => failover::Outcome::Failure,
                LeaseOutcome::Shared { retry_after_ms } => {
                    failover::Outcome::Shared { retry_after_ms }
                }
            };
            if let Some(cfg) = cfg {
                self.persistent.failover.finish(cfg, now, id, result);
            } else {
                self.persistent
                    .failover
                    .finish(&UntaggedConfig::default(), now, id, result);
            }
            if outcome != LeaseOutcome::Cancelled {
                match outcome {
                    LeaseOutcome::Success => {
                        self.persistent
                            .catalog
                            .model_success(&a.identity, &a.model, started, now);
                        if let Some(row) = self.inventory.get(&a.account_id) {
                            if row.state.health() == crate::AccountHealth::Available
                                && cfg.is_some_and(|c| {
                                    let view =
                                        self.persistent.catalog.view(&a.identity, &c.catalog, now);
                                    view.models.contains(&a.model)
                                        && !view.blocked.contains(&a.model)
                                        && !view.trials.contains(&a.model)
                                })
                                && self.model_backoff(&a.model, now).is_none()
                                && !self
                                    .persistent
                                    .region_backoff
                                    .contains_key(&row.info.region)
                                && !self.persistent.cooldown.contains_key(&row.key)
                            {
                                row.state
                                    .consecutive_errors
                                    .store(0, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }
                    LeaseOutcome::Auth { retry_after_ms } => {
                        // A credential failure cannot prove the disappearance
                        // of any individual model or the whole Claude group.
                        if let Some(token) = a.token {
                            self.rejected_credentials.insert(a.identity.clone(), token);
                        }
                        if retry_after_ms > 0 {
                            let entry = self.persistent.cooldown.entry(a.identity).or_default();
                            *entry = (*entry).max(now.saturating_add(retry_after_ms));
                        }
                        self.changed();
                    }
                    LeaseOutcome::Unavailable { retry_after_ms } => {
                        let backoff = cfg.map_or(15_000, |c| {
                            c.claude
                                .recovery
                                .backoff_initial_seconds
                                .saturating_mul(1_000)
                        });
                        self.persistent.catalog.reject_model(
                            &a.identity,
                            &a.model,
                            now,
                            now.saturating_add(backoff.max(retry_after_ms)),
                        );
                        self.changed();
                    }
                    LeaseOutcome::Capacity { retry_after_ms }
                    | LeaseOutcome::Shared { retry_after_ms }
                    | LeaseOutcome::Region { retry_after_ms } => {
                        let delay = self
                            .policy
                            .pool
                            .cooldown
                            .error_cooldown_ms
                            .max(retry_after_ms);
                        let until = now.saturating_add(delay);
                        let entry = match outcome {
                            LeaseOutcome::Shared { .. } => self
                                .persistent
                                .model_backoff
                                .entry(crosslane_core::model_policy::model_key(&a.model)),
                            LeaseOutcome::Region { .. } => self
                                .persistent
                                .region_backoff
                                .entry(self.inventory[&a.account_id].info.region.clone()),
                            _ => self.persistent.cooldown.entry(a.identity),
                        }
                        .or_default();
                        *entry = (*entry).max(until);
                        self.changed();
                    }
                    _ => {}
                }
            }
        } else {
            self.metrics.revoked += 1;
            self.persistent.failover.cancel(id);
        }
        self.check_fault_revision();
    }
}

impl AccountPool {
    /// Resolve by the sending lease while pinning its exact credential.
    /// Looking up the local ID again could apply feedback to a replacement.
    pub(crate) async fn legacy_feedback_grant<'a>(
        &self,
        lease: &'a AccountLease,
    ) -> Option<tokio::sync::RwLockReadGuard<'a, Account>> {
        if lease.protected() || !Arc::ptr_eq(&lease.scheduler, &self.scheduler) {
            return None;
        }
        let account = lease.state.account.read().await;
        let live = lock(&self.scheduler.live);
        (lease.owns(&live) && live.legacy_allowed(&account) && lease.grant_matches(&account))
            .then_some(account)
    }

    /// An old lease may still be waiting for a connection, preparing a
    /// tool request or retrying when a new policy activates. Serialize the
    /// last pre-send check with publication of that policy.
    pub fn commit_legacy(
        &self,
        lease: &AccountLease,
        account: &crosslane_core::account::Account,
    ) -> Result<(), PoolError> {
        if lease.protected() || !Arc::ptr_eq(&lease.scheduler, &self.scheduler) {
            return Err(PoolError::RouteChanged);
        }
        lease.commit_for(account)
    }
}

impl AccountLease {
    fn commit_unbound(&self, expected: Option<&Account>) -> Result<(), PoolError> {
        let live = lock(&self.scheduler.live);
        let current = self
            .state
            .account
            .try_read()
            .map_err(|_| PoolError::RouteChanged)?;
        let guarded = live.guarding() || self.policy_active || self.route.root.guarded();
        // A manual diagnostic can explicitly name a disabled account in
        // legacy mode. Normal traffic never receives this exception.
        if !self.owns(&live)
            || live.over_legacy_limit(
                self.state.active() + live.detached_active(&live.inventory[&self.account_id].key),
            )
            || (!current.enabled && (!self.probe || guarded))
            || expected.is_some_and(|a| !Self::same_credentials(&current, a))
            || !exact_model_current(&self.route, &self.state, &current, self.model())
        {
            return Err(PoolError::RouteChanged);
        }
        if !self.probe {
            // Eligibility can change while waiting for a stream or a token.
            // Existing same-account fallbacks may have set their own soft
            // cooldown. Hard failures always rule out another generation.
            let continuing = lock(&self.sent_grant).is_some();
            let health = self.state.scheduling_health(true);
            let credit = crate::account_credit_state(&current, &live.policy.pool);
            let ready = health == crate::AccountHealth::Available
                || (continuing && health == crate::AccountHealth::Cooling);
            let sufficient = credit == crate::AccountCreditState::Available
                || (continuing && credit == crate::AccountCreditState::Protected);
            if !ready || !sufficient {
                return Err(PoolError::RouteChanged);
            }
        }
        if guarded {
            if !live.legacy_allowed(&current) || !live.inventory[&self.account_id].matches(&current)
            {
                return Err(PoolError::RouteChanged);
            }
            let ids = std::collections::HashSet::from([self.account_id.clone()]);
            let request = Request::new(
                &live,
                self.model(),
                &self.route,
                Some(&ids),
                &Default::default(),
            );
            if !request
                .ids
                .get(&self.account_id)
                .is_some_and(|key| self.route.root.member_allowed(&self.account_id, key))
                || !request.valid(&live)
                || !self
                    .route
                    .root
                    .path_allowed(self.model(), None, false, self.route.auxiliary)
            {
                return Err(PoolError::RouteChanged);
            }
        }
        let grant = SentGrant::new(
            super::inventory::token_fingerprint(&current),
            super::inventory::profile_fingerprint(&current),
        );
        if lock(&self.sent_grant).replace(grant).is_none() {
            self.state.legacy_sent.fetch_add(1, Ordering::AcqRel);
        }
        // Even a legacy send closes the conditional transfer window.
        self.route.root.disable_transfer();
        Ok(())
    }

    pub fn credentials_match(&self, account: &crosslane_core::account::Account) -> bool {
        self.state
            .account
            .try_read()
            .is_ok_and(|current| Self::same_credentials(&current, account))
    }

    fn same_credentials(
        current: &crosslane_core::account::Account,
        account: &crosslane_core::account::Account,
    ) -> bool {
        current.id == account.id
            && current.tags == account.tags
            && current.upstream_user_id == account.upstream_user_id
            && current.profile_arn == account.profile_arn
            && current.machine_id == account.machine_id
            && current.enabled == account.enabled
            && current.credentials.region == account.credentials.region
            && current.credentials.auth_method == account.credentials.auth_method
            && current.credentials.access_token == account.credentials.access_token
    }

    /// Hold the matching credential generation through the scheduler's
    /// final commit. A concurrent credential writer cannot replace it in
    /// the gap between transport verification and attempt registration.
    pub fn commit_for(&self, account: &Account) -> Result<(), PoolError> {
        self.commit_checked(Some(account))
    }

    pub fn model(&self) -> &str {
        &self.model
    }
    pub fn route(&self) -> &RouteRequest {
        &self.route
    }
    pub fn group(&self) -> Option<AccountGroup> {
        self.binding.as_ref().and_then(|b| b.group)
    }
    pub fn protected(&self) -> bool {
        self.binding.is_some()
    }
    /// Snapshot at selection, including tagged traffic served by the legacy
    /// queue alongside an active policy. Response accounting must not change
    /// mid-stream on reload. Only protected leases take scheduler slots.
    pub fn policy_active(&self) -> bool {
        self.policy_active
    }
    /// A lease can be reused for a tool result after a successful retry.
    /// Priority and retry budget belong to the current physical attempt.
    pub fn retrying(&self) -> bool {
        self.binding.as_ref().map_or(self.route.retry, |binding| {
            binding.retry.load(Ordering::Acquire)
        })
    }
    pub fn transferred(&self) -> bool {
        self.transfer_reason().is_some()
    }
    pub fn transfer_reason(&self) -> Option<&'static str> {
        self.binding.as_ref().and_then(|b| b.reason)
    }

    /// Keep the measured size across a connection wait, including when the
    /// physical reservation is temporarily released and rearmed.
    pub fn set_transfer_size(&mut self, size: failover::TransferSize) {
        if let Some(binding) = self.binding.as_mut().filter(|b| b.reason.is_some()) {
            binding.transfer_size = Some(size);
        }
    }

    pub fn transfer_size(&self) -> Option<failover::TransferSize> {
        self.binding.as_ref()?.transfer_size
    }

    /// A previous success cannot resolve an alert on a newer denial,
    /// changed owner, revised profile, or trial awaiting a terminal result.
    pub fn model_healthy(&self) -> bool {
        let Some(binding) = &self.binding else {
            return true;
        };
        let live = lock(&binding.pool.scheduler.live);
        let now = scheduling_time_ms();
        let Some(row) = live.inventory.get(&self.account_id) else {
            return false;
        };
        if !binding.owns(&live, self)
            || !row
                .state
                .account
                .try_read()
                .is_ok_and(|a| self.grant_matches(&a))
            || !row.info.enabled
            || row.duplicate
            || live
                .pending_feedback
                .iter()
                .any(|f| f.reservation.identity == row.key)
            || live.model_backoff(&self.model, now).is_some()
            || live
                .persistent
                .region_backoff
                .get(&row.info.region)
                .is_some_and(|t| *t > now)
            || live
                .persistent
                .cooldown
                .get(&row.key)
                .is_some_and(|t| *t > now)
        {
            return false;
        }
        if !live.manages(&row.info.tags) {
            return binding.group.is_none();
        }
        let Some(cfg) = live.active_policy() else {
            return false;
        };
        let view = live.verified_catalog(row, &cfg.catalog, now);
        view.group == binding.group
            && view.models.contains(&self.model)
            && !view.blocked.contains(&self.model)
            && !view.trials.contains(&self.model)
    }

    fn owns(&self, live: &Live) -> bool {
        let Some(binding) = &self.binding else {
            return live
                .inventory
                .get(&self.account_id)
                .is_some_and(|row| Arc::ptr_eq(&self.state, &row.state));
        };
        binding.owns(live, self)
    }

    pub async fn current_identity(&self) -> bool {
        self.owns(&lock(&self.scheduler.live))
    }

    /// Account usage follows the physical owner across an OAuth renewal.
    /// An old token's rejection must not affect the replacement grant.
    pub async fn current_grant(&self) -> bool {
        let account = self.state.account.read().await;
        self.owns(&lock(&self.scheduler.live)) && self.grant_matches(&account)
    }

    fn grant_matches(&self, account: &Account) -> bool {
        lock(&self.sent_grant)
            .as_ref()
            .is_some_and(|sent| sent.matches(account))
    }

    /// Transport, event decoding and the stream retry handler may all see
    /// the same rejection. A new commit (even on this lease) starts a new
    /// attempt. Only that attempt may advance the quota threshold again.
    pub(crate) fn claim_quota_error(&self, account: &Account) -> bool {
        let live = lock(&self.scheduler.live);
        if !self.owns(&live) {
            return false;
        }
        let mut grant = lock(&self.sent_grant);
        let Some(sent) = grant.as_mut() else {
            return false;
        };
        if sent.quota_reported || !sent.matches(account) {
            return false;
        }
        sent.quota_reported = true;
        true
    }

    /// Called by the transport after it owns the connection and before any
    /// irreversible upstream action. The caller may abandon a rejected route.
    pub fn commit(&self) -> Result<(), PoolError> {
        self.commit_checked(None)
    }

    fn commit_checked(&self, expected: Option<&Account>) -> Result<(), PoolError> {
        let Some(binding) = &self.binding else {
            return self.commit_unbound(expected);
        };
        let id = (*lock(&binding.current)).ok_or(PoolError::RouteChanged)?;
        let mut live = lock(&binding.pool.scheduler.live);
        // Pin the credential once, only after entering the serialized
        // decision. Never block a credit writer behind other queued grants.
        let current = self
            .state
            .account
            .try_read()
            .map_err(|_| PoolError::RouteChanged)?;
        if expected.is_some_and(|account| !Self::same_credentials(&current, account)) {
            return Err(PoolError::RouteChanged);
        }
        let was_quarantined = live.quarantined;
        let result = live.commit(scheduling_time_ms(), id, &self.state, &current);
        if result.is_ok() {
            let sent = &live.attempts[&id];
            *lock(&self.sent_grant) = sent
                .token
                .map(|token| SentGrant::new(token, sent.profile.clone()));
        }
        drop(current);
        let newly_isolated = !was_quarantined && live.pending_clock_fault.is_some();
        let token_spent = result.is_ok() && binding.reason.is_some() && !live.queue.is_empty();
        drop(live);
        if token_spent {
            self.notify.notify_waiters();
        }
        if newly_isolated {
            // A stream permit is held. Persist the fence outside both locks.
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let scheduler = Arc::clone(&binding.pool.scheduler);
                runtime.spawn(async move { scheduler.preserve_clock_fault().await });
            }
        }
        result
    }

    pub fn record_429(&self) {
        let Some(binding) = &self.binding else {
            return;
        };
        let Some(id) = *lock(&binding.current) else {
            return;
        };
        let mut live = lock(&binding.pool.scheduler.live);
        if let Some(a) = live.attempts.get_mut(&id).filter(|a| a.sent_ms.is_some()) {
            a.http_429 = true;
        }
    }

    /// Account and stream waits share a single bounded set of tickets.
    pub fn wait_for_stream(&self) -> Result<super::WaitGuard, PoolError> {
        let Some(binding) = &self.binding else {
            return Ok(self.route.root.waiting());
        };
        if binding.request.probe {
            return Err(PoolError::QueueFull);
        }
        let wait = if binding.group == Some(AccountGroup::Claude) || self.transferred() {
            // The wire payload is already bound to this account. Another
            // authorized account cannot keep its stream ticket alive.
            let mut pinned = (*binding.request).clone();
            pinned.only = Some(self.account_id.clone());
            binding.pool.stream_wait(Arc::new(pinned))?
        } else {
            self.route.root.waiting()
        };
        binding.pin_stream_intent()?;
        Ok(wait)
    }

    pub fn progress(&self) {
        let Some(binding) = &self.binding else { return };
        let Some(id) = *lock(&binding.current) else {
            return;
        };
        let mut live = lock(&binding.pool.scheduler.live);
        let now = scheduling_time_ms();
        let Live {
            metrics,
            attempts,
            persistent,
            ..
        } = &mut *live;
        if let Some(a) = attempts.get_mut(&id).filter(|r| r.sent_ms.is_some()) {
            if a.progress_ms.is_none() {
                a.progress_ms = Some(now);
                metrics.first_content(now, a);
            }
            persistent.failover.progress(id, now);
        }
    }

    /// Release the physical generation, retaining the immutable billing owner.
    /// Legacy callers continue to use their original drop-based lifecycle.
    pub fn finish(&self, outcome: LeaseOutcome) {
        let Some(binding) = &self.binding else { return };
        let Some(id) = lock(&binding.current).take() else {
            return;
        };
        lock(&binding.pool.scheduler.live).finish(scheduling_time_ms(), id, outcome);
        self.notify.notify_waiters();
    }

    pub async fn rearm(&self, retry: bool) -> Result<(), PoolError> {
        self.acquire_bound(retry, false).await
    }

    pub async fn try_rearm(&self) -> Result<(), PoolError> {
        self.acquire_bound(self.retrying(), true).await
    }

    async fn acquire_bound(&self, retry: bool, immediate: bool) -> Result<(), PoolError> {
        let Some(binding) = &self.binding else {
            return Ok(());
        };
        let current = *lock(&binding.current);
        if let Some(id) = current {
            let mut live = lock(&binding.pool.scheduler.live);
            let now = scheduling_time_ms();
            let Some(active) = live.attempts.get(&id) else {
                return Err(PoolError::RouteChanged);
            };
            if active.sent_ms.is_none() {
                let current = self
                    .state
                    .account
                    .try_read()
                    .map_err(|_| PoolError::RouteChanged)?;
                return live
                    .checked_inventory(now, id, &self.state, &current)
                    .map(drop);
            }
        }
        self.finish(if retry {
            LeaseOutcome::Failure
        } else {
            LeaseOutcome::Cancelled
        });
        if binding.reason.is_some() && self.route.root.committed() {
            return Err(PoolError::RouteChanged);
        }
        let mut req = (*binding.request).clone();
        req.only = Some(self.account_id.clone());
        // A still-reserved first send kept its original retry flag above.
        // Subsequent sends are new work unless explicitly retrying. A stream
        // re-selection passes the withdrawn attempt's flag back unchanged.
        req.route.retry = retry;
        let replacement = binding
            .pool
            .acquire_request(Arc::new(req), immediate)
            .await?;
        if !Arc::ptr_eq(&self.state, &replacement.state)
            || self.model() != replacement.model()
            || self.group() != replacement.group()
            || self.transferred() != replacement.transferred()
        {
            return Err(PoolError::RouteChanged);
        }
        let mut current = lock(&binding.current);
        if current.is_some() {
            return Err(PoolError::RouteChanged);
        }
        let new = replacement
            .binding
            .as_ref()
            .ok_or(PoolError::RouteChanged)?;
        binding.retry.store(retry, Ordering::Release);
        *current = lock(&new.current).take();
        drop(current);
        binding.unpin_stream_intent();
        Ok(())
    }
}
