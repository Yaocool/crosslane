//! One root is carried by all attempts of a logical request, including
//! independent tasks which outlive the handler's Tokio task-local scope.
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use crosslane_core::config::{AccountGroup, ModelMappingRule};

use super::{clock, lock, next_id, scheduling_time_ms};
use crate::PoolError;

tokio::task_local! {
    static CURRENT: RequestBudget;
}

#[derive(Debug, Default)]
struct State {
    limit: Option<Duration>,
    shortened: Option<Arc<tokio::sync::Notify>>,
    spent: Duration,
    waiting: Option<Duration>,
    waiters: usize,
    committed: bool,
    locked_model: Option<String>,
    locked_group: Option<AccountGroup>,
    transferred: bool,
    transfer_disabled: bool,
    mappings: HashMap<u64, String>,
    members: Option<Arc<HashMap<String, String>>>,
    metric_arrival: bool,
    authority: Option<u64>,
    guarded: bool,
    mapping_versions: HashSet<u64>,
    failover_versions: HashMap<String, u64>,
    routing: Option<serde_json::Value>,
}

impl State {
    fn pending(&self) -> Option<Duration> {
        self.waiting
            .map(|since| clock::elapsed().saturating_sub(since))
    }

    fn elapsed(&self) -> Duration {
        self.spent
            .saturating_add(self.pending().unwrap_or_default())
    }
}

/// A local-wait allowance, separate from the upstream transport timeout.
/// Overlapping waits consume their union, never the sum of all child waits.
#[derive(Clone, Debug)]
pub struct RequestBudget {
    pub(crate) id: u64,
    pub(crate) arrived_ms: u64,
    state: Arc<Mutex<State>>,
}

/// A root survives gaps between leases, including backoff and token refresh.
/// Weak references let cancellation release its contents without taking the
/// scheduler lock. Sweep amortized, even if the policy is never reloaded.
#[derive(Default)]
pub(super) struct ActiveBudgets {
    roots: HashMap<u64, Weak<Mutex<State>>>,
    next_sweep: usize,
}

impl ActiveBudgets {
    pub fn bind(&mut self, root: &RequestBudget, duration: Duration) {
        if self.roots.len() >= self.next_sweep {
            self.roots.retain(|_, state| state.strong_count() > 0);
            self.next_sweep = self.roots.len().saturating_mul(2).max(64);
        }
        self.roots
            .entry(root.id)
            .or_insert_with(|| Arc::downgrade(&root.state));
        root.limit(duration);
    }

    pub fn shorten(&mut self, duration: Duration) {
        self.roots.retain(|_, weak| {
            let Some(state) = weak.upgrade() else {
                return false;
            };
            RequestBudget::limit_state(&state, duration);
            true
        });
        self.next_sweep = self.roots.len().saturating_mul(2).max(64);
    }
}

#[test]
fn cancelled_requests_are_pruned_without_a_reload_or_retaining_their_contents() {
    let mut registry = ActiveBudgets::default();
    let active = RequestBudget::new();
    let duration = Duration::from_secs(2);
    registry.bind(&active, duration);
    for _ in 0..1_000 {
        let transient = RequestBudget::new();
        registry.bind(&transient, duration);
        registry.bind(&transient, duration);
        assert_eq!(Arc::strong_count(&transient.state), 1);
    }
    assert!(registry.roots.len() <= 64);
    registry.shorten(Duration::from_secs(1));
    assert_eq!(registry.roots.len(), 1);
    assert_eq!(active.remaining(), Some(Duration::from_secs(1)));
}

impl Default for RequestBudget {
    fn default() -> Self {
        CURRENT
            .try_with(Clone::clone)
            .unwrap_or_else(|_| Self::new())
    }
}

impl RequestBudget {
    pub fn new() -> Self {
        Self {
            id: next_id(),
            arrived_ms: scheduling_time_ms(),
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    pub fn current_routing() -> Option<serde_json::Value> {
        CURRENT.try_with(Self::routing).ok().flatten()
    }

    pub fn routing(&self) -> Option<serde_json::Value> {
        lock(&self.state).routing.clone()
    }

    pub fn record_routing(&self, mut routing: serde_json::Value) {
        let mut state = lock(&self.state);
        if state.locked_model.is_none()
            && state
                .routing
                .as_ref()
                .is_none_or(|r| r["sent_model"].is_null())
            && routing.is_object()
        {
            if let Some(initial) = &state.routing {
                for key in [
                    "input_model",
                    "direct",
                    "fallback_source",
                    "policy_generation",
                    "blocked_by",
                ] {
                    if (key == "input_model" || routing[key].is_null())
                        && !initial[key].is_null()
                        && (key != "blocked_by" || routing["decision"] == "blocked")
                    {
                        routing[key] = initial[key].clone();
                    }
                }
            }
            routing["kind"] = "request".into();
            state.routing = Some(routing);
        }
    }

    pub fn record_credit_mapping(&self, rule: &ModelMappingRule, source: &str, model: &str) {
        let mut state = lock(&self.state);
        if state.locked_model.is_some()
            || state
                .routing
                .as_ref()
                .is_some_and(|r| !r["sent_model"].is_null())
        {
            return;
        }
        if rule.kind == "direct" && state.routing.is_none() {
            state.routing = Some(serde_json::json!({
                "kind":"request", "input_model":source,"sampled_at_ms":scheduling_time_ms()
            }));
        }
        if let Some(route) = &mut state.routing {
            for key in [
                "fallback_rule",
                "fallback_source",
                "fallback_model",
                "trigger",
                "blocked_by",
                "capacity",
                "history",
                "evidence",
            ] {
                route[key] = serde_json::Value::Null;
            }
            route["decision"] = "selected".into();
            route["reason"] = "credit_condition".into();
            route["direct"] = (rule.kind == "direct").into();
            route["mapping_rule"] = rule.name.clone().into();
            route["scheduled_model"] = model.into();
        }
    }

    pub async fn scope<F: Future>(self, future: F) -> F::Output {
        CURRENT.scope(self, future).await
    }

    /// A policy update may shorten an outstanding allowance, never renew it.
    pub(crate) fn limit(&self, duration: Duration) {
        Self::limit_state(&self.state, duration);
    }

    fn limit_state(state: &Mutex<State>, duration: Duration) {
        let mut state = lock(state);
        if state.limit.is_some_and(|old| old <= duration) {
            return;
        }
        state.limit = Some(duration);
        if let Some(changed) = state.shortened.as_ref().cloned() {
            drop(state);
            changed.notify_waiters();
        }
    }

    pub fn waited_ms(&self) -> u64 {
        lock(&self.state).elapsed().as_millis() as u64
    }

    pub(super) fn current_wait_ms(&self) -> Option<u64> {
        lock(&self.state).pending().map(|d| d.as_millis() as u64)
    }

    pub(super) fn mark_metric_arrival(&self) -> bool {
        !std::mem::replace(&mut lock(&self.state).metric_arrival, true)
    }

    pub fn remaining(&self) -> Option<Duration> {
        let state = lock(&self.state);
        remaining(&state)
    }

    /// A zero allowance allows one nonblocking acquisition, but a waiter
    /// reaching its deadline cannot claim a slot released at that instant.
    pub fn expired(&self) -> bool {
        let state = lock(&self.state);
        (state.waiting.is_some() || !state.spent.is_zero())
            && remaining(&state).is_some_and(|left| left.is_zero())
    }

    pub fn waiting(&self) -> WaitGuard {
        let mut state = lock(&self.state);
        state.waiting.get_or_insert_with(clock::elapsed);
        state.waiters += 1;
        WaitGuard(self.clone(), None)
    }

    pub async fn run_wait<F: Future>(&self, future: F) -> Result<F::Output, PoolError> {
        if self.remaining().is_none() {
            return Ok(future.await);
        }
        let _waiting = self.waiting();
        tokio::select! {
            biased;
            () = self.wait_until_expired() => Err(PoolError::QueueTimeout),
            value = future => {
                if self.expired() {
                    Err(PoolError::QueueTimeout)
                } else {
                    Ok(value)
                }
            },
        }
    }

    /// The caller owns a WaitGuard for the entire wait. On a reload only
    /// re-arm the deadline, never a write or refresh already in progress.
    pub async fn wait_until_expired(&self) {
        let changed = Arc::clone(
            lock(&self.state)
                .shortened
                .get_or_insert_with(Default::default),
        );
        loop {
            let shortened = changed.notified();
            if let Some(left) = self.remaining() {
                if left.is_zero() || tokio::time::timeout(left, shortened).await.is_err() {
                    return;
                }
            } else {
                shortened.await;
            }
        }
    }

    pub fn committed(&self) -> bool {
        lock(&self.state).committed
    }

    pub fn locked_model(&self) -> Option<String> {
        lock(&self.state).locked_model.clone()
    }

    pub fn can_transfer(&self) -> bool {
        let state = lock(&self.state);
        !state.committed && !state.transfer_disabled
    }

    pub fn disable_transfer(&self) {
        lock(&self.state).transfer_disabled = true;
    }

    pub fn freeze_mapping(&self, rule: &ModelMappingRule, proposed: &str) -> String {
        // Legacy display names need not be unique. A credit override can
        // legitimately supersede a provisional draw with the same name.
        // Changing weights alone must never redraw an existing batch.
        let key = super::policy::fingerprint(&(
            &rule.name,
            &rule.source_models,
            rule.max_remaining_credit_percent,
        ));
        lock(&self.state)
            .mappings
            .entry(key)
            .or_insert_with(|| proposed.into())
            .clone()
    }

    pub(super) fn bind_authority(
        &self,
        signature: u64,
        guarded: bool,
        versions: impl FnOnce() -> (HashSet<u64>, HashMap<String, u64>),
    ) {
        let mut state = lock(&self.state);
        // An enforcing request may wake from the legacy queue after a
        // reload has disabled scheduling. Its ACL still applies until send.
        state.guarded |= guarded;
        if state.authority.is_none() {
            state.authority = Some(signature);
            let (maps, failover) = versions();
            state.mapping_versions = maps;
            state.failover_versions = failover;
        }
    }

    pub(super) fn guarded(&self) -> bool {
        lock(&self.state).guarded
    }

    pub(super) fn mapping_unchanged(&self, signature: u64) -> bool {
        let state = lock(&self.state);
        state.authority.is_none() || state.mapping_versions.contains(&signature)
    }
    pub(super) fn failover_unchanged(&self, name: &str, signature: u64) -> bool {
        let state = lock(&self.state);
        state.authority.is_none() || state.failover_versions.get(name) == Some(&signature)
    }

    pub(super) fn authority_matches(&self, signature: impl FnOnce() -> u64) -> bool {
        let bound = lock(&self.state).authority;
        bound.is_none_or(|prior| prior == signature())
    }

    pub(super) fn bind_members(&self, ids: &mut Arc<HashMap<String, String>>) {
        let mut state = lock(&self.state);
        if let Some(frozen) = &state.members {
            Arc::make_mut(ids).retain(|id, key| frozen.get(id) == Some(key));
        } else {
            state.members = Some(Arc::clone(ids));
        }
    }

    pub(super) fn member_allowed(&self, id: &str, key: &str) -> bool {
        lock(&self.state)
            .members
            .as_ref()
            .is_none_or(|members| members.get(id).is_some_and(|original| original == key))
    }

    pub(super) fn path_allowed(
        &self,
        model: &str,
        group: Option<AccountGroup>,
        transfer: bool,
        auxiliary: bool,
    ) -> bool {
        let state = lock(&self.state);
        path_allowed(&state, model, group, transfer, auxiliary)
    }

    /// A legacy lease may resolve its model after account selection. Keep
    /// diagnostics separate from the scheduler's model and retry locks.
    pub fn record_legacy_send(&self, model: &str) {
        Self::record_send(&mut lock(&self.state), model, false);
    }

    fn record_send(state: &mut State, model: &str, transfer: bool) {
        if let Some(route) = &mut state.routing {
            let at = scheduling_time_ms();
            route["attempts"] = route["attempts"]
                .as_u64()
                .unwrap_or_default()
                .saturating_add(1)
                .into();
            if !route["sends"].is_array() {
                route["sends"] = serde_json::json!([]);
            }
            let sends = route["sends"].as_array_mut().unwrap();
            if sends.len() < 32 {
                sends.push(serde_json::json!({"model":model,"sent_ms":at}));
            } else {
                route["truncated"] = true.into();
            }
            route["last_sent_model"] = model.into();
            if route["sent_model"].is_null() {
                route["sent_model"] = model.into();
                route["sent_ms"] = at.into();
                route["decision"] = if transfer {
                    "transfer"
                } else if route["direct"] == true {
                    "direct"
                } else {
                    "primary"
                }
                .into();
            }
        }
    }

    /// Check, consume the scheduler reservation, then make the choice final.
    /// Scheduler lock must always precede the root lock, never the reverse.
    pub(super) fn commit(
        &self,
        model: &str,
        group: Option<AccountGroup>,
        transfer: bool,
        auxiliary: bool,
        authorize: impl FnOnce() -> bool,
    ) -> bool {
        let mut state = lock(&self.state);
        if !path_allowed(&state, model, group, transfer, auxiliary)
            || ((state.waiting.is_some() || !state.spent.is_zero())
                && remaining(&state).is_some_and(|left| left.is_zero()))
            || !authorize()
        {
            return false;
        }
        if !auxiliary {
            Self::record_send(&mut state, model, transfer);
        }
        state.committed = true;
        if !auxiliary {
            state.locked_model = Some(model.to_owned());
            state.locked_group = group;
            state.transferred = transfer;
        }
        true
    }
}

fn remaining(state: &State) -> Option<Duration> {
    state
        .limit
        .map(|limit| limit.saturating_sub(state.elapsed()))
}

fn path_allowed(
    state: &State,
    model: &str,
    group: Option<AccountGroup>,
    transfer: bool,
    auxiliary: bool,
) -> bool {
    // Transfers are single-attempt, including a second concurrent branch
    // racing the first commit on the same logical request.
    if transfer && (state.committed || state.transfer_disabled) {
        return false;
    }
    if auxiliary {
        return !transfer
            && !state.transferred
            && state.locked_group.is_none_or(|g| Some(g) == group);
    }
    if let Some(locked) = &state.locked_model {
        locked == model && state.locked_group == group && state.transferred == transfer
    } else {
        !transfer || (!state.committed && !state.transfer_disabled)
    }
}

#[must_use = "dropping the guard ends this interval of local waiting"]
pub struct WaitGuard(
    RequestBudget,
    pub(super) Option<super::admission::StreamTicket>,
);

impl Drop for WaitGuard {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        state.waiters -= 1;
        if state.waiters == 0 {
            state.spent = state.elapsed();
            state.waiting = None;
        }
    }
}

/// Evaluated application permissions. The pool intersects these with the live
/// policy, live account membership and frozen original account IDs.
#[derive(Clone, Debug, Default)]
pub struct RouteRequest {
    pub service: String,
    pub key: String,
    pub source: String,
    /// Log-only input before provider selection, when it differs from the
    /// local source. It must not participate in matching or authorization.
    pub client_model: Option<String>,
    /// Original target of a mapping already drawn by the provider gateway.
    pub gateway_target: Option<String>,
    pub group: Option<AccountGroup>,
    pub mapping: Option<String>,
    /// Ungrouped aliases/credit rules retain their original fallback semantics.
    /// Capture the matcher used for authorization, not only the chosen model.
    pub legacy_mapping: Option<String>,
    pub legacy_credit: Option<f64>,
    /// Preserve the initial Claude-first mapping decision on revalidation.
    pub capacity_routing: bool,
    /// This request could use automatic routing if the service became fully
    /// managed. An unqualified multi-provider request never opts into it.
    pub capacity_eligible: bool,
    /// Target of the ordinary rewrite, before version resolution.
    /// The source remains the client input for authorization and revalidation.
    pub mapped_primary: Option<String>,
    /// Concrete catalog ID used for capacity, transfer approval and pricing.
    pub resolved_primary: Option<String>,
    /// An ordinary request can still match a credit condition once its
    /// primary account is known. Never override a strict or transferred route.
    pub allow_capacity_credit_override: bool,
    pub failover: Option<String>,
    pub target: Option<String>,
    pub transfer_blocked: Option<&'static str>,
    pub class: String,
    /// Retain the client's constraint for direct rules chosen after account selection.
    pub require_original: bool,
    /// Exact aliases are allowed, substituting a sibling version is not.
    pub exact_model: bool,
    pub streaming: bool,
    pub prefer_long_shift: bool,
    pub retry: bool,
    pub auxiliary: bool,
    pub root: RequestBudget,
}

impl RouteRequest {
    pub fn primary_model(&self) -> &str {
        self.resolved_primary
            .as_deref()
            .or(self.mapped_primary.as_deref())
            .unwrap_or(&self.source)
    }

    /// A catalog choice is shared by the whole request scope. Do not
    /// substitute again on an account with a different set of versions.
    pub fn exact_catalog_match(&self, model: &str) -> bool {
        self.exact_model || self.catalog_selected(model)
    }

    pub(crate) fn catalog_selected(&self, model: &str) -> bool {
        !self.auxiliary
            && self
                .resolved_primary
                .as_deref()
                .is_some_and(|id| super::policy::equivalent(id, model))
    }

    /// An account-specific mapping needs a fresh permit for the same account.
    /// Do not carry the previous conditional transfer into that reservation.
    pub fn bind_credit_mapping(&mut self, rule: &ModelMappingRule, remaining: Option<f64>) {
        self.legacy_mapping = Some(rule.name.clone());
        self.legacy_credit = remaining;
        self.exact_model = self.require_original || rule.kind == "direct";
        self.allow_capacity_credit_override = false;
        self.mapped_primary = None;
        self.resolved_primary = None;
        self.failover = None;
        self.target = None;
        self.transfer_blocked = None;
    }
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct RoutePreview {
    #[serde(skip)]
    pub diagnostics: Option<serde_json::Value>,
    pub model: String,
    pub group: Option<AccountGroup>,
    pub absent: bool,
    pub capacity: usize,
    pub active: usize,
    pub eligible: usize,
    pub visible: bool,
    pub reason: String,
    pub transferred: bool,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum LeaseOutcome {
    Success,
    /// A successful tool call must not establish generation health or
    /// advance the model's recovery trial.
    ToolSuccess,
    Cancelled,
    Failure,
    /// A transient error on an already dispatched transfer. It affects
    /// target health only, not credentials or unrelated native traffic.
    TransferFailure {
        retry_after_ms: u64,
    },
    Auth {
        retry_after_ms: u64,
    },
    Local,
    Unavailable {
        retry_after_ms: u64,
    },
    Capacity {
        retry_after_ms: u64,
    },
    /// Explicit upstream throttling for the actual model, across identities.
    Shared {
        retry_after_ms: u64,
    },
    /// An upstream failure explicitly shared by an endpoint/region.
    Region {
        retry_after_ms: u64,
    },
}

/// Counterfactuals live only on the read-only inspection API.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteScenario {
    #[default]
    Current,
    Shortage,
    ModelAbsent,
    GroupAbsent,
    Recovered,
}
