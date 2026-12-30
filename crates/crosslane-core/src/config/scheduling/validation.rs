//! Validate the whole policy before a reload can replace the active scheduler.
use std::collections::{BTreeSet, HashSet};

use super::*;
use crate::config::{
    effective_provider_scope, invalid_config, ModelMappingRule, ModelMappingSchedule,
};
use crate::model_policy::model_key;

type Check = Result<(), ConfigError>;

/// Allow conversions to signed wall-clock milliseconds, including a multi-shift horizon.
const MAX_MS: u64 = i64::MAX as u64 / 8;
const MAX_SECONDS: u64 = MAX_MS / 1_000;
const MAX_MINUTES: u64 = MAX_SECONDS / 60;

fn positive(value: f64) -> bool {
    value > 0.0 && value <= 1.0
}

fn ratio(value: f64) -> bool {
    (0.0..=1.0).contains(&value)
}

fn bounded(values: &[u64], limit: u64) -> bool {
    values.iter().all(|value| (1..=limit).contains(value))
}

fn seconds(values: &[u64]) -> bool {
    bounded(values, MAX_SECONDS)
}

fn valid_id(value: &str) -> bool {
    !value.is_empty() && value.trim() == value && !value.contains(['*', '?'])
}

fn unique_ids(values: &[String]) -> bool {
    let mut seen = HashSet::new();
    values.iter().all(|id| valid_id(id) && seen.insert(id))
}

pub(super) fn validate(config: &Config) -> Check {
    let preset = &config.pool.capacity_failover;
    let field = "pool.capacity_failover";
    let mut sources = HashSet::new();
    if preset.source_models != ["claude*"]
        && (preset.source_models.is_empty()
            || !preset
                .source_models
                .iter()
                .all(|m| claude_id(m) && sources.insert(model_key(m))))
    {
        return invalid_config(
            "pool.capacity_failover.source_models",
            "use ['claude*'] or a list of distinct concrete Claude IDs",
        );
    }
    if !gpt_id(&preset.target_model)
        || preset.starts_per_second == 0
        || preset.starts_per_second.checked_mul(1_000).is_none()
        || preset.start_burst == 0
        || (preset.start_burst as u64).checked_mul(1_000).is_none()
        || !seconds(&[
            preset.absence_recheck_seconds,
            preset.recovery_stable_seconds,
        ])
        || preset.recovery_grace_seconds > MAX_SECONDS
    {
        return invalid_config(
            field,
            "require a concrete GPT model, positive transfer limits and valid recovery intervals",
        );
    }
    let rule = preset.rule();
    let default_load = SustainedLoadConfig::default();
    let load = config
        .pool
        .untagged
        .as_ref()
        .filter(|_| config.uses_capacity_defaults())
        .map_or(&default_load, |p| &p.claude.sustained_load);
    validate_partial(field, &rule, load)?;
    if rule.approved_quality().is_none() {
        return invalid_config(field, "require positive timeouts, a duration covering both deadlines, a success rate in (0, 1] and a positive cost ratio");
    }
    for (index, mapping) in config.model_mapping.iter().enumerate() {
        if matches!(mapping.kind.as_str(), "direct" | "fallback") {
            if !valid_id(&mapping.name)
                || config
                    .model_mapping
                    .iter()
                    .filter(|other| other.name == mapping.name)
                    .count()
                    != 1
                || mapping.target_models.len() != 1
                || mapping.weights.is_some()
                || mapping.target_models[0].trim().is_empty()
                || mapping.target_models[0].contains('*')
            {
                return invalid_config(format!("model_mapping.{index}"), "direct and fallback require a unique name and one concrete target without weights");
            }
            if let Some(schedule) = &mapping.schedule {
                validate_schedule(&format!("model_mapping.{index}.schedule"), schedule)?;
            }
        }
        if mapping.kind == "fallback" {
            let target = &mapping.target_models[0];
            if !gpt_id(target.strip_prefix("kiro/").unwrap_or(target))
                || mapping.target_account_group.is_some()
                || mapping.max_remaining_credit_percent.is_some()
                || mapping.providers.iter().any(|p| p != "kiro")
                || !unique_ids(&mapping.service_ids)
                || !unique_ids(&mapping.excluded_service_ids)
                || !unique_ids(mapping.api_key_ids.as_deref().unwrap_or_default())
                || mapping
                    .api_key_ids
                    .iter()
                    .flatten()
                    .any(|id| !config.api_key.iter().any(|k| k.id.as_ref() == Some(id)))
                || mapping.source_models.iter().any(|s| {
                    let id = s.strip_prefix("anthropic.").unwrap_or(s);
                    !id.starts_with("claude")
                        || id.len() > 256
                        || !(id == "claude*" || id[6..].starts_with(['-', '_', '.']))
                        || !id
                            .strip_suffix('*')
                            .unwrap_or(id)
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
                })
            {
                return invalid_config(format!("model_mapping.{index}"), "fallback requires Kiro Claude sources and a single Kiro GPT target, without group or credit conditions");
            }
        }
        if let Some(group) = mapping.target_account_group {
            validate_mapping(config, index, mapping, group)?;
        }
    }
    let Some(policy) = &config.pool.untagged else {
        return Ok(());
    };
    let mut tags = HashSet::new();
    if (policy.scope == SchedulingScope::Selected) == policy.tags.is_empty()
        || policy
            .tags
            .iter()
            .any(|t| t.trim().is_empty() || t.trim() != t || !tags.insert(t))
    {
        return invalid_config(
            "pool.scheduling.tags",
            "selected requires distinct nonempty tags; omit tags for untagged or all",
        );
    }
    if policy.executing() && !config.models.dynamic_discovery {
        return invalid_config(
            "models.dynamic_discovery",
            "must be enabled for untagged execution",
        );
    }
    if !config
        .effective_providers()
        .iter()
        .any(|p| p.id == "kiro" && p.kind == "kiro")
    {
        return invalid_config("pool.untagged", "requires the Kiro provider named kiro");
    }
    let r = &policy.rotation;
    for (field, minutes) in [
        ("active_minutes", r.active_minutes),
        ("rest_minutes", r.rest_minutes),
        ("emergency_rest_minutes", r.emergency_rest_minutes),
        ("min_emergency_rest_minutes", r.min_emergency_rest_minutes),
        ("batch_interval_minutes", r.batch_interval_minutes),
    ] {
        if !(1..=MAX_MINUTES).contains(&minutes) {
            return invalid_config(
                format!("pool.untagged.rotation.{field}"),
                format!("must be between 1 and {MAX_MINUTES} minutes"),
            );
        }
    }
    if !(1..=30).contains(&r.max_shift_extension_minutes) {
        return invalid_config(
            "pool.untagged.rotation.max_shift_extension_minutes",
            "must be between 1 and 30 minutes",
        );
    }
    if !positive(r.emergency_active_ratio) {
        return invalid_config(
            "pool.untagged.rotation.emergency_active_ratio",
            "expected a ratio in (0, 1]",
        );
    }
    if r.handoff == RotationHandoff::Staggered
        && !r.active_minutes.is_multiple_of(r.batch_interval_minutes)
    {
        return invalid_config(
            "pool.untagged.rotation.batch_interval_minutes",
            format!(
                "{} must divide active_minutes ({}) for staggered handoff. Use a smaller divisor or handoff = \"batch\"",
                r.batch_interval_minutes, r.active_minutes
            ),
        );
    }
    for (field, minutes) in [
        ("prepare_minutes", r.prepare_minutes),
        ("near_handoff_minutes", r.near_handoff_minutes),
    ] {
        if minutes >= r.active_minutes {
            return invalid_config(
                format!("pool.untagged.rotation.{field}"),
                format!(
                    "{minutes} must be less than active_minutes ({})",
                    r.active_minutes
                ),
            );
        }
    }
    if !seconds(&[r.check_interval_seconds, r.pause_recheck_seconds])
        || r.drain_budget_minutes > MAX_MINUTES
        || !(0.0..1.0).contains(&r.reserve_ratio)
    {
        return invalid_config("pool.untagged.rotation", "use positive check intervals, a bounded drain_budget_minutes and reserve_ratio in [0, 1)");
    }
    let shared = &policy.shared;
    if shared.claude_weight == 0
        || shared.non_claude_weight == 0
        || shared
            .claude_weight
            .checked_add(shared.non_claude_weight)
            .is_none()
        || shared.reserved_claude_streams >= config.upstream.pool.stream_max_connections
        || shared.reserved_claude_requests >= config.server.max_concurrent_requests
    {
        return invalid_config(
            "pool.untagged.shared",
            "weights must be positive and reservations must leave at least one shared stream and request slot",
        );
    }
    if policy.non_claude.max_concurrent != 0 || policy.non_claude.rotation_enabled {
        return invalid_config(
            "pool.untagged.non_claude",
            "non-Claude accounts do not support a concurrency limit or scheduled rotation",
        );
    }
    let catalog = &policy.catalog;
    if !(1..=1_000).contains(&catalog.max_requests_per_second) {
        return invalid_config(
            "pool.untagged.catalog.max_requests_per_second",
            "catalog request rate must be between 1 and 1000 per second",
        );
    }
    if catalog.max_stale_seconds > CatalogConfig::MAX_STALE_SECONDS {
        return invalid_config(
            "pool.untagged.catalog.max_stale_seconds",
            "catalog snapshots and absence proofs expire after at most 900 seconds",
        );
    }
    if catalog.absence_confirmations < 2
        || !seconds(&[
            catalog.confirmation_interval_seconds,
            catalog.refresh_seconds,
            catalog.max_stale_seconds,
        ])
        || catalog.max_stale_seconds < catalog.refresh_seconds
        || catalog
            .confirmation_interval_seconds
            .saturating_mul(catalog.absence_confirmations as u64 - 1)
            >= catalog.max_stale_seconds
    {
        return invalid_config("pool.untagged.catalog", "require at least two independent confirmations inside max_stale_seconds and positive refresh intervals");
    }
    validate_claude(policy, config.pool.max_concurrent_per_account)?;
    if config.uses_capacity_defaults()
        && preset.when == FailoverWhen::ClaudeGroupEmpty
        && preset.absence_recheck_seconds >= catalog.max_stale_seconds
    {
        return invalid_config(
            "pool.capacity_failover.absence_recheck_seconds",
            "must be shorter than catalog.max_stale_seconds",
        );
    }
    validate_transfers(config, policy)
}

fn validate_claude(policy: &UntaggedConfig, pool_maximum: usize) -> Check {
    let c = &policy.claude;
    match c.size_mode {
        SizeMode::Auto if c.fixed_size.is_none() && c.active_ratio.is_none() && c.min_size > 0
            && (c.max_size == 0 || c.max_size >= c.min_size) => {}
        SizeMode::Fixed if c.fixed_size.is_some_and(|fixed| fixed > 0) && c.active_ratio.is_none() => {}
        SizeMode::Ratio if c.fixed_size.is_none() && c.active_ratio.is_some_and(positive) => {}
        _ => return invalid_config("pool.untagged.claude.size_mode", "auto requires 1 <= min_size <= max_size (or no maximum), fixed requires only a positive fixed_size, ratio requires only active_ratio in (0, 1]"),
    }
    if c.target_concurrency == 0
        || c.max_concurrent == 0
        || !seconds(&[
            c.pressure_window_seconds,
            c.grow_after_seconds,
            c.inventory_stable_seconds,
        ])
        || !bounded(&[c.shrink_after_minutes], MAX_MINUTES)
    {
        return invalid_config(
            "pool.untagged.claude",
            "concurrency and adjustment intervals must be positive",
        );
    }
    let a = &c.adaptive;
    let hard = policy.effective_hard_limit(pool_maximum);
    let auto = a.mode == AdaptiveMode::Auto && policy.mode != UntaggedMode::Hold;
    for (field, samples) in [
        ("minimum_attempts", a.minimum_attempts),
        ("minimum_overloads", a.minimum_overloads),
    ] {
        if !(1..=MAX_ADAPTIVE_SAMPLES).contains(&samples) {
            return invalid_config(
                format!("pool.untagged.claude.adaptive.{field}"),
                format!(
                    "must be between 1 and {MAX_ADAPTIVE_SAMPLES} retained observations per model"
                ),
            );
        }
    }
    if a.manual_limit == 0 {
        return invalid_config(
            "pool.untagged.claude.adaptive.manual_limit",
            "must be positive, including when saved for hold mode",
        );
    }
    if auto
        && (c.target_concurrency > a.min_limit
            || a.min_limit > a.initial_limit
            || a.initial_limit > a.max_limit)
    {
        return invalid_config(
            "pool.untagged.claude.adaptive",
            "require target_concurrency <= min_limit <= initial_limit <= max_limit",
        );
    }
    if auto && hard < a.min_limit {
        return invalid_config(
            "pool.untagged.claude.adaptive.min_limit",
            format!("{} exceeds effective cap {hard}. Check pool.max_concurrent_per_account and claude.max_concurrent", a.min_limit),
        );
    }
    if !positive(a.target_utilization)
        || a.target_utilization >= 1.0
        || (c.baseline_concurrency as f64 / a.target_utilization).ceil() >= usize::MAX as f64
        || !positive(a.overload_rate)
        || !positive(a.scale_step_ratio)
        || !bounded(&[a.sample_interval_ms], MAX_MS)
        || !seconds(&[
            a.fast_window_seconds,
            a.slow_window_seconds,
            a.duration_window_seconds,
            a.scale_up_interval_seconds,
            a.scale_down_after_seconds,
            a.recovery_seconds,
        ])
        || a.fast_window_seconds > a.slow_window_seconds
        || a.slow_window_seconds > a.duration_window_seconds
    {
        return invalid_config("pool.untagged.claude.adaptive", "check positive ordered windows, rates in (0, 1] and target_utilization in (0, 1) with a representable baseline");
    }
    // Zero removes the administrative size limit. Auto still has a
    // configured startup roster. A ratio needs the live inventory.
    let seats = match (c.size_mode, c.max_size) {
        (SizeMode::Auto, 0) => ClaudeConfig::auto_size(
            a.required(c.baseline_concurrency),
            c.prewarm_concurrency,
            c.target_concurrency.min(hard),
            c.min_size,
        ),
        (SizeMode::Fixed, 0) => c.fixed_size.unwrap_or_default(),
        (SizeMode::Fixed, cap) => c.fixed_size.unwrap_or_default().min(cap),
        (_, cap) => cap,
    };
    if seats.checked_mul(hard).is_none() {
        return invalid_config(
            "pool.untagged.claude",
            "planned account count times the effective concurrency limit must fit in usize",
        );
    }
    let s = &c.sustained_load;
    if !seconds(&[
        s.short_seconds,
        s.long_seconds,
        s.watch_continuous_seconds,
        s.hot_continuous_seconds,
        s.over_target_seconds,
        s.recover_seconds,
    ]) || s.short_seconds > s.long_seconds
        || s.watch_continuous_seconds > s.hot_continuous_seconds
        || !positive(s.watch_mean_ratio)
        || !positive(s.hot_full_ratio)
        || !ratio(s.recover_mean_ratio)
        || !ratio(s.recover_full_ratio)
        || s.recover_mean_ratio >= s.watch_mean_ratio
        || s.recover_full_ratio >= s.hot_full_ratio
    {
        return invalid_config(
            "pool.untagged.claude.sustained_load",
            "use positive ordered windows and recovery ratios below their entry thresholds",
        );
    }
    let b = &c.burst;
    if b.enabled
        && auto
        && (b.max_per_account == 0
            || b.max_per_account > c.target_concurrency.saturating_add(1)
            || !bounded(&[b.grant_window_ms], MAX_MS)
            || !seconds(&[b.max_busy_seconds, b.rearm_seconds]))
    {
        return invalid_config(
            "pool.untagged.claude.burst",
            "use positive intervals and max_per_account <= target_concurrency + 1",
        );
    }
    let q = &c.queue;
    if q.wait_ms > MAX_MS
        || !bounded(&[q.review_after_ms], MAX_MS)
        || (q.capacity != 0 && q.protected_per_other_scope > q.capacity)
    {
        return invalid_config(
            "pool.untagged.claude.queue",
            "invalid wait, review interval or protected queue size",
        );
    }
    let i = &c.incident;
    if i.loss_identities == 0
        || !bounded(&[i.retry_spacing_ms], MAX_MS)
        || !seconds(&[
            i.loss_window_seconds,
            i.relief_recheck_seconds,
            i.quiet_seconds,
            i.optional_rearm_seconds,
            i.retry_freeze_seconds,
        ])
    {
        return invalid_config(
            "pool.untagged.claude.incident",
            "thresholds and intervals must be positive",
        );
    }
    let r = &c.recovery;
    if r.first_slots != 1
        || r.max_step == 0
        || r.min_success_per_step == 0
        || !positive(r.step_success_ratio)
        || !seconds(&[
            r.min_step_seconds,
            r.backoff_initial_seconds,
            r.backoff_max_seconds,
            r.recovery_reset_seconds,
        ])
        || r.backoff_initial_seconds > r.backoff_max_seconds
    {
        return invalid_config("pool.untagged.claude.recovery", "start with one slot, positive steps, success ratio in (0, 1] and ordered backoff intervals");
    }
    Ok(())
}

fn validate_mapping(config: &Config, i: usize, m: &ModelMappingRule, group: AccountGroup) -> Check {
    let field = format!("model_mapping.{i}.target_account_group");
    if m.enabled && config.pool.untagged.is_none() {
        return invalid_config(
            field,
            "enable pool.untagged or disable this group mapping first",
        );
    }
    if !valid_id(&m.name)
        || config
            .model_mapping
            .iter()
            .filter(|other| other.name == m.name)
            .count()
            != 1
        || m.providers.iter().any(|provider| provider != "kiro")
        || m.max_remaining_credit_percent.is_some()
        || !unique_ids(&m.service_ids)
        || !unique_ids(&m.excluded_service_ids)
        || !unique_ids(m.api_key_ids.as_deref().unwrap_or_default())
        || m.api_key_ids
            .iter()
            .flatten()
            .any(|id| !config.api_key.iter().any(|key| key.id.as_ref() == Some(id)))
    {
        return invalid_config(field, "use a unique named Kiro mapping with known service and key IDs, without account-credit conditions");
    }
    if (m.kind != "loadbalance" && (m.target_models.len() != 1 || m.weights.is_some()))
        || m.target_models.is_empty()
        || m.source_models
            .iter()
            .any(|model| model.trim().is_empty() || model.trim() != model)
    {
        return invalid_config(
            field,
            "replace and alias require one target without weights and nonempty source patterns",
        );
    }
    let mut seen = HashSet::new();
    for model in &m.target_models {
        let id = model.strip_prefix("kiro/").unwrap_or(model);
        let key = model_key(id);
        if !valid_id(id)
            || id.contains('/')
            || id.chars().any(char::is_whitespace)
            || key.is_empty()
            || key == "auto"
            || !seen.insert(key.clone())
            || (group == AccountGroup::NonClaude && key.starts_with("claude-"))
        {
            return invalid_config(
                field,
                "use distinct concrete Kiro models compatible with the target group",
            );
        }
    }
    if let Some(schedule) = &m.schedule {
        validate_schedule(&format!("model_mapping.{i}.schedule"), schedule)?;
    }
    Ok(())
}

// A malformed legacy daily window can otherwise silently act like an all-day rule.
fn validate_schedule(field: &str, s: &ModelMappingSchedule) -> Check {
    let daily = s.start.is_some()
        || s.end.is_some()
        || s.start_minutes.is_some()
        || s.end_minutes.is_some()
        || s.days.is_some()
        || s.days_of_week.is_some();
    let range = s.start_at.is_some() || s.end_at.is_some();
    if !matches!(s.mode.as_str(), "always" | "daily" | "range")
        || (daily && range)
        || (s.mode == "daily" && !daily)
        || (s.mode == "range" && !range)
        || s.start_at
            .zip(s.end_at)
            .is_some_and(|(start, end)| start > end)
        || (s.days.is_some() && s.days_of_week.is_some())
        || s.days_of_week.as_ref().is_some_and(Vec::is_empty)
        || s.days.as_ref().is_some_and(|days| {
            days.is_empty()
                || days.iter().any(|day| {
                    !matches!(
                        day.to_ascii_lowercase().as_str(),
                        "sun"
                            | "sunday"
                            | "mon"
                            | "monday"
                            | "tue"
                            | "tues"
                            | "tuesday"
                            | "wed"
                            | "wednesday"
                            | "thu"
                            | "thur"
                            | "thurs"
                            | "thursday"
                            | "fri"
                            | "friday"
                            | "sat"
                            | "saturday"
                    )
                })
        })
    {
        return invalid_config(
            field,
            "use one unambiguous always, daily, or range schedule",
        );
    }
    if daily {
        let minute = |at: &Option<String>, minutes: Option<u16>| -> Option<u16> {
            let Some(at) = at else { return minutes };
            if minutes.is_some() {
                return None;
            }
            let (hours, mins) = at.split_once(':')?;
            let (hours, mins) = (hours.parse::<u16>().ok()?, mins.parse::<u16>().ok()?);
            (hours < 24 && mins < 60).then(|| hours * 60 + mins)
        };
        if s.start.is_some()
            || s.end.is_some()
            || s.start_minutes.is_some()
            || s.end_minutes.is_some()
        {
            let valid = minute(&s.start, s.start_minutes).zip(minute(&s.end, s.end_minutes));
            if valid.is_none_or(|(start, end)| start == end) {
                return invalid_config(
                    field,
                    "daily start and end must be distinct valid HH:MM or minute-of-day values",
                );
            }
        }
    }
    Ok(())
}

fn gpt_id(id: &str) -> bool {
    id.strip_prefix("gpt-").is_some_and(|suffix| {
        suffix.starts_with(|c: char| c.is_ascii_digit())
            && suffix
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_'))
    })
}

fn claude_id(id: &str) -> bool {
    let Some((family, version)) = id.strip_prefix("claude-").and_then(|id| id.split_once('-'))
    else {
        return false;
    };
    matches!(family, "opus" | "sonnet" | "haiku")
        && version.split(['.', '-']).count() <= 3
        && version.split(['.', '-']).all(|n| {
            !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<u32>().is_ok()
        })
}

fn validate_transfers(config: &Config, policy: &UntaggedConfig) -> Check {
    let mut budgets = HashSet::new();
    for (i, t) in policy.transfer_target.iter().enumerate() {
        if t.fast_failure_count > MAX_TRANSFER_SAMPLES || t.slow_count > MAX_TRANSFER_SAMPLES {
            return invalid_config(
                format!("pool.untagged.transfer_target.{i}"),
                format!("maximum configurable sample threshold for fast_failure_count and slow_count is {MAX_TRANSFER_SAMPLES}"),
            );
        }
        if t.provider != "kiro" || !gpt_id(&t.model) || !budgets.insert(model_key(&t.model)) {
            return invalid_config(
                format!("pool.untagged.transfer_target.{i}"),
                "use one budget per concrete Kiro GPT model",
            );
        }
        if (t.start_burst as u64).checked_mul(1_000).is_none() {
            return invalid_config(
                format!("pool.untagged.transfer_target.{i}.start_burst"),
                format!("cannot exceed {} whole tokens", u64::MAX / 1_000),
            );
        }
        if t.max_inflight == 0
            || t.start_burst == 0
            || t.starts_per_second == 0
            || !seconds(&[t.fast_window_seconds])
            || t.fast_failure_count == 0
            || t.fast_failure_identities == 0
            || t.fast_failure_count < t.fast_failure_identities
            || t.slow_count == 0
            || !positive(t.slow_fraction)
            || t.slow_windows == 0
            || t.healthy_windows == 0
            || t.starts_per_second.checked_mul(1_000).is_none()
            || t.healthy_windows as u64 > MAX_SECONDS / t.fast_window_seconds
        {
            return invalid_config(
                format!("pool.untagged.transfer_target.{i}"),
                "require positive limits, windows and thresholds with a valid slow_fraction",
            );
        }
    }
    let mut names = HashSet::new();
    let mut covered = BTreeSet::new();
    for (i, f) in policy.claude.failover.iter().enumerate() {
        let field = format!("pool.untagged.claude.failover.{i}");
        if !valid_id(&f.name)
            || !names.insert(&f.name)
            || config.model_mapping.iter().any(|m| m.name == f.name)
            || !seconds(&[
                f.absence_recheck_seconds,
                f.max_round_seconds,
                f.recovery_stable_seconds,
            ])
            || f.recovery_grace_seconds > MAX_SECONDS
        {
            return invalid_config(
                &field,
                "require a unique policy name and valid positive proof and recovery intervals",
            );
        }
        if f.when == FailoverWhen::ClaudeGroupEmpty
            && f.absence_recheck_seconds >= policy.catalog.max_stale_seconds
        {
            return invalid_config(
                format!("{field}.absence_recheck_seconds"),
                "must be shorter than catalog.max_stale_seconds so two valid proofs can coexist",
            );
        }
        validate_partial(&field, f, &policy.claude.sustained_load)?;
        let mut models = HashSet::new();
        if f.source_models.is_empty()
            || f.source_models
                .iter()
                .any(|m| !claude_id(m) || !models.insert(model_key(m)))
        {
            return invalid_config(format!("{field}.source_models"), "list the distinct approved concrete Claude IDs (e.g. claude-opus-5), expanding any wildcard before publication");
        }
        if f.service_ids.is_empty()
            || f.api_key_ids.is_empty()
            || !unique_ids(&f.service_ids)
            || !unique_ids(&f.api_key_ids)
        {
            return invalid_config(
                &field,
                "list nonempty, distinct service_ids and api_key_ids",
            );
        }
        for (index, id) in f.api_key_ids.iter().enumerate() {
            if !config.api_key.iter().any(|key| {
                key.id.as_ref() == Some(id)
                    && config.allowed_providers_for_key(key).contains(&"kiro")
            }) {
                return invalid_config(
                    format!("{field}.api_key_ids.{index}"),
                    "unknown or non-Kiro API key ID. Supply the stable ID and keep the secret in api_key.key",
                );
            }
        }
        let Some(target) = config
            .model_mapping
            .iter()
            .find(|m| m.name == f.target_mapping)
        else {
            return invalid_config(
                format!("{field}.target_mapping"),
                "references an unknown mapping",
            );
        };
        if (f.enabled && !target.enabled)
            || target.target_account_group != Some(AccountGroup::NonClaude)
            || !matches!(target.kind.as_str(), "replace" | "alias")
            || target.target_models.len() != 1
            || !gpt_id(
                target.target_models[0]
                    .strip_prefix("kiro/")
                    .unwrap_or(&target.target_models[0]),
            )
        {
            return invalid_config(
                format!("{field}.target_mapping"),
                "require an enabled single-target non_claude GPT alias or replacement",
            );
        }
        // Use real service-key bindings. A key scoped to a different service
        // cannot widen a rule or create a spurious overlap.
        let mut has_common_scope = false;
        for (index, sid) in f.service_ids.iter().enumerate() {
            let Some(service) = config.proxy_service.iter().find(|s| {
                &s.id == sid && config.allowed_providers_for_service(s).contains(&"kiro")
            }) else {
                return invalid_config(
                    format!("{field}.service_ids.{index}"),
                    "unknown or non-Kiro service ID",
                );
            };
            if service.account_tag.is_some()
                && !f.untagged_only
                && policy.scope == SchedulingScope::Untagged
            {
                return invalid_config(
                    format!("{field}.untagged_only"),
                    "a mixed service requires explicit untagged_only = true",
                );
            }
            for kid in f
                .api_key_ids
                .iter()
                .filter(|id| service.api_key_ids.contains(id))
            {
                has_common_scope |= mapping_covers(target, sid, kid);
                if !f.enabled {
                    continue;
                }
                for source in &f.source_models {
                    if !covered.insert((sid, kid, model_key(source))) {
                        return invalid_config(
                            &field,
                            format!(
                                "overlaps another failover policy for {sid} / {kid} / {source}"
                            ),
                        );
                    }
                    let shadow = config.model_mapping.iter().find(|rule| {
                        rule.enabled
                            && rule.kind != "fallback"
                            && mapping_covers(rule, sid, kid)
                            && rule.source_models.iter().any(|pattern| {
                                pattern_matches(pattern, source)
                                    || (rule.name != target.name
                                        && (pattern_matches(pattern, &target.target_models[0])
                                            || target
                                                .source_models
                                                .iter()
                                                .any(|id| pattern_matches(pattern, id))))
                            })
                    });
                    if let Some(other) = shadow {
                        return invalid_config(
                            &field,
                            format!(
                                "conflicts with mapping {} for {sid} / {kid} / {source}",
                                other.name
                            ),
                        );
                    }
                }
            }
        }
        if !has_common_scope {
            return invalid_config(
                &field,
                "no common Kiro service and API key in source and target scopes",
            );
        }
    }
    Ok(())
}

fn validate_partial(field: &str, f: &FailoverConfig, load: &SustainedLoadConfig) -> Check {
    let p = &f.partial;
    if p.min_quality_samples > MAX_TRANSFER_SAMPLES {
        return invalid_config(
            format!("{field}.partial.min_quality_samples"),
            format!("maximum configurable sample threshold is {MAX_TRANSFER_SAMPLES}"),
        );
    }
    if let Some(q) = &f.quality {
        if !ratio(q.min_success_rate)
            || !q.cost_ratio.is_finite()
            || q.cost_ratio < 0.0
            || q.max_ttft_ms.max(q.max_idle_ms).max(q.max_duration_ms) > MAX_MS
        {
            return invalid_config(format!("{field}.quality"), "require bounded timeouts, a success rate in [0, 1] and a finite non-negative cost_ratio");
        }
    }
    if p.request_classes.is_empty()
        || !unique_ids(&p.request_classes)
        || !p
            .request_classes
            .iter()
            .all(|name| matches!(name.as_str(), "stateless_text" | "claude_code"))
    {
        return invalid_config(
            format!("{field}.partial.request_classes"),
            "choose one or both of stateless_text and claude_code without duplicates",
        );
    }
    if p.includes_claude_code() && !p.triggers.contains(&PartialTrigger::CapacityShortage) {
        return invalid_config(
            format!("{field}.partial.request_classes"),
            "claude_code requires the capacity_shortage trigger",
        );
    }
    if p.mode != PartialMode::Off && p.triggers.is_empty()
        || p.triggers.iter().collect::<HashSet<_>>().len() != p.triggers.len()
        || f.enabled
            && p.mode.executing()
            && p.triggers.contains(&PartialTrigger::SustainedLoad)
            && load.mode != SustainedLoadMode::Soft
        || p.allow_zero_on_duty
            && !p.triggers.contains(&PartialTrigger::MemberLoss)
            && !p.triggers.contains(&PartialTrigger::CapacityShortage)
        || p.resume_after_full && (!p.permits_resume() || f.when != FailoverWhen::ClaudeGroupEmpty)
    {
        return invalid_config(format!("{field}.partial"), "require unambiguous triggers, soft metrics for sustained_load and both explicit permissions for resume_after_full");
    }
    if !positive(p.max_share)
        || !positive(p.target_utilization)
        || p.max_inflight == 0
        || !seconds(&[
            p.hold_seconds,
            p.increase_every_seconds,
            p.recover_seconds,
            p.decrease_every_seconds,
            p.quality_window_seconds,
            p.retry_window_seconds,
        ])
        || p.increase_by == 0
        || p.decrease_by == 0
        || p.max_extra_ttft_ms > MAX_MS
        || !p.max_extra_cost_ratio.is_finite()
        || p.max_extra_cost_ratio < 0.0
        || p.min_quality_samples == 0
        || !ratio(p.retry_ratio)
        || p.max_retries_per_request > 1
    {
        return invalid_config(format!("{field}.partial"), "require positive windows, limits and samples, shares in (0, 1], a finite cost bound, retry_ratio in [0, 1] and at most one retry");
    }
    Ok(())
}

fn mapping_covers(rule: &ModelMappingRule, service: &str, key: &str) -> bool {
    effective_provider_scope(&rule.providers).contains(&"kiro")
        && rule.matches_service(Some(service))
        && rule
            .api_key_ids
            .as_ref()
            .is_none_or(|ids| ids.is_empty() || ids.iter().any(|id| id == key))
}

// model_key removes a trailing eight-digit date beginning with 20, even
// when followed by "-latest". Bind its six free digits from both sides of
// the anchored wildcard. Overlapping prefix and suffix must agree.
fn matches_dated_alias(start: &str, end: &str, alias: &str) -> bool {
    ["", "-latest"].into_iter().any(|tail| {
        let mut sample = format!("{alias}-20??????{tail}").into_bytes();
        if start.len() > sample.len() || end.len() > sample.len() {
            return false;
        }
        let offset = sample.len() - end.len();
        for (i, byte) in start.bytes().enumerate().chain((offset..).zip(end.bytes())) {
            if sample[i] == b'?' && byte.is_ascii_digit() {
                sample[i] = byte;
            } else if sample[i] != byte || byte == b'?' {
                return false;
            }
        }
        true
    })
}

// Exact aliases use the same canonical identity as model authorization. For
// globs also check common client spellings so a legacy rule cannot capture a
// conditional route before dispatch. The source has no narrower time window,
// so an overlap at any time is a real conflict.
fn pattern_matches(pattern: &str, model: &str) -> bool {
    let normalize = |s: &str| s.strip_prefix("kiro/").unwrap_or(s).to_ascii_lowercase();
    let model = normalize(model);
    let pattern = normalize(pattern);
    let key = model_key(&model);
    if !pattern.contains('*') {
        return model_key(&pattern) == key;
    }
    let pattern = pattern
        .strip_prefix("anthropic.")
        .unwrap_or(&pattern)
        .replace(['.', '_'], "-");
    let (start, end) = pattern.split_once('*').unwrap();
    let matches = |s: &str| s.starts_with(start) && s.ends_with(end);
    if matches(&key) || matches(&format!("anthropic-{key}")) {
        return true;
    }
    if let Some((family, version)) = key.strip_prefix("claude-").and_then(|k| k.split_once('-')) {
        for variant in [
            format!("{family}-{version}"),
            format!("{family}{version}"),
            format!("{version}-{family}"),
        ] {
            for prefix in ["", "claude-", "claude"] {
                let alias = format!("{prefix}{variant}");
                if matches(&alias)
                    || matches(&format!("{alias}-latest"))
                    || matches_dated_alias(start, end, &alias)
                    || matches_dated_alias(start, end, &format!("anthropic-{alias}"))
                {
                    return true;
                }
            }
        }
    }
    false
}
