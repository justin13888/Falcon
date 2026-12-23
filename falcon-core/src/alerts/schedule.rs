//! Times of day (adr/0072): which arming mode is in force, and whether a
//! rule's quiet hours hold, at an instant.
//!
//! Every time of day is minutes after local midnight at a fixed UTC
//! offset: no time zone database is compiled in (adr/0023), so a
//! daylight-saving change is a change to the offset.

use jiff::Timestamp;

use super::{ArmingMode, ArmingState, ArmingTransition, QuietHours, Weekday};

const SECONDS_PER_DAY: i64 = 86_400;

/// `now` at `utc_offset_minutes`: days since 1970-01-01 there, and the
/// minute of that day.
fn local(now: Timestamp, utc_offset_minutes: i32) -> (i64, u16) {
    let seconds = now.as_second() + i64::from(utc_offset_minutes) * 60;
    let day = seconds.div_euclid(SECONDS_PER_DAY);
    // In 0..1440, so it fits.
    let minute = u16::try_from(seconds.rem_euclid(SECONDS_PER_DAY) / 60).unwrap_or(0);
    (day, minute)
}

/// The instant `minute` after local midnight of local `day`.
fn instant(day: i64, minute: u16, utc_offset_minutes: i32) -> Option<Timestamp> {
    let seconds =
        day * SECONDS_PER_DAY + i64::from(minute) * 60 - i64::from(utc_offset_minutes) * 60;
    Timestamp::from_second(seconds).ok()
}

impl ArmingState {
    /// The latest scheduled transition at or before `now`, and the mode it
    /// switched to. Of two transitions at the same minute, the later in
    /// the schedule wins.
    #[must_use]
    pub fn latest_transition(&self, now: Timestamp) -> Option<(Timestamp, ArmingMode)> {
        let (today, minute_now) = local(now, self.utc_offset_minutes);
        // A week back always reaches every weekday a transition names.
        for back in 0..=7 {
            let day = today - back;
            let weekday = Weekday::from_days_since_epoch(day);
            let latest = self
                .schedule
                .iter()
                .filter(|t| t.days.contains(&weekday) && (back > 0 || t.minute <= minute_now))
                .fold(None, |best: Option<&ArmingTransition>, t| match best {
                    Some(b) if b.minute > t.minute => Some(b),
                    _ => Some(t),
                });
            if let Some(t) = latest {
                return instant(day, t.minute, self.utc_offset_minutes).map(|at| (at, t.mode));
            }
        }
        None
    }

    /// The mode in force at `now`: the latest scheduled transition when it
    /// came after the mode was last set by hand, else the mode set by hand.
    #[must_use]
    pub fn effective_mode(&self, now: Timestamp) -> ArmingMode {
        match self.latest_transition(now) {
            Some((at, mode)) if at > self.set_at => mode,
            _ => self.mode,
        }
    }
}

impl QuietHours {
    /// Whether `now` falls in the daily window.
    #[must_use]
    pub fn contains(&self, now: Timestamp) -> bool {
        let (_, minute) = local(now, self.utc_offset_minutes);
        let (start, end) = (self.start_minute, self.end_minute);
        if start <= end {
            start <= minute && minute < end
        } else {
            minute >= start || minute < end
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeSet;

    use jiff::SignedDuration;
    use proptest::prelude::*;

    use super::*;
    use crate::{MAX_UTC_OFFSET_MINUTES, MINUTES_PER_DAY};

    fn effective_mode(s: &ArmingState, now: Timestamp) -> ArmingMode {
        s.effective_mode(now)
    }

    fn latest_transition(s: &ArmingState, now: Timestamp) -> Option<(Timestamp, ArmingMode)> {
        s.latest_transition(now)
    }

    fn in_quiet_hours(q: &QuietHours, now: Timestamp) -> bool {
        q.contains(now)
    }

    /// 2026-12-07T00:00:00Z, a Monday.
    fn monday() -> Timestamp {
        "2026-12-07T00:00:00Z".parse().unwrap()
    }

    fn at(day: i64, hour: i64, minute: i64) -> Timestamp {
        monday() + SignedDuration::from_secs(day * 86_400 + hour * 3600 + minute * 60)
    }

    fn every_day() -> BTreeSet<Weekday> {
        Weekday::ALL.into_iter().collect()
    }

    /// Away on weekdays at 08:30, home at 18:00; set home by hand on the
    /// Sunday before.
    fn weekday_schedule() -> ArmingState {
        let weekdays: BTreeSet<_> = Weekday::ALL.into_iter().take(5).collect();
        ArmingState {
            mode: ArmingMode::Home,
            set_at: at(-1, 12, 0),
            utc_offset_minutes: 0,
            schedule: vec![
                ArmingTransition {
                    days: weekdays.clone(),
                    minute: 8 * 60 + 30,
                    mode: ArmingMode::Away,
                },
                ArmingTransition {
                    days: weekdays,
                    minute: 18 * 60,
                    mode: ArmingMode::Home,
                },
            ],
        }
    }

    #[test]
    fn the_schedule_switches_on_its_days_and_minutes() {
        let s = weekday_schedule();
        assert_eq!(effective_mode(&s, at(0, 8, 29)), ArmingMode::Home);
        assert_eq!(effective_mode(&s, at(0, 8, 30)), ArmingMode::Away);
        assert_eq!(effective_mode(&s, at(0, 17, 59)), ArmingMode::Away);
        assert_eq!(effective_mode(&s, at(0, 18, 0)), ArmingMode::Home);
        // Saturday morning: Friday 18:00 still holds.
        assert_eq!(effective_mode(&s, at(5, 9, 0)), ArmingMode::Home);
        assert_eq!(
            latest_transition(&s, at(5, 9, 0)),
            Some((at(4, 18, 0), ArmingMode::Home))
        );
    }

    #[test]
    fn a_manual_set_holds_until_the_next_transition() {
        let mut s = weekday_schedule();
        s.mode = ArmingMode::Off;
        s.set_at = at(0, 9, 0);
        assert_eq!(effective_mode(&s, at(0, 9, 0)), ArmingMode::Off);
        assert_eq!(effective_mode(&s, at(0, 17, 0)), ArmingMode::Off);
        assert_eq!(effective_mode(&s, at(0, 18, 0)), ArmingMode::Home);
    }

    #[test]
    fn the_offset_moves_the_local_day() {
        // 08:30 at UTC-05:00 is 13:30 UTC.
        let mut s = weekday_schedule();
        s.utc_offset_minutes = -300;
        assert_eq!(effective_mode(&s, at(0, 13, 29)), ArmingMode::Home);
        assert_eq!(effective_mode(&s, at(0, 13, 30)), ArmingMode::Away);
        // Monday 02:00 UTC is still Sunday locally: no weekday transition.
        assert_eq!(effective_mode(&s, at(0, 2, 0)), ArmingMode::Home);
    }

    #[test]
    fn quiet_hours_wrap_midnight_and_empty_windows_are_never_quiet() {
        let night = QuietHours {
            start_minute: 22 * 60,
            end_minute: 7 * 60,
            utc_offset_minutes: 0,
        };
        assert!(in_quiet_hours(&night, at(0, 23, 0)));
        assert!(in_quiet_hours(&night, at(0, 6, 59)));
        assert!(!in_quiet_hours(&night, at(0, 7, 0)));
        assert!(!in_quiet_hours(&night, at(0, 21, 59)));
        assert!(in_quiet_hours(&night, at(0, 22, 0)));
        let empty = QuietHours {
            start_minute: 600,
            end_minute: 600,
            utc_offset_minutes: 0,
        };
        assert!(!in_quiet_hours(&empty, at(0, 10, 0)));
    }

    fn minute() -> impl Strategy<Value = u16> {
        0..MINUTES_PER_DAY
    }

    fn offset() -> impl Strategy<Value = i32> {
        -MAX_UTC_OFFSET_MINUTES..=MAX_UTC_OFFSET_MINUTES
    }

    fn instant_strategy() -> impl Strategy<Value = Timestamp> {
        (0i64..4_000_000_000).prop_map(|s| Timestamp::from_second(s).unwrap())
    }

    fn mode() -> impl Strategy<Value = ArmingMode> {
        prop_oneof![
            Just(ArmingMode::Home),
            Just(ArmingMode::Away),
            Just(ArmingMode::Off)
        ]
    }

    proptest! {
        /// A window and its complement split every minute between them.
        #[test]
        fn a_window_and_its_complement_partition_the_day(
            start in minute(), end in minute(), offset in offset(), now in instant_strategy(),
        ) {
            prop_assume!(start != end);
            let q = QuietHours { start_minute: start, end_minute: end, utc_offset_minutes: offset };
            let c = QuietHours { start_minute: end, end_minute: start, utc_offset_minutes: offset };
            prop_assert!(in_quiet_hours(&q, now) != in_quiet_hours(&c, now));
        }

        /// An offset only moves the window: quiet at an offset is quiet
        /// at UTC that many minutes later.
        #[test]
        fn an_offset_shifts_the_window(
            start in minute(), end in minute(), offset in offset(), now in instant_strategy(),
        ) {
            let q = QuietHours { start_minute: start, end_minute: end, utc_offset_minutes: offset };
            let utc = QuietHours { utc_offset_minutes: 0, ..q };
            let shifted = now + SignedDuration::from_mins(i64::from(offset));
            prop_assert_eq!(in_quiet_hours(&q, now), in_quiet_hours(&utc, shifted));
        }

        /// With no schedule the mode is the one set by hand.
        #[test]
        fn without_a_schedule_the_manual_mode_holds(
            m in mode(), offset in offset(), now in instant_strategy(),
        ) {
            let s = ArmingState {
                mode: m,
                set_at: Timestamp::UNIX_EPOCH,
                utc_offset_minutes: offset,
                schedule: Vec::new(),
            };
            prop_assert_eq!(effective_mode(&s, now), m);
        }

        /// A daily transition is never in the future, at most a day old,
        /// and decides the mode once it follows the manual set.
        #[test]
        fn a_daily_transition_is_the_latest_within_a_day(
            at_minute in minute(), m in mode(), manual in mode(),
            offset in offset(), now in instant_strategy(),
        ) {
            let s = ArmingState {
                mode: manual,
                set_at: Timestamp::UNIX_EPOCH,
                utc_offset_minutes: offset,
                schedule: vec![ArmingTransition { days: every_day(), minute: at_minute, mode: m }],
            };
            let (when, got) = latest_transition(&s, now).unwrap();
            prop_assert_eq!(got, m);
            prop_assert!(when <= now);
            prop_assert!(now.duration_since(when) < SignedDuration::from_hours(24));
            let expected = if when > s.set_at { m } else { manual };
            prop_assert_eq!(effective_mode(&s, now), expected);
            // Set by hand after it, the manual mode holds.
            let later = ArmingState { set_at: now, ..s };
            prop_assert_eq!(effective_mode(&later, now), manual);
        }
    }
}
