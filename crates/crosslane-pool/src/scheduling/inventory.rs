use super::*;
use crate::catalog::{CatalogStatus, CatalogView};
use crate::rotation::{Member, Pressure};
use crate::{account_credit_state, AccountCreditState, AccountHealth};
use crosslane_core::config::AccountGroup;
use sha2::{Digest, Sha256};
use std::collections::HashSet;

fn digest(prefix: &str, value: &str) -> String {
    format!(
        "{:x}",
        Sha256::digest(format!("{prefix}\0{value}").as_bytes())
    )
}

pub(super) fn token_fingerprint(account: &Account) -> [u8; 32] {
    Sha256::digest(account.credentials.access_token.as_bytes()).into()
}

pub(super) fn profile_fingerprint(account: &Account) -> String {
    digest(
        "profile",
        &format!(
            "{}\0{}\0{:?}",
            account.credentials.region,
            account.profile_arn.as_deref().unwrap_or(""),
            account.credentials.auth_method
        ),
    )
}

fn email(account: &Account) -> Option<String> {
    let address = account.email.trim().to_ascii_lowercase();
    (!address.is_empty()).then(|| digest("email", &address))
}

pub(super) fn user_id(id: &str) -> Option<String> {
    let id = id.trim();
    (!id.is_empty()).then(|| digest("user", id))
}

fn user(account: &Account) -> Option<String> {
    account
        .upstream_user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| digest("user", s))
}

/// Prefer the immutable upstream identity. Never deduplicate display labels,
/// access tokens (rotated), or the device ID shared by some imports.
pub fn identity_key(account: &Account) -> String {
    user(account)
        .or_else(|| email(account))
        .unwrap_or_else(|| digest("id", &account.id))
}

pub(crate) fn same_identity(old: &Account, new: &Account) -> bool {
    match (user(old), user(new)) {
        (Some(a), Some(b)) => a == b,
        _ => {
            email(old).is_some_and(|a| Some(a) == email(new))
                || (email(old).is_none()
                    && email(new).is_none()
                    && old.id == new.id
                    && old.machine_id == new.machine_id
                    && old.profile_arn == new.profile_arn)
        }
    }
}

#[derive(Clone)]
pub(crate) struct Registration {
    pub(super) key: String,
    email: Option<String>,
    fallback: bool,
    pub(super) profile: String,
    pub(super) tags: Vec<String>,
    pub(super) region: String,
    pub(super) enabled: bool,
}
impl Registration {
    /// The OAuth refresher publishes its result in the existing AccountState
    /// before persisting it. A *different* grant supplied by an import is not
    /// proof that the owner of an email-only row is unchanged.
    pub(crate) fn can_reuse(old: &Account, new: &Account) -> bool {
        crate::RefreshedCredentials::same_owner(old, new)
            && match (user(old), user(new)) {
                (Some(_), Some(_)) => true,
                (Some(_), None) => false,
                (None, _) => {
                    old.credentials.access_token == new.credentials.access_token
                        && old.credentials.refresh_token == new.credentials.refresh_token
                        && old.credentials.client_id == new.credentials.client_id
                        && old.credentials.client_secret == new.credentials.client_secret
                }
            }
    }

    pub(crate) fn new(account: &Account) -> Self {
        let mut tags = account.tags.clone();
        tags.sort_unstable();
        tags.dedup();
        let email = email(account);
        let uid = user(account);
        Self {
            fallback: uid.is_none(),
            key: uid
                .or_else(|| email.clone())
                .unwrap_or_else(|| digest("id", &account.id)),
            email,
            profile: profile_fingerprint(account),
            tags,
            region: account.credentials.region.clone(),
            enabled: account.enabled,
        }
    }
}

#[derive(Clone)]
pub(super) struct Identity {
    pub state: Arc<AccountState>,
    pub info: Registration,
    pub key: String,
    pub duplicate: bool,
}

impl Identity {
    pub fn matches(&self, account: &Account) -> bool {
        let info = Registration::new(account);
        info.key == self.info.key
            && info.profile == self.info.profile
            && info.tags == self.info.tags
            && info.enabled == self.info.enabled
    }

    /// Never await an account lock under the scheduler lock. If a writer is
    /// pending, the in-flight management result cannot prove its owner.
    pub fn current_grant(&self, account: &Account) -> bool {
        self.state.account.try_read().is_ok_and(|current| {
            current.created_at == account.created_at
                && current.machine_id == account.machine_id
                && current.credentials.access_token == account.credentials.access_token
                && current.credentials.refresh_token == account.credentials.refresh_token
                && current.credentials.client_id == account.credentials.client_id
                && current.credentials.client_secret == account.credentials.client_secret
                && current.upstream_user_id == account.upstream_user_id
                && current.email == account.email
                && current.profile_arn == account.profile_arn
                && current.credentials.region == account.credentials.region
                && current.credentials.auth_method == account.credentials.auth_method
        })
    }
}

impl Scheduler {
    pub(crate) fn register(
        &self,
        registrations: IndexMap<String, (Registration, Arc<AccountState>)>,
    ) {
        let mut live = lock(&self.live);
        live.register_members(registrations);
    }
}

impl Live {
    pub(super) fn revoke_catalog(&mut self, key: &str, now: u64) {
        self.persistent.catalog.invalidate(key, now);
        self.reverify.insert(key.into());
        if let Some(seen) = &mut self.bootstrap_seen {
            seen.remove(key);
        }
    }

    pub(super) fn migrate_identity(&mut self, now: u64, from: &str, to: &str) {
        self.persistent.catalog.migrate(from, to);
        self.persistent.rotation.merge_identity(now, from, to);
        self.shadow.merge_identity(now, from, to);
        if let Some(seen) = self.bootstrap_seen.as_mut() {
            if seen.remove(from) {
                seen.insert(to.into());
            }
        }
        if let Some(profile) = self.persistent.profiles.remove(from) {
            if self.persistent.profiles.contains_key(to) {
                // The destination has an independent history, possibly
                // from a deleted row. Even an unscanned source (no catalog
                // entry yet) must not inherit the destination's old grant.
                self.revoke_catalog(to, now);
            } else {
                self.persistent.profiles.insert(to.into(), profile);
            }
        }
        for ledger in [
            &mut self.persistent.cooldown,
            &mut self.persistent.active_identity,
        ] {
            if let Some(old) = ledger.remove(from) {
                ledger
                    .entry(to.into())
                    .and_modify(|v| *v = (*v).max(old))
                    .or_insert(old);
            }
        }
        if self.reverify.remove(from) {
            self.reverify.insert(to.into());
        }
        if let Some(token) = self.rejected_credentials.remove(from) {
            self.rejected_credentials.insert(to.into(), token);
        }
        for a in self
            .attempts
            .values_mut()
            .chain(self.pending_feedback.iter_mut().map(|f| &mut f.reservation))
            .filter(|a| a.identity == from)
        {
            a.identity = to.into();
        }
        for (key, _) in &mut self.detached {
            if key == from {
                *key = to.into();
            }
        }
        for key in self.stream_intents.values_mut() {
            if key == from {
                *key = to.into();
            }
        }
    }

    // Persistent token refresh and upstream status may fill a previously
    // unknown profile or user ID without replacing the AccountState Arc.
    pub(super) fn refresh_registration(&mut self) {
        let mut changed = false;
        let mut rows = IndexMap::with_capacity(self.inventory.len());
        for (id, row) in &self.inventory {
            let info = row
                .state
                .account
                .try_read()
                .ok()
                .map_or_else(|| row.info.clone(), |a| Registration::new(&a));
            changed |= info.key != row.info.key
                || info.profile != row.info.profile
                || info.email != row.info.email
                || info.tags != row.info.tags
                || info.enabled != row.info.enabled;
            rows.insert(id.clone(), (info, Arc::clone(&row.state)));
        }
        if changed {
            self.register_members(rows);
        }
    }

    fn bind_alias(&mut self, now: u64, alias: &str, uid: &str) -> bool {
        if self.persistent.ambiguous_aliases.contains(alias) {
            return false;
        }
        match self.persistent.aliases.get(alias) {
            None => {
                self.persistent.aliases.insert(alias.into(), uid.into());
                self.migrate_identity(now, alias, uid);
            }
            Some(key) if key != uid => {
                // Distinct verified users must not be merged. If this email
                // or local ID reappears unbound, it cannot identify either.
                self.persistent.ambiguous_aliases.insert(alias.into());
                self.persistent.aliases.remove(alias);
            }
            _ => return false,
        }
        true
    }

    pub(super) fn register_members(
        &mut self,
        registrations: IndexMap<String, (Registration, Arc<AccountState>)>,
    ) {
        let live = self;
        let now = scheduling_time_ms();
        let mut rows = IndexMap::new();
        let mut seen = HashSet::new();
        let mut duplicates = HashSet::new();
        let mut updated = false;
        live.prune_detached();
        for (id, row) in &live.inventory {
            if row.state.active() != 0
                && registrations
                    .get(id)
                    .is_none_or(|(_, state)| !Arc::ptr_eq(&row.state, state))
            {
                live.detached
                    .push((row.key.clone(), Arc::downgrade(&row.state)));
            }
        }
        // Build the alias table before resolving any fallback. Input order
        // must not decide whether the same upstream user gets two quotas.
        for (id, (info, _)) in &registrations {
            if info.fallback {
                continue;
            }
            if let Some(address) = &info.email {
                updated |= live.bind_alias(now, address, &info.key);
            }
            updated |= live.bind_alias(now, &digest("id", id), &info.key);
        }
        for (id, (info, state)) in registrations {
            let mut key = info.key.clone();
            if info.fallback {
                if live.persistent.ambiguous_aliases.contains(&key) {
                    duplicates.insert(key.clone());
                } else if let Some(known) = live.persistent.aliases.get(&key) {
                    key = known.clone();
                }
            }
            if !seen.insert(key.clone()) {
                duplicates.insert(key.clone());
            }
            rows.insert(
                id,
                Identity {
                    key,
                    info,
                    state,
                    duplicate: false,
                },
            );
        }
        let check_handoffs = live
            .configured()
            .is_some_and(|c| c.rotation.extension_minutes() > 0);
        for (id, row) in &mut rows {
            row.duplicate = duplicates.contains(&row.key)
                || live.persistent.identity_conflict.contains(&row.key)
                || live.persistent.identity_conflict.contains(&row.info.key);
            // A duplicate has no authoritative profile. Once it is unique,
            // no sample from either side of the conflict may grant access.
            let old = live.inventory.get(id);
            // Demand remembers the IDs admitted at request arrival. A new
            // member could otherwise be pinned out of handoff for the entire
            // hint window. Forget only the affected service's placement hint.
            // Existing requests keep their original authorization snapshot.
            let new_member = check_handoffs
                && row.info.enabled
                && live.manages(&row.info.tags)
                && old.is_none_or(|prior| {
                    (!prior.info.fallback && prior.key != row.key) || !prior.info.enabled
                });
            if new_member || old.is_some_and(|prior| prior.info.tags != row.info.tags) {
                for service in &live.policy.proxy_service {
                    let included = service.includes_provider_account("kiro", id, &row.info.tags);
                    if (new_member && included)
                        || old.is_some_and(|prior| {
                            service.includes_provider_account("kiro", id, &prior.info.tags)
                                != included
                        })
                    {
                        live.persistent.rotation.forget_service(&service.id);
                        live.shadow.forget_service(&service.id);
                    }
                }
            }
            let left_scope = live.configured().is_some()
                && old.is_some_and(|r| live.manages(&r.info.tags))
                && !live.manages(&row.info.tags);
            let previous = live.persistent.profiles.get(&row.key);
            let known = previous.is_some();
            let profile_changed = previous != Some(&row.info.profile);
            let untrusted = old.is_none_or(|prior| {
                !Arc::ptr_eq(&prior.state, &row.state)
                    || prior.duplicate
                    || (!prior.info.fallback && row.info.fallback)
                    || (prior.key != row.key
                        && (!prior.info.fallback || prior.info.key != prior.key))
            });
            if !row.duplicate && known && (profile_changed || untrusted || left_scope) {
                live.revoke_catalog(&row.key, now);
                updated = true;
            }
            if profile_changed && (!known || !row.duplicate) {
                live.persistent
                    .profiles
                    .insert(row.key.clone(), row.info.profile.clone());
                updated = true;
            }
        }
        if updated
            || live.inventory.len() != rows.len()
            || rows.iter().any(|(id, row)| {
                live.inventory.get(id).is_none_or(|old| {
                    old.key != row.key
                        || old.info.tags != row.info.tags
                        || old.info.enabled != row.info.enabled
                        || !Arc::ptr_eq(&old.state, &row.state)
                })
            })
        {
            live.changed();
        }
        live.inventory = rows;
        live.recheck_waiters(now);
        if live.active() {
            let rows = live.inventory(now, false);
            live.refresh_transfers(now, &rows);
        }
    }
}

pub(super) struct Row {
    pub id: String,
    pub key: String,
    pub tags: Vec<String>,
    pub managed: bool,
    pub enabled: bool,
    pub state: Arc<AccountState>,
    pub active: usize,
    pub sent: usize,
    pub catalog: CatalogView,
    pub credit: f64,
    pub health: AccountHealth,
    pub credit_blocked: bool,
    pub reason: &'static str,
    pub legacy_models: Option<Vec<String>>,
    pub released: bool,
}

impl Row {
    pub fn ready(&self) -> bool {
        self.reason == "available"
    }
    pub fn group(&self) -> Option<AccountGroup> {
        if !self.managed || self.released {
            None
        } else {
            self.catalog.group
        }
    }
}

pub(super) type Inventory = Vec<Row>;

#[derive(Default)]
struct Activity {
    active: usize,
    reserved: usize,
    sent: usize,
}

impl Activity {
    fn add_runtime(&mut self, state: &AccountState) {
        self.active += state.active();
        self.sent += state.legacy_sent.load(Ordering::Acquire);
    }
}

impl Live {
    fn prune_detached(&mut self) {
        self.detached
            .retain(|(_, state)| state.upgrade().is_some_and(|s| s.active() != 0));
    }

    pub(super) fn detached_active(&self, key: &str) -> usize {
        self.detached
            .iter()
            .filter(|(id, _)| id == key)
            .filter_map(|(_, state)| state.upgrade())
            .map(|s| s.active())
            .sum()
    }

    pub(super) fn reserve_legacy_slot(&self, row: &Identity) -> bool {
        let limit = self.policy.pool.max_concurrent_per_account;
        if limit == 0 {
            return row.state.try_acquire_slot(0);
        }
        let remaining = limit.saturating_sub(self.detached_active(&row.key));
        remaining != 0 && row.state.try_acquire_slot(remaining)
    }

    // Count each runtime exactly once, even when its local ID has changed.
    // Legacy calls hold a slot but have no entry in the reservation ledger.
    fn activity(&self) -> HashMap<&str, Activity> {
        let mut usage = HashMap::<&str, Activity>::new();
        for row in self.inventory.values() {
            usage.entry(&row.key).or_default().add_runtime(&row.state);
        }
        for (key, weak) in &self.detached {
            if let Some(state) = weak.upgrade() {
                usage.entry(key).or_default().add_runtime(&state);
            }
        }
        for a in self.attempts.values() {
            let entry = usage.entry(&a.identity).or_default();
            entry.reserved += 1;
            entry.sent += usize::from(a.sent_ms.is_some());
        }
        for entry in usage.values_mut() {
            entry.active = entry.active.max(entry.reserved);
            entry.sent = entry.sent.min(entry.active);
        }
        usage
    }

    pub(super) fn legacy_allowed(&self, account: &Account) -> bool {
        if !self.active() {
            return true;
        }
        let Some(row) = self.inventory.get(&account.id) else {
            return false;
        };
        if self.quarantined {
            return self.storage_error.as_deref() != Some("invalid_checkpoint")
                && !self.manages(&row.info.tags)
                && !row.duplicate
                && !self.persistent.rotation.blocked(&row.key);
        }
        (!self.enforcing() || !self.manages(&row.info.tags))
            && !self.persistent.rotation.blocked(&row.key)
            && (!row.duplicate || (!self.enforcing() && !self.retiring()))
    }

    /// Snapshot any unexpired cooldown without changing the state on query.
    pub(super) fn inventory(&self, now: u64, activate: bool) -> Inventory {
        self.inventory_for(now, activate, None, &self.activity())
    }

    fn inventory_for(
        &self,
        now: u64,
        activate: bool,
        pinned: Option<(&Arc<AccountState>, &Account)>,
        usage: &HashMap<&str, Activity>,
    ) -> Inventory {
        let cfg = self.configured().or(self.persistent.last_enforced.as_ref());
        self.inventory
            .iter()
            .map(|(id, row)| {
                let mut credit = 0.0;
                let Activity { active, sent, .. } = usage[row.key.as_str()];
                let released = self.retiring() && !self.persistent.rotation.blocked(&row.key);
                let catalog = cfg
                    .map(|c| self.verified_catalog(row, &c.catalog, now))
                    .unwrap_or_default();
                let health = row.state.scheduling_health(activate);
                // Tokio gives pending writers priority. Reacquiring a read
                // guard already held by this dispatch can spuriously fail
                // when the previous call is settling credits on the same
                // identity. Only reuse the exact runtime state, never an ID.
                let guard;
                let account = match pinned {
                    Some((owner, account)) if Arc::ptr_eq(owner, &row.state) => Some(account),
                    _ => {
                        guard = row.state.account.try_read().ok();
                        guard.as_deref()
                    }
                };
                let managed = self.manages(&row.info.tags);
                let credit_state = account.map(|a| account_credit_state(a, &self.policy.pool));
                let reason = if !row.info.enabled {
                    "disabled"
                } else if row.duplicate {
                    "duplicate_identity"
                } else if self
                    .pending_feedback
                    .iter()
                    .any(|f| f.reservation.identity == row.key)
                {
                    // A writer may have released its lock since the feedback
                    // pass. Never grant in the gap before ownership is checked.
                    "updating"
                } else if self.quarantined
                    && (self.storage_error.as_deref() == Some("invalid_checkpoint")
                        || managed
                        || self.persistent.rotation.blocked(&row.key))
                {
                    "schedule_state_unavailable"
                } else if self
                    .persistent
                    .region_backoff
                    .get(&row.info.region)
                    .is_some_and(|until| now < *until)
                {
                    "region_unavailable"
                } else if self
                    .persistent
                    .cooldown
                    .get(&row.key)
                    .is_some_and(|until| now < *until)
                {
                    "cooling"
                } else if health != AccountHealth::Available {
                    match health {
                        AccountHealth::Exhausted => "exhausted",
                        AccountHealth::Banned => "banned",
                        AccountHealth::Refreshing => "refreshing",
                        _ => "cooling",
                    }
                } else if let Some(account) = account {
                    if !account.enabled {
                        "disabled"
                    } else if self
                        .rejected_credentials
                        .get(&row.key)
                        .is_some_and(|bad| *bad == token_fingerprint(account))
                    {
                        "credentials_rejected"
                    } else {
                        if let Some(u) = &account.usage {
                            if u.limit > 0.0 {
                                credit = (u.current / u.limit).clamp(0., 1.);
                            }
                        }
                        match credit_state.expect("locked account has a credit observation") {
                            AccountCreditState::Available => "available",
                            AccountCreditState::Protected => "low_credit",
                            AccountCreditState::Exhausted => "exhausted",
                        }
                    }
                } else {
                    "updating"
                };
                let legacy_models = (released || !managed)
                    .then(|| {
                        row.state
                            .supported_models
                            .try_read()
                            .ok()
                            .and_then(|cache| cache.as_ref().map(|m| m.ids.clone()))
                    })
                    .flatten();
                Row {
                    id: id.clone(),
                    key: row.key.clone(),
                    tags: row.info.tags.clone(),
                    managed,
                    enabled: row.info.enabled,
                    state: Arc::clone(&row.state),
                    active,
                    sent,
                    catalog,
                    credit,
                    health,
                    credit_blocked: health == AccountHealth::Exhausted
                        || matches!(
                            credit_state,
                            Some(AccountCreditState::Protected | AccountCreditState::Exhausted)
                        ),
                    reason,
                    legacy_models,
                    released,
                }
            })
            .collect()
    }

    pub(super) fn refresh(&mut self, now: u64, demand: Option<&policy::Request>) -> Inventory {
        self.refresh_for(now, demand, None)
    }

    pub(super) fn refresh_for(
        &mut self,
        now: u64,
        demand: Option<&policy::Request>,
        pinned: Option<(&Arc<AccountState>, &Account)>,
    ) -> Inventory {
        self.drain_feedback(pinned);
        let policy = Arc::clone(&self.policy);
        let cfg = policy.pool.untagged.as_ref();
        let executing = cfg.is_some_and(UntaggedConfig::executing);
        self.persistent.cooldown.retain(|_, until| *until > now);
        self.persistent
            .region_backoff
            .retain(|_, until| *until > now);
        self.persistent
            .model_backoff
            .retain(|_, until| *until > now);
        self.prune_detached();
        let usage = self.activity();
        let rows = self.inventory_for(now, true, pinned, &usage);
        let mut used = HashSet::new();
        let mut members = Vec::with_capacity(rows.len());
        let check_relief = cfg.is_some_and(|c| c.rotation.extension_minutes() > 0);
        // An explicit account ID may admit tagged accounts to the service,
        // while some of its routes still require an untagged identity. Keep
        // those routes covered even after a membership change drops old hints.
        let untagged_routes = cfg
            .filter(|_| check_relief)
            .into_iter()
            .flat_map(|c| &c.claude.failover)
            .filter(|rule| rule.enabled && rule.untagged_only)
            .flat_map(|rule| &rule.service_ids)
            .collect::<HashSet<_>>();
        for row in &rows {
            if !used.insert(row.key.as_str()) {
                continue;
            }
            let claude = row.group() == Some(AccountGroup::Claude);
            let present = row.enabled
                && row.managed
                && row.reason != "duplicate_identity"
                && (claude || row.catalog.protected);
            let lost = row.enabled
                && row.managed
                && row.reason != "duplicate_identity"
                && (claude
                    || !row.catalog.blocked.is_empty()
                    || (row.catalog.seen_claude
                        && matches!(
                            row.catalog.status,
                            CatalogStatus::Pending
                                | CatalogStatus::Empty
                                | CatalogStatus::NonClaude
                        )));
            let models = if present && claude {
                row.catalog
                    .models
                    .iter()
                    .filter(|id| !row.catalog.blocked.contains(*id))
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            members.push(Member {
                id: row.key.clone(),
                models,
                // A trusted GPT-only snapshot pauses the whole Claude seat
                // during confirmation. It does not say that GPT disappeared.
                retained_models: if lost
                    && matches!(
                        row.catalog.status,
                        CatalogStatus::Pending | CatalogStatus::NonClaude
                    ) {
                    row.catalog.models.clone()
                } else {
                    Vec::new()
                },
                active: row.active,
                sent: row.sent,
                eligible: present && claude && (row.ready() || row.reason == "updating"),
                credit_blocked: row.credit_blocked,
                services: if check_relief && present && claude {
                    let mut scopes = Vec::new();
                    for (index, svc) in policy.proxy_service.iter().enumerate() {
                        if svc.enabled && svc.includes_provider_account("kiro", &row.id, &row.tags)
                        {
                            scopes.push(index);
                            if row.tags.is_empty() && untagged_routes.contains(&svc.id) {
                                scopes.push(index + policy.proxy_service.len());
                            }
                        }
                    }
                    scopes
                } else {
                    Vec::new()
                },
                handoff_blocked: check_relief && !row.ready(),
                refreshing: check_relief && row.reason == "refreshing" && !row.credit_blocked,
                handoff_trials: if check_relief && present && claude {
                    row.catalog.trials.clone()
                } else {
                    Vec::new()
                },
                present,
                domain: self.inventory[&row.id].info.region.clone(),
                lost,
            });
        }
        // Deleted accounts with outstanding leases must continue to drain.
        for (key, counts) in usage {
            if counts.active != 0 && !used.contains(key) {
                members.push(Member {
                    id: key.to_owned(),
                    present: false,
                    eligible: false,
                    lost: false,
                    active: counts.active,
                    sent: counts.sent,
                    ..Default::default()
                });
            }
        }
        let mut bootstrap_pending = false;
        if let Some(seen) = self.bootstrap_seen.as_ref().filter(|_| cfg.is_some()) {
            let mut members = rows
                .iter()
                .filter(|row| row.enabled && row.managed && row.reason != "duplicate_identity")
                .peekable();
            if members.peek().is_some() {
                bootstrap_pending = members
                    .any(|row| row.catalog.verified_at_ms.is_none() && !seen.contains(&row.key));
                if !bootstrap_pending {
                    self.bootstrap_seen = None;
                }
            }
        }
        let pressure = Pressure {
            bootstrap_pending,
            waiting: self
                .queue
                .iter()
                .filter(|w| !w.request.route.root.expired())
                .filter(|w| self.requested_group(&w.request, &rows) == Some(AccountGroup::Claude))
                .count(),
            diverted: self.attempts.values().filter(|a| a.transfer).count(),
            rejected: std::mem::take(&mut self.rejected),
            shared_busy: self.shared.waiting > 0 || self.shared.claude == 0,
            metrics_missing: false,
            retiring: false,
        };
        let global = policy.pool.max_concurrent_per_account;
        let protected_demand = demand.filter(|req| {
            !req.model.is_empty() && self.requested_group(req, &rows) == Some(AccountGroup::Claude)
        });
        if let Some(cfg) = cfg {
            let demand_ids = protected_demand.map(|req| {
                rows.iter()
                    .filter(|r| r.managed && req.authorized(self, r))
                    .map(|r| r.key.clone())
                    .collect::<Vec<_>>()
            });
            let rotation = if executing {
                &mut self.persistent.rotation
            } else {
                &mut self.shadow
            };
            if let Some((req, ids)) = protected_demand.zip(demand_ids) {
                if !ids.is_empty() {
                    rotation.note_service_demand(now, &req.model, &ids, &req.route.service);
                }
            }
            if executing && rotation.handoff_due(now) {
                self.metrics.handoff(now);
            }
            if rotation.reconcile(now, cfg, global, &members, pressure) && executing {
                self.changed();
            }
            self.persistent.failover.tick(cfg, now);
            self.check_fault_revision();
        }
        if self.retiring() {
            if let Some(previous) = self.persistent.last_enforced.as_ref() {
                if self.persistent.rotation.reconcile(
                    now,
                    previous,
                    global,
                    &members,
                    Pressure {
                        retiring: true,
                        ..Default::default()
                    },
                ) {
                    self.changed();
                }
            }
            if !self.persistent.rotation.has_obligations()
                && !self
                    .attempts
                    .values()
                    .any(|a| a.permit.is_some() || a.transfer)
            {
                self.persistent.last_enforced = None;
                self.changed();
            }
        }
        rows
    }
}

impl Live {
    /// Test the candidate settings, not the old observation roster. The
    /// baseline applies once to the whole rotation. A running scheduler
    /// never loses its remaining confirmed seats on inventory loss.
    pub(super) fn check_activation(&self, cfg: &Config) -> Result<(), PoolError> {
        if !self
            .inventory
            .values()
            .any(|row| row.info.enabled && cfg.pool.schedules(&row.info.tags))
        {
            return Ok(());
        }
        let now = scheduling_time_ms();
        let mut preview = Live::new(cfg, Durable::default(), 0);
        preview.persistent = self.persistent.clone();
        preview.persistent.last_enforced = cfg.pool.untagged.clone();
        preview.inventory = self.inventory.clone();
        preview.detached = self.detached.clone();
        preview.reverify = self.reverify.clone();
        preview.rejected_credentials = self.rejected_credentials.clone();
        preview.shared = self.shared;
        let rows = preview.refresh(now, None);
        let report = preview.rotation().report();
        if report.covered || report.emergency && report.available > 0 {
            return Ok(());
        }
        // The built-in policy also covers loss before activation. Require
        // confirmed absence across the service and a ready, authorized target.
        // Keep the original cold-start restriction for manual rules.
        let managed = rows
            .iter()
            .filter(|r| r.enabled && r.managed)
            .collect::<Vec<_>>();
        if managed
            .iter()
            .all(|r| r.group() == Some(AccountGroup::NonClaude))
            && managed.iter().any(|r| r.ready())
        {
            let next = preview.configured().expect("configured policy");
            let cold_start = managed.iter().all(|r| !r.catalog.seen_claude);
            let empty = next.claude.failover.iter().any(|rule| {
                rule.enabled
                    && (cold_start || rule.automatic)
                    && rule.allow_empty_start
                    && rule.approved_quality().is_some()
                    && rule.when == crosslane_core::config::FailoverWhen::ClaudeGroupEmpty
                    && preview.empty_start_ready(now, &rows, rule)
            });
            if empty
                || cold_start
                    && next.claude.baseline_concurrency == 0
                    && next.claude.prewarm_concurrency == 0
            {
                return Ok(());
            }
        }
        Err(PoolError::Unavailable("activation_not_ready: verified Claude capacity or handoff does not cover the configured baseline".into()))
    }
}
