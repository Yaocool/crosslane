//! Weighted multi-account scheduler with RAII permits and credit reservations.

pub mod catalog;
pub mod failover;
mod pool;
mod refresh;
pub mod rotation;
mod scheduling;
mod state;

pub use pool::{
    account_credit_state, can_serve_subscription, effective_credit_limit, remaining_credit_percent,
    usage_credit_exhausted, AccountCreditState, AccountLease, AccountPool, AccountPoolCounts,
    PoolError, ScoreExplanation,
};
pub use refresh::{
    RefreshError, RefreshOutcome, RefreshedCredentials, ReloadedCredentials, TokenRefresher,
};
pub use scheduling::{
    identity_key, scheduling_time_ms, LeaseOutcome, RequestBudget, RoutePreview, RouteRequest,
    RouteScenario, ScheduleHealth, WaitGuard,
};
pub use state::{AccountHealth, AccountModels, AccountState};
