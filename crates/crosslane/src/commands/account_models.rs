//! Group account catalogs by exact model ID set, independently of display order.

use std::collections::BTreeMap;

use anyhow::Result;
use crosslane_ipc::protocol::{method, ProviderAccountListResult, ProviderAccountSummary};
use serde::Serialize;

use crate::client::AdminClient;
use crate::output::print_json;

#[derive(Serialize)]
struct Member<'a> {
    provider_id: &'a str,
    provider_kind: &'a str,
    id: &'a str,
    display_name: &'a str,
    enabled: bool,
    health: &'a str,
    source: &'a str,
}

#[derive(Serialize)]
struct Group<'a> {
    account_count: usize,
    accounts: Vec<Member<'a>>,
    model_count: Option<usize>,
    models: Option<Vec<&'a str>>,
}

fn group_accounts(accounts: &[ProviderAccountSummary]) -> Vec<Group<'_>> {
    let mut groups = BTreeMap::<Option<Vec<&str>>, Vec<Member>>::new();
    for account in accounts {
        let source = account.details["model_source"].as_str().unwrap_or({
            if account.supported_models.is_empty() {
                "unknown"
            } else {
                "cache"
            }
        });
        let models = (source != "unknown").then(|| {
            let mut ids = account
                .supported_models
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>();
            ids.sort_unstable();
            ids.dedup();
            ids
        });
        groups.entry(models).or_default().push(Member {
            provider_id: &account.provider_id,
            provider_kind: &account.provider_kind,
            id: &account.id,
            display_name: &account.display_name,
            enabled: account.enabled,
            health: &account.health,
            source,
        });
    }
    let mut groups = groups
        .into_iter()
        .map(|(models, accounts)| Group {
            account_count: accounts.len(),
            accounts,
            model_count: models.as_ref().map(Vec::len),
            models,
        })
        .collect::<Vec<_>>();
    groups.sort_by_key(|group| {
        (
            group.models.is_none(),
            std::cmp::Reverse(group.account_count),
        )
    });
    groups
}

pub async fn show(
    client: &mut AdminClient,
    provider: &str,
    provider_kind: Option<&str>,
    refresh: bool,
    json: bool,
) -> Result<()> {
    let result: ProviderAccountListResult = client
        .call(
            method::V2_ACCOUNT_LIST,
            serde_json::json!({
                "provider":provider, "provider_kind":provider_kind,
                "model_view":true, "refresh_models":refresh,
            }),
        )
        .await?;
    let groups = group_accounts(&result.accounts);
    if json {
        print_json(&serde_json::json!({
            "schema_version":result.schema_version, "scope":result.scope,
            "account_count":result.accounts.len(), "groups":groups,
            "complete":result.complete, "errors":result.errors
        }))?;
    } else {
        println!("共 {} 个账号，{} 组", result.accounts.len(), groups.len());
        for (index, group) in groups.iter().enumerate() {
            let count = group.model_count.map_or_else(
                || "模型未知，尝试 --refresh".into(),
                |n| format!("{n} 个模型"),
            );
            println!(
                "\n组 {} · {} 个账号 · {count}",
                index + 1,
                group.account_count
            );
            for account in &group.accounts {
                let source = match account.source {
                    "fallback" => "，静态兜底",
                    "static" => "，静态目录",
                    "stale" => "，旧缓存",
                    _ => "",
                };
                println!(
                    "  {}/{}  {}（{}{}）",
                    account.provider_id,
                    account.id,
                    account.display_name,
                    super::account::display_provider_health(account.health),
                    source
                );
            }
            if let Some(ids) = &group.models {
                for line in ids.chunks(3) {
                    println!("    {}", line.join("  "));
                }
            }
        }
        for (provider, error) in &result.errors {
            eprintln!("{provider}: {error}");
        }
    }
    if !result.complete {
        anyhow::bail!("部分提供源的账号模型查询失败")
    }
    Ok(())
}
