//! Single-instance Kiro scheduler. The decision lock serializes account slots,
//! target budgets, waiters and the final send. No async lock, disk operation
//! or network request is awaited while the decision lock is held.
mod admission;
mod clock;
mod inventory;
mod lease;
mod metrics;
mod policy;
mod reporting;
mod request;
mod storage;
#[cfg(test)]
mod tests;

pub use inventory::identity_key;
pub(crate) use inventory::same_identity;
pub(crate) use inventory::Registration;
pub(crate) use lease::{Binding, SentGrant};
pub use reporting::ScheduleHealth;
pub use request::{
    LeaseOutcome, RequestBudget, RoutePreview, RouteRequest, RouteScenario, WaitGuard,
};

use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use crosslane_core::account::Account;
use crosslane_core::config::{Config, PoolConfig, UntaggedConfig};
use indexmap::IndexMap;

use self::admission::Waiting;
use self::inventory::{Identity, Inventory};
use self::lease::Reservation;
use self::storage::{Durable, Store};
use crate::catalog::{CatalogSample, CatalogView};
use crate::{AccountPool, AccountState, PoolError};

pub use clock::scheduling_time_ms;
use clock::wall_time_ms;

fn next_id() -> u64 {
    static SEQUENCE: OnceLock<AtomicU64> = OnceLock::new();
    SEQUENCE
        .get_or_init(|| AtomicU64::new(rand::random::<u64>() >> 1))
        .fetch_add(1, Ordering::Relaxed)
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|err| err.into_inner())
}

#[derive(Clone, Copy)]
struct SharedLoad {
    claude: usize,
    other: usize,
    native_waiting: usize,
    waiting: usize,
}

impl Default for SharedLoad {
    fn default() -> Self {
        Self {
            claude: usize::MAX,
            other: usize::MAX,
            native_waiting: 0,
            waiting: 0,
        }
    }
}

struct Live {
    policy: Arc<Config>,
    persistent: Durable,
    // Observe uses a separate simulated rotation. Never create an obligation
    // in the serving pool from an administrator's preview.
    shadow: crate::rotation::Rotation,
    shadow_failover: crate::failover::Failover,
    inventory: IndexMap<String, Identity>,
    // A removed runtime can still have live legacy calls without scheduler
    // reservations. Never hold its credentials alive for accounting.
    detached: Vec<(String, std::sync::Weak<AccountState>)>,
    attempts: HashMap<u64, Reservation>,
    budgets: request::ActiveBudgets,
    pending_feedback: VecDeque<lease::Feedback>,
    queue: VecDeque<Waiting>,
    stream_waiting: HashMap<u64, Arc<policy::Request>>,
    // Keep the existing write-ahead intent while a dispatch yields its
    // account slot. These are not reservations and never consume capacity.
    stream_intents: HashMap<u64, String>,
    contender: Option<(String, u64)>,
    last_served: Option<String>,
    shared: SharedLoad,
    rejected: bool,
    policy_generation: u64,
    // Monotonic in-process write barrier. 'durable' is published only after
    // both journal and checkpoint have been committed.
    revision: u64,
    // A send-only checkpoint may reuse recent durable intents. Changes to
    // roster, permissions or any other scheduling state force an exact set.
    state_revision: u64,
    durable: u64,
    last_saved_ms: u64,
    last_fault_revision: u64,
    reverify: std::collections::HashSet<String>,
    // An incomplete first parallel sweep must not be mistaken for a sudden
    // growth in inventory. A failed attempt closes its part of this sweep,
    // but still cannot establish model availability.
    bootstrap_seen: Option<std::collections::HashSet<String>>,
    // Token fingerprints are process-local only, never in a checkpoint or report.
    rejected_credentials: HashMap<String, [u8; 32]>,
    storage_error: Option<String>,
    quarantined: bool,
    pending_clock_fault: Option<(u64, u64)>,
    metrics: metrics::Metrics,
}

impl Live {
    fn new(cfg: &Config, data: Durable, rev: u64) -> Self {
        Self::at(cfg, data, rev, scheduling_time_ms())
    }

    fn at(cfg: &Config, mut data: Durable, rev: u64, now: u64) -> Self {
        let resumed = data.saved_ms > 0;
        let rollback = now.saturating_add(1_000) < data.saved_ms;
        let mut reverify = std::collections::HashSet::new();
        if resumed {
            reverify.extend(data.profiles.keys().cloned());
            for identity in data.active_identity.keys() {
                data.rotation.checkpoint_intent(identity);
            }
            data.active_identity.clear();
            data.rotation.restart(now);
            data.failover.restart(now);
        }
        let last_fault_revision = data.failover.revision();
        let mut live = Self {
            policy: Arc::new(Config::default()),
            persistent: data,
            shadow: Default::default(),
            shadow_failover: Default::default(),
            inventory: IndexMap::new(),
            detached: Vec::new(),
            attempts: HashMap::new(),
            budgets: request::ActiveBudgets::default(),
            pending_feedback: VecDeque::new(),
            queue: VecDeque::new(),
            stream_waiting: HashMap::new(),
            stream_intents: HashMap::new(),
            contender: None,
            last_served: None,
            shared: SharedLoad::default(),
            rejected: false,
            policy_generation: 0,
            revision: rev,
            state_revision: rev,
            durable: rev,
            last_saved_ms: now,
            last_fault_revision,
            reverify,
            bootstrap_seen: Some(Default::default()),
            rejected_credentials: HashMap::new(),
            storage_error: rollback.then(|| "clock_rollback".to_string()),
            quarantined: rollback,
            pending_clock_fault: None,
            metrics: Default::default(),
        };
        live.apply(cfg, now);
        live
    }

    fn apply(&mut self, cfg: &Config, now: u64) {
        self.drain_feedback(None);
        let routing = Arc::new(cfg.clone().into_kiro_routing());
        let cfg = routing.as_ref();
        // Never serialize the application Config (it includes secrets).
        let previous = self.configured().cloned();
        let formerly_enforced = self.persistent.last_enforced.is_some();
        let next = cfg.pool.untagged.as_ref();
        let executing = next.is_some_and(UntaggedConfig::executing);
        if self.persistent.rotation.tighten_extensions(
            now,
            next,
            cfg.pool.max_concurrent_per_account,
        ) {
            self.changed();
        }
        if let Some(old) = &previous {
            // Do not join confirmations across a period of legacy routing.
            // Clear only the evidence, keeping the identity and its rest.
            if next.is_none_or(|new| old.scope != new.scope || old.tags != new.tags) {
                let leaving = self
                    .inventory
                    .values()
                    .filter(|r| old.includes(&r.info.tags) && !cfg.pool.schedules(&r.info.tags))
                    .map(|r| r.key.clone())
                    .collect::<Vec<_>>();
                for key in leaving {
                    self.revoke_catalog(&key, now);
                    self.changed();
                }
            }
        }
        if formerly_enforced && !executing {
            self.persistent.rotation.retire(now);
            if !self.persistent.rotation.has_obligations()
                && !self
                    .attempts
                    .values()
                    .any(|a| a.permit.is_some() || a.transfer)
            {
                self.persistent.last_enforced = None;
            }
            self.changed();
        }
        if executing {
            if !formerly_enforced {
                self.shadow = Default::default();
            }
            self.persistent.last_enforced = next.cloned();
            if previous.as_ref() != next || !formerly_enforced {
                self.changed();
            }
        }
        if previous.as_ref() != next && !executing {
            self.shadow_failover = Default::default();
        }
        if self.policy.proxy_service != cfg.proxy_service {
            for old in &self.policy.proxy_service {
                if !cfg.proxy_service.contains(old) {
                    self.persistent.rotation.forget_service(&old.id);
                    self.shadow.forget_service(&old.id);
                }
            }
        }
        self.policy = Arc::clone(&routing);
        self.policy_generation = self.policy_generation.wrapping_add(1);
        // Capacity gates new tickets. Waiting times can only shrink, even
        // during the gap between releasing a slot and retrying.
        if let Some(active) = self.active_policy() {
            let limit = std::time::Duration::from_millis(active.claude.queue.wait_ms);
            self.budgets.shorten(limit);
        }
        self.recheck_waiters(now);
        // A service denied by the old queue can reserve the next free
        // place, but has no actual waiter or ticket to grandfather.
        if previous.as_ref().map(|p| &p.claude.queue) != next.map(|p| &p.claude.queue) || !executing
        {
            self.contender = None;
        }
        let inactive = UntaggedConfig::default();
        self.persistent
            .failover
            .tick(next.unwrap_or(&inactive), now);
        self.check_fault_revision();
    }

    fn verified_catalog(
        &self,
        row: &Identity,
        cfg: &crosslane_core::config::CatalogConfig,
        now: u64,
    ) -> CatalogView {
        let mut view = self.persistent.catalog.view(&row.key, cfg, now);
        if row.duplicate {
            // Two local records may claim the same physical identity. Keep
            // its history, but neither record can prove a current group.
            view.status = crate::catalog::CatalogStatus::Ambiguous;
            view.group = None;
            view.verified_at_ms = None;
            view.valid_until_ms = None;
            view.confirmations = 0;
        } else if self.reverify.contains(&row.key) && view.verified_at_ms.is_some() {
            view.refresh_due = true;
            view.status = crate::catalog::CatalogStatus::Stale;
            view.group = None;
            view.verified_at_ms = None;
            view.valid_until_ms = None;
        }
        view
    }

    fn validate_transition(&self, cfg: &Config) -> Result<(), PoolError> {
        if cfg.pool.untagged.is_none()
            && self.persistent.last_enforced.is_some()
            && (self.persistent.rotation.has_obligations()
                || self
                    .attempts
                    .values()
                    .any(|a| a.permit.is_some() || a.transfer))
        {
            return Err(PoolError::Unavailable("rotation_in_progress: switch to observe and finish active shifts and rest before removing pool.untagged".into()));
        }
        if !self.enforcing()
            && !self.retiring()
            && cfg
                .pool
                .untagged
                .as_ref()
                .is_some_and(UntaggedConfig::executing)
        {
            self.check_activation(cfg)?;
        }
        Ok(())
    }

    fn configured(&self) -> Option<&UntaggedConfig> {
        self.policy.pool.untagged.as_ref()
    }
    // A scheduling scope selects a policy for an identity. Authorization
    // remains a separate, per-request check against the original tags.
    fn manages(&self, tags: &[String]) -> bool {
        self.configured()
            .or(self.persistent.last_enforced.as_ref())
            .map_or_else(|| tags.is_empty(), |cfg| cfg.includes(tags))
    }
    fn enforcing(&self) -> bool {
        self.configured().is_some_and(UntaggedConfig::executing)
    }
    fn retiring(&self) -> bool {
        !self.enforcing() && self.persistent.last_enforced.is_some()
    }
    fn guarding(&self) -> bool {
        self.enforcing() || self.retiring() || self.quarantined
    }
    fn active(&self) -> bool {
        self.configured().is_some() || self.retiring() || self.quarantined
    }
    fn changed(&mut self) {
        self.revision = self.revision.saturating_add(1);
        self.state_revision = self.revision;
    }

    fn checkpoint_intents(&mut self, now: u64, exact: bool) {
        // Cover short calls with the already durable send intent for the
        // same identity. Otherwise A -> B -> A removes A on B's write and
        // requires a fresh checkpoint on every request. No reservation,
        // permission or dispatch slot is carried over.
        let intents = &mut self.persistent.active_identity;
        if exact || self.state_revision > self.durable {
            intents.clear();
        } else {
            intents.retain(|_, last| *last != 0 && now.saturating_sub(*last) < 1_000);
        }
        for id in self
            .attempts
            .values()
            .filter(|a| a.group.is_some())
            .map(|a| &a.identity)
            .chain(
                self.pending_feedback
                    .iter()
                    .map(|f| &f.reservation.identity),
            )
            .chain(self.stream_intents.values())
        {
            intents.insert(id.clone(), now);
        }
    }
    fn check_fault_revision(&mut self) {
        let next = self.persistent.failover.revision();
        if self.last_fault_revision != next {
            self.last_fault_revision = next;
            self.changed();
        }
    }

    fn check_clock(&mut self, now: u64) -> u64 {
        if self.quarantined || wall_time_ms().abs_diff(now) <= 30_000 {
            return now;
        }
        // The OS can suspend the process between the two samples. Re-read
        // both clocks before fencing, and run admission at the new instant.
        let fresh = scheduling_time_ms();
        self.verify_clock(fresh, wall_time_ms());
        fresh
    }

    fn verify_clock(&mut self, now: u64, wall: u64) {
        if !self.quarantined && wall.abs_diff(now) > 30_000 {
            self.storage_error = Some("wall_clock_changed".to_string());
            self.quarantined = true;
            self.pending_clock_fault = Some((now, wall));
        }
    }
}

pub(crate) struct Scheduler {
    enabled: AtomicBool,
    live: Mutex<Live>,
    gateway: Mutex<metrics::GatewayTraffic>,
    dir: Option<PathBuf>,
    writer: Arc<tokio::sync::Mutex<Option<Store>>>,
}

impl Scheduler {
    pub(crate) fn in_memory(config: PoolConfig) -> Self {
        let full = Config {
            pool: config,
            ..Default::default()
        };
        Self::from_parts(&full, None, None, 0, Durable::default())
    }
    fn from_parts(
        cfg: &Config,
        dir: Option<PathBuf>,
        store: Option<Store>,
        revision: u64,
        data: Durable,
    ) -> Self {
        let live = if store.as_ref().is_some_and(|s| s.clock_fenced) {
            // Replay at the last known checkpoint, never at a suspect UTC
            // deadline that could make every resting worker look eligible.
            let trusted = data.saved_ms;
            let mut live = Live::at(cfg, data, revision, trusted);
            live.quarantined = true;
            live.storage_error = Some("wall_clock_changed".into());
            live
        } else {
            Live::new(cfg, data, revision)
        };
        Self {
            enabled: AtomicBool::new(live.active() || revision > 0 && live.revision > revision),
            live: Mutex::new(live),
            gateway: Mutex::default(),
            dir,
            writer: Arc::new(tokio::sync::Mutex::new(store)),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    fn apply(&self, config: &Config) {
        let mut live = lock(&self.live);
        let now = scheduling_time_ms();
        let previously_active = live.active();
        live.apply(config, now);
        if live.active() {
            let rows = live.inventory(now, false);
            live.refresh_transfers(now, &rows);
        }
        self.enabled.store(
            live.active()
                || (previously_active || live.durable > 0)
                    && self.dir.is_some()
                    && live.revision > live.durable,
            Ordering::Release,
        );
    }
    pub(crate) fn update_pool(&self, cfg: &PoolConfig) {
        let mut config = (*lock(&self.live).policy).clone();
        config.pool = cfg.clone();
        self.apply(&config);
    }
    /// Serialize legacy admission with scope and identity changes. The
    /// returned mode is also the response accounting mode for this lease.
    pub(crate) async fn reserve_legacy(
        &self,
        state: &Arc<AccountState>,
        route: &RouteRequest,
    ) -> Result<Option<(String, bool)>, PoolError> {
        let account = state.account.read().await;
        let live = lock(&self.live);
        let row = live
            .inventory
            .get(&account.id)
            .ok_or(PoolError::RouteChanged)?;
        if !Arc::ptr_eq(state, &row.state)
            || !live.legacy_allowed(&account)
            || !route.service.is_empty()
                && (live.guarding() || route.root.guarded())
                && (!policy::includes(&live.policy, route, &account.id, &account.tags)
                    || !route.root.member_allowed(&account.id, &row.key))
        {
            return Err(PoolError::RouteChanged);
        }
        Ok(live
            .reserve_legacy_slot(row)
            .then(|| (account.id.clone(), live.enforcing())))
    }

    pub(crate) async fn legacy_allowed(&self, state: &AccountState) -> bool {
        if !self.enabled() {
            return true;
        }
        let account = state.account.read().await;
        let live = lock(&self.live);
        live.legacy_allowed(&account)
    }
    pub(crate) async fn guards_feedback(&self, state: &AccountState) -> bool {
        !self.legacy_allowed(state).await
    }

    async fn preserve_clock_fault(&self) {
        let Some((expected, observed)) = lock(&self.live).pending_clock_fault else {
            return;
        };
        let mut writer = self.writer.lock().await;
        if let Some(store) = writer.as_mut() {
            if let Err(error) = store.fence_clock(expected, observed).await {
                tracing::error!(%error, "Failed to persist Kiro clock isolation");
                return;
            }
        }
        lock(&self.live).pending_clock_fault = None;
    }

    /// The write is owned by a separate task so client cancellation cannot
    /// publish an older checkpoint over a later one or skip the write barrier.
    async fn flush(self: &Arc<Self>, required: u64, periodic: bool) -> Result<(), PoolError> {
        self.persist(required, periodic, None, false).await
    }

    async fn persist(
        self: &Arc<Self>,
        required: u64,
        periodic: bool,
        proposal: Option<Arc<Config>>,
        immediate: bool,
    ) -> Result<(), PoolError> {
        if self.dir.is_none() {
            return Ok(());
        }
        {
            let live = lock(&self.live);
            if live.quarantined {
                return Err(storage_unavailable());
            }
            if required <= live.durable && !periodic {
                return Ok(());
            }
        }
        // Waiting for the writer is cancellable. A saturated disk must not
        // accumulate a detached task for every expired or disconnected client.
        // Once granted, keep the entire write and publication non-cancellable.
        let mut writer = if immediate {
            Arc::clone(&self.writer)
                .try_lock_owned()
                .map_err(|_| PoolError::QueueTimeout)?
        } else {
            Arc::clone(&self.writer).lock_owned().await
        };
        if !periodic {
            let live = lock(&self.live);
            if live.quarantined {
                return Err(storage_unavailable());
            }
            if required <= live.durable {
                return Ok(());
            }
        }
        let scheduler = Arc::clone(self);
        tokio::spawn(async move {
            let store = writer.as_ref().ok_or_else(storage_unavailable)?;
            if !store.exclusive() {
                // Legacy processes keep shared ownership until the upgrade.
                // Acquire the exclusive fence before the first checkpoint.
                let mut store = writer.take().expect("checked above");
                let (store, result) = tokio::task::spawn_blocking(move || {
                    let result = store.ensure_exclusive();
                    (store, result)
                })
                .await
                .map_err(|_| storage_unavailable())?;
                *writer = Some(store);
                if let Err(error) = result {
                    tracing::warn!(%error,"Kiro scheduler directory already in use");
                    return Err(storage_unavailable());
                }
            }
            let (revision, checkpoint, now) = {
                let mut live = lock(&scheduler.live);
                if live.quarantined {
                    return Err(storage_unavailable());
                }
                if required <= live.durable && !periodic {
                    return Ok(());
                }
                // Recheck under the serialized writer. Inventory and permits
                // may have changed since configuration validation started.
                if let Some(cfg) = proposal.as_deref() {
                    live.validate_transition(cfg)?;
                }
                if live.revision <= live.durable || proposal.is_some() {
                    live.changed();
                }
                let now = scheduling_time_ms();
                live.checkpoint_intents(now, periodic || proposal.is_some());
                let mut checkpoint = live.persistent.clone();
                checkpoint.saved_ms = now;
                if let Some(next) = proposal.as_deref() {
                    // Persist the target policy with existing duties before
                    // publication. Never assign speculative shifts. The first
                    // actual roster is fenced by the normal grant barrier.
                    let policy = next.pool.untagged.as_ref();
                    checkpoint.rotation.tighten_extensions(
                        now,
                        policy,
                        next.pool.max_concurrent_per_account,
                    );
                    if let Some(c) = policy.filter(|c| c.executing()) {
                        checkpoint.last_enforced = Some(c.clone());
                    }
                    checkpoint
                        .failover
                        .tick(policy.unwrap_or(&UntaggedConfig::default()), now);
                }
                for identity in checkpoint.active_identity.keys() {
                    checkpoint.rotation.checkpoint_intent(identity);
                }
                (live.revision, checkpoint, now)
            };
            let result = writer
                .as_ref()
                .expect("scheduler storage")
                .save(revision, checkpoint)
                .await;
            let mut live = lock(&scheduler.live);
            match result {
                Ok(()) => {
                    live.durable = revision;
                    live.last_saved_ms = now;
                    scheduler.enabled.store(
                        live.active() || live.revision > live.durable,
                        Ordering::Release,
                    );
                    if !live.quarantined {
                        live.storage_error = None;
                    }
                    Ok(())
                }
                Err(error) => {
                    tracing::warn!(%error,"Kiro schedule checkpoint failed");
                    if !live.quarantined && (live.active() || live.durable > 0) {
                        live.storage_error = Some("checkpoint_failed".into());
                    }
                    Err(storage_unavailable())
                }
            }
        })
        .await
        .map_err(|_| storage_unavailable())?
    }
}

fn storage_unavailable() -> PoolError {
    PoolError::Unavailable("schedule_state_unavailable".into())
}

impl AccountPool {
    pub fn new_persistent(
        accounts: Vec<Account>,
        config: &Config,
        data_dir: &Path,
    ) -> io::Result<Self> {
        let (store, initial) = Store::open(data_dir, config.pool.untagged.is_none())?;
        let (seq, state, invalid) = match initial {
            Ok((seq, state)) => (seq, state, false),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                tracing::error!(%error, "Kiro scheduler isolated because its durable state is inconsistent");
                (0, Durable::default(), true)
            }
            Err(error) => return Err(error),
        };
        if config.pool.untagged.is_none()
            && state.last_enforced.is_some()
            && (state.rotation.has_obligations() || !state.active_identity.is_empty())
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "pool.untagged still has active shifts or rest. Restore its configuration in observe mode until handoff completes"));
        }
        let scheduler =
            Scheduler::from_parts(config, Some(data_dir.to_owned()), Some(store), seq, state);
        if invalid {
            let mut live = lock(&scheduler.live);
            live.quarantined = true;
            live.storage_error = Some("invalid_checkpoint".into());
            scheduler.enabled.store(true, Ordering::Release);
        }
        Ok(Self::with_scheduler(
            accounts,
            config.pool.clone(),
            scheduler,
        ))
    }

    /// Reject an impossible transition before changing any listeners.
    pub fn validate_policy(&self, cfg: &Config) -> Result<(), PoolError> {
        lock(&self.scheduler.live).validate_transition(cfg)
    }

    /// Check the exclusive owner and checkpoint writer before publication.
    /// This does not install the candidate policy or create any new shifts.
    pub async fn prepare_policy(&self, cfg: &Config) -> Result<(), PoolError> {
        if !self.scheduler.enabled() && cfg.pool.untagged.is_none() {
            return Ok(());
        }
        let required = {
            let live = lock(&self.scheduler.live);
            live.validate_transition(cfg)?;
            live.revision
        };
        // The checkpoint must see the same conditional rules as Live::apply.
        // Ticking a raw file view here revokes active built-in grants.
        let routing = Arc::new(cfg.clone().into_kiro_routing());
        self.scheduler
            .persist(required, true, Some(routing), false)
            .await
    }

    pub fn apply_policy(&self, cfg: &Config) {
        self.scheduler.apply(cfg);
        self.install_config(cfg.pool.clone());
    }

    /// Called exactly once at the HTTP proxy boundary. Subrequests and retries
    /// share the returned root. Non-Kiro arrivals never lock the roster.
    pub fn begin_proxy_request(&self) -> Option<RequestBudget> {
        if !self.scheduler.enabled() {
            return None;
        }
        let budget = RequestBudget::new();
        lock(&self.scheduler.gateway).record(budget.arrived_ms);
        Some(budget)
    }

    pub fn set_shared_load(
        &self,
        claude: usize,
        other: usize,
        native_waiting: usize,
        waiting: usize,
    ) {
        let mut live = lock(&self.scheduler.live);
        live.shared = SharedLoad {
            claude,
            other,
            native_waiting,
            waiting,
        };
    }

    /// Bind a verified quota identity even when the account store rejects a
    /// duplicate upstream ID. The conflicting row must not get a second cap.
    pub fn reconcile_identity(&self, account: &Account, upstream_id: &str) {
        let Some(verified) = inventory::user_id(upstream_id) else {
            return;
        };
        let mut live = lock(&self.scheduler.live);
        let Some(row) = live.inventory.get(&account.id) else {
            return;
        };
        if !row.current_grant(account) {
            return;
        }
        let old = identity_key(account);
        if row.key == verified
            && row.matches(account)
            && !live.persistent.identity_conflict.contains(&old)
        {
            // Most quota polls simply confirm the same binding. Do not
            // rebuild, hash and compare the entire inventory for each one.
            return;
        }
        let now = scheduling_time_ms();
        let mut changed = false;
        if verified == old || live.persistent.aliases.get(&old) == Some(&verified) {
            changed |= live.persistent.identity_conflict.remove(&old);
        } else if account
            .upstream_user_id
            .as_ref()
            .is_some_and(|uid| !uid.trim().is_empty())
            || live
                .persistent
                .aliases
                .get(&old)
                .is_some_and(|key| *key != verified)
        {
            changed |= live.persistent.identity_conflict.insert(old.clone());
        } else {
            live.persistent
                .aliases
                .insert(old.clone(), verified.clone());
            live.migrate_identity(now, &old, &verified);
            changed = true;
        }
        if changed {
            live.changed();
            let rows = live
                .inventory
                .iter()
                .map(|(id, r)| (id.clone(), (r.info.clone(), Arc::clone(&r.state))))
                .collect();
            live.register_members(rows);
        }
        live.refresh_registration();
        drop(live);
        self.notify.notify_waiters();
    }

    pub fn record_catalog(&self, account: &Account, sample: CatalogSample) -> bool {
        let mut live = lock(&self.scheduler.live);
        let policy = Arc::clone(&live.policy);
        let Some(cfg) = policy.pool.untagged.as_ref() else {
            return false;
        };
        if !cfg.includes(&account.tags) {
            return false;
        }
        if live
            .inventory
            .get(&account.id)
            .is_some_and(|r| !r.matches(account))
        {
            live.refresh_registration();
        }
        let Some(row) = live.inventory.get(&account.id) else {
            return false;
        };
        if !row.matches(account) || !row.current_grant(account) {
            return false;
        }
        let key = row.key.clone();
        let verified = sample.source == crate::catalog::CatalogSource::Upstream;
        let changed = live.persistent.catalog.record(&key, &cfg.catalog, sample);
        if let Some(seen) = live.bootstrap_seen.as_mut().filter(|_| changed) {
            seen.insert(key.clone());
        }
        if changed && verified {
            live.reverify.remove(&key);
        }
        if changed {
            live.changed();
            self.notify.notify_waiters();
        }
        changed
    }

    pub fn catalog_view(&self, account: &Account) -> CatalogView {
        let live = lock(&self.scheduler.live);
        let Some(cfg) = live.configured() else {
            return CatalogView::default();
        };
        let Some(row) = live
            .inventory
            .get(&account.id)
            .filter(|r| r.matches(account))
        else {
            return CatalogView::default();
        };
        live.verified_catalog(row, &cfg.catalog, scheduling_time_ms())
    }

    pub fn catalog_proof(
        &self,
        identities: &[String],
        rule: &crosslane_core::config::FailoverConfig,
    ) -> crate::catalog::Proof {
        let live = lock(&self.scheduler.live);
        let Some(cfg) = live.configured() else {
            return Default::default();
        };
        let physical = identities
            .iter()
            .map(|id| live.persistent.aliases.get(id).unwrap_or(id).clone())
            .collect::<Vec<_>>();
        if physical.iter().any(|key| live.reverify.contains(key))
            || live
                .inventory
                .values()
                .any(|row| row.duplicate && physical.contains(&row.key))
        {
            return Default::default();
        }
        live.persistent
            .catalog
            .proof(&physical, &cfg.catalog, rule, scheduling_time_ms())
    }

    /// Earliest completed first round for a known missing model. One
    /// service scan can refresh all of its keys without granting a transfer.
    pub fn pending_model_recheck(&self, rule: &str, service: &str) -> Option<u64> {
        let live = lock(&self.scheduler.live);
        let service = live
            .policy
            .proxy_service
            .iter()
            .find(|s| s.enabled && s.id == service)?;
        let current = if live.configured()?.executing() {
            &live.persistent.failover
        } else {
            &live.shadow_failover
        };
        service
            .api_key_ids
            .iter()
            .filter_map(|key| current.pending_model_recheck(rule, &service.id, key))
            .min()
    }

    pub fn catalog_urgent_ids(&self) -> std::collections::HashSet<String> {
        self.refresh_candidates(false)
    }

    /// Actual incoming shift holders only. A queue waiter may be authorized
    /// for the whole pool and must not trigger a pool-wide credential sweep.
    pub fn prebooked_ids(&self) -> std::collections::HashSet<String> {
        self.refresh_candidates(true)
    }

    fn refresh_candidates(&self, prebooked_only: bool) -> std::collections::HashSet<String> {
        let live = lock(&self.scheduler.live);
        let mut urgent = std::collections::HashSet::new();
        if prebooked_only && (!live.enforcing() || live.quarantined) {
            return urgent;
        }
        for (id, row) in &live.inventory {
            if prebooked_only
                && (!row.info.enabled || !live.manages(&row.info.tags) || row.duplicate)
            {
                continue;
            }
            if live.rotation().prebooked(&row.key)
                || (!prebooked_only
                    && (live.reverify.contains(&row.key)
                        || live.queue.iter().any(|w| {
                            w.request.ids.contains_key(id) && !w.request.route.root.expired()
                        })))
            {
                urgent.insert(id.clone());
            }
        }
        urgent
    }

    /// Sleep until the earliest pending deadline, accounting for the time
    /// spent flushing the previous checkpoint. The one-second heartbeat
    /// still checks for config changes, idle seats and blocked targets.
    pub fn next_schedule_delay(&self) -> std::time::Duration {
        let heartbeat = std::time::Duration::from_secs(1);
        if !self.scheduler.enabled() {
            return heartbeat;
        }
        let live = lock(&self.scheduler.live);
        if live.quarantined || !live.active() {
            return heartbeat;
        }
        let sample = live
            .configured()
            .and_then(|cfg| live.persistent.failover.next_sample_ms(cfg));
        let due = live
            .rotation()
            .next_wake_ms()
            .into_iter()
            .chain(sample)
            .min();
        due.map_or(heartbeat, |at| {
            std::time::Duration::from_millis(at.saturating_sub(scheduling_time_ms()).clamp(1, 1000))
        })
    }

    /// Independent of user requests: advances shifts, drains, quality windows,
    /// authority deadlines and idle catalog evidence.
    pub async fn reconcile_schedule(&self) {
        self.reconcile_and_save(false).await;
    }

    /// Persist releases as well as active identities at graceful shutdown.
    pub async fn checkpoint_schedule(&self) {
        self.reconcile_and_save(true).await;
    }

    async fn reconcile_and_save(&self, force: bool) {
        if !self.scheduler.enabled() {
            return;
        }
        let quarantined = {
            let mut live = lock(&self.scheduler.live);
            live.check_clock(scheduling_time_ms());
            live.quarantined
        };
        if quarantined {
            self.scheduler.preserve_clock_fault().await;
            return;
        }
        let (required, periodic) = {
            let mut live = lock(&self.scheduler.live);
            if live.quarantined {
                return;
            }
            let now = scheduling_time_ms();
            live.refresh_registration();
            let inventory = live.refresh(now, None);
            live.refresh_transfers(now, &inventory);
            live.check_fault_revision();
            (
                live.revision,
                force || now.saturating_sub(live.last_saved_ms) >= 10_000,
            )
        };
        let _result = self.scheduler.flush(required, periodic).await;
        if self.scheduler.dir.is_none() {
            let live = lock(&self.scheduler.live);
            self.scheduler
                .enabled
                .store(live.active(), Ordering::Release);
        }
        self.notify.notify_waiters();
    }
}
