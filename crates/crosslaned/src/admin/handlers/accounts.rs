use std::cmp::Ordering;

use super::{
    account_credit_state, compare_display_text, new_account_id, new_machine_id, now_secs,
    parse_params, persist_pool_snapshot, stream, summarize, to_value, warn, Account,
    AccountAddSsoParams, AccountCreditState, AccountDetail, AccountImportParams,
    AccountImportResult, AccountListParams, AccountListResult, AccountPool, AccountRefParams,
    AccountServiceBinding, AccountServicesResult, AccountSetEnabledParams, AccountStore,
    AccountTagBatchParams, AccountTagBatchResult, AccountTagParams, AccountTagResult, AppState,
    Arc, Handled, RpcError, StreamExt,
};

pub(super) async fn effective_account_health(
    pool: &AccountPool,
    account: &Account,
    config: &crosslane_core::config::PoolConfig,
) -> String {
    if !account.enabled {
        return "disabled".into();
    }
    match account_credit_state(account, config) {
        AccountCreditState::Exhausted => return "exhausted".into(),
        AccountCreditState::Protected => return "low_credit".into(),
        AccountCreditState::Available => {}
    }
    pool.get(&account.id)
        .await
        .map(|runtime| format!("{:?}", runtime.health()).to_ascii_lowercase())
        .unwrap_or_else(|| "unavailable".into())
}

/// Compare account names case-insensitively, treating digit runs as numbers.
pub(super) fn compare_account_names(left: &str, right: &str) -> Ordering {
    fn take_number<'a>(remaining: &mut &'a [u8]) -> &'a [u8] {
        let length = remaining
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        let (digits, rest) = remaining.split_at(length);
        *remaining = rest;
        let zeros = digits.iter().take_while(|&&byte| byte == b'0').count();
        &digits[zeros..]
    }

    let (mut left_bytes, mut right_bytes) = (left.as_bytes(), right.as_bytes());
    while let (Some(&left_byte), Some(&right_byte)) = (left_bytes.first(), right_bytes.first()) {
        let order = if left_byte.is_ascii_digit() && right_byte.is_ascii_digit() {
            let left_number = take_number(&mut left_bytes);
            let right_number = take_number(&mut right_bytes);
            // Compare significant lengths first to avoid integer overflow.
            left_number
                .len()
                .cmp(&right_number.len())
                .then_with(|| left_number.cmp(right_number))
        } else {
            left_bytes = &left_bytes[1..];
            right_bytes = &right_bytes[1..];
            left_byte
                .to_ascii_lowercase()
                .cmp(&right_byte.to_ascii_lowercase())
        };
        if !order.is_eq() {
            return order;
        }
    }
    left_bytes
        .len()
        .cmp(&right_bytes.len())
        .then_with(|| left.cmp(right))
}

pub(super) fn compare_account_identity(
    left_email: &str,
    left_id: &str,
    right_email: &str,
    right_id: &str,
) -> Ordering {
    compare_account_names(left_email, right_email).then_with(|| left_id.cmp(right_id))
}

pub(super) async fn handle_account_list(
    state: &Arc<AppState>,
    params: serde_json::Value,
) -> Handled {
    let params: AccountListParams = if params.is_null() {
        AccountListParams::default()
    } else {
        parse_params(params)?
    };
    let source = state.with_accounts(|store| store.all().to_vec());
    let pool = state.pool();
    let pool_config = state.runtime_config_snapshot().pool;
    let mut accounts = Vec::new();
    for account in source
        .iter()
        .filter(|account| {
            params
                .tag
                .as_ref()
                .is_none_or(|tag| account.tags.iter().any(|account_tag| account_tag == tag))
        })
        .filter(|account| !params.enabled_only.unwrap_or(false) || account.enabled)
    {
        let mut summary = summarize(account, &pool_config);
        summary.health = Some(effective_account_health(&pool, account, &pool_config).await);
        if params
            .status
            .as_deref()
            .is_some_and(|status| summary.health.as_deref() != Some(status))
        {
            continue;
        }
        accounts.push(summary);
    }
    match params.sort.as_deref() {
        Some("credit") => accounts.sort_by(|left, right| {
            left.credit_current
                .unwrap_or(f64::INFINITY)
                .total_cmp(&right.credit_current.unwrap_or(f64::INFINITY))
                .then_with(|| {
                    compare_account_identity(&left.email, &left.id, &right.email, &right.id)
                })
        }),
        Some("email") | None => accounts.sort_by(|left, right| {
            compare_account_identity(&left.email, &left.id, &right.email, &right.id)
        }),
        Some("id") => accounts.sort_by(|left, right| left.id.cmp(&right.id)),
        Some(other) => {
            return Err(RpcError::bad_params(format!(
                "unsupported account sort field: {other}"
            )))
        }
    }
    to_value(AccountListResult { accounts })
}

pub(super) async fn handle_account_show(
    state: &Arc<AppState>,
    params: serde_json::Value,
) -> Handled {
    let params: AccountRefParams = parse_params(params)?;
    let account = state
        .with_accounts(|store| store.find(&params.id).cloned())
        .ok_or_else(|| RpcError::bad_params(format!("account not found: {}", params.id)))?;
    let pool = state.pool();
    let runtime = pool.get(&account.id).await;
    let pool_config = state.runtime_config_snapshot().pool;
    let mut summary = summarize(&account, &pool_config);
    summary.health = Some(effective_account_health(&pool, &account, &pool_config).await);
    let (supported_models, active_requests) = if let Some(runtime) = runtime {
        (runtime.supported_models().await, runtime.active())
    } else {
        (Vec::new(), 0)
    };
    let preferred_endpoint = state
        .kiro()
        .endpoint_cache()
        .preferred(&account.id, crosslane_kiro::EndpointPurpose::Generation)
        .map(|endpoint| format!("{endpoint:?}").to_ascii_lowercase());
    let recent_errors = state
        .stats
        .snapshot(Some(100))
        .recent_requests
        .iter()
        .rev()
        .filter(|request| request.account_id == account.id && request.status >= 400)
        .take(5)
        .map(|request| {
            request
                .error
                .clone()
                .unwrap_or_else(|| format!("HTTP {}", request.status))
        })
        .collect();
    to_value(AccountDetail {
        summary,
        machine_id: account.machine_id,
        region: account.credentials.region,
        auth_method: format!("{:?}", account.credentials.auth_method),
        created_at: account.created_at,
        usage_updated_at: account.usage.as_ref().map(|usage| usage.updated_at),
        usage: account.usage,
        subscription_detail: account.subscription,
        supported_models,
        preferred_endpoint,
        active_requests,
        max_concurrent_requests: state.config.current().pool.max_concurrent_per_account,
        recent_errors,
    })
}

pub(super) async fn handle_account_services(
    state: &Arc<AppState>,
    params: serde_json::Value,
) -> Handled {
    let account: crosslane_ipc::protocol::ProviderAccountSummary =
        serde_json::from_value(super::providers::cached_account_show(state, params).await?)
            .map_err(|error| RpcError::internal(error.to_string()))?;
    let config = state.config.current();
    let runtime = state
        .proxy_services
        .views(&config)
        .await
        .into_iter()
        .map(|service| (service.id.clone(), service))
        .collect::<std::collections::HashMap<_, _>>();
    let mut services = config
        .proxy_service
        .iter()
        .filter(|service| {
            service.includes_provider_account(&account.provider_id, &account.id, &account.tags)
        })
        .map(|service| {
            let mut binding_sources = Vec::new();
            if service.uses_global_account_pool() {
                // A tagged account reaches an untagged service only manually.
                if account.tags.is_empty() {
                    binding_sources.push("global".to_owned());
                }
            } else {
                binding_sources.extend(
                    service
                        .selected_account_tags()
                        .iter()
                        .filter(|tag| account.tags.contains(tag))
                        .map(|tag| format!("tag:{tag}")),
                );
            }
            if service.account_ids.iter().any(|account_id| {
                account_id == &format!("{}/{}", account.provider_id, account.id)
                    || (account.provider_id == "kiro" && account_id == &account.id)
            }) {
                binding_sources.push("manual".to_owned());
            }
            let running = runtime.get(&service.id).is_some_and(|view| view.running);
            AccountServiceBinding {
                service_id: service.id.clone(),
                service_name: service.name.clone(),
                host: service.host.clone(),
                port: service.port,
                enabled: service.enabled,
                running,
                binding_sources,
            }
        })
        .collect::<Vec<_>>();
    services.sort_by(|left, right| {
        compare_display_text(&left.service_name, &right.service_name)
            .then_with(|| left.service_id.cmp(&right.service_id))
    });
    to_value(AccountServicesResult {
        account_id: if account.provider_id == "kiro" {
            account.id
        } else {
            format!("{}/{}", account.provider_id, account.id)
        },
        account_email: account.email.unwrap_or(account.display_name),
        services,
    })
}

pub(super) async fn commit_account_change<F, T>(
    state: &Arc<AppState>,
    mutate: F,
) -> Result<T, RpcError>
where
    F: FnOnce(&mut AccountStore) -> Result<T, RpcError>,
{
    AccountWrite::prepare(state).await?.commit(mutate).await
}

/// Locking and loading are read-only. Login callers can still stop here.
/// Once commit starts, validation may repair the on-disk store, so it must
/// run to completion even if the client goes away.
pub(super) struct AccountWrite<'a> {
    state: &'a Arc<AppState>,
    next: AccountStore,
    transaction: crate::state::AccountStorageGuard<'a>,
    _config_mutation: tokio::sync::MutexGuard<'a, ()>,
}

impl<'a> AccountWrite<'a> {
    pub(super) async fn prepare(state: &'a Arc<AppState>) -> Result<Self, RpcError> {
        let _config_mutation = state.lock_config_mutation().await;
        let transaction = state
            .lock_account_storage()
            .await
            .map_err(|error| RpcError::internal(error.to_string()))?;
        let mut next = AccountStore::load(&state.paths.accounts_file)
            .await
            .map_err(|error| RpcError::internal(error.to_string()))?;
        state.configure_account_store(&mut next);
        Ok(Self {
            state,
            next,
            transaction,
            _config_mutation,
        })
    }

    pub(super) async fn for_login(
        state: &'a Arc<AppState>,
        cancelled: impl std::future::Future,
    ) -> Result<Self, RpcError> {
        tokio::select! {
            biased;
            _ = cancelled => Err(RpcError::login_cancelled()),
            result = Self::prepare(state) => result,
        }
    }

    async fn commit<T>(
        self,
        mutate: impl FnOnce(&mut AccountStore) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let Self {
            state,
            mut next,
            transaction,
            _config_mutation,
        } = self;
        let previous = next.clone();
        let result = mutate(&mut next)?;
        state
            .validate_or_restore_account_store(&next)
            .await
            .map_err(RpcError::bad_params)?;
        save_account_store(state, &mut next, previous).await?;
        state.install_account_store(next).await;
        drop(transaction);
        state.request_model_refresh();
        crate::alerts::sync_quota_incidents(state).await;
        Ok(result)
    }
}

/// Callers hold the configuration and account-storage transaction locks.
pub(super) async fn save_account_store(
    state: &Arc<AppState>,
    next: &mut AccountStore,
    mut previous: AccountStore,
) -> Result<(), RpcError> {
    let Err(error) = next.save().await else {
        return Ok(());
    };
    // A base-file replacement may have committed before old delta cleanup
    // failed. Report that committed generation truthfully instead of making
    // a successful import appear to have failed.
    if let Ok(mut actual) = AccountStore::load(&state.paths.accounts_file).await {
        if same_account_generation(&actual, next)? {
            state.configure_account_store(&mut actual);
            *next = actual;
            warn!(
                event = "account.persistence_committed_after_error",
                error = %error,
                "account generation verified after a save error"
            );
            return Ok(());
        }
    }
    // A multi-row incremental write can fail after writing some deltas. Replace
    // the complete previous generation and verify that no partial write remains.
    previous.set_incremental_write(false);
    let rollback = previous.save().await;
    let restored = match AccountStore::load(&state.paths.accounts_file).await {
        Ok(actual) => same_account_generation(&actual, &previous)?,
        Err(_) => false,
    };
    if !restored {
        let detail = rollback
            .err()
            .map(|error| error.to_string())
            .unwrap_or_else(|| "account file differs".into());
        return Err(RpcError::internal(format!(
            "save accounts: {error}; restoring the previous account generation could not be verified: {detail}"
        )));
    }
    Err(RpcError::internal(format!(
        "save accounts: {error}; previous account generation restored"
    )))
}

fn same_account_generation(left: &AccountStore, right: &AccountStore) -> Result<bool, RpcError> {
    let encode = |store: &AccountStore| {
        // Delta replay can reorder accounts without changing their contents.
        let mut accounts = store.all().iter().collect::<Vec<_>>();
        accounts.sort_unstable_by(|left, right| left.id.cmp(&right.id));
        serde_json::to_value(accounts)
            .map_err(|_| RpcError::internal("could not compare account generations"))
    };
    Ok(encode(left)? == encode(right)?)
}

pub(super) async fn handle_account_import(
    state: &Arc<AppState>,
    params: serde_json::Value,
) -> Handled {
    let params: AccountImportParams = parse_params(params)?;
    let requested_tags = normalize_new_account_tags(params.tags)?;
    let result = commit_account_change(state, move |store| {
        let mut imported = 0usize;
        let mut skipped = Vec::new();
        for mut account in params.accounts {
            validate_account_input(&account)?;
            for tag in &requested_tags {
                if !account.tags.contains(tag) {
                    account.tags.push(tag.clone());
                }
            }
            account.tags.sort();
            let id = account.id.clone();
            match store.insert(account) {
                Ok(()) => imported += 1,
                Err(_) => skipped.push(id),
            }
        }
        Ok(AccountImportResult { imported, skipped })
    })
    .await?;
    to_value(result)
}

fn normalize_new_account_tags(tags: Vec<String>) -> Result<Vec<String>, RpcError> {
    let mut normalized = Vec::new();
    for tag in tags {
        let tag = tag.trim();
        if tag.is_empty() {
            return Err(RpcError::bad_params("account tag must not be empty"));
        }
        if !normalized.iter().any(|existing| existing == tag) {
            normalized.push(tag.to_owned());
        }
    }
    normalized.sort();
    Ok(normalized)
}

pub(super) fn validate_account_input(account: &Account) -> Result<(), RpcError> {
    let valid_id = account.id.len() == 12
        && account.id.starts_with("acc_")
        && account.id[4..]
            .chars()
            .all(|character| character.is_ascii_hexdigit());
    if !valid_id {
        return Err(RpcError::bad_params(format!(
            "invalid account id: {}",
            account.id
        )));
    }
    if !account.email.contains('@') || account.email.trim().len() < 3 {
        return Err(RpcError::bad_params("invalid account email"));
    }
    if account.machine_id.len() != 64
        || !account
            .machine_id
            .chars()
            .all(|character| character.is_ascii_hexdigit())
    {
        return Err(RpcError::bad_params(
            "machine_id must be 64 hexadecimal characters",
        ));
    }
    if account.credentials.access_token.trim().is_empty() {
        return Err(RpcError::bad_params("access_token must not be empty"));
    }
    if account.credentials.region.trim().is_empty() {
        return Err(RpcError::bad_params("credentials.region must not be empty"));
    }
    crosslane_kiro::endpoint::account_api_region(account)
        .map_err(|_| RpcError::bad_params("credentials/profile ARN has an invalid region"))?;
    if account.credentials.auth_method == crosslane_core::account::AuthMethod::ApiKey {
        let key = &account.credentials.access_token;
        if !key.starts_with("ksk_") || key.len() <= 4 || key.chars().any(char::is_whitespace) {
            return Err(RpcError::bad_params(
                "Kiro API key must be a non-empty ksk_... credential",
            ));
        }
        if account.profile_arn.is_some()
            || account.credentials.refresh_token.is_some()
            || account.credentials.client_id.is_some()
            || account.credentials.client_secret.is_some()
        {
            return Err(RpcError::bad_params(
                "API key accounts do not use OAuth refresh credentials or profileArn",
            ));
        }
    }
    if account
        .profile_arn
        .as_deref()
        .is_some_and(|arn| !arn.starts_with("arn:"))
    {
        return Err(RpcError::bad_params("profileArn must be an ARN"));
    }
    let mut tags = std::collections::HashSet::new();
    for tag in &account.tags {
        if tag.trim().is_empty() || tag.as_str() != tag.trim() {
            return Err(RpcError::bad_params(
                "account tags must be non-empty and must not have surrounding whitespace",
            ));
        }
        if !tags.insert(tag) {
            return Err(RpcError::bad_params(
                "account tags must not contain duplicates",
            ));
        }
    }
    Ok(())
}

pub(super) async fn handle_account_add_sso(
    state: &Arc<AppState>,
    params: serde_json::Value,
    disconnected: impl std::future::Future,
) -> Handled {
    let params: AccountAddSsoParams = parse_params(params)?;
    let email = params.email.trim().to_ascii_lowercase();
    let _reservation = state.providers.kiro_logins.reserve(&email)?;
    if state.with_accounts(|store| store.find(&email).is_some()) {
        return Err(RpcError::bad_params(format!(
            "account already exists: {email}"
        )));
    }
    let cancelled = async {
        tokio::select! {
            _ = disconnected => {},
            _ = state.shutdown.cancelled() => {},
        }
    };
    tokio::pin!(cancelled);
    let (account, limits) = crate::sso::with_cleanup(async {
        tokio::select! {
            biased;
            _ = &mut cancelled => Err(RpcError::login_cancelled()),
            result = authenticate_sso(state, email, params) => result,
        }
    })
    .await?;
    let write = AccountWrite::for_login(state, cancelled).await?;
    to_value(save_sso_account(write, account, limits).await?)
}

async fn authenticate_sso(
    state: &Arc<AppState>,
    email: String,
    params: AccountAddSsoParams,
) -> Result<(Account, crosslane_kiro::UsageLimits), RpcError> {
    let tags = normalize_new_account_tags(params.tags)?;
    let credentials = crate::sso::login(crate::sso::SsoLoginRequest {
        email: email.clone(),
        password: params.password,
        start_url: params.start_url,
        region: params.region,
        headful: params.headful,
        login_timeout_secs: state.config.current().sso.login_timeout_secs,
    })
    .await
    .map_err(|error| RpcError::internal(error.to_string()))?;
    let mut account = new_sso_account(email.clone(), credentials, tags);
    match state.kiro().resolve_profile_arn(&account).await {
        Ok(profile_arn) => account.profile_arn = Some(profile_arn),
        Err(error) => {
            let safe_error = crosslane_translate::sanitize_error_message(&error.to_string());
            warn!(
                requested_email = %email,
                validation_step = "profile discovery",
                upstream_endpoint = %error.endpoint,
                upstream_status = ?error.status,
                error = %safe_error,
                "Kiro profile discovery failed; continuing with token validation without a profile ARN"
            );
        }
    }
    let limits = state
        .kiro()
        .get_usage_limits(&account)
        .await
        .map_err(|error| sso_account_validation_error(&email, "usage limits", &error))?;
    let upstream_user_id = authenticated_sso_user_id(&limits)?;
    if let Some(actual_identity) = limits
        .user_info
        .as_ref()
        .map(|identity| identity.email.trim())
        .filter(|identity| !identity.is_empty())
        .filter(|identity| !sso_identities_match(&email, identity))
    {
        warn!(
            requested_email = %email,
            kiro_identity = %actual_identity,
            "Kiro identity name differs from the requested email; using the stable user ID"
        );
    }
    account.upstream_user_id = Some(upstream_user_id);
    Ok((account, limits))
}

pub(super) fn new_sso_account(
    email: String,
    credentials: crosslane_core::account::Credentials,
    tags: Vec<String>,
) -> Account {
    Account {
        id: new_account_id(),
        email,
        label: None,
        enabled: true,
        machine_id: new_machine_id(),
        profile_arn: None,
        upstream_user_id: None,
        credentials,
        usage: None,
        subscription: None,
        tags,
        created_at: now_secs(),
        credit_exhausted: false,
    }
}

pub(super) async fn save_sso_account(
    write: AccountWrite<'_>,
    mut account: Account,
    limits: crosslane_kiro::UsageLimits,
) -> Result<crosslane_ipc::protocol::AccountSummary, RpcError> {
    let state = write.state;
    if let Some(usage) = limits.normalized_usage(now_secs()) {
        account.credit_exhausted =
            crosslane_pool::usage_credit_exhausted(&usage, &state.runtime_config_snapshot().pool);
        account.usage = Some(usage);
    }
    account.subscription = limits.normalized_subscription();
    let summary = summarize(&account, &state.runtime_config_snapshot().pool);
    write
        .commit(move |store| {
            // Check under the same lock as the user ID and email uniqueness checks.
            // A new SSO login must never attach another account's grant, including
            // legacy accounts whose upstream user ID has not been recorded yet.
            let credentials = &account.credentials;
            if store.all().iter().any(|existing| {
                existing.credentials.access_token == credentials.access_token
                    || (credentials.refresh_token.is_some()
                        && existing.credentials.refresh_token == credentials.refresh_token)
            }) {
                return Err(RpcError::bad_params(
                    "Kiro 登录令牌已被其他账号使用，未保存账号",
                ));
            }
            store
                .insert(account)
                .map_err(|error| RpcError::bad_params(error.to_string()))
        })
        .await?;
    Ok(summary)
}

pub(super) fn sso_account_validation_error(
    email: &str,
    step: &'static str,
    error: &crosslane_kiro::KiroError,
) -> RpcError {
    let safe_error = crosslane_translate::sanitize_error_message(&error.to_string());
    warn!(
        requested_email = %email,
        validation_step = step,
        upstream_endpoint = %error.endpoint,
        upstream_status = ?error.status,
        error = %safe_error,
        "SSO login succeeded but Kiro account validation failed"
    );
    RpcError::internal(format!(
        "SSO login succeeded, but Kiro account validation failed during {step}; account was not saved: {safe_error}"
    ))
}

pub(super) fn authenticated_sso_user_id(
    limits: &crosslane_kiro::UsageLimits,
) -> Result<String, RpcError> {
    limits
        .user_info
        .as_ref()
        .map(|identity| identity.user_id.trim())
        .filter(|user_id| !user_id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            RpcError::internal(
                "Kiro account validation did not return a stable user ID; account was not saved",
            )
        })
}

pub(super) fn sso_identities_match(expected_email: &str, actual_identity: &str) -> bool {
    let expected_email = expected_email.trim();
    let actual_identity = actual_identity.trim();
    if expected_email.is_empty() || actual_identity.is_empty() {
        return false;
    }
    let expected = canonical_sso_identity(expected_email);
    !expected.is_empty()
        && actual_identity
            .split_whitespace()
            .any(|candidate| expected == canonical_sso_identity(candidate))
}

pub(super) fn canonical_sso_identity(value: &str) -> String {
    value
        .trim()
        .split('@')
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|character| *character != '.')
        .flat_map(char::to_lowercase)
        .collect()
}

pub(super) async fn handle_account_remove(
    state: &Arc<AppState>,
    params: serde_json::Value,
) -> Handled {
    let params: crosslane_ipc::protocol::AccountRemoveParams = parse_params(params)?;
    if params.force {
        return super::removal::force_remove(state, "kiro", &params.id).await;
    }
    let id = params.id;
    let removed = commit_account_change(state, |store| {
        let account = store
            .find(&id)
            .cloned()
            .ok_or_else(|| RpcError::bad_params(format!("account not found: {id}")))?;
        ensure_account_unbound(state, &account)?;
        store
            .remove(&id)
            .map(|account| account.id)
            .ok_or_else(|| RpcError::bad_params(format!("account not found: {id}")))
    })
    .await?;
    account_removed(state, &removed);
    to_value(serde_json::json!({"removed": removed}))
}

pub(super) fn account_removed(state: &Arc<AppState>, removed: &str) {
    state.model_alerts.forget("kiro", removed);
    state.kiro().endpoint_cache().clear_account(removed);
    state.notifier().resolve_incident(
        crosslane_notify::WebhookEventKind::AccountQuotaExhausted,
        Some(removed),
    );
    state.notifier().resolve_incident(
        crosslane_notify::WebhookEventKind::AccountCreditProtected,
        Some(removed),
    );
    crate::alerts::resolve_token_refresh_failure(state, removed);
}

pub(super) async fn handle_account_set_enabled(
    state: &Arc<AppState>,
    params: serde_json::Value,
) -> Handled {
    let params: AccountSetEnabledParams = parse_params(params)?;
    let id = params.id;
    let enabled = params.enabled;
    commit_account_change(state, |store| {
        if store.update(&id, |account| account.enabled = enabled) {
            Ok(())
        } else {
            Err(RpcError::bad_params(format!("account not found: {id}")))
        }
    })
    .await?;
    if !enabled {
        crate::alerts::resolve_token_refresh_failure(state, &id);
    }
    to_value(serde_json::json!({"id": id, "enabled": enabled}))
}

pub(super) async fn handle_account_tag(
    state: &Arc<AppState>,
    params: serde_json::Value,
) -> Handled {
    if params.get("id").is_some() && params.get("ids").is_some() {
        return Err(RpcError::bad_params(
            "specify either id or ids, but not both",
        ));
    }
    let (ids, add, remove, single_id) = if params.get("ids").is_some() {
        let batch: AccountTagBatchParams = parse_params(params)?;
        if batch.ids.is_empty() {
            return Err(RpcError::bad_params("ids must not be empty"));
        }
        (batch.ids, batch.add, batch.remove, None)
    } else {
        let single: AccountTagParams = parse_params(params)?;
        if single.id.trim().is_empty() {
            return Err(RpcError::bad_params("id must not be empty"));
        }
        let id = single.id;
        (vec![id.clone()], single.add, single.remove, Some(id))
    };
    let normalize_tags = |values: Vec<String>| -> Result<Vec<String>, RpcError> {
        values
            .into_iter()
            .map(|tag| {
                let tag = tag.trim().to_owned();
                if tag.is_empty() {
                    Err(RpcError::bad_params("account tag must not be empty"))
                } else {
                    Ok(tag)
                }
            })
            .collect()
    };
    let add = normalize_tags(add)?;
    let remove = normalize_tags(remove)?;
    let results = commit_account_change(state, |store| {
        let mut seen = std::collections::HashSet::new();
        let mut changes = Vec::with_capacity(ids.len());
        // Validate the whole batch before changing the store, so a missing or
        // duplicated account cannot leave earlier accounts partially tagged.
        for id in &ids {
            let account = store
                .find(id)
                .cloned()
                .ok_or_else(|| RpcError::bad_params(format!("account not found: {id}")))?;
            if !seen.insert(account.id.clone()) {
                return Err(RpcError::bad_params(format!(
                    "account specified more than once: {}",
                    account.id
                )));
            }
            let mut next_tags = account.tags.clone();
            for tag in &add {
                if !next_tags.contains(tag) {
                    next_tags.push(tag.clone());
                }
            }
            next_tags.retain(|tag| !remove.contains(tag));
            next_tags.sort();
            next_tags.dedup();
            let mut current_tags = account.tags.clone();
            current_tags.sort();
            current_tags.dedup();
            let changed = next_tags != current_tags;
            changes.push((account.id, next_tags, changed));
        }
        let mut results = Vec::with_capacity(changes.len());
        for (id, tags, changed) in changes {
            if changed {
                let replacement = tags.clone();
                let _updated = store.update(&id, move |account| account.tags = replacement);
            }
            results.push(AccountTagResult { id, tags });
        }
        Ok(results)
    })
    .await?;
    if let Some(id) = single_id {
        let mut result = results.into_iter().next().expect("single account result");
        // Keep the legacy single-account response's id equal to the selector.
        result.id = id;
        to_value(result)
    } else {
        to_value(AccountTagBatchResult { accounts: results })
    }
}

pub(super) fn ensure_account_unbound(state: &AppState, account: &Account) -> Result<(), RpcError> {
    let bindings = state.account_service_bindings(account);
    if bindings.is_empty() {
        return Ok(());
    }
    Err(RpcError::bad_params(format!(
        "account {} is bound to proxy service(s) {}; unbind it before removing it",
        account.id,
        bindings
            .iter()
            .map(|(id, name)| format!("{name} ({id})"))
            .collect::<Vec<_>>()
            .join(", ")
    )))
}

pub(super) async fn handle_regenerate_machine_id(
    state: &Arc<AppState>,
    params: serde_json::Value,
) -> Handled {
    let params: AccountRefParams = parse_params(params)?;
    let id = params.id;
    let machine_id = new_machine_id();
    commit_account_change(state, |store| {
        if store.update(&id, |account| account.machine_id = machine_id.clone()) {
            Ok(())
        } else {
            Err(RpcError::bad_params(format!("account not found: {id}")))
        }
    })
    .await?;
    to_value(serde_json::json!({"id": id, "machine_id": machine_id}))
}

pub(super) async fn handle_account_refresh(
    state: &Arc<AppState>,
    params: serde_json::Value,
) -> Handled {
    #[derive(serde::Deserialize)]
    struct Params {
        id: Option<String>,
        #[serde(default)]
        all: bool,
    }
    let params: Params = parse_params(params)?;
    let pool = state.pool();
    let ids = if params.all {
        pool.snapshot()
            .await
            .into_iter()
            .filter(|account| account.enabled)
            .map(|account| account.id)
            .collect::<Vec<_>>()
    } else {
        vec![params
            .id
            .ok_or_else(|| RpcError::bad_params("id is required unless all=true"))?]
    };
    let width = state.config.current().tasks.account_refresh_concurrency;
    let targets = state
        .refresh_targets(&pool, ids.iter().map(String::as_str))
        .await;
    let targets = &targets;
    let refreshed = stream::iter(ids)
        .map(|id| async move {
            super::providers::refresh::kiro(state, &id, targets.get(&id), false).await
        })
        .buffered(width)
        .collect::<Vec<_>>()
        .await;
    super::providers::refresh::finish_kiro(state).await?;
    to_value(refreshed)
}

pub(super) async fn handle_account_probe(
    state: &Arc<AppState>,
    params: serde_json::Value,
) -> Handled {
    #[derive(serde::Deserialize)]
    struct Params {
        id: Option<String>,
        #[serde(default)]
        all: bool,
        #[serde(default = "default_probe_timeout")]
        timeout_secs: u64,
        #[serde(default = "default_probe_concurrency")]
        concurrency: usize,
    }
    fn default_probe_timeout() -> u64 {
        45
    }
    fn default_probe_concurrency() -> usize {
        1
    }
    let params: Params = parse_params(params)?;
    if params.timeout_secs == 0 || params.timeout_secs > 300 {
        return Err(RpcError::bad_params(
            "timeout_secs must be between 1 and 300",
        ));
    }
    if !(1..=8).contains(&params.concurrency) {
        return Err(RpcError::bad_params("concurrency must be between 1 and 8"));
    }
    let pool = state.pool();
    let accounts = if params.all {
        pool.snapshot()
            .await
            .into_iter()
            .filter(|account| account.enabled)
            .collect::<Vec<_>>()
    } else {
        let id = params
            .id
            .as_deref()
            .ok_or_else(|| RpcError::bad_params("id is required unless all=true"))?;
        vec![pool
            .get(id)
            .await
            .ok_or_else(|| RpcError::bad_params(format!("account not found: {id}")))?
            .account
            .read()
            .await
            .clone()]
    };
    let output = stream::iter(
        accounts
            .into_iter()
            .map(|account| probe_account(state, &pool, account, params.timeout_secs)),
    )
    .buffer_unordered(params.concurrency)
    .collect::<Vec<_>>()
    .await;
    if params.all {
        to_value(output)
    } else {
        output
            .into_iter()
            .next()
            .ok_or_else(|| RpcError::bad_params("no enabled account"))
    }
}

pub(super) async fn probe_account(
    state: &Arc<AppState>,
    pool: &crosslane_pool::AccountPool,
    account: Account,
    timeout_secs: u64,
) -> serde_json::Value {
    let account_id = account.id.clone();
    match tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs),
        probe_account_inner(state, pool, account),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => serde_json::json!({
            "account_id":account_id,
            "ok":false,
            "error":format!("probe timed out after {timeout_secs}s")
        }),
    }
}

pub(super) async fn probe_account_inner(
    state: &Arc<AppState>,
    pool: &crosslane_pool::AccountPool,
    account: Account,
) -> serde_json::Value {
    let models = state.discover_account_models(pool, &account).await;
    let models = match models {
        Ok(models) => models,
        Err(error) => {
            return serde_json::json!({
                "account_id":account.id,"ok":false,
                "error":crosslane_translate::sanitize_error_message(&error.to_string())
            })
        }
    };
    if models.is_empty() {
        return serde_json::json!({"account_id":account.id,"ok":false,"skipped":true,"error":"no available probe models"});
    }
    let candidates: Vec<_> = models.iter().map(|model| model.model_id.clone()).collect();
    let Some(model) = candidates
        .into_iter()
        .find(|model| !state.config.current().models.is_disabled(model))
    else {
        return serde_json::json!({"account_id":account.id,"ok":false,"skipped":true,"error":"all probe models are globally disabled"});
    };
    let request = crosslane_translate::OpenAiRequest {
        model: model.clone(),
        messages: vec![crosslane_translate::OpenAiMessage {
            role: "user".into(),
            content: Some(serde_json::Value::String(
                "Hi, reply with \"pong\" only.".into(),
            )),
            tool_calls: vec![],
            tool_call_id: None,
            reasoning_content: None,
            refusal: None,
            name: None,
            cache_control: None,
        }],
        temperature: Some(0.0),
        top_p: None,
        max_tokens: Some(16),
        max_completion_tokens: None,
        stop: None,
        n: None,
        legacy_functions: false,
        stream: false,
        stream_options: None,
        tools: vec![],
        tool_choice: None,
        parallel_tool_calls: true,
        thinking: None,
        reasoning_effort: None,
        conversation_id: None,
        prompt_cache_key: None,
        prompt_cache_options: None,
        prompt_cache_retention: None,
        metadata: None,
        response_format: None,
    };
    let mut options = crosslane_translate::TranslationOptions::new(model, "CLI");
    options.enable_request_redaction = state.config.current().features.enable_request_redaction;
    let payload = crosslane_translate::openai_to_kiro(&request, &options);
    // Even a legacy probe can wait for a connection across hot activation.
    // Use the same last pre-send policy check as a business request.
    let lease = match pool.try_probe(&request.model, &account.id).await {
        Ok(lease) => lease,
        Err(error) => {
            return serde_json::json!({"account_id":account.id,"ok":false,"skipped":true,"error":error.to_string()})
        }
    };
    let mut feedback = crate::transport::RoundFeedback::default();
    let probe = async {
        let response = state.generate_leased(&lease, &account, &payload).await?;
        let (endpoint, response, _upstream_permit) = response.into_parts();
        let events = state
            .kiro()
            .collect_events_until(response, |event| {
                feedback.observe_event(event);
                feedback.failed_terminal()
            })
            .await?;
        Ok::<_, crosslane_kiro::KiroError>((endpoint, events))
    }
    .await;
    let result = match probe {
        Ok((endpoint, events)) => {
            let has_text = events.iter().any(|event| {
                matches!(event, crosslane_kiro::KiroEvent::AssistantResponse { content }
                    if !content.trim().is_empty())
            });
            let outcome = feedback.conclusion(has_text);
            let ok = outcome == crosslane_pool::LeaseOutcome::Success;
            lease.finish(outcome);
            if ok && account.enabled && lease.current_grant().await && lease.model_healthy() {
                state
                    .model_alerts
                    .success("kiro", &account.id, &request.model);
            }
            serde_json::json!({"ok":ok, "endpoint":endpoint.name})
        }
        Err(error) => {
            feedback.error(&lease, &error);
            if account.enabled
                && error.endpoint != "model-policy"
                && crate::alerts::model_unavailable(&error.message)
                && lease.current_grant().await
            {
                state
                    .model_alerts
                    .unavailable("kiro", &account.id, &request.model);
            }
            serde_json::json!({"ok":false,"error":crosslane_translate::sanitize_error_message(&error.to_string())})
        }
    };
    if account.enabled {
        feedback
            .notify_if_unavailable(state, &lease, &request.model)
            .await;
    }
    if feedback.quota_exhausted() {
        if let Err(error) = state.record_generation_quota(&lease).await {
            tracing::error!(account_id = %account.id, %error, "failed to persist probe quota exhaustion");
        }
    }
    let ok = result["ok"].clone();
    serde_json::json!({"account_id":account.id,"models":models,"probe":result,"ok":ok})
}

pub(super) async fn handle_account_reset_health(
    state: &Arc<AppState>,
    params: serde_json::Value,
) -> Handled {
    #[derive(serde::Deserialize)]
    struct Params {
        id: Option<String>,
        #[serde(default)]
        all: bool,
    }
    let params: Params = parse_params(params)?;
    let pool = state.pool();
    let ids = if params.all {
        pool.snapshot()
            .await
            .into_iter()
            .map(|account| account.id)
            .collect::<Vec<_>>()
    } else {
        vec![params
            .id
            .ok_or_else(|| RpcError::bad_params("id is required unless all=true"))?]
    };
    let mut reset = Vec::new();
    for id in ids {
        if pool.reset_health(&id).await {
            reset.push(id);
        }
    }
    if reset.is_empty() && !params.all {
        return Err(RpcError::bad_params("account not found"));
    }
    persist_pool_snapshot(state).await?;
    to_value(serde_json::json!({"reset":reset}))
}
