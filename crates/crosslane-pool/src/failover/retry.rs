//! A retry is an extra upstream attempt, not a second original. Track the
//! first send and its scope across aliases; charge immediately on approval.
use super::{ms, Attempt};
use crosslane_core::config::{FailoverConfig, UntaggedConfig};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const MAX_ORIGINS: usize = 32768;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct RetryBudget {
    #[serde(with = "history")]
    origins: Arc<BTreeMap<u64, Origin>>,
    #[serde(skip)]
    routes: BTreeSet<Arc<Route>>,
    next_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
struct Route {
    service: String,
    key: String,
    rule: String,
    source: String,
    actual: String,
}

#[derive(Clone, Debug)]
struct Origin {
    at: u64,
    route: Arc<Route>,
    retry_ms: Option<u64>,
}

// Group only the repeated authorization labels. Keep each root, exact
// send time and debit time, including debits whose originals aged out.
mod history {
    use super::*;
    use serde::de::Error;

    type Timing = (u64, u64, Option<u64>);

    #[derive(Deserialize)]
    struct Named {
        at: u64,
        retry_ms: Option<u64>,
        #[serde(flatten)]
        route: Route,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Saved {
        Grouped(Vec<(Route, Vec<Timing>)>),
        Named(BTreeMap<String, Named>),
    }

    pub fn serialize<S: serde::Serializer>(
        origins: &BTreeMap<u64, Origin>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut groups = BTreeMap::<&Route, Vec<Timing>>::new();
        for (&root, o) in origins {
            groups
                .entry(&o.route)
                .or_default()
                .push((root, o.at, o.retry_ms));
        }
        serializer.collect_seq(groups)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        de: D,
    ) -> Result<Arc<BTreeMap<u64, Origin>>, D::Error> {
        let mut origins = BTreeMap::new();
        let mut insert = |root, at, retry_ms, route| {
            let origin = Origin {
                at,
                retry_ms,
                route,
            };
            if origins.len() >= MAX_ORIGINS || origins.insert(root, origin).is_some() {
                return Err(D::Error::custom("invalid retry history"));
            }
            Ok(())
        };
        match Saved::deserialize(de)? {
            Saved::Grouped(groups) => {
                for (route, rows) in groups {
                    let route = Arc::new(route);
                    for (root, at, retry_ms) in rows {
                        insert(root, at, retry_ms, Arc::clone(&route))?;
                    }
                }
            }
            Saved::Named(legacy) => {
                for (root, old) in legacy {
                    insert(
                        root.parse().map_err(D::Error::custom)?,
                        old.at,
                        old.retry_ms,
                        Arc::new(old.route),
                    )?;
                }
            }
        }
        Ok(Arc::new(origins))
    }
}

impl RetryBudget {
    pub fn original(&mut self, now: u64, request: &Attempt, actual: &str, rule: &FailoverConfig) {
        if request.retry
            || self.origins.len() >= MAX_ORIGINS
            || self.origins.contains_key(&request.root)
        {
            return;
        }
        let labels = Route {
            service: request.service.clone(),
            key: request.key.clone(),
            rule: rule.name.clone(),
            source: request.model.clone(),
            actual: actual.into(),
        };
        let route = self.routes.get(&labels).cloned().unwrap_or_else(|| {
            let shared = Arc::new(labels);
            self.routes.insert(Arc::clone(&shared));
            shared
        });
        Arc::make_mut(&mut self.origins).insert(
            request.root,
            Origin {
                at: now,
                route,
                retry_ms: None,
            },
        );
    }

    pub fn rule_for(&self, attempt: &Attempt) -> Option<(&str, &str, &str)> {
        let r = &self.origins.get(&attempt.root)?.route;
        Some((&r.rule, &r.source, &r.actual))
    }

    pub fn prune(&mut self, now: u64, max_window: u64) {
        Arc::make_mut(&mut self.origins)
            .retain(|_, o| now.saturating_sub(o.retry_ms.unwrap_or(o.at)) < max_window);
        self.routes.retain(|r| Arc::strong_count(r) > 1);
    }

    pub fn allow(
        &mut self,
        cfg: &UntaggedConfig,
        rule: &FailoverConfig,
        now: u64,
        attempt: &Attempt,
    ) -> bool {
        let p = &rule.partial;
        let window = ms(p.retry_window_seconds);
        let Some(original) = self.origins.get(&attempt.root) else {
            return false;
        };
        if p.max_retries_per_request == 0
            || self.next_ms > now
            || now.saturating_sub(original.at) >= window
            || original.retry_ms.is_some()
            || original.route.service != attempt.service
            || original.route.key != attempt.key
            || original.route.rule != rule.name
            || (original.route.actual != attempt.model && original.route.source != attempt.model)
        {
            return false;
        }
        // Shared instance, service+source, rule and physical destination.
        let original = &original.route;
        let mut totals = [(0usize, 0usize); 4];
        for r in self.origins.values() {
            let primary = usize::from(now.saturating_sub(r.at) < window);
            let retries = usize::from(r.retry_ms.is_some_and(|t| now.saturating_sub(t) < window));
            let r = &r.route;
            let matches = [
                true,
                r.service == original.service && r.source == original.source,
                r.rule == original.rule,
                r.actual == original.actual,
            ];
            for (count, applies) in totals.iter_mut().zip(matches) {
                if applies {
                    count.0 += primary;
                    count.1 += retries;
                }
            }
        }
        if totals
            .iter()
            .any(|(n, charged)| *charged >= (*n as f64 * p.retry_ratio).floor() as usize)
        {
            return false;
        }
        self.next_ms = now.saturating_add(cfg.claude.incident.retry_spacing_ms);
        Arc::make_mut(&mut self.origins)
            .get_mut(&attempt.root)
            .expect("registered root")
            .retry_ms = Some(now);
        true
    }
}
