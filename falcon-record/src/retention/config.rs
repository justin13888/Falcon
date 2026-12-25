//! How often the sweeper runs, and how much it may do at once.

use std::time::Duration;

use super::MIN_DECISION_DELAY;

/// Tunables for the sweeper.
#[derive(Debug, Clone)]
pub struct RetentionConfig {
    /// How often to run a sweep.
    pub sweep_interval: Duration,
    /// The least a sweep's budget is: chunks tiered or deleted per sweep,
    /// shared across all cameras.
    pub min_per_sweep: u32,
    /// The budget each swept camera adds, so the budget grows with the
    /// fleet: [`Self::budget`].
    pub per_camera_per_sweep: u32,
    /// How long ago a sealed chunk must have ended before it is tiered.
    pub decision_delay: Duration,
}

impl RetentionConfig {
    /// The production tunables (adr/0066): a sweep every 5 minutes, a
    /// decision delay of 10 minutes or two chunk lengths, whichever is
    /// longer, and a budget of at least 200 chunks a sweep that grows by
    /// four sweep intervals' worth of chunks per camera. A chunk costs the
    /// budget twice, once to tier it and once to delete it, so a fleet's
    /// steady state spends half its budget and a backlog drains at the
    /// same rate again.
    #[must_use]
    pub fn new(chunk_duration: Duration) -> Self {
        let sweep_interval = Duration::from_secs(300);
        let per_interval = sweep_interval
            .as_millis()
            .div_ceil(chunk_duration.as_millis().max(1));
        Self {
            sweep_interval,
            min_per_sweep: 200,
            per_camera_per_sweep: u32::try_from(per_interval.saturating_mul(4)).unwrap_or(u32::MAX),
            decision_delay: MIN_DECISION_DELAY.max(chunk_duration.saturating_mul(2)),
        }
    }

    /// The chunks a sweep over `cameras` cameras may tier or delete.
    #[must_use]
    pub fn budget(&self, cameras: usize) -> u32 {
        let fleet = u32::try_from(cameras)
            .unwrap_or(u32::MAX)
            .saturating_mul(self.per_camera_per_sweep);
        self.min_per_sweep.max(fleet)
    }
}
