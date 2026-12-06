//! A camera's recording settings (adr/0043): its mode, weekly schedule
//! windows and retention tiers. The recorder writes every frame whatever
//! they say; retention reads them to decide which chunks to keep and for how
//! long.

use std::fmt;

use serde::{Deserialize, Serialize};
use validator::ValidationError;

/// What footage a camera keeps beyond the event tier, ordered from least to
/// most retentive so the most retentive of several is their maximum.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum RecordingMode {
    /// Only footage overlapping a review item is kept.
    Events,
    /// Footage with motion, or within the pre- or post-roll of motion, is
    /// kept too.
    Motion,
    /// Every chunk is kept.
    #[default]
    Continuous,
}

impl RecordingMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Events => "events",
            Self::Motion => "motion",
            Self::Continuous => "continuous",
        }
    }
}

/// A day of the week, as a schedule window names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Weekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl Weekday {
    /// The weekday of a civil date.
    #[must_use]
    pub fn from_jiff(day: jiff::civil::Weekday) -> Self {
        match day {
            jiff::civil::Weekday::Monday => Self::Mon,
            jiff::civil::Weekday::Tuesday => Self::Tue,
            jiff::civil::Weekday::Wednesday => Self::Wed,
            jiff::civil::Weekday::Thursday => Self::Thu,
            jiff::civil::Weekday::Friday => Self::Fri,
            jiff::civil::Weekday::Saturday => Self::Sat,
            jiff::civil::Weekday::Sunday => Self::Sun,
        }
    }
}

/// A time of day to the minute, written `HH:MM`; `24:00` is the end of the
/// day and is legal only as a window's `end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ClockTime(u16);

impl ClockTime {
    /// The end of the day, `24:00`.
    pub const END_OF_DAY: Self = Self(24 * 60);

    /// `minute` minutes past midnight, at most `24:00`.
    #[must_use]
    pub fn from_minutes(minute: u16) -> Option<Self> {
        (minute <= 24 * 60).then_some(Self(minute))
    }

    /// Minutes past midnight.
    #[must_use]
    pub fn minutes(self) -> u16 {
        self.0
    }
}

impl TryFrom<String> for ClockTime {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        let invalid = || format!("invalid time {s:?}: want HH:MM between 00:00 and 24:00");
        let (h, m) = s.split_once(':').ok_or_else(invalid)?;
        if h.len() != 2 || m.len() != 2 {
            return Err(invalid());
        }
        let h: u16 = h.parse().map_err(|_| invalid())?;
        let m: u16 = m.parse().map_err(|_| invalid())?;
        if m >= 60 {
            return Err(invalid());
        }
        Self::from_minutes(h * 60 + m).ok_or_else(invalid)
    }
}

impl From<ClockTime> for String {
    fn from(t: ClockTime) -> Self {
        t.to_string()
    }
}

impl fmt::Display for ClockTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}", self.0 / 60, self.0 % 60)
    }
}

/// A fixed offset from UTC, written `+HH:MM` or `-HH:MM` (`Z` is `+00:00`).
/// It does not follow daylight saving time (adr/0043).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct UtcOffset(i32);

impl UtcOffset {
    /// The largest offset in use on Earth is +14:00; anything past ±18:00
    /// is a typo.
    const MAX_SECONDS: i32 = 18 * 3600;

    /// `seconds` east of UTC, at most ±18 hours and whole minutes.
    #[must_use]
    pub fn from_seconds(seconds: i32) -> Option<Self> {
        (seconds.abs() <= Self::MAX_SECONDS && seconds % 60 == 0).then_some(Self(seconds))
    }

    /// Seconds east of UTC.
    #[must_use]
    pub fn seconds(self) -> i32 {
        self.0
    }
}

impl TryFrom<String> for UtcOffset {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        let invalid = || format!("invalid utc_offset {s:?}: want +HH:MM or -HH:MM");
        if s == "Z" {
            return Ok(Self(0));
        }
        let (sign, rest) = match s.split_at_checked(1) {
            Some(("+", rest)) => (1, rest),
            Some(("-", rest)) => (-1, rest),
            _ => return Err(invalid()),
        };
        let time = ClockTime::try_from(rest.to_string()).map_err(|_| invalid())?;
        Self::from_seconds(sign * i32::from(time.minutes()) * 60).ok_or_else(invalid)
    }
}

impl From<UtcOffset> for String {
    fn from(o: UtcOffset) -> Self {
        o.to_string()
    }
}

impl fmt::Display for UtcOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.0 < 0 { '-' } else { '+' };
        let minutes = self.0.unsigned_abs() / 60;
        write!(f, "{sign}{:02}:{:02}", minutes / 60, minutes % 60)
    }
}

/// One weekly window: on each of `days`, from `start` up to `end`, the
/// camera records in `mode`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleWindow {
    pub days: Vec<Weekday>,
    pub start: ClockTime,
    pub end: ClockTime,
    pub mode: RecordingMode,
}

impl ScheduleWindow {
    /// Whether the window covers minute `minute` of `day`.
    #[must_use]
    pub fn covers(&self, day: Weekday, minute: u16) -> bool {
        self.days.contains(&day) && self.start.minutes() <= minute && minute < self.end.minutes()
    }
}

/// A camera's weekly schedule. Outside every window the camera's own mode
/// applies.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordingSchedule {
    /// The offset the windows' times are read in; UTC when absent.
    #[serde(default)]
    pub utc_offset: UtcOffset,
    #[serde(default)]
    pub windows: Vec<ScheduleWindow>,
}

/// A camera's recording settings (`cameras.<label>.recording`, adr/0043).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordingSettings {
    /// The mode outside every schedule window.
    #[serde(default)]
    pub mode: RecordingMode,
    #[serde(default)]
    pub schedule: RecordingSchedule,
    /// Days to keep footage the mode keeps that overlaps no review item;
    /// `0` keeps it forever.
    #[serde(default = "default_continuous_days")]
    pub continuous_days: u32,
    /// Days to keep footage overlapping a review item, when longer than
    /// `continuous_days`; `0` keeps it forever.
    #[serde(default = "default_event_days")]
    pub event_days: u32,
    /// Most bytes of tiered footage the camera keeps; a chunk awaiting its
    /// tier is not counted. `0` is no quota.
    #[serde(default)]
    pub quota_bytes: u64,
    /// Seconds before a review item or motion whose footage is kept with
    /// it.
    #[serde(default = "default_roll_seconds")]
    pub pre_roll_seconds: u32,
    /// Seconds after a review item or motion whose footage is kept with it.
    #[serde(default = "default_roll_seconds")]
    pub post_roll_seconds: u32,
}

impl Default for RecordingSettings {
    fn default() -> Self {
        Self {
            mode: RecordingMode::default(),
            schedule: RecordingSchedule::default(),
            continuous_days: default_continuous_days(),
            event_days: default_event_days(),
            quota_bytes: 0,
            pre_roll_seconds: default_roll_seconds(),
            post_roll_seconds: default_roll_seconds(),
        }
    }
}

impl RecordingSettings {
    /// Continuous recording kept forever, with no quota: a camera added
    /// through the API until its settings are changed (adr/0043).
    #[must_use]
    pub fn keep_forever() -> Self {
        Self {
            continuous_days: 0,
            event_days: 0,
            ..Self::default()
        }
    }

    /// Whether any mode the camera can be in is `motion`, so its chain needs
    /// a motion gate to mark chunks.
    #[must_use]
    pub fn uses_motion(&self) -> bool {
        self.mode == RecordingMode::Motion
            || self
                .schedule
                .windows
                .iter()
                .any(|w| w.mode == RecordingMode::Motion)
    }
}

fn default_continuous_days() -> u32 {
    7
}

fn default_event_days() -> u32 {
    30
}

fn default_roll_seconds() -> u32 {
    10
}

/// The longest retention window: ten years.
const MAX_DAYS: u32 = 3650;
/// The longest pre- or post-roll: five minutes.
const MAX_ROLL_SECONDS: u32 = 300;

/// Load-time recording-settings validation, also applied by the REST
/// recording-settings operation before it persists an override.
pub fn validate_recording_settings(settings: &RecordingSettings) -> Result<(), ValidationError> {
    let invalid = |code: &'static str, what: String| {
        Err(ValidationError::new(code).with_message(format!("recording: {what}").into()))
    };
    if settings.continuous_days > MAX_DAYS || settings.event_days > MAX_DAYS {
        return invalid(
            "recording_days_out_of_range",
            format!("continuous_days and event_days must be in [0, {MAX_DAYS}]"),
        );
    }
    if settings.pre_roll_seconds > MAX_ROLL_SECONDS || settings.post_roll_seconds > MAX_ROLL_SECONDS
    {
        return invalid(
            "recording_roll_out_of_range",
            format!("pre_roll_seconds and post_roll_seconds must be in [0, {MAX_ROLL_SECONDS}]"),
        );
    }
    let windows = &settings.schedule.windows;
    for (i, window) in windows.iter().enumerate() {
        if window.days.is_empty() {
            return invalid(
                "recording_window_no_days",
                format!("schedule window {i} names no days"),
            );
        }
        let mut days = window.days.clone();
        days.sort_unstable();
        days.dedup();
        if days.len() != window.days.len() {
            return invalid(
                "recording_window_duplicate_day",
                format!("schedule window {i} names a day twice"),
            );
        }
        if window.start >= window.end {
            return invalid(
                "recording_window_empty",
                format!(
                    "schedule window {i} must start before it ends ({} is not before {}); split a window across midnight in two",
                    window.start, window.end
                ),
            );
        }
        for (j, other) in windows.iter().enumerate().skip(i + 1) {
            let shares_day = window.days.iter().any(|d| other.days.contains(d));
            if shares_day && window.start < other.end && other.start < window.end {
                return invalid(
                    "recording_window_overlap",
                    format!("schedule windows {i} and {j} overlap on a shared day"),
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn window(days: &[Weekday], start: &str, end: &str) -> ScheduleWindow {
        ScheduleWindow {
            days: days.to_vec(),
            start: ClockTime::try_from(start.to_string()).unwrap(),
            end: ClockTime::try_from(end.to_string()).unwrap(),
            mode: RecordingMode::Continuous,
        }
    }

    fn with_windows(windows: Vec<ScheduleWindow>) -> RecordingSettings {
        RecordingSettings {
            schedule: RecordingSchedule {
                utc_offset: UtcOffset::default(),
                windows,
            },
            ..RecordingSettings::default()
        }
    }

    fn code(settings: &RecordingSettings) -> Option<String> {
        validate_recording_settings(settings)
            .err()
            .map(|e| e.code.to_string())
    }

    #[test]
    fn modes_order_by_how_much_they_keep() {
        assert!(RecordingMode::Events < RecordingMode::Motion);
        assert!(RecordingMode::Motion < RecordingMode::Continuous);
    }

    #[test]
    fn clock_times_parse_to_the_minute_and_round_trip() {
        for (s, minutes) in [
            ("00:00", 0),
            ("08:30", 510),
            ("23:59", 1439),
            ("24:00", 1440),
        ] {
            let t = ClockTime::try_from(s.to_string()).unwrap();
            assert_eq!(t.minutes(), minutes);
            assert_eq!(t.to_string(), s);
        }
        for bad in ["24:01", "8:30", "08:60", "0830", "aa:bb", "-1:00", ""] {
            assert!(ClockTime::try_from(bad.to_string()).is_err(), "{bad}");
        }
    }

    #[test]
    fn offsets_parse_signed_and_round_trip() {
        for (s, seconds) in [("+00:00", 0), ("+05:30", 19_800), ("-08:00", -28_800)] {
            let o = UtcOffset::try_from(s.to_string()).unwrap();
            assert_eq!(o.seconds(), seconds);
            assert_eq!(o.to_string(), s);
        }
        assert_eq!(UtcOffset::try_from("Z".to_string()).unwrap().seconds(), 0);
        for bad in ["05:00", "+19:00", "+5:00", "UTC", ""] {
            assert!(UtcOffset::try_from(bad.to_string()).is_err(), "{bad}");
        }
    }

    #[test]
    fn defaults_record_continuously_for_a_week_and_events_for_a_month() {
        let s: RecordingSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(s, RecordingSettings::default());
        assert_eq!(s.mode, RecordingMode::Continuous);
        assert_eq!((s.continuous_days, s.event_days, s.quota_bytes), (7, 30, 0));
        assert!(validate_recording_settings(&s).is_ok());
    }

    #[test]
    fn settings_round_trip_through_json() {
        let s = RecordingSettings {
            mode: RecordingMode::Events,
            schedule: RecordingSchedule {
                utc_offset: UtcOffset::from_seconds(3600).unwrap(),
                windows: vec![ScheduleWindow {
                    mode: RecordingMode::Motion,
                    ..window(&[Weekday::Mon, Weekday::Fri], "08:00", "24:00")
                }],
            },
            quota_bytes: 1 << 30,
            ..RecordingSettings::default()
        };
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains(r#""utc_offset":"+01:00""#), "{json}");
        assert!(json.contains(r#""days":["mon","fri"]"#), "{json}");
        assert_eq!(serde_json::from_str::<RecordingSettings>(&json).unwrap(), s);
    }

    #[test]
    fn unknown_keys_are_refused() {
        assert!(serde_json::from_str::<RecordingSettings>(r#"{"retention_days": 7}"#).is_err());
    }

    #[test]
    fn days_and_rolls_are_bounded() {
        let mut s = RecordingSettings {
            event_days: MAX_DAYS + 1,
            ..RecordingSettings::default()
        };
        assert_eq!(code(&s).as_deref(), Some("recording_days_out_of_range"));
        s.event_days = MAX_DAYS;
        s.post_roll_seconds = MAX_ROLL_SECONDS + 1;
        assert_eq!(code(&s).as_deref(), Some("recording_roll_out_of_range"));
        s.post_roll_seconds = MAX_ROLL_SECONDS;
        assert_eq!(code(&s), None);
    }

    #[test]
    fn windows_need_days_once_each_and_a_start_before_their_end() {
        assert_eq!(
            code(&with_windows(vec![window(&[], "08:00", "09:00")])).as_deref(),
            Some("recording_window_no_days")
        );
        assert_eq!(
            code(&with_windows(vec![window(
                &[Weekday::Mon, Weekday::Mon],
                "08:00",
                "09:00"
            )]))
            .as_deref(),
            Some("recording_window_duplicate_day")
        );
        for (start, end) in [("09:00", "09:00"), ("22:00", "06:00")] {
            assert_eq!(
                code(&with_windows(vec![window(&[Weekday::Mon], start, end)])).as_deref(),
                Some("recording_window_empty"),
                "{start}-{end}"
            );
        }
    }

    #[test]
    fn windows_may_touch_but_not_overlap_on_a_shared_day() {
        let touching = with_windows(vec![
            window(&[Weekday::Mon], "08:00", "12:00"),
            window(&[Weekday::Mon], "12:00", "18:00"),
        ]);
        assert_eq!(code(&touching), None);
        let other_days = with_windows(vec![
            window(&[Weekday::Mon], "08:00", "12:00"),
            window(&[Weekday::Tue], "10:00", "18:00"),
        ]);
        assert_eq!(code(&other_days), None);
        let overlapping = with_windows(vec![
            window(&[Weekday::Mon, Weekday::Tue], "08:00", "12:00"),
            window(&[Weekday::Tue], "11:59", "18:00"),
        ]);
        assert_eq!(
            code(&overlapping).as_deref(),
            Some("recording_window_overlap")
        );
    }

    #[test]
    fn a_window_covers_its_start_but_not_its_end() {
        let w = window(&[Weekday::Wed], "08:00", "09:00");
        assert!(w.covers(Weekday::Wed, 480));
        assert!(w.covers(Weekday::Wed, 539));
        assert!(!w.covers(Weekday::Wed, 540));
        assert!(!w.covers(Weekday::Thu, 480));
    }

    #[test]
    fn motion_is_used_by_the_mode_or_any_window() {
        assert!(!RecordingSettings::default().uses_motion());
        let by_window = with_windows(vec![ScheduleWindow {
            mode: RecordingMode::Motion,
            ..window(&[Weekday::Sun], "00:00", "01:00")
        }]);
        assert!(by_window.uses_motion());
        let by_mode = RecordingSettings {
            mode: RecordingMode::Motion,
            ..RecordingSettings::default()
        };
        assert!(by_mode.uses_motion());
    }
}
