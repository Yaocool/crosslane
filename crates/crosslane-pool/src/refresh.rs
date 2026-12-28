//! IdC refresh-token flow with per-account stampede prevention.

use std::future::{ready, Future};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crosslane_core::account::{Account, AuthMethod, Credentials};
use crosslane_core::config::DEFAULT_KIRO_IDE_VERSION;
use crosslane_kiro::identity::ide_auth_user_agent;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::RwLockWriteGuard;

use crate::{AccountHealth, AccountPool, AccountState};

const SOCIAL_REFRESH_URL: &str = "https://prod.us-east-1.auth.desktop.kiro.dev/refreshToken";

#[derive(Debug, Error, Clone)]
pub enum RefreshError {
    #[error("account not found")]
    NotFound,
    #[error("account does not contain refreshable credentials")]
    NotRefreshable,
    #[error("token refresh failed: {0}")]
    Upstream(String),
    #[error("refreshed credentials could not be persisted: {0}")]
    Persistence(String),
    #[error("failed to reload credentials after the refresh token was rejected: {0}")]
    CredentialReload(String),
}

/// Credential fields produced by one successful token refresh.
#[derive(Clone)]
pub struct RefreshedCredentials {
    pub account_id: String,
    pub credentials: Credentials,
    pub profile_arn: Option<String>,
    // The grant consumed by this refresh. Never persist or log this snapshot.
    origin: Account,
}

impl RefreshedCredentials {
    pub fn for_account(
        origin: Account,
        credentials: Credentials,
        profile_arn: Option<String>,
    ) -> Self {
        Self {
            account_id: origin.id.clone(),
            credentials,
            profile_arn,
            origin,
        }
    }

    /// Operator edits and usage probes may overlap refresh. Reusing an account
    /// ID for another principal or another device must never inherit its grant.
    pub fn same_owner(left: &Account, right: &Account) -> bool {
        left.id == right.id
            && left.created_at == right.created_at
            && left.machine_id == right.machine_id
            && crate::scheduling::same_identity(left, right)
    }

    /// The caller may already have installed the response in memory, while
    /// durable storage must still hold the original grant or that same result.
    pub fn applies_to(&self, current: &Account) -> bool {
        Self::same_owner(&self.origin, current)
            && (matches_grant(
                current,
                &self.origin.credentials,
                self.origin.profile_arn.as_deref(),
            ) || matches_grant(
                current,
                &self.credentials,
                self.profile_arn
                    .as_deref()
                    .or(self.origin.profile_arn.as_deref()),
            ))
    }
}

/// Credential state reloaded from the durable account source after an IdC
/// refresh token was rejected.
#[derive(Clone)]
pub struct ReloadedCredentials {
    pub credentials: Credentials,
    pub profile_arn: Option<String>,
}

/// The reload hook may replace an unverified grant with a fresh AccountState.
/// Release the old health marker when handing off, including on cancellation.
struct Refreshing<'a> {
    state: &'a Arc<AccountState>,
    installed: bool,
}

impl<'a> Refreshing<'a> {
    fn begin(state: &'a Arc<AccountState>) -> Self {
        state.begin_refresh();
        Self {
            state,
            installed: false,
        }
    }
}

impl Drop for Refreshing<'_> {
    fn drop(&mut self) {
        self.state.restore_health_after_refresh(self.installed);
    }
}

/// Result of a refresh operation. A persistence error is deliberately carried
/// as a warning: the upstream may have already invalidated the previous
/// refresh token, so rolling memory back would make the account unusable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshOutcome {
    pub changed: bool,
    pub persistence_error: Option<String>,
}

impl RefreshOutcome {
    fn unchanged() -> Self {
        Self {
            changed: false,
            persistence_error: None,
        }
    }

    fn changed() -> Self {
        Self {
            changed: true,
            persistence_error: None,
        }
    }

    pub fn persisted(&self) -> bool {
        self.persistence_error.is_none()
    }
}

enum RefreshRequestFailure {
    NotRefreshable,
    Upstream {
        status: Option<u16>,
        message: String,
    },
}

impl RefreshRequestFailure {
    fn status(&self) -> Option<u16> {
        match self {
            Self::NotRefreshable => None,
            Self::Upstream { status, .. } => *status,
        }
    }

    fn into_refresh_error(self) -> RefreshError {
        match self {
            Self::NotRefreshable => RefreshError::NotRefreshable,
            Self::Upstream { message, .. } => RefreshError::Upstream(message),
        }
    }
}

#[derive(Clone)]
pub struct TokenRefresher {
    client: Client,
    before_expiry_secs: i64,
    ide_version: String,
    endpoint_override: Option<String>,
}

impl TokenRefresher {
    pub fn new(before_expiry_secs: i64) -> Result<Self, RefreshError> {
        Ok(Self {
            client: Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .timeout(Duration::from_secs(30))
                .build()
                .map_err(|error| RefreshError::Upstream(error.to_string()))?,
            before_expiry_secs,
            ide_version: DEFAULT_KIRO_IDE_VERSION.into(),
            endpoint_override: None,
        })
    }

    pub fn configure(&mut self, before_expiry_secs: i64, ide_version: &str) {
        self.before_expiry_secs = before_expiry_secs;
        self.ide_version = ide_version.to_owned();
    }

    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint_override = Some(endpoint.into());
        self
    }

    pub async fn refresh_account(
        &self,
        pool: &AccountPool,
        account_id: &str,
        force: bool,
    ) -> Result<bool, RefreshError> {
        self.refresh_account_and_persist(pool, account_id, force, |_| ready(Ok(())))
            .await
            .map(|outcome| outcome.changed)
    }

    /// Refreshes one account and keeps its singleflight guard until the
    /// rotated credentials have been durably committed by `persist`.
    pub async fn refresh_account_and_persist<F, Fut>(
        &self,
        pool: &AccountPool,
        account_id: &str,
        force: bool,
        persist: F,
    ) -> Result<RefreshOutcome, RefreshError>
    where
        F: FnOnce(RefreshedCredentials) -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        self.refresh_account_with_hooks(pool, account_id, force, None, || ready(Ok(None)), persist)
            .await
    }

    /// Refreshes one account with a durable credential reload fallback for an
    /// IdC `400 invalid_request` response.
    pub async fn refresh_account_and_persist_with_reload<R, RFut, P, PFut>(
        &self,
        pool: &AccountPool,
        account_id: &str,
        force: bool,
        reload: R,
        persist: P,
    ) -> Result<RefreshOutcome, RefreshError>
    where
        R: FnOnce() -> RFut,
        RFut: Future<Output = Result<Option<ReloadedCredentials>, String>>,
        P: FnOnce(RefreshedCredentials) -> PFut,
        PFut: Future<Output = Result<(), String>>,
    {
        self.refresh_account_with_hooks(pool, account_id, force, None, reload, persist)
            .await
    }

    /// Refreshes after an upstream authentication failure. `rejected_access_token`
    /// must be the exact token used by the failed request, allowing late
    /// followers to reuse a refresh that completed before they acquired the
    /// per-account singleflight lock.
    pub async fn refresh_after_auth_failure_and_persist<R, RFut, P, PFut>(
        &self,
        pool: &AccountPool,
        account_id: &str,
        rejected_access_token: &str,
        reload: R,
        persist: P,
    ) -> Result<RefreshOutcome, RefreshError>
    where
        R: FnOnce() -> RFut,
        RFut: Future<Output = Result<Option<ReloadedCredentials>, String>>,
        P: FnOnce(RefreshedCredentials) -> PFut,
        PFut: Future<Output = Result<(), String>>,
    {
        self.refresh_account_with_hooks(
            pool,
            account_id,
            true,
            Some(rejected_access_token),
            reload,
            persist,
        )
        .await
    }

    async fn refresh_account_with_hooks<R, RFut, P, PFut>(
        &self,
        pool: &AccountPool,
        account_id: &str,
        force: bool,
        rejected_access_token: Option<&str>,
        reload: R,
        persist: P,
    ) -> Result<RefreshOutcome, RefreshError>
    where
        R: FnOnce() -> RFut,
        RFut: Future<Output = Result<Option<ReloadedCredentials>, String>>,
        P: FnOnce(RefreshedCredentials) -> PFut,
        PFut: Future<Output = Result<(), String>>,
    {
        let state = pool.get(account_id).await.ok_or(RefreshError::NotFound)?;
        let account = state.account.read().await.clone();
        self.refresh_if_current(
            pool,
            (&state, &account),
            force,
            rejected_access_token,
            reload,
            persist,
        )
        .await
    }

    /// Revalidate both the live registration and the selected credential
    /// under the issuer lock. An operator can replace either while an admin
    /// batch is queued or another process is holding the file lock.
    pub async fn refresh_if_current<R, RFut, P, PFut>(
        &self,
        pool: &AccountPool,
        selected: (&Arc<AccountState>, &Account),
        force: bool,
        rejected_access_token: Option<&str>,
        reload: R,
        persist: P,
    ) -> Result<RefreshOutcome, RefreshError>
    where
        R: FnOnce() -> RFut,
        RFut: Future<Output = Result<Option<ReloadedCredentials>, String>>,
        P: FnOnce(RefreshedCredentials) -> PFut,
        PFut: Future<Output = Result<(), String>>,
    {
        let (state, expected) = selected;
        let account_id = expected.id.as_str();
        let _singleflight = state.refresh_lock.lock().await;
        let replacement;
        let _replacement_flight;
        let mut snapshot = registered_account(pool, account_id, state)
            .await
            .ok_or(RefreshError::NotFound)?
            .clone();
        if !same_grant(expected, &snapshot)
            || (!force && !snapshot.enabled)
            || rejected_access_token
                .is_some_and(|rejected| snapshot.credentials.access_token.as_str() != rejected)
        {
            return Ok(RefreshOutcome::unchanged());
        }
        if !force && !snapshot.is_token_expiring(now_secs(), self.before_expiry_secs) {
            return Ok(RefreshOutcome::unchanged());
        }
        validate_refreshable(&snapshot)?;
        let proactive = rejected_access_token.is_none()
            && !snapshot.credentials.access_token.trim().is_empty()
            && !snapshot.is_token_expiring(now_secs(), 0)
            && state.health() == AccountHealth::Available;
        if proactive {
            state.allow_renewal_until(snapshot.credentials.expires_at);
        }
        let mut refreshing = Refreshing::begin(state);
        let mut result = self.request_tokens(&snapshot).await;
        if snapshot.credentials.auth_method == AuthMethod::Idc
            && result
                .as_ref()
                .is_err_and(|failure| failure.status() == Some(400))
        {
            if !registered_account(pool, account_id, state)
                .await
                .is_some_and(|account| same_grant(&snapshot, &account))
            {
                return Ok(RefreshOutcome::unchanged());
            }
            let reloaded = match reload().await {
                Ok(reloaded) => reloaded,
                Err(error) => {
                    let Some(account) = registered_account(pool, account_id, state).await else {
                        return Ok(RefreshOutcome::unchanged());
                    };
                    if !same_grant(&snapshot, &account) {
                        return Ok(RefreshOutcome::unchanged());
                    }
                    state.set_health(AccountHealth::Banned);
                    return Err(RefreshError::CredentialReload(error));
                }
            };
            if let Some(reloaded) = reloaded {
                let access_token_changed =
                    reloaded.credentials.access_token != snapshot.credentials.access_token;
                let refresh_inputs_changed =
                    refresh_inputs_changed(&snapshot.credentials, &reloaded.credentials);
                if access_token_changed || refresh_inputs_changed {
                    {
                        // The durable reload can publish the new grant into a
                        // separate state so that old leases and model evidence
                        // cannot follow it. Own its singleflight guard before
                        // accepting exactly the grant the hook just returned.
                        let Some(active) = pool.get(account_id).await else {
                            return Ok(RefreshOutcome::unchanged());
                        };
                        let replaced = !Arc::ptr_eq(&active, state);
                        let target = if replaced {
                            replacement = active;
                            _replacement_flight = replacement.refresh_lock.lock().await;
                            &replacement
                        } else {
                            state
                        };
                        let Some(mut account) = registered_account(pool, account_id, target).await
                        else {
                            return Ok(RefreshOutcome::unchanged());
                        };
                        let installed = matches_grant(
                            &account,
                            &reloaded.credentials,
                            reloaded.profile_arn.as_deref(),
                        );
                        if !RefreshedCredentials::same_owner(&snapshot, &account)
                            || (!installed && (replaced || !same_grant(&snapshot, &account)))
                        {
                            return Ok(RefreshOutcome::unchanged());
                        }
                        if replaced {
                            refreshing = Refreshing::begin(target);
                        }
                        account.credentials = reloaded.credentials;
                        account.profile_arn = reloaded.profile_arn;
                        snapshot = account.clone();
                    }
                    if access_token_changed
                        && !snapshot.credentials.access_token.trim().is_empty()
                        && !snapshot.is_token_expiring(now_secs(), 0)
                    {
                        refreshing.installed = true;
                        return Ok(RefreshOutcome::changed());
                    }
                    if let Err(error) = validate_refreshable(&snapshot) {
                        refreshing.state.set_health(AccountHealth::Banned);
                        return Err(error);
                    }
                    result = self.request_tokens(&snapshot).await;
                }
            }
        }
        let Some(mut account) = registered_account(pool, account_id, refreshing.state).await else {
            return Ok(RefreshOutcome::unchanged());
        };
        if !same_grant(&snapshot, &account) {
            return Ok(RefreshOutcome::unchanged());
        }
        match result {
            Ok(tokens) => {
                let RefreshResponse {
                    access_token,
                    refresh_token,
                    expires_in,
                    profile_arn,
                } = tokens;
                account.credentials.access_token = access_token;
                if let Some(refresh_token) = refresh_token {
                    account.credentials.refresh_token = Some(refresh_token);
                }
                account.credentials.expires_at = now_secs().saturating_add(expires_in);
                if proactive {
                    refreshing
                        .state
                        .allow_renewal_until(account.credentials.expires_at);
                }
                if let Some(profile_arn) = profile_arn.as_ref() {
                    account.profile_arn = Some(profile_arn.clone());
                }
                let refreshed = RefreshedCredentials::for_account(
                    snapshot,
                    account.credentials.clone(),
                    profile_arn,
                );
                // The issuer may already have revoked the old grant. Keep
                // the new one usable even if persistence is interrupted.
                refreshing.installed = true;
                drop(account);
                let persistence_error = persist(refreshed).await.err();
                Ok(RefreshOutcome {
                    changed: true,
                    persistence_error,
                })
            }
            Err(failure) => {
                // A maintenance batch can hit the same transient issuer
                // failure on every account. Preserve unexpired, unrejected
                // grants. Actual authentication failures still fail closed.
                let transient = matches!(failure.status(), None | Some(408 | 429 | 500..=599));
                if rejected_access_token.is_some()
                    || (force && !transient)
                    || snapshot.credentials.expires_at <= now_secs()
                {
                    refreshing.state.set_health(AccountHealth::Banned);
                }
                Err(failure.into_refresh_error())
            }
        }
    }

    fn token_request(
        &self,
        snapshot: &Account,
    ) -> Result<reqwest::RequestBuilder, RefreshRequestFailure> {
        let Some(refresh_token) = snapshot.credentials.refresh_token.as_deref() else {
            return Err(RefreshRequestFailure::NotRefreshable);
        };
        Ok(match snapshot.credentials.auth_method {
            AuthMethod::ApiKey => return Err(RefreshRequestFailure::NotRefreshable),
            AuthMethod::Idc => {
                let (Some(client_id), Some(client_secret)) = (
                    snapshot.credentials.client_id.as_deref(),
                    snapshot.credentials.client_secret.as_deref(),
                ) else {
                    return Err(RefreshRequestFailure::NotRefreshable);
                };
                let request = RefreshRequest {
                    client_id,
                    client_secret,
                    grant_type: "refresh_token",
                    refresh_token,
                };
                let endpoint = self.endpoint_override.clone().unwrap_or_else(|| {
                    format!(
                        "https://oidc.{}.amazonaws.com/token",
                        snapshot.credentials.region
                    )
                });
                self.client
                    .post(endpoint)
                    .header(reqwest::header::USER_AGENT, "KiroIDE")
                    .json(&request)
            }
            AuthMethod::Social => {
                // Desktop social OAuth is global; a profile's Kiro region
                // must not select a different token issuer.
                let endpoint = self
                    .endpoint_override
                    .clone()
                    .unwrap_or_else(|| SOCIAL_REFRESH_URL.into());
                self.client
                    .post(endpoint)
                    .header(
                        reqwest::header::USER_AGENT,
                        ide_auth_user_agent(&snapshot.machine_id, &self.ide_version),
                    )
                    .json(&SocialRefreshRequest { refresh_token })
            }
        })
    }

    async fn request_tokens(
        &self,
        snapshot: &Account,
    ) -> Result<RefreshResponse, RefreshRequestFailure> {
        let response = self.token_request(snapshot)?.send().await;
        match response {
            Ok(response) if response.status().is_success() => {
                let status = response.status().as_u16();
                let mut tokens = response.json::<RefreshResponse>().await.map_err(|error| {
                    RefreshRequestFailure::Upstream {
                        status: Some(status),
                        message: error.to_string(),
                    }
                })?;
                if tokens.access_token.trim().is_empty() || tokens.expires_in <= 0 {
                    return Err(RefreshRequestFailure::Upstream {
                        status: Some(status),
                        message: "refresh returned an empty or expired access token".into(),
                    });
                }
                tokens.refresh_token = tokens
                    .refresh_token
                    .filter(|value| !value.trim().is_empty());
                tokens.profile_arn = tokens.profile_arn.filter(|value| !value.trim().is_empty());
                Ok(tokens)
            }
            Ok(response) => {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                Err(RefreshRequestFailure::Upstream {
                    status: Some(status.as_u16()),
                    message: format!(
                        "HTTP {status}: {}",
                        body.chars().take(500).collect::<String>()
                    ),
                })
            }
            Err(error) => Err(RefreshRequestFailure::Upstream {
                status: None,
                message: error.to_string(),
            }),
        }
    }

    pub async fn refresh_expiring(&self, pool: &AccountPool) -> Vec<(String, RefreshError)> {
        let accounts = pool.snapshot().await;
        let mut failures = Vec::new();
        for account in accounts {
            if account.enabled && account.is_token_expiring(now_secs(), self.before_expiry_secs) {
                if let Err(error) = self.refresh_account(pool, &account.id, false).await {
                    failures.push((account.id, error));
                }
            }
        }
        failures
    }
}

/// Match replace_accounts' lock order. The caller must release this guard
/// before invoking a hook or making a network request.
async fn registered_account<'a>(
    pool: &AccountPool,
    id: &str,
    state: &'a Arc<AccountState>,
) -> Option<RwLockWriteGuard<'a, Account>> {
    let accounts = pool.accounts.read().await;
    if !Arc::ptr_eq(accounts.get(id)?, state) {
        return None;
    }
    Some(state.account.write().await)
}

fn same_grant(origin: &Account, current: &Account) -> bool {
    RefreshedCredentials::same_owner(origin, current)
        && matches_grant(current, &origin.credentials, origin.profile_arn.as_deref())
}

fn matches_grant(account: &Account, credentials: &Credentials, profile_arn: Option<&str>) -> bool {
    account.profile_arn.as_deref() == profile_arn
        && account.credentials.access_token == credentials.access_token
        && account.credentials.expires_at == credentials.expires_at
        && !refresh_inputs_changed(&account.credentials, credentials)
}

fn validate_refreshable(account: &Account) -> Result<(), RefreshError> {
    if account.credentials.auth_method == AuthMethod::ApiKey
        || account.credentials.refresh_token.is_none()
    {
        return Err(RefreshError::NotRefreshable);
    }
    if account.credentials.auth_method == AuthMethod::Idc
        && (account.credentials.client_id.is_none() || account.credentials.client_secret.is_none())
    {
        return Err(RefreshError::NotRefreshable);
    }
    Ok(())
}

fn refresh_inputs_changed(previous: &Credentials, reloaded: &Credentials) -> bool {
    previous.refresh_token != reloaded.refresh_token
        || previous.client_id != reloaded.client_id
        || previous.client_secret != reloaded.client_secret
        || previous.region != reloaded.region
        || previous.auth_method != reloaded.auth_method
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RefreshRequest<'a> {
    client_id: &'a str,
    client_secret: &'a str,
    grant_type: &'a str,
    refresh_token: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SocialRefreshRequest<'a> {
    refresh_token: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefreshResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    expires_in: i64,
    #[serde(default)]
    profile_arn: Option<String>,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use crosslane_core::account::{Account, Credentials};
    use crosslane_core::config::PoolConfig;
    use serde_json::json;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn account() -> Account {
        Account {
            id: "acc_refresh".into(),
            email: "refresh@example.com".into(),
            label: None,
            enabled: true,
            machine_id: "a".repeat(64),
            profile_arn: None,
            upstream_user_id: None,
            credentials: Credentials {
                access_token: "old-access-token".into(),
                refresh_token: Some("refresh-token".into()),
                client_id: None,
                client_secret: None,
                region: "us-east-1".into(),
                expires_at: 0,
                auth_method: AuthMethod::Social,
            },
            usage: None,
            subscription: None,
            tags: Vec::new(),
            created_at: 0,
            credit_exhausted: false,
        }
    }

    #[test]
    fn refresh_requests_use_the_token_issuer_instead_of_the_profile_region() {
        let refresher = TokenRefresher::new(300).unwrap();
        let mut account = account();
        account.credentials.region = "eu-west-1".into();
        account.profile_arn =
            Some("arn:aws:codewhisperer:us-east-1:123456789012:profile/test".into());
        let request = refresher
            .token_request(&account)
            .ok()
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            request.url().as_str(),
            "https://prod.us-east-1.auth.desktop.kiro.dev/refreshToken"
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                request.body().unwrap().as_bytes().unwrap()
            )
            .unwrap(),
            json!({"refreshToken":"refresh-token"})
        );
        assert!(!request.headers().contains_key("authorization"));
        assert!(!request.headers().contains_key("tokentype"));

        account.credentials.auth_method = AuthMethod::Idc;
        account.credentials.client_id = Some("client-id".into());
        account.credentials.client_secret = Some("client-secret".into());
        let request = refresher
            .token_request(&account)
            .ok()
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            request.url().as_str(),
            "https://oidc.eu-west-1.amazonaws.com/token"
        );
        assert_eq!(request.headers()["user-agent"], "KiroIDE");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                request.body().unwrap().as_bytes().unwrap()
            )
            .unwrap(),
            json!({
                "clientId":"client-id", "clientSecret":"client-secret",
                "grantType":"refresh_token", "refreshToken":"refresh-token"
            })
        );
    }

    #[tokio::test]
    async fn successful_refresh_preserves_cooling_and_exhausted_health() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/refresh"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"accessToken":"new-access-token","refreshToken":"new-refresh-token","expiresIn":3600}"#,
                "application/json",
            ))
            .mount(&server)
            .await;

        let config = PoolConfig {
            cooldown: crosslane_core::config::CooldownConfig {
                quota_error_threshold: 1,
                ..crosslane_core::config::CooldownConfig::default()
            },
            ..PoolConfig::default()
        };
        let pool = AccountPool::new(vec![account()], config);
        let state = pool.get("acc_refresh").await.expect("account state");
        let refresher = TokenRefresher::new(300)
            .expect("refresher")
            .with_endpoint(format!("{}/refresh", server.uri()));

        pool.record_error("acc_refresh").await;
        assert_eq!(state.health(), AccountHealth::Cooling);
        assert!(refresher.refresh_expiring(&pool).await.is_empty());
        assert_eq!(state.health(), AccountHealth::Cooling);
        assert_eq!(
            state
                .consecutive_errors
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        assert!(state.cooling_until.lock().await.is_some());

        state.reset_health().await;
        pool.record_quota_error("acc_refresh").await;
        assert_eq!(state.health(), AccountHealth::Exhausted);
        assert!(refresher
            .refresh_account(&pool, "acc_refresh", true)
            .await
            .expect("exhausted refresh"));
        assert_eq!(state.health(), AccountHealth::Exhausted);
        assert!(state.account.read().await.credit_exhausted);
        assert_eq!(state.quota_errors.lock().await.len(), 1);

        state.reset_health().await;
        pool.mark_banned("acc_refresh").await;
        assert!(refresher
            .refresh_account(&pool, "acc_refresh", true)
            .await
            .expect("banned refresh"));
        assert_eq!(state.health(), AccountHealth::Available);
        assert_eq!(
            state.account.read().await.credentials.access_token,
            "new-access-token"
        );
    }

    #[tokio::test]
    async fn api_keys_never_enter_oauth_refresh_even_with_stale_refresh_fields() {
        let server = MockServer::start().await;
        let mut account = account();
        account.credentials.auth_method = AuthMethod::ApiKey;
        account.credentials.access_token = "ksk_test-key".into();
        account.credentials.expires_at = 0;
        let pool = AccountPool::new(vec![account], PoolConfig::default());
        let refresher = TokenRefresher::new(300)
            .unwrap()
            .with_endpoint(format!("{}/refresh", server.uri()));
        let state = pool.get("acc_refresh").await.unwrap();
        let before = state.health();
        assert!(!refresher
            .refresh_account(&pool, "acc_refresh", false)
            .await
            .unwrap());
        assert!(matches!(
            refresher.refresh_account(&pool, "acc_refresh", true).await,
            Err(RefreshError::NotRefreshable)
        ));
        assert_eq!(state.health(), before);
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn social_refresh_persists_rotated_credentials_and_uses_current_user_agent() {
        let server = MockServer::start().await;
        let expected_user_agent = format!("KiroIDE-1.4.154-{}", "a".repeat(64));
        Mock::given(method("POST"))
            .and(path("/refresh"))
            .and(header("user-agent", expected_user_agent.as_str()))
            .and(body_json(json!({"refreshToken": "refresh-token"})))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"accessToken":"new-access-token","refreshToken":"new-refresh-token","expiresIn":3600,"profileArn":"arn:aws:codewhisperer:us-east-1:123456789012:profile/test"}"#,
                "application/json",
            ))
            .expect(1)
            .mount(&server)
            .await;

        let pool = AccountPool::new(vec![account()], PoolConfig::default());
        let persisted = Arc::new(AtomicUsize::new(0));
        let callback_count = Arc::clone(&persisted);
        let mut refresher = TokenRefresher::new(300)
            .expect("refresher")
            .with_endpoint(format!("{}/refresh", server.uri()));
        refresher.configure(300, "1.4.154");

        assert!(
            refresher
                .refresh_account_and_persist(&pool, "acc_refresh", true, move |refreshed| {
                    let callback_count = Arc::clone(&callback_count);
                    async move {
                        assert_eq!(refreshed.account_id, "acc_refresh");
                        assert_eq!(
                            refreshed.credentials.refresh_token.as_deref(),
                            Some("new-refresh-token")
                        );
                        assert_eq!(
                            refreshed.profile_arn.as_deref(),
                            Some("arn:aws:codewhisperer:us-east-1:123456789012:profile/test")
                        );
                        callback_count.fetch_add(1, Ordering::AcqRel);
                        Ok(())
                    }
                })
                .await
                .expect("refresh")
                .changed
        );

        assert_eq!(persisted.load(Ordering::Acquire), 1);
        let refreshed = pool
            .get("acc_refresh")
            .await
            .expect("account")
            .account
            .read()
            .await
            .clone();
        assert_eq!(
            refreshed.credentials.refresh_token.as_deref(),
            Some("new-refresh-token")
        );
        assert_eq!(
            refreshed.profile_arn.as_deref(),
            Some("arn:aws:codewhisperer:us-east-1:123456789012:profile/test")
        );
    }

    #[tokio::test]
    async fn late_refresh_cannot_rotate_or_ban_a_replaced_grant() {
        for (status, new_principal) in [(200, false), (403, false), (200, true)] {
            let server = MockServer::start().await;
            let started = Arc::new(tokio::sync::Notify::new());
            let invoked = Arc::clone(&started);
            Mock::given(method("POST"))
                .and(path("/refresh"))
                .respond_with(move |_: &wiremock::Request| {
                    invoked.notify_one();
                    ResponseTemplate::new(status)
                        .set_delay(Duration::from_millis(80))
                        .set_body_json(json!({
                            "accessToken":"stale-access", "refreshToken":"stale-refresh", "expiresIn":3600
                        }))
                })
                .expect(1)
                .mount(&server)
                .await;
            let pool = AccountPool::new(vec![account()], PoolConfig::default());
            let refresher = TokenRefresher::new(300)
                .unwrap()
                .with_endpoint(format!("{}/refresh", server.uri()));
            let refresh =
                refresher.refresh_account_and_persist(&pool, "acc_refresh", true, |_| async {
                    panic!("superseded response reached persistence");
                });
            let (response, _) = tokio::join!(refresh, async {
                tokio::time::timeout(Duration::from_secs(5), started.notified())
                    .await
                    .unwrap();
                let mut replacement = account();
                if new_principal {
                    replacement.email = "replacement@example.com".into();
                }
                replacement.credentials.refresh_token = Some("replacement".into());
                pool.replace_accounts(vec![replacement]).await;
            });
            assert!(!response.unwrap().changed);
            let runtime = pool.get("acc_refresh").await.unwrap();
            assert_eq!(runtime.health(), AccountHealth::Available);
            let current = runtime.account.read().await;
            assert_eq!(
                current.credentials.refresh_token.as_deref(),
                Some("replacement")
            );
            assert_eq!(current.credentials.access_token, "old-access-token");
        }
    }

    #[tokio::test]
    async fn concurrent_auth_failures_share_one_rotated_token() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/refresh"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(100))
                    .set_body_raw(
                        r#"{"accessToken":"new-access-token","refreshToken":"new-refresh-token","expiresIn":3600}"#,
                        "application/json",
                    ),
            )
            .expect(1)
            .mount(&server)
            .await;

        let pool = AccountPool::new(vec![account()], PoolConfig::default());
        let refresher = TokenRefresher::new(300)
            .expect("refresher")
            .with_endpoint(format!("{}/refresh", server.uri()));
        let first = refresher.refresh_after_auth_failure_and_persist(
            &pool,
            "acc_refresh",
            "old-access-token",
            || ready(Ok(None)),
            |_| async { Ok(()) },
        );
        let second = refresher.refresh_after_auth_failure_and_persist(
            &pool,
            "acc_refresh",
            "old-access-token",
            || ready(Ok(None)),
            |_| async { Ok(()) },
        );

        let (first, second) = tokio::join!(first, second);
        let changed = [first.expect("first"), second.expect("second")];
        assert_eq!(
            changed
                .into_iter()
                .filter(|outcome| outcome.changed)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn late_auth_failure_reuses_token_refreshed_by_an_earlier_request() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/refresh"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"accessToken":"new-access-token","refreshToken":"new-refresh-token","expiresIn":3600}"#,
                "application/json",
            ))
            .expect(1)
            .mount(&server)
            .await;

        let pool = AccountPool::new(vec![account()], PoolConfig::default());
        let refresher = TokenRefresher::new(300)
            .expect("refresher")
            .with_endpoint(format!("{}/refresh", server.uri()));
        let first = refresher
            .refresh_after_auth_failure_and_persist(
                &pool,
                "acc_refresh",
                "old-access-token",
                || ready(Ok(None)),
                |_| async { Ok(()) },
            )
            .await
            .expect("first refresh");
        let late = refresher
            .refresh_after_auth_failure_and_persist(
                &pool,
                "acc_refresh",
                "old-access-token",
                || ready(Ok(None)),
                |_| async { Ok(()) },
            )
            .await
            .expect("late follower");

        assert!(first.changed);
        assert!(!late.changed);
    }

    #[tokio::test]
    async fn persistence_failure_keeps_refreshed_credentials_usable() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/refresh"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"accessToken":"new-access-token","refreshToken":"new-refresh-token","expiresIn":3600}"#,
                "application/json",
            ))
            .expect(1)
            .mount(&server)
            .await;

        let pool = AccountPool::new(vec![account()], PoolConfig::default());
        let state = pool.get("acc_refresh").await.expect("account");
        let refresher = TokenRefresher::new(300)
            .expect("refresher")
            .with_endpoint(format!("{}/refresh", server.uri()));
        let outcome = refresher
            .refresh_after_auth_failure_and_persist(
                &pool,
                "acc_refresh",
                "old-access-token",
                || ready(Ok(None)),
                |_| async { Err("disk full".into()) },
            )
            .await
            .expect("network refresh remains successful");

        assert!(outcome.changed);
        assert_eq!(outcome.persistence_error.as_deref(), Some("disk full"));
        assert_eq!(state.health(), AccountHealth::Available);
        let account = state.account.read().await;
        assert_eq!(account.credentials.access_token, "new-access-token");
        assert_eq!(
            account.credentials.refresh_token.as_deref(),
            Some("new-refresh-token")
        );
    }

    #[tokio::test]
    async fn idc_400_reloads_rotated_credentials_and_retries_once() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/refresh"))
            .and(body_json(json!({
                "clientId": "old-client",
                "clientSecret": "old-secret",
                "grantType": "refresh_token",
                "refreshToken": "old-refresh"
            })))
            .respond_with(ResponseTemplate::new(400).set_body_string("invalid_request"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/refresh"))
            .and(body_json(json!({
                "clientId": "new-client",
                "clientSecret": "new-secret",
                "grantType": "refresh_token",
                "refreshToken": "new-refresh"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"accessToken":"recovered-access","refreshToken":"recovered-refresh","expiresIn":3600}"#,
                "application/json",
            ))
            .expect(1)
            .mount(&server)
            .await;

        let mut idc = account();
        idc.credentials.auth_method = AuthMethod::Idc;
        idc.credentials.refresh_token = Some("old-refresh".into());
        idc.credentials.client_id = Some("old-client".into());
        idc.credentials.client_secret = Some("old-secret".into());
        let mut reloaded = idc.credentials.clone();
        reloaded.refresh_token = Some("new-refresh".into());
        reloaded.client_id = Some("new-client".into());
        reloaded.client_secret = Some("new-secret".into());

        let pool = AccountPool::new(vec![idc], PoolConfig::default());
        let refresher = TokenRefresher::new(300)
            .expect("refresher")
            .with_endpoint(format!("{}/refresh", server.uri()));
        let outcome = refresher
            .refresh_after_auth_failure_and_persist(
                &pool,
                "acc_refresh",
                "old-access-token",
                move || {
                    ready(Ok(Some(ReloadedCredentials {
                        credentials: reloaded,
                        profile_arn: None,
                    })))
                },
                |_| async { Ok(()) },
            )
            .await
            .expect("recovered refresh");

        assert!(outcome.changed);
        let runtime = pool.get("acc_refresh").await.expect("account");
        let account = runtime.account.read().await;
        assert_eq!(account.credentials.access_token, "recovered-access");
        assert_eq!(
            account.credentials.refresh_token.as_deref(),
            Some("recovered-refresh")
        );
    }

    #[tokio::test]
    async fn idc_reload_can_handoff_only_to_the_exact_published_owner_and_grant() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/refresh"))
            .respond_with(ResponseTemplate::new(400).set_body_string("invalid_request"))
            .expect(3)
            .mount(&server)
            .await;
        let refresher = TokenRefresher::new(300)
            .unwrap()
            .with_endpoint(format!("{}/refresh", server.uri()));
        for (same_owner, same_grant) in [(true, true), (true, false), (false, true)] {
            let mut idc = account();
            idc.credentials.auth_method = AuthMethod::Idc;
            idc.credentials.client_id = Some("test-id".into());
            idc.credentials.client_secret = Some("test-secret".into());
            let pool = AccountPool::new(vec![idc.clone()], PoolConfig::default());
            let original = pool.get(&idc.id).await.unwrap();
            idc.credentials.access_token = "rotated-access".into();
            idc.credentials.expires_at = now_secs() + 3600;
            let loaded = idc.credentials.clone();
            if !same_owner {
                idc.created_at += 1;
            }
            if !same_grant {
                idc.credentials.refresh_token = Some("a-newer-grant".into());
            }
            let published = idc.clone();
            let writer = pool.clone();
            let result = refresher
                .refresh_account_and_persist_with_reload(
                    &pool,
                    &idc.id,
                    false,
                    || async move {
                        writer.replace_accounts(vec![published]).await;
                        Ok(Some(ReloadedCredentials {
                            credentials: loaded,
                            profile_arn: None,
                        }))
                    },
                    |_| async { panic!("the prior grant must not persist over a reload") },
                )
                .await
                .unwrap();
            assert_eq!(result.changed, same_owner && same_grant);
            let active = pool.get(&idc.id).await.unwrap();
            assert!(!Arc::ptr_eq(&active, &original));
            assert_eq!(original.health(), AccountHealth::Available);
            assert_eq!(active.health(), AccountHealth::Available);
            assert_eq!(
                active.account.read().await.credentials.refresh_token,
                idc.credentials.refresh_token
            );
        }
    }

    #[tokio::test]
    async fn a_malformed_refresh_cannot_install_an_unusable_grant() {
        for (token, lifetime) in [("  ", 3600), ("new-access", 0), ("new-access", -1)] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "accessToken": token, "expiresIn": lifetime, "refreshToken": "rotated"
                })))
                .mount(&server)
                .await;
            let original = account();
            let pool = AccountPool::new(vec![original.clone()], PoolConfig::default());
            let result = TokenRefresher::new(300)
                .unwrap()
                .with_endpoint(format!("{}/refresh", server.uri()))
                .refresh_account_and_persist(&pool, &original.id, true, |_| async {
                    panic!("invalid credentials reached persistence");
                })
                .await;
            assert!(matches!(result, Err(RefreshError::Upstream(_))));
            let state = pool.get(&original.id).await.unwrap();
            assert_eq!(state.health(), AccountHealth::Banned);
            assert!(state.account.read().await.credentials == original.credentials);
        }
    }

    #[tokio::test]
    async fn blank_optional_refresh_fields_do_not_erase_existing_grants() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "accessToken":"valid", "expiresIn":3600, "refreshToken":"", "profileArn":" "
            })))
            .mount(&server)
            .await;
        let mut original = account();
        original.profile_arn = Some("original-profile".into());
        let pool = AccountPool::new(vec![original.clone()], PoolConfig::default());
        TokenRefresher::new(300)
            .unwrap()
            .with_endpoint(format!("{}/refresh", server.uri()))
            .refresh_account(&pool, &original.id, true)
            .await
            .unwrap();
        let state = pool.get(&original.id).await.unwrap();
        let renewed = state.account.read().await;
        assert_eq!(renewed.credentials.access_token, "valid");
        assert_eq!(
            renewed.credentials.refresh_token,
            original.credentials.refresh_token
        );
        assert_eq!(renewed.profile_arn, original.profile_arn);
    }

    #[tokio::test]
    async fn cancelling_or_failing_a_refresh_does_not_clear_a_ban() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/refresh"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let mut expiring = account();
        expiring.credentials.expires_at = now_secs() + 60;
        let pool = AccountPool::new(vec![expiring], PoolConfig::default());
        let state = pool.get("acc_refresh").await.unwrap();
        let refresher = TokenRefresher::new(300)
            .unwrap()
            .with_endpoint(format!("{}/refresh", server.uri()));

        pool.mark_banned("acc_refresh").await;
        assert!(refresher
            .refresh_account(&pool, "acc_refresh", false)
            .await
            .is_err());
        assert_eq!(state.health(), AccountHealth::Banned);
        // Cancelling before a response drops the guard without a new grant.
        drop(Refreshing::begin(&state));
        assert_eq!(state.health(), AccountHealth::Banned);
        // A late soft error must not downgrade the earlier hard rejection.
        let guard = Refreshing::begin(&state);
        pool.record_error("acc_refresh").await;
        assert_eq!(state.health(), AccountHealth::Refreshing);
        drop(guard);
        assert_eq!(state.health(), AccountHealth::Banned);
        // A manual reset while refreshing still takes precedence.
        let guard = Refreshing::begin(&state);
        state.reset_health().await;
        drop(guard);
        assert_eq!(state.health(), AccountHealth::Available);
        // Completing the refresh must also respect an intervening hard denial.
        let mut guard = Refreshing::begin(&state);
        pool.mark_banned("acc_refresh").await;
        guard.installed = true;
        drop(guard);
        assert_eq!(state.health(), AccountHealth::Banned);
    }

    #[tokio::test]
    async fn manual_issuer_throttling_preserves_only_unexpired_unrejected_tokens() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/refresh"))
            .respond_with(ResponseTemplate::new(429))
            .expect(3)
            .mount(&server)
            .await;
        let refresher = TokenRefresher::new(300)
            .unwrap()
            .with_endpoint(format!("{}/refresh", server.uri()));
        for (valid, rejected) in [(true, false), (true, true), (false, false)] {
            let mut a = account();
            a.credentials.expires_at = if valid { now_secs() + 3600 } else { 0 };
            let pool = AccountPool::new(vec![a.clone()], PoolConfig::default());
            let result = if rejected {
                refresher
                    .refresh_after_auth_failure_and_persist(
                        &pool,
                        &a.id,
                        &a.credentials.access_token,
                        || ready(Ok(None)),
                        |_| ready(Ok(())),
                    )
                    .await
                    .map(|v| v.changed)
            } else {
                refresher.refresh_account(&pool, &a.id, true).await
            };
            assert!(result.is_err());
            let health = pool.get(&a.id).await.unwrap().health();
            assert_eq!(
                health,
                if valid && !rejected {
                    AccountHealth::Available
                } else {
                    AccountHealth::Banned
                }
            );
        }
    }

    #[tokio::test]
    async fn proactive_refresh_failure_keeps_still_valid_account_available() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/refresh"))
            .respond_with(ResponseTemplate::new(500).set_body_string("temporary failure"))
            .mount(&server)
            .await;

        let mut expiring = account();
        expiring.credentials.expires_at = now_secs() + 60;
        let pool = AccountPool::new(vec![expiring], PoolConfig::default());
        let state = pool.get("acc_refresh").await.expect("account");
        let refresher = TokenRefresher::new(300)
            .expect("refresher")
            .with_endpoint(format!("{}/refresh", server.uri()));

        assert!(refresher
            .refresh_account(&pool, "acc_refresh", false)
            .await
            .is_err());
        assert_eq!(state.health(), AccountHealth::Available);
        assert_eq!(
            state.account.read().await.credentials.access_token,
            "old-access-token"
        );
    }
}
