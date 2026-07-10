//! [`TestClock`]: a manual-advance [`Clock`] for deterministic time in tests.
//!
//! Unlike `#[tokio::test(start_paused = true)]` (which auto-advances virtual
//! time whenever every task is idle) `TestClock` never moves on its own — a
//! test advances it explicitly with [`TestClock::advance`], and only the
//! `sleep`s whose deadline has passed wake up. This gives debounce / backoff /
//! retention / JWKS-TTL logic a clock the test fully owns, exactly as
//! `falcon-core/src/clock.rs` and `docs/core/ids-and-time.md` promise.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use falcon_core::Clock;
use parking_lot::Mutex;
use tokio::sync::oneshot;

/// A `sleep` that is waiting for time to advance past `deadline`.
#[derive(Debug)]
struct Waiter {
    /// Monotonic elapsed offset (since clock creation) at which to wake.
    deadline: Duration,
    wake: oneshot::Sender<()>,
}

#[derive(Debug)]
struct Inner {
    /// Wall-clock time returned by [`Clock::now`].
    now: DateTime<Utc>,
    /// Monotonic time elapsed since creation; drives `sleep` deadlines.
    elapsed: Duration,
    waiters: Vec<Waiter>,
}

/// Deterministic, manually advanced [`Clock`] implementation.
///
/// `now()` returns a wall-clock value that only changes when the test calls
/// [`advance`](TestClock::advance) or [`set_now`](TestClock::set_now).
/// `sleep(d)` registers a waiter that resolves once the clock has advanced by
/// at least `d`; a zero-duration sleep returns immediately.
#[derive(Debug, Clone)]
pub struct TestClock {
    inner: Arc<Mutex<Inner>>,
}

impl Default for TestClock {
    fn default() -> Self {
        Self::new()
    }
}

impl TestClock {
    /// A clock starting at a fixed, arbitrary epoch (2020-01-01T00:00:00Z) so
    /// timestamps are reproducible across runs.
    #[must_use]
    pub fn new() -> Self {
        let base = Utc
            .with_ymd_and_hms(2020, 1, 1, 0, 0, 0)
            .single()
            .unwrap_or_else(Utc::now);
        Self::starting_at(base)
    }

    /// A clock whose wall-clock reads `start`.
    #[must_use]
    pub fn starting_at(start: DateTime<Utc>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                now: start,
                elapsed: Duration::ZERO,
                waiters: Vec::new(),
            })),
        }
    }

    /// This clock as an `Arc<dyn Clock>`, for injecting into code that takes a
    /// shared clock handle.
    #[must_use]
    pub fn shared(&self) -> Arc<dyn Clock> {
        Arc::new(self.clone())
    }

    /// Current wall-clock value without going through the trait.
    #[must_use]
    pub fn now(&self) -> DateTime<Utc> {
        self.inner.lock().now
    }

    /// Move time forward by `by`, waking every `sleep` whose deadline has now
    /// passed. Wall-clock and monotonic time advance together.
    pub fn advance(&self, by: Duration) {
        let mut inner = self.inner.lock();
        inner.elapsed = inner.elapsed.saturating_add(by);
        inner.now = inner
            .now
            .checked_add_signed(chrono::Duration::from_std(by).unwrap_or_default())
            .unwrap_or(inner.now);
        let reached = inner.elapsed;
        let mut i = 0;
        while i < inner.waiters.len() {
            if inner.waiters[i].deadline <= reached {
                let w = inner.waiters.swap_remove(i);
                // Receiver may have been dropped (sleep future cancelled); ignore.
                let _ = w.wake.send(());
            } else {
                i += 1;
            }
        }
    }

    /// Jump the wall-clock reading to `to` without affecting monotonic sleep
    /// deadlines. Useful for retention-cutoff style tests that only inspect
    /// `now()`.
    pub fn set_now(&self, to: DateTime<Utc>) {
        self.inner.lock().now = to;
    }

    /// Number of `sleep`s currently parked on this clock.
    #[must_use]
    pub fn pending_sleepers(&self) -> usize {
        self.inner.lock().waiters.len()
    }
}

#[async_trait]
impl Clock for TestClock {
    fn now(&self) -> DateTime<Utc> {
        self.inner.lock().now
    }

    async fn sleep(&self, dur: Duration) {
        let rx = {
            let mut inner = self.inner.lock();
            let deadline = inner.elapsed.saturating_add(dur);
            if deadline <= inner.elapsed {
                // Zero-length sleep: already elapsed.
                return;
            }
            let (tx, rx) = oneshot::channel();
            inner.waiters.push(Waiter { deadline, wake: tx });
            rx
        };
        // The lock is released; park until an `advance` past our deadline.
        let _ = rx.await;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn now_only_moves_on_advance() {
        let clock = TestClock::new();
        let t0 = Clock::now(&clock);
        // No advance -> no movement, even across an await point.
        tokio::task::yield_now().await;
        assert_eq!(Clock::now(&clock), t0);
        clock.advance(Duration::from_secs(90));
        assert_eq!(Clock::now(&clock) - t0, chrono::Duration::seconds(90));
    }

    #[tokio::test]
    async fn sleep_wakes_only_after_its_deadline_is_advanced_past() {
        let clock = TestClock::new();
        let c = clock.clone();
        let handle = tokio::spawn(async move {
            c.sleep(Duration::from_millis(500)).await;
        });

        // Let the task register its waiter.
        while clock.pending_sleepers() == 0 {
            tokio::task::yield_now().await;
        }
        // Advancing short of the deadline must not wake it.
        clock.advance(Duration::from_millis(400));
        tokio::task::yield_now().await;
        assert!(!handle.is_finished(), "sleeper woke before its deadline");

        // Crossing the deadline wakes it.
        clock.advance(Duration::from_millis(100));
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn zero_sleep_returns_immediately() {
        let clock = TestClock::new();
        clock.sleep(Duration::ZERO).await; // must not hang
        assert_eq!(clock.pending_sleepers(), 0);
    }
}
