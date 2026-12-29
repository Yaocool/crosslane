use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};
use time::OffsetDateTime;

use super::{
    cost::{usd, AccountEstimate, BillingMonth},
    identity, EnterpriseClient, EnterpriseError, EnterpriseScope, EnterpriseUser, Plan, Service,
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

pub(super) struct ActivationLookup {
    month: BillingMonth,
    by_user: HashMap<String, Vec<ActiveSubscription>>,
}

struct ActiveSubscription {
    plan: Plan,
    activated_at: Option<i64>,
    upgraded: bool,
}

fn unique<T: PartialEq>(mut values: impl Iterator<Item = T>) -> Option<T> {
    let first = values.next()?;
    values.all(|value| value == first).then_some(first)
}

impl ActivationLookup {
    pub(super) fn estimate(&self, user: &EnterpriseUser) -> Option<AccountEstimate> {
        let rows = self
            .by_user
            .get(&user.user_id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        // A higher active direct grant may reach ListApplicationClaims before
        // its activation record appears. Never substitute a lower group's price.
        let direct = unique(
            user.direct_subscriptions
                .iter()
                .filter(|claim| rows.is_empty() || claim.status.as_deref() == Some("ACTIVE"))
                .filter_map(active_plan),
        );
        let plan = rows
            .iter()
            .map(|row| row.plan)
            .chain(direct)
            .max_by_key(|plan| plan.rank())?;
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
        let now = OffsetDateTime::now_utc();
        let mut lookup = ActivationLookup {
            month: BillingMonth::for_utc_date(now.date()),
            by_user: HashMap::new(),
        };
        let (groups, membership_verified) = match groups {
            GroupClaims::Application(groups) => (groups, false),
            GroupClaims::Inherited(groups) => (groups, true),
        };
        let group_plans: HashSet<_> = groups.iter().filter_map(active_plan).collect();
        let direct_plans: HashSet<_> = users
            .iter()
            .flat_map(|user| &user.direct_subscriptions)
            .filter_map(|claim| Some((claim.principal_id.as_str(), active_plan(claim)?)))
            .collect();
        if users.is_empty() || (group_plans.is_empty() && direct_plans.is_empty()) {
            return Ok(lookup);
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
        for row in &subscriptions {
            let Some((id, plan)) = active_subscription(row, scope) else {
                continue;
            };
            let direct = direct_plans.contains(&(id.as_str(), plan));
            // The list endpoint has application-wide group claims, not membership.
            let group = group_plans.contains(&plan)
                && (membership_verified || row["applicationArn"] == scope.application_arn);
            let is_direct = match row["aggregatedSubscriptionType"].as_str() {
                Some("INDIVIDUAL") if direct => true,
                Some("GROUP") if group => false,
                Some("INDIVIDUAL_AND_GROUP") if direct || group => direct,
                None if row.get("aggregatedSubscriptionType").is_none() && direct => true,
                _ => continue,
            };
            let activated_at = activation_date(row, now.unix_timestamp());
            let upgraded = is_direct
                && activated_at.is_some_and(|at| upgrades.matches(scope, &id, plan, at, now));
            lookup
                .by_user
                .entry(id)
                .or_default()
                .push(ActiveSubscription {
                    plan,
                    activated_at,
                    upgraded,
                });
        }
        Ok(lookup)
    }
}

fn active_subscription(row: &Value, scope: &EnterpriseScope) -> Option<(String, Plan)> {
    // This instance-wide API also returns Amazon Q subscriptions.
    let kind = row.pointer("/type/amazonQ")?.as_str()?;
    if !kind.starts_with("KIRO_ENTERPRISE_")
        || row["status"] != "ACTIVE"
        || !row["principal"]["group"].is_null()
        || row
            .get("instanceArn")
            .is_some_and(|arn| arn != &scope.instance_arn)
        || row
            .get("applicationArn")
            .is_some_and(|arn| arn != &scope.application_arn)
        || row
            .get("profileArn")
            .is_some_and(|arn| arn != &scope.profile_arn)
        || row
            .get("subscriptionRegion")
            .is_some_and(|region| region != &scope.kiro_region)
    {
        return None;
    }
    let id = identity::user_id(row.pointer("/principal/user")?.as_str()?)?;
    Some((id, Plan::from_aws(kind)?))
}

fn activation_date(row: &Value, now: i64) -> Option<i64> {
    // AWS JSON dates may include fractional seconds. A future timestamp
    // (including a millisecond epoch) cannot confirm an active subscription.
    let seconds = row["activationDate"].as_f64()? as i64;
    (1..=now).contains(&seconds).then_some(seconds)
}
