//! One discovery attempt per credential generation across timer, admin and
//! service-scoped refreshes. No credential or request content is persisted.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crosslane_core::account::{Account, PlanKey};
use crosslane_kiro::{KiroError, ModelInfo, ModelSource};
use crosslane_pool::catalog::{CatalogSample, CatalogSource};
use crosslane_pool::{identity_key, scheduling_time_ms, AccountPool, AccountState};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex as AsyncMutex, Notify, Semaphore};

use super::{lock, read_lock, AppState};

#[cfg(test)]
mod tests;

pub(crate) const MAX_DISCOVERY_CALLS: usize = 20;
type Discovery = Result<(Vec<ModelInfo>, ModelSource), KiroError>;

pub(crate) struct CatalogFlight {
    key: FetchKey,
    round: Mutex<Option<u64>>,
    result: AsyncMutex<Option<(Weak<AccountState>, Discovery)>>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct FetchKey {
    identity: String,
    local_generation: String,
    provisional: bool,
    binding: [u8; 32],
    plan: PlanKey,
    revision: u64,
}

impl FetchKey {
    pub(super) fn new(account: &Account, revision: u64) -> Self {
        let provisional = account
            .upstream_user_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty());
        // A first usage response can supply the permanent user ID while an
        // upstream cooldown on this local account is already in effect.
        // Distinguish reimports and never key this bridge by a rotating bearer.
        let mut hash = Sha256::new();
        hash.update(account.created_at.to_be_bytes());
        let email = account.email.trim().to_ascii_lowercase();
        for value in [account.id.as_str(), account.machine_id.as_str(), &email] {
            hash.update((value.len() as u64).to_be_bytes());
            hash.update(value.as_bytes());
        }
        Self {
            identity: identity_key(account),
            plan: account.plan_key(),
            local_generation: format!("pending:{:x}", hash.finalize()),
            provisional,
            binding: binding(account),
            revision,
        }
    }
}

#[derive(Clone, Default)]
struct Backoff {
    binding: [u8; 32],
    failures: u32,
    until: u64,
    auth_only: bool,
}

pub(crate) struct CatalogRefresh {
    revision: AtomicU64,
    pending: Mutex<HashMap<FetchKey, Weak<CatalogFlight>>>,
    retries: Mutex<HashMap<String, Backoff>>,
    scoped_until: Mutex<HashMap<String, u64>>,
    slots: Semaphore,
    wake: Notify,
}

impl Default for CatalogRefresh {
    fn default() -> Self {
        Self {
            revision: AtomicU64::new(1),
            pending: Mutex::default(),
            retries: Mutex::default(),
            scoped_until: Mutex::default(),
            slots: Semaphore::new(MAX_DISCOVERY_CALLS),
            wake: Notify::new(),
        }
    }
}

impl CatalogRefresh {
    pub(super) fn reconfigure(&self) {
        self.revision.fetch_add(1, Ordering::AcqRel);
        lock(&self.scoped_until).clear();
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub(crate) fn accepts(&self, revision: u64, before: &Account, current: &Account) -> bool {
        self.revision() == revision
            && current.enabled == before.enabled
            && current.tags == before.tags
            && identity_key(current) == identity_key(before)
            && binding(current) == binding(before)
    }

    pub(crate) fn request(&self) {
        self.wake.notify_one();
    }

    pub(crate) async fn wait(&self) {
        self.wake.notified().await;
    }

    /// Rate-limit list requests even after their discovery future completed.
    /// Overlapping services share the same budget per local account. This
    /// guard does not apply to timer rounds, denial probes or explicit admin
    /// refreshes, which still honor the upstream's account backoff.
    pub(crate) fn claim_scoped(
        &self,
        ids: &HashSet<String>,
        now: u64,
        interval: u64,
    ) -> Vec<String> {
        let mut until = lock(&self.scoped_until);
        until.retain(|_, deadline| *deadline > now);
        let next = now.saturating_add(interval.min(15_000));
        let mut selected = Vec::new();
        for id in ids {
            if !until.contains_key(id) {
                until.insert(id.clone(), next);
                selected.push(id.clone());
            }
        }
        selected
    }

    pub(crate) fn reserve(
        &self,
        account: &Account,
        revision: u64,
        round: Option<u64>,
    ) -> Arc<CatalogFlight> {
        let key = FetchKey::new(account, revision);
        let mut pending = lock(&self.pending);
        if let Some(slot) = pending.get(&key).and_then(Weak::upgrade) {
            // Even when a manual caller started the fetch, one overlapping
            // timer round can use the actual observation and its real times.
            if let Some(id) = round {
                lock(&slot.round).get_or_insert(id);
            }
            return slot;
        }
        if pending.len() >= pending.capacity() {
            pending.retain(|_, slot| slot.strong_count() != 0);
        }
        let slot = Arc::new(CatalogFlight {
            key: key.clone(),
            round: Mutex::new(round),
            result: AsyncMutex::default(),
        });
        pending.insert(key, Arc::downgrade(&slot));
        slot
    }

    fn failed(&self, key: &FetchKey, now_ms: u64, error: &KiroError) {
        let mut retries = lock(&self.retries);
        retries.retain(|_, record| record.until.saturating_add(300_000) > now_ms);
        let record = retries.entry(key.identity.clone()).or_default();
        if record.auth_only && record.binding != key.binding {
            *record = Backoff {
                binding: key.binding,
                ..Backoff::default()
            };
        }
        let retry_after = error.cooldown_ms();
        if !record.auth_only && record.until > now_ms && error.is_auth() && retry_after.is_none() {
            // A concurrent credential failure cannot weaken a live
            // account-wide limit into a token-specific retry.
            return;
        }
        let wait = (15_000_u64 << record.failures.min(3)).max(retry_after.unwrap_or(0));
        record.binding = key.binding;
        record.auth_only = error.is_auth() && retry_after.is_none();
        record.failures = record.failures.saturating_add(1);
        record.until = record.until.max(now_ms.saturating_add(wait));
        if key.provisional && !record.auth_only {
            let pending = record.clone();
            retries.insert(key.local_generation.clone(), pending);
        }
    }

    fn succeeded(&self, key: &FetchKey, now_ms: u64) {
        let mut retries = lock(&self.retries);
        // Another already-started fetch for this identity may just have
        // received Retry-After. This response cannot cancel that deadline.
        for id in [&key.identity, &key.local_generation] {
            if retries
                .get(id)
                .is_some_and(|r| r.auth_only || r.until <= now_ms)
            {
                retries.remove(id);
            }
        }
    }

    fn blocked(&self, key: &FetchKey, now_ms: u64) -> bool {
        let retries = lock(&self.retries);
        retries.get(&key.identity).is_some_and(|retry| {
            (!retry.auth_only || retry.binding == key.binding) && now_ms < retry.until
        }) || (!key.provisional
            && retries
                .get(&key.local_generation)
                .is_some_and(|retry| now_ms < retry.until))
    }

    pub(crate) fn retry_ready(&self, account: &Account, now_ms: u64) -> bool {
        !self.blocked(&FetchKey::new(account, self.revision()), now_ms)
    }
}

// Do not hash changing usage, label or refresh timestamps: they cannot change
// what the bearer is allowed to discover. Length prefixes distinguish domains.
fn binding(account: &Account) -> [u8; 32] {
    let mut hash = Sha256::new();
    for value in [
        account.id.as_str(),
        account.machine_id.as_str(),
        account.upstream_user_id.as_deref().unwrap_or(""),
        account.profile_arn.as_deref().unwrap_or(""),
        account.credentials.region.as_str(),
        account.credentials.access_token.as_str(),
    ] {
        hash.update((value.len() as u64).to_be_bytes());
        hash.update(value.as_bytes());
    }
    for tag in &account.tags {
        hash.update((tag.len() as u64).to_be_bytes());
        hash.update(tag.as_bytes());
    }
    hash.update([account.credentials.auth_method as u8]);
    hash.update(account.created_at.to_be_bytes());
    hash.finalize().into()
}

fn local_error(message: &str) -> KiroError {
    KiroError {
        status: None,
        endpoint: "catalog".into(),
        message: message.into(),
    }
}

fn stale() -> KiroError {
    local_error("discarded model discovery from a superseded account or configuration")
}

fn sample_source(result: &Result<(Vec<ModelInfo>, ModelSource), KiroError>) -> CatalogSource {
    match result {
        Ok((_, ModelSource::Upstream)) => CatalogSource::Upstream,
        Ok((_, ModelSource::Static)) => CatalogSource::Static,
        Err(error) if error.is_auth() => CatalogSource::Unauthorized,
        Err(error)
            if error.status == Some(502)
                && (error.endpoint == "ListAvailableModels"
                    || error.message.contains("pagination limit")
                    || error.message.contains("page token")) =>
        {
            CatalogSource::Invalid
        }
        _ => CatalogSource::Fallback,
    }
}

impl AppState {
    /// Publish metadata and its config check as one transaction. A canceled
    /// or superseded sweep must never mark the next configuration's cache fresh.
    pub(crate) fn publish_model_catalog(
        &self,
        revision: u64,
        scan: u64,
        models: Vec<ModelInfo>,
        merge: bool,
    ) -> bool {
        let _config = read_lock(&self.runtime_config);
        if self.catalog_refresh.revision() != revision {
            return false;
        }
        self.models.publish(scan, models, merge);
        true
    }

    pub(super) async fn discover_scheduled_models(
        &self,
        pool: &AccountPool,
        account: &Account,
        round: Option<u64>,
    ) -> Result<(Vec<ModelInfo>, ModelSource), KiroError> {
        let slot = self
            .catalog_refresh
            .reserve(account, self.catalog_refresh.revision(), round);
        self.discover_reserved(pool, account, slot).await
    }

    pub(crate) async fn discover_reserved(
        &self,
        pool: &AccountPool,
        account: &Account,
        slot: Arc<CatalogFlight>,
    ) -> Discovery {
        let mut pending = slot.result.lock().await;
        let runtime = pool.get(&account.id).await.ok_or_else(stale)?;
        if let Some((owner, result)) = pending.as_ref() {
            let actual = runtime.account.read().await;
            if !owner.ptr_eq(&Arc::downgrade(&runtime))
                || !actual.enabled
                || self.catalog_refresh.revision() != slot.key.revision
                || FetchKey::new(&actual, slot.key.revision) != slot.key
            {
                return Err(stale());
            }
            return result.clone();
        }
        let result = self.fetch_catalog(pool, account, &slot, &runtime).await;
        *pending = Some((Arc::downgrade(&runtime), result.clone()));
        // A queued member keeps its reservation, but independent calls
        // starting after completion must observe the upstream again.
        lock(&self.catalog_refresh.pending).remove(&slot.key);
        result
    }

    async fn fetch_catalog(
        &self,
        pool: &AccountPool,
        account: &Account,
        slot: &CatalogFlight,
        runtime: &Arc<AccountState>,
    ) -> Result<(Vec<ModelInfo>, ModelSource), KiroError> {
        let refresh = &self.catalog_refresh;
        let key = &slot.key;
        let permit = refresh.slots.acquire().await.map_err(|_| stale())?;
        if !Arc::ptr_eq(runtime, &pool.get(&account.id).await.ok_or_else(stale)?) {
            return Err(stale());
        }
        let current = |actual: &Account| {
            actual.enabled
                && actual.tags == account.tags
                && refresh.revision() == key.revision
                && identity_key(actual) == key.identity
                && binding(actual) == key.binding
                && actual.plan_key() == key.plan
        };
        if !current(&*runtime.account.read().await) {
            return Err(stale());
        }
        let started_ms = scheduling_time_ms();
        if refresh.blocked(key, started_ms) {
            if self
                .config
                .current()
                .pool
                .untagged
                .as_ref()
                .is_some_and(|policy| !policy.executing())
            {
                let models = crosslane_kiro::static_models_for_account(account);
                if !models.is_empty() {
                    return Ok((models, ModelSource::Fallback));
                }
            }
            return Err(local_error("catalog refresh is in backoff"));
        }
        let client = {
            // Match the transaction lock order. A fetch may have started
            // while a changed provider/client was being published.
            let config = read_lock(&self.runtime_config);
            if !config.pool.schedules(&account.tags) || refresh.revision() != key.revision {
                return Err(stale());
            }
            self.kiro()
        };
        let mut result = client.discover_models_verified(account).await;
        let finished_ms = scheduling_time_ms();
        drop(permit);
        let sample = CatalogSample {
            started_ms,
            finished_ms,
            round: *lock(&slot.round),
            source: sample_source(&result),
            models: result.as_ref().map_or_else(
                |_| Vec::new(),
                |(items, _)| items.iter().map(|model| model.model_id.clone()).collect(),
            ),
        };
        let latest = pool.get(&account.id).await.ok_or_else(stale)?;
        if !Arc::ptr_eq(runtime, &latest) {
            return Err(stale());
        }
        let actual = runtime.account.read().await;
        let observing = {
            let config = read_lock(&self.runtime_config);
            let policy = config.pool.untagged.as_ref().ok_or_else(stale)?;
            if !current(&actual)
                || !policy.includes(&actual.tags)
                || !pool.record_catalog(&actual, sample)
            {
                // Usage discovery can bind a UID or rotate a bearer while
                // this call is in flight. A superseded response cannot
                // publish models, but an explicit same-owner Retry-After
                // must still constrain the next request.
                if let Some(error) = result.as_ref().err().filter(|error| {
                    error.cooldown_ms().is_some()
                        && refresh.revision() == key.revision
                        && actual.credentials.region == account.credentials.region
                        && crosslane_pool::RefreshedCredentials::same_owner(account, &actual)
                }) {
                    refresh.failed(&FetchKey::new(&actual, key.revision), finished_ms, error);
                }
                return Err(stale());
            }
            !policy.executing()
        };
        if let Err(error) = &result {
            refresh.failed(key, finished_ms, error);
            if observing {
                // Observe must keep the legacy subscription-safe behavior.
                // The shadow controller has already seen the real error.
                let models = crosslane_kiro::static_models_for_account(account);
                if !models.is_empty() {
                    result = Ok((models, ModelSource::Fallback));
                }
            }
        } else {
            refresh.succeeded(key, finished_ms);
        }
        let (models, source) = result?;
        let ids = models.iter().map(|model| model.model_id.clone());
        runtime.set_model_catalog(ids.clone(), source).await;
        if source == ModelSource::Upstream {
            self.record_maintenance_catalog(&actual.id, runtime, key, finished_ms);
            self.model_alerts
                .catalog("kiro", &actual.id, actual.display_name(), ids.collect());
        }
        Ok((models, source))
    }
}
