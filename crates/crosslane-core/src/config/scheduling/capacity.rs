//! Resolve the built-in policy against live Kiro bindings. Generated rules and
//! their private target exist only in the routing snapshot, never on disk.
use super::*;
use crate::config::ModelMappingRule;
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CapacityFailoverConfig {
    pub enabled: bool,
    pub target_model: String,
    pub source_models: Vec<String>,
    pub request_classes: Vec<String>,
    pub when: FailoverWhen,
    pub partial_mode: PartialMode,
    pub triggers: Vec<PartialTrigger>,
    pub allow_zero_on_duty: bool,
    pub allow_empty_start: bool,
    pub allow_recovery_probe: bool,
    pub absence_recheck_seconds: u64,
    pub recovery_stable_seconds: u64,
    pub recovery_grace_seconds: u64,
    pub max_inflight: usize,
    pub starts_per_second: usize,
    pub start_burst: usize,
    pub max_ttft_ms: u64,
    pub max_idle_ms: u64,
    pub max_duration_ms: u64,
    pub min_success_rate: f64,
    pub max_cost_ratio: f64,
}

impl Default for CapacityFailoverConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            target_model: "gpt-5.6-terra".into(),
            source_models: vec!["claude*".into()],
            request_classes: vec!["stateless_text".into(), "claude_code".into()],
            when: FailoverWhen::ClaudeGroupEmpty,
            partial_mode: PartialMode::Overflow,
            triggers: vec![PartialTrigger::CapacityShortage],
            allow_zero_on_duty: true,
            allow_empty_start: true,
            allow_recovery_probe: true,
            absence_recheck_seconds: 5,
            recovery_stable_seconds: 120,
            recovery_grace_seconds: 300,
            max_inflight: 50,
            starts_per_second: 5,
            start_burst: 50,
            max_ttft_ms: 60_000,
            max_idle_ms: 120_000,
            max_duration_ms: 600_000,
            min_success_rate: 0.95,
            max_cost_ratio: 2.5,
        }
    }
}

impl CapacityFailoverConfig {
    pub(super) fn rule(&self) -> FailoverConfig {
        FailoverConfig {
            automatic: true,
            enabled: self.enabled,
            name: "kiro-claude-capacity".into(),
            source_models: self.source_models.clone(),
            when: self.when,
            allow_empty_start: self.allow_empty_start,
            allow_recovery_probe: self.allow_recovery_probe,
            absence_recheck_seconds: self.absence_recheck_seconds,
            recovery_stable_seconds: self.recovery_stable_seconds,
            recovery_grace_seconds: self.recovery_grace_seconds,
            partial: PartialFailoverConfig {
                mode: self.partial_mode,
                triggers: self.triggers.clone(),
                allow_zero_on_duty: self.allow_zero_on_duty,
                resume_after_full: self.when == FailoverWhen::ClaudeGroupEmpty
                    && self.partial_mode.executing()
                    && self.triggers.contains(&PartialTrigger::CapacityShortage),
                request_classes: self.request_classes.clone(),
                max_inflight: self.max_inflight,
                max_extra_cost_ratio: (self.max_cost_ratio - 1.).max(0.),
                ..Default::default()
            },
            quality: Some(FailoverQualityConfig {
                accepted: true,
                max_ttft_ms: self.max_ttft_ms,
                max_idle_ms: self.max_idle_ms,
                max_duration_ms: self.max_duration_ms,
                min_success_rate: self.min_success_rate,
                cost_ratio: self.max_cost_ratio,
            }),
            ..Default::default()
        }
    }
}

impl FailoverConfig {
    /// Manual grants keep their explicit source list. Only the generated
    /// capacity policy may match a family of concrete Kiro model IDs.
    pub fn claude_wildcard(&self) -> bool {
        self.automatic && self.source_models == ["claude*"]
    }

    pub fn matches_source(&self, model: &str) -> bool {
        if !self.claude_wildcard() {
            return self.source_models.iter().any(|id| id == model);
        }
        // The scheduler's model demand records have the same ID bound.
        if model.len() > 256 {
            return false;
        }
        let lower = model.to_ascii_lowercase();
        let id = lower.strip_prefix("anthropic.").unwrap_or(&lower);
        id.strip_prefix("claude").is_some_and(|tail| {
            tail.starts_with(['-', '.', '_'])
                && tail.bytes().any(|c| c.is_ascii_alphanumeric())
                && tail
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_'))
        })
    }
}

impl Config {
    /// A manual policy, including an explicit off/observe preset, owns routing.
    pub fn uses_capacity_defaults(&self) -> bool {
        let preset = &self.pool.capacity_failover;
        preset.enabled
            && (preset.when == FailoverWhen::ClaudeGroupEmpty || preset.partial_mode.executing())
            && self.pool.untagged.as_ref().is_some_and(|policy| {
                policy.mode == UntaggedMode::Enforce
                    && policy.failover_preset.is_none()
                    && policy.claude.failover.is_empty()
                    && policy.transfer_target.is_empty()
            })
    }

    /// Expand once per committed configuration, not once per request. The
    /// service/key lists are candidates. Both the HTTP layer and the pool
    /// still check the actual binding and both model permissions on every use.
    pub fn into_kiro_routing(mut self) -> Self {
        if !self.uses_capacity_defaults() {
            return self;
        }
        let policy = self.pool.untagged.as_ref().unwrap();
        let defaults = &self.pool.capacity_failover;
        let mut rule = defaults.rule();
        while self.model_mapping.iter().any(|m| m.name == rule.name) {
            rule.name.push('_');
        }
        let mut keys = BTreeSet::new();
        for service in self.proxy_service.iter().filter(|s| s.enabled) {
            // A single account can have both a service tag and a different
            // scheduling tag. Only the live inventory can decide that case.
            let eligible = match policy.scope {
                SchedulingScope::All => true,
                SchedulingScope::Untagged => service.uses_global_account_pool(),
                SchedulingScope::Selected => !service.uses_global_account_pool(),
            };
            if !self
                .allowed_providers_for_service(service)
                .contains(&"kiro")
                || (!eligible && service.account_ids.is_empty())
            {
                continue;
            }
            for id in &service.api_key_ids {
                if self.api_key.iter().any(|k| {
                    k.enabled
                        && k.id.as_ref() == Some(id)
                        && self.allowed_providers_for_key(k).contains(&"kiro")
                }) {
                    keys.insert(id.clone());
                    if rule.service_ids.last() != Some(&service.id) {
                        rule.service_ids.push(service.id.clone());
                    }
                }
            }
        }
        if keys.is_empty() {
            return self;
        }
        rule.api_key_ids = keys.into_iter().collect();
        // No source glob or public alias. Only a conditional transfer can
        // address this target. Never pick a same-named user mapping.
        rule.target_mapping = "kiro-capacity-target".into();
        while self
            .model_mapping
            .iter()
            .any(|m| m.name == rule.target_mapping)
        {
            rule.target_mapping.push('_');
        }
        self.model_mapping.push(ModelMappingRule {
            name: rule.target_mapping.clone(),
            target_models: vec![defaults.target_model.clone()],
            target_account_group: Some(AccountGroup::NonClaude),
            ..Default::default()
        });
        let policy = self.pool.untagged.as_mut().unwrap();
        // Named overrides compete in a separate priority list. Keep the default
        // last, even if the chosen override is temporarily unable to serve.
        let mut overrides: Vec<_> = self
            .model_mapping
            .iter()
            .filter(|m| m.enabled && m.kind == "fallback")
            .collect();
        overrides.sort_by_key(|m| m.priority);
        for mapping in overrides {
            let mut custom = rule.clone();
            custom.name.clone_from(&mapping.name);
            custom.target_mapping.clone_from(&mapping.name);
            custom.selector = Some(Box::new(mapping.clone()));
            policy.claude.failover.push(custom);
        }
        policy.claude.failover.push(rule);
        policy.transfer_target.push(TransferTargetConfig {
            model: defaults.target_model.clone(),
            max_inflight: defaults.max_inflight,
            starts_per_second: defaults.starts_per_second,
            start_burst: defaults.start_burst,
            ..Default::default()
        });
        for mapping in self
            .model_mapping
            .iter()
            .filter(|m| m.enabled && m.kind == "fallback")
        {
            let Some(target) = mapping.target_models.first() else {
                continue;
            };
            let target = target.strip_prefix("kiro/").unwrap_or(target);
            if !policy.transfer_target.iter().any(|t| {
                crate::model_policy::model_key(&t.model) == crate::model_policy::model_key(target)
            }) {
                policy.transfer_target.push(TransferTargetConfig {
                    model: target.to_owned(),
                    ..policy.transfer_target[0].clone()
                });
            }
        }
        self
    }
}
