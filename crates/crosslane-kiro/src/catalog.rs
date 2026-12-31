//! Built-in model catalog used only while per-account discovery is unavailable.

use crosslane_core::account::SubscriptionKind;
use crosslane_core::config::FailoverConfig;
use crosslane_translate::model::{
    resolve_model_alias, strip_discovery_prefix, ModelMappingContext,
};

use crate::ModelInfo;

/// A conservative snapshot of Kiro's public catalog.
///
/// Dynamic `ListAvailableModels` responses remain authoritative because model
/// availability can vary by account and region. This table only prevents cold
/// starts from advertising a single arbitrary model or routing premium models
/// through Free accounts. Keep it synchronized with <https://kiro.dev/docs/models/>.
#[derive(Debug, Clone, Copy)]
pub struct StaticModel {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub rate_multiplier: f64,
    pub free_tier: bool,
}

pub const STATIC_MODEL_CATALOG: &[StaticModel] = &[
    static_model("gpt-5.6-sol", "GPT-5.6 Sol", 2.4, false),
    static_model("gpt-5.6-terra", "GPT-5.6 Terra", 1.0, false),
    static_model("gpt-5.6-luna", "GPT-5.6 Luna", 0.1, false),
    static_model("claude-opus-5", "Claude Opus 5", 2.2, false),
    static_model("claude-opus-4.8", "Claude Opus 4.8", 2.2, false),
    static_model("claude-opus-4.7", "Claude Opus 4.7", 2.2, false),
    static_model("claude-opus-4.6", "Claude Opus 4.6", 2.2, false),
    static_model("claude-opus-4.5", "Claude Opus 4.5", 2.2, false),
    static_model("claude-sonnet-5", "Claude Sonnet 5", 1.3, false),
    static_model("claude-sonnet-4.6", "Claude Sonnet 4.6", 1.3, false),
    static_model("claude-sonnet-4.5", "Claude Sonnet 4.5", 1.3, true),
    static_model("claude-sonnet-4", "Claude Sonnet 4", 1.3, true),
    static_model("auto", "Auto", 1.0, true),
    static_model("claude-haiku-4.5", "Claude Haiku 4.5", 0.4, false),
    static_model("deepseek-3.2", "DeepSeek 3.2", 0.25, true),
    static_model("minimax-m2.5", "MiniMax M2.5", 0.25, true),
    static_model("glm-5", "GLM-5", 0.5, true),
    static_model("minimax-m2.1", "MiniMax M2.1", 0.15, true),
    static_model("qwen3-coder-next", "Qwen3 Coder Next", 0.05, true),
];

const fn static_model(
    id: &'static str,
    name: &'static str,
    rate_multiplier: f64,
    free_tier: bool,
) -> StaticModel {
    StaticModel {
        id,
        name,
        description: "Kiro upstream model (static fallback)",
        rate_multiplier,
        free_tier,
    }
}

/// Concrete names for cold-start discovery and known aliases only. A new
/// Claude ID can match the capacity rule before this snapshot is updated.
pub fn static_claude_ids() -> &'static [String] {
    static IDS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    IDS.get_or_init(|| {
        STATIC_MODEL_CATALOG
            .iter()
            .filter(|m| m.id.starts_with("claude-"))
            .map(|m| m.id.to_owned())
            .collect()
    })
}

pub fn failover_source(rule: &FailoverConfig, model: &str) -> Option<String> {
    if !rule.claude_wildcard() {
        return resolve_model_alias(model, &rule.source_models);
    }
    resolve_model_alias(model, static_claude_ids()).or_else(|| {
        let lower = model.to_ascii_lowercase();
        let local = lower.strip_prefix("anthropic.").unwrap_or(&lower);
        rule.matches_source(local).then(|| local.to_owned())
    })
}

/// Automatic overrides are compiled in stable priority order, default last.
/// Selection never depends on target health or permission: a blocked winner
/// cannot silently be replaced by the next rule.
pub fn selected_failover<'a>(
    cfg: &'a crosslane_core::config::UntaggedConfig,
    model: &str,
    ctx: crosslane_translate::model::ModelMappingContext<'_>,
) -> Option<(&'a FailoverConfig, String)> {
    cfg.claude.failover.iter().find_map(|r| {
        let id = failover_source(r, model)?;
        crosslane_translate::model::failover_matches(r, &id, ctx).then_some((r, id))
    })
}

/// Explicit Claude primaries are also known on a cold start, before any
/// upstream has advertised them. Use only selectable, in-scope targets.
pub fn mapped_claude_targets<'a>(
    mappings: &'a [crosslane_core::config::ModelMappingRule],
    context: crosslane_translate::model::ModelMappingContext<'a>,
) -> impl Iterator<Item = &'a str> {
    use crosslane_translate::model::{can_map_claude, mapping_scope_matches, selectable_targets};
    mappings
        .iter()
        .filter(move |map| mapping_scope_matches(map, context) && can_map_claude(map))
        .flat_map(selectable_targets)
        .filter(|id| !id.contains('*'))
        .map(|id| strip_discovery_prefix(id.strip_prefix("kiro/").unwrap_or(id)))
}

/// A restricted key may already allow a newer model on a Terra-only
/// installation. Concrete candidates never grant account or model access.
pub fn failover_candidates<'a>(
    rule: &'a FailoverConfig,
    allowed: &'a [String],
) -> impl Iterator<Item = &'a str> {
    let wildcard = rule.claude_wildcard();
    let sources = if wildcard {
        static_claude_ids()
    } else {
        &rule.source_models
    };
    // An exact operator selector is also an explicit source. A glob
    // can filter these candidates, but can never introduce a model ID.
    let explicit = rule.selector.iter().flat_map(|m| &m.source_models);
    sources
        .iter()
        .map(String::as_str)
        .chain(allowed.iter().chain(explicit).filter_map(move |pattern| {
            let id = strip_discovery_prefix(pattern.strip_prefix("kiro/").unwrap_or(pattern));
            (wildcard && rule.matches_source(id)).then_some(id)
        }))
        .filter(move |source| {
            rule.selector.as_ref().is_none_or(|m| {
                m.source_models.iter().any(|pattern| {
                    crosslane_translate::model::fallback_pattern_matches(pattern, source)
                })
            })
        })
}

/// Activation and CLI validation must consider the same configured primaries.
/// A mapped-only target does not imply a new, publicly callable model.
pub fn activation_candidates<'a>(
    config: &'a crosslane_core::config::Config,
    rule: &'a FailoverConfig,
    allowed: &'a [String],
    scope: ModelMappingContext<'a>,
) -> impl Iterator<Item = &'a str> {
    use crosslane_translate::model::{
        failover_matches, first_routing_mapping, maps_claude, model_glob_matches,
        selectable_targets,
    };
    let direct = failover_candidates(rule, allowed).filter(move |source| {
        !rule.automatic || first_routing_mapping(source, config, scope, true, true).is_none()
    });
    // A candidate may be known only through a rewrite. Verify the *input*
    // before admitting its winning targets, and never map a target twice.
    let sources = static_claude_ids()
        .iter()
        .chain(allowed)
        .chain(&rule.source_models)
        .chain(config.model_mapping.iter().flat_map(|m| &m.source_models));
    let mut seen = std::collections::HashSet::new();
    let mapped = sources
        .take_while(move |_| rule.automatic)
        .filter_map(move |source| {
            let source = source.strip_prefix("kiro/").unwrap_or(source);
            let local = strip_discovery_prefix(source);
            if local.contains('*')
                || config.is_model_disabled(local)
                || !allowed.is_empty()
                    && !allowed.iter().any(|p| {
                        model_glob_matches(p, local)
                            || model_glob_matches(p, &format!("kiro/{local}"))
                    })
            {
                return None;
            }
            let index = first_routing_mapping(source, config, scope, true, true)?;
            let map = &config.model_mapping[index];
            (maps_claude(map, source) && seen.insert(index)).then_some(map)
        })
        .flat_map(selectable_targets)
        .map(|id| strip_discovery_prefix(id.strip_prefix("kiro/").unwrap_or(id)))
        .filter(move |id| failover_matches(rule, id, scope));
    direct.chain(mapped)
}

pub fn static_models() -> Vec<ModelInfo> {
    STATIC_MODEL_CATALOG
        .iter()
        .map(|model| ModelInfo {
            model_id: model.id.into(),
            model_name: model.name.into(),
            description: model.description.into(),
            rate_multiplier: Some(model.rate_multiplier),
            token_limits: None,
            additional_model_request_fields_schema: None,
        })
        .collect()
}

/// Returns the conservative fallback catalog that the subscription may use.
/// This is used when Kiro's model-discovery API is unavailable or rejects an
/// otherwise valid enterprise account.
pub fn static_models_for_subscription(subscription: Option<SubscriptionKind>) -> Vec<ModelInfo> {
    static_models()
        .into_iter()
        .filter(|model| static_subscription_can_serve(subscription, &model.model_id))
        .collect()
}

pub fn static_models_for_account(account: &crosslane_core::account::Account) -> Vec<ModelInfo> {
    // Kiro only issues headless API keys to paid accounts. This selects the
    // fallback catalog without fabricating a subscription or credit balance.
    if account.credentials.auth_method == crosslane_core::account::AuthMethod::ApiKey {
        static_models()
    } else {
        static_models_for_subscription(
            account
                .subscription
                .as_ref()
                .map(|subscription| subscription.kind),
        )
    }
}

/// Applies the public tier matrix only when dynamic discovery has no answer.
/// Unknown models are permitted for paid/managed subscriptions for forward
/// compatibility, but not for Free/unknown subscriptions where doing so would
/// recreate the cold-start misrouting this fallback is intended to prevent.
pub fn static_subscription_can_serve(
    subscription: Option<SubscriptionKind>,
    requested_model: &str,
) -> bool {
    let paid = matches!(
        subscription,
        Some(
            SubscriptionKind::Pro
                | SubscriptionKind::ProPlus
                | SubscriptionKind::Power
                | SubscriptionKind::Enterprise
                | SubscriptionKind::Teams
        )
    );
    if paid {
        return true;
    }

    let requested = normalize_model(requested_model);
    STATIC_MODEL_CATALOG
        .iter()
        .any(|model| model.free_tier && model_matches(&requested, &normalize_model(model.id)))
}

fn model_matches(requested: &str, candidate: &str) -> bool {
    requested == candidate || dated_version_suffix(requested, candidate)
}

fn dated_version_suffix(requested: &str, catalog_id: &str) -> bool {
    requested
        .strip_prefix(catalog_id)
        .and_then(|suffix| suffix.strip_prefix('-'))
        .is_some_and(|suffix| {
            suffix.starts_with('v')
                || suffix
                    .get(..8)
                    .is_some_and(|date| date.bytes().all(|b| b.is_ascii_digit()))
        })
}

fn normalize_model(model: &str) -> String {
    model
        .trim()
        .to_ascii_lowercase()
        .replace(['.', '_'], "-")
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_capacity_policy_also_covers_models_outside_the_static_catalog() {
        let policy = crosslane_core::config::CapacityFailoverConfig::default();
        let rule = FailoverConfig {
            automatic: true,
            source_models: policy.source_models.clone(),
            ..Default::default()
        };
        let catalog = STATIC_MODEL_CATALOG
            .iter()
            .filter(|m| m.id.starts_with("claude-"));
        let target = STATIC_MODEL_CATALOG
            .iter()
            .find(|m| m.id == policy.target_model)
            .unwrap();
        assert_eq!(policy.source_models, ["claude*"]);
        assert_eq!(
            failover_source(&rule, "anthropic.claude-opus-4-6").as_deref(),
            Some("claude-opus-4.6")
        );
        assert_eq!(
            failover_source(&rule, "claude-future-7").as_deref(),
            Some("claude-future-7")
        );
        for id in ["auto", "claude*", "gpt-5.6-terra", "other/claude-opus-5"] {
            assert_eq!(failover_source(&rule, id), None);
        }
        for model in catalog {
            assert_eq!(failover_source(&rule, model.id).as_deref(), Some(model.id));
            assert!(target.rate_multiplier / model.rate_multiplier <= policy.max_cost_ratio);
        }
    }

    #[test]
    fn activation_uses_local_ids_and_only_enabled_in_scope_weighted_targets() {
        use crosslane_core::config::{Config, ModelMappingRule};
        let mut config = Config::default();
        let mut map = ModelMappingRule {
            name: "weighted".into(),
            kind: "loadbalance".into(),
            source_models: vec!["claude-opus*".into()],
            target_models: vec!["kiro/claude-next-2".into(), "claude-next-3".into()],
            weights: Some(vec![1, 0]),
            service_ids: vec!["svc".into()],
            ..Default::default()
        };
        config.model_mapping.push(map.clone());
        map.enabled = false;
        map.target_models[0] = "claude-next-disabled".into();
        config.model_mapping.push(map);
        let rule = FailoverConfig {
            automatic: true,
            enabled: true,
            service_ids: vec!["svc".into(), "other".into()],
            api_key_ids: vec!["ak".into()],
            source_models: vec!["claude*".into()],
            selector: Some(Box::new(ModelMappingRule {
                kind: "fallback".into(),
                source_models: vec!["anthropic.claude-next-1".into(), "claude-next*".into()],
                ..Default::default()
            })),
            ..Default::default()
        };
        for service in ["svc", "other"] {
            let context = ModelMappingContext {
                provider_id: "kiro",
                service_id: Some(service),
                api_key_id: Some("ak"),
                remaining_percent: None,
            };
            let ids = activation_candidates(&config, &rule, &[], context).collect::<Vec<_>>();
            if service == "svc" {
                assert_eq!(ids, ["claude-next-1", "claude-next-2"]);
            } else {
                assert_eq!(ids, ["claude-next-1"]);
            }
        }
    }

    #[test]
    fn free_tier_matrix_covers_premium_non_opus_models() {
        for model in [
            "claude-opus-4.8",
            "claude-sonnet-4.6",
            "claude-sonnet-5",
            "claude-haiku-4.5",
            "gpt-5.6-terra",
        ] {
            assert!(!static_subscription_can_serve(
                Some(SubscriptionKind::Free),
                model
            ));
        }
        for model in [
            "auto",
            "claude-sonnet-4.5",
            "claude-sonnet-4-20250514",
            "minimax-m2.5",
            "qwen3-coder-next",
        ] {
            assert!(static_subscription_can_serve(
                Some(SubscriptionKind::Free),
                model
            ));
        }
    }

    #[test]
    fn cold_start_rejects_non_ascii_date_suffixes() {
        for model in ["claude-sonnet-4-2026123日", "auto-测试日期"] {
            assert!(!static_subscription_can_serve(None, model));
        }
    }

    #[test]
    fn paid_tiers_remain_forward_compatible() {
        assert!(static_subscription_can_serve(
            Some(SubscriptionKind::Pro),
            "future-premium-model"
        ));
        assert!(!static_subscription_can_serve(
            Some(SubscriptionKind::Unknown),
            "future-premium-model"
        ));
    }

    #[test]
    fn fallback_catalog_is_filtered_by_subscription() {
        let free = static_models_for_subscription(Some(SubscriptionKind::Free));
        assert!(free.iter().any(|model| model.model_id == "auto"));
        assert!(!free.iter().any(|model| model.model_id == "claude-opus-4.6"));

        let power = static_models_for_subscription(Some(SubscriptionKind::Power));
        assert!(power
            .iter()
            .any(|model| model.model_id == "claude-opus-4.6"));
    }
}
