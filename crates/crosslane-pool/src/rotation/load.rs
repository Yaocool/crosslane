//! Time-weighted accounting. A half-hour stream contributes thirty minutes,
//! not one sample. Reservations never count as upstream work.
use super::*;

// Memory bounds matter even if a caller uses extremely long monitoring
// windows. Losing the beginning of a window makes its result unknown.
const MAX_EVENTS: usize = 16_384;
// Only the instance-wide duration window needs to retain five minutes
// of completions at 100/s. Keep the per-identity buffers unchanged.
const MAX_DURATIONS: usize = 32_768;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Sample {
    at: u64,
    value: usize,
    // For identity samples this is T at the time. In the aggregate window
    // it is one. Zero denotes a gap; never interpret a gap as idle time.
    target: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Series {
    values: VecDeque<Sample>,
}

impl Series {
    fn record(&mut self, at: u64, value: usize, target: usize) {
        if self.values.back().is_some_and(|p| p.at == at) {
            self.values.pop_back();
        }
        if self
            .values
            .back()
            .is_some_and(|p| p.value == value && p.target == target)
        {
            return;
        }
        self.values.push_back(Sample { at, value, target });
        if self.values.len() > MAX_EVENTS {
            self.values.pop_front();
        }
    }

    fn trim(&mut self, start: u64) {
        while self.values.get(1).is_some_and(|p| p.at <= start) {
            self.values.pop_front();
        }
    }

    /// Most recent first, clipping each segment at the requested window.
    fn segments(&self, now: u64, window: u64) -> impl Iterator<Item = (Sample, u64)> + '_ {
        let cutoff = now.saturating_sub(window);
        self.values.iter().rev().scan(now, move |end, &p| {
            if *end <= cutoff {
                return None;
            }
            let len = end.saturating_sub(p.at.max(cutoff));
            *end = p.at;
            Some((p, len))
        })
    }

    fn p95(&self, now: u64, window: u64) -> Option<usize> {
        let mut histogram = BTreeMap::<usize, u64>::new();
        let mut duration = 0u64;
        for (point, ms) in self.segments(now, window) {
            if point.target == 0 && ms > 0 {
                return None;
            }
            *histogram.entry(point.value).or_default() += ms;
            duration += ms;
        }
        if window == 0 || duration < window {
            return None;
        }
        let mut rank = window - window / 20;
        for (value, span) in histogram {
            if span >= rank {
                return Some(value);
            }
            rank -= span;
        }
        None
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Load {
    // A process gap breaks every continuous segment. Persist the last
    // protection decision and error, never millions of expired raw events.
    #[serde(skip)]
    series: Series,
    #[serde(skip)]
    starts: VecDeque<u64>,
    last_error: Option<u64>,
    quiet_since: Option<u64>,
    pub hot: bool,
    pub watch: bool,
    pub mean: Option<f64>,
    pub full: Option<f64>,
    pub excess_ms: u64,
    pub full_ms: u64,
    pub over_ms: u64,
    pub next: u64,
}

impl Load {
    pub fn started(&mut self, now: u64) {
        self.starts.push_back(now);
        if self.starts.len() > MAX_EVENTS {
            self.starts.pop_front();
        }
    }

    pub fn recent_starts(&self) -> usize {
        self.starts.len()
    }

    pub fn failed(&mut self, now: u64) {
        self.last_error = Some(now);
        self.quiet_since = None;
    }

    pub fn gap(&mut self, now: u64) {
        self.series.record(now, 0, 0);
        self.quiet_since = None;
        self.mean = None;
        self.full = None;
        self.full_ms = 0;
        self.over_ms = 0;
        self.next = 0;
    }

    pub fn record(&mut self, now: u64, sent: usize, p: &Policy) {
        self.series.record(now, sent, p.target);
    }

    pub fn guarded(&self, p: &Policy) -> bool {
        p.load.mode == SustainedLoadMode::Soft && (self.hot || self.watch)
    }

    /// Ordinary capacity is independent of this status. A hot identity
    /// remains eligible whenever it has a legitimate ordinary opening.
    pub fn evaluate(&mut self, now: u64, p: &Policy) -> bool {
        let config = &p.load;
        let short = seconds(config.short_seconds);
        let long = seconds(config.long_seconds);
        let recover = seconds(config.recover_seconds);
        let watch = seconds(config.watch_continuous_seconds);
        let hot = seconds(config.hot_continuous_seconds);
        let over = seconds(config.over_target_seconds);
        let window = long
            .max(short)
            .max(recover)
            .max(p.pressure_ms)
            .max(hot)
            .max(watch)
            .max(over);
        self.series.trim(now.saturating_sub(window));
        while self
            .starts
            .front()
            .is_some_and(|&at| now.saturating_sub(at) >= MINUTE)
        {
            self.starts.pop_front();
        }

        let mut mean = 0.0;
        let mut total = 0;
        let mut full = 0;
        let mut busy = 0;
        let mut excess = 0u64;
        let mut full_ms = 0;
        let mut over_ms = 0;
        let mut still_full = true;
        let mut still_over = true;
        let mut idle_ms = 0;
        let mut still_idle = true;
        // A point at 'now' can have zero elapsed time. It must not split an
        // existing continuous interval if a release and reacquire coincide.
        for (v, ms) in self.series.segments(now, window) {
            if ms == 0 {
                continue;
            }
            if v.target == 0 {
                break;
            }
            let span = |size: u64| ms.min(size.saturating_sub(total));
            mean += v.value as f64 / v.target as f64 * span(short) as f64;
            if v.value >= v.target {
                full += span(long);
                still_idle = false;
                if still_full {
                    full_ms += ms;
                }
            } else {
                if still_idle {
                    idle_ms += ms;
                }
                still_full = false;
            }
            if v.value > v.target {
                excess = excess.saturating_add(
                    ((v.value - v.target) as u64).saturating_mul(span(p.pressure_ms)),
                );
                if still_over {
                    over_ms += ms;
                }
            } else {
                still_over = false;
            }
            busy += span(long);
            total += ms;
        }
        self.mean = (total >= short && short > 0).then(|| mean / short as f64);
        self.full = (busy >= long && long > 0).then(|| full as f64 / long as f64);
        self.full_ms = full_ms;
        self.over_ms = over_ms;
        self.excess_ms = excess;
        let was = (self.watch, self.hot);
        let last_ok = self
            .last_error
            .is_none_or(|t| now.saturating_sub(t) >= recover);
        let current = self.series.values.back();
        if config.mode == SustainedLoadMode::Off {
            self.watch = false;
            self.hot = false;
            self.quiet_since = None;
        } else if current.is_some_and(|s| s.target > 0) {
            let quiet = self.mean.is_some_and(|m| m <= config.recover_mean_ratio)
                && self.full.is_some_and(|r| r <= config.recover_full_ratio)
                && over_ms == 0;
            if quiet {
                self.quiet_since.get_or_insert(now);
            } else {
                self.quiet_since = None;
            }
            let recovered = idle_ms >= recover
                || self
                    .quiet_since
                    .is_some_and(|t| now.saturating_sub(t) >= recover);
            if recovered && last_ok {
                self.hot = false;
                self.watch = false;
            } else if full_ms >= hot
                || over_ms >= over
                || self.full.is_some_and(|r| r >= config.hot_full_ratio)
            {
                self.hot = true;
                self.quiet_since = None;
            } else if full_ms >= watch || self.mean.is_some_and(|m| m >= config.watch_mean_ratio) {
                self.watch = true;
                self.quiet_since = None;
            }
        }
        let mut next = p.adaptive.sample_interval_ms.max(1);
        if let Some(v) = current.filter(|v| v.target > 0 && v.value >= v.target) {
            for d in [watch, hot] {
                if d > full_ms {
                    next = next.min(d - full_ms);
                }
            }
            if v.value > v.target && over > over_ms {
                next = next.min(over - over_ms);
            }
        }
        self.next = now.saturating_add(next);
        was != (self.watch, self.hot)
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct Peak {
    at: u64,
    count: usize,
}

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Traffic {
    pub attempts_5s: usize,
    pub attempts_60s: usize,
    pub roots_5s: usize,
    pub roots_60s: usize,
    pub truncated: bool,
}

impl Traffic {
    /// A rising start rate is a reason to review replacements sooner. It
    /// never changes a permit, seat target, or concurrency limit by itself.
    pub fn accelerating(self) -> bool {
        !self.truncated && self.roots_5s > 1 && self.roots_5s * 12 > self.roots_60s
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(super) struct DemandWindow {
    #[serde(skip)]
    sent: Series,
    #[serde(skip)]
    pressure: Series,
    #[serde(skip)]
    peaks: VecDeque<Peak>,
    #[serde(skip)]
    starts: VecDeque<(u64, u64)>,
    #[serde(skip)]
    durations: VecDeque<(u64, u64)>,
    last_refusal: Option<u64>,
    pub next: u64,
    pub slow: Option<usize>,
    pub fast: usize,
    pub measured: usize,
    pub peak_100ms: usize,
    pub peak_500ms: usize,
    #[serde(skip)]
    pub traffic: Traffic,
    #[serde(skip)]
    last_evicted: Option<u64>,
    #[serde(skip)]
    last_duration_evicted: Option<u64>,
    // The raw samples are process-local, so the cached summary is too.
    #[serde(skip)]
    pub occupancy_truncated: bool,
    #[serde(skip)]
    pub occupancy_samples: usize,
    #[serde(skip)]
    pub occupancy_mean_ms: Option<u64>,
    #[serde(skip)]
    pub occupancy_p95_ms: Option<u64>,
    pub saturated: bool,
    pub reliable: bool,
    pub low_since: Option<u64>,
    pub last_scale_ms: Option<u64>,
    pub last_change_ms: Option<u64>,
    pub sampled_at: u64,
}

impl DemandWindow {
    pub fn started(&mut self, now: u64, root: u64) {
        self.starts.push_back((now, root));
        if self.starts.len() > MAX_EVENTS {
            self.last_evicted = self.starts.pop_front().map(|(at, _)| at);
        }
    }

    pub fn traffic_at(&self, now: u64) -> Traffic {
        let mut roots = BTreeSet::new();
        let mut traffic = Traffic {
            truncated: self
                .last_evicted
                .is_some_and(|at| now.saturating_sub(at) < MINUTE),
            ..Traffic::default()
        };
        for &(at, root) in self.starts.iter().rev() {
            let age = now.saturating_sub(at);
            if age >= MINUTE {
                break;
            }
            roots.insert(root);
            traffic.attempts_60s += 1;
            if age < 5 * SECOND {
                traffic.attempts_5s += 1;
                traffic.roots_5s = roots.len();
            }
        }
        traffic.roots_60s = roots.len();
        traffic
    }

    pub fn completed(&mut self, now: u64, started: u64) {
        if self.durations.len() == MAX_DURATIONS {
            self.last_duration_evicted = self.durations.pop_front().map(|(at, _)| at);
        }
        self.durations.push_back((now, now.saturating_sub(started)));
    }

    pub fn gap(&mut self, now: u64) {
        self.sent.record(now, 0, 0);
        self.pressure.record(now, 0, 0);
        self.next = 0;
        self.slow = None;
        self.reliable = false;
        self.low_since = None;
    }

    pub fn refused(&self, now: u64, p: &Policy) -> bool {
        self.last_refusal
            .is_some_and(|t| now.saturating_sub(t) < p.pressure_ms)
    }

    pub fn record(&mut self, now: u64, sent: usize, pressure: Pressure) {
        if pressure.rejected {
            self.last_refusal = Some(now);
        }
        if pressure.metrics_missing {
            self.gap(now);
            return;
        }

        // A transferred request keeps scale-down inhibited in the caller.
        // It must not raise limits on the strength of the target's latency.
        let committed = sent;
        let waiting = if pressure.shared_busy {
            0
        } else {
            pressure.waiting
        };
        self.sent.record(now, committed, 1);
        self.pressure
            .record(now, committed.saturating_add(waiting), 1);
        // Retain sub-second spikes even when two events share a timestamp.
        if let Some(p) = self.peaks.back_mut().filter(|p| p.at == now) {
            p.count = p.count.max(committed);
        } else {
            self.peaks.push_back(Peak {
                at: now,
                count: committed,
            });
        }
        while self
            .peaks
            .front()
            .is_some_and(|p| now.saturating_sub(p.at) > 500)
        {
            self.peaks.pop_front();
        }
    }

    pub fn sample(&mut self, now: u64, p: &Policy, slots: usize) {
        self.sampled_at = now;
        let slow = seconds(p.adaptive.slow_window_seconds);
        let fast = seconds(p.adaptive.fast_window_seconds);
        self.sent.trim(now.saturating_sub(slow.max(fast)));
        self.pressure.trim(now.saturating_sub(fast));
        self.slow = self.sent.p95(now, slow);
        self.next = now.saturating_add(p.adaptive.sample_interval_ms.max(1));
        let peak = |width: u64| {
            self.peaks
                .iter()
                .rev()
                .take_while(|p| now.saturating_sub(p.at) <= width)
                .map(|p| p.count)
                .max()
                .unwrap_or(0)
        };
        self.peak_100ms = peak(100);
        self.peak_500ms = peak(500);
        let mut sustained = fast != 0;
        let mut coverage = 0u64;
        let threshold = ((slots as f64) * p.adaptive.target_utilization).ceil() as usize;
        self.fast = 0;
        for (s, ms) in self.pressure.segments(now, fast) {
            if s.target == 0 && ms > 0 {
                break;
            }
            self.fast = self.fast.max(s.value);
            if ms > 0 && s.value < threshold.max(1) {
                sustained = false;
            }
            coverage += ms;
        }
        self.reliable = coverage == fast;
        self.saturated = sustained && self.reliable;
        // During the first full minute the fast window is usable if sustained.
        // Short peaks do not become a reason to enlarge a healthy cohort.
        let cold = self.sent.values.front().is_some_and(|v| v.at == now);
        let measured = if self.saturated {
            self.fast
        } else if cold {
            self.sent.values.front().map_or(0, |v| v.value)
        } else {
            0
        };
        self.measured = self.slow.unwrap_or(0).max(measured);
        while self
            .starts
            .front()
            .is_some_and(|&(t, _)| now.saturating_sub(t) >= MINUTE)
        {
            self.starts.pop_front();
        }
        self.traffic = self.traffic_at(now);
        let window = seconds(p.adaptive.duration_window_seconds);
        while self
            .durations
            .front()
            .is_some_and(|&(at, _)| now.saturating_sub(at) >= window)
        {
            // Changing to a longer window cannot restore expired observations.
            self.last_duration_evicted = self.durations.pop_front().map(|(at, _)| at);
        }
        self.occupancy_truncated = self
            .last_duration_evicted
            .is_some_and(|at| now.saturating_sub(at) < window);
        self.occupancy_samples = self.durations.len();
        let mut durations = self.durations.iter().map(|&(_, ms)| ms).collect::<Vec<_>>();
        let len = durations.len();
        self.occupancy_mean_ms = (len > 0).then(|| {
            (durations.iter().map(|&ms| u128::from(ms)).sum::<u128>() / len as u128) as u64
        });
        self.occupancy_p95_ms =
            (len > 0).then(|| *durations.select_nth_unstable(len - 1 - len / 20).1);
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(super) struct Loan {
    pub nonce: u64,
    pub since: u64,
    pub base: usize,
    pub sent: bool,
    pub reviewed: bool,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(super) struct Surge {
    pub since: Option<u64>,
    quiet_since: Option<u64>,
    any_sent: bool,
    pub borrowed: usize,
    pub remaining: usize,
}

impl Surge {
    pub fn open(&mut self, now: u64) {
        self.since.get_or_insert(now);
        self.quiet_since = None;
    }

    pub fn mark_sent(&mut self) {
        self.any_sent = true;
    }

    pub fn update(
        &mut self,
        now: u64,
        workers: &mut BTreeMap<String, Worker>,
        p: &Policy,
        waiting: usize,
    ) {
        let mut committed = 0usize;
        self.borrowed = 0;
        for w in workers.values_mut() {
            let regular = w.regular(p);
            if let Some(loan) = w.loan {
                if w.active <= loan.base || w.active <= regular {
                    w.loan = None;
                    if loan.sent {
                        w.rearm_at = now.saturating_add(seconds(p.burst.rearm_seconds));
                    }
                } else {
                    self.borrowed += 1;
                }
            }
            if w.protected() {
                committed = committed.saturating_add(w.active.max(regular));
            }
        }
        self.remaining = p
            .burst
            .max_extra_slots
            .saturating_sub(self.borrowed)
            .min(p.burst.target_total.saturating_sub(committed));
        if self.borrowed == 0 && !self.any_sent {
            self.since = None;
            self.quiet_since = None;
        } else if self.borrowed == 0 && waiting == 0 {
            let idle = self.quiet_since.get_or_insert(now);
            if now.saturating_sub(*idle) >= seconds(p.burst.rearm_seconds) {
                self.since = None;
                self.quiet_since = None;
                self.any_sent = false;
            }
        } else {
            self.quiet_since = None;
        }
    }

    pub fn can_grant(&self, now: u64, w: &Worker, p: &Policy) -> bool {
        p.auto
            && p.burst.enabled
            && self.remaining > 0
            && w.working()
            && w.extension.is_none()
            && w.regular(p) == p.target
            && w.active == p.target
            && p.target < p.hard.min(p.burst.max_per_account)
            && w.deadline.saturating_sub(now) > minutes(p.rotation.near_handoff_minutes)
            && w.rearm_at <= now
            && w.loan.is_none()
            && self
                .since
                .is_none_or(|start| now.saturating_sub(start) < p.burst.grant_window_ms)
    }
}
