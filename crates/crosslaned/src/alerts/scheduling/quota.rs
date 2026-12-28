//! Estimate remaining time from distinct upstream snapshots. Inferred request
//! costs, local reservations and changes in membership are never usage deltas.
use super::{AppState, ScheduleHealth};
use crosslane_core::{account::Usage, config::PoolConfig};
use crosslane_pool::effective_credit_limit;
use std::collections::{BTreeMap, VecDeque};

#[derive(Default)]
pub(super) struct Forecast {
    series: BTreeMap<String, VecDeque<Usage>>,
    hours: Option<f64>,
}

impl Forecast {
    pub fn hours(&self) -> Option<f64> {
        self.hours
    }

    pub fn update(&mut self, state: &AppState, health: Option<&ScheduleHealth>) {
        let Some(h) = health.filter(|h| h.enforcing && h.storage_error.is_none()) else {
            *self = Self::default();
            return;
        };
        let cfg = state.runtime_config_snapshot();
        let age = (cfg.tasks.status_check_interval_ms / 1000)
            .saturating_mul(3)
            .max(300);
        self.observe(h, &cfg.pool, age, |id| {
            state.authoritative_usage(id).map(|o| o.usage)
        });
    }

    fn observe(
        &mut self,
        h: &ScheduleHealth,
        cfg: &PoolConfig,
        max_age: u64,
        mut read: impl FnMut(&str) -> Option<Usage>,
    ) {
        let now = h.at_ms / 1000;
        self.series
            .retain(|key, _| h.quota_accounts.contains_key(key));
        let mut complete = !h.quota_accounts.is_empty() && h.unverified == 0;
        let mut available = 0.;
        let mut hourly = 0.;
        for (key, id) in &h.quota_accounts {
            let Some(u) = read(id) else {
                complete = false;
                continue;
            };
            let ts = u.updated_at.max(0) as u64;
            let limit = effective_credit_limit(&u, cfg);
            if ts == 0
                || ts > now
                || now - ts > max_age
                || !limit.is_finite()
                || limit <= 0.
                || !u.current.is_finite()
                || u.current < 0.
            {
                complete = false;
                continue;
            }
            let history = self.series.entry(key.clone()).or_default();
            if history.back().is_some_and(|old| {
                old.updated_at > u.updated_at
                    || old.current > u.current
                    || old.next_reset_date != u.next_reset_date
                    || old.limit != u.limit
                    || old.overage_cap != u.overage_cap
                    || (u.updated_at - old.updated_at) as u64 > max_age
            }) {
                history.clear();
            }
            if history
                .back()
                .is_none_or(|old| u.updated_at > old.updated_at)
            {
                // Keep bounded five-minute samples even when health checks
                // run much more frequently. Polling the same data adds none.
                if history.len() > 1 && u.updated_at - history[history.len() - 2].updated_at < 300 {
                    history.pop_back();
                }
                history.push_back(u);
                while history.len() > 7 {
                    history.pop_front();
                }
            }
            let first = history.front().unwrap();
            let last = history.back().unwrap();
            let elapsed = last.updated_at - first.updated_at;
            if elapsed < 60 {
                complete = false;
                continue;
            }
            let floor = if cfg.enable_overage {
                0.
            } else {
                cfg.low_credit_min_remaining
            };
            available += (limit - last.current - floor).max(0.);
            hourly += (last.current - first.current) * 3600. / elapsed as f64;
        }
        self.hours = complete.then(|| {
            if hourly > 0. {
                available / hourly
            } else {
                f64::INFINITY
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turnover_resets_stale_snapshots_and_quota_resets_do_not_invent_demand() {
        let mut f = Forecast::default();
        let mut h = ScheduleHealth::default();
        let cfg = PoolConfig::default();
        h.quota_accounts.insert("owner".into(), "account".into());
        let sample = |at: i64, current| Usage {
            current,
            limit: 100.,
            percent_used: current,
            overage_cap: None,
            next_reset_date: None,
            updated_at: at,
        };
        let mut tick = |now: u64, at, current, other: bool| {
            if other {
                h.quota_accounts.insert("new".into(), "second".into());
            }
            h.at_ms = now * 1000;
            f.observe(&h, &cfg, 300, |id| {
                Some(sample(at, if id == "second" { 0. } else { current }))
            });
            f.hours()
        };
        assert_eq!(tick(100, 100, 90., false), None);
        assert_eq!(tick(160, 100, 90., false), None);
        assert_eq!(tick(160, 160, 91., false), Some(5. / 60.));
        assert_eq!(tick(500, 160, 91., false), None);
        assert_eq!(tick(510, 510, 1., false), None);
        assert_eq!(tick(570, 570, 0., false), None);
        assert_eq!(tick(630, 630, 1., true), None);
        assert_eq!(tick(690, 690, 2., true), Some(190. / 60.));
    }
}
