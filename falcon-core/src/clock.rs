//! Time abstraction.
//!
//! Production code uses [`WallClock`] (wraps `jiff::Timestamp::now` and
//! `tokio::time::sleep`). Tests use `testkit::TestClock`, which lets callers
//! advance time deterministically.

mod watch;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jiff::Timestamp;
pub use watch::ClockWatch;

/// Source of the current time, both wall-clock and monotonic.
///
/// All long-running tasks should accept a `&dyn Clock` (or `Arc<dyn Clock>`)
/// rather than calling `Timestamp::now()` / `tokio::time::sleep` directly so tests
/// can drive their schedules.
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait Clock: Send + Sync + 'static {
    /// Current wall-clock time in UTC.
    fn now(&self) -> Timestamp;

    /// Sleep for `dur`. Equivalent to `tokio::time::sleep` for [`WallClock`].
    async fn sleep(&self, dur: Duration);
}

/// Production [`Clock`] backed by jiff + tokio.
#[derive(Debug, Clone, Default)]
pub struct WallClock;

impl WallClock {
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    #[must_use]
    pub fn shared() -> Arc<dyn Clock> {
        Arc::new(Self)
    }
}

#[async_trait]
impl Clock for WallClock {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }

    async fn sleep(&self, dur: Duration) {
        tokio::time::sleep(dur).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn wallclock_sleep_uses_tokio_pause() {
        let clock = WallClock;
        let start = tokio::time::Instant::now();
        clock.sleep(Duration::from_secs(60)).await;
        // Under start_paused tokio auto-advances; elapsed *virtual* time = 60s.
        assert!(start.elapsed() >= Duration::from_secs(60));
    }

    #[test]
    fn wallclock_now_is_recent() {
        let clock = WallClock;
        let before = Timestamp::now();
        let now = clock.now();
        let after = Timestamp::now();
        assert!(now >= before && now <= after);
    }
}
