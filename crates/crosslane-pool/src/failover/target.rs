//! One admission budget per canonical transfer destination. This never
//! imposes an account concurrency limit on native GPT requests.
use super::{ms, quality::Timing, Outcome, TransferInput};
use crosslane_core::config::{
    FailoverQualityConfig, RecoveryConfig, TransferTargetConfig, MAX_TRANSFER_SAMPLES,
};
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

const TOKEN: u64 = 1000;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Target {
    #[serde(skip)]
    last_policy: Option<TransferTargetConfig>,
    pub generation: u64,
    // Account loss invalidates grants but not contemporaneous evidence of
    // other failures. Only an actual pause/restart fences those negatives.
    pub failure_floor: u64,
    pub step: u64,
    pub retry_at_ms: Option<u64>,
    identities: BTreeSet<String>,
    blocked: BTreeMap<String, u64>,
    initialized: bool,
    shared_failure: bool,
    native_since_ms: Option<u64>,
    tokens: u64,
    // A hold owns part of the live bucket. Only a real send spends a
    // token, so a slow preparation cannot bank a second burst.
    #[serde(skip)]
    held: usize,
    last_ms: Option<u64>,
    warnings_since_ms: Option<u64>,
    window_ms: Option<u64>,
    success_in_window: bool,
    clean_windows: usize,
    backoffs: u32,
    ramp: Option<Ramp>,
    failures: VecDeque<Failure>,
    #[serde(skip)]
    judgments: Arc<VecDeque<Judgment>>,
    last_sample_ms: Option<u64>,
    pub slow_count: usize,
    pub slow_total: usize,
    consecutive_slow: usize,
    uncertain: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Ramp {
    slots: usize,
    #[serde(default)]
    verified: usize,
    #[serde(default)]
    expand_after_ms: u64,
    start_ms: u64,
    successes: BTreeSet<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Failure {
    root: u64,
    identity: String,
    at_ms: u64,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Judgment {
    root: u64,
    at_ms: u64,
    first_ms: u64,
    idle_miss_ms: Option<u64>,
    // TTFT, idle, nonstream completion, streaming completion.
    // 0 too early or not applicable, 1 on time, 2 missed the deadline.
    result: [u8; 4],
}

impl Judgment {
    pub fn measure(
        root: u64,
        now: u64,
        t: &Timing,
        streaming: bool,
        limits: &FailoverQualityConfig,
        terminal: bool,
    ) -> Self {
        fn judge(ready: bool, late: bool) -> u8 {
            if late {
                2
            } else {
                u8::from(ready)
            }
        }
        let mut result = [0; 4];
        let mut idle_miss_ms = t.last_idle_miss;
        if streaming {
            let first = t.first.unwrap_or(now).saturating_sub(t.start);
            result[0] = judge(t.first.is_some(), first > limits.max_ttft_ms);
            if let Some(first) = t.first {
                if t.last
                    .is_some_and(|at| now.saturating_sub(at) > limits.max_idle_ms)
                {
                    idle_miss_ms = Some(now);
                }
                result[1] = judge(
                    terminal || now.saturating_sub(first) >= limits.max_idle_ms,
                    idle_miss_ms.is_some(),
                );
            }
        }
        let end = 2 + usize::from(streaming);
        result[end] = judge(
            terminal,
            now.saturating_sub(t.start) > limits.max_duration_ms,
        );
        Self {
            root,
            at_ms: now,
            first_ms: t.first.unwrap_or(now),
            idle_miss_ms,
            result,
        }
    }
}

impl Target {
    pub fn can_start_trial(&self) -> bool {
        self.ramp.is_none()
            && self.retry_at_ms.is_none()
            && !self.uncertain
            && self.native_since_ms.is_none()
            && !self.shared_failure
    }

    pub fn last_limit(&self) -> usize {
        self.last_policy.as_ref().map_or(0, |cfg| self.limit(cfg))
    }

    pub fn last_tokens(&self, now: u64) -> usize {
        self.last_policy
            .as_ref()
            .map_or(0, |cfg| self.tokens(cfg, now))
    }

    pub fn stamp(&self) -> (u64, u64, Option<u64>, bool) {
        (
            self.generation,
            self.step,
            self.retry_at_ms,
            self.warnings_since_ms.is_some(),
        )
    }

    pub fn status(&self) -> &'static str {
        if self.retry_at_ms.is_some() {
            "paused"
        } else if let Some(r) = &self.ramp {
            if r.slots <= 1 && r.verified == 0 && r.successes.is_empty() {
                "trial"
            } else {
                "recovering"
            }
        } else if self.warnings_since_ms.is_some() {
            "warning"
        } else if !self.initialized {
            "unverified"
        } else {
            "healthy"
        }
    }

    pub fn successes(&self) -> usize {
        self.ramp.as_ref().map_or(0, |r| r.successes.len())
    }

    pub fn failures(&self) -> usize {
        self.failures.len()
    }

    pub fn healthy(&self) -> bool {
        self.status() == "healthy"
    }

    pub fn limit(&self, cfg: &TransferTargetConfig) -> usize {
        if !self.initialized
            || self.shared_failure
            || self.identities.is_empty()
            || self.retry_at_ms.is_some()
            || self.uncertain
        {
            return 0;
        }
        self.ramp
            .as_ref()
            .map_or(cfg.max_inflight, |r| cfg.max_inflight.min(r.slots))
    }

    pub fn usable(&self, id: &str, now: u64) -> bool {
        self.identities.contains(id) && !self.in_backoff(id, now)
    }

    pub fn in_backoff(&self, id: &str, now: u64) -> bool {
        self.blocked.get(id).is_some_and(|at| *at > now)
    }

    // Settle elapsed time with the policy that was in force. Raising the
    // rate or burst only applies to future accrual. A lower cap is immediate.
    fn accrued(&self, cfg: &TransferTargetConfig, now: u64) -> u64 {
        let previous = self.last_policy.as_ref().unwrap_or(cfg);
        let elapsed = self.last_ms.map_or(0, |prev| now.saturating_sub(prev));
        let refill = elapsed.saturating_mul(previous.starts_per_second as u64);
        let cap = previous.start_burst.min(cfg.start_burst);
        self.tokens
            .saturating_add(refill)
            .min((cap as u64).saturating_mul(TOKEN))
    }

    pub fn tokens(&self, cfg: &TransferTargetConfig, now: u64) -> usize {
        if self.retry_at_ms.is_some() {
            return 0;
        }
        ((self.accrued(cfg, now) / TOKEN) as usize).saturating_sub(self.held)
    }

    pub fn next_token_ms(&self, cfg: &TransferTargetConfig, now: u64) -> Option<u64> {
        if !self.initialized
            || self.retry_at_ms.is_some()
            || cfg.starts_per_second == 0
            || self.held >= cfg.start_burst
        {
            return None;
        }
        let wait = TOKEN
            .saturating_mul(self.held.saturating_add(1) as u64)
            .saturating_sub(self.tokens)
            .div_ceil(cfg.starts_per_second as u64);
        self.last_ms
            .map(|t| t.saturating_add(wait))
            .filter(|t| *t > now)
    }

    pub fn reserve(&mut self) {
        self.held += 1;
    }

    pub fn refund(&mut self, generation: u64) {
        if generation == self.generation {
            self.held = self.held.saturating_sub(1);
        }
    }

    /// Called after final revalidation under the pool lock. A lower burst
    /// setting may have taken effect since this hold was granted.
    pub fn commit_token(&mut self) -> bool {
        if self.held == 0 || self.tokens < TOKEN {
            return false;
        }
        self.held -= 1;
        self.tokens -= TOKEN;
        true
    }

    pub fn restart(&mut self, now: u64, unsafe_clock: bool) {
        self.generation = self.generation.saturating_add(1);
        self.failure_floor = self.generation;
        self.tokens = 0;
        self.held = 0;
        self.last_ms = Some(now);
        self.judgments = Arc::default();
        self.window_ms = None;
        self.clean_windows = 0;
        self.success_in_window = false;
        if let Some(ramp) = &mut self.ramp {
            ramp.successes.clear();
            ramp.start_ms = now;
            ramp.slots = 1;
            ramp.verified = 0;
        }
        if unsafe_clock {
            self.retry_at_ms = Some(now.max(self.retry_at_ms.unwrap_or(0)));
        }
    }

    pub fn observe(
        &mut self,
        input: &TransferInput,
        cfg: &TransferTargetConfig,
        recovery: &RecoveryConfig,
        now: u64,
    ) {
        let available: BTreeSet<_> = input.available_identities.iter().cloned().collect();
        if !available.is_empty() && !self.initialized {
            self.initialized = true;
            self.tokens = (cfg.start_burst as u64).saturating_mul(TOKEN);
            self.last_ms = Some(now);
        }
        let shrunk = !self.identities.is_subset(&available);
        if (input.shared_failure && !self.shared_failure) || (shrunk && available.is_empty()) {
            self.pause(now, recovery, 0);
        } else if shrunk && self.retry_at_ms.is_none() {
            // No evidence that a smaller set has ever carried the sum of
            // its members' historical peaks. Re-prove the common envelope.
            self.refill(cfg, now);
            self.trial(now);
        }
        self.shared_failure = input.shared_failure;
        self.identities = available;
        if input.native_waiting {
            self.warn(now);
            let since = *self.native_since_ms.get_or_insert(now);
            if now.saturating_sub(since) >= ms(cfg.slow_windows as u64)
                && self.retry_at_ms.is_none()
            {
                self.pause(now, recovery, 0);
            }
        } else {
            self.native_since_ms = None;
        }
        self.advance(cfg, recovery, now);
    }

    fn warn(&mut self, now: u64) {
        self.warnings_since_ms.get_or_insert(now);
        self.window_ms = Some(now);
        self.clean_windows = 0;
        self.success_in_window = false;
    }

    fn pause(&mut self, now: u64, recovery: &RecoveryConfig, retry_after_ms: u64) {
        let until = now.saturating_add(retry_after_ms);
        if let Some(old) = self.retry_at_ms {
            self.retry_at_ms = Some(old.max(until));
            return;
        }
        self.warn(now);
        self.generation = self.generation.saturating_add(1);
        self.failure_floor = self.generation;
        let delay = ms(recovery.backoff_initial_seconds)
            .saturating_mul(1u64 << self.backoffs.min(32))
            .min(ms(recovery.backoff_max_seconds));
        self.backoffs = self.backoffs.saturating_add(1);
        let jitter = rand::thread_rng().gen_range(0..=(delay / 10).min(1000));
        self.retry_at_ms = Some(now.saturating_add(delay).max(until).saturating_add(jitter));
        self.tokens = 0;
        self.held = 0;
        self.last_ms = Some(now);
        self.ramp = None;
        self.consecutive_slow = 0;
        self.uncertain = false;
    }

    /// Start one new, globally shared trial. An old unspent reservation
    /// belongs to the previous generation and may not refund this one.
    pub fn trial(&mut self, now: u64) {
        self.warn(now);
        self.generation = self.generation.saturating_add(1);
        self.step = self.step.saturating_add(1);
        self.held = 0;
        if self.retry_at_ms.take().is_some() {
            self.tokens = TOKEN;
            self.failures.clear();
            self.failure_floor = self.generation;
            self.judgments = Arc::default();
            self.uncertain = false;
            self.consecutive_slow = 0;
            self.slow_count = 0;
            self.slow_total = 0;
            self.last_sample_ms = None;
        } else {
            // A scope change, identity dropout or an expired quality sample
            // cannot mint a start token under a depleted shared budget.
            self.tokens = self.tokens.min(TOKEN);
        }
        self.last_ms = Some(now);
        self.ramp = Some(Ramp {
            slots: 1,
            start_ms: now,
            ..Ramp::default()
        });
    }

    fn refill(&mut self, cfg: &TransferTargetConfig, now: u64) {
        self.tokens = self.accrued(cfg, now);
        self.last_ms = Some(now);
    }

    /// No accumulated catch-up steps, either in a long idle interval or over
    /// a process restart. Stale generations cannot promote a new step.
    pub fn advance(&mut self, cfg: &TransferTargetConfig, r: &RecoveryConfig, now: u64) {
        if self.retry_at_ms.is_none() {
            self.refill(cfg, now);
        }
        if self.last_policy.as_ref() != Some(cfg) {
            self.last_policy = Some(cfg.clone());
        }
        self.blocked.retain(|_, until| *until > now);
        if let Some(until) = self.retry_at_ms {
            if now >= until
                && !self.shared_failure
                && self.native_since_ms.is_none()
                && self.identities.iter().any(|id| self.usable(id, now))
            {
                self.trial(now);
            }
            return;
        }
        // A newly reduced ceiling may make the old success requirement
        // impossible. Revalidate at the new size without using old receipts.
        if let Some(state) = self.ramp.as_mut().filter(|s| s.slots > cfg.max_inflight) {
            state.slots = cfg.max_inflight;
            state.verified = state.verified.min(state.slots);
            state.start_ms = now;
            state.successes.clear();
            self.step = self.step.saturating_add(1);
        }
        let window = ms(cfg.fast_window_seconds);
        while self
            .failures
            .front()
            .is_some_and(|f| now.saturating_sub(f.at_ms) >= window)
        {
            self.failures.pop_front();
        }
        if self.uncertain || self.native_since_ms.is_some() || self.shared_failure {
            return;
        }
        if let Some(state) = &mut self.ramp {
            let required = r
                .min_success_per_step
                .max((state.slots as f64 * r.step_success_ratio).ceil() as usize)
                .max(1);
            if state.successes.len() >= required
                && now >= state.expand_after_ms
                && now.saturating_sub(state.start_ms) >= ms(r.min_step_seconds)
            {
                self.step = self.step.saturating_add(1);
                if state.slots >= cfg.max_inflight {
                    self.ramp = None;
                } else {
                    state.verified = state.slots;
                    state.slots = state
                        .slots
                        .saturating_add(state.slots.min(r.max_step))
                        .min(cfg.max_inflight);
                    state.start_ms = now;
                    state.expand_after_ms = 0;
                    state.successes.clear();
                }
            }
        }
        if let Some(start) = self.window_ms {
            let delta = now.saturating_sub(start);
            if delta >= window {
                if self.success_in_window && delta < window.saturating_mul(2) {
                    self.clean_windows = self.clean_windows.saturating_add(1);
                } else {
                    self.clean_windows = 0;
                }
                self.window_ms = Some(now);
                self.success_in_window = false;
                if self.clean_windows >= cfg.healthy_windows {
                    self.warnings_since_ms = None;
                    if (self.clean_windows as u64).saturating_mul(window)
                        >= ms(r.recovery_reset_seconds)
                    {
                        self.backoffs = 0;
                        self.window_ms = None;
                    }
                }
            }
        }
    }

    pub fn record_judgment(&mut self, entry: Judgment) {
        let judgments = Arc::make_mut(&mut self.judgments);
        if judgments.len() >= MAX_TRANSFER_SAMPLES {
            judgments.pop_front();
        }
        judgments.push_back(entry);
    }

    pub fn next_sample_ms(&self) -> Option<u64> {
        if self.retry_at_ms.is_some() {
            return None;
        }
        self.last_sample_ms.map(|at| at.saturating_add(1000))
    }

    /// At most one reading per second. A still-hanging request can be seen on
    /// consecutive checks but is not counted twice in a single denominator.
    pub fn sample(
        &mut self,
        now: u64,
        cfg: &TransferTargetConfig,
        r: &RecoveryConfig,
        in_flight: impl Iterator<Item = Judgment>,
    ) {
        if self.retry_at_ms.is_some() || self.next_sample_ms().is_some_and(|due| now < due) {
            return;
        }
        let window = ms(cfg.fast_window_seconds);
        while self
            .judgments
            .front()
            .is_some_and(|j| now.saturating_sub(j.at_ms) >= window)
        {
            Arc::make_mut(&mut self.judgments).pop_front();
        }
        let mut by_root = BTreeMap::<u64, [u8; 4]>::new();
        let mut pending_slow = [false; 4];
        for (mut sample, pending) in self
            .judgments
            .iter()
            .cloned()
            .map(|j| (j, false))
            .chain(in_flight.map(|j| (j, true)))
        {
            // A long healthy stream may have produced its first output well
            // before this window. It must not dilute a new first-byte stall.
            if now.saturating_sub(sample.first_ms) >= window {
                sample.result[0] = 0;
            }
            if sample
                .idle_miss_ms
                .is_some_and(|t| now.saturating_sub(t) >= window)
            {
                sample.result[1] = 1;
            }
            let row = by_root.entry(sample.root).or_default();
            for ((v, current), unresolved) in
                row.iter_mut().zip(sample.result).zip(&mut pending_slow)
            {
                *v = (*v).max(current);
                *unresolved |= pending && current == 2;
            }
        }
        let mut any = false;
        let mut trip = false;
        self.slow_count = 0;
        self.slow_total = 0;
        self.uncertain = false;
        for (index, unresolved) in pending_slow.into_iter().enumerate() {
            let (late, total) = by_root.values().fold((0, 0), |(slow, n), row| {
                (
                    slow + usize::from(row[index] == 2),
                    n + usize::from(row[index] > 0),
                )
            });
            if late > self.slow_count
                || (late == self.slow_count
                    && total > 0
                    && (self.slow_total == 0 || total < self.slow_total))
            {
                self.slow_count = late;
                self.slow_total = total;
            }
            any |= late > 0;
            // One unresolved low-volume phase cannot borrow healthy evidence
            // from a different stage of an unrelated stream.
            self.uncertain |= unresolved && (total <= cfg.slow_count || self.ramp.is_some());
            trip |= total != 0
                && late >= cfg.slow_count
                && (late as f64 / total as f64) >= cfg.slow_fraction;
        }
        if any {
            self.warn(now);
        }
        if trip {
            self.consecutive_slow = if self
                .last_sample_ms
                .is_some_and(|prev| now.saturating_sub(prev) < 2000)
            {
                self.consecutive_slow.saturating_add(1)
            } else {
                1
            };
            if self.consecutive_slow >= cfg.slow_windows {
                self.pause(now, r, 0);
            }
        } else {
            self.consecutive_slow = 0;
        }
        self.last_sample_ms = Some(now);
    }

    fn block_identity(&mut self, identity: &str, until: u64) {
        let existing = self.blocked.entry(identity.into()).or_default();
        *existing = (*existing).max(until);
    }

    pub fn terminal(
        &mut self,
        cfg: Option<&TransferTargetConfig>,
        recovery: &RecoveryConfig,
        result: Completion<'_>,
    ) {
        let Completion {
            now,
            generation,
            step,
            root,
            identity,
            outcome,
            transferred,
            within_slo,
        } = result;
        let current = generation == self.generation;
        let Some(cfg) =
            cfg.filter(|_| self.retry_at_ms.is_none() && generation >= self.failure_floor)
        else {
            // A sibling POST can return a longer Retry-After during a
            // pause, after a trial starts or while the target is disabled.
            // Preserve its scope without counting stale votes.
            match outcome {
                Outcome::Capacity { retry_after_ms } if retry_after_ms > 0 => {
                    self.block_identity(identity, now.saturating_add(retry_after_ms));
                }
                Outcome::Shared { retry_after_ms } if retry_after_ms > 0 => {
                    self.pause(now, recovery, retry_after_ms);
                }
                _ => {}
            }
            return;
        };
        if let Outcome::Shared { retry_after_ms } = outcome {
            self.pause(now, recovery, retry_after_ms);
            return;
        }
        if let Outcome::Capacity { retry_after_ms } = outcome {
            self.warn(now);
            if self.failures.len() >= MAX_TRANSFER_SAMPLES {
                self.failures.pop_front();
            }
            let edge = ms(cfg.fast_window_seconds);
            self.failures.retain(|f| now.saturating_sub(f.at_ms) < edge);
            if !self.failures.iter().any(|f| f.root == root) {
                self.failures.push_back(Failure {
                    root,
                    identity: identity.into(),
                    at_ms: now,
                });
            }
            let until = now.saturating_add(retry_after_ms);
            let lost_identity = until > now && self.usable(identity, now);
            self.block_identity(identity, until);
            if (self.failures.len() >= cfg.fast_failure_count
                && self
                    .failures
                    .iter()
                    .map(|f| &f.identity)
                    .collect::<BTreeSet<_>>()
                    .len()
                    >= cfg.fast_failure_identities)
                || (!self.identities.is_empty()
                    && self
                        .identities
                        .iter()
                        .all(|id| id == identity || !self.usable(id, now)))
            {
                // Capacity is identity-scoped. Its Retry-After remains in
                // blocked even when several accounts trip the shared gate.
                // Only a Shared outcome supplies a target-wide Retry-After.
                self.pause(now, recovery, 0);
                return;
            }
            // A transfer-only backoff need not change the physical roster.
            // Re-prove the survivors' shared capacity immediately. A failed
            // current trial still goes through the normal pause path below.
            if lost_identity && !(current && transferred && self.ramp.is_some()) {
                self.refill(cfg, now);
                self.trial(now);
                return;
            }
        }
        if !current {
            return;
        }
        if matches!(outcome, Outcome::Local | Outcome::Cancelled) {
            // An inconclusive trial cannot be repeated immediately. During
            // expansion, preserve the last proven limit and defer only the
            // next increase. A late cancellation says nothing about a new step.
            if let Some(ramp) = self
                .ramp
                .as_mut()
                .filter(|_| transferred && step == self.step)
            {
                if ramp.verified == 0 && ramp.successes.is_empty() {
                    self.pause(now, recovery, 0);
                } else if ramp.verified > 0 && ramp.slots > ramp.verified {
                    ramp.slots = ramp.verified;
                    ramp.expand_after_ms = now.saturating_add(ms(recovery.backoff_initial_seconds));
                    ramp.start_ms = now;
                    ramp.successes.clear();
                    self.step = self.step.saturating_add(1);
                }
            }
            return;
        }
        if outcome == Outcome::Success && within_slo {
            self.success_in_window = true;
            if let Some(ramp) = &mut self.ramp {
                if transferred
                    && step == self.step
                    && ramp.successes.len() < cfg.max_inflight.max(recovery.min_success_per_step)
                {
                    ramp.successes.insert(root);
                }
            }
        } else if transferred && self.ramp.is_some() {
            self.pause(now, recovery, 0);
        }
    }
}

pub(super) struct Completion<'a> {
    pub now: u64,
    pub generation: u64,
    pub step: u64,
    pub root: u64,
    pub identity: &'a str,
    pub outcome: Outcome,
    pub transferred: bool,
    pub within_slo: bool,
}
