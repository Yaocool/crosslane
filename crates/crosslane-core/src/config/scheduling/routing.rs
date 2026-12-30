//! Keep migration reports free of arbitrary configuration values. Indices
//! refer to the stored mappings, never to generated runtime targets.
use super::{Config, Deserialize, Serialize};
use crate::config::ModelMappingRule;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutingNoticeKind {
    LegacyWildcard,
    Shadowed,
    ConditionalFallback,
    Direct,
    StaticWildcard,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutingNotice {
    pub index: usize,
    pub code: RoutingNoticeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earlier: Option<usize>,
}

impl RoutingNotice {
    pub fn message(&self) -> String {
        match self.code {
            RoutingNoticeKind::LegacyWildcard => {
                "自动分流接管时跳过旧通配映射。观察、冻结或关闭后恢复普通映射，可能直转 GPT".into()
            }
            RoutingNoticeKind::Shadowed => format!(
                "此规则可能被 model_mapping.{} 遮住。检查 priority，同值按配置顺序",
                self.earlier.unwrap_or_default()
            ),
            RoutingNoticeKind::ConditionalFallback => {
                "仅在自动分流生效时匹配调度型号。手写策略、冻结、观察或关闭时休眠".into()
            }
            RoutingNoticeKind::Direct => "直接映射，开启调度后仍生效".into(),
            RoutingNoticeKind::StaticWildcard => {
                "通配映射指向其他 GPT，仍会直转。请明确使用 direct 或 fallback".into()
            }
        }
    }
}

impl ModelMappingRule {
    pub fn legacy_capacity_mapping(&self, target: &str) -> bool {
        self.enabled
            && (self.providers.is_empty() || self.providers.iter().any(|p| p == "kiro"))
            && self.target_account_group.is_none()
            && self.max_remaining_credit_percent.is_none()
            && self.schedule.as_ref().is_none_or(|s| {
                s.mode == "always"
                    && s.start.is_none()
                    && s.end.is_none()
                    && s.start_minutes.is_none()
                    && s.end_minutes.is_none()
                    && s.days.is_none()
                    && s.days_of_week.is_none()
                    && s.start_at.is_none()
                    && s.end_at.is_none()
            })
            && matches!(self.kind.as_str(), "replace" | "alias")
            && matches!(self.target_models.as_slice(),[t] if t.strip_prefix("kiro/").unwrap_or(t)==target)
            && self
                .source_models
                .iter()
                .any(|s| matches!(s.as_str(), "claude*" | "claude-*"))
    }
}

fn overlap(a: &ModelMappingRule, b: &ModelMappingRule) -> bool {
    let intersect = |x: &[String], y: &[String]| {
        x.is_empty() || y.is_empty() || x.iter().any(|id| y.contains(id))
    };
    intersect(
        a.api_key_ids.as_deref().unwrap_or_default(),
        b.api_key_ids.as_deref().unwrap_or_default(),
    ) && (a.service_ids.is_empty() && b.service_ids.is_empty()
        || a.service_ids
            .iter()
            .chain(&b.service_ids)
            .any(|id| a.matches_service(Some(id)) && b.matches_service(Some(id))))
}

impl Config {
    pub fn routing_notices(&self) -> Vec<RoutingNotice> {
        let mut notices = Vec::new();
        let mut rules = self
            .model_mapping
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r.enabled && (r.providers.is_empty() || r.providers.iter().any(|p| p == "kiro"))
            })
            .collect::<Vec<_>>();
        rules.sort_by_key(|(_, r)| r.priority);
        for (pos, &(index, rule)) in rules.iter().enumerate() {
            use RoutingNoticeKind::*;
            let target = rule
                .target_models
                .first()
                .map(|t| t.strip_prefix("kiro/").unwrap_or(t))
                .unwrap_or_default();
            let code = match rule.kind.as_str() {
                "direct" => Some(Direct),
                "fallback" => Some(ConditionalFallback),
                _ if rule.legacy_capacity_mapping(&self.pool.capacity_failover.target_model) => {
                    Some(LegacyWildcard)
                }
                _ if target.starts_with("gpt-") && rule.legacy_capacity_mapping(target) => {
                    Some(StaticWildcard)
                }
                _ => None,
            };
            if let Some(code) = code {
                notices.push(RoutingNotice {
                    index,
                    code,
                    earlier: None,
                });
            }
            if let Some((earlier, _)) = rules[..pos].iter().find(|(_, r)| {
                (r.kind == "fallback") == (rule.kind == "fallback")
                    && overlap(r, rule)
                    && r.source_models
                        .iter()
                        .filter_map(|p| p.strip_suffix('*'))
                        .any(|prefix| rule.source_models.iter().any(|s| s.starts_with(prefix)))
            }) {
                notices.push(RoutingNotice {
                    index,
                    code: Shadowed,
                    earlier: Some(*earlier),
                });
            }
        }
        notices
    }

    pub fn validate_capacity_transition(&self, previous: &Config) -> Result<(), String> {
        let before = &previous.pool.capacity_failover.target_model;
        let after = &self.pool.capacity_failover.target_model;
        if before == after {
            return Ok(());
        }
        for (i, r) in self.model_mapping.iter().enumerate() {
            if previous.model_mapping.iter().any(|old| {
                // A display-name change is not an opt-in to direct routing.
                // Compare the wildcard's destination and effective scope.
                overlap(old, r)
                    && ((old.legacy_capacity_mapping(before) && r.legacy_capacity_mapping(before))
                        || (old.legacy_capacity_mapping(after) && r.legacy_capacity_mapping(after)))
            }) {
                return Err(format!("model_mapping.{i} ({}) 在默认备用目标变更后用途会改变。请同步更新目标，或显式选择 direct / fallback",r.name));
            }
        }
        Ok(())
    }
}
