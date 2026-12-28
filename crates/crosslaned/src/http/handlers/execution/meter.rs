//! Non-streamed requests normally settle inline. A protected caller can
//! disconnect at any await, including between usage metadata and EOF. Keep
//! the account identity and reservation paired until one settlement owns them.

use super::{
    usage_record, AccountLease, ApiError, AppState, Arc, CreditReservation, DecodedResponse,
    ReportedUsage, UpstreamAttemptLog, UsageRecord,
};
use crate::meter::MeterError;
use crosslane_kiro::UsageInfo;

pub(super) struct PendingUsage<'a> {
    owner: Option<(AccountLease, CreditReservation)>,
    reported: Option<ReportedUsage>,
    mapped: &'a str,
    original: &'a str,
    resolved: &'a str,
    path: &'a str,
}

impl<'a> PendingUsage<'a> {
    pub(super) fn new(
        lease: AccountLease,
        reservation: CreditReservation,
        legacy_reporting: bool,
        mapped: &'a str,
        original: &'a str,
        resolved: &'a str,
        path: &'a str,
    ) -> Self {
        let reported = (lease.policy_active() || legacy_reporting).then(ReportedUsage::default);
        Self {
            owner: Some((lease, reservation)),
            reported,
            mapped,
            original,
            resolved,
            path,
        }
    }

    pub(super) fn parts(
        &mut self,
    ) -> (
        &AccountLease,
        &mut CreditReservation,
        Option<&mut ReportedUsage>,
    ) {
        let (lease, reservation) = self.owner.as_mut().expect("unsettled usage");
        (lease, reservation, self.reported.as_mut())
    }

    fn reported_record(&self, usage: &UsageInfo) -> UsageRecord {
        let reported = DecodedResponse {
            usage: usage.clone(),
            ..DecodedResponse::default()
        };
        let mut record = usage_record(
            self.mapped,
            self.original,
            self.resolved,
            self.path,
            &reported,
            usage.credits,
        );
        record.token_usage_source = if usage.input_tokens > 0 || usage.output_tokens > 0 {
            "server".into()
        } else {
            String::new()
        };
        record
    }

    pub(super) async fn settle_error(
        mut self,
        mut error: ApiError,
        attempts: Vec<UpstreamAttemptLog>,
        trace_id: &str,
        request_id: &str,
    ) -> ApiError {
        let Some(reported) = &self.reported else {
            return error;
        };
        let lease = &self.owner.as_ref().expect("unsettled usage").0;
        if !reported.has_usage() && !lease.policy_active() {
            return error;
        }
        let context = &mut error.log_context;
        if context.provider_id.is_empty() {
            context.provider_id = "kiro".into();
        }
        if context.account_id.is_empty() {
            context.account_id = lease.account_id();
            if lease.current_identity().await {
                context.account_name = lease.account().await.display_name().to_owned();
            }
        }
        if context.endpoint.is_empty() {
            context.endpoint = reported.last_endpoint().to_owned();
        }
        if context.attempts.is_empty() {
            context.attempts = attempts;
        }
        if let Some(usage) = self.reported.take().and_then(ReportedUsage::into_reported) {
            let record = self.reported_record(&usage);
            context.confirmed_usage = Some(usage);
            if let Err(settlement_error) = self.settle(record).await {
                // A persistence failure occurs after ledger mutation. Never
                // repeat the charge or replace the actual upstream error.
                tracing::error!(trace_id, request_id, error = %settlement_error,
                    "failed to persist confirmed nonstream error usage");
            }
        }
        error
    }

    pub(super) async fn settle_response(
        mut self,
        state: &Arc<AppState>,
        decoded: &mut DecodedResponse,
    ) -> Result<f64, MeterError> {
        let active = self
            .owner
            .as_ref()
            .expect("unsettled usage")
            .0
            .policy_active();
        let record = if active && decoded.stop_reason.as_deref() == Some("refusal") {
            decoded.usage = self
                .reported
                .take()
                .and_then(ReportedUsage::into_reported)
                .unwrap_or_default();
            self.reported_record(&decoded.usage)
        } else {
            usage_record(
                self.mapped,
                self.original,
                self.resolved,
                self.path,
                decoded,
                super::credits(state, self.resolved, decoded),
            )
        };
        let credits = record.credits;
        self.settle(record).await?;
        Ok(credits)
    }

    async fn settle(mut self, record: UsageRecord) -> Result<(), MeterError> {
        let (lease, reservation) = self.owner.take().expect("settle once");
        let active = lease.policy_active();
        let work = settle_once(lease, reservation, record);
        if active {
            // If the client disconnects during persistence, dropping this
            // handle detaches only settlement. No generation is left running.
            tokio::spawn(work)
                .await
                .map_err(|error| MeterError::Persist(error.to_string()))?
        } else {
            work.await
        }
    }
}

async fn settle_once(
    mut lease: AccountLease,
    reservation: CreditReservation,
    record: UsageRecord,
) -> Result<(), MeterError> {
    lease.settle_credits(record.credits).await;
    reservation.settle(record).await
}

impl Drop for PendingUsage<'_> {
    fn drop(&mut self) {
        let Some((lease, reservation)) = self.owner.take() else {
            return;
        };
        if !lease.policy_active() {
            return;
        }
        lease.finish(crosslane_pool::LeaseOutcome::Cancelled);
        let Some(usage) = self.reported.take().and_then(ReportedUsage::into_reported) else {
            return;
        };
        let record = self.reported_record(&usage);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Err(error) = settle_once(lease, reservation, record).await {
                    tracing::error!(%error, "failed to persist cancelled nonstream usage");
                }
            });
        }
    }
}
