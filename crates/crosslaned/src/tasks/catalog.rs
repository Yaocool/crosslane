//! The local seat clock and remote Kiro refresh have separate workers. A slow
//! network scan therefore never delays a shift boundary or a shared-load tick.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use crosslane_core::account::{Account, AuthMethod};
use crosslane_core::config::{CatalogConfig, Config, FailoverWhen};
use crosslane_pool::catalog::{CatalogSource, CatalogStatus, ProofStatus};
use crosslane_pool::{identity_key, scheduling_time_ms, AccountHealth, AccountPool};
use tokio_util::sync::CancellationToken;

use super::{refresh_kiro_models, spawn_supervised};
use crate::state::AppState;

pub(super) fn interval_ms(config: &Config) -> Option<u64> {
    cadence(config).map(|timing| timing.managed_ms)
}

#[derive(Clone, Copy)]
struct Cadence {
    managed_ms: u64,
    full_ms: u64,
}

fn cadence(config: &Config) -> Option<Cadence> {
    let policy = config.pool.untagged.as_ref()?;
    if !config.models.dynamic_discovery
        || !config
            .effective_providers()
            .iter()
            .any(|p| p.enabled && p.kind == "kiro")
    {
        return None;
    }
    let mut cache_ms = config.models.cache_ttl_ms;
    if config.webhook.iter().any(|hook| {
        hook.enabled
            && hook.events.iter().any(|event| {
                event == crosslane_notify::WebhookEventKind::AccountModelUnavailable.as_str()
            })
    }) {
        cache_ms = cache_ms.min(config.notify.model_check_interval_ms);
    }
    // The TTL is a hard stop, not the moment to start the next network
    // request. Leave headroom even when refresh_seconds == max_stale_seconds.
    let ttl = policy
        .catalog
        .max_stale_seconds
        .min(CatalogConfig::MAX_STALE_SECONDS)
        .saturating_mul(1_000);
    let headroom = (ttl / 3).clamp(1_000, 60_000);
    let ceiling = cache_ms
        .max(60_000)
        .min(ttl.saturating_sub(headroom))
        .max(1_000);
    let refresh_ms = policy
        .catalog
        .refresh_seconds
        .saturating_mul(1_000)
        .max(1_000);
    Some(Cadence {
        managed_ms: refresh_ms.min(ceiling),
        // The shared cache also contains unrelated tags. Keep the previous
        // five-minute default for those accounts and respect shorter alert
        // or cache deadlines. Intermediate scans only merge managed results.
        full_ms: refresh_ms.max(300_000).min(ceiling),
    })
}

pub(super) fn priority(config: &Config, pool: &AccountPool, account: &Account, urgent: bool) -> u8 {
    if !config.pool.schedules(&account.tags) {
        return 4;
    }
    let view = pool.catalog_view(account);
    if !view.blocked.is_empty() || !view.trials.is_empty() || (urgent && view.refresh_due) {
        0
    } else if view.group.is_none() && view.status != CatalogStatus::Pending {
        1
    } else if view.refresh_due {
        2
    } else {
        // Keep recently checked pending and healthy accounts in sweep order.
        // After a mid-sweep outage, promoting the pending tail would delay
        // the first missing sample for the still-healthy head by another scan.
        3
    }
}

/// A single cold or throttled account must not cause repeated model-list
/// requests to scan the entire service, including every healthy identity.
pub(super) async fn scoped_candidates(
    state: &AppState,
    ids: &HashSet<String>,
    interval: u64,
) -> HashSet<String> {
    let now = scheduling_time_ms();
    let candidates = state.catalog_refresh.claim_scoped(ids, now, interval);
    let mut selected = HashSet::new();
    if candidates.is_empty() {
        return selected;
    }
    let pool = state.pool();
    let (models, fresh) = state.models.get(state.config.current().models.cache_ttl_ms);
    let available = models
        .into_iter()
        .map(|m| m.model_id)
        .collect::<HashSet<_>>();
    for id in candidates {
        let Some(runtime) = pool.get(&id).await else {
            continue;
        };
        if fresh
            && runtime
                .model_catalog()
                .await
                .is_some_and(|cache| cache.ids.iter().all(|model| available.contains(model)))
        {
            continue;
        }
        let account = runtime.account.read().await;
        if account.enabled && state.catalog_refresh.retry_ready(&account, now) {
            selected.insert(id);
        }
    }
    selected
}

pub(super) fn spawn(state: Arc<AppState>, shutdown: CancellationToken) {
    spawn_supervised(
        "pool_schedule",
        state.clone(),
        shutdown.clone(),
        |state, shutdown| async move {
            let mut delay = Duration::ZERO;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(delay) => {
                        let pool = state.pool();
                        let usage = state.kiro().stream_capacity();
                        pool.set_shared_load(
                            usage.available(true), usage.available(false),
                            usage.native_waiting, usage.waiting,
                        );
                        // Keep ticking while a disabled policy drains outstanding
                        // shifts, rest obligations, and persistence work.
                        pool.reconcile_schedule().await;
                        state.task_registry.record("pool_schedule", "ok");
                        delay = pool.next_schedule_delay();
                    }
                }
            }
        },
    );
    spawn_supervised(
        "kiro_handoff_credentials",
        state.clone(),
        shutdown.clone(),
        |state, shutdown| async move {
            let mut credentials = HandoffCredentials::default();
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {
                        // Finish an accepted token rotation under the existing
                        // account singleflight and persistence transaction.
                        credentials.tick(&state).await;
                    }
                }
            }
        },
    );
    spawn_supervised(
        "kiro_catalog",
        state,
        shutdown,
        |state, shutdown| async move {
            let mut schedule = RefreshSchedule::default();
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = schedule.tick(&state) => {}
                }
                let wait = if interval_ms(&state.config.current()).is_none() {
                    Duration::from_secs(60)
                } else {
                    let due = schedule
                        .next_regular_ms
                        .saturating_sub(scheduling_time_ms());
                    Duration::from_millis(due.clamp(1, 1_000))
                };
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(wait) => {}
                    _ = state.catalog_refresh.wait() => schedule.wake(),
                }
            }
        },
    );
}

fn preparation_ms(cfg: &Config) -> Option<u64> {
    let policy = cfg.pool.untagged.as_ref()?;
    (policy.executing() && policy.rotation.prepare_minutes > 0)
        .then(|| policy.rotation.prepare_minutes.saturating_mul(60_000))
}

#[derive(Default)]
struct HandoffCredentials {
    next: HashMap<String, u64>,
}

impl HandoffCredentials {
    async fn tick(&mut self, state: &AppState) {
        let config = state.config.current();
        let Some(window) = preparation_ms(&config) else {
            return;
        };
        let pool = state.pool();
        let booked = pool.prebooked_ids();
        if booked.is_empty() || interval_ms(&config).is_none() {
            return;
        }
        let now = scheduling_time_ms();
        let Some(id) = self.candidate(&config, &pool, booked, now).await else {
            return;
        };
        if !pool.prebooked_ids().contains(&id) {
            return;
        }
        // A short-lived token or a failing issuer must not create a 1 Hz
        // retry loop. The ordinary background scan continues independently.
        self.next.insert(id.clone(), now.saturating_add(window));
        let _ = state.refresh_account_token(&pool, &id, false).await;
    }

    async fn candidate(
        &mut self,
        config: &Config,
        pool: &AccountPool,
        booked: HashSet<String>,
        now: u64,
    ) -> Option<String> {
        self.next.retain(|_, deadline| *deadline > now);
        let mut best: Option<(i64, String)> = None;
        let lead = config.effective_token_refresh_before_expiry();
        let seconds = crate::meter::now_secs();
        for id in booked {
            if self.next.contains_key(&id) {
                continue;
            }
            let Some(runtime) = pool.get(&id).await else {
                continue;
            };
            if runtime.health() != AccountHealth::Available {
                continue;
            }
            let account = runtime.account.read().await;
            let grant = &account.credentials;
            if account.enabled
                && config.pool.schedules(&account.tags)
                && account.is_token_expiring(seconds, lead)
                && grant.refresh_token.is_some()
                && (grant.auth_method != AuthMethod::Idc
                    || (grant.client_id.is_some() && grant.client_secret.is_some()))
            {
                let item = (grant.expires_at, id);
                if best.as_ref().is_none_or(|prior| item < *prior) {
                    best = Some(item);
                }
            }
        }
        best.map(|(_, id)| id)
    }
}

#[derive(Default)]
struct Recheck {
    after_round: Option<u64>,
    attempts: u32,
    not_before_ms: u64,
}

impl Recheck {
    /// A failed confirmation must not start an unbounded sequence of global
    /// sweeps. New independent first-round evidence restarts the minimum gap.
    fn due(&mut self, after_round: Option<u64>, gap_ms: u64, now_ms: u64) -> bool {
        if self.after_round != after_round {
            // Keep the first unconsumed deadline. Otherwise regular scans
            // slightly closer than the gap can postpone a recheck forever.
            let waiting = self.after_round.is_some() && self.attempts == 0;
            self.after_round = after_round;
            // Only a completed first round warrants an expedited second.
            // Losing an anchor to another failure must not clear backoff.
            if let Some(end) = after_round.filter(|_| !waiting) {
                self.not_before_ms = end.saturating_add(gap_ms);
                self.attempts = 0;
            }
        }
        if now_ms < self.not_before_ms {
            return false;
        }
        self.not_before_ms = now_ms.saturating_add(15_000u64 << self.attempts.min(3));
        self.attempts = self.attempts.saturating_add(1);
        true
    }
}

#[derive(Default)]
struct RefreshSchedule {
    next_regular_ms: u64,
    next_full_ms: u64,
    last_regular_ms: u64,
    earliest_wake_ms: u64,
    revision: u64,
    policy_since_ms: u64,
    checking: HashMap<(String, String), Recheck>,
    // Own the non-managed tail of a full scan so shutdown cancels it.
    background: tokio::task::JoinSet<anyhow::Result<String>>,
    booked_since: HashMap<String, u64>,
}

impl RefreshSchedule {
    fn observe_bookings(&mut self, ids: HashSet<String>, now: u64) {
        self.booked_since.retain(|id, _| ids.contains(id));
        for id in ids {
            // Verify near the start of preparation, not when a stale
            // directory finally expires at the handoff. A scan completed
            // in the last few seconds already covers a flapping booking.
            self.booked_since
                .entry(id)
                .or_insert(now.saturating_sub(5_000));
        }
    }

    fn handoff_due(&self, id: &str, verified: Option<u64>) -> bool {
        self.booked_since
            .get(id)
            .is_some_and(|&since| verified.is_none_or(|at| at < since))
    }

    fn wake(&mut self) {
        // A batch of account-file edits can wake the worker repeatedly. Each
        // new unverified member is still picked up by the urgent branch.
        self.next_regular_ms = self.next_regular_ms.min(self.earliest_wake_ms);
        // Let a same-revision tail finish. Restarting from its first account
        // on every edit starves later accounts. The owner and scan fences
        // still discard stale results; coalesce edits into one follow-up.
        self.next_full_ms = 0;
    }

    fn begin_full(&mut self, now: u64, timing: Cadence) -> bool {
        if now < self.next_regular_ms || now < self.next_full_ms || !self.background.is_empty() {
            return false;
        }
        self.next_full_ms = now.saturating_add(timing.full_ms);
        true
    }

    fn completed(&mut self, started: u64, finished: u64, timing: Cadence) {
        self.last_regular_ms = started;
        // Start-to-start cadence avoids adding the full sweep duration to
        // every cycle. An overdue full scan is waiting for its worker, not
        // a reason to spin or move the full deadline past the pending edit.
        self.next_regular_ms = started.saturating_add(timing.managed_ms);
        if self.next_full_ms > started {
            self.next_regular_ms = self.next_regular_ms.min(self.next_full_ms);
        }
        let cooldown = finished.saturating_add((timing.managed_ms / 4).clamp(250, 1_000));
        if self.next_regular_ms <= finished {
            self.next_regular_ms = cooldown;
        }
        // File edits during a slow scan must not bypass its cooldown.
        self.earliest_wake_ms = started.saturating_add(15_000).max(cooldown);
    }

    fn completed_scope(&mut self, finished: u64, timing: Cadence) {
        // A scoped scan finishing just before the regular sweep cannot
        // count as its first observation unless there is at least a second
        // between them. Keep the next sweep whole for overlapping services.
        // Only defer once per period, and never past a full-cache deadline.
        if self.next_regular_ms <= self.last_regular_ms.saturating_add(timing.managed_ms) {
            self.next_regular_ms = self
                .next_regular_ms
                .max(finished.saturating_add(1_000).min(self.next_full_ms));
        }
    }

    async fn tick(&mut self, state: &Arc<AppState>) {
        while let Some(result) = self.background.try_join_next() {
            let status = match result {
                Ok(Ok(status)) => status,
                Ok(Err(_)) => "catalog evidence incomplete".into(),
                Err(_) => "background catalog refresh failed".into(),
            };
            state.task_registry.record("kiro_catalog", status);
            if self.next_full_ms <= scheduling_time_ms() {
                self.wake();
            }
        }
        let config = state.config.routing();
        let Some(timing) = cadence(&config) else {
            self.next_regular_ms = 0;
            self.next_full_ms = 0;
            self.checking.clear();
            self.background = Default::default();
            self.booked_since.clear();
            state.task_registry.record("kiro_catalog", "idle");
            return;
        };
        let interval = timing.managed_ms;
        let now = scheduling_time_ms();
        let revision = state.catalog_refresh.revision();
        if revision != self.revision {
            self.checking.clear();
            self.background = Default::default();
            self.booked_since.clear();
            self.revision = revision;
            if revision > 1 {
                self.policy_since_ms = now;
            }
            self.next_regular_ms = 0;
            self.next_full_ms = 0;
        }
        let regular = now >= self.next_regular_ms;
        let full = self.begin_full(now, timing);
        let mut covers_managed = regular;
        let (ids, round) = if full {
            (None, Some(now))
        } else {
            let pool = state.pool();
            let accounts = pool.snapshot().await;
            let active = accounts
                .iter()
                .filter(|account| account.enabled && config.pool.schedules(&account.tags))
                .collect::<Vec<_>>();
            let sweep = if regular {
                active.iter().map(|account| account.id.clone()).collect()
            } else {
                self.confirmations(&config, &pool, &active, now, |account| {
                    state.catalog_refresh.retry_ready(account, now)
                })
            };
            if regular || !sweep.is_empty() {
                // An expedited scan of every managed account also satisfies
                // the regular scan. Never postpone a due full-cache refresh.
                covers_managed |= sweep.len() == active.len() && now < self.next_full_ms;
                (Some(sweep), Some(now))
            } else {
                let upcoming = pool.catalog_urgent_ids();
                let booked = preparation_ms(&config)
                    .filter(|window| *window <= interval)
                    .map(|_| pool.prebooked_ids())
                    .unwrap_or_default();
                self.observe_bookings(booked, now);
                let urgent = active
                    .into_iter()
                    .filter(|account| account.credentials.auth_method != AuthMethod::ApiKey)
                    .filter(|account| {
                        let view = pool.catalog_view(account);
                        (self.handoff_due(&account.id, view.verified_at_ms)
                            || (view.refresh_due
                                && (view.source != CatalogSource::Upstream
                                    || view.group.is_none()
                                    || upcoming.contains(&account.id)
                                    || !view.blocked.is_empty())))
                            && state.catalog_refresh.retry_ready(account, now)
                    })
                    .map(|account| account.id.clone())
                    .collect::<HashSet<_>>();
                if urgent.is_empty() {
                    return;
                }
                (Some(urgent), None)
            }
        };
        let result = if ids.as_ref().is_some_and(HashSet::is_empty) {
            Ok("idle".into())
        } else {
            refresh_kiro_models(
                state,
                ids.as_ref(),
                round,
                true,
                full.then_some(&mut self.background),
            )
            .await
        };
        if covers_managed {
            self.completed(now, scheduling_time_ms(), timing);
        } else if round.is_some() && result.is_ok() {
            self.completed_scope(scheduling_time_ms(), timing);
        }
        if full && !self.background.is_empty() {
            // The full scan is counted once, when its final merge completes.
            state.task_registry.catalog_progress();
        } else {
            state.task_registry.record(
                "kiro_catalog",
                result.unwrap_or_else(|_| "catalog evidence incomplete".into()),
            );
        }
    }

    fn confirmations(
        &mut self,
        config: &Config,
        pool: &AccountPool,
        accounts: &[&Account],
        now_ms: u64,
        retry_ready: impl Fn(&Account) -> bool,
    ) -> HashSet<String> {
        let Some(policy) = &config.pool.untagged else {
            return HashSet::new();
        };
        let mut refresh = HashSet::new();
        for rule in &policy.claude.failover {
            if !rule.enabled || rule.when != FailoverWhen::ClaudeGroupEmpty {
                continue;
            }
            for service in config
                .proxy_service
                .iter()
                .filter(|service| service.enabled && rule.service_ids.contains(&service.id))
            {
                // This is D, not only active accounts. Include exhausted,
                // draining, resting and temporarily unhealthy members.
                let scope = accounts
                    .iter()
                    .copied()
                    .filter(|account| {
                        service.includes_account(account)
                            && policy.includes(&account.tags)
                            && (!rule.untagged_only || account.tags.is_empty())
                    })
                    .collect::<Vec<_>>();
                let identities = scope
                    .iter()
                    .map(|account| identity_key(account))
                    .collect::<Vec<_>>();
                let proof = pool.catalog_proof(&identities, rule);
                let key = (rule.name.clone(), service.id.clone());
                let anchor = match proof.status {
                    // A loss mid-sweep leaves earlier positive results in
                    // place. Start a fresh round on a cluster of losses, but
                    // never use that mixed sweep as an absence observation.
                    ProofStatus::Present
                        if proof.confirmed == proof.scope_size
                            && proof.pending_losses >= policy.claude.incident.loss_identities =>
                    {
                        None
                    }
                    ProofStatus::Present
                        if rule.automatic && proof.confirmed == proof.scope_size =>
                    {
                        let Some(at) = pool.pending_model_recheck(&rule.name, &service.id) else {
                            self.checking.remove(&key);
                            continue;
                        };
                        Some(at)
                    }
                    ProofStatus::Pending => proof.pending_since_ms,
                    ProofStatus::Absent if proof.renewal_due => proof.pending_since_ms,
                    // The pool fences old evidence on reapproval. Start a
                    // second sweep promptly after the first post-change scan.
                    ProofStatus::Absent
                        if proof.started_ms.is_none_or(|at| at < self.policy_since_ms) =>
                    {
                        proof.finished_ms
                    }
                    _ => {
                        self.checking.remove(&key);
                        continue;
                    }
                }
                .filter(|at| *at >= self.policy_since_ms);
                // Never rescan all healthy members while a single member's
                // Retry-After makes a complete proof impossible.
                if !scope.iter().all(|account| retry_ready(account)) {
                    continue;
                }
                if self.checking.entry(key).or_default().due(
                    anchor,
                    rule.absence_recheck_seconds.saturating_mul(1_000),
                    now_ms,
                ) {
                    refresh.extend(scope.into_iter().map(|account| account.id.clone()));
                }
            }
        }
        refresh
    }
}

#[cfg(test)]
mod tests {
    use crosslane_core::config::{FailoverConfig, ProxyServiceConfig, UntaggedConfig};
    use crosslane_pool::catalog::CatalogSample;

    use super::*;

    #[test]
    fn catalog_timer_is_opt_in_and_independent_of_webhook_delivery() {
        let mut cfg = Config::default();
        assert!(interval_ms(&cfg).is_none());
        cfg.pool.untagged = Some(UntaggedConfig::default());
        assert_eq!(interval_ms(&cfg), Some(5_000));
        cfg.pool.untagged.as_mut().unwrap().catalog.refresh_seconds = 300;
        assert_eq!(interval_ms(&cfg), Some(300_000));
        cfg.pool.untagged.as_mut().unwrap().catalog.refresh_seconds = 7;
        assert_eq!(interval_ms(&cfg), Some(7_000));
        cfg.models.dynamic_discovery = false;
        assert!(interval_ms(&cfg).is_none());
    }

    #[test]
    fn fast_managed_sweeps_do_not_accelerate_unrelated_tags_or_delay_cache_expiry() {
        let mut cfg = Config::default();
        cfg.pool.untagged = Some(UntaggedConfig::default());
        cfg.pool.untagged.as_mut().unwrap().catalog.refresh_seconds = 30;
        let timing = cadence(&cfg).unwrap();
        assert_eq!(timing.full_ms, 300_000);
        let mut schedule = RefreshSchedule::default();
        for i in 0..10 {
            let start = i * 30_000;
            assert_eq!(schedule.next_regular_ms, start);
            assert_eq!(schedule.begin_full(start, timing), i == 0);
            schedule.completed(start, start + 100, timing);
            assert_eq!(schedule.next_full_ms, 300_000);
        }
        assert!(schedule.begin_full(300_000, timing));
        schedule.completed(300_000, 300_100, timing);
        assert_eq!(schedule.next_full_ms, 600_000);
        schedule.wake();
        assert_eq!(schedule.next_full_ms, 0);
        assert_eq!(schedule.next_regular_ms, 315_000);
        cfg.models.cache_ttl_ms = 75_000;
        let timing = cadence(&cfg).unwrap();
        for start in [315_000, 345_000, 375_000] {
            assert_eq!(schedule.begin_full(start, timing), start == 315_000);
            schedule.completed(start, start + 100, timing);
        }
        assert_eq!(schedule.next_regular_ms, 390_000);
        assert_eq!(schedule.next_full_ms, 390_000);
    }

    #[tokio::test]
    async fn repeated_edits_let_the_tail_finish_and_coalesce_into_one_full_rescan() {
        let timing = Cadence {
            managed_ms: 5_000,
            full_ms: 300_000,
        };
        let mut schedule = RefreshSchedule::default();
        assert!(schedule.begin_full(0, timing));
        let (release, pending) = tokio::sync::oneshot::channel();
        schedule.background.spawn(async move {
            pending.await?;
            Ok("tail completed".into())
        });
        schedule.completed(0, 100, timing);
        for start in [5_000, 10_000] {
            for _ in 0..100 {
                schedule.wake();
            }
            assert_eq!(schedule.next_regular_ms, start);
            assert!(!schedule.begin_full(start, timing));
            schedule.completed(start, start + 100, timing);
            assert_eq!(schedule.next_full_ms, 0);
        }
        release.send(()).unwrap();
        let result = schedule.background.join_next().await.unwrap().unwrap();
        assert_eq!(result.unwrap(), "tail completed");
        assert!(!schedule.begin_full(14_999, timing));
        assert!(schedule.begin_full(15_000, timing));
        schedule.completed(15_000, 15_100, timing);
        assert!(!schedule.begin_full(20_000, timing));
        assert_eq!(schedule.next_full_ms, 315_000);
        schedule.completed(20_000, 40_000, timing);
        schedule.wake();
        assert!(!schedule.begin_full(40_000, timing));
        assert!(schedule.begin_full(41_000, timing));
    }

    #[test]
    fn refresh_cadence_stays_below_the_hard_evidence_deadline() {
        let mut cfg = Config::default();
        cfg.models.cache_ttl_ms = 3_600_000;
        let policy = cfg.pool.untagged.insert(UntaggedConfig::default());
        policy.catalog.refresh_seconds = 3_600;
        policy.catalog.max_stale_seconds = 3_600;
        assert_eq!(interval_ms(&cfg), Some(840_000));
    }

    #[test]
    fn short_catalog_ttl_leaves_time_for_sweeps_and_file_edits_do_not_spin() {
        let mut cfg = Config::default();
        let policy = cfg.pool.untagged.insert(UntaggedConfig::default());
        policy.catalog.refresh_seconds = 6;
        policy.catalog.max_stale_seconds = 6;
        policy.catalog.confirmation_interval_seconds = 2;
        let timing = cadence(&cfg).unwrap();
        assert_eq!(timing.managed_ms, 4_000);
        let mut schedule = RefreshSchedule::default();
        assert!(schedule.begin_full(90_000, timing));
        schedule.completed(90_000, 91_500, timing);
        assert_eq!(schedule.next_regular_ms, 94_000);
        // Even the last response in another 1.5 second sweep can arrive
        // before the earliest previous snapshot expires.
        assert!(schedule.next_regular_ms + 1_500 < 96_000);
        assert!(schedule.begin_full(94_000, timing));
        schedule.completed(94_000, 100_000, timing);
        assert!(schedule.next_regular_ms > 100_000);
        let timing = Cadence {
            managed_ms: 300_000,
            full_ms: 300_000,
        };
        assert!(schedule.begin_full(110_000, timing));
        schedule.completed(110_000, 111_000, timing);
        for _ in 0..100 {
            schedule.wake();
        }
        assert_eq!(schedule.next_regular_ms, 125_000);
    }

    #[tokio::test]
    async fn proactive_credentials_only_pick_expiring_refreshable_handoff_members() {
        use crosslane_core::config::UntaggedMode;
        let mut cfg = Config::default();
        assert_eq!(preparation_ms(&cfg), None);
        cfg.pool.untagged = Some(UntaggedConfig::default());
        assert_eq!(preparation_ms(&cfg), None);
        let policy = cfg.pool.untagged.as_mut().unwrap();
        policy.mode = UntaggedMode::Enforce;
        policy.rotation.prepare_minutes = 1;
        assert_eq!(preparation_ms(&cfg), Some(60_000));
        let mut accounts = (0..8)
            .map(|i| {
                serde_json::from_value::<Account>(serde_json::json!({
                    "id":format!("acc_{i:08}"), "email":format!("{i}@example.com"), "created_at":1,
                    "machine_id":"a".repeat(64),
                    "credentials":{"auth_method":"idc", "region":"us-east-1",
                        "expires_at":crate::meter::now_secs() + i,
                        "access_token":"synthetic", "refresh_token":"refresh",
                        "client_id":"id", "client_secret":"test"}
                }))
                .unwrap()
            })
            .collect::<Vec<_>>();
        accounts[1].credentials.auth_method = AuthMethod::ApiKey;
        accounts[2].credentials.refresh_token = None;
        accounts[3].tags.push("outside".into());
        accounts[4].enabled = false;
        accounts[5].credentials.expires_at = i64::MAX;
        let booked = accounts[1..]
            .iter()
            .map(|a| a.id.clone())
            .collect::<HashSet<_>>();
        let first = accounts[6].id.clone();
        let second = accounts[7].id.clone();
        let pool = AccountPool::new(accounts, cfg.pool.clone());
        assert!(pool.prebooked_ids().is_empty());
        let mut credentials = HandoffCredentials::default();
        assert_eq!(
            credentials.candidate(&cfg, &pool, booked.clone(), 0).await,
            Some(first.clone())
        );
        credentials.next.insert(first, 60_000);
        assert_eq!(
            credentials.candidate(&cfg, &pool, booked.clone(), 1).await,
            Some(second.clone())
        );
        pool.get(&second)
            .await
            .unwrap()
            .set_health(AccountHealth::Refreshing);
        assert_eq!(credentials.candidate(&cfg, &pool, booked, 1).await, None);
    }

    #[test]
    fn prebooked_member_rechecks_at_entry_without_repeated_scans() {
        let mut schedule = RefreshSchedule::default();
        let ids = HashSet::from(["successor".to_owned()]);
        schedule.observe_bookings(ids.clone(), 100_000);
        assert!(schedule.handoff_due("successor", Some(90_000)));
        assert!(!schedule.handoff_due("another", Some(50_000)));
        schedule.observe_bookings(ids.clone(), 140_000);
        assert!(!schedule.handoff_due("successor", Some(101_000)));
        schedule.observe_bookings(HashSet::new(), 141_000);
        assert!(!schedule.handoff_due("successor", None));
        schedule.observe_bookings(ids, 142_000);
        assert!(!schedule.handoff_due("successor", Some(141_000)));
    }

    #[test]
    fn recheck_respects_full_gap_and_backs_off_unusable_scans() {
        let mut check = Recheck::default();
        assert!(check.due(None, 5000, 0));
        assert!(!check.due(None, 5000, 14_999));
        assert!(check.due(None, 5000, 15_000));
        assert!(!check.due(None, 5000, 44_999));
        assert!(!check.due(Some(46_000), 5000, 50_999));
        assert!(check.due(Some(46_000), 5000, 51_000));
        assert!(!check.due(None, 5000, 51_001));
    }

    #[test]
    fn a_newer_scan_does_not_postpone_an_outstanding_recheck() {
        let mut check = Recheck::default();
        assert!(!check.due(Some(100), 5_000, 1_100));
        assert!(!check.due(Some(100), 5_000, 5_099));
        assert!(check.due(Some(5_100), 5_000, 6_100));
        assert!(!check.due(Some(5_100), 5_000, 6_101));
    }

    #[test]
    fn overlapping_scopes_keep_a_complete_regular_round_after_a_scoped_scan() {
        let timing = Cadence {
            managed_ms: 5_000,
            full_ms: 300_000,
        };
        let mut schedule = RefreshSchedule::default();
        assert!(schedule.begin_full(0, timing));
        schedule.completed(0, 1_900, timing);
        schedule.completed_scope(4_900, timing);
        assert_eq!(schedule.next_regular_ms, 5_900);
        schedule.completed_scope(5_800, timing);
        assert_eq!(schedule.next_regular_ms, 5_900);
        schedule.completed(295_000, 297_000, timing);
        schedule.completed_scope(299_800, timing);
        assert_eq!(schedule.next_regular_ms, 300_000);
    }

    fn catalog_members(count: usize) -> Vec<Account> {
        (1..=count)
            .map(|i| {
                serde_json::from_value::<Account>(serde_json::json!({
                    "id":format!("acc_{i:08}"), "email":format!("{i}@example.com"), "created_at":1,
                    "machine_id":"a".repeat(64), "credit_exhausted":i == 2,
                    "credentials":{"auth_method":"idc", "region":"us-east-1", "expires_at":i64::MAX,
                        "access_token":"synthetic"}
                }))
                .unwrap()
            })
            .collect()
    }

    #[test]
    fn a_fresh_pending_sample_does_not_jump_ahead_of_unchecked_members() {
        let mut cfg = Config::default();
        cfg.pool.untagged = Some(UntaggedConfig::default());
        let members = catalog_members(2);
        let pool = AccountPool::new(members.clone(), cfg.pool.clone());
        let now = scheduling_time_ms();
        for account in &members {
            assert!(pool.record_catalog(
                account,
                CatalogSample::upstream(now - 1_000, now - 900, vec!["claude-opus-5".into()])
            ));
        }
        assert!(pool.record_catalog(
            &members[1],
            CatalogSample::upstream(now - 100, now, vec!["gpt-5.6-sol".into()])
        ));
        assert_eq!(pool.catalog_view(&members[0]).status, CatalogStatus::Claude);
        assert_eq!(
            pool.catalog_view(&members[1]).status,
            CatalogStatus::Pending
        );
        assert_eq!(
            priority(&cfg, &pool, &members[0], false),
            priority(&cfg, &pool, &members[1], false)
        );
    }

    fn whole_scope_config(gap: u64) -> Config {
        let mut cfg = Config::default();
        let mut policy = UntaggedConfig::default();
        policy.claude.failover.push(FailoverConfig {
            name: "scope".into(),
            enabled: true,
            absence_recheck_seconds: gap,
            when: FailoverWhen::ClaudeGroupEmpty,
            service_ids: vec!["service".into()],
            ..Default::default()
        });
        cfg.pool.untagged = Some(policy);
        cfg.proxy_service.push(ProxyServiceConfig {
            id: "service".into(),
            ..Default::default()
        });
        cfg
    }

    #[test]
    fn mixed_sweep_expedites_a_fresh_round_without_granting_failover_or_bypassing_backoff() {
        let cfg = whole_scope_config(1);
        let members = catalog_members(3);
        let accounts = members.iter().collect::<Vec<_>>();
        let pool = AccountPool::new(members.clone(), cfg.pool.clone());
        let mut schedule = RefreshSchedule::default();
        let now = scheduling_time_ms();
        let record = |account: &Account, at, model: &str| {
            assert!(
                pool.record_catalog(account, CatalogSample::upstream(at, at, vec![model.into()]))
            );
        };
        for account in &members {
            record(account, now - 1_000, "claude-opus-5");
        }
        record(&members[1], now - 200, "gpt-5.6-sol");
        assert!(schedule
            .confirmations(&cfg, &pool, &accounts, now, |_| true)
            .is_empty());
        record(&members[2], now - 100, "gpt-5.6-sol");
        let ids = members.iter().map(identity_key).collect::<Vec<_>>();
        assert_eq!(
            pool.catalog_proof(&ids, &FailoverConfig::default()).status,
            ProofStatus::Present
        );
        assert!(schedule
            .confirmations(&cfg, &pool, &accounts, now, |a| a.id != members[1].id)
            .is_empty());
        assert_eq!(
            schedule
                .confirmations(&cfg, &pool, &accounts, now, |_| true)
                .len(),
            3
        );
        assert!(schedule
            .confirmations(&cfg, &pool, &accounts, now + 1, |_| true)
            .is_empty());
    }

    #[test]
    fn whole_scope_confirmation_includes_exhausted_accounts_and_new_policy_boundaries() {
        let cfg = whole_scope_config(5);
        let members = catalog_members(2);
        let pool = AccountPool::new(members.clone(), cfg.pool.clone());
        let accounts = members.iter().collect::<Vec<_>>();
        let start = scheduling_time_ms() - 20_000;
        let mut schedule = RefreshSchedule::default();
        let record = |index, at| {
            assert!(pool.record_catalog(
                accounts[index],
                CatalogSample::upstream(at, at, vec!["gpt-5.6-sol".into()])
            ))
        };
        record(0, start);
        assert!(schedule
            .confirmations(&cfg, &pool, &accounts, start + 5_000, |_| true)
            .is_empty());
        record(1, start);
        assert!(schedule
            .confirmations(&cfg, &pool, &accounts, start + 4_999, |_| true)
            .is_empty());
        assert!(schedule
            .confirmations(&cfg, &pool, &accounts, start + 5_000, |account| account.id
                != accounts[1].id)
            .is_empty());
        assert_eq!(
            schedule
                .confirmations(&cfg, &pool, &accounts, start + 5_000, |_| true)
                .len(),
            2
        );
        for index in 0..2 {
            record(index, start + 5_010);
        }
        assert!(schedule
            .confirmations(&cfg, &pool, &accounts, start + 11_000, |_| true)
            .is_empty());
        // The prior first round predates the latest authorization.
        schedule.policy_since_ms = start + 5_000;
        assert_eq!(
            schedule
                .confirmations(&cfg, &pool, &accounts, start + 11_000, |_| true)
                .len(),
            2
        );
        for index in 0..2 {
            record(index, start + 11_010);
        }
        assert!(schedule
            .confirmations(&cfg, &pool, &accounts, start + 17_000, |_| true)
            .is_empty());
    }
}
