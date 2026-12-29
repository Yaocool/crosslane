use time::{Date, Month};

use crate::enterprise::{
    cost::{AccountEstimate, BillingMonth},
    Plan, UserSummary,
};

#[test]
fn pro_max_at_the_exact_midpoint_costs_fifty_dollars_in_every_month_length() {
    for (year, month, day, hour) in [
        (2026, Month::February, 15, 0),
        (2028, Month::February, 15, 12),
        (2026, Month::April, 16, 0),
        (2026, Month::December, 16, 12),
    ] {
        let date = Date::from_calendar_date(year, month, day).unwrap();
        let activated_at = date
            .with_hms(hour, 0, 0)
            .unwrap()
            .assume_utc()
            .unix_timestamp();
        let period = BillingMonth::for_utc_date(date);
        assert_eq!(
            period.estimate_cents(Plan::ProMax, activated_at),
            5_000,
            "{date}"
        );
    }
}

#[test]
fn charges_are_capped_at_one_month_and_stop_at_next_month_midnight() {
    let december = Date::from_calendar_date(2026, Month::December, 31).unwrap();
    let period = BillingMonth::for_utc_date(december);
    let start = december
        .replace_day(1)
        .unwrap()
        .midnight()
        .assume_utc()
        .unix_timestamp();
    let end = december
        .next_day()
        .unwrap()
        .midnight()
        .assume_utc()
        .unix_timestamp();
    for (plan, price) in [
        (Plan::Pro, 2_000),
        (Plan::ProPlus, 4_000),
        (Plan::ProMax, 10_000),
        (Plan::Power, 20_000),
    ] {
        assert_eq!(period.estimate_cents(plan, start - 86_400), price);
        assert_eq!(period.estimate_cents(plan, start), price);
        assert_eq!(period.estimate_cents(plan, end), 0);
        assert_eq!(period.estimate_cents(plan, end + 1), 0);
    }
}

#[test]
fn proration_counts_the_last_day_and_rounds_half_cents_up() {
    let april = Date::from_calendar_date(2026, Month::April, 30).unwrap();
    let period = BillingMonth::for_utc_date(april);
    let last_day = april.midnight().assume_utc().unix_timestamp();
    let end = last_day + 86_400;
    assert_eq!(period.estimate_cents(Plan::ProMax, last_day), 333);
    // 648 seconds of a 30-day Pro month cost exactly half a cent.
    assert_eq!(period.estimate_cents(Plan::Pro, end - 648), 1);
    assert_eq!(period.estimate_cents(Plan::Pro, end - 647), 0);
}

#[test]
fn summary_sums_rounded_cents_and_distinguishes_zero_from_unknown_cost() {
    let account = |plan, cents| {
        Some(AccountEstimate {
            plan,
            activated_at: None,
            cents,
        })
    };
    let summary = UserSummary::from_accounts(
        [
            account(Plan::Pro, Some(10)),
            account(Plan::Pro, Some(20)),
            account(Plan::Pro, None),
            account(Plan::ProPlus, None),
            account(Plan::ProMax, Some(5_000)),
            account(Plan::Power, Some(0)),
            None,
        ]
        .into_iter(),
    );
    assert_eq!(summary.total_accounts, 7);
    assert_eq!(summary.total_estimated_monthly_cost_usd, Some(50.30));
    assert_eq!(summary.unclassified_accounts, 1);
    assert_eq!(summary.unestimated_accounts, 3);
    assert_eq!(summary.by_plan[0].account_count, 3);
    assert_eq!(summary.by_plan[0].unestimated_accounts, 1);
    assert_eq!(summary.by_plan[0].estimated_monthly_cost_usd, Some(0.30));
    assert_eq!(summary.by_plan[1].estimated_monthly_cost_usd, None);
    assert_eq!(summary.by_plan[2].estimated_monthly_cost_usd, Some(50.0));
    assert_eq!(summary.by_plan[3].estimated_monthly_cost_usd, Some(0.0));
}

#[test]
fn empty_directory_has_zero_totals_for_all_plans() {
    let summary = UserSummary::from_accounts(std::iter::empty());
    assert_eq!(summary.total_accounts, 0);
    assert_eq!(summary.total_estimated_monthly_cost_usd, Some(0.0));
    assert_eq!(summary.by_plan.len(), Plan::ALL.len());
    for row in summary.by_plan {
        assert_eq!(row.account_count, 0);
        assert_eq!(row.estimated_monthly_cost_usd, Some(0.0));
    }
}
