//! Periodic refresh and persistence scheduler.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{FutureExt, StreamExt};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::state::AppState;

mod catalog;

const PROXY_SERVICE_RECONCILE_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, serde::Serialize, Default)]
pub struct TaskRun {
    pub last_run_at: Option<i64>,
    pub last_result: Option<String>,
    pub run_count: u64,
}

#[derive(Clone, Default)]
pub struct TaskRegistry {
    state: Arc<Mutex<BTreeMap<String, TaskRun>>>,
}

impl TaskRegistry {
    fn catalog_progress(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // At a low discovery rate a healthy scan can outlast three timer
        // periods. Report real progress without counting the scan twice.
        let run = state.entry("kiro_catalog".into()).or_default();
        run.last_run_at = Some(crate::meter::now_secs());
        run.last_result = Some("refreshing".into());
    }

    pub fn record(&self, name: &str, result: impl Into<String>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let run = state.entry(name.into()).or_default();
        run.last_run_at = Some(crate::meter::now_secs());
        run.last_result = Some(result.into());
        run.run_count += 1;
    }

    pub fn snapshot(&self, state: &AppState) -> serde_json::Value {
        let config = state.config.current();
        let runs = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        serde_json::json!({
            "account_file_watcher":{"interval_ms":1_000u64,"run":runs.get("account_file_watcher")},
            "token_refresh":{
                "interval_ms":config.tasks.token_refresh_interval_ms,
                "before_expiry_secs":config.effective_token_refresh_before_expiry(),
                "run":runs.get("token_refresh")
            },
            "status_check":{"interval_ms":config.tasks.status_check_interval_ms,"run":runs.get("status_check")},
            "adaptive_admission":{"interval_ms":config.server.adaptive.check_interval_ms,"run":runs.get("adaptive_admission")},
            "stats_persist":{"interval_ms":config.tasks.stats_persist_interval_ms,"run":runs.get("stats_persist")},
            "daily_reset":{"interval_ms":86_400_000u64,"run":runs.get("daily_reset")},
            "model_cache_refresh":{"interval_ms":model_refresh_interval_ms(&config),"run":runs.get("model_cache_refresh")},
            "pool_schedule":{"interval_ms":1_000u64,"run":runs.get("pool_schedule")},
            "kiro_catalog":{"interval_ms":catalog::interval_ms(&config),"run":runs.get("kiro_catalog")},
            "proxy_service_reconcile":{"interval_ms":PROXY_SERVICE_RECONCILE_INTERVAL.as_millis() as u64,"run":runs.get("proxy_service_reconcile")},
            "health_recheck":{"interval_ms":config.pool.cooldown.quota_reset_ms,"run":runs.get("health_recheck")}
        })
    }

    pub fn readiness_issues(&self, state: &AppState) -> Vec<String> {
        let config = state.config.current();
        let runs = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let intervals = [
            ("account_file_watcher", 1_000u64),
            (
                "token_refresh",
                config.tasks.token_refresh_interval_ms.max(1_000),
            ),
            (
                "adaptive_admission",
                config.server.adaptive.check_interval_ms.max(1_000),
            ),
            ("model_cache_refresh", model_refresh_interval_ms(&config)),
            ("pool_schedule", 1_000u64),
            (
                "kiro_catalog",
                catalog::interval_ms(&config).unwrap_or(60_000),
            ),
            (
                "status_check",
                config.tasks.status_check_interval_ms.max(10_000),
            ),
            (
                "proxy_service_reconcile",
                PROXY_SERVICE_RECONCILE_INTERVAL.as_millis() as u64,
            ),
            (
                "health_recheck",
                config.pool.cooldown.quota_reset_ms.max(10_000),
            ),
            (
                "stats_persist",
                config.tasks.stats_persist_interval_ms.max(1_000),
            ),
        ];
        let now = crate::meter::now_secs();
        let uptime_ms = state.uptime_secs().saturating_mul(1_000);
        let mut issues = Vec::new();
        for (name, interval_ms) in intervals {
            let stale_after_ms = interval_ms.saturating_mul(3).max(60_000);
            let Some(run) = runs.get(name) else {
                if uptime_ms > stale_after_ms {
                    issues.push(format!(
                        "background task {name} has not reported a heartbeat"
                    ));
                }
                continue;
            };
            if run
                .last_result
                .as_deref()
                .is_some_and(|result| result.starts_with("supervisor failure:"))
            {
                issues.push(format!("background task {name} is restarting"));
                continue;
            }
            let stale_after = i64::try_from(stale_after_ms / 1_000)
                .unwrap_or(i64::MAX)
                .max(60);
            if run
                .last_run_at
                .is_some_and(|last_run| now.saturating_sub(last_run) > stale_after)
            {
                issues.push(format!("background task {name} heartbeat is stale"));
            }
        }
        issues
    }
}

pub fn spawn(state: Arc<AppState>, shutdown: CancellationToken) {
    spawn_supervised(
        "model_alert_delivery",
        state.clone(),
        shutdown.clone(),
        |state, shutdown| async move {
            state.model_alerts.run(shutdown).await;
        },
    );
    spawn_account_file_watcher(Arc::clone(&state), shutdown.clone());
    spawn_token_refresh(Arc::clone(&state), shutdown.clone());
    spawn_adaptive_admission(Arc::clone(&state), shutdown.clone());
    catalog::spawn(Arc::clone(&state), shutdown.clone());
    crate::alerts::scheduling::spawn(Arc::clone(&state), shutdown.clone());
    spawn_model_refresh(Arc::clone(&state), shutdown.clone());
    spawn_status_check(Arc::clone(&state), shutdown.clone());
    spawn_proxy_service_reconcile(Arc::clone(&state), shutdown.clone());
    spawn_health_recheck(Arc::clone(&state), shutdown.clone());
    spawn_daily_reset(Arc::clone(&state), shutdown.clone());
    spawn_persistence(state, shutdown);
}

fn spawn_account_file_watcher(state: Arc<AppState>, shutdown: CancellationToken) {
    spawn_supervised(
        "account_file_watcher",
        state,
        shutdown,
        |state, shutdown| async move {
            let path = state.paths.accounts_file.clone();
            let mut previous = account_storage_signature(&path).await;
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = interval.tick() => {
                        let mut current = account_storage_signature(&path).await;
                        state.task_registry.record("account_file_watcher", "ok");
                        if current == previous {
                            continue;
                        }
                        // Account tag/removal validation depends on a stable
                        // service-binding snapshot. Keep the global lock order
                        // config -> accounts, matching admin mutations.
                        let _config_mutation = state.lock_config_mutation().await;
                        let _transaction = match state.lock_account_storage().await {
                            Ok(transaction) => transaction,
                            Err(error) => {
                                warn!(%error, path = %path.display(), "accounts file lock failed; keeping current accounts");
                                continue;
                            }
                        };
                        current = account_storage_signature(&path).await;
                        if current == previous {
                            continue;
                        }
                        previous = current;
                        match crosslane_store::accounts::AccountStore::load(&path).await {
                            Ok(next) => {
                                let disk = serde_json::to_value(next.all()).ok();
                                let memory = state.with_accounts(|accounts| {
                                    serde_json::to_value(accounts.all()).ok()
                                });
                                if disk != memory {
                                    let count = next.len();
                                    match state.apply_account_file_reload(next).await {
                                        Ok(()) => {
                                            info!(count, path = %path.display(), "accounts file reloaded");
                                        }
                                        Err(error) => {
                                            warn!(%error, path = %path.display(), "accounts file reload rejected; keeping current accounts");
                                        }
                                    }
                                }
                            }
                            Err(error) => {
                                warn!(%error, path = %path.display(), "accounts file reload failed; keeping current accounts");
                            }
                        }
                    }
                }
            }
        },
    );
}

async fn account_storage_signature(path: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    if let Ok(bytes) = tokio::fs::read(path).await {
        files.push((path.display().to_string(), bytes));
    }
    let mut directory_name = path.as_os_str().to_os_string();
    directory_name.push(".d");
    let directory = std::path::PathBuf::from(directory_name);
    let mut entries = match tokio::fs::read_dir(&directory).await {
        Ok(entries) => entries,
        Err(_) => return files,
    };
    let mut paths = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry.file_type().await.is_ok_and(|kind| kind.is_file()) {
            paths.push(entry.path());
        }
    }
    paths.sort();
    for delta in paths {
        if let Ok(bytes) = tokio::fs::read(&delta).await {
            files.push((delta.display().to_string(), bytes));
        }
    }
    files
}

fn spawn_status_check(state: Arc<AppState>, shutdown: CancellationToken) {
    spawn_supervised(
        "status_check",
        state,
        shutdown,
        |state, shutdown| async move {
            loop {
                let delay = Duration::from_millis(
                    state
                        .config
                        .current()
                        .tasks
                        .status_check_interval_ms
                        .max(10_000),
                );
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(delay) => {
                        let result = status_check(&state).await;
                        state.task_registry.record(
                            "status_check",
                            result.unwrap_or_else(|error| error.to_string()),
                        );
                    }
                }
            }
        },
    );
}

fn spawn_health_recheck(state: Arc<AppState>, shutdown: CancellationToken) {
    spawn_supervised(
        "health_recheck",
        state,
        shutdown,
        |state, shutdown| async move {
            loop {
                let delay = Duration::from_millis(
                    state
                        .config
                        .current()
                        .pool
                        .cooldown
                        .quota_reset_ms
                        .max(10_000),
                );
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(delay) => {
                        let result = health_recheck(&state).await;
                        state.task_registry.record(
                            "health_recheck",
                            result.unwrap_or_else(|error| error.to_string()),
                        );
                    }
                }
            }
        },
    );
}

fn spawn_model_refresh(state: Arc<AppState>, shutdown: CancellationToken) {
    spawn_supervised(
        "model_cache_refresh",
        state,
        shutdown,
        |state, shutdown| async move {
            loop {
                let result = refresh_models_in(&state, None, None, true).await;
                state.task_registry.record(
                    "model_cache_refresh",
                    result.unwrap_or_else(|error| error.to_string()),
                );
                let delay =
                    Duration::from_millis(model_refresh_interval_ms(&state.config.current()));
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(delay) => {}
                    _ = state.wait_for_model_refresh() => {}
                }
            }
        },
    );
}

pub(crate) fn model_refresh_interval_ms(config: &crosslane_core::config::Config) -> u64 {
    let mut intervals = config
        .effective_providers()
        .into_iter()
        .filter(|provider| provider.enabled && provider.kind != "kiro")
        .map(|provider| provider.models.cache_ttl_ms)
        .collect::<Vec<_>>();
    if config
        .effective_providers()
        .iter()
        .any(|provider| provider.enabled && provider.kind == "kiro")
        && config.models.dynamic_discovery
    {
        intervals.push(config.models.cache_ttl_ms);
    }
    if !intervals.is_empty()
        && config.webhook.iter().any(|target| {
            target.enabled
                && target.events.iter().any(|event| {
                    event == crosslane_notify::WebhookEventKind::AccountModelUnavailable.as_str()
                })
        })
    {
        intervals.push(config.notify.model_check_interval_ms);
    }
    intervals
        .into_iter()
        .min()
        .unwrap_or(config.models.cache_ttl_ms)
        .max(60_000)
}

fn spawn_proxy_service_reconcile(state: Arc<AppState>, shutdown: CancellationToken) {
    spawn_supervised(
        "proxy_service_reconcile",
        state,
        shutdown,
        |state, shutdown| async move {
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(PROXY_SERVICE_RECONCILE_INTERVAL) => {
                        let _mutation = state.lock_config_mutation().await;
                        let config = state.config.current();
                        let failures = state.reconcile_proxy_services(&config).await;
                        let result = if failures.is_empty() {
                            "ok".to_string()
                        } else {
                            for (service_id, error) in &failures {
                                warn!(%service_id, %error, "proxy service supervisor restart failed");
                            }
                            format!("{} restart failures", failures.len())
                        };
                        state.task_registry.record("proxy_service_reconcile", result);
                    }
                }
            }
        },
    );
}

fn spawn_daily_reset(state: Arc<AppState>, shutdown: CancellationToken) {
    spawn_supervised(
        "daily_reset",
        state,
        shutdown,
        |state, shutdown| async move {
            loop {
                let now = crate::meter::now_secs();
                let wait = 86_400 - now.rem_euclid(86_400);
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(wait as u64)) => {
                        let result = match state.meter.rollover_daily().await {
                            Ok(()) => "ok".to_string(),
                            Err(error) => {
                                warn!(%error, "failed to persist daily credit reset");
                                error.to_string()
                            }
                        };
                        state.task_registry.record("daily_reset", result);
                    }
                }
            }
        },
    );
}

fn spawn_adaptive_admission(state: Arc<AppState>, shutdown: CancellationToken) {
    spawn_supervised(
        "adaptive_admission",
        state,
        shutdown,
        |state, shutdown| async move {
            loop {
                let delay = Duration::from_millis(
                    state
                        .config
                        .current()
                        .server
                        .adaptive
                        .check_interval_ms
                        .max(1_000),
                );
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(delay) => {
                        let adaptive = state.config.current().server.adaptive.clone();
                        let feedback = state
                            .adaptive_feedback
                            .take_if_ready(adaptive.minimum_samples);
                        let queued_requests = state.pool().queued();
                        let limit = state.adjust_admission(feedback, queued_requests).await;
                        let feedback = feedback.unwrap_or_default();
                        let overload_rate = if feedback.attempts == 0 {
                            0.0
                        } else {
                            feedback.overloads as f64 / feedback.attempts as f64
                        };
                        debug!(
                            p99_stream_slot_wait_ms = feedback.p99_stream_slot_wait_ms,
                            adaptive_samples = feedback.attempts,
                            upstream_overloads = feedback.overloads,
                            overload_rate,
                            queued_requests,
                            admission_limit = limit,
                            "adaptive admission check"
                        );
                        state.task_registry.record("adaptive_admission", "ok");
                    }
                }
            }
        },
    );
}

fn spawn_token_refresh(state: Arc<AppState>, shutdown: CancellationToken) {
    spawn_supervised(
        "token_refresh",
        state,
        shutdown,
        |state, shutdown| async move {
            loop {
                let delay = Duration::from_millis(
                    state
                        .config
                        .current()
                        .tasks
                        .token_refresh_interval_ms
                        .max(1_000),
                );
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(delay) => {
                        let pool = state.pool();
                        let report = state.refresh_expiring_tokens(&pool).await;
                        for (account_id, account_name) in &report.refreshed {
                            info!(%account_id, %account_name, "background token refresh succeeded");
                        }
                        for (account_id, account_name, error) in &report.failures {
                            warn!(%account_id, %account_name, %error, "background token refresh failed");
                        }
                        info!(
                            checked = report.checked,
                            eligible = report.eligible,
                            refreshed = report.refreshed.len(),
                            failures = report.failures.len(),
                            "background token refresh check completed"
                        );
                        state.task_registry.record("token_refresh", report.summary());
                    }
                }
            }
        },
    );
}

fn spawn_persistence(state: Arc<AppState>, shutdown: CancellationToken) {
    spawn_supervised(
        "stats_persist",
        state,
        shutdown,
        |state, shutdown| async move {
            loop {
                let delay = Duration::from_millis(
                    state
                        .config
                        .current()
                        .tasks
                        .stats_persist_interval_ms
                        .max(1_000),
                );
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(delay) => persist_usage(&state).await,
                }
            }
        },
    );
}

pub(crate) fn spawn_supervised<F, Fut>(
    name: &'static str,
    state: Arc<AppState>,
    shutdown: CancellationToken,
    task: F,
) where
    F: Fn(Arc<AppState>, CancellationToken) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        let mut restart_attempt = 0u32;
        loop {
            let outcome = AssertUnwindSafe(task(Arc::clone(&state), shutdown.clone()))
                .catch_unwind()
                .await;
            if shutdown.is_cancelled() {
                break;
            }
            restart_attempt = restart_attempt.saturating_add(1);
            let reason = match outcome {
                Ok(()) => "task exited unexpectedly".to_string(),
                Err(payload) => format!("task panicked: {}", panic_message(payload)),
            };
            state.task_registry.record(
                name,
                format!("supervisor failure: {reason}; restart {restart_attempt}"),
            );
            warn!(task = name, %reason, restart_attempt, "background task will be restarted");
            let backoff = Duration::from_secs(1u64 << restart_attempt.saturating_sub(1).min(6));
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(backoff) => {}
            }
        }
    });
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|message| (*message).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic payload".to_string())
}

async fn persist_usage(state: &Arc<AppState>) {
    state.model_alerts.flush().await;
    let mut errors = Vec::new();
    if let Err(error) = state.meter.persist().await {
        warn!(%error, "failed to persist API key usage");
        errors.push(error.to_string());
    }
    if let Err(error) = state.stats.persist().await {
        warn!(%error, "failed to persist proxy stats");
        errors.push(error.to_string());
    }
    let (p50, p95, p99) = state.stats.latency_percentiles();
    debug!(
        p50_ms = p50,
        p95_ms = p95,
        p99_ms = p99,
        "request latency percentiles"
    );
    state.task_registry.record(
        "stats_persist",
        if errors.is_empty() {
            "ok".to_string()
        } else {
            format!("failed: {}", errors.join("; "))
        },
    );
}

/// Completes the final metering/statistics checkpoint before the daemon exits.
/// A bounded wait prevents a broken filesystem from hanging service shutdown.
pub(crate) async fn flush_before_shutdown(state: &Arc<AppState>) {
    const FINAL_PERSIST_TIMEOUT: Duration = Duration::from_secs(30);
    let checkpoint = async {
        state.provider_finalizers.close();
        if tokio::time::timeout(Duration::from_secs(5), state.provider_finalizers.wait())
            .await
            .is_err()
        {
            warn!("timed out waiting for final provider accounting");
        }
        let pool = state.pool();
        tokio::join!(
            persist_usage(state),
            state.model_alerts.drain(),
            pool.checkpoint_schedule()
        );
    };
    if tokio::time::timeout(FINAL_PERSIST_TIMEOUT, checkpoint)
        .await
        .is_err()
    {
        warn!(
            timeout_secs = FINAL_PERSIST_TIMEOUT.as_secs(),
            "timed out waiting for final usage persistence during shutdown"
        );
        state.task_registry.record(
            "stats_persist",
            "failed: final shutdown persistence timed out".to_string(),
        );
    }
}

pub(crate) async fn refresh_models(state: &Arc<AppState>) -> anyhow::Result<String> {
    refresh_models_for(state, None).await
}

pub(crate) async fn refresh_models_for(
    state: &Arc<AppState>,
    provider_filter: Option<&str>,
) -> anyhow::Result<String> {
    refresh_models_in(state, provider_filter, None, false).await
}

/// Refresh only the Kiro models reachable through one proxy service's account
/// pool. Scoped refreshes merge into the catalog instead of replacing it, so a
/// service-scoped discovery never drops models found via other accounts.
pub(crate) async fn refresh_models_scoped(
    state: &Arc<AppState>,
    account_ids: &HashSet<String>,
) -> anyhow::Result<String> {
    if let Some(interval) = catalog::interval_ms(&state.config.current()) {
        let candidates = catalog::scoped_candidates(state, account_ids, interval).await;
        if candidates.is_empty() {
            return Ok("ok: kiro: scoped refresh deferred".into());
        }
        return refresh_models_in(state, Some("kiro"), Some(&candidates), false).await;
    }
    refresh_models_in(state, Some("kiro"), Some(account_ids), false).await
}

async fn refresh_models_in(
    state: &Arc<AppState>,
    provider_filter: Option<&str>,
    account_ids: Option<&HashSet<String>>,
    background: bool,
) -> anyhow::Result<String> {
    let config = state.config.current();
    let provider_filter = provider_filter.filter(|provider| *provider != "all");
    let selected = config
        .effective_providers()
        .into_iter()
        .filter(|provider| provider_filter.is_none_or(|id| provider.id == id))
        .collect::<Vec<_>>();
    if selected.is_empty() {
        anyhow::bail!(
            "unknown provider {}",
            provider_filter.unwrap_or("<empty selection>")
        );
    }

    let mut refreshed = Vec::new();
    let mut failures = Vec::new();
    let mut adapter_ids = Vec::new();
    for provider in &selected {
        if !provider.enabled {
            failures.push(format!("{}: provider is disabled", provider.id));
        } else if provider.kind == "kiro" {
            if !config.models.dynamic_discovery {
                refreshed.push("kiro: discovery disabled".into());
            } else if background && catalog::interval_ms(&config).is_some() {
                // A slow adapter on another provider must not hold up the
                // independent, bounded Kiro absence-confirmation schedule.
                refreshed.push("kiro: scheduled independently".into());
            } else {
                match refresh_kiro_models(state, account_ids, None, false, None).await {
                    Ok(result) => refreshed.push(format!("kiro: {result}")),
                    Err(error) => failures.push(format!("kiro: {error}")),
                }
            }
        } else {
            adapter_ids.push(crosslane_core::provider::ProviderId::parse(
                provider.id.clone(),
            )?);
        }
    }
    if !adapter_ids.is_empty() {
        let (models, errors) = state.providers.models(&adapter_ids, true).await;
        let mut counts = BTreeMap::<String, usize>::new();
        for model in models {
            *counts.entry(model.provider_id.to_string()).or_default() += 1;
        }
        for provider_id in &adapter_ids {
            if let Some(error) = errors.get(provider_id.as_str()) {
                failures.push(format!("{provider_id}: {error}"));
            } else {
                refreshed.push(format!(
                    "{provider_id}: {} models",
                    counts
                        .get(provider_id.as_str())
                        .copied()
                        .unwrap_or_default()
                ));
            }
        }
    }
    if refreshed.is_empty() {
        anyhow::bail!("model discovery failed: {}", failures.join("; "));
    }
    let mut summary = format!("ok: {}", refreshed.join(", "));
    if !failures.is_empty() {
        summary.push_str(&format!(
            "; {} failures: {}",
            failures.len(),
            failures.join("; ")
        ));
    }
    Ok(summary)
}

async fn refresh_kiro_models(
    state: &Arc<AppState>,
    account_ids: Option<&HashSet<String>>,
    round: Option<u64>,
    timer: bool,
    background: Option<&mut tokio::task::JoinSet<anyhow::Result<String>>>,
) -> anyhow::Result<String> {
    let pool = state.pool();
    let revision = state.catalog_refresh.revision();
    let scan = state.models.start_scan();
    let snapshot = pool.snapshot().await;
    let partial = account_ids.is_some_and(|ids| {
        snapshot
            .iter()
            .any(|account| account.enabled && !ids.contains(&account.id))
    });
    let mut accounts = snapshot
        .into_iter()
        .enumerate()
        .filter(|(_, account)| {
            account.enabled
                && account_ids.is_none_or(|allowed_ids| allowed_ids.contains(&account.id))
        })
        .collect::<Vec<_>>();
    if accounts.is_empty() {
        anyhow::bail!("no enabled account");
    }
    let mut discovered = DiscoveredModels::default();
    let mut failures = Vec::new();
    let config = state.config.current();
    let scheduled = config.pool.untagged.is_some();
    if scheduled {
        let urgent = pool.catalog_urgent_ids();
        accounts.sort_by_cached_key(|(_, account)| {
            catalog::priority(&config, &pool, account, urgent.contains(&account.id))
        });
    }
    // Only a periodic full scan has a background worker. Priority puts all
    // managed accounts first, without changing the original metadata order.
    let tail = background.and_then(|tasks| {
        let managed = accounts.partition_point(|(_, account)| config.pool.schedules(&account.tags));
        (managed > 0 && managed < accounts.len()).then(|| (tasks, accounts.split_off(managed)))
    });
    let parallelism = if scheduled {
        crate::state::MAX_DISCOVERY_CALLS
    } else {
        1
    };
    // Reserve the whole timer round before applying the concurrency bound.
    // A batch reaching a later member first can supply its one observation.
    let jobs = accounts
        .into_iter()
        .map(|(index, account)| {
            let reserved = (timer && config.pool.schedules(&account.tags))
                .then(|| state.catalog_refresh.reserve(&account, revision, round));
            (index, account, reserved)
        })
        .collect::<Vec<_>>();
    let mut results = futures::stream::iter(jobs)
        .take_while(|_| std::future::ready(state.catalog_refresh.revision() == revision))
        .map(|(index, account, reserved)| {
            let pool = &pool;
            async move {
                let result = if let Some(slot) = reserved {
                    state
                        .discover_reserved(pool, &account, slot)
                        .await
                        .map(|(models, _)| models)
                } else {
                    state
                        .discover_account_models_in(pool, &account, round)
                        .await
                };
                (index, account.id, result)
            }
        })
        .buffer_unordered(parallelism);
    let mut last_progress = std::time::Instant::now();
    while let Some((index, account_id, result)) = results.next().await {
        if timer && last_progress.elapsed() >= Duration::from_secs(20) {
            state.task_registry.catalog_progress();
            last_progress = std::time::Instant::now();
        }
        match result {
            Ok(models) => discovered.add(index, models),
            Err(error) => failures.push(format!("{account_id}: {error}")),
        }
    }
    // Merge the managed portion immediately. Keep its original indices and
    // scan fence for the final replacement, even if a newer scan intervenes.
    let merge = partial || tail.is_some() || (scheduled && !failures.is_empty());
    let ready = if tail.is_some() {
        discovered.clone()
    } else {
        std::mem::take(&mut discovered)
    };
    let result = publish_kiro_models(state, revision, scan, ready, &failures, merge);
    if scheduled && result.is_ok() {
        // Publish capacity, proof and handoff changes as part of the same
        // completed sweep. An immediate admin read must not mix the new
        // directory with the previous second's staffing or backup approval.
        pool.reconcile_schedule().await;
    }
    if let Some((tasks, accounts)) = tail {
        let state = Arc::clone(state);
        let pool = pool.clone();
        tasks.spawn(async move {
            // Queue at most one page at a time on the shared rate limiter
            // so a large unrelated inventory can't crowd out managed scans.
            for (index, account) in accounts {
                anyhow::ensure!(
                    state.catalog_refresh.revision() == revision,
                    "discarded model discovery from a superseded configuration"
                );
                match state.discover_account_models(&pool, &account).await {
                    Ok(models) => discovered.add(index, models),
                    Err(error) => failures.push(format!("{}: {error}", account.id)),
                }
            }
            let merge = !failures.is_empty();
            publish_kiro_models(&state, revision, scan, discovered, &failures, merge)
        });
    }
    result
}

fn publish_kiro_models(
    state: &AppState,
    revision: u64,
    scan: u64,
    discovered: DiscoveredModels,
    failures: &[String],
    merge: bool,
) -> anyhow::Result<String> {
    let discovered = discovered.finish();
    if discovered.is_empty() && !failures.is_empty() {
        anyhow::bail!("model discovery failed: {}", failures.join("; "));
    }
    let count = discovered.len();
    anyhow::ensure!(
        state.publish_model_catalog(revision, scan, discovered, merge),
        "discarded model discovery from a superseded configuration"
    );
    Ok(format!("ok: {count} models, {} failures", failures.len()))
}

type DiscoveryOrder = (usize, usize);

/// Keep just one copy per real ID, even when hundreds of accounts serve it.
/// Priority and network completion order cannot change metadata precedence.
#[derive(Clone, Default)]
struct DiscoveredModels {
    models: HashMap<String, (DiscoveryOrder, crosslane_kiro::ModelInfo)>,
    schemas: HashMap<String, (DiscoveryOrder, serde_json::Value)>,
}

impl DiscoveredModels {
    fn add(&mut self, account: usize, models: Vec<crosslane_kiro::ModelInfo>) {
        for (index, mut model) in models.into_iter().enumerate() {
            let order = (account, index);
            let id = &model.model_id;
            // An earlier static catalog may not provide a schema. Pick the
            // first complete schema independently, and only for this exact ID.
            if let Some(schema) = model.additional_model_request_fields_schema.take() {
                if self.schemas.get(id).is_none_or(|(old, _)| order < *old) {
                    self.schemas.insert(id.clone(), (order, schema));
                }
            }
            if self.models.get(id).is_none_or(|(old, _)| order < *old) {
                self.models.insert(id.clone(), (order, model));
            }
        }
    }

    fn finish(mut self) -> Vec<crosslane_kiro::ModelInfo> {
        let mut entries = self.models.into_values().collect::<Vec<_>>();
        entries.sort_unstable_by_key(|(order, _)| *order);
        entries
            .into_iter()
            .map(|(_, mut model)| {
                model.additional_model_request_fields_schema = self
                    .schemas
                    .remove(&model.model_id)
                    .map(|(_, schema)| schema);
                model
            })
            .collect()
    }
}

async fn status_check(state: &Arc<AppState>) -> anyhow::Result<String> {
    let (healthy, failed, _) = status_sweep(state, false).await?;
    Ok(format!("ok: {healthy} healthy, {failed} failed"))
}

async fn health_recheck(state: &Arc<AppState>) -> anyhow::Result<String> {
    let (_, _, recovered) = status_sweep(state, true).await?;
    Ok(format!("ok: recovered {recovered}"))
}

async fn status_sweep(
    state: &Arc<AppState>,
    exhausted_only: bool,
) -> anyhow::Result<(usize, usize, usize)> {
    let pool = state.pool();
    let ids = pool
        .snapshot()
        .await
        .into_iter()
        .filter(|a| a.enabled)
        .map(|a| a.id)
        .collect::<Vec<_>>();
    let pool = &pool;
    let targets = state
        .refresh_targets(pool, ids.iter().map(String::as_str))
        .await;
    let targets = &targets;
    let mut checks = futures::stream::iter(ids)
        .map(|id| async move {
            let target = targets.get(&id)?;
            let runtime = target.owner();
            if exhausted_only
                && runtime.health() != crosslane_pool::AccountHealth::Exhausted
                && !runtime.account.read().await.credit_exhausted
            {
                return None;
            }
            let _slot = state.maintenance_slot().await;
            if !runtime.account.read().await.enabled {
                return None;
            }
            let status = refresh_account_status(state, pool, target, false).await;
            Some((id, status))
        })
        .buffer_unordered(state.config.current().tasks.account_refresh_concurrency);
    let (mut healthy, mut failed, mut recovered) = (0, 0, 0);
    while let Some(result) = checks.next().await {
        let Some((id, result)) = result else { continue };
        match result {
            Ok(status) if status.error.is_none() => {
                healthy += 1;
                recovered += usize::from(status.recovered);
            }
            _ => {
                failed += 1;
                debug!(account_id = %id, "usage status check failed");
            }
        }
    }
    if healthy + failed > 0 || !exhausted_only {
        pool.reconcile_schedule().await;
        crate::alerts::sync_quota_incidents(state).await;
        persist_pool_accounts(state).await?;
    }
    Ok((healthy, failed, recovered))
}

#[derive(Clone, Default)]
pub(crate) struct AccountStatus {
    pub usage_refreshed: bool,
    pub subscription_refreshed: bool,
    pub models_refreshed: bool,
    pub recovered: bool,
    pub error: Option<String>,
}

/// A completed observation is reusable only by callers that were already
/// queued for this registration, grant, plan and quota generation.
pub(crate) struct StatusReceipt {
    finished: std::time::Instant,
    account: crosslane_core::account::Account,
    revision: u64,
    quota_revision: u64,
    generation: u64,
    result: Result<AccountStatus, String>,
}

pub(crate) async fn refresh_account_status(
    state: &Arc<AppState>,
    pool: &crosslane_pool::AccountPool,
    target: &crate::state::RefreshTarget,
    refresh_models: bool,
) -> anyhow::Result<AccountStatus> {
    let mut last = target.status_lock().await;
    let runtime = target.owner();
    let mut account = target.status_account(pool).await?;
    let mut upgrade = None;
    if let Some(receipt) = last.as_ref().filter(|r| {
        r.finished >= target.started
            && r.quota_revision == runtime.quota_revision()
            && r.generation == runtime.status_generation()
            && r.account.credentials == account.credentials
            && state
                .catalog_refresh
                .accepts(r.revision, &r.account, &account)
            && r.account.plan_key() == account.plan_key()
    }) {
        let status = receipt.result.clone().map_err(anyhow::Error::msg)?;
        if !refresh_models || status.models_refreshed || status.error.is_some() {
            return Ok(status);
        }
        // Upgrade a timer's usage-only check without reading quota twice.
        upgrade = Some(status);
    }
    let mut retry = true;
    let mut verify = refresh_models;
    loop {
        let revision = state.catalog_refresh.revision();
        let quota_revision = runtime.quota_revision();
        let mut generation = runtime.status_generation();
        let mut recovery = false;
        let result = if let Some(mut status) = upgrade.take() {
            if target.verified_during_refresh(pool, &account, revision) {
                status.models_refreshed = true;
            } else {
                verify_status_models(state, pool, &account, revision, &mut status).await;
            }
            Ok(status)
        } else {
            match observe_account_usage(state, pool, runtime.clone(), account.clone()).await {
                Ok(Some(obs)) => {
                    account = obs.account.clone();
                    generation = obs.generation;
                    recovery = obs.was_exhausted && obs.positive_usage && account.enabled;
                    // The plan may already be published when a token rotation
                    // interrupts discovery. A retry must still verify models.
                    verify |= obs.plan_changed || recovery;
                    finish_account_status(state, pool, target, &obs, verify, recovery).await
                }
                Ok(None) => Err(anyhow::anyhow!("Kiro returned no account status")),
                Err(error) => Err(error),
            }
        };
        // If auth repair won while usage/discovery was in flight, retry once
        // on the locally rotated credential. Never follow an operator import,
        // newer quota rejection or config change into a new observation.
        if retry
            && !result
                .as_ref()
                .is_ok_and(|s| s.error.is_none() && (!recovery || s.recovered))
            && quota_revision == runtime.quota_revision()
            && revision == state.catalog_refresh.revision()
        {
            let current = target.status_account(pool).await?;
            if current.credentials != account.credentials {
                account = current;
                retry = false;
                continue;
            }
        }
        *last = Some(StatusReceipt {
            finished: std::time::Instant::now(),
            account,
            revision,
            quota_revision,
            generation,
            result: result.as_ref().cloned().map_err(ToString::to_string),
        });
        return result;
    }
}

/// Keep a partial result when model discovery fails after a plan update.
async fn finish_account_status(
    state: &Arc<AppState>,
    pool: &crosslane_pool::AccountPool,
    target: &crate::state::RefreshTarget,
    obs: &UsageObservation,
    refresh_models: bool,
    recover: bool,
) -> anyhow::Result<AccountStatus> {
    let id = &obs.account.id;
    let account = &obs.account;
    let mut status = AccountStatus {
        usage_refreshed: obs.reported_usage,
        subscription_refreshed: obs.reported_subscription,
        ..Default::default()
    };
    anyhow::ensure!(
        status.usage_refreshed || status.subscription_refreshed,
        "Kiro returned no quota or subscription"
    );
    if refresh_models
        && !recover
        && !obs.plan_changed
        && target.verified_during_refresh(pool, account, obs.revision)
    {
        status.models_refreshed = true;
    } else if refresh_models {
        verify_status_models(state, pool, account, obs.revision, &mut status).await;
        if status.error.is_some() {
            return Ok(status);
        }
    }
    if recover {
        status.recovered = pool
            .recover_verified_quota_if(
                &obs.runtime,
                obs.quota_revision,
                obs.generation,
                |current| {
                    state
                        .catalog_refresh
                        .accepts(obs.revision, account, current)
                        && account.plan_key() == current.plan_key()
                        && state
                            .authoritative_usage(id)
                            .is_some_and(|latest| latest.generation == obs.generation)
                },
            )
            .await;
    }
    Ok(status)
}

async fn verify_status_models(
    state: &Arc<AppState>,
    pool: &crosslane_pool::AccountPool,
    account: &crosslane_core::account::Account,
    revision: u64,
    status: &mut AccountStatus,
) {
    // Kiro API keys have no OAuth profile. Their static model catalog is
    // neither an upstream discovery failure nor proof of Claude access.
    if account.enabled
        && account.credentials.auth_method != crosslane_core::account::AuthMethod::ApiKey
        && state.config.current().models.dynamic_discovery
    {
        let scan = state.models.start_scan();
        match state.discover_account_catalog(pool, account, None).await {
            Ok((models, crosslane_kiro::ModelSource::Upstream)) if !models.is_empty() => {
                let Some(runtime) = pool.get(&account.id).await else {
                    status.error = Some("account removed during model refresh".into());
                    return;
                };
                let current = runtime.account.read().await;
                if !state.catalog_refresh.accepts(revision, account, &current)
                    || account.plan_key() != current.plan_key()
                    || !state.publish_model_catalog(revision, scan, models, true)
                {
                    status.error =
                        Some("account or configuration changed during model refresh".into());
                } else {
                    status.models_refreshed = true;
                }
            }
            _ => status.error = Some("Kiro model catalog could not be verified".into()),
        }
    }
}

#[cfg(test)]
pub(crate) async fn refresh_account_usage(
    state: &Arc<AppState>,
    pool: &crosslane_pool::AccountPool,
    account_id: &str,
) -> anyhow::Result<bool> {
    let runtime = pool
        .get(account_id)
        .await
        .ok_or_else(|| anyhow::anyhow!("account not found"))?;
    let account = runtime.account.read().await.clone();
    Ok(observe_account_usage(state, pool, runtime, account)
        .await?
        .is_some())
}

struct UsageObservation {
    runtime: Arc<crosslane_pool::AccountState>,
    account: crosslane_core::account::Account,
    revision: u64,
    quota_revision: u64,
    generation: u64,
    reported_usage: bool,
    reported_subscription: bool,
    positive_usage: bool,
    was_exhausted: bool,
    plan_changed: bool,
}

async fn observe_account_usage(
    state: &Arc<AppState>,
    pool: &crosslane_pool::AccountPool,
    runtime: Arc<crosslane_pool::AccountState>,
    account: crosslane_core::account::Account,
) -> anyhow::Result<Option<UsageObservation>> {
    let account_id = account.id.as_str();
    let revision = state.catalog_refresh.revision();
    let quota_revision = runtime.quota_revision();
    let generation = state.begin_usage_check();
    let limits = state.kiro().get_usage_limits(&account).await?;
    let usage = limits.normalized_usage(crate::meter::now_secs());
    let subscription = limits.normalized_subscription();
    let upstream_user_id = limits
        .user_info
        .as_ref()
        .map(|identity| identity.user_id.trim())
        .filter(|user_id| !user_id.is_empty())
        .map(str::to_owned);
    if usage.is_none() && subscription.is_none() && upstream_user_id.is_none() {
        return Ok(None);
    }
    // The outbound call may have overlapped token rotation, deletion, or an
    // import under the same local ID. Serialize only the final publication.
    let _mutation = state.lock_runtime_accounts().await;
    anyhow::ensure!(
        pool.get(account_id)
            .await
            .is_some_and(|now| Arc::ptr_eq(&runtime, &now)),
        "discarded usage response for a replaced account"
    );
    let duplicate_identity = if let Some(user_id) = upstream_user_id.as_deref() {
        pool.snapshot().await.into_iter().find(|existing| {
            existing.id != account.id
                && existing.upstream_user_id.as_deref().map(str::trim) == Some(user_id)
        })
    } else {
        None
    };
    let mut current = runtime.account.write().await;
    anyhow::ensure!(
        runtime.quota_revision() == quota_revision
            && state
                .authoritative_usage(account_id)
                .is_none_or(|previous| previous.generation < generation),
        "discarded usage response superseded by newer quota feedback"
    );
    anyhow::ensure!(
        state.catalog_refresh.accepts(revision, &account, &current),
        "discarded usage response for a superseded credential or profile"
    );
    if let (Some(bound), Some(received)) = (
        current.upstream_user_id.as_deref(),
        upstream_user_id.as_deref(),
    ) {
        if bound.trim() != received {
            drop(current);
            pool.reconcile_identity(&account, received);
            anyhow::bail!("Kiro identity changed for account {account_id}; refusing to replace the stored binding");
        }
    }
    anyhow::ensure!(
        runtime.accept_status(generation),
        "discarded superseded account status"
    );
    if let Some(existing) = duplicate_identity {
        warn!(
            account_id,
            existing_account_id = %existing.id,
            "Kiro user ID is already bound to another account; not updating identity binding"
        );
    } else if upstream_user_id.is_some() {
        current.upstream_user_id.clone_from(&upstream_user_id);
    }
    let reported_usage = usage.is_some();
    let reported_subscription = subscription.is_some();
    let policy = &state.runtime_config_snapshot().pool;
    let was_exhausted =
        current.credit_exhausted || runtime.health() == crosslane_pool::AccountHealth::Exhausted;
    let positive_usage = usage
        .as_ref()
        .is_some_and(|u| crosslane_pool::effective_credit_limit(u, policy) > u.current);
    let prior_plan = current.plan_key();
    let known_plan = current.subscription.is_some() || current.usage.is_some();
    if let Some(usage) = usage {
        current.credit_exhausted =
            was_exhausted || crosslane_pool::usage_credit_exhausted(&usage, policy);
        current.usage = Some(usage.clone());
        state.publish_authoritative_usage(account_id, usage, generation);
    }
    if let Some(subscription) = subscription {
        current.subscription = Some(subscription);
    }
    let snapshot = current.clone();
    drop(current);
    if let Some(received) = upstream_user_id {
        pool.reconcile_identity(&snapshot, &received);
    }
    Ok(Some(UsageObservation {
        runtime,
        plan_changed: known_plan && prior_plan != snapshot.plan_key(),
        account: snapshot,
        revision,
        quota_revision,
        generation,
        reported_usage,
        reported_subscription,
        positive_usage,
        was_exhausted,
    }))
}

pub async fn run_named(state: &Arc<AppState>, name: &str) -> anyhow::Result<serde_json::Value> {
    let result = match name {
        "token_refresh" => {
            let pool = state.pool();
            let report = state.refresh_expiring_tokens(&pool).await;
            report.summary()
        }
        "stats_persist" => {
            state.meter.persist().await?;
            state.stats.persist().await?;
            "ok".into()
        }
        "model_cache_refresh" => refresh_models(state).await?,
        "status_check" => status_check(state).await?,
        "proxy_service_reconcile" => {
            let _mutation = state.lock_config_mutation().await;
            let config = state.config.current();
            let failures = state.reconcile_proxy_services(&config).await;
            if !failures.is_empty() {
                anyhow::bail!(
                    "proxy service restart failed: {}",
                    failures
                        .into_iter()
                        .map(|(service_id, error)| format!("{service_id}: {error}"))
                        .collect::<Vec<_>>()
                        .join("; ")
                );
            }
            "ok".into()
        }
        "daily_reset" => {
            state.meter.reset_daily().await?;
            "ok".into()
        }
        "health_recheck" => health_recheck(state).await?,
        _ => anyhow::bail!("unknown task {name}"),
    };
    state.task_registry.record(name, result.clone());
    Ok(serde_json::json!({"name":name,"result":result}))
}

pub(crate) async fn persist_pool_accounts(state: &Arc<AppState>) -> anyhow::Result<()> {
    state.persist_runtime_accounts().await
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crosslane_core::config::{Config, ProviderConfig};
    use crosslane_core::paths::Paths;
    use crosslane_store::accounts::AccountStore;
    use crosslane_store::config_loader::ConfigHandle;

    use super::*;

    fn model(id: &str, name: &str) -> crosslane_kiro::ModelInfo {
        crosslane_kiro::ModelInfo {
            model_id: id.into(),
            model_name: name.into(),
            description: String::new(),
            rate_multiplier: None,
            token_limits: None,
            additional_model_request_fields_schema: None,
        }
    }

    #[test]
    fn only_subscribed_model_alerts_shorten_the_refresh_interval() {
        let mut config = Config::default();
        assert_eq!(model_refresh_interval_ms(&config), 3_600_000);
        config.webhook.push(
            serde_json::from_value(serde_json::json!({
                "name":"models","kind":"custom","url":"http://127.0.0.1/test",
                "events":["account-model-unavailable"]
            }))
            .unwrap(),
        );
        assert_eq!(model_refresh_interval_ms(&config), 300_000);
        config.notify.model_check_interval_ms = 90_000;
        assert_eq!(model_refresh_interval_ms(&config), 90_000);
        config.models.cache_ttl_ms = 60_000;
        assert_eq!(model_refresh_interval_ms(&config), 60_000);
        config.models.cache_ttl_ms = 600_000;
        config.webhook[0].enabled = false;
        assert_eq!(model_refresh_interval_ms(&config), 600_000);
        config.notify.model_check_interval_ms = 1;
        assert!(config.validate().is_err());
    }

    #[test]
    fn discovered_models_keep_upstream_order_and_first_metadata() {
        let mut discovered = DiscoveredModels::default();
        discovered.add(
            1,
            vec![model("model-b", "B duplicate"), model("model-c", "C")],
        );
        discovered.add(0, vec![model("model-b", "B first"), model("model-a", "A")]);
        let discovered = discovered.finish();

        assert_eq!(
            discovered
                .iter()
                .map(|model| model.model_id.as_str())
                .collect::<Vec<_>>(),
            ["model-b", "model-a", "model-c"]
        );
        assert_eq!(discovered[0].model_name, "B first");
    }

    #[test]
    fn static_kiro_models_do_not_mask_discovered_thinking_controls() {
        let fallback = model("gpt-5.6-terra", "Static Terra");
        let mut live = model("gpt-5.6-terra", "Terra");
        live.additional_model_request_fields_schema = Some(serde_json::json!({
            "properties":{"reasoning":{"properties":{"effort":{"enum":["high"]}}}}
        }));
        for models in [
            vec![fallback.clone(), live.clone()],
            vec![live.clone(), fallback.clone()],
        ] {
            let mut discovered = DiscoveredModels::default();
            for (index, item) in models.into_iter().enumerate().rev() {
                discovered.add(index, vec![item]);
            }
            let discovered = discovered.finish();
            assert_eq!(discovered.len(), 1);
            assert_eq!(
                discovered[0].additional_model_request_fields_schema,
                live.additional_model_request_fields_schema
            );
        }
    }

    #[tokio::test]
    async fn provider_scoped_kiro_refresh_does_not_touch_other_providers() {
        let directory = tempfile::tempdir().expect("tempdir");
        let paths = Paths::from_env_values(
            Some(directory.path().to_str().expect("utf8")),
            None,
            None,
            None,
        );
        crosslane_store::bootstrap::ensure_layout(&paths)
            .await
            .expect("layout");
        let accounts = AccountStore::load(&paths.accounts_file)
            .await
            .expect("accounts");
        let mut config = Config {
            provider: vec![
                ProviderConfig::default(),
                ProviderConfig {
                    id: "copilot".into(),
                    kind: "copilot".into(),
                    ..ProviderConfig::default()
                },
            ],
            ..Config::default()
        };
        config.models.dynamic_discovery = false;
        let state = Arc::new(AppState::new(paths, ConfigHandle::new(config), accounts));

        let result = refresh_models_for(&state, Some("kiro"))
            .await
            .expect("disabled Kiro discovery is a successful no-op");

        assert_eq!(result, "ok: kiro: discovery disabled");
    }

    fn recorded_request() -> crate::stats::RequestLog {
        crate::stats::RequestLog {
            timestamp: crate::now_secs(),
            trace_id: "trace-shutdown".into(),
            request_id: "request-shutdown".into(),
            path: "/v1/messages".into(),
            user_agent: String::new(),
            provider_id: "kiro".into(),
            model: "claude-sonnet-4.6".into(),
            original_model: "claude-sonnet-4.6".into(),
            kiro_model: "claude-sonnet-4.6".into(),
            account_id: "acc_test".into(),
            account_name: "test".into(),
            endpoint: "AmazonQ".into(),
            model_path: Vec::new(),
            model_steps: Default::default(),
            model_mapping_rule: None,
            attempts: Vec::new(),
            duration_ms: 10,
            status: 200,
            input_tokens: 1,
            output_tokens: 1,
            credits: 0.1,
            error: None,
            diagnostics: crate::stats::RequestDiagnostics::default(),
        }
    }

    #[tokio::test]
    async fn final_shutdown_flush_is_durable_before_returning() {
        let directory = tempfile::tempdir().expect("tempdir");
        let paths = Paths::from_env_values(
            Some(directory.path().to_str().expect("utf8")),
            None,
            None,
            None,
        );
        crosslane_store::bootstrap::ensure_layout(&paths)
            .await
            .expect("layout");
        let accounts = AccountStore::load(&paths.accounts_file)
            .await
            .expect("accounts");
        let state = Arc::new(AppState::new(
            paths.clone(),
            ConfigHandle::new(Config::default()),
            accounts,
        ));
        let pending = Arc::clone(&state);
        state.provider_finalizers.spawn(async move {
            tokio::task::yield_now().await;
            pending.stats.record(recorded_request());
        });

        flush_before_shutdown(&state).await;

        let persisted: crate::stats::ProxyStats = serde_json::from_str(
            &tokio::fs::read_to_string(&paths.stats_file)
                .await
                .expect("read final checkpoint"),
        )
        .expect("parse final checkpoint");
        assert_eq!(persisted.total.requests, 1);
        assert!(persisted.minute_buckets.is_empty());
    }

    #[tokio::test]
    async fn supervisor_restarts_a_panicked_background_task() {
        let directory = tempfile::tempdir().expect("tempdir");
        let paths = Paths::from_env_values(
            Some(directory.path().to_str().expect("utf8")),
            None,
            None,
            None,
        );
        crosslane_store::bootstrap::ensure_layout(&paths)
            .await
            .expect("layout");
        let accounts = AccountStore::load(&paths.accounts_file)
            .await
            .expect("accounts");
        let state = Arc::new(AppState::new(
            paths,
            ConfigHandle::new(Config::default()),
            accounts,
        ));
        let shutdown = CancellationToken::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let task_attempts = Arc::clone(&attempts);
        spawn_supervised(
            "panic_probe",
            state,
            shutdown.clone(),
            move |_state, shutdown| {
                let attempts = Arc::clone(&task_attempts);
                async move {
                    if attempts.fetch_add(1, Ordering::AcqRel) == 0 {
                        panic!("injected task failure");
                    }
                    shutdown.cancelled().await;
                }
            },
        );

        tokio::time::timeout(Duration::from_secs(3), async {
            while attempts.load(Ordering::Acquire) < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("task restarted");
        shutdown.cancel();
    }
}
