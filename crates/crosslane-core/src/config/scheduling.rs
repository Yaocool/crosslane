//! Opt-in Kiro scheduling and transfer policy. Nested tables reject unknown
//! keys so that misspelled safety limits cannot silently enable routing.
use super::{Config, ConfigError};
use serde::{Deserialize, Serialize};

mod capacity;
mod routing;
pub use capacity::CapacityFailoverConfig;
pub use routing::{RoutingNotice, RoutingNoticeKind};
mod shorthand;
mod validation;
pub use shorthand::expanded_scheduling_fields;
pub(super) use shorthand::read_policy;

/// Maximum configurable sample threshold for transfer quality and fast-failure checks.
pub const MAX_TRANSFER_SAMPLES: usize = 4096;

/// Attempts and overloads retained per model in the adaptive slow window.
pub const MAX_ADAPTIVE_SAMPLES: usize = 8192;

pub(super) fn validate(config: &Config) -> Result<(), ConfigError> {
    validation::validate(config)
}

/// Keep unrelated extension fields on legacy mappings compatible. A typo
/// on a grouped route could silently turn it into a global, all-day alias.
pub(super) fn read_mappings<'de, D>(
    deserializer: D,
) -> Result<Vec<super::ModelMappingRule>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{Error, IgnoredAny};
    use std::collections::BTreeMap;

    #[derive(Deserialize)]
    struct Schedule {
        #[serde(flatten)]
        value: super::ModelMappingSchedule,
        #[serde(flatten)]
        extra: BTreeMap<String, IgnoredAny>,
    }

    #[derive(Deserialize)]
    struct Mapping {
        schedule: Option<Schedule>,
        #[serde(flatten)]
        value: super::ModelMappingRule,
        #[serde(flatten)]
        extra: BTreeMap<String, IgnoredAny>,
    }

    let mappings = Vec::<Mapping>::deserialize(deserializer)?;
    let mut rules = Vec::with_capacity(mappings.len());
    for (index, input) in mappings.into_iter().enumerate() {
        let mut rule = input.value;
        let grouped = rule.target_account_group.is_some()
            || matches!(rule.kind.as_str(), "direct" | "fallback");
        if let Some(key) = input.extra.keys().find(|key| {
            let normalized = key.to_ascii_lowercase().replace(['-', '_'], "");
            grouped
                || normalized.starts_with("targetaccount")
                || normalized.contains("accountgroup")
                || normalized == "targetgroup"
        }) {
            return Err(D::Error::custom(format!(
                "unknown field model_mapping.{index}.{key}, use target_account_group = \"claude\" or \"non_claude\" for Kiro account groups"
            )));
        }
        if let Some(schedule) = input.schedule {
            if let Some(key) = schedule.extra.keys().next().filter(|_| grouped) {
                return Err(D::Error::custom(format!(
                    "unknown field model_mapping.{index}.schedule.{key} on grouped route"
                )));
            }
            rule.schedule = Some(schedule.value);
        }
        rules.push(rule);
    }
    Ok(rules)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountGroup {
    Claude,
    NonClaude,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UntaggedStrategy {
    #[default]
    Rotating,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UntaggedMode {
    #[default]
    Observe,
    Enforce,
    Hold,
}

/// Scheduling membership never grants a service access to an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchedulingScope {
    #[default]
    Untagged,
    All,
    Selected,
}

impl SchedulingScope {
    fn legacy(&self) -> bool {
        *self == Self::Untagged
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RotationHandoff {
    #[default]
    Staggered,
    Batch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RotationSelection {
    #[default]
    FairRandom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShortagePolicy {
    Strict,
    #[default]
    Adaptive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SizeMode {
    #[default]
    Auto,
    Fixed,
    Ratio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdaptiveMode {
    #[default]
    Auto,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SustainedLoadMode {
    #[default]
    Soft,
    Observe,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailoverWhen {
    #[default]
    Never,
    ClaudeGroupEmpty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartialMode {
    #[default]
    Off,
    Observe,
    Overflow,
    Adaptive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartialTrigger {
    MemberLoss,
    SustainedLoad,
    DemandSpike,
    CapacityShortage,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UntaggedConfig {
    #[serde(skip_serializing_if = "SchedulingScope::legacy")]
    pub scope: SchedulingScope,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// A short-form preference without any approved routes. It has no
    /// routing authority. With rules present the parser expands it into them.
    #[serde(rename = "failover", skip_serializing_if = "Option::is_none")]
    pub failover_preset: Option<PartialMode>,
    pub strategy: UntaggedStrategy,
    pub mode: UntaggedMode,
    pub rotation: RotationConfig,
    pub claude: ClaudeConfig,
    pub shared: SharedConfig,
    pub non_claude: NonClaudeConfig,
    pub catalog: CatalogConfig,
    /// A single budget per actual transfer destination across all services and aliases.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub transfer_target: Vec<TransferTargetConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RotationConfig {
    pub active_minutes: u64,
    pub rest_minutes: u64,
    pub handoff: RotationHandoff,
    pub batch_interval_minutes: u64,
    pub prepare_minutes: u64,
    pub near_handoff_minutes: u64,
    pub drain_budget_minutes: u64,
    pub reserve_ratio: f64,
    pub selection: RotationSelection,
    pub shortage_policy: ShortagePolicy,
    /// Applies only to new duties during an adaptive shortage.
    #[serde(skip_serializing_if = "default_emergency_ratio")]
    pub emergency_active_ratio: f64,
    #[serde(skip_serializing_if = "default_emergency_rest")]
    pub emergency_rest_minutes: u64,
    /// Higher emergency staffing and shorter new rests are independent of extension.
    /// Always serialize both switches so an explicit opt-out survives a reload.
    pub prefer_continuity: bool,
    #[serde(skip_serializing_if = "default_min_emergency_rest")]
    pub min_emergency_rest_minutes: u64,
    /// A single bounded grace period, measured from the original cutoff.
    pub allow_shift_extension: bool,
    pub max_shift_extension_minutes: u64,
    pub check_interval_seconds: u64,
    pub pause_recheck_seconds: u64,
}

impl Default for RotationConfig {
    fn default() -> Self {
        Self {
            active_minutes: 60,
            rest_minutes: 30,
            handoff: RotationHandoff::default(),
            batch_interval_minutes: 10,
            prepare_minutes: 5,
            near_handoff_minutes: 5,
            drain_budget_minutes: 15,
            reserve_ratio: 0.1,
            selection: RotationSelection::default(),
            shortage_policy: ShortagePolicy::default(),
            emergency_active_ratio: 0.80,
            emergency_rest_minutes: 15,
            prefer_continuity: true,
            min_emergency_rest_minutes: 5,
            allow_shift_extension: true,
            max_shift_extension_minutes: 15,
            check_interval_seconds: 30,
            pause_recheck_seconds: 15,
        }
    }
}

fn default_emergency_ratio(v: &f64) -> bool {
    *v == RotationConfig::default().emergency_active_ratio
}

fn default_emergency_rest(v: &u64) -> bool {
    *v == RotationConfig::default().emergency_rest_minutes
}

fn default_min_emergency_rest(v: &u64) -> bool {
    *v == RotationConfig::default().min_emergency_rest_minutes
}

impl RotationConfig {
    pub const CONTINUITY_FIELDS: [&'static str; 4] = [
        "prefer_continuity",
        "min_emergency_rest_minutes",
        "allow_shift_extension",
        "max_shift_extension_minutes",
    ];

    pub fn extension_minutes(&self) -> u64 {
        if self.allow_shift_extension && self.shortage_policy == ShortagePolicy::Adaptive {
            self.max_shift_extension_minutes
                .min(self.active_minutes)
                .min(30)
        } else {
            0
        }
    }

    pub fn handoff_interval_minutes(&self) -> u64 {
        match self.handoff {
            RotationHandoff::Batch => self.active_minutes,
            RotationHandoff::Staggered => self.batch_interval_minutes,
        }
    }

    /// Include time spent draining and preparing before a released account
    /// can return to the roster. A short shift can require more than two sets.
    pub fn groups(&self) -> usize {
        let delay = self
            .rest_minutes
            .saturating_add(self.drain_budget_minutes)
            .saturating_add(self.prepare_minutes);
        usize::try_from(delay.div_ceil(self.active_minutes.max(1)))
            .unwrap_or(usize::MAX)
            .saturating_add(1)
            .max(2)
    }

    /// Leave the last two identities eligible for normal rotation.
    pub fn reserve(&self, count: usize) -> usize {
        ((count as f64 * self.reserve_ratio).ceil() as usize).min(count.saturating_sub(2))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClaudeConfig {
    pub size_mode: SizeMode,
    pub min_size: usize,
    /// A zero ceiling removes the administrative size limit, not the rotation requirement.
    pub max_size: usize,
    pub baseline_concurrency: usize,
    pub prewarm_concurrency: usize,
    pub target_concurrency: usize,
    pub max_concurrent: usize,
    pub pressure_window_seconds: u64,
    pub grow_after_seconds: u64,
    pub shrink_after_minutes: u64,
    pub inventory_stable_seconds: u64,
    pub adaptive: ClaudeAdaptiveConfig,
    pub sustained_load: SustainedLoadConfig,
    pub burst: BurstConfig,
    pub queue: ClaudeQueueConfig,
    pub incident: IncidentConfig,
    pub recovery: RecoveryConfig,
    /// Additional permission to select the named mapping when its source is unavailable.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failover: Vec<FailoverConfig>,
    /// Used only in fixed mode. A plan may still be clipped by eligible inventory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fixed_size: Option<usize>,
    /// Fraction of long-term inventory used only in ratio mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_ratio: Option<f64>,
}

impl Default for ClaudeConfig {
    fn default() -> Self {
        Self {
            size_mode: SizeMode::default(),
            min_size: 4,
            max_size: 60,
            baseline_concurrency: 50,
            prewarm_concurrency: 0,
            target_concurrency: 2,
            max_concurrent: 4,
            pressure_window_seconds: 300,
            grow_after_seconds: 10,
            shrink_after_minutes: 15,
            inventory_stable_seconds: 120,
            adaptive: ClaudeAdaptiveConfig::default(),
            sustained_load: SustainedLoadConfig::default(),
            burst: BurstConfig::default(),
            queue: ClaudeQueueConfig::default(),
            incident: IncidentConfig::default(),
            recovery: RecoveryConfig::default(),
            failover: Vec::new(),
            fixed_size: None,
            active_ratio: None,
        }
    }
}

impl ClaudeConfig {
    /// Auto sizing before the configured ceiling and calendar are applied.
    pub fn auto_size(required: usize, prewarm: usize, target: usize, min_size: usize) -> usize {
        required.max(prewarm).div_ceil(target.max(1)).max(min_size)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClaudeAdaptiveConfig {
    pub mode: AdaptiveMode,
    pub manual_limit: usize,
    pub min_limit: usize,
    pub initial_limit: usize,
    pub max_limit: usize,
    pub target_utilization: f64,
    pub sample_interval_ms: u64,
    pub fast_window_seconds: u64,
    pub slow_window_seconds: u64,
    pub duration_window_seconds: u64,
    pub minimum_attempts: usize,
    pub minimum_overloads: usize,
    pub overload_rate: f64,
    pub scale_up_interval_seconds: u64,
    pub scale_step_ratio: f64,
    pub scale_down_after_seconds: u64,
    pub recovery_seconds: u64,
}

impl Default for ClaudeAdaptiveConfig {
    fn default() -> Self {
        Self {
            mode: AdaptiveMode::default(),
            manual_limit: 2,
            min_limit: 2,
            initial_limit: 2,
            max_limit: 3,
            target_utilization: 0.8,
            sample_interval_ms: 1000,
            fast_window_seconds: 5,
            slow_window_seconds: 60,
            duration_window_seconds: 300,
            minimum_attempts: 100,
            minimum_overloads: 3,
            overload_rate: 0.01,
            scale_up_interval_seconds: 5,
            scale_step_ratio: 0.125,
            scale_down_after_seconds: 120,
            recovery_seconds: 120,
        }
    }
}

impl ClaudeAdaptiveConfig {
    /// Pressure is concurrent demand. Requests per second are a separate metric.
    pub fn required(&self, pressure: usize) -> usize {
        (pressure as f64 / self.target_utilization).ceil() as usize
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SustainedLoadConfig {
    pub mode: SustainedLoadMode,
    pub short_seconds: u64,
    pub long_seconds: u64,
    pub watch_mean_ratio: f64,
    pub watch_continuous_seconds: u64,
    pub hot_full_ratio: f64,
    pub hot_continuous_seconds: u64,
    pub over_target_seconds: u64,
    pub recover_mean_ratio: f64,
    pub recover_full_ratio: f64,
    pub recover_seconds: u64,
    pub max_swaps_per_batch: usize,
}

impl Default for SustainedLoadConfig {
    fn default() -> Self {
        Self {
            mode: SustainedLoadMode::default(),
            short_seconds: 60,
            long_seconds: 300,
            watch_mean_ratio: 0.9,
            watch_continuous_seconds: 45,
            hot_full_ratio: 0.8,
            hot_continuous_seconds: 120,
            over_target_seconds: 30,
            recover_mean_ratio: 0.7,
            recover_full_ratio: 0.5,
            recover_seconds: 120,
            max_swaps_per_batch: 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BurstConfig {
    pub enabled: bool,
    pub max_extra_slots: usize,
    pub target_total: usize,
    pub max_per_account: usize,
    pub grant_window_ms: u64,
    pub max_busy_seconds: u64,
    pub rearm_seconds: u64,
}

impl Default for BurstConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_extra_slots: 16,
            target_total: 80,
            max_per_account: 3,
            grant_window_ms: 5000,
            max_busy_seconds: 30,
            rearm_seconds: 60,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClaudeQueueConfig {
    pub capacity: usize,
    pub wait_ms: u64,
    pub review_after_ms: u64,
    pub protected_per_other_scope: usize,
}

impl Default for ClaudeQueueConfig {
    fn default() -> Self {
        Self {
            capacity: 10,
            wait_ms: 2000,
            review_after_ms: 200,
            protected_per_other_scope: 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IncidentConfig {
    pub loss_window_seconds: u64,
    pub loss_identities: usize,
    pub relief_recheck_seconds: u64,
    pub quiet_seconds: u64,
    pub optional_rearm_seconds: u64,
    pub retry_freeze_seconds: u64,
    pub retry_spacing_ms: u64,
}

impl Default for IncidentConfig {
    fn default() -> Self {
        Self {
            loss_window_seconds: 10,
            loss_identities: 2,
            relief_recheck_seconds: 60,
            quiet_seconds: 120,
            optional_rearm_seconds: 60,
            retry_freeze_seconds: 10,
            retry_spacing_ms: 200,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RecoveryConfig {
    pub first_slots: usize,
    pub max_step: usize,
    pub min_step_seconds: u64,
    pub min_success_per_step: usize,
    pub step_success_ratio: f64,
    pub backoff_initial_seconds: u64,
    pub backoff_max_seconds: u64,
    pub recovery_reset_seconds: u64,
}

impl Default for RecoveryConfig {
    fn default() -> Self {
        Self {
            first_slots: 1,
            max_step: 4,
            min_step_seconds: 5,
            min_success_per_step: 1,
            step_success_ratio: 0.5,
            backoff_initial_seconds: 15,
            backoff_max_seconds: 120,
            recovery_reset_seconds: 120,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SharedConfig {
    pub claude_weight: usize,
    pub non_claude_weight: usize,
    pub reserved_claude_streams: usize,
    pub reserved_claude_requests: usize,
}

impl Default for SharedConfig {
    fn default() -> Self {
        Self {
            claude_weight: 1,
            non_claude_weight: 1,
            reserved_claude_streams: 0,
            reserved_claude_requests: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NonClaudeConfig {
    pub max_concurrent: usize,
    pub rotation_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CatalogConfig {
    pub absence_confirmations: usize,
    pub confirmation_interval_seconds: u64,
    pub refresh_seconds: u64,
    /// Shared by all ListAvailableModels pages in one running gateway.
    #[serde(skip_serializing_if = "CatalogConfig::default_rate")]
    pub max_requests_per_second: u64,
    pub max_stale_seconds: u64,
}

impl CatalogConfig {
    pub const DEFAULT_RATE: u64 = 12;

    fn default_rate(value: &u64) -> bool {
        *value == Self::DEFAULT_RATE
    }

    /// A cached directory and an absence proof share the same upper bound.
    pub const MAX_STALE_SECONDS: u64 = 900;
}

impl Default for CatalogConfig {
    fn default() -> Self {
        Self {
            absence_confirmations: 2,
            // Independent confirmations run alongside the service-wide
            // recheck. Leave time for both scans within a typical minute.
            confirmation_interval_seconds: 20,
            refresh_seconds: 30,
            max_requests_per_second: Self::DEFAULT_RATE,
            max_stale_seconds: Self::MAX_STALE_SECONDS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TransferTargetConfig {
    pub provider: String,
    pub model: String,
    pub max_inflight: usize,
    pub starts_per_second: usize,
    pub start_burst: usize,
    pub fast_window_seconds: u64,
    pub fast_failure_count: usize,
    pub fast_failure_identities: usize,
    pub slow_count: usize,
    pub slow_fraction: f64,
    pub slow_windows: usize,
    pub healthy_windows: usize,
}

impl Default for TransferTargetConfig {
    fn default() -> Self {
        Self {
            provider: "kiro".into(),
            model: String::new(),
            max_inflight: 50,
            starts_per_second: 5,
            start_burst: 50,
            fast_window_seconds: 10,
            fast_failure_count: 3,
            fast_failure_identities: 2,
            slow_count: 3,
            slow_fraction: 0.25,
            slow_windows: 2,
            healthy_windows: 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FailoverConfig {
    /// Only the derived runtime policy can authorize Claude Code full takeover.
    #[serde(skip)]
    pub automatic: bool,
    /// Original selector of a generated fallback. Never accepted from disk.
    #[serde(skip)]
    pub selector: Option<Box<crate::config::ModelMappingRule>>,
    pub name: String,
    pub enabled: bool,
    pub service_ids: Vec<String>,
    pub api_key_ids: Vec<String>,
    pub source_models: Vec<String>,
    pub when: FailoverWhen,
    pub target_mapping: String,
    pub absence_recheck_seconds: u64,
    pub max_round_seconds: u64,
    pub recovery_stable_seconds: u64,
    pub recovery_grace_seconds: u64,
    pub allow_empty_start: bool,
    /// Permit one real, eligible request after passive health evidence has expired.
    pub allow_recovery_probe: bool,
    pub partial: PartialFailoverConfig,
    /// Explicit approval for the configured request classes on a verified target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<FailoverQualityConfig>,
    /// Explicitly limit this rule to untagged accounts when a service mixes scopes.
    pub untagged_only: bool,
}

impl Default for FailoverConfig {
    fn default() -> Self {
        Self {
            automatic: false,
            selector: None,
            name: String::new(),
            enabled: false,
            service_ids: Vec::new(),
            api_key_ids: Vec::new(),
            source_models: Vec::new(),
            when: FailoverWhen::default(),
            target_mapping: String::new(),
            absence_recheck_seconds: 5,
            max_round_seconds: 60,
            recovery_stable_seconds: 120,
            recovery_grace_seconds: 300,
            allow_empty_start: false,
            allow_recovery_probe: false,
            partial: PartialFailoverConfig::default(),
            quality: None,
            untagged_only: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FailoverQualityConfig {
    pub accepted: bool,
    pub max_ttft_ms: u64,
    pub max_idle_ms: u64,
    pub max_duration_ms: u64,
    pub min_success_rate: f64,
    /// Approved upper bound on target/source price for a compatible request.
    pub cost_ratio: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PartialFailoverConfig {
    pub mode: PartialMode,
    pub triggers: Vec<PartialTrigger>,
    pub allow_zero_on_duty: bool,
    pub resume_after_full: bool,
    pub request_classes: Vec<String>,
    /// Fraction of current source demand, not a random traffic weight.
    pub max_share: f64,
    pub max_inflight: usize,
    pub target_utilization: f64,
    pub hold_seconds: u64,
    pub increase_every_seconds: u64,
    pub increase_by: usize,
    pub recover_seconds: u64,
    pub decrease_every_seconds: u64,
    pub decrease_by: usize,
    pub max_extra_ttft_ms: u64,
    pub max_extra_cost_ratio: f64,
    pub min_quality_samples: usize,
    pub quality_window_seconds: u64,
    pub retry_ratio: f64,
    pub retry_window_seconds: u64,
    pub max_retries_per_request: usize,
    /// Permit only approved deficit transfers in hold mode.
    pub safe_on_hold: bool,
}

impl Default for PartialFailoverConfig {
    fn default() -> Self {
        Self {
            mode: PartialMode::default(),
            triggers: Vec::new(),
            allow_zero_on_duty: false,
            resume_after_full: false,
            request_classes: vec!["stateless_text".into()],
            max_share: 1.0,
            max_inflight: 50,
            target_utilization: 0.8,
            hold_seconds: 15,
            increase_every_seconds: 5,
            increase_by: 2,
            recover_seconds: 60,
            decrease_every_seconds: 5,
            decrease_by: 2,
            max_extra_ttft_ms: 200,
            max_extra_cost_ratio: 0.0,
            min_quality_samples: 100,
            quality_window_seconds: 300,
            retry_ratio: 0.05,
            retry_window_seconds: 60,
            max_retries_per_request: 1,
            safe_on_hold: false,
        }
    }
}

impl PartialFailoverConfig {
    pub fn includes_claude_code(&self) -> bool {
        self.request_classes
            .iter()
            .any(|name| name == "claude_code")
    }

    /// The wire classifier also labels samples by protocol and size. Only
    /// known labels can opt into a rule, including after a policy reload.
    pub fn allows_request_class(&self, class: &str) -> bool {
        let Some((kind, "short" | "medium" | "long")) = class.split_once(':') else {
            return false;
        };
        match kind {
            "messages" | "chat" | "responses" => self
                .request_classes
                .iter()
                .any(|name| name == "stateless_text"),
            "claude_code" => self.includes_claude_code(),
            _ => false,
        }
    }

    /// Only an explicitly approved deficit trigger can outlive full takeover.
    pub fn permits_resume(&self) -> bool {
        self.resume_after_full
            && self.mode.executing()
            && self.triggers.iter().any(|trigger| {
                matches!(
                    trigger,
                    PartialTrigger::MemberLoss | PartialTrigger::CapacityShortage
                )
            })
    }
}

impl AccountGroup {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::NonClaude => "non_claude",
        }
    }
}

impl UntaggedConfig {
    /// Test membership once per identity, irrespective of the number of
    /// matching tags. Keep the original tags for service authorization.
    pub fn includes(&self, tags: &[String]) -> bool {
        match self.scope {
            SchedulingScope::Untagged => tags.is_empty(),
            SchedulingScope::All => true,
            SchedulingScope::Selected => tags.iter().any(|tag| self.tags.contains(tag)),
        }
    }

    pub fn executing(&self) -> bool {
        matches!(self.mode, UntaggedMode::Enforce | UntaggedMode::Hold)
    }

    /// A zero legacy limit removes that cap only. Hold freezes automatic
    /// growth and therefore always uses the manual ceiling.
    pub fn effective_hard_limit(&self, global_max: usize) -> usize {
        let adaptive = &self.claude.adaptive;
        let limit = if self.mode == UntaggedMode::Hold || adaptive.mode == AdaptiveMode::Manual {
            adaptive.manual_limit
        } else {
            adaptive.max_limit
        };
        let hard = limit.min(self.claude.max_concurrent);
        if global_max == 0 {
            hard
        } else {
            hard.min(global_max)
        }
    }
}

impl PartialMode {
    pub fn executing(self) -> bool {
        matches!(self, Self::Overflow | Self::Adaptive)
    }
}

impl FailoverConfig {
    /// Incomplete or stale approval must not implicitly opt a rule into execution.
    pub fn approved_quality(&self) -> Option<&FailoverQualityConfig> {
        self.quality.as_ref().filter(|q| {
            q.accepted
                && q.max_ttft_ms > 0
                && q.max_idle_ms > 0
                && q.max_duration_ms >= q.max_ttft_ms.max(q.max_idle_ms)
                && q.min_success_rate > 0.0
                && q.min_success_rate <= 1.0
                && q.cost_ratio.is_finite()
                && q.cost_ratio > 0.0
                && q.cost_ratio <= 1.0 + self.partial.max_extra_cost_ratio
        })
    }
}

#[cfg(test)]
mod tests;
