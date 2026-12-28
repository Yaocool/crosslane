//! Time shared by roster deadlines and the per-request wait budget.
//! Real UTC is sampled separately, only to detect clock changes.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn continuous() -> Option<Duration> {
    // Unlike std::time::Instant on these hosts, both clocks advance
    // across system sleep. Neither follows a step of the UTC clock.
    #[cfg(target_os = "linux")]
    let id = libc::CLOCK_BOOTTIME;
    #[cfg(target_os = "macos")]
    let id = libc::CLOCK_MONOTONIC;
    let mut ts = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: clock_gettime writes one timespec to a valid aligned
    // destination. Only a successful call initializes the output.
    if unsafe { libc::clock_gettime(id, ts.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: clock_gettime above returned success.
    let ts = unsafe { ts.assume_init() };
    Some(Duration::new(
        ts.tv_sec.try_into().ok()?,
        ts.tv_nsec.try_into().ok()?,
    ))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn continuous() -> Option<Duration> {
    None
}

struct Clock {
    epoch_ms: u64,
    origin: Option<Duration>,
    fallback: Instant,
    last_ns: AtomicU64,
}

impl Clock {
    fn global() -> &'static Self {
        static CLOCK: OnceLock<Clock> = OnceLock::new();
        CLOCK.get_or_init(|| Self {
            epoch_ms: wall_time_ms(),
            origin: continuous(),
            fallback: Instant::now(),
            last_ns: AtomicU64::new(0),
        })
    }

    fn sample(&self, reading: Option<Duration>) -> Duration {
        let delta = self
            .origin
            .zip(reading)
            .and_then(|(start, now)| now.checked_sub(start))
            .unwrap_or_else(|| self.fallback.elapsed());
        // A failed platform read after suspend must never rewind a deadline.
        let ns = u64::try_from(delta.as_nanos()).unwrap_or(u64::MAX);
        Duration::from_nanos(ns.max(self.last_ns.fetch_max(ns, Ordering::Relaxed)))
    }
}

pub(super) fn elapsed() -> Duration {
    let clock = Clock::global();
    clock.sample(clock.origin.and_then(|_| continuous()))
}

pub fn scheduling_time_ms() -> u64 {
    Clock::global()
        .epoch_ms
        .saturating_add(elapsed().as_millis() as u64)
}

pub(super) fn wall_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suspend_counts_as_elapsed_but_never_steps_the_clock_backwards() {
        let clock = Clock {
            epoch_ms: 10_000,
            origin: Some(Duration::from_secs(123)),
            fallback: Instant::now(),
            last_ns: AtomicU64::new(0),
        };
        let before = clock.sample(Some(Duration::from_secs(125)));
        let after = clock.sample(Some(Duration::from_secs(194)));
        assert_eq!(after - before, Duration::from_secs(69));
        assert!(clock.sample(None) >= after);
        assert!(clock.sample(Some(Duration::from_secs(124))) >= after);
        assert!(clock.sample(Some(Duration::from_secs(195))) > after);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn host_exposes_a_suspend_aware_clock() {
        let before = continuous().unwrap();
        assert!(continuous().unwrap() >= before);
    }
}
