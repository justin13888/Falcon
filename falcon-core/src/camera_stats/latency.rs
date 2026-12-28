//! Latencies kept for a minute, and what they come to.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How far back latencies are summarised.
const LATENCY_WINDOW: Duration = Duration::from_secs(60);
/// Most latencies kept: a minute at 34 a second. A faster stream is
/// summarised over its latest samples only.
pub(super) const LATENCY_SAMPLES: usize = 2_048;

/// Latencies over the last minute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatencySummary {
    pub mean: Duration,
    pub p95: Duration,
}

pub(super) fn push_sample(
    samples: &mut VecDeque<(Instant, Duration)>,
    now: Instant,
    value: Duration,
) {
    if samples.len() == LATENCY_SAMPLES {
        samples.pop_front();
    }
    samples.push_back((now, value));
}

pub(super) fn recent(samples: &VecDeque<(Instant, Duration)>, now: Instant) -> Vec<Duration> {
    samples
        .iter()
        .filter(|(at, _)| now.saturating_duration_since(*at) <= LATENCY_WINDOW)
        .map(|(_, value)| *value)
        .collect()
}

/// The mean and the nearest-rank 95th percentile.
pub(super) fn summarise(mut values: Vec<Duration>) -> Option<LatencySummary> {
    values.sort_unstable();
    let rank = (values.len() * 95).div_ceil(100);
    let p95 = *values.get(rank.checked_sub(1)?)?;
    let total: Duration = values.iter().sum();
    Some(LatencySummary {
        mean: total / u32::try_from(values.len()).unwrap_or(u32::MAX),
        p95,
    })
}
