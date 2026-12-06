//! Login rate limiting (adr/0039): failed sign-ins are counted per username
//! and per client address over a sliding window, and a key that reaches the
//! limit is refused before its password is checked until its oldest
//! counted failure leaves the window.
//!
//! In memory: a restart forgets the counts, which costs an attacker one
//! more window per restart and saves a database write per failed sign-in.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// What a failure is counted against.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LimitKey {
    /// A lowercased username, whether or not an account has it.
    User(String),
    /// The client address the host resolved.
    Client(IpAddr),
    /// The first-run setup endpoint, which has no username.
    Setup,
}

/// Above this many tracked keys, keys whose failures have all left the
/// window are dropped, so a stream of distinct usernames cannot grow the
/// map past what one window of traffic holds.
const PRUNE_ABOVE: usize = 10_000;

/// Counts failed sign-ins and says when a key is locked out.
#[derive(Debug)]
pub struct LoginLimiter {
    max_failures: usize,
    window: Duration,
    failures: Mutex<HashMap<LimitKey, VecDeque<Instant>>>,
}

impl LoginLimiter {
    #[must_use]
    pub fn new(max_failures: u32, window: Duration) -> Self {
        Self {
            max_failures: usize::try_from(max_failures.max(1)).unwrap_or(usize::MAX),
            window,
            failures: Mutex::new(HashMap::new()),
        }
    }

    /// `Err(retry_after)` when any of `keys` is locked out at `now`: the
    /// time until its oldest counted failure leaves the window.
    pub fn check(&self, keys: &[LimitKey], now: Instant) -> Result<(), Duration> {
        let mut failures = self.failures.lock();
        let mut wait = Duration::ZERO;
        for key in keys {
            if let Some(times) = failures.get_mut(key) {
                expire(times, now, self.window);
                if times.len() >= self.max_failures
                    && let Some(oldest) = times.front()
                {
                    wait = wait.max(self.window.saturating_sub(now - *oldest));
                }
            }
        }
        if wait.is_zero() { Ok(()) } else { Err(wait) }
    }

    /// Count one failure against each of `keys`.
    pub fn record_failure(&self, keys: &[LimitKey], now: Instant) {
        let mut failures = self.failures.lock();
        if failures.len() > PRUNE_ABOVE {
            failures.retain(|_, times| {
                expire(times, now, self.window);
                !times.is_empty()
            });
        }
        for key in keys {
            let times = failures.entry(key.clone()).or_default();
            expire(times, now, self.window);
            times.push_back(now);
            // Never more than the limit is needed to decide a lockout.
            while times.len() > self.max_failures {
                times.pop_front();
            }
        }
    }

    /// Forget `key`'s failures: a successful sign-in clears its username.
    pub fn clear(&self, key: &LimitKey) {
        self.failures.lock().remove(key);
    }
}

fn expire(times: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    while times
        .front()
        .is_some_and(|t| now.saturating_duration_since(*t) >= window)
    {
        times.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const WINDOW: Duration = Duration::from_secs(900);

    fn user(name: &str) -> LimitKey {
        LimitKey::User(name.into())
    }

    #[test]
    fn locks_at_the_limit_until_the_oldest_failure_leaves_the_window() {
        let limiter = LoginLimiter::new(3, WINDOW);
        let t0 = Instant::now();
        let keys = [user("alice")];
        for i in 0..2 {
            limiter.record_failure(&keys, t0 + Duration::from_secs(i));
            assert_eq!(limiter.check(&keys, t0 + Duration::from_secs(i)), Ok(()));
        }
        limiter.record_failure(&keys, t0 + Duration::from_secs(2));
        assert_eq!(
            limiter.check(&keys, t0 + Duration::from_secs(10)),
            Err(WINDOW - Duration::from_secs(10))
        );
        // The first failure leaves the window: one slot opens.
        assert_eq!(limiter.check(&keys, t0 + WINDOW), Ok(()));
    }

    #[test]
    fn keys_are_independent_and_any_locked_key_refuses() {
        let limiter = LoginLimiter::new(1, WINDOW);
        let t0 = Instant::now();
        let ip = LimitKey::Client(IpAddr::from([198, 51, 100, 7]));
        limiter.record_failure(&[user("alice"), ip.clone()], t0);
        assert!(limiter.check(&[user("bob")], t0).is_ok());
        assert!(limiter.check(&[user("bob"), ip], t0).is_err());
        assert!(limiter.check(&[user("alice")], t0).is_err());
    }

    #[test]
    fn clear_forgets_a_key() {
        let limiter = LoginLimiter::new(1, WINDOW);
        let t0 = Instant::now();
        limiter.record_failure(&[user("alice")], t0);
        limiter.clear(&user("alice"));
        assert!(limiter.check(&[user("alice")], t0).is_ok());
    }

    proptest! {
        /// Whatever the failure times, a key is refused exactly when at
        /// least `max` of its failures fall within the window before now.
        #[test]
        fn refusal_matches_failures_in_the_window(
            max in 1u32..6,
            offsets in proptest::collection::vec(0u64..3_000, 0..20),
            probe in 0u64..4_000,
        ) {
            let limiter = LoginLimiter::new(max, WINDOW);
            let t0 = Instant::now();
            let mut sorted = offsets.clone();
            sorted.sort_unstable();
            let probe = probe.max(sorted.last().copied().unwrap_or(0));
            for o in &sorted {
                limiter.record_failure(&[user("u")], t0 + Duration::from_secs(*o));
            }
            let in_window = sorted
                .iter()
                .filter(|o| probe - **o < WINDOW.as_secs())
                .count();
            let refused = limiter
                .check(&[user("u")], t0 + Duration::from_secs(probe))
                .is_err();
            prop_assert_eq!(refused, in_window >= max as usize);
        }
    }
}
