use super::{
    attempt_diagnostics, check_context_limit, dispatch_error, find_model_fallback, now_secs,
    resolve_static_model, retry_attempt_count, sanitize_error_message, set_payload_model,
    upstream_attempt_log, AppState, Arc, ExecuteError, HashSet, KiroError, PoolError,
    PreparedUpstream, Rng, UpstreamAttemptLog, UpstreamExecution,
};
#[cfg(feature = "crs")]
use crate::http::crs::{
    reacquire_summary_account, summary_recovery_permitted, ClientSummaryRecovery,
};
use crosslane_pool::{AccountLease, RouteRequest};
use crosslane_translate::error::log_model;
use crosslane_translate::model::{
    first_routing_mapping, map_model_with_groups, ModelMappingContext,
};

/// Refresh may publish credentials for other requests. Let an already-started
/// refresh complete under its account lock even when this caller's local wait
/// allowance expires. No generation or lease is moved to the background.
async fn refresh_expiring(
    state: &Arc<AppState>,
    lease: &AccountLease,
    account: &crosslane_core::account::Account,
) -> Result<bool, ExecuteError> {
    // Voluntary relief must never delay a healthy primary while we refresh
    // an optional target's credentials.
    if lease.transfer_reason() == Some("partial_relief") || !lease.current_identity().await {
        return Err(ExecuteError::Pool(PoolError::RouteChanged));
    }
    let state = Arc::clone(state);
    let id = account.id.clone();
    let work = async move {
        state
            .refresh_account_token(&state.pool(), &id, false)
            .await
            .is_ok_and(|outcome| outcome.changed)
    };
    if lease.protected() {
        // Waiting for the identity refresh lock must not occupy a generation
        // slot. Dispatch re-acquires this exact identity and route before use.
        lease.finish(crosslane_pool::LeaseOutcome::Local);
        lease
            .route()
            .root
            .run_wait(async { tokio::spawn(work).await })
            .await
            .map_err(ExecuteError::Pool)?
            .map_err(|_| ExecuteError::Pool(PoolError::RouteChanged))
    } else {
        Ok(work.await)
    }
}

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
    route: RouteRequest,
    account: crosslane_core::account::Account,
    payload: crosslane_translate::KiroPayload,
    client: crosslane_kiro::KiroClient,
    upstream_config: Option<serde_json::Value>,
    mapped_model: String,
    model_path: crate::model_path::ModelPath,
    model_mapping_rule: Option<String>,
}

#[cfg(feature = "crs")]
#[allow(clippy::too_many_arguments)]
async fn generate_with_summary_budget(
    state: &Arc<AppState>,
    lease: &AccountLease,
    retry: bool,
    account: &crosslane_core::account::Account,
    payload: &crosslane_translate::KiroPayload,
    route: (&str, &crate::model_path::ModelPath, Option<&str>),
    recovery: &mut Option<&mut ClientSummaryRecovery>,
    frozen: &mut Option<FrozenSummaryAttempt>,
) -> Result<crosslane_kiro::KiroResponse, KiroError> {
    if let Some(budget) = recovery.as_deref_mut() {
        let upstream_before = serde_json::to_value(state.runtime_config_snapshot().upstream).ok();
        let client = state.kiro();
        let upstream_after = serde_json::to_value(state.runtime_config_snapshot().upstream).ok();
        *frozen = Some(FrozenSummaryAttempt {
            route: lease.route().clone(),
            account: account.clone(),
            payload: state.prepare_generation_payload(payload),
            client,
            upstream_config: if upstream_before == upstream_after {
                upstream_after
            } else {
                None
            },
            mapped_model: route.0.to_owned(),
            model_path: route.1.clone(),
            model_mapping_rule: route.2.map(str::to_owned),
        });
        budget.record_generation();
        let prepared = frozen.as_ref().expect("prepared summary");
        if retry {
            state
                .retry_prepared_with_client_leased(
                    lease,
                    &prepared.client,
                    account,
                    &prepared.payload,
                )
                .await
        } else {
            state
                .generate_prepared_with_client_leased(
                    lease,
                    &prepared.client,
                    account,
                    &prepared.payload,
                )
                .await
        }
    } else if retry {
        state.retry_leased(lease, account, payload).await
    } else {
        state.generate_leased(lease, account, payload).await
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::http::handlers) async fn prepare_upstream(
    state: &Arc<AppState>,
    account_ids: &HashSet<String>,
    policy: &RouteRequest,
    admission: &crate::state::AdmissionGuard,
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
        policy,
        Some(admission),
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
    policy: &RouteRequest,
    admission: Option<&crate::state::AdmissionGuard>,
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
        policy,
        admission,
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
    policy: &RouteRequest,
    admission: Option<&crate::state::AdmissionGuard>,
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
    let config = state.config.routing();
    if config.is_model_disabled(requested_model) {
        return Err(ExecuteError::Upstream(crosslane_kiro::KiroError {
            status: Some(400),
            endpoint: "model-policy".into(),
            message: format!("model_disabled: model {requested_model} is globally disabled"),
        }));
    }
    let pool = state.pool();
    let mut policy = policy.clone();
    let managed = config.pool.untagged.as_ref().is_some_and(|p| p.executing());
    let mut fixed = policy.exact_model || policy.group.is_some() || policy.failover.is_some();
    let default_model = if fixed || policy.root.committed() {
        ""
    } else {
        default_model
    };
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
        policy.clone_from(selected.lease.route());
        fixed |= policy.exact_model;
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
                if policy.mapped_primary.is_some() {
                    return policy.legacy_mapping.clone();
                }
                if policy.failover.is_some() || (policy.auxiliary && policy.exact_model) {
                    return None;
                }
                first_routing_mapping(
                    requested_model,
                    &config,
                    ModelMappingContext {
                        provider_id: "kiro",
                        service_id,
                        api_key_id: key_id,
                        remaining_percent: None,
                    },
                    false,
                    policy.capacity_routing,
                )
                .map(|index| config.model_mapping[index].name.clone())
            }),
            crate::model_path::ModelPath::planned(
                requested_model,
                &policy,
                model,
                locked_mapping_rule,
            ),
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
        model_path = %model_path, model_steps = %model_path.log_steps(),
        max_attempts = attempts,
        account_count,
        preflight_only,
        "upstream dispatch started"
    );
    // A revoked reservation that never reached the wire is not a retry.
    // Allow one fresh credential on the same model/group, preserving retries,
    // exclusions, admission and the remaining local wait allowance.
    let mut reselected = false;
    for index in preflight_attempts..attempts.saturating_add(1) {
        let attempt = index - u32::from(reselected);
        if attempt >= attempts {
            break;
        }

        let lease = if let Some(lease) = prepared_lease.take() {
            lease
        } else {
            let mut lease = match pool
                .acquire_routed(
                    &actual_model,
                    estimate,
                    account_ids,
                    &attempted_accounts,
                    &policy,
                )
                .await
            {
                Ok(lease) => lease,
                Err(_) if managed && policy.retry && last_error.is_some() => break,
                Err(PoolError::NoAvailableAccount(_)) if last_error.is_some() => break,
                Err(error @ PoolError::NoAvailableAccount(_)) if fixed => {
                    return Err(ExecuteError::Pool(error));
                }
                Err(PoolError::NoAvailableAccount(_))
                    if pool
                        .all_matching_credit_exhausted_scoped(&actual_model, account_ids)
                        .await =>
                {
                    crate::alerts::sync_service_quota(state).await;
                    return Err(ExecuteError::Pool(PoolError::CreditsExhausted));
                }
                Err(error @ PoolError::NoAvailableAccount(_))
                    if policy.exact_catalog_match(&actual_model) =>
                {
                    return Err(ExecuteError::Pool(error));
                }
                Err(PoolError::NoAvailableAccount(_))
                    if !default_model.trim().is_empty()
                        && actual_model != default_model
                        && (!managed
                            || pool
                                .preview_route(&actual_model, account_ids, &policy)
                                .await
                                .absent) =>
                {
                    model_path.push(
                        default_model,
                        "default_model",
                        None,
                        Some("no_available_account"),
                    );
                    actual_model = default_model.to_string();
                    mapped_model.clone_from(&actual_model);
                    set_payload_model(&mut request_payload, &actual_model);
                    match pool
                        .acquire_routed(
                            &actual_model,
                            estimate,
                            account_ids,
                            &attempted_accounts,
                            &policy,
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
                Err(error @ PoolError::NoAvailableAccount(_))
                    if managed
                        && !pool
                            .matching_account_ids(|account| {
                                account_ids.contains(&account.id)
                                    && config.pool.schedules(&account.tags)
                            })
                            .await
                            .is_empty() =>
                {
                    return Err(ExecuteError::Pool(error));
                }
                Err(PoolError::NoAvailableAccount(_)) => match pool
                    .acquire_routed("", estimate, account_ids, &attempted_accounts, &policy)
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
            let context = ModelMappingContext {
                provider_id: "kiro",
                service_id,
                api_key_id: key_id,
                remaining_percent: account.usage.as_ref().and_then(|usage| {
                    crosslane_pool::remaining_credit_percent(usage, &config.pool)
                }),
            };
            let guarded = lease.protected() || fixed;
            // Once the service has selected a catalog model, only a newly
            // applicable credit rule can override the original mapping.
            let can_map = locked_mapping_rule.is_none() && fallback_model.is_none();
            let catalog_bound = policy.exact_catalog_match(&actual_model);
            let needs_mapping =
                !guarded && !catalog_bound && (policy.auxiliary || policy.legacy_mapping.is_none());
            let allow_credit = context.remaining_percent.is_some()
                && (!fixed
                    || policy.allow_capacity_credit_override
                    || (!managed && policy.require_original))
                && !policy.retry
                && !policy.root.committed()
                && !lease.transferred();
            let rule = if can_map && (needs_mapping || allow_credit) {
                first_routing_mapping(
                    requested_model,
                    &config,
                    context,
                    false,
                    policy.capacity_routing,
                )
                .map(|i| &config.model_mapping[i])
                .filter(|r| {
                    needs_mapping
                        || (r.max_remaining_credit_percent.is_some()
                            && (!policy.require_original || r.kind == "direct"))
                })
            } else {
                None
            };
            let legacy = rule.map(|rule| {
                map_model_with_groups(
                    requested_model,
                    std::slice::from_ref(rule),
                    context,
                    "",
                    false,
                )
            });
            // A direct rule selected by account balance needs the same ACL
            // and exact target as one known before account selection.
            let credit_rule = rule.filter(|r| guarded || r.kind == "direct");
            if guarded || credit_rule.is_some() || (catalog_bound && legacy.is_none()) {
                // The protected scheduler selected a concrete on-duty wire
                // model. Its permission is valid for that model only. Legacy
                // credit conditions can still choose another explicit target,
                // but they need a fresh permit on this same identity.
                if lease.transferred() {
                    mapped_model = policy
                        .target
                        .clone()
                        .ok_or(ExecuteError::Pool(PoolError::RouteChanged))?;
                    model_mapping_rule.clone_from(&policy.failover);
                    model_path.push(
                        &mapped_model,
                        "capacity_transfer",
                        policy.failover.as_deref(),
                        lease.transfer_reason(),
                    );
                } else if let (Some(rule), Some(selected)) = (credit_rule, legacy) {
                    if let Some((provider, target)) =
                        configured_cross_provider_target(&config, "kiro", &selected.mapped)
                    {
                        return Err(ExecuteError::CrossProviderRoute {
                            source_provider: "kiro".into(),
                            target_provider: provider.into(),
                            model: target.into(),
                        });
                    }
                    if rule.kind == "direct" {
                        let source =
                            crosslane_translate::model::strip_discovery_prefix(requested_model);
                        for id in [source, selected.mapped.as_str()] {
                            if !super::super::model_is_allowed(allowed_models, "kiro", id) {
                                return Err(ExecuteError::ModelNotAllowed {
                                    provider_id: "kiro".into(),
                                    model: id.into(),
                                });
                            }
                        }
                        if policy.require_original
                            && !super::super::kiro_route::same_model(
                                &config,
                                source,
                                &selected.mapped,
                            )
                        {
                            return Err(ExecuteError::Pool(PoolError::Unavailable(
                                "original_required".into(),
                            )));
                        }
                        policy.bind_guarded_policy(&config);
                        policy.exact_model = true;
                        fixed = true;
                    }
                    mapped_model = policy.root.freeze_mapping(rule, &selected.mapped);
                    model_mapping_rule = selected.rule;
                    model_path.push(&mapped_model, "credit_mapping", Some(&rule.name), None);
                    // Replace the provisional authorization even when
                    // both rules happen to choose the same wire model.
                    if policy.legacy_mapping != model_mapping_rule
                        || policy.legacy_credit != context.remaining_percent
                        || lease.model() != mapped_model
                    {
                        policy.bind_credit_mapping(rule, context.remaining_percent);
                        policy
                            .root
                            .record_credit_mapping(rule, requested_model, &mapped_model);
                        drop(lease);
                        lease = pool
                            .acquire_routed(
                                &mapped_model,
                                estimate,
                                &HashSet::from([account.id.clone()]),
                                &attempted_accounts,
                                &policy,
                            )
                            .await
                            .map_err(ExecuteError::Pool)?;
                    }
                }
                actual_model = lease.model().to_owned();
                model_path.resolve(&actual_model);
                set_payload_model(&mut request_payload, &actual_model);
                tracing::info!(event="upstream.route.reserved",trace_id,
                    service_id = service_id.unwrap_or_default(),
                    account_id = %account.id, requested_model, mapped_model, model = %actual_model,
                    rule = model_mapping_rule.as_deref().unwrap_or("none"),
                    target_group = policy.group.map_or("automatic", |g| g.as_str()),
                        actual_group = lease.group().map_or("tagged", |g| g.as_str()),
                    transfer = lease.transfer_reason().unwrap_or("none"),
                    model_path = %model_path, model_steps = %model_path.log_steps(),
                    "reserved a scheduled Kiro account");
            } else {
                let mut account_model_incompatible = false;
                let mut available_models = Vec::new();
                if let Some(runtime) = pool.get(&account.id).await {
                    if let Some(fallback) = fallback_model.clone() {
                        mapped_model = fallback;
                    } else if let Some(rule) = locked_mapping_rule {
                        mapped_model = model.to_owned();
                        model_mapping_rule = Some(rule.to_owned());
                    } else if let Some(route) = legacy {
                        mapped_model = route.mapped;
                        model_mapping_rule = route.rule;
                        if let Some(rule) = rule {
                            let reason = if rule.max_remaining_credit_percent.is_some() {
                                "credit_mapping"
                            } else {
                                "model_map"
                            };
                            model_path.push(&mapped_model, reason, Some(&rule.name), None);
                        }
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

                    actual_model.clone_from(&mapped_model);
                    if let Some(resolved) = runtime.resolve_model(&actual_model).await {
                        actual_model = resolved;
                        model_path.resolve(&actual_model);
                        set_payload_model(&mut request_payload, &actual_model);
                    } else if runtime.has_model_cache().await {
                        if !default_model.trim().is_empty() {
                            if let Some(resolved) = runtime.resolve_model(default_model).await {
                                actual_model = resolved;
                                model_path.push(
                                    default_model,
                                    "default_model",
                                    None,
                                    Some("model_unavailable"),
                                );
                                model_path.resolve(&actual_model);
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
                            model_path.resolve(&actual_model);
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
                        model_path = %model_path, model_steps = %model_path.log_steps(),
                        available_models = %available_models.join(","),
                        reason,
                        "account cannot serve resolved model"
                    );
                    attempted_accounts.insert(account.id);
                    drop(lease);
                    continue;
                }
            }
            lease
        };
        let live_config = state.config.current();
        if admission.is_some_and(|guard| {
            !guard.classify(
                &live_config,
                lease.group() == Some(crosslane_core::config::AccountGroup::Claude),
            )
        }) {
            return Err(ExecuteError::Pool(if lease.transferred() {
                PoolError::RouteChanged
            } else {
                PoolError::Unavailable("shared_requests_busy".into())
            }));
        }
        if let Some(disabled) = model_path
            .iter()
            .chain([&actual_model, &mapped_model])
            .find(|model| live_config.is_model_disabled(model))
        {
            if lease.transferred() && !policy.root.committed() {
                return Err(ExecuteError::Pool(PoolError::RouteChanged));
            }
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
        if account.is_token_expiring(
            now_secs(),
            state
                .config
                .current()
                .effective_token_refresh_before_expiry(),
        ) && !lease.renewing_usable_token(&account, now_secs())
            && refresh_expiring(state, &lease, &account).await?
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
        request_payload.profile_arn.clone_from(&account.profile_arn);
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
            &lease,
            false,
            &account,
            &request_payload,
            (&mapped_model, &model_path, model_mapping_rule.as_deref()),
            &mut summary_recovery,
            &mut frozen_summary_request,
        )
        .await;
        #[cfg(not(feature = "crs"))]
        let generated = state
            .generate_leased(&lease, &account, &request_payload)
            .await;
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
                    model_path = %model_path, model_steps = %model_path.log_steps(),
                    mapping_rule = model_mapping_rule.as_deref().unwrap_or("none"),
                    endpoint = %response.endpoint.name,
                    redaction_enabled = response.redaction_report().enabled,
                    redaction_triggered = response.redaction_report().triggered,
                    redacted_values = response.redaction_report().redacted_values,
                    redaction_sources = %serde_json::json!(&response.redaction_report().sources),
                    redaction_sources_truncated = response.redaction_report().sources_truncated,
                    "upstream response accepted"
                );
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
            Err(error) if error.is_unsent_route_change() && !policy.root.committed() => {
                if !reselected
                    && !lease.transferred()
                    && lease.group().is_some()
                    && !policy.root.expired()
                {
                    reselected = true;
                    fixed = true;
                    policy.group = lease.group();
                    policy.root.disable_transfer();
                    policy.target = None;
                    attempted_accounts.insert(account.id);
                    continue;
                }
                return Err(ExecuteError::Pool(PoolError::RouteChanged));
            }
            Err(error) if error.is_local_overload() => {
                tracing::warn!(event = "proxy.capacity_exceeded", trace_id,
                    error = %error, "local upstream stream capacity exhausted");
                if lease.protected() {
                    if last_error.is_some() {
                        break;
                    }
                    return Err(ExecuteError::Pool(PoolError::Unavailable(
                        "shared_busy".into(),
                    )));
                }
                return Err(dispatch_error(
                    error,
                    &mapped_model,
                    &actual_model,
                    &model_path,
                    model_mapping_rule,
                    attempt_logs,
                ));
            }
            Err(error)
                if lease.protected()
                    && (!lease.current_identity().await
                        || (lease.transferred() && !error.is_quota())
                        || (error.status != Some(401)
                            && crate::transport::access_restricted(&error.message))
                        || error.status.is_none()) =>
            {
                // Missing HTTP status can mean a lost response to an accepted
                // POST. Model entitlement loss is not a credential failure.
                attempt_logs.push(upstream_attempt_log(
                    attempt + 1,
                    &account,
                    &actual_model,
                    &error,
                ));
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
                    model_path = %model_path, model_steps = %model_path.log_steps(),
                    upstream_status = error.status.unwrap_or_default(),
                    error = %sanitize_error_message(&error.message),
                    "upstream authentication failed; checking credential recovery"
                );
                let mut ban_account = true;
                let refresh = state
                    .refresh_rejected_token(&lease, &account.credentials.access_token)
                    .await;
                if refresh.is_err() || (lease.protected() && config.upstream.max_retries == 0) {
                    // The generation was already rejected. A local timeout or
                    // denied retry must not hide the actual upstream failure.
                    return Err(dispatch_error(
                        error,
                        &mapped_model,
                        &actual_model,
                        &model_path,
                        model_mapping_rule,
                        attempt_logs,
                    ));
                }
                if refresh.is_ok_and(|result| result.is_ok()) {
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
                        &lease,
                        true,
                        &refreshed,
                        &request_payload,
                        (&mapped_model, &model_path, model_mapping_rule.as_deref()),
                        &mut summary_recovery,
                        &mut frozen_summary_request,
                    )
                    .await;
                    #[cfg(not(feature = "crs"))]
                    let generated = state
                        .retry_leased(&lease, &refreshed, &request_payload)
                        .await;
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
                                    if lease.protected() {
                                        error
                                    } else {
                                        retry_error
                                    },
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
                            if lease.protected() {
                                return Err(dispatch_error(
                                    retry_error,
                                    &mapped_model,
                                    &actual_model,
                                    &model_path,
                                    model_mapping_rule,
                                    attempt_logs,
                                ));
                            }
                            last_error = Some(retry_error);
                        }
                    }
                } else {
                    last_error = Some(error);
                }
                // Protected attempts already reject the exact failed token
                // at the transport boundary. A delayed refresh result cannot
                // ban an account which now has a different valid token.
                if ban_account && pool.mark_lease_banned(&lease).await {
                    crate::alerts::emit_token_refresh_failure(
                        state,
                        &account.id,
                        &account_name,
                        "刷新后上游认证仍然失败",
                    );
                } else if !ban_account && !lease.protected() {
                    pool.record_lease_error(&lease).await;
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
                    model_path = %model_path, model_steps = %model_path.log_steps(),
                    upstream_status = error.status.unwrap_or_default(),
                    error = %sanitize_error_message(&error.message),
                    "upstream quota error"
                );
                if lease.transferred() || !config.pool.auto_switch_on_quota_exhausted {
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
                    model_path = %model_path, model_steps = %model_path.log_steps(),
                    upstream_status = error.status.unwrap_or_default(),
                    throttle_error = is_throttle,
                    model_unavailable = is_model_unavailable,
                    error = %sanitize_error_message(&error.message),
                    "upstream model capacity unavailable"
                );
                if !lease.protected() && !is_model_unavailable {
                    pool.record_lease_error(&lease).await;
                }
                last_error = Some(error);
                if allow_model_fallback
                    && !lease.protected()
                    && !fixed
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
                                model_path.push(
                                    &mapped_model,
                                    "upstream_fallback",
                                    None,
                                    Some(if is_model_unavailable {
                                        "model_unavailable"
                                    } else {
                                        "capacity"
                                    }),
                                );
                                model_path.resolve(&actual_model);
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
                                    &lease,
                                    true,
                                    &account,
                                    &request_payload,
                                    (&mapped_model, &model_path, model_mapping_rule.as_deref()),
                                    &mut summary_recovery,
                                    &mut frozen_summary_request,
                                )
                                .await;
                                #[cfg(not(feature = "crs"))]
                                let generated = state
                                    .generate_leased(&lease, &account, &request_payload)
                                    .await;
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
                                            model_path = %model_path, model_steps = %model_path.log_steps(),
                                            endpoint = %response.endpoint.name,
                                            "upstream model fallback succeeded"
                                        );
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
                    model_path = %model_path, model_steps = %model_path.log_steps(),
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
            Err(error)
                if error.is_retriable() && (!lease.protected() || error.status == Some(503)) =>
            {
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
                    model_path = %model_path, model_steps = %model_path.log_steps(),
                    upstream_status = error.status.unwrap_or_default(),
                    error = %sanitize_error_message(&error.message),
                    "retriable upstream request failed"
                );
                if !lease.protected() {
                    pool.record_lease_error(&lease).await;
                }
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
                    model_path = %model_path, model_steps = %model_path.log_steps(),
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
        let protected = lease.protected();
        drop(lease);
        policy.retry = true;
        if attempt + 1 < attempts {
            let exponent = attempt.min(5);
            let base_ms = 200u64.saturating_mul(1u64 << exponent).min(5_000);
            let jitter_ms = rand::thread_rng().gen_range(0..=base_ms / 4);
            let server_delay = last_error
                .as_ref()
                .and_then(crosslane_kiro::KiroError::cooldown_ms)
                .unwrap_or(0);
            // Legacy requests rotate credentials immediately. Protected sends
            // respect the upstream hint within the original local wait budget.
            let backoff_ms = (base_ms + jitter_ms).max(if protected { server_delay } else { 0 });
            tracing::debug!(
                event = "upstream.retry.waiting",
                trace_id,
                attempt = attempt + 1,
                backoff_ms,
                upstream_retry_after_ms = server_delay,
                "waiting before upstream retry"
            );
            let delay = std::time::Duration::from_millis(backoff_ms);
            if protected
                && policy
                    .root
                    .remaining()
                    .is_some_and(|remaining| remaining <= delay)
            {
                break;
            }
            if policy
                .root
                .run_wait(tokio::time::sleep(delay))
                .await
                .is_err()
            {
                break;
            }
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
                        &frozen.route,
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
                        .generate_at_endpoint_isolated_with_client_leased(
                            &lease,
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
                        if error.endpoint == "isolated-endpoint-policy"
                            || (lease.protected() && error.is_local_overload()) =>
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
                        if error.is_auth() && !lease.protected() {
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
                                recovery_pool.record_lease_error(&lease).await;
                            } else if recovery_pool.mark_lease_banned(&lease).await {
                                crate::alerts::emit_token_refresh_failure(
                                    state,
                                    &account.id,
                                    account.display_name(),
                                    "上游认证失败且没有可用刷新凭据",
                                );
                            }
                        } else if !lease.protected()
                            && !error.is_quota()
                            && !error.is_request_rejection()
                            && !error.is_local_overload()
                            && !error.is_model_temporarily_unavailable()
                        {
                            recovery_pool.record_lease_error(&lease).await;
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
            model_path = %model_path, model_steps = %model_path.log_steps(),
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
            model_path = %model_path, model_steps = %model_path.log_steps(),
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
