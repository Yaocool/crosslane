use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};
use time::OffsetDateTime;

use super::{
    cost::{usd, AccountEstimate, BillingMonth},
    identity,
    types::subscription_status,
    EnterpriseClient, EnterpriseError, EnterpriseScope, EnterpriseUser, Plan, Service,
    SubscriptionClaim,
};

pub(super) enum GroupClaims<'a> {
    Application(&'a [SubscriptionClaim]),
    Inherited(&'a [SubscriptionClaim]),
}

pub(super) fn active_plan(claim: &SubscriptionClaim) -> Option<Plan> {
    // ListApplicationClaims can omit status even for an active grant.
    match claim.status.as_deref() {
        None | Some("ACTIVE") => claim.plan,
        _ => None,
    }
}

// A cancelled seat still counts for estimates, but cannot establish a prior
// active tier when recording an upgrade.
fn billable_plan(claim: &SubscriptionClaim) -> Option<Plan> {
    match claim.status.as_deref() {
        Some("CANCELLED") => claim.plan,
        _ => active_plan(claim),
    }
}

pub(super) struct ActivationLookup {
    month: BillingMonth,
    by_user: HashMap<String, UserSubscriptions>,
}

#[derive(Default)]
struct UserSubscriptions {
    billable: Vec<BillableSubscription>,
    excluded_direct: HashSet<Plan>,
}

struct BillableSubscription {
    plan: Plan,
    activated_at: Option<i64>,
    upgraded: bool,
}

fn unique<T: PartialEq>(mut values: impl Iterator<Item = T>) -> Option<T> {
    let first = values.next()?;
    values.all(|value| value == first).then_some(first)
}

impl ActivationLookup {
    fn new(now: OffsetDateTime) -> Self {
        Self {
            month: BillingMonth::for_utc_date(now.date()),
            by_user: HashMap::new(),
        }
    }

    pub(super) fn estimate(&self, user: &EnterpriseUser) -> Option<AccountEstimate> {
        let empty = UserSubscriptions::default();
        let subscriptions = self.by_user.get(&user.user_id).unwrap_or(&empty);
        let rows = &subscriptions.billable;
        let direct_plan = |claim: &SubscriptionClaim| {
            billable_plan(claim).filter(|plan| !subscriptions.excluded_direct.contains(plan))
        };
        // Explicit grants may reach AWS before the corresponding activation
        // rows. Rank them together, even while an older tier is being cancelled.
        let confirmed = user
            .direct_subscriptions
            .iter()
            .filter(|claim| claim.status.is_some())
            .filter_map(direct_plan);
        let plan = rows
            .iter()
            .map(|row| row.plan)
            .chain(confirmed)
            .max_by_key(|plan| plan.rank())
            // With no confirmed tier, only an unambiguous statusless grant can count.
            .or_else(|| unique(user.direct_subscriptions.iter().filter_map(direct_plan)))?;
        let mut selected = rows.iter().filter(|row| row.plan == plan);
        let activated_at = unique(selected.clone().filter_map(|row| row.activated_at));
        let upgraded = selected.any(|row| row.upgraded);
        Some(AccountEstimate {
            plan,
            activated_at,
            // Upgrades replace the prior tier for billing, but never rewrite
            // the actual activation timestamp returned to clients.
            cents: activated_at.map(|date| {
                self.month
                    .estimate_cents(plan, if upgraded { self.month.start } else { date })
            }),
        })
    }
}

impl EnterpriseClient {
    /// Detail queries can still return the directory and claims if the lookup fails.
    pub(super) async fn apply_activations(
        &self,
        scope: &EnterpriseScope,
        users: &mut [EnterpriseUser],
        groups: GroupClaims<'_>,
    ) -> Option<&'static str> {
        let lookup = match self.load_activations(scope, users, groups).await {
            Ok(lookup) => lookup,
            Err(error) => return Some(error.code),
        };
        for user in users {
            if let Some(estimate) = lookup.estimate(user) {
                user.activated_at = estimate.activated_at;
                user.estimated_monthly_cost_usd = estimate.cents.map(usd);
            }
        }
        None
    }

    /// Summary counts depend on complete subscription statuses, including group grants.
    pub(super) async fn load_activations(
        &self,
        scope: &EnterpriseScope,
        users: &[EnterpriseUser],
        groups: GroupClaims<'_>,
    ) -> Result<ActivationLookup, EnterpriseError> {
        let (groups, membership_verified) = match groups {
            GroupClaims::Application(groups) => (groups, false),
            GroupClaims::Inherited(groups) => (groups, true),
        };
        let group_plans: HashSet<_> = groups.iter().filter_map(billable_plan).collect();
        let direct_plans: HashSet<_> = users
            .iter()
            .flat_map(|user| &user.direct_subscriptions)
            .filter_map(|claim| Some((claim.principal_id.as_str(), billable_plan(claim)?)))
            .collect();
        if users.is_empty() || (group_plans.is_empty() && direct_plans.is_empty()) {
            return Ok(ActivationLookup::new(OffsetDateTime::now_utc()));
        }
        let subscriptions = self
            .pages(
                Service::Subscriptions,
                &scope.identity_center_region,
                "ListUserSubscriptions",
                json!({
                    "instanceArn": scope.instance_arn,
                    "subscriptionRegion": scope.kiro_region,
                    "maxResults": 1000,
                }),
                "subscriptions",
                "nextToken",
            )
            .await?;

        let upgrades = self.upgrades().await;
        // A user may activate while AWS pages are in flight. Check all dates
        // and the billing month against the same instant after the reads.
        let now = OffsetDateTime::now_utc();
        let mut lookup = ActivationLookup::new(now);
        let user_ids: HashSet<_> = users.iter().map(|user| user.user_id.as_str()).collect();
        for row in &subscriptions {
            let Some((id, plan)) = scoped_subscription(row, scope) else {
                continue;
            };
            let direct = direct_plans.contains(&(id.as_str(), plan));
            // The list endpoint has application-wide group claims, not membership.
            let group = group_plans.contains(&plan)
                && user_ids.contains(id.as_str())
                && (membership_verified || row["applicationArn"] == scope.application_arn);
            let is_direct = match row["aggregatedSubscriptionType"].as_str() {
                Some("INDIVIDUAL") if direct => true,
                Some("GROUP") if group => false,
                Some("INDIVIDUAL_AND_GROUP") if direct || group => direct,
                None if row["aggregatedSubscriptionType"].is_null() && direct => true,
                _ => continue,
            };
            match subscription_status(row)? {
                Some("ACTIVE" | "CANCELLED") => {}
                // An explicit non-billable status rules out the grant fallback,
                // without masking another billable row for this user.
                Some(_) if is_direct => {
                    lookup
                        .by_user
                        .entry(id)
                        .or_default()
                        .excluded_direct
                        .insert(plan);
                    continue;
                }
                _ => continue,
            }
            let activated_at = activation_date(row, now.unix_timestamp());
            let upgraded = is_direct
                && activated_at.is_some_and(|at| upgrades.matches(scope, &id, plan, at, now));
            lookup
                .by_user
                .entry(id)
                .or_default()
                .billable
                .push(BillableSubscription {
                    plan,
                    activated_at,
                    upgraded,
                });
        }
        Ok(lookup)
    }
}

fn scoped_subscription(row: &Value, scope: &EnterpriseScope) -> Option<(String, Plan)> {
    // This instance-wide API also returns Amazon Q subscriptions.
    let kind = row.pointer("/type/amazonQ")?.as_str()?;
    let conflicts = |key: &str, expected: &str| !row[key].is_null() && row[key] != expected;
    if !kind.starts_with("KIRO_ENTERPRISE_")
        || !row["principal"]["group"].is_null()
        || conflicts("instanceArn", &scope.instance_arn)
        || conflicts("applicationArn", &scope.application_arn)
        || conflicts("profileArn", &scope.profile_arn)
        || conflicts("subscriptionRegion", &scope.kiro_region)
    {
        return None;
    }
    let id = identity::user_id(row.pointer("/principal/user")?.as_str()?)?;
    Some((id, Plan::from_aws(kind)?))
}

fn activation_date(row: &Value, now: i64) -> Option<i64> {
    // AWS JSON dates may include fractional seconds. A future timestamp
    // (including a millisecond epoch) cannot confirm an activation.
    let seconds = row["activationDate"].as_f64()? as i64;
    (1..=now).contains(&seconds).then_some(seconds)
}
