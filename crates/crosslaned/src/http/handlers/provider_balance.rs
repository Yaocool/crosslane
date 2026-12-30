//! Automatic routing of unqualified, unmapped models across Kiro and Copilot.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use axum::response::Response;
use crosslane_core::config::{Config, ProxyServiceConfig, ServiceAccountTags};
use crosslane_core::provider::{ProviderId, ProviderProtocol};
use crosslane_pool::{account_credit_state, AccountCreditState, AccountHealth};
use crosslane_translate::model::{
    mapping_matches, model_glob_matches, resolve_model_alias, ModelMappingContext,
};
use hyper::body::{Body as HttpBody, Frame, SizeHint};
use serde_json::Value;

use super::provider_gateway::{
    authorize_model, ensure_model_enabled, select_provider_route, ProviderUsageScanner,
    SelectedProviderRoute,
};
use super::{ApiError, ErrorFormat, ServiceHttpState};
use crate::meter::AuthenticatedApiKey;
use crate::provider_routing::{ProviderLease, ProviderLoad, ProviderScheduler};

pub(super) struct RoutePlan {
    routes: Vec<(SelectedProviderRoute, ProviderLoad)>,
    automatic: bool,
    model: String,
}

impl RoutePlan {
    pub(super) fn is_automatic(&self) -> bool {
        self.automatic
    }

    pub(super) fn for_token_count(mut self) -> Self {
        // Local Kiro counts cannot establish generation health or reset its
        // circuit. Native count endpoints also have independent availability.
        self.model.push_str(":count_tokens");
        self
    }
    fn pinned(route: SelectedProviderRoute) -> Self {
        let load = ProviderLoad {
            id: route.provider_id.to_string(),
            capacity: 1,
            active: 0,
        };
        Self {
            model: route.upstream_model.clone(),
            routes: vec![(route, load)],
            automatic: false,
        }
    }
}

fn provider_allowed(
    service: &ProxyServiceConfig,
    key: Option<&AuthenticatedApiKey>,
    id: &str,
) -> bool {
    let allowed = |values: &[String]| {
        if values.is_empty() {
            id == "kiro"
        } else {
            values.iter().any(|value| value == id)
        }
    };
    allowed(&service.allowed_providers) && key.is_none_or(|key| allowed(&key.allowed_providers))
}

fn has_mapping(
    config: &Config,
    service: &ProxyServiceConfig,
    key: Option<&AuthenticatedApiKey>,
    model: &str,
) -> bool {
    config.model_mapping.iter().any(|rule| {
        if rule.kind == "fallback" {
            return false;
        }
        if rule.target_account_group.is_some() {
            return config
                .pool
                .untagged
                .as_ref()
                .is_some_and(|cfg| cfg.executing())
                && mapping_matches(
                    rule,
                    model,
                    ModelMappingContext {
                        provider_id: "kiro",
                        service_id: Some(&service.id),
                        api_key_id: key.map(|key| key.id.as_str()),
                        remaining_percent: None,
                    },
                );
        }
        rule.enabled
            && rule.source_models.iter().any(|pattern| {
                model_glob_matches(pattern, model)
                    || model_glob_matches(
                        pattern,
                        model.strip_prefix("anthropic.").unwrap_or(model),
                    )
            })
            && rule.matches_service(Some(&service.id))
            && rule
                .api_key_ids
                .as_ref()
                .is_none_or(|ids| ids.is_empty() || key.is_some_and(|key| ids.contains(&key.id)))
            && (if rule.providers.is_empty() {
                service.allowed_providers.is_empty()
                    || service.allowed_providers.iter().any(|id| id == "kiro")
            } else {
                rule.providers
                    .iter()
                    .any(|id| service.allowed_providers.contains(id))
            })
    })
}

pub(super) async fn plan(
    service: &ServiceHttpState,
    key: Option<&AuthenticatedApiKey>,
    headers: &axum::http::HeaderMap,
    body: &Bytes,
    protocol: ProviderProtocol,
    format: ErrorFormat,
) -> Result<RoutePlan, ApiError> {
    #[cfg(feature = "crs")]
    let normalized_body = if protocol == ProviderProtocol::ClaudeMessages {
        super::super::crs::normalize_tool_changes(body).map_err(super::claude_validation_error)?
    } else {
        body.clone()
    };
    #[cfg(feature = "crs")]
    let body = &normalized_body;
    let config = service.app.config.routing();
    let pool = service.current_service();
    let original_only = super::kiro_route::requires_original(headers)
        && config
            .pool
            .untagged
            .as_ref()
            .is_some_and(|policy| policy.executing());
    let capacity_scope = config
        .pool
        .untagged
        .as_ref()
        .is_some_and(|p| p.claude.failover.iter().any(|r| r.automatic))
        && service.app.pool().service_fully_scheduled(&pool);
    let pinned = |pool: &ProxyServiceConfig| {
        let selected = select_provider_route(
            &config,
            pool,
            key,
            body,
            format,
            original_only,
            capacity_scope,
        )?;
        // Direct mappings also apply outside scheduling. Only the new
        // direct rules opt in to this check on the legacy provider path.
        if !original_only && super::kiro_route::requires_original(headers) {
            if let Some(rule) = selected.mapping_rule.as_ref().and_then(|name| {
                config
                    .model_mapping
                    .iter()
                    .find(|r| r.kind == "direct" && &r.name == name)
            }) {
                super::kiro_route::original_target(
                    &config,
                    rule,
                    &selected.original_model,
                    format,
                )?;
            }
        }
        Ok(RoutePlan::pinned(selected))
    };
    // Sequential n=1 children must not re-enter automatic provider balancing
    // after their parent has selected Kiro and disabled transfers.
    if config
        .pool
        .untagged
        .as_ref()
        .is_some_and(|cfg| cfg.executing())
        && !crosslane_pool::RequestBudget::default().can_transfer()
    {
        let route = select_provider_route(
            &config,
            &pool,
            key,
            body,
            format,
            original_only,
            capacity_scope,
        )?;
        if route.provider_kind != "kiro" {
            // A change to the default provider, or the removal/replacement of
            // a mapping, cannot move one child outside its Kiro batch.
            return Err(super::upstream_error(
                super::ExecuteError::Pool(crosslane_pool::PoolError::RouteChanged),
                format,
            ));
        }
        return Ok(RoutePlan::pinned(route));
    }
    let value = serde_json::from_slice::<Value>(body).ok();
    let Some(model) = value
        .as_ref()
        .and_then(|value| value.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
    else {
        return pinned(&pool);
    };
    let providers = config.effective_providers();
    if model
        .split_once('/')
        .is_some_and(|(prefix, _)| providers.iter().any(|provider| provider.id == prefix))
    {
        return pinned(&pool);
    }
    // Responses continuation IDs belong to the provider that created them.
    // Unknown IDs retain the existing validation path instead of being retried.
    if let Some(previous) = super::super::client_context::previous_response_id(body) {
        let owner = super::super::responses::ResponsesSessionOwner::new(
            pool.id.clone(),
            key.map(|key| key.id.clone()),
        );
        let provider = if service
            .app
            .responses_sessions
            .get(&previous, &owner)
            .is_some()
        {
            Some("kiro")
        } else {
            providers
                .iter()
                .find(|provider| {
                    service
                        .app
                        .response_client_contexts
                        .get(&owner, &provider.id, &previous)
                        .is_some()
                })
                .map(|provider| provider.id.as_str())
        };
        let mut continuation = pool.clone();
        if let Some(provider) = provider {
            continuation.default_provider = provider.into();
        }
        return pinned(&continuation);
    }
    let exposed_kind = |kind| {
        providers.iter().any(|provider| {
            provider.kind == kind
                && config
                    .allowed_providers_for_service(&pool)
                    .contains(&provider.id.as_str())
        })
    };
    let requested_key = crosslane_core::model_policy::model_key(model);
    let changes_model = |overridden: &str| {
        !overridden.trim().is_empty()
            && crosslane_core::model_policy::model_key(overridden) != requested_key
    };
    if !exposed_kind("kiro")
        || !exposed_kind("copilot")
        || has_mapping(&config, &pool, key, model)
        || providers.iter().any(|provider| {
            provider.enabled
                && provider_allowed(&pool, key, &provider.id)
                && changes_model(&provider.routing.default_model_id)
        })
    {
        return pinned(&pool);
    }
    // Keep native batched chat semantics. The Kiro batch coordinator releases
    // its parent admission slot and re-enters routing for each n=1 candidate;
    // reserving the parent here would skew load and block a one-slot service.
    if protocol == ProviderProtocol::OpenAiChat
        && value
            .as_ref()
            .and_then(|value| value.get("n"))
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 1)
    {
        return pinned(&pool);
    }
    ensure_model_enabled(&config, model, format)?;
    let mut routes = Vec::new();
    for provider in providers.iter().filter(|provider| {
        provider.enabled
            && matches!(provider.kind.as_str(), "kiro" | "copilot")
            && provider_allowed(&pool, key, &provider.id)
    }) {
        let id = ProviderId::parse(&provider.id).map_err(|error| {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, error.to_string(), format)
        })?;
        let mut frozen = pool.clone();
        frozen.default_provider = provider.id.clone();
        // A request freezes membership across discovery and failover. Empty
        // tags plus explicit qualified IDs avoid inheriting newly added accounts.
        frozen.account_tag = Some(ServiceAccountTags::Many(Vec::new()));
        frozen.account_ids.clear();
        let mut kiro_ids = HashSet::new();
        let snapshot = if provider.kind == "kiro"
            && config
                .pool
                .untagged
                .as_ref()
                .is_some_and(|cfg| cfg.executing())
        {
            // Reflect effective on-shift capacity, including native non-Claude
            // and explicitly tagged accounts, without reserving a position.
            let account_pool = service.app.pool();
            kiro_ids = account_pool
                .matching_account_ids(|account| pool.includes_account(account))
                .await;
            frozen
                .account_ids
                .extend(kiro_ids.iter().map(|id| format!("kiro/{id}")));
            let route = crosslane_pool::RouteRequest {
                source: model.to_owned(),
                exact_model: true,
                service: pool.id.clone(),
                key: key.map(|key| key.id.clone()).unwrap_or_default(),
                ..Default::default()
            };
            route.bind_policy(&config);
            let preview = account_pool.preview_route(model, &kiro_ids, &route).await;
            preview
                .visible
                .then_some((preview.model, preview.capacity, preview.active))
        } else if provider.kind == "kiro" {
            let account_pool = service.app.pool();
            let mut available = Vec::new();
            let mut matching = Vec::new();
            for account in account_pool.snapshot().await {
                if !pool.includes_account(&account)
                    || !account.enabled
                    || account_credit_state(&account, &config.pool) != AccountCreditState::Available
                {
                    continue;
                }
                let Some(runtime) = account_pool.get(&account.id).await else {
                    continue;
                };
                if !matches!(
                    runtime.health(),
                    AccountHealth::Available | AccountHealth::Cooling
                ) {
                    continue;
                }
                let models = runtime.supported_models().await;
                available.extend(models.iter().cloned());
                let cooling =
                    runtime.health() == AccountHealth::Cooling && !runtime.cooling_expired().await;
                matching.push((account.id, runtime, models, cooling));
            }
            resolve_model_alias(model, &available).map(|wire| {
                let maximum = config.pool.max_concurrent_per_account.max(1);
                let mut active = 0;
                for (id, runtime, models, cooling) in matching {
                    if !models.contains(&wire) {
                        continue;
                    }
                    active += if cooling { maximum } else { runtime.active() };
                    frozen.account_ids.push(format!("kiro/{id}"));
                    kiro_ids.insert(id);
                }
                (wire, kiro_ids.len().saturating_mul(maximum), active)
            })
        } else if let Some(runtime) = service.app.providers.copilot(&id).await {
            for account in runtime.account_summaries().await {
                if pool.includes_provider_account(&provider.id, &account.id, &account.tags) {
                    frozen
                        .account_ids
                        .push(format!("{}/{}", provider.id, account.id));
                }
            }
            runtime.routing_snapshot(&frozen, model, protocol).await
        } else {
            None
        };
        let Some((wire, capacity, active)) = snapshot.filter(|(_, capacity, _)| *capacity > 0)
        else {
            continue;
        };
        if authorize_model(key, &provider.id, &wire, format).is_err() {
            continue;
        }
        ensure_model_enabled(&config, &wire, format)?;
        // Both executors apply the chosen wire model. Share the original bytes
        // across candidates rather than copying a large request for each one.
        let route = SelectedProviderRoute {
            provider_id: id,
            provider_kind: provider.kind.clone(),
            original_model: model.into(),
            upstream_model: wire,
            mapping_rule: None,
            lock_kiro_mapping: provider.kind == "kiro",
            kiro_mapping_source: None,
            enable_model_fallback: false,
            web_search_operation: false,
            failover_timeout_ms: provider.routing.failover_timeout_ms,
            body: body.clone(),
            automatic: true,
            account_pool: Some(frozen),
            continuation_account: None,
            account_ids: (provider.kind == "kiro").then(|| Arc::new(kiro_ids)),
        };
        routes.push((
            route,
            ProviderLoad {
                id: provider.id.clone(),
                capacity,
                active,
            },
        ));
    }
    if routes.is_empty() {
        let mut fallback = pool.clone();
        if !provider_allowed(&pool, key, config.default_provider_for_service(&pool)) {
            if let Some(provider) = providers
                .iter()
                .find(|provider| provider_allowed(&pool, key, &provider.id))
            {
                fallback.default_provider = provider.id.clone();
            }
        }
        return pinned(&fallback);
    }
    routes.sort_by_key(|(route, _)| {
        route.provider_id.as_str() != config.default_provider_for_service(&pool)
    });
    Ok(RoutePlan {
        model: crosslane_core::model_policy::model_key(&routes[0].0.upstream_model),
        routes,
        automatic: true,
    })
}

pub(super) fn failover_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 401..=403 | 408 | 429 | 500..=599)
}

fn retryable(error: &ApiError) -> bool {
    if matches!(error.error_code, "route_changed" | "route_unavailable") {
        return false;
    }
    if matches!(
        error.error_stage,
        "authentication"
            | "authorization"
            | "metering"
            | "model_policy"
            | "request_body"
            | "request_budget"
            | "context_validation"
    ) {
        return false;
    }
    error.error_code == "model_not_available"
        || (error.account_error && matches!(error.status.as_u16(), 401..=403))
        || (error.upstream_status.is_some_and(|status| {
            failover_status(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY))
        }) && !matches!(
            error.error_stage,
            "request_validation" | "request_budget" | "context_validation"
        ))
        || (matches!(error.error_stage, "account_selection" | "upstream_dispatch")
            && matches!(error.status.as_u16(), 429 | 502..=504))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute<F, Fut, T>(
    scheduler: &ProviderScheduler,
    _stats: &Arc<crate::stats::StatsStore>,
    service: &str,
    trace_id: &str,
    _path: &str,
    mut plan: RoutePlan,
    format: ErrorFormat,
    mut dispatch: F,
) -> Result<(Response, T), ApiError>
where
    F: FnMut(SelectedProviderRoute) -> Fut,
    Fut: Future<Output = Result<(Response, T), ApiError>>,
{
    if !plan.automatic {
        return dispatch(plan.routes.remove(0).0).await;
    }
    let budget = crosslane_pool::RequestBudget::default();
    let mut last_error = None;
    while !plan.routes.is_empty() {
        let loads = plan
            .routes
            .iter()
            .map(|(_, load)| load.clone())
            .collect::<Vec<_>>();
        let Some((index, lease)) = scheduler.acquire(service, &plan.model, &loads) else {
            break;
        };
        let (route, _) = plan.routes.remove(index);
        tracing::info!(event = "upstream.provider.selected", trace_id, service_id = service,
            provider_id = %route.provider_id, model = %route.upstream_model,
            available_providers = loads.len(), "automatic provider route selected");
        let provider = route.provider_id.to_string();
        let deadline = route.failover_timeout_ms;
        #[cfg(feature = "crs")]
        let accounting = matches!(format, ErrorFormat::Claude).then(|| {
            crate::stats::CandidateStatsGuard(crate::stats::RequestStatsAttempt::new(
                Arc::clone(_stats),
                trace_id,
                _path,
            ))
        });
        let future = async {
            let (response, context) = dispatch(route).await?;
            #[cfg(feature = "crs")]
            let response = if matches!(format, ErrorFormat::Claude) {
                super::super::crs::inspect_provider_candidate(response, trace_id).await
            } else {
                response
            };
            #[cfg(feature = "crs")]
            if matches!(format, ErrorFormat::Claude)
                && response
                    .headers()
                    .contains_key("x-crosslane-candidate-error")
            {
                let status = response.status();
                let (parts, body) = response.into_parts();
                let bytes = axum::body::to_bytes(body, 64 * 1024)
                    .await
                    .unwrap_or_default();
                let value = serde_json::from_slice::<Value>(&bytes).unwrap_or_default();
                let mut error = ApiError::new(
                    status,
                    value
                        .pointer("/error/detail")
                        .or_else(|| value.pointer("/error/message"))
                        .and_then(Value::as_str)
                        .unwrap_or("provider rejected the request before streaming content"),
                    format,
                )
                .with_provider_id(&provider);
                error.error_stage = "upstream_dispatch";
                error.upstream_status = Some(status.as_u16());
                error.account_error = true;
                if retryable(&error) {
                    return Err(error);
                }
                return Ok((Response::from_parts(parts, Body::from(bytes)), context));
            }
            Ok((response, context))
        };
        #[cfg(feature = "crs")]
        let future = crate::stats::RequestStatsAttempt::scope(
            accounting.as_ref().map(|guard| Arc::clone(&guard.0)),
            future,
        );
        let result = if deadline == 0 {
            future.await
        } else {
            tokio::time::timeout(Duration::from_millis(deadline), future)
                .await
                .unwrap_or_else(|_| {
                    let mut error = ApiError::new(
                        StatusCode::GATEWAY_TIMEOUT,
                        "provider did not return a response before its failover deadline",
                        format,
                    )
                    .with_provider_id(&provider);
                    error.error_code = "upstream_timeout";
                    error.error_stage = "upstream_dispatch";
                    Err(error)
                })
        };
        match result {
            Ok((response, context)) => {
                #[cfg(feature = "crs")]
                if let Some(accounting) = &accounting {
                    accounting.0.select();
                }
                let (parts, body) = response.into_parts();
                let scanner = parts
                    .headers
                    .get("content-type")
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| value.starts_with("text/event-stream"))
                    .then(ProviderUsageScanner::default);
                let successful = parts.status.is_success();
                return Ok((
                    Response::from_parts(
                        parts,
                        Body::new(RoutedBody {
                            body,
                            lease: Some(lease),
                            scanner,
                            successful,
                        }),
                    ),
                    context,
                ));
            }
            Err(error) if !budget.committed() && retryable(&error) => {
                #[cfg(feature = "crs")]
                if let Some(accounting) = &accounting {
                    accounting.0.reject();
                }
                lease.failure();
                tracing::warn!(
                    event = "upstream.provider.failover",
                    trace_id,
                    service_id = service,
                    provider_id = provider,
                    error_code = error.error_code,
                    status = error.status.as_u16(),
                    remaining_providers = plan.routes.len(),
                    "provider failed; trying another compatible provider"
                );
                last_error = Some(error);
            }
            Err(error) => {
                #[cfg(feature = "crs")]
                if let Some(accounting) = &accounting {
                    accounting.0.reject();
                }
                return Err(error);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| {
        ApiError::retryable("compatible providers are recovering, please retry", format)
    }))
}

struct RoutedBody {
    body: Body,
    lease: Option<ProviderLease>,
    scanner: Option<ProviderUsageScanner>,
    successful: bool,
}

impl RoutedBody {
    fn finish(&mut self, failed: bool) {
        if let Some(lease) = self.lease.take() {
            if failed
                || self
                    .scanner
                    .take()
                    .is_some_and(ProviderUsageScanner::failed)
            {
                lease.failure();
            } else if self.successful {
                lease.success();
            }
        }
    }
}

impl HttpBody for RoutedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let frame = Pin::new(&mut self.body).poll_frame(cx);
        match &frame {
            Poll::Ready(Some(Ok(frame))) => {
                if let (Some(scanner), Some(data)) = (&mut self.scanner, frame.data_ref()) {
                    scanner.push(data);
                }
                if self.body.is_end_stream() {
                    self.finish(false);
                }
            }
            Poll::Ready(Some(Err(_))) => self.finish(true),
            Poll::Ready(None) => self.finish(false),
            Poll::Pending => {}
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_stats() -> Arc<crate::stats::StatsStore> {
        Arc::new(crate::stats::StatsStore::empty(std::path::Path::new(
            "/unused-routing-stats",
        )))
    }

    #[cfg(feature = "crs")]
    fn claude_plan(timeout: u64) -> RoutePlan {
        let config = Config {
            provider: vec![
                crosslane_core::config::ProviderConfig::default(),
                crosslane_core::config::ProviderConfig {
                    id: "copilot".into(),
                    kind: "copilot".into(),
                    ..Default::default()
                },
            ],
            ..Config::default()
        };
        let mut pool = ProxyServiceConfig {
            allowed_providers: vec!["kiro".into(), "copilot".into()],
            ..Default::default()
        };
        let mut routes = Vec::new();
        for id in ["kiro", "copilot"] {
            pool.default_provider = id.into();
            let mut route = select_provider_route(
                &config,
                &pool,
                None,
                &Bytes::from_static(br#"{"model":"claude-sonnet-4-6"}"#),
                ErrorFormat::Claude,
                false,
                false,
            )
            .unwrap_or_else(|_| panic!("test route"));
            route.automatic = true;
            route.failover_timeout_ms = timeout;
            routes.push((
                route,
                ProviderLoad {
                    id: id.into(),
                    capacity: 1,
                    active: 0,
                },
            ));
        }
        RoutePlan {
            routes,
            automatic: true,
            model: "claude-sonnet-4-6".into(),
        }
    }

    #[cfg(feature = "crs")]
    #[tokio::test]
    async fn early_sse_error_can_fail_over_but_a_tool_start_commits_the_route() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for committed in [false, true] {
            let calls = Arc::new(AtomicUsize::new(0));
            let scheduler = ProviderScheduler::default();
            let (response, ()) = execute(&scheduler, &test_stats(), "service", "trace_sse", "/v1/messages", claude_plan(1000), ErrorFormat::Claude, |_| {
                let calls = Arc::clone(&calls);
                async move {
                    let index = calls.fetch_add(1, Ordering::SeqCst);
                    let body = if index == 0 {
                        format!("{}event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"rate_limit_error\",\"message\":\"busy supplier\"}}}}\n\n", if committed { "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"once\",\"name\":\"Bash\",\"input\":{}}}\n\n" } else { "" })
                    } else { "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"fallback answer\"}}\n\n".into() };
                    Ok((Response::builder().header("content-type", "text/event-stream").body(Body::from(body)).unwrap(), ()))
                }
            }).await.unwrap_or_else(|_| panic!("SSE candidate should complete"));
            let bytes = axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), if committed { 1 } else { 2 });
            assert_eq!(
                std::str::from_utf8(&bytes)
                    .unwrap()
                    .contains("fallback answer"),
                !committed
            );
        }
    }

    #[cfg(feature = "crs")]
    #[tokio::test]
    async fn empty_or_broken_candidates_can_fail_over_before_content() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for broken in [false, true] {
            let calls = Arc::new(AtomicUsize::new(0));
            let (response, ()) = execute(
                &ProviderScheduler::default(),
                &test_stats(),
                "service",
                "trace_empty",
                "/v1/messages",
                claude_plan(1000),
                ErrorFormat::Claude,
                |_| {
                    let calls = Arc::clone(&calls);
                    async move {
                        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                            let body = if broken {
                                Body::from_stream(futures::stream::iter([Err::<Bytes, _>(
                                    std::io::Error::other("broken upstream"),
                                )]))
                            } else {
                                Body::empty()
                            };
                            Ok((
                                Response::builder()
                                    .header("content-type", "text/event-stream")
                                    .body(body)
                                    .unwrap(),
                                (),
                            ))
                        } else {
                            Ok((Response::new(Body::from("fallback answer")), ()))
                        }
                    }
                },
            )
            .await
            .unwrap_or_else(|_| panic!("empty and broken candidates are retryable"));
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            assert_eq!(
                axum::body::to_bytes(response.into_body(), 1024)
                    .await
                    .unwrap()
                    .as_ref(),
                b"fallback answer"
            );
        }
    }

    #[cfg(feature = "crs")]
    #[tokio::test]
    async fn claude_provider_timeout_keeps_a_full_attempt_for_the_fallback() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let (response, ()) = execute(
            &ProviderScheduler::default(),
            &test_stats(),
            "service",
            "trace_timeout",
            "/v1/messages",
            claude_plan(20),
            ErrorFormat::Claude,
            |_| {
                let calls = Arc::clone(&calls);
                async move {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        std::future::pending::<()>().await;
                    }
                    Ok((Response::new(Body::from("fallback answer")), ()))
                }
            },
        )
        .await
        .unwrap_or_else(|_| panic!("the fallback gets its own deadline"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .as_ref(),
            b"fallback answer"
        );
    }

    #[cfg(feature = "crs")]
    #[tokio::test]
    async fn pinned_and_disabled_attempt_deadlines_keep_their_original_meaning() {
        for pinned in [false, true] {
            let mut plan = claude_plan(10);
            if pinned {
                plan.automatic = false;
                plan.routes.truncate(1);
            } else {
                plan.routes[0].0.failover_timeout_ms = 0;
            }
            let result = execute(
                &ProviderScheduler::default(),
                &test_stats(),
                "service",
                "trace_pinned",
                "/v1/messages",
                plan,
                ErrorFormat::Claude,
                |_| async {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    Ok((Response::new(Body::from("answer")), ()))
                },
            )
            .await;
            assert!(
                result.is_ok(),
                "a failover deadline must not become a pinned or shared deadline"
            );
        }
    }

    #[cfg(feature = "crs")]
    #[tokio::test]
    async fn both_protocols_preserve_the_timed_out_provider_and_error_contract() {
        for format in [ErrorFormat::Claude, ErrorFormat::OpenAi] {
            let error = execute(
                &ProviderScheduler::default(),
                &test_stats(),
                "service",
                "trace_timeout",
                "/v1/messages",
                claude_plan(10),
                format,
                |_| async {
                    std::future::pending::<()>().await;
                    Ok((Response::new(Body::empty()), ()))
                },
            )
            .await
            .expect_err("both providers time out");
            assert_eq!(error.status, StatusCode::GATEWAY_TIMEOUT);
            assert_eq!(error.error_code, "upstream_timeout");
            assert_eq!(error.error_stage, "upstream_dispatch");
            assert_eq!(error.log_context.provider_id, "copilot");
            assert_eq!(
                error.message.as_ref(),
                "provider did not return a response before its failover deadline"
            );
        }
    }

    #[tokio::test]
    async fn a_stalled_attempt_expires_and_uses_the_other_provider() {
        let scheduler = ProviderScheduler::default();
        let config = Config {
            provider: vec![
                crosslane_core::config::ProviderConfig::default(),
                crosslane_core::config::ProviderConfig {
                    id: "copilot".into(),
                    kind: "copilot".into(),
                    ..Default::default()
                },
            ],
            ..Config::default()
        };
        let mut pool = ProxyServiceConfig {
            allowed_providers: vec!["kiro".into(), "copilot".into()],
            ..Default::default()
        };
        let mut routes = Vec::new();
        for id in ["kiro", "copilot"] {
            pool.default_provider = id.into();
            let mut route = select_provider_route(
                &config,
                &pool,
                None,
                &Bytes::from_static(br#"{"model":"claude-sonnet-4-6"}"#),
                ErrorFormat::OpenAi,
                false,
                false,
            )
            .unwrap_or_else(|_| panic!("test route"));
            route.automatic = true;
            route.failover_timeout_ms = 10;
            routes.push((
                route,
                ProviderLoad {
                    id: id.into(),
                    capacity: 1,
                    active: 0,
                },
            ));
        }
        let plan = RoutePlan {
            routes,
            automatic: true,
            model: "claude-sonnet-4-6".into(),
        };
        let (response, ()) = execute(
            &scheduler,
            &test_stats(),
            "service",
            "trace",
            "/v1/messages",
            plan,
            ErrorFormat::OpenAi,
            |route| async move {
                if route.provider_id.as_str() == "kiro" {
                    std::future::pending::<()>().await;
                }
                Ok((Response::new(Body::from("from copilot")), ()))
            },
        )
        .await
        .unwrap_or_else(|_| panic!("failover should succeed"));
        let body = axum::body::to_bytes(response.into_body(), 1_024)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), b"from copilot");
        assert!(scheduler
            .acquire(
                "service",
                "claude-sonnet-4-6",
                &[ProviderLoad {
                    id: "kiro".into(),
                    capacity: 1,
                    active: 0
                }]
            )
            .is_none());
    }

    #[test]
    fn client_key_quota_and_request_errors_are_not_provider_outages() {
        let quota =
            super::super::meter_error(crate::meter::MeterError::LimitExceeded, ErrorFormat::OpenAi);
        assert!(!retryable(&quota));
        assert!(!retryable(&ApiError::new(
            StatusCode::BAD_REQUEST,
            "max_tokens must be greater than 0",
            ErrorFormat::OpenAi
        )));
        assert!(!retryable(&ApiError::new(
            StatusCode::FORBIDDEN,
            "model is not allowed for this API key",
            ErrorFormat::OpenAi
        )));
        for error in [
            crosslane_pool::PoolError::CreditsExhausted,
            crosslane_pool::PoolError::NoAvailableAccount("claude-sonnet-4.6".into()),
        ] {
            let pool_error = super::super::upstream_error(
                super::super::ExecuteError::Pool(error),
                ErrorFormat::OpenAi,
            );
            assert!(retryable(&pool_error));
        }
    }
}
