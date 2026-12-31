//! Evidence from Kiro's own catalog, never from client-visible aliases or cached defaults.
//!
//! Identity release and whole-scope absence are deliberately independent. A quick
//! second sweep may allow failover to existing non-Claude accounts. It cannot
//! turn yesterday's Claude accounts into unbounded non-Claude candidates.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crosslane_core::config::{AccountGroup, CatalogConfig, FailoverConfig};
use crosslane_core::model_policy::model_key;
use serde::{Deserialize, Serialize};

#[cfg(test)]
mod tests;

const MAX_ROUNDS: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSource {
    #[default]
    Unknown,
    Upstream,
    Static,
    Fallback,
    Invalid,
    Unauthorized,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogStatus {
    #[default]
    Unknown,
    Claude,
    NonClaude,
    /// An identity previously offered Claude or auto. It has not yet been released.
    Pending,
    /// An explicit, complete [] can prove absence but offers no models.
    Empty,
    Static,
    Stale,
    Unauthorized,
    Ambiguous,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelAccess {
    Allowed,
    Blocked,
    /// Only one ordinary slot can verify access after an upstream denial.
    Trial,
}

/// A sample belongs to one physical identity and one actual network fetch.
/// Coalesced callers share a sample, never an independent confirmation.
#[derive(Clone, Debug)]
pub struct CatalogSample {
    pub started_ms: u64,
    pub finished_ms: u64,
    pub source: CatalogSource,
    pub models: Vec<String>,
    pub round: Option<u64>,
}

impl CatalogSample {
    pub fn upstream(started_ms: u64, finished_ms: u64, models: Vec<String>) -> Self {
        Self {
            started_ms,
            finished_ms,
            source: CatalogSource::Upstream,
            models,
            round: Some(started_ms),
        }
    }

    pub fn in_round(mut self, id: u64) -> Self {
        self.round = Some(id);
        self
    }

    /// A scoped or manual refresh can revoke access but cannot renew a
    /// whole-scope proof, even if every user happens to refresh separately.
    pub fn scoped(mut self) -> Self {
        self.round = None;
        self
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CatalogView {
    pub group: Option<AccountGroup>,
    pub models: Vec<String>,
    pub blocked: Vec<String>,
    pub trials: Vec<String>,
    pub protected: bool,
    pub status: CatalogStatus,
    pub generation: u64,
    pub verified_at_ms: Option<u64>,
    pub valid_until_ms: Option<u64>,
    pub seen_claude: bool,
    pub source: CatalogSource,
    pub confirmations: usize,
    pub refresh_due: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProofStatus {
    #[default]
    Unknown,
    Present,
    Pending,
    Absent,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Proof {
    pub status: ProofStatus,
    pub scope_size: usize,
    pub confirmed: usize,
    /// Scheduling hint only. A mixed sweep cannot authorize a transfer.
    #[serde(skip)]
    pub pending_losses: usize,
    pub seen_claude: bool,
    pub first_positive_ms: Option<u64>,
    pub last_positive_ms: Option<u64>,
    pub started_ms: Option<u64>,
    pub finished_ms: Option<u64>,
    pub valid_until_ms: Option<u64>,
    /// Latest completed, still-fresh first round that a recheck can pair with.
    #[serde(default)]
    pub pending_since_ms: Option<u64>,
    /// A network interruption leaves the old proof valid until its current
    /// expiry, but it cannot be extended without two independent new rounds.
    #[serde(default)]
    pub renewal_due: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Catalog {
    #[serde(deserialize_with = "restore_entries")]
    entries: BTreeMap<String, Entry>,
}

const MAX_SEEN_MODELS: usize = 256;

fn restore_entries<'de, D>(deserializer: D) -> Result<BTreeMap<String, Entry>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut entries = BTreeMap::<String, Entry>::deserialize(deserializer)?;
    for entry in entries.values_mut() {
        if entry.seen_auto.is_none() {
            entry.upgrade_auto_evidence();
        }
        // Pre-v9 checkpoints did not retain exact-model negative rounds.
        // Seed only a trusted positive. Never reinterpret a group scan as
        // an extra completed model round after an upgrade.
        if let Some(snapshot) = entry
            .verified
            .as_ref()
            .filter(|v| v.status == CatalogStatus::Claude)
        {
            for id in snapshot
                .models
                .iter()
                .filter(|id| is_claude(id))
                .take(MAX_SEEN_MODELS)
            {
                let key = model_key(id);
                entry
                    .seen_models
                    .entry(key.clone())
                    .or_insert(snapshot.finished_ms);
                entry
                    .positive_since
                    .entry(key)
                    .or_insert(snapshot.finished_ms);
            }
        }
    }
    Ok(entries)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Entry {
    source: CatalogSource,
    generation: u64,
    last_started_ms: Option<u64>,
    last_finished_ms: Option<u64>,
    last_positive_ms: Option<u64>,
    first_positive_ms: Option<u64>,
    /// None on older checkpoints whose negatives did not exclude auto.
    /// This protects an identity without inventing a named Claude observation.
    #[serde(default)]
    seen_auto: Option<bool>,
    /// Display candidates during an outage only. Never used to prove
    /// availability, absence, or permission to select this account.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    last_claude_ids: Vec<String>,
    verified: Option<Verified>,
    release: Release,
    /// A network outage breaks an in-progress pair. A pair already complete
    /// remains usable only until its original deadline.
    interruption: u64,
    invalid: bool,
    negatives: VecDeque<Negative>,
    // One compact history per identity, never per client-supplied model.
    // A complete scan is negative for a model only if it started after
    // the last observation of that exact canonical ID.
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    scans: VecDeque<Negative>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    seen_models: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    positive_since: BTreeMap<String, u64>,
    generation_results: BTreeMap<String, GenerationResult>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct GenerationResult {
    last_success_ms: Option<u64>,
    denial_ms: Option<u64>,
    /// First continuously valid confirmation after a rejection. Subsequent
    /// identical scans can finish while a long trial is still streaming.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reverified_ms: Option<u64>,
    consecutive_denials: u32,
    retry_until_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Release {
    count: usize,
    first_ms: u64,
    #[serde(default)]
    first_valid_until_ms: u64,
    last_ms: u64,
    interval_ms: u64,
    required: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Verified {
    started_ms: u64,
    finished_ms: u64,
    valid_until_ms: u64,
    models: Vec<String>,
    status: CatalogStatus,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Negative {
    round: u64,
    interruption: u64,
    started_ms: u64,
    finished_ms: u64,
    valid_until_ms: u64,
}

fn millis(seconds: u64) -> u64 {
    seconds.saturating_mul(1_000)
}

fn expires_at(finished_ms: u64, cfg: &CatalogConfig) -> u64 {
    // Recompute this cap on reads as well as writes. An older checkpoint
    // may have admitted a longer TTL than the current safety boundary.
    finished_ms.saturating_add(millis(
        cfg.max_stale_seconds.min(CatalogConfig::MAX_STALE_SECONDS),
    ))
}

/// Only call this with the account's actual model ID. User-supplied aliases
/// and presentation prefixes are intentionally not catalog evidence.
pub fn is_claude(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.starts_with("claude-")
        || lower.starts_with("claude.")
        || lower.starts_with("claude_")
        || lower.starts_with("anthropic.claude")
}

/// Auto shares the account protection boundary, but is not a named
/// Claude model and cannot prove Claude availability or recovery.
pub fn is_claude_or_auto(model: &str) -> bool {
    model.eq_ignore_ascii_case("auto") || is_claude(model)
}

fn known_non_claude(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    !lower.contains("claude")
        && !lower.contains("anthropic")
        && [
            "gpt-",
            "glm-",
            "deepseek-",
            "minimax-",
            "qwen",
            "gemini-",
            "mistral-",
        ]
        .iter()
        .any(|prefix| lower.starts_with(prefix) && lower.len() > prefix.len())
}

/// Classify a complete upstream snapshot without applying absence history.
pub fn classify(models: &[String]) -> CatalogStatus {
    if models.is_empty() {
        CatalogStatus::Empty
    } else if models.iter().any(|model| is_claude(model)) {
        CatalogStatus::Claude
    } else if models.iter().all(|model| known_non_claude(model)) {
        CatalogStatus::NonClaude
    } else {
        // An unfamiliar family might be a new spelling of Claude. It cannot
        // confer unlimited admission or contribute to an absence proof.
        CatalogStatus::Ambiguous
    }
}

impl Verified {
    fn deadline(&self, cfg: &CatalogConfig) -> u64 {
        self.valid_until_ms.min(expires_at(self.finished_ms, cfg))
    }

    fn fresh(&self, cfg: &CatalogConfig, now_ms: u64) -> bool {
        self.finished_ms <= now_ms && now_ms < self.deadline(cfg)
    }
}

impl Release {
    fn compatible(&self, cfg: &CatalogConfig) -> bool {
        // Shortening the gap must not quarantine already confirmed GPT
        // accounts. A stricter gap or a different count needs new evidence.
        self.interval_ms >= millis(cfg.confirmation_interval_seconds)
            && self.required == cfg.absence_confirmations
    }

    fn observe(&mut self, cfg: &CatalogConfig, sample: &CatalogSample) {
        let interval_ms = millis(cfg.confirmation_interval_seconds);
        if !self.compatible(cfg)
            || self.count == 0
            || (self.count < self.required
                && sample.finished_ms
                    >= self
                        .first_valid_until_ms
                        .min(expires_at(self.first_ms, cfg)))
        {
            *self = Self {
                count: 1,
                first_ms: sample.finished_ms,
                first_valid_until_ms: expires_at(sample.finished_ms, cfg),
                last_ms: sample.finished_ms,
                interval_ms,
                required: cfg.absence_confirmations,
            };
        } else if self.count < self.required
            && sample.started_ms >= self.last_ms.saturating_add(interval_ms)
        {
            // This observation may only satisfy the new, shorter gap.
            self.interval_ms = interval_ms;
            self.count += 1;
            self.last_ms = sample.finished_ms;
        }
    }
}

impl Entry {
    fn observe_model(&mut self, key: String, at: u64) {
        if !self.seen_models.contains_key(&key) && self.seen_models.len() >= MAX_SEEN_MODELS {
            if let Some(old) = self
                .seen_models
                .iter()
                .min_by_key(|(_, t)| **t)
                .map(|(m, _)| m.clone())
            {
                self.seen_models.remove(&old);
            }
            // Forgetting a positive invalidates the scan history it fenced.
            self.scans.clear();
        }
        self.seen_models
            .entry(key)
            .and_modify(|v| *v = (*v).max(at))
            .or_insert(at);
    }

    fn requires_confirmation(&self) -> bool {
        self.last_positive_ms.is_some() || self.seen_auto == Some(true)
    }

    fn upgrade_auto_evidence(&mut self) {
        // Only the latest complete scan kept actual model IDs. Older
        // nonempty negatives might have contained auto alongside GPT.
        // A checkpoint of repeated explicit [] is already unambiguous.
        let saw_auto = self.verified.as_ref().is_some_and(|snapshot| {
            snapshot
                .models
                .iter()
                .any(|model| model.eq_ignore_ascii_case("auto"))
        }) || self
            .generation_results
            .get("auto")
            .is_some_and(|r| r.last_success_ms.is_some());
        self.seen_auto = Some(saw_auto);
        let protect = self.requires_confirmation();
        let Some(snapshot) = self.verified.as_mut() else {
            return;
        };
        let status = classify(&snapshot.models);
        if status == CatalogStatus::Ambiguous {
            snapshot.status = status;
            self.negatives.clear();
            self.release = Release::default();
            for result in self.generation_results.values_mut() {
                result.reverified_ms = None;
            }
        } else if status == CatalogStatus::NonClaude {
            self.negatives.retain(|sample| {
                sample.started_ms == snapshot.started_ms
                    && sample.finished_ms == snapshot.finished_ms
            });
            if protect && self.release.count > 0 {
                self.release.count = 1;
                self.release.first_ms = snapshot.finished_ms;
                self.release.last_ms = snapshot.finished_ms;
                self.release.first_valid_until_ms = snapshot.valid_until_ms;
            }
        }
    }

    fn status(&self, cfg: &CatalogConfig, now_ms: u64) -> CatalogStatus {
        let Some(snapshot) = &self.verified else {
            return match self.source {
                CatalogSource::Static => CatalogStatus::Static,
                CatalogSource::Unauthorized => CatalogStatus::Unauthorized,
                _ => CatalogStatus::Unknown,
            };
        };
        if !snapshot.fresh(cfg, now_ms) {
            return CatalogStatus::Stale;
        }
        if snapshot.status == CatalogStatus::NonClaude
            && self.requires_confirmation()
            && (!self.release.compatible(cfg) || self.release.count < cfg.absence_confirmations)
        {
            return CatalogStatus::Pending;
        }
        snapshot.status
    }

    fn model_access(&self, model: &str, cfg: &CatalogConfig, now_ms: u64) -> ModelAccess {
        if !matches!(
            self.status(cfg, now_ms),
            CatalogStatus::Claude | CatalogStatus::NonClaude
        ) {
            return ModelAccess::Blocked;
        }
        let Some(snapshot) = self.verified.as_ref().filter(|snapshot| {
            snapshot
                .models
                .iter()
                .any(|id| id.eq_ignore_ascii_case(model))
        }) else {
            return ModelAccess::Blocked;
        };
        if !self.generation_results.is_empty() {
            if let Some(result) = self.generation_results.get(&model_key(model)) {
                if let Some(denial) = result.denial_ms {
                    return if snapshot.started_ms > denial && now_ms >= result.retry_until_ms {
                        ModelAccess::Trial
                    } else {
                        ModelAccess::Blocked
                    };
                }
            }
        }
        ModelAccess::Allowed
    }

    fn clear_evidence(&mut self) {
        self.verified = None;
        self.last_claude_ids.clear();
        self.scans.clear();
        self.seen_models.clear();
        self.positive_since.clear();
        self.negatives.clear();
        self.release = Release::default();
        self.first_positive_ms = None;
        for result in self.generation_results.values_mut() {
            result.reverified_ms = None;
        }
    }

    fn remember(rounds: &mut VecDeque<Negative>, observation: Negative) {
        if rounds.iter().any(|old| old.round == observation.round) {
            return;
        }
        if rounds.len() >= MAX_ROUNDS {
            // A service may refresh much faster than the required proof gap.
            // Preserve the oldest usable anchor plus the most recent scans
            // while thinning densely spaced intermediate observations.
            let remove = if rounds[0].valid_until_ms <= observation.finished_ms
                || rounds[0].interruption != observation.interruption
            {
                0
            } else {
                (1..rounds.len() - 1)
                    .min_by_key(|&i| rounds[i + 1].round.abs_diff(rounds[i - 1].round))
                    .unwrap_or(0)
            };
            rounds.remove(remove);
        }
        rounds.push_back(observation);
    }

    fn apply(&mut self, cfg: &CatalogConfig, sample: CatalogSample) {
        self.source = sample.source;
        self.last_started_ms = Some(sample.started_ms);
        self.last_finished_ms = Some(sample.finished_ms);
        match sample.source {
            CatalogSource::Upstream => {}
            CatalogSource::Fallback => {
                self.interruption = self.interruption.saturating_add(1);
                return;
            }
            CatalogSource::Invalid => {
                // Incomplete pagination cannot prove absence. The last trusted
                // individual snapshot can still serve within its own TTL.
                self.negatives.clear();
                self.scans.clear();
                self.invalid = true;
                return;
            }
            CatalogSource::Unknown | CatalogSource::Static | CatalogSource::Unauthorized => {
                self.clear_evidence();
                return;
            }
        }
        if !self
            .verified
            .as_ref()
            .is_some_and(|snapshot| snapshot.fresh(cfg, sample.finished_ms))
        {
            self.clear_evidence();
        }
        let deadline = expires_at(sample.finished_ms, cfg);
        let status = classify(&sample.models);
        *self.seen_auto.get_or_insert(false) |= sample
            .models
            .iter()
            .any(|model| model.eq_ignore_ascii_case("auto"));
        for (model, record) in &mut self.generation_results {
            let Some(denied) = record.denial_ms else {
                continue;
            };
            if sample.started_ms > denied
                && matches!(status, CatalogStatus::Claude | CatalogStatus::NonClaude)
                && sample.models.iter().any(|id| model_key(id) == *model)
            {
                record.reverified_ms.get_or_insert(sample.finished_ms);
            } else {
                record.reverified_ms = None;
            }
        }
        self.invalid = false;
        // An empty directory must be independently repeated. In particular,
        // an older GPT-only success cannot corroborate a new explicit [].
        if self.verified.as_ref().is_some_and(|previous| {
            (previous.status == CatalogStatus::Empty) != (status == CatalogStatus::Empty)
        }) {
            self.negatives.clear();
            self.scans.clear();
        }
        self.positive_since.retain(|key, _| {
            status == CatalogStatus::Claude && sample.models.iter().any(|id| model_key(id) == *key)
        });
        let mut complete_model_scan = true;
        if status == CatalogStatus::Claude {
            let current: Vec<_> = sample
                .models
                .iter()
                .filter(|id| is_claude(id))
                .take(MAX_SEEN_MODELS + 1)
                .collect();
            if current.len() > MAX_SEEN_MODELS {
                // Never count a truncated scan as evidence of absence.
                self.scans.clear();
                complete_model_scan = false;
            }
            for id in current.iter().take(MAX_SEEN_MODELS) {
                let key = model_key(id);
                self.positive_since
                    .entry(key.clone())
                    .or_insert(sample.finished_ms);
                self.observe_model(key, sample.finished_ms);
            }
            // Keep recently verified siblings discoverable while one of them
            // is temporarily missing. Authorization is checked at listing time.
            self.last_claude_ids
                .retain(|id| self.seen_models.contains_key(&model_key(id)));
            for id in current.into_iter().take(MAX_SEEN_MODELS) {
                if !self
                    .last_claude_ids
                    .iter()
                    .any(|old| model_key(old) == model_key(id))
                {
                    self.last_claude_ids.push(id.clone());
                }
            }
            self.last_claude_ids.truncate(MAX_SEEN_MODELS);
            self.last_positive_ms = Some(sample.finished_ms);
            self.first_positive_ms.get_or_insert(sample.finished_ms);
        } else {
            self.first_positive_ms = None;
        }
        if status == CatalogStatus::NonClaude && self.requires_confirmation() {
            self.release.observe(cfg, &sample);
        } else {
            self.release = Release::default();
        }
        if matches!(status, CatalogStatus::NonClaude | CatalogStatus::Empty) {
            if let Some(round) = sample.round {
                Self::remember(
                    &mut self.negatives,
                    Negative {
                        round,
                        interruption: self.interruption,
                        started_ms: sample.started_ms,
                        finished_ms: sample.finished_ms,
                        valid_until_ms: deadline,
                    },
                );
            }
        } else {
            self.negatives.clear();
        }
        if complete_model_scan
            && matches!(
                status,
                CatalogStatus::Claude | CatalogStatus::NonClaude | CatalogStatus::Empty
            )
        {
            if let Some(round) = sample.round {
                Self::remember(
                    &mut self.scans,
                    Negative {
                        round,
                        interruption: self.interruption,
                        started_ms: sample.started_ms,
                        finished_ms: sample.finished_ms,
                        valid_until_ms: deadline,
                    },
                );
            }
        } else {
            self.scans.clear();
        }
        self.verified = Some(Verified {
            started_ms: sample.started_ms,
            finished_ms: sample.finished_ms,
            valid_until_ms: deadline,
            models: sample.models,
            status,
        });
    }
}

impl Catalog {
    pub(crate) fn last_claude_ids(&self, id: &str) -> &[String] {
        self.entries
            .get(id)
            .map_or(&[], |entry| &entry.last_claude_ids)
    }

    /// Returns false for out-of-order results, replays or invalid timestamps.
    /// The caller must additionally check the account and credential generation.
    pub fn record(&mut self, id: &str, cfg: &CatalogConfig, mut sample: CatalogSample) -> bool {
        if id.is_empty() || sample.finished_ms < sample.started_ms {
            return false;
        }
        let entry = self.entries.entry(id.to_owned()).or_default();
        if entry
            .last_started_ms
            .is_some_and(|start| sample.started_ms <= start)
            || entry
                .last_finished_ms
                .is_some_and(|finish| sample.started_ms < finish)
        {
            return false;
        }
        if sample.models.iter().any(|model| model.trim().is_empty()) {
            sample.source = CatalogSource::Invalid;
        }
        sample.models.sort_unstable();
        sample.models.dedup();
        let now = sample.finished_ms;
        let status = entry.status(cfg, now);
        let changed = sample.source == CatalogSource::Upstream
            && entry
                .verified
                .as_ref()
                .is_none_or(|old| old.models != sample.models);
        entry.apply(cfg, sample);
        if changed || status != entry.status(cfg, now) {
            entry.generation = entry.generation.saturating_add(1);
        }
        true
    }

    /// Revoke the old scope without forgetting that this identity has had
    /// Claude in the past. Late results cannot cross the invalidation fence.
    pub fn invalidate(&mut self, id: &str, now_ms: u64) {
        let entry = self.entries.entry(id.to_owned()).or_default();
        entry.clear_evidence();
        entry.source = CatalogSource::Unknown;
        entry.last_started_ms = entry.last_started_ms.max(Some(now_ms));
        entry.last_finished_ms = entry.last_finished_ms.max(Some(now_ms));
        entry.generation = entry.generation.saturating_add(1);
    }

    /// The pool resolved its fallback identity to a stable upstream identity.
    /// Conflicting histories can only be merged in the restrictive direction.
    pub fn migrate(&mut self, old: &str, new: &str) {
        if old == new {
            return;
        }
        let Some(mut previous) = self.entries.remove(old) else {
            return;
        };
        if let Some(current) = self.entries.remove(new) {
            previous.clear_evidence();
            previous.source = CatalogSource::Unknown;
            previous.last_positive_ms = previous.last_positive_ms.max(current.last_positive_ms);
            previous.seen_auto = previous.seen_auto.max(current.seen_auto);
            previous.last_started_ms = previous.last_started_ms.max(current.last_started_ms);
            previous.last_finished_ms = previous.last_finished_ms.max(current.last_finished_ms);
            previous.generation = previous.generation.max(current.generation);
            for (model, record) in current.generation_results {
                let other = previous.generation_results.entry(model).or_default();
                other.last_success_ms = other.last_success_ms.max(record.last_success_ms);
                other.denial_ms = other.denial_ms.max(record.denial_ms);
                other.retry_until_ms = other.retry_until_ms.max(record.retry_until_ms);
                other.consecutive_denials =
                    other.consecutive_denials.max(record.consecutive_denials);
            }
        }
        previous.generation = previous.generation.saturating_add(1);
        self.entries.insert(new.to_owned(), previous);
    }

    pub fn view(&self, id: &str, cfg: &CatalogConfig, now_ms: u64) -> CatalogView {
        let Some(entry) = self.entries.get(id) else {
            return CatalogView {
                refresh_due: true,
                ..CatalogView::default()
            };
        };
        let status = entry.status(cfg, now_ms);
        let snapshot = entry.verified.as_ref();
        let verified_at_ms = snapshot.map(|item| item.finished_ms);
        let seen_claude = entry.last_positive_ms.is_some();
        let mut view = CatalogView {
            group: match status {
                CatalogStatus::Claude => Some(AccountGroup::Claude),
                CatalogStatus::NonClaude => Some(AccountGroup::NonClaude),
                _ => None,
            },
            protected: entry.requires_confirmation() && status != CatalogStatus::NonClaude,
            status,
            generation: entry.generation,
            verified_at_ms,
            valid_until_ms: snapshot.map(|item| item.deadline(cfg)),
            seen_claude,
            source: entry.source,
            confirmations: entry.release.count,
            refresh_due: verified_at_ms
                .is_none_or(|at| now_ms >= at.saturating_add(millis(cfg.refresh_seconds)))
                || entry.source != CatalogSource::Upstream
                || status == CatalogStatus::Stale
                || (status == CatalogStatus::Pending
                    && now_ms
                        >= entry
                            .release
                            .last_ms
                            .saturating_add(millis(cfg.confirmation_interval_seconds))),
            ..CatalogView::default()
        };
        if let Some(snapshot) = snapshot.filter(|snap| snap.fresh(cfg, now_ms)) {
            view.models.clone_from(&snapshot.models);
            for (model, result) in &entry.generation_results {
                let Some(denial) = result.denial_ms else {
                    continue;
                };
                if snapshot.started_ms <= denial {
                    view.refresh_due = true;
                }
                // Preserve the upstream IDs. A cosmetic spelling change
                // must not bypass the same model's outstanding denial.
                for id in view.models.iter().filter(|id| model_key(id) == *model) {
                    match entry.model_access(id, cfg, now_ms) {
                        ModelAccess::Blocked => view.blocked.push(id.clone()),
                        ModelAccess::Trial => view.trials.push(id.clone()),
                        ModelAccess::Allowed => {}
                    }
                }
            }
        }
        view
    }

    pub fn model_access(
        &self,
        id: &str,
        model: &str,
        cfg: &CatalogConfig,
        now_ms: u64,
    ) -> ModelAccess {
        self.entries.get(id).map_or(ModelAccess::Blocked, |entry| {
            entry.model_access(model, cfg, now_ms)
        })
    }

    /// Losing a catalog, or removing a model from it, cannot turn an actual
    /// generation rejection into a successful recovery. Keep the canonical
    /// key across model spelling changes until model_success verifies it.
    pub(crate) fn unresolved_denials(&self, id: &str) -> impl Iterator<Item = &String> {
        self.entries
            .get(id)
            .into_iter()
            .flat_map(|entry| &entry.generation_results)
            .filter_map(|(model, result)| result.denial_ms.map(|_| model))
    }

    pub fn reject_model(&mut self, id: &str, model: &str, now_ms: u64, retry_until_ms: u64) {
        let entry = self.entries.entry(id.to_owned()).or_default();
        let record = entry
            .generation_results
            .entry(model_key(model))
            .or_default();
        if record.denial_ms.is_none_or(|prior| now_ms > prior) {
            record.denial_ms = Some(now_ms);
            record.reverified_ms = None;
            record.consecutive_denials = record.consecutive_denials.saturating_add(1);
            entry.generation = entry.generation.saturating_add(1);
        }
        record.retry_until_ms = record.retry_until_ms.max(retry_until_ms);
    }

    pub fn model_success(&mut self, id: &str, model: &str, started_ms: u64, now_ms: u64) {
        let Some(entry) = self.entries.get_mut(id) else {
            return;
        };
        if started_ms > now_ms {
            return;
        }
        // A response from a long stream submitted *before* a negative scan
        // cannot contradict it. A new real success requires new evidence.
        let auto = model.eq_ignore_ascii_case("auto");
        if is_claude_or_auto(model)
            && entry.verified.as_ref().is_some_and(|snapshot| {
                snapshot.finished_ms < started_ms
                    && if auto {
                        matches!(
                            snapshot.status,
                            CatalogStatus::NonClaude | CatalogStatus::Empty
                        )
                    } else {
                        snapshot.status != CatalogStatus::Claude
                    }
            })
        {
            self.invalidate(id, now_ms);
            let entry = self.entries.get_mut(id).unwrap();
            if auto {
                entry.seen_auto = Some(true);
            } else {
                entry.last_positive_ms = Some(now_ms);
            }
            return;
        }
        let key = model_key(model);
        let record = entry.generation_results.entry(key).or_default();
        if let Some(denial) = record.denial_ms {
            if started_ms <= denial
                || started_ms < record.retry_until_ms
                || !entry.verified.as_ref().is_some_and(|snapshot| {
                    snapshot.started_ms > denial
                        && record.reverified_ms.unwrap_or(snapshot.finished_ms) <= started_ms
                        && snapshot
                            .models
                            .iter()
                            .any(|id| id.eq_ignore_ascii_case(model))
                })
            {
                return;
            }
            record.consecutive_denials = 0;
            record.denial_ms = None;
            record.reverified_ms = None;
            record.retry_until_ms = 0;
            entry.generation = entry.generation.saturating_add(1);
        }
        record.last_success_ms = Some(now_ms);
        if is_claude(model) {
            entry.observe_model(model_key(model), now_ms);
        }
    }

    /// D is the complete authorization set, *before* filtering on quota,
    /// eligibility, on-duty seats or whether an identity offers the request.
    /// A changed authorization generation is fenced by the failover controller.
    pub fn proof(
        &self,
        identities: &[String],
        cfg: &CatalogConfig,
        rule: &FailoverConfig,
        now_ms: u64,
    ) -> Proof {
        self.collect_proof(identities, cfg, rule, now_ms, None)
    }

    pub(crate) fn evidence_deadlines(
        &self,
        ids: &[String],
        cfg: &CatalogConfig,
        now: u64,
    ) -> Option<(u64, u64)> {
        // A partial inventory cannot establish freshness of the whole scope.
        let mut expiry = u64::MAX;
        let mut refresh = u64::MAX;
        for id in ids {
            let entry = self.entries.get(id)?;
            if entry.invalid || entry.source != CatalogSource::Upstream {
                return None;
            }
            let scan = entry.verified.as_ref().filter(|s| s.fresh(cfg, now))?;
            expiry = expiry.min(scan.deadline(cfg));
            refresh = refresh.min(scan.finished_ms.saturating_add(millis(cfg.refresh_seconds)));
        }
        (!ids.is_empty()).then_some((expiry, refresh))
    }

    pub(crate) fn model_proof(
        &self,
        identities: &[String],
        cfg: &CatalogConfig,
        rule: &FailoverConfig,
        now_ms: u64,
        model: &str,
    ) -> Proof {
        self.collect_proof(identities, cfg, rule, now_ms, Some(&model_key(model)))
    }

    fn collect_proof(
        &self,
        identities: &[String],
        cfg: &CatalogConfig,
        rule: &FailoverConfig,
        now_ms: u64,
        model: Option<&str>,
    ) -> Proof {
        let ids = identities.iter().collect::<BTreeSet<_>>();
        let mut proof = Proof {
            scope_size: ids.len(),
            ..Proof::default()
        };
        let mut members = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(entry) = self.entries.get(id) else {
                continue;
            };
            let last = match model {
                Some(key) => entry.seen_models.get(key).copied(),
                None => entry.last_positive_ms,
            };
            proof.last_positive_ms = proof.last_positive_ms.max(last);
            let status = entry.status(cfg, now_ms);
            if status == CatalogStatus::Pending
                && last.is_some()
                && entry.source == CatalogSource::Upstream
            {
                proof.pending_losses += 1;
            }
            let offered = model.is_none_or(|key| {
                entry
                    .verified
                    .as_ref()
                    .is_some_and(|v| v.models.iter().any(|id| model_key(id) == key))
            });
            if status == CatalogStatus::Claude && offered {
                proof.status = ProofStatus::Present;
                if let Some(first) = if let Some(key) = model {
                    entry.positive_since.get(key).copied()
                } else {
                    entry.first_positive_ms
                } {
                    proof.first_positive_ms =
                        Some(proof.first_positive_ms.unwrap_or(first).min(first));
                }
            }
            if matches!(
                status,
                CatalogStatus::Claude
                    | CatalogStatus::NonClaude
                    | CatalogStatus::Pending
                    | CatalogStatus::Empty
            ) && !entry.invalid
                && (model.is_none() || entry.source == CatalogSource::Upstream)
            {
                proof.confirmed += 1;
                members.push(entry);
            }
        }
        proof.seen_claude = proof.last_positive_ms.is_some();
        if proof.status == ProofStatus::Present
            || proof.scope_size == 0
            || proof.confirmed != proof.scope_size
        {
            return proof;
        }
        proof.status = ProofStatus::Pending;

        // Intersect actual scan IDs. A fast account can already be in the
        // third round while the slowest is still completing the second.
        // Reading only the latest observations would either splice scans or
        // momentarily retract a valid proof on every regular refresh.
        let max_span = millis(rule.max_round_seconds);
        let gap = millis(rule.absence_recheck_seconds);
        let anchor = members[0];
        let mut rounds = Vec::new();
        let by_model = model.is_some();
        for candidate in anchor.history(by_model).iter().rev() {
            let Some(round) = Round::collect(&members, candidate.round, cfg, by_model) else {
                continue;
            };
            if round.finished_ms > now_ms
                || round.finished_ms.saturating_sub(round.started_ms) > max_span
                || proof
                    .last_positive_ms
                    // The model history includes positive rounds too. A
                    // zero-duration positive must not be counted as the
                    // first negative when both timestamps have the same ms.
                    .is_some_and(|last| {
                        last > round.started_ms || (by_model && last == round.started_ms)
                    })
            {
                continue;
            }
            if now_ms < round.valid_until_ms
                && members
                    .iter()
                    .map(|member| member.interruption)
                    .eq(round.interruptions.iter().copied())
            {
                proof.pending_since_ms.get_or_insert(round.finished_ms);
            }
            rounds.push(round);
        }
        for (index, later) in rounds.iter().enumerate() {
            if later.valid_until_ms <= now_ms {
                continue;
            }
            for earlier in &rounds[index + 1..] {
                if earlier.valid_until_ms <= later.finished_ms
                    || earlier.finished_ms.saturating_add(gap) > later.started_ms
                    || earlier.interruptions != later.interruptions
                {
                    continue;
                }
                proof.status = ProofStatus::Absent;
                proof.renewal_due = members
                    .iter()
                    .map(|member| member.interruption)
                    .ne(later.interruptions.iter().copied());
                if !proof.renewal_due {
                    proof.pending_since_ms = None;
                }
                proof.started_ms = Some(earlier.started_ms);
                proof.finished_ms = Some(later.finished_ms);
                proof.valid_until_ms = Some(later.valid_until_ms);
                return proof;
            }
        }
        proof
    }
}

impl Entry {
    fn history(&self, by_model: bool) -> &VecDeque<Negative> {
        if by_model {
            &self.scans
        } else {
            &self.negatives
        }
    }
}

struct Round {
    started_ms: u64,
    finished_ms: u64,
    valid_until_ms: u64,
    interruptions: Vec<u64>,
}

impl Round {
    fn collect(
        members: &[&Entry],
        round_id: u64,
        cfg: &CatalogConfig,
        by_model: bool,
    ) -> Option<Self> {
        let mut round = Self {
            started_ms: u64::MAX,
            finished_ms: 0,
            valid_until_ms: u64::MAX,
            interruptions: Vec::with_capacity(members.len()),
        };
        for member in members {
            let observation = member
                .history(by_model)
                .iter()
                .find(|item| item.round == round_id)?;
            round.started_ms = round.started_ms.min(observation.started_ms);
            round.finished_ms = round.finished_ms.max(observation.finished_ms);
            round.valid_until_ms = round
                .valid_until_ms
                .min(observation.valid_until_ms)
                .min(expires_at(observation.finished_ms, cfg));
            round.interruptions.push(observation.interruption);
        }
        Some(round)
    }
}
