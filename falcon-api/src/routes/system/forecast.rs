//! When a camera reaches its quota and the disk its watermark, projected
//! from what recording kept over the last day (adr/0060).

use falcon_core::RecordingSettings;

/// Farther than this, growth measured over a day predicts nothing.
const HORIZON_DAYS: f64 = 365.0;
/// A camera holding this much of its quota is held there by it: retention
/// trims to just under.
const HELD_BY_QUOTA: f64 = 0.9;

/// Where a store is heading.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Forecast {
    /// Growth has not been observed for long enough, or not all of it.
    Unknown,
    /// The limit is not reached within a year.
    Stable,
    /// The limit is reached after this many days.
    Fills(f64),
    /// The limit is reached already.
    Full,
}

/// One retention tier's footage of one camera.
#[derive(Debug, Clone, Copy)]
struct Tier {
    bytes: f64,
    /// Bytes added a day.
    growth: f64,
    /// The most it holds once expiry keeps pace with recording, on top of
    /// what a hold keeps from expiring; infinite when kept forever.
    settles_at: f64,
}

impl Tier {
    #[allow(clippy::cast_precision_loss)]
    fn new(kept: TierBytes, keep_days: u32) -> Self {
        let growth = kept.per_day.unwrap_or(0.0);
        Self {
            bytes: kept.bytes as f64,
            growth,
            settles_at: if keep_days == 0 {
                f64::INFINITY
            } else {
                growth * f64::from(keep_days) + kept.held as f64
            },
        }
    }

    /// Never less than now: footage above the settling point shrinks, but
    /// by how much each day is not known.
    fn after(&self, days: f64) -> f64 {
        (self.bytes + self.growth * days)
            .min(self.settles_at)
            .max(self.bytes)
    }
}

/// One camera's kept footage and its limits.
#[derive(Debug, Clone, Copy)]
pub(super) struct Footage {
    continuous: Tier,
    event: Tier,
    quota: Option<f64>,
    /// Whether the growth rates are observed rather than absent.
    observed: bool,
}

/// Bytes kept of a tier, and what was added to them a day: `None` when the
/// camera has too little history to tell, or some of it may be deleted.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct TierBytes {
    pub bytes: u64,
    /// The part of `bytes` under a hold, which never expires (adr/0064).
    pub held: u64,
    pub per_day: Option<f64>,
}

impl Footage {
    #[allow(clippy::cast_precision_loss)]
    pub(super) fn new(
        continuous: TierBytes,
        event: TierBytes,
        settings: &RecordingSettings,
    ) -> Self {
        // Event footage is kept the longer of the two windows, and 0 is
        // forever in either (adr/0053).
        let event_days = if settings.continuous_days == 0 || settings.event_days == 0 {
            0
        } else {
            settings.continuous_days.max(settings.event_days)
        };
        Self {
            continuous: Tier::new(continuous, settings.continuous_days),
            event: Tier::new(event, event_days),
            quota: (settings.quota_bytes > 0).then_some(settings.quota_bytes as f64),
            observed: continuous.per_day.is_some() && event.per_day.is_some(),
        }
    }

    /// Bytes after `days`, were there no quota.
    fn unbounded_after(&self, days: f64) -> f64 {
        self.continuous.after(days) + self.event.after(days)
    }

    /// Bytes added after `days`, the quota holding them down.
    fn added_after(&self, days: f64) -> f64 {
        let now = self.unbounded_after(0.0);
        let then = self.unbounded_after(days);
        (then.min(self.quota.unwrap_or(f64::INFINITY)) - now).max(0.0)
    }

    /// The most the camera can still add, when its quota tells and its
    /// growth does not: one trimmed within a day never shows its rate.
    fn room_in_quota(&self) -> Option<f64> {
        let (quota, now) = (self.quota?, self.unbounded_after(0.0));
        (now >= quota * HELD_BY_QUOTA).then(|| (quota - now).max(0.0))
    }

    /// When the camera reaches its quota; `None` when it has none.
    pub(super) fn quota_forecast(&self) -> Option<Forecast> {
        let quota = self.quota?;
        if self.unbounded_after(0.0) >= quota {
            return Some(Forecast::Full);
        }
        Some(if self.observed {
            first_day(|days| self.unbounded_after(days) >= quota)
        } else {
            Forecast::Unknown
        })
    }
}

/// When the footage of `cameras` takes `available` bytes down to
/// `watermark`, where disk-pressure eviction starts.
#[allow(clippy::cast_precision_loss)]
pub(super) fn disk_forecast(cameras: &[Footage], available: u64, watermark: u64) -> Forecast {
    if available <= watermark {
        return Forecast::Full;
    }
    let mut room = (available - watermark) as f64;
    for camera in cameras.iter().filter(|c| !c.observed) {
        match camera.room_in_quota() {
            Some(added) if added < room => room -= added,
            _ => return Forecast::Unknown,
        }
    }
    first_day(|days| {
        let growing = cameras.iter().filter(|c| c.observed);
        growing.map(|c| c.added_after(days)).sum::<f64>() >= room
    })
}

/// The first day `reached` holds, which must stay true once it does and be
/// false now.
fn first_day(reached: impl Fn(f64) -> bool) -> Forecast {
    if !reached(HORIZON_DAYS) {
        return Forecast::Stable;
    }
    let (mut before, mut after) = (0.0, HORIZON_DAYS);
    // Halving a year 40 times leaves well under a millisecond.
    for _ in 0..40 {
        let middle = f64::midpoint(before, after);
        if reached(middle) {
            after = middle;
        } else {
            before = middle;
        }
    }
    Forecast::Fills(after)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const GB: u64 = 1_000_000_000;

    fn settings(continuous_days: u32, event_days: u32, quota_bytes: u64) -> RecordingSettings {
        RecordingSettings {
            continuous_days,
            event_days,
            quota_bytes,
            ..RecordingSettings::default()
        }
    }

    #[allow(clippy::cast_precision_loss)]
    fn tier(bytes: u64, per_day: u64) -> TierBytes {
        TierBytes {
            bytes,
            held: 0,
            per_day: Some(per_day as f64),
        }
    }

    fn assert_fills(forecast: Option<Forecast>, days: f64) {
        assert!(
            matches!(forecast, Some(Forecast::Fills(d)) if (d - days).abs() < 1e-6),
            "{forecast:?}, not {days} days"
        );
    }

    /// 10 GB kept forever, growing 5 GB a day, reaches 60 GB in ten days.
    #[test]
    fn footage_kept_forever_fills_its_quota_at_its_rate() {
        let f = Footage::new(tier(10 * GB, 5 * GB), tier(0, 0), &settings(0, 0, 60 * GB));
        assert_fills(f.quota_forecast(), 10.0);
    }

    /// The same camera keeping a week settles at 35 GB: a 60 GB quota is
    /// never reached and a 30 GB one is, in four days.
    #[test]
    fn a_day_window_caps_growth_below_the_quota() {
        let kept = |quota| {
            Footage::new(
                tier(10 * GB, 5 * GB),
                tier(0, 0),
                &settings(7, 7, quota * GB),
            )
        };
        assert_eq!(kept(60).quota_forecast(), Some(Forecast::Stable));
        assert_fills(kept(30).quota_forecast(), 4.0);
    }

    /// Held footage never expires, so a camera settles that much higher: a
    /// week at 5 GB a day fits a 40 GB quota alone, but not beside 10 GB
    /// held.
    #[test]
    fn held_footage_stays_on_top_of_the_day_window() {
        let forecast = |held| {
            let kept = TierBytes {
                held: held * GB,
                ..tier(10 * GB, 5 * GB)
            };
            Footage::new(kept, tier(0, 0), &settings(7, 7, 40 * GB)).quota_forecast()
        };
        assert_eq!(forecast(0), Some(Forecast::Stable));
        assert_eq!(forecast(4), Some(Forecast::Stable));
        assert_fills(forecast(10), 6.0);
    }

    /// Continuous footage settles at 2 GB; event footage goes on for its
    /// own, longer window, or for ever when either window is.
    #[test]
    fn event_footage_grows_through_its_longer_window() {
        let f = Footage::new(tier(2 * GB, GB), tier(0, GB), &settings(2, 30, 12 * GB));
        assert_fills(f.quota_forecast(), 10.0);
        let f = Footage::new(tier(0, 0), tier(0, GB), &settings(0, 1, 100 * GB));
        assert_fills(f.quota_forecast(), 100.0);
    }

    #[test]
    fn a_reached_quota_is_full_and_an_unmeasured_camera_unknown() {
        let new = TierBytes::default();
        let at = |bytes, per_day| {
            let continuous = TierBytes {
                bytes,
                per_day,
                held: 0,
            };
            Footage::new(continuous, new, &settings(0, 0, GB)).quota_forecast()
        };
        assert_eq!(at(GB, None), Some(Forecast::Full));
        assert_eq!(at(0, None), Some(Forecast::Unknown));
        let none = Footage::new(new, new, &settings(0, 0, 0));
        assert_eq!(none.quota_forecast(), None);
    }

    /// Two cameras of 5 GB a day take 100 GB in ten days; one held by its
    /// quota after 10 GB leaves the other to take the remaining 90 GB.
    #[test]
    fn the_disk_fills_with_every_camera_and_quotas_hold() {
        let free = Footage::new(tier(0, 5 * GB), tier(0, 0), &settings(0, 0, 0));
        let held = Footage::new(tier(0, 5 * GB), tier(0, 0), &settings(0, 0, 10 * GB));
        let forecast = |cameras: &[Footage]| disk_forecast(cameras, 110 * GB, 10 * GB);
        assert_fills(Some(forecast(&[free, free])), 10.0);
        assert_fills(Some(forecast(&[free, held])), 18.0);
        assert_eq!(forecast(&[held, held]), Forecast::Stable);
        assert_eq!(forecast(&[]), Forecast::Stable);
        assert_eq!(disk_forecast(&[free], GB, GB), Forecast::Full);
        let new = Footage::new(
            TierBytes::default(),
            TierBytes::default(),
            &settings(0, 0, 0),
        );
        assert_eq!(forecast(&[free, new]), Forecast::Unknown);
    }

    /// A camera trimmed at its quota leaves the disk forecast standing,
    /// though its rate cannot be seen: it takes at most the 1 GB its 10 GB
    /// quota has left. One well under a quota may take any of it.
    #[test]
    fn a_camera_held_by_its_quota_needs_no_rate() {
        let unseen = |bytes, quota| {
            let kept = TierBytes {
                bytes,
                per_day: None,
                held: 0,
            };
            Footage::new(kept, tier(0, 0), &settings(0, 0, quota))
        };
        let free = Footage::new(tier(0, 5 * GB), tier(0, 0), &settings(0, 0, 0));
        let forecast = |cameras: &[Footage]| disk_forecast(cameras, 111 * GB, 10 * GB);
        assert_fills(Some(forecast(&[free, unseen(9 * GB, 10 * GB)])), 20.0);
        assert_eq!(forecast(&[unseen(10 * GB, 10 * GB)]), Forecast::Stable);
        for (bytes, quota) in [(9 * GB, 100 * GB), (9 * GB, 0), (1_800 * GB, 2_000 * GB)] {
            let forecast = forecast(&[free, unseen(bytes, quota)]);
            assert_eq!(forecast, Forecast::Unknown, "{bytes} of {quota}");
        }
    }

    proptest! {
        /// The day a forecast names is the first at the limit: just before
        /// it the footage is under, at it the footage is there.
        #[test]
        fn a_forecast_day_is_the_first_at_the_limit(
            (kept, event) in (0..100 * GB, 0..100 * GB),
            (rate, event_rate) in (0..10 * GB, 0..10 * GB),
            (days, event_days) in (0u32..60, 0u32..60),
            quota in GB..500 * GB,
        ) {
            let f = Footage::new(
                tier(kept, rate),
                tier(event, event_rate),
                &settings(days, event_days, quota),
            );
            #[allow(clippy::cast_precision_loss)]
            let limit = quota as f64;
            match f.quota_forecast() {
                Some(Forecast::Full) => prop_assert!(kept + event >= quota),
                Some(Forecast::Stable) => prop_assert!(f.unbounded_after(HORIZON_DAYS) < limit),
                Some(Forecast::Fills(day)) => {
                    prop_assert!(f.unbounded_after(day) >= limit);
                    prop_assert!(f.unbounded_after((day - 1e-6).max(0.0)) < limit);
                }
                other => prop_assert!(false, "{:?}", other),
            }
        }
    }
}
