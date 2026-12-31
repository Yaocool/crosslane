//! Pace actual catalog page starts. A concurrency limit alone lets fast
//! responses turn a whole scan into a burst. Quota and generation traffic
//! never wait on this queue.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{Mutex as AsyncMutex, MutexGuard, OwnedSemaphorePermit, Semaphore};
use tokio::time::{timeout, timeout_at, Instant};

use super::{build_error, KiroError};

const WAVE: Duration = Duration::from_secs(10);
const RECOVERY: Duration = Duration::from_secs(30);

/// One budget across all pages and endpoints. At 1 page/s a single wave
/// of 20 callers can take longer to pace than the entire network timeout.
pub(super) struct CatalogBudget {
    pub(super) deadline: Instant,
    pacing_left: Duration,
}

impl CatalogBudget {
    pub(super) fn new() -> Self {
        Self {
            deadline: Instant::now() + Duration::from_secs(15),
            pacing_left: Duration::from_secs(60),
        }
    }

    async fn pace<F: std::future::Future>(
        &mut self,
        wait: F,
        endpoint: &str,
    ) -> Result<F::Output, KiroError> {
        let start = Instant::now();
        let result = timeout(self.pacing_left, wait)
            .await
            .map_err(|_| KiroError {
                status: None,
                endpoint: endpoint.into(),
                message: "ListAvailableModels timed out waiting for the catalog rate limit".into(),
            })?;
        let elapsed = start.elapsed().min(self.pacing_left);
        self.deadline += elapsed;
        self.pacing_left -= elapsed;
        Ok(result)
    }
}

#[derive(Default)]
pub(super) struct CatalogRate {
    state: Mutex<Rate>,
    waiters: AsyncMutex<()>,
}

#[derive(Default)]
struct Rate {
    last_start: Option<Instant>,
    ceiling: u64,
    current: u64,
    last_throttle: Option<(String, Instant)>,
    last_cut: Option<Instant>,
    next_raise: Option<Instant>,
}

impl Rate {
    fn next(&self, now: Instant) -> Option<Instant> {
        if self.current == 0 {
            return None;
        }
        let next =
            self.last_start? + Duration::from_nanos(1_000_000_000_u64.div_ceil(self.current));
        (next > now).then_some(next)
    }

    fn configure(&mut self, ceiling: u64) {
        if ceiling == 0 {
            *self = Self::default();
        } else {
            self.current = if self.current < self.ceiling {
                self.current.min(ceiling)
            } else {
                ceiling
            };
            self.ceiling = ceiling;
        }
    }

    fn throttled(&mut self, id: &str, now: Instant) {
        if self.ceiling == 0 {
            return;
        }
        // An isolated throttle already has a per-account Retry-After. Only
        // cut the shared rate for distinct accounts, once per window.
        if self
            .last_throttle
            .as_ref()
            .is_some_and(|(last, at)| last != id && now.saturating_duration_since(*at) < WAVE)
            && self
                .last_cut
                .is_none_or(|at| now.saturating_duration_since(at) >= WAVE)
        {
            self.current = (self.current / 2).max(1);
            self.last_cut = Some(now);
        }
        self.last_throttle = Some((id.to_owned(), now));
        self.next_raise = Some(now + RECOVERY);
    }

    fn succeeded(&mut self, now: Instant) {
        if self.current < self.ceiling && self.next_raise.is_some_and(|at| now >= at) {
            self.current += 1;
            self.next_raise = Some(now + RECOVERY);
        }
    }
}

impl CatalogRate {
    fn state(&self) -> std::sync::MutexGuard<'_, Rate> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn configure(&self, ceiling: u64) {
        self.state().configure(ceiling);
    }

    pub(super) fn current(&self) -> u64 {
        self.state().current
    }

    pub(super) fn throttled(&self, id: &str) {
        self.state().throttled(id, Instant::now());
    }

    pub(super) fn succeeded(&self) {
        self.state().succeeded(Instant::now());
    }

    // Prefer FIFO, especially near 1/s where losing repeated races for the
    // next slot can exhaust the discovery deadline. Some callers drive a
    // whole scan inside a single future and can stop polling it. Let others
    // bypass a stalled head if the clock hasn't advanced by the next tick.
    async fn turn(&self) -> Option<MutexGuard<'_, ()>> {
        let queued = self.waiters.lock();
        tokio::pin!(queued);
        loop {
            let at = self.state().next(Instant::now())?;
            let deadline = at + Duration::from_millis(5);
            if let Ok(guard) = tokio::time::timeout_at(deadline, &mut queued).await {
                return Some(guard);
            }
        }
    }

    pub(super) async fn acquire(
        &self,
        slots: &Arc<Semaphore>,
        budget: &mut CatalogBudget,
        endpoint: &str,
    ) -> Result<OwnedSemaphorePermit, KiroError> {
        let _turn = budget.pace(self.turn(), endpoint).await?;
        // Never hold the clock or reserve future starts while waiting.
        // Recheck after admission in case a waiter had to bypass the queue.
        loop {
            let next = self.state().next(Instant::now());
            if let Some(at) = next {
                budget.pace(tokio::time::sleep_until(at), endpoint).await?;
                continue;
            }
            let permit = timeout_at(budget.deadline, Arc::clone(slots).acquire_owned())
                .await
                .map_err(|_| KiroError {
                    status: None,
                    endpoint: endpoint.into(),
                    message: "ListAvailableModels timed out waiting for a short-request slot"
                        .into(),
                })?
                .map_err(build_error)?;
            let mut rate = self.state();
            let now = Instant::now();
            if rate.next(now).is_none() {
                rate.last_start = Some(now);
                return Ok(permit);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn page(gate: &CatalogRate, slots: &Arc<Semaphore>) -> OwnedSemaphorePermit {
        gate.acquire(slots, &mut CatalogBudget::new(), "test")
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn all_twenty_queued_catalogs_keep_their_network_budget() {
        let gate = CatalogRate::default();
        gate.configure(40);
        let slots = Arc::new(Semaphore::new(1));
        // Scale the clock so the last caller waits over four network timeouts.
        futures::future::join_all((0..20).map(|_| async {
            let mut budget = CatalogBudget {
                deadline: Instant::now() + Duration::from_millis(100),
                pacing_left: Duration::from_secs(3),
            };
            drop(gate.acquire(&slots, &mut budget, "test").await.unwrap());
            assert!(budget.deadline > Instant::now());
        }))
        .await;
    }

    #[tokio::test]
    async fn pacing_can_outlast_the_network_budget_without_resetting_it_per_page() {
        let gate = CatalogRate::default();
        gate.configure(1);
        let slots = Arc::new(Semaphore::new(1));
        let mut budget = CatalogBudget {
            deadline: Instant::now() + Duration::from_millis(500),
            pacing_left: Duration::from_millis(1500),
        };
        let start = Instant::now();
        drop(gate.acquire(&slots, &mut budget, "test").await.unwrap());
        drop(gate.acquire(&slots, &mut budget, "test").await.unwrap());
        assert!(start.elapsed() >= Duration::from_secs(1));
        let remaining = budget.deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero() && remaining <= Duration::from_millis(500));
        let error = gate.acquire(&slots, &mut budget, "test").await.unwrap_err();
        assert!(error.message.contains("catalog rate limit"));
        assert_eq!(slots.available_permits(), 1);
    }

    #[tokio::test]
    async fn waiting_for_a_short_slot_still_uses_the_network_budget() {
        let gate = CatalogRate::default();
        let slots = Arc::new(Semaphore::new(0));
        let mut budget = CatalogBudget {
            deadline: Instant::now() + Duration::from_millis(20),
            pacing_left: Duration::from_secs(1),
        };
        let error = gate.acquire(&slots, &mut budget, "test").await.unwrap_err();
        assert!(error.message.contains("short-request slot"));
        assert!(Instant::now() >= budget.deadline);
    }

    #[test]
    fn isolated_account_does_not_reduce_the_global_rate_and_reload_preserves_backoff() {
        let mut rate = Rate::default();
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        rate.configure(12);
        rate.throttled("a", start);
        rate.throttled("a", at(1));
        assert_eq!(rate.current, 12);
        rate.throttled("b", at(2));
        rate.throttled("c", at(3));
        rate.configure(20);
        assert_eq!(rate.current, 6);
        rate.throttled("d", at(12));
        assert_eq!(rate.current, 3);
        rate.succeeded(at(41));
        assert_eq!(rate.current, 3);
        rate.succeeded(at(42));
        rate.succeeded(at(43));
        assert_eq!(rate.current, 4);
        rate.configure(2);
        assert_eq!(rate.current, 2);
    }

    #[tokio::test]
    async fn new_pages_do_not_overtake_existing_waiters() {
        let gate = CatalogRate::default();
        gate.configure(1);
        let slots = Arc::new(Semaphore::new(8));
        drop(page(&gate, &slots).await);
        let head = gate.turn().await.unwrap();
        let first = gate.turn();
        let later = gate.turn();
        tokio::pin!(first, later);
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut later).is_pending());
        drop(head);
        // Even when the later caller is polled first, it cannot jump ahead.
        assert!(futures::poll!(&mut later).is_pending());
        drop(first.await.unwrap());
        assert!(later.await.is_some());
    }

    #[tokio::test]
    async fn all_pages_share_one_clock_without_reserving_short_slots_or_catching_up() {
        let gate = CatalogRate::default();
        gate.configure(20);
        let slots = Arc::new(Semaphore::new(8));
        let start = Instant::now();
        drop(page(&gate, &slots).await);
        let suspended = page(&gate, &slots);
        tokio::pin!(suspended);
        assert!(futures::poll!(&mut suspended).is_pending());
        assert_eq!(slots.available_permits(), 8);
        let permits = tokio::join!(
            page(&gate, &slots),
            page(&gate, &slots),
            page(&gate, &slots)
        );
        drop(permits);
        assert!(start.elapsed() >= Duration::from_millis(150));
    }
}
