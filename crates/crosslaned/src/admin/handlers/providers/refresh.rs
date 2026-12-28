//! Resolve a batch against one snapshot. Keep the single-account RPC and
//! result shape intact for old clients, including the one-element Kiro array.
use std::collections::HashSet;

use crosslane_core::config::TasksConfig;
use crosslane_translate::sanitize_error_message as clean;
use futures::{stream, StreamExt};

use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    provider: Option<String>,
    #[serde(default)]
    ids: Vec<String>,
    #[serde(default)]
    all: bool,
    #[serde(default)]
    status_only: bool,
    concurrency: Option<usize>,
}

pub(in crate::admin::handlers) async fn batch(state: &Arc<AppState>, params: Value) -> Handled {
    let started = std::time::Instant::now();
    let params: Params = parse_params(params)?;
    if params.all != params.ids.is_empty() {
        return Err(RpcError::bad_params("specify either ids or all=true"));
    }
    let width = params
        .concurrency
        .unwrap_or_else(|| state.config.current().tasks.account_refresh_concurrency);
    if !(1..=TasksConfig::MAX_ACCOUNT_REFRESH_CONCURRENCY).contains(&width) {
        return Err(RpcError::bad_params("concurrency must be between 1 and 8"));
    }
    let status_only = params.status_only;
    let provider = params
        .provider
        .as_deref()
        .unwrap_or(if status_only { "kiro" } else { "all" });
    if status_only && provider != "kiro" {
        return Err(RpcError::bad_params("status-only requires provider kiro"));
    }
    let list: ProviderAccountListResult =
        serde_json::from_value(cached_account_list(state, json!({"provider":provider})).await?)
            .map_err(|e| RpcError::internal(e.to_string()))?;
    let mut errors = Vec::new();
    let mut targets = Vec::new();
    if params.all {
        for (provider, error) in list.errors {
            errors.push(format!("{provider}: {}", clean(&error)));
        }
        for account in list.accounts {
            targets.push(ResolvedAccountRef {
                provider_id: parse_provider_id(&account.provider_id)?,
                account_id: account.id,
            });
        }
    } else {
        let mut seen = HashSet::new();
        for id in params.ids {
            match split_account_ref(Some(provider), &id)
                .and_then(|(scope, name)| match_account_ref(&list, scope, name, &id))
            {
                Ok(target) => {
                    if seen.insert((target.provider_id.clone(), target.account_id.clone())) {
                        targets.push(target);
                    }
                }
                Err(error) => errors.push(format!("{}: {}", clean(&id), clean(&error.message))),
            }
        }
    }
    let has_kiro = targets
        .iter()
        .any(|target| target.provider_id.as_str() == "kiro");
    let kiro_targets = state
        .refresh_targets(
            &state.pool(),
            targets
                .iter()
                .filter(|t| t.provider_id.as_str() == "kiro")
                .map(|t| t.account_id.as_str()),
        )
        .await;
    let kiro_targets = &kiro_targets;
    let mut jobs = stream::iter(targets.into_iter().enumerate())
        .map(|(index, target)| async move {
            let result = if target.provider_id.as_str() == "kiro" {
                let id = target.account_id.as_str();
                Ok(Value::Array(vec![
                    kiro(state, id, kiro_targets.get(id), status_only).await,
                ]))
            } else {
                refresh_copilot(state, &target, started).await
            };
            (index, target, result)
        })
        .buffer_unordered(width)
        .collect::<Vec<_>>()
        .await;
    jobs.sort_unstable_by_key(|(index, _, _)| *index);
    // Each token was committed independently. A failed final status write
    // must not discard those receipts or suggest repeating token rotations.
    let save_error = if has_kiro {
        finish_kiro(state)
            .await
            .err()
            .map(|error| clean(&error.message))
    } else {
        None
    };
    let mut results = Vec::new();
    let mut succeeded = 0;
    for (_, target, result) in jobs {
        match result {
            Ok(mut value) => {
                if let Some(error) = save_error
                    .as_ref()
                    .filter(|_| target.provider_id.as_str() == "kiro")
                {
                    let row = &mut value[0];
                    if status_only {
                        row["ok"] = json!(false);
                        row["persisted"] = json!(false);
                        row["persistence_error"] = json!(error);
                    } else if row["ok"] == true {
                        row["status_error"] =
                            json!(format!("could not persist Kiro status: {error}"));
                    }
                }
                let row = value.as_array().and_then(|a| a.first()).unwrap_or(&value);
                if row["ok"] == false || row["persisted"] == false {
                    let reason = row["error"]
                        .as_str()
                        .or(row["persistence_error"].as_str())
                        .or(row["status_error"].as_str())
                        .unwrap_or("refresh failed");
                    errors.push(format!("{target}: {}", clean(reason)));
                } else {
                    succeeded += 1;
                }
                results.push(value);
            }
            Err(error) => errors.push(format!("{target}: {}", clean(&error.message))),
        }
    }
    Ok(json!({
        "scope": {"provider":provider},
        "status_only": status_only,
        "concurrency": width,
        "succeeded": succeeded,
        "complete": errors.is_empty(),
        "results": results,
        "errors": errors
    }))
}

async fn refresh_copilot(
    state: &Arc<AppState>,
    target: &ResolvedAccountRef,
    started: std::time::Instant,
) -> Handled {
    let _slot = state.maintenance_slot().await;
    let runtime = copilot_runtime(state, target.provider_id.as_str()).await?;
    to_value(
        runtime
            .refresh_account_since(&target.account_id, started)
            .await
            .map_err(provider_rpc_error)?,
    )
}

pub(in crate::admin::handlers) async fn kiro(
    state: &Arc<AppState>,
    id: &str,
    target: Option<&crate::state::RefreshTarget>,
    status_only: bool,
) -> Value {
    let Some(target) = target else {
        return json!({"id":id,"ok":false,"error":"account not found"});
    };
    let _slot = state.maintenance_slot().await;
    let pool = state.pool();
    let (changed, persistence_error) = if status_only {
        (false, None)
    } else {
        match state.refresh_target_token(&pool, target, true, None).await {
            Ok(outcome) if !outcome.changed => {
                return json!({"id":id,"ok":false,"error":"account or credential changed during refresh"})
            }
            Ok(outcome) => (
                outcome.changed,
                outcome.persistence_error.as_deref().map(clean),
            ),
            Err(error) => return json!({"id":id,"ok":false,"error":clean(&error.to_string())}),
        }
    };
    let status = crate::tasks::refresh_account_status(state, &pool, target, status_only)
        .await
        .unwrap_or_else(|error| crate::tasks::AccountStatus {
            error: Some(clean(&error.to_string())),
            ..Default::default()
        });
    // A successful token rotation must not be retried because a supplementary
    // usage call failed. Report that failure separately to the caller.
    let ok = !status_only || status.error.is_none();
    let mut row = json!({"id":id,"ok":ok,"refreshed":changed,"persisted":persistence_error.is_none(),"persistence_error":persistence_error});
    row["usage_refreshed"] = json!(status.usage_refreshed);
    row["subscription_refreshed"] = json!(status.subscription_refreshed);
    row["models_refreshed"] = json!(status.models_refreshed);
    row["recovered"] = json!(status.recovered);
    if let Some(error) = status.error {
        row["status_error"] = json!(error);
    }
    row
}

pub(in crate::admin::handlers) async fn finish_kiro(state: &Arc<AppState>) -> Result<(), RpcError> {
    state.pool().reconcile_schedule().await;
    crate::alerts::sync_quota_incidents(state).await;
    super::super::persist_pool_snapshot(state).await
}
