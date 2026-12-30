//! Comparable, bounded quality samples. Native GPT requests contribute
//! evidence but never consume the shared Claude-transfer budget.
use super::{ms, names, Attempt, Authority, Outcome, TransferInput};
use crosslane_core::config::{FailoverConfig, FailoverQualityConfig};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, OnceLock};

pub(super) const MAX_CLASSES: usize = 256;
const MAX_TOTAL_SAMPLES: usize = 65_536;
// Retain a full five-minute window at 100 requests/s in a single class.
// The maximum configured *minimum* sample count is not a retention limit.
const MAX_BUCKET_SAMPLES: usize = 32_768;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Quality {
    buckets: BTreeMap<String, Bucket>,
    #[serde(skip)]
    projected_full: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Bucket {
    // Administrative previews, queue fairness and asynchronous checkpoints
    // may copy a controller. Keep those snapshots cheap under the pool lock.
    #[serde(with = "shared")]
    samples: Arc<VecDeque<Sample>>,
    #[serde(skip)]
    cache: Arc<OnceLock<Cache>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    evicted_ms: Option<u64>,
}

mod shared {
    use super::{Arc, Deserialize, Sample, Serialize, VecDeque};

    // Thousands of these records share the same field names. Keep the
    // checkpoint compact while accepting the previous named object format.
    #[derive(Serialize, Deserialize)]
    struct Row(u64, u64, u64, bool, Option<u64>, u64, u64, bool, bool);

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Saved {
        Rows(VecDeque<Row>),
        Named(VecDeque<Sample>),
    }

    pub fn serialize<S: serde::Serializer>(
        samples: &VecDeque<Sample>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(samples.iter().map(|s| {
            Row(
                s.root,
                s.at,
                s.started,
                s.transferred,
                s.first,
                s.duration,
                s.idle,
                s.good,
                s.cancelled,
            )
        }))
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        de: D,
    ) -> Result<Arc<VecDeque<Sample>>, D::Error> {
        Ok(Arc::new(match Saved::deserialize(de)? {
            Saved::Named(samples) => samples,
            Saved::Rows(rows) => rows
                .into_iter()
                .map(
                    |Row(
                        root,
                        at,
                        started,
                        transferred,
                        first,
                        duration,
                        idle,
                        good,
                        cancelled,
                    )| {
                        Sample {
                            root,
                            at,
                            started,
                            transferred,
                            first,
                            duration,
                            idle,
                            good,
                            cancelled,
                        }
                    },
                )
                .collect(),
        }))
    }
}

#[derive(Clone, Debug)]
struct Cache {
    at: u64,
    first_start: u64,
    until: u64,
    window: u64,
    since: u64,
    stats: Stats,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Sample {
    root: u64,
    at: u64,
    started: u64,
    transferred: bool,
    first: Option<u64>,
    duration: u64,
    idle: u64,
    good: bool,
    cancelled: bool,
}

/// Absolute instants of the first useful output and the latest useful
/// progress. Heartbeats, headers and an empty SSE record never call advance.
#[derive(Clone, Debug)]
pub(super) struct Timing {
    pub start: u64,
    pub first: Option<u64>,
    pub last: Option<u64>,
    pub max_idle: u64,
    pub last_idle_miss: Option<u64>,
}

impl Timing {
    pub fn new(start: u64) -> Self {
        Self {
            start,
            first: None,
            last: None,
            max_idle: 0,
            last_idle_miss: None,
        }
    }

    pub fn advance(&mut self, now: u64, idle_limit: Option<u64>) {
        if now < self.last.unwrap_or(self.start) {
            return;
        }
        if let Some(last) = self.last {
            let elapsed = now.saturating_sub(last);
            self.max_idle = self.max_idle.max(elapsed);
            if idle_limit.is_some_and(|limit| elapsed > limit) {
                self.last_idle_miss = Some(now);
            }
        }
        self.first.get_or_insert(now);
        self.last = Some(now);
    }

    pub fn idle(&self, now: u64) -> u64 {
        self.last
            .map_or(0, |last| self.max_idle.max(now.saturating_sub(last)))
    }

    pub fn met(&self, streaming: bool, now: u64, limits: &FailoverQualityConfig) -> bool {
        now.saturating_sub(self.start) <= limits.max_duration_ms
            && (!streaming
                || (self
                    .first
                    .is_some_and(|t| t.saturating_sub(self.start) <= limits.max_ttft_ms)
                    && self.idle(now) <= limits.max_idle_ms))
    }
}

#[derive(Clone, Debug, Default)]
struct Stats {
    attempts: usize,
    successes: usize,
    first: u64,
    completed: u64,
    upstream_visible: u64,
    longest_idle: u64,
    interrupted: usize,
    cancelled: usize,
    native_success: bool,
    transfer_start: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Assessment {
    pub allowed: bool,
    pub optional: bool,
    pub trial: bool,
    pub source_faster: bool,
}

impl Stats {
    fn percentile(values: &mut [u64]) -> u64 {
        if values.is_empty() {
            return u64::MAX;
        }
        let rank = (values.len() * 95).div_ceil(100) - 1;
        *values.select_nth_unstable(rank).1
    }

    fn passed(&self, streaming: bool, quality: &FailoverQualityConfig) -> bool {
        self.successes as f64 >= self.attempts as f64 * quality.min_success_rate
            && self.completed <= quality.max_duration_ms
            && (!streaming
                || (self.first <= quality.max_ttft_ms && self.longest_idle <= quality.max_idle_ms))
    }
}

impl Bucket {
    fn stats(&mut self, now: u64, window: u64, since: u64) -> &Stats {
        // A read-only preview can populate the same cache as the final
        // admission. Different key activation times are equivalent only if
        // the entire observed window started after both activations.
        if self.cache.get().is_some_and(|c| {
            c.window != window
                || now < c.at
                || now >= c.until
                || (c.since != since && c.first_start < c.since.max(since))
        }) {
            self.cache = Arc::default();
        }
        let cached = self.cache.get_or_init(|| {
            let mut stats = Stats::default();
            let mut first_start = u64::MAX;
            let mut first = Vec::new();
            let mut completed = Vec::new();
            let mut longest_idle = Vec::new();
            let mut upstream_visible = Vec::new();
            let mut until = now.saturating_add(window);
            for s in self
                .samples
                .iter()
                .rev()
                .take_while(|s| now.saturating_sub(s.at) < window)
            {
                first_start = first_start.min(s.started);
                if s.started < since {
                    continue;
                }
                until = until.min(s.at.saturating_add(window));
                stats.attempts += 1;
                if let Some(delay) = s.first {
                    first.push(delay);
                }
                if s.good {
                    if s.transferred {
                        stats.transfer_start =
                            Some(s.started.max(stats.transfer_start.unwrap_or(0)));
                    } else {
                        stats.native_success = true;
                    }
                    completed.push(s.duration);
                    longest_idle.push(s.idle);
                    // End-to-end SLOs include the old local queue. A forecast
                    // from now must instead add this request's known wait to
                    // send-to-first-content (or send-to-completion).
                    let local = s.duration.saturating_sub(s.at.saturating_sub(s.started));
                    upstream_visible.push(s.first.unwrap_or(s.duration).saturating_sub(local));
                } else if s.cancelled {
                    stats.cancelled += 1;
                } else if s.first.is_some() {
                    stats.interrupted += 1;
                }
            }
            stats.successes = completed.len();
            stats.first = Stats::percentile(&mut first);
            stats.longest_idle = Stats::percentile(&mut longest_idle);
            stats.completed = Stats::percentile(&mut completed);
            stats.upstream_visible = Stats::percentile(&mut upstream_visible);
            Cache {
                at: now,
                first_start,
                until,
                window,
                since,
                stats,
            }
        });
        &cached.stats
    }

    fn complete_window(&self, now: u64, window: u64, since: u64) -> bool {
        self.evicted_ms
            .is_none_or(|at| at < since || now.saturating_sub(at) >= window)
    }
}

fn bucket(attempt: &Attempt, model: &str) -> String {
    names(&[
        &attempt.service,
        model,
        &attempt.class,
        if attempt.streaming { "s" } else { "n" },
    ])
}

impl Quality {
    pub fn projection(&self, input: &TransferInput) -> Self {
        let buckets = [&input.attempt.model, &input.target]
            .into_iter()
            .filter_map(|model| {
                let name = bucket(&input.attempt, model);
                self.buckets.get(&name).map(|b| (name, b.clone()))
            })
            .collect();
        Self {
            buckets,
            projected_full: self.projected_full || self.buckets.len() >= MAX_CLASSES,
        }
    }

    pub fn record(
        &mut self,
        attempt: &Attempt,
        timing: &Timing,
        outcome: Outcome,
        now: u64,
        transferred: bool,
    ) {
        if attempt.class.is_empty() || outcome == Outcome::Local {
            return;
        }
        let name = bucket(attempt, &attempt.model);
        if self.buckets.len() >= MAX_CLASSES && !self.buckets.contains_key(&name) {
            return;
        }
        if self
            .buckets
            .get(&name)
            .is_none_or(|b| b.samples.len() < MAX_BUCKET_SAMPLES)
            && self
                .buckets
                .values()
                .map(|b| b.samples.len())
                .sum::<usize>()
                >= MAX_TOTAL_SAMPLES
        {
            if let Some(oldest) = self
                .buckets
                .values_mut()
                .filter(|b| !b.samples.is_empty())
                .min_by_key(|b| b.samples.front().map(|s| s.at))
            {
                oldest.evicted_ms = Arc::make_mut(&mut oldest.samples).pop_front().map(|s| s.at);
                oldest.cache = Arc::default();
            }
        }
        let b = self.buckets.entry(name).or_default();
        b.cache = Arc::default();
        let samples = Arc::make_mut(&mut b.samples);
        if attempt.retry {
            samples.retain(|s| s.root != attempt.root);
        }
        if samples.len() >= MAX_BUCKET_SAMPLES {
            b.evicted_ms = samples.pop_front().map(|s| s.at);
        }
        let at = if attempt.arrived_ms == 0 {
            timing.start
        } else {
            attempt.arrived_ms.min(timing.start)
        };
        samples.push_back(Sample {
            root: attempt.root,
            at: now,
            started: timing.start,
            transferred,
            first: timing
                .first
                .filter(|_| attempt.streaming)
                .map(|t| t.saturating_sub(at)),
            duration: now.saturating_sub(at),
            idle: timing.idle(now),
            good: outcome == Outcome::Success,
            cancelled: outcome == Outcome::Cancelled,
        });
    }

    pub fn prune(&mut self, now: u64, max_window: u64) {
        self.buckets.retain(|_, bucket| {
            let expired = bucket
                .samples
                .partition_point(|s| now.saturating_sub(s.at) >= max_window);
            if expired > 0 {
                Arc::make_mut(&mut bucket.samples).drain(..expired);
                bucket.cache = Arc::default();
            }
            if bucket
                .evicted_ms
                .is_some_and(|at| now.saturating_sub(at) >= max_window)
            {
                bucket.evicted_ms = None;
            }
            !bucket.samples.is_empty() || bucket.evicted_ms.is_some()
        });
    }

    /// The configured acceptance covers a first, bounded observation period.
    /// After that it cannot by itself replace current performance evidence.
    /// Discretionary transfers always require both comparable sample sets.
    pub fn assess(
        &mut self,
        a: &Attempt,
        rule: &FailoverConfig,
        auth: &Authority,
        now: u64,
        source_wait_ms: Option<u64>,
    ) -> Assessment {
        let Some(quality) = rule.approved_quality() else {
            return Assessment::default();
        };
        let advance = &rule.partial;
        let window = ms(advance.quality_window_seconds);
        let minimum = advance.min_quality_samples.max(1);
        let probe = auth.probe_allowed(&a.model);
        let expiry = auth.quality_deadline(window);
        let fresh = now < expiry;
        let full = self.projected_full || self.buckets.len() >= MAX_CLASSES;
        let Some(b) = self.buckets.get_mut(&bucket(a, &auth.target)) else {
            if full {
                return Assessment::default();
            }
            return Assessment {
                allowed: fresh || probe,
                trial: !fresh && probe,
                optional: false,
                source_faster: false,
            };
        };
        if !b.complete_window(now, window, auth.activated_ms) {
            return Assessment::default();
        }
        let stats = b.stats(now, window, auth.activated_ms);
        let hits = stats.attempts;
        if hits < minimum || stats.successes < minimum {
            let evidence = stats.successes > 0 && stats.passed(a.streaming, quality);
            if hits >= minimum && !stats.passed(a.streaming, quality) {
                return Assessment::default();
            }
            // Sparse, comparable native observations prove that a *single*
            // trial is reasonable, never that a whole burst is safe. Only
            // transferred calls after expiry can validate subsequent steps.
            let active = evidence && stats.transfer_start.is_some_and(|t| t >= expiry);
            let trial =
                !fresh && !active && ((evidence && stats.native_success) || (probe && hits == 0));
            return Assessment {
                allowed: fresh || active || trial,
                trial,
                optional: false,
                source_faster: false,
            };
        }
        if !stats.passed(a.streaming, quality) {
            return Assessment::default();
        }
        let successful = stats.successes;
        let first = stats.first;
        let completed = stats.completed;
        let target_latency = stats.upstream_visible;
        let interrupted = stats.interrupted;
        let cancelled = stats.cancelled;
        let baseline = self
            .buckets
            .get_mut(&bucket(a, &a.model))
            .filter(|b| b.complete_window(now, window, auth.activated_ms))
            .map(|b| b.stats(now, window, auth.activated_ms))
            .filter(|s| s.successes >= minimum && s.passed(a.streaming, quality));
        let source_faster = baseline.zip(source_wait_ms).is_some_and(|(s, wait)| {
            let primary = s.upstream_visible;
            primary.saturating_add(wait) < target_latency
        });
        let optional = baseline.is_some_and(|s| {
            (!a.streaming || first <= s.first.saturating_add(advance.max_extra_ttft_ms))
                && completed <= s.completed
                && successful * s.attempts >= s.successes * hits
                && interrupted * s.attempts <= s.interrupted * hits
                && cancelled * s.attempts <= s.cancelled * hits
        });
        Assessment {
            allowed: true,
            optional,
            trial: false,
            source_faster,
        }
    }
}
