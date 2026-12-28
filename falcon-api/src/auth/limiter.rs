//! Login rate limiting (adr/0103): failed sign-ins are counted per username
//! and per client address over a sliding window, and a key that reaches the
//! limit is refused before its password is checked until its oldest
//! counted failure leaves the window. A guess is counted when it is
//! admitted and refunded once it proves right, so concurrent guesses cannot
//! slip past the check together.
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
    /// Every client whose address is unknown, where there is no username to
    /// count: at first-run setup, and as sign-ins at the OIDC issuer begin.
    Unknown,
}

/// A guess [`LoginLimiter::begin`] admitted and counted.
#[derive(Debug)]
#[must_use = "an attempt is refunded once it proves not to be a failure"]
pub struct Attempt {
    keys: Vec<LimitKey>,
    at: Instant,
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
    #[cfg(test)]
    fn check(&self, keys: &[LimitKey], now: Instant) -> Result<(), Duration> {
        self.locked_out(&mut self.failures.lock(), keys, now)
    }

    /// Admit one guess against `keys`, counting it as a failure in the same
    /// step as the check, so guesses in flight together can never number
    /// more than the limit allows. A guess that turns out right, or never
    /// reached the credential check, is handed back with [`Self::refund`];
    /// one that is never handed back stays counted.
    pub fn begin(&self, keys: &[LimitKey], now: Instant) -> Result<Attempt, Duration> {
        let mut failures = self.failures.lock();
        self.locked_out(&mut failures, keys, now)?;
        self.record(&mut failures, keys, now);
        Ok(Attempt {
            keys: keys.to_vec(),
            at: now,
        })
    }

    /// Uncount an attempt [`Self::begin`] admitted.
    pub fn refund(&self, attempt: Attempt) {
        let mut failures = self.failures.lock();
        for key in &attempt.keys {
            if let Some(times) = failures.get_mut(key)
                && let Some(i) = times.iter().rposition(|t| *t == attempt.at)
            {
                times.remove(i);
            }
        }
    }

    /// Count one failure against each of `keys`, as a refused attempt does.
    #[cfg(test)]
    fn record_failure(&self, keys: &[LimitKey], now: Instant) {
        self.record(&mut self.failures.lock(), keys, now);
    }

    fn locked_out(
        &self,
        failures: &mut HashMap<LimitKey, VecDeque<Instant>>,
        keys: &[LimitKey],
        now: Instant,
    ) -> Result<(), Duration> {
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

    fn record(
        &self,
        failures: &mut HashMap<LimitKey, VecDeque<Instant>>,
        keys: &[LimitKey],
        now: Instant,
    ) {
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
    fn begin_counts_the_attempt_it_admits_until_refunded() {
        let limiter = LoginLimiter::new(2, WINDOW);
        let t0 = Instant::now();
        let keys = [user("alice")];
        let first = limiter.begin(&keys, t0).unwrap();
        let _second = limiter.begin(&keys, t0).unwrap();
        // Two in flight fill the limit before either is checked.
        assert!(limiter.begin(&keys, t0).is_err());
        limiter.refund(first);
        assert!(limiter.begin(&keys, t0).is_ok());
        assert!(limiter.begin(&keys, t0).is_err());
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
