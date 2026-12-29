//! Request-scoped Kiro routing. A model mapping is resolved once, before
//! selecting a credential. A conditional transfer only authorizes a second
//! candidate; the scheduler still has to prove it can serve this request.

use std::collections::HashSet;
use std::sync::Arc;

use axum::http::HeaderMap;
use crosslane_core::client_context::ClientContext;
use crosslane_core::config::{
    AccountGroup, Config, FailoverConfig, ModelMappingRule, ProxyServiceConfig,
};
use crosslane_core::provider::ProviderProtocol;
use crosslane_kiro::ModelInfo;
use crosslane_pool::{failover::TransferSize, AccountLease, PoolError, RouteRequest};
use crosslane_translate::model::{
    first_mapping, map_model_with_groups, mapping_scope_matches, resolve_model_alias,
    ModelMappingContext, ModelRoute,
};
use crosslane_translate::ErrorFormat;
use rand::distributions::{Distribution, WeightedIndex};
use serde_json::Value;

use super::provider_gateway::{authorize_model, ensure_model_enabled, SelectedProviderRoute};
use super::{
    model_is_allowed, upstream_error, ApiError, AppState, AuthenticatedApiKey, ExecuteError,
};
use crate::state::AdmissionGuard;

mod claude_code;
#[cfg(test)]
mod tests;

pub(super) struct Scope<'a> {
    pub state: &'a Arc<AppState>,
    pub config: &'a Config,
    pub service: &'a ProxyServiceConfig,
    pub key: Option<&'a AuthenticatedApiKey>,
    pub accounts: &'a HashSet<String>,
    pub format: ErrorFormat,
}

#[derive(Clone, Debug)]
pub(super) struct Plan {
    pub mapping: ModelRoute,
    pub request: RouteRequest,
}

/// Classify the original envelope exactly once. Claude already decoded it
/// for web-search detection. Batched chat must release its parent guards.
pub(super) fn classify(
    service: &super::ServiceHttpState,
    provider: &SelectedProviderRoute,
    key: Option<&AuthenticatedApiKey>,
    protocol: ProviderProtocol,
    headers: &HeaderMap,
    context: &ClientContext,
    parsed: Option<&Value>,
) -> (String, bool) {
    if provider.provider_kind != "kiro"
        || provider.automatic
        || provider.web_search_operation
        || provider.lock_kiro_mapping
        || provider.continuation_account.is_some()
        || requires_original(headers)
    {
        return Default::default();
    }
    let config = service.app.config.current();
    let Some(policy) = config.pool.untagged.as_ref().filter(|cfg| cfg.executing()) else {
        return Default::default();
    };
    let class = match parsed {
        Some(value)
            if protocol == ProviderProtocol::ClaudeMessages
                && policy
                    .claude
                    .failover
                    .iter()
                    .any(|rule| rule.enabled && rule.partial.includes_claude_code())
                && (headers
                    .get("user-agent")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(super::is_claude_user_agent)
                    || crate::http::client_context::has_claude_metadata(
                        context,
                        value.get("metadata"),
                    ))
                && claude_code::self_contained(value) =>
        {
            sized_class("claude_code", provider.body.len())
        }
        _ if context.conversation_ref().is_some() => return Default::default(),
        Some(value) => request_class_value(value, provider.body.len(), protocol, headers),
        None => request_class(&provider.body, protocol, headers),
    };
    let can_reselect = !class.is_empty()
        && key.is_some_and(|key| {
            policy.claude.failover.iter().any(|rule| {
                rule.enabled
                    && rule.partial.allows_request_class(&class)
                    && rule.service_ids.contains(&service.service.id)
                    && rule.api_key_ids.contains(&key.id)
                    && resolve_model_alias(&provider.upstream_model, &rule.source_models).is_some()
            })
        });
    (class, can_reselect)
}

impl Scope<'_> {
    fn context(&self) -> ModelMappingContext<'_> {
        ModelMappingContext {
            provider_id: "kiro",
            service_id: Some(&self.service.id),
            api_key_id: self.key.map(|key| key.id.as_str()),
            remaining_percent: None,
        }
    }

    fn allowed(&self, model: &str) -> bool {
        !self.config.is_model_disabled(model)
            && self
                .key
                .is_none_or(|key| model_is_allowed(&key.allowed_models, "kiro", model))
    }

    fn check(&self, model: &str) -> Result<(), ApiError> {
        ensure_model_enabled(self.config, model, self.format)?;
        authorize_model(self.key, "kiro", model, self.format)
    }

    fn base_request(&self, model: &str) -> RouteRequest {
        let request = RouteRequest {
            service: self.service.id.clone(),
            key: self.key.map_or_else(String::new, |key| key.id.clone()),
            source: model.to_owned(),
            ..RouteRequest::default()
        };
        // An in-flight legacy request can reach its first send after an
        // activation. Preserve the original service and key generation.
        request.bind_policy(self.config);
        request
    }

    /// Bound non-Claude work before local preparation. A conditional request
    /// is still a Claude request here. Reclassify when the actual lease is
    /// chosen so a GPT transfer cannot consume this reservation.
    pub async fn admit(
        &self,
        guard: &AdmissionGuard,
        model: &str,
        request: &RouteRequest,
    ) -> Result<(), ApiError> {
        let Some(policy) = self
            .config
            .pool
            .untagged
            .as_ref()
            .filter(|cfg| cfg.executing())
        else {
            return Ok(());
        };
        if policy.shared.reserved_claude_requests == 0 {
            return Ok(());
        }
        let claude = if let Some(group) = request.group {
            group == AccountGroup::Claude
        } else if request.failover.is_some()
            || (policy.includes(&[])
                && self.service.uses_global_account_pool()
                && self.service.account_ids.is_empty()
                && crosslane_pool::catalog::is_claude_or_auto(
                    &crosslane_core::model_policy::model_key(model),
                ))
        {
            // This is the scheduler's deterministic Claude branch. No
            // inventory scan is needed for an exclusively untagged service.
            // The acquired lease still reclassifies the real account.
            true
        } else {
            self.state
                .pool()
                .preview_route(model, self.accounts, request)
                .await
                .group
                == Some(AccountGroup::Claude)
        };
        if guard.classify(self.config, claude) {
            Ok(())
        } else {
            Err(ApiError::overloaded(self.format))
        }
    }

    fn failover_source(&self, source: &str) -> Option<(&FailoverConfig, String)> {
        let policy = self.config.pool.untagged.as_ref()?;
        let key = self.key?;
        policy.claude.failover.iter().find_map(|rule| {
            if !rule.enabled
                || !rule.service_ids.contains(&self.service.id)
                || !rule.api_key_ids.contains(&key.id)
            {
                return None;
            }
            let canonical = resolve_model_alias(source, &rule.source_models)?;
            Some((rule, canonical))
        })
    }

    /// A transfer references a named mapping. A disabled/forbidden target
    /// does not disable the user's original model or unlock default routing.
    fn transfer_target(&self, rule: &FailoverConfig, source: &str) -> Option<String> {
        let quality = rule.approved_quality()?;
        let target = self.config.model_mapping.iter().find(|candidate| {
            candidate.name == rule.target_mapping
                && candidate.target_account_group
                    == Some(crosslane_core::config::AccountGroup::NonClaude)
                && mapping_scope_matches(candidate, self.context())
        })?;
        let [configured] = target.target_models.as_slice() else {
            return None;
        };
        let model = local_model(configured);
        if !self.allowed(model) || !price_still_valid(self.state, source, model, quality.cost_ratio)
        {
            return None;
        }
        Some(model.to_owned())
    }

    /// For a weighted group route, choose among compatible and permitted
    /// targets. Never reroll after a preflight, compaction or retry.
    async fn grouped_target(
        &self,
        rule: &ModelMappingRule,
        route: &RouteRequest,
        discovery: bool,
    ) -> Result<Option<String>, ApiError> {
        let pool = self.state.pool();
        let mut candidates = Vec::new();
        let mut weights = Vec::new();
        let mut invalid = None;
        let mut has_authorized = false;
        let mut absent = true;
        for (index, target) in rule.target_models.iter().enumerate() {
            let target = local_model(target);
            let weight = rule
                .weights
                .as_ref()
                .and_then(|w| w.get(index))
                .copied()
                .unwrap_or(1);
            if weight == 0 {
                continue;
            }
            if let Err(error) = self.check(target) {
                invalid = Some(error);
                continue;
            }
            has_authorized = true;
            if rule.target_models.len() == 1 && !discovery {
                return Ok(Some(target.to_owned()));
            }
            let preview = pool.preview_route(target, self.accounts, route).await;
            absent &= preview.absent;
            if !preview.visible
                || (!discovery && (preview.eligible == 0 || preview.reason != "available"))
            {
                continue;
            }
            if discovery {
                return Ok(Some(target.to_owned()));
            }
            candidates.push(target);
            weights.push(u64::from(weight));
        }
        if !has_authorized && !discovery {
            if let Some(error) = invalid {
                return Err(error);
            }
        }
        if candidates.is_empty() {
            if has_authorized && absent && !discovery {
                return Err(upstream_error(
                    ExecuteError::Pool(PoolError::Unavailable("model_unavailable".into())),
                    self.format,
                ));
            }
            return Ok(None);
        }
        let Ok(draw) = WeightedIndex::new(&weights) else {
            return Ok(None);
        };
        let proposed = candidates[draw.sample(&mut rand::thread_rng())];
        let selected = route.root.freeze_mapping(rule, proposed);
        Ok(candidates.contains(&selected.as_str()).then_some(selected))
    }

    /// Apply limits known before translation to generation and its read-only
    /// count preview. Recheck the actual target window on the prepared payload.
    pub fn apply_messages_constraints(
        &self,
        policy: &mut RouteRequest,
        request: &super::ClaudeRequest,
    ) {
        policy.prefer_long_shift |= request.messages.len() > 1
            || !request.tools.is_empty()
            || request.max_tokens >= super::DEFAULT_OUTPUT_TOKEN_ESTIMATE;
        if policy
            .target
            .as_deref()
            .and_then(|target| super::model_token_limit(self.state, target, false))
            .is_some_and(|limit| request.max_tokens > limit)
        {
            policy.class.clear();
            policy.target = None;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn plan_classified(
        &self,
        provider: &SelectedProviderRoute,
        requested: &str,
        class: String,
        streaming: bool,
        headers: &HeaderMap,
        context: &ClientContext,
        strict: bool,
    ) -> Result<Plan, ApiError> {
        let active = self
            .config
            .pool
            .untagged
            .as_ref()
            .is_some_and(|p| p.executing());
        if active {
            self.state.sync_stream_load();
        }
        // Provider selection has already consumed one explicit prefix.
        // Stripping it twice would turn an unknown ID into an approved source.
        let model = if provider.lock_kiro_mapping {
            provider.kiro_mapping_source.as_deref().unwrap_or(requested)
        } else {
            requested
        };
        let mut request = self.base_request(model);
        request.streaming = streaming;
        let original_only = active && requires_original(headers);
        request.exact_model =
            original_only || (active && (provider.automatic || provider.web_search_operation));
        request.prefer_long_shift = streaming
            || provider.web_search_operation
            || context.conversation_ref().is_some()
            || strict
            || provider.body.len() > 8192;
        if provider.lock_kiro_mapping {
            if original_only
                && !same_model(
                    self.config,
                    &provider.original_model,
                    &provider.upstream_model,
                )
            {
                return Err(original_unavailable(self.format));
            }
            if active && provider.kiro_mapping_source.is_some() {
                // Keep the winning rule even when it has just been disabled.
                // The scheduler must reject the stale draw before dispatch.
                self.check(unprefixed(model))?;
                request.legacy_mapping.clone_from(&provider.mapping_rule);
            }
            return Ok(Plan {
                mapping: ModelRoute {
                    original: provider.original_model.clone(),
                    mapped: provider.upstream_model.clone(),
                    rule: provider.mapping_rule.clone(),
                    rule_index: None,
                },
                request,
            });
        }
        let explicit = provider.original_model.starts_with("kiro/");
        let can_transfer = active
            && !provider.automatic
            && !provider.web_search_operation
            && provider.provider_id.as_str() == "kiro"
            && (explicit || self.config.allowed_providers_for_service(self.service) == ["kiro"]);
        if can_transfer
            && !strict
            && !request.exact_model
            && (context.conversation_ref().is_none() || class.starts_with("claude_code:"))
            && provider.continuation_account.is_none()
        {
            request.class = class;
        }
        self.resolve(model, request, active, can_transfer, None, original_only)
            .await
    }

    /// Shared, read-only resolution. An inspection may narrow one weighted
    /// candidate, never add an unconfigured or zero-weight destination.
    async fn resolve(
        &self,
        model: &str,
        mut request: RouteRequest,
        active: bool,
        can_transfer: bool,
        inspect_target: Option<&str>,
        original_only: bool,
    ) -> Result<Plan, ApiError> {
        let rules = &self.config.model_mapping;
        let winner = active
            .then(|| first_mapping(model, rules, self.context(), true))
            .flatten();
        if active {
            // Reject a denied source before testing availability or a
            // configured default. An approved alternative never grants it.
            self.check(unprefixed(model))?;
        }
        let mapping = if let Some(i) = winner.filter(|_| original_only) {
            // A mapping authorizes a set of targets. Narrow that set before
            // drawing a model, preserving the rule and its account scope.
            let rule = &rules[i];
            let target = original_target(self.config, rule, model, self.format)?;
            let target = local_model(target);
            self.check(target)?;
            if request.root.freeze_mapping(rule, target) != target {
                return Err(original_unavailable(self.format));
            }
            request.group = rule.target_account_group;
            if request.group.is_some() {
                request.mapping = Some(rule.name.clone());
            } else {
                request.legacy_mapping = Some(rule.name.clone());
            }
            ModelRoute {
                original: model.to_owned(),
                mapped: target.to_owned(),
                rule: Some(rule.name.clone()),
                rule_index: Some(i),
            }
        } else if let Some(i) = winner.filter(|i| rules[*i].target_account_group.is_some()) {
            let rule = &rules[i];
            request.exact_model = true;
            request.group = rule.target_account_group;
            request.mapping = Some(rule.name.clone());
            let target = if let Some(target) = inspect_target {
                if !rule.target_models.iter().enumerate().any(|(i, candidate)| {
                    local_model(candidate) == target
                        && rule.weights.as_ref().and_then(|w| w.get(i)).copied() != Some(0)
                }) {
                    return Err(unavailable(self.format));
                }
                self.check(target)?;
                target.to_owned()
            } else {
                self.grouped_target(rule, &request, false)
                    .await?
                    .ok_or_else(|| unavailable(self.format))?
            };
            ModelRoute {
                original: model.to_owned(),
                mapped: target,
                rule: Some(rule.name.clone()),
                rule_index: Some(i),
            }
        } else if let Some((rule, canonical)) = (can_transfer && winner.is_none())
            .then(|| self.failover_source(model))
            .flatten()
        {
            self.check(&canonical)?;
            request.exact_model = true;
            request.failover = Some(rule.name.clone());
            if !rule.partial.allows_request_class(&request.class) {
                request.class.clear();
            } else if request.root.can_transfer() {
                request.target = self.transfer_target(rule, &canonical);
            }
            ModelRoute {
                original: model.to_owned(),
                mapped: canonical,
                rule: None,
                rule_index: None,
            }
        } else {
            // Legacy rules (including account credit conditions) are evaluated
            // by the existing executor. Observation must never execute a grouped
            // rule, even if it sorts before a legacy wildcard.
            // In execution mode priority, scope and the current schedule were
            // already evaluated. Avoid sorting all rules a second time.
            let candidates = if active {
                winner.map_or(&[][..], |i| std::slice::from_ref(&rules[i]))
            } else {
                rules.as_slice()
            };
            let mut selected = map_model_with_groups(model, candidates, self.context(), "", false);
            if active {
                if winner.is_some() && selected.rule.is_none() {
                    return Err(unavailable(self.format));
                }
                selected.rule_index = winner;
                if let Some(index) = winner {
                    request.legacy_mapping.clone_from(&selected.rule);
                    selected.mapped = request.root.freeze_mapping(&rules[index], &selected.mapped);
                }
            }
            selected
        };
        Ok(Plan { mapping, request })
    }

    async fn conditional_visible(
        &self,
        rule: &FailoverConfig,
        source: &str,
        can_transfer: bool,
    ) -> bool {
        if !self.allowed(source) {
            return false;
        }
        let mut route = self.base_request(source);
        route.exact_model = true;
        route.failover = Some(rule.name.clone());
        if can_transfer {
            route.target = self.transfer_target(rule, source);
        }
        route.class = match self.format {
            ErrorFormat::Claude => "messages:short",
            ErrorFormat::OpenAi => "chat:short",
        }
        .to_owned();
        self.state
            .pool()
            .preview_route(source, self.accounts, &route)
            .await
            .visible
    }

    /// Advertise only concrete, scoped entries. The account catalog remains
    /// raw upstream evidence; no aliases are written back into that catalog.
    pub async fn discovery(&self, mut models: Vec<ModelInfo>) -> Vec<ModelInfo> {
        let Some(policy) = self.config.pool.untagged.as_ref().filter(|p| p.executing()) else {
            return models;
        };
        if self.accounts.is_empty() {
            return Vec::new();
        }
        // Mixed services require an explicit kiro/ prefix. Model listing
        // adds that prefix only when this key can see a second provider.
        let allowed = self.config.allowed_providers_for_service(self.service);
        let can_transfer = allowed == ["kiro"]
            || self.config.provider.iter().any(|other| {
                other.enabled
                    && other.id != "kiro"
                    && allowed.contains(&other.id.as_str())
                    && self
                        .key
                        .is_none_or(|key| key.allowed_providers.contains(&other.id))
            });
        let mut seen: HashSet<String> = models.iter().map(|m| m.model_id.clone()).collect();
        let original_count = models.len();
        let rules = &self.config.model_mapping;
        for rule in rules.iter().filter(|rule| {
            rule.kind == "alias"
                && rule.target_account_group.is_some()
                && mapping_scope_matches(rule, self.context())
        }) {
            for source in rule.source_models.iter().filter(|id| !id.contains('*')) {
                if seen.insert(source.clone()) {
                    models.push(super::configured_model_info(source.clone()));
                }
            }
        }
        let mut visible = Vec::with_capacity(models.len());
        for (index, info) in models.into_iter().enumerate() {
            let source = &info.model_id;
            if !self.allowed(source) {
                continue;
            }
            let winner = first_mapping(source, rules, self.context(), true).map(|i| &rules[i]);
            if let Some(rule) = winner.filter(|r| r.target_account_group.is_some()) {
                let mut route = self.base_request(source);
                route.group = rule.target_account_group;
                route.mapping = Some(rule.name.clone());
                if self
                    .grouped_target(rule, &route, true)
                    .await
                    .ok()
                    .flatten()
                    .is_none()
                {
                    continue;
                }
            } else if index >= original_count {
                // Another higher-priority mapping intercepted a synthetic alias.
                continue;
            } else if let Some((rule, canonical)) =
                self.failover_source(source).filter(|_| winner.is_none())
            {
                // A static fallback catalog cannot establish either current
                // source access or an approved transfer destination.
                if !self
                    .conditional_visible(rule, &canonical, can_transfer)
                    .await
                {
                    continue;
                }
            } else if winner.is_none() && source.eq_ignore_ascii_case("auto") {
                // A static list or stale display cache is not an auto entitlement.
                // Check the direct route only. Visibility survives a busy shift,
                // and accounts outside the schedule retain their legacy scope.
                let route = self.base_request(source);
                if !self
                    .state
                    .pool()
                    .preview_route(source, self.accounts, &route)
                    .await
                    .visible
                {
                    continue;
                }
            }
            visible.push(info);
        }
        if !can_transfer {
            return visible;
        }
        for rule in &policy.claude.failover {
            if !rule.enabled
                || !rule.service_ids.contains(&self.service.id)
                || !self
                    .key
                    .is_some_and(|key| rule.api_key_ids.contains(&key.id))
            {
                continue;
            }
            for source in &rule.source_models {
                if seen.contains(source)
                    || source.contains('*')
                    || !self.allowed(source)
                    || first_mapping(source, rules, self.context(), true).is_some()
                {
                    continue;
                }
                if self.conditional_visible(rule, source, true).await && seen.insert(source.clone())
                {
                    visible.push(super::configured_model_info(source.clone()));
                }
            }
        }
        visible
    }
}

fn unavailable(format: ErrorFormat) -> ApiError {
    upstream_error(
        ExecuteError::Pool(PoolError::Unavailable("no_group_target".to_owned())),
        format,
    )
}

fn local_model(model: &str) -> &str {
    model.strip_prefix("kiro/").unwrap_or(model)
}

fn unprefixed(model: &str) -> &str {
    model
        .get(..10)
        .filter(|p| p.eq_ignore_ascii_case("anthropic."))
        .map_or(model, |_| &model[10..])
}

/// The approved ratio is the service contract. A newer, more expensive
/// observed pair invalidates it. Never infer prices from a sibling version.
fn price_still_valid(state: &AppState, source: &str, target: &str, approved: f64) -> bool {
    let prices = state
        .models
        .rate_multipliers(source, target)
        .map(|rate| rate.filter(|value| value.is_finite() && *value > 0.));
    match prices {
        [Some(source), Some(target)] => target / source <= approved,
        _ => true,
    }
}

impl AppState {
    /// Preview a short, unbound text request against the same rules as
    /// generation. No live-route updates, model refreshes, or permits.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn inspect_kiro_route(
        self: &Arc<Self>,
        config: &Config,
        service: &ProxyServiceConfig,
        key: Option<&crosslane_core::config::ApiKeyConfig>,
        accounts: &HashSet<String>,
        input: &str,
        inspect_target: Option<&str>,
        simulate: bool,
    ) -> Result<(ModelRoute, RouteRequest), &'static str> {
        let key = key.map(|key| AuthenticatedApiKey {
            id: key.id.clone().unwrap_or_default(),
            allowed_models: key.allowed_models.clone(),
            allowed_providers: key.allowed_providers.clone(),
            skip_user_agent_check: key.skip_user_agent_check,
        });
        let scope = Scope {
            state: self,
            config,
            service,
            key: key.as_ref(),
            accounts,
            format: ErrorFormat::Claude,
        };
        let source = local_model(input);
        let active = config
            .pool
            .untagged
            .as_ref()
            .is_some_and(|cfg| cfg.executing() || simulate);
        let can_transfer = active
            && (input.starts_with("kiro/")
                || config.allowed_providers_for_service(service) == ["kiro"]);
        let mut request = scope.base_request(source);
        request.class = "messages:short".into();
        request.streaming = true;
        request.prefer_long_shift = true;
        let plan = scope
            .resolve(source, request, active, can_transfer, inspect_target, false)
            .await
            .map_err(|error| match error.status {
                axum::http::StatusCode::FORBIDDEN => "model_unauthorized",
                _ if error.error_code == "model_not_available" => "model_unavailable",
                _ if error.error_code == "model_disabled" => "model_disabled",
                _ => "no_group_target",
            })?;
        if config.is_model_disabled(source) || config.is_model_disabled(&plan.mapping.mapped) {
            return Err("model_disabled");
        }
        if !scope.allowed(&plan.mapping.mapped) {
            return Err("model_unauthorized");
        }
        Ok((plan.mapping, plan.request))
    }

    /// Prices and model limits can change during a connection wait. Recheck
    /// the selected target without tokenizing the conversation a second time.
    pub(crate) fn transfer_still_valid(&self, lease: &AccountLease) -> bool {
        if !lease.transferred() {
            return true;
        }
        // Every transferred generation must carry its own preflight measurements.
        let Some(size) = lease.transfer_size() else {
            return false;
        };
        if !transfer_fits(self, lease.model(), size) {
            return false;
        }
        let route = lease.route();
        let config = self.config.current();
        let Some(policy) = config.pool.untagged.as_ref().filter(|cfg| cfg.executing()) else {
            return false;
        };
        let Some(rule) = policy
            .claude
            .failover
            .iter()
            .find(|rule| rule.enabled && route.failover.as_ref() == Some(&rule.name))
        else {
            return false;
        };
        let Some(source) = resolve_model_alias(&route.source, &rule.source_models) else {
            return false;
        };
        rule.approved_quality().is_some_and(|quality| {
            price_still_valid(self, &source, lease.model(), quality.cost_ratio)
        })
    }
}

pub(super) fn requires_original(headers: &HeaderMap) -> bool {
    headers.contains_key("x-crosslane-require-original-model")
        || headers.contains_key("x-crosslane-strict-model")
}

fn original_unavailable(format: ErrorFormat) -> ApiError {
    upstream_error(
        ExecuteError::Pool(PoolError::Unavailable("model_unavailable".into())),
        format,
    )
}

fn same_model(config: &Config, source: &str, target: &str) -> bool {
    use crosslane_core::model_policy::model_key;
    model_key(config.unqualified_model(source)) == model_key(config.unqualified_model(target))
}

pub(super) fn original_target<'a>(
    config: &Config,
    rule: &'a ModelMappingRule,
    model: &str,
    format: ErrorFormat,
) -> Result<&'a str, ApiError> {
    let weighted = rule.kind == "loadbalance";
    rule.target_models
        .iter()
        .enumerate()
        .filter(|(i, _)| {
            if weighted {
                rule.weights
                    .as_ref()
                    .and_then(|weights| weights.get(*i))
                    .copied()
                    != Some(0)
            } else {
                *i == 0
            }
        })
        .map(|(_, target)| target.as_str())
        .filter(|target| same_model(config, model, target))
        .min_by_key(|target| !config.unqualified_model(target).eq_ignore_ascii_case(model))
        .ok_or_else(|| original_unavailable(format))
}

/// The default class is limited to independent, text-only calls. Check the
/// original wire envelope before any normalizer drops fields.
fn request_class(body: &[u8], protocol: ProviderProtocol, headers: &HeaderMap) -> String {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return String::new();
    };
    request_class_value(&value, body.len(), protocol, headers)
}

fn request_class_value(
    value: &Value,
    len: usize,
    protocol: ProviderProtocol,
    headers: &HeaderMap,
) -> String {
    if requires_original(headers)
        || super::stable_conversation_id(headers, None, None, None).is_some()
    {
        return String::new();
    }
    let Some(object) = value.as_object() else {
        return String::new();
    };
    let known = |keys: &[&str]| {
        object.keys().all(|key| {
            matches!(key.as_str(), "model" | "stream" | "temperature" | "top_p")
                || keys.contains(&key.as_str())
        })
    };
    let kind = match protocol {
        ProviderProtocol::ClaudeMessages
            if known(&["messages", "system", "max_tokens", "stop_sequences"])
                && value.get("system").is_none_or(plain_text)
                && single_turn(&value["messages"]) =>
        {
            "messages"
        }
        ProviderProtocol::OpenAiChat
            if known(&[
                "messages",
                "max_tokens",
                "max_completion_tokens",
                "stop",
                "stream_options",
                "n",
            ]) && value.get("n").is_none_or(|n| n.as_u64() == Some(1))
                && value.get("stream_options").is_none_or(|opt| {
                    opt.as_object()
                        .is_some_and(|o| o.keys().all(|key| key == "include_usage"))
                })
                && single_turn(&value["messages"]) =>
        {
            "chat"
        }
        ProviderProtocol::OpenAiResponses
            if known(&["input", "instructions", "max_output_tokens", "store"])
                && value["store"] == false
                && value.get("instructions").is_none_or(Value::is_string)
                && (value["input"].is_string() || single_turn(&value["input"])) =>
        {
            "responses"
        }
        _ => return String::new(),
    };
    sized_class(kind, len)
}

fn sized_class(kind: &str, len: usize) -> String {
    let bucket = match len {
        0..=8192 => "short",
        8193..=65536 => "medium",
        _ => "long",
    };
    format!("{kind}:{bucket}")
}

fn single_turn(messages: &Value) -> bool {
    let Some((user, system)) = messages.as_array().and_then(|m| m.split_last()) else {
        return false;
    };
    let plain_message = |msg: &Value| {
        msg.as_object()
            .is_some_and(|o| o.keys().all(|k| matches!(k.as_str(), "role" | "content")))
            && plain_text(&msg["content"])
    };
    user["role"] == "user"
        && plain_message(user)
        && system.iter().all(|msg| {
            matches!(msg["role"].as_str(), Some("system" | "developer")) && plain_message(msg)
        })
}

fn plain_text(content: &Value) -> bool {
    content.is_string()
        || content.as_array().is_some_and(|blocks| {
            !blocks.is_empty()
                && blocks.iter().all(|block| {
                    matches!(block["type"].as_str(), Some("text" | "input_text"))
                        && block["text"].is_string()
                        && block.as_object().is_some_and(|object| object.len() == 2)
                })
        })
}

#[derive(Clone, Debug)]
pub(super) struct Original {
    pub accounts: Arc<HashSet<String>>,
    pub plan: Plan,
}

/// An unsubmitted transfer may lose its target between preflight and the
/// transport's final guard. Rebuild the original request *once*, retaining
/// the same account scope, mapping and wall-clock budget. The second pass
/// can never ask for the backup again.
pub(super) fn before_send(
    mut error: ApiError,
    policy: &RouteRequest,
    mapping: &ModelRoute,
    accounts: &Arc<HashSet<String>>,
) -> ApiError {
    if policy.target.is_some() && !policy.root.committed() && !policy.root.expired() {
        let mut request = policy.clone();
        request.root.disable_transfer();
        request.target = None;
        error.log_context.original = Some(Box::new(Original {
            accounts: Arc::clone(accounts),
            plan: Plan {
                request,
                mapping: mapping.clone(),
            },
        }));
    }
    error
}

/// Only a local rejection before the first POST may return to the source.
/// An upstream context error may have consumed work and cannot be replayed.
pub(super) fn route_error(
    error: ExecuteError,
    format: ErrorFormat,
    policy: &RouteRequest,
    mapping: &ModelRoute,
    accounts: &Arc<HashSet<String>>,
) -> ApiError {
    let unsent = matches!(
        error,
        ExecuteError::Pool(PoolError::RouteChanged) | ExecuteError::ContextLimit(_)
    );
    let error = upstream_error(error, format);
    if unsent {
        before_send(error, policy, mapping, accounts)
    } else {
        error
    }
}

/// A rejected *premium* may still fit the original key budget. Authentication,
/// persistence failures, equal-price requests and an empty source group must
/// retain the actual meter error instead of retrying a known unusable route.
pub(super) fn reservation_error(
    error: ApiError,
    lease: Option<&AccountLease>,
    premium: bool,
    policy: &RouteRequest,
    mapping: &ModelRoute,
    accounts: &Arc<HashSet<String>>,
) -> ApiError {
    if premium
        && error.status == axum::http::StatusCode::TOO_MANY_REQUESTS
        && lease.is_some_and(|lease| {
            lease.transferred() && lease.transfer_reason() != Some("claude_group_empty")
        })
    {
        before_send(error, policy, mapping, accounts)
    } else {
        error
    }
}

/// Store exactly the measurements checked after translation. A connection
/// wait can release and rearm the reservation before the request is sent.
pub(super) fn prepare_transfer(
    state: &AppState,
    lease: &mut AccountLease,
    metrics: &super::PayloadMetrics,
    max_output_tokens: Option<u32>,
) -> bool {
    let size = TransferSize {
        input_tokens: metrics.input_tokens,
        max_output_tokens,
        payload_bytes: metrics.bytes,
    };
    if !transfer_fits(state, lease.model(), size) {
        return false;
    }
    lease.set_transfer_size(size);
    true
}

pub(super) fn transfer_fits(state: &AppState, target: &str, size: TransferSize) -> bool {
    let context = &state.config.current().context;
    if size.payload_bytes > context.max_upstream_payload_bytes {
        return false;
    }
    // Read both limits from one catalog snapshot even during a model refresh.
    let limits = state
        .resolved_model_info(target)
        .and_then(|model| model.token_limits);
    let input = limits.as_ref().and_then(|limits| limits.max_input_tokens);
    let output = limits.and_then(|limits| limits.max_output_tokens);
    size.input_tokens <= super::safe_input_limit(context, false, input)
        && size
            .max_output_tokens
            .zip(output)
            .is_none_or(|(tokens, limit)| tokens <= limit)
}

/// Existing reservations are a token-to-credit heuristic. Never discount
/// them merely because the new model is cheaper. A preapproved premium must
/// be explicitly reserved before submitting the actual call.
pub(super) fn transfer_estimate(
    config: &Config,
    policy: &RouteRequest,
    transferred: bool,
    estimate: f64,
) -> f64 {
    if !transferred {
        return estimate;
    }
    let ratio = config
        .pool
        .untagged
        .as_ref()
        .and_then(|cfg| {
            cfg.claude
                .failover
                .iter()
                .find(|r| Some(&r.name) == policy.failover.as_ref())
        })
        .and_then(FailoverConfig::approved_quality)
        .map_or(1., |q| q.cost_ratio.max(1.));
    estimate * ratio
}
