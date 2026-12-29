//! Shared generation streams. The account scheduler lives in a different
//! crate; the last admission check belongs here, next to the actual send.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crosslane_core::config::UntaggedConfig;
use futures::future::BoxFuture;
use tokio::sync::Notify;
use tokio::time::Instant;

use super::KiroError;

/// A guard is specific to one generation. It must not perform any network
/// operations or queue for an account in `commit` while a stream is held.
pub trait GenerationAdmission: Send + Sync {
    /// A legacy lease still checks its authority at every physical send. It
    /// keeps the original FIFO, model-policy waits and endpoint retries.
    fn protected(&self) -> bool {
        true
    }
    fn service(&self) -> &str;
    fn claude_account(&self) -> bool;
    fn transferred(&self) -> bool;
    /// An optional relief route has a usable primary. It must not start a
    /// network lookup or spend a queue position before returning to it.
    fn immediate_only(&self) -> bool {
        false
    }
    fn retry(&self) -> bool {
        false
    }

    /// A caller may require parts of the current input to survive transport
    /// preparation unchanged. Check the actual masked copy before sending it.
    fn validate_input(&self, _original: &str, _outgoing: &str) -> Result<(), KiroError> {
        Ok(())
    }

    /// Withdraw the uncommitted account reservation when no stream is free.
    fn blocked(&self);
    fn remaining(&self) -> Option<Duration>;
    /// A policy reload can shorten a local wait while the generation is
    /// detached from its account. Fixed-budget clients keep a single timer.
    fn wait_until_expired(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            match self.remaining() {
                Some(remaining) => tokio::time::sleep(remaining).await,
                None => std::future::pending().await,
            }
        })
    }
    /// Time already spent in local queues before this stream reservation.
    fn waited_ms(&self) -> u64 {
        0
    }
    /// Reserve one shared waiting position. The guard's lifetime is exactly
    /// the wait, including its cancellation, and never includes a send.
    fn waiting(&self) -> Result<Box<dyn Send + '_>, KiroError>;
    /// Commit immediately before the first byte can leave the proxy. A
    /// withdrawn reservation can only be reacquired without waiting.
    fn commit(&self, withdrawn: bool) -> BoxFuture<'_, Result<(), KiroError>>;
    fn max_duration(&self) -> Option<Duration>;
    /// Only called for a real 429 response, before normalization of Kiro's
    /// legacy 403 rate-limit and quota errors.
    fn record_429(&self) {}
    /// A definitive rejection has arrived but the request was cancelled
    /// while awaiting its optional diagnostics. Preserve the header facts.
    fn cancelled_rejection(&self, _status: u16, _retry_after_ms: u64) {}
}

const CLAUDE: usize = 0;
const OTHER: usize = 1;

/// The active counters include waiting-for-headers and consuming a response,
/// not calls still waiting to obtain a stream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamCapacity {
    pub limit: usize,
    pub active: usize,
    pub claude_active: usize,
    pub waiting: usize,
    pub native_waiting: usize,
    pub reserved_claude: usize,
}

impl StreamCapacity {
    pub fn available(self, claude: bool) -> usize {
        let free = self.limit.saturating_sub(self.active);
        if claude {
            free
        } else {
            free.saturating_sub(self.reserved_claude.saturating_sub(self.claude_active))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sharing {
    weights: [usize; 2],
    reserved: usize,
    allow_new_waits: bool,
    queue_wait_ms: u64,
}

struct Pending {
    ready: Notify,
    joined: Instant,
    previous_wait_ms: u64,
    original_deadline: Option<Instant>,
    queue_wait_ms: AtomicU64,
}

impl Pending {
    fn deadline(&self) -> Option<Instant> {
        let original = self.original_deadline?;
        let limit = self.queue_wait_ms.load(Ordering::Acquire);
        if limit == 0 {
            // No waiting. The caller may still make one immediate claim.
            return None;
        }
        if limit == u64::MAX {
            return Some(original);
        }
        let remaining = Duration::from_millis(limit.saturating_sub(self.previous_wait_ms));
        Some(
            self.joined
                .checked_add(remaining)
                .map_or(original, |new| new.min(original)),
        )
    }

    fn waiting_until(&self) -> Result<Instant, KiroError> {
        let Some(deadline) = self.deadline() else {
            return Err(KiroError::stream_slot_timeout(0));
        };
        if Instant::now() >= deadline {
            return Err(self.timeout(deadline));
        }
        Ok(deadline)
    }

    fn timeout(&self, deadline: Instant) -> KiroError {
        KiroError::stream_slot_timeout(
            deadline.saturating_duration_since(self.joined).as_millis() as u64
        )
    }
}

struct ServiceQueue {
    group: usize,
    service: String,
    transferred: bool,
    retry: bool,
    pending: VecDeque<Arc<Pending>>,
}

struct State {
    limit: usize,
    active: [usize; 2],
    sharing: Option<Sharing>,
    turn: usize,
    used: usize,
    queues: VecDeque<ServiceQueue>,
    earliest_deadline: Option<Instant>,
}

impl State {
    // A timeout can elapse long before its task is next polled. Never give
    // such a ticket the only wakeup for a newly released stream. A stale
    // minimum costs at most one rescan after a grant or cancellation.
    fn prune_expired(&mut self) -> bool {
        let Some(deadline) = self.earliest_deadline else {
            return false;
        };
        let now = Instant::now();
        if deadline > now {
            return false;
        }
        let mut earliest = None;
        let mut removed = false;
        self.queues.retain_mut(|queue| {
            queue.pending.retain(|waiter| {
                if let Some(until) = waiter.deadline() {
                    if until <= now {
                        removed = true;
                        return false;
                    }
                    earliest = Some(earliest.map_or(until, |old: Instant| old.min(until)));
                }
                true
            });
            !queue.pending.is_empty()
        });
        self.earliest_deadline = earliest;
        removed
    }

    fn capacity(&self) -> StreamCapacity {
        let mut capacity = StreamCapacity {
            limit: self.limit,
            active: self.active[CLAUDE] + self.active[OTHER],
            claude_active: self.active[CLAUDE],
            reserved_claude: self.sharing.map_or(0, |s| s.reserved),
            ..Default::default()
        };
        for queue in &self.queues {
            capacity.waiting += queue.pending.len();
            if queue.group == OTHER && !queue.transferred {
                capacity.native_waiting += queue.pending.len();
            }
        }
        capacity
    }

    fn next(&self) -> Option<usize> {
        let capacity = self.capacity();
        if capacity.active >= capacity.limit {
            return None;
        }
        // First attempts take precedence over retries. Within a weighted
        // group, prefer native use and rotate each served service to the back.
        self.queues
            .iter()
            .enumerate()
            .filter(|(_, queue)| capacity.available(queue.group == CLAUDE) != 0)
            .min_by_key(|(_, queue)| (queue.retry, queue.group != self.turn, queue.transferred))
            .map(|(index, _)| index)
    }

    fn wake_one(&mut self) {
        if self.queues.is_empty() {
            self.earliest_deadline = None;
            return;
        }
        self.prune_expired();
        if let Some(index) = self.next() {
            self.queues[index].pending[0].ready.notify_one();
        }
    }

    fn grant(&mut self, group: usize) {
        self.active[group] += 1;
        if self.turn == group {
            self.used += 1;
            if self.used >= self.sharing.map_or(1, |s| s.weights[group]) {
                self.turn = 1 - group;
                self.used = 0;
            }
        }
        self.wake_one();
    }
}

/// Kept across a runtime client swap. A lower limit blocks new grants until
/// old transports drain, without losing their accounting or queue position.
pub(super) struct StreamSlots(Mutex<State>);

impl StreamSlots {
    pub(super) fn new(limit: usize) -> Self {
        Self(Mutex::new(State {
            limit,
            active: [0; 2],
            sharing: None,
            turn: CLAUDE,
            used: 0,
            queues: VecDeque::new(),
            earliest_deadline: None,
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|err| err.into_inner())
    }

    pub(super) fn configure(&self, limit: usize, config: Option<&UntaggedConfig>) {
        let mut state = self.state();
        let sharing = config.filter(|cfg| cfg.executing()).map(|cfg| Sharing {
            weights: [
                cfg.shared.claude_weight.max(1),
                cfg.shared.non_claude_weight.max(1),
            ],
            // Even during a capacity reduction, a stale reservation must
            // leave at least one stream usable by the other traffic.
            reserved: cfg
                .shared
                .reserved_claude_streams
                .min(limit.saturating_sub(1)),
            allow_new_waits: cfg.claude.queue.capacity > 0,
            queue_wait_ms: cfg.claude.queue.wait_ms,
        });
        if state.limit != limit || state.sharing != sharing {
            state.limit = limit;
            state.sharing = sharing;
            state.used = 0;
            if let Some(sharing) = sharing {
                // Only Claude and automatic transfers share this queue.
                // Native requests and already granted transports keep running.
                state.queues.retain(|queue| {
                    if queue.group != CLAUDE && !queue.transferred {
                        return true;
                    }
                    for waiter in &queue.pending {
                        // Never extend a previous deadline. Wake each affected
                        // task to replace its timer, including on cancellation.
                        if waiter
                            .queue_wait_ms
                            .fetch_min(sharing.queue_wait_ms, Ordering::AcqRel)
                            > sharing.queue_wait_ms
                        {
                            waiter.ready.notify_one();
                        }
                    }
                    sharing.queue_wait_ms != 0
                });
                // Rebuild the minimum and unlink expired tickets immediately,
                // without consulting the account pool under the stream lock.
                state.earliest_deadline = Some(Instant::now());
            }
            state.wake_one();
        }
    }

    pub(super) fn capacity(&self) -> StreamCapacity {
        let mut state = self.state();
        if state.prune_expired() {
            state.wake_one();
        }
        state.capacity()
    }

    pub(super) async fn acquire(
        self: &Arc<Self>,
        guard: Option<&dyn GenerationAdmission>,
        configured: Duration,
    ) -> Result<(StreamPermit, bool), KiroError> {
        let timeout = guard
            .and_then(|guard| guard.remaining())
            .map_or(configured, |budget| configured.min(budget));
        let mut ticket = self.join(guard, timeout);
        if let Some(slot) = ticket.try_claim() {
            return Ok((slot, false));
        }
        if guard.is_some_and(GenerationAdmission::immediate_only) {
            return Err(KiroError::unsent_route_change());
        }
        ticket.waiter.waiting_until()?;
        let _waiting = guard.map(|guard| guard.waiting()).transpose()?;
        if let Some(guard) = guard {
            guard.blocked();
        }
        loop {
            let deadline = ticket.waiter.waiting_until()?;
            tokio::time::timeout_at(deadline, ticket.waiter.ready.notified())
                .await
                .map_err(|_| ticket.waiter.timeout(deadline))?;
            ticket.waiter.waiting_until()?;
            if let Some(slot) = ticket.try_claim() {
                return Ok((slot, true));
            }
        }
    }

    fn join(
        self: &Arc<Self>,
        guard: Option<&dyn GenerationAdmission>,
        timeout: Duration,
    ) -> Ticket {
        // Never enter account-scheduler code while holding the stream lock.
        let previous_wait_ms = guard.map_or(0, GenerationAdmission::waited_ms);
        let joined = Instant::now();
        let requested = guard.map(|g| {
            (
                if g.claude_account() { CLAUDE } else { OTHER },
                g.service(),
                g.transferred(),
                g.retry(),
            )
        });
        let mut state = self.state();
        let (group, service, transferred, retry) = match (state.sharing, requested) {
            (Some(_), Some(requested)) => requested,
            // Preserve a single FIFO for the disabled and observe modes.
            _ => (OTHER, "", false, false),
        };
        // A capacity reduction limits new registrations. Tightening the
        // duration in configure() also applies to already queued tickets.
        let queue_wait_ms = state
            .sharing
            .filter(|_| group == CLAUDE || transferred)
            .map_or(u64::MAX, |s| {
                if s.allow_new_waits {
                    s.queue_wait_ms
                } else {
                    0
                }
            });
        let waiter = Arc::new(Pending {
            ready: Notify::new(),
            joined,
            previous_wait_ms,
            original_deadline: joined.checked_add(timeout).filter(|_| !timeout.is_zero()),
            queue_wait_ms: AtomicU64::new(queue_wait_ms),
        });
        if let Some(deadline) = waiter.deadline() {
            state.earliest_deadline = Some(
                state
                    .earliest_deadline
                    .map_or(deadline, |old| old.min(deadline)),
            );
        }
        if let Some(queue) = state.queues.iter_mut().find(|q| {
            q.group == group
                && q.transferred == transferred
                && q.service == service
                && q.retry == retry
        }) {
            queue.pending.push_back(Arc::clone(&waiter));
        } else {
            state.queues.push_back(ServiceQueue {
                group,
                service: service.to_owned(),
                transferred,
                retry,
                pending: VecDeque::from([Arc::clone(&waiter)]),
            });
        }
        Ticket {
            slots: Arc::clone(self),
            waiter,
            claimed: false,
        }
    }
}

struct Ticket {
    slots: Arc<StreamSlots>,
    waiter: Arc<Pending>,
    claimed: bool,
}

impl Ticket {
    fn try_claim(&mut self) -> Option<StreamPermit> {
        let mut state = self.slots.state();
        if state.prune_expired() {
            state.wake_one();
        }
        let index = state.next()?;
        if !Arc::ptr_eq(&state.queues[index].pending[0], &self.waiter) {
            return None;
        }
        let mut queue = state.queues.remove(index)?;
        queue.pending.pop_front();
        let group = queue.group;
        if !queue.pending.is_empty() {
            state.queues.push_back(queue);
        }
        state.grant(group);
        self.claimed = true;
        Some(StreamPermit {
            slots: Arc::clone(&self.slots),
            group,
        })
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if self.claimed {
            return;
        }
        let mut state = self.slots.state();
        state.queues.retain_mut(|queue| {
            queue
                .pending
                .retain(|waiter| !Arc::ptr_eq(waiter, &self.waiter));
            !queue.pending.is_empty()
        });
        state.wake_one();
    }
}

/// Kept alongside the generation body until it is consumed or dropped.
pub struct StreamPermit {
    slots: Arc<StreamSlots>,
    group: usize,
}

impl Drop for StreamPermit {
    fn drop(&mut self) {
        let mut state = self.slots.state();
        state.active[self.group] -= 1;
        state.wake_one();
    }
}
