use super::*;
use crate::enterprise::cost::{usd, BillingMonth};

const TARGET: &str = "AWSZornControlPlaneService.ListUserSubscriptions";

fn active() -> Value {
    json!({
        "principal":{"user":USER},
        "type":{"amazonQ":"KIRO_ENTERPRISE_PRO_PLUS"},
        "aggregatedSubscriptionType":"INDIVIDUAL",
        "status":"ACTIVE",
        "activationDate":1_767_225_600.875
    })
}

#[tokio::test]
async fn users_and_show_join_kiro_activation_across_pages_by_canonical_id() {
    let mut claim = direct("Q_DEVELOPER_STANDALONE_PRO_PLUS");
    claim["newType"] = json!({"amazonQ":"Q_DEVELOPER_STANDALONE_PRO"});
    let (server, client) = fixture(vec![claim]).await;
    let mut other_product = active();
    other_product["type"]["amazonQ"] = json!("Q_DEVELOPER_STANDALONE_PRO_PLUS");
    other_product["activationDate"] = json!(1_700_000_000);
    let mut kiro = active();
    kiro["principal"]["user"] = json!(format!("arn:aws:identitystore:::user/{USER}"));
    kiro["private"] = json!(SECRET);
    let request =
        json!({"instanceArn":INSTANCE,"subscriptionRegion":"us-east-1","maxResults":1000});
    let mut next = request.clone();
    next["nextToken"] = json!("second");
    for (body, response) in [
        (
            request,
            json!({"subscriptions":[other_product],"nextToken":"second"}),
        ),
        (next, json!({"subscriptions":[kiro]})),
    ] {
        Mock::given(header("x-amz-target", TARGET))
            .and(body_json(body))
            .respond_with(ResponseTemplate::new(200).set_body_json(response))
            .expect(3)
            .mount(&server)
            .await;
    }
    let selector = ScopeSelector::default();
    let list = client.users(&selector).await.unwrap();
    let show = client.user_subscription(&selector, USER).await.unwrap();
    assert_eq!(list.users[0].activated_at, Some(1_767_225_600));
    assert_eq!(show.user.activated_at, list.users[0].activated_at);
    assert_eq!(
        list.users[0].direct_subscriptions[0].pending_plan,
        Some(Plan::Pro)
    );
    assert_eq!(list.users[0].estimated_monthly_cost_usd, Some(40.0));
    assert_eq!(show.user.estimated_monthly_cost_usd, Some(40.0));
    let report = client.user_summary(&selector).await.unwrap();
    assert_eq!(report.summary.by_plan[1].account_count, 1);
    assert_eq!(
        report.summary.total_estimated_monthly_cost_usd,
        list.users[0].estimated_monthly_cost_usd
    );
    assert!(json!(list).get("summary").is_none());
    assert!(json!(show).get("summary").is_none());
    let summary = json!(report);
    assert_eq!(summary.as_object().unwrap().len(), 1);
    assert!(summary["summary"].is_object());
    for private in [
        USER,
        PROFILE,
        APPLICATION,
        "user@example.invalid",
        "Fixture User",
    ] {
        assert!(!summary.to_string().contains(private));
    }
    for output in [json!(list), json!(show), summary] {
        assert!(output.get("activation_lookup_error").is_none());
        assert!(!output.to_string().contains(SECRET));
    }
    let requests = server.received_requests().await.unwrap();
    let sub = requests
        .iter()
        .find(|r| r.headers.get("x-amz-target").is_some_and(|t| t == TARGET))
        .unwrap();
    assert!(sub.headers["authorization"]
        .to_str()
        .unwrap()
        .contains("/us-west-2/user-subscriptions/aws4_request"));
}

#[tokio::test]
async fn group_activation_belongs_to_the_user_and_does_not_create_a_direct_claim() {
    let (server, client) = fixture(vec![claim(
        json!({"group":"team"}),
        "KIRO_ENTERPRISE_PRO_PLUS",
    )])
    .await;
    let mut group = active();
    group["aggregatedSubscriptionType"] = json!("GROUP");
    group["applicationArn"] = json!(APPLICATION);
    target(&server, TARGET, json!({"subscriptions":[group]})).await;
    let list = client.users(&ScopeSelector::default()).await.unwrap();
    assert_eq!(list.users[0].activated_at, Some(1_767_225_600));
    assert_eq!(json!(list.users[0])["estimated_monthly_cost_usd"], 40.0);
    let report = client
        .user_summary(&ScopeSelector::default())
        .await
        .unwrap();
    assert_eq!(
        report.summary.by_plan[1].estimated_monthly_cost_usd,
        Some(40.0)
    );
    assert!(list.users[0].direct_subscriptions.is_empty());
    assert_eq!(list.group_subscriptions.len(), 1);
}

#[tokio::test]
async fn unscoped_group_activation_requires_verified_membership() {
    let (server, client) = fixture(vec![claim(
        json!({"group":"team"}),
        "KIRO_ENTERPRISE_PRO_PLUS",
    )])
    .await;
    let mut group = active();
    group["aggregatedSubscriptionType"] = json!("GROUP");
    target(&server, TARGET, json!({"subscriptions":[group]})).await;
    let selector = ScopeSelector::default();
    let list = client.users(&selector).await.unwrap();
    assert_eq!(list.users[0].activated_at, None);
    assert_eq!(
        json!(list.users[0]).get("estimated_monthly_cost_usd"),
        Some(&Value::Null)
    );
    assert_eq!(list.activation_lookup_error, None);
    let report = client.user_summary(&selector).await.unwrap();
    assert_eq!(report.summary.total_accounts, 0);
    assert_eq!(report.summary.unestimated_accounts, 0);
    assert_eq!(report.summary.total_estimated_monthly_cost_usd, Some(0.0));
    assert!(server.received_requests().await.unwrap().iter().all(|r| r
        .headers
        .get("x-amz-target")
        .is_none_or(|t| t != "AWSIdentityStore.ListGroupMembershipsForMember")));
    let nonmember = client.user_subscription(&selector, USER).await.unwrap();
    assert_eq!(nonmember.user.activated_at, None);
    Mock::given(header(
        "x-amz-target",
        "AWSIdentityStore.ListGroupMembershipsForMember",
    ))
    .respond_with(
        ResponseTemplate::new(200).set_body_json(json!({"GroupMemberships":[{
            "IdentityStoreId":"d-1111222233", "GroupId":"team", "MemberId":{"UserId":USER}
        }]})),
    )
    .with_priority(1)
    .mount(&server)
    .await;
    let member = client.user_subscription(&selector, USER).await.unwrap();
    assert_eq!(member.user.activated_at, Some(1_767_225_600));
    assert_eq!(json!(member.user)["estimated_monthly_cost_usd"], 40.0);
    assert!(member.user.direct_subscriptions.is_empty());
}

#[tokio::test]
async fn unrelated_plans_do_not_mask_a_matching_activation() {
    let mut claim = direct("KIRO_ENTERPRISE_PRO_PLUS");
    claim.as_object_mut().unwrap().remove("status");
    let (server, client) = fixture(vec![claim]).await;
    let mut other = active();
    other["type"]["amazonQ"] = json!("KIRO_ENTERPRISE_POWER");
    other["activationDate"] = json!(1_700_000_000);
    target(
        &server,
        TARGET,
        json!({"subscriptions":[other, active(), other]}),
    )
    .await;
    let selector = ScopeSelector::default();
    let list = client.users(&selector).await.unwrap();
    let show = client.user_subscription(&selector, USER).await.unwrap();
    assert_eq!(list.users[0].activated_at, Some(1_767_225_600));
    assert_eq!(show.user.activated_at, list.users[0].activated_at);
}

#[tokio::test]
async fn users_without_a_claim_in_this_application_appear_only_in_the_directory() {
    let (server, client) = fixture(vec![direct("KIRO_ENTERPRISE_PRO_PLUS")]).await;
    let mut second = user();
    second["UserId"] = json!("22222222-2222-4222-8222-222222222222");
    Mock::given(header("x-amz-target", "AWSIdentityStore.ListUsers"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"Users":[second, user()]})))
        .with_priority(1)
        .mount(&server)
        .await;
    let mut first = active();
    first
        .as_object_mut()
        .unwrap()
        .remove("aggregatedSubscriptionType");
    let mut unassigned = active();
    unassigned["principal"]["user"] = second["UserId"].clone();
    let mut foreign = active();
    foreign["applicationArn"] = json!("other-application");
    foreign["activationDate"] = json!(1_700_000_000);
    target(
        &server,
        TARGET,
        json!({"subscriptions":[first, foreign, unassigned]}),
    )
    .await;
    let list = client.users(&ScopeSelector::default()).await.unwrap();
    assert_eq!(list.users.len(), 2);
    assert!(list.users[0].direct_subscriptions.is_empty());
    assert_eq!(list.users[0].activated_at, None);
    assert_eq!(list.users[1].activated_at, Some(1_767_225_600));
    let report = client
        .user_summary(&ScopeSelector::default())
        .await
        .unwrap();
    assert_eq!(
        json!(report.summary),
        json!({
            "total_accounts": 1,
            "total_estimated_monthly_cost_usd": 40.0,
            "unestimated_accounts": 0,
            "by_plan": [
                {"plan":"pro","account_count":0,"estimated_monthly_cost_usd":0.0,"unestimated_accounts":0},
                {"plan":"pro-plus","account_count":1,"estimated_monthly_cost_usd":40.0,"unestimated_accounts":0},
                {"plan":"pro-max","account_count":0,"estimated_monthly_cost_usd":0.0,"unestimated_accounts":0},
                {"plan":"power","account_count":0,"estimated_monthly_cost_usd":0.0,"unestimated_accounts":0}
            ]
        })
    );
}

#[tokio::test]
async fn summary_counts_billable_users_once_across_pages_and_only_sums_known_costs() {
    let group_user = "22222222-2222-4222-8222-222222222222";
    let undated_user = "33333333-3333-4333-8333-333333333333";
    let ambiguous_user = "44444444-4444-4444-8444-444444444444";
    let (server, client) = fixture(vec![
        direct("KIRO_ENTERPRISE_PRO_PLUS"),
        direct("KIRO_ENTERPRISE_PRO_PLUS"),
        claim(json!({"group":"team"}), "KIRO_ENTERPRISE_POWER"),
        json!({"principal":{"user":ambiguous_user},"type":{"amazonQ":"KIRO_ENTERPRISE_PRO_MAX"}}),
        json!({"principal":{"user":ambiguous_user},"type":{"amazonQ":"KIRO_ENTERPRISE_PRO"}}),
    ])
    .await;
    let directory_user = |id: &str| json!({"UserId":id, "IdentityStoreId":"d-1111222233"});
    for (request, page) in [
        (
            json!({"IdentityStoreId":"d-1111222233","MaxResults":100}),
            json!({"Users":[user(),directory_user(group_user)], "NextToken":"next"}),
        ),
        (
            json!({"IdentityStoreId":"d-1111222233","MaxResults":100,"NextToken":"next"}),
            json!({"Users":[directory_user(undated_user),directory_user(ambiguous_user)]}),
        ),
    ] {
        Mock::given(header("x-amz-target", "AWSIdentityStore.ListUsers"))
            .and(body_json(request))
            .respond_with(ResponseTemplate::new(200).set_body_json(page))
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    let mut group = active();
    group["principal"]["user"] = json!(group_user);
    group["applicationArn"] = json!(APPLICATION);
    group["aggregatedSubscriptionType"] = json!("GROUP");
    group["type"]["amazonQ"] = json!("KIRO_ENTERPRISE_POWER");
    let mut undated = group.clone();
    undated["principal"]["user"] = json!(undated_user);
    undated["activationDate"] = Value::Null;
    target(
        &server,
        TARGET,
        json!({"subscriptions":[active(), group, undated]}),
    )
    .await;

    let summary = client
        .user_summary(&ScopeSelector::default())
        .await
        .unwrap()
        .summary;
    assert_eq!(summary.total_accounts, 3);
    assert_eq!(summary.unestimated_accounts, 1);
    assert_eq!(summary.total_estimated_monthly_cost_usd, Some(240.0));
    assert_eq!(summary.by_plan[1].account_count, 1);
    assert_eq!(summary.by_plan[3].account_count, 2);
    assert_eq!(summary.by_plan[3].unestimated_accounts, 1);
    assert_eq!(summary.by_plan[3].estimated_monthly_cost_usd, Some(200.0));
    assert_eq!(
        summary
            .by_plan
            .iter()
            .map(|p| p.account_count)
            .sum::<usize>(),
        summary.total_accounts
    );
    assert_eq!(
        summary
            .by_plan
            .iter()
            .map(|p| p.unestimated_accounts)
            .sum::<usize>(),
        summary.unestimated_accounts
    );
}

#[tokio::test]
async fn group_and_malformed_rows_cannot_supply_a_direct_activation() {
    let (server, client) = fixture(vec![direct("KIRO_ENTERPRISE_PRO_PLUS")]).await;
    let mut group = active();
    group["aggregatedSubscriptionType"] = json!("GROUP");
    group["applicationArn"] = json!(APPLICATION);
    let mut unknown = active();
    unknown["aggregatedSubscriptionType"] = json!("UNKNOWN");
    let mut mixed = active();
    mixed["principal"]["group"] = json!("team");
    target(
        &server,
        TARGET,
        json!({"subscriptions":[group, unknown, mixed]}),
    )
    .await;
    let list = client.users(&ScopeSelector::default()).await.unwrap();
    assert_eq!(list.users[0].activated_at, None);
}

#[tokio::test]
async fn equivalent_direct_and_group_activations_do_not_conflict() {
    let (server, client) = fixture(vec![
        direct("KIRO_ENTERPRISE_PRO_PLUS"),
        claim(json!({"group":"team"}), "KIRO_ENTERPRISE_PRO_PLUS"),
    ])
    .await;
    let mut both = active();
    both["aggregatedSubscriptionType"] = json!("INDIVIDUAL_AND_GROUP");
    both["applicationArn"] = json!(APPLICATION);
    target(&server, TARGET, json!({"subscriptions":[active(), both]})).await;
    let list = client.users(&ScopeSelector::default()).await.unwrap();
    assert_eq!(list.users[0].activated_at, Some(1_767_225_600));
    assert_eq!(list.users[0].estimated_monthly_cost_usd, Some(40.0));
    let report = client
        .user_summary(&ScopeSelector::default())
        .await
        .unwrap();
    assert_eq!(report.summary.by_plan[1].account_count, 1);
    assert_eq!(report.summary.total_estimated_monthly_cost_usd, Some(40.0));
}

#[tokio::test]
async fn cancelled_counts_for_billing_and_pending_stays_in_the_directory_only() {
    // ListApplicationClaims can omit both statuses. Only the per-user rows
    // distinguish an unactivated grant from a cancelled subscription.
    let pending_id = "22222222-2222-4222-8222-222222222222";
    let (server, client) = fixture(vec![
        json!({"principal":{"user":USER},"type":{"amazonQ":"KIRO_ENTERPRISE_POWER"}}),
        json!({"principal":{"user":pending_id},"type":{"amazonQ":"KIRO_ENTERPRISE_PRO_MAX"}}),
    ])
    .await;
    Mock::given(header("x-amz-target", "AWSIdentityStore.ListUsers"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "Users":[user(),{"UserId":pending_id,"IdentityStoreId":"d-1111222233"}]
        })))
        .with_priority(1)
        .mount(&server)
        .await;
    let mut cancelled = active();
    cancelled["type"]["amazonQ"] = json!("KIRO_ENTERPRISE_POWER");
    cancelled["status"] = json!("CANCELLED");
    cancelled["activationDate"] = json!(1_700_000_000);
    let pending = json!({
        "principal":{"user":pending_id},"type":{"amazonQ":"KIRO_ENTERPRISE_PRO_MAX"},
        "aggregatedSubscriptionType":"INDIVIDUAL","status":"PENDING"
    });
    target(
        &server,
        TARGET,
        json!({"subscriptions":[cancelled, pending]}),
    )
    .await;

    let selector = ScopeSelector::default();
    let list = client.users(&selector).await.unwrap();
    let show = client.user_subscription(&selector, USER).await.unwrap();
    let summary = client.user_summary(&selector).await.unwrap().summary;
    assert_eq!(list.users.len(), 2);
    for user in [&list.users[0], &show.user] {
        assert_eq!(user.activated_at, Some(1_700_000_000));
        assert_eq!(user.estimated_monthly_cost_usd, Some(200.0));
    }
    assert_eq!(
        list.users[1].direct_subscriptions[0].plan,
        Some(Plan::ProMax)
    );
    assert_eq!(list.users[1].activated_at, None);
    assert_eq!(list.users[1].estimated_monthly_cost_usd, None);
    assert_eq!(summary.total_accounts, 1);
    assert_eq!(summary.unestimated_accounts, 0);
    assert_eq!(summary.by_plan[2].account_count, 0);
    assert_eq!(summary.by_plan[2].unestimated_accounts, 0);
    assert_eq!(summary.by_plan[2].estimated_monthly_cost_usd, Some(0.0));
    assert_eq!(summary.by_plan[3].account_count, 1);
    assert_eq!(summary.by_plan[3].unestimated_accounts, 0);
    assert_eq!(summary.by_plan[3].estimated_monthly_cost_usd, Some(200.0));
    assert_eq!(summary.total_estimated_monthly_cost_usd, Some(200.0));
}

#[tokio::test]
async fn null_optional_fields_do_not_hide_pending_or_cancelled_direct_rows() {
    for (status, count, cost) in [("PENDING", 0, None), ("CANCELLED", 1, Some(40.0))] {
        let mut grant = direct("KIRO_ENTERPRISE_PRO_PLUS");
        grant["status"] = Value::Null;
        let (server, client) = fixture(vec![grant]).await;
        let mut row = active();
        row["status"] = json!(status);
        for key in [
            "aggregatedSubscriptionType",
            "applicationArn",
            "profileArn",
            "instanceArn",
            "subscriptionRegion",
        ] {
            row[key] = Value::Null;
        }
        target(&server, TARGET, json!({"subscriptions":[row]})).await;
        let selector = ScopeSelector::default();
        let list = client.users(&selector).await.unwrap();
        let summary = client.user_summary(&selector).await.unwrap().summary;
        assert_eq!(list.users[0].estimated_monthly_cost_usd, cost);
        assert_eq!(summary.total_accounts, count, "{status}");
        assert_eq!(summary.unestimated_accounts, 0);
        assert_eq!(
            summary.total_estimated_monthly_cost_usd,
            Some(cost.unwrap_or_default())
        );
    }
}

#[tokio::test]
async fn a_non_billable_direct_row_blocks_only_its_own_grant_fallback() {
    let mut grant = direct("KIRO_ENTERPRISE_PRO_PLUS");
    grant.as_object_mut().unwrap().remove("status");
    let mut inactive = active();
    inactive["status"] = json!("INACTIVE");
    let selector = ScopeSelector::default();
    for (rows, count, amount) in [
        (vec![inactive.clone()], 0, 0.0),
        (vec![inactive.clone(), active()], 1, 40.0),
        (vec![active(), inactive], 1, 40.0),
    ] {
        let (server, client) = fixture(vec![grant.clone()]).await;
        target(&server, TARGET, json!({"subscriptions":rows})).await;
        let summary = client.user_summary(&selector).await.unwrap().summary;
        assert_eq!(summary.total_accounts, count);
        assert_eq!(summary.unestimated_accounts, 0);
        assert_eq!(summary.total_estimated_monthly_cost_usd, Some(amount));
    }
}

#[test]
fn malformed_status_is_not_a_statusless_grant() {
    let mut grant = direct("KIRO_ENTERPRISE_PRO_PLUS");
    grant["status"] = json!({"invalid":SECRET});
    let error = SubscriptionClaim::parse(&grant).unwrap_err();
    assert_eq!(error.code, "upstream_protocol_error");
    assert!(!json!(error).to_string().contains(SECRET));
}

#[tokio::test]
async fn only_a_matching_subscription_with_malformed_status_fails_the_lookup() {
    let selector = ScopeSelector::default();
    let mut row = active();
    row["aggregatedSubscriptionType"] = json!("GROUP");
    row["applicationArn"] = json!(APPLICATION);
    row["status"] = json!({"invalid":SECRET});
    let mut other = row.clone();
    other["principal"]["user"] = json!("22222222-2222-4222-8222-222222222222");
    let mut unscoped = row.clone();
    unscoped["applicationArn"] = Value::Null;
    let (server, client) = fixture(vec![claim(
        json!({"group":"team"}),
        "KIRO_ENTERPRISE_PRO_PLUS",
    )])
    .await;
    Mock::given(header("x-amz-target", TARGET))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"subscriptions":[other, unscoped]})),
        )
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&server)
        .await;
    target(&server, TARGET, json!({"subscriptions":[row]})).await;
    let summary = client.user_summary(&selector).await.unwrap().summary;
    assert_eq!(summary.total_accounts, 0);
    let list = client.users(&selector).await.unwrap();
    assert_eq!(
        list.activation_lookup_error,
        Some("upstream_protocol_error")
    );
    assert_eq!(list.users[0].estimated_monthly_cost_usd, None);
    let error = client.user_summary(&selector).await.unwrap_err();
    assert_eq!(error.http_status, 502);
    assert_eq!(error.code, "upstream_protocol_error");
    assert!(!json!(error).to_string().contains(SECRET));
}

#[tokio::test]
async fn pending_direct_tier_does_not_override_a_billable_group_subscription() {
    let (server, client) = fixture(vec![
        direct("KIRO_ENTERPRISE_POWER"),
        claim(json!({"group":"team"}), "KIRO_ENTERPRISE_PRO_PLUS"),
    ])
    .await;
    let mut pending = active();
    pending["type"]["amazonQ"] = json!("KIRO_ENTERPRISE_POWER");
    pending["status"] = json!("PENDING");
    let mut group = active();
    group["aggregatedSubscriptionType"] = json!("GROUP");
    group["applicationArn"] = json!(APPLICATION);
    target(&server, TARGET, json!({"subscriptions":[pending, group]})).await;
    let selector = ScopeSelector::default();
    let summary = client.user_summary(&selector).await.unwrap().summary;
    assert_eq!(summary.by_plan[3].account_count, 0);
    assert_eq!(summary.by_plan[1].account_count, 1);
    assert_eq!(summary.total_estimated_monthly_cost_usd, Some(40.0));
}

#[tokio::test]
async fn unrelated_pending_rows_cannot_hide_a_cancelled_direct_claim_without_a_date() {
    let mut cancelled = direct("KIRO_ENTERPRISE_PRO_PLUS");
    cancelled["status"] = json!("CANCELLED");
    let (server, client) = fixture(vec![
        cancelled,
        claim(json!({"group":"team"}), "KIRO_ENTERPRISE_PRO_PLUS"),
    ])
    .await;
    let mut group = active();
    group["status"] = json!("PENDING");
    group["aggregatedSubscriptionType"] = json!("GROUP");
    group["applicationArn"] = json!(APPLICATION);
    let mut other_profile = active();
    other_profile["status"] = json!("PENDING");
    other_profile["profileArn"] = json!(format!("{PROFILE}-other"));
    target(
        &server,
        TARGET,
        json!({"subscriptions":[group, other_profile]}),
    )
    .await;
    let summary = client
        .user_summary(&ScopeSelector::default())
        .await
        .unwrap()
        .summary;
    assert_eq!(summary.by_plan[1].account_count, 1);
    assert_eq!(summary.by_plan[1].unestimated_accounts, 1);
    assert_eq!(summary.total_accounts, 1);
    assert_eq!(summary.unestimated_accounts, 1);
    assert_eq!(summary.total_estimated_monthly_cost_usd, None);
}

#[tokio::test]
async fn cancelled_group_grant_uses_the_same_proration_and_counts_each_user_once() {
    let mut grant = claim(json!({"group":"team"}), "KIRO_ENTERPRISE_PRO_PLUS");
    grant["status"] = json!("CANCELLED");
    let (server, client) = fixture(vec![grant]).await;
    let now = time::OffsetDateTime::now_utc();
    let mut row = active();
    row["aggregatedSubscriptionType"] = json!("GROUP");
    row["applicationArn"] = json!(APPLICATION);
    row["status"] = json!("CANCELLED");
    row["activationDate"] = json!(now.unix_timestamp());
    target(&server, TARGET, json!({"subscriptions":[row, row]})).await;
    let selector = ScopeSelector::default();
    let list = client.users(&selector).await.unwrap();
    let summary = client.user_summary(&selector).await.unwrap().summary;
    let expected =
        BillingMonth::for_utc_date(now.date()).estimate_cents(Plan::ProPlus, now.unix_timestamp());
    assert_eq!(list.users[0].activated_at, Some(now.unix_timestamp()));
    assert_eq!(
        list.users[0].estimated_monthly_cost_usd,
        Some(usd(expected))
    );
    assert_eq!(summary.by_plan[1].account_count, 1);
    assert_eq!(
        summary.total_estimated_monthly_cost_usd,
        Some(usd(expected))
    );
}

#[tokio::test]
async fn pending_and_unknown_claim_statuses_do_not_match_active_instance_subscriptions() {
    let mut pending = direct("KIRO_ENTERPRISE_PRO_PLUS");
    pending["status"] = json!("PENDING");
    let mut canceled = claim(json!({"group":"team"}), "KIRO_ENTERPRISE_PRO_PLUS");
    canceled["status"] = json!("CANCELED");
    let (server, client) = fixture(vec![pending, canceled]).await;
    let mut both = active();
    both["aggregatedSubscriptionType"] = json!("INDIVIDUAL_AND_GROUP");
    both["applicationArn"] = json!(APPLICATION);
    target(&server, TARGET, json!({"subscriptions":[both]})).await;
    let list = client.users(&ScopeSelector::default()).await.unwrap();
    assert_eq!(list.users[0].activated_at, None);
    assert_eq!(list.users[0].estimated_monthly_cost_usd, None);
    assert_eq!(list.users[0].direct_subscriptions.len(), 1);
    assert_eq!(list.group_subscriptions.len(), 1);
}

#[tokio::test]
async fn activation_ignores_other_users_scopes_plans_and_non_activation_dates() {
    let (server, client) = fixture(vec![direct("KIRO_ENTERPRISE_PRO_PLUS")]).await;
    let mut rows = vec![];
    for (path, value) in [
        (
            "/principal/user",
            json!("11111111-1111-4111-8111-111111111112"),
        ),
        ("/type/amazonQ", json!("KIRO_ENTERPRISE_PRO")),
        ("/status", json!("PENDING")),
        ("/activationDate", Value::Null),
        ("/activationDate", json!(1_767_225_600_000_i64)),
        ("/activationDate", json!(-10)),
        ("/activationDate", json!(SECRET)),
    ] {
        let mut row = active();
        *row.pointer_mut(path).unwrap() = value;
        rows.push(row);
    }
    for field in ["applicationArn", "instanceArn", "subscriptionRegion"] {
        let mut row = active();
        row[field] = json!("unrelated");
        rows.push(row);
    }
    let mut undated = active();
    undated.as_object_mut().unwrap().remove("activationDate");
    undated["lastActivityDate"] = json!(1_767_225_600);
    rows.push(undated);
    target(&server, TARGET, json!({"subscriptions":rows})).await;
    let result = client.users(&ScopeSelector::default()).await.unwrap();
    assert_eq!(result.activation_lookup_error, None);
    assert_eq!(json!(result)["users"][0]["activated_at"], Value::Null);
}

async fn overlapping_plans(power_dates: &[Value]) -> (EnterpriseUser, UserSummary) {
    let (server, client) = fixture(vec![
        direct("KIRO_ENTERPRISE_PRO_PLUS"),
        claim(json!({"group":"team"}), "KIRO_ENTERPRISE_POWER"),
    ])
    .await;
    let mut power = active();
    power["type"]["amazonQ"] = json!("KIRO_ENTERPRISE_POWER");
    power["aggregatedSubscriptionType"] = json!("GROUP");
    power["applicationArn"] = json!(APPLICATION);
    power["profileArn"] = json!(PROFILE);
    let mut rows = vec![active()];
    for date in power_dates {
        power["activationDate"] = date.clone();
        rows.push(power.clone());
    }
    rows.push(active());
    target(&server, TARGET, json!({"subscriptions":rows})).await;
    let selector = ScopeSelector::default();
    let mut list = client.users(&selector).await.unwrap();
    let summary = client.user_summary(&selector).await.unwrap().summary;
    assert_eq!(list.users.len(), 1);
    assert_eq!(summary.total_accounts, 1);
    assert_eq!(summary.by_plan[1].account_count, 0);
    assert_eq!(summary.by_plan[3].account_count, 1);
    (list.users.pop().unwrap(), summary)
}

#[tokio::test]
async fn overlapping_active_plans_bill_the_highest_confirmed_tier_once() {
    let (user, summary) = overlapping_plans(&[Value::Null, json!(1_700_000_000)]).await;
    assert_eq!(user.activated_at, Some(1_700_000_000));
    assert_eq!(user.estimated_monthly_cost_usd, Some(200.0));
    assert_eq!(summary.total_estimated_monthly_cost_usd, Some(200.0));
}

#[tokio::test]
async fn missing_or_conflicting_dates_do_not_fall_back_to_a_cheaper_tier() {
    for dates in [
        vec![Value::Null],
        vec![json!(1_700_000_000), json!(1_720_000_000)],
    ] {
        let (user, summary) = overlapping_plans(&dates).await;
        assert_eq!(user.activated_at, None);
        assert_eq!(user.estimated_monthly_cost_usd, None);
        assert_eq!(summary.by_plan[3].unestimated_accounts, 1);
        assert_eq!(summary.total_estimated_monthly_cost_usd, None);
    }
}

#[tokio::test]
async fn an_active_higher_direct_grant_cannot_be_priced_from_a_lower_group_row() {
    let (server, client) = fixture(vec![
        direct("KIRO_ENTERPRISE_PRO_MAX"),
        claim(json!({"group":"team"}), "KIRO_ENTERPRISE_PRO_PLUS"),
    ])
    .await;
    let mut group = active();
    group["aggregatedSubscriptionType"] = json!("GROUP");
    group["applicationArn"] = json!(APPLICATION);
    target(&server, TARGET, json!({"subscriptions":[group]})).await;
    let selector = ScopeSelector::default();
    let list = client.users(&selector).await.unwrap();
    let summary = client.user_summary(&selector).await.unwrap().summary;
    assert_eq!(list.users[0].activated_at, None);
    assert_eq!(list.users[0].estimated_monthly_cost_usd, None);
    assert_eq!(summary.by_plan[1].account_count, 0);
    assert_eq!(summary.by_plan[2].account_count, 1);
    assert_eq!(summary.by_plan[2].unestimated_accounts, 1);
    assert_eq!(summary.total_estimated_monthly_cost_usd, None);
}

#[tokio::test]
async fn multiple_confirmed_direct_grants_keep_the_highest_tier_while_rows_catch_up() {
    let high = direct("KIRO_ENTERPRISE_POWER");
    let mut low = direct("KIRO_ENTERPRISE_PRO");
    low["status"] = json!("CANCELLED");
    let mut old = active();
    old["type"]["amazonQ"] = json!("KIRO_ENTERPRISE_PRO");
    old["status"] = json!("CANCELLED");
    let mut group = active();
    group["aggregatedSubscriptionType"] = json!("GROUP");
    group["applicationArn"] = json!(APPLICATION);
    for rows in [vec![old], vec![group], vec![]] {
        let (server, client) = fixture(vec![
            high.clone(),
            low.clone(),
            claim(json!({"group":"team"}), "KIRO_ENTERPRISE_PRO_PLUS"),
        ])
        .await;
        target(&server, TARGET, json!({"subscriptions":rows})).await;
        let selector = ScopeSelector::default();
        let list = client.users(&selector).await.unwrap();
        let summary = client.user_summary(&selector).await.unwrap().summary;
        assert_eq!(summary.total_accounts, 1);
        assert_eq!(summary.by_plan[3].account_count, 1);
        assert_eq!(summary.by_plan[3].unestimated_accounts, 1);
        assert_eq!(summary.total_estimated_monthly_cost_usd, None);
        assert_eq!(list.users[0].activated_at, None);
        assert_eq!(list.users[0].estimated_monthly_cost_usd, None);
    }
}

#[tokio::test]
async fn confirmed_claims_outrank_statusless_fallbacks_and_exclude_pending_tiers() {
    let mut cancelled = direct("KIRO_ENTERPRISE_PRO_PLUS");
    cancelled["status"] = json!("CANCELLED");
    let (server, client) = fixture(vec![
        json!({"principal":{"user":USER},"type":{"amazonQ":"KIRO_ENTERPRISE_POWER"}}),
        direct("KIRO_ENTERPRISE_PRO_MAX"),
        cancelled,
        direct("KIRO_ENTERPRISE_PRO"),
    ])
    .await;
    let mut pending = active();
    pending["type"]["amazonQ"] = json!("KIRO_ENTERPRISE_PRO_MAX");
    pending["status"] = json!("PENDING");
    target(&server, TARGET, json!({"subscriptions":[pending]})).await;
    let summary = client
        .user_summary(&ScopeSelector::default())
        .await
        .unwrap()
        .summary;
    assert_eq!(summary.total_accounts, 1);
    assert_eq!(summary.by_plan[1].account_count, 1);
    assert_eq!(summary.unestimated_accounts, 1);
    assert_eq!(summary.total_estimated_monthly_cost_usd, None);
}

async fn current_pro_max(server: &MockServer, date: i64) {
    Mock::given(header(
        "x-amz-target",
        "AWSZornControlPlaneService.ListApplicationClaims",
    ))
    .respond_with(ResponseTemplate::new(200).set_body_json(json!({
        "claims":[direct("KIRO_ENTERPRISE_PRO_MAX")]
    })))
    .with_priority(1)
    .mount(server)
    .await;
    let mut subscription = active();
    subscription["type"]["amazonQ"] = json!("KIRO_ENTERPRISE_PRO_MAX");
    subscription["activationDate"] = json!(date);
    target(server, TARGET, json!({"subscriptions":[subscription]})).await;
}

#[tokio::test]
async fn accepted_upgrade_uses_full_price_only_after_aws_confirms_the_target() {
    let (server, client) = fixture(vec![direct("KIRO_ENTERPRISE_PRO")]).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kiro-upgrades.json");
    let client = client.with_upgrade_file(path.clone());
    target(
        &server,
        "KiroControlPlaneQDeveloperService.UpdateAssignment",
        json!({}),
    )
    .await;
    let selector = ScopeSelector::default();
    let date = time::OffsetDateTime::now_utc().unix_timestamp();
    client
        .mutate(&selector, USER, Mutation::Upgrade(Plan::ProMax), false)
        .await
        .unwrap();
    // An accepted request alone does not make the requested tier active.
    let mut old = active();
    old["type"]["amazonQ"] = json!("KIRO_ENTERPRISE_PRO");
    Mock::given(header("x-amz-target", TARGET))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"subscriptions":[old]})))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let prior = client.user_summary(&selector).await.unwrap().summary;
    assert_eq!(prior.by_plan[0].account_count, 1);
    assert_eq!(prior.total_estimated_monthly_cost_usd, Some(20.0));
    assert_eq!(
        write_requests(&server.received_requests().await.unwrap()).len(),
        1
    );
    let stored = std::fs::read_to_string(&path).unwrap();
    for private in [
        PROFILE,
        APPLICATION,
        USER,
        "user@example.invalid",
        ACCESS,
        SECRET,
        TOKEN,
    ] {
        assert!(!stored.contains(private));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    // A fresh client and coordinator simulate a daemon restart.
    let (server, client) = fixture(vec![]).await;
    let client = client.with_upgrade_file(path);
    current_pro_max(&server, date).await;
    let list = client.users(&selector).await.unwrap();
    let show = client.user_subscription(&selector, USER).await.unwrap();
    let summary = client.user_summary(&selector).await.unwrap().summary;
    assert_eq!(list.users[0].activated_at, Some(date));
    assert_eq!(list.users[0].estimated_monthly_cost_usd, Some(100.0));
    assert_eq!(show.user.estimated_monthly_cost_usd, Some(100.0));
    assert_eq!(summary.total_accounts, 1);
    assert_eq!(summary.total_estimated_monthly_cost_usd, Some(100.0));
    assert_eq!(summary.by_plan[2].estimated_monthly_cost_usd, Some(100.0));
    assert!(write_requests(&server.received_requests().await.unwrap()).is_empty());
}

#[tokio::test]
async fn previews_rejections_and_pending_grants_keep_initial_proration() {
    for (dry_run, rejected, pending) in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let mut pro = direct("KIRO_ENTERPRISE_PRO");
        if pending {
            pro["status"] = json!("PENDING");
        }
        let (server, client) = fixture(vec![pro]).await;
        let response = if rejected {
            ResponseTemplate::new(403).set_body_json(json!({"__type":"AccessDeniedException"}))
        } else {
            ResponseTemplate::new(200).set_body_json(json!({}))
        };
        Mock::given(header(
            "x-amz-target",
            "KiroControlPlaneQDeveloperService.UpdateAssignment",
        ))
        .respond_with(response)
        .expect(u64::from(!dry_run))
        .mount(&server)
        .await;
        let selector = ScopeSelector::default();
        let now = time::OffsetDateTime::now_utc();
        let result = client
            .mutate(&selector, USER, Mutation::Upgrade(Plan::ProMax), dry_run)
            .await;
        assert_eq!(result.is_err(), rejected);
        current_pro_max(&server, now.unix_timestamp()).await;
        let expected = BillingMonth::for_utc_date(now.date())
            .estimate_cents(Plan::ProMax, now.unix_timestamp());
        let summary = client.user_summary(&selector).await.unwrap().summary;
        assert_eq!(
            summary.total_estimated_monthly_cost_usd,
            Some(usd(expected))
        );
    }
}

#[tokio::test]
async fn upgrade_evidence_is_scoped_to_the_target_subscription_and_month() {
    let mut claim = direct("KIRO_ENTERPRISE_PRO");
    claim.as_object_mut().unwrap().remove("status");
    let (server, client) = fixture(vec![claim]).await;
    target(
        &server,
        "KiroControlPlaneQDeveloperService.UpdateAssignment",
        json!({}),
    )
    .await;
    let date = time::OffsetDateTime::now_utc().unix_timestamp();
    let change = client
        .mutate(
            &ScopeSelector::default(),
            USER,
            Mutation::Upgrade(Plan::ProMax),
            false,
        )
        .await
        .unwrap();
    let records = client.upgrades().await;
    let now = time::OffsetDateTime::now_utc();
    let scope = change.scope;
    let later = now + time::Duration::days(32);
    assert!(records.matches(&scope, USER, Plan::ProMax, date, now));
    assert!(!records.matches(&scope, USER, Plan::Power, date, now));
    assert!(!records.matches(&scope, "other-user", Plan::ProMax, date, now));
    assert!(!records.matches(&scope, USER, Plan::ProMax, date, later));
    assert!(!records.matches(
        &scope,
        USER,
        Plan::ProMax,
        now.unix_timestamp() + 1,
        now + time::Duration::seconds(2)
    ));
    let mut other = scope.clone();
    other.profile_arn.push_str("-different");
    assert!(!records.matches(&other, USER, Plan::ProMax, date, now));
    let mut other = scope;
    other.application_arn.push_str("-different");
    assert!(!records.matches(&other, USER, Plan::ProMax, date, now));
}

#[tokio::test]
async fn a_second_upgrade_does_not_erase_the_still_active_tiers_charge() {
    let selector = ScopeSelector::default();
    let (first, client) = fixture(vec![direct("KIRO_ENTERPRISE_PRO")]).await;
    target(
        &first,
        "KiroControlPlaneQDeveloperService.UpdateAssignment",
        json!({}),
    )
    .await;
    let date = time::OffsetDateTime::now_utc().unix_timestamp();
    client
        .mutate(&selector, USER, Mutation::Upgrade(Plan::ProMax), false)
        .await
        .unwrap();
    current_pro_max(&first, date).await;
    client
        .mutate(&selector, USER, Mutation::Upgrade(Plan::Power), false)
        .await
        .unwrap();
    let summary = client.user_summary(&selector).await.unwrap().summary;
    assert_eq!(summary.by_plan[2].account_count, 1);
    assert_eq!(summary.by_plan[3].account_count, 0);
    assert_eq!(summary.total_estimated_monthly_cost_usd, Some(100.0));
}

#[tokio::test]
async fn a_local_history_error_does_not_retry_an_accepted_aws_write() {
    let (server, client) = fixture(vec![direct("KIRO_ENTERPRISE_PRO")]).await;
    target(
        &server,
        "KiroControlPlaneQDeveloperService.UpdateAssignment",
        json!({}),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kiro-upgrades.json");
    std::fs::write(&path, "not json").unwrap();
    let result = client
        .with_upgrade_file(path.clone())
        .mutate(
            &ScopeSelector::default(),
            USER,
            Mutation::Upgrade(Plan::ProMax),
            false,
        )
        .await
        .unwrap();
    assert_eq!(result.status, "api_accepted");
    assert_eq!(
        write_requests(&server.received_requests().await.unwrap()).len(),
        1
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), "not json");
}

#[tokio::test]
async fn a_new_assignment_clears_previous_upgrade_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kiro-upgrades.json");
    let selector = ScopeSelector::default();
    let (server, client) = fixture(vec![direct("KIRO_ENTERPRISE_PRO")]).await;
    target(
        &server,
        "KiroControlPlaneQDeveloperService.UpdateAssignment",
        json!({}),
    )
    .await;
    let now = time::OffsetDateTime::now_utc();
    client
        .with_upgrade_file(path.clone())
        .mutate(&selector, USER, Mutation::Upgrade(Plan::ProMax), false)
        .await
        .unwrap();
    let (server, client) = fixture(vec![]).await;
    let client = client.with_upgrade_file(path);
    target(
        &server,
        "KiroControlPlaneQDeveloperService.CreateAssignment",
        json!({}),
    )
    .await;
    client
        .mutate(&selector, USER, Mutation::Create(Plan::ProMax), false)
        .await
        .unwrap();
    current_pro_max(&server, now.unix_timestamp()).await;
    let expected =
        BillingMonth::for_utc_date(now.date()).estimate_cents(Plan::ProMax, now.unix_timestamp());
    let summary = client.user_summary(&selector).await.unwrap().summary;
    assert_eq!(
        summary.total_estimated_monthly_cost_usd,
        Some(usd(expected))
    );
}

#[tokio::test]
async fn an_explicitly_different_profile_cannot_contribute_activation_or_cost() {
    let (server, client) = fixture(vec![direct("KIRO_ENTERPRISE_PRO_PLUS")]).await;
    let mut row = active();
    row["profileArn"] = json!(format!("{PROFILE}-other"));
    target(&server, TARGET, json!({"subscriptions":[row]})).await;
    let selector = ScopeSelector::default();
    let list = client.users(&selector).await.unwrap();
    let summary = client.user_summary(&selector).await.unwrap().summary;
    assert_eq!(list.users[0].activated_at, None);
    assert_eq!(summary.total_estimated_monthly_cost_usd, None);
    assert_eq!(summary.unestimated_accounts, 1);
}

#[tokio::test]
async fn activation_during_the_subscription_query_is_not_in_the_future() {
    let (server, client) = fixture(vec![direct("KIRO_ENTERPRISE_PRO_PLUS")]).await;
    Mock::given(header("x-amz-target", TARGET))
        .respond_with(|_: &wiremock::Request| {
            let mut row = active();
            row["activationDate"] = json!(time::OffsetDateTime::now_utc().unix_timestamp() + 1);
            ResponseTemplate::new(200)
                .set_body_json(json!({"subscriptions":[row]}))
                .set_delay(std::time::Duration::from_millis(1100))
        })
        .mount(&server)
        .await;
    let list = client.users(&ScopeSelector::default()).await.unwrap();
    assert!(list.users[0].activated_at.is_some());
    assert!(list.users[0].estimated_monthly_cost_usd.is_some());
}

#[tokio::test]
async fn future_activation_does_not_turn_into_a_known_zero_cost() {
    let (server, client) = fixture(vec![direct("KIRO_ENTERPRISE_PRO_PLUS")]).await;
    let mut row = active();
    row["activationDate"] = json!(time::OffsetDateTime::now_utc().unix_timestamp() + 40 * 86_400);
    target(&server, TARGET, json!({"subscriptions":[row]})).await;
    let selector = ScopeSelector::default();
    let list = client.users(&selector).await.unwrap();
    let summary = client.user_summary(&selector).await.unwrap().summary;
    assert_eq!(list.users[0].activated_at, None);
    assert_eq!(list.users[0].estimated_monthly_cost_usd, None);
    assert_eq!(summary.by_plan[1].account_count, 1);
    assert_eq!(summary.unestimated_accounts, 1);
    assert_eq!(summary.total_estimated_monthly_cost_usd, None);
}

#[tokio::test]
async fn conflicting_activations_are_not_resolved_by_response_order() {
    let (server, client) = fixture(vec![direct("KIRO_ENTERPRISE_PRO_PLUS")]).await;
    let mut different = active();
    different["activationDate"] = json!(1_700_000_000);
    target(
        &server,
        TARGET,
        json!({"subscriptions":[active(),different,active()]}),
    )
    .await;
    let result = client.users(&ScopeSelector::default()).await.unwrap();
    assert_eq!(result.users[0].activated_at, None);
    assert_eq!(
        json!(result.users[0]).get("estimated_monthly_cost_usd"),
        Some(&Value::Null)
    );
}

#[tokio::test]
async fn failed_activation_lookup_cannot_report_zero_group_seats_or_count_statusless_claims() {
    for grant in [
        claim(json!({"group":"team"}), "KIRO_ENTERPRISE_PRO_PLUS"),
        json!({"principal":{"user":USER},"type":{"amazonQ":"KIRO_ENTERPRISE_PRO_PLUS"}}),
    ] {
        let (server, client) = fixture(vec![grant]).await;
        Mock::given(header("x-amz-target", TARGET))
            .respond_with(
                ResponseTemplate::new(403).set_body_json(json!({"__type":"AccessDeniedException"})),
            )
            .mount(&server)
            .await;
        let error = client
            .user_summary(&ScopeSelector::default())
            .await
            .unwrap_err();
        assert_eq!(error.code, "aws_access_denied");
        assert_eq!(error.http_status, 403);
    }
}

#[tokio::test]
async fn summary_propagates_invalid_subscription_pagination() {
    let (server, client) = fixture(vec![direct("KIRO_ENTERPRISE_PRO_PLUS")]).await;
    target(
        &server,
        TARGET,
        json!({"subscriptions":[active()],"nextToken":"repeated"}),
    )
    .await;
    let error = client
        .user_summary(&ScopeSelector::default())
        .await
        .unwrap_err();
    assert_eq!(error.code, "upstream_protocol_error");
    assert_eq!(error.http_status, 502);
}

#[tokio::test]
async fn failed_activation_page_preserves_claims_discards_partial_data_and_redacts_errors() {
    let (server, client) = fixture(vec![direct("KIRO_ENTERPRISE_PRO_PLUS")]).await;
    Mock::given(header("x-amz-target", TARGET))
        .and(body_json(
            json!({"instanceArn":INSTANCE,"subscriptionRegion":"us-east-1","maxResults":1000}),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"subscriptions":[active()],"nextToken":"next"})),
        )
        .expect(3)
        .mount(&server)
        .await;
    Mock::given(header("x-amz-target", TARGET))
        .and(body_json(json!({"instanceArn":INSTANCE,"subscriptionRegion":"us-east-1","maxResults":1000,"nextToken":"next"})))
        .respond_with(
            ResponseTemplate::new(400)
                .insert_header("x-amzn-requestid", "activation-access-denied")
                .set_body_json(json!({"__type":"AccessDeniedException","message":SECRET})),
        )
        .expect(3)
        .mount(&server)
        .await;
    let result = client.users(&ScopeSelector::default()).await.unwrap();
    assert_eq!(result.activation_lookup_error, Some("aws_access_denied"));
    assert!(json!(result).get("summary").is_none());
    let show = client
        .user_subscription(&ScopeSelector::default(), USER)
        .await
        .unwrap();
    assert_eq!(show.activation_lookup_error, result.activation_lookup_error);
    assert_eq!(show.user.activated_at, None);
    assert_eq!(show.user.estimated_monthly_cost_usd, None);
    let error = client
        .user_summary(&ScopeSelector::default())
        .await
        .unwrap_err();
    assert_eq!(error.code, "aws_access_denied");
    assert_eq!(error.http_status, 403);
    assert_eq!(error.operation.as_deref(), Some(TARGET));
    assert_eq!(error.upstream_status, Some(400));
    assert_eq!(
        error.upstream_request_id.as_deref(),
        Some("activation-access-denied")
    );
    assert!(!json!(error).to_string().contains(SECRET));
    assert_eq!(result.users[0].activated_at, None);
    assert_eq!(
        json!(result.users[0]).get("estimated_monthly_cost_usd"),
        Some(&Value::Null)
    );
    assert_eq!(
        result.users[0].direct_subscriptions[0].plan,
        Some(Plan::ProPlus)
    );
    assert!(!json!(result).to_string().contains(SECRET));
    client
        .subscriptions(&ScopeSelector::default())
        .await
        .unwrap();
    client
        .mutate(
            &ScopeSelector::default(),
            USER,
            Mutation::Upgrade(Plan::Power),
            true,
        )
        .await
        .unwrap();
}
