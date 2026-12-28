//! Join overlapping operations for a single live registration. Reserve before
//! entering a bounded stream so two batches with different widths also join.
//! No completed result survives the last interested caller.
use std::sync::Weak;

use crosslane_pool::{AccountHealth, AccountState};
use tokio::sync::Mutex as AsyncMutex;

use super::*;

pub(super) type Flights = Mutex<HashMap<String, Weak<Flight>>>;

pub(super) struct Flight {
    owner: Arc<AccountState>,
    token: AsyncMutex<Option<TokenReceipt>>,
    status: AsyncMutex<Option<crate::tasks::StatusReceipt>>,
}

type TokenResult = Result<RefreshOutcome, RefreshError>;

struct TokenReceipt {
    finished: Instant,
    account: Account,
    result: TokenResult,
}

/// Operation-scoped snapshot, never logged or written to disk.
pub(crate) struct RefreshTarget {
    pub(crate) started: Instant,
    account: Account,
    flight: Arc<Flight>,
}

fn same_grant(before: &Account, after: &Account) -> bool {
    RefreshedCredentials::same_owner(before, after)
        && before.credentials == after.credentials
        && before.profile_arn == after.profile_arn
}

impl RefreshTarget {
    pub(crate) fn id(&self) -> &str {
        &self.account.id
    }

    pub(crate) fn owner(&self) -> &Arc<AccountState> {
        &self.flight.owner
    }

    pub(crate) async fn status_lock(
        &self,
    ) -> tokio::sync::MutexGuard<'_, Option<crate::tasks::StatusReceipt>> {
        self.flight.status.lock().await
    }

    /// Wait for a grant already being renewed, but never hold the grant lock
    /// across a management request. Auth repair has priority over slow probes.
    pub(crate) async fn status_account(&self, pool: &AccountPool) -> anyhow::Result<Account> {
        let last = self.flight.token.lock().await;
        let current = self.current(pool).await?;
        anyhow::ensure!(
            same_grant(&self.account, &current)
                || last.as_ref().is_some_and(|r| r.finished >= self.started
                    && r.result.as_ref().is_ok_and(|out| out.changed)
                    && same_grant(&r.account, &current)),
            "account or credential changed during status refresh"
        );
        Ok(current)
    }

    async fn current(&self, pool: &AccountPool) -> Result<Account, RefreshError> {
        let owner = pool.get(self.id()).await.ok_or(RefreshError::NotFound)?;
        if !Arc::ptr_eq(&owner, &self.flight.owner) {
            return Err(RefreshError::NotFound);
        }
        let current = owner.account.read().await.clone();
        Ok(current)
    }
}

impl AppState {
    pub(crate) async fn refresh_target(
        &self,
        pool: &AccountPool,
        id: &str,
    ) -> Option<RefreshTarget> {
        let started = Instant::now();
        let owner = pool.get(id).await?;
        let flight = {
            let mut flights = lock(&self.maintenance);
            match flights
                .get(id)
                .and_then(Weak::upgrade)
                .filter(|v| Arc::ptr_eq(&v.owner, &owner))
            {
                Some(entry) => entry,
                None => {
                    let flight = Arc::new(Flight {
                        owner,
                        token: Default::default(),
                        status: Default::default(),
                    });
                    flights.insert(id.to_owned(), Arc::downgrade(&flight));
                    flight
                }
            }
        };
        let account = flight.owner.account.read().await.clone();
        Some(RefreshTarget {
            started,
            account,
            flight,
        })
    }

    pub(crate) async fn refresh_targets<'a>(
        &self,
        pool: &AccountPool,
        ids: impl Iterator<Item = &'a str>,
    ) -> HashMap<String, RefreshTarget> {
        let mut targets = HashMap::new();
        for id in ids {
            if let Some(target) = self.refresh_target(pool, id).await {
                targets.insert(id.to_owned(), target);
            }
        }
        targets
    }

    pub async fn refresh_account_token(
        &self,
        pool: &AccountPool,
        account_id: &str,
        force: bool,
    ) -> TokenResult {
        let target = self
            .refresh_target(pool, account_id)
            .await
            .ok_or(RefreshError::NotFound)?;
        self.refresh_target_token(pool, &target, force, None).await
    }

    pub async fn refresh_account_token_after_auth_failure(
        &self,
        pool: &AccountPool,
        account_id: &str,
        rejected: &str,
    ) -> TokenResult {
        let target = self
            .refresh_target(pool, account_id)
            .await
            .ok_or(RefreshError::NotFound)?;
        self.refresh_target_token(pool, &target, true, Some(rejected))
            .await
    }

    pub(crate) async fn refresh_target_token(
        &self,
        pool: &AccountPool,
        target: &RefreshTarget,
        force: bool,
        rejected: Option<&str>,
    ) -> TokenResult {
        let unchanged = || {
            Ok(RefreshOutcome {
                changed: false,
                persistence_error: None,
            })
        };
        if let Some(bearer) = rejected {
            target.owner().reject_renewing_token(bearer).await;
        }
        let mut last = target.flight.token.lock().await;
        let current = target.current(pool).await?;
        if rejected.is_some_and(|token| token != current.credentials.access_token)
            || (!force && !current.enabled)
        {
            return unchanged();
        }
        if current.credentials.auth_method == AuthMethod::ApiKey {
            return if force {
                Err(RefreshError::NotRefreshable)
            } else {
                unchanged()
            };
        }
        if let Some(receipt) = last
            .as_ref()
            .filter(|r| r.finished >= target.started && same_grant(&r.account, &current))
        {
            if rejected.is_none() || receipt.result.is_err() {
                if rejected.is_some() {
                    // A transient proactive failure is soft only until this
                    // exact bearer has actually been rejected by inference.
                    let live = target.flight.owner.account.read().await;
                    if same_grant(&current, &live) {
                        target.flight.owner.set_health(AccountHealth::Banned);
                    }
                }
                return receipt.result.clone();
            }
        }
        if !same_grant(&target.account, &current) {
            return unchanged();
        }
        let id = target.id();
        let mut issued = None;
        let result = match self.lock_account_refresh(id).await {
            Ok(_coordination) => {
                self.refresher()
                    .refresh_if_current(
                        pool,
                        (target.owner(), &current),
                        force,
                        rejected,
                        || self.reload_account_credentials(pool, id),
                        |refreshed| {
                            issued = Some(refreshed.clone());
                            self.persist_refreshed_credentials(pool, refreshed)
                        },
                    )
                    .await
            }
            Err(error) => Err(RefreshError::CredentialReload(format!(
                "failed to coordinate token refresh: {error}"
            ))),
        };
        let result = self.finish_token_refresh_with_identity(
            id,
            current.display_name(),
            current.enabled,
            result,
        );
        // A non-expiring automatic no-op cannot satisfy a forced rotation.
        if !result.as_ref().is_ok_and(|out| !out.changed) {
            if let Ok(account) = target.current(pool).await {
                // A superseding import can keep the same UID and Arc. Never
                // attribute its grant to the completed local rotation.
                let accepted = match issued {
                    Some(grant) => {
                        grant.applies_to(&account) && account.credentials == grant.credentials
                    }
                    None => same_grant(&current, &account),
                };
                if !accepted {
                    return result;
                }
                *last = Some(TokenReceipt {
                    finished: Instant::now(),
                    account,
                    result: result.clone(),
                });
            }
        }
        result
    }
}
