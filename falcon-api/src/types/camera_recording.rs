//! A camera's recording settings: its mode, weekly schedule and retention
//! tiers (adr/0043).

use falcon_core::{ClockTime, UtcOffset};
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::ZoneSource;

/// What footage retention keeps beyond the event tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum RecordingMode {
    /// Every chunk.
    Continuous,
    /// Chunks with motion, and their pre- and post-roll.
    Motion,
    /// Only chunks overlapping a review item.
    Events,
}

impl From<falcon_core::RecordingMode> for RecordingMode {
    fn from(m: falcon_core::RecordingMode) -> Self {
        match m {
            falcon_core::RecordingMode::Continuous => Self::Continuous,
            falcon_core::RecordingMode::Motion => Self::Motion,
            falcon_core::RecordingMode::Events => Self::Events,
        }
    }
}

impl From<RecordingMode> for falcon_core::RecordingMode {
    fn from(m: RecordingMode) -> Self {
        match m {
            RecordingMode::Continuous => Self::Continuous,
            RecordingMode::Motion => Self::Motion,
            RecordingMode::Events => Self::Events,
        }
    }
}

/// A day of the week.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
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

impl From<falcon_core::Weekday> for Weekday {
    fn from(d: falcon_core::Weekday) -> Self {
        match d {
            falcon_core::Weekday::Mon => Self::Mon,
            falcon_core::Weekday::Tue => Self::Tue,
            falcon_core::Weekday::Wed => Self::Wed,
            falcon_core::Weekday::Thu => Self::Thu,
            falcon_core::Weekday::Fri => Self::Fri,
            falcon_core::Weekday::Sat => Self::Sat,
            falcon_core::Weekday::Sun => Self::Sun,
        }
    }
}

impl From<Weekday> for falcon_core::Weekday {
    fn from(d: Weekday) -> Self {
        match d {
            Weekday::Mon => Self::Mon,
            Weekday::Tue => Self::Tue,
            Weekday::Wed => Self::Wed,
            Weekday::Thu => Self::Thu,
            Weekday::Fri => Self::Fri,
            Weekday::Sat => Self::Sat,
            Weekday::Sun => Self::Sun,
        }
    }
}

/// On each of `days`, from `start` up to `end`, the camera records in
/// `mode`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct ScheduleWindow {
    /// Non-empty, each day at most once.
    pub days: Vec<Weekday>,
    /// `HH:MM`, before `end`.
    pub start: String,
    /// `HH:MM`, `24:00` for the end of the day.
    pub end: String,
    pub mode: RecordingMode,
}

/// Weekly windows that switch the mode; outside every window the camera's
/// own mode applies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct RecordingSchedule {
    /// `+HH:MM` or `-HH:MM`, the fixed offset the windows are read in. It
    /// does not follow daylight saving time.
    pub utc_offset: String,
    /// Windows sharing a day may not overlap.
    pub windows: Vec<ScheduleWindow>,
}

/// A camera's effective recording settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct RecordingSettings {
    /// The mode outside every schedule window.
    pub mode: RecordingMode,
    pub schedule: RecordingSchedule,
    /// Days footage the mode keeps is kept; `0` keeps it forever.
    pub continuous_days: u32,
    /// Days footage overlapping a review item is kept, when longer than
    /// `continuous_days`; `0` keeps it forever.
    pub event_days: u32,
    /// Most bytes of footage the camera keeps; `0` is no quota.
    pub quota_bytes: u64,
    /// Seconds before an event or motion kept with it.
    pub pre_roll_seconds: u32,
    /// Seconds after an event or motion kept with it.
    pub post_roll_seconds: u32,
}

impl From<&falcon_core::RecordingSettings> for RecordingSettings {
    fn from(s: &falcon_core::RecordingSettings) -> Self {
        Self {
            mode: s.mode.into(),
            schedule: RecordingSchedule {
                utc_offset: s.schedule.utc_offset.to_string(),
                windows: s
                    .schedule
                    .windows
                    .iter()
                    .map(|w| ScheduleWindow {
                        days: w.days.iter().copied().map(Weekday::from).collect(),
                        start: w.start.to_string(),
                        end: w.end.to_string(),
                        mode: w.mode.into(),
                    })
                    .collect(),
            },
            continuous_days: s.continuous_days,
            event_days: s.event_days,
            quota_bytes: s.quota_bytes,
            pre_roll_seconds: s.pre_roll_seconds,
            post_roll_seconds: s.post_roll_seconds,
        }
    }
}

impl TryFrom<RecordingSettings> for falcon_core::RecordingSettings {
    /// What is malformed: a time or offset that does not parse.
    type Error = String;

    fn try_from(s: RecordingSettings) -> Result<Self, Self::Error> {
        let windows = s
            .schedule
            .windows
            .into_iter()
            .map(|w| {
                Ok(falcon_core::ScheduleWindow {
                    days: w.days.into_iter().map(Into::into).collect(),
                    start: ClockTime::try_from(w.start)?,
                    end: ClockTime::try_from(w.end)?,
                    mode: w.mode.into(),
                })
            })
            .collect::<Result<_, String>>()?;
        Ok(Self {
            mode: s.mode.into(),
            schedule: falcon_core::RecordingSchedule {
                utc_offset: UtcOffset::try_from(s.schedule.utc_offset)?,
                windows,
            },
            continuous_days: s.continuous_days,
            event_days: s.event_days,
            quota_bytes: s.quota_bytes,
            pre_roll_seconds: s.pre_roll_seconds,
            post_roll_seconds: s.post_roll_seconds,
        })
    }
}

/// A camera's effective recording settings and where they come from.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct CameraRecording {
    pub camera_id: Uuid,
    pub settings: RecordingSettings,
    /// `config`: the config file's, or for a camera added through the API,
    /// continuous recording kept forever. `api`: an override set here.
    pub source: ZoneSource,
}
