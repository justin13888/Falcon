//! Which recording mode is in force when, and what a sealed chunk is kept
//! as (adr/0043). Pure: retention gathers the facts from the database and
//! asks here.

use std::time::Duration;

use falcon_core::{RecordingMode, RecordingSettings, Weekday};
use falcon_db::ChunkTier;
use jiff::Timestamp;
use jiff::tz::Offset;

/// The mode in force at `at`: the mode of the schedule window covering it,
/// else the camera's own mode.
#[must_use]
pub(crate) fn mode_at(settings: &RecordingSettings, at: Timestamp) -> RecordingMode {
    let schedule = &settings.schedule;
    if schedule.windows.is_empty() {
        return settings.mode;
    }
    // A validated offset is at most ±18 hours, which jiff always accepts.
    let offset = Offset::from_seconds(schedule.utc_offset.seconds()).unwrap_or(Offset::UTC);
    let local = offset.to_datetime(at);
    let day = Weekday::from_jiff(local.weekday());
    let minute =
        u16::try_from(i32::from(local.hour()) * 60 + i32::from(local.minute())).unwrap_or_default();
    schedule
        .windows
        .iter()
        .find(|w| w.covers(day, minute))
        .map_or(settings.mode, |w| w.mode)
}

/// The most retentive mode in force at either end of `[from, to]`. A chunk
/// lasts a few minutes at most, so its two ends are the whole of what a
/// minute-grained schedule can say about it.
#[must_use]
pub(crate) fn mode_over(
    settings: &RecordingSettings,
    from: Timestamp,
    to: Timestamp,
) -> RecordingMode {
    mode_at(settings, from).max(mode_at(settings, to))
}

/// What a chunk is judged on when it is tiered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChunkFacts {
    /// The most retentive mode in force over the chunk.
    pub(crate) mode: RecordingMode,
    /// A review item overlaps the chunk, widened by the pre- and post-roll.
    pub(crate) event: bool,
    /// The chunk, or one within the pre- or post-roll, has motion.
    pub(crate) motion: bool,
}

/// The tier a sealed chunk earns.
#[must_use]
pub(crate) fn tier_for(facts: ChunkFacts) -> ChunkTier {
    if facts.event {
        return ChunkTier::Event;
    }
    match facts.mode {
        RecordingMode::Continuous => ChunkTier::Continuous,
        RecordingMode::Motion if facts.motion => ChunkTier::Continuous,
        RecordingMode::Motion | RecordingMode::Events => ChunkTier::Discard,
    }
}

/// How long footage of a tier is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Keep {
    /// Deleted at the next sweep.
    Discard,
    /// Kept this many days after it ended.
    Days(u32),
    /// Never deleted by retention; the quota and disk-pressure eviction
    /// still apply.
    Forever,
}

impl Keep {
    /// A day window where `0` means forever.
    fn days(days: u32) -> Self {
        if days == 0 {
            Self::Forever
        } else {
            Self::Days(days)
        }
    }

    /// How long ago a chunk must have ended to be deleted, or `None` when
    /// retention never deletes it.
    #[must_use]
    pub(crate) fn age(self) -> Option<Duration> {
        match self {
            Self::Discard => Some(Duration::ZERO),
            Self::Days(days) => Some(Duration::from_secs(u64::from(days) * 86_400)),
            Self::Forever => None,
        }
    }
}

/// How long the camera keeps footage of `tier`. A pending chunk is not
/// decided yet, so it is kept.
#[must_use]
pub(crate) fn keep_for(settings: &RecordingSettings, tier: ChunkTier) -> Keep {
    match tier {
        ChunkTier::Pending => Keep::Forever,
        ChunkTier::Discard => Keep::Discard,
        ChunkTier::Continuous => Keep::days(settings.continuous_days),
        // The longer of the two windows: event footage is never kept less
        // than the footage around it.
        ChunkTier::Event => {
            Keep::days(settings.continuous_days).max(Keep::days(settings.event_days))
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use falcon_core::{ClockTime, RecordingSchedule, ScheduleWindow, UtcOffset};
    use proptest::prelude::*;

    use super::*;

    fn window(days: &[Weekday], start: u16, end: u16, mode: RecordingMode) -> ScheduleWindow {
        ScheduleWindow {
            days: days.to_vec(),
            start: ClockTime::from_minutes(start).unwrap(),
            end: ClockTime::from_minutes(end).unwrap(),
            mode,
        }
    }

    fn scheduled(offset_secs: i32, windows: Vec<ScheduleWindow>) -> RecordingSettings {
        RecordingSettings {
            mode: RecordingMode::Events,
            schedule: RecordingSchedule {
                utc_offset: UtcOffset::from_seconds(offset_secs).unwrap(),
                windows,
            },
            ..RecordingSettings::default()
        }
    }

    fn at(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn no_windows_is_the_camera_mode() {
        let s = RecordingSettings {
            mode: RecordingMode::Motion,
            ..RecordingSettings::default()
        };
        assert_eq!(
            mode_at(&s, at("2026-12-07T12:00:00Z")),
            RecordingMode::Motion
        );
    }

    /// 2026-12-07 is a Monday.
    #[test]
    fn a_window_covers_its_days_from_start_up_to_end() {
        let s = scheduled(
            0,
            vec![window(
                &[Weekday::Mon],
                8 * 60,
                18 * 60,
                RecordingMode::Continuous,
            )],
        );
        for (when, mode) in [
            ("2026-12-07T07:59:59Z", RecordingMode::Events),
            ("2026-12-07T08:00:00Z", RecordingMode::Continuous),
            ("2026-12-07T17:59:59Z", RecordingMode::Continuous),
            ("2026-12-07T18:00:00Z", RecordingMode::Events),
            ("2026-12-08T12:00:00Z", RecordingMode::Events),
        ] {
            assert_eq!(mode_at(&s, at(when)), mode, "{when}");
        }
    }

    /// The window is read in its offset: 08:00 at -05:00 is 13:00 UTC, and
    /// Monday 02:00 at +05:00 is still Sunday in UTC.
    #[test]
    fn windows_are_read_in_the_schedule_offset() {
        let s = scheduled(
            -5 * 3600,
            vec![window(
                &[Weekday::Mon],
                8 * 60,
                9 * 60,
                RecordingMode::Continuous,
            )],
        );
        assert_eq!(
            mode_at(&s, at("2026-12-07T08:30:00Z")),
            RecordingMode::Events
        );
        assert_eq!(
            mode_at(&s, at("2026-12-07T13:30:00Z")),
            RecordingMode::Continuous
        );
        let s = scheduled(
            5 * 3600,
            vec![window(&[Weekday::Mon], 0, 3 * 60, RecordingMode::Motion)],
        );
        assert_eq!(
            mode_at(&s, at("2026-12-06T21:00:00Z")),
            RecordingMode::Motion
        );
    }

    #[test]
    fn a_window_to_midnight_covers_the_last_minute_of_the_day() {
        let s = scheduled(
            0,
            vec![window(
                &[Weekday::Mon],
                23 * 60,
                24 * 60,
                RecordingMode::Motion,
            )],
        );
        assert_eq!(
            mode_at(&s, at("2026-12-07T23:59:30Z")),
            RecordingMode::Motion
        );
        assert_eq!(
            mode_at(&s, at("2026-12-08T00:00:00Z")),
            RecordingMode::Events
        );
    }

    #[test]
    fn a_chunk_across_a_boundary_takes_the_more_retentive_mode() {
        let s = scheduled(
            0,
            vec![window(
                &[Weekday::Mon],
                8 * 60,
                9 * 60,
                RecordingMode::Continuous,
            )],
        );
        assert_eq!(
            mode_over(&s, at("2026-12-07T07:59:30Z"), at("2026-12-07T08:00:30Z")),
            RecordingMode::Continuous
        );
        assert_eq!(
            mode_over(&s, at("2026-12-07T08:59:30Z"), at("2026-12-07T09:00:30Z")),
            RecordingMode::Continuous
        );
    }

    #[test]
    fn tiers_follow_the_mode_unless_an_event_overlaps() {
        use RecordingMode::{Continuous, Events, Motion};
        for (mode, motion, tier) in [
            (Continuous, false, ChunkTier::Continuous),
            (Motion, true, ChunkTier::Continuous),
            (Motion, false, ChunkTier::Discard),
            (Events, true, ChunkTier::Discard),
        ] {
            let facts = ChunkFacts {
                mode,
                event: false,
                motion,
            };
            assert_eq!(tier_for(facts), tier, "{facts:?}");
            assert_eq!(
                tier_for(ChunkFacts {
                    event: true,
                    ..facts
                }),
                ChunkTier::Event
            );
        }
    }

    #[test]
    fn event_footage_is_kept_the_longer_window() {
        let s = |continuous_days, event_days| RecordingSettings {
            continuous_days,
            event_days,
            ..RecordingSettings::default()
        };
        assert_eq!(keep_for(&s(7, 30), ChunkTier::Event), Keep::Days(30));
        assert_eq!(keep_for(&s(30, 7), ChunkTier::Event), Keep::Days(30));
        assert_eq!(keep_for(&s(0, 7), ChunkTier::Event), Keep::Forever);
        assert_eq!(keep_for(&s(7, 0), ChunkTier::Event), Keep::Forever);
        assert_eq!(keep_for(&s(0, 7), ChunkTier::Continuous), Keep::Forever);
        assert_eq!(keep_for(&s(7, 30), ChunkTier::Discard), Keep::Discard);
        assert_eq!(keep_for(&s(7, 30), ChunkTier::Pending), Keep::Forever);
        assert_eq!(Keep::Days(2).age(), Some(Duration::from_secs(2 * 86_400)));
        assert_eq!(Keep::Discard.age(), Some(Duration::ZERO));
        assert_eq!(Keep::Forever.age(), None);
    }

    fn any_mode() -> impl Strategy<Value = RecordingMode> {
        prop_oneof![
            Just(RecordingMode::Events),
            Just(RecordingMode::Motion),
            Just(RecordingMode::Continuous),
        ]
    }

    fn any_tier() -> impl Strategy<Value = ChunkTier> {
        prop_oneof![
            Just(ChunkTier::Pending),
            Just(ChunkTier::Continuous),
            Just(ChunkTier::Event),
            Just(ChunkTier::Discard),
        ]
    }

    proptest! {
        /// Event footage is never kept less than any other tier's footage,
        /// whatever the windows.
        #[test]
        fn event_keeps_at_least_as_long_as_any_settled_tier(
            continuous_days in 0u32..=3650,
            event_days in 0u32..=3650,
            tier in any_tier(),
        ) {
            let s = RecordingSettings { continuous_days, event_days, ..RecordingSettings::default() };
            if tier != ChunkTier::Pending {
                prop_assert!(keep_for(&s, ChunkTier::Event) >= keep_for(&s, tier));
            }
        }

        /// An event always earns the event tier; without one, only
        /// continuous mode or motion keeps footage at all.
        #[test]
        fn a_chunk_is_kept_only_for_an_event_its_mode_or_its_motion(
            mode in any_mode(),
            event in any::<bool>(),
            motion in any::<bool>(),
        ) {
            let tier = tier_for(ChunkFacts { mode, event, motion });
            prop_assert_eq!(tier == ChunkTier::Event, event);
            let kept_by_mode = mode == RecordingMode::Continuous
                || (mode == RecordingMode::Motion && motion);
            prop_assert_eq!(tier == ChunkTier::Discard, !event && !kept_by_mode);
        }

        /// The mode in force is always the camera's mode or a window's mode,
        /// and with one window covering the whole week it is that window's.
        #[test]
        fn the_mode_in_force_comes_from_the_settings(
            secs in 0i64..4_000_000_000,
            offset_minutes in -1080i32..=1080,
            default in any_mode(),
            whole_week in any_mode(),
        ) {
            let when = Timestamp::from_second(secs).unwrap();
            let mut s = scheduled(offset_minutes * 60, Vec::new());
            s.mode = default;
            prop_assert_eq!(mode_at(&s, when), default);
            s.schedule.windows = vec![window(
                &[Weekday::Mon, Weekday::Tue, Weekday::Wed, Weekday::Thu,
                  Weekday::Fri, Weekday::Sat, Weekday::Sun],
                0,
                24 * 60,
                whole_week,
            )];
            prop_assert_eq!(mode_at(&s, when), whole_week);
            prop_assert!(mode_over(&s, when, when) == whole_week);
        }
    }
}
