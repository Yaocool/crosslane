//! Live permission intersection and model-specific capacity. The authorization
//! set is deliberately independent of the subset healthy enough to run now.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crosslane_core::config::{
    AccountGroup, Config, FailoverConfig, ModelMappingRule, UntaggedMode,
};
use crosslane_core::model_policy::model_key;
use crosslane_translate::model::{
    first_routing_mapping, mapping_scope_matches, model_glob_matches, resolve_model_alias,
    ModelMappingContext,
};
use sha2::{Digest, Sha256};

use super::inventory::Row;
use super::{Inventory, Live, RoutePreview, RouteRequest};
use crate::catalog::{is_claude_or_auto, CatalogStatus, ProofStatus};
use crate::failover::{Attempt, TransferDecision, TransferInput};
use crate::rotation::Phase;
use crate::PoolError;

pub(super) fn equivalent(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right) || model_key(left) == model_key(right)
}

// Apply the same admission limits to Kiro's auto entry as to Claude. Keep
// the wire model and authorization exact, including for failover rules.
pub(super) fn protected_request(model: &str) -> bool {
    is_claude_or_auto(&model_key(model))
}

fn local(model: &str) -> &str {
    model.strip_prefix("kiro/").unwrap_or(model)
}

pub(super) fn fingerprint(signature: &impl serde::Serialize) -> u64 {
    let bytes = serde_json::to_vec(signature).expect("serializable scheduler signature");
    u64::from_le_bytes(Sha256::digest(bytes)[..8].try_into().expect("fingerprint"))
}

pub(super) fn model_allowed(config: &Config, route: &RouteRequest, model: &str) -> bool {
    let model = crosslane_translate::model::strip_discovery_prefix(model);
    if model.is_empty() {
        return true;
    }
    if config.is_model_disabled(model) {
        return false;
    }
    if route.key.is_empty() {
        return true;
    }
    let Some(key) = config
        .api_key
        .iter()
        .find(|k| k.id.as_deref() == Some(&route.key))
    else {
        return false;
    };
    key.enabled
        && config.allowed_providers_for_key(key).contains(&"kiro")
        && (key.allowed_models.is_empty()
            || key.allowed_models.iter().any(|p| {
                model_glob_matches(p, model) || model_glob_matches(p, &format!("kiro/{model}"))
            }))
}

fn context(route: &RouteRequest) -> ModelMappingContext<'_> {
    ModelMappingContext {
        provider_id: "kiro",
        service_id: (!route.service.is_empty()).then_some(&route.service),
        api_key_id: (!route.key.is_empty()).then_some(&route.key),
        remaining_percent: None,
    }
}

pub(super) fn includes(config: &Config, route: &RouteRequest, id: &str, tags: &[String]) -> bool {
    if route.service.is_empty() {
        return true;
    }
    let Some(service) = config.proxy_service.iter().find(|s| s.id == route.service) else {
        return false;
    };
    service.enabled
        && (route.key.is_empty() && service.api_key_ids.is_empty()
            || service.api_key_ids.contains(&route.key))
        && service.includes_provider_account("kiro", id, tags)
        // This restriction belongs to the approval, even when the identity
        // is scheduled by tag and explicitly included in the service. Repeat
        // it when checking a reservation, since tags can change before send.
        && (tags.is_empty() || !route.failover.as_ref().is_some_and(|name| {
            config.pool.untagged.as_ref().is_some_and(|p| p.claude.failover.iter().any(|f|
                f.enabled && &f.name == name && f.untagged_only
            ))
        }))
}

fn authorization(config: &Config, route: &RouteRequest) -> u64 {
    let service = config.proxy_service.iter().find(|s| s.id == route.service);
    let key = config
        .api_key
        .iter()
        .find(|k| k.id.as_deref() == Some(&route.key));
    let mapping = if route.legacy_mapping.is_some() {
        let mut scope = context(route);
        scope.remaining_percent = route.legacy_credit;
        first_routing_mapping(
            local(&route.source),
            config,
            scope,
            false,
            route.capacity_routing,
        )
        .map(|index| &config.model_mapping[index])
    } else {
        route
            .mapping
            .as_ref()
            .and_then(|name| config.model_mapping.iter().find(|r| r.name == *name))
    };
    fingerprint(&(
        service.map(|s| {
            (
                &s.id,
                s.created_at,
                s.enabled,
                &s.api_key_ids,
                &s.allowed_providers,
                &s.account_tag,
                &s.account_ids,
                &s.excluded_account_ids,
            )
        }),
        key.map(|k| {
            (
                &k.id,
                k.enabled,
                &k.allowed_providers,
                &k.allowed_models,
                fingerprint(&k.key),
            )
        }),
        mapping,
    ))
}

impl RouteRequest {
    /// Freeze the original authentication decision before preflight, even if
    /// a config reload changes an API key or service before first acquisition.
    pub fn bind_policy(&self, cfg: &Config) {
        self.bind_authority(
            cfg,
            cfg.pool.untagged.as_ref().is_some_and(|p| p.executing()),
        );
    }

    /// Require the service, key and account access checks at acquisition
    /// and every physical send, including retries on the legacy queue.
    pub fn bind_guarded_policy(&self, cfg: &Config) {
        self.bind_authority(cfg, true);
    }

    pub(super) fn bind_authority(&self, cfg: &Config, guarded: bool) {
        self.root
            .bind_authority(self.permission_signature(cfg), guarded, || {
                let maps = cfg
                    .model_mapping
                    .iter()
                    .filter(|map| map.enabled)
                    .map(fingerprint)
                    .collect();
                let rules = cfg
                    .pool
                    .untagged
                    .iter()
                    .flat_map(|p| p.claude.failover.iter())
                    .filter(|rule| {
                        rule.enabled
                            && rule.api_key_ids.contains(&self.key)
                            && rule.service_ids.contains(&self.service)
                    })
                    .map(|rule| (rule.name.clone(), fingerprint(rule)))
                    .collect();
                (maps, rules)
            });
    }

    fn permission_signature(&self, cfg: &Config) -> u64 {
        let mut original = self.clone();
        original.mapping = None;
        original.legacy_mapping = None;
        authorization(cfg, &original)
    }
}

#[derive(Clone)]
pub(super) struct Request {
    pub model: String,
    pub route: RouteRequest,
    pub ids: Arc<HashMap<String, String>>,
    pub excluded: Arc<HashSet<String>>,
    pub auth: u64,
    pub only: Option<String>,
    pub probe: bool,
    pub branch: u64,
}

impl Request {
    pub fn new(
        live: &Live,
        model: &str,
        route: &RouteRequest,
        ids: Option<&HashSet<String>>,
        excluded: &HashSet<String>,
    ) -> Self {
        let frozen: HashMap<_, _> = live
            .inventory
            .iter()
            .filter(|(id, row)| {
                ids.is_none_or(|ids| ids.contains(*id))
                    && includes(&live.policy, route, id, &row.info.tags)
            })
            .map(|(id, row)| (id.clone(), row.key.clone()))
            .collect();
        let model = local(model);
        // Credit conditions run after the first account was selected. Resolve
        // the new target against that same identity for previews and sends.
        let credit_model = if route.legacy_credit.is_some()
            && !route.exact_model
            && model_allowed(&live.policy, route, model)
        {
            let models = live.catalog_ids(model, frozen.keys(), true);
            crosslane_translate::model::resolve_dynamic_model(model, &models)
        } else {
            None
        };
        Self {
            model: credit_model.unwrap_or_else(|| model.to_owned()),
            route: route.clone(),
            ids: Arc::new(frozen),
            excluded: Arc::new(excluded.clone()),
            auth: authorization(&live.policy, route),
            only: None,
            probe: false,
            branch: super::next_id(),
        }
    }
    pub fn authorized(&self, live: &Live, row: &Row) -> bool {
        self.ids.get(&row.id) == Some(&row.key)
            && includes(&live.policy, &self.route, &row.id, &row.tags)
    }
    pub fn has_authorized_member(&self, live: &Live) -> bool {
        self.ids.iter().any(|(id, key)| {
            self.only.as_ref().is_none_or(|only| only == id)
                && !self.excluded.contains(id)
                && live.inventory.get(id).is_some_and(|row| {
                    row.info.enabled
                        && row.key == *key
                        && includes(&live.policy, &self.route, id, &row.info.tags)
                })
        })
    }

    pub fn selectable(&self, row: &Row) -> bool {
        !self.excluded.contains(&row.id) && self.only.as_ref().is_none_or(|id| id == &row.id)
    }
    pub fn demand_matches(&self, other: &Request) -> bool {
        self.route.service == other.route.service
            && self.route.key == other.route.key
            && equivalent(&self.model, &other.model)
    }
    pub fn attempt(&self, identity: &str) -> Attempt {
        Attempt {
            root: self.route.root.id,
            service: self.route.service.clone(),
            key: self.route.key.clone(),
            model: self.model.clone(),
            class: self.route.class.clone(),
            streaming: self.route.streaming,
            retry: self.route.retry,
            identity: identity.to_owned(),
            arrived_ms: self.route.root.arrived_ms,
        }
    }
    pub fn valid(&self, live: &Live) -> bool {
        self.valid_for(live, false)
    }
    fn valid_for(&self, live: &Live, background: bool) -> bool {
        let config = &live.policy;
        let r = &self.route;
        if !r.root.authority_matches(|| r.permission_signature(config))
            || !model_allowed(config, r, &self.model)
            || !model_allowed(config, r, local(&r.source))
            || self.auth != authorization(config, r)
        {
            return false;
        }
        if !config.provider.is_empty()
            && !config.provider.iter().any(|p| p.id == "kiro" && p.enabled)
        {
            return false;
        }
        if (r.mapping.is_some() || r.group.is_some() || r.failover.is_some()) && live.retiring() {
            return false;
        }
        // The original ID set is intentionally frozen. A newly imported
        // service member cannot be detected by checking that set alone.
        // Revalidate both entry into and exit from automatic scheduling.
        let mut capacity = r.capacity_routing;
        if !r.auxiliary
            && (r.capacity_eligible || capacity)
            && live
                .configured()
                .is_some_and(|p| p.claude.failover.iter().any(|f| f.automatic))
        {
            if let Some(service) = config.proxy_service.iter().find(|s| s.id == r.service) {
                capacity = live.service_fully_scheduled(service);
                if r.failover.is_some() && !capacity {
                    return false;
                }
            }
        }
        // A queued or reserved conditional path was selected only because
        // no mapping won. A reload or newly active schedule can change that
        // before the first send. Never commit the stale fallback.
        if r.capacity_routing
            && r.failover.is_some()
            && !background
            && r.mapped_primary.is_none()
            && first_routing_mapping(local(&r.source), config, context(r), true, true).is_some()
        {
            return false;
        }
        if r.capacity_routing && r.failover.is_some() && !r.auxiliary {
            let Some(policy) = live.configured() else {
                return false;
            };
            if crosslane_kiro::catalog::selected_failover(policy, &self.model, context(r))
                .is_none_or(|(f, _)| Some(&f.name) != r.failover.as_ref())
            {
                return false;
            }
        }
        if let Some(name) = &r.legacy_mapping {
            let mut scope = context(r);
            scope.remaining_percent = r.legacy_credit;
            let Some(index) =
                first_routing_mapping(local(&r.source), config, scope, live.enforcing(), capacity)
            else {
                return false;
            };
            let rule = &config.model_mapping[index];
            if rule.target_account_group.is_some()
                || r.mapped_primary.as_ref().is_some_and(|mapped| {
                    (r.failover.is_some()
                        && !crosslane_translate::model::maps_claude(rule, &r.source))
                        || !model_allowed(config, r, mapped)
                        || (!r.auxiliary && !equivalent(r.primary_model(), &self.model))
                        || !rule.target_models.iter().enumerate().any(|(i, m)| {
                            equivalent(local(m), mapped)
                                && rule.weights.as_ref().and_then(|w| w.get(i)) != Some(&0)
                        })
                })
                || &rule.name != name
                || !r.root.mapping_unchanged(fingerprint(rule))
            {
                return false;
            }
        }
        if let Some(name) = &r.mapping {
            let Some(index) =
                first_routing_mapping(local(&r.source), config, context(r), true, capacity)
            else {
                return false;
            };
            let rule = &config.model_mapping[index];
            if &rule.name != name
                || !r.root.mapping_unchanged(fingerprint(rule))
                || rule.target_account_group != r.group
                || (!r.auxiliary
                    && !rule
                        .target_models
                        .iter()
                        .any(|m| equivalent(local(m), &self.model)))
            {
                return false;
            }
        }
        true
    }

    fn rule<'a>(&self, live: &'a Live) -> Option<(&'a FailoverConfig, &'a ModelMappingRule)> {
        let route = &self.route;
        if route.auxiliary
            || route.mapping.is_some()
            || route.legacy_mapping.is_some() != route.mapped_primary.is_some()
            || route.group.is_some()
            || route.service.is_empty()
            || route.key.is_empty()
        {
            return None;
        }
        let config = &live.policy;
        let cfg = live.configured()?;
        let name = route.failover.as_ref()?;
        let rule = cfg.claude.failover.iter().find(|r| {
            r.enabled
                && r.name == *name
                && r.service_ids.contains(&route.service)
                && r.api_key_ids.contains(&route.key)
                && r.matches_source(&self.model)
        })?;
        if !equivalent(local(route.primary_model()), &self.model)
            || !model_allowed(config, route, &self.model)
        {
            return None;
        }
        let target = config.model_mapping.iter().find(|t| {
            t.name == rule.target_mapping
                && (t.target_account_group == Some(AccountGroup::NonClaude)
                    || (rule.selector.is_some() && t.kind == "fallback"))
                && mapping_scope_matches(t, context(route))
                && t.target_models.len() == 1
        })?;
        if !target.enabled
            || !route.root.failover_unchanged(name, fingerprint(rule))
            || !route.root.mapping_unchanged(fingerprint(target))
            // A blocked request can still collect source-only evidence. It
            // never gets a target candidate, permission, or background grant.
            || (!model_allowed(config, route, local(&target.target_models[0])) &&
                !(rule.automatic && route.target.is_none() && route.transfer_blocked.is_some()))
        {
            return None;
        }
        Some((rule, target))
    }
}

#[derive(Clone, Default)]
pub(super) struct Choice {
    pub id: String,
    pub identity: String,
    pub model: String,
    pub group: Option<AccountGroup>,
    pub burst: bool,
    pub last_resort: bool,
    pub trial: bool,
    pub active: usize,
    pub free: usize,
    pub hot: bool,
    pub near_handoff: bool,
    pub rarity: usize,
    pub score: f64,
}

impl Choice {
    pub fn order(&self, other: &Self) -> std::cmp::Ordering {
        (
            self.last_resort,
            self.burst,
            self.rarity,
            self.near_handoff,
            self.active,
            self.hot,
        )
            .cmp(&(
                other.last_resort,
                other.burst,
                other.rarity,
                other.near_handoff,
                other.active,
                other.hot,
            ))
            .then_with(|| self.score.total_cmp(&other.score))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PlanMode {
    Dispatch,
    Background,
    Explain,
}

#[derive(Default)]
pub(super) struct Plan {
    pub normal: Vec<Choice>,
    pub targets: Vec<Choice>,
    pub preview: RoutePreview,
    pub transfer: Option<TransferInput>,
    pub waiting_possible: bool,
    pub prior_transfers: usize,
    pub prior_rule: usize,
    pub prior_scope: usize,
    pub wake_ms: Option<u64>,
    pub reasons: Option<HashMap<String, &'static str>>,
}

impl Plan {
    fn note(&mut self, row: &Row, reason: &'static str) {
        if let Some(reasons) = &mut self.reasons {
            reasons.insert(row.id.clone(), reason);
        }
    }

    pub(super) fn wake_at(&mut self, deadline: u64, now: u64) {
        if deadline > now {
            self.wake_ms = Some(self.wake_ms.map_or(deadline, |t| t.min(deadline)));
        }
    }
    pub fn project(mut self, decision: Option<&TransferDecision>) -> RoutePreview {
        if let (Some(decision), Some(input)) = (decision, &self.transfer) {
            if decision.allowed && !self.targets.is_empty() {
                self.preview.transferred = true;
                self.preview.group = Some(AccountGroup::NonClaude);
                self.preview.visible = true;
                self.preview.eligible = self.targets.len();
                self.preview.model = self.targets[0].model.clone();
                self.preview.capacity = decision.remaining.max(1);
                self.preview.active = 0;
                self.preview.reason = decision.reason.into();
            } else if self.normal.is_empty() {
                self.preview.reason = decision.reason.into();
                if input.eligible
                    && decision.path.is_some()
                    && !self.targets.is_empty()
                    && matches!(decision.reason, "target_rate" | "target_full")
                {
                    self.preview.visible = true;
                }
            }
        }
        self.preview
    }
}

impl Live {
    pub(super) fn catalog_ids<'a>(
        &self,
        model: &str,
        ids: impl Iterator<Item = &'a String>,
        scheduled: bool,
    ) -> Vec<String> {
        let mut models = HashSet::new();
        let cfg = self.configured().filter(|_| scheduled);
        let now = super::scheduling_time_ms();
        for row in ids.filter_map(|id| self.inventory.get(id)) {
            if !row.info.enabled || row.duplicate {
                continue;
            }
            if let Some(cfg) = cfg.filter(|_| self.manages(&row.info.tags)) {
                let catalog = self.verified_catalog(row, &cfg.catalog, now);
                if catalog.group.is_some() {
                    models.extend(catalog.models);
                }
            } else if let Ok(cache) = row.state.supported_models.try_read() {
                models.extend(cache.iter().flat_map(|cache| cache.ids.iter().cloned()));
            }
            if models.contains(model) {
                return vec![model.to_owned()];
            }
        }
        let mut models: Vec<_> = models.into_iter().collect();
        models.sort_unstable();
        models
    }

    pub(super) fn model_backoff(&self, model: &str, now: u64) -> Option<u64> {
        if self.persistent.model_backoff.is_empty() {
            return None;
        }
        self.persistent
            .model_backoff
            .get(&model_key(model))
            .copied()
            .filter(|until| *until > now)
    }

    pub(super) fn rotation(&self) -> &crate::rotation::Rotation {
        if self.enforcing() || self.retiring() {
            &self.persistent.rotation
        } else {
            &self.shadow
        }
    }

    pub(super) fn requested_group(&self, req: &Request, rows: &Inventory) -> Option<AccountGroup> {
        if req.route.group.is_some() {
            return req.route.group;
        }
        if protected_request(&req.model) {
            return Some(AccountGroup::Claude);
        }
        let mut uncertain = false;
        for row in rows
            .iter()
            .filter(|r| r.enabled && r.managed && req.authorized(self, r))
        {
            if row.group().is_none() {
                uncertain = true;
            }
            if row.group() == Some(AccountGroup::NonClaude)
                && resolve_model_alias(&req.model, &row.catalog.models).is_some()
            {
                return Some(AccountGroup::NonClaude);
            }
        }
        (!uncertain).then_some(AccountGroup::Claude)
    }

    /// Compute a single candidate set. An authorization snapshot is never
    /// shrunk to healthy rows before calculating whole-scope absence.
    pub(super) fn plan(
        &self,
        req: &Request,
        rows: &Inventory,
        now: u64,
        mode: PlanMode,
    ) -> Result<Plan, PoolError> {
        if !req.valid_for(self, mode == PlanMode::Background) {
            return Err(PoolError::RouteChanged);
        }
        let background = mode == PlanMode::Background;
        let mut result = Plan {
            reasons: (mode == PlanMode::Explain).then(|| HashMap::with_capacity(rows.len())),
            ..Default::default()
        };
        let group = self.requested_group(req, rows);
        let mut preview = RoutePreview {
            model: req.model.clone(),
            group,
            absent: !req.ids.is_empty(),
            ..Default::default()
        };
        let mut verified = 0usize;
        let mut continuous_loss = false;
        let mut hot = false;
        let mut frozen = false;
        let mut vacancy = false;
        let mut verified_source = false;
        let mut scope_available = 0usize;
        let mut same_ordinary = 0usize;
        let mut total_ordinary = 0usize;
        let mut stable = 0usize;
        let mut stable_identities = Vec::new();
        let mut gpt_eligible = false;
        let mut all_exhausted = true;
        let mut has_known = false;
        let mut mixed = false;
        let mut uncertain = false;
        let mut transferred = 0usize;
        let mut in_use = 0usize;
        let mut primary_sent = 0;
        let mut transfer_sent = 0;
        let mut own = HashMap::<&str, usize>::new();
        let rule = req.rule(self);
        // Source accounting is only needed for an authorized transfer rule.
        // Single-identity trial checks are handled lazily below.
        for a in self.attempts.values().filter(|_| rule.is_some()) {
            if req.demand_matches(&a.request) {
                if a.transfer {
                    transferred += 1;
                    transfer_sent += usize::from(a.sent_ms.is_some());
                } else {
                    in_use += 1;
                    primary_sent += usize::from(a.sent_ms.is_some());
                    // A loan becomes ordinary as soon as a normal slot
                    // frees up. A subsequent loan may be on the same identity.
                    if !a
                        .permit
                        .as_ref()
                        .is_some_and(|p| self.rotation().is_borrowed(p))
                    {
                        *own.entry(&a.identity).or_default() += 1;
                    }
                }
            }
        }
        // A timer to recheck unresolved evidence is not a promise that
        // an ordinary seat will exist. Only a verified, otherwise usable
        // on-duty member with an individual cooldown can supply that ETA.
        let mut source_release_ms: Option<u64> = None;
        let mut identities = Vec::new();
        let mut target_ids = Vec::new();
        let mut global_targets = Vec::new();
        let target = rule
            .filter(|_| req.route.transfer_blocked.is_none())
            .map(|(_, map)| local(&map.target_models[0]));
        let rotation = self.rotation();
        let jitter = || rand::random::<f64>() * 1e-10;

        for row in rows {
            let authorized = req.authorized(self, row);
            let can_select = authorized && req.selectable(row);
            let legacy = !row.managed || row.released;
            let blocked = rotation.blocked(&row.key) && row.group() != Some(AccountGroup::Claude);
            // Keep target inventory independent of the service-specific
            // subset; a narrower key must not trip a global health alarm.
            if let Some(target) = target.filter(|target| {
                (row.ready() || row.reason == "updating")
                    && !blocked
                    && row.group() == Some(AccountGroup::NonClaude)
                    && self.model_backoff(target, now).is_none()
            }) {
                if let Some(real) = resolve_model_alias(target, &row.catalog.models)
                    .filter(|m| !row.catalog.blocked.contains(m) && !row.catalog.trials.contains(m))
                {
                    global_targets.push(row.key.clone());
                    if authorized
                        && model_allowed(&self.policy, &req.route, &real)
                        && can_select
                        && (row.ready() || background && row.reason == "updating")
                        && req.route.root.path_allowed(
                            &real,
                            Some(AccountGroup::NonClaude),
                            true,
                            false,
                        )
                    {
                        target_ids.push(row.key.clone());
                        result.targets.push(Choice {
                            id: row.id.clone(),
                            identity: row.key.clone(),
                            model: real,
                            group: Some(AccountGroup::NonClaude),
                            active: row.active,
                            score: row.credit + jitter(),
                            ..Choice::default()
                        });
                    }
                }
            }
            if !authorized {
                continue;
            }
            if legacy && (row.enabled || !rule.is_some_and(|(rule, _)| rule.automatic)) {
                mixed = true;
            }
            if !row.enabled {
                result.note(row, "disabled");
                continue;
            }
            if !legacy {
                if rule.is_some() {
                    identities.push(row.key.clone());
                }
                uncertain |= matches!(
                    row.catalog.status,
                    CatalogStatus::Unknown
                        | CatalogStatus::Stale
                        | CatalogStatus::Unauthorized
                        | CatalogStatus::Static
                        | CatalogStatus::Ambiguous
                ) || row.reason == "duplicate_identity";
                if row.group().is_none() {
                    preview.absent = false;
                }
            }
            // Binding an unsent wire payload to one identity does not
            // change the source scope or its available capacity.
            if req.excluded.contains(&row.id) {
                result.note(row, "excluded");
                continue;
            }
            if legacy && req.route.group.is_some() {
                result.note(
                    row,
                    if row.tags.is_empty() {
                        "outside_schedule"
                    } else {
                        "tagged"
                    },
                );
                continue;
            }
            let view = rotation.view(&row.key, &req.model);
            if !legacy && group == Some(AccountGroup::Claude) {
                frozen |= view.frozen;
                continuous_loss |= view.continuous;
            }
            let (real, trial) = if legacy {
                let model = if req.model.is_empty() {
                    Some(String::new())
                } else if let Some(models) = row.legacy_models.as_ref() {
                    if req.route.exact_catalog_match(&req.model) {
                        resolve_model_alias(&req.model, models)
                    } else {
                        crosslane_translate::model::resolve_dynamic_model(&req.model, models)
                    }
                } else if req.route.catalog_selected(&req.model) {
                    None
                } else {
                    row.state
                        .account
                        .try_read()
                        .ok()
                        .filter(|a| crate::pool::can_serve_subscription(a, &req.model))
                        .map(|_| req.model.clone())
                };
                (model, false)
            } else {
                if row.group().is_none() || row.group() != group {
                    result.note(
                        row,
                        if row.group().is_none() {
                            "catalog_unverified"
                        } else {
                            "account_group_mismatch"
                        },
                    );
                    continue;
                }
                let mut model = resolve_model_alias(&req.model, &row.catalog.models);
                if req.model.is_empty()
                    && req.route.mapping.is_none()
                    && req.route.failover.is_none()
                {
                    model = Some(String::new());
                }
                let trial = model
                    .as_ref()
                    .is_some_and(|m| row.catalog.trials.contains(m));
                (model, trial)
            };
            let Some(real) = real else {
                result.note(row, "model_unavailable");
                continue;
            };
            preview.absent = false;
            if !model_allowed(&self.policy, &req.route, &real) {
                result.note(row, "model_unauthorized");
                continue;
            }
            if !has_known {
                preview.model = real.clone();
            }
            preview.visible = true;
            has_known = true;
            all_exhausted &= row.reason == "exhausted";
            if let Some(until) = self.model_backoff(&real, now) {
                result.wake_at(until, now);
                result.note(row, "model_backoff");
                continue;
            }
            if blocked {
                if view.phase == Phase::Resting {
                    result.wake_at(view.rest_until_ms, now);
                }
                result.note(row, "prior_rotation");
                continue;
            }
            // Account health can close the credit gate while the exact
            // entitlement remains verified. Never infer this from another
            // tag, another Claude model, a denied model or a legacy row.
            verified_source |= rule.is_some()
                && !legacy
                && row.group() == Some(AccountGroup::Claude)
                && row.catalog.status == CatalogStatus::Claude
                && !row.catalog.blocked.contains(&real)
                && !trial
                && !view.trial
                // Credit alone can explain the deficit. A simultaneous ban,
                // credential rejection or pending update cannot grant a route.
                && (row.ready() || matches!(row.reason, "low_credit" | "exhausted"))
                && req
                    .route
                    .root
                    .path_allowed(&real, row.group(), false, false);
            if !row.ready() {
                if row.reason == "cooling" {
                    let local = row.state.cooling_until.try_lock().ok().and_then(|d| {
                        d.map(|t| {
                            now.saturating_add(
                                t.saturating_duration_since(std::time::Instant::now())
                                    .as_millis() as u64,
                            )
                        })
                    });
                    let persistent = self.persistent.cooldown.get(&row.key).copied();
                    if let Some(until) = local.max(persistent) {
                        result.wake_at(until, now);
                        if can_select
                            && !trial
                            && row.group() == Some(AccountGroup::Claude)
                            && !row.catalog.blocked.contains(&real)
                            && view.after_cooldown > row.active
                            && now < until
                            && until < view.deadline_ms
                            && req.route.root.path_allowed(
                                &real,
                                row.group(),
                                false,
                                req.route.auxiliary,
                            )
                        {
                            source_release_ms =
                                Some(source_release_ms.map_or(until, |t| t.min(until)));
                        }
                    }
                } else if row.reason == "region_unavailable" {
                    if let Some(until) = self
                        .persistent
                        .region_backoff
                        .get(&self.inventory[&row.id].info.region)
                    {
                        result.wake_at(*until, now);
                    }
                } else if row.reason == "updating" {
                    result.waiting_possible = true;
                }
                result.note(row, row.reason);
                continue;
            }
            if row.catalog.blocked.contains(&real) && !legacy {
                result.note(row, "model_access_denied");
                continue;
            }
            if !req
                .route
                .root
                .path_allowed(&real, row.group(), false, req.route.auxiliary)
            {
                result.note(row, "route_locked");
                continue;
            }
            let already_trial = trial
                && row.active > 0
                && self
                    .attempts
                    .values()
                    .any(|a| a.identity == row.key && a.model == real);
            let is_claude = row.group() == Some(AccountGroup::Claude);
            let mut maximum = if legacy {
                self.policy.pool.max_concurrent_per_account
            } else if is_claude {
                if view.phase == Phase::Standby || view.phase == Phase::OnDuty {
                    vacancy = true;
                }
                if view.ordinary == 0 && !view.burst && !view.burst_last_resort {
                    if view.phase == Phase::Resting || view.reason == "awaiting_verification" {
                        result.wake_at(view.next_check_ms, now);
                    }
                    result.note(row, view.reason);
                    continue;
                }
                hot |= view.hot;
                view.ordinary
            } else {
                0
            };
            if !is_claude && maximum == 0 {
                maximum = self.policy.upstream.pool.stream_max_connections.max(1);
                if !legacy {
                    gpt_eligible = true;
                }
            }
            if trial {
                maximum = maximum.min(1);
            }
            let active = row.active;
            let burst =
                is_claude && active >= maximum && !trial && (view.burst || view.burst_last_resort);
            let unlimited = !is_claude
                && (!legacy || self.policy.pool.max_concurrent_per_account == 0)
                && !trial;
            let eligible = !already_trial && (unlimited || active < maximum || burst);
            let total = maximum.saturating_add(usize::from(burst));
            let free = maximum.saturating_sub(active);
            if is_claude && rule.is_some() {
                let held = own.get(row.key.as_str()).copied().unwrap_or(0).min(maximum);
                scope_available = scope_available.saturating_add(free);
                same_ordinary = same_ordinary.saturating_add(held);
                total_ordinary = total_ordinary.saturating_add(free).saturating_add(held);
                if !trial {
                    let usable = view.stable.saturating_sub(active.saturating_sub(held));
                    stable = stable.saturating_add(usable);
                    if usable > 0 {
                        let open = view.stable.saturating_sub(active);
                        stable_identities.push((
                            row.key.clone(),
                            open,
                            usable.saturating_sub(open),
                        ));
                    }
                }
            }
            preview.capacity = preview.capacity.saturating_add(total);
            preview.active = preview.active.saturating_add(active);
            preview.eligible += 1;
            if !eligible {
                result.note(row, "at_capacity");
                result.waiting_possible |= active > 0;
                continue;
            }
            verified += 1;
            result.note(row, "available");
            result.normal.push(Choice {
                id: row.id.clone(),
                identity: row.key.clone(),
                model: real,
                group: row.group(),
                burst,
                last_resort: burst && !view.burst,
                trial,
                active,
                free: if unlimited {
                    usize::MAX
                } else {
                    free.max(usize::from(burst))
                },
                hot: is_claude && (view.watch || view.hot),
                near_handoff: is_claude
                    && req.route.prefer_long_shift
                    && self.active_policy().is_some_and(|c| {
                        view.deadline_ms.saturating_sub(now)
                            <= c.rotation.near_handoff_minutes.saturating_mul(60_000)
                    }),
                rarity: if is_claude { view.rarity } else { 0 },
                score: row.credit + jitter(),
            });
        }
        if gpt_eligible {
            let shared = self.policy.upstream.pool.stream_max_connections.max(1);
            preview.capacity = shared;
            preview.active = preview.active.max(shared.saturating_sub(self.shared.other));
        }
        preview.absent &= !uncertain;
        preview.reason = if verified > 0 {
            "available"
        } else if has_known && all_exhausted {
            "exhausted"
        } else if result.waiting_possible {
            "at_capacity"
        } else if uncertain {
            "catalog_unverified"
        } else if preview.absent {
            "model_unavailable"
        } else {
            "no_on_duty_capacity"
        }
        .into();
        result.preview = preview;
        result.normal.sort_unstable_by(Choice::order);
        result.targets.sort_unstable_by(Choice::order);
        if let Some(first) = result.normal.first() {
            result.preview.group = first.group;
            result.preview.model = first.model.clone();
        }
        if let Some((rule, map)) = rule {
            let cfg = self.configured().expect("configured rule");
            // D includes resting, depleted, and temporarily unavailable
            // identities. A partial request scope may not assert absence.
            let complete = self.inventory.iter().all(|(id, rec)| {
                !rec.info.enabled
                    || !self.manages(&rec.info.tags)
                    || !includes(&self.policy, &req.route, id, &rec.info.tags)
                    || req.ids.get(id) == Some(&rec.key)
            });
            if !complete {
                return Ok(result);
            }
            identities.sort_unstable();
            identities.dedup();
            // A denial removes this identity as a candidate, but might be
            // for a standby member or a seat already fully replaced. Only
            // the scoped, model-specific shift baseline proves a net loss.
            let loss = !identities.is_empty() && rotation.has_loss(&req.model, &identities);
            stable = stable.min(rotation.sustainable_capacity(&req.model, &identities));
            let target = local(&map.target_models[0]);
            let scope_version = fingerprint(&(
                if req.route.mapped_primary.is_some() {
                    req.route.permission_signature(&self.policy)
                } else {
                    req.auth
                },
                &identities,
                rule.name.as_str(),
                &rule.source_models,
                &map,
                rule.untagged_only,
            ));
            let mut proof = self
                .persistent
                .catalog
                .proof(&identities, &cfg.catalog, rule, now);
            let valid_scope = complete
                && (!mixed || rule.untagged_only)
                && !identities.is_empty()
                && !rows.iter().any(|r| {
                    req.authorized(self, r) && r.managed && r.reason == "duplicate_identity"
                });
            if !valid_scope || identities.iter().any(|key| self.reverify.contains(key)) {
                proof.status = ProofStatus::Unknown;
            }
            let group_status = proof.status;
            let mut model_status = ProofStatus::Unknown;
            let mut known_model = !rule.claude_wildcard();
            if rule.automatic && valid_scope && group_status != ProofStatus::Unknown {
                let exact = self.persistent.catalog.model_proof(
                    &identities,
                    &cfg.catalog,
                    rule,
                    now,
                    &req.model,
                );
                let explicit = !rule.claude_wildcard()
                    || req.route.mapped_primary.is_some()
                    || (background
                        && crosslane_kiro::catalog::mapped_claude_targets(
                            &self.policy.model_mapping,
                            context(&req.route),
                        )
                        .any(|m| equivalent(m, &req.model)))
                    || rule.selector.as_ref().is_some_and(|m| {
                        m.source_models
                            .iter()
                            .any(|id| !id.contains('*') && equivalent(id, &req.model))
                    })
                    || self
                        .policy
                        .api_key
                        .iter()
                        .find(|k| k.id.as_ref() == Some(&req.route.key))
                        .is_some_and(|k| {
                            k.allowed_models
                                .iter()
                                .any(|id| !id.contains('*') && equivalent(local(id), &req.model))
                        });
                known_model |= exact.seen_claude || explicit;
                model_status = exact.status;
                if group_status == ProofStatus::Present {
                    // Sibling positives cannot reopen a missing model's authority.
                    // An invented ID is never proof of a single-model outage.
                    proof = exact;
                    if proof.status != ProofStatus::Present && !proof.seen_claude && !explicit {
                        proof.status = ProofStatus::Unknown;
                        model_status = ProofStatus::Unknown;
                    }
                } else if !exact.seen_claude
                    && !explicit
                    && !crosslane_kiro::catalog::static_claude_ids()
                        .iter()
                        .any(|id| equivalent(id, &req.model))
                {
                    proof.status = ProofStatus::Unknown;
                }
            }
            let shared_failure = self.model_backoff(target, now).is_some();
            // After the last Claude identity is released, a model-wide
            // target cooldown leaves no candidates on either side. Keep
            // this retryable for a known source without making it visible
            // or authorizing a transfer.
            if shared_failure
                && result.preview.absent
                && known_model
                && proof.seen_claude
                && proof.status == ProofStatus::Absent
                && model_allowed(&self.policy, &req.route, target)
            {
                result.preview.reason = "shared_unavailable".into();
            }
            let waiting = self
                .queue
                .iter()
                .filter(|w| w.current(self))
                .map(|w| &w.request)
                .chain(
                    self.stream_waiting
                        .values()
                        .filter(|w| !w.route.root.expired() && w.valid(self)),
                );
            let mut pending = 0;
            let mut strict = 0;
            let mut counted = HashSet::new();
            for other in waiting {
                if other.branch == req.branch
                    || !req.demand_matches(other)
                    || self
                        .attempts
                        .values()
                        .any(|a| a.request.branch == other.branch)
                    || !counted.insert(other.branch)
                {
                    continue;
                }
                pending += 1;
                let r = &other.route;
                if !rule.partial.allows_request_class(&r.class)
                    || r.target.as_ref().is_none_or(|t| !equivalent(t, target))
                    || !r.root.can_transfer()
                    || r.retry
                    || r.auxiliary
                    || r.failover.as_ref() != Some(&rule.name)
                {
                    strict += 1;
                }
            }
            let current_already_counted = self
                .attempts
                .values()
                .any(|a| a.request.branch == req.branch);
            let fresh = usize::from(!background && !current_already_counted);
            let eligible = !background
                && valid_scope
                && req.route.transfer_blocked.is_none()
                && rule.approved_quality().is_some()
                && req
                    .route
                    .target
                    .as_deref()
                    .is_some_and(|m| equivalent(m, target))
                && rule.partial.allows_request_class(&req.route.class)
                && !req.route.auxiliary
                && !req.route.retry
                && req
                    .route
                    .root
                    .path_allowed(target, Some(AccountGroup::NonClaude), true, false);
            let demand = in_use + transferred + pending + fresh;
            let temporary = in_use.saturating_sub(same_ordinary);
            let deadlines =
                self.persistent
                    .catalog
                    .evidence_deadlines(&identities, &cfg.catalog, now);
            let next_catalog_check_ms = proof
                .pending_since_ms
                .map(|t| t.saturating_add(rule.absence_recheck_seconds.saturating_mul(1000)))
                .or_else(|| deadlines.map(|(_, refresh)| refresh));
            let input = TransferInput {
                background,
                attempt: req.attempt(""),
                rule: rule.name.clone(),
                // A changing catalog must not change the scope version or
                // reset another model's incident. Request::rule checks both
                // ends against the actual service/key for every model.
                authorized_sources: if rule.automatic && !rule.claude_wildcard() {
                    vec![req.model.clone()]
                } else if rule.claude_wildcard() {
                    Vec::new()
                } else {
                    rule.source_models
                        .iter()
                        .filter(|m| model_allowed(&self.policy, &req.route, m))
                        .cloned()
                        .collect()
                },
                target: target.to_owned(),
                scope_version,
                proof,
                group_status,
                model_status,
                valid_scope,
                known_model,
                verified_source,
                queued: pending,
                primary_sent,
                transfer_sent,
                primary_reserved: in_use - primary_sent,
                transfer_reserved: transferred - transfer_sent,
                burst_slots: result
                    .normal
                    .iter()
                    .filter(|r| r.burst && !r.last_resort)
                    .map(|r| r.free)
                    .sum(),
                next_catalog_check_ms,
                catalog_valid_until_ms: deadlines.map(|(expires, _)| expires),
                eligible,
                arrived_ms: req.route.root.arrived_ms,
                target_identities: target_ids,
                available_identities: global_targets,
                demand,
                capacity: total_ordinary,
                free: scope_available,
                stable_capacity: stable,
                stable_identities,
                pinned: in_use + strict,
                temporary,
                capacity_shortage: valid_scope
                    && verified_source
                    && demand.saturating_sub(temporary) > total_ordinary,
                member_loss: loss,
                local_vacancy: vacancy && loss,
                sustained_load: hot,
                frozen,
                last_loss_ms: if loss && continuous_loss {
                    rotation.last_loss_ms(&req.model)
                } else {
                    None
                },
                burst_ready: result.normal.iter().any(|r| r.burst && !r.last_resort),
                native_waiting: self.shared.native_waiting > 0,
                shared_blocked: self.shared.other == 0,
                shared_failure,
                source_faster: false,
                source_wait_ms: if scope_available > 0 {
                    Some(0)
                } else {
                    source_release_ms
                        .filter(|_| {
                            self.queue.iter().all(|w| {
                                w.request.branch == req.branch || w.request.route.root.expired()
                            })
                        })
                        .map(|at| at.saturating_sub(now))
                        .filter(|wait| {
                            req.route
                                .root
                                .remaining()
                                .is_some_and(|budget| *wait < budget.as_millis() as u64)
                        })
                },
            };
            result.transfer = Some(input);
        }
        Ok(result)
    }

    /// A catalog refresh can run in the task of an unrelated proxy request.
    /// Always evaluate each service and key with its own authorization and
    /// unlocked route, even when a task-local request budget exists.
    fn transfer_request(
        &self,
        rule: &FailoverConfig,
        service: &str,
        key: &str,
        model: &str,
    ) -> Request {
        let route = RouteRequest {
            service: service.into(),
            key: key.into(),
            source: model.into(),
            capacity_routing: rule.automatic,
            failover: Some(rule.name.clone()),
            root: super::RequestBudget::new(),
            ..Default::default()
        };
        Request::new(self, model, &route, None, &HashSet::new())
    }

    fn transfer_snapshot(
        &self,
        now: u64,
        rows: &Inventory,
        req: &Request,
    ) -> Option<TransferInput> {
        self.plan(req, rows, now, PlanMode::Background)
            .ok()?
            .transfer
    }

    pub(super) fn empty_start_ready(
        &self,
        now: u64,
        rows: &Inventory,
        rule: &FailoverConfig,
    ) -> bool {
        self.policy
            .proxy_service
            .iter()
            .filter(|s| s.enabled && rule.service_ids.contains(&s.id))
            .any(|service| {
                service
                    .api_key_ids
                    .iter()
                    .filter(|key| rule.api_key_ids.contains(key))
                    .any(|key| {
                        let allowed = self
                            .policy
                            .api_key
                            .iter()
                            .find(|k| k.id.as_ref() == Some(key))
                            .map_or(&[][..], |k| k.allowed_models.as_slice());
                        let scope = ModelMappingContext {
                            provider_id: "kiro",
                            service_id: Some(&service.id),
                            api_key_id: Some(key),
                            remaining_percent: None,
                        };
                        crosslane_kiro::catalog::activation_candidates(
                            &self.policy,
                            rule,
                            allowed,
                            scope,
                        )
                        .any(|model| {
                            let req = self.transfer_request(rule, &service.id, key, model);
                            self.transfer_snapshot(now, rows, &req)
                                .is_some_and(|input| {
                                    input.proof.status == ProofStatus::Absent
                                        && rows.iter().any(|row| {
                                            row.ready()
                                                && input.target_identities.contains(&row.key)
                                        })
                                })
                        })
                    })
            })
    }

    pub(super) fn refresh_transfers(&mut self, now: u64, rows: &Inventory) {
        let policy = Arc::clone(&self.policy);
        let Some(cfg) = policy.pool.untagged.as_ref() else {
            return;
        };
        for rule in cfg.claude.failover.iter().filter(|rule| rule.enabled) {
            let tracked = rule
                .automatic
                .then(|| self.persistent.failover.tracked_bindings(&rule.name));
            let mut refresh = |service: &str, key: &str, models: &[String]| {
                let bound = policy.proxy_service.iter().any(|s| {
                    s.id == service && s.enabled && s.api_key_ids.iter().any(|id| id == key)
                });
                let mut valid = false;
                for model in models {
                    let req = bound.then(|| self.transfer_request(rule, service, key, model));
                    if let Some(input) = req
                        .as_ref()
                        .and_then(|r| self.transfer_snapshot(now, rows, r))
                    {
                        valid = true;
                        if cfg.mode == UntaggedMode::Observe {
                            self.shadow_failover.simulate(cfg, now, &input);
                        } else {
                            self.persistent.failover.evaluate(cfg, now, &input);
                        }
                    } else if rule.automatic {
                        // A competing selector can hide a simultaneous ACL
                        // revocation. Check the displaced binding itself,
                        // including both model permissions, before tracking it.
                        let shadowed = req.is_some_and(|req| {
                            req.rule(self).is_some()
                                && crosslane_kiro::catalog::selected_failover(
                                    cfg,
                                    model,
                                    context(&req.route),
                                )
                                .is_some_and(|(winner, _)| {
                                    winner.automatic && winner.name != rule.name
                                })
                        });
                        self.persistent.failover.invalidate_binding(
                            now,
                            service,
                            key,
                            &rule.name,
                            Some(model),
                            shadowed,
                        );
                    }
                }
                if !valid && !rule.automatic {
                    self.persistent
                        .failover
                        .invalidate_scope(now, service, key, &rule.name);
                    self.shadow_failover
                        .invalidate_scope(now, service, key, &rule.name);
                }
            };
            if let Some(bindings) = tracked {
                for (service, key, models) in bindings {
                    refresh(&service, &key, &models);
                }
            } else {
                for service in &rule.service_ids {
                    for key in &rule.api_key_ids {
                        refresh(service, key, &rule.source_models);
                    }
                }
            }
        }
        self.check_fault_revision();
    }
}
