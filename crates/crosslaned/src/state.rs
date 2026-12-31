//! 服务运行态共享句柄。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use crosslane_core::account::{Account, AuthMethod, Usage};
use crosslane_core::config::{Config, UpstreamConfig};
use crosslane_core::paths::Paths;
use crosslane_kiro::endpoint::EndpointOverrides;
use crosslane_kiro::{KiroClient, KiroError, KiroResponse, ModelInfo};
use crosslane_notify::Notifier;
use crosslane_pool::{
    AccountCreditState, AccountPool, RefreshError, RefreshOutcome, RefreshedCredentials,
    ReloadedCredentials, TokenRefresher,
};
use crosslane_store::accounts::AccountStore;
use crosslane_store::atomic::{lock_file_exclusive, ExclusiveFileLock};
use crosslane_store::config_loader::ConfigHandle;
use crosslane_translate::{
    model::{apply_adaptive_thinking, thinking_enabled_for_model, ThinkingDecision},
    KiroPayload, TokenCountCache, WebSearchReplayCodec,
};
use futures::StreamExt;
use rand::RngCore;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::http::compaction_replay::CompactionReplayTracker;
use crate::http::prompt_cache::PromptCacheTracker;
use crate::http::responses::ResponsesSessionStore;
use crate::http::stream::KeepaliveHub;
use crate::meter::Meter;
use crate::stats::{ModelCache, StatsStore};
use crate::tasks::TaskRegistry;

mod catalog_refresh;
mod maintenance;
use catalog_refresh::CatalogRefresh;
pub(crate) use catalog_refresh::MAX_DISCOVERY_CALLS;
pub(crate) use maintenance::RefreshTarget;

pub struct TokenRefreshReport {
    pub checked: usize,
    pub eligible: usize,
    pub refreshed: Vec<(String, String)>,
    pub failures: Vec<(String, String, RefreshError)>,
}

const MAX_ADAPTIVE_FEEDBACK_SAMPLES: usize = 10_000;

#[derive(Debug, Clone, Copy, Default)]
pub struct AdaptiveFeedbackSnapshot {
    pub attempts: usize,
    pub successful_samples: usize,
    pub overloads: usize,
    pub p99_stream_slot_wait_ms: u64,
}

#[derive(Default)]
struct AdaptiveFeedbackWindow {
    attempts: usize,
    overloads: usize,
    stream_slot_wait_ms: VecDeque<u64>,
}

#[derive(Debug, Clone)]
pub(crate) struct AuthoritativeUsageObservation {
    pub usage: Usage,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy)]
struct PendingCreditObservation {
    generation: u64,
    state: AccountCreditState,
    consecutive: u8,
}

#[derive(Default)]
pub struct AdaptiveFeedback {
    inner: Mutex<AdaptiveFeedbackWindow>,
}

impl AdaptiveFeedback {
    fn clear(&self) {
        *lock(&self.inner) = AdaptiveFeedbackWindow::default();
    }

    fn record_success(&self, stream_slot_wait_ms: u64) {
        let mut window = lock(&self.inner);
        window.attempts = window.attempts.saturating_add(1);
        window.stream_slot_wait_ms.push_back(stream_slot_wait_ms);
        while window.stream_slot_wait_ms.len() > MAX_ADAPTIVE_FEEDBACK_SAMPLES {
            window.stream_slot_wait_ms.pop_front();
        }
    }

    fn record_failure(&self, overloaded: bool) {
        let mut window = lock(&self.inner);
        window.attempts = window.attempts.saturating_add(1);
        window.overloads = window.overloads.saturating_add(usize::from(overloaded));
    }

    pub fn take_if_ready(&self, minimum_samples: usize) -> Option<AdaptiveFeedbackSnapshot> {
        let mut window = lock(&self.inner);
        if window.attempts < minimum_samples.max(1) {
            return None;
        }
        let window = std::mem::take(&mut *window);
        let mut waits = window.stream_slot_wait_ms.into_iter().collect::<Vec<_>>();
        waits.sort_unstable();
        let p99_stream_slot_wait_ms = waits
            .get(((waits.len().saturating_sub(1)) as f64 * 0.99).ceil() as usize)
            .copied()
            .unwrap_or_default();
        Some(AdaptiveFeedbackSnapshot {
            attempts: window.attempts,
            successful_samples: waits.len(),
            overloads: window.overloads,
            p99_stream_slot_wait_ms,
        })
    }
}

impl TokenRefreshReport {
    pub fn summary(&self) -> String {
        format!(
            "ok: {} checked, {} eligible, {} refreshed, {} failures",
            self.checked,
            self.eligible,
            self.refreshed.len(),
            self.failures.len()
        )
    }
}

/// 进程内共享状态。
pub struct AppState {
    /// 当前生效配置。
    pub config: ConfigHandle,
    /// 账号库快照。
    pub accounts: Arc<RwLock<AccountStore>>,
    /// 解析后的文件路径。
    pub paths: Paths,
    pool: RwLock<AccountPool>,
    kiro: RwLock<KiroClient>,
    model_policy: Arc<crosslane_provider::ModelPolicy>,
    pub meter: Arc<Meter>,
    notifier: Arc<RwLock<Notifier>>,
    pub(crate) model_alerts: Arc<crate::alerts::ModelAlerts>,
    pub tokenizer: TokenCountCache,
    pub web_search_replay: WebSearchReplayCodec,
    pub stats: Arc<StatsStore>,
    pub models: Arc<ModelCache>,
    /// Registered Kiro, Copilot, and future provider runtimes.
    pub providers: Arc<crate::providers::ProviderManager>,
    pub(crate) provider_scheduler: crate::provider_routing::ProviderScheduler,
    model_refresh: tokio::sync::Notify,
    pub(crate) catalog_refresh: CatalogRefresh,
    maintenance_slots: tokio::sync::Semaphore,
    maintenance: maintenance::Flights,
    refresher: RwLock<TokenRefresher>,
    tls_config: RwLock<Option<axum_server::tls_rustls::RustlsConfig>>,
    runtime_handle: Option<tokio::runtime::Handle>,
    runtime_config: RwLock<Config>,
    pub admission: Arc<AdmissionGate>,
    #[cfg(feature = "claude-code-auto-mode")]
    pub(crate) auto_mode_reviews: Arc<AdmissionGate>,
    pub adaptive_feedback: AdaptiveFeedback,
    pub connections: Arc<AdmissionGate>,
    pub body_budget: Arc<BodyBudget>,
    pub keepalive: KeepaliveHub,
    pub(crate) compaction_replay: CompactionReplayTracker,
    #[cfg(feature = "crs")]
    pub(crate) context_pressure: crate::http::crs::ContextPressure,
    #[cfg(feature = "crs")]
    pub(crate) redaction_notices: crate::http::NoticeHistory,
    pub prompt_cache: PromptCacheTracker,
    /// Ephemeral, credential-scoped state for Responses `store=true` turns.
    pub responses_sessions: ResponsesSessionStore,
    pub response_client_contexts: crate::http::responses::ResponseClientContexts,
    pub task_registry: TaskRegistry,
    /// Dynamically managed API proxy listeners.
    pub proxy_services: Arc<crate::http::ProxyServiceManager>,
    /// A dropped HTTP body can finish accounting after its connection closes.
    pub provider_finalizers: tokio_util::task::TaskTracker,
    pub(crate) status_http: crate::status_http::ListenerManager,
    pub(crate) admin_rest: crate::admin::rest::SharedState,
    /// Shared graceful-shutdown token for process lifecycle events.
    pub shutdown: CancellationToken,
    /// 启动时刻。
    pub started_at: Instant,
    config_reloaded_at: AtomicI64,
    authoritative_usage: RwLock<HashMap<String, AuthoritativeUsageObservation>>,
    authoritative_usage_generation: AtomicU64,
    pending_credit_observations: Mutex<HashMap<String, PendingCreditObservation>>,
    quota_alert_sync: tokio::sync::Mutex<()>,
    account_mutation: tokio::sync::Mutex<()>,
    config_mutation: tokio::sync::Mutex<()>,
    /// Serializes "would this empty a service pool?" checks with the change
    /// they approve. Lock order: config file, this lock, `config_mutation`.
    pool_change: tokio::sync::Mutex<()>,
    /// Last applied `config.toml` text, including subsequent authentication
    /// updates, written back when a daemon-initiated reload is rejected.
    applied_config_text: RwLock<Option<String>>,
    /// Set while `config.toml` is known to differ from the running config.
    config_drift: RwLock<Option<crosslane_ipc::protocol::ConfigDriftView>>,
}

/// Holds both layers of the account storage transaction lock.
///
/// The Tokio guard serializes every writer and the file guard coordinates
/// multiple crosslane processes that share the same account file.
pub(crate) struct AccountStorageGuard<'a> {
    _mutation: tokio::sync::MutexGuard<'a, ()>,
    _file: ExclusiveFileLock,
}

impl AppState {
    /// 构造共享状态。
    #[cfg(test)]
    pub fn new(paths: Paths, config: ConfigHandle, accounts: AccountStore) -> Self {
        let current = config.current();
        let meter = Meter::empty(&paths.daily_file, &current.api_key);
        let stats = Arc::new(StatsStore::empty(&paths.stats_file));
        Self::build(
            paths,
            config,
            accounts,
            meter,
            stats,
            WebSearchReplayCodec::from_key([0xA5; 32]),
        )
        .expect("default runtime components must initialize")
    }

    pub async fn load(
        paths: Paths,
        config: ConfigHandle,
        mut accounts: AccountStore,
    ) -> anyhow::Result<Self> {
        let current = config.current();
        accounts.set_compression_threshold(current.storage.compression_threshold);
        accounts.set_incremental_write(current.storage.incremental_write);
        let meter = match Meter::load(&paths.daily_file, &current.api_key).await {
            Ok(meter) => meter,
            Err(error) => {
                // Leave the invalid ledger in place until an explicit reset or restore.
                // Removing it lets bootstrap create an empty one on restart.
                if let Ok(raw) = tokio::fs::read(&paths.daily_file).await {
                    let backup = paths
                        .daily_file
                        .with_extension(format!("json.corrupt-{:x}", Sha256::digest(&raw)));
                    if let Err(error) = crosslane_store::atomic::write_bytes_if_absent_atomically(
                        &backup,
                        &raw,
                        Some(0o600),
                    )
                    .await
                    {
                        warn!(%error, "could not back up the damaged usage ledger");
                    }
                }
                warn!(
                    error = %error,
                    path = %paths.daily_file.display(),
                    "metering state is unavailable; starting management plane in fail-closed recovery mode"
                );
                Meter::fail_closed(&paths.daily_file, &current.api_key, error.to_string())
            }
        };
        let stats = match StatsStore::load(&paths.stats_file).await {
            Ok(stats) => Arc::new(stats),
            Err(error) => {
                quarantine_corrupt_state(&paths.stats_file, "statistics", &error.to_string()).await;
                warn!(
                    error = %error,
                    path = %paths.stats_file.display(),
                    "statistics state is unavailable; starting with empty statistics"
                );
                Arc::new(StatsStore::empty(&paths.stats_file))
            }
        };
        let web_search_replay =
            load_or_regenerate_replay_key(&paths.web_search_replay_key_file).await;
        let state = Self::build(paths, config, accounts, meter, stats, web_search_replay)?;
        let current = state.config.current();
        state
            .providers
            .reconcile(&current, &state.paths.data_dir)
            .await
            .map_err(anyhow::Error::msg)?;
        Ok(state)
    }

    fn build(
        paths: Paths,
        config: ConfigHandle,
        mut accounts: AccountStore,
        meter: Arc<Meter>,
        stats: Arc<StatsStore>,
        web_search_replay: WebSearchReplayCodec,
    ) -> anyhow::Result<Self> {
        let current = config.current();
        validate_service_account_references(&current, accounts.all(), &paths.data_dir)
            .map_err(anyhow::Error::msg)?;
        meter.set_daily_limit(current.pool.daily_credit_limit);
        accounts.set_compression_threshold(current.storage.compression_threshold);
        accounts.set_incremental_write(current.storage.incremental_write);
        let model_policy = Arc::new(crosslane_provider::ModelPolicy::new(current.models.clone()));
        let kiro = build_kiro_client(&current.upstream, &model_policy)
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        kiro.configure_stream_sharing(current.pool.untagged.as_ref());
        let before_expiry = current.effective_token_refresh_before_expiry();
        let mut refresher = TokenRefresher::new(before_expiry)
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        refresher.configure(before_expiry, &current.upstream.ide_version);
        let pool = AccountPool::new_persistent(accounts.all().to_vec(), &current, &paths.data_dir)?;
        let notifier = Notifier::persistent(
            current.webhook.clone(),
            current.notify.clone(),
            1_024,
            paths.alert_incidents_file.clone(),
        );
        let admission_limit = current.server.max_concurrent_requests.max(1);
        let connection_limit = current.server.max_connections.max(1);
        let models = Arc::new(ModelCache::default());
        let notifier = Arc::new(RwLock::new(notifier));
        let model_alerts = Arc::new(crate::alerts::ModelAlerts::new(
            notifier.clone(),
            config.clone(),
            paths.data_dir.join("model-alerts.json"),
        ));
        let providers = Arc::new(
            crate::providers::ProviderManager::new(Arc::clone(&models))
                .with_catalog_observer(model_alerts.clone())
                .with_model_policy(Arc::clone(&model_policy)),
        );
        Ok(Self {
            config,
            accounts: Arc::new(RwLock::new(accounts)),
            paths,
            pool: RwLock::new(pool),
            kiro: RwLock::new(kiro),
            model_policy,
            meter,
            notifier,
            model_alerts,
            tokenizer: TokenCountCache::new(512).map_err(anyhow::Error::msg)?,
            web_search_replay,
            stats,
            models,
            providers,
            provider_scheduler: crate::provider_routing::ProviderScheduler::default(),
            model_refresh: tokio::sync::Notify::new(),
            catalog_refresh: CatalogRefresh::default(),
            refresher: RwLock::new(refresher),
            tls_config: RwLock::new(None),
            runtime_handle: tokio::runtime::Handle::try_current().ok(),
            runtime_config: RwLock::new(current.as_ref().clone()),
            admission: Arc::new(AdmissionGate::new(admission_limit)),
            #[cfg(feature = "claude-code-auto-mode")]
            auto_mode_reviews: Arc::new(AdmissionGate::new(
                current.claude_code.auto_mode.max_concurrency,
            )),
            adaptive_feedback: AdaptiveFeedback::default(),
            connections: Arc::new(AdmissionGate::new(connection_limit)),
            body_budget: Arc::new(BodyBudget::new(128 * 1024 * 1024)),
            keepalive: KeepaliveHub::new(),
            compaction_replay: CompactionReplayTracker::default(),
            #[cfg(feature = "crs")]
            context_pressure: crate::http::crs::ContextPressure::default(),
            #[cfg(feature = "crs")]
            redaction_notices: crate::http::NoticeHistory::default(),
            prompt_cache: PromptCacheTracker::default(),
            responses_sessions: ResponsesSessionStore::default(),
            response_client_contexts: crate::http::responses::ResponseClientContexts::default(),
            task_registry: TaskRegistry::default(),
            maintenance: Default::default(),
            maintenance_slots: tokio::sync::Semaphore::new(
                crosslane_core::config::TasksConfig::MAX_ACCOUNT_REFRESH_CONCURRENCY,
            ),
            proxy_services: Arc::new(crate::http::ProxyServiceManager::default()),
            status_http: crate::status_http::ListenerManager::default(),
            admin_rest: crate::admin::rest::SharedState::default(),
            shutdown: CancellationToken::new(),
            provider_finalizers: tokio_util::task::TaskTracker::new(),
            started_at: Instant::now(),
            config_reloaded_at: AtomicI64::new(0),
            authoritative_usage: RwLock::new(HashMap::new()),
            authoritative_usage_generation: AtomicU64::new(0),
            pending_credit_observations: Mutex::new(HashMap::new()),
            quota_alert_sync: tokio::sync::Mutex::new(()),
            account_mutation: tokio::sync::Mutex::new(()),
            config_mutation: tokio::sync::Mutex::new(()),
            pool_change: tokio::sync::Mutex::new(()),
            applied_config_text: RwLock::new(None),
            config_drift: RwLock::new(None),
        })
    }

    /// 运行时长。
    pub fn uptime_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    /// 记录配置重载时间。
    pub fn mark_config_reloaded(&self, at: i64) {
        self.config_reloaded_at.store(at, Ordering::Relaxed);
        self.remember_applied_config_file();
    }

    /// Record the exact bytes verified under the writer locks, avoiding
    /// a subsequent read that could adopt a later manual edit.
    pub(crate) fn mark_config_snapshot_applied(&self, at: i64, text: String) {
        self.config_reloaded_at.store(at, Ordering::Relaxed);
        *write_lock(&self.applied_config_text) = Some(text);
        *write_lock(&self.config_drift) = None;
    }

    /// Records an auth-only apply. The supplied text must merge the effective
    /// auth into the previous applied snapshot, never into a pending disk edit.
    /// Other settings remain unapplied, so any drift warning must stay set.
    pub(crate) fn mark_admin_rest_auth_reloaded(&self, at: i64, applied_text: Option<String>) {
        self.config_reloaded_at.store(at, Ordering::Relaxed);
        *write_lock(&self.applied_config_text) = applied_text;
    }

    /// Records the on-disk text as the running configuration. Every caller of
    /// [`Self::mark_config_reloaded`] holds the config file lock, so the file
    /// cannot change between applying it and reading it here.
    ///
    /// A successful apply makes disk and runtime equal again, so any recorded
    /// drift is cleared. A failed read forgets the snapshot instead of keeping
    /// an older one: restoring stale text would later reapply an old config.
    pub(crate) fn remember_applied_config_file(&self) {
        let text = match std::fs::read_to_string(&self.paths.config_file) {
            Ok(text) => Some(text),
            Err(error) => {
                warn!(%error, "could not record the applied configuration file; \
                    a later rejected reload cannot restore it");
                None
            }
        };
        *write_lock(&self.applied_config_text) = text;
        *write_lock(&self.config_drift) = None;
    }

    pub(crate) fn record_config_drift(&self, drift: crosslane_ipc::protocol::ConfigDriftView) {
        *write_lock(&self.config_drift) = Some(drift);
    }

    pub(crate) fn config_drift(&self) -> Option<crosslane_ipc::protocol::ConfigDriftView> {
        read_lock(&self.config_drift).clone()
    }

    pub(crate) fn applied_config_text(&self) -> Option<String> {
        read_lock(&self.applied_config_text).clone()
    }

    /// 上次配置重载时间。
    pub fn config_reloaded_at(&self) -> Option<i64> {
        let value = self.config_reloaded_at.load(Ordering::Relaxed);
        (value != 0).then_some(value)
    }

    /// 只读访问账号库。
    pub fn with_accounts<R>(&self, inspect: impl FnOnce(&AccountStore) -> R) -> R {
        match self.accounts.read() {
            Ok(guard) => inspect(&guard),
            Err(poisoned) => inspect(&poisoned.into_inner()),
        }
    }

    /// 整体替换账号库快照。
    pub fn replace_accounts(&self, next: AccountStore) {
        match self.accounts.write() {
            Ok(mut guard) => *guard = next,
            Err(poisoned) => *poisoned.into_inner() = next,
        }
    }

    /// 应用账号文件的外部变更，并用新快照重建调度池。
    pub async fn apply_account_file_reload(&self, mut next: AccountStore) -> Result<(), String> {
        self.validate_or_restore_account_store(&next).await?;
        let config = self.config.current();
        next.set_compression_threshold(config.storage.compression_threshold);
        next.set_incremental_write(config.storage.incremental_write);
        self.install_account_store(next).await;
        self.request_model_refresh();
        Ok(())
    }

    /// Return every configured service whose effective pool contains the
    /// account. Disabled services still own their bindings.
    pub(crate) fn account_service_bindings(&self, account: &Account) -> Vec<(String, String)> {
        self.config
            .current()
            .proxy_service
            .iter()
            .filter(|service| service.includes_account(account))
            .map(|service| (service.id.clone(), service.name.clone()))
            .collect()
    }

    pub(crate) fn validate_account_store_transition(
        &self,
        next: &AccountStore,
    ) -> Result<(), String> {
        self.with_accounts(|current| {
            // Tag edits only move an account between pools; new requests pick
            // up the new membership. Removing a bound account stays guarded.
            for account in current.all() {
                if let Some(replacement) = next.find(&account.id) {
                    self.log_external_membership_change(account, replacement);
                    continue;
                }
                let bindings = self.account_service_bindings(account);
                if !bindings.is_empty() {
                    return Err(format!(
                        "account {} is bound to proxy service(s) {}; unbind it before removing it",
                        account.id,
                        bindings
                            .iter()
                            .map(|(id, name)| format!("{name} ({id})"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
            }
            Ok(())
        })
    }

    /// External account-file edits are applied as-is; record which service
    /// pools an account entered or left so the change stays auditable.
    fn log_external_membership_change(&self, before: &Account, after: &Account) {
        if same_account_tags(&before.tags, &after.tags) {
            return;
        }
        let config = self.config.current();
        let changed = |joined: bool| {
            config
                .proxy_service
                .iter()
                .filter(|service| {
                    service.includes_account(before) != joined
                        && service.includes_account(after) == joined
                })
                .map(|service| service.name.as_str())
                .collect::<Vec<_>>()
        };
        let (joined, left) = (changed(true), changed(false));
        if !joined.is_empty() || !left.is_empty() {
            warn!(account_id = %after.id, ?joined, ?left,
                "account tags changed outside the daemon; service pools updated");
        }
    }

    pub(crate) async fn validate_or_restore_account_store(
        &self,
        next: &AccountStore,
    ) -> Result<(), String> {
        let Err(error) = self.validate_account_store_transition(next) else {
            return Ok(());
        };
        let mut current = self.with_accounts(Clone::clone);
        self.configure_account_store(&mut current);
        // A rejected direct file edit must not remain as the next startup
        // generation or leak back through a later runtime persistence pass.
        current.set_incremental_write(false);
        current.save().await.map_err(|rollback_error| {
            format!("{error}; restoring the previous account file failed: {rollback_error}")
        })?;
        Err(format!(
            "{error}; the previous account file has been restored"
        ))
    }

    /// Installs one durable account generation into both in-memory views.
    /// Callers must hold the account storage transaction when this is part of
    /// a write operation.
    pub(crate) async fn install_account_store(&self, next: AccountStore) {
        self.install_account_writeback(next, HashSet::new()).await;
    }

    /// Rows written solely from our runtime are already live. Replaying the
    /// snapshot after save() could undo a later grant, charge or quota block.
    async fn install_account_writeback(&self, next: AccountStore, live: HashSet<String>) {
        let (invalidated_ids, scope_changed, unchanged) = self.with_accounts(|current| {
            let mut ids = Vec::new();
            let mut unchanged = live;
            let mut changed = false;
            for account in current.all() {
                let Some(replacement) = next.find(&account.id) else {
                    changed = true;
                    continue;
                };
                if replacement == account {
                    unchanged.insert(account.id.clone());
                    continue;
                }
                if replacement.credentials != account.credentials
                    || replacement.profile_arn != account.profile_arn
                {
                    ids.push(account.id.clone());
                }
                changed |= replacement.enabled != account.enabled
                    || replacement.tags != account.tags
                    || replacement.profile_arn != account.profile_arn
                    || replacement.credentials.region != account.credentials.region
                    || replacement.credentials.auth_method != account.credentials.auth_method;
            }
            (ids, changed, unchanged)
        });
        let snapshot = next.all().to_vec();
        self.replace_accounts(next);
        let retired = self
            .pool()
            .replace_changed_accounts(snapshot, &unchanged)
            .await;
        if scope_changed || !retired.is_empty() {
            self.models.invalidate_scans();
        }
        let endpoint_cache = self.kiro().endpoint_cache();
        for account_id in invalidated_ids.iter().chain(&retired) {
            endpoint_cache.clear_account(account_id);
        }
        for account_id in retired {
            lock(&self.maintenance).remove(&account_id);
            write_lock(&self.authoritative_usage).remove(&account_id);
            self.clear_credit_transition(&account_id);
            self.model_alerts.forget("kiro", &account_id);
        }
    }

    /// 请求模型发现任务尽快刷新，不绕过任务自身的 singleflight 保护。
    pub fn request_model_refresh(&self) {
        self.model_refresh.notify_one();
        self.catalog_refresh.request();
    }

    /// 等待账号或运维操作触发一次模型目录刷新。
    pub async fn wait_for_model_refresh(&self) {
        self.model_refresh.notified().await;
    }

    /// Resolve a client/model alias against the current discovered Kiro catalog.
    ///
    /// Model metadata is shared runtime state, so callers outside the HTTP
    /// handler module must not depend on a private handler helper to read it.
    pub fn resolved_model_info(&self, model: &str) -> Option<ModelInfo> {
        self.models.resolve(model)
    }

    /// Serializes the complete account read-modify-write transaction both
    /// inside this daemon and across cooperating crosslane processes.
    pub(crate) async fn lock_account_storage(&self) -> anyhow::Result<AccountStorageGuard<'_>> {
        // Always acquire these locks in this order. Holding the in-process
        // mutex while waiting for the file lock also prevents a later local
        // writer from overtaking this transaction.
        let mutation = self.account_mutation.lock().await;
        let file = lock_file_exclusive(&self.paths.accounts_file).await?;
        Ok(AccountStorageGuard {
            _mutation: mutation,
            _file: file,
        })
    }

    /// Serialize a completed upstream observation with account replacement.
    /// The actual network call always runs before acquiring this guard.
    pub(crate) async fn lock_runtime_accounts(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.account_mutation.lock().await
    }

    /// Serializes config mutations initiated through the admin API.
    pub async fn lock_config_mutation(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.config_mutation.lock().await
    }

    /// Held across a pool availability check and the change it approved, so
    /// two concurrent edits cannot each pass while together emptying a pool.
    /// Take it before `config_mutation`, never while holding it.
    pub(crate) async fn lock_pool_change(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.pool_change.lock().await
    }

    /// Starts, stops, or replaces proxy listeners to match a config snapshot.
    pub async fn reconcile_proxy_services(
        self: &Arc<Self>,
        config: &Config,
    ) -> Vec<(String, String)> {
        self.proxy_services
            .reconcile(Arc::clone(self), &config.proxy_service)
            .await
    }

    /// 事务化应用热配置；任一代理监听启动失败时恢复上一份运行配置。
    pub async fn apply_config_transaction(self: &Arc<Self>, next: &Config) -> Result<(), String> {
        let _mutation = self.lock_config_mutation().await;
        self.apply_config_transaction_locked(next).await
    }

    /// Applies a configuration while the caller holds `config_mutation`.
    ///
    /// Keeping the lock across both loading and applying a file snapshot avoids
    /// an older reload overtaking a newer one.
    pub(crate) async fn apply_config_transaction_locked(
        self: &Arc<Self>,
        next: &Config,
    ) -> Result<(), String> {
        let previous = self.runtime_config_snapshot();
        next.validate_capacity_transition(&previous)?;
        let accounts = self.with_accounts(|store| store.all().to_vec());
        validate_service_account_references(next, &accounts, &self.paths.data_dir)?;
        let managed = previous.pool.untagged.is_some() || next.pool.untagged.is_some();
        if managed {
            self.pool()
                .validate_policy(next)
                .map_err(|error| error.to_string())?;
        }
        let next_kiro = (previous.upstream != next.upstream)
            .then(|| build_kiro_client(&next.upstream, &self.model_policy))
            .transpose()
            .map_err(|error| format!("Kiro upstream prepare failed: {error}"))?;
        let status_listener = self
            .status_http
            .prepare(&next.status_http)
            .await
            .map_err(|error| format!("status HTTP prepare failed: {error}"))?;
        // Keep the committed listener authentication and Kiro client settings
        // until all fallible work succeeds.
        let mut applying = next.clone();
        applying.status_http = previous.status_http.clone();
        applying.admin.rest = previous.admin.rest.clone();
        applying.upstream = previous.upstream.clone();
        // Publish the reviewer and its concurrency limit together only after
        // provider and listener changes have passed all rollback points.
        applying.claude_code = previous.claude_code.clone();
        if managed {
            // The proposed listeners need their new bind settings. Until all
            // binds succeed they must still authorize against one committed
            // service, key, provider, fallback and model-policy generation.
            applying.pool = previous.pool.clone();
            applying.model_mapping = previous.model_mapping.clone();
            applying.provider = previous.provider.clone();
            applying.proxy_service = previous.proxy_service.clone();
            applying.api_key = previous.api_key.clone();
            applying.models = previous.models.clone();
            applying.features = previous.features.clone();
            applying.model_thinking_mode = previous.model_thinking_mode.clone();
        }
        self.config.replace(applying.clone());
        self.apply_runtime_config(&applying).await;
        if let Err(error) = self.providers.reconcile(next, &self.paths.data_dir).await {
            self.config.replace(previous.clone());
            self.apply_runtime_config(&previous).await;
            let rollback_error = self
                .providers
                .reconcile(&previous, &self.paths.data_dir)
                .await
                .err();
            return Err(match rollback_error {
                Some(rollback_error) => format!(
                    "provider apply failed ({error}); provider rollback also failed: {rollback_error}"
                ),
                None => format!("provider apply failed; previous config restored: {error}"),
            });
        }
        let failures = self.reconcile_proxy_services(next).await;
        let apply_error = if failures.is_empty() {
            // The storage fence is the last fallible scheduling operation
            // before publication. Do not acknowledge an old-state-only probe.
            let ready = async {
                if managed {
                    self.pool()
                        .prepare_policy(next)
                        .await
                        .map_err(|error| format!("Kiro scheduling apply failed: {error}"))?;
                }
                self.status_http
                    .commit(Arc::clone(self), status_listener)
                    .await
                    .map_err(|error| format!("status HTTP apply failed: {error}"))
            }
            .await;
            match ready {
                Ok(()) => {
                    if managed && previous.models.disabled != next.models.disabled {
                        self.model_policy.replace(&next.models).await;
                    }
                    self.commit_runtime_config(&previous, next, next_kiro);
                    if managed {
                        self.pool().reconcile_schedule().await;
                    }
                    crate::alerts::sync_quota_incidents(self).await;
                    return Ok(());
                }
                Err(error) => error,
            }
        } else {
            format!(
                "proxy service apply failed: {}",
                format_service_failures(&failures)
            )
        };
        self.config.replace(previous.clone());
        self.apply_runtime_config(&previous).await;
        let provider_rollback_error = self
            .providers
            .reconcile(&previous, &self.paths.data_dir)
            .await
            .err();
        let rollback_failures = self.reconcile_proxy_services(&previous).await;
        crate::alerts::sync_quota_incidents(self).await;
        if rollback_failures.is_empty() && provider_rollback_error.is_none() {
            Err(format!("{apply_error}; previous config restored"))
        } else {
            Err(format!(
                "{apply_error}; rollback also failed: services={}, providers={}",
                format_service_failures(&rollback_failures),
                provider_rollback_error.unwrap_or_else(|| "ok".into())
            ))
        }
    }

    fn commit_runtime_config(&self, previous: &Config, next: &Config, kiro: Option<KiroClient>) {
        let managed = previous.pool.untagged.is_some() || next.pool.untagged.is_some();
        // Shift timing and shortage handling cannot change catalog access.
        // Keep an in-flight Retry-After and avoid scheduling a second sweep
        // of every identity when only the rotation changes.
        let catalog_policy_changed = match (&previous.pool.untagged, &next.pool.untagged) {
            (Some(old), Some(new)) if old.rotation != new.rotation => {
                let mut comparable = old.clone();
                comparable.rotation.clone_from(&new.rotation);
                &comparable != new
            }
            (old, new) => old != new,
        };
        let catalog_changed = kiro.is_some()
            || previous.models.dynamic_discovery != next.models.dynamic_discovery
            || managed
                && (catalog_policy_changed
                    || previous.pool.capacity_failover != next.pool.capacity_failover
                    || previous.provider.iter().find(|p| p.kind == "kiro")
                        != next.provider.iter().find(|p| p.kind == "kiro")
                    || previous.proxy_service != next.proxy_service
                    || serde_json::to_value(&previous.model_mapping).ok()
                        != serde_json::to_value(&next.model_mapping).ok()
                    || serde_json::to_value(&previous.api_key).ok()
                        != serde_json::to_value(&next.api_key).ok());
        let mut runtime = write_lock(&self.runtime_config);
        if catalog_changed {
            self.catalog_refresh.reconfigure();
        }
        {
            let mut current = write_lock(&self.kiro);
            if let Some(mut kiro) = kiro {
                kiro.inherit_stream_slots(&current);
                *current = kiro;
            }
            current.configure_stream_sharing(next.pool.untagged.as_ref());
        }
        // Do not rotate, reclassify, or re-arm a failover range for staged
        // listener/provider changes that may still roll back.
        self.pool().apply_policy(next);
        if managed {
            self.meter.replace_configs(&next.api_key);
        }
        self.meter.set_daily_limit(next.pool.daily_credit_limit);
        #[cfg(feature = "claude-code-auto-mode")]
        self.auto_mode_reviews
            .set_maximum(next.claude_code.auto_mode.max_concurrency);
        let before_expiry = next.effective_token_refresh_before_expiry();
        let ide_changed = previous.upstream.ide_version != next.upstream.ide_version;
        if ide_changed || previous.effective_token_refresh_before_expiry() != before_expiry {
            write_lock(&self.refresher).configure(before_expiry, &next.upstream.ide_version);
        }
        *runtime = next.clone();
        self.config.replace(next.clone());
        if catalog_changed
            || crate::tasks::model_refresh_interval_ms(previous)
                != crate::tasks::model_refresh_interval_ms(next)
        {
            self.request_model_refresh();
        }
        if ide_changed || previous.upstream.cli_version != next.upstream.cli_version {
            tracing::info!(
                ide_version = %next.upstream.ide_version,
                cli_version = %next.upstream.cli_version,
                "Kiro upstream client identity"
            );
        }
    }

    /// 获取最后一次完整应用到运行时组件的配置快照。
    pub fn runtime_config_snapshot(&self) -> Config {
        read_lock(&self.runtime_config).clone()
    }

    /// Publish only authentication changes while the caller holds config_mutation.
    /// Business listeners/providers and their rollback baseline stay untouched.
    pub(crate) fn apply_admin_rest_auth_locked(
        &self,
        rest: crosslane_core::config::AdminRestConfig,
    ) {
        write_lock(&self.runtime_config).admin.rest = rest.clone();
        let mut current = self.config.current().as_ref().clone();
        current.admin.rest = rest;
        self.config.replace(current);
    }

    /// 管理面 socket 路径。
    pub fn admin_socket(&self) -> PathBuf {
        PathBuf::from(&self.config.current().admin.socket)
    }

    pub fn pool(&self) -> AccountPool {
        read_lock(&self.pool).clone()
    }

    pub(crate) fn begin_proxy_request(&self) -> Option<crosslane_pool::RequestBudget> {
        let budget = read_lock(&self.pool).begin_proxy_request();
        budget.or_else(|| {
            // Direct routes need a task-local send log even on the legacy pool.
            // Do not record a scheduler arrival or activate its limits.
            self.config
                .routing()
                .model_mapping
                .iter()
                .any(|m| m.enabled && m.kind == "direct")
                .then(crosslane_pool::RequestBudget::new)
        })
    }

    pub fn kiro(&self) -> KiroClient {
        read_lock(&self.kiro).clone()
    }

    #[cfg(test)]
    pub(crate) fn set_test_kiro(&self, client: KiroClient) {
        let client = client.with_model_policy(Arc::clone(&self.model_policy));
        client.configure_stream_sharing(self.config.current().pool.untagged.as_ref());
        *write_lock(&self.kiro) = client;
    }

    /// All discovery paths update the same per-account cache. Static catalogs
    /// remain usable for routing but never replace the alert baseline.
    pub(crate) async fn discover_account_models(
        &self,
        pool: &AccountPool,
        account: &Account,
    ) -> Result<Vec<ModelInfo>, KiroError> {
        self.discover_account_models_in(pool, account, None).await
    }

    pub(crate) async fn discover_account_models_in(
        &self,
        pool: &AccountPool,
        account: &Account,
        round: Option<u64>,
    ) -> Result<Vec<ModelInfo>, KiroError> {
        self.discover_account_catalog(pool, account, round)
            .await
            .map(|(models, _)| models)
    }

    pub(crate) async fn discover_account_catalog(
        &self,
        pool: &AccountPool,
        account: &Account,
        round: Option<u64>,
    ) -> Result<(Vec<ModelInfo>, crosslane_kiro::ModelSource), KiroError> {
        if self.config.current().pool.schedules(&account.tags) {
            return self.discover_scheduled_models(pool, account, round).await;
        }
        let revision = self.catalog_refresh.revision();
        let stale = || KiroError {
            endpoint: "catalog".into(),
            status: None,
            message: "discarded superseded model discovery".into(),
        };
        let runtime = pool.get(&account.id).await.ok_or_else(stale)?;
        if !self
            .catalog_refresh
            .accepts(revision, account, &*runtime.account.read().await)
        {
            return Err(stale());
        }
        let (models, source) = self.kiro().discover_models(account).await?;
        // Even a reimport with the same local ID and bearer is a different
        // owner if the original account was removed during the fetch.
        let current = pool.get(&account.id).await.ok_or_else(stale)?;
        let actual = runtime.account.read().await;
        if !Arc::ptr_eq(&runtime, &current)
            || account.plan_key() != actual.plan_key()
            || !self.catalog_refresh.accepts(revision, account, &actual)
        {
            return Err(stale());
        }
        let ids = models.iter().map(|model| model.model_id.clone());
        runtime.set_model_catalog(ids.clone(), source).await;
        if source == crosslane_kiro::ModelSource::Upstream && actual.enabled {
            self.model_alerts
                .catalog("kiro", &account.id, actual.display_name(), ids.collect());
        }
        Ok((models, source))
    }

    /// Rebuild model controls for the actual target, including continuations
    /// and stream-time fallbacks that do not pass through initial dispatch.
    pub fn prepare_model_request(&self, payload: &mut KiroPayload) -> ThinkingDecision {
        let config = self.config.current();
        let model = &payload
            .conversation_state
            .current_message
            .user_input_message
            .model_id;
        let requested_model = payload
            .model_request_intent
            .as_ref()
            .map_or(model.as_str(), |intent| intent.requested_model.as_str());
        let enabled = thinking_enabled_for_model(model, &config.model_thinking_mode)
            && thinking_enabled_for_model(requested_model, &config.model_thinking_mode);
        let schema = self
            .resolved_model_info(model)
            // Alias/family resolution is useful for routing, but another
            // version's metadata is not the selected model's wire contract.
            .filter(|info| info.model_id.eq_ignore_ascii_case(model))
            .and_then(|info| info.additional_model_request_fields_schema);
        apply_adaptive_thinking(payload, schema.as_ref(), enabled)
    }

    /// Freezes attempt-local model controls without changing the caller's payload.
    pub(crate) fn prepare_generation_payload(&self, payload: &KiroPayload) -> KiroPayload {
        // Work on an attempt-local copy so routing to another model cannot
        // permanently erase the original request's effort or thinking controls.
        let mut prepared = payload.clone();
        if prepared.redaction_session.is_none() {
            prepared.redaction_session = Some(crosslane_translate::RedactionSession::with_enabled(
                self.config.current().features.enable_request_redaction,
            ));
        }
        if let Some(intent) = prepared.model_request_intent.as_mut() {
            let config = self.config.current();
            intent.requested_model = config.unqualified_model(&intent.requested_model).to_owned();
        }
        self.prepare_model_request(&mut prepared);
        prepared
    }

    pub(crate) fn record_generation_feedback(
        &self,
        account: &Account,
        payload: &KiroPayload,
        result: &Result<KiroResponse, KiroError>,
    ) {
        if let Err(error) = result {
            if error.endpoint != "model-policy"
                && error.status.is_some()
                && crate::alerts::model_unavailable(&error.message)
            {
                self.model_alerts.unavailable(
                    "kiro",
                    &account.id,
                    &payload
                        .conversation_state
                        .current_message
                        .user_input_message
                        .model_id,
                );
            }
        }
        match result {
            Ok(response) => self
                .adaptive_feedback
                .record_success(response.stream_slot_wait_ms()),
            Err(error) => self.adaptive_feedback.record_failure(
                error.is_model_capacity_error() || matches!(error.status, Some(429 | 503)),
            ),
        }
    }

    /// Records an overload delivered inside an already accepted event stream.
    pub fn record_stream_overload(&self) {
        self.adaptive_feedback.record_failure(true);
    }

    pub fn notifier(&self) -> Notifier {
        read_lock(&self.notifier).clone()
    }

    // Order observations by request start, so a slow health check cannot
    // overwrite a newer status check. Failed calls never publish a generation.
    pub(crate) fn begin_usage_check(&self) -> u64 {
        self.authoritative_usage_generation
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1)
    }

    #[cfg(test)]
    pub(crate) fn record_authoritative_usage(&self, account_id: &str, usage: Usage) {
        self.publish_authoritative_usage(account_id, usage, self.begin_usage_check());
    }

    /// Records usage returned by the upstream quota endpoint. Request-side
    /// optimistic settlement deliberately does not update this observation,
    /// so alerts never treat a scheduling estimate as authoritative quota.
    pub(crate) fn publish_authoritative_usage(
        &self,
        account_id: &str,
        usage: Usage,
        generation: u64,
    ) {
        write_lock(&self.authoritative_usage).insert(
            account_id.to_owned(),
            AuthoritativeUsageObservation { usage, generation },
        );
    }

    pub(crate) fn authoritative_usage(
        &self,
        account_id: &str,
    ) -> Option<AuthoritativeUsageObservation> {
        read_lock(&self.authoritative_usage)
            .get(account_id)
            .cloned()
    }

    /// Counts distinct upstream observations of a candidate credit state.
    /// Repeated config reloads or concurrent reconciliation of the same
    /// generation therefore cannot prematurely confirm a recovery.
    pub(crate) fn observe_credit_transition(
        &self,
        account_id: &str,
        generation: u64,
        state: AccountCreditState,
    ) -> u8 {
        let mut observations = lock(&self.pending_credit_observations);
        let observation =
            observations
                .entry(account_id.to_owned())
                .or_insert(PendingCreditObservation {
                    generation,
                    state,
                    consecutive: 1,
                });
        if observation.generation == generation {
            return observation.consecutive;
        }
        observation.consecutive = if observation.state == state {
            observation.consecutive.saturating_add(1)
        } else {
            1
        };
        observation.generation = generation;
        observation.state = state;
        observation.consecutive
    }

    pub(crate) fn clear_credit_transition(&self, account_id: &str) {
        lock(&self.pending_credit_observations).remove(account_id);
    }

    pub(crate) async fn lock_quota_alert_sync(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.quota_alert_sync.lock().await
    }

    pub fn refresher(&self) -> TokenRefresher {
        read_lock(&self.refresher).clone()
    }

    /// Serializes refresh-token consumption for one account across daemon
    /// instances. The upstream request and durable commit are both inside this
    /// guard, so another process cannot consume the previous rotating token in
    /// the gap before its replacement reaches disk.
    async fn lock_account_refresh(&self, account_id: &str) -> anyhow::Result<ExclusiveFileLock> {
        let digest = Sha256::digest(account_id.as_bytes());
        let suffix = digest[..16]
            .iter()
            .fold(String::with_capacity(32), |mut output, byte| {
                use std::fmt::Write as _;
                let _ = write!(output, "{byte:02x}");
                output
            });
        let mut path = self.paths.accounts_file.as_os_str().to_os_string();
        path.push(format!(".refresh.{suffix}"));
        lock_file_exclusive(&PathBuf::from(path)).await
    }

    fn finish_token_refresh_with_identity(
        &self,
        account_id: &str,
        account_name: &str,
        account_enabled: bool,
        result: Result<RefreshOutcome, RefreshError>,
    ) -> Result<RefreshOutcome, RefreshError> {
        match result {
            Ok(outcome) => {
                if outcome.changed {
                    self.kiro().endpoint_cache().clear_failures(account_id);
                }
                if let Some(error) = outcome.persistence_error.as_deref() {
                    if account_enabled {
                        crate::alerts::emit_token_refresh_failure(
                            self,
                            account_id,
                            account_name,
                            &crosslane_translate::sanitize_error_message(&format!(
                                "refreshed credentials could not be persisted: {error}"
                            )),
                        );
                    }
                } else if outcome.changed {
                    crate::alerts::resolve_token_refresh_failure(self, account_id);
                }
                Ok(outcome)
            }
            Err(error) => {
                if account_enabled {
                    crate::alerts::emit_token_refresh_failure(
                        self,
                        account_id,
                        account_name,
                        &crosslane_translate::sanitize_error_message(&error.to_string()),
                    );
                } else {
                    crate::alerts::resolve_token_refresh_failure(self, account_id);
                }
                Err(error)
            }
        }
    }

    async fn reload_account_credentials(
        &self,
        pool: &AccountPool,
        account_id: &str,
    ) -> Result<Option<ReloadedCredentials>, String> {
        let _config_mutation = self.lock_config_mutation().await;
        let _transaction = self
            .lock_account_storage()
            .await
            .map_err(|error| error.to_string())?;
        let mut disk = AccountStore::load(&self.paths.accounts_file)
            .await
            .map_err(|error| error.to_string())?;
        self.configure_account_store(&mut disk);
        self.validate_or_restore_account_store(&disk).await?;
        let candidate = disk
            .find(account_id)
            .cloned()
            .ok_or_else(|| format!("account not found in credential store: {account_id}"))?;
        let runtime = pool
            .get(account_id)
            .await
            .ok_or_else(|| format!("account not found: {account_id}"))?;
        let current = runtime.account.read().await.clone();
        if !RefreshedCredentials::same_owner(&candidate, &current) {
            self.install_account_store(disk).await;
            return Ok(None);
        }
        let credentials_changed = candidate.credentials != current.credentials
            || candidate.profile_arn != current.profile_arn;
        if !credentials_changed {
            return Ok(None);
        }

        self.install_account_store(disk).await;
        Ok(Some(ReloadedCredentials {
            credentials: candidate.credentials,
            profile_arn: candidate.profile_arn,
        }))
    }

    /// Commits only the rotated credential fields for one account. Updating a
    /// single account avoids replaying a stale whole-pool snapshot over tokens
    /// refreshed concurrently by other accounts.
    async fn persist_refreshed_credentials(
        &self,
        pool: &AccountPool,
        refreshed: RefreshedCredentials,
    ) -> Result<(), String> {
        let _config_mutation = self.lock_config_mutation().await;
        let _transaction = self
            .lock_account_storage()
            .await
            .map_err(|error| error.to_string())?;
        let runtime = pool
            .get(&refreshed.account_id)
            .await
            .ok_or_else(|| format!("account not found: {}", refreshed.account_id))?;

        // A delayed success must not replace an operator's import, even if the
        // new account reused the same local ID and the watcher hasn't run yet.
        let mut next = AccountStore::load(&self.paths.accounts_file)
            .await
            .map_err(|error| error.to_string())?;
        self.configure_account_store(&mut next);
        self.validate_or_restore_account_store(&next).await?;
        if !next
            .find(&refreshed.account_id)
            .is_some_and(|account| refreshed.applies_to(account))
        {
            self.install_account_store(next).await;
            return Err("discarded refresh from a superseded credential generation".into());
        }

        // Reassert the freshly rotated fields while holding the same mutation
        // lock as the file watcher. This closes the window where a delayed
        // disk reload could replace them between refresh and persistence.
        {
            let mut account = runtime.account.write().await;
            if !refreshed.applies_to(&account) {
                return Err("discarded refresh from a superseded runtime account".into());
            }
            account.credentials = refreshed.credentials.clone();
            if let Some(profile_arn) = refreshed.profile_arn.as_ref() {
                account.profile_arn = Some(profile_arn.clone());
            }
        }

        let disk_unchanged = self.with_accounts(|current| {
            current.find(&refreshed.account_id) == next.find(&refreshed.account_id)
        });
        let credentials = refreshed.credentials;
        let profile_arn = refreshed.profile_arn;
        if !next.update(&refreshed.account_id, move |account| {
            account.credentials = credentials;
            if let Some(profile_arn) = profile_arn {
                account.profile_arn = Some(profile_arn);
            }
        }) {
            return Err(format!("account not found: {}", refreshed.account_id));
        }
        // A usage request may have just promoted the UID or recorded a plan
        // while this refresh was waiting for the storage lock. Do not demote
        // that live identity when installing the rotated credential row.
        if disk_unchanged {
            merge_runtime_account(&mut next, &*runtime.account.read().await);
        }
        next.save().await.map_err(|error| error.to_string())?;
        let live = disk_unchanged
            .then_some(refreshed.account_id)
            .into_iter()
            .collect();
        self.install_account_writeback(next, live).await;
        Ok(())
    }

    pub(crate) fn configure_account_store(&self, store: &mut AccountStore) {
        let config = self.config.current();
        store.set_compression_threshold(config.storage.compression_threshold);
        store.set_incremental_write(config.storage.incremental_write);
    }

    /// Persists mutable runtime state without granting a whole-pool snapshot
    /// permission to overwrite durable credentials or operator-managed fields.
    /// The lock is acquired before taking the snapshot, and the snapshot is
    /// merged into the latest on-disk store.
    pub(crate) async fn persist_runtime_accounts(&self) -> anyhow::Result<()> {
        let _config_mutation = self.lock_config_mutation().await;
        let _transaction = self.lock_account_storage().await?;
        let snapshot = self.pool().snapshot().await;
        let mut next = AccountStore::load(&self.paths.accounts_file).await?;
        self.configure_account_store(&mut next);
        self.validate_or_restore_account_store(&next)
            .await
            .map_err(anyhow::Error::msg)?;
        let mut live = HashSet::new();
        self.with_accounts(|current| {
            for account in snapshot {
                let unchanged = current.find(&account.id) == next.find(&account.id);
                if merge_runtime_account(&mut next, &account) && unchanged {
                    live.insert(account.id);
                }
            }
        });
        next.save().await?;
        self.install_account_writeback(next, live).await;
        Ok(())
    }

    /// Limit overlapping maintenance batches across CLI calls and timers.
    /// A request that needs a new grant does not queue behind bulk refreshes.
    pub(crate) async fn maintenance_slot(&self) -> tokio::sync::SemaphorePermit<'_> {
        self.maintenance_slots
            .acquire()
            .await
            .expect("maintenance semaphore stays open")
    }

    /// Refreshes every expiring account through the same cache-invalidation
    /// path as request-triggered and manual refreshes.
    pub async fn refresh_expiring_tokens(&self, pool: &AccountPool) -> TokenRefreshReport {
        let before_expiry = self
            .config
            .current()
            .effective_token_refresh_before_expiry();
        let accounts = pool
            .snapshot()
            .await
            .into_iter()
            .filter(|account| account.enabled)
            .collect::<Vec<_>>();
        let mut report = TokenRefreshReport {
            checked: accounts.len(),
            eligible: 0,
            refreshed: Vec::new(),
            failures: Vec::new(),
        };
        let width = self.config.current().tasks.account_refresh_concurrency;
        let now = crate::meter::now_secs();
        let eligible = accounts
            .into_iter()
            .filter(|a| a.is_token_expiring(now, before_expiry))
            .collect::<Vec<_>>();
        let targets = self
            .refresh_targets(pool, eligible.iter().map(|a| a.id.as_str()))
            .await;
        let targets = &targets;
        let mut jobs = futures::stream::iter(eligible)
            .map(|account| async move {
                let _slot = self.maintenance_slot().await;
                let result = match targets.get(&account.id) {
                    Some(target) => self.refresh_target_token(pool, target, false, None).await,
                    None => Err(RefreshError::NotFound),
                };
                (account, result)
            })
            .buffer_unordered(width);
        while let Some((account, result)) = jobs.next().await {
            report.eligible += 1;
            let account_name = account.display_name().to_owned();
            let account_id = account.id;
            match result {
                Ok(outcome) if outcome.changed && outcome.persisted() => {
                    report.refreshed.push((account_id, account_name));
                }
                Ok(outcome) if outcome.changed => report.failures.push((
                    account_id,
                    account_name,
                    RefreshError::Persistence(
                        outcome
                            .persistence_error
                            .unwrap_or_else(|| "refreshed credentials were not persisted".into()),
                    ),
                )),
                Ok(_) => {}
                Err(error) => report.failures.push((account_id, account_name, error)),
            }
        }
        report.refreshed.sort();
        report.failures.sort_by(|a, b| a.0.cmp(&b.0));
        report
    }

    pub fn install_tls_config(&self, config: axum_server::tls_rustls::RustlsConfig) {
        *write_lock(&self.tls_config) = Some(config);
    }

    /// 将文件热重载同步到依赖配置构造的运行时组件。
    async fn apply_runtime_config(&self, next: &Config) {
        let previous = read_lock(&self.runtime_config).clone();
        if previous.models.disabled != next.models.disabled {
            self.model_policy.replace(&next.models).await;
        }
        if serde_json::to_string(&previous.log).ok() != serde_json::to_string(&next.log).ok() {
            if let Err(error) = crate::logging::reload_config(&next.log) {
                tracing::warn!(%error, "failed to hot-reload log configuration");
            }
        }
        self.meter.replace_configs(&next.api_key);
        self.meter.set_daily_limit(next.pool.daily_credit_limit);
        if previous.server.max_concurrent_requests != next.server.max_concurrent_requests
            || serde_json::to_value(&previous.server.adaptive).ok()
                != serde_json::to_value(&next.server.adaptive).ok()
        {
            self.admission
                .set_maximum(next.server.max_concurrent_requests.max(1));
            self.adaptive_feedback.clear();
        }
        self.connections
            .set_maximum(next.server.max_connections.max(1));
        match self.accounts.write() {
            Ok(mut accounts) => {
                accounts.set_compression_threshold(next.storage.compression_threshold);
                accounts.set_incremental_write(next.storage.incremental_write);
            }
            Err(poisoned) => {
                let mut accounts = poisoned.into_inner();
                accounts.set_compression_threshold(next.storage.compression_threshold);
                accounts.set_incremental_write(next.storage.incremental_write);
            }
        }
        if previous.server.tls.enabled
            && next.server.tls.enabled
            && serde_json::to_string(&previous.server.tls).ok()
                != serde_json::to_string(&next.server.tls).ok()
        {
            if let (Some(tls), Some(runtime)) = (
                read_lock(&self.tls_config).clone(),
                self.runtime_handle.as_ref(),
            ) {
                let next_tls = next.server.tls.clone();
                runtime.spawn(async move {
                    let result = if let (Some(cert), Some(key)) =
                        (next_tls.cert.as_ref(), next_tls.key.as_ref())
                    {
                        tls.reload_from_pem(cert.as_bytes().to_vec(), key.as_bytes().to_vec())
                            .await
                    } else if let (Some(cert), Some(key)) =
                        (next_tls.cert_path.as_ref(), next_tls.key_path.as_ref())
                    {
                        tls.reload_from_pem_file(cert, key).await
                    } else {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "TLS certificate and key are required",
                        ))
                    };
                    if let Err(error) = result {
                        tracing::error!(%error, "failed to hot-reload TLS certificate");
                    }
                });
            }
        }
        if serde_json::to_string(&previous.webhook).ok()
            != serde_json::to_string(&next.webhook).ok()
            || serde_json::to_string(&previous.notify).ok()
                != serde_json::to_string(&next.notify).ok()
        {
            let current = self.notifier();
            *write_lock(&self.notifier) =
                current.reconfigured(next.webhook.clone(), next.notify.clone(), 1_024);
        }
        *write_lock(&self.runtime_config) = next.clone();
    }

    /// Adjusts global admission from proxy-side queueing and explicit upstream
    /// overloads. Model generation time is deliberately excluded.
    pub async fn adjust_admission(
        &self,
        feedback: Option<AdaptiveFeedbackSnapshot>,
        queued_requests: usize,
    ) -> usize {
        let config = self.config.current();
        let adaptive = &config.server.adaptive;
        let configured = config.server.max_concurrent_requests.max(1);
        // Waiting for a specific on-duty identity is not a shared upstream
        // bottleneck. Reducing global admission here also starves the backup.
        let queued_requests = if config
            .pool
            .untagged
            .as_ref()
            .is_some_and(|policy| policy.executing())
        {
            0
        } else {
            queued_requests
        };
        if !adaptive.enabled {
            self.admission.set_maximum(configured);
            return configured;
        }
        let current = self.admission.maximum();
        let decrease_step = (current / 10).max(1);
        let increase_step = (configured / 100).max(1);
        let feedback = feedback.unwrap_or_default();
        let overload_rate = if feedback.attempts == 0 {
            0.0
        } else {
            feedback.overloads as f64 / feedback.attempts as f64
        };
        let enough_latency_samples = feedback.successful_samples >= adaptive.minimum_samples.max(1);
        let pressure = queued_requests > 0
            || (feedback.overloads > 0
                && feedback.attempts >= adaptive.minimum_samples.max(1)
                && overload_rate >= adaptive.overload_error_rate)
            || (enough_latency_samples
                && feedback.p99_stream_slot_wait_ms > adaptive.p99_degrade_ms);
        let healthy = queued_requests == 0
            && feedback.overloads == 0
            && enough_latency_samples
            && feedback.p99_stream_slot_wait_ms < adaptive.p99_recover_ms;
        let next = if pressure {
            current.saturating_sub(decrease_step).max(1)
        } else if healthy {
            current.saturating_add(increase_step).min(configured)
        } else {
            current.min(configured)
        };
        self.admission.set_maximum(next);
        next
    }
}

async fn quarantine_corrupt_state(path: &std::path::Path, kind: &str, error: &str) {
    if !tokio::fs::try_exists(path).await.unwrap_or(false) {
        return;
    }
    let timestamp = crate::meter::now_secs();
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state");
    for suffix in 0..100u32 {
        let unique = if suffix == 0 {
            timestamp.to_string()
        } else {
            format!("{timestamp}-{suffix}")
        };
        let quarantine = path.with_file_name(format!("{file_name}.corrupt-{unique}"));
        if tokio::fs::try_exists(&quarantine).await.unwrap_or(true) {
            continue;
        }
        match tokio::fs::rename(path, &quarantine).await {
            Ok(()) => {
                warn!(
                    state_kind = kind,
                    source = %path.display(),
                    quarantine = %quarantine.display(),
                    reason = error,
                    "quarantined unreadable state file"
                );
                return;
            }
            Err(rename_error) => {
                warn!(
                    state_kind = kind,
                    path = %path.display(),
                    reason = error,
                    error = %rename_error,
                    "failed to quarantine unreadable state file"
                );
                return;
            }
        }
    }
    warn!(
        state_kind = kind,
        path = %path.display(),
        reason = error,
        "failed to quarantine unreadable state file because all backup names are occupied"
    );
}

async fn load_or_regenerate_replay_key(path: &std::path::Path) -> WebSearchReplayCodec {
    match tokio::fs::read_to_string(path).await {
        Ok(encoded) => match WebSearchReplayCodec::from_base64(&encoded) {
            Ok(codec) => return codec,
            Err(error) => quarantine_corrupt_state(path, "web-search replay key", &error).await,
        },
        Err(error) => {
            quarantine_corrupt_state(path, "web-search replay key", &error.to_string()).await
        }
    }

    let mut key = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut key);
    let encoded = format!("{}\n", URL_SAFE_NO_PAD.encode(key));
    if let Err(error) =
        crosslane_store::atomic::write_bytes_atomically(path, encoded.as_bytes(), Some(0o600)).await
    {
        warn!(
            path = %path.display(),
            %error,
            "failed to persist regenerated web-search replay key; using an ephemeral key"
        );
    } else {
        warn!(
            path = %path.display(),
            "regenerated web-search replay key; replay tokens issued before recovery are invalid"
        );
    }
    WebSearchReplayCodec::from_key(key)
}

fn build_kiro_client(
    upstream: &UpstreamConfig,
    model_policy: &Arc<crosslane_provider::ModelPolicy>,
) -> Result<KiroClient, KiroError> {
    let overrides = EndpointOverrides {
        codewhisperer_url: std::env::var("CROSSLANE_CODEWHISPERER_URL").ok(),
        amazonq_url: std::env::var("CROSSLANE_AMAZONQ_URL").ok(),
        mcp_url: std::env::var("CROSSLANE_MCP_URL").ok(),
        runtime_url: std::env::var("CROSSLANE_RUNTIME_URL").ok(),
        management_url: std::env::var("CROSSLANE_MANAGEMENT_URL").ok(),
    };
    Ok(KiroClient::new(upstream.clone(), overrides)?.with_model_policy(Arc::clone(model_policy)))
}

/// Merges only fields owned by runtime probes and health tracking. In
/// particular, credentials and operator-managed metadata are never copied from
/// a pool snapshot. Identity, profile and quota rejections belong to the
/// sending grant. Imports may reach disk before the watcher runs.
fn merge_runtime_account(store: &mut AccountStore, runtime: &Account) -> bool {
    let Some(mut merged) = store.find(&runtime.id).cloned() else {
        return false;
    };
    if !RefreshedCredentials::same_owner(&merged, runtime) {
        return false;
    }
    if merged.credentials != runtime.credentials
        || (merged.profile_arn.is_some() && merged.profile_arn != runtime.profile_arn)
    {
        // Preserve a missing numerical estimate across a normal token
        // rotation. Never replace newer data, a binding, or a quota flag.
        if merged.usage.is_none()
            && merged.upstream_user_id == runtime.upstream_user_id
            && !runtime.credit_exhausted
            && runtime
                .usage
                .as_ref()
                .is_some_and(|u| u.current < u.limit_without_overage())
        {
            merged.usage.clone_from(&runtime.usage);
            return store.replace_if_changed(merged);
        }
        return false;
    }
    if runtime.profile_arn.is_some() {
        merged.profile_arn.clone_from(&runtime.profile_arn);
    }
    if merged.upstream_user_id.is_none() && runtime.upstream_user_id.is_some() {
        merged
            .upstream_user_id
            .clone_from(&runtime.upstream_user_id);
    }
    if runtime.usage.is_some() {
        merged.usage.clone_from(&runtime.usage);
    }
    if runtime.subscription.is_some() {
        merged.subscription.clone_from(&runtime.subscription);
    }
    merged.credit_exhausted = runtime.credit_exhausted;
    store.replace_if_changed(merged)
}

pub(crate) fn same_account_tags(left: &[String], right: &[String]) -> bool {
    left.iter().collect::<HashSet<_>>() == right.iter().collect::<HashSet<_>>()
}

fn validate_service_account_references(
    config: &Config,
    accounts: &[Account],
    data_dir: &std::path::Path,
) -> Result<(), String> {
    let known_ids = accounts
        .iter()
        .map(|account| account.id.as_str())
        .collect::<HashSet<_>>();
    for service in &config.proxy_service {
        // Manual inclusions must resolve to a usable account. Exclusions may
        // intentionally remain as tombstones after an unbound account is
        // deleted, preventing an account re-imported with the same ID from
        // silently rejoining this service.
        for account_id in &service.account_ids {
            let (provider_id, local_id) = account_id
                .split_once('/')
                .unwrap_or(("kiro", account_id.as_str()));
            let exists = if provider_id == "kiro" {
                known_ids.contains(local_id)
            } else {
                let provider = config
                    .effective_providers()
                    .into_iter()
                    .find(|p| p.id == provider_id && p.kind == "copilot");
                if provider.is_none() {
                    return Err(format!("unknown account provider {provider_id}"));
                }
                crosslane_core::provider::ProviderId::parse(provider_id)
                    .map_err(|error| error.to_string())?;
                let file = data_dir
                    .join("providers")
                    .join(provider_id)
                    .join("accounts.json");
                let value: serde_json::Value = std::fs::read(file)
                    .ok()
                    .and_then(|raw| serde_json::from_slice(&raw).ok())
                    .unwrap_or_default();
                // Legacy arrays and the provider-scoped persistence envelope.
                let items = value.get("accounts").unwrap_or(&value);
                let owner_matches = value.get("provider_id").is_none_or(|id| id == provider_id);
                owner_matches
                    && items
                        .as_array()
                        .is_some_and(|items| items.iter().any(|account| account["id"] == local_id))
            };
            if !exists {
                return Err(format!(
                    "proxy service {} ({}) references unknown account {account_id}",
                    service.name, service.id
                ));
            }
        }
    }
    Ok(())
}

fn format_service_failures(failures: &[(String, String)]) -> String {
    failures
        .iter()
        .map(|(service_id, error)| format!("{service_id}: {error}"))
        .collect::<Vec<_>>()
        .join("; ")
}

pub struct AdmissionGate {
    maximum: AtomicUsize,
    current: AtomicUsize,
    other: AtomicUsize,
}

impl AdmissionGate {
    fn new(maximum: usize) -> Self {
        Self {
            maximum: AtomicUsize::new(maximum.max(1)),
            current: AtomicUsize::new(0),
            other: AtomicUsize::new(0),
        }
    }

    pub fn maximum(&self) -> usize {
        self.maximum.load(Ordering::Acquire)
    }

    pub fn current(&self) -> usize {
        self.current.load(Ordering::Acquire)
    }

    pub fn set_maximum(&self, maximum: usize) {
        self.maximum.store(maximum.max(1), Ordering::Release);
    }

    pub fn try_acquire(self: &Arc<Self>) -> Option<AdmissionGuard> {
        self.current
            .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |current| {
                (current < self.maximum()).then_some(current + 1)
            })
            .ok()
            .map(|_| AdmissionGuard {
                _permit: Arc::new(AdmissionPermit {
                    gate: Arc::clone(self),
                    counted_other: Mutex::new(false),
                }),
            })
    }
}

#[derive(Clone)]
pub struct AdmissionGuard {
    _permit: Arc<AdmissionPermit>,
}

struct AdmissionPermit {
    gate: Arc<AdmissionGate>,
    counted_other: Mutex<bool>,
}

impl AdmissionGuard {
    /// The initial slot limits bodies before the route is known. Once parsed,
    /// reserve the configured part of this same gate for Claude. Cloned guards
    /// and preflight/actual-model rechecks own a single request position.
    pub(crate) fn classify(&self, config: &Config, claude: bool) -> bool {
        let policy = config.pool.untagged.as_ref().filter(|cfg| cfg.executing());
        let gate = &self._permit.gate;
        let mut counted = lock(&self._permit.counted_other);
        if claude || policy.is_none() {
            if std::mem::take(&mut *counted) {
                gate.other.fetch_sub(1, Ordering::AcqRel);
            }
            return true;
        }
        if *counted {
            return true;
        }
        let reserve = policy.map_or(0, |cfg| cfg.shared.reserved_claude_requests);
        *counted = gate
            .other
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                // Adaptive pressure can lower the global ceiling below a
                // previously valid reservation. Keep at least one shared
                // position, even at the minimum global ceiling.
                let shared = gate.maximum().saturating_sub(reserve).max(1);
                (used < shared).then_some(used + 1)
            })
            .is_ok();
        *counted
    }
}

impl Drop for AdmissionPermit {
    fn drop(&mut self) {
        if *lock(&self.counted_other) {
            self.gate.other.fetch_sub(1, Ordering::AcqRel);
        }
        self.gate.current.fetch_sub(1, Ordering::AcqRel);
    }
}

fn read_lock<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_lock<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub struct BodyBudget {
    maximum: usize,
    current: AtomicUsize,
}

impl BodyBudget {
    fn new(maximum: usize) -> Self {
        Self {
            maximum,
            current: AtomicUsize::new(0),
        }
    }

    pub fn reserve(self: &Arc<Self>, bytes: usize) -> Option<BodyGuard> {
        let result = self
            .current
            .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |current| {
                current
                    .checked_add(bytes)
                    .filter(|next| *next <= self.maximum)
            });
        result.ok().map(|_| BodyGuard {
            budget: Arc::clone(self),
            bytes,
        })
    }
}

pub struct BodyGuard {
    budget: Arc<BodyBudget>,
    bytes: usize,
}

impl BodyGuard {
    pub fn reserve_more(&mut self, bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        let reserved = self
            .budget
            .current
            .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |current| {
                current
                    .checked_add(bytes)
                    .filter(|next| *next <= self.budget.maximum)
            })
            .is_ok();
        if reserved {
            self.bytes = self.bytes.saturating_add(bytes);
        }
        reserved
    }
}

impl Drop for BodyGuard {
    fn drop(&mut self) {
        self.budget.current.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crosslane_core::account::{AuthMethod, Credentials, Usage};
    use serde_json::json;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[test]
    fn adaptive_pressure_keeps_one_shared_position_without_overbooking() {
        use crosslane_core::config::{UntaggedConfig, UntaggedMode};
        let mut cfg = Config::default();
        let policy = cfg.pool.untagged.insert(UntaggedConfig::default());
        policy.mode = UntaggedMode::Enforce;
        policy.shared.reserved_claude_requests = 8;
        let gate = Arc::new(AdmissionGate::new(16));
        gate.set_maximum(2);
        let other = gate.try_acquire().unwrap();
        assert!(other.classify(&cfg, false));
        let primary = gate.try_acquire().unwrap();
        assert!(!primary.classify(&cfg, false));
        assert!(primary.classify(&cfg, true));
        assert!(gate.try_acquire().is_none());
        gate.set_maximum(1);
        assert!(!primary.classify(&cfg, false));
        drop(other);
        assert!(primary.classify(&cfg, false));
        assert!(gate.try_acquire().is_none());
    }

    #[test]
    fn admission_clones_hold_one_slot_until_the_last_attempt_or_stream_finishes() {
        let gate = Arc::new(AdmissionGate::new(1));
        let request = gate.try_acquire().unwrap();
        let attempt = request.clone();
        let stream = attempt.clone();
        drop(attempt);
        assert_eq!(gate.current(), 1);
        assert!(gate.try_acquire().is_none());
        drop(request);
        assert_eq!(gate.current(), 1);
        drop(stream);
        assert_eq!(gate.current(), 0);
        assert!(gate.try_acquire().is_some());
    }

    fn refreshable_account(id: &str, email: &str, token: &str) -> Account {
        Account {
            id: id.into(),
            email: email.into(),
            label: None,
            enabled: true,
            machine_id: "a".repeat(64),
            profile_arn: None,
            upstream_user_id: None,
            credentials: Credentials {
                access_token: token.into(),
                refresh_token: Some(format!("{token}-refresh")),
                client_id: Some("client-id".into()),
                client_secret: Some("client-secret".into()),
                region: "us-east-1".into(),
                expires_at: 0,
                auth_method: AuthMethod::Idc,
            },
            usage: None,
            subscription: None,
            tags: Vec::new(),
            created_at: 0,
            credit_exhausted: false,
        }
    }

    #[test]
    fn summary_distinguishes_checks_from_actual_refreshes() {
        let report = TokenRefreshReport {
            checked: 3,
            eligible: 1,
            refreshed: vec![("acc_one".into(), "Team account".into())],
            failures: Vec::new(),
        };
        assert_eq!(
            report.summary(),
            "ok: 3 checked, 1 eligible, 1 refreshed, 0 failures"
        );
    }

    #[tokio::test]
    async fn runtime_persistence_applies_external_tag_changes_but_not_bound_removal() {
        let directory = tempfile::tempdir().expect("tempdir");
        let paths = Paths::from_env_values(
            Some(directory.path().to_str().expect("utf8")),
            None,
            None,
            None,
        );
        crosslane_store::bootstrap::ensure_layout(&paths)
            .await
            .expect("layout");
        let mut accounts = AccountStore::load(&paths.accounts_file)
            .await
            .expect("accounts");
        let mut account = refreshable_account("acc_00000001", "one@example.com", "token");
        account.tags = vec!["team-a".into()];
        accounts.insert(account).expect("account");
        accounts.save().await.expect("save account");
        let mut config = Config::default();
        config
            .proxy_service
            .push(crosslane_core::config::ProxyServiceConfig {
                web_search_provider: None,
                crs_relay: None,
                id: "svc_team_a".into(),
                name: "team-a".into(),
                host: "127.0.0.1".into(),
                port: 5580,
                enabled: false,
                skip_user_agent_check: false,
                api_key_ids: Vec::new(),
                account_tag: Some("team-a".into()),
                account_ids: Vec::new(),
                excluded_account_ids: Vec::new(),
                created_at: 0,
                default_provider: String::new(),
                allowed_providers: Vec::new(),
            });
        let state = AppState::new(paths.clone(), ConfigHandle::new(config), accounts);

        let mut external = AccountStore::load(&paths.accounts_file)
            .await
            .expect("external store");
        assert!(external.update("acc_00000001", |account| {
            account.tags = vec!["team-b".into()];
        }));
        external.save().await.expect("external save");

        state
            .persist_runtime_accounts()
            .await
            .expect("tag changes on bound accounts are allowed");
        assert_eq!(
            state.with_accounts(|store| store
                .find("acc_00000001")
                .expect("runtime account")
                .tags
                .clone()),
            ["team-b"]
        );

        // Move the account back into the service pool, then delete it outside
        // the daemon: removing a bound account must still be rejected.
        let mut external = AccountStore::load(&paths.accounts_file)
            .await
            .expect("external store");
        assert!(external.update("acc_00000001", |account| {
            account.tags = vec!["team-a".into()];
        }));
        external.save().await.expect("external save");
        state
            .persist_runtime_accounts()
            .await
            .expect("re-tag into the service pool");
        let mut external = AccountStore::load(&paths.accounts_file)
            .await
            .expect("external store");
        assert!(external.remove("acc_00000001").is_some());
        external.save().await.expect("external save");

        let error = state
            .persist_runtime_accounts()
            .await
            .expect_err("bound account removal must stay rejected");
        assert!(error.to_string().contains("bound to proxy service"));
        let restored = AccountStore::load(&paths.accounts_file)
            .await
            .expect("restored account store");
        assert_eq!(
            restored
                .find("acc_00000001")
                .expect("restored account")
                .tags,
            ["team-a"]
        );
    }

    #[tokio::test]
    async fn rejected_api_keys_do_not_start_oauth_refresh_or_raise_refresh_incidents() {
        let server = MockServer::start().await;
        let directory = tempfile::tempdir().unwrap();
        let paths =
            Paths::from_env_values(Some(directory.path().to_str().unwrap()), None, None, None);
        crosslane_store::bootstrap::ensure_layout(&paths)
            .await
            .unwrap();
        let mut accounts = AccountStore::load(&paths.accounts_file).await.unwrap();
        let mut account =
            refreshable_account("acc_00000009", "headless@example.com", "ksk_synthetic");
        account.credentials.auth_method = AuthMethod::ApiKey;
        account.credentials.refresh_token = None;
        account.credentials.client_id = None;
        account.credentials.client_secret = None;
        accounts.insert(account).unwrap();
        accounts.save().await.unwrap();
        let mut config = Config::default();
        config.webhook.push(
            serde_json::from_value(json!({
                "name":"test", "kind":"custom", "url":server.uri(),
                "events":[crosslane_notify::WebhookEventKind::TokenRefreshFailed.as_str()]
            }))
            .unwrap(),
        );
        let state = AppState::new(paths, ConfigHandle::new(config), accounts);
        let pool = state.pool();
        assert!(matches!(
            state
                .refresh_account_token_after_auth_failure(&pool, "acc_00000009", "ksk_synthetic")
                .await,
            Err(RefreshError::NotRefreshable)
        ));
        assert!(matches!(
            state
                .refresh_account_token(&pool, "acc_00000009", true)
                .await,
            Err(RefreshError::NotRefreshable)
        ));
        assert!(!state.notifier().incident_active(
            crosslane_notify::WebhookEventKind::TokenRefreshFailed,
            Some("acc_00000009")
        ));
        assert!(
            !state
                .refresh_account_token(&pool, "acc_00000009", false)
                .await
                .unwrap()
                .changed
        );
        let runtime = pool.get("acc_00000009").await.unwrap();
        runtime.account.write().await.credentials.access_token = "ksk_rotated".into();
        let outcome = state
            .refresh_account_token_after_auth_failure(&pool, "acc_00000009", "ksk_synthetic")
            .await
            .unwrap();
        assert!(!outcome.changed);
        let mut entries = tokio::fs::read_dir(directory.path()).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            assert!(!entry.file_name().to_string_lossy().contains(".refresh."));
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn refreshed_credentials_for_concurrent_accounts_are_committed_without_lost_updates() {
        let directory = tempfile::tempdir().expect("tempdir");
        let paths = Paths::from_env_values(
            Some(directory.path().to_str().expect("utf8")),
            None,
            None,
            None,
        );
        crosslane_store::bootstrap::ensure_layout(&paths)
            .await
            .expect("layout");
        let mut accounts = AccountStore::load(&paths.accounts_file)
            .await
            .expect("accounts");
        accounts
            .insert(refreshable_account(
                "acc_00000001",
                "one@example.com",
                "old-one",
            ))
            .expect("first account");
        accounts
            .insert(refreshable_account(
                "acc_00000002",
                "two@example.com",
                "old-two",
            ))
            .expect("second account");
        accounts.save().await.expect("save accounts");
        let state = AppState::new(
            paths.clone(),
            ConfigHandle::new(Config::default()),
            accounts,
        );
        let pool = state.pool();

        let first = RefreshedCredentials::for_account(
            pool.get("acc_00000001")
                .await
                .unwrap()
                .account
                .read()
                .await
                .clone(),
            Credentials {
                access_token: "new-one".into(),
                refresh_token: Some("new-one-refresh".into()),
                client_id: Some("client-id".into()),
                client_secret: Some("client-secret".into()),
                region: "us-east-1".into(),
                expires_at: 3_000_000_000,
                auth_method: AuthMethod::Idc,
            },
            None,
        );
        let second = RefreshedCredentials::for_account(
            pool.get("acc_00000002")
                .await
                .unwrap()
                .account
                .read()
                .await
                .clone(),
            Credentials {
                access_token: "new-two".into(),
                refresh_token: Some("new-two-refresh".into()),
                client_id: Some("client-id".into()),
                client_secret: Some("client-secret".into()),
                region: "us-east-1".into(),
                expires_at: 3_000_000_001,
                auth_method: AuthMethod::Idc,
            },
            None,
        );

        let (first_result, second_result) = tokio::join!(
            state.persist_refreshed_credentials(&pool, first),
            state.persist_refreshed_credentials(&pool, second),
        );
        first_result.expect("persist first account");
        second_result.expect("persist second account");

        let persisted = AccountStore::load(&paths.accounts_file)
            .await
            .expect("reload accounts");
        assert_eq!(
            persisted
                .find("acc_00000001")
                .expect("first persisted account")
                .credentials
                .refresh_token
                .as_deref(),
            Some("new-one-refresh")
        );
        assert_eq!(
            persisted
                .find("acc_00000002")
                .expect("second persisted account")
                .credentials
                .refresh_token
                .as_deref(),
            Some("new-two-refresh")
        );
    }

    #[tokio::test]
    async fn independent_daemons_serialize_rotating_refresh_token_consumption() {
        let server = MockServer::start().await;
        let attempts = Arc::new(AtomicUsize::new(0));
        let responder_attempts = Arc::clone(&attempts);
        Mock::given(method("POST"))
            .and(path("/refresh"))
            .respond_with(move |_request: &wiremock::Request| {
                if responder_attempts.fetch_add(1, Ordering::AcqRel) == 0 {
                    ResponseTemplate::new(200)
                        .set_delay(std::time::Duration::from_millis(150))
                        .set_body_raw(
                            r#"{"accessToken":"rotated-access","refreshToken":"rotated-refresh","expiresIn":3600}"#,
                            "application/json",
                        )
                } else {
                    ResponseTemplate::new(400).set_body_string("invalid_request")
                }
            })
            .expect(2)
            .mount(&server)
            .await;

        let directory = tempfile::tempdir().expect("tempdir");
        let paths = Paths::from_env_values(
            Some(directory.path().to_str().expect("utf8")),
            None,
            None,
            None,
        );
        crosslane_store::bootstrap::ensure_layout(&paths)
            .await
            .expect("layout");
        let mut initial = AccountStore::load(&paths.accounts_file)
            .await
            .expect("accounts");
        initial
            .insert(refreshable_account(
                "acc_00000001",
                "one@example.com",
                "old-access",
            ))
            .expect("account");
        initial.save().await.expect("save account");
        let first_store = AccountStore::load(&paths.accounts_file)
            .await
            .expect("first store");
        let second_store = AccountStore::load(&paths.accounts_file)
            .await
            .expect("second store");
        let first = AppState::new(
            paths.clone(),
            ConfigHandle::new(Config::default()),
            first_store,
        );
        let second = AppState::new(
            paths.clone(),
            ConfigHandle::new(Config::default()),
            second_store,
        );
        let endpoint = format!("{}/refresh", server.uri());
        *write_lock(&first.refresher) = TokenRefresher::new(300)
            .expect("first refresher")
            .with_endpoint(endpoint.clone());
        *write_lock(&second.refresher) = TokenRefresher::new(300)
            .expect("second refresher")
            .with_endpoint(endpoint);
        let first_pool = first.pool();
        let second_pool = second.pool();

        let (first_result, second_result) = tokio::join!(
            first.refresh_account_token_after_auth_failure(
                &first_pool,
                "acc_00000001",
                "old-access"
            ),
            second.refresh_account_token_after_auth_failure(
                &second_pool,
                "acc_00000001",
                "old-access"
            ),
        );
        assert!(first_result.expect("first refresh").changed);
        assert!(second_result.expect("second refresh").changed);
        assert_eq!(attempts.load(Ordering::Acquire), 2);

        let persisted = AccountStore::load(&paths.accounts_file)
            .await
            .expect("persisted store");
        let account = persisted.find("acc_00000001").expect("account");
        assert_eq!(account.credentials.access_token, "rotated-access");
        assert_eq!(
            account.credentials.refresh_token.as_deref(),
            Some("rotated-refresh")
        );
    }

    #[tokio::test]
    async fn an_external_import_cannot_inherit_late_uid_quota_or_alert_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let paths = Paths::from_env_values(directory.path().to_str(), None, None, None);
        crosslane_store::bootstrap::ensure_layout(&paths)
            .await
            .unwrap();
        let mut store = AccountStore::load(&paths.accounts_file).await.unwrap();
        let id = "acc_00000001";
        let original = refreshable_account(id, "one@example.test", "old-access");
        store.insert(original).unwrap();
        store.save().await.unwrap();
        let state = AppState::new(paths.clone(), ConfigHandle::new(Config::default()), store);
        let old = state.pool().get(id).await.unwrap();
        let usage = Usage {
            current: 100.,
            limit: 100.,
            overage_cap: None,
            percent_used: 100.,
            next_reset_date: None,
            updated_at: 123,
        };
        // A response has updated memory but its storage task has not run.
        {
            let mut stale = old.account.write().await;
            stale.upstream_user_id = Some("previous-generation".into());
            stale.credit_exhausted = true;
            stale.usage = Some(usage.clone());
        }
        state.record_authoritative_usage(id, usage);
        state.observe_credit_transition(id, 1, AccountCreditState::Exhausted);
        let mut external = AccountStore::load(&paths.accounts_file).await.unwrap();
        assert!(external.update(id, |row| {
            row.credentials.access_token = "imported-access".into();
        }));
        external.save().await.unwrap();
        state.persist_runtime_accounts().await.unwrap();
        let disk = AccountStore::load(&paths.accounts_file).await.unwrap();
        let replacement = state.pool().get(id).await.unwrap();
        assert!(!Arc::ptr_eq(&old, &replacement));
        let live = replacement.account.read().await;
        for account in [disk.find(id).unwrap(), &*live] {
            assert_eq!(account.credentials.access_token, "imported-access");
            assert!(
                account.upstream_user_id.is_none(),
                "bound the old grant's UID"
            );
            assert!(
                !account.credit_exhausted,
                "inherited an old quota rejection"
            );
            assert!(account.usage.is_none());
        }
        assert!(state.authoritative_usage(id).is_none());
        assert_eq!(
            state.observe_credit_transition(id, 2, AccountCreditState::Exhausted),
            1
        );
    }

    #[tokio::test]
    async fn stale_runtime_snapshot_cannot_roll_back_rotated_durable_credentials() {
        let directory = tempfile::tempdir().expect("tempdir");
        let paths = Paths::from_env_values(
            Some(directory.path().to_str().expect("utf8")),
            None,
            None,
            None,
        );
        crosslane_store::bootstrap::ensure_layout(&paths)
            .await
            .expect("layout");
        let mut accounts = AccountStore::load(&paths.accounts_file)
            .await
            .expect("accounts");
        let mut original = refreshable_account("acc_00000001", "one@example.com", "old-access");
        original.profile_arn = Some("old-profile".into());
        accounts.insert(original).expect("account");
        accounts.save().await.expect("save account");
        let state = AppState::new(
            paths.clone(),
            ConfigHandle::new(Config::default()),
            accounts,
        );

        // Simulate a credential rotation that reached durable storage while a
        // stale pool snapshot still contains the previous token generation.
        let mut durable = AccountStore::load(&paths.accounts_file)
            .await
            .expect("durable store");
        assert!(durable.update("acc_00000001", |account| {
            account.label = Some("operator-label".into());
            account.credentials.access_token = "rotated-access".into();
            account.credentials.refresh_token = Some("rotated-refresh".into());
            account.credentials.expires_at = 3_000_000_000;
            account.profile_arn = Some("rotated-profile".into());
        }));
        durable.save().await.expect("persist rotation");

        let runtime = state
            .pool()
            .get("acc_00000001")
            .await
            .expect("runtime account");
        {
            let mut stale = runtime.account.write().await;
            stale.usage = Some(Usage {
                current: 42.0,
                limit: 100.0,
                overage_cap: None,
                percent_used: 42.0,
                next_reset_date: None,
                updated_at: 123,
            });
        }
        state
            .persist_runtime_accounts()
            .await
            .expect("persist runtime fields");

        let persisted = AccountStore::load(&paths.accounts_file)
            .await
            .expect("reload persisted store");
        let account = persisted.find("acc_00000001").expect("account");
        assert_eq!(account.credentials.access_token, "rotated-access");
        assert_eq!(
            account.credentials.refresh_token.as_deref(),
            Some("rotated-refresh")
        );
        assert_eq!(account.profile_arn.as_deref(), Some("rotated-profile"));
        assert_eq!(account.label.as_deref(), Some("operator-label"));
        assert_eq!(
            account.usage.as_ref().map(|usage| usage.current),
            Some(42.0)
        );
        let runtime = state
            .pool()
            .get("acc_00000001")
            .await
            .expect("runtime account")
            .account
            .read()
            .await
            .clone();
        assert_eq!(runtime.credentials.access_token, "rotated-access");
        assert_eq!(
            runtime.credentials.refresh_token.as_deref(),
            Some("rotated-refresh")
        );
    }

    #[tokio::test]
    async fn proactive_idc_400_reloads_new_credentials_from_disk_before_retrying() {
        check_idc_reload(false).await;
    }

    #[tokio::test]
    async fn proactive_idc_400_still_refreshes_an_expired_replacement_token() {
        check_idc_reload(true).await;
    }

    async fn check_idc_reload(expired_replacement: bool) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/refresh"))
            .and(body_json(json!({
                "clientId": "client-id",
                "clientSecret": "client-secret",
                "grantType": "refresh_token",
                "refreshToken": "old-access-refresh"
            })))
            .respond_with(ResponseTemplate::new(400).set_body_string("invalid_request"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/refresh"))
            .and(body_json(json!({
                "clientId": "new-client-id",
                "clientSecret": "new-client-secret",
                "grantType": "refresh_token",
                "refreshToken": "external-refresh"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"accessToken":"recovered-access","refreshToken":"recovered-refresh","expiresIn":3600}"#,
                "application/json",
            ))
            .expect(1)
            .mount(&server)
            .await;

        let directory = tempfile::tempdir().expect("tempdir");
        let paths = Paths::from_env_values(
            Some(directory.path().to_str().expect("utf8")),
            None,
            None,
            None,
        );
        crosslane_store::bootstrap::ensure_layout(&paths)
            .await
            .expect("layout");
        let mut accounts = AccountStore::load(&paths.accounts_file)
            .await
            .expect("accounts");
        accounts
            .insert(refreshable_account(
                "acc_00000001",
                "one@example.com",
                "old-access",
            ))
            .expect("account");
        accounts.save().await.expect("save account");
        let state = AppState::new(
            paths.clone(),
            ConfigHandle::new(Config::default()),
            accounts,
        );
        let pool = state.pool();
        *write_lock(&state.refresher) = TokenRefresher::new(300)
            .expect("refresher")
            .with_endpoint(format!("{}/refresh", server.uri()));

        let mut external = AccountStore::load(&paths.accounts_file)
            .await
            .expect("external store");
        assert!(external.update("acc_00000001", |account| {
            // A rotated access token is not evidence of recovery when the
            // imported snapshot is already expired. Try its new refresh grant.
            if expired_replacement {
                account.credentials.access_token = "expired-external-access".into();
                account.credentials.expires_at = 1;
            }
            account.credentials.refresh_token = Some("external-refresh".into());
            account.credentials.client_id = Some("new-client-id".into());
            account.credentials.client_secret = Some("new-client-secret".into());
        }));
        external.save().await.expect("external credential update");

        let outcome = state
            .refresh_account_token(&pool, "acc_00000001", false)
            .await
            .expect("refresh recovers");

        assert!(outcome.changed);
        assert!(outcome.persisted());
        let persisted = AccountStore::load(&paths.accounts_file)
            .await
            .expect("persisted store");
        let credentials = &persisted
            .find("acc_00000001")
            .expect("persisted account")
            .credentials;
        assert_eq!(credentials.access_token, "recovered-access");
        assert_eq!(
            credentials.refresh_token.as_deref(),
            Some("recovered-refresh")
        );
    }

    #[test]
    fn adaptive_feedback_uses_stream_slot_wait_and_overload_samples() {
        let feedback = AdaptiveFeedback::default();
        for wait_ms in [5, 10, 20, 50, 250] {
            feedback.record_success(wait_ms);
        }
        feedback.record_failure(true);

        let snapshot = feedback.take_if_ready(5).expect("feedback");
        assert_eq!(snapshot.attempts, 6);
        assert_eq!(snapshot.successful_samples, 5);
        assert_eq!(snapshot.overloads, 1);
        assert_eq!(snapshot.p99_stream_slot_wait_ms, 250);
        assert!(feedback.take_if_ready(5).is_none());
    }

    #[tokio::test]
    async fn adaptive_admission_ignores_generation_duration_and_tracks_pressure() {
        let directory = tempfile::tempdir().expect("tempdir");
        let paths = Paths::from_env_values(
            Some(directory.path().to_str().expect("utf8")),
            None,
            None,
            None,
        );
        crosslane_store::bootstrap::ensure_layout(&paths)
            .await
            .expect("layout");
        let accounts = AccountStore::load(&paths.accounts_file)
            .await
            .expect("accounts");
        let mut config = Config::default();
        config.server.adaptive.enabled = true;
        let state = AppState::new(paths, ConfigHandle::new(config), accounts);

        state.admission.set_maximum(300);
        let healthy = AdaptiveFeedbackSnapshot {
            attempts: 5,
            successful_samples: 5,
            overloads: 0,
            p99_stream_slot_wait_ms: 20,
        };
        assert_eq!(state.adjust_admission(Some(healthy), 0).await, 305);

        let slot_pressure = AdaptiveFeedbackSnapshot {
            p99_stream_slot_wait_ms: 250,
            ..healthy
        };
        assert_eq!(state.adjust_admission(Some(slot_pressure), 0).await, 275);

        let upstream_pressure = AdaptiveFeedbackSnapshot {
            attempts: 5,
            successful_samples: 4,
            overloads: 1,
            p99_stream_slot_wait_ms: 20,
        };
        assert_eq!(
            state.adjust_admission(Some(upstream_pressure), 0).await,
            248
        );
        assert_eq!(state.adjust_admission(None, 1).await, 224);
        assert_eq!(state.adjust_admission(None, 0).await, 224);
    }

    #[tokio::test]
    async fn corrupt_auxiliary_state_starts_in_recoverable_mode() {
        let directory = tempfile::tempdir().expect("tempdir");
        let paths = Paths::from_env_values(
            Some(directory.path().to_str().expect("utf8")),
            None,
            None,
            None,
        );
        crosslane_store::bootstrap::ensure_layout(&paths)
            .await
            .expect("layout");
        tokio::fs::write(&paths.daily_file, "{not-json")
            .await
            .expect("corrupt daily");
        tokio::fs::write(&paths.stats_file, r#"{"total":{}}"#)
            .await
            .expect("corrupt stats");
        tokio::fs::write(&paths.web_search_replay_key_file, "not-a-valid-key")
            .await
            .expect("corrupt replay key");
        let accounts = AccountStore::load(&paths.accounts_file)
            .await
            .expect("accounts");

        let state = AppState::load(
            paths.clone(),
            ConfigHandle::new(Config::default()),
            accounts,
        )
        .await
        .expect("management state remains available");

        assert!(state.meter.recovery_error().is_some());
        assert_eq!(state.stats.snapshot(None).total.requests, 0);
        let mut entries = tokio::fs::read_dir(&paths.data_dir)
            .await
            .expect("data directory");
        let mut quarantined = Vec::new();
        while let Some(entry) = entries.next_entry().await.expect("directory entry") {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.contains(".corrupt-") {
                quarantined.push(name);
            }
        }
        assert_eq!(quarantined.len(), 3);
        state.meter.rollover_daily().await.unwrap();
        crosslane_store::bootstrap::ensure_layout(&paths)
            .await
            .unwrap();
        assert!(Meter::load(&paths.daily_file, &[]).await.is_err());
        assert!(state.meter.reserve(None, 1.0).is_err());
        state.meter.reset_daily().await.unwrap();
        assert!(Meter::load(&paths.daily_file, &[]).await.is_ok());
        let replay_key = tokio::fs::read_to_string(&paths.web_search_replay_key_file)
            .await
            .expect("regenerated replay key");
        WebSearchReplayCodec::from_base64(&replay_key).expect("valid regenerated replay key");
    }
}
