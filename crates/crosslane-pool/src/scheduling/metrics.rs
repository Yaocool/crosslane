//! Process-local scheduler telemetry. No request or account IDs, model aliases,
//! rule names, credentials, errors or payloads are kept. Each service is a
//! per-process pseudonym. The control loop never uses these diagnostic samples.
use super::lease::Reservation;
use super::policy::Request;
use super::{LeaseOutcome, RouteRequest};
use crate::PoolError;
use crosslane_core::config::AccountGroup;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::hash::{BuildHasher, RandomState};

const WINDOW: u64 = 60_000;
const MAX_ROWS: usize = 96;
const MAX_SAMPLES: usize = 512;
const ALL_SAMPLES: usize = 8192;
const SHIFT_SECONDS: u64 = 120;
const MAX_SHIFTS: usize = 8;

/// All HTTP proxy arrivals, including rejected and non-Kiro requests. Keep
/// counts only and at most 600 non-empty 100 ms buckets regardless of QPS.
#[derive(Default)]
pub(super) struct GatewayTraffic(VecDeque<(u64, u64)>);

impl GatewayTraffic {
    pub(super) fn record(&mut self, now: u64) {
        let tick = now / 100;
        if let Some((_, count)) = self.0.back_mut().filter(|(at, _)| *at >= tick) {
            // Concurrent handlers may take the mutex out of arrival order.
            *count = count.saturating_add(1);
            return;
        }
        while self
            .0
            .front()
            .is_some_and(|(at, _)| tick.saturating_sub(*at) >= 600)
        {
            self.0.pop_front();
        }
        self.0.push_back((tick, 1));
    }

    pub(super) fn qps(&self, now: u64) -> (f64, f64) {
        let tick = now / 100;
        let mut short = 0.;
        let mut long = 0.;
        for &(at, count) in self.0.iter().rev() {
            match tick.saturating_sub(at) {
                0..50 => short += count as f64,
                600.. => break,
                _ => {}
            }
            long += count as f64;
        }
        (short / 5., long / 60.)
    }
}

#[derive(Default, Clone)]
pub(super) struct Metrics {
    pub(super) queued: u64,
    pub(super) rejected: u64,
    pub(super) committed: u64,
    pub(super) transferred: u64,
    pub(super) revoked: u64,
    salt: RandomState,
    overall: Series,
    rows: BTreeMap<Labels, Series>,
    overflow: Series,
    timeline: Timeline,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Serialize)]
struct Labels {
    service: String,
    model: String,
    group: &'static str,
    category: &'static str,
    class: &'static str,
    streaming: bool,
}

impl Metrics {
    fn labels(
        &self,
        route: &RouteRequest,
        model: &str,
        group: Option<AccountGroup>,
        transfer: bool,
    ) -> Labels {
        let category = if route.auxiliary {
            "auxiliary"
        } else if transfer {
            "transferred"
        } else if route.failover.is_none() {
            "native"
        } else if route.class.is_empty() {
            "strict"
        } else {
            "transferable"
        };
        // Denied requests can still carry untrusted model and class strings.
        // Expose only conventional model IDs and known class names.
        let class = match route.class.as_str() {
            "messages:short" => "messages:short",
            "messages:medium" => "messages:medium",
            "messages:long" => "messages:long",
            "claude_code:short" => "claude_code:short",
            "claude_code:medium" => "claude_code:medium",
            "claude_code:long" => "claude_code:long",
            "chat:short" => "chat:short",
            "chat:medium" => "chat:medium",
            "chat:long" => "chat:long",
            "responses:short" => "responses:short",
            "responses:medium" => "responses:medium",
            "responses:long" => "responses:long",
            _ => "other",
        };
        Labels {
            service: format!("{:016x}", self.salt.hash_one(&route.service)),
            model: public_model(model),
            group: group.map_or("unknown", |g| g.as_str()),
            category,
            class,
            streaming: route.streaming,
        }
    }

    fn record(&mut self, now: u64, labels: Labels, event: Event) {
        self.overall.record(now, event, ALL_SAMPLES);
        self.timeline.record(now, event);
        // A fixed index guarantees that releases always debit the exact series
        // the slot was charged to, even under arbitrary label churn.
        // Unknown models must not consume all series needed for real traffic.
        let limit = if matches!(event, Event::Admission { decision, .. } if decision != Decision::Granted)
        {
            MAX_ROWS / 4
        } else {
            MAX_ROWS
        };
        let row = if self.rows.len() < limit {
            self.rows.entry(labels).or_default()
        } else {
            self.rows.get_mut(&labels).unwrap_or(&mut self.overflow)
        };
        row.record(now, event, MAX_SAMPLES);
    }

    fn slot(&mut self, now: u64, a: &Reservation, event: Event) {
        let labels = self.labels(&a.request.route, &a.model, a.group, a.transfer);
        self.record(now, labels, event);
    }

    pub(super) fn acquired(&mut self, now: u64, a: &Reservation) {
        self.slot(
            now,
            a,
            Event::admission(&a.request.route, Decision::Granted),
        );
    }

    pub(super) fn denied(&mut self, now: u64, req: &Request, error: Option<&PoolError>) {
        let group = req.route.group.or_else(|| {
            super::policy::protected_request(&req.model).then_some(AccountGroup::Claude)
        });
        let labels = self.labels(&req.route, &req.model, group, false);
        let decision = match error {
            None => Decision::Cancelled,
            Some(PoolError::QueueFull) => Decision::Full,
            Some(PoolError::QueueTimeout) => Decision::Timeout,
            Some(PoolError::Unavailable(reason)) if reason == "model_unavailable" => {
                Decision::Model
            }
            Some(_) => Decision::Unavailable,
        };
        self.record(now, labels, Event::admission(&req.route, decision));
    }

    pub(super) fn sent(&mut self, now: u64, a: &Reservation) {
        let route = &a.request.route;
        self.slot(
            now,
            a,
            Event::Sent {
                retry: route.retry,
                waited: route.root.waited_ms(),
            },
        );
    }

    /// Called only on the first valid output. A stream may never complete.
    pub(super) fn first_content(&mut self, now: u64, a: &Reservation) {
        if let Some(start) = a.sent_ms {
            self.slot(
                now,
                a,
                Event::First {
                    ttft: now.saturating_sub(start),
                    elapsed: now.saturating_sub(a.request.route.root.arrived_ms),
                },
            );
        }
    }

    pub(super) fn terminal(
        &mut self,
        now: u64,
        a: &Reservation,
        outcome: LeaseOutcome,
        http_429: bool,
    ) {
        let event = a.sent_ms.map_or(Event::Revoked, |start| Event::Terminal {
            outcome,
            http_429,
            content: a.progress_ms.is_some(),
            duration: now.saturating_sub(start),
        });
        self.slot(now, a, event);
    }

    pub(super) fn handoff(&mut self, now: u64) {
        self.timeline.handoff(now / 1000);
    }

    pub(super) fn snapshot(&self, now: u64) -> Value {
        let rows: Vec<_> = self
            .rows
            .iter()
            .map(|(labels, series)| json!({"labels":labels, "metrics":series.snapshot(now)}))
            .collect();
        json!({
            "queued":self.queued,"rejected":self.rejected,"committed":self.committed,
            "transferred":self.transferred,"revoked":self.revoked,
            "counter_scope":"process","window_ms":WINDOW,
            "overall":self.overall.snapshot(now),"by_route":rows,
            "overflow":self.overflow.seen.then(||self.overflow.snapshot(now)),
            "timeline":self.timeline.snapshot(now / 1000),
        })
    }
}

fn public_model(model: &str) -> String {
    if model.len() > 64 || model.is_empty() {
        return "other".into();
    }
    let model = model.to_ascii_lowercase();
    if model == "auto" {
        return model;
    }
    let mut parts = model
        .strip_prefix("anthropic.")
        .unwrap_or(&model)
        .split(['-', '.', '_']);
    let known = matches!(
        parts.next(),
        Some(
            "claude"
                | "gpt"
                | "glm"
                | "deepseek"
                | "minimax"
                | "qwen"
                | "qwen3"
                | "gemini"
                | "mistral"
        )
    );
    if known
        && parts.all(|part| {
            matches!(
                part,
                "opus"
                    | "sonnet"
                    | "haiku"
                    | "luna"
                    | "sol"
                    | "terra"
                    | "coder"
                    | "next"
                    | "latest"
                    | "pro"
                    | "flash"
                    | "mini"
                    | "max"
                    | "m2"
            ) || (!part.is_empty() && part.len() <= 8 && part.bytes().all(|c| c.is_ascii_digit()))
        })
    {
        model
    } else {
        "other".into()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Decision {
    Granted,
    Cancelled,
    Full,
    Timeout,
    Model,
    Unavailable,
}

#[derive(Clone, Copy)]
enum Event {
    Admission {
        root: bool,
        waited: u64,
        decision: Decision,
    },
    Sent {
        retry: bool,
        waited: u64,
    },
    First {
        ttft: u64,
        elapsed: u64,
    },
    Revoked,
    Terminal {
        outcome: LeaseOutcome,
        http_429: bool,
        content: bool,
        duration: u64,
    },
}

impl Event {
    fn admission(route: &RouteRequest, decision: Decision) -> Self {
        Self::Admission {
            root: route.root.mark_metric_arrival(),
            waited: route.root.waited_ms(),
            decision,
        }
    }
}

#[derive(Default, Clone, Serialize)]
struct Counts {
    arrivals: u64,
    denied_on_arrival: u64,
    cancelled_on_arrival: u64,
    admission_attempts: u64,
    waited: u64,
    denied: u64,
    queue_full: u64,
    queue_timeout: u64,
    local_503: u64,
    cancelled_before_admission: u64,
    granted: u64,
    revoked: u64,
    sent: u64,
    retries: u64,
    first_content: u64,
    success: u64,
    tool_success: u64,
    failed: u64,
    cancelled_after_send: u64,
    interrupted_after_content: u64,
    local_after_send: u64,
    overload: u64,
    upstream_429: u64,
}

#[derive(Default, Clone)]
struct Series {
    seen: bool,
    counts: Counts,
    occupancy: Occupancy,
    admission_wait: Samples,
    queued_wait: Samples,
    pre_send_wait: Samples,
    ttft: Samples,
    arrival_to_content: Samples,
    duration: Samples,
}

impl Series {
    fn record(&mut self, now: u64, event: Event, limit: usize) {
        if !self.seen {
            self.occupancy.0.push_back(Point {
                at: now,
                active: 0,
                peak: 0,
            });
        }
        self.seen = true;
        let c = &mut self.counts;
        match event {
            Event::Admission {
                root,
                waited,
                decision,
            } => {
                c.admission_attempts += 1;
                if root {
                    c.arrivals += 1;
                    self.admission_wait.push(now, waited, limit);
                    if waited > 0 {
                        c.waited += 1;
                        self.queued_wait.push(now, waited, limit);
                    }
                }
                if decision == Decision::Granted {
                    c.granted += 1;
                    self.occupancy.change(now, true, limit);
                } else if decision == Decision::Cancelled {
                    c.cancelled_on_arrival += u64::from(root);
                    c.cancelled_before_admission += 1;
                } else {
                    c.denied_on_arrival += u64::from(root);
                    c.denied += 1;
                    c.local_503 += u64::from(decision != Decision::Model);
                    c.queue_full += u64::from(decision == Decision::Full);
                    c.queue_timeout += u64::from(decision == Decision::Timeout);
                }
            }
            Event::Sent { retry, waited } => {
                c.sent += 1;
                c.retries += u64::from(retry);
                self.pre_send_wait.push(now, waited, limit);
            }
            Event::First { ttft, elapsed } => {
                c.first_content += 1;
                self.ttft.push(now, ttft, limit);
                self.arrival_to_content.push(now, elapsed, limit);
            }
            Event::Revoked => {
                c.revoked += 1;
                self.occupancy.change(now, false, limit);
            }
            Event::Terminal {
                outcome,
                http_429,
                content,
                duration,
            } => {
                self.occupancy.change(now, false, limit);
                self.duration.push(now, duration, limit);
                match outcome {
                    LeaseOutcome::Success => c.success += 1,
                    LeaseOutcome::ToolSuccess => c.tool_success += 1,
                    LeaseOutcome::Cancelled => c.cancelled_after_send += 1,
                    _ => c.failed += 1,
                }
                c.local_after_send += u64::from(outcome == LeaseOutcome::Local);
                c.interrupted_after_content += u64::from(
                    content
                        && !matches!(outcome, LeaseOutcome::Success | LeaseOutcome::ToolSuccess),
                );
                c.upstream_429 += u64::from(http_429);
                c.overload += u64::from(matches!(
                    outcome,
                    LeaseOutcome::Capacity { .. }
                        | LeaseOutcome::Shared { .. }
                        | LeaseOutcome::Region { .. }
                ));
            }
        }
    }

    fn snapshot(&self, now: u64) -> Value {
        let c = &self.counts;
        let ratio = |n: u64, d: u64| (d != 0).then(|| n as f64 / d as f64);
        json!({
            "counts":c,
            "arrival_denied_ratio":ratio(c.denied_on_arrival, c.arrivals),
            "arrival_cancelled_ratio":ratio(c.cancelled_on_arrival, c.arrivals),
            "queue_full_ratio":ratio(c.queue_full, c.admission_attempts),
            "queue_timeout_ratio":ratio(c.queue_timeout, c.admission_attempts),
            "terminal_success_rate":ratio(c.success, c.success + c.failed + c.cancelled_after_send),
            "occupancy":self.occupancy.snapshot(now),
            "admission_wait":self.admission_wait.snapshot(now),
            "queued_wait":self.queued_wait.snapshot(now),
            "pre_send_wait":self.pre_send_wait.snapshot(now),
            "ttft":self.ttft.snapshot(now),
            "arrival_to_content":self.arrival_to_content.snapshot(now),
            "duration":self.duration.snapshot(now),
        })
    }
}

/// Exact nearest-rank percentiles over the retained observations. Explicitly
/// flag a window that outgrew the reservoir instead of silently claiming full coverage.
#[derive(Default, Clone)]
struct Samples {
    values: VecDeque<(u64, u64)>,
    evicted_at: Option<u64>,
}

impl Samples {
    fn push(&mut self, now: u64, value: u64, limit: usize) {
        while self
            .values
            .front()
            .is_some_and(|(t, _)| now.saturating_sub(*t) >= WINDOW)
        {
            self.values.pop_front();
        }
        if self.values.len() >= limit {
            self.evicted_at = self.values.pop_front().map(|(t, _)| t);
        }
        self.values.push_back((now, value));
    }

    fn snapshot(&self, now: u64) -> Value {
        let mut samples: Vec<_> = self
            .values
            .iter()
            .filter_map(|&(t, v)| (now.saturating_sub(t) < WINDOW).then_some(v))
            .collect();
        samples.sort_unstable();
        let p = |q: usize| {
            (!samples.is_empty()).then(|| samples[(q * samples.len()).div_ceil(100) - 1])
        };
        json!({
            "samples":samples.len(), "p95_ms":p(95), "p99_ms":p(99),
            "truncated":self.evicted_at.is_some_and(|at|now.saturating_sub(at)<WINDOW)
        })
    }
}

/// Integrate constant occupancy between slot events. Multiple events in the
/// same millisecond still affect the peak but contribute no fictitious time.
#[derive(Clone)]
struct Point {
    at: u64,
    active: usize,
    peak: usize,
}

#[derive(Default, Clone)]
struct Occupancy(VecDeque<Point>);

impl Occupancy {
    fn change(&mut self, now: u64, acquired: bool, limit: usize) {
        let prev = self.0.back().map_or(0, |p| p.active);
        let active = if acquired {
            prev + 1
        } else {
            prev.saturating_sub(1)
        };
        if let Some(last) = self.0.back_mut().filter(|p| p.at == now) {
            last.active = active;
            last.peak = last.peak.max(active);
            return;
        }
        while self.0.len() >= limit * 2
            || self
                .0
                .get(1)
                .is_some_and(|p| now.saturating_sub(p.at) >= WINDOW)
        {
            self.0.pop_front();
        }
        self.0.push_back(Point {
            at: now,
            active,
            peak: active,
        });
    }

    fn snapshot(&self, now: u64) -> Value {
        let mut histogram = BTreeMap::<usize, u64>::new();
        let mut coverage = 0u64;
        let mut peak = 0usize;
        let mut end = now;
        let start = now.saturating_sub(WINDOW);
        for p in self.0.iter().rev() {
            let duration = end.saturating_sub(p.at.max(start));
            if p.at >= start {
                peak = peak.max(p.peak);
            }
            if duration > 0 {
                peak = peak.max(p.active);
                *histogram.entry(p.active).or_default() += duration;
                coverage += duration;
            }
            if p.at <= start {
                break;
            }
            end = p.at;
        }
        let mut rank = (95 * coverage).div_ceil(100);
        let p95 = histogram.into_iter().find_map(|(n, ms)| {
            rank = rank.saturating_sub(ms);
            (rank == 0).then_some(n)
        });
        json!({"active":self.0.back().map_or(0,|p|p.active),"p95":p95,"peak":peak,
            "coverage_ms":coverage,"complete":coverage==WINDOW})
    }
}

#[derive(Default, Clone, Copy, Serialize)]
struct Interval {
    arrivals: u64,
    sent: u64,
    denied: u64,
    failed: u64,
    cancelled: u64,
    max_wait_ms: u64,
    max_ttft_ms: u64,
}

impl Interval {
    fn add(&mut self, other: &Self) {
        self.arrivals += other.arrivals;
        self.sent += other.sent;
        self.denied += other.denied;
        self.failed += other.failed;
        self.cancelled += other.cancelled;
        self.max_wait_ms = self.max_wait_ms.max(other.max_wait_ms);
        self.max_ttft_ms = self.max_ttft_ms.max(other.max_ttft_ms);
    }

    fn severity(&self) -> (u64, u64, u64) {
        (
            self.denied + self.failed + self.cancelled,
            self.max_wait_ms,
            self.max_ttft_ms,
        )
    }
}

/// Second-aligned, including slots that never reached the upstream. Avoids
/// retaining or reconstructing any individual request timeline.
#[derive(Default, Clone)]
struct Timeline {
    buckets: VecDeque<(u64, Interval)>,
    handoffs: VecDeque<Handoff>,
}

#[derive(Clone)]
struct Handoff {
    at: u64,
    before: Interval,
    after: Interval,
}

impl Timeline {
    fn handoff(&mut self, second: u64) {
        if self.handoffs.back().is_none_or(|h| h.at != second) {
            if self.handoffs.len() >= MAX_SHIFTS {
                self.handoffs.pop_front();
            }
            self.handoffs.push_back(Handoff {
                at: second,
                before: self.sum(second.saturating_sub(SHIFT_SECONDS), second),
                after: self.sum(second, second.saturating_add(1)),
            });
        }
    }

    fn record(&mut self, now: u64, event: Event) {
        let second = self
            .buckets
            .back()
            .map_or(now / 1000, |(t, _)| (*t).max(now / 1000));
        while self
            .buckets
            .front()
            .is_some_and(|(t, _)| second.saturating_sub(*t) > SHIFT_SECONDS * 2)
        {
            self.buckets.pop_front();
        }
        if self.buckets.back().is_none_or(|(t, _)| *t != second) {
            self.buckets.push_back((second, Interval::default()));
        }
        let mut b = Interval::default();
        match event {
            Event::Admission {
                root,
                waited,
                decision,
            } => {
                b.arrivals += u64::from(root);
                b.max_wait_ms = b.max_wait_ms.max(waited);
                match decision {
                    Decision::Granted => {}
                    Decision::Cancelled => b.cancelled += 1,
                    _ => b.denied += 1,
                }
            }
            Event::Sent { .. } => b.sent += 1,
            Event::First { ttft, .. } => b.max_ttft_ms = b.max_ttft_ms.max(ttft),
            Event::Terminal {
                outcome: LeaseOutcome::Success | LeaseOutcome::ToolSuccess,
                ..
            } => {}
            Event::Terminal {
                outcome: LeaseOutcome::Cancelled,
                ..
            } => b.cancelled += 1,
            Event::Terminal { .. } | Event::Revoked => b.failed += 1,
        }
        self.buckets.back_mut().expect("inserted above").1.add(&b);
        for h in self
            .handoffs
            .iter_mut()
            .rev()
            .take_while(|h| second.saturating_sub(h.at) < SHIFT_SECONDS)
        {
            h.after.add(&b);
        }
    }

    fn sum(&self, start: u64, end: u64) -> Interval {
        let mut total = Interval::default();
        for (_, b) in self
            .buckets
            .iter()
            .filter(|(t, _)| (start..end).contains(t))
        {
            total.add(b);
        }
        total
    }

    fn worst(&self, now: u64, seconds: u64) -> Option<Value> {
        let since = now.saturating_sub(SHIFT_SECONDS * 2);
        self.buckets
            .iter()
            .filter(|(t, _)| *t >= since)
            .map(|(t, _)| {
                let start = t.saturating_sub(seconds - 1).max(since);
                (start, self.sum(start, t.saturating_add(1)))
            })
            .max_by_key(|(_, v)| v.severity())
            .map(|(t, summary)| json!({"start_second":t,"summary":summary}))
    }

    fn snapshot(&self, now: u64) -> Value {
        let handoffs: Vec<_> = self
            .handoffs
            .iter()
            .map(|h| {
                json!({
                    "at_second":h.at,
                    "before":h.before,
                    "after":h.after,
                    "elapsed_seconds": now.saturating_sub(h.at).min(SHIFT_SECONDS)
                })
            })
            .collect();
        json!({"handoffs":handoffs, "worst_1s":self.worst(now,1), "worst_10s":self.worst(now,10)})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_windows_expire_during_idle_periods_and_are_bounded() {
        let mut traffic = GatewayTraffic::default();
        assert_eq!(traffic.qps(0), (0., 0.));
        for at in [100, 101, 99, 200] {
            traffic.record(at);
        }
        assert_eq!(traffic.qps(5_099), (4. / 5., 4. / 60.));
        assert_eq!(traffic.qps(5_100), (1. / 5., 4. / 60.));
        assert_eq!(traffic.qps(60_100), (0., 1. / 60.));
        assert_eq!(traffic.qps(60_200), (0., 0.));
        for tick in 1_000..10_000 {
            traffic.record(tick * 100);
        }
        assert_eq!(traffic.0.len(), 600);
        assert_eq!(traffic.qps(999_999), (10., 10.));
    }
    use crate::scheduling::Live;

    fn admission(waited: u64, decision: Decision) -> Event {
        Event::Admission {
            root: true,
            waited,
            decision,
        }
    }

    #[test]
    fn occupancy_integrates_elapsed_time_instead_of_averaging_event_counts() {
        let mut o = Occupancy::default();
        o.change(0, true, MAX_SAMPLES);
        for _ in 0..100 {
            o.change(800, true, MAX_SAMPLES);
            o.change(800, false, MAX_SAMPLES);
        }
        o.change(900, true, MAX_SAMPLES);
        o.change(940, false, MAX_SAMPLES);
        o.change(999, false, MAX_SAMPLES);
        let snapshot = o.snapshot(1000);
        assert_eq!(snapshot["p95"], 1);
        assert_eq!(snapshot["peak"], 2);
        assert_eq!(snapshot["coverage_ms"], 1000);
        assert_eq!(snapshot["complete"], false);
        assert_eq!(o.snapshot(60_800)["peak"], 2);
        assert_eq!(o.snapshot(61_000)["peak"], 0);
        assert_eq!(o.snapshot(61_000)["p95"], 0);
        assert_eq!(o.snapshot(61_000)["complete"], true);
        o.change(70_000, true, MAX_SAMPLES);
        assert_eq!(o.snapshot(130_000)["p95"], 1);
    }

    #[test]
    fn nearest_rank_and_retention_are_bounded_and_explicit() {
        let mut samples = Samples::default();
        for t in 1..=100 {
            samples.push(t, t, 100);
        }
        let result = samples.snapshot(100);
        assert_eq!(result["p95_ms"], 95);
        assert_eq!(result["p99_ms"], 99);
        assert_eq!(result["truncated"], false);
        samples.push(101, 101, 100);
        assert_eq!(samples.snapshot(101)["truncated"], true);
        assert_eq!(samples.snapshot(101)["samples"], 100);
        let expired = samples.snapshot(WINDOW + 101);
        assert_eq!(expired["samples"], 0);
        assert!(expired["p95_ms"].is_null());
        assert_eq!(expired["truncated"], false);
    }

    #[test]
    fn pending_cancel_and_timeout_are_not_lost_or_counted_as_upstream_attempts() {
        let mut s = Series::default();
        for (t, event) in [
            (0, admission(0, Decision::Full)),
            (1, admission(500, Decision::Cancelled)),
            (2, admission(2_000, Decision::Timeout)),
            (3, admission(12, Decision::Granted)),
            (4, Event::Revoked),
        ] {
            s.record(t, event, MAX_SAMPLES);
        }
        let v = s.snapshot(100);
        let c = &v["counts"];
        assert_eq!(c["arrivals"], 4);
        assert_eq!(c["denied"], 2);
        assert_eq!(c["sent"], 0);
        assert_eq!(c["queue_full"], 1);
        assert_eq!(c["queue_timeout"], 1);
        assert_eq!(c["local_503"], 2);
        assert_eq!(c["cancelled_before_admission"], 1);
        assert_eq!(c["revoked"], 1);
        assert_eq!(v["arrival_denied_ratio"], 0.5);
        assert_eq!(v["arrival_cancelled_ratio"], 0.25);
        assert_eq!(v["admission_wait"]["samples"], 4);
        assert_eq!(v["queued_wait"]["samples"], 3);
        assert_eq!(v["queued_wait"]["p99_ms"], 2_000);
        assert!(v["terminal_success_rate"].is_null());
        assert_eq!(v["occupancy"]["active"], 0);
    }

    #[test]
    fn real_attempts_include_retries_and_first_content_of_unfinished_streams() {
        let mut s = Series::default();
        let route = RouteRequest::default();
        let mut t = 0;
        for (outcome, http_429) in [
            (
                LeaseOutcome::Capacity {
                    retry_after_ms: 100,
                },
                true,
            ),
            (
                LeaseOutcome::Region {
                    retry_after_ms: 200,
                },
                false,
            ),
            (LeaseOutcome::Cancelled, false),
            (LeaseOutcome::Success, false),
            (LeaseOutcome::ToolSuccess, false),
        ] {
            s.record(t, Event::admission(&route, Decision::Granted), MAX_SAMPLES);
            s.record(
                t + 1,
                Event::Sent {
                    retry: t > 0,
                    waited: 50,
                },
                MAX_SAMPLES,
            );
            s.record(
                t + 10,
                Event::Terminal {
                    outcome,
                    http_429,
                    content: false,
                    duration: 9,
                },
                MAX_SAMPLES,
            );
            t += 20;
        }
        s.record(t, Event::admission(&route, Decision::Granted), MAX_SAMPLES);
        s.record(
            t + 1,
            Event::Sent {
                retry: true,
                waited: 60,
            },
            MAX_SAMPLES,
        );
        s.record(
            t + 10,
            Event::First {
                ttft: 9,
                elapsed: 90,
            },
            MAX_SAMPLES,
        );
        let result = s.snapshot(t + 11);
        let c = &result["counts"];
        assert_eq!(c["arrivals"], 1);
        assert_eq!(c["sent"], 6);
        assert_eq!(c["retries"], 5);
        assert_eq!(c["failed"], 2);
        assert_eq!(c["success"], 1);
        assert_eq!(c["tool_success"], 1);
        assert_eq!(c["overload"], 2);
        assert_eq!(c["upstream_429"], 1);
        assert_eq!(c["cancelled_after_send"], 1);
        assert_eq!(result["terminal_success_rate"], 0.25);
        assert_eq!(result["duration"]["samples"], 5);
        assert_eq!(result["ttft"]["p95_ms"], 9);
        assert_eq!(result["arrival_to_content"]["p95_ms"], 90);
        assert_eq!(result["occupancy"]["active"], 1);
    }

    #[test]
    fn denied_requests_do_not_expose_user_input_or_consume_the_entire_label_budget() {
        let live = Live::new(&Default::default(), Default::default(), 1);
        let mut metrics = Metrics::default();
        for i in 0..(MAX_ROWS * 2) {
            let route = RouteRequest {
                service: format!("sensitive-svc-{i}"),
                key: "sensitive-key".into(),
                class: "sensitive-class".into(),
                source: "sensitive-model".into(),
                ..Default::default()
            };
            let mut req = Request::new(
                &live,
                "claude-sensitive-alias",
                &route,
                None,
                &Default::default(),
            );
            req.route.failover = Some("sensitive-rule".into());
            metrics.denied(
                100,
                &req,
                Some(&PoolError::Unavailable("sensitive-error".into())),
            );
            metrics.denied(101, &req, None);
        }
        assert_eq!(metrics.rows.len(), MAX_ROWS / 4);
        assert_eq!(metrics.overall.counts.arrivals, MAX_ROWS as u64 * 2);
        assert_eq!(
            metrics.overall.counts.admission_attempts,
            MAX_ROWS as u64 * 4
        );
        assert!(metrics.overflow.seen);
        let route = RouteRequest {
            class: "chat:short".into(),
            ..Default::default()
        };
        let labels = metrics.labels(&route, "gpt-5.6-sol", Some(AccountGroup::NonClaude), true);
        assert_eq!(labels.category, "transferred");
        assert_eq!(labels.group, "non_claude");
        assert_eq!(labels.model, "gpt-5.6-sol");
        metrics.record(110, labels.clone(), admission(0, Decision::Granted));
        metrics.record(111, labels, Event::Revoked);
        let output = metrics.snapshot(112).to_string();
        assert!(!output.contains("sensitive"));
        assert!(output.contains("gpt-5.6-sol"));
        assert_eq!(metrics.overall.occupancy.snapshot(112)["active"], 0);
    }

    #[test]
    fn shift_and_worst_windows_retained_after_post_window_until_next_batches() {
        let mut metrics = Metrics::default();
        let m = &mut metrics.timeline;
        m.record(290_000, admission(1, Decision::Cancelled));
        m.record(299_000, admission(2, Decision::Full));
        m.handoff(300);
        m.handoff(300);
        m.record(300_100, admission(500, Decision::Timeout));
        m.record(300_200, admission(600, Decision::Timeout));
        m.record(419_999, admission(4, Decision::Granted));
        m.record(420_000, admission(0, Decision::Granted));
        let v = metrics.snapshot(421_000);
        let timeline = &v["timeline"];
        assert_eq!(timeline["worst_1s"]["summary"]["denied"], 2);
        assert_eq!(timeline["worst_10s"]["summary"]["denied"], 3);
        assert_eq!(timeline["handoffs"].as_array().unwrap().len(), 1);
        let h = &timeline["handoffs"][0];
        assert_eq!(h["before"]["arrivals"], 2);
        assert_eq!(h["before"]["cancelled"], 1);
        assert_eq!(h["after"]["arrivals"], 3);
        assert_eq!(h["after"]["denied"], 2);
        assert_eq!(h["elapsed_seconds"], 120);
        for t in 500..=530 {
            metrics.handoff(t * 1000);
        }
        assert_eq!(metrics.timeline.handoffs.len(), MAX_SHIFTS);
    }
}
