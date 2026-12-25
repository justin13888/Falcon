//! How long a subscription lasts, and when to renew, poll and retry.

use std::time::Duration;

use falcon_ingest::SubscriptionTerm;

/// How long a subscription is asked to live, and the renewal cadence derived
/// from it. Short enough that a Falcon crash frees the device's queue
/// promptly, long enough that renewal is not chatty.
pub(super) const SUBSCRIPTION_TERMINATION: Duration = Duration::from_secs(60);

/// Renew once less than this remains of the subscription's life.
const RENEW_MARGIN: Duration = Duration::from_secs(20);

/// How long the device may hold a `PullMessages` request open waiting for an
/// event. Long-polling is the point: a short timeout turns the subscription
/// into a polling loop.
const PULL_TIMEOUT: Duration = Duration::from_secs(20);

/// Floor on the interval between two empty polls. A conforming device holds
/// a `PullMessages` request open for the whole timeout, so this never
/// applies to one; a device that answers an empty queue instantly instead
/// would otherwise turn the long poll into a spin loop against its own HTTP
/// stack. Only empty responses wait — a queue with events in it is drained
/// at full speed.
pub(super) const MIN_EMPTY_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Backoff bounds for re-establishing a lost subscription.
pub(super) const RETRY_INITIAL: Duration = Duration::from_secs(1);

pub(super) const RETRY_MAX: Duration = Duration::from_secs(60);

/// Floor for a subscription term. A device that grants nothing usable — a
/// termination time already in the past, or seconds away — would otherwise
/// drive the renewal lead to zero and spin.
pub(super) const MIN_SUBSCRIPTION_TERM: Duration = Duration::from_secs(2);

/// Floor for a single poll's budget, so shortening it against an imminent
/// renewal can never degenerate into a busy loop.
const MIN_POLL_BUDGET: Duration = Duration::from_secs(1);

/// How long after establishing or renewing a subscription granted for `term`
/// the next renewal falls due.
///
/// The lead is [`RENEW_MARGIN`], but never more than half the term: a device
/// is free to grant less than we asked for, and 10 s is a common firmware
/// minimum. Subtracting a flat 20 s from that leaves no lead at all, so
/// renewal fell due the instant the subscription opened.
pub(super) fn renew_after(term: Duration) -> Duration {
    term.saturating_sub(RENEW_MARGIN.min(term / 2))
}

/// The subscription term actually in force.
///
/// `requested` is what we asked for; a device may grant less, and the grant is
/// what expires. The grant is measured on the device's own clock when it sent
/// one ([`SubscriptionTerm::remaining`]), because surveillance hardware
/// routinely runs without a working RTC: a camera an hour behind reports a
/// termination time in our past, and reading that as "already expired" would
/// collapse the term to its floor and renew at 1 Hz forever.
///
/// A device that named no termination — or named one we cannot read, which
/// on a clockless device is the same thing — keeps our own cadence. A grant
/// we *can* read is clamped below, because a term of milliseconds is not a
/// reason to spin.
pub(super) fn effective_term(requested: Duration, granted: SubscriptionTerm) -> Duration {
    granted.remaining().map_or(requested, |remaining| {
        remaining.clamp(MIN_SUBSCRIPTION_TERM, requested)
    })
}

/// How long this poll asks the *device* to hold the request.
///
/// A long poll occupies the loop and the renewal check only runs between
/// polls, so a full-length poll starting just before the deadline returned
/// after the subscription had already expired. Bounding the ask by the time
/// left closes most of that, but not all of it: the HTTP deadline is this
/// budget plus the client's own request timeout, so a device that stops
/// answering mid-poll still overshoots by that much.
pub(super) fn poll_budget(until_renew: Duration) -> Duration {
    PULL_TIMEOUT.min(until_renew).max(MIN_POLL_BUDGET)
}

/// Doubling retry delay for the `n`th consecutive session failure.
///
/// Derived from the failure count rather than carried in a separate
/// accumulator. `session` zeroes that count once a poll answers, so a camera
/// healthy since its last blip retries from [`RETRY_INITIAL`] instead of
/// inheriting an hours-old ceiling. A carried accumulator could not express
/// that: the only path to the doubling site is a failure, which has just
/// incremented the count, so the branch meant to reset the delay was
/// unreachable and the ceiling was permanent for the process lifetime.
pub(super) fn retry_delay(consecutive_failures: u32) -> Duration {
    let doublings = consecutive_failures.saturating_sub(1).min(16);
    RETRY_INITIAL
        .saturating_mul(2u32.saturating_pow(doublings))
        .min(RETRY_MAX)
}
