//! Use the same canonical model identity as the policy validator. Never
//! use family fallback or a nearby version to pool budgets or evidence.
use super::{matching, target, Attempt, Failover, TransferInput};
use crosslane_core::config::UntaggedConfig;
use crosslane_core::model_policy::model_key;
use std::borrow::Cow;

impl Failover {
    /// Keep the first configured spelling across an alias-only hot reload.
    /// This preserves old reservations, cooldowns, samples and start tokens.
    pub(super) fn target_key<'a>(&'a self, model: &'a str) -> &'a str {
        if self.targets.is_empty() || self.targets.contains_key(model) {
            return model;
        }
        let key = model_key(model);
        self.targets
            .keys()
            .find(|m| model_key(m) == key)
            .map_or(model, String::as_str)
    }

    pub(super) fn normalize<'a>(
        &self,
        cfg: &UntaggedConfig,
        input: &'a TransferInput,
    ) -> Cow<'a, TransferInput> {
        let mut result = Cow::Borrowed(input);
        if let Some(t) = target(cfg, &input.target) {
            let stable = self.target_key(&t.model);
            if stable != input.target {
                result.to_mut().target = stable.into();
            }
        }
        result
    }

    pub(super) fn normalize_attempt(&self, cfg: &UntaggedConfig, attempt: &mut Attempt) {
        if matching(cfg, attempt).is_some() {
            return;
        }
        if let Some(t) = target(cfg, &attempt.model) {
            let stable = self.target_key(&t.model);
            if stable != attempt.model {
                attempt.model = stable.into();
            }
            return;
        }
        let key = model_key(&attempt.model);
        if let Some(source) = cfg
            .claude
            .failover
            .iter()
            .filter(|r| {
                r.enabled
                    && r.service_ids.contains(&attempt.service)
                    && r.api_key_ids.contains(&attempt.key)
            })
            .flat_map(|r| &r.source_models)
            .find(|m| model_key(m) == key)
        {
            attempt.model.clone_from(source);
        }
    }
}
