//! A subscription snapshot alone cannot distinguish an upgrade from a new seat.
//! Retain only accepted upgrades, scoped to the current UTC billing month.
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use crosslane_store::atomic;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use super::{
    activation::active_plan, cost::BillingMonth, EnterpriseClient, EnterpriseScope, EnterpriseUser,
    Mutation, Plan, MAX_COLLECTION_BYTES,
};

// Retain the previous target while a subsequent upgrade is propagating.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct UpgradeRecords(HashMap<String, HashMap<Plan, i64>>);

fn key(scope: &EnterpriseScope, user: &str) -> String {
    // The profile ARN includes the AWS account and region. Never store raw
    // directory identifiers, user names, emails or AWS credentials.
    let mut hash = Sha256::new();
    for part in [
        &scope.profile_arn,
        &scope.application_arn,
        &scope.identity_store_id,
        user,
    ] {
        hash.update(part.as_bytes());
        hash.update([0]);
    }
    format!("{:x}", hash.finalize())
}

impl UpgradeRecords {
    async fn read(path: &Path) -> std::io::Result<Self> {
        match tokio::fs::symlink_metadata(path).await {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
            Ok(meta) if !meta.is_file() || meta.len() > MAX_COLLECTION_BYTES as u64 => {
                return Err(std::io::ErrorKind::InvalidData.into())
            }
            Ok(_) => {}
        }
        Ok(serde_json::from_slice(&tokio::fs::read(path).await?)?)
    }

    pub(super) fn matches(
        &self,
        scope: &EnterpriseScope,
        user: &str,
        plan: Plan,
        activated_at: i64,
        now: OffsetDateTime,
    ) -> bool {
        if self.0.is_empty() {
            return false;
        }
        self.0
            .get(&key(scope, user))
            .and_then(|targets| targets.get(&plan))
            .is_some_and(|&accepted_at| {
                // A later activation may belong to a new subscription.
                accepted_at >= BillingMonth::for_utc_date(now.date()).start
                    && accepted_at <= now.unix_timestamp()
                    && activated_at <= accepted_at
            })
    }
}

impl EnterpriseClient {
    pub(super) async fn upgrades(&self) -> UpgradeRecords {
        if let Some(path) = &self.upgrade_file {
            match UpgradeRecords::read(path).await {
                Ok(records) => return records,
                Err(_) => {
                    tracing::warn!("Could not read Kiro upgrade history, using local observations")
                }
            }
        }
        self.mutations.upgrades.lock().await.clone()
    }

    pub(super) async fn record_plan_change(
        &self,
        scope: &EnterpriseScope,
        user: &EnterpriseUser,
        mutation: Mutation,
    ) {
        let now = OffsetDateTime::now_utc();
        let previous = user.direct_subscriptions.first().and_then(active_plan);
        let target = match mutation {
            Mutation::Upgrade(plan) if previous.is_some() => Some(plan),
            // A new or previously unactivated grant cannot inherit an old upgrade.
            Mutation::Create(_) | Mutation::Upgrade(_) => None,
            // Scheduled changes do not undo the current month's charge.
            Mutation::Downgrade(_) | Mutation::Cancel(_) => return,
        };
        let mut records = self.mutations.upgrades.lock().await;
        let _lock = if let Some(path) = &self.upgrade_file {
            // The AWS request is already accepted. A stuck local writer must
            // not hold every mutation slot indefinitely.
            let Ok(Ok(lock)) =
                tokio::time::timeout(Duration::from_secs(2), atomic::lock_file_exclusive(path))
                    .await
            else {
                tracing::warn!("Could not lock Kiro upgrade history");
                return;
            };
            let Ok(saved) = UpgradeRecords::read(path).await else {
                tracing::warn!("Could not load Kiro upgrade history for update");
                return;
            };
            *records = saved;
            Some(lock)
        } else {
            None
        };
        let key = key(scope, &user.user_id);
        if let Some(plan) = target {
            records
                .0
                .entry(key)
                .or_default()
                .insert(plan, now.unix_timestamp());
        } else if records.0.remove(&key).is_none() {
            return;
        }
        let start = BillingMonth::for_utc_date(now.date()).start;
        records.0.retain(|_, targets| {
            targets.retain(|_, at| *at >= start);
            !targets.is_empty()
        });
        if let Some(path) = &self.upgrade_file {
            if atomic::write_json_atomically(path, &*records, Some(0o600))
                .await
                .is_err()
            {
                // A local estimate failure must never cause a second AWS write.
                tracing::warn!(
                    "AWS accepted the plan change but Kiro upgrade history could not be saved"
                );
            }
        }
    }
}
