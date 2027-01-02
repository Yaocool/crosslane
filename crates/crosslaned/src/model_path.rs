//! Keep the decisions made by the router, including models that never reached the wire.
use crosslane_pool::RouteRequest;
use crosslane_translate::error::{log_model, sanitize_error_message};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct ModelPath(Vec<Step>);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Step {
    model: String,
    reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trigger: Option<String>,
}

impl ModelPath {
    pub fn new(input: &str) -> Self {
        let mut path = Self::default();
        path.push(input, "request", None, None);
        path
    }

    pub fn provider(input: &str, target: &str, rule: Option<&str>) -> Self {
        let mut path = Self::new(input);
        path.push(
            target,
            if rule.is_some() {
                "model_map"
            } else {
                "provider_route"
            },
            rule,
            None,
        );
        path
    }

    pub fn planned(input: &str, policy: &RouteRequest, primary: &str, rule: Option<&str>) -> Self {
        if policy.auxiliary {
            return Self::new(input);
        }
        let mut path = Self::new(policy.client_model.as_deref().unwrap_or(input));
        if policy.client_model.is_some() {
            path.push(&policy.source, "provider_route", None, None);
        }
        if let Some(rule) = policy
            .mapping
            .as_deref()
            .or(policy.legacy_mapping.as_deref())
            .or(rule)
        {
            let target = policy
                .mapped_primary
                .as_deref()
                .or(policy.gateway_target.as_deref())
                .unwrap_or(primary);
            path.push(
                target,
                if policy.legacy_credit.is_some() {
                    "credit_mapping"
                } else {
                    "model_map"
                },
                Some(rule),
                None,
            );
        }
        if let Some(resolved) = &policy.resolved_primary {
            path.resolve(resolved);
        }
        path.resolve(primary);
        path
    }

    pub fn push(
        &mut self,
        model: &str,
        reason: &'static str,
        rule: Option<&str>,
        trigger: Option<&str>,
    ) {
        if model.is_empty() || self.0.last().is_some_and(|s| s.model == model) {
            return;
        }
        self.0.push(Step {
            model: model.into(),
            reason: reason.into(),
            rule: rule.map(sanitize_error_message),
            trigger: trigger.map(str::to_owned),
        });
    }

    pub fn resolve(&mut self, model: &str) {
        self.resolve_with_trigger(model, None);
    }

    pub fn resolve_with_trigger(&mut self, model: &str, trigger: Option<&str>) {
        let Some(last) = self.0.last() else {
            return self.push(model, "request", None, None);
        };
        if model.is_empty() || last.model == model {
            return;
        }
        let reason = if crosslane_core::model_policy::model_key(&last.model)
            == crosslane_core::model_policy::model_key(model)
        {
            "alias"
        } else if crosslane_translate::model::lower_kiro_model(&last.model, std::iter::once(model))
            .is_some()
        {
            "version_fallback"
        } else {
            "auto_resolution"
        };
        self.push(model, reason, None, trigger);
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &String> {
        self.0.iter().map(|step| &step.model)
    }

    pub fn ids(&self) -> Vec<String> {
        self.iter().cloned().collect()
    }

    // Keep raw IDs for authorization checks. Sanitize before emitting either
    // representation, including events logged before request accounting.
    pub fn sanitized(&self) -> Self {
        let mut path = self.clone();
        for step in &mut path.0 {
            step.model = log_model(&step.model);
        }
        path
    }

    pub fn log_steps(&self) -> String {
        serde_json::to_string(&self.sanitized()).expect("serializable model steps")
    }
}

impl std::fmt::Display for ModelPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, id) in self.iter().enumerate() {
            if index > 0 {
                f.write_str(" -> ")?;
            }
            f.write_str(&log_model(id))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_aliases_preserve_the_client_prefix_and_pre_resolution_target() {
        let policy = RouteRequest {
            client_model: Some("kiro/team".into()),
            source: "team".into(),
            gateway_target: Some("claude-opus-5.6".into()),
            resolved_primary: Some("claude-opus-5.5".into()),
            ..Default::default()
        };
        let mut path = ModelPath::planned("team", &policy, "claude-opus-5.5", Some("mixed"));
        path.resolve("claude-opus-5-5");
        let steps = serde_json::to_value(&path).unwrap();
        assert_eq!(
            path.ids(),
            [
                "kiro/team",
                "team",
                "claude-opus-5.6",
                "claude-opus-5.5",
                "claude-opus-5-5"
            ]
        );
        assert_eq!(steps[1]["reason"], "provider_route");
        assert_eq!(steps[2]["rule"], "mixed");
        assert_eq!(steps[3]["reason"], "version_fallback");
        assert_eq!(steps[4]["reason"], "alias");
    }

    #[test]
    fn logging_does_not_change_the_model_ids_used_for_policy_checks() {
        let mut path = ModelPath::new("invalid\nmodel");
        path.push("valid", "default_model", None, Some("model_unavailable"));
        assert_eq!(path.to_string(), "[invalid-model] -> valid");
        assert!(!path.log_steps().contains("invalid\\nmodel"));
        assert_eq!(path.ids(), ["invalid\nmodel", "valid"]);
    }
}
