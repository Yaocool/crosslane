use super::{
    attempt_diagnostics, build_model_path, check_context_limit, dispatch_error,
    find_model_fallback, now_secs, push_model_path, resolve_static_model, retry_attempt_count,
    sanitize_error_message, set_payload_model, upstream_attempt_log, AppState, Arc, ExecuteError,
    HashSet, KiroError, PoolError, PreparedUpstream, Rng, UpstreamAttemptLog, UpstreamExecution,
};
#[cfg(feature = "crs")]
use crate::http::crs::{
    reacquire_summary_account, summary_recovery_permitted, ClientSummaryRecovery,
};
use crosslane_translate::error::log_model;
use crosslane_translate::model::{map_model_for_provider, ModelMappingContext};

fn configured_cross_provider_target<'a>(
    config: &crosslane_core::config::Config,
    source_provider: &str,
    mapped_model: &'a str,
) -> Option<(&'a str, &'a str)> {
    let (target_provider, target_model) = mapped_model.split_once('/')?;
    (target_provider != source_provider
        && config
            .effective_providers()
            .iter()
            .any(|provider| provider.id == target_provider))
    .then_some((target_provider, target_model))
}

enum DispatchOutcome {
    Prepared(Box<PreparedUpstream>),
    Generated(Box<UpstreamExecution>),
}

fn log_thinking_decision(
    trace_id: &str,
    model: &str,
    decision: &crosslane_translate::model::ThinkingDecision,
) {
    tracing::debug!(
        event = "proxy.adaptive_thinking.decided",
        trace_id,
        model = %log_model(model),
        enabled = decision.enabled,
        reason = ?decision.reason,
        effort = decision.effort.as_deref(),
        "adaptive thinking decision"
    );
}

#[cfg(feature = "crs")]
struct FrozenSummaryAttempt {
    account: crosslane_core::account::Account,
    payload: crosslane_translate::KiroPayload,
    client: crosslane_kiro::KiroClient,
    upstream_config: Option<serde_json::Value>,
    mapped_model: String,
    model_path: Vec<String>,
    model_mapping_rule: Option<String>,
}

#[cfg(feature = "crs")]
async fn generate_with_summary_budget(
    state: &AppState,
    account: &crosslane_core::account::Account,
    payload: &crosslane_translate::KiroPayload,
    route: (&str, &[String], Option<&str>),
    recovery: &mut Option<&mut ClientSummaryRecovery>,
    frozen: &mut Option<FrozenSummaryAttempt>,
) -> Result<crosslane_kiro::KiroResponse, KiroError> {
    if let Some(budget) = recovery.as_deref_mut() {
        let upstream_before = serde_json::to_value(state.runtime_config_snapshot().upstream).ok();
        let client = state.kiro();
        let upstream_after = serde_json::to_value(state.runtime_config_snapshot().upstream).ok();
        *frozen = Some(FrozenSummaryAttempt {
            account: account.clone(),
            payload: state.prepare_generation_payload(payload),
            client,
            upstream_config: if upstream_before == upstream_after {
                upstream_after
            } else {
                None
            },
            mapped_model: route.0.to_owned(),
            model_path: route.1.to_vec(),
            model_mapping_rule: route.2.map(str::to_owned),
        });
        budget.record_generation();
        let prepared = frozen.as_ref().expect("prepared summary");
        state
            .generate_prepared_with_client(&prepared.client, account, &prepared.payload)
            .await
    } else {
        state.generate(account, payload).await
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::http::handlers) async fn prepare_upstream(
    state: &Arc<AppState>,
    account_ids: &HashSet<String>,
    trace_id: &str,
    model: &str,
    requested_model: &str,
    key_id: Option<&str>,
    allowed_models: &[String],
    service_id: Option<&str>,
    default_model: &str,
    locked_mapping_rule: Option<&str>,
    payload: &crosslane_translate::KiroPayload,
) -> Result<PreparedUpstream, ExecuteError> {
    match dispatch_upstream(
        state,
        account_ids,
        trace_id,
        model,
        requested_model,
        key_id,
        allowed_models,
        service_id,
        default_model,
        locked_mapping_rule,
        0.0,
        0,
        false,
        payload,
        None,
        true,
        true,
        #[cfg(feature = "crs")]
        None,
    )
    .await?
    {
        DispatchOutcome::Prepared(prepared) => Ok(*prepared),
        DispatchOutcome::Generated(_) => unreachable!("preflight must not generate"),
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::http::handlers) async fn execute_upstream(
    state: &Arc<AppState>,
    account_ids: &HashSet<String>,
    trace_id: &str,
    model: &str,
    requested_model: &str,
    key_id: Option<&str>,
    allowed_models: &[String],
    service_id: Option<&str>,
    default_model: &str,
    locked_mapping_rule: Option<&str>,
    estimate: f64,
    input_tokens: u64,
    compact: bool,
    payload: &crosslane_translate::KiroPayload,
    prepared: Option<PreparedUpstream>,
    allow_model_fallback: bool,
    #[cfg(feature = "crs")] summary_recovery: Option<&mut ClientSummaryRecovery>,
) -> Result<UpstreamExecution, ExecuteError> {
    match dispatch_upstream(
        state,
        account_ids,
        trace_id,
        model,
        requested_model,
        key_id,
        allowed_models,
        service_id,
        default_model,
        locked_mapping_rule,
        estimate,
        input_tokens,
        compact,
        payload,
        prepared,
        false,
        allow_model_fallback,
        #[cfg(feature = "crs")]
        summary_recovery,
    )
    .await?
    {
        DispatchOutcome::Generated(execution) => Ok(*execution),
        DispatchOutcome::Prepared(_) => unreachable!("generation must not stop at preflight"),
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_upstream(
    state: &Arc<AppState>,
    account_ids: &HashSet<String>,
    trace_id: &str,
    model: &str,
    requested_model: &str,
    key_id: Option<&str>,
    allowed_models: &[String],
    service_id: Option<&str>,
    default_model: &str,
    locked_mapping_rule: Option<&str>,
    estimate: f64,
    input_tokens: u64,
    compact: bool,
    payload: &crosslane_translate::KiroPayload,
    prepared: Option<PreparedUpstream>,
    preflight_only: bool,
    allow_model_fallback: bool,
    #[cfg(feature = "crs")] mut summary_recovery: Option<&mut ClientSummaryRecovery>,
) -> Result<DispatchOutcome, ExecuteError> {
    let mut input_tokens = input_tokens;
    let config = state.config.current();
    if config.is_model_disabled(requested_model) {
        return Err(ExecuteError::Upstream(crosslane_kiro::KiroError {
            status: Some(400),
            endpoint: "model-policy".into(),
            message: format!("model_disabled: model {requested_model} is globally disabled"),
        }));
    }
    let pool = state.pool();
    let account_count = account_ids.len() as u32;
    let attempts = retry_attempt_count(config.upstream.max_retries, account_count);
    let mut last_error = None;
    #[cfg(feature = "crs")]
    let mut frozen_summary_request = None;
    // Reuse the prepared state without cloning the full conversation again or
    // drawing another weighted mapping choice. Preserve preflight exclusions
    // and attempt numbers when generation subsequently needs a retry.
    let (
        mut actual_model,
        mut mapped_model,
        mut request_payload,
        mut model_mapping_rule,
        mut model_path,
        mut attempt_logs,
        mut prepared_lease,
    ) = if let Some(selected) = prepared {
        (
            selected.kiro_model,
            selected.mapped_model,
            selected.payload,
            selected.model_mapping_rule,
            selected.model_path,
            selected.attempts,
            Some(selected.lease),
        )
    } else {
        (
            model.to_owned(),
            model.to_owned(),
            payload.clone(),
            locked_mapping_rule.map(str::to_owned).or_else(|| {
                map_model_for_provider(
                    requested_model,
                    &config.model_mapping,
                    ModelMappingContext {
                        provider_id: "kiro",
                        service_id,
                        api_key_id: key_id,
                        remaining_percent: None,
                    },
                    "",
                )
                .rule
            }),
            build_model_path(requested_model, model, ""),
            Vec::new(),
            None,
        )
    };
    let mut fallback_model = None::<String>;
    let mut attempted_accounts = attempt_logs
        .iter()
        .map(|attempt| attempt.account_id.clone())
        .collect::<HashSet<_>>();
    let preflight_attempts = attempt_logs.len() as u32;
    tracing::info!(
        event = "upstream.dispatch.started",
        trace_id,
        provider_id = "kiro",
        requested_model,
        initial_model = model,
        max_attempts = attempts,
        account_count,
        preflight_only,
        "upstream dispatch started"
    );
    for attempt in preflight_attempts..attempts {
        let lease = if let Some(lease) = prepared_lease.take() {
            lease
        } else {
            let lease = match pool
                .acquire_scoped_excluding(&actual_model, estimate, account_ids, &attempted_accounts)
                .await
            {
                Ok(lease) => lease,
                Err(PoolError::NoAvailableAccount(_)) if last_error.is_some() => break,
                Err(PoolError::NoAvailableAccount(_))
                    if pool
                        .all_matching_credit_exhausted_scoped(&actual_model, account_ids)
                        .await =>
                {
                    crate::alerts::sync_service_quota(state).await;
                    return Err(ExecuteError::Pool(PoolError::CreditsExhausted));
                }
                Err(PoolError::NoAvailableAccount(_))
                    if !default_model.trim().is_empty() && actual_model != default_model =>
                {
                    actual_model = default_model.to_string();
                    set_payload_model(&mut request_payload, &actual_model);
                    match pool
                        .acquire_scoped_excluding(
                            &actual_model,
                            estimate,
                            account_ids,
                            &attempted_accounts,
                        )
                        .await
                    {
                        Ok(lease) => lease,
                        Err(PoolError::NoAvailableAccount(_)) if last_error.is_some() => break,
                        Err(PoolError::NoAvailableAccount(_))
                            if pool
                                .all_matching_credit_exhausted_scoped(&actual_model, account_ids)
                                .await =>
                        {
                            crate::alerts::sync_service_quota(state).await;
                            return Err(ExecuteError::Pool(PoolError::CreditsExhausted));
                        }
                        Err(error) => return Err(ExecuteError::Pool(error)),
                    }
                }
                Err(PoolError::NoAvailableAccount(_)) => match pool
                    .acquire_scoped_excluding("", estimate, account_ids, &attempted_accounts)
                    .await
                {
                    Ok(lease) => lease,
                    Err(PoolError::NoAvailableAccount(_)) if last_error.is_some() => break,
                    Err(PoolError::NoAvailableAccount(_))
                        if pool
                            .all_matching_credit_exhausted_scoped("", account_ids)
                            .await =>
                    {
                        crate::alerts::sync_service_quota(state).await;
                        return Err(ExecuteError::Pool(PoolError::CreditsExhausted));
                    }
                    Err(error) => return Err(ExecuteError::Pool(error)),
                },
                Err(error) => return Err(ExecuteError::Pool(error)),
            };
            let account = lease.account().await;
            let account_name = account.display_name().to_owned();
            tracing::info!(
                event = "upstream.account.selected",
                trace_id,
                provider_id = "kiro",
                attempt = attempt + 1,
                max_attempts = attempts,
                account_id = %account.id,
                account_name,
                candidate_model = %actual_model,
                "upstream account selected"
            );
            let mut account_model_incompatible = false;
            let mut available_models = Vec::new();
            if let Some(runtime) = pool.get(&account.id).await {
                let remaining = account.usage.as_ref().and_then(|usage| {
                    crosslane_pool::remaining_credit_percent(usage, &config.pool)
                });
                if let Some(fallback) = fallback_model.clone() {
                    mapped_model = fallback;
                } else if let Some(rule) = locked_mapping_rule {
                    mapped_model = model.to_owned();
                    model_mapping_rule = Some(rule.to_owned());
                } else {
                    let route = map_model_for_provider(
                        requested_model,
                        &config.model_mapping,
                        ModelMappingContext {
                            provider_id: "kiro",
                            service_id,
                            api_key_id: key_id,
                            remaining_percent: remaining,
                        },
                        "",
                    );
                    mapped_model = route.mapped;
                    model_mapping_rule = route.rule;
                }
                if let Some((target_provider, target_model)) =
                    configured_cross_provider_target(&config, "kiro", &mapped_model)
                {
                    return Err(ExecuteError::CrossProviderRoute {
                        source_provider: "kiro".into(),
                        target_provider: target_provider.into(),
                        model: target_model.into(),
                    });
                }
                model_path = build_model_path(requested_model, &mapped_model, "");
                actual_model.clone_from(&mapped_model);
                if let Some(resolved) = runtime.resolve_model(&actual_model).await {
                    actual_model = resolved;
                    push_model_path(&mut model_path, &actual_model);
                    set_payload_model(&mut request_payload, &actual_model);
                } else if runtime.has_model_cache().await {
                    if !default_model.trim().is_empty() {
                        if let Some(resolved) = runtime.resolve_model(default_model).await {
                            actual_model = resolved;
                            push_model_path(&mut model_path, default_model);
                            push_model_path(&mut model_path, &actual_model);
                            set_payload_model(&mut request_payload, &actual_model);
                        } else {
                            account_model_incompatible = true;
                            available_models = runtime.supported_models().await;
                        }
                    } else {
                        account_model_incompatible = true;
                        available_models = runtime.supported_models().await;
                    }
                } else {
                    if let Some(resolved) = resolve_static_model(&account, &actual_model) {
                        actual_model = resolved;
                        push_model_path(&mut model_path, &actual_model);
                    }
                    set_payload_model(&mut request_payload, &actual_model);
                }
            }
            if account_model_incompatible {
                let reason = if default_model.trim().is_empty() {
                    format!(
                    "model '{}' is not present in this account's model cache and no default model is configured",
                    log_model(&actual_model)
                )
                } else {
                    format!(
                    "model '{}' and default model '{}' are not present in this account's model cache",
                    log_model(&actual_model), log_model(default_model)
                )
                };
                attempt_logs.push(UpstreamAttemptLog {
                    attempt: attempt + 1,
                    account_id: account.id.clone(),
                    account_name: account_name.clone(),
                    model: log_model(&actual_model),
                    available_models: available_models.clone(),
                    endpoint: "model-resolution".into(),
                    status: None,
                    error: reason.clone(),
                });
                tracing::debug!(
                    trace_id,
                    attempt = attempt + 1,
                    account_id = %account.id,
                    account_name,
                    model = %log_model(&actual_model),
                    model_path = %model_path.iter().map(|model| log_model(model)).collect::<Vec<_>>().join(" -> "),
                    available_models = %available_models.join(","),
                    reason,
                    "account cannot serve resolved model"
                );
                attempted_accounts.insert(account.id);
                drop(lease);
                continue;
            }
            lease
        };
        let live_config = state.config.current();
        if let Some(disabled) = model_path
            .iter()
            .chain([&actual_model, &mapped_model])
            .find(|model| live_config.is_model_disabled(model))
        {
            return Err(dispatch_error(
                crosslane_kiro::KiroError {
                    status: Some(400),
                    endpoint: "model-policy".into(),
                    message: format!("model_disabled: model {disabled} is globally disabled"),
                },
                &mapped_model,
                &actual_model,
                &model_path,
                model_mapping_rule,
                attempt_logs,
            ));
        }
        if !super::super::model_is_allowed(allowed_models, "kiro", &actual_model) {
            return Err(ExecuteError::ModelNotAllowed {
                provider_id: "kiro".into(),
                model: actual_model,
            });
        }
        let account = lease.account().await;
        let account_name = account.display_name().to_owned();
        let thinking = state.prepare_model_request(&mut request_payload);
        if preflight_only {
            return Ok(DispatchOutcome::Prepared(Box::new(PreparedUpstream {
                lease,
                mapped_model,
                kiro_model: actual_model,
                model_path,
                model_mapping_rule,
                attempts: attempt_logs,
                payload: request_payload,
            })));
        }
        log_thinking_decision(trace_id, &actual_model, &thinking);
        input_tokens = super::super::truncate_context_if_requested(
            state,
            &mut request_payload,
            input_tokens,
            compact,
            &actual_model,
        )
        .await
        .map_err(|message| {
            ExecuteError::Upstream(KiroError {
                status: None,
                endpoint: "context-preparation".into(),
                message,
            })
        })?;
        if let Err(limit) = check_context_limit(state, input_tokens, compact, &actual_model) {
            return Err(ExecuteError::ContextLimit(limit));
        }
        request_payload.profile_arn.clone_from(&account.profile_arn);
        if account.is_token_expiring(
            now_secs(),
            state
                .config
                .current()
                .effective_token_refresh_before_expiry(),
        ) && state
            .refresh_account_token(&pool, &account.id, false)
            .await
            .is_ok_and(|outcome| outcome.changed)
        {
            tracing::info!(
                event = "upstream.token.refreshed",
                trace_id,
                provider_id = "kiro",
                account_id = %account.id,
                "expiring account token refreshed before upstream call"
            );
        }
        let account = lease.account().await;
        #[cfg(feature = "crs")]
        super::super::super::crs::log_generation_request(
            &request_payload,
            trace_id,
            attempt + 1,
            "initial",
        );
        let cache_snapshot = state.prompt_cache.snapshot_payload(
            &account.id,
            service_id.unwrap_or_default(),
            key_id,
            &request_payload,
        );
        #[cfg(feature = "crs")]
        let generated = generate_with_summary_budget(
            state,
            &account,
            &request_payload,
            (&mapped_model, &model_path, model_mapping_rule.as_deref()),
            &mut summary_recovery,
            &mut frozen_summary_request,
        )
        .await;
        #[cfg(not(feature = "crs"))]
        let generated = state.generate(&account, &request_payload).await;
        match generated {
            Ok(response) => {
                tracing::info!(
                    event = "upstream.response.accepted",
                    trace_id,
                    provider_id = "kiro",
                    attempt = attempt + 1,
                    account_id = %account.id,
                    account_name,
                    mapped_model = %mapped_model,
                    kiro_model = %actual_model,
                    model_path = %model_path.join(" -> "),
                    mapping_rule = model_mapping_rule.as_deref().unwrap_or("none"),
                    endpoint = %response.endpoint.name,
                    redaction_enabled = response.redaction_report().enabled,
                    redaction_triggered = response.redaction_report().triggered,
                    redacted_values = response.redaction_report().redacted_values,
                    redaction_sources = %serde_json::json!(&response.redaction_report().sources),
                    redaction_sources_truncated = response.redaction_report().sources_truncated,
                    "upstream response accepted"
                );
                pool.record_success(&account.id).await;
                return Ok(DispatchOutcome::Generated(Box::new(UpstreamExecution {
                    cache_snapshot,
                    lease,
                    response,
                    upstream_access_token: account.credentials.access_token.clone(),
                    mapped_model,
                    kiro_model: actual_model,
                    model_path,
                    model_mapping_rule,
                    attempts: attempt_logs,
                    payload: request_payload,
                })));
            }
            Err(error) if error.is_local_overload() => {
                tracing::warn!(event = "proxy.capacity_exceeded", trace_id,
                    error = %error, "local upstream stream capacity exhausted");
                return Err(dispatch_error(
                    error,
                    &mapped_model,
                    &actual_model,
                    &model_path,
                    model_mapping_rule,
                    attempt_logs,
                ));
            }
            Err(error) if error.is_auth() => {
                attempt_logs.push(upstream_attempt_log(
                    attempt + 1,
                    &account,
                    &actual_model,
                    &error,
                ));
                tracing::warn!(
                    event = "upstream.request.rejected",
                    trace_id,
                    provider_id = "kiro",
                    attempt = attempt + 1,
                    account_id = %account.id,
                    account_name,
                    endpoint = %error.endpoint,
                    upstream_status = error.status.unwrap_or_default(),
                    error = %sanitize_error_message(&error.message),
                    "upstream authentication failed; checking credential recovery"
                );
                let mut ban_account = true;
                if state
                    .refresh_account_token_after_auth_failure(
                        &pool,
                        &account.id,
                        &account.credentials.access_token,
                    )
                    .await
                    .is_ok()
                {
                    let refreshed = lease.account().await;
                    request_payload
                        .profile_arn
                        .clone_from(&refreshed.profile_arn);
                    #[cfg(feature = "crs")]
                    super::super::super::crs::log_generation_request(
                        &request_payload,
                        trace_id,
                        attempt + 1,
                        "refreshed_account",
                    );
                    let cache_snapshot = state.prompt_cache.snapshot_payload(
                        &refreshed.id,
                        service_id.unwrap_or_default(),
                        key_id,
                        &request_payload,
                    );
                    #[cfg(feature = "crs")]
                    let generated = generate_with_summary_budget(
                        state,
                        &refreshed,
                        &request_payload,
                        (&mapped_model, &model_path, model_mapping_rule.as_deref()),
                        &mut summary_recovery,
                        &mut frozen_summary_request,
                    )
                    .await;
                    #[cfg(not(feature = "crs"))]
                    let generated = state.generate(&refreshed, &request_payload).await;
                    match generated {
                        Ok(response) => {
                            let refreshed_name = refreshed.display_name().to_owned();
                            tracing::info!(
                                event = "upstream.authentication_retry.succeeded",
                                trace_id,
                                provider_id = "kiro",
                                attempt = attempt + 1,
                                account_id = %refreshed.id,
                                account_name = refreshed_name,
                                endpoint = %response.endpoint.name,
                                "upstream authentication retry succeeded"
                            );
                            pool.record_success(&refreshed.id).await;
                            return Ok(DispatchOutcome::Generated(Box::new(UpstreamExecution {
                                cache_snapshot,
                                lease,
                                upstream_access_token: refreshed.credentials.access_token.clone(),
                                mapped_model,
                                kiro_model: actual_model,
                                model_path,
                                model_mapping_rule,
                                attempts: attempt_logs,
                                payload: request_payload,
                                response,
                            })));
                        }
                        Err(retry_error) => {
                            if retry_error.is_local_overload() {
                                return Err(dispatch_error(
                                    retry_error,
                                    &mapped_model,
                                    &actual_model,
                                    &model_path,
                                    model_mapping_rule,
                                    attempt_logs,
                                ));
                            }
                            attempt_logs.push(upstream_attempt_log(
                                attempt + 1,
                                &refreshed,
                                &actual_model,
                                &retry_error,
                            ));
                            tracing::warn!(
                                trace_id,
                                attempt = attempt + 1,
                                account_id = %account.id,
                                account_name,
                                endpoint = %retry_error.endpoint,
                                upstream_status = retry_error.status.unwrap_or_default(),
                                error = %sanitize_error_message(&retry_error.message),
                                "upstream authentication retry failed"
                            );
                            ban_account = retry_error.is_auth();
                            last_error = Some(retry_error);
                        }
                    }
                } else {
                    last_error = Some(error);
                }
                if ban_account {
                    pool.mark_banned(&account.id).await;
                    crate::alerts::emit_token_refresh_failure(
                        state,
                        &account.id,
                        &account_name,
                        "刷新后上游认证仍然失败",
                    );
                } else {
                    pool.record_error(&account.id).await;
                }
            }
            Err(error) if error.is_quota() && !error.is_throttle() => {
                attempt_logs.push(upstream_attempt_log(
                    attempt + 1,
                    &account,
                    &actual_model,
                    &error,
                ));
                tracing::warn!(
                    event = "upstream.request.retryable_failure",
                    trace_id,
                    provider_id = "kiro",
                    attempt = attempt + 1,
                    account_id = %account.id,
                    account_name,
                    endpoint = %error.endpoint,
                    upstream_status = error.status.unwrap_or_default(),
                    error = %sanitize_error_message(&error.message),
                    "upstream quota error"
                );
                pool.record_quota_error(&account.id).await;
                if pool.get(&account.id).await.is_some_and(|runtime| {
                    runtime.health() == crosslane_pool::AccountHealth::Exhausted
                }) {
                    if let Err(persist_error) = crate::tasks::persist_pool_accounts(state).await {
                        tracing::error!(
                            trace_id,
                            %persist_error,
                            "failed to persist exhausted account state"
                        );
                    }
                    crate::alerts::sync_account_quota(state, &account.id).await;
                    crate::alerts::sync_service_quota(state).await;
                }
                if !config.pool.auto_switch_on_quota_exhausted {
                    return Err(dispatch_error(
                        error,
                        &mapped_model,
                        &actual_model,
                        &model_path,
                        model_mapping_rule,
                        attempt_logs,
                    ));
                }
                last_error = Some(error);
            }
            Err(error) if error.is_model_capacity_error() => {
                let is_throttle = error.is_throttle();
                let is_model_unavailable = error.is_model_temporarily_unavailable();
                attempt_logs.push(upstream_attempt_log(
                    attempt + 1,
                    &account,
                    &actual_model,
                    &error,
                ));
                tracing::warn!(
                    trace_id,
                    attempt = attempt + 1,
                    account_id = %account.id,
                    account_name,
                    endpoint = %error.endpoint,
                    upstream_status = error.status.unwrap_or_default(),
                    throttle_error = is_throttle,
                    model_unavailable = is_model_unavailable,
                    error = %sanitize_error_message(&error.message),
                    "upstream model capacity unavailable"
                );
                if !is_model_unavailable {
                    pool.record_error(&account.id).await;
                }
                last_error = Some(error);
                if allow_model_fallback
                    && config.features.enable_model_fallback
                    && fallback_model.is_none()
                {
                    let (mut models, _) = state.models.get(config.models.cache_ttl_ms);
                    models
                        .retain(|model| !state.config.current().is_model_disabled(&model.model_id));
                    if let Some(fallback) = find_model_fallback(&actual_model, &models) {
                        let resolved = if let Some(runtime) = pool.get(&account.id).await {
                            let resolved = runtime.resolve_model(&fallback).await;
                            if resolved.is_none() && !runtime.has_model_cache().await {
                                Some(fallback.clone())
                            } else {
                                resolved
                            }
                        } else {
                            Some(fallback.clone())
                        };
                        if let Some(resolved) = resolved {
                            if !super::super::model_is_allowed(allowed_models, "kiro", &resolved) {
                                tracing::warn!(
                                    trace_id,
                                    attempt = attempt + 1,
                                    account_id = %account.id,
                                    account_name,
                                    fallback_model = %resolved,
                                    "skipping model fallback because it is outside the API key model scope"
                                );
                                continue;
                            }
                            let fallback_input_tokens =
                                super::super::truncate_context_if_requested(
                                    state,
                                    &mut request_payload,
                                    input_tokens,
                                    compact,
                                    &resolved,
                                )
                                .await
                                .map_err(|message| {
                                    ExecuteError::Upstream(KiroError {
                                        status: None,
                                        endpoint: "context-preparation".into(),
                                        message,
                                    })
                                })?;
                            let fits_context = check_context_limit(
                                state,
                                fallback_input_tokens,
                                compact,
                                &resolved,
                            )
                            .is_ok();
                            if !fits_context {
                                tracing::warn!(
                                    trace_id,
                                    attempt = attempt + 1,
                                    account_id = %account.id,
                                    account_name,
                                    fallback_model = %resolved,
                                    input_tokens,
                                    "skipping model fallback because its context window is too small"
                                );
                            } else {
                                input_tokens = fallback_input_tokens;
                                fallback_model = Some(fallback.clone());
                                mapped_model = fallback;
                                actual_model = resolved;
                                push_model_path(&mut model_path, &mapped_model);
                                push_model_path(&mut model_path, &actual_model);
                                set_payload_model(&mut request_payload, &actual_model);
                                let thinking = state.prepare_model_request(&mut request_payload);
                                log_thinking_decision(trace_id, &actual_model, &thinking);
                                #[cfg(feature = "crs")]
                                super::super::super::crs::log_generation_request(
                                    &request_payload,
                                    trace_id,
                                    attempt + 1,
                                    "model_fallback",
                                );
                                let cache_snapshot = state.prompt_cache.snapshot_payload(
                                    &account.id,
                                    service_id.unwrap_or_default(),
                                    key_id,
                                    &request_payload,
                                );
                                #[cfg(feature = "crs")]
                                let generated = generate_with_summary_budget(
                                    state,
                                    &account,
                                    &request_payload,
                                    (&mapped_model, &model_path, model_mapping_rule.as_deref()),
                                    &mut summary_recovery,
                                    &mut frozen_summary_request,
                                )
                                .await;
                                #[cfg(not(feature = "crs"))]
                                let generated = state.generate(&account, &request_payload).await;
                                match generated {
                                    Ok(response) => {
                                        tracing::info!(
                                            event = "upstream.model_fallback.succeeded",
                                            trace_id,
                                            provider_id = "kiro",
                                            attempt = attempt + 1,
                                            account_id = %account.id,
                                            account_name,
                                            fallback_model = %actual_model,
                                            model_path = %model_path.join(" -> "),
                                            endpoint = %response.endpoint.name,
                                            "upstream model fallback succeeded"
                                        );
                                        pool.record_success(&account.id).await;
                                        return Ok(DispatchOutcome::Generated(Box::new(
                                            UpstreamExecution {
                                                cache_snapshot,
                                                lease,
                                                upstream_access_token: account
                                                    .credentials
                                                    .access_token
                                                    .clone(),
                                                mapped_model,
                                                kiro_model: actual_model,
                                                model_path,
                                                model_mapping_rule,
                                                attempts: attempt_logs,
                                                payload: request_payload,
                                                response,
                                            },
                                        )));
                                    }
                                    Err(fallback_error) => {
                                        if fallback_error.is_local_overload() {
                                            return Err(dispatch_error(
                                                fallback_error,
                                                &mapped_model,
                                                &actual_model,
                                                &model_path,
                                                model_mapping_rule,
                                                attempt_logs,
                                            ));
                                        }
                                        attempt_logs.push(upstream_attempt_log(
                                            attempt + 1,
                                            &account,
                                            &actual_model,
                                            &fallback_error,
                                        ));
                                        if fallback_error.is_request_rejection() {
                                            return Err(dispatch_error(
                                                fallback_error,
                                                &mapped_model,
                                                &actual_model,
                                                &model_path,
                                                model_mapping_rule,
                                                attempt_logs,
                                            ));
                                        }
                                        last_error = Some(fallback_error);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Err(error) if error.is_request_rejection() => {
                attempt_logs.push(upstream_attempt_log(
                    attempt + 1,
                    &account,
                    &actual_model,
                    &error,
                ));
                tracing::warn!(
                    trace_id,
                    attempt = attempt + 1,
                    account_id = %account.id,
                    account_name,
                    endpoint = %error.endpoint,
                    upstream_status = error.status.unwrap_or_default(),
                    error = %sanitize_error_message(&error.message),
                    "upstream rejected request payload; account health unchanged"
                );
                return Err(dispatch_error(
                    error,
                    &mapped_model,
                    &actual_model,
                    &model_path,
                    model_mapping_rule,
                    attempt_logs,
                ));
            }
            Err(error) if error.is_retriable() => {
                attempt_logs.push(upstream_attempt_log(
                    attempt + 1,
                    &account,
                    &actual_model,
                    &error,
                ));
                tracing::warn!(
                    trace_id,
                    attempt = attempt + 1,
                    account_id = %account.id,
                    account_name,
                    endpoint = %error.endpoint,
                    upstream_status = error.status.unwrap_or_default(),
                    error = %sanitize_error_message(&error.message),
                    "retriable upstream request failed"
                );
                pool.record_error(&account.id).await;
                last_error = Some(error);
            }
            Err(error) => {
                attempt_logs.push(upstream_attempt_log(
                    attempt + 1,
                    &account,
                    &actual_model,
                    &error,
                ));
                tracing::error!(
                    event = "upstream.request.failed",
                    trace_id,
                    provider_id = "kiro",
                    attempt = attempt + 1,
                    account_id = %account.id,
                    account_name,
                    endpoint = %error.endpoint,
                    upstream_status = error.status.unwrap_or_default(),
                    error = %sanitize_error_message(&error.message),
                    "non-retriable upstream request failed"
                );
                return Err(dispatch_error(
                    error,
                    &mapped_model,
                    &actual_model,
                    &model_path,
                    model_mapping_rule,
                    attempt_logs,
                ));
            }
        }
        attempted_accounts.insert(account.id);
        drop(lease);
        if attempt + 1 < attempts {
            let exponent = attempt.min(5);
            let base_ms = 200u64.saturating_mul(1u64 << exponent).min(5_000);
            let jitter_ms = rand::thread_rng().gen_range(0..=base_ms / 4);
            let server_delay = last_error
                .as_ref()
                .and_then(crosslane_kiro::KiroError::retry_after_ms)
                .unwrap_or(0);
            // A rejected account's retry hint must not stall fresh credentials.
            let backoff_ms = base_ms + jitter_ms;
            tracing::debug!(
                event = "upstream.retry.waiting",
                trace_id,
                attempt = attempt + 1,
                backoff_ms,
                upstream_retry_after_ms = server_delay,
                "waiting before upstream retry"
            );
            tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
        }
    }
    #[cfg(feature = "crs")]
    if let (Some(budget), Some(error), Some(frozen)) = (
        summary_recovery,
        last_error.as_ref(),
        frozen_summary_request,
    ) {
        let retry_endpoint = match error.endpoint.as_str() {
            "AmazonQ" => Some(crosslane_kiro::endpoint::EndpointKey::Amazonq),
            "CodeWhisperer" => Some(crosslane_kiro::endpoint::EndpointKey::Codewhisperer),
            "KiroRuntime" => Some(crosslane_kiro::endpoint::EndpointKey::Runtime),
            _ => None,
        };
        if let Some((deadline, retry_endpoint)) = budget
            .claim(error, state.config.current().upstream.max_retries)
            .zip(retry_endpoint)
        {
            let frozen_model = frozen
                .payload
                .conversation_state
                .current_message
                .user_input_message
                .model_id
                .clone();
            let frozen_profile_available = retry_endpoint
                != crosslane_kiro::endpoint::EndpointKey::Runtime
                || frozen.account.credentials.auth_method
                    == crosslane_core::account::AuthMethod::ApiKey
                || frozen
                    .payload
                    .profile_arn
                    .as_deref()
                    .is_some_and(|profile| !profile.trim().is_empty());
            if frozen_profile_available
                && summary_recovery_permitted(
                    state,
                    account_ids,
                    &frozen.account,
                    requested_model,
                    &frozen_model,
                    &frozen.model_path,
                    allowed_models,
                    key_id,
                    service_id,
                )
            {
                let recovery_pool = state.pool();
                let recovery_config = state.config.current();
                let mut recovery_generation_started = false;
                let recovered = tokio::time::timeout_at(deadline, async {
                    let original_runtime = recovery_pool.get(&frozen.account.id).await?;
                    let lease = reacquire_summary_account(
                        &recovery_pool,
                        &recovery_config.pool,
                        &frozen.account.id,
                        &frozen_model,
                        estimate,
                    )
                    .await?;
                    let account = lease.account().await;
                    let current_runtime = state.pool().get(&account.id).await?;
                    // A token may rotate, but account/profile/transport identity
                    // changes must not silently rewrite the frozen request.
                    if !Arc::ptr_eq(&original_runtime, &current_runtime)
                        || current_runtime.health() != crosslane_pool::AccountHealth::Available
                        || frozen.upstream_config.is_none()
                        || frozen.upstream_config
                            != serde_json::to_value(state.runtime_config_snapshot().upstream).ok()
                        || account.profile_arn != frozen.account.profile_arn
                        || account.machine_id != frozen.account.machine_id
                        || account.credentials.region != frozen.account.credentials.region
                        || account.credentials.auth_method != frozen.account.credentials.auth_method
                        || (account.credentials.auth_method
                            != crosslane_core::account::AuthMethod::ApiKey
                            && account.credentials.expires_at <= now_secs())
                        || !summary_recovery_permitted(
                            state,
                            account_ids,
                            &account,
                            requested_model,
                            &frozen_model,
                            &frozen.model_path,
                            allowed_models,
                            key_id,
                            service_id,
                        )
                    {
                        return None;
                    }
                    recovery_generation_started = true;
                    budget.record_generation();
                    super::super::super::crs::log_generation_request(
                        &frozen.payload,
                        trace_id,
                        attempt_logs.len() as u32 + 1,
                        "client_summary_recovery",
                    );
                    let cache_snapshot = state.prompt_cache.snapshot_payload(
                        &account.id,
                        service_id.unwrap_or_default(),
                        key_id,
                        &frozen.payload,
                    );
                    let response = state
                        .generate_at_endpoint_isolated_with_client(
                            &frozen.client,
                            &account,
                            &frozen.payload,
                            retry_endpoint,
                        )
                        .await;
                    Some((lease, account, response, cache_snapshot))
                })
                .await;
                match recovered {
                    Ok(Some((lease, account, Ok(response), cache_snapshot))) => {
                        recovery_pool.record_success(&account.id).await;
                        tracing::info!(
                            event = "proxy.compaction.client_summary_recovered",
                            trace_id,
                            model = %frozen_model,
                            endpoint = %response.endpoint.name,
                            "client summary accepted after one bounded same-request recovery"
                        );
                        return Ok(DispatchOutcome::Generated(Box::new(UpstreamExecution {
                            cache_snapshot,
                            lease,
                            response,
                            upstream_access_token: account.credentials.access_token,
                            mapped_model: frozen.mapped_model,
                            kiro_model: frozen_model,
                            model_path: frozen.model_path,
                            model_mapping_rule: frozen.model_mapping_rule,
                            attempts: attempt_logs,
                            payload: frozen.payload,
                        })));
                    }
                    Ok(Some((lease, _, Err(error), _)))
                        if error.endpoint == "isolated-endpoint-policy" =>
                    {
                        // A local endpoint/profile guard sent no POST. Keep
                        // the original supplier error and account health.
                        drop(lease);
                        tracing::info!(
                            event = "proxy.compaction.client_summary_recovery_stopped",
                            trace_id,
                            local_endpoint_policy = true,
                            "client summary recovery was inapplicable to the frozen endpoint"
                        );
                    }
                    Ok(Some((lease, account, Err(error), _))) => {
                        attempt_logs.push(upstream_attempt_log(
                            attempt_logs.len() as u32 + 1,
                            &account,
                            &frozen_model,
                            &error,
                        ));
                        if error.is_auth() {
                            let latest = lease.account().await;
                            let present = |value: &Option<String>| {
                                value
                                    .as_deref()
                                    .is_some_and(|value| !value.trim().is_empty())
                            };
                            let refreshable = match latest.credentials.auth_method {
                                crosslane_core::account::AuthMethod::Idc => {
                                    present(&latest.credentials.refresh_token)
                                        && present(&latest.credentials.client_id)
                                        && present(&latest.credentials.client_secret)
                                }
                                crosslane_core::account::AuthMethod::Social => {
                                    present(&latest.credentials.refresh_token)
                                }
                                crosslane_core::account::AuthMethod::ApiKey => false,
                            };
                            if refreshable
                                || latest.credentials.access_token
                                    != account.credentials.access_token
                            {
                                // Leave refresh/verification to the existing
                                // next-request path. A cancellable refresh here
                                // could strand the account in Refreshing, and
                                // this recovery cannot send a third generation.
                                recovery_pool.record_error(&account.id).await;
                            } else {
                                recovery_pool.mark_banned(&account.id).await;
                                crate::alerts::emit_token_refresh_failure(
                                    state,
                                    &account.id,
                                    account.display_name(),
                                    "上游认证失败且没有可用刷新凭据",
                                );
                            }
                        } else if error.is_quota() && !error.is_throttle() {
                            recovery_pool.record_quota_error(&account.id).await;
                            if recovery_pool.get(&account.id).await.is_some_and(|runtime| {
                                runtime.health() == crosslane_pool::AccountHealth::Exhausted
                            }) {
                                if let Err(error) = crate::tasks::persist_pool_accounts(state).await
                                {
                                    tracing::error!(trace_id, %error,
                                        "failed to persist exhausted account state");
                                }
                                crate::alerts::sync_account_quota(state, &account.id).await;
                                crate::alerts::sync_service_quota(state).await;
                            }
                        } else if !error.is_request_rejection()
                            && !error.is_local_overload()
                            && !error.is_model_temporarily_unavailable()
                        {
                            recovery_pool.record_error(&account.id).await;
                        }
                        drop(lease);
                        mapped_model = frozen.mapped_model;
                        actual_model = frozen_model;
                        model_path = frozen.model_path;
                        model_mapping_rule = frozen.model_mapping_rule;
                        last_error = Some(error);
                    }
                    Ok(None) | Err(_) => {
                        if recovery_generation_started {
                            attempt_logs.push(upstream_attempt_log(
                                attempt_logs.len() as u32 + 1,
                                &frozen.account,
                                &frozen_model,
                                &KiroError {
                                    status: None,
                                    endpoint: "client-summary-recovery".into(),
                                    message: "client summary recovery deadline elapsed before an upstream response was accepted".into(),
                                },
                            ));
                        }
                        tracing::info!(
                            event = "proxy.compaction.client_summary_recovery_stopped",
                            trace_id,
                            deadline_elapsed = tokio::time::Instant::now() >= deadline,
                            "client summary recovery unavailable within the original recovery budget"
                        );
                    }
                }
            }
        }
    }
    let model_resolution_failed = last_error.is_none()
        && !attempt_logs.is_empty()
        && attempt_logs
            .iter()
            .all(|attempt| attempt.endpoint == "model-resolution");
    let attempt_diagnostics = attempt_diagnostics(&attempt_logs);
    let error = last_error.unwrap_or_else(|| {
        KiroError {
            status: None,
            endpoint: if model_resolution_failed {
                "model-resolution"
            } else {
                "none"
            }
            .into(),
            message: if model_resolution_failed {
                format!(
                    "no selected account can serve resolved model '{}' ({} distinct models are available); inspect routing with 'crosslane models resolve <model-id>'",
                    log_model(&actual_model),
                    attempt_diagnostics.available_model_count
                )
            } else {
                "all upstream attempts failed".into()
            },
        }
    });
    if model_resolution_failed {
        // The HTTP boundary emits the single rejection warning with attempts.
        tracing::debug!(
            event = "upstream.model_resolution.exhausted",
            trace_id,
            failure_kind = "model_not_available",
            error_stage = "model_resolution",
            endpoint = %error.endpoint,
            upstream_status = error.status.unwrap_or_default(),
            error = %sanitize_error_message(&error.message),
            requested_model = %log_model(requested_model),
            default_model = %log_model(default_model),
            max_attempts = attempts,
            attempt_count = attempt_logs.len(),
            attempted_accounts = attempted_accounts.len(),
            attempted_account_ids = %attempt_diagnostics.account_ids,
            attempted_account_names = %attempt_diagnostics.account_names,
            available_model_count = attempt_diagnostics.available_model_count,
            available_models = %attempt_diagnostics.available_models,
            attempt_errors = %attempt_diagnostics.errors,
            mapped_model = %log_model(&mapped_model),
            kiro_model = %log_model(&actual_model),
            model_path = %model_path.iter().map(|model| log_model(model)).collect::<Vec<_>>().join(" -> "),
            mapping_rule = model_mapping_rule.as_deref().unwrap_or("none"),
            "model resolution exhausted selected accounts"
        );
    } else {
        tracing::warn!(
            event = "upstream.dispatch.exhausted",
            trace_id,
            failure_kind = "upstream_attempts_exhausted",
            error_stage = "upstream_dispatch",
            endpoint = %error.endpoint,
            upstream_status = error.status.unwrap_or_default(),
            error = %sanitize_error_message(&error.message),
            requested_model,
            default_model,
            max_attempts = attempts,
            attempt_count = attempt_logs.len(),
            attempted_accounts = attempted_accounts.len(),
            attempted_account_ids = %attempt_diagnostics.account_ids,
            attempted_account_names = %attempt_diagnostics.account_names,
            available_model_count = attempt_diagnostics.available_model_count,
            available_models = %attempt_diagnostics.available_models,
            attempt_errors = %attempt_diagnostics.errors,
            mapped_model,
            kiro_model = actual_model,
            model_path = %model_path.join(" -> "),
            mapping_rule = model_mapping_rule.as_deref().unwrap_or("none"),
            "all upstream attempts failed"
        );
    }
    Err(dispatch_error(
        error,
        &mapped_model,
        &actual_model,
        &model_path,
        model_mapping_rule,
        attempt_logs,
    ))
}

#[cfg(test)]
mod tests {
    use super::configured_cross_provider_target;
    use crosslane_core::config::{Config, ProviderConfig};

    fn mixed_config() -> Config {
        Config {
            provider: vec![
                ProviderConfig::default(),
                ProviderConfig {
                    id: "copilot".into(),
                    kind: "copilot".into(),
                    ..ProviderConfig::default()
                },
            ],
            ..Config::default()
        }
    }

    #[test]
    fn internal_kiro_dispatch_rejects_a_configured_cross_provider_target() {
        let config = mixed_config();
        assert_eq!(
            configured_cross_provider_target(&config, "kiro", "copilot/gpt-test"),
            Some(("copilot", "gpt-test"))
        );
        assert_eq!(
            configured_cross_provider_target(&config, "kiro", "kiro/claude-test"),
            None
        );
        assert_eq!(
            configured_cross_provider_target(&config, "kiro", "vendor/model"),
            None
        );
    }
}
