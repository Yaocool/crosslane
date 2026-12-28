use std::collections::VecDeque;

use crosslane_kiro::ModelSource;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crosslane_core::account::Account;
use tokio::sync::{Mutex, RwLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AccountHealth {
    Available = 0,
    Cooling = 1,
    Exhausted = 2,
    Banned = 3,
    Refreshing = 4,
}

// Overlay the singleflight marker on the prior health. Soft errors still
// see a ban or exhausted quota, and an explicit set_health supersedes the
// refresh in the same atomic write.
const REFRESH_IN_PROGRESS: u8 = 1 << 7;

impl AccountHealth {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Cooling,
            2 => Self::Exhausted,
            3 => Self::Banned,
            4 => Self::Refreshing,
            _ => Self::Available,
        }
    }
}

#[derive(Clone)]
pub struct AccountModels {
    pub ids: Vec<String>,
    pub source: ModelSource,
}

pub struct AccountState {
    pub account: RwLock<Account>,
    pub(crate) active: AtomicUsize,
    // Direct legacy leases do not have a scheduler reservation. Track the
    // subset that crossed the send boundary before activation or a retag.
    pub(crate) legacy_sent: AtomicUsize,
    health: AtomicU8,
    // Unix seconds. Nonzero only while an unrejected bearer can cover a
    // proactive renewal. The deadline also applies to already issued leases.
    renewing_until: AtomicU64,
    pub(crate) refresh_lock: Mutex<()>,
    pub(crate) last_used_ms: AtomicU64,
    pub(crate) consecutive_errors: AtomicU32,
    pub(crate) cooling_until: Mutex<Option<Instant>>,
    pub(crate) quota_errors: Mutex<VecDeque<Instant>>,
    pub(crate) quota_revision: AtomicU64,
    status_generation: AtomicU64,
    pub(crate) supported_models: RwLock<Option<AccountModels>>,
}

impl AccountState {
    pub fn new(account: Account, _max_concurrent: usize) -> Arc<Self> {
        Arc::new(Self {
            account: RwLock::new(account),
            active: AtomicUsize::new(0),
            legacy_sent: AtomicUsize::new(0),
            health: AtomicU8::new(AccountHealth::Available as u8),
            renewing_until: AtomicU64::new(0),
            refresh_lock: Mutex::new(()),
            last_used_ms: AtomicU64::new(0),
            consecutive_errors: AtomicU32::new(0),
            cooling_until: Mutex::new(None),
            quota_errors: Mutex::new(VecDeque::new()),
            quota_revision: AtomicU64::new(0),
            status_generation: AtomicU64::new(0),
            supported_models: RwLock::new(None),
        })
    }

    pub fn health(&self) -> AccountHealth {
        let value = self.health.load(Ordering::Acquire);
        if value == REFRESH_IN_PROGRESS {
            let until = self.renewing_until.load(Ordering::Acquire);
            if until != 0 && now_ms() / 1000 < until {
                return AccountHealth::Available;
            }
        }
        if value & REFRESH_IN_PROGRESS != 0 {
            AccountHealth::Refreshing
        } else {
            AccountHealth::from_u8(value)
        }
    }

    pub fn set_health(&self, health: AccountHealth) {
        self.health.store(health as u8, Ordering::Release);
    }

    pub(crate) fn begin_refresh(&self) {
        self.health.fetch_or(REFRESH_IN_PROGRESS, Ordering::AcqRel);
    }

    pub(crate) fn allow_renewal_until(&self, expires_at: i64) {
        self.renewing_until
            .store(expires_at.max(0) as u64, Ordering::Release);
    }

    pub(crate) fn serving_during_renewal(&self) -> bool {
        self.renewing_until.load(Ordering::Acquire) != 0
            && self.health() == AccountHealth::Available
    }

    /// Withdraw only the rejected bearer, without banning a newer grant.
    pub async fn reject_renewing_token(&self, rejected: &str) {
        let current = self.account.read().await;
        if current.credentials.access_token == rejected {
            self.allow_renewal_until(0);
        }
    }

    pub(crate) fn restore_health_after_refresh(&self, installed: bool) {
        let _ = self
            .health
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                if value & REFRESH_IN_PROGRESS == 0 {
                    return None;
                }
                let previous = value & !REFRESH_IN_PROGRESS;
                Some(if installed && previous == AccountHealth::Banned as u8 {
                    AccountHealth::Available as u8
                } else {
                    previous
                })
            });
        self.allow_renewal_until(0);
    }

    pub fn active(&self) -> usize {
        self.active.load(Ordering::Relaxed)
    }

    pub(crate) fn try_acquire_slot(&self, maximum: usize) -> bool {
        let maximum = if maximum == 0 { usize::MAX } else { maximum };
        self.active
            .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |current| {
                (current < maximum).then_some(current + 1)
            })
            .is_ok()
    }

    pub(crate) fn release_slot(&self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }

    pub fn last_used_ms(&self) -> u64 {
        self.last_used_ms.load(Ordering::Relaxed)
    }

    pub(crate) fn mark_used_now(&self) {
        self.last_used_ms.store(now_ms(), Ordering::Relaxed);
    }

    pub async fn reset_health(&self) {
        // Take the same lock order as quota feedback and publish the reset
        // only once all of its state can be changed without yielding.
        let mut errors = self.quota_errors.lock().await;
        let mut account = self.account.write().await;
        let mut until = self.cooling_until.lock().await;
        errors.clear();
        self.quota_revision.fetch_add(1, Ordering::Release);
        account.credit_exhausted = false;
        *until = None;
        self.consecutive_errors.store(0, Ordering::Relaxed);
        self.set_health(AccountHealth::Available);
    }

    /// Fence in-flight usage checks against newer rejections and explicit resets.
    pub fn quota_revision(&self) -> u64 {
        self.quota_revision.load(Ordering::Acquire)
    }

    /// Called under the account write lock. Subscription-only responses must
    /// fence older observations even when no numerical usage was returned.
    pub fn accept_status(&self, generation: u64) -> bool {
        self.status_generation
            .fetch_max(generation, Ordering::AcqRel)
            < generation
    }

    pub fn status_generation(&self) -> u64 {
        self.status_generation.load(Ordering::Acquire)
    }

    pub(crate) fn exhaust_quota(&self) {
        let _ = self
            .health
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                (old & !REFRESH_IN_PROGRESS != AccountHealth::Banned as u8)
                    .then_some((old & REFRESH_IN_PROGRESS) | AccountHealth::Exhausted as u8)
            });
    }

    /// A quota check may clear only exhaustion, including the disk-only
    /// flag at startup. It must not clear a ban, cooling or a token refresh.
    pub(crate) fn clear_exhaustion(&self) -> bool {
        self.health
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                (old == AccountHealth::Exhausted as u8 || old == AccountHealth::Available as u8)
                    .then_some(AccountHealth::Available as u8)
            })
            .is_ok()
    }

    pub async fn set_supported_models(&self, models: impl IntoIterator<Item = String>) {
        self.set_model_catalog(models, ModelSource::Upstream).await;
    }

    pub async fn set_model_catalog(
        &self,
        models: impl IntoIterator<Item = String>,
        source: ModelSource,
    ) {
        let mut ids: Vec<_> = models.into_iter().collect();
        ids.sort_unstable();
        ids.dedup();
        *self.supported_models.write().await = Some(AccountModels { ids, source });
    }

    pub async fn model_catalog(&self) -> Option<AccountModels> {
        self.supported_models.read().await.clone()
    }

    /// Resolve a client model against this account's latest discovery cache.
    /// `None` means either the cache is not populated or no compatible model exists.
    pub async fn resolve_model(&self, model: &str) -> Option<String> {
        let models = self.supported_models.read().await;
        crosslane_translate::model::resolve_dynamic_model(model, &models.as_ref()?.ids)
    }

    pub async fn has_model_cache(&self) -> bool {
        self.supported_models.read().await.is_some()
    }

    pub async fn supported_models(&self) -> Vec<String> {
        self.model_catalog()
            .await
            .map(|catalog| catalog.ids)
            .unwrap_or_default()
    }

    /// Whether a cooled account can be reconsidered by the provider router.
    pub async fn cooling_expired(&self) -> bool {
        if self.health() != AccountHealth::Cooling {
            return false;
        }
        self.cooling_until
            .lock()
            .await
            .is_some_and(|until| until <= Instant::now())
    }

    pub(crate) async fn cool_for(&self, duration: Duration) {
        let mut until = self.cooling_until.lock().await;
        let next = Instant::now() + duration;
        if self
            .health
            .fetch_update(
                Ordering::AcqRel,
                Ordering::Acquire,
                |health| match AccountHealth::from_u8(health & !REFRESH_IN_PROGRESS) {
                    AccountHealth::Exhausted | AccountHealth::Banned => None,
                    _ => Some((health & REFRESH_IN_PROGRESS) | AccountHealth::Cooling as u8),
                },
            )
            .is_ok()
        {
            *until = Some(until.map_or(next, |old| old.max(next)));
        }
    }

    pub(crate) async fn record_success(&self) {
        let mut until = self.cooling_until.lock().await;
        self.consecutive_errors.store(0, Ordering::Relaxed);
        // Never overwrite a concurrent ban or quota exhaustion, and do not
        // let a cleared deadline extend the next, unrelated cooldown.
        if self
            .health
            .compare_exchange(
                AccountHealth::Cooling as u8,
                AccountHealth::Available as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            *until = None;
        }
    }

    /// The scheduler never waits while holding its decision lock. A cooling
    /// transition in progress is treated as unavailable until the next pass.
    pub(crate) fn scheduling_health(&self, activate: bool) -> AccountHealth {
        if self.health() == AccountHealth::Cooling {
            if let Ok(mut until) = self.cooling_until.try_lock() {
                if until.is_some_and(|expiry| expiry <= Instant::now()) {
                    if !activate {
                        return AccountHealth::Available;
                    }
                    if self
                        .health
                        .compare_exchange(
                            AccountHealth::Cooling as u8,
                            AccountHealth::Available as u8,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        *until = None;
                    }
                }
            }
        }
        self.health()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}
