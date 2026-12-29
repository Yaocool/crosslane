use time::{util::days_in_year_month, Date};

use super::{Plan, PlanSummary, UserSummary};

/// Half-open UTC month shared by all users in one response.
pub(super) struct BillingMonth {
    pub(super) start: i64,
    end: i64,
}

impl BillingMonth {
    pub(super) fn for_utc_date(date: Date) -> Self {
        let start = date
            .replace_day(1)
            .expect("every month has a first day")
            .midnight()
            .assume_utc()
            .unix_timestamp();
        let days = days_in_year_month(date.year(), date.month());
        Self {
            start,
            end: start + i64::from(days) * 86_400,
        }
    }

    pub(super) fn estimate_cents(&self, plan: Plan, activated_at: i64) -> i64 {
        // Standard monthly seat prices in US cents, https://kiro.dev/pricing/
        let monthly_cents = match plan {
            Plan::Pro => 2_000,
            Plan::ProPlus => 4_000,
            Plan::ProMax => 10_000,
            Plan::Power => 20_000,
        };
        let total = self.end - self.start;
        let remaining = self.end - activated_at.clamp(self.start, self.end);
        // Round once to the nearest cent, including exact half-cent ties.
        (monthly_cents * remaining + total / 2) / total
    }
}

pub(super) fn usd(cents: i64) -> f64 {
    cents as f64 / 100.0
}

pub(super) struct AccountEstimate {
    pub plan: Plan,
    pub activated_at: Option<i64>,
    pub cents: Option<i64>,
}

#[derive(Clone, Copy, Default)]
struct Totals {
    accounts: usize,
    unestimated: usize,
    cents: i64,
}

impl Totals {
    fn add(&mut self, cents: Option<i64>) {
        self.accounts += 1;
        match cents {
            Some(value) => self.cents += value,
            None => self.unestimated += 1,
        }
    }

    fn amount(&self) -> Option<f64> {
        // Empty buckets cost zero. An entirely unknown bill has no estimate.
        (self.accounts == 0 || self.unestimated < self.accounts).then(|| usd(self.cents))
    }
}

impl UserSummary {
    pub(super) fn from_accounts(accounts: impl Iterator<Item = Option<AccountEstimate>>) -> Self {
        let mut total = Totals::default();
        let mut plans = [Totals::default(); Plan::ALL.len()];
        let mut unclassified_accounts = 0;
        for account in accounts {
            total.add(account.as_ref().and_then(|a| a.cents));
            match account {
                Some(a) => plans[a.plan.rank()].add(a.cents),
                None => unclassified_accounts += 1,
            }
        }
        let by_plan = Plan::ALL
            .into_iter()
            .zip(plans)
            .map(|(plan, bucket)| PlanSummary {
                plan,
                account_count: bucket.accounts,
                estimated_monthly_cost_usd: bucket.amount(),
                unestimated_accounts: bucket.unestimated,
            })
            .collect();
        Self {
            total_accounts: total.accounts,
            total_estimated_monthly_cost_usd: total.amount(),
            unclassified_accounts,
            unestimated_accounts: total.unestimated,
            by_plan,
        }
    }
}
