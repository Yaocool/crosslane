//! Claude Code server-side tool review for Kiro Messages. Keep the original
//! model route, authorization and accounting distinct from the review call.
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{to_bytes, Bytes};
use axum::http::{header, HeaderMap, HeaderValue};
use crosslane_core::client_context::ClientContext;
use crosslane_core::config::{AutoModeConfig, Config};
use crosslane_pool::{RequestBudget, RouteRequest};
use crosslane_translate::model::ModelRoute;
use crosslane_translate::{ClaudeRequest, ErrorFormat};
use serde_json::{json, Value};
use uuid::Uuid;

use super::provider_gateway::{
    authorize_model, authorize_provider, ensure_model_enabled, SelectedProviderRoute,
};
use super::{
    authenticate, is_claude_user_agent, kiro_route, request, AuthenticatedApiKey, ServiceHttpState,
};
use crate::state::AdmissionGuard;

mod policy;
mod response;

pub(crate) use policy::review_input_preserved;
use policy::{Call, Evidence};

const REVIEW_PATH: &str = "/internal/claude-code/auto-mode";
const REVIEW_AGENT: &str = "crosslane-auto-mode";

pub(super) struct Review {
    service: ServiceHttpState,
    settings: AutoModeConfig,
    accounts: Arc<HashSet<String>>,
    key: Option<AuthenticatedApiKey>,
    auth: HeaderMap,
    connection: AdmissionGuard,
    admission: AdmissionGuard,
    parent: String,
    evidence: Option<Evidence>,
}

impl Review {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn capture(
        service: &ServiceHttpState,
        route: &SelectedProviderRoute,
        accounts: &Arc<HashSet<String>>,
        headers: &HeaderMap,
        key: Option<&AuthenticatedApiKey>,
        client: &ClientContext,
        trace_id: &str,
        connection: &AdmissionGuard,
        admission: &AdmissionGuard,
        request: &ClaudeRequest,
    ) -> Option<Box<Self>> {
        let mut safeguards = request
            .extra
            .get("safeguards")?
            .as_array()?
            .iter()
            .filter(|s| s["type"] == "dangerous_tool_use");
        let context = &safeguards.next()?["classifier_context"];
        let settings = service.app.config.current().claude_code.auto_mode.clone();
        if !settings.enabled
            || route.provider_kind != "kiro"
            || route.provider_id.as_str() != settings.provider
            || !headers
                .get_all("anthropic-beta")
                .iter()
                .filter_map(|v| v.to_str().ok())
                .flat_map(|v| v.split(','))
                .any(|v| v.trim().starts_with("dangerous-tool-use-"))
        {
            return None;
        }
        if !headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(is_claude_user_agent)
            && !crate::http::client_context::has_claude_metadata(client, request.metadata.as_ref())
        {
            return None;
        }
        let evidence = if safeguards.next().is_none() {
            Evidence::new(context, &request.messages)
        } else {
            None
        };
        let mut auth = HeaderMap::new();
        for name in ["x-api-key", "anthropic-api-key", "authorization"] {
            if let Some(value) = headers.get(name) {
                auth.insert(name, value.clone());
            }
        }
        Some(Box::new(Self {
            service: service.clone(),
            settings,
            accounts: Arc::clone(accounts),
            key: key.cloned(),
            auth,
            connection: connection.clone(),
            admission: admission.clone(),
            parent: trace_id.to_owned(),
            evidence,
        }))
    }

    async fn results(&self, calls: &[Call], valid: bool) -> Value {
        // A text-only turn still advertises that review is available.
        let started = Instant::now();
        let trace = format!("trace_{}", Uuid::new_v4().simple());
        let result = if !valid {
            Err("invalid_tools")
        } else if calls.is_empty() {
            Ok(json!({}))
        } else if let Some(_slot) = self.service.app.auto_mode_reviews.try_acquire() {
            // Never inherit a committed main model, wait budget or retry state.
            let review = RequestBudget::new().scope(self.classify(calls, &trace));
            tokio::time::timeout(Duration::from_secs(self.settings.timeout_secs), review)
                .await
                .unwrap_or(Err("timeout"))
        } else {
            Err("busy")
        };
        let outcome = result.as_ref().err().copied().unwrap_or("evaluated");
        let decisions = result.unwrap_or_else(|reason| policy::unavailable(calls, reason));
        if !calls.is_empty() || !valid {
            let flagged = decisions.as_object().map_or(0, |m| {
                m.values().filter(|d| d["outcome"] == "flagged").count()
            });
            tracing::info!(event="proxy.claude_code.auto_mode", trace_id=%self.parent,
                review_trace_id=%trace, classifier_model=%self.settings.classifier_model,
                tool_count=calls.len(), flagged, outcome, duration_ms=started.elapsed().as_millis() as u64,
                "Claude Code tool review finished");
        }
        json!([{"type":"dangerous_tool_use","status":{"type":"available","tool_uses":decisions}}])
    }

    // A review may outlive a key rotation, ACL update or feature toggle.
    // Recheck both before sending evidence and before returning a verdict.
    fn authorize(&self, cfg: &Config) -> Result<(), &'static str> {
        let service = &self.service;
        let model = &self.settings.classifier_model;
        let current = cfg
            .proxy_service
            .iter()
            .find(|s| s.id == service.service.id && s.enabled)
            .ok_or("authorization")?;
        if cfg.claude_code.auto_mode != self.settings {
            return Err("config_changed");
        }
        // This internal request does not run public provider selection.
        // Access scopes alone do not establish that Kiro is still enabled.
        if !cfg.effective_providers().iter().any(|provider| {
            provider.id == self.settings.provider && provider.kind == "kiro" && provider.enabled
        }) {
            return Err("provider_disabled");
        }
        let key =
            authenticate(service, &self.auth, ErrorFormat::Claude).map_err(|_| "authorization")?;
        if key != self.key
            || (!current.api_key_ids.is_empty()
                && !key
                    .as_ref()
                    .is_some_and(|k| current.api_key_ids.contains(&k.id)))
        {
            return Err("authorization");
        }
        authorize_provider(cfg, current, key.as_ref(), "kiro", ErrorFormat::Claude)
            .map_err(|_| "authorization")?;
        authorize_model(key.as_ref(), "kiro", model, ErrorFormat::Claude)
            .map_err(|_| "authorization")?;
        ensure_model_enabled(cfg, model, ErrorFormat::Claude).map_err(|_| "model_disabled")
    }

    async fn classify(&self, calls: &[Call], trace: &str) -> Result<Value, &'static str> {
        let service = &self.service;
        let model = &self.settings.classifier_model;
        let body = self
            .evidence
            .as_ref()
            .ok_or("invalid_context")?
            .request(model, calls)?;
        let members = service.account_ids().await;
        let accounts: HashSet<_> = members.intersection(&self.accounts).cloned().collect();
        if accounts.is_empty() {
            return Err("no_accounts");
        }
        let cfg = service.app.config.current();
        self.authorize(&cfg)?;

        // Run the ordinary non-streaming Kiro pipeline for admission, model
        // authorization, redaction, credit reservation, metering and usage logs.
        // A dedicated pre-resolved plan prevents wildcard/credit remapping.
        let policy = RouteRequest {
            service: service.service.id.clone(),
            key: self.key.as_ref().map_or_else(String::new, |k| k.id.clone()),
            source: model.clone(),
            exact_model: true,
            auxiliary: true,
            ..Default::default()
        };
        policy.bind_guarded_policy(&cfg);
        let plan = kiro_route::Plan {
            request: policy,
            mapping: ModelRoute {
                original: model.clone(),
                mapped: model.clone(),
                rule: None,
                rule_index: None,
            },
        };
        let route = SelectedProviderRoute {
            provider_id: crosslane_core::provider::ProviderId::parse("kiro")
                .expect("static provider ID"),
            provider_kind: "kiro".into(),
            original_model: model.clone(),
            upstream_model: model.clone(),
            mapping_rule: None,
            lock_kiro_mapping: true,
            kiro_mapping_source: None,
            enable_model_fallback: false,
            web_search_operation: false,
            failover_timeout_ms: 0,
            body: Bytes::from(body),
            automatic: false,
            account_pool: None,
            continuation_account: None,
            account_ids: None,
        };
        let mut headers = HeaderMap::new();
        headers.insert(header::USER_AGENT, HeaderValue::from_static(REVIEW_AGENT));
        let started = Instant::now();
        let (response, _) = Box::pin(request::handle_claude_route_inner(
            service.clone(),
            trace.to_owned(),
            REVIEW_PATH.into(),
            headers,
            route,
            self.key.clone(),
            self.connection.clone(),
            self.admission.clone(),
            &ClientContext::default(),
            String::new(),
            Some(Box::new(kiro_route::Original {
                accounts: Arc::new(accounts),
                plan,
            })),
        ))
        .await
        .map_err(|error| {
            super::entrypoints::record_failed_request(
                &service.app,
                trace,
                REVIEW_PATH,
                REVIEW_AGENT,
                model,
                started,
                &error,
            );
            "upstream_error"
        })?;
        if !response.status().is_success() {
            return Err("upstream_error");
        }
        let data = to_bytes(response.into_body(), 128 * 1024)
            .await
            .map_err(|_| "invalid_verdict")?;
        self.authorize(&service.app.config.current())?;
        policy::decisions(&data, calls)
    }
}
