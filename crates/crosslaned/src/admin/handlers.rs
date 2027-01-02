//! 管理面各方法实现。

use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use crosslane_core::account::Account;
use crosslane_core::config::{
    ApiKeyConfig, ApiKeyFormat, Config, PoolConfig, ProxyServiceConfig, ServiceAccountTags,
};
use crosslane_core::ids::{index_by_id_or_name, new_account_id, new_machine_id};
use crosslane_ipc::protocol::{
    method, AccountAddSsoParams, AccountDetail, AccountImportParams, AccountImportResult,
    AccountListParams, AccountListResult, AccountRefParams, AccountServiceBinding,
    AccountServicesResult, AccountSetEnabledParams, AccountSummary, AccountTagBatchParams,
    AccountTagBatchResult, AccountTagParams, AccountTagResult, ConfigPathResult,
    ConfigReloadResult, ConfigShowResult, CreatedApiKey, LogAdminResult, LogFileView,
    LogFilesResult, LogTraceEntry, LogTraceResult, ModelResolutionAccount, ModelResolutionResult,
    ProviderAccountListResult, ProviderStatusView, ProxyServiceAccountChangeParams,
    ProxyServiceAccountsParams, ProxyServiceAccountsResult, ProxyServiceApiKeyView,
    ProxyServiceApiKeysParams, ProxyServiceApiKeysResult, ProxyServiceCreateParams,
    ProxyServiceCreateResult, ProxyServiceDeleteParams, ProxyServiceDeleteResult,
    ProxyServiceListResult, Request, Response, RpcError, StatusResult,
};
use crosslane_pool::{
    account_credit_state, effective_credit_limit, remaining_credit_percent, AccountCreditState,
    AccountPool,
};
use crosslane_store::accounts::AccountStore;
use crosslane_store::config_loader::{load_config, merge_hot_reload};
use futures::{stream, StreamExt};
use rand::RngCore;
use sha2::{Digest, Sha256};
use tracing::warn;

use crate::state::AppState;

type Handled = Result<serde_json::Value, RpcError>;

pub(super) mod kiro_credentials;
mod migration;
mod pool_guard;
mod providers;
mod removal;
pub(super) mod rest;
mod tokens;

/// The CLI keeps a private connection open for this one operation. Detached
/// (legacy / REST) device grants continue to use the ordinary dispatcher.
pub(super) async fn owned_login(
    state: &Arc<AppState>,
    request: Request,
    disconnected: impl std::future::Future,
) -> (Response, Option<Arc<crate::providers::kiro_login::Login>>) {
    let id = request.id;
    let outcome = match request.method.as_str() {
        method::ACCOUNT_ADD_SSO => handle_account_add_sso(state, request.params, disconnected)
            .await
            .map(|value| (value, None)),
        method::V2_LOGIN_START if request.params["provider"] == "kiro" => {
            tokio::select! {
                biased;
                _ = disconnected => Err(RpcError::login_cancelled()),
                result = providers::kiro_device::start(state, request.params) =>
                    result.map(|(value, login)| (value, Some(login))),
            }
        }
        _ => Err(RpcError::bad_params(
            "only Kiro login requests can own a connection",
        )),
    };
    match outcome {
        Ok((value, login)) => (Response::ok(id, value), login),
        Err(error) => (Response::err(id, error), None),
    }
}

/// 分发一个 RPC 请求。
pub async fn dispatch(state: &Arc<AppState>, request: Request) -> Response {
    let id = request.id;
    let outcome = match request.method.as_str() {
        method::ADMIN_KIRO_CREDENTIALS_SHOW => kiro_credentials::show(state).await,
        method::ADMIN_KIRO_CREDENTIALS_CONFIGURE => {
            kiro_credentials::configure(state, request.params).await
        }
        method::ADMIN_KIRO_CREDENTIALS_CLEAR => kiro_credentials::clear(state).await,
        method::ADMIN_KIRO_CREDENTIALS_USE_ENV => kiro_credentials::use_environment(state).await,
        method::ADMIN_KIRO_SUBSCRIPTION_PLANS
        | method::ADMIN_KIRO_SUBSCRIPTION_PROFILES
        | method::ADMIN_KIRO_SUBSCRIPTION_SCOPE
        | method::ADMIN_KIRO_SUBSCRIPTION_USERS
        | method::ADMIN_KIRO_SUBSCRIPTION_SUMMARY
        | method::ADMIN_KIRO_SUBSCRIPTION_LIST
        | method::ADMIN_KIRO_SUBSCRIPTION_SHOW
        | method::ADMIN_KIRO_SUBSCRIPTION_ADD
        | method::ADMIN_KIRO_SUBSCRIPTION_UPGRADE
        | method::ADMIN_KIRO_SUBSCRIPTION_DOWNGRADE
        | method::ADMIN_KIRO_SUBSCRIPTION_CANCEL => {
            crate::admin::rest::handle_kiro_rpc(state, &request.method, request.params).await
        }
        method::ADMIN_TOKEN_LIST => tokens::list(state),
        method::ADMIN_TOKEN_SHOW => tokens::show(state, request.params),
        method::ADMIN_TOKEN_CREATE => tokens::create(state, request.params).await,
        method::ADMIN_TOKEN_ROTATE => tokens::rotate(state, request.params).await,
        method::ADMIN_TOKEN_REVOKE => tokens::revoke(state, request.params).await,
        method::ADMIN_TOKEN_SET_ENABLED => tokens::set_enabled(state, request.params).await,
        method::V2_CAPABILITIES => providers::handle_capabilities(state).await,
        method::V2_PROVIDER_LIST => providers::handle_provider_list(state, request.params).await,
        method::V2_PROVIDER_SHOW => providers::handle_provider_show(state, request.params).await,
        method::V2_ACCOUNT_LIST => providers::handle_account_list(state, request.params).await,
        method::V2_ACCOUNT_SHOW => providers::handle_account_show(state, request.params).await,
        method::V2_ACCOUNT_IMPORT_TOKEN => {
            providers::handle_account_import_token(state, request.params).await
        }
        method::V2_LOGIN_START => providers::handle_login_start(state, request.params).await,
        method::V2_LOGIN_STATUS => providers::handle_login_status(state, request.params).await,
        method::V2_LOGIN_CANCEL => providers::handle_login_cancel(state, request.params).await,
        method::V2_LOGIN_CONFIRM => providers::kiro_device::confirm(state, request.params),
        method::V2_LOGIN_SUBMIT_CODE => {
            providers::handle_login_submit_code(state, request.params).await
        }
        method::V2_ACCOUNT_SET_ENABLED => {
            providers::handle_account_set_enabled(state, request.params).await
        }
        method::V2_ACCOUNT_REMOVE => providers::handle_account_remove(state, request.params).await,
        method::V2_ACCOUNT_REFRESH => {
            providers::handle_account_refresh(state, request.params).await
        }
        method::V2_ACCOUNT_REFRESH_BATCH => providers::refresh::batch(state, request.params).await,
        method::V2_ACCOUNT_TAG => providers::handle_account_tag(state, request.params).await,
        method::V2_ACCOUNT_PROBE => providers::handle_account_probe(state, request.params).await,
        method::V2_ACCOUNT_RESET_HEALTH => {
            providers::handle_account_reset_health(state, request.params).await
        }
        method::V2_ACCOUNT_EXPORT => providers::handle_account_export(state, request.params).await,
        method::V2_MODELS => providers::handle_models(state, request.params).await,
        method::STATUS => handle_status(state, request.params).await,
        method::CONFIG_SHOW => {
            handle_config_show(state, request.params["include_capacity_scope"] == true).await
        }
        method::CONFIG_PATH => to_value(handle_config_path(state)),
        method::CONFIG_RELOAD => handle_config_reload(state, request.params).await,
        method::CONFIG_MIGRATE => migration::handle(state, request.params).await,
        method::ACCOUNT_LIST => handle_account_list(state, request.params).await,
        method::ACCOUNT_SHOW => handle_account_show(state, request.params).await,
        method::ACCOUNT_SERVICES => handle_account_services(state, request.params).await,
        method::ACCOUNT_IMPORT => handle_account_import(state, request.params).await,
        method::ACCOUNT_EXPORT => handle_account_export(state, request.params),
        method::ACCOUNT_ADD_SSO => {
            handle_account_add_sso(state, request.params, std::future::pending::<()>()).await
        }
        method::ACCOUNT_REMOVE => handle_account_remove(state, request.params).await,
        method::ACCOUNT_SET_ENABLED => handle_account_set_enabled(state, request.params).await,
        method::ACCOUNT_TAG => providers::handle_account_tag(state, request.params).await,
        method::ACCOUNT_REGEN_MACHINE_ID => {
            handle_regenerate_machine_id(state, request.params).await
        }
        method::ACCOUNT_REFRESH => handle_account_refresh(state, request.params).await,
        method::ACCOUNT_PROBE | method::DIAGNOSE_ACCOUNT => {
            handle_account_probe(state, request.params).await
        }
        method::DIAGNOSE_ENDPOINTS => handle_diagnose_endpoints(request.params).await,
        method::SUBSCRIPTIONS => handle_subscriptions(state, request.params).await,
        method::ACCOUNT_RESET_HEALTH => handle_account_reset_health(state, request.params).await,
        method::POOL => handle_pool(state, request.params).await,
        method::TASKS => Ok(state.task_registry.snapshot(state)),
        method::TASK_RUN => handle_task_run(state, request.params).await,
        method::STATS => handle_stats(state, request.params).await,
        method::LOGS => handle_logs(state, request.params).await,
        method::LOG_FILES => handle_log_files(state, request.params).await,
        method::LOG_TRACE => handle_log_trace(state, request.params).await,
        method::LOG_ADMIN => handle_log_admin(state, request.params).await,
        method::MODELS => handle_models(state).await,
        method::MODEL_RESOLVE => handle_model_resolve(state, request.params).await,
        method::APIKEY_LIST => handle_apikey_list(state, request.params).await,
        method::APIKEY_RESET_USAGE => handle_apikey_reset(state, request.params).await,
        method::SERVICE_LIST => handle_service_list(state, request.params).await,
        method::SERVICE_CREATE => handle_service_create(state, request.params).await,
        method::SERVICE_DELETE => handle_service_delete(state, request.params).await,
        method::SERVICE_APIKEYS => handle_service_apikeys(state, request.params),
        method::SERVICE_ACCOUNTS => handle_service_accounts(state, request.params).await,
        method::SERVICE_ACCOUNT_ADD => {
            handle_service_account_change(state, request.params, true).await
        }
        method::SERVICE_ACCOUNT_REMOVE => {
            handle_service_account_change(state, request.params, false).await
        }
        method::WEBHOOK_LIST => handle_webhook_list(state),
        method::WEBHOOK_TEST => handle_webhook_test(state, request.params),
        method::WEBHOOK_LOGS => handle_webhook_logs(state, request.params),
        other => Err(RpcError::unknown_method(other)),
    };
    match outcome {
        Ok(result) => Response::ok(id, result),
        Err(error) => Response::err(id, error),
    }
}

async fn handle_logs(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    #[derive(serde::Deserialize, Default)]
    struct Params {
        after_request_id: Option<String>,
        #[serde(default = "default_tail")]
        tail: usize,
        #[serde(default)]
        wait_ms: u64,
        level: Option<String>,
        account: Option<String>,
        provider: Option<String>,
    }
    fn default_tail() -> usize {
        50
    }
    let params: Params = parse_params(params)?;
    let entries = state
        .stats
        .follow(
            params.after_request_id.as_deref(),
            params.tail,
            params.wait_ms,
            params.level.as_deref(),
            params.account.as_deref(),
            params.provider.as_deref(),
        )
        .await;
    to_value(serde_json::json!({"entries":entries}))
}

async fn handle_log_files(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    #[derive(serde::Deserialize, Default)]
    struct Params {
        #[serde(default)]
        admin: bool,
    }
    let params: Params = if params.is_null() {
        Params::default()
    } else {
        parse_params(params)?
    };
    let config = state.config.current();
    let base_path = resolved_log_base_path(state, &config.log);
    let base_path = if params.admin {
        crate::logging::admin_log_path(&base_path)
    } else {
        base_path
    };
    let scan_path = base_path.clone();
    let files = tokio::task::spawn_blocking(move || crate::logging::discover_log_files(&scan_path))
        .await
        .map_err(|error| RpcError::internal(format!("log file scan failed: {error}")))?
        .map_err(|error| RpcError::internal(format!("log file scan failed: {error}")))?
        .into_iter()
        .map(|file| LogFileView {
            path: file.path.display().to_string(),
            host_path: None,
            level: file.level,
            date: file.date,
            size_bytes: file.size_bytes,
            modified_at: file.modified_at,
        })
        .collect();
    let directory = base_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    to_value(LogFilesResult {
        base_path: base_path.display().to_string(),
        host_base_path: None,
        directory: directory.display().to_string(),
        host_directory: None,
        format: config.log.format.clone(),
        level_filter: config.log.level.clone(),
        files,
    })
}

async fn handle_log_admin(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    #[derive(serde::Deserialize)]
    struct Params {
        request_id: Option<String>,
        #[serde(default = "default_tail")]
        tail: usize,
        level: Option<String>,
    }
    fn default_tail() -> usize {
        100
    }

    let params: Params = parse_params(params)?;
    if let Some(request_id) = params.request_id.as_deref() {
        validate_log_id(request_id, "admin_", "request_id")?;
    }
    let level = params
        .level
        .as_deref()
        .map(normalize_log_level)
        .transpose()?;
    let config = state.config.current();
    let base_path = crate::logging::admin_log_path(&resolved_log_base_path(state, &config.log));
    let request_id = params.request_id;
    let scan_request_id = request_id.clone();
    let scan = tokio::task::spawn_blocking(move || {
        crate::logging::scan_admin_logs(
            &base_path,
            scan_request_id.as_deref(),
            level.as_deref(),
            params.tail,
        )
    })
    .await
    .map_err(|error| RpcError::internal(format!("admin log scan failed: {error}")))?
    .map_err(|error| RpcError::internal(format!("admin log scan failed: {error}")))?;
    to_value(LogAdminResult {
        request_id,
        entries: scan
            .entries
            .into_iter()
            .map(|entry| LogTraceEntry {
                path: entry.path.display().to_string(),
                level: entry.level,
                date: entry.date,
                line: entry.line,
                record: entry.record,
            })
            .collect(),
        files_scanned: scan.files_scanned,
        bytes_scanned: scan.bytes_scanned,
        matched_records: scan.matched_records,
        truncated: scan.truncated,
    })
}

async fn handle_log_trace(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    #[derive(serde::Deserialize)]
    struct Params {
        trace_id: String,
        #[serde(default = "default_tail")]
        tail: usize,
        level: Option<String>,
    }
    fn default_tail() -> usize {
        200
    }

    let params: Params = parse_params(params)?;
    validate_trace_id(&params.trace_id)?;
    let level = params
        .level
        .as_deref()
        .map(normalize_log_level)
        .transpose()?;
    let config = state.config.current();
    let base_path = resolved_log_base_path(state, &config.log);
    let trace_id = params.trace_id.clone();
    let scan_trace_id = trace_id.clone();
    let include_recent = level.is_none();
    let scan = tokio::task::spawn_blocking(move || {
        crate::logging::scan_trace_logs(&base_path, &scan_trace_id, level.as_deref(), params.tail)
    })
    .await
    .map_err(|error| RpcError::internal(format!("trace log scan failed: {error}")))?
    .map_err(|error| RpcError::internal(format!("trace log scan failed: {error}")))?;
    let mut diagnostics = include_recent
        .then(|| state.stats.trace_diagnostics(&trace_id))
        .flatten()
        .unwrap_or_else(|| serde_json::json!({}));
    let routing = scan.entries.iter().rev().find_map(|entry| {
        let fields = &entry.record["fields"];
        if fields["event"] != "upstream.route.terminal" {
            return None;
        }
        serde_json::from_str::<serde_json::Value>(fields["routing"].as_str()?)
            .ok()
            .filter(|r| r["kind"] == "request")
    });
    if let Some(route) = routing {
        diagnostics["routing"] = route;
    }
    // Only a terminal record can supersede the final path in recent stats.
    // A preflight or the first accepted stream may precede a model retry.
    if let Some(steps) = scan.entries.iter().rev().find_map(|entry| {
        let fields = &entry.record["fields"];
        if !matches!(
            fields["event"].as_str()?,
            "upstream.route.terminal"
                | "proxy.response.completed"
                | "proxy.stream.completed"
                | "proxy.stream.failed"
                | "proxy.request.failed"
                | "proxy.request.rejected"
                | "proxy.count_tokens.completed"
        ) {
            return None;
        }
        serde_json::from_str::<crate::model_path::ModelPath>(fields["model_steps"].as_str()?)
            .ok()
            .filter(|steps| !steps.is_empty())
    }) {
        diagnostics["model_path"] = serde_json::json!(steps.ids());
        diagnostics["model_steps"] = serde_json::json!(steps);
    }
    to_value(LogTraceResult {
        diagnostics: diagnostics
            .as_object()
            .is_some_and(|d| !d.is_empty())
            .then_some(diagnostics),
        trace_id,
        entries: scan
            .entries
            .into_iter()
            .map(|entry| LogTraceEntry {
                path: entry.path.display().to_string(),
                level: entry.level,
                date: entry.date,
                line: entry.line,
                record: entry.record,
            })
            .collect(),
        files_scanned: scan.files_scanned,
        bytes_scanned: scan.bytes_scanned,
        matched_records: scan.matched_records,
        truncated: scan.truncated,
    })
}

fn validate_trace_id(trace_id: &str) -> Result<(), RpcError> {
    validate_log_id(trace_id, "trace_", "trace_id")
}

fn validate_log_id(id: &str, prefix: &str, parameter: &str) -> Result<(), RpcError> {
    let suffix = id
        .strip_prefix(prefix)
        .ok_or_else(|| RpcError::bad_params(format!("{parameter} must start with {prefix}")))?;
    if suffix.len() != 32
        || !suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(RpcError::bad_params(format!(
            "{parameter} must be {prefix} followed by 32 lowercase hexadecimal characters"
        )));
    }
    Ok(())
}

fn normalize_log_level(level: &str) -> Result<String, RpcError> {
    match level.to_ascii_lowercase().as_str() {
        "trace" | "debug" | "info" | "warn" | "error" => Ok(level.to_ascii_lowercase()),
        "warning" => Ok("warn".into()),
        _ => Err(RpcError::bad_params(
            "level must be trace, debug, info, warn, or error",
        )),
    }
}

fn resolved_log_base_path(
    state: &AppState,
    config: &crosslane_core::config::LogConfig,
) -> std::path::PathBuf {
    let path = crate::logging::configured_log_path(
        config,
        &state.paths.data_dir.join("logs").join("crosslaned.log"),
    );
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .join(path)
    }
}

fn handle_webhook_list(state: &Arc<AppState>) -> Handled {
    let logs = state.notifier().logs(1_000);
    let mut targets = state
        .config
        .current()
        .webhook
        .iter()
        .map(|target| {
            let latest = logs.iter().find(|log| log.target == target.name);
            serde_json::json!({
                "name":target.name,
                "type":target.kind,
                "events":target.events,
                "enabled":target.enabled,
                "status":latest.map(|log| if log.success {"ok"} else {"failed"}).unwrap_or("never"),
                "last_delivery_at":latest.map(|log| log.timestamp)
            })
        })
        .collect::<Vec<_>>();
    targets.sort_by(|left, right| {
        compare_display_text(
            left["name"].as_str().unwrap_or_default(),
            right["name"].as_str().unwrap_or_default(),
        )
    });
    to_value(targets)
}

pub(super) fn handle_account_export(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    #[derive(serde::Deserialize, Default)]
    struct Params {
        #[serde(default)]
        redact: bool,
    }
    let params: Params = if params.is_null() {
        Params::default()
    } else {
        parse_params(params)?
    };
    let mut accounts = state.with_accounts(|store| store.all().to_vec());
    accounts.sort_by(|left, right| {
        compare_account_identity(&left.email, &left.id, &right.email, &right.id)
    });
    if params.redact {
        for account in &mut accounts {
            account.credentials.access_token = "<redacted>".into();
            account.credentials.refresh_token = account
                .credentials
                .refresh_token
                .as_ref()
                .map(|_| "<redacted>".into());
            account.credentials.client_secret = account
                .credentials
                .client_secret
                .as_ref()
                .map(|_| "<redacted>".into());
        }
    }
    to_value(accounts)
}

async fn handle_diagnose_endpoints(params: serde_json::Value) -> Handled {
    #[derive(serde::Deserialize)]
    struct Params {
        #[serde(default = "default_region")]
        region: String,
    }
    fn default_region() -> String {
        "us-east-1".into()
    }
    let params: Params = parse_params(params)?;
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|error| RpcError::internal(error.to_string()))?;
    let endpoints = vec![
        (
            "codewhisperer",
            crosslane_kiro::endpoint::CODEWHISPERER_URL.to_string(),
        ),
        ("amazonq", crosslane_kiro::endpoint::AMAZONQ_URL.to_string()),
        (
            "oidc",
            format!("https://oidc.{}.amazonaws.com/token", params.region),
        ),
    ];
    let probes = futures::future::join_all(endpoints.into_iter().map(|(name, url)| {
        let client = client.clone();
        async move {
            let started = std::time::Instant::now();
            match client.post(&url).json(&serde_json::json!({})).send().await {
                Ok(response) => serde_json::json!({
                    "name":name,"url":url,"reachable":true,
                    "status":response.status().as_u16(),
                    "latency_ms":started.elapsed().as_millis()
                }),
                Err(error) => serde_json::json!({
                    "name":name,"url":url,"reachable":false,
                    "latency_ms":started.elapsed().as_millis(),
                    "error":crosslane_translate::sanitize_error_message(&error.to_string())
                }),
            }
        }
    }))
    .await;
    to_value(probes)
}

async fn handle_subscriptions(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    #[derive(serde::Deserialize)]
    struct Params {
        id: Option<String>,
        provider: Option<String>,
    }
    let params: Params = parse_params(params)?;
    let provider = params.provider.as_deref().unwrap_or("kiro");
    let configured = state.config.current().effective_providers();
    if provider == "all" {
        let mut providers = Vec::new();
        for candidate in configured.into_iter().filter(|candidate| candidate.enabled) {
            if candidate.kind == "kiro" {
                match kiro_subscriptions(state, params.id.as_deref()).await {
                    Ok(value) => providers.push(serde_json::json!({
                        "provider_id":candidate.id,
                        "supported":true,
                        "result":value
                    })),
                    Err(error) => providers.push(serde_json::json!({
                        "provider_id":candidate.id,
                        "supported":true,
                        "error":error.message
                    })),
                }
            } else {
                providers.push(serde_json::json!({
                    "provider_id":candidate.id,
                    "supported":false,
                    "reason":format!("{} does not expose authoritative subscription data", candidate.kind)
                }));
            }
        }
        return to_value(serde_json::json!({"providers":providers}));
    }
    let candidate = configured
        .iter()
        .find(|candidate| candidate.id == provider)
        .ok_or_else(|| RpcError::bad_params(format!("unknown provider {provider}")))?;
    if candidate.kind != "kiro" {
        return to_value(serde_json::json!({
            "provider_id":candidate.id,
            "supported":false,
            "reason":format!("{} does not expose authoritative subscription data", candidate.kind)
        }));
    }
    kiro_subscriptions(state, params.id.as_deref()).await
}

async fn kiro_subscriptions(state: &Arc<AppState>, id: Option<&str>) -> Handled {
    let account = state
        .pool()
        .snapshot()
        .await
        .into_iter()
        .find(|account| {
            account.enabled && id.is_none_or(|id| account.id == id || account.email == id)
        })
        .ok_or_else(|| RpcError::bad_params("no matching enabled account"))?;
    let subscriptions = state
        .kiro()
        .list_subscriptions(&account)
        .await
        .map_err(|error| {
            RpcError::internal(crosslane_translate::sanitize_error_message(
                &error.to_string(),
            ))
        })?;
    to_value(serde_json::json!({
        "provider_id":"kiro",
        "supported":true,
        "account_id":account.id,
        "plans":subscriptions.subscription_plans,
        "disclaimer":subscriptions.disclaimer
    }))
}

fn to_value<T: serde::Serialize>(value: T) -> Handled {
    serde_json::to_value(value).map_err(|error| RpcError::internal(error.to_string()))
}

fn parse_params<T: serde::de::DeserializeOwned>(params: serde_json::Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|error| RpcError::bad_params(error.to_string()))
}

fn compare_display_text(left: &str, right: &str) -> std::cmp::Ordering {
    left.to_ascii_lowercase()
        .cmp(&right.to_ascii_lowercase())
        .then_with(|| left.cmp(right))
}

#[derive(Debug, Default, serde::Deserialize)]
struct TimeRangeParams {
    since_secs: Option<u64>,
    start_secs: Option<i64>,
    end_secs: Option<i64>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct StatusParams {
    #[serde(flatten)]
    range: TimeRangeParams,
    provider: Option<String>,
}

#[derive(Debug)]
struct ResolvedTimeRange {
    start: Option<i64>,
    end: Option<i64>,
    filtered: bool,
    truncated: bool,
}

fn resolve_time_range(
    params: &TimeRangeParams,
    default_start: Option<i64>,
    clamp_start: Option<i64>,
) -> Result<ResolvedTimeRange, RpcError> {
    if params.since_secs.is_some() && (params.start_secs.is_some() || params.end_secs.is_some()) {
        return Err(RpcError::bad_params(
            "since_secs cannot be combined with start_secs or end_secs",
        ));
    }
    let now = now_secs();
    let filtered =
        params.since_secs.is_some() || params.start_secs.is_some() || params.end_secs.is_some();
    let requested_start = match params.since_secs {
        Some(seconds) => Some(now.saturating_sub(
            i64::try_from(seconds).map_err(|_| RpcError::bad_params("since_secs is too large"))?,
        )),
        None => params.start_secs,
    };
    let requested_end = if filtered || default_start.is_some() {
        Some(params.end_secs.unwrap_or(now).min(now))
    } else {
        None
    };
    if requested_start
        .zip(requested_end)
        .is_some_and(|(start, end)| start > end)
    {
        return Err(RpcError::bad_params(
            "statistics start time must not be after end time",
        ));
    }
    let mut start = requested_start.or(default_start);
    let mut truncated = false;
    if let Some(minimum) = clamp_start {
        if requested_end.is_some_and(|end| end < minimum) {
            return Err(RpcError::bad_params(
                "statistics range ends before the current daemon session started",
            ));
        }
        let unclamped = start.unwrap_or(minimum);
        truncated = unclamped < minimum;
        start = Some(unclamped.max(minimum));
    }
    Ok(ResolvedTimeRange {
        start,
        end: requested_end,
        filtered,
        truncated,
    })
}

async fn handle_status(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    let params: StatusParams = if params.is_null() {
        StatusParams::default()
    } else {
        parse_params(params)?
    };
    let provider_filter = validated_provider_filter(state, params.provider.as_deref()).await?;
    let session_started_at = state.stats.session_started_at();
    let range = resolve_time_range(
        &params.range,
        Some(session_started_at),
        Some(session_started_at),
    )?;
    let config = state.config.current();
    let legacy_kiro_only = config.provider.is_empty();
    let mut services = state.proxy_services.views(&config).await;
    if let Some(provider) = provider_filter.as_deref() {
        services.retain(|service| {
            if service.allowed_providers.is_empty() {
                provider == "kiro"
            } else {
                service
                    .allowed_providers
                    .iter()
                    .any(|allowed| allowed == provider)
            }
        });
    }
    let running_services = services
        .iter()
        .filter(|service| service.running)
        .collect::<Vec<_>>();
    let listen = if running_services.is_empty() {
        "-".to_string()
    } else {
        running_services
            .iter()
            .map(|service| format!("{}:{}", service.host, service.port))
            .collect::<Vec<_>>()
            .join(",")
    };
    let account_list: ProviderAccountListResult = serde_json::from_value(
        providers::handle_account_list(
            state,
            serde_json::json!({"provider":provider_filter.as_deref().unwrap_or("all")}),
        )
        .await?,
    )
    .map_err(|error| RpcError::internal(error.to_string()))?;
    let total = account_list.accounts.len();
    let enabled = account_list
        .accounts
        .iter()
        .filter(|account| account.enabled)
        .count();
    let count_health = |health: &str| {
        account_list
            .accounts
            .iter()
            .filter(|account| account.health == health)
            .count()
    };
    let hint = if total == 0 {
        if legacy_kiro_only {
            Some("无可用账号，请先添加：crosslane account import".to_string())
        } else {
            Some(format!(
                "提供源 {} 没有账号，请先使用 crosslane account add/import",
                provider_filter.as_deref().unwrap_or("all")
            ))
        }
    } else if enabled == 0 {
        Some("所有账号均已停用，代理无法服务请求".to_string())
    } else {
        None
    };
    let pool = state.pool();
    let mut stats = if range.filtered {
        state.stats.session_window(range.start, range.end, None)
    } else {
        // The default status view is the full process session and can use the
        // O(1) cumulative counter instead of walking every retained minute.
        state.stats.session_window(None, None, None)
    };
    if let Some(provider) = provider_filter.as_deref() {
        stats.retain_provider(provider);
    }
    let request_count = stats.total.requests;
    let success_rate = if request_count == 0 {
        0.0
    } else {
        stats.total.successes as f64 * 100.0 / request_count as f64
    };
    let average_latency_ms = stats
        .total
        .duration_ms
        .checked_div(stats.total.duration_samples)
        .unwrap_or(0);
    let (daily_credit_day, daily_credit_used, daily_credit_reserved, daily_credit_limit) =
        state.meter.daily_snapshot();
    let enabled_services = services.iter().filter(|service| service.enabled).count();
    let mut readiness_reasons = state.task_registry.readiness_issues(state);
    if enabled_services == 0 {
        readiness_reasons.push("no enabled proxy service is configured".to_string());
    } else if running_services.len() < enabled_services {
        readiness_reasons.push(format!(
            "only {} of {enabled_services} enabled proxy services are running",
            running_services.len()
        ));
    }
    let mut readiness_providers = BTreeSet::new();
    for service in services.iter().filter(|service| service.enabled) {
        let allowed = if service.allowed_providers.is_empty() {
            vec!["kiro"]
        } else {
            service
                .allowed_providers
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        };
        let relevant = allowed
            .into_iter()
            .filter(|provider| {
                provider_filter
                    .as_deref()
                    .is_none_or(|selected| *provider == selected)
            })
            .collect::<Vec<_>>();
        readiness_providers.extend(relevant.iter().map(|provider| (*provider).to_string()));
        let service_config = config
            .proxy_service
            .iter()
            .find(|configured| configured.id == service.id);
        if !account_list.accounts.iter().any(|account| {
            account.enabled
                && account.health == "available"
                && relevant.contains(&account.provider_id.as_str())
                && service_config.is_some_and(|configured| {
                    configured.includes_provider_account(
                        &account.provider_id,
                        &account.id,
                        &account.tags,
                    )
                })
        }) {
            readiness_reasons.push(format!(
                "proxy service {} has no available account in its provider scope",
                service.name
            ));
        }
    }
    for (provider, error) in &account_list.errors {
        if readiness_providers.contains(provider) {
            readiness_reasons.push(format!(
                "provider {provider} account status failed: {error}"
            ));
        }
    }
    if let Some(error) = state.meter.recovery_error() {
        readiness_reasons.push(format!("metering recovery required: {error}"));
    }
    let ready = readiness_reasons.is_empty();
    let descriptors = state
        .providers
        .descriptors()
        .await
        .into_iter()
        .filter(|descriptor| {
            provider_filter
                .as_deref()
                .is_none_or(|provider| descriptor.id.as_str() == provider)
        })
        .collect::<Vec<_>>();
    let provider_views = descriptors
        .into_iter()
        .map(|descriptor| {
            let accounts = account_list
                .accounts
                .iter()
                .filter(|account| account.provider_id == descriptor.id.as_str())
                .collect::<Vec<_>>();
            ProviderStatusView {
                id: descriptor.id.to_string(),
                kind: descriptor.kind,
                enabled: descriptor.enabled,
                status: descriptor.status,
                error: descriptor.error,
                account_total: accounts.len(),
                account_enabled: accounts.iter().filter(|account| account.enabled).count(),
                account_available: accounts
                    .iter()
                    .filter(|account| account.enabled && account.health == "available")
                    .count(),
            }
        })
        .collect();
    to_value(StatusResult {
        version: env!("CARGO_PKG_VERSION").to_string(),
        pid: std::process::id(),
        uptime_secs: state.uptime_secs(),
        listen,
        proxy_service_total: services.len(),
        proxy_service_running: running_services.len(),
        admin_socket: state.admin_socket().display().to_string(),
        account_total: total,
        account_enabled: enabled,
        account_available: count_health("available"),
        account_protected: count_health("low_credit"),
        account_cooling: count_health("cooling"),
        account_exhausted: count_health("exhausted"),
        account_banned: count_health("banned"),
        account_refreshing: count_health("refreshing"),
        active_requests: if legacy_kiro_only || provider_filter.as_deref() == Some("kiro") {
            pool.active().await
        } else {
            state.admission.current()
        },
        max_concurrent_requests: state.admission.maximum(),
        queued_requests: pool.queued(),
        request_count,
        success_rate,
        average_latency_ms,
        credits: stats.total.credits,
        stats_scope: "session".to_string(),
        stats_start: range.start,
        stats_end: range.end,
        stats_resolution_secs: 60,
        stats_truncated: range.truncated,
        daily_credit_day,
        daily_credit_used,
        daily_credit_reserved,
        daily_credit_limit,
        config_path: state.paths.config_file.display().to_string(),
        config_reloaded_at: state.config_reloaded_at(),
        // Reported beside readiness, not in it: drift does not stop serving.
        config_drift: state.config_drift(),
        hint,
        ready,
        readiness_reasons,
        provider_scope: provider_filter.unwrap_or_else(|| "all".into()),
        providers: provider_views,
    })
}

async fn handle_config_show(state: &Arc<AppState>, include_capacity_scope: bool) -> Handled {
    let raw = tokio::fs::read_to_string(&state.paths.config_file)
        .await
        .unwrap_or_default();
    let config = state.config.current();
    let effective_json = serde_json::to_value(config.as_ref())
        .map_err(|error| RpcError::internal(error.to_string()))?;
    let capacity_service_ids =
        (include_capacity_scope && config.uses_capacity_defaults()).then(|| {
            let pool = state.pool();
            config
                .proxy_service
                .iter()
                .filter(|service| service.enabled && pool.service_fully_scheduled(service))
                .map(|service| service.id.clone())
                .collect()
        });
    to_value(ConfigShowResult {
        path: state.paths.config_file.display().to_string(),
        raw,
        effective_json,
        capacity_service_ids,
    })
}

fn handle_config_path(state: &Arc<AppState>) -> ConfigPathResult {
    let config = state.config.current();
    let log_base_path = resolved_log_base_path(state, &config.log);
    let log_directory = log_base_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    ConfigPathResult {
        config_file: state.paths.config_file.display().to_string(),
        accounts_file: state.paths.accounts_file.display().to_string(),
        daily_file: state.paths.daily_file.display().to_string(),
        stats_file: state.paths.stats_file.display().to_string(),
        admin_socket: state.admin_socket().display().to_string(),
        default_admin_socket: Some(Config::default().admin.socket),
        status_http_hot_reload: true,
        log_base_path: log_base_path.display().to_string(),
        log_directory: log_directory.display().to_string(),
    }
}

async fn handle_config_reload(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    #[derive(serde::Deserialize, Default)]
    struct Params {
        #[serde(default)]
        force: bool,
    }
    let Params { force } = if params.is_null() {
        Params::default()
    } else {
        parse_params(params)?
    };
    // The CLI holds the cross-process config file lock for an enclosing
    // mutation/reload transaction. Serialize before reading so an older reload
    // cannot be applied after a newer snapshot.
    let _pool_change = state.lock_pool_change().await;
    let _mutation = state.lock_config_mutation().await;
    let next = match load_config(&state.paths.config_file).await {
        Ok(config) => config,
        Err(error) => {
            return to_value(ConfigReloadResult {
                applied: false,
                error: Some(error.to_string()),
                needs_restart: vec![],
            });
        }
    };
    if let Err(error) = next.validate() {
        return to_value(ConfigReloadResult {
            applied: false,
            error: Some(error.to_string()),
            needs_restart: vec![],
        });
    }

    let current = state.config.current();
    let (next, needs_restart) = merge_hot_reload(&current, next);
    let needs_restart = needs_restart
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>();
    for field in &needs_restart {
        warn!(field = %field, "configuration field requires restart");
    }
    if !force {
        if let Some(error) = pool_guard::service_tag_change_error(state, &current, &next).await? {
            return to_value(ConfigReloadResult {
                applied: false,
                error: Some(error),
                needs_restart,
            });
        }
    }
    if let Err(error) = state.apply_config_transaction_locked(&next).await {
        warn!(%error, "configuration reload rolled back");
        return to_value(ConfigReloadResult {
            applied: false,
            error: Some(error),
            needs_restart,
        });
    }
    state.mark_config_reloaded(now_secs());
    to_value(ConfigReloadResult {
        applied: true,
        error: None,
        needs_restart,
    })
}

/// Pool check for daemon-initiated reloads (SIGHUP, file watcher), which have
/// no force flag. Callers must hold [`AppState::lock_pool_change`] until the
/// approved config is applied, and restore the running file when rejected.
pub(crate) async fn reload_pool_guard(
    state: &Arc<AppState>,
    current: &crosslane_core::config::Config,
    next: &crosslane_core::config::Config,
) -> Result<(), String> {
    match pool_guard::service_tag_change_error(state, current, next).await {
        Ok(None) => Ok(()),
        Ok(Some(error)) => Err(error),
        Err(error) => Err(error.message),
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn summarize(account: &Account, pool: &PoolConfig) -> AccountSummary {
    let mut tags = account.tags.clone();
    tags.sort();
    AccountSummary {
        id: account.id.clone(),
        email: account.email.clone(),
        label: account.label.clone(),
        enabled: account.enabled,
        health: None,
        tags,
        subscription: account
            .subscription
            .as_ref()
            .map(|subscription| format!("{:?}", subscription.kind)),
        credit_current: account.usage.as_ref().map(|usage| usage.current),
        credit_limit: account
            .usage
            .as_ref()
            .map(|usage| effective_credit_limit(usage, pool)),
        token_expires_at: account.credentials.expires_at,
        credit_exhausted: account.credit_exhausted,
    }
}

mod accounts;

#[cfg(test)]
use accounts::{authenticated_sso_user_id, sso_identities_match};
use accounts::{
    compare_account_identity, effective_account_health, handle_account_add_sso,
    handle_account_import, handle_account_list, handle_account_probe, handle_account_refresh,
    handle_account_remove, handle_account_reset_health, handle_account_services,
    handle_account_set_enabled, handle_account_show, handle_account_tag,
    handle_regenerate_machine_id,
};

mod routing;
#[derive(Clone, serde::Deserialize)]
struct PoolParams {
    /// Requested by the human-readable account tables on the admin socket.
    #[serde(default)]
    include_account_names: bool,
    #[serde(default)]
    explain: bool,
    #[serde(default)]
    scenario: crosslane_pool::RouteScenario,
    #[serde(default)]
    check_activation: bool,
    #[serde(default = "default_pool_model")]
    model: String,
    #[serde(default, alias = "service")]
    service_id: Option<String>,
    #[serde(default, alias = "api_key")]
    api_key_id: Option<String>,
    #[serde(default)]
    input_model: Option<String>,
    #[serde(default)]
    target_account_group: Option<crosslane_core::config::AccountGroup>,
    #[serde(default)]
    mapping: Option<String>,
    #[serde(default)]
    failover: Option<String>,
}

#[derive(serde::Serialize)]
struct PoolAccountView {
    #[serde(flatten)]
    score: crosslane_pool::ScoreExplanation,
    ready: bool,
    account_name: String,
}

fn default_pool_model() -> String {
    "minimax-m2.5".into()
}

/// One scope and one weighted choice for every row. A list of per-account
/// previews cannot establish the absence of a model from the whole group.
struct KiroInspection {
    denied: Option<&'static str>,
    accounts: Vec<Account>,
    route: crosslane_pool::RouteRequest,
    mapping: crosslane_translate::model::ModelRoute,
    preview: crosslane_pool::RoutePreview,
    scores: Vec<crosslane_pool::ScoreExplanation>,
    used_default: bool,
    scoped: bool,
}

fn inspection_scope<'a>(
    config: &'a Config,
    params: &PoolParams,
) -> Result<(Option<&'a ProxyServiceConfig>, Option<&'a ApiKeyConfig>), RpcError> {
    let service = params
        .service_id
        .as_deref()
        .map(|selector| {
            index_by_id_or_name(&config.proxy_service, selector, |s| {
                (Some(&s.id), Some(&s.name))
            })
            .map(|i| &config.proxy_service[i])
            .filter(|s| s.enabled && config.allowed_providers_for_service(s).contains(&"kiro"))
            .ok_or_else(|| RpcError::bad_params("unknown or disabled Kiro service"))
        })
        .transpose()?;
    let selector = match (params.api_key_id.as_deref(), service) {
        (Some(selector), _) => Some(selector),
        (None, Some(service)) => match service.api_key_ids.as_slice() {
            [only] => Some(only.as_str()),
            _ if params.explain => None,
            _ => return Err(RpcError::bad_params("specify --api-key for this service")),
        },
        _ => None,
    };
    let key = selector
        .map(|selector| {
            index_by_id_or_name(&config.api_key, selector, |key| {
                (key.id.as_deref(), Some(&key.name))
            })
            .map(|i| &config.api_key[i])
            .filter(|key| {
                key.enabled
                    && config.allowed_providers_for_key(key).contains(&"kiro")
                    && key
                        .id
                        .as_ref()
                        .is_some_and(|id| service.is_none_or(|s| s.api_key_ids.contains(id)))
            })
            // A mistakenly supplied secret must never become an RPC error.
            .ok_or_else(|| RpcError::bad_params("unknown or unauthorized API key for Kiro"))
        })
        .transpose()?;
    Ok((service, key))
}

async fn inspect_kiro(
    state: &Arc<AppState>,
    config: &Config,
    params: &PoolParams,
) -> Result<KiroInspection, RpcError> {
    let input = params
        .input_model
        .as_deref()
        .unwrap_or(&params.model)
        .trim();
    let local = input.strip_prefix("kiro/").unwrap_or(input);
    if local.is_empty() || config.unqualified_model(local) != local {
        return Err(RpcError::bad_params("expected one Kiro model ID"));
    }
    let (service, key) = inspection_scope(config, params)?;
    // A key alone may span several services. Only show accounts reachable
    // through one of its enabled Kiro services, without guessing a service.
    let key_services = key.filter(|_| service.is_none()).map(|k| {
        config
            .proxy_service
            .iter()
            .filter(|s| {
                s.enabled
                    && k.id.as_ref().is_some_and(|id| s.api_key_ids.contains(id))
                    && config.allowed_providers_for_service(s).contains(&"kiro")
            })
            .collect::<Vec<_>>()
    });
    let pool = state.pool();
    let accounts: Vec<_> = pool
        .snapshot()
        .await
        .into_iter()
        .filter(|a| service.is_none_or(|s| s.includes_account(a)))
        .filter(|a| {
            key_services
                .as_ref()
                .is_none_or(|services| services.iter().any(|s| s.includes_account(a)))
        })
        .collect();
    let ids = accounts.iter().map(|a| a.id.clone()).collect();
    let active = config
        .pool
        .untagged
        .as_ref()
        .is_some_and(|cfg| cfg.executing());
    // A branch of a detailed explanation must keep the current mode.
    // Older explicit group and failover probes may still simulate execution.
    let simulate =
        !active && !params.explain && (params.mapping.is_some() || params.failover.is_some());
    let target = params.mapping.as_ref().map(|_| params.model.trim());
    let generic = ProxyServiceConfig::default();
    let resolved = state
        .inspect_kiro_route(
            config,
            service.unwrap_or(&generic),
            key,
            &ids,
            input,
            target,
            simulate,
            params.explain,
        )
        .await;
    let (mapping, route, denied) = match resolved {
        Ok((map, route)) => {
            let mismatch = params.mapping.as_ref().is_some_and(|v| {
                route
                    .mapping
                    .as_ref()
                    .or(route.legacy_mapping.as_ref())
                    .or(map.rule.as_ref())
                    != Some(v)
            }) || params
                .target_account_group
                .is_some_and(|g| route.group != Some(g))
                || params
                    .failover
                    .as_ref()
                    .is_some_and(|v| route.failover.as_ref() != Some(v));
            (map, route, mismatch.then_some("policy_changed"))
        }
        Err(reason) => (
            crosslane_translate::model::ModelRoute {
                original: local.to_owned(),
                mapped: local.to_owned(),
                rule: None,
                rule_index: None,
            },
            crosslane_pool::RouteRequest {
                source: local.to_owned(),
                service: service.map(|s| s.id.clone()).unwrap_or_default(),
                key: key.and_then(|k| k.id.clone()).unwrap_or_default(),
                ..Default::default()
            },
            Some(reason),
        ),
    };
    let (mut preview, mut scores) = pool
        .explain_scenario(&mapping.mapped, &ids, &route, params.scenario)
        .await;
    let denied = denied.or_else(|| {
        (config.unqualified_model(&mapping.mapped) != mapping.mapped).then_some("cross_provider")
    });
    let default = config.features.default_model_id.trim();
    let used_default = denied.is_none()
        && active
        && preview.absent
        && !route.exact_catalog_match(&mapping.mapped)
        && route.group.is_none()
        && route.failover.is_none()
        && !default.is_empty()
        && default != mapping.mapped;
    if used_default {
        (preview, scores) = pool.explain_route(default, &ids, &route).await;
    }
    if let Some(reason) = denied {
        preview = crosslane_pool::RoutePreview {
            reason: reason.to_owned(),
            ..Default::default()
        };
        for score in &mut scores {
            score.eligible = false;
            score.reason = reason.to_owned();
            score.score = f64::INFINITY;
        }
    } else if preview.transferred {
        // A single path is selected. Do not add spare primary slots to
        // available backup capacity when both are currently compatible.
        for score in &mut scores {
            if score.eligible && score.reason != "transfer_available" {
                score.eligible = false;
                score.reason = "primary_not_selected".into();
                score.score = f64::INFINITY;
            }
        }
    }
    Ok(KiroInspection {
        denied,
        accounts,
        route,
        mapping,
        preview,
        scores,
        used_default,
        scoped: service.is_some() || key.is_some(),
    })
}

async fn handle_pool(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    let params: PoolParams = parse_params(if params.is_null() {
        serde_json::json!({})
    } else {
        params
    })?;
    let pool = state.pool();
    if params.check_activation {
        // Preview the same transition reload will validate, without reserving
        // seats, changing the running policy or sending a model request.
        use crosslane_core::config::UntaggedMode;
        let mut candidate = (*state.config.current()).clone();
        let observing = candidate.pool.untagged.as_mut().is_some_and(|policy| {
            let observing = policy.mode == UntaggedMode::Observe;
            policy.mode = UntaggedMode::Enforce;
            observing
        });
        return to_value(serde_json::json!({
            "observing": observing,
            "activation_ready": observing && pool.validate_policy(&candidate).is_ok(),
        }));
    }
    let config = state.config.routing();
    let inspection = inspect_kiro(state, &config, &params).await?;
    let diagnostics = routing::explain(state, &config, &params, &inspection).await?;
    let KiroInspection {
        accounts,
        route,
        mapping,
        preview,
        scores,
        used_default,
        scoped,
        ..
    } = inspection;
    let account_names = accounts
        .iter()
        .map(|a| (a.id.as_str(), a.display_name()))
        .collect::<HashMap<_, _>>();
    let mut schedule = pool.schedule_snapshot(&preview.model);
    if scoped {
        // Global rotation plans and fault scopes can contain identities or
        // rule names from other services. Return only scoped account facts.
        if let Some(view) = &mut schedule {
            let mut rows = view["accounts"].take();
            if let Some(rows) = rows.as_array_mut() {
                rows.retain(|row| {
                    row["account_id"]
                        .as_str()
                        .is_some_and(|id| account_names.contains_key(id))
                });
            }
            *view = serde_json::json!({"mode":view["mode"], "accounts":rows, "scoped":true});
        }
    } else if let (Some(view), Some(policy)) = (&mut schedule, &config.pool.untagged) {
        view["max_requests_per_second"] = serde_json::json!(policy.catalog.max_requests_per_second);
        view["current_requests_per_second_limit"] =
            serde_json::json!(state.kiro().catalog_requests_per_second());
    }
    // Enrich only this response, after applying the service/key scope. The
    // scheduler's shared snapshots, diagnostics and JSON stay free of names.
    if params.include_account_names {
        if let Some(rows) = schedule.as_mut().and_then(|v| v["accounts"].as_array_mut()) {
            for row in rows {
                if let Some(name) = row["account_id"]
                    .as_str()
                    .and_then(|id| account_names.get(id))
                {
                    row["account_name"] = serde_json::json!(name);
                }
            }
        }
    }
    let scores = scores
        .into_iter()
        .map(|score| PoolAccountView {
            ready: score.eligible && score.reason != "at_capacity",
            account_name: if !params.include_account_names && (scoped || schedule.is_some()) {
                String::new()
            } else {
                account_names
                    .get(score.account_id.as_str())
                    .copied()
                    .unwrap_or_default()
                    .to_owned()
            },
            score,
        })
        .collect::<Vec<_>>();
    let pool_config = &config.pool;
    let ready = scores.iter().filter(|s| s.ready).count();
    let simulated = schedule.as_ref().is_some_and(|s| s["mode"] == "observe");
    let mut output = serde_json::json!({
        "scheduling_schema":crosslane_ipc::protocol::MAPPED_SCHEDULING_SCHEMA,
        "route_diagnostics":true,
        "diagnostics":{"routing":diagnostics},
        "schedule":schedule,
        "preview": preview,
        "simulated":simulated,
        "ready_accounts":ready,
        "model": params.model,
        "mapped_model":mapping.mapped,
        "mapping_rule":if preview.transferred { &route.failover } else { &mapping.rule },
        "target_account_group":preview.group.or(route.group),
        "failover":route.failover,
        "service_id":route.service,
        "api_key_id":route.key,
        "used_default":used_default,
        "queued": if scoped {pool.scoped_queued(&route.service,&route.key)}else{pool.queued()},
        "accounts": scores,
        "scoring": {
            "weight_active": pool_config.balance.weight_active,
            "weight_credit": pool_config.balance.weight_credit,
            "weight_idle": pool_config.balance.weight_idle,
            "max_concurrent_per_account": pool_config.max_concurrent_per_account,
            "idle_window_ms": pool_config.balance.idle_window_ms,
        }
    });
    confirm_key_scope(&params, &mut output);
    Ok(output)
}

// Older daemons echoed the key ID even when they returned the global pool.
fn confirm_key_scope(params: &PoolParams, output: &mut serde_json::Value) {
    if params.api_key_id.is_some() && params.service_id.is_none() {
        output["key_scope_filtered"] = true.into();
    }
}

#[derive(serde::Deserialize, Default)]
struct StatsParams {
    #[serde(default)]
    detail: bool,
    recent: Option<usize>,
    #[serde(flatten)]
    range: TimeRangeParams,
    by: Option<String>,
    account: Option<String>,
    provider: Option<String>,
    level: Option<String>,
}

async fn handle_stats(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    let mut params: StatsParams = if params.is_null() {
        StatsParams::default()
    } else {
        parse_params(params)?
    };
    if params.provider.as_deref() == Some("all") {
        params.provider = None;
    }
    if let Some(provider) = params.provider.as_deref() {
        let provider = crosslane_core::provider::ProviderId::parse(provider)
            .map_err(|error| RpcError::bad_params(error.to_string()))?;
        if !state
            .providers
            .descriptors()
            .await
            .iter()
            .any(|descriptor| descriptor.id == provider)
        {
            return Err(RpcError::bad_params(format!(
                "provider not found: {provider}"
            )));
        }
    }
    let range = resolve_time_range(&params.range, None, None)?;
    if params.by.as_deref() == Some("apikey") {
        if !params.detail {
            return Err(RpcError::bad_params("stats grouping requires detail=true"));
        }
        if range.filtered {
            return Err(RpcError::bad_params(
                "time ranges are not supported for API key usage grouping; use `crosslane apikey history`",
            ));
        }
        let by_apikey = if let Some(provider) = params.provider.as_deref() {
            handle_apikey_list(state, serde_json::json!({"provider":provider})).await?
        } else {
            serde_json::to_value(state.meter.list())
                .map_err(|error| RpcError::internal(error.to_string()))?
        };
        return to_value(serde_json::json!({
            "scope":"persistent",
            "range":{"start":null,"end":null,"resolution_secs":60,"truncated":false},
            "by_apikey":by_apikey
        }));
    }
    let available_start = state.stats.persistent_history_started_at();
    let prefix_complete = state.stats.persistent_history_prefix_complete();
    let requested_recent = if params.detail {
        params.recent
    } else {
        // Summary-only queries never serialize request diagnostics. Avoid even
        // cloning references for the bounded diagnostic ring.
        Some(0)
    };
    let mut stats = state
        .stats
        .window_between(range.start, range.end, requested_recent)
        .await
        .map_err(|error| RpcError::internal(format!("read statistics history: {error}")))?;
    if let Some(provider) = params.provider.as_deref() {
        stats.retain_provider(provider);
    }
    let missing_ranges = if range.filtered {
        stats
            .history_gaps
            .iter()
            .filter(|gap| {
                range.start.is_none_or(|start| gap.end >= start)
                    && range.end.is_none_or(|end| gap.start <= end)
            })
            .cloned()
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let history_complete = prefix_complete && stats.history_gaps.is_empty();
    let prefix_truncated = !prefix_complete
        && available_start
            .is_none_or(|available| range.start.is_none_or(|start| start < available));
    let truncated = range.filtered && (prefix_truncated || !missing_ranges.is_empty());
    if params.account.is_some() || params.provider.is_some() || params.level.is_some() {
        stats.recent_requests.retain(|request| {
            params
                .account
                .as_deref()
                .is_none_or(|account| request.account_id == account)
                && params.provider.as_deref().is_none_or(|provider| {
                    let request_provider = if request.provider_id.is_empty() {
                        "kiro"
                    } else {
                        &request.provider_id
                    };
                    request_provider == provider
                })
                && params.level.as_deref().is_none_or(|level| match level {
                    "error" => request.status >= 500,
                    "warn" => request.status >= 400,
                    _ => true,
                })
        });
    }
    let percentiles = stats.percentiles();
    let average_ms = stats
        .total
        .duration_ms
        .checked_div(stats.total.duration_samples)
        .unwrap_or_else(|| {
            stats
                .latencies_ms
                .iter()
                .fold(0u64, |total, value| total.saturating_add(*value))
                .checked_div(stats.latencies_ms.len() as u64)
                .unwrap_or(0)
        });
    let range_json = serde_json::json!({
        "start":range.start,
        "end":range.end,
        "available_start":available_start,
        "history_complete":history_complete,
        "prefix_truncated":range.filtered && prefix_truncated,
        "missing_ranges":missing_ranges,
        "resolution_secs":60,
        "truncated":truncated
    });
    if !params.detail {
        return to_value(serde_json::json!({
            "scope":"persistent",
            "range":range_json,
            "summary":stats.total,
            "latency":{"average_ms":average_ms,"p50_ms":percentiles.0,"p95_ms":percentiles.1,"p99_ms":percentiles.2}
        }));
    }
    let grouped = match params.by.as_deref() {
        Some("provider") => serde_json::to_value(&stats.by_provider),
        Some("account") => serde_json::to_value(&stats.by_account),
        Some("endpoint") => serde_json::to_value(&stats.by_endpoint),
        Some("model") => serde_json::to_value(&stats.by_model),
        Some(other) => {
            return Err(RpcError::bad_params(format!(
                "unknown stats group: {other}"
            )))
        }
        None => serde_json::to_value(&stats.total),
    }
    .map_err(|error| RpcError::internal(error.to_string()))?;
    // Bound aggregation to the same filtered recent requests returned to
    // this caller. No service name, model, key or trace becomes a label.
    let routing = routing::recent_counts(&stats.recent_requests);
    to_value(serde_json::json!({
        "scope":"persistent",
        "range":range_json,
        "routing_recent":routing,
        "stats":stats,
        "grouped":grouped,
        "latency":{"average_ms":average_ms,"p50_ms":percentiles.0,"p95_ms":percentiles.1,"p99_ms":percentiles.2}
    }))
}

#[derive(serde::Deserialize)]
struct TaskRunParams {
    name: String,
    provider: Option<String>,
}

async fn handle_task_run(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    let params: TaskRunParams = parse_params(params)?;
    if params.name == "model_cache_refresh" {
        let result = crate::tasks::refresh_models_for(state, params.provider.as_deref())
            .await
            .map_err(|error| RpcError::bad_params(error.to_string()))?;
        state.task_registry.record(&params.name, result.clone());
        return to_value(serde_json::json!({
            "name":params.name,
            "provider":params.provider.unwrap_or_else(|| "all".into()),
            "result":result
        }));
    }
    if params
        .provider
        .as_deref()
        .is_some_and(|provider| provider != "all")
    {
        return Err(RpcError::bad_params(
            "--provider is only supported for model_cache_refresh",
        ));
    }
    crate::tasks::run_named(state, &params.name)
        .await
        .map_err(|error| RpcError::bad_params(error.to_string()))
}

async fn handle_models(state: &Arc<AppState>) -> Handled {
    let config = state.config.current();
    if !config.models.dynamic_discovery {
        let mut models = crate::http::fallback_models(&config);
        sort_models_for_display(&mut models);
        return to_value(models);
    }
    let (mut cached, fresh) = state.models.get(config.models.cache_ttl_ms);
    if fresh {
        sort_models_for_display(&mut cached);
        return to_value(cached);
    }
    // A single account (including one with zero models) cannot establish
    // the provider-wide catalog.
    crate::tasks::refresh_models_for(state, Some("kiro"))
        .await
        .map_err(|error| RpcError::internal(error.to_string()))?;
    let (mut output, _) = state.models.get(config.models.cache_ttl_ms);
    sort_models_for_display(&mut output);
    to_value(output)
}

async fn handle_model_resolve(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    if !params["model"].is_string() {
        return Err(RpcError::bad_params("model must not be empty"));
    }
    let params: PoolParams = parse_params(params)?;
    let config = state.config.routing();
    let KiroInspection {
        mut accounts,
        route: policy,
        mapping: mut initial_route,
        preview,
        scores,
        used_default: initial_default,
        denied,
        scoped,
    } = inspect_kiro(state, &config, &params).await?;
    // The scheduler preview uses the catalog ID. Keep the ordinary mapping
    // visible separately from each account's resolved wire ID.
    if policy.resolved_primary.is_some() {
        if let Some(mapped) = &policy.mapped_primary {
            initial_route.mapped.clone_from(mapped);
        } else if initial_route.rule.is_none() {
            initial_route.mapped =
                crosslane_translate::model::strip_discovery_prefix(&policy.source).into();
        }
    }
    accounts.retain(|account| account.enabled);
    accounts.sort_by(|left, right| {
        compare_account_identity(
            left.display_name(),
            &left.id,
            right.display_name(),
            &right.id,
        )
    });
    let managed = config.pool.untagged.as_ref().is_some_and(|p| p.executing());
    if accounts.is_empty() && !managed && !scoped {
        return Err(RpcError::bad_params(
            "no enabled account for model resolution",
        ));
    }
    let pool = state.pool();
    let by_id = scores
        .iter()
        .map(|row| (row.account_id.as_str(), row))
        .collect::<HashMap<_, _>>();
    let key = config
        .api_key
        .iter()
        .find(|key| key.id.as_deref() == Some(&policy.key));
    let mut results = Vec::with_capacity(accounts.len());
    for account in accounts {
        let account_name = if !params.include_account_names && (scoped || managed) {
            String::new()
        } else {
            account.display_name().to_owned()
        };
        let health = effective_account_health(&pool, &account, &config.pool).await;
        let score = by_id.get(account.id.as_str()).copied();
        let protected = managed
            && (policy.group.is_some()
                || policy.failover.is_some()
                || config.pool.schedules(&account.tags));
        let mut schedulable = if managed || policy.resolved_primary.is_some() {
            score.is_some_and(|row| row.eligible && row.reason != "at_capacity")
        } else {
            health == "available"
        };
        let context = crosslane_translate::model::ModelMappingContext {
            provider_id: "kiro",
            service_id: (!policy.service.is_empty()).then_some(&policy.service),
            api_key_id: (!policy.key.is_empty()).then_some(&policy.key),
            remaining_percent: account
                .usage
                .as_ref()
                .and_then(|u| remaining_credit_percent(u, &config.pool)),
        };
        // Only an account-dependent rule can supersede the initial draw.
        let credit_rule = if denied.is_none()
            && !preview.transferred
            && policy.group.is_none()
            && (!policy.exact_model || policy.allow_capacity_credit_override)
            && (policy.failover.is_none() || policy.allow_capacity_credit_override)
        {
            crosslane_translate::model::first_routing_mapping(
                &policy.source,
                &config,
                context,
                false,
                policy.capacity_routing,
            )
            .map(|i| &config.model_mapping[i])
            .filter(|r| r.max_remaining_credit_percent.is_some())
        } else {
            None
        };
        let mut route = initial_route.clone();
        if let Some(rule) = credit_rule {
            route = crosslane_translate::model::map_model_with_groups(
                &policy.source,
                std::slice::from_ref(rule),
                context,
                "",
                false,
            );
            route.mapped = policy.root.freeze_mapping(rule, &route.mapped);
        } else if preview.transferred {
            route.mapped.clone_from(&preview.model);
            route.rule.clone_from(&policy.failover);
        }
        let runtime = pool.get(&account.id).await;
        let cached_runtime = if let Some(runtime) = runtime.as_ref() {
            runtime.has_model_cache().await.then_some(runtime)
        } else {
            None
        };
        let cache_loaded = cached_runtime.is_some();
        let (available_models, model_source) = if let Some(runtime) = cached_runtime {
            (runtime.supported_models().await, "account_cache")
        } else if protected {
            (Vec::new(), "verified_catalog")
        } else {
            (
                crosslane_kiro::static_models_for_account(&account)
                    .into_iter()
                    .map(|model| model.model_id)
                    .collect(),
                "static_catalog",
            )
        };
        let mut used_default = initial_default && credit_rule.is_none();
        let mut error = None;
        // A rejected mapping has no valid target. The input retained for
        // diagnostics must never be resolved as a fallback.
        let mut resolved_model = if let Some(reason) = denied {
            schedulable = false;
            error = Some(reason.to_owned());
            None
        } else if protected {
            if !schedulable {
                error = Some(
                    score
                        .map_or(preview.reason.as_str(), |row| row.reason.as_str())
                        .to_owned(),
                );
                None
            } else if let Some(rule) = credit_rule {
                // Match the real quota remap's same-identity reacquisition.
                let mut remap = policy.clone();
                remap.bind_credit_mapping(rule, context.remaining_percent);
                let result = pool
                    .preview_route(
                        &route.mapped,
                        &std::collections::HashSet::from([account.id.clone()]),
                        &remap,
                    )
                    .await;
                if result.eligible == 0 || result.reason != "available" {
                    error = Some(result.reason);
                    None
                } else {
                    Some(result.model)
                }
            } else {
                Some(preview.model.clone())
            }
        } else if let Some(primary) = policy
            .resolved_primary
            .as_deref()
            .filter(|_| schedulable && credit_rule.is_none())
        {
            // Bind eligible accounts to the service choice. Excluded rows
            // still explain what their own catalog would resolve below.
            crosslane_translate::model::resolve_model_alias(primary, &available_models)
                .filter(|_| cache_loaded)
        } else if policy.exact_model || credit_rule.is_some_and(|r| r.kind == "direct") {
            crosslane_translate::model::resolve_model_alias(&route.mapped, &available_models)
        } else {
            let mut model =
                crosslane_translate::model::resolve_dynamic_model(&route.mapped, &available_models);
            if model.is_none()
                && cache_loaded
                && !config.features.default_model_id.trim().is_empty()
            {
                model = crosslane_translate::model::resolve_dynamic_model(
                    &config.features.default_model_id,
                    &available_models,
                );
                used_default = model.is_some();
            }
            model
        };
        if [
            Some(policy.source.as_str()),
            Some(route.mapped.as_str()),
            resolved_model.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|model| config.is_model_disabled(model))
        {
            resolved_model = None;
            error = Some("model_disabled".to_owned());
        } else if (credit_rule.is_some_and(|r| r.kind == "direct")
            && key.is_some_and(|key| {
                let source = crosslane_translate::model::strip_discovery_prefix(&policy.source);
                [source, route.mapped.as_str()]
                    .iter()
                    .any(|id| !crate::http::model_is_allowed(&key.allowed_models, "kiro", id))
            }))
            || matches!(
                preview.reason.as_str(),
                "model_unauthorized" | "cross_provider" | "policy_changed"
            )
            || resolved_model.as_deref().is_some_and(|id| {
                key.is_some_and(|key| {
                    !crate::http::model_is_allowed(&key.allowed_models, "kiro", id)
                })
            })
        {
            resolved_model = None;
            error = Some("model_unauthorized".to_owned());
        }
        if resolved_model.is_none() {
            if managed || scoped {
                schedulable = false;
            }
            error.get_or_insert_with(|| "model_unavailable".to_owned());
        }
        results.push(ModelResolutionAccount {
            account_id: account.id,
            account_name,
            health,
            schedulable,
            mapped_model: if preview.transferred && schedulable {
                preview.model.clone()
            } else {
                route.mapped
            },
            mapping_rule: if preview.transferred && schedulable {
                policy.failover.clone()
            } else {
                route.rule
            },
            resolved_model,
            used_default: used_default && schedulable,
            model_source: model_source.into(),
            available_model_count: available_models.len(),
            error,
        });
    }
    let possible_models = results
        .iter()
        .filter(|a| a.schedulable)
        .filter_map(|a| a.resolved_model.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let resolved_model = (possible_models.len() == 1).then(|| possible_models[0].clone());
    let matched_accounts = results
        .iter()
        .filter(|a| a.schedulable && a.resolved_model.is_some())
        .count();
    let total_accounts = results.iter().filter(|a| a.schedulable).count();
    let mut output = to_value(ModelResolutionResult {
        input_model: params.model.clone(),
        mapped_model: if preview.transferred {
            preview.model.clone()
        } else {
            initial_route.mapped
        },
        mapping_rule: if preview.transferred {
            policy.failover.clone()
        } else {
            initial_route.rule
        },
        resolved_model,
        possible_models,
        matched_accounts,
        total_accounts,
        accounts: results,
    })?;
    if managed || scoped {
        output["available"] = (matched_accounts > 0).into();
        output["service_id"] = policy.service.into();
        output["api_key_id"] = policy.key.into();
        output["target_account_group"] = serde_json::json!(preview.group.or(policy.group));
        output["failover"] = serde_json::json!(policy.failover);
        if managed {
            output["preview"] = serde_json::json!(preview);
        }
    }
    confirm_key_scope(&params, &mut output);
    Ok(output)
}

fn sort_models_for_display(models: &mut [crosslane_kiro::ModelInfo]) {
    models.sort_by(|left, right| {
        compare_display_text(&left.model_id, &right.model_id)
            .then_with(|| compare_display_text(&left.model_name, &right.model_name))
    });
}

#[derive(serde::Deserialize)]
struct WebhookTestParams {
    name: Option<String>,
}

fn handle_webhook_test(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    use crosslane_notify::{WebhookEvent, WebhookEventKind};
    let params: WebhookTestParams = parse_params(params)?;
    let event = WebhookEvent::new(
        WebhookEventKind::Test,
        "Crosslane 告警测试",
        "- **状态：** 测试消息\n- **说明：** Webhook 配置和消息投递链路可用",
    );
    let notifier = state.notifier();
    let queued = notifier.emit_test(params.name.as_deref(), event);
    if queued == 0 {
        return Err(RpcError::bad_params(format!(
            "webhook not found, disabled, or not subscribed: {}",
            params.name.as_deref().unwrap_or("all")
        )));
    }
    to_value(
        serde_json::json!({"name":params.name.unwrap_or_else(|| "all".into()),"queued":queued}),
    )
}

#[derive(serde::Deserialize)]
struct WebhookLogsParams {
    #[serde(default = "default_webhook_tail")]
    tail: usize,
}

fn default_webhook_tail() -> usize {
    50
}

fn handle_webhook_logs(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    let params: WebhookLogsParams = if params.is_null() {
        WebhookLogsParams {
            tail: default_webhook_tail(),
        }
    } else {
        parse_params(params)?
    };
    to_value(state.notifier().logs(params.tail))
}

async fn handle_apikey_list(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    #[derive(Default, serde::Deserialize)]
    struct Params {
        provider: Option<String>,
    }
    let params: Params = if params.is_null() {
        Params::default()
    } else {
        parse_params(params)?
    };
    let provider = validated_provider_filter(state, params.provider.as_deref()).await?;
    let mut keys = state.meter.list();
    if let Some(provider) = provider.as_deref() {
        keys.retain(|key| {
            if key.allowed_providers.is_empty() {
                provider == "kiro"
            } else {
                key.allowed_providers
                    .iter()
                    .any(|allowed| allowed == provider)
            }
        });
        for key in &mut keys {
            key.usage.retain_provider(provider);
        }
    }
    to_value(keys)
}

async fn handle_service_list(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    #[derive(Default, serde::Deserialize)]
    struct Params {
        provider: Option<String>,
    }
    let params: Params = if params.is_null() {
        Params::default()
    } else {
        parse_params(params)?
    };
    let provider = validated_provider_filter(state, params.provider.as_deref()).await?;
    let config = state.config.current();
    let mut services = state.proxy_services.views(&config).await;
    if let Some(provider) = provider.as_deref() {
        services.retain(|service| {
            if service.allowed_providers.is_empty() {
                provider == "kiro"
            } else {
                service
                    .allowed_providers
                    .iter()
                    .any(|allowed| allowed == provider)
            }
        });
    }
    services.sort_by(|left, right| {
        compare_display_text(&left.name, &right.name).then_with(|| left.id.cmp(&right.id))
    });
    to_value(ProxyServiceListResult { services })
}

async fn validated_provider_filter(
    state: &Arc<AppState>,
    provider: Option<&str>,
) -> Result<Option<String>, RpcError> {
    let Some(provider) = provider.filter(|provider| *provider != "all") else {
        return Ok(None);
    };
    let id = crosslane_core::provider::ProviderId::parse(provider)
        .map_err(|error| RpcError::bad_params(error.to_string()))?;
    let descriptors = state.providers.descriptors().await;
    if !descriptors.iter().any(|descriptor| descriptor.id == id) {
        return Err(providers::unknown_provider(id.as_str(), &descriptors));
    }
    Ok(Some(id.to_string()))
}

fn handle_service_apikeys(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    let params: ProxyServiceApiKeysParams = parse_params(params)?;
    let selector = params.service.trim();
    if selector.is_empty() {
        return Err(RpcError::bad_params("service ID or name must not be empty"));
    }
    let config = state.config.current();
    let service = index_by_id_or_name(&config.proxy_service, selector, |service| {
        (Some(service.id.as_str()), Some(service.name.as_str()))
    })
    .and_then(|index| config.proxy_service.get(index))
    .ok_or_else(|| RpcError::bad_params(format!("proxy service not found: {selector}")))?;
    let mut api_keys = service
        .api_key_ids
        .iter()
        .filter_map(|key_id| {
            config
                .api_key
                .iter()
                .find(|key| key.id.as_deref() == Some(key_id.as_str()))
                .map(|key| {
                    let policy = crosslane_core::config::resolve_user_agent_check_policy(
                        config.server.enforce_user_agent_check,
                        service.skip_user_agent_check,
                        key.skip_user_agent_check,
                    );
                    ProxyServiceApiKeyView {
                        id: key_id.clone(),
                        name: key.name.clone(),
                        format: match key.format {
                            ApiKeyFormat::Sk => "sk",
                            ApiKeyFormat::Simple => "simple",
                            ApiKeyFormat::Token => "token",
                        }
                        .to_string(),
                        enabled: key.enabled,
                        skip_user_agent_check: key.skip_user_agent_check,
                        user_agent_check_enforced: policy.enforced(),
                        user_agent_check_reason: policy.reason().to_string(),
                        credits_limit: key.credits_limit,
                        key: params.show_secret.then(|| key.key.clone()),
                    }
                })
        })
        .collect::<Vec<_>>();
    api_keys.sort_by(|left, right| {
        compare_display_text(&left.name, &right.name).then_with(|| left.id.cmp(&right.id))
    });
    to_value(ProxyServiceApiKeysResult {
        service_id: service.id.clone(),
        service_name: service.name.clone(),
        api_keys,
    })
}

async fn handle_service_accounts(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    let params: ProxyServiceAccountsParams = parse_params(params)?;
    let selector = params.service.trim();
    if selector.is_empty() {
        return Err(RpcError::bad_params("service ID or name must not be empty"));
    }
    let config = state.config.current();
    let service = index_by_id_or_name(&config.proxy_service, selector, |service| {
        (Some(service.id.as_str()), Some(service.name.as_str()))
    })
    .and_then(|index| config.proxy_service.get(index))
    .ok_or_else(|| RpcError::bad_params(format!("proxy service not found: {selector}")))?;
    let mut result = service_accounts_result(state, service, true).await?;
    if let Some(provider) = params.provider.filter(|id| id != "all") {
        if !config
            .effective_providers()
            .iter()
            .any(|p| p.id == provider)
        {
            return Err(RpcError::bad_params(format!(
                "provider not found: {provider}"
            )));
        }
        if let Some(accounts) = result["provider_accounts"].as_array_mut() {
            accounts.retain(|account| account["provider_id"] == provider);
        }
        if provider != "kiro" {
            result["accounts"] = serde_json::json!([]);
        }
    }
    Ok(result)
}

async fn handle_service_account_change(
    state: &Arc<AppState>,
    params: serde_json::Value,
    add: bool,
) -> Handled {
    let params: ProxyServiceAccountChangeParams = parse_params(params)?;
    let selector = params.service.trim();
    if selector.is_empty() {
        return Err(RpcError::bad_params("service ID or name must not be empty"));
    }
    if params.accounts.is_empty() {
        return Err(RpcError::bad_params("at least one account is required"));
    }

    let file_lock = crosslane_store::atomic::lock_file_exclusive(&state.paths.config_file)
        .await
        .map_err(|error| RpcError::internal(format!("lock config: {error}")))?;
    let config_mutation = state.lock_config_mutation().await;
    let account_transaction = state
        .lock_account_storage()
        .await
        .map_err(|error| RpcError::internal(format!("lock accounts: {error}")))?;
    let mut durable_accounts = AccountStore::load(&state.paths.accounts_file)
        .await
        .map_err(|error| RpcError::internal(format!("load accounts: {error}")))?;
    state.configure_account_store(&mut durable_accounts);
    let disk_accounts = serde_json::to_value(durable_accounts.all())
        .map_err(|error| RpcError::internal(format!("serialize disk accounts: {error}")))?;
    let memory_accounts = state
        .with_accounts(|store| serde_json::to_value(store.all()))
        .map_err(|error| RpcError::internal(format!("serialize runtime accounts: {error}")))?;
    if disk_accounts != memory_accounts {
        state
            .apply_account_file_reload(durable_accounts)
            .await
            .map_err(RpcError::bad_params)?;
    }
    let mut resolved_ids = Vec::new();
    for reference in params.accounts {
        let reference = reference.trim();
        if reference.is_empty() {
            return Err(RpcError::bad_params("account references must not be empty"));
        }
        let resolved =
            providers::resolve_account_ref(state, params.provider.as_deref(), reference).await?;
        let id = &resolved.account_id;
        let qualified = if resolved.provider_id.as_str() == "kiro" {
            id.to_owned()
        } else {
            format!("{}/{id}", resolved.provider_id)
        };
        if !resolved_ids.contains(&qualified) {
            resolved_ids.push(qualified);
        }
    }

    let (raw, mut next, _) = service_config_snapshot_locked(state).await?;
    let service = index_by_id_or_name(&next.proxy_service, selector, |service| {
        (Some(service.id.as_str()), Some(service.name.as_str()))
    })
    .and_then(|index| next.proxy_service.get_mut(index))
    .ok_or_else(|| RpcError::bad_params(format!("proxy service not found: {selector}")))?;
    let original_service = service.clone();
    // Both forms are accepted for Kiro, but mutations persist the legacy form
    // so adding a qualified alias also clears an existing qualified exclusion.
    for references in [&mut service.account_ids, &mut service.excluded_account_ids] {
        for id in references.iter_mut() {
            if let Some(local) = id.strip_prefix("kiro/") {
                *id = local.to_owned();
            }
        }
        references.sort();
        references.dedup();
    }
    if add {
        for id in &resolved_ids {
            let provider = id.split_once('/').map(|(p, _)| p).unwrap_or("kiro");
            if !(if service.allowed_providers.is_empty() {
                provider == "kiro"
            } else {
                service.allowed_providers.iter().any(|p| p == provider)
            }) {
                return Err(RpcError::bad_params(format!(
                    "provider {provider} is not allowed for this service"
                )));
            }
        }
    }
    if add {
        service
            .excluded_account_ids
            .retain(|account_id| !resolved_ids.contains(account_id));
        for account_id in &resolved_ids {
            if !service.account_ids.contains(account_id) {
                service.account_ids.push(account_id.clone());
            }
        }
    } else {
        service
            .account_ids
            .retain(|account_id| !resolved_ids.contains(account_id));
        for account_id in &resolved_ids {
            if !service.excluded_account_ids.contains(account_id) {
                service.excluded_account_ids.push(account_id.clone());
            }
        }
    }
    service.account_ids.sort();
    service.excluded_account_ids.sort();
    let service_id = service.id.clone();
    let changed = service != &original_service;

    if !changed {
        let service = service.clone();
        drop(account_transaction);
        drop(config_mutation);
        drop(file_lock);
        return service_accounts_result(state, &service, false).await;
    }

    next.validate()
        .map_err(|error| RpcError::bad_params(error.to_string()))?;
    persist_service_config_locked(state, &raw, &next).await?;
    let service = next
        .proxy_service
        .iter()
        .find(|service| service.id == service_id)
        .cloned()
        .ok_or_else(|| RpcError::internal("updated proxy service is missing"))?;
    drop(account_transaction);
    drop(config_mutation);
    drop(file_lock);
    service_accounts_result(state, &service, false).await
}

async fn service_accounts_result(
    state: &Arc<AppState>,
    service: &ProxyServiceConfig,
    refresh: bool,
) -> Handled {
    let source = state.with_accounts(|store| store.all().to_vec());
    let pool = state.pool();
    let pool_config = state.runtime_config_snapshot().pool;
    let mut accounts = Vec::new();
    for account in source
        .iter()
        .filter(|account| service.includes_account(account))
    {
        let mut summary = summarize(account, &pool_config);
        summary.health = Some(effective_account_health(&pool, account, &pool_config).await);
        accounts.push(summary);
    }
    accounts.sort_by(|left, right| {
        compare_account_identity(&left.email, &left.id, &right.email, &right.id)
    });
    let all: ProviderAccountListResult = serde_json::from_value(if refresh {
        providers::handle_account_list(state, serde_json::Value::Null).await?
    } else {
        providers::cached_account_list(state, serde_json::Value::Null).await?
    })
    .map_err(|error| RpcError::internal(error.to_string()))?;
    let allowed = state
        .config
        .current()
        .allowed_providers_for_service(service)
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if all.errors.keys().any(|provider| allowed.contains(provider)) {
        return Err(RpcError::bad_params(
            "service account pool is unavailable for one or more providers",
        ));
    }
    let provider_accounts = all
        .accounts
        .into_iter()
        .filter(|account| {
            service.includes_provider_account(&account.provider_id, &account.id, &account.tags)
        })
        .collect();
    to_value(ProxyServiceAccountsResult {
        service_id: service.id.clone(),
        service_name: service.name.clone(),
        account_tag: service
            .account_tag
            .as_ref()
            .and_then(ServiceAccountTags::single_tag)
            .map(str::to_owned),
        account_tags: service.selected_account_tags().to_vec(),
        uses_global_pool: service.uses_global_account_pool(),
        account_ids: service.account_ids.clone(),
        excluded_account_ids: service.excluded_account_ids.clone(),
        accounts,
        provider_accounts,
    })
}

async fn service_config_snapshot_locked(
    state: &Arc<AppState>,
) -> Result<(String, Config, Option<u16>), RpcError> {
    let raw = tokio::fs::read_to_string(&state.paths.config_file)
        .await
        .map_err(|error| RpcError::internal(format!("read config: {error}")))?;
    let disk: Config = toml::from_str(&raw)
        .map_err(|_| RpcError::bad_params("could not parse current service configuration"))?;
    let pending_status_port = disk.status_http.enabled.then_some(disk.status_http.port);
    let (next, _) = merge_hot_reload(&state.config.current(), disk);
    Ok((raw, next, pending_status_port))
}

/// Callers hold the configuration-file and runtime-mutation locks. An atomic
/// rename can succeed before directory fsync reports an error, so a failed
/// write must be reconciled before watchers can observe the file again.
async fn write_config_update_locked(
    state: &Arc<AppState>,
    previous: &str,
    updated: &str,
) -> Result<(), RpcError> {
    let Err(error) = crosslane_store::atomic::write_bytes_atomically(
        &state.paths.config_file,
        updated.as_bytes(),
        Some(0o600),
    )
    .await
    else {
        return Ok(());
    };
    let unchanged = tokio::fs::read(&state.paths.config_file)
        .await
        .is_ok_and(|bytes| bytes == previous.as_bytes());
    if unchanged {
        warn!(event = "config.persistence_failed", error = %error, restored = true,
            "configuration write failed before changing the previous generation");
        return Err(RpcError::internal(
            "could not persist configuration change; previous configuration unchanged",
        ));
    }

    let rollback = crosslane_store::atomic::write_bytes_atomically(
        &state.paths.config_file,
        previous.as_bytes(),
        Some(0o600),
    )
    .await;
    // Rollback can itself replace the file before directory fsync fails.
    // Inspect actual bytes instead of inferring the generation from the error.
    let restored = tokio::fs::read(&state.paths.config_file)
        .await
        .is_ok_and(|bytes| bytes == previous.as_bytes());
    warn!(event = "config.persistence_failed", error = %error, restored,
        rollback_error = ?rollback.err(), "configuration write failed; disk rollback checked");
    Err(RpcError::internal(if restored {
        "could not persist configuration change; previous configuration restored"
    } else {
        "could not persist configuration change; restoring the previous configuration could not be verified"
    }))
}

async fn persist_service_config_locked(
    state: &Arc<AppState>,
    raw: &str,
    next: &Config,
) -> Result<(), RpcError> {
    let output = render_service_config_update(raw, next)?;
    // Restart-only fields remain unchanged on disk, so validate that
    // generation as well as the effective, hot-reloaded configuration.
    let persisted: Config = toml::from_str(&output)
        .map_err(|_| RpcError::bad_params("updated service configuration is invalid"))?;
    persisted
        .validate()
        .map_err(|error| RpcError::bad_params(error.to_string()))?;
    write_config_update_locked(state, raw, &output).await?;
    if let Err(error) = state.apply_config_transaction_locked(next).await {
        crosslane_store::atomic::write_bytes_atomically(
            &state.paths.config_file,
            raw.as_bytes(),
            Some(0o600),
        )
        .await
        .map_err(|rollback_error| {
            RpcError::internal(format!(
                "config apply failed ({error}); disk rollback failed: {rollback_error}"
            ))
        })?;
        return Err(RpcError::bad_params(format!(
            "proxy service update rejected: {error}"
        )));
    }
    state.mark_config_reloaded(now_secs());
    Ok(())
}

async fn handle_service_create(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    let params: ProxyServiceCreateParams = parse_params(params)?;
    let name = params.name.trim();
    if name.is_empty() {
        return Err(RpcError::bad_params("service name must not be empty"));
    }
    let _file_lock = crosslane_store::atomic::lock_file_exclusive(&state.paths.config_file)
        .await
        .map_err(|error| RpcError::internal(format!("lock config: {error}")))?;
    let _mutation = state.lock_config_mutation().await;
    let (raw, previous, pending_status_port) = service_config_snapshot_locked(state).await?;
    if previous
        .proxy_service
        .iter()
        .any(|service| service.name == name)
    {
        return Err(RpcError::bad_params(format!(
            "proxy service name already exists: {name}"
        )));
    }
    let account_tag = match params.account_tag {
        Some(selection) => {
            let mut tags = selection
                .tags()
                .iter()
                .map(|tag| tag.trim().to_owned())
                .collect::<Vec<_>>();
            if tags.is_empty() || tags.iter().any(String::is_empty) {
                return Err(RpcError::bad_params("account tags must not be empty"));
            }
            tags.sort();
            tags.dedup();
            ServiceAccountTags::from_tags(tags)
        }
        None => None,
    };

    let format_name = params.api_key_format.as_deref().unwrap_or("sk");
    let format = match format_name {
        "sk" => ApiKeyFormat::Sk,
        "token" => ApiKeyFormat::Token,
        "simple" => ApiKeyFormat::Simple,
        other => {
            return Err(RpcError::bad_params(format!(
                "unsupported API key format: {other}"
            )))
        }
    };
    let key = generate_api_key(format);
    let key_id = api_key_id(&key);
    let key_name = params
        .api_key_name
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| format!("{name}-default"));
    let allowed_providers = params.allowed_providers;
    let default_provider = params
        .default_provider
        .filter(|value| !value.trim().is_empty())
        .or_else(|| allowed_providers.first().cloned())
        .unwrap_or_else(|| "kiro".into());
    let port = match params.port {
        Some(port) => port,
        None => {
            if let Some(port) = pending_status_port {
                allocate_service_port(&previous, crate::http::http_port_override(), Some(port))?
            } else {
                next_service_port(&previous)?
            }
        }
    };
    let service = ProxyServiceConfig {
        web_search_provider: None,
        crs_relay: None,
        id: format!("svc_{}", uuid::Uuid::new_v4().simple()),
        name: name.to_string(),
        host: params.host.unwrap_or_else(|| previous.server.host.clone()),
        port,
        enabled: true,
        skip_user_agent_check: params.skip_user_agent_check,
        api_key_ids: vec![key_id.clone()],
        account_tag,
        account_ids: Vec::new(),
        excluded_account_ids: Vec::new(),
        default_provider,
        allowed_providers: allowed_providers.clone(),
        created_at: now_secs(),
    };
    let key_config = ApiKeyConfig {
        id: Some(key_id.clone()),
        name: key_name.clone(),
        key: key.clone(),
        format,
        enabled: true,
        skip_user_agent_check: false,
        credits_limit: None,
        allowed_providers,
        allowed_models: Vec::new(),
    };

    let mut next = previous.clone();
    next.api_key.push(key_config);
    next.proxy_service.push(service.clone());
    next.validate()
        .map_err(|error| RpcError::bad_params(error.to_string()))?;

    persist_service_config_locked(state, &raw, &next).await?;

    let view = state
        .proxy_services
        .views(&next)
        .await
        .into_iter()
        .find(|view| view.id == service.id)
        .ok_or_else(|| RpcError::internal("created proxy service is missing"))?;
    to_value(ProxyServiceCreateResult {
        service: view,
        api_key: CreatedApiKey {
            id: key_id,
            name: key_name,
            key,
        },
    })
}

/// Allocate after taking the config mutation lock, so concurrent creates see
/// the previous service before choosing their own port.
fn next_service_port(config: &Config) -> Result<u16, RpcError> {
    next_service_port_with_override(config, crate::http::http_port_override())
}

fn next_service_port_with_override(
    config: &Config,
    override_port: Option<u16>,
) -> Result<u16, RpcError> {
    allocate_service_port(config, override_port, None)
}

fn allocate_service_port(
    config: &Config,
    override_port: Option<u16>,
    pending_status_port: Option<u16>,
) -> Result<u16, RpcError> {
    let existing = config
        .proxy_service
        .iter()
        .map(|service| crate::http::effective_port_with_override(config, service, override_port))
        .collect::<std::collections::HashSet<_>>();
    let mut reserved = config
        .status_http
        .enabled
        .then_some(config.status_http.port)
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    reserved.extend(pending_status_port);
    if existing.is_empty()
        && !reserved.contains(&config.server.port)
        && !reserved.contains(&override_port.unwrap_or(config.server.port))
    {
        return Ok(config.server.port);
    }
    let mut port = existing
        .iter()
        .copied()
        .max()
        .unwrap_or(config.server.port.saturating_sub(1))
        .max(1023);
    loop {
        port = port.checked_add(1).ok_or_else(|| {
            RpcError::bad_params(
                "无法自动分配服务端口：已到达端口范围上限 65535；请显式指定 --port",
            )
        })?;
        let effective = if port == config.server.port {
            let candidate = ProxyServiceConfig {
                port,
                ..ProxyServiceConfig::default()
            };
            crate::http::effective_port_with_override(config, &candidate, override_port)
        } else {
            port
        };
        if !existing.contains(&effective)
            && !reserved.contains(&port)
            && !reserved.contains(&effective)
            && !config
                .proxy_service
                .iter()
                .any(|service| service.port == port)
        {
            return Ok(port);
        }
    }
}

async fn handle_service_delete(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    let params: ProxyServiceDeleteParams = parse_params(params)?;
    let selector = params.service.trim();
    if selector.is_empty() {
        return Err(RpcError::bad_params("service ID or name must not be empty"));
    }

    let _file_lock = crosslane_store::atomic::lock_file_exclusive(&state.paths.config_file)
        .await
        .map_err(|error| RpcError::internal(format!("lock config: {error}")))?;
    let _mutation = state.lock_config_mutation().await;
    let (raw, previous, _) = service_config_snapshot_locked(state).await?;
    let index = index_by_id_or_name(&previous.proxy_service, selector, |service| {
        (Some(service.id.as_str()), Some(service.name.as_str()))
    })
    .ok_or_else(|| RpcError::bad_params(format!("proxy service not found: {selector}")))?;

    let mut next = previous.clone();
    let removed = next.proxy_service.remove(index);
    let (deleted_api_key_ids, retained_api_key_ids) =
        remove_unshared_service_api_keys(&mut next, &removed);
    next.validate()
        .map_err(|error| RpcError::bad_params(error.to_string()))?;
    persist_service_config_locked(state, &raw, &next).await?;

    to_value(ProxyServiceDeleteResult {
        service_id: removed.id,
        service_name: removed.name,
        deleted_api_key_ids,
        retained_api_key_ids,
    })
}

fn render_service_config_update(raw: &str, next: &Config) -> Result<String, RpcError> {
    let before = raw
        .parse::<toml::Value>()
        .map_err(|error| RpcError::internal(format!("parse config: {error}")))?;
    let mut after = before.clone();
    let table = after
        .as_table_mut()
        .ok_or_else(|| RpcError::internal("config root must be a TOML table"))?;
    table.insert(
        "api_key".into(),
        toml::Value::try_from(&next.api_key)
            .map_err(|error| RpcError::internal(format!("serialize API keys: {error}")))?,
    );
    table.insert(
        "proxy_service".into(),
        toml::Value::try_from(&next.proxy_service)
            .map_err(|error| RpcError::internal(format!("serialize proxy services: {error}")))?,
    );
    crosslane_store::config_update::render_update_preserving_comments(raw, &before, &after)
        .map_err(|error| RpcError::internal(format!("update config: {error}")))
}

fn remove_unshared_service_api_keys(
    config: &mut Config,
    removed: &ProxyServiceConfig,
) -> (Vec<String>, Vec<String>) {
    let is_still_referenced = |key_id: &str| {
        config
            .proxy_service
            .iter()
            .any(|service| service.api_key_ids.iter().any(|id| id == key_id))
    };
    let retained = removed
        .api_key_ids
        .iter()
        .filter(|key_id| is_still_referenced(key_id))
        .cloned()
        .collect::<Vec<_>>();
    let deleted = removed
        .api_key_ids
        .iter()
        .filter(|key_id| !is_still_referenced(key_id))
        .cloned()
        .collect::<Vec<_>>();
    config.api_key.retain(|key| {
        key.id
            .as_ref()
            .is_none_or(|key_id| !deleted.contains(key_id))
    });
    (deleted, retained)
}

fn generate_api_key(format: ApiKeyFormat) -> String {
    let mut bytes = [0_u8; 24];
    rand::thread_rng().fill_bytes(&mut bytes);
    let random = bytes.iter().fold(String::new(), |mut output, byte| {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
        output
    });
    match format {
        ApiKeyFormat::Sk => format!("sk-{random}"),
        ApiKeyFormat::Token => format!("token_{random}"),
        ApiKeyFormat::Simple => random,
    }
}

fn api_key_id(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    digest[..8]
        .iter()
        .fold(String::from("ak_"), |mut output, byte| {
            use std::fmt::Write as _;
            let _ = write!(output, "{byte:02x}");
            output
        })
}

async fn handle_apikey_reset(state: &Arc<AppState>, params: serde_json::Value) -> Handled {
    let params: AccountRefParams = parse_params(params)?;
    match state.meter.reset_usage(&params.id).await {
        Ok(true) => to_value(serde_json::json!({"id":params.id,"reset":true})),
        Ok(false) => Err(RpcError::bad_params(format!(
            "API key not found: {}",
            params.id
        ))),
        Err(error) => Err(RpcError::internal(error.to_string())),
    }
}

async fn persist_pool_snapshot(state: &Arc<AppState>) -> Result<(), RpcError> {
    state
        .persist_runtime_accounts()
        .await
        .map_err(|error| RpcError::internal(error.to_string()))
}

#[cfg(test)]
mod tests;
