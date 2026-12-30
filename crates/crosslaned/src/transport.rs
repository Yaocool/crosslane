//! Kiro generation admission and evidence. The transport can obtain a socket
//! later than the account preflight, and a 200 response can still end in an
//! upstream exception or a model entitlement refusal.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crosslane_core::account::Account;
use crosslane_core::config::AccountGroup;
use crosslane_kiro::{
    EndpointKey, GenerationAdmission, KiroClient, KiroError, KiroEvent, KiroResponse,
};
use crosslane_pool::{AccountLease, LeaseOutcome, PoolError, RefreshError, RefreshOutcome};
use crosslane_translate::{KiroPayload, RedactionSession, WebSearchResults};
use futures::future::BoxFuture;

use crate::state::AppState;

#[cfg(test)]
mod tests;

struct Dispatch<'a> {
    state: &'a AppState,
    lease: &'a AccountLease,
    account: &'a Account,
    generation_model: Option<&'a str>,
    committed: AtomicBool,
    detached: AtomicBool,
    retry: bool,
}

pub(crate) fn admission_error(error: PoolError) -> KiroError {
    match error {
        PoolError::QueueFull | PoolError::QueueTimeout => KiroError::stream_slot_timeout(0),
        _ => KiroError::unsent_route_change(),
    }
}

impl<'a> Dispatch<'a> {
    async fn prepare(
        state: &'a AppState,
        lease: &'a AccountLease,
        account: &'a Account,
        generation_model: Option<&'a str>,
        retry: bool,
    ) -> Result<Self, KiroError> {
        if lease.protected() {
            lease.rearm(retry).await.map_err(admission_error)?;
        }
        Ok(Self {
            state,
            lease,
            account,
            generation_model,
            committed: AtomicBool::new(false),
            detached: AtomicBool::new(false),
            retry: retry || lease.retrying(),
        })
    }

    fn rejected(&self, error: &KiroError) {
        let outcome = if self.committed.load(Ordering::Acquire) {
            generation_rejection(error, self.lease.transferred())
        } else {
            // This also covers a profile lookup and local serialization.
            LeaseOutcome::Local
        };
        self.lease.finish(outcome);
    }
}

impl GenerationAdmission for Dispatch<'_> {
    fn protected(&self) -> bool {
        self.lease.protected()
    }

    fn service(&self) -> &str {
        &self.lease.route().service
    }

    fn claude_account(&self) -> bool {
        self.lease.group() == Some(AccountGroup::Claude)
    }

    fn transferred(&self) -> bool {
        self.lease.transferred()
    }

    fn immediate_only(&self) -> bool {
        self.lease.transfer_reason() == Some("partial_relief")
    }

    fn retry(&self) -> bool {
        self.retry
    }

    #[cfg(feature = "claude-code-auto-mode")]
    fn validate_input(&self, original: &str, outgoing: &str) -> Result<(), KiroError> {
        let route = self.lease.route();
        // Only the classifier sends an auxiliary generation. Hosted searches
        // use the separate search transport and never enter this hook.
        if route.auxiliary && route.exact_model {
            let cfg = self.state.config.current();
            let review = &cfg.claude_code.auto_mode;
            if !review.enabled
                || review.classifier_model != route.source
                || !crate::http::review_input_preserved(original, outgoing)
            {
                return Err(KiroError::unsent_route_change());
            }
        }
        Ok(())
    }

    fn record_429(&self) {
        self.lease.record_429();
    }

    fn cancelled_rejection(&self, status: u16, retry_after_ms: u64) {
        // Without the body we know the status, not a broader scope or
        // a permanent loss of model access. Never treat it as mere cancel.
        let outcome = match status {
            401 => LeaseOutcome::Auth { retry_after_ms },
            429 | 503 => LeaseOutcome::Capacity { retry_after_ms },
            408 | 500..=599 if self.lease.transferred() => {
                LeaseOutcome::TransferFailure { retry_after_ms }
            }
            _ => LeaseOutcome::Failure,
        };
        self.lease.finish(outcome);
    }

    fn blocked(&self) {
        if !self.detached.swap(true, Ordering::AcqRel) {
            self.lease.finish(LeaseOutcome::Local);
        }
    }

    fn remaining(&self) -> Option<Duration> {
        self.lease.route().root.remaining()
    }

    fn wait_until_expired(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.lease.route().root.wait_until_expired())
    }

    fn waited_ms(&self) -> u64 {
        self.lease.route().root.waited_ms()
    }

    fn waiting(&self) -> Result<Box<dyn Send + '_>, KiroError> {
        let wait = self.lease.wait_for_stream().map_err(admission_error)?;
        Ok(Box::new(wait))
    }

    fn max_duration(&self) -> Option<Duration> {
        if !self.lease.transferred() {
            return None;
        }
        let name = self.lease.route().failover.as_ref()?;
        let config = self.state.config.routing();
        let rule = config
            .pool
            .untagged
            .as_ref()?
            .claude
            .failover
            .iter()
            .find(|rule| rule.enabled && rule.name == *name)?;
        Some(Duration::from_millis(
            rule.approved_quality()?.max_duration_ms,
        ))
    }

    fn commit(&self, withdrawn: bool) -> BoxFuture<'_, Result<(), KiroError>> {
        Box::pin(async move {
            if !self.lease.protected() {
                // The scheduler may have been enabled or the account's
                // scope revoked while the legacy request waited for a stream.
                self.state
                    .pool()
                    .commit_legacy(self.lease, self.account)
                    .map_err(admission_error)?;
                if let Some(model) = self
                    .generation_model
                    .filter(|_| !self.lease.route().auxiliary)
                {
                    self.lease.route().root.record_legacy_send(model);
                }
                self.committed.store(true, Ordering::Release);
                return Ok(());
            }
            if self.lease.transferred() {
                self.state.sync_stream_load();
            }
            if withdrawn || self.detached.load(Ordering::Acquire) {
                self.lease.try_rearm().await.map_err(admission_error)?;
            }
            // The HTTP request was built using this exact credential. Never
            // validate a freshly refreshed identity then send the old token.
            if !self.state.transfer_still_valid(self.lease) || self.lease.route().root.expired() {
                return Err(KiroError::unsent_route_change());
            }
            self.lease
                .commit_for(self.account)
                .map_err(admission_error)?;
            self.committed.store(true, Ordering::Release);
            Ok(())
        })
    }
}

impl AppState {
    /// Refresh between periodic ticks at route selection and transfer commit.
    /// Read the transport counters before taking the account scheduler lock.
    pub(crate) fn sync_stream_load(&self) {
        let usage = self.kiro().stream_capacity();
        self.pool().set_shared_load(
            usage.available(true),
            usage.available(false),
            usage.native_waiting,
            usage.waiting,
        );
    }

    /// A refresh that started consuming a credential must finish its own
    /// coordination and persistence even if the waiting request times out.
    /// Only the refresh runs independently. No downstream work does.
    pub(crate) async fn refresh_rejected_token(
        self: &Arc<Self>,
        lease: &AccountLease,
        rejected: &str,
    ) -> Result<Result<RefreshOutcome, RefreshError>, PoolError> {
        if !lease.current_identity().await {
            return Err(PoolError::RouteChanged);
        }
        let state = Arc::clone(self);
        let id = lease.account_id();
        let token = rejected.to_owned();
        let refresh = async move {
            state
                .refresh_account_token_after_auth_failure(&state.pool(), &id, &token)
                .await
        };
        if !lease.protected() {
            return Ok(refresh.await);
        }
        let result = lease
            .route()
            .root
            .run_wait(async { tokio::spawn(refresh).await })
            .await?
            .map_err(|_| PoolError::RouteChanged)?;
        if !lease.current_identity().await {
            return Err(PoolError::RouteChanged);
        }
        Ok(result)
    }

    pub(crate) async fn generate_leased(
        self: &Arc<Self>,
        lease: &AccountLease,
        account: &Account,
        payload: &KiroPayload,
    ) -> Result<KiroResponse, KiroError> {
        let prepared = self.prepare_generation_payload(payload);
        self.send_leased(lease, &self.kiro(), account, &prepared, false, None)
            .await
    }

    pub(crate) async fn retry_leased(
        self: &Arc<Self>,
        lease: &AccountLease,
        account: &Account,
        payload: &KiroPayload,
    ) -> Result<KiroResponse, KiroError> {
        let prepared = self.prepare_generation_payload(payload);
        self.send_leased(lease, &self.kiro(), account, &prepared, true, None)
            .await
    }

    #[cfg(feature = "crs")]
    pub(crate) async fn generate_prepared_with_client_leased(
        self: &Arc<Self>,
        lease: &AccountLease,
        client: &KiroClient,
        account: &Account,
        payload: &KiroPayload,
    ) -> Result<KiroResponse, KiroError> {
        self.send_leased(lease, client, account, payload, false, None)
            .await
    }

    #[cfg(feature = "crs")]
    pub(crate) async fn retry_prepared_with_client_leased(
        self: &Arc<Self>,
        lease: &AccountLease,
        client: &KiroClient,
        account: &Account,
        payload: &KiroPayload,
    ) -> Result<KiroResponse, KiroError> {
        self.send_leased(lease, client, account, payload, true, None)
            .await
    }

    #[cfg(feature = "crs")]
    pub(crate) async fn generate_at_endpoint_isolated_with_client_leased(
        self: &Arc<Self>,
        lease: &AccountLease,
        client: &KiroClient,
        account: &Account,
        payload: &KiroPayload,
        endpoint: EndpointKey,
    ) -> Result<KiroResponse, KiroError> {
        self.send_leased(lease, client, account, payload, true, Some(endpoint))
            .await
    }

    #[cfg(feature = "crs")]
    pub(crate) async fn generate_runtime_isolated_with_client_leased(
        self: &Arc<Self>,
        lease: &AccountLease,
        client: &KiroClient,
        account: &Account,
        payload: &KiroPayload,
        previous_endpoint: EndpointKey,
    ) -> Option<Result<KiroResponse, KiroError>> {
        if !client.runtime_isolated_retry_eligible(account, payload, previous_endpoint) {
            return None;
        }
        Some(
            self.send_leased(
                lease,
                client,
                account,
                payload,
                true,
                Some(EndpointKey::Runtime),
            )
            .await,
        )
    }

    async fn send_leased(
        self: &Arc<Self>,
        lease: &AccountLease,
        client: &KiroClient,
        account: &Account,
        payload: &KiroPayload,
        retry: bool,
        isolated: Option<EndpointKey>,
    ) -> Result<KiroResponse, KiroError> {
        let model = &payload
            .conversation_state
            .current_message
            .user_input_message
            .model_id;
        if (lease.protected() || lease.route().exact_model)
            && !model.eq_ignore_ascii_case(lease.model())
        {
            lease.finish(LeaseOutcome::Local);
            return Err(KiroError::unsent_route_change());
        }
        let guard = Dispatch::prepare(self, lease, account, Some(model), retry).await?;
        let result = match isolated {
            #[cfg(feature = "crs")]
            Some(key) => {
                client
                    .generate_isolated_with_admission(account, payload, key, Some(&guard))
                    .await
            }
            _ => {
                client
                    .generate_with_admission(account, payload, None, Some(&guard))
                    .await
            }
        };
        // This is also the dispatch point for auth retries, internal tool
        // continuations and probes that never re-enter the main dispatcher.
        if let Err(error) = &result {
            if lease.protected() {
                guard.rejected(error);
            }
            if guard.committed.load(Ordering::Acquire)
                && error.status.is_some()
                && !error.is_auth()
                && !error.is_local_overload()
                && error.is_quota()
                && !access_restricted(&error.message)
            {
                if let Err(error) = self.record_generation_quota(lease).await {
                    tracing::error!(account_id = %account.id, %error, "failed to persist upstream quota exhaustion");
                }
            }
        }
        if !lease.protected() {
            if !result
                .as_ref()
                .is_err_and(|error| error.is_unsent_route_change())
                && lease.current_grant().await
            {
                self.record_generation_feedback(account, payload, &result);
            }
            return result;
        }
        if guard.committed.load(Ordering::Acquire)
            && !result
                .as_ref()
                .is_err_and(|error| error.is_local_overload() || error.status == Some(401))
            && lease.current_grant().await
        {
            if result.as_ref().is_err_and(|error| {
                error.status.is_some()
                    && access_restricted(&error.message)
                    && !crate::alerts::model_unavailable(&error.message)
            }) {
                self.model_alerts
                    .unavailable("kiro", &account.id, lease.model());
            }
            self.record_generation_feedback(account, payload, &result);
        }
        result
    }

    pub(crate) async fn record_generation_quota(
        self: &Arc<Self>,
        lease: &AccountLease,
    ) -> anyhow::Result<()> {
        if !self.pool().record_lease_quota_error(lease).await {
            return Ok(());
        }
        let result = crate::tasks::persist_pool_accounts(self).await;
        crate::alerts::sync_account_quota(self, &lease.account_id()).await;
        crate::alerts::sync_service_quota(self).await;
        result
    }

    pub(crate) async fn web_search_leased(
        &self,
        lease: &AccountLease,
        account: &Account,
        query: &str,
        redaction: &RedactionSession,
        retry: bool,
    ) -> Result<WebSearchResults, KiroError> {
        let client = self.kiro();
        let guard = Dispatch::prepare(self, lease, account, None, retry).await?;
        let result = client
            .web_search_with_admission(account, query, redaction, Some(&guard))
            .await;
        if !lease.protected() {
            return result;
        }
        // Tool availability is independent of generation availability. Only
        // a confirmed credential rejection is shared by both transports.
        let outcome = match &result {
            Ok(_) => LeaseOutcome::ToolSuccess,
            Err(error) if guard.committed.load(Ordering::Acquire) && error.status == Some(401) => {
                LeaseOutcome::Auth {
                    retry_after_ms: error.cooldown_ms().unwrap_or_default(),
                }
            }
            _ => LeaseOutcome::Local,
        };
        lease.finish(outcome);
        result
    }
}

pub(crate) fn access_restricted(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("your access to this model is restricted")
        || lower.contains("model access denied")
        || lower.contains("modelaccessdenied")
        || lower.contains("modelaccessrevoked")
        || lower.contains("model access revoked")
        || lower.contains("access to this model is denied")
        || lower.contains("model_access_denied")
        || lower.contains("model_access_revoked")
}

fn generation_rejection(error: &KiroError, transferred: bool) -> LeaseOutcome {
    let outcome = rejection(error);
    let internal_event = error.endpoint == "event-stream"
        && error.message.split_once(':').is_some_and(|(kind, _)| {
            kind.eq_ignore_ascii_case("InternalServerException")
                || kind.eq_ignore_ascii_case("InternalServerError")
        });
    // A gateway outage is evidence against this transfer destination, but
    // never a reason to quarantine every model on the account. Preserve
    // narrower quota, payload, token and model diagnoses.
    if transferred
        && outcome == LeaseOutcome::Failure
        && (matches!(error.status, Some(408 | 500..=599)) || internal_event)
        && !error.is_quota()
        && !error.is_request_rejection()
    {
        return LeaseOutcome::TransferFailure {
            retry_after_ms: error.cooldown_ms().unwrap_or_default(),
        };
    }
    outcome
}

fn rejection(error: &KiroError) -> LeaseOutcome {
    if error.is_local_overload() || error.endpoint == "model-policy" {
        return LeaseOutcome::Local;
    }
    if error.status.is_none() && error.endpoint != "event-stream" {
        // A lost HTTP connection carries no authoritative supplier response.
        // Error text can include endpoint paths such as "/authentication/".
        // Keep transport failures in the capacity breaker without inferring
        // a revoked token, lost model, or retry hint from diagnostic text.
        return LeaseOutcome::Capacity { retry_after_ms: 0 };
    }
    let retry_after_ms = error.cooldown_ms().unwrap_or_default();
    if error.status == Some(401) {
        return LeaseOutcome::Auth { retry_after_ms };
    }
    if access_restricted(&error.message) {
        return LeaseOutcome::Unavailable { retry_after_ms };
    }
    if error.is_quota() {
        return LeaseOutcome::Failure;
    }
    let event_unavailable = error.message.starts_with("serviceUnavailableError:")
        || error.message.starts_with("ServiceUnavailableException:");
    if error.is_model_capacity_error()
        || matches!(error.status, Some(429 | 503))
        || event_unavailable
    {
        let scope = error.message.find('{').and_then(|index| {
            serde_json::from_str::<serde_json::Value>(&error.message[index..]).ok()
        });
        let scope = scope
            .as_ref()
            .and_then(|v| v.get("scope").or_else(|| v.get("limitScope")))
            .and_then(|v| v.as_str())
            .map(str::to_ascii_lowercase);
        return match scope.as_deref() {
            Some("service" | "region" | "endpoint") => LeaseOutcome::Region { retry_after_ms },
            Some("target" | "model") => LeaseOutcome::Shared { retry_after_ms },
            _ => LeaseOutcome::Capacity { retry_after_ms },
        };
    }
    if crate::alerts::model_unavailable(&error.message) {
        return LeaseOutcome::Unavailable { retry_after_ms };
    }
    if error.is_request_rejection() {
        return LeaseOutcome::Failure;
    }
    if error.is_auth() {
        return LeaseOutcome::Auth { retry_after_ms };
    }
    LeaseOutcome::Failure
}

/// One physical generation only. No event contents are retained. An upstream
/// 200 with a refusal or an empty event stream is never a recovery success.
#[derive(Default)]
pub(crate) struct RoundFeedback {
    content: bool,
    upstream_work: bool,
    upstream_error: bool,
    refusal: bool,
    unavailable: bool,
    quota: bool,
    terminal_error: Option<LeaseOutcome>,
}

impl RoundFeedback {
    /// Inspect evidence from the upstream before filters take ownership of
    /// the event. Even discarded work can rule out a safe replay, but none
    /// of it proves that a useful response has reached the output stream.
    pub(crate) fn observe(&mut self, event: &KiroEvent, lease: &AccountLease) {
        // A typed terminal failure is definitive even on a legacy route.
        // Otherwise a 200 with USAGE_LIMIT_REACHED can be returned as partial
        // success or mistaken for an empty generation worth replaying.
        if lease.policy_active()
            || matches!(
                event,
                KiroEvent::MessageMetadata { .. }
                    | KiroEvent::Usage { .. }
                    | KiroEvent::Error { .. }
            )
        {
            self.observe_generation_event(event, lease.transferred());
        }
    }

    pub(crate) fn observe_event(&mut self, event: &KiroEvent) -> bool {
        self.observe_generation_event(event, false)
    }

    fn observe_generation_event(&mut self, event: &KiroEvent, transferred: bool) -> bool {
        let effective = match event {
            KiroEvent::AssistantResponse { content } => {
                let meaningful = !content.trim().is_empty();
                self.content |= meaningful;
                meaningful
            }
            KiroEvent::ToolUse {
                name, input_delta, ..
            } => {
                let meaningful = !name.trim().is_empty() || !input_delta.trim().is_empty();
                self.content |= meaningful;
                meaningful
            }
            KiroEvent::Reasoning {
                content,
                signature,
                redacted_content,
            } => !content.trim().is_empty() || signature.is_some() || redacted_content.is_some(),
            KiroEvent::TaggedSummary { content } => !content.trim().is_empty(),
            KiroEvent::MessageMetadata { usage } | KiroEvent::Usage { usage } => {
                let metadata = usage
                    .get("metadataEvent")
                    .or_else(|| usage.get("messageMetadataEvent"))
                    .or_else(|| usage.get("usageEvent"))
                    .unwrap_or(usage);
                let reason = metadata["stopReason"]
                    .as_str()
                    .unwrap_or_default()
                    .to_ascii_uppercase();
                let reason = reason.as_str();
                let status = match reason {
                    "SERVICE_UNAVAILABLE" => Some(503),
                    "THROTTLED" | "RATE_LIMITED" | "RATE_LIMIT_EXCEEDED" => Some(429),
                    "INVALID_TOKEN" | "EXPIRED_TOKEN" | "UNAUTHORIZED" | "INVALID_GRANT" => {
                        Some(401)
                    }
                    "QUOTA_EXCEEDED" | "USAGE_LIMIT_REACHED" | "CREDITS_EXHAUSTED" => Some(402),
                    _ => None,
                };
                if reason == "CONTENT_FILTERED" {
                    self.refusal = true;
                    self.unavailable |= ["explanation", "category"].iter().any(|key| {
                        metadata["stopDetails"]["refusal"][*key]
                            .as_str()
                            .is_some_and(access_restricted)
                    });
                } else if access_restricted(reason)
                    || crate::alerts::model_unavailable(reason)
                    || status.is_some()
                    || matches!(reason, "ERROR" | "FAILED")
                {
                    let error = KiroError {
                        status,
                        endpoint: "event-stream".into(),
                        message: serde_json::json!({
                            "reason":reason,
                            "scope":metadata.get("scope").or_else(||metadata.get("limitScope")),
                            "retryAfterMilliseconds":metadata.get("retryAfterMilliseconds"),
                        })
                        .to_string(),
                    };
                    // Kiro can also close an HTTP 200 with a failed generation.
                    // Keep that evidence specific to transfers. Quota, refusal
                    // and explicit unavailability have dedicated paths.
                    let outcome = if transferred
                        && matches!(reason, "ERROR" | "FAILED")
                        && !self.quota
                        && !self.refusal
                        && !self.unavailable
                    {
                        LeaseOutcome::TransferFailure {
                            retry_after_ms: error.cooldown_ms().unwrap_or_default(),
                        }
                    } else {
                        rejection(&error)
                    };
                    self.quota |= error.is_quota();
                    self.unavailable |= matches!(outcome, LeaseOutcome::Unavailable { .. });
                    self.terminal_error = Some(outcome);
                }
                false
            }
            KiroEvent::Error { kind, message } => {
                self.upstream_error = true;
                self.quota |= crosslane_kiro::client::text_is_quota_error(kind)
                    || crosslane_kiro::client::text_is_quota_error(message);
                self.unavailable |= access_restricted(kind) || access_restricted(message);
                self.refusal |= kind.eq_ignore_ascii_case("CONTENT_FILTERED") || self.unavailable;
                false
            }
            _ => false,
        };
        self.upstream_work |= effective;
        effective
    }

    pub(crate) fn refused(&self) -> bool {
        self.refusal
    }

    pub(crate) fn upstream_work(&self) -> bool {
        self.upstream_work
    }

    /// Only an explicit upstream rejection before any work, including
    /// reasoning or buffered tool output, can be considered for retry.
    pub(crate) fn rejected_before_output(&self) -> bool {
        self.upstream_error && !self.upstream_work && !self.refusal
    }

    pub(crate) fn failed_terminal(&self) -> bool {
        self.terminal_error.is_some()
    }

    pub(crate) fn quota_exhausted(&self) -> bool {
        self.quota
    }

    pub(crate) fn terminal_message(&self) -> &'static str {
        if self.quota {
            "upstream quota exhausted"
        } else {
            "upstream generation failed in terminal metadata"
        }
    }

    /// The account is fixed before legacy credit overrides and model
    /// fallback. Evidence applies only to the model in the actual payload.
    pub(crate) async fn notify_if_unavailable(
        &self,
        state: &AppState,
        lease: &AccountLease,
        wire_model: &str,
    ) {
        if self.unavailable && lease.current_grant().await {
            state
                .model_alerts
                .unavailable("kiro", &lease.account_id(), wire_model);
        }
    }

    pub(crate) fn conclusion(&self, success: bool) -> LeaseOutcome {
        if let Some(outcome) = self.terminal_error {
            outcome
        } else if self.unavailable {
            LeaseOutcome::Unavailable { retry_after_ms: 0 }
        } else if success && self.content && !self.refusal && !self.upstream_error {
            LeaseOutcome::Success
        } else {
            LeaseOutcome::Failure
        }
    }

    pub(crate) fn finish(&self, lease: &AccountLease, success: bool) {
        lease.finish(self.conclusion(success));
    }

    /// An internal tool call may be valid without being a delivered answer.
    /// Keep it neutral for recovery, preserving any upstream rejection.
    pub(crate) fn finish_internal_tool(&self, lease: &AccountLease) {
        lease.finish(match self.conclusion(true) {
            LeaseOutcome::Success => LeaseOutcome::ToolSuccess,
            other => other,
        });
    }

    pub(crate) fn error(&self, lease: &AccountLease, error: &KiroError) {
        lease.finish(if let Some(outcome) = self.terminal_error {
            outcome
        } else if self.unavailable {
            LeaseOutcome::Unavailable {
                retry_after_ms: error.cooldown_ms().unwrap_or_default(),
            }
        } else if self.refusal {
            LeaseOutcome::Failure
        } else {
            generation_rejection(error, lease.transferred())
        });
    }
}
