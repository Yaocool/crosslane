use std::sync::Arc;
use std::time::Instant;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use crosslane_core::config::{Config, ProxyServiceConfig};
use crosslane_core::provider::{ProviderId, ProviderModel, ProviderProtocol};
use crosslane_provider::{ProviderError, ProviderErrorKind, ProviderRequest, ProviderResponseBody};
use crosslane_translate::model::{
    first_routing_mapping, map_model_for_provider, map_routing_model,
    resolve_model_with_family_fallback, ModelMappingContext, ModelRoute,
};
use futures::StreamExt;
use serde_json::Value;

use super::usage_envelope::UsageEnvelope;
use super::{ApiError, ErrorFormat, RequestDiagnostics, RequestLog, ServiceHttpState};
use crate::meter::{AuthenticatedApiKey, CreditReservation, ProviderBilling, UsageRecord};
use crate::state::{AdmissionGuard, AppState};

#[derive(Clone)]
pub(super) struct SelectedProviderRoute {
    pub provider_id: ProviderId,
    pub provider_kind: String,
    pub original_model: String,
    pub upstream_model: String,
    pub mapping_rule: Option<String>,
    /// A provider-aware rule already selected this Kiro model. The legacy
    /// executor must not draw or apply the rule a second time.
    pub lock_kiro_mapping: bool,
    /// The Kiro side of a mixed rule has already drawn its local target.
    /// Keep its unqualified source for authorization across policy reloads.
    pub kiro_mapping_source: Option<String>,
    pub enable_model_fallback: bool,
    /// An actual search owns its Kiro continuation and must fail without fallback.
    pub web_search_operation: bool,
    pub failover_timeout_ms: u64,
    pub body: Bytes,
    pub automatic: bool,
    pub account_pool: Option<ProxyServiceConfig>,
    pub continuation_account: Option<String>,
    pub account_ids: Option<Arc<std::collections::HashSet<String>>>,
}

pub(super) fn request_provider_hint(
    config: &Config,
    service: &ProxyServiceConfig,
    body: &[u8],
) -> String {
    let default_provider = config.default_provider_for_service(service);
    let model = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    model
        .as_deref()
        .and_then(|model| model.split_once('/').map(|(provider, _)| provider))
        .filter(|provider| {
            config
                .effective_providers()
                .iter()
                .any(|candidate| candidate.id == *provider)
        })
        .unwrap_or(default_provider)
        .to_owned()
}

/// Resolves an explicit `provider/model` prefix or the service default, then
/// applies the provider-scoped mapping engine and both authorization layers.
pub(super) fn select_provider_route(
    config: &Config,
    service: &ProxyServiceConfig,
    authenticated_key: Option<&AuthenticatedApiKey>,
    body: &Bytes,
    format: ErrorFormat,
    original_only: bool,
    capacity_scope: bool,
) -> Result<SelectedProviderRoute, ApiError> {
    let default_provider = config.default_provider_for_service(service);
    let mut value: Value = serde_json::from_slice(body).map_err(|_| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "Invalid JSON in request body",
            format,
        )
        .with_provider_id(default_provider)
    })?;
    let object = value.as_object_mut().ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
            format,
        )
        .with_provider_id(default_provider)
    })?;
    let original_model = object
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ApiError::new(StatusCode::BAD_REQUEST, "model is required", format)
                .with_provider_id(default_provider)
        })?
        .trim()
        .to_owned();
    if original_model.is_empty() {
        return Err(
            ApiError::new(StatusCode::BAD_REQUEST, "model must not be empty", format)
                .with_provider_id(default_provider),
        );
    }

    let providers = config.effective_providers();
    let explicit = original_model.split_once('/').and_then(|(prefix, model)| {
        providers
            .iter()
            .any(|provider| provider.id == prefix)
            .then_some((prefix, model))
    });
    let (initial_provider, unqualified_model) =
        explicit.unwrap_or((default_provider, original_model.as_str()));
    ensure_model_enabled(config, unqualified_model, format)?;
    authorize_provider(config, service, authenticated_key, initial_provider, format)?;
    // The second provider parser below is for configured mapping targets.
    // A nested client prefix must never turn an unknown source into a model
    // authorized for conditional failover or an explicit group mapping.
    if initial_provider == "kiro"
        && explicit.is_some()
        && config
            .pool
            .untagged
            .as_ref()
            .is_some_and(|cfg| cfg.executing())
        && unqualified_model
            .split_once('/')
            .is_some_and(|(prefix, _)| providers.iter().any(|candidate| candidate.id == prefix))
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "Only one provider prefix is allowed for Kiro models",
            format,
        )
        .with_provider_id(initial_provider));
    }
    let provider = providers
        .iter()
        .find(|provider| provider.id == initial_provider)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("unknown provider {initial_provider}"),
                format,
            )
            .with_provider_id(initial_provider)
        })?;
    if !provider.enabled {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("provider {} is disabled", provider.id),
            format,
        )
        .with_provider_id(initial_provider));
    }

    // The compatibility Kiro executor still applies its mapping after account
    // selection so quota-scoped rules retain their exact historical behavior.
    // Do not even sample the shared mapping engine for Kiro unless a rule can
    // leave this provider; pure Kiro load-balancing must be evaluated exactly
    // once by the legacy account-aware path.
    let has_cross_provider_rule = config.model_mapping.iter().any(|rule| {
        rule.enabled
            && rule.matches_service(Some(&service.id))
            && (if rule.providers.is_empty() {
                initial_provider == "kiro"
            } else {
                rule.providers
                    .iter()
                    .any(|provider| provider == initial_provider)
            })
            && rule.target_models.iter().any(|target| {
                target.split_once('/').is_some_and(|(target_provider, _)| {
                    target_provider != initial_provider
                        && providers
                            .iter()
                            .any(|provider| provider.id == target_provider)
                })
            })
    });
    // New provider adapters use the shared provider-aware engine here.
    let context = ModelMappingContext {
        provider_id: initial_provider,
        service_id: Some(&service.id),
        api_key_id: authenticated_key.map(|key| key.id.as_str()),
        remaining_percent: None,
    };
    let capacity = capacity_scope
        && initial_provider == "kiro"
        && (explicit.is_some() || config.allowed_providers_for_service(service) == ["kiro"]);
    let grouped = provider.kind == "kiro"
        && has_cross_provider_rule
        && config
            .pool
            .untagged
            .as_ref()
            .is_some_and(|cfg| cfg.executing())
        && first_routing_mapping(unqualified_model, config, context, true, capacity)
            .is_some_and(|index| config.model_mapping[index].target_account_group.is_some());
    let mut route = if provider.kind == "kiro" && has_cross_provider_rule && !grouped {
        let mut candidate = map_routing_model(unqualified_model, config, context, capacity);
        let crosses_provider = candidate.mapped.split_once('/').is_some_and(|(target, _)| {
            target != initial_provider && providers.iter().any(|provider| provider.id == target)
        });
        let rule_can_cross_provider = candidate.rule_index.is_some_and(|index| {
            config.model_mapping[index]
                .target_models
                .iter()
                .any(|target| {
                    target.split_once('/').is_some_and(|(target_provider, _)| {
                        target_provider != initial_provider
                            && providers
                                .iter()
                                .any(|provider| provider.id == target_provider)
                    })
                })
        });
        if crosses_provider || rule_can_cross_provider {
            if let Some(index) = candidate.rule_index.filter(|_| original_only) {
                let target = super::kiro_route::original_target(
                    config,
                    &config.model_mapping[index],
                    unqualified_model,
                    format,
                )?;
                candidate.mapped = target.strip_prefix("kiro/").unwrap_or(target).to_owned();
            }
            candidate
        } else {
            ModelRoute {
                original: unqualified_model.into(),
                mapped: unqualified_model.into(),
                rule: None,
                rule_index: None,
            }
        }
    } else if provider.kind == "kiro" {
        ModelRoute {
            original: unqualified_model.into(),
            mapped: unqualified_model.into(),
            rule: None,
            rule_index: None,
        }
    } else {
        map_model_for_provider(
            unqualified_model,
            &config.model_mapping,
            context,
            &provider.routing.default_model_id,
        )
    };
    // The n=1 children of a Kiro chat batch re-enter this selector for
    // authentication. A mixed-provider rule is consumed here, before the
    // ordinary Kiro mapping code can freeze its draw.
    if let Some(rule) = route.rule_index.map(|index| &config.model_mapping[index]) {
        if rule.kind == "loadbalance"
            && has_cross_provider_rule
            && config
                .pool
                .untagged
                .as_ref()
                .is_some_and(|cfg| cfg.executing())
        {
            let root = crosslane_pool::RequestBudget::default();
            let frozen = root.freeze_mapping(rule, &route.mapped);
            let weights = rule
                .weights
                .as_ref()
                .filter(|w| w.len() == rule.target_models.len());
            let valid = frozen == route.mapped
                || rule
                    .target_models
                    .iter()
                    .enumerate()
                    .any(|(index, target)| {
                        let local = target
                            .split_once('/')
                            .filter(|(prefix, _)| *prefix == initial_provider)
                            .map_or(target.as_str(), |(_, id)| id);
                        local == frozen
                            && (rule.target_models.len() == 1
                                || weights.is_none_or(|w| w[index] > 0))
                    });
            if !valid || (original_only && frozen != route.mapped) {
                return Err(super::upstream_error(
                    super::ExecuteError::Pool(crosslane_pool::PoolError::RouteChanged),
                    format,
                ));
            }
            route.mapped = frozen;
        }
    }
    let direct = route
        .rule_index
        .map(|i| &config.model_mapping[i])
        .filter(|rule| rule.kind == "direct");
    if let Some(rule) = direct {
        authorize_model(
            authenticated_key,
            initial_provider,
            crosslane_translate::model::strip_discovery_prefix(unqualified_model),
            format,
        )?;
        if original_only {
            super::kiro_route::original_target(config, rule, unqualified_model, format)?;
        }
    }
    let mut selected_provider = initial_provider;
    let mut upstream_model = route.mapped.as_str();
    if let Some((target_provider, target_model)) = route.mapped.split_once('/') {
        if providers
            .iter()
            .any(|provider| provider.id == target_provider)
        {
            if target_provider != initial_provider
                && !provider.routing.allow_cross_provider_fallback
            {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "model mapping {} crosses from {} to {} but cross-provider routing is disabled",
                        route.rule.as_deref().unwrap_or("<unnamed>"),
                        initial_provider,
                        target_provider
                    ),
                    format,
                )
                .with_provider_id(initial_provider));
            }
            // A cross-provider draw leaves the Kiro executor before its
            // normal source authorization. The new winner must not bypass it.
            if direct.is_none() && capacity && target_provider != initial_provider {
                authorize_model(
                    authenticated_key,
                    initial_provider,
                    crosslane_translate::model::strip_discovery_prefix(unqualified_model),
                    format,
                )?;
            }
            selected_provider = target_provider;
            upstream_model = target_model;
            authorize_provider(
                config,
                service,
                authenticated_key,
                selected_provider,
                format,
            )?;
        }
    }
    let selected = providers
        .iter()
        .find(|provider| provider.id == selected_provider)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("unknown provider {selected_provider}"),
                format,
            )
            .with_provider_id(selected_provider)
        })?;
    ensure_model_enabled(config, upstream_model, format)?;
    // Kiro resolves after account selection; Copilot resolves against its live
    // catalog before execution. Authorize their final wire models in those
    // paths; other adapters finish routing here.
    if direct.is_some() || !matches!(selected.kind.as_str(), "kiro" | "copilot") {
        authorize_model(authenticated_key, selected_provider, upstream_model, format)?;
    }
    if !selected.enabled {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("provider {} is disabled", selected.id),
            format,
        )
        .with_provider_id(selected_provider));
    }
    let lock_kiro_mapping = selected.kind == "kiro"
        && (selected_provider != initial_provider
            || route.rule_index.is_some_and(|index| {
                config.model_mapping[index]
                    .target_models
                    .iter()
                    .any(|target| {
                        target.split_once('/').is_some_and(|(target_provider, _)| {
                            target_provider != initial_provider
                                && providers
                                    .iter()
                                    .any(|provider| provider.id == target_provider)
                        })
                    })
            }));
    object.insert("model".into(), Value::String(upstream_model.to_owned()));
    let body = serde_json::to_vec(&value)
        .map(Bytes::from)
        .map_err(|error| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to serialize routed request: {error}"),
                format,
            )
            .with_provider_id(selected_provider)
        })?;
    Ok(SelectedProviderRoute {
        provider_id: ProviderId::parse(selected_provider).map_err(|error| {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, error.to_string(), format)
                .with_provider_id(selected_provider)
        })?,
        provider_kind: selected.kind.clone(),
        upstream_model: upstream_model.to_owned(),
        mapping_rule: route.rule,
        lock_kiro_mapping,
        kiro_mapping_source: (lock_kiro_mapping && selected_provider == initial_provider)
            .then_some(route.original),
        original_model,
        enable_model_fallback: direct.is_none() && selected.routing.enable_model_fallback,
        web_search_operation: false,
        failover_timeout_ms: selected.routing.failover_timeout_ms,
        body,
        automatic: false,
        account_pool: None,
        continuation_account: None,
        account_ids: None,
    })
}

pub(super) fn ensure_model_enabled(
    config: &Config,
    model: &str,
    format: ErrorFormat,
) -> Result<(), ApiError> {
    let unqualified = config.unqualified_model(model);
    if config.models.is_disabled(unqualified) {
        let mut error = ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("model_disabled: model {unqualified} is globally disabled"),
            format,
        );
        error.log_context.mapped_model = unqualified.to_owned();
        error.error_code = "model_disabled";
        error.error_stage = "model_policy";
        return Err(error);
    }
    Ok(())
}

fn resolve_copilot_route(
    route: &mut SelectedProviderRoute,
    models: &[ProviderModel],
    config: &Config,
    authenticated_key: Option<&AuthenticatedApiKey>,
    format: ErrorFormat,
) -> Result<(), ApiError> {
    let available = models
        .iter()
        .map(|model| model.id.clone())
        .collect::<Vec<_>>();
    let resolved = resolve_model_with_family_fallback(
        &route.upstream_model,
        &available,
        route.enable_model_fallback,
    )
    .ok_or_else(|| {
        let mut error = ApiError::new(
            StatusCode::BAD_REQUEST,
            format!(
                "model_not_available: model {} has no unambiguous match in provider {}'s catalog",
                route.upstream_model, route.provider_id
            ),
            format,
        )
        .with_provider_id(route.provider_id.as_str());
        error.error_code = "model_not_available";
        error.error_stage = "model_resolution";
        error
    })?;
    ensure_model_enabled(config, &resolved, format)?;
    authorize_model(
        authenticated_key,
        route.provider_id.as_str(),
        &resolved,
        format,
    )?;
    let mut value: Value = serde_json::from_slice(&route.body).map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to decode routed request: {error}"),
            format,
        )
    })?;
    value["model"] = Value::String(resolved.clone());
    route.body = serde_json::to_vec(&value)
        .map(Bytes::from)
        .map_err(|error| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to serialize resolved request: {error}"),
                format,
            )
        })?;
    route.upstream_model = resolved;
    Ok(())
}

pub(super) fn authorize_provider(
    config: &Config,
    service: &ProxyServiceConfig,
    authenticated_key: Option<&AuthenticatedApiKey>,
    provider_id: &str,
    format: ErrorFormat,
) -> Result<(), ApiError> {
    let service_allowed = config.allowed_providers_for_service(service);
    let key_allowed = authenticated_key.map_or_else(
        || service_allowed.clone(),
        |key| effective_scope(&key.allowed_providers),
    );
    if !service_allowed.contains(&provider_id) || !key_allowed.contains(&provider_id) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!("provider {provider_id} is not allowed for this service and API key"),
            format,
        )
        .with_provider_id(provider_id));
    }
    Ok(())
}

pub(super) fn authorize_model(
    authenticated_key: Option<&AuthenticatedApiKey>,
    provider_id: &str,
    model: &str,
    format: ErrorFormat,
) -> Result<(), ApiError> {
    let Some(key) = authenticated_key else {
        return Ok(());
    };
    if key.allowed_models.is_empty() {
        return Ok(());
    }
    let qualified = format!("{provider_id}/{model}");
    if super::model_is_allowed(&key.allowed_models, provider_id, model) {
        Ok(())
    } else {
        let mut error = ApiError::new(
            StatusCode::FORBIDDEN,
            format!("model {qualified} is not allowed for this API key"),
            format,
        )
        .with_provider_id(provider_id);
        error.log_context.mapped_model = model.to_owned();
        Err(error)
    }
}

fn effective_scope(values: &[String]) -> Vec<&str> {
    if values.is_empty() {
        vec!["kiro"]
    } else {
        values.iter().map(String::as_str).collect()
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_provider(
    service: ServiceHttpState,
    mut route: SelectedProviderRoute,
    protocol: ProviderProtocol,
    path: String,
    headers: HeaderMap,
    trace_id: String,
    authenticated_key: Option<AuthenticatedApiKey>,
    connection_guard: AdmissionGuard,
    admission_guard: AdmissionGuard,
    format: ErrorFormat,
    count_tokens: bool,
    client_context: crosslane_core::client_context::ClientContext,
) -> Result<Response, ApiError> {
    let started = Instant::now();
    if !admission_guard.classify(&service.app.config.current(), false) {
        return Err(ApiError::overloaded(format).with_provider_id(route.provider_id.as_str()));
    }
    let omit_chat_usage = protocol == ProviderProtocol::OpenAiChat
        && super::super::chat_usage::requested_omission(&route.body);
    let api_key_id = authenticated_key.as_ref().map(|key| key.id.clone());
    let user_agent = super::logged_user_agent(&headers);
    let error_provider = route.provider_id.to_string();
    let stores_response = protocol == ProviderProtocol::OpenAiResponses
        && super::super::client_context::stores_response(&route.body);
    let session_owner = super::super::responses::ResponsesSessionOwner::new(
        service.service.id.clone(),
        api_key_id.clone(),
    );
    let adapter = service
        .app
        .providers
        .registry()
        .get(&route.provider_id)
        .await
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("provider {} is not registered", route.provider_id),
                format,
            )
            .with_provider_id(&error_provider)
        })?;
    if route.provider_kind == "copilot" && !route.automatic {
        let config = service.app.config.current();
        if config
            .pool
            .untagged
            .as_ref()
            .is_some_and(|cfg| cfg.executing())
            && super::kiro_route::requires_original(&headers)
        {
            route.enable_model_fallback = false;
        }
        let models = adapter.models(false).await.map_err(|error| {
            provider_api_error(
                error,
                format,
                &error_provider,
                &route.original_model,
                &route.upstream_model,
                route.mapping_rule.as_deref(),
            )
        })?;
        resolve_copilot_route(
            &mut route,
            &models,
            &service.app.config.current(),
            authenticated_key.as_ref(),
            format,
        )?;
    }
    let reservation = service
        .app
        .meter
        .reserve(api_key_id.as_deref(), 0.0)
        .map_err(|error| super::meter_error(error, format).with_provider_id(&error_provider))?;
    let request = ProviderRequest {
        protocol,
        model: route.upstream_model.clone(),
        original_model: Some(
            service
                .app
                .config
                .current()
                .unqualified_model(&route.original_model)
                .to_owned(),
        ),
        path: path.clone(),
        headers,
        body: route.body,
        trace_id: trace_id.clone(),
        service_id: service.service.id.clone(),
        continuation_account: route.continuation_account,
        account_pool: Some(
            route
                .account_pool
                .clone()
                .unwrap_or_else(|| service.current_service()),
        ),
        api_key_id: api_key_id.clone(),
        client_context: client_context.clone(),
    };
    let error_model = route.upstream_model.clone();
    let error_original_model = route.original_model.clone();
    let error_mapping_rule = route.mapping_rule.clone();
    #[cfg(feature = "crs")]
    let result =
        super::super::crs::execute_with_effort_recovery(&adapter, request, count_tokens).await;
    #[cfg(not(feature = "crs"))]
    let result = if count_tokens {
        adapter.count_tokens(request).await
    } else {
        adapter.execute(request).await
    };
    let mut response = result.map_err(|error| {
        provider_api_error(
            error,
            format,
            &error_provider,
            &error_original_model,
            &error_model,
            error_mapping_rule.as_deref(),
        )
    })?;
    // Native adapters stream JSON bodies too. Inspect a bounded JSON response
    // before exposing its HTTP 200, so a protocol error can still fail over.
    // Larger responses keep streaming with their original bytes and permit.
    if route.automatic
        && response.status.is_success()
        && response
            .headers
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("application/json"))
    {
        response.body = inspect_json_response(response.body)
            .await
            .map_err(|error| {
                provider_api_error(
                    error,
                    format,
                    &error_provider,
                    &error_original_model,
                    &error_model,
                    error_mapping_rule.as_deref(),
                )
            })?;
    }
    let state = Arc::clone(&service.app);
    let metadata = ProviderRequestMetadata {
        provider_id: route.provider_id.to_string(),
        original_model: route.original_model,
        model: route.upstream_model,
        mapping_rule: route.mapping_rule,
        account_id: response.account_id.clone().unwrap_or_default(),
        path,
        trace_id: trace_id.clone(),
        request_id: response
            .upstream_request_id
            .clone()
            .unwrap_or_else(|| trace_id.clone()),
        user_agent,
        status: response.status.as_u16(),
        started,
        api_key_id,
        client_context,
        session_owner,
        stores_response,
    };
    // Failed attempts in an automatic route are recorded by the coordinator,
    // not as additional client requests. Keep pinned-provider responses intact.
    let protocol_error = if route.automatic && response.status.is_success() {
        match &response.body {
            ProviderResponseBody::Full(bytes) => {
                let usage = ProviderUsage::from_bytes(bytes);
                // A protocol failure may be retried on another provider and
                // never reach the normal request accounting path below.
                if usage.error.is_some() && !count_tokens {
                    usage.report_model_failure(&state, &metadata);
                }
                usage.error
            }
            _ => None,
        }
    } else {
        None
    };
    if route.automatic
        && (super::provider_balance::failover_status(response.status) || protocol_error.is_some())
    {
        let mut error = provider_api_error(
            ProviderError::new(
                crosslane_provider::ProviderErrorKind::Upstream,
                if protocol_error.is_some() {
                    StatusCode::BAD_GATEWAY
                } else {
                    response.status
                },
                protocol_error.unwrap_or_else(|| {
                    format!(
                        "provider {} returned HTTP {}",
                        route.provider_id,
                        response.status.as_u16()
                    )
                }),
            ),
            format,
            &error_provider,
            &error_original_model,
            &error_model,
            error_mapping_rule.as_deref(),
        );
        error.account_error = true;
        error.log_context.account_id = metadata.account_id.clone();
        #[cfg(feature = "crs")]
        if crate::stats::RequestStatsAttempt::current().is_some_and(|attempt| {
            attempt.matches_request(&state.stats, &metadata.trace_id, &metadata.path)
        }) {
            // A JSON protocol error may still carry real usage or a native
            // supplier bill. Settle the already buffered observation before
            // failover rejects this candidate's client-request accounting.
            if let ProviderResponseBody::Full(bytes) = &response.body {
                let usage = ProviderUsage::from_bytes_for_protocol(bytes, protocol);
                if usage.reported || usage.billing.is_some() {
                    record_provider_request(
                        &state,
                        &metadata,
                        usage,
                        Some(error.message.to_string()),
                        reservation,
                    )
                    .await;
                }
            }
        }
        if !count_tokens && !response.status.is_success() {
            state
                .model_alerts
                .rejected_attempt(
                    &metadata.provider_id,
                    &metadata.account_id,
                    &metadata.model,
                    response.body,
                )
                .await;
        }
        return Err(error);
    }
    let status = response.status;
    let is_sse = response
        .headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"));
    let omit_chat_usage = omit_chat_usage && is_sse;
    #[cfg(feature = "crs")]
    let observe_claude = protocol == ProviderProtocol::ClaudeMessages
        && status.is_success()
        && response
            .headers
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"));
    let mut builder = Response::builder().status(status);
    for (name, value) in &response.headers {
        if omit_chat_usage && name == axum::http::header::CONTENT_LENGTH {
            continue;
        }
        builder = builder.header(name, value);
    }
    if let Ok(value) = HeaderValue::from_str(&metadata.request_id) {
        builder = builder.header("request-id", value);
    }
    let body = match response.body {
        ProviderResponseBody::Full(bytes) => {
            let usage = if is_sse {
                let mut scanner = ProviderUsageScanner::for_protocol(protocol);
                scanner.push(&bytes);
                scanner.finish()
            } else {
                ProviderUsage::from_bytes_for_protocol(&bytes, protocol)
            };
            let filtered = if omit_chat_usage {
                let mut filter = super::super::chat_usage::ChatUsageFilter::default();
                filter.push(&bytes).map(|mut output| {
                    output.extend(filter.finish());
                    Bytes::from(output)
                })
            } else {
                Ok(bytes)
            };
            record_provider_request(
                &state,
                &metadata,
                usage,
                filtered.as_ref().err().map(|message| (*message).to_owned()),
                reservation,
            )
            .await;
            let bytes = filtered.map_err(|message| {
                ApiError::new(StatusCode::BAD_GATEWAY, message, format)
                    .with_provider_id(&error_provider)
            })?;
            drop((connection_guard, admission_guard));
            Body::from(bytes)
        }
        ProviderResponseBody::Stream(mut upstream) => {
            let mut finalizer = ProviderStreamFinalizer {
                state: Arc::clone(&state),
                metadata: metadata.clone(),
                usage: ProviderUsageScanner::for_protocol(protocol),
                #[cfg(feature = "crs")]
                claude: observe_claude.then(super::super::crs::ClaudeStreamState::default),
                reservation: Some(reservation),
                failure: None,
                #[cfg(feature = "crs")]
                stats_attempt: crate::stats::RequestStatsAttempt::current(),
            };
            let stream = async_stream::stream! {
                let _connection_guard = connection_guard;
                let _admission_guard = admission_guard;
                let mut stream_error = None;
                let mut chat_usage_filter = omit_chat_usage.then(super::super::chat_usage::ChatUsageFilter::default);
                while let Some(chunk) = upstream.next().await {
                    match chunk {
                        Ok(bytes) => {
                            let usage = &mut finalizer.usage;
                            usage.push(&bytes);
                            // Persist attribution before the completed event
                            // reaches the client: it can immediately issue a
                            // continuation without waiting for transport EOF.
                            remember_provider_client_context(&state, &metadata, &mut usage.usage, metadata.status);
                            #[cfg(feature = "crs")]
                            if let Some(claude) = finalizer.claude.as_mut() { claude.push(&bytes); }
                            let bytes = if let Some(filter) = chat_usage_filter.as_mut() {
                                match filter.push(&bytes) {
                                    Ok(output) => Bytes::from(output),
                                    Err(message) => {
                                        stream_error = Some(message.to_owned());
                                        finalizer.failure = stream_error.clone();
                                        yield Err(ProviderError::new(ProviderErrorKind::Upstream, StatusCode::BAD_GATEWAY, message));
                                        break;
                                    }
                                }
                            } else { bytes };
                            if !bytes.is_empty() { yield Ok::<_, ProviderError>(bytes); }
                        },
                        Err(error) => {
                            stream_error = Some(error.to_string());
                            finalizer.failure = stream_error.clone();
                            yield Err(error);
                            break;
                        }
                    }
                }
                if stream_error.is_none() {
                    if let Some(filter) = chat_usage_filter.as_mut() {
                        let output = filter.finish();
                        if !output.is_empty() { yield Ok::<_, ProviderError>(Bytes::from(output)); }
                    }
                }
                #[cfg(feature = "crs")]
                if stream_error.is_none() && finalizer.claude.as_ref().is_some_and(super::super::crs::ClaudeStreamState::incomplete) {
                    stream_error = Some("upstream event stream ended before message completion".into());
                }
                if let Some(task) = finalizer.finish(stream_error) { let _ = task.await; }
            };
            Body::from_stream(stream)
        }
    };
    builder.body(body).map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to construct provider response: {error}"),
            format,
        )
        .with_provider_id(&error_provider)
    })
}

async fn inspect_json_response(
    body: ProviderResponseBody,
) -> Result<ProviderResponseBody, ProviderError> {
    const INSPECTION_LIMIT: usize = 1024 * 1024;
    let ProviderResponseBody::Stream(mut upstream) = body else {
        return Ok(body);
    };
    let mut buffered = Vec::new();
    while let Some(chunk) = upstream.next().await {
        let bytes = chunk?;
        if buffered.len().saturating_add(bytes.len()) > INSPECTION_LIMIT {
            let stream = async_stream::try_stream! {
                if !buffered.is_empty() {
                    yield Bytes::from(buffered);
                }
                yield bytes;
                while let Some(chunk) = upstream.next().await {
                    yield chunk?;
                }
            };
            return Ok(ProviderResponseBody::Stream(Box::pin(stream)));
        }
        buffered.extend_from_slice(&bytes);
    }
    Ok(ProviderResponseBody::Full(Bytes::from(buffered)))
}

#[derive(Clone)]
struct ProviderRequestMetadata {
    provider_id: String,
    original_model: String,
    model: String,
    mapping_rule: Option<String>,
    account_id: String,
    path: String,
    trace_id: String,
    request_id: String,
    user_agent: String,
    status: u16,
    started: Instant,
    api_key_id: Option<String>,
    client_context: crosslane_core::client_context::ClientContext,
    session_owner: super::super::responses::ResponsesSessionOwner,
    stores_response: bool,
}

/// Body cancellation can drop an async generator at any yield. Keep ownership
/// of its reservation outside that generator and transfer final persistence to
/// a task exactly once, with the usage observed before the last yield.
struct ProviderStreamFinalizer {
    state: Arc<AppState>,
    metadata: ProviderRequestMetadata,
    usage: ProviderUsageScanner,
    #[cfg(feature = "crs")]
    claude: Option<super::super::crs::ClaudeStreamState>,
    reservation: Option<CreditReservation>,
    failure: Option<String>,
    #[cfg(feature = "crs")]
    stats_attempt: Option<Arc<crate::stats::RequestStatsAttempt>>,
}

impl ProviderStreamFinalizer {
    fn finish(&mut self, error: Option<String>) -> Option<tokio::task::JoinHandle<()>> {
        let reservation = self.reservation.take()?;
        let state = Arc::clone(&self.state);
        let metadata = self.metadata.clone();
        let usage = std::mem::take(&mut self.usage).finish();
        let error = self.failure.take().or(error);
        let record = async move {
            record_provider_request(&state, &metadata, usage, error, reservation).await;
        };
        #[cfg(feature = "crs")]
        let record = crate::stats::RequestStatsAttempt::scope(self.stats_attempt.clone(), record);
        Some(self.state.provider_finalizers.spawn(record))
    }
}

impl Drop for ProviderStreamFinalizer {
    fn drop(&mut self) {
        if self.reservation.is_some() && tokio::runtime::Handle::try_current().is_ok() {
            let error = self
                .usage
                .usage
                .error
                .is_none()
                .then(|| "downstream cancelled before transport completion".into());
            self.finish(error);
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ProviderUsage {
    reported: bool,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    uncached_input_tokens: Option<u64>,
    reasoning_tokens: u64,
    billing: Option<ProviderBilling>,
    error: Option<String>,
    model_unavailable: bool,
    completed_response_id: Option<String>,
}

impl ProviderUsage {
    fn report_model_failure(&self, state: &AppState, metadata: &ProviderRequestMetadata) {
        if self.model_unavailable {
            state.model_alerts.unavailable(
                &metadata.provider_id,
                &metadata.account_id,
                &metadata.model,
            );
        }
    }

    fn from_bytes(bytes: &[u8]) -> Self {
        serde_json::from_slice::<Value>(bytes)
            .ok()
            .map_or_else(Self::default, |value| Self::from_value(&value))
    }

    fn from_value(value: &Value) -> Self {
        Self::from_value_for_protocol(value, None)
    }

    fn from_bytes_for_protocol(bytes: &[u8], protocol: ProviderProtocol) -> Self {
        serde_json::from_slice::<Value>(bytes)
            .ok()
            .map_or_else(Self::default, |value| {
                Self::from_value_for_protocol(&value, Some(protocol))
            })
    }

    fn from_value_for_protocol(value: &Value, protocol: Option<ProviderProtocol>) -> Self {
        // Local token estimates are returned to the caller, but are not
        // provider-reported generation usage.
        if value.get("estimated").and_then(Value::as_bool) == Some(true) {
            return Self::default();
        }
        let error = provider_response_error(value);
        let model_unavailable = crate::alerts::model_error_response(value, error.as_deref());
        let mut usage = Self {
            model_unavailable,
            billing: copilot_billing(value),
            error,
            completed_response_id: completed_response_id(value),
            ..Self::default()
        };
        if [
            value.get("crosslane_usage_source"),
            value.pointer("/message/crosslane_usage_source"),
            value.pointer("/response/crosslane_usage_source"),
        ]
        .into_iter()
        .flatten()
        .any(|source| source == "unreported")
        {
            return usage;
        }
        let uncached_input = protocol == Some(ProviderProtocol::ClaudeMessages);
        usage.merge_object(value, uncached_input);
        for candidate in [
            value.get("usage"),
            value.pointer("/message/usage"),
            value.pointer("/response/usage"),
        ]
        .into_iter()
        .flatten()
        .filter(|candidate| candidate.is_object())
        {
            usage.reported = true;
            usage.merge_object(candidate, uncached_input);
        }
        usage
    }

    fn merge_object(&mut self, value: &Value, uncached_input: bool) {
        if uncached_input {
            if let Some(tokens) = value.get("input_tokens").and_then(Value::as_u64) {
                self.uncached_input_tokens = Some(tokens);
            }
        }
        let number = |names: &[&str]| {
            names
                .iter()
                .find_map(|name| value.get(name).and_then(Value::as_u64))
        };
        if let Some(tokens) = number(&["input_tokens", "prompt_tokens"]) {
            self.reported = true;
            self.input_tokens = self.input_tokens.max(tokens);
        }
        if let Some(tokens) = number(&["output_tokens", "completion_tokens"]) {
            self.reported = true;
            self.output_tokens = self.output_tokens.max(tokens);
        }
        if let Some(tokens) = number(&[
            "cache_read_input_tokens",
            "cache_read_tokens",
            "cached_tokens",
        ]) {
            self.reported = true;
            self.cache_read_tokens = self.cache_read_tokens.max(tokens);
        }
        if let Some(tokens) = number(&["cache_creation_input_tokens", "cache_write_tokens"]) {
            self.reported = true;
            self.cache_write_tokens = self.cache_write_tokens.max(tokens);
        }
        if let Some(tokens) = number(&["reasoning_tokens"]) {
            self.reported = true;
            self.reasoning_tokens = self.reasoning_tokens.max(tokens);
        }
        for details in [
            value.get("input_tokens_details"),
            value.get("prompt_tokens_details"),
        ]
        .into_iter()
        .flatten()
        .filter(|details| details.is_object())
        {
            if let Some(tokens) = details.get("cached_tokens").and_then(Value::as_u64) {
                self.reported = true;
                self.cache_read_tokens = self.cache_read_tokens.max(tokens);
            }
            if let Some(tokens) = details.get("cache_write_tokens").and_then(Value::as_u64) {
                self.reported = true;
                self.cache_write_tokens = self.cache_write_tokens.max(tokens);
            }
        }
        if let Some(details) = value
            .get("output_tokens_details")
            .or_else(|| value.get("completion_tokens_details"))
        {
            if let Some(tokens) = details.get("reasoning_tokens").and_then(Value::as_u64) {
                self.reported = true;
                self.reasoning_tokens = self.reasoning_tokens.max(tokens);
            }
        }
        self.normalize_input();
    }

    fn merge(&mut self, other: Self) {
        self.model_unavailable |= other.model_unavailable;
        self.reported |= other.reported;
        self.input_tokens = self.input_tokens.max(other.input_tokens);
        self.output_tokens = self.output_tokens.max(other.output_tokens);
        self.cache_read_tokens = self.cache_read_tokens.max(other.cache_read_tokens);
        self.cache_write_tokens = self.cache_write_tokens.max(other.cache_write_tokens);
        if let Some(tokens) = other.uncached_input_tokens {
            self.uncached_input_tokens =
                Some(self.uncached_input_tokens.unwrap_or_default().max(tokens));
        }
        self.normalize_input();
        self.reasoning_tokens = self.reasoning_tokens.max(other.reasoning_tokens);
        if other.billing.is_some() {
            self.billing = other.billing;
        }
        if other.error.is_some() {
            self.error = other.error;
        }
        if other.completed_response_id.is_some() {
            self.completed_response_id = other.completed_response_id;
        }
    }

    fn normalize_input(&mut self) {
        if let Some(uncached) = self.uncached_input_tokens {
            self.input_tokens = self.input_tokens.max(
                uncached
                    .saturating_add(self.cache_read_tokens)
                    .saturating_add(self.cache_write_tokens),
            );
        }
    }
}

fn completed_response_id(value: &Value) -> Option<String> {
    let response = value.get("response").unwrap_or(value);
    if response.get("store").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    if !matches!(
        response.get("status").and_then(Value::as_str),
        Some("completed" | "incomplete")
    ) {
        return None;
    }
    let id = response.get("id")?.as_str()?;
    (!id.is_empty() && id.len() <= 256).then(|| id.to_owned())
}

fn provider_response_error(value: &Value) -> Option<String> {
    let error = value
        .get("error")
        .or_else(|| value.pointer("/response/error"))
        .filter(|error| !error.is_null());
    let failed = matches!(
        value.get("type").and_then(Value::as_str),
        Some("error" | "response.failed")
    ) || value.get("status").and_then(Value::as_str) == Some("failed");
    if error.is_none() && !failed {
        return None;
    }
    Some(
        error
            .and_then(|error| {
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| error.as_str())
            })
            .or_else(|| value.get("message").and_then(Value::as_str))
            .unwrap_or("upstream returned a protocol error")
            .to_owned(),
    )
}

fn copilot_billing(value: &Value) -> Option<ProviderBilling> {
    let raw = value
        .get("copilot_usage")
        .or_else(|| value.pointer("/response/copilot_usage"))?
        .as_object()?;
    let raw = Value::Object(raw.clone());
    Some(ProviderBilling {
        schema_version: 1,
        source: "copilot_usage".into(),
        unit: raw
            .get("total_nano_aiu")
            .is_some()
            .then(|| "nano_aiu".into()),
        amount: raw.get("total_nano_aiu").and_then(Value::as_u64),
        raw,
    })
}

#[derive(Default)]
pub(super) struct ProviderUsageScanner {
    protocol: Option<ProviderProtocol>,
    envelope: UsageEnvelope,
    // JSON starts with an object/array. Otherwise consume SSE framing,
    // retaining only the data field of each line, even across chunk splits.
    json: bool,
    sse: bool,
    prefix_len: usize,
    skip_lf: bool,
    usage: ProviderUsage,
}

impl ProviderUsageScanner {
    fn for_protocol(protocol: ProviderProtocol) -> Self {
        Self {
            protocol: Some(protocol),
            ..Self::default()
        }
    }

    pub(super) fn push(&mut self, bytes: &[u8]) {
        const DATA: &[u8] = b"data:";
        for &byte in bytes {
            if !self.sse && !self.json {
                if byte.is_ascii_whitespace() {
                    continue;
                }
                self.json = matches!(byte, b'{' | b'[');
                self.sse = !self.json;
            }
            if self.json {
                self.envelope.push(byte);
                continue;
            }
            if std::mem::take(&mut self.skip_lf) && byte == b'\n' {
                continue;
            }
            if matches!(byte, b'\r' | b'\n') {
                self.skip_lf = byte == b'\r';
                if self.prefix_len == 0 {
                    self.consume_event();
                }
                self.prefix_len = 0;
            } else if self.prefix_len == DATA.len() {
                self.envelope.push(byte);
            } else if DATA.get(self.prefix_len) == Some(&byte) {
                self.prefix_len += 1;
                if self.prefix_len == DATA.len() && !self.envelope.is_empty() {
                    // Compatible servers sometimes omit the blank separator.
                    // Join incomplete JSON across multiple data fields.
                    if let Some(value) = self.envelope.value() {
                        self.merge_event(&value);
                    } else {
                        self.envelope.push(b'\n');
                    }
                }
            } else {
                self.prefix_len = DATA.len() + 1;
            }
        }
    }

    fn merge_event(&mut self, value: &Value) {
        self.usage
            .merge(ProviderUsage::from_value_for_protocol(value, self.protocol));
        self.envelope = UsageEnvelope::default();
    }

    fn consume_event(&mut self) {
        if let Some(value) = self.envelope.value() {
            self.merge_event(&value);
        } else {
            self.envelope = UsageEnvelope::default();
        }
    }

    fn finish(mut self) -> ProviderUsage {
        self.consume_event();
        self.usage
    }

    pub(super) fn failed(self) -> bool {
        self.finish().error.is_some()
    }
}

fn remember_provider_client_context(
    state: &AppState,
    metadata: &ProviderRequestMetadata,
    usage: &mut ProviderUsage,
    status: u16,
) {
    if metadata.stores_response && (200..300).contains(&status) && usage.error.is_none() {
        if let Some(response_id) = usage.completed_response_id.take() {
            state.response_client_contexts.insert(
                metadata.session_owner.clone(),
                metadata.provider_id.clone(),
                response_id,
                metadata.account_id.clone(),
                metadata.client_context.clone(),
            );
        }
    }
}

async fn record_provider_request(
    state: &Arc<AppState>,
    metadata: &ProviderRequestMetadata,
    mut usage: ProviderUsage,
    stream_error: Option<String>,
    reservation: CreditReservation,
) {
    if !metadata.path.ends_with("/count_tokens") && !metadata.account_id.is_empty() {
        if usage.model_unavailable {
            usage.report_model_failure(state, metadata);
        } else if (200..300).contains(&metadata.status)
            && stream_error.is_none()
            && usage.error.is_none()
        {
            state.model_alerts.success(
                &metadata.provider_id,
                &metadata.account_id,
                &metadata.model,
            );
        }
    }
    let stream_error = stream_error.or_else(|| usage.error.take());
    let status =
        if stream_error.as_deref() == Some("downstream cancelled before transport completion") {
            499
        } else if stream_error.is_some() && metadata.status < 400 {
            502
        } else {
            metadata.status
        };
    remember_provider_client_context(state, metadata, &mut usage, status);
    if let Err(error) = reservation
        .settle(UsageRecord {
            timestamp: crate::meter::now_secs(),
            provider_id: metadata.provider_id.clone(),
            account_id: (!metadata.account_id.is_empty()).then(|| metadata.account_id.clone()),
            model: metadata.model.clone(),
            original_model: Some(metadata.original_model.clone()),
            kiro_model: None,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            credits: 0.0,
            cache_read_tokens: Some(usage.cache_read_tokens),
            cache_write_tokens: Some(usage.cache_write_tokens),
            reasoning_tokens: Some(usage.reasoning_tokens),
            token_usage_source: if usage.reported {
                "provider"
            } else {
                "unreported"
            }
            .into(),
            provider_billing: usage.billing,
            path: metadata.path.clone(),
        })
        .await
    {
        tracing::error!(
            provider_id = %metadata.provider_id,
            api_key_id = metadata.api_key_id.as_deref().unwrap_or("anonymous"),
            user_agent = %metadata.user_agent,
            %error,
            "failed to persist provider usage"
        );
    }
    let model_path = crate::model_path::ModelPath::provider(
        &metadata.original_model,
        &format!("{}/{}", metadata.provider_id, metadata.model),
        metadata.mapping_rule.as_deref(),
    );
    state.stats.record(RequestLog {
        timestamp: crate::meter::now_secs(),
        trace_id: metadata.trace_id.clone(),
        request_id: metadata.request_id.clone(),
        path: metadata.path.clone(),
        user_agent: metadata.user_agent.clone(),
        provider_id: metadata.provider_id.clone(),
        model: metadata.model.clone(),
        original_model: metadata.original_model.clone(),
        kiro_model: if metadata.provider_id == "kiro" {
            metadata.model.clone()
        } else {
            String::new()
        },
        account_id: format!("{}/{}", metadata.provider_id, metadata.account_id),
        account_name: metadata.account_id.clone(),
        endpoint: metadata.provider_id.clone(),
        model_path: model_path.ids(),
        model_steps: model_path.clone(),
        model_mapping_rule: metadata.mapping_rule.clone(),
        attempts: Vec::new(),
        duration_ms: metadata.started.elapsed().as_millis() as u64,
        status,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        credits: 0.0,
        error: stream_error.or_else(|| {
            (metadata.status >= 400).then(|| format!("provider returned HTTP {}", metadata.status))
        }),
        diagnostics: RequestDiagnostics {
            client_context: Some(metadata.client_context.clone()),
            client_status: status,
            upstream_status: Some(metadata.status),
            error_stage: if status >= 400 {
                "provider_upstream".into()
            } else {
                String::new()
            },
            ..RequestDiagnostics::default()
        },
    });
    tracing::info!(
        event = "proxy.response.completed",
        trace_id = %metadata.trace_id,
        request_id = %metadata.request_id,
        provider_id = %metadata.provider_id,
        account_id = %metadata.account_id,
        model = %metadata.model,
        model_path = %model_path, model_steps = %model_path.log_steps(),
        http_status = status,
        input_tokens = usage.input_tokens,
        output_tokens = usage.output_tokens,
        duration_ms = metadata.started.elapsed().as_millis() as u64,
        "provider response completed"
    );
}

fn provider_api_error(
    error: ProviderError,
    format: ErrorFormat,
    provider_id: &str,
    original_model: &str,
    model: &str,
    mapping_rule: Option<&str>,
) -> ApiError {
    let upstream_failure = matches!(
        error.kind,
        crosslane_provider::ProviderErrorKind::Authentication
            | crosslane_provider::ProviderErrorKind::Authorization
            | crosslane_provider::ProviderErrorKind::RateLimited
            | crosslane_provider::ProviderErrorKind::Unavailable
            | crosslane_provider::ProviderErrorKind::Transport
            | crosslane_provider::ProviderErrorKind::Upstream
    );
    let upstream_status = error.status;
    let mut api = ApiError::new(upstream_status, error.message, format);
    if upstream_failure {
        api.error_stage = "upstream_dispatch";
    }
    api.retry_after = error.retryable;
    api.account_error = error.account_error;
    api.upstream_status = Some(upstream_status.as_u16());
    if error.kind == crosslane_provider::ProviderErrorKind::Overloaded {
        api.error_code = "server_overloaded";
        api.error_stage = "admission";
        api.upstream_status = None;
    }
    #[cfg(feature = "crs")]
    if format == ErrorFormat::Claude
        && matches!(
            upstream_status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        )
    {
        api.error_code = "upstream_authentication_failed";
    }
    if error.upstream_code.as_deref() == Some("model_disabled") {
        api.error_code = "model_disabled";
        api.error_stage = "model_policy";
        api.upstream_status = None;
    }
    api.log_context.provider_id = provider_id.into();
    api.log_context.endpoint = provider_id.into();
    api.log_context.mapped_model = model.into();
    api.log_context.model_path = crate::model_path::ModelPath::provider(
        original_model,
        &format!("{provider_id}/{model}"),
        mapping_rule,
    );
    api.log_context.model_mapping_rule = mapping_rule.map(str::to_owned);
    api
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "crs")]
    fn provider_test_metadata(trace_id: &str) -> ProviderRequestMetadata {
        ProviderRequestMetadata {
            provider_id: "copilot".into(),
            original_model: "model".into(),
            model: "model".into(),
            mapping_rule: None,
            account_id: "fixture".into(),
            path: "/v1/messages".into(),
            trace_id: trace_id.into(),
            request_id: trace_id.into(),
            user_agent: "test".into(),
            status: 200,
            started: Instant::now(),
            api_key_id: None,
            client_context: Default::default(),
            session_owner: super::super::super::responses::ResponsesSessionOwner::new(
                "svc".into(),
                None,
            ),
            stores_response: false,
        }
    }

    #[cfg(feature = "crs")]
    #[tokio::test]
    async fn rejected_native_attempt_keeps_reported_billing_without_a_second_client_log() {
        let (_directory, state) = super::super::super::tests::test_state(Config::default()).await;
        let stats_attempt = crate::stats::RequestStatsAttempt::new(
            Arc::clone(&state.stats),
            "rejected",
            "/v1/messages",
        );
        stats_attempt.reject();
        let mut guard = ProviderStreamFinalizer {
            state: Arc::clone(&state),
            metadata: provider_test_metadata("rejected"),
            usage: ProviderUsageScanner::default(),
            claude: None,
            reservation: Some(state.meter.reserve(None, 0.0).unwrap()),
            stats_attempt: Some(stats_attempt),
            failure: None,
        };
        guard.usage.push(b"data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":3},\"copilot_usage\":{\"total_nano_aiu\":42}}\n\n");
        guard
            .finish(Some("candidate failed before content".into()))
            .unwrap()
            .await
            .unwrap();
        drop(guard);
        let snapshot = state.stats.snapshot(None);
        assert_eq!(snapshot.total.requests, 0);
        assert_eq!(snapshot.total.input_tokens, 7);
        assert_eq!(snapshot.total.output_tokens, 3);
        assert!(snapshot.recent_requests.is_empty());
        assert_eq!(
            state
                .meter
                .account_aiu_usage("copilot", "fixture")
                .unwrap()
                .total_nano_aiu,
            42
        );
    }

    #[cfg(feature = "crs")]
    #[tokio::test]
    async fn cancelled_or_finished_provider_stream_is_recorded_exactly_once() {
        let (_directory, state) = super::super::super::tests::test_state(Config::default()).await;
        for outcome in ["cancelled", "failed", "completed"] {
            let metadata = provider_test_metadata(outcome);
            let stats_attempt = crate::stats::RequestStatsAttempt::new(
                Arc::clone(&state.stats),
                outcome,
                "/v1/messages",
            );
            stats_attempt.select();
            let mut guard = ProviderStreamFinalizer {
                state: Arc::clone(&state),
                metadata,
                usage: ProviderUsageScanner::default(),
                claude: None,
                reservation: Some(state.meter.reserve(None, 0.0).unwrap()),
                stats_attempt: Some(stats_attempt),
                failure: (outcome == "failed")
                    .then(|| "original upstream transport failure".into()),
            };
            guard.usage.push(b"data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":3}}\n\n");
            if outcome == "completed" {
                guard.finish(None).unwrap().await.unwrap();
            }
            drop(guard);
            for _ in 0..100 {
                if state
                    .stats
                    .snapshot(None)
                    .recent_requests
                    .iter()
                    .any(|row| row.trace_id == outcome)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
            let rows: Vec<_> = state
                .stats
                .snapshot(None)
                .recent_requests
                .into_iter()
                .filter(|row| row.trace_id == outcome)
                .collect();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].input_tokens, 7);
            assert_eq!(rows[0].output_tokens, 3);
            assert_eq!(
                rows[0].status,
                match outcome {
                    "cancelled" => 499,
                    "failed" => 502,
                    _ => 200,
                }
            );
            if outcome == "failed" {
                assert_eq!(
                    rows[0].error.as_deref(),
                    Some("original upstream transport failure")
                );
            }
        }
    }
    use crosslane_core::config::ProviderConfig;

    #[tokio::test]
    async fn json_inspection_preserves_large_responses_and_transport_failures() {
        let pieces = vec![
            Bytes::from(vec![b'a'; 800_000]),
            Bytes::from(vec![b'b'; 800_000]),
            Bytes::from_static(b"tail"),
        ];
        let expected = pieces.concat();
        let upstream = futures::stream::iter(pieces.into_iter().map(Ok));
        let body = inspect_json_response(ProviderResponseBody::Stream(Box::pin(upstream)))
            .await
            .unwrap();
        let ProviderResponseBody::Stream(mut body) = body else {
            panic!("large responses must retain bounded streaming");
        };
        let mut actual = Vec::new();
        while let Some(chunk) = body.next().await {
            actual.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(actual, expected);

        let upstream = futures::stream::iter([
            Ok(Bytes::from_static(b"{\"error\":")),
            Err(ProviderError::new(
                crosslane_provider::ProviderErrorKind::Transport,
                StatusCode::BAD_GATEWAY,
                "connection lost",
            )),
        ]);
        let result = inspect_json_response(ProviderResponseBody::Stream(Box::pin(upstream))).await;
        assert!(matches!(result, Err(error) if error.status == StatusCode::BAD_GATEWAY));
    }

    #[cfg(feature = "crs")]
    #[test]
    fn crs_preserves_supplier_errors_without_http_status_mapping() {
        use crosslane_provider::ProviderErrorKind;

        let opaque = provider_api_error(
            ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                StatusCode::BAD_REQUEST,
                "Internal Server Error",
            ),
            ErrorFormat::Claude,
            "copilot",
            "model",
            "model",
            None,
        );
        assert_eq!(opaque.status, StatusCode::BAD_REQUEST);
        assert_eq!(opaque.error_code, "invalid_request");
        assert_eq!(opaque.upstream_status, Some(400));

        let actionable = provider_api_error(
            ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                StatusCode::BAD_REQUEST,
                "prompt is too long: 200001 tokens > 200000",
            ),
            ErrorFormat::Claude,
            "copilot",
            "model",
            "model",
            None,
        );
        assert_eq!(actionable.status, StatusCode::BAD_REQUEST);
    }

    fn service() -> ProxyServiceConfig {
        ProxyServiceConfig {
            web_search_provider: None,
            crs_relay: None,
            id: "svc".into(),
            name: "svc".into(),
            host: "127.0.0.1".into(),
            port: 5580,
            enabled: true,
            skip_user_agent_check: true,
            api_key_ids: vec!["ak".into()],
            default_provider: "copilot".into(),
            allowed_providers: vec!["kiro".into(), "copilot".into()],
            created_at: 0,
            account_tag: None,
            account_ids: Vec::new(),
            excluded_account_ids: Vec::new(),
        }
    }

    fn config() -> Config {
        Config {
            provider: vec![
                ProviderConfig::default(),
                ProviderConfig {
                    id: "copilot".into(),
                    kind: "copilot".into(),
                    enabled: true,
                    ..ProviderConfig::default()
                },
            ],
            ..Config::default()
        }
    }

    #[test]
    fn explicit_prefix_and_scoped_mapping_select_provider() {
        let mut config = config();
        config
            .model_mapping
            .push(crosslane_core::config::ModelMappingRule {
                name: "fast".into(),
                enabled: true,
                kind: "alias".into(),
                source_models: vec!["team-fast".into()],
                target_models: vec!["gpt-test".into()],
                target_account_group: None,
                providers: vec!["copilot".into()],
                service_ids: vec![],
                excluded_service_ids: vec![],
                priority: 0,
                weights: None,
                max_remaining_credit_percent: None,
                api_key_ids: None,
                schedule: None,
            });
        let key = AuthenticatedApiKey {
            id: "ak".into(),
            skip_user_agent_check: true,
            allowed_providers: vec!["copilot".into()],
            allowed_models: vec!["copilot/*".into()],
        };
        let route = select_provider_route(
            &config,
            &service(),
            Some(&key),
            &Bytes::from_static(br#"{"model":"copilot/team-fast"}"#),
            ErrorFormat::OpenAi,
            false,
            false,
        )
        .unwrap_or_else(|_| panic!("provider route should resolve"));
        assert_eq!(route.provider_id.as_str(), "copilot");
        assert_eq!(route.upstream_model, "gpt-test");
        assert_eq!(route.mapping_rule.as_deref(), Some("fast"));
    }

    #[test]
    fn key_provider_scope_cannot_be_bypassed_by_model_prefix() {
        let key = AuthenticatedApiKey {
            id: "ak".into(),
            skip_user_agent_check: true,
            allowed_providers: vec!["kiro".into()],
            allowed_models: Vec::new(),
        };
        assert!(select_provider_route(
            &config(),
            &service(),
            Some(&key),
            &Bytes::from_static(br#"{"model":"copilot/gpt-test"}"#),
            ErrorFormat::OpenAi,
            false,
            false,
        )
        .is_err());
    }

    #[test]
    fn kiro_model_scope_is_deferred_until_account_aware_resolution() {
        let key = AuthenticatedApiKey {
            id: "ak".into(),
            skip_user_agent_check: true,
            allowed_providers: vec!["kiro".into()],
            allowed_models: vec!["kiro/claude-sonnet-*".into()],
        };
        let mut service = service();
        service.default_provider = "kiro".into();
        let route = select_provider_route(
            &config(),
            &service,
            Some(&key),
            &Bytes::from_static(br#"{"model":"team-sonnet"}"#),
            ErrorFormat::Claude,
            false,
            false,
        )
        .unwrap_or_else(|_| panic!("Kiro authorization must wait for final model resolution"));
        assert_eq!(route.upstream_model, "team-sonnet");
        assert!(super::super::model_is_allowed(
            &key.allowed_models,
            "kiro",
            "claude-sonnet-4-6"
        ));
        assert!(!super::super::model_is_allowed(
            &key.allowed_models,
            "kiro",
            "claude-opus-4-6"
        ));
    }

    #[test]
    fn explicitly_enabled_cross_provider_mapping_rechecks_target_permissions() {
        let mut config = config();
        config.provider[0].routing.allow_cross_provider_fallback = true;
        config
            .model_mapping
            .push(crosslane_core::config::ModelMappingRule {
                name: "kiro-to-copilot".into(),
                source_models: vec!["team-copilot".into()],
                target_models: vec!["copilot/gpt-test".into()],
                providers: vec!["kiro".into()],
                ..crosslane_core::config::ModelMappingRule::default()
            });
        let key = AuthenticatedApiKey {
            id: "ak".into(),
            skip_user_agent_check: true,
            allowed_providers: vec!["kiro".into(), "copilot".into()],
            allowed_models: vec!["copilot/gpt-*".into()],
        };
        let mut service = service();
        service.default_provider = "kiro".into();
        let route = match select_provider_route(
            &config,
            &service,
            Some(&key),
            &Bytes::from_static(br#"{"model":"team-copilot"}"#),
            ErrorFormat::OpenAi,
            false,
            false,
        ) {
            Ok(route) => route,
            Err(_) => panic!("explicitly allowed cross-provider route should resolve"),
        };
        assert_eq!(route.provider_id.as_str(), "copilot");
        assert_eq!(route.upstream_model, "gpt-test");

        let denied = AuthenticatedApiKey {
            allowed_providers: vec!["kiro".into()],
            ..key
        };
        assert!(select_provider_route(
            &config,
            &service,
            Some(&denied),
            &Bytes::from_static(br#"{"model":"team-copilot"}"#),
            ErrorFormat::OpenAi,
            false,
            false,
        )
        .is_err());
    }

    #[test]
    fn direct_provider_change_requires_source_and_target_permissions() {
        let mut config = config();
        config.provider[0].routing.allow_cross_provider_fallback = true;
        config
            .model_mapping
            .push(crosslane_core::config::ModelMappingRule {
                name: "force".into(),
                kind: "direct".into(),
                source_models: vec!["claude*".into()],
                target_models: vec!["copilot/gpt-test".into()],
                ..Default::default()
            });
        let mut key = AuthenticatedApiKey {
            id: "ak".into(),
            skip_user_agent_check: true,
            allowed_providers: vec!["kiro".into(), "copilot".into()],
            allowed_models: vec!["copilot/gpt-*".into()],
        };
        let select = |key: &AuthenticatedApiKey, strict| {
            select_provider_route(
                &config,
                &service(),
                Some(key),
                &Bytes::from_static(br#"{"model":"kiro/claude-opus-5"}"#),
                ErrorFormat::OpenAi,
                strict,
                false,
            )
        };
        assert!(select(&key, false).is_err());
        key.allowed_models.push("kiro/claude*".into());
        assert!(select(&key, true).is_err());
        let selected = select(&key, false).ok().unwrap();
        assert!(!selected.enable_model_fallback);
        key.allowed_models.remove(0);
        assert!(select(&key, false).is_err());
    }

    #[test]
    fn strict_mixed_mapping_cannot_draw_a_different_model_or_force_a_disabled_target() {
        let mut config = config();
        config.provider[0].routing.allow_cross_provider_fallback = true;
        config
            .model_mapping
            .push(crosslane_core::config::ModelMappingRule {
                name: "mixed".into(),
                kind: "loadbalance".into(),
                source_models: vec!["claude-sonnet-4-6".into()],
                target_models: vec!["kiro/claude-sonnet-4.6".into(), "copilot/gpt-test".into()],
                providers: vec!["kiro".into()],
                weights: Some(vec![1, u32::MAX]),
                ..Default::default()
            });
        let select = |config: &Config| {
            select_provider_route(
                config,
                &service(),
                None,
                &Bytes::from_static(br#"{"model":"kiro/claude-sonnet-4-6"}"#),
                ErrorFormat::OpenAi,
                true,
                false,
            )
        };
        let route = select(&config).unwrap_or_else(|_| panic!("configured equivalent model"));
        assert_eq!(route.provider_id.as_str(), "kiro");
        assert_eq!(route.upstream_model, "claude-sonnet-4.6");
        config.model_mapping.last_mut().unwrap().weights = Some(vec![0, 1]);
        assert!(select(&config).is_err());
    }

    #[test]
    fn mixed_cross_provider_mapping_locks_a_locally_selected_kiro_target() {
        let mut config = config();
        config.provider[0].routing.allow_cross_provider_fallback = true;
        config
            .model_mapping
            .push(crosslane_core::config::ModelMappingRule {
                name: "mixed".into(),
                kind: "loadbalance".into(),
                source_models: vec!["team-mixed".into()],
                target_models: vec!["kiro/claude-sonnet-test".into(), "copilot/gpt-test".into()],
                providers: vec!["kiro".into()],
                weights: Some(vec![1, 0]),
                ..crosslane_core::config::ModelMappingRule::default()
            });
        let key = AuthenticatedApiKey {
            id: "ak".into(),
            skip_user_agent_check: true,
            allowed_providers: vec!["kiro".into(), "copilot".into()],
            allowed_models: Vec::new(),
        };
        let mut service = service();
        service.default_provider = "kiro".into();

        let route = select_provider_route(
            &config,
            &service,
            Some(&key),
            &Bytes::from_static(br#"{"model":"kiro/team-mixed"}"#),
            ErrorFormat::OpenAi,
            false,
            false,
        )
        .unwrap_or_else(|_| panic!("the local weighted target should resolve"));

        assert_eq!(route.provider_id.as_str(), "kiro");
        assert_eq!(route.upstream_model, "claude-sonnet-test");
        assert!(route.lock_kiro_mapping);
        assert_eq!(route.mapping_rule.as_deref(), Some("mixed"));
        assert_eq!(route.kiro_mapping_source.as_deref(), Some("team-mixed"));
    }

    #[tokio::test]
    async fn mixed_provider_draw_is_frozen_across_internal_children() {
        use crosslane_core::config::{ModelMappingRule, UntaggedConfig, UntaggedMode};
        let mut config = config();
        config.pool.untagged = Some(UntaggedConfig {
            mode: UntaggedMode::Enforce,
            ..Default::default()
        });
        config.provider[0].routing.allow_cross_provider_fallback = true;
        config.model_mapping.push(ModelMappingRule {
            name: "mixed".into(),
            kind: "loadbalance".into(),
            source_models: vec!["team-mixed".into()],
            target_models: vec!["kiro/claude-sonnet-test".into(), "copilot/gpt-test".into()],
            providers: vec!["kiro".into()],
            weights: Some(vec![1, 0]),
            ..Default::default()
        });
        let service = service();
        let draw = |config: &Config, n| {
            let body = serde_json::json!({"model":"kiro/team-mixed","n":n});
            select_provider_route(
                config,
                &service,
                None,
                &Bytes::from(body.to_string()),
                ErrorFormat::OpenAi,
                false,
                false,
            )
        };
        let root = crosslane_pool::RequestBudget::new();
        root.clone()
            .scope(async {
                let first = draw(&config, 2).unwrap_or_else(|_| panic!("initial Kiro target"));
                assert_eq!(first.provider_kind, "kiro");
                root.disable_transfer();
                config.model_mapping[0].weights = Some(vec![1, 1]);
                for _ in 0..8 {
                    let child =
                        draw(&config, 1).unwrap_or_else(|_| panic!("expected the same target"));
                    assert_eq!(child.provider_kind, "kiro");
                    assert_eq!(child.upstream_model, first.upstream_model);
                }
                config.model_mapping[0].weights = Some(vec![0, 1]);
                assert!(
                    matches!(draw(&config, 1), Err(error) if error.error_code == "route_changed")
                );
            })
            .await;
        let independent = draw(&config, 1).unwrap_or_else(|_| panic!("independent request"));
        assert_eq!(independent.provider_kind, "copilot");
    }

    #[test]
    fn cross_provider_mapping_into_kiro_is_locked_before_legacy_execution() {
        let mut config = config();
        config.provider[1].routing.allow_cross_provider_fallback = true;
        config
            .model_mapping
            .push(crosslane_core::config::ModelMappingRule {
                name: "copilot-to-kiro".into(),
                source_models: vec!["team-kiro".into()],
                target_models: vec!["kiro/claude-sonnet-test".into()],
                providers: vec!["copilot".into()],
                ..crosslane_core::config::ModelMappingRule::default()
            });
        let key = AuthenticatedApiKey {
            id: "ak".into(),
            skip_user_agent_check: true,
            allowed_providers: vec!["kiro".into(), "copilot".into()],
            allowed_models: Vec::new(),
        };

        let route = select_provider_route(
            &config,
            &service(),
            Some(&key),
            &Bytes::from_static(br#"{"model":"team-kiro"}"#),
            ErrorFormat::OpenAi,
            false,
            false,
        )
        .unwrap_or_else(|_| panic!("cross-provider Kiro target should resolve"));

        assert_eq!(route.provider_id.as_str(), "kiro");
        assert_eq!(route.upstream_model, "claude-sonnet-test");
        assert!(route.lock_kiro_mapping);
        assert_eq!(route.mapping_rule.as_deref(), Some("copilot-to-kiro"));
        assert!(route.kiro_mapping_source.is_none());
    }

    #[test]
    fn legacy_kiro_route_remains_unlocked_and_unqualified() {
        let mut config = Config::default();
        config
            .model_mapping
            .push(crosslane_core::config::ModelMappingRule {
                name: "legacy-local".into(),
                kind: "loadbalance".into(),
                source_models: vec!["claude-sonnet-test".into()],
                target_models: vec!["claude-sonnet-4.6".into(), "claude-sonnet-4.5".into()],
                providers: vec!["kiro".into()],
                weights: Some(vec![1, 1]),
                ..crosslane_core::config::ModelMappingRule::default()
            });
        let service = ProxyServiceConfig {
            web_search_provider: None,
            crs_relay: None,
            id: "legacy".into(),
            name: "legacy".into(),
            host: "127.0.0.1".into(),
            port: 5580,
            enabled: true,
            skip_user_agent_check: true,
            api_key_ids: Vec::new(),
            default_provider: String::new(),
            allowed_providers: Vec::new(),
            created_at: 0,
            account_tag: None,
            account_ids: Vec::new(),
            excluded_account_ids: Vec::new(),
        };

        let route = select_provider_route(
            &config,
            &service,
            None,
            &Bytes::from_static(br#"{"model":"claude-sonnet-test"}"#),
            ErrorFormat::Claude,
            false,
            false,
        )
        .unwrap_or_else(|_| panic!("legacy Kiro route"));

        assert_eq!(route.provider_id.as_str(), "kiro");
        assert_eq!(route.original_model, "claude-sonnet-test");
        assert_eq!(route.upstream_model, "claude-sonnet-test");
        assert!(!route.lock_kiro_mapping);
        assert!(route.mapping_rule.is_none());
    }

    #[test]
    fn json_business_objects_cannot_override_the_envelope_usage() {
        let body = br#"{
            "content": [{"type":"tool_use","input":{"records":[
                {"usage":{"input_tokens":999999,"cache_read_input_tokens":888888}}
            ]}}],
            "usage":{"input_tokens":300,"output_tokens":20,"cache_read_input_tokens":600,"cache_creation_input_tokens":100}
        }"#;
        let mut scanner = ProviderUsageScanner::for_protocol(ProviderProtocol::ClaudeMessages);
        for byte in body {
            scanner.push(&[*byte]);
        }
        let usage = scanner.finish();
        assert_eq!(usage.input_tokens, 1000);
        assert_eq!(usage.cache_read_tokens, 600);
        assert_eq!(usage.cache_write_tokens, 100);
    }

    #[test]
    fn messages_accounting_includes_cache_once_across_split_and_repeated_events() {
        let value = serde_json::json!({"usage":{"input_tokens":300,"output_tokens":20,
            "cache_read_input_tokens":600,"cache_creation_input_tokens":100}});
        let full = ProviderUsage::from_bytes_for_protocol(
            &serde_json::to_vec(&value).unwrap(),
            ProviderProtocol::ClaudeMessages,
        );
        assert_eq!(full.input_tokens, 1000);
        let mut scanner = ProviderUsageScanner::for_protocol(ProviderProtocol::ClaudeMessages);
        let events = [
            serde_json::json!({"input_tokens":300}),
            serde_json::json!({"cache_read_input_tokens":600}),
            serde_json::json!({"cache_creation_input_tokens":100}),
            serde_json::json!({"output_tokens":20}),
        ];
        for event in events.iter().chain(events.iter()) {
            scanner.push(format!("data: {}\n\n", serde_json::json!({"usage":event})).as_bytes());
        }
        let usage = scanner.finish();
        assert_eq!(usage.input_tokens, 1000);
        assert_eq!(usage.output_tokens, 20);
        assert_eq!(usage.cache_read_tokens, 600);
        assert_eq!(usage.cache_write_tokens, 100);

        let value = serde_json::json!({"usage":{"input_tokens":1000,"output_tokens":20,
            "input_tokens_details":{"cached_tokens":600,"cache_write_tokens":100}}});
        let full = ProviderUsage::from_bytes_for_protocol(
            &serde_json::to_vec(&value).unwrap(),
            ProviderProtocol::OpenAiResponses,
        );
        assert_eq!(
            full.input_tokens, 1000,
            "OpenAI input already includes caches"
        );
    }

    #[test]
    fn large_json_and_sse_keep_usage_without_counting_generated_content() {
        let generated = r#"\" ] } { "usage":{"input_tokens":999} 中文"#.repeat(5000);
        let value = serde_json::json!({
            "choices":[{"message":{"content":generated}},[{"usage":{"output_tokens":999}}]],
            "padding":generated,
            "usage":{"prompt_tokens":30,"completion_tokens":11},
            "copilot_usage":{"total_nano_aiu":5000}
        });
        for body in [
            value.to_string(),
            format!("data: {value}\r\n\r\ndata: [DONE]\n\n"),
        ] {
            let mut scanner = ProviderUsageScanner::default();
            for bytes in body.as_bytes().chunks(173) {
                scanner.push(bytes);
            }
            let usage = scanner.finish();
            assert_eq!((usage.input_tokens, usage.output_tokens), (30, 11));
            assert_eq!(usage.billing.unwrap().amount, Some(5000));
            assert!(usage.error.is_none());
        }
    }

    #[test]
    fn usage_scanner_handles_cr_only_events_and_pretty_json_bodies() {
        let expected = serde_json::json!({"usage":{"input_tokens":100,"output_tokens":20,
            "input_tokens_details":{"cached_tokens":60,"cache_write_tokens":10}}});
        for body in [
            format!("data: {expected}\r\rdata: [DONE]\r\r"),
            serde_json::to_string_pretty(&expected).unwrap(),
        ] {
            let mut scanner = ProviderUsageScanner::default();
            for byte in body.bytes() {
                scanner.push(&[byte]);
            }
            let usage = scanner.finish();
            assert!(usage.reported);
            assert_eq!(usage.input_tokens, 100);
            assert_eq!(usage.output_tokens, 20);
            assert_eq!(usage.cache_read_tokens, 60);
            assert_eq!(usage.cache_write_tokens, 10);
        }
    }

    #[test]
    fn usage_scanner_keeps_nested_openai_cache_reads_and_writes() {
        for details_field in ["prompt_tokens_details", "input_tokens_details"] {
            let mut usage = serde_json::json!({"input_tokens":100,"output_tokens":20,"input_tokens_details":null});
            usage[details_field] = serde_json::json!({"cached_tokens":60,"cache_write_tokens":10});
            let mut scanner = ProviderUsageScanner::default();
            let frame = format!("data: {}\n\n", serde_json::json!({"usage":usage}));
            for byte in frame.bytes() {
                scanner.push(&[byte]);
            }
            let usage = scanner.finish();
            assert!(usage.reported);
            assert_eq!(usage.input_tokens, 100);
            assert_eq!(usage.output_tokens, 20);
            assert_eq!(usage.cache_read_tokens, 60);
            assert_eq!(usage.cache_write_tokens, 10);
        }
    }

    #[test]
    fn usage_scanner_handles_split_openai_and_anthropic_sse_events() {
        let mut scanner = ProviderUsageScanner::default();
        scanner.push(b"data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":12,\"cache_read_input_tokens\":3}}}\n");
        scanner.push(b"data: {\"type\":\"message_delta\",\"usage\":{\"output_");
        scanner.push(b"tokens\":7}}\n");
        scanner.push(b"data: {\"usage\":{\"prompt_tokens\":15,\"completion_tokens\":9,\"completion_tokens_details\":{\"reasoning_tokens\":2}}}\n\n");
        let usage = scanner.finish();
        assert!(usage.reported);
        assert_eq!(usage.input_tokens, 15);
        assert_eq!(usage.output_tokens, 9);
        assert_eq!(usage.cache_read_tokens, 3);
        assert_eq!(usage.reasoning_tokens, 2);
    }

    #[test]
    fn usage_scanner_handles_crlf_multiline_events_and_reported_zeroes() {
        let mut scanner = ProviderUsageScanner::default();
        scanner.push(b": keepalive\r\ndata: {\"usage\":{\r\n");
        scanner.push(b"data: \"prompt_tokens\":0,\"completion_tokens\":0}}\r\n\r\n");
        let usage = scanner.finish();
        assert!(usage.reported);
        assert_eq!(usage.input_tokens, 0);
        assert_eq!(usage.output_tokens, 0);
    }

    #[test]
    fn usage_scanner_keeps_copilot_billing_from_a_separate_event() {
        let mut scanner = ProviderUsageScanner::default();
        scanner.push(
            br#"data: {"usage":{"prompt_tokens":12,"completion_tokens":7}}

data: {"choices":[],"copilot_usage":{"total_nano_aiu":12345,"cost_per_batch":9}}

"#,
        );
        let usage = scanner.finish();
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.output_tokens, 7);
        let billing = usage.billing.expect("Copilot billing payload");
        assert_eq!(billing.unit.as_deref(), Some("nano_aiu"));
        assert_eq!(billing.amount, Some(12_345));
        assert_eq!(billing.raw["cost_per_batch"], 9);
    }

    #[test]
    fn usage_scanner_finds_responses_nested_copilot_billing() {
        let usage = ProviderUsage::from_bytes(
            br#"{"response":{"usage":{"input_tokens":1,"output_tokens":2},"copilot_usage":{"total_nano_aiu":3}}}"#,
        );
        assert_eq!(usage.billing.expect("nested billing").amount, Some(3));
    }

    #[test]
    fn model_failures_survive_stream_usage_updates() {
        let mut scanner = ProviderUsageScanner::default();
        scanner.push(b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"model_unavailable\"}}}\n\n");
        scanner.push(b"data: {\"usage\":{\"completion_tokens\":2}}\n\n");
        assert!(scanner.finish().model_unavailable);
        assert!(
            !ProviderUsage::from_bytes(
                br#"{"choices":[{"message":{"content":"model_unavailable"}}]}"#
            )
            .model_unavailable
        );
    }

    #[test]
    fn usage_scanner_records_protocol_failures_and_excludes_local_estimates() {
        let estimate = ProviderUsage::from_bytes(br#"{"input_tokens":42,"estimated":true}"#);
        assert!(!estimate.reported);
        assert_eq!(estimate.input_tokens, 0);
        let scaffold = ProviderUsage::from_bytes(br#"{"message":{"usage":{"input_tokens":0,"output_tokens":0},"crosslane_usage_source":"unreported"},"copilot_usage":{"total_nano_aiu":8}}"#);
        assert!(!scaffold.reported);
        assert_eq!(scaffold.billing.unwrap().amount, Some(8));
        for payload in [
            r#"{"type":"error","error":{"message":"failed"}}"#,
            r#"{"type":"error","message":"failed","code":"rate_limit"}"#,
            r#"{"type":"response.failed","response":{"error":{"message":"failed"}}}"#,
        ] {
            let mut scanner = ProviderUsageScanner::default();
            scanner.push(format!("data: {payload}\n\n").as_bytes());
            assert_eq!(scanner.finish().error.as_deref(), Some("failed"));
        }
        let usage = ProviderUsage::from_bytes(
            br#"{"usage":{"prompt_tokens":12,"prompt_tokens_details":{"cached_tokens":8}}}"#,
        );
        assert_eq!(usage.cache_read_tokens, 8);
    }
}
