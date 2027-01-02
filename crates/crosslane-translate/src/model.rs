//! Model mapping and adaptive-thinking decisions.

use crosslane_core::config::{ModelMappingRule, ModelMappingSchedule};
use crosslane_core::model_policy::model_key;
use rand::distributions::{Distribution, WeightedIndex};

/// Resolve an exact ID or an equivalent client alias from a provider catalog.
/// Unlike dynamic Kiro resolution, this never chooses a different version.
/// Exact IDs take precedence; an ambiguous alias must be mapped explicitly.
pub fn resolve_model_alias(model: &str, available: &[String]) -> Option<String> {
    let model = model.trim();
    if let Some(exact) = available
        .iter()
        .find(|candidate| candidate.eq_ignore_ascii_case(model))
    {
        return Some(exact.clone());
    }
    let requested = crosslane_core::model_policy::model_key(model);
    let mut matches = available
        .iter()
        .filter(|candidate| crosslane_core::model_policy::model_key(candidate) == requested);
    let matched = matches.next()?;
    matches
        .all(|candidate| candidate == matched)
        .then(|| matched.clone())
}

/// Resolve aliases first, then optionally the nearest numeric Claude version
/// in the same Opus, Sonnet, or Haiku family. Prefer the same major version and
/// the newer version on equal distance; never guess between ambiguous IDs.
pub fn resolve_model_with_family_fallback(
    model: &str,
    available: &[String],
    enable_model_fallback: bool,
) -> Option<String> {
    if let Some(resolved) = resolve_model_alias(model, available) {
        return Some(resolved);
    }
    let requested = crosslane_core::model_policy::model_key(model);
    if !enable_model_fallback
        || available
            .iter()
            .any(|candidate| crosslane_core::model_policy::model_key(candidate) == requested)
    {
        return None;
    }
    let (family, version) = numeric_claude_version(&requested)?;
    let packed = |version: [u32; 3]| {
        (u128::from(version[0]) << 64) | (u128::from(version[1]) << 32) | u128::from(version[2])
    };
    let rank = |candidate: [u32; 3]| {
        (
            candidate[0] != version[0],
            packed(candidate).abs_diff(packed(version)),
            std::cmp::Reverse(candidate),
        )
    };
    let candidates = available
        .iter()
        .filter_map(|candidate| {
            let key = crosslane_core::model_policy::model_key(candidate);
            let (candidate_family, candidate_version) = numeric_claude_version(&key)?;
            (candidate_family == family).then_some((candidate_version, candidate))
        })
        .collect::<Vec<_>>();
    let (nearest_version, nearest) = candidates
        .iter()
        .min_by_key(|(version, _)| rank(*version))?;
    candidates
        .iter()
        .all(|(version, candidate)| version != nearest_version || candidate == nearest)
        .then(|| (*nearest).clone())
}

fn numeric_claude_version(model_key: &str) -> Option<(&str, [u32; 3])> {
    let (family, version) = model_key.strip_prefix("claude-")?.split_once('-')?;
    if !matches!(family, "opus" | "sonnet" | "haiku") {
        return None;
    }
    Some((family, version_components(version)?))
}

fn version_components(version: &str) -> Option<[u32; 3]> {
    let mut components = [0; 3];
    for (index, component) in version.split('-').enumerate() {
        if !component.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        *components.get_mut(index)? = component.parse().ok()?;
    }
    Some(components)
}

// Keep both sides of the version as the family identity. In particular
// GPT Sol and Terra have the same prefix and different prices.
fn kiro_version(key: &str) -> Option<(&str, [u32; 3], &str)> {
    let start = key.find(|c: char| c.is_ascii_digit())?;
    let (family, rest) = key.split_at(start);
    if family.is_empty() || key.contains('/') {
        return None;
    }
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '-')
        .unwrap_or(rest.len());
    let (version, variant) = rest.split_at(end);
    let version = version.trim_end_matches('-');
    // Some provider aliases append a deployment revision after the date,
    // e.g. CLAUDE_SONNET_4_6_20260217_V1_0.
    if family.starts_with("claude-")
        && variant
            .strip_prefix('v')
            .and_then(version_components)
            .is_some()
    {
        if let Some((base, date)) = version.rsplit_once('-') {
            if date.len() == 8 && date.starts_with("20") {
                return Some((family, version_components(base)?, ""));
            }
        }
    }
    Some((family, version_components(version)?, variant))
}

fn select_kiro_version<'a>(
    (family, version, variant): (&str, [u32; 3], &str),
    available: impl Iterator<Item = &'a str>,
    same_version_key: Option<&str>,
) -> Option<&'a str> {
    available
        .filter_map(|candidate| {
            let other = model_key(candidate);
            let (name, v, suffix) = kiro_version(&other)?;
            let matches_version = v < version || (v == version && same_version_key.is_some());
            (name == family && suffix == variant && matches_version)
                .then_some(((v, same_version_key == Some(other.as_str())), candidate))
        })
        .max_by(|(a, left), (b, right)| a.cmp(b).then_with(|| compare_token_matches(left, right)))
        .map(|(_, id)| id)
}

/// Retry only a strictly lower version after an upstream capacity failure.
/// A deployment date or equivalent alias cannot make the failed model a retry.
pub fn lower_kiro_model<'a>(
    model: &str,
    available: impl Iterator<Item = &'a str>,
) -> Option<&'a str> {
    select_kiro_version(kiro_version(&model_key(model))?, available, None)
}

/// Resolve a client model name against the IDs in a Kiro catalog.
pub fn resolve_dynamic_model(model: &str, available: &[String]) -> Option<String> {
    if available.is_empty() {
        return None;
    }
    if let Some(exact) = available
        .iter()
        .find(|candidate| candidate.eq_ignore_ascii_case(model))
    {
        return Some(exact.clone());
    }
    let model = strip_discovery_prefix(model);
    let requested = normalize_model_name(model);
    if let Some(exact) = available
        .iter()
        .find(|candidate| normalize_model_name(candidate) == requested)
    {
        return Some(exact.clone());
    }
    // Compare versions before prefixes: Opus 5.5 is closer to 5.6 than 5.
    // Keep the provider ID and never upgrade or change variants through
    // the looser matching used below for unversioned aliases.
    let key = model_key(model);
    if let Some(version) = kiro_version(&key) {
        return select_kiro_version(version, available.iter().map(String::as_str), Some(&key))
            .map(str::to_owned);
    }
    let prefixed = available
        .iter()
        .filter(|candidate| {
            let normalized = normalize_model_name(candidate);
            prefix_version_match(&requested, &normalized)
                || prefix_version_match(&normalized, &requested)
        })
        .max_by(
            |left, right| match (model_family(left), model_family(right)) {
                (Some((left_family, left_version)), Some((right_family, right_version)))
                    if left_family == right_family =>
                {
                    compare_version(&left_version, &right_version)
                }
                _ => normalize_model_name(left).cmp(&normalize_model_name(right)),
            },
        );
    if let Some(candidate) = prefixed {
        return Some(candidate.clone());
    }
    // Some clients put the Claude family after the version
    // (`claude-4.6-sonnet`) while Kiro returns it before the version
    // (`claude-sonnet-4.6`). Treat separators and token order as aliases of
    // the same discovered model, but keep family isolation so Opus, Sonnet,
    // and Haiku can never resolve across one another.
    if let Some(candidate) = available
        .iter()
        .filter(|candidate| token_model_match(model, candidate))
        .max_by(|left, right| compare_token_matches(left, right))
    {
        return Some(candidate.clone());
    }
    let family = model_family(model)?;
    available
        .iter()
        .filter_map(|candidate| {
            let (candidate_family, version) = model_family(candidate)?;
            (candidate_family == family.0).then_some((version, candidate))
        })
        .max_by(|left, right| compare_version(&left.0, &right.0))
        .map(|(_, candidate)| candidate.clone())
}

fn model_tokens(model: &str) -> Vec<String> {
    model
        .to_ascii_lowercase()
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty() && *token != "latest" && *token != "model")
        .map(str::to_owned)
        .collect()
}

fn token_model_match(requested: &str, candidate: &str) -> bool {
    const CLAUDE_FAMILIES: [&str; 3] = ["opus", "sonnet", "haiku"];
    let requested = model_tokens(requested);
    let candidate = model_tokens(candidate);
    if requested.is_empty() || !requested.iter().all(|token| candidate.contains(token)) {
        return false;
    }
    CLAUDE_FAMILIES.iter().all(|family| {
        requested.iter().any(|token| token == family)
            == candidate.iter().any(|token| token == family)
    })
}

fn compare_token_matches(left: &str, right: &str) -> std::cmp::Ordering {
    match (model_family(left), model_family(right)) {
        (Some((left_family, left_version)), Some((right_family, right_version)))
            if left_family == right_family =>
        {
            compare_version(&left_version, &right_version)
                .then_with(|| right.len().cmp(&left.len()))
                .then_with(|| left.cmp(right))
        }
        _ => right.len().cmp(&left.len()).then_with(|| left.cmp(right)),
    }
}

pub fn can_resolve_dynamic_model(model: &str, available: &[String]) -> bool {
    resolve_dynamic_model(model, available).is_some()
}

/// Claude Code discovers only IDs containing `claude` or `anthropic`.
pub fn claude_discovery_model_id(model: &str) -> String {
    let lower = model.to_ascii_lowercase();
    if lower.contains("claude") || lower.contains("anthropic") {
        model.into()
    } else {
        format!("anthropic.{model}")
    }
}

/// Remove the Claude discovery prefix before matching a Kiro model or its ACL.
pub fn strip_discovery_prefix(model: &str) -> &str {
    model
        .get(..10)
        .filter(|prefix| prefix.eq_ignore_ascii_case("anthropic."))
        .map(|_| &model[10..])
        .unwrap_or(model)
}

fn normalize_model_name(model: &str) -> String {
    let normalized = model
        .trim()
        .to_ascii_lowercase()
        .replace(['_', '.'], "-")
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    expand_compact_claude_alias(&normalized).unwrap_or(normalized)
}

/// Expands common client shorthands such as `opus5` and `sonnet4.6` into the
/// same normalized family/version shape as Kiro's canonical model IDs. Only
/// recognized Claude families followed exclusively by a numeric version are
/// expanded, so arbitrary model names remain untouched.
fn expand_compact_claude_alias(normalized: &str) -> Option<String> {
    let alias = normalized
        .strip_prefix("claude-")
        .or_else(|| normalized.strip_prefix("claude"))
        .unwrap_or(normalized);
    for family in ["opus", "sonnet", "haiku"] {
        let Some(version) = alias.strip_prefix(family) else {
            continue;
        };
        let version = version.strip_prefix('-').unwrap_or(version);
        if version.is_empty()
            || !version
                .chars()
                .all(|character| character.is_ascii_digit() || matches!(character, '-' | '.'))
            || !version.chars().any(|character| character.is_ascii_digit())
        {
            return None;
        }
        let version = version
            .replace('.', "-")
            .split('-')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-");
        return Some(format!("claude-{family}-{version}"));
    }
    None
}

fn prefix_version_match(longer: &str, shorter: &str) -> bool {
    let Some(rest) = longer.strip_prefix(shorter) else {
        return false;
    };
    rest.is_empty()
        || rest
            .strip_prefix('-')
            .and_then(|rest| rest.chars().next())
            .is_some_and(|next| next.is_ascii_digit())
}

fn model_family(model: &str) -> Option<(String, Vec<u32>)> {
    let normalized = normalize_model_name(model);
    let parts = normalized.split('-').collect::<Vec<_>>();
    let first_version = parts
        .iter()
        .position(|part| part.chars().next().is_some_and(|ch| ch.is_ascii_digit()))?;
    if first_version == 0 {
        return None;
    }
    let family = parts[..first_version].join("-");
    let version = parts[first_version..]
        .iter()
        .take_while(|part| part.chars().all(|ch| ch.is_ascii_digit()))
        .filter_map(|part| part.parse().ok())
        .collect::<Vec<_>>();
    (!version.is_empty()).then_some((family, version))
}

fn compare_version(left: &[u32], right: &[u32]) -> std::cmp::Ordering {
    (0..left.len().max(right.len()))
        .map(|index| {
            left.get(index)
                .copied()
                .unwrap_or_default()
                .cmp(&right.get(index).copied().unwrap_or_default())
        })
        .find(|ordering| !ordering.is_eq())
        .unwrap_or(std::cmp::Ordering::Equal)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRoute {
    pub original: String,
    pub mapped: String,
    pub rule: Option<String>,
    /// Index of the matched rule in the configuration slice. This lets the
    /// provider gateway inspect the exact rule without relying on display
    /// names, which are not required to be unique in legacy configurations.
    pub rule_index: Option<usize>,
}

/// Provider-aware conditions used by the shared model mapping engine.
#[derive(Debug, Clone, Copy, Default)]
pub struct ModelMappingContext<'a> {
    pub provider_id: &'a str,
    pub service_id: Option<&'a str>,
    pub api_key_id: Option<&'a str>,
    pub remaining_percent: Option<f64>,
}

pub fn map_model(
    model: &str,
    rules: &[ModelMappingRule],
    api_key_id: Option<&str>,
    remaining_percent: Option<f64>,
    default_model: &str,
) -> ModelRoute {
    map_model_for_provider(
        model,
        rules,
        ModelMappingContext {
            provider_id: "kiro",
            service_id: None,
            api_key_id,
            remaining_percent,
        },
        default_model,
    )
}

/// Applies the same mapping rules for any provider while preserving the legacy
/// rule scope (`providers = []` means Kiro only).
pub fn map_model_for_provider(
    model: &str,
    rules: &[ModelMappingRule],
    context: ModelMappingContext<'_>,
    default_model: &str,
) -> ModelRoute {
    map_model_with_groups(model, rules, context, default_model, true)
}

/// The target of a conditional failover is referenced by name. Its normal
/// source glob is not an authorization condition, but all other constraints
/// (including the current local time) must still hold at send time.
pub fn mapping_scope_matches(rule: &ModelMappingRule, context: ModelMappingContext<'_>) -> bool {
    let provider_matches = if rule.providers.is_empty() {
        context.provider_id == "kiro"
    } else {
        rule.providers.iter().any(|id| id == context.provider_id)
    };
    rule.enabled
        && provider_matches
        && rule.matches_service(context.service_id)
        && rule.api_key_ids.as_ref().is_none_or(|ids| {
            ids.is_empty()
                || context
                    .api_key_id
                    .is_some_and(|id| ids.iter().any(|key| key == id))
        })
        && rule.max_remaining_credit_percent.is_none_or(|maximum| {
            context
                .remaining_percent
                .is_some_and(|value| value < maximum)
        })
        && schedule_active(rule.schedule.as_ref())
}

pub fn mapping_matches(
    rule: &ModelMappingRule,
    model: &str,
    context: ModelMappingContext<'_>,
) -> bool {
    rule.kind != "fallback"
        && mapping_scope_matches(rule, context)
        && rule.source_models.iter().any(|pattern| {
            glob(pattern, model)
                || glob(pattern, strip_discovery_prefix(model))
                || (rule.target_account_group.is_some()
                    && !pattern.contains('*')
                    && crosslane_core::model_policy::model_key(pattern)
                        == crosslane_core::model_policy::model_key(model))
        })
}

/// Resolve the winning rule without drawing a weighted target. A bound
/// account group must filter its candidates for permission and availability
/// before drawing, and must not fall through to a lower-priority rule if
/// that set is empty. Equal priorities retain configuration order.
pub fn first_mapping(
    model: &str,
    rules: &[ModelMappingRule],
    context: ModelMappingContext<'_>,
    include_groups: bool,
) -> Option<usize> {
    first_matching_rule(model, rules, context, include_groups, |_| true)
}

fn first_matching_rule(
    model: &str,
    rules: &[ModelMappingRule],
    context: ModelMappingContext<'_>,
    include_groups: bool,
    eligible: impl Fn(&ModelMappingRule) -> bool,
) -> Option<usize> {
    rules
        .iter()
        .enumerate()
        .filter(|(_, rule)| include_groups || rule.target_account_group.is_none())
        .filter(|(_, rule)| mapping_matches(rule, model, context) && eligible(rule))
        .min_by_key(|(_, rule)| rule.priority)
        .map(|(index, _)| index)
}

pub fn fallback_pattern_matches(pattern: &str, model: &str) -> bool {
    glob(
        strip_discovery_prefix(pattern),
        strip_discovery_prefix(model),
    ) || !pattern.contains('*')
        && crosslane_core::model_policy::model_key(pattern)
            == crosslane_core::model_policy::model_key(model)
}

/// Intersect the automatic policy with the winning operator selector.
/// A fallback is never eligible for ordinary mapping, even in observe mode.
pub fn failover_matches(
    rule: &crosslane_core::config::FailoverConfig,
    model: &str,
    ctx: ModelMappingContext<'_>,
) -> bool {
    rule.enabled
        && rule
            .service_ids
            .iter()
            .any(|s| Some(s.as_str()) == ctx.service_id)
        && rule
            .api_key_ids
            .iter()
            .any(|s| Some(s.as_str()) == ctx.api_key_id)
        && rule.matches_source(model)
        && rule.selector.as_ref().is_none_or(|m| {
            mapping_scope_matches(m, ctx)
                && m.source_models
                    .iter()
                    .any(|p| fallback_pattern_matches(p, model))
        })
}

/// Only load balancers draw beyond the first target. Zero-weight entries
/// never contribute a primary to automatic Kiro scheduling.
pub fn selectable_targets(rule: &ModelMappingRule) -> impl Iterator<Item = &str> {
    rule.target_models
        .iter()
        .enumerate()
        .filter_map(|(i, target)| {
            let selected = if rule.kind == "loadbalance" {
                rule.weights.as_ref().and_then(|w| w.get(i)) != Some(&0)
            } else {
                i == 0
            };
            selected.then_some(target.as_str())
        })
}

fn claude_model(id: &str) -> bool {
    let local = id.strip_prefix("kiro/").unwrap_or(id);
    let lower = strip_discovery_prefix(local).to_ascii_lowercase();
    !local.contains('/')
        && lower
            .strip_prefix("claude")
            .is_some_and(|tail| tail.starts_with(['-', '.', '_']))
}

fn only_claude_targets(rule: &ModelMappingRule) -> bool {
    let mut targets = selectable_targets(rule);
    matches!(rule.kind.as_str(), "replace" | "alias" | "loadbalance")
        && rule.max_remaining_credit_percent.is_none()
        && rule.target_account_group.is_none()
        // Mixed-provider rules remain locked at the gateway, even while a
        // remote branch is at zero. Its weight can change during a batch.
        && rule.target_models.iter().all(|id| !id.strip_prefix("kiro/").unwrap_or(id).contains('/'))
        && targets.next().is_some_and(claude_model)
        && targets.all(claude_model)
}

/// Used before a specific request is known, e.g. when negotiating a daemon
/// upgrade. A wildcard with a partial prefix can also match a Claude input.
pub fn can_map_claude(rule: &ModelMappingRule) -> bool {
    rule.enabled
        && (rule.providers.is_empty() || rule.providers.iter().any(|p| p == "kiro"))
        && rule.source_models.iter().any(|id| {
            let source = strip_discovery_prefix(id);
            claude_model(source)
                || source
                    .split_once('*')
                    .is_some_and(|(p, _)| "claude".starts_with(p))
        })
        && only_claude_targets(rule)
}

/// Only an intra-Kiro Claude rewrite may inherit the automatic policy.
/// Mixed provider/family draws, strict, credit and grouped routes stay bound.
pub fn maps_claude(rule: &ModelMappingRule, input: &str) -> bool {
    claude_model(input) && only_claude_targets(rule)
}

/// A legacy list may approve the scheduled primary but not the client's
/// original model. Resolve the first ordinary rule once without blanket
/// redirects. Never follow a second rewrite or draw a weighted branch here.
fn capacity_covers_request(
    config: &crosslane_core::config::Config,
    context: ModelMappingContext<'_>,
    model: &str,
) -> bool {
    let (Some(service), Some(key)) = (context.service_id, context.api_key_id) else {
        return false;
    };
    let Some(rule) = config.pool.untagged.as_ref().and_then(|p| {
        p.claude.failover.iter().find(|r| {
            r.automatic
                && r.enabled
                && r.service_ids.iter().any(|id| id == service)
                && r.api_key_ids.iter().any(|id| id == key)
        })
    }) else {
        return false;
    };
    if rule.claude_wildcard() {
        return rule.matches_source(model);
    }
    let covered = |id: &str| resolve_model_alias(id, &rule.source_models).is_some();
    if covered(model) {
        return true;
    }
    let target = &config.pool.capacity_failover.target_model;
    let winner = first_matching_rule(
        model,
        &config.model_mapping,
        ModelMappingContext {
            remaining_percent: None,
            ..context
        },
        true,
        |m| !m.legacy_capacity_mapping(target),
    );
    winner.is_some_and(|i| {
        let mapping = &config.model_mapping[i];
        maps_claude(mapping, model)
            && selectable_targets(mapping).all(|id| covered(id.strip_prefix("kiro/").unwrap_or(id)))
    })
}

/// A legacy Claude wildcard pointing directly at the configured backup must
/// not bypass Claude-first selection. Leave every other rule and every other
/// service/provider unchanged, including explicit model-specific overrides.
pub fn capacity_replaces_mapping(
    config: &crosslane_core::config::Config,
    context: ModelMappingContext<'_>,
    model: &str,
    mapping: &ModelMappingRule,
) -> bool {
    context.provider_id == "kiro"
        && mapping.legacy_capacity_mapping(&config.pool.capacity_failover.target_model)
        && capacity_covers_request(config, context, model)
}

/// Remove only the old unconditional backup mapping *before* resolving
/// priorities. A more specific operator rule can follow it in the file.
/// Keep the original index for reservation checks and weighted draws.
pub fn first_routing_mapping(
    model: &str,
    config: &crosslane_core::config::Config,
    context: ModelMappingContext<'_>,
    include_groups: bool,
    capacity: bool,
) -> Option<usize> {
    let skip_blanket = std::cell::LazyCell::new(|| capacity_covers_request(config, context, model));
    first_matching_rule(
        model,
        &config.model_mapping,
        context,
        include_groups,
        |rule| {
            !capacity
                || context.provider_id != "kiro"
                || !rule.legacy_capacity_mapping(&config.pool.capacity_failover.target_model)
                || !*skip_blanket
        },
    )
}

/// Draw the selected ordinary mapping once, using the same precedence as
/// conditional routing. Neither the fallback nor a group rule is a draw.
pub fn map_routing_model(
    model: &str,
    config: &crosslane_core::config::Config,
    context: ModelMappingContext<'_>,
    capacity: bool,
) -> ModelRoute {
    if !capacity {
        return map_model_with_groups(model, &config.model_mapping, context, "", false);
    }
    let index = first_routing_mapping(model, config, context, false, true);
    let rules = index.map_or(&[][..], |i| std::slice::from_ref(&config.model_mapping[i]));
    let mut route = map_model_with_groups(model, rules, context, "", false);
    route.rule_index = route.rule_index.and(index);
    route
}

/// Allow the serving plane to skip proposed group rules in observe mode.
/// CLI inspection uses the unfiltered entry point above.
pub fn map_model_with_groups(
    model: &str,
    rules: &[ModelMappingRule],
    context: ModelMappingContext<'_>,
    default_model: &str,
    include_groups: bool,
) -> ModelRoute {
    let mut ordered = rules
        .iter()
        .enumerate()
        .filter(|(_, rule)| rule.enabled && (include_groups || rule.target_account_group.is_none()))
        .collect::<Vec<_>>();
    ordered.sort_by_key(|(_, rule)| rule.priority);
    for (rule_index, rule) in ordered {
        if !mapping_matches(rule, model, context) {
            continue;
        }
        if let Some(mapped) = choose_target(rule) {
            let mapped = mapped
                .split_once('/')
                .filter(|(provider, _)| *provider == context.provider_id)
                .map_or(mapped.as_str(), |(_, model)| model)
                .to_owned();
            return ModelRoute {
                original: model.into(),
                mapped,
                rule: Some(rule.name.clone()),
                rule_index: Some(rule_index),
            };
        }
    }
    ModelRoute {
        original: model.into(),
        mapped: if default_model.trim().is_empty() {
            strip_discovery_prefix(model).into()
        } else {
            default_model.into()
        },
        rule: None,
        rule_index: None,
    }
}

/// Matches a model permission pattern using the mapping engine's anchored glob
/// semantics.
pub fn model_glob_matches(pattern: &str, model: &str) -> bool {
    glob(pattern, model)
}

pub fn schedule_active(schedule: Option<&ModelMappingSchedule>) -> bool {
    let Some(schedule) = schedule else {
        return true;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0);
    let (day, minutes) = local_day_and_minutes(now / 1_000);
    schedule_active_at(schedule, now, day, minutes)
}

fn schedule_mode(schedule: &ModelMappingSchedule) -> &str {
    if schedule.mode == "always"
        && (schedule.start.is_some()
            || schedule.end.is_some()
            || schedule.start_minutes.is_some()
            || schedule.end_minutes.is_some()
            || schedule.days.is_some()
            || schedule.days_of_week.is_some())
    {
        "daily"
    } else if schedule.mode == "always"
        && (schedule.start_at.is_some() || schedule.end_at.is_some())
    {
        "range"
    } else {
        schedule.mode.as_str()
    }
}

fn schedule_active_at(
    schedule: &ModelMappingSchedule,
    timestamp_ms: i64,
    day: u8,
    minutes: u16,
) -> bool {
    match schedule_mode(schedule) {
        "range" => {
            schedule.start_at.is_none_or(|start| timestamp_ms >= start)
                && schedule.end_at.is_none_or(|end| timestamp_ms <= end)
        }
        "daily" => {
            let configured_days = schedule.days_of_week.clone().or_else(|| {
                schedule.days.as_ref().map(|days| {
                    days.iter()
                        .filter_map(|day| parse_weekday(day))
                        .collect::<Vec<_>>()
                })
            });
            if configured_days
                .as_ref()
                .is_some_and(|days| !days.is_empty() && !days.contains(&day))
            {
                return false;
            }
            let start = schedule
                .start_minutes
                .or_else(|| schedule.start.as_deref().and_then(parse_clock));
            let end = schedule
                .end_minutes
                .or_else(|| schedule.end.as_deref().and_then(parse_clock));
            match (start, end) {
                (Some(start), Some(end)) if start <= end => minutes >= start && minutes < end,
                (Some(start), Some(end)) => minutes >= start || minutes < end,
                _ => true,
            }
        }
        _ => true,
    }
}

fn parse_clock(value: &str) -> Option<u16> {
    let (hour, minute) = value.split_once(':')?;
    let hour = hour.parse::<u16>().ok()?;
    let minute = minute.parse::<u16>().ok()?;
    (hour < 24 && minute < 60).then(|| hour * 60 + minute)
}

fn parse_weekday(value: &str) -> Option<u8> {
    match value.trim().to_ascii_lowercase().as_str() {
        "sun" | "sunday" => Some(0),
        "mon" | "monday" => Some(1),
        "tue" | "tues" | "tuesday" => Some(2),
        "wed" | "wednesday" => Some(3),
        "thu" | "thur" | "thurs" | "thursday" => Some(4),
        "fri" | "friday" => Some(5),
        "sat" | "saturday" => Some(6),
        _ => None,
    }
}

#[cfg(unix)]
fn local_day_and_minutes(timestamp: i64) -> (u8, u16) {
    // Infer time_t from the target ABI (including musl time64).
    let local_time = timestamp as _;
    if i128::from(local_time) != i128::from(timestamp) {
        return utc_day_and_minutes(timestamp);
    }
    let mut output = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: localtime_r writes one tm to the provided non-null output pointer.
    let result = unsafe { libc::localtime_r(&local_time, output.as_mut_ptr()) };
    if result.is_null() {
        return utc_day_and_minutes(timestamp);
    }
    // SAFETY: a non-null localtime_r result initialized the output value.
    let output = unsafe { output.assume_init() };
    (
        output.tm_wday.clamp(0, 6) as u8,
        (output.tm_hour.clamp(0, 23) * 60 + output.tm_min.clamp(0, 59)) as u16,
    )
}

#[cfg(not(unix))]
fn local_day_and_minutes(timestamp: i64) -> (u8, u16) {
    utc_day_and_minutes(timestamp)
}

fn utc_day_and_minutes(timestamp: i64) -> (u8, u16) {
    let seconds = timestamp.rem_euclid(86_400);
    let days = timestamp.div_euclid(86_400);
    (((days + 4).rem_euclid(7)) as u8, (seconds / 60) as u16)
}

fn choose_target(rule: &ModelMappingRule) -> Option<String> {
    if rule.target_models.is_empty() {
        return None;
    }
    if rule.kind != "loadbalance" || rule.target_models.len() == 1 {
        return rule.target_models.first().cloned();
    }
    let weights = rule
        .weights
        .clone()
        .filter(|weights| weights.len() == rule.target_models.len())
        .unwrap_or_else(|| vec![1; rule.target_models.len()]);
    let distribution = WeightedIndex::new(weights.into_iter().map(u64::from)).ok()?;
    Some(rule.target_models[distribution.sample(&mut rand::thread_rng())].clone())
}

fn glob(pattern: &str, value: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    match pattern.split_once('*') {
        Some((prefix, suffix)) => value.starts_with(prefix) && value.ends_with(suffix),
        None => pattern.eq_ignore_ascii_case(value),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingReason {
    ClientDisabled,
    ModelDisabled,
    /// No recognized upstream parameter schema; not a claim about model reasoning.
    ModelControlsUnavailable,
    Standard,
}

pub fn should_enable_thinking(client_enabled: bool, model_enabled: bool) -> (bool, ThinkingReason) {
    if !client_enabled {
        return (false, ThinkingReason::ClientDisabled);
    }
    if !model_enabled {
        return (false, ThinkingReason::ModelDisabled);
    }
    (true, ThinkingReason::Standard)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThinkingDecision {
    pub enabled: bool,
    pub reason: ThinkingReason,
    pub effort: Option<String>,
}

impl ThinkingDecision {
    /// Only explicit policy decisions survive model resolution. An alias may
    /// lack a schema even when the account's final target supports thinking.
    /// The accepted attempt must still have sent native thinking controls.
    pub fn policy_allows_thinking(&self) -> bool {
        matches!(
            self.reason,
            ThinkingReason::Standard | ThinkingReason::ModelControlsUnavailable
        )
    }
}

pub fn thinking_enabled_for_model(
    model: &str,
    modes: &std::collections::BTreeMap<String, bool>,
) -> bool {
    modes
        .iter()
        .find(|(key, _)| {
            model.eq_ignore_ascii_case(key)
                || model
                    .to_ascii_lowercase()
                    .starts_with(&format!("{}-", key.to_ascii_lowercase()))
        })
        .map(|(_, enabled)| *enabled)
        .unwrap_or(true)
}

pub fn apply_adaptive_thinking(
    payload: &mut crate::KiroPayload,
    additional_fields_schema: Option<&serde_json::Value>,
    model_enabled: bool,
) -> ThinkingDecision {
    // Rebuild from immutable client intent, never from a previous model's
    // transformed fields (which may have a different path or effort enum).
    let intent = payload.model_request_intent.as_ref();
    let client_enabled = intent.is_some_and(|intent| intent.thinking_requested());
    // The reference never switches thinking off just because this is a tool
    // result or control turn. Keep only the explicit operator-level deny rule.
    let (enabled, reason) = should_enable_thinking(client_enabled, model_enabled);
    if !enabled {
        // Match the reference gateway's omission policy. In particular, do not
        // invent a reasoning.effort=none or thinking:disabled Kiro extension.
        // Response filtering also suppresses unsolicited default reasoning.
        payload.additional_model_request_fields = None;
        return ThinkingDecision {
            enabled,
            reason,
            effort: None,
        };
    }

    let thinking = intent.and_then(|intent| intent.thinking.as_ref());
    let explicit_effort = intent.and_then(|intent| intent.effort.as_deref());
    let Some((fields, effort)) =
        native_thinking_fields(thinking, explicit_effort, additional_fields_schema)
    else {
        // Kiro rejects even an empty additionalModelRequestFields object for
        // models such as Haiku 4.5. Omit the entire field, including any stale
        // controls from an earlier target, but preserve the original intent.
        payload.additional_model_request_fields = None;
        return ThinkingDecision {
            enabled: false,
            reason: ThinkingReason::ModelControlsUnavailable,
            effort: None,
        };
    };
    payload.additional_model_request_fields = Some(fields);
    ThinkingDecision {
        enabled: true,
        reason,
        effort: Some(effort),
    }
}

fn native_thinking_fields(
    thinking: Option<&crate::ThinkingConfig>,
    explicit_effort: Option<&str>,
    schema: Option<&serde_json::Value>,
) -> Option<(serde_json::Value, String)> {
    // Like chaogei/Kiro-account-manager, metadata chooses a known thinking
    // dialect only when it actually advertises effort values. It is not a
    // complete JSON Schema allowlist (output_config also requires thinking).
    for path in ["output_config", "reasoning"] {
        let field_schema = schema.and_then(|schema| schema.get("properties")?.get(path));
        let allowed = effort_values(field_schema);
        if allowed.is_empty() {
            continue;
        }
        let requested = explicit_effort
            .map(str::to_ascii_lowercase)
            .or_else(|| {
                thinking
                    .filter(|thinking| thinking.r#type == "enabled")
                    .and_then(|thinking| thinking.budget_tokens)
                    .map(|budget| budget_to_effort(budget).to_owned())
            })
            // getThinkingConfig in the reference does not read JSON Schema's
            // default, so an otherwise unspecified effort is always high.
            .unwrap_or_else(|| "high".into());
        let effort = select_effort(&requested, &allowed).to_owned();
        let fields = if path == "output_config" {
            serde_json::json!({
                "thinking": {"type":"adaptive", "display":"summarized"},
                "output_config": {"effort":effort}
            })
        } else {
            serde_json::json!({"reasoning":{"effort":effort}})
        };
        return Some((fields, effort));
    }

    // Deliberately diverge from the reference's adaptive fallback. Client
    // intent (or an operator allow rule) is not evidence of upstream support.
    // Missing, incomplete and unrecognized schemas must not invent controls.
    None
}

fn effort_values(schema: Option<&serde_json::Value>) -> Vec<&str> {
    schema
        .and_then(|schema| schema.pointer("/properties/effort/enum"))
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .collect()
}

fn select_effort<'a>(requested: &'a str, allowed: &'a [&'a str]) -> &'a str {
    if allowed.contains(&requested) {
        return requested;
    }
    // Preserve the advertised ordering, exactly as the reference does. Its
    // implementation selects the final entry, not the nearest numeric rank.
    allowed
        .last()
        .copied()
        .filter(|effort| !effort.is_empty())
        .unwrap_or("high")
}

fn budget_to_effort(budget: u32) -> &'static str {
    match budget {
        0..=4_000 => "low",
        4_001..=16_000 => "medium",
        16_001..=64_000 => "high",
        _ => "xhigh",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_zero_weight_local_targets_are_ignored_for_claude_scheduling() {
        let mut rule = ModelMappingRule {
            kind: "loadbalance".into(),
            source_models: vec!["claude-opus*".into()],
            target_models: vec!["kiro/claude-sonnet-5".into(), "kiro/gpt-5.6-terra".into()],
            weights: Some(vec![1, 0]),
            ..Default::default()
        };
        assert!(maps_claude(&rule, "claude-opus-5"));
        assert!(can_map_claude(&rule));
        rule.weights = Some(vec![1, 1]);
        assert!(!maps_claude(&rule, "claude-opus-5"));
        rule.weights = Some(vec![1, 0]);
        rule.target_models[1] = "copilot/gpt-test".into();
        assert!(!maps_claude(&rule, "claude-opus-5"));
        assert!(!can_map_claude(&rule));
    }

    #[test]
    fn wildcard_match_is_anchored() {
        assert!(glob("claude-*", "claude-sonnet-4"));
        assert!(!glob("claude-*", "x-claude-sonnet-4"));
    }

    #[test]
    fn excluded_services_skip_only_the_matching_rule() {
        let mut rules = [
            ModelMappingRule {
                name: "first".into(),
                source_models: vec!["*".into()],
                target_models: vec!["fast".into()],
                excluded_service_ids: vec!["svc_a".into(), "svc_b".into()],
                ..Default::default()
            },
            ModelMappingRule {
                name: "second".into(),
                source_models: vec!["*".into()],
                target_models: vec!["other".into()],
                priority: 1,
                ..Default::default()
            },
        ];
        let check = |rules: &[ModelMappingRule], service_id, expected| {
            let context = ModelMappingContext {
                provider_id: "kiro",
                service_id,
                ..Default::default()
            };
            assert_eq!(first_mapping("source", rules, context, true), expected);
            let route = map_model_for_provider("source", rules, context, "");
            assert_eq!(route.rule_index, expected);
            assert_eq!(
                route.mapped,
                expected.map_or("source", |i| &rules[i].target_models[0])
            );
        };
        check(&rules, Some("svc_a"), Some(1));
        check(&rules[..1], Some("svc_b"), None);
        check(&rules, Some("svc_new"), Some(0));
        check(&rules, None, Some(0));
        rules[0].service_ids = vec!["svc_a".into(), "svc_c".into()];
        check(&rules, Some("svc_a"), Some(1));
        check(&rules, Some("svc_c"), Some(0));
        check(&rules, Some("svc_new"), Some(1));
        check(&rules, None, Some(1));
    }

    #[test]
    fn grouped_rules_do_not_shadow_legacy_routes_until_enabled() {
        let rules = [
            ModelMappingRule {
                name: "scoped".into(),
                priority: 1,
                source_models: vec!["claude-sonnet-5".into()],
                target_models: vec!["kiro/gpt-5.6-sol".into()],
                service_ids: vec!["production".into()],
                api_key_ids: Some(vec!["allowed".into()]),
                target_account_group: Some(crosslane_core::config::AccountGroup::NonClaude),
                ..Default::default()
            },
            ModelMappingRule {
                name: "legacy".into(),
                priority: 1,
                source_models: vec!["claude-*".into()],
                target_models: vec!["claude-opus-5".into()],
                ..Default::default()
            },
        ];
        let context = ModelMappingContext {
            provider_id: "kiro",
            service_id: Some("production"),
            api_key_id: Some("allowed"),
            remaining_percent: None,
        };
        let input = "anthropic.claude-sonnet-5";
        assert_eq!(first_mapping(input, &rules, context, true), Some(0));
        assert_eq!(first_mapping(input, &rules, context, false), Some(1));
        assert_eq!(
            map_model_with_groups(input, &rules, context, "", false).mapped,
            "claude-opus-5"
        );
        assert_eq!(
            map_model_with_groups(input, &rules, context, "", true).mapped,
            "gpt-5.6-sol"
        );
        assert_eq!(first_mapping("sonnet5", &rules, context, true), Some(0));
        assert_eq!(first_mapping("sonnet5.5", &rules, context, true), None);
        assert_eq!(
            first_mapping(
                input,
                &rules,
                ModelMappingContext {
                    api_key_id: Some("other"),
                    ..context
                },
                true
            ),
            Some(1)
        );
        assert_eq!(
            first_mapping(
                input,
                &rules,
                ModelMappingContext {
                    provider_id: "copilot",
                    ..context
                },
                true
            ),
            None
        );
        assert_eq!(first_mapping("gpt-5.6-sol", &rules, context, true), None);
    }

    #[test]
    fn explicit_client_disable_takes_precedence() {
        assert_eq!(
            should_enable_thinking(false, true),
            (false, ThinkingReason::ClientDisabled)
        );
    }

    #[test]
    fn explicit_operator_disable_takes_precedence() {
        assert_eq!(
            should_enable_thinking(true, false),
            (false, ThinkingReason::ModelDisabled)
        );
    }

    #[test]
    fn unavailable_model_controls_are_omitted_for_both_protocols() {
        for model in ["claude-haiku-4.5", "unknown-model"] {
            for schema in [
                None,
                Some(serde_json::Value::Null),
                Some(serde_json::json!({"properties":{}})),
                Some(serde_json::json!({"properties":{"thinking":{"type":"object"}}})),
                Some(
                    serde_json::json!({"properties":{"output_config":{"properties":{
                        "effort":{"enum":[]}
                    }}}}),
                ),
                Some(serde_json::json!({"properties":{"reasoning":{"properties":{
                    "effort":{"enum":[null,42,""]}
                }}}})),
            ] {
                for control in [
                    serde_json::json!({"thinking":{"type":"adaptive"}}),
                    serde_json::json!({"thinking":{"type":"enabled","budget_tokens":1024}}),
                    serde_json::json!({"thinking":{"type":"disabled"}}),
                    serde_json::json!({"reasoning_effort":"high"}),
                ] {
                    let mut request = serde_json::json!({
                        "model":model, "max_tokens":4096,
                        "messages":[{"role":"user","content":"pong"}]
                    });
                    request
                        .as_object_mut()
                        .unwrap()
                        .extend(control.as_object().unwrap().clone());
                    let mut options = crate::TranslationOptions::new(model, "AI_EDITOR");
                    options.additional_model_request_fields_schema = schema.clone();
                    let openai: crate::OpenAiRequest =
                        serde_json::from_value(request.clone()).unwrap();
                    crate::validate_openai(&openai).unwrap();
                    let mut payloads = vec![crate::openai_to_kiro(&openai, &options)];
                    if control.get("reasoning_effort").is_none() {
                        let claude: crate::ClaudeRequest = serde_json::from_value(request).unwrap();
                        crate::validate_claude(&claude).unwrap();
                        payloads.push(crate::claude_to_kiro(&claude, &options));
                    }
                    for mut payload in payloads {
                        let wire = serde_json::to_value(&payload).unwrap();
                        assert!(
                            wire.get("additionalModelRequestFields").is_none(),
                            "model={model} schema={schema:?} control={control}: {wire}"
                        );
                        // Re-preparation must also remove fields left by an earlier model.
                        payload.additional_model_request_fields = Some(serde_json::json!({
                            "thinking":{"type":"adaptive"}, "output_config":{"effort":"high"}
                        }));
                        let decision = apply_adaptive_thinking(&mut payload, schema.as_ref(), true);
                        assert!(!decision.enabled);
                        assert_eq!(
                            decision.policy_allows_thinking(),
                            control["thinking"]["type"] != "disabled"
                        );
                        assert_eq!(
                            decision.reason,
                            if control.pointer("/thinking/type")
                                == Some(&serde_json::json!("disabled"))
                            {
                                ThinkingReason::ClientDisabled
                            } else {
                                ThinkingReason::ModelControlsUnavailable
                            }
                        );
                        assert!(!payload.thinking_enabled());
                        assert!(serde_json::to_value(&payload)
                            .unwrap()
                            .get("additionalModelRequestFields")
                            .is_none());
                        assert!(payload.model_request_intent.is_some());
                    }
                }
            }
        }
    }

    #[test]
    fn recognized_model_controls_are_not_blocked_by_a_model_name_heuristic() {
        let request: crate::ClaudeRequest = serde_json::from_value(serde_json::json!({
            "model":"claude-haiku-4.5", "max_tokens":4096,
            "thinking":{"type":"adaptive"},
            "messages":[{"role":"user","content":"explain"}]
        }))
        .unwrap();
        let mut payload = crate::claude_to_kiro(
            &request,
            &crate::TranslationOptions::new("claude-haiku-4.5", "AI_EDITOR"),
        );
        // Hypothetical future support: metadata, not a Haiku denylist, is authoritative.
        let schema = serde_json::json!({"properties":{"reasoning":{"properties":{
            "effort":{"enum":["low","high"]}
        }}}});
        let decision = apply_adaptive_thinking(&mut payload, Some(&schema), true);
        assert!(decision.enabled);
        assert_eq!(
            payload.additional_model_request_fields,
            Some(serde_json::json!({"reasoning":{"effort":"high"}}))
        );
        let denied = apply_adaptive_thinking(&mut payload, Some(&schema), false);
        assert_eq!(denied.reason, ThinkingReason::ModelDisabled);
        assert!(!denied.policy_allows_thinking());
        assert!(payload.additional_model_request_fields.is_none());
    }

    #[test]
    fn request_body_thinking_type_controls_native_parameters_without_prompt_injection() {
        let request = |kind: &str| {
            serde_json::from_value::<crate::ClaudeRequest>(serde_json::json!({
                "model":"claude-sonnet-4.6",
                "messages":[{"role":"user","content":"hello"}],
                "max_tokens":4096,
                "thinking":{"type":kind}
            }))
            .expect("Claude request")
        };

        let disabled = request("disabled");
        let mut disabled_payload = crate::claude_to_kiro(
            &disabled,
            &crate::TranslationOptions::new("claude-sonnet-4.6", "AI_EDITOR"),
        );
        let disabled_decision = apply_adaptive_thinking(&mut disabled_payload, None, true);
        assert_eq!(disabled_decision.reason, ThinkingReason::ClientDisabled);
        assert!(!disabled_decision.enabled);
        assert!(!disabled_payload
            .conversation_state
            .current_message
            .user_input_message
            .content
            .contains("<thinking_mode>"));

        let adaptive = request("adaptive");
        let mut adaptive_payload = crate::claude_to_kiro(
            &adaptive,
            &crate::TranslationOptions::new("claude-sonnet-4.6", "AI_EDITOR"),
        );
        let schema = serde_json::json!({"properties":{"output_config":{"properties":{
            "effort":{"enum":["low","high"]}
        }}}});
        let adaptive_decision = apply_adaptive_thinking(&mut adaptive_payload, Some(&schema), true);
        assert!(adaptive_decision.enabled);
        assert_eq!(
            adaptive_payload
                .additional_model_request_fields
                .as_ref()
                .and_then(|fields| fields.pointer("/thinking/type"))
                .and_then(serde_json::Value::as_str),
            Some("adaptive")
        );
    }

    #[test]
    fn native_thinking_respects_model_schema_and_explicit_disable() {
        let build = |kind: &str| {
            serde_json::from_value::<crate::ClaudeRequest>(serde_json::json!({
                "model":"claude-sonnet-4.6",
                "messages":[{"role":"user","content":"explain this carefully"}],
                "max_tokens":8192,
                "top_k":0,
                "thinking":{"type":kind},
                "output_config":{"effort":"high"}
            }))
            .expect("Claude request")
        };
        let schema = serde_json::json!({
            "properties":{
                "top_k":{"type":"integer"},
                "output_config":{"properties":{
                    "effort":{"enum":["low","medium"]}
                }}
            }
        });

        let adaptive = build("adaptive");
        let mut payload = crate::claude_to_kiro(
            &adaptive,
            &crate::TranslationOptions::new("claude-sonnet-4.6", "AI_EDITOR"),
        );
        let decision = apply_adaptive_thinking(&mut payload, Some(&schema), true);
        assert!(decision.enabled);
        let fields = payload
            .additional_model_request_fields
            .as_ref()
            .expect("additional fields");
        assert!(fields.get("top_k").is_none());
        assert_eq!(
            fields
                .pointer("/output_config/effort")
                .and_then(serde_json::Value::as_str),
            Some("medium")
        );
        assert_eq!(
            fields["thinking"],
            serde_json::json!({"type":"adaptive","display":"summarized"})
        );

        let disabled = build("disabled");
        let mut payload = crate::claude_to_kiro(
            &disabled,
            &crate::TranslationOptions::new("claude-sonnet-4.6", "AI_EDITOR"),
        );
        let decision = apply_adaptive_thinking(&mut payload, Some(&schema), true);
        assert!(!decision.enabled);
        assert_eq!(decision.reason, ThinkingReason::ClientDisabled);
        assert!(payload.additional_model_request_fields.is_none());
    }

    #[test]
    fn top_k_is_omitted_even_when_present_in_model_metadata() {
        for kind in ["adaptive", "disabled"] {
            for schema in [
                None,
                Some(serde_json::json!({"properties":{}})),
                Some(serde_json::json!({"properties":{"thinking":{"type":"object"}}})),
                Some(
                    serde_json::json!({"properties":{"thinking":{"type":"object"},"top_k":{"type":"integer"}}}),
                ),
            ] {
                let request: crate::ClaudeRequest = serde_json::from_value(serde_json::json!({
                    "model":"claude-sonnet-4.6", "max_tokens":4096, "top_k":42,
                    "thinking":{"type":kind}, "messages":[{"role":"user","content":"explain"}]
                }))
                .expect("request");
                let mut payload = crate::claude_to_kiro(
                    &request,
                    &crate::TranslationOptions::new("claude-sonnet-4.6", "AI_EDITOR"),
                );
                apply_adaptive_thinking(&mut payload, schema.as_ref(), true);
                let top_k = payload
                    .additional_model_request_fields
                    .as_ref()
                    .and_then(|fields| fields.get("top_k"));
                assert!(top_k.is_none(), "kind={kind} schema={schema:?}");
                if kind == "disabled" {
                    assert!(payload.additional_model_request_fields.is_none());
                }
            }
        }
    }

    #[test]
    fn fallback_rebuilds_thinking_from_original_effort_without_leaking_unknown_fields() {
        let request: crate::ClaudeRequest = serde_json::from_value(serde_json::json!({
            "model":"claude-sonnet-4.6", "max_tokens":100000, "top_k":42,
            "thinking":{"type":"enabled","budget_tokens":64001},
            "output_config":{"effort":"xhigh"},
            "messages":[{"role":"user","content":"explain"}]
        }))
        .expect("request");
        let mut payload = crate::claude_to_kiro(
            &request,
            &crate::TranslationOptions::new("claude-sonnet-4.6", "AI_EDITOR"),
        );
        payload.additional_model_request_fields =
            Some(serde_json::json!({"top_k":42,"future_field":true}));
        apply_adaptive_thinking(&mut payload, None, true);
        assert!(payload.additional_model_request_fields.is_none());
        let output_schema = serde_json::json!({"properties":{"output_config":{"properties":{"effort":{"enum":["low","medium"]}}}}});
        apply_adaptive_thinking(&mut payload, Some(&output_schema), true);
        assert_eq!(
            payload.additional_model_request_fields.as_ref().unwrap()["output_config"]["effort"],
            "medium"
        );
        let reasoning_schema = serde_json::json!({"properties":{"reasoning":{"properties":{"effort":{"enum":["low","medium","high","xhigh"]}}}}});
        apply_adaptive_thinking(&mut payload, Some(&reasoning_schema), true);
        assert_eq!(
            payload.additional_model_request_fields,
            Some(serde_json::json!({"reasoning":{"effort":"xhigh"}}))
        );
        apply_adaptive_thinking(&mut payload, None, true);
        assert!(payload.additional_model_request_fields.is_none());
    }

    #[test]
    fn native_thinking_supports_reasoning_effort_schema() {
        let request = serde_json::from_value::<crate::OpenAiRequest>(serde_json::json!({
            "model":"claude-sonnet-4.6",
            "messages":[{"role":"user","content":"reason"}],
            "max_tokens":8192,
            "reasoning_effort":"high"
        }))
        .expect("OpenAI request");
        let schema = serde_json::json!({
            "properties":{"reasoning":{"properties":{
                "effort":{"enum":["low","high"]}
            }}}
        });
        let mut payload = crate::openai_to_kiro(
            &request,
            &crate::TranslationOptions::new("claude-sonnet-4.6", "AI_EDITOR"),
        );
        let decision = apply_adaptive_thinking(&mut payload, Some(&schema), true);
        assert!(decision.enabled);
        assert_eq!(
            payload
                .additional_model_request_fields
                .as_ref()
                .and_then(|fields| fields.pointer("/reasoning/effort"))
                .and_then(serde_json::Value::as_str),
            Some("high")
        );
    }

    #[test]
    fn manual_thinking_budgets_map_directly_to_reference_effort_levels() {
        let schema = serde_json::json!({"properties":{"output_config":{"properties":{
            "effort":{"enum":["low","medium","high","xhigh"]}
        }}}});
        for (budget, expected) in [
            (1024, "low"),
            (4000, "low"),
            (4001, "medium"),
            (16000, "medium"),
            (16001, "high"),
            (32000, "high"),
            (64000, "high"),
            (64001, "xhigh"),
        ] {
            let request: crate::ClaudeRequest = serde_json::from_value(serde_json::json!({
                "model":"claude-sonnet-4.6", "max_tokens":100000,
                "thinking":{"type":"enabled","budget_tokens":budget},
                "messages":[{"role":"user","content":"explain"}]
            }))
            .unwrap();
            crate::validate_claude(&request).unwrap();
            let mut options = crate::TranslationOptions::new("claude-sonnet-4.6", "AI_EDITOR");
            options.additional_model_request_fields_schema = Some(schema.clone());
            let payload = crate::claude_to_kiro(&request, &options);
            let fields = payload.additional_model_request_fields.unwrap();
            assert_eq!(
                fields["output_config"]["effort"], expected,
                "budget={budget}"
            );
            assert_eq!(fields["thinking"]["type"], "adaptive");
            assert!(fields["thinking"].get("budget_tokens").is_none());
        }
    }

    #[test]
    fn claude_explicit_effort_overrides_budget_and_keeps_display_filtering() {
        let request: crate::ClaudeRequest = serde_json::from_value(serde_json::json!({
            "model":"claude-sonnet-4.6", "max_tokens":4096,
            "thinking":{"type":"enabled","budget_tokens":1024,"display":"omitted"},
            "output_config":{"effort":"high"},
            "tools":[{"name":"read","input_schema":{"type":"object"}}],
            "messages":[{"role":"user","content":"explain"}]
        }))
        .unwrap();
        let schema = serde_json::json!({"properties":{"output_config":{"properties":{
            "effort":{"enum":["low","medium","high"]}
        }}}});
        let mut payload = crate::claude_to_kiro(
            &request,
            &crate::TranslationOptions::new("claude-sonnet-4.6", "AI_EDITOR"),
        );
        let decision = apply_adaptive_thinking(&mut payload, Some(&schema), true);
        assert_eq!(decision.reason, ThinkingReason::Standard);
        assert_eq!(decision.effort.as_deref(), Some("high"));
        assert_eq!(
            payload.additional_model_request_fields,
            Some(serde_json::json!({
                "thinking":{"type":"adaptive","display":"summarized"},"output_config":{"effort":"high"}
            }))
        );
    }

    #[test]
    fn thinking_metadata_defaults_and_incomplete_schema_omission() {
        let request: crate::ClaudeRequest = serde_json::from_value(serde_json::json!({
            "model":"claude-sonnet-4.6", "max_tokens":4096,
            "thinking":{"type":"adaptive","display":"omitted"},
            "messages":[{"role":"user","content":"explain"}]
        }))
        .unwrap();
        let mut payload = crate::claude_to_kiro(
            &request,
            &crate::TranslationOptions::new("claude-sonnet-4.6", "AI_EDITOR"),
        );
        assert!(payload.additional_model_request_fields.is_none());
        for (schema, path, effort) in [
            (
                serde_json::json!({"properties":{"output_config":{"properties":{"effort":{"enum":["low","medium","high"]}}}}}),
                "output_config",
                "high",
            ),
            (
                serde_json::json!({"properties":{"output_config":{"properties":{"effort":{"enum":["low","medium","high"],"default":"medium"}}}}}),
                "output_config",
                "high",
            ),
            (
                serde_json::json!({"properties":{"output_config":{},"reasoning":{"properties":{"effort":{"enum":["low","high"]}}}}}),
                "reasoning",
                "high",
            ),
        ] {
            apply_adaptive_thinking(&mut payload, Some(&schema), true);
            assert_eq!(
                payload.additional_model_request_fields.as_ref().unwrap()[path]["effort"],
                effort
            );
        }
        for schema in [
            None,
            Some(
                serde_json::json!({"properties":{"output_config":{"properties":{"effort":{"enum":[]}}}}}),
            ),
        ] {
            apply_adaptive_thinking(&mut payload, schema.as_ref(), true);
            assert!(payload.additional_model_request_fields.is_none());
        }
    }

    #[test]
    fn request_intent_is_local_and_preserves_openai_effort_across_model_changes() {
        let request: crate::OpenAiRequest = serde_json::from_value(serde_json::json!({
            "model":"claude-sonnet-4.6", "max_completion_tokens":4096,
            "temperature":0, "top_p":0, "reasoning_effort":"minimal",
            "messages":[{"role":"user","content":"explain"}]
        }))
        .unwrap();
        crate::validate_openai(&request).unwrap();
        let mut payload = crate::openai_to_kiro(
            &request,
            &crate::TranslationOptions::new("claude-sonnet-4.6", "AI_EDITOR"),
        );
        let schema = serde_json::json!({"properties":{"reasoning":{"properties":{
            "effort":{"enum":["low","medium","high"]}
        }}}});
        apply_adaptive_thinking(&mut payload, Some(&schema), true);
        assert_eq!(
            payload.additional_model_request_fields,
            Some(serde_json::json!({"reasoning":{"effort":"high"}}))
        );
        let mut wire = serde_json::to_value(&payload).unwrap();
        assert_eq!(
            wire["inferenceConfig"],
            serde_json::json!({"maxTokens":4096,"temperature":0.0,"topP":0.0})
        );
        assert!(wire.get("modelRequestIntent").is_none());
        wire["modelRequestIntent"] = serde_json::json!({"effort":"max"});
        let parsed: crate::KiroPayload = serde_json::from_value(wire).unwrap();
        assert!(
            parsed.model_request_intent.is_none(),
            "intent cannot be forged through JSON"
        );
        let schema = serde_json::json!({"properties":{"output_config":{"properties":{"effort":{"enum":["minimal","low","high"]}}}}});
        apply_adaptive_thinking(&mut payload, Some(&schema), true);
        assert_eq!(
            payload.additional_model_request_fields.as_ref().unwrap()["output_config"]["effort"],
            "minimal"
        );
    }

    #[test]
    fn inference_wire_contract_preserves_zero_values_and_omits_local_stop_controls() {
        let request: crate::ClaudeRequest = serde_json::from_value(serde_json::json!({
            "model":"claude-sonnet-4.6", "max_tokens":1,
            "temperature":0, "top_p":0, "top_k":42, "stop_sequences":["STOP"],
            "messages":[{"role":"user","content":"explain"}]
        }))
        .unwrap();
        let payload = crate::claude_to_kiro(
            &request,
            &crate::TranslationOptions::new("claude-sonnet-4.6", "AI_EDITOR"),
        );
        let wire = serde_json::to_value(payload).unwrap();
        assert_eq!(
            wire["inferenceConfig"],
            serde_json::json!({"maxTokens":1,"temperature":0.0,"topP":0.0})
        );
        assert!(wire.get("additionalModelRequestFields").is_none());
    }

    #[test]
    fn invalid_schedule_hours_do_not_overflow() {
        assert_eq!(parse_clock("65535:00"), None);
        assert_eq!(parse_clock("23:65535"), None);
        assert_eq!(parse_clock("23:59"), Some(1439));
    }

    #[test]
    fn daily_schedule_supports_cross_midnight_and_weekdays() {
        let schedule = ModelMappingSchedule {
            mode: "daily".into(),
            days_of_week: Some(vec![1]),
            days: None,
            start_minutes: Some(22 * 60),
            start: None,
            end_minutes: Some(6 * 60),
            end: None,
            start_at: None,
            end_at: None,
        };
        assert!(schedule_active_at(&schedule, 0, 1, 23 * 60));
        assert!(schedule_active_at(&schedule, 0, 1, 5 * 60));
        assert!(!schedule_active_at(&schedule, 0, 1, 12 * 60));
        assert!(!schedule_active_at(&schedule, 0, 2, 23 * 60));

        let human_schedule = ModelMappingSchedule {
            mode: "always".into(),
            days_of_week: None,
            days: Some(vec!["mon".into(), "tue".into()]),
            start_minutes: None,
            start: Some("09:00".into()),
            end_minutes: None,
            end: Some("18:00".into()),
            start_at: None,
            end_at: None,
        };
        assert!(schedule_active_at(&human_schedule, 0, 1, 12 * 60));
        assert!(!schedule_active_at(&human_schedule, 0, 3, 12 * 60));
        assert!(!schedule_active_at(&human_schedule, 0, 1, 20 * 60));
    }

    #[test]
    fn catalog_aliases_resolve_client_claude_ids_without_changing_versions() {
        let models = vec![
            "claude-opus-4.8".into(),
            "claude-opus-5.5".into(),
            "claude-sonnet-4.8".into(),
            "claude-haiku-4.5".into(),
        ];
        for alias in [
            "claude-opus-4-8",
            " CLAUDE_OPUS_4_8 ",
            "anthropic.claude-opus-4-8",
            "claude-opus-4-8-20261001",
            "claude-opus-4-8-latest",
            "claude-4-8-opus",
            "opus4.8",
        ] {
            assert_eq!(
                resolve_model_alias(alias, &models).as_deref(),
                Some("claude-opus-4.8"),
                "{alias}"
            );
        }
        assert_eq!(
            resolve_model_alias("claude-sonnet-4-8", &models).as_deref(),
            Some("claude-sonnet-4.8")
        );
        assert_eq!(
            resolve_model_alias("claude-haiku-4-5", &models).as_deref(),
            Some("claude-haiku-4.5")
        );
        for unknown in [
            "claude-opus-4-9",
            "claude-opus-4",
            "claude-haiku-4-8",
            "claude-fable-5",
        ] {
            assert!(resolve_model_alias(unknown, &models).is_none(), "{unknown}");
        }
    }

    #[test]
    fn catalog_aliases_preserve_exact_ids_and_reject_ambiguous_matches() {
        let models: Vec<String> = vec!["claude-opus-4.8".into(), "claude-opus-4-8".into()];
        for exact in &models {
            assert_eq!(resolve_model_alias(exact, &models).as_ref(), Some(exact));
        }
        assert!(resolve_model_alias("opus4.8", &models).is_none());
        assert!(resolve_model_alias("claude-opus-4-8", &[]).is_none());
        assert_eq!(
            resolve_model_alias("GPT-4.1", &["gpt-4.1".into()]).as_deref(),
            Some("gpt-4.1")
        );
    }

    #[test]
    fn family_fallback_selects_nearest_version_without_crossing_claude_families() {
        let models = vec![
            "claude-opus-5.5".into(),
            "claude-opus-4.8-fast".into(),
            "claude-sonnet-4.6".into(),
            "claude-opus-4.8".into(),
            "claude-haiku-4.5".into(),
            "claude-opus-5".into(),
        ];
        for (requested, expected) in [
            ("claude-opus-4-6", "claude-opus-4.8"),
            ("anthropic.claude-opus-4-6-20261001", "claude-opus-4.8"),
            ("opus4.9", "claude-opus-4.8"),
            ("claude-opus-5-4", "claude-opus-5.5"),
            ("claude-opus-6", "claude-opus-5.5"),
            ("claude-haiku-4-6", "claude-haiku-4.5"),
            ("claude-4-8-sonnet", "claude-sonnet-4.6"),
        ] {
            assert_eq!(
                resolve_model_with_family_fallback(requested, &models, true).as_deref(),
                Some(expected),
                "{requested}"
            );
        }
        assert!(resolve_model_with_family_fallback("claude-opus-4-6", &models, false).is_none());
        for unknown in ["claude-opus-4-6-fast", "claude-fable-4-6", "gpt-4.6"] {
            assert!(resolve_model_with_family_fallback(unknown, &models, true).is_none());
        }
        assert!(resolve_model_with_family_fallback("claude-opus-4-6", &[], true).is_none());
        assert!(resolve_model_with_family_fallback(
            "claude-opus-4-6",
            &["claude-sonnet-4.6".into(), "claude-opus-4.8-fast".into()],
            true
        )
        .is_none());
    }

    #[test]
    fn family_fallback_preserves_exact_aliases_and_ambiguity() {
        let models = vec![
            "claude-opus-4.6".into(),
            "claude-opus-4.8".into(),
            "claude-opus-5.5".into(),
        ];
        assert_eq!(
            resolve_model_with_family_fallback("opus4.6", &models, true).as_deref(),
            Some("claude-opus-4.6")
        );
        for available in [models.clone(), models.into_iter().rev().collect()] {
            assert_eq!(
                resolve_model_with_family_fallback("opus4.7", &available, true).as_deref(),
                Some("claude-opus-4.8")
            );
        }
        let ambiguous: Vec<String> = vec!["claude-opus-4.8".into(), "claude-opus-4-8".into()];
        for exact in &ambiguous {
            assert_eq!(
                resolve_model_with_family_fallback(exact, &ambiguous, true).as_ref(),
                Some(exact)
            );
        }
        for model in ["opus4.8", "opus4.6"] {
            assert!(resolve_model_with_family_fallback(model, &ambiguous, true).is_none());
        }
        assert_eq!(
            resolve_model_with_family_fallback(
                "opus4.9",
                &["claude-opus-4.8".into(), "claude-opus-4.10".into()],
                true
            )
            .as_deref(),
            Some("claude-opus-4.10")
        );
    }

    #[test]
    fn dynamic_resolution_prefers_the_nearest_lower_version_before_prefixes() {
        let mut models = vec![
            "claude-opus-5".into(),
            "claude-opus-5.5".into(),
            "claude-opus-5.10".into(),
            "claude-opus-4.9".into(),
            "claude-sonnet-5.6".into(),
        ];
        for requested in [
            "claude-opus-5.6",
            "claude-opus-5-6",
            "anthropic.claude-opus-5-6-20270101",
            "opus5.6",
            "claude-5.6-opus",
        ] {
            assert_eq!(
                resolve_dynamic_model(requested, &models).as_deref(),
                Some("claude-opus-5.5"),
                "{requested}"
            );
        }
        assert_eq!(
            resolve_dynamic_model("claude-opus-5.11", &models).as_deref(),
            Some("claude-opus-5.10")
        );
        assert_eq!(
            resolve_dynamic_model("claude-opus-5", &models).as_deref(),
            Some("claude-opus-5")
        );
        models.push("claude-opus-5-6-20270101".into());
        assert_eq!(
            resolve_dynamic_model("claude-5.6-opus", &models).as_deref(),
            Some("claude-opus-5-6-20270101")
        );
        assert!(resolve_dynamic_model("claude-haiku-5.6", &models).is_none());
        assert!(resolve_dynamic_model("claude-opus-4.8", &models).is_none());
        let variants = vec!["gpt-5.6-sol".into(), "gpt-5.5-terra".into()];
        assert_eq!(
            resolve_dynamic_model("gpt-5.7-terra", &variants).as_deref(),
            Some("gpt-5.5-terra")
        );
        assert!(resolve_dynamic_model("gpt-5.7-luna", &variants).is_none());
    }

    #[test]
    fn dynamic_model_resolution_preserves_the_accounts_exact_version() {
        let models = vec![
            "claude-sonnet-4-20250514".into(),
            "claude-sonnet-4-20250801".into(),
            "claude-opus-4-1".into(),
        ];
        assert_eq!(
            resolve_dynamic_model("CLAUDE_SONNET_4", &models).as_deref(),
            Some("claude-sonnet-4-20250801")
        );
        assert_eq!(
            resolve_dynamic_model("claude.opus.4.1", &models).as_deref(),
            Some("claude-opus-4-1")
        );
        assert!(resolve_dynamic_model("unrelated-model", &models).is_none());
    }

    #[test]
    fn dynamic_model_resolution_accepts_reordered_client_aliases() {
        let models = vec!["claude-opus-4.6".into(), "claude-sonnet-4.6".into()];
        assert_eq!(
            resolve_dynamic_model("claude-4.6-sonnet", &models).as_deref(),
            Some("claude-sonnet-4.6")
        );
        assert_eq!(
            resolve_dynamic_model("claude-4-6-opus", &models).as_deref(),
            Some("claude-opus-4.6")
        );
        assert!(resolve_dynamic_model("claude-4.6-haiku", &models).is_none());
        assert_eq!(
            resolve_dynamic_model(
                "claude-4.6-sonnet",
                &["CLAUDE_SONNET_4_6_20260217_V1_0".into()]
            )
            .as_deref(),
            Some("CLAUDE_SONNET_4_6_20260217_V1_0")
        );
    }

    #[test]
    fn dynamic_model_resolution_accepts_compact_claude_aliases() {
        let models = vec![
            "claude-opus-5".into(),
            "claude-sonnet-4.6".into(),
            "claude-haiku-4.5".into(),
        ];
        assert_eq!(
            resolve_dynamic_model("opus5", &models).as_deref(),
            Some("claude-opus-5")
        );
        assert_eq!(
            resolve_dynamic_model("sonnet4.6", &models).as_deref(),
            Some("claude-sonnet-4.6")
        );
        assert_eq!(
            resolve_dynamic_model("claudehaiku4.5", &models).as_deref(),
            Some("claude-haiku-4.5")
        );
        assert!(resolve_dynamic_model("opusfive", &models).is_none());
    }

    #[test]
    fn explicit_mapping_routes_before_automatic_model_resolution() {
        let rule = ModelMappingRule {
            name: "force-opus".into(),
            enabled: true,
            kind: "replace".into(),
            source_models: vec!["claude-4.6-sonnet".into()],
            target_models: vec!["claude-opus-4.6".into()],
            target_account_group: None,
            providers: Vec::new(),
            service_ids: Vec::new(),
            excluded_service_ids: Vec::new(),
            priority: 1,
            weights: None,
            max_remaining_credit_percent: None,
            api_key_ids: None,
            schedule: None,
        };
        let route = map_model("claude-4.6-sonnet", &[rule], None, None, "");
        assert_eq!(route.mapped, "claude-opus-4.6");
        assert_eq!(route.rule.as_deref(), Some("force-opus"));
        assert_eq!(
            resolve_dynamic_model(
                &route.mapped,
                &["claude-sonnet-4.6".into(), "claude-opus-4.6".into()]
            )
            .as_deref(),
            Some("claude-opus-4.6")
        );
    }

    #[test]
    fn low_credit_mapping_is_active_all_day_until_credit_recovers() {
        let rule = ModelMappingRule {
            name: "low-credit-fallback".into(),
            enabled: true,
            kind: "replace".into(),
            source_models: vec!["claude-opus-*".into()],
            target_models: vec!["claude-sonnet-4.6".into()],
            target_account_group: None,
            providers: Vec::new(),
            service_ids: Vec::new(),
            excluded_service_ids: Vec::new(),
            priority: 1,
            weights: None,
            max_remaining_credit_percent: Some(10.0),
            api_key_ids: None,
            // No schedule is the documented all-day default.
            schedule: None,
        };

        let low = map_model(
            "claude-opus-4.6",
            std::slice::from_ref(&rule),
            None,
            Some(9.9),
            "",
        );
        assert_eq!(low.mapped, "claude-sonnet-4.6");
        assert_eq!(low.rule.as_deref(), Some("low-credit-fallback"));

        let recovered = map_model("claude-opus-4.6", &[rule], None, Some(10.0), "");
        assert_eq!(recovered.mapped, "claude-opus-4.6");
        assert!(recovered.rule.is_none());
    }

    #[test]
    fn same_provider_qualified_targets_become_provider_local_models() {
        let rule = ModelMappingRule {
            name: "qualified-local".into(),
            source_models: vec!["team-fast".into()],
            target_models: vec!["kiro/claude-sonnet-4.6".into()],
            ..ModelMappingRule::default()
        };

        let route = map_model_for_provider(
            "team-fast",
            &[rule],
            ModelMappingContext {
                provider_id: "kiro",
                ..ModelMappingContext::default()
            },
            "",
        );

        assert_eq!(route.mapped, "claude-sonnet-4.6");
        assert_eq!(route.rule.as_deref(), Some("qualified-local"));
    }
}
