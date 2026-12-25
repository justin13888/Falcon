//! When alerts are armed, and when they keep quiet.

use jiff::Timestamp;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};

/// Who is home, which decides the rules that fire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum ArmingMode {
    /// Someone is home: only rules that list `home` fire.
    Home,
    /// Nobody is home: only rules that list `away` fire.
    Away,
    /// Disarmed: no rule fires for a review item. Faults still raise
    /// alerts, except under a rule with `faults_follow_arming`.
    Off,
}

impl From<falcon_core::ArmingMode> for ArmingMode {
    fn from(m: falcon_core::ArmingMode) -> Self {
        match m {
            falcon_core::ArmingMode::Home => Self::Home,
            falcon_core::ArmingMode::Away => Self::Away,
            falcon_core::ArmingMode::Off => Self::Off,
        }
    }
}

impl From<ArmingMode> for falcon_core::ArmingMode {
    fn from(m: ArmingMode) -> Self {
        match m {
            ArmingMode::Home => Self::Home,
            ArmingMode::Away => Self::Away,
            ArmingMode::Off => Self::Off,
        }
    }
}

/// A day of the week, local to the schedule's offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum Weekday {
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday,
}

impl From<falcon_core::Weekday> for Weekday {
    fn from(d: falcon_core::Weekday) -> Self {
        match d {
            falcon_core::Weekday::Monday => Self::Monday,
            falcon_core::Weekday::Tuesday => Self::Tuesday,
            falcon_core::Weekday::Wednesday => Self::Wednesday,
            falcon_core::Weekday::Thursday => Self::Thursday,
            falcon_core::Weekday::Friday => Self::Friday,
            falcon_core::Weekday::Saturday => Self::Saturday,
            falcon_core::Weekday::Sunday => Self::Sunday,
        }
    }
}

impl From<Weekday> for falcon_core::Weekday {
    fn from(d: Weekday) -> Self {
        match d {
            Weekday::Monday => Self::Monday,
            Weekday::Tuesday => Self::Tuesday,
            Weekday::Wednesday => Self::Wednesday,
            Weekday::Thursday => Self::Thursday,
            Weekday::Friday => Self::Friday,
            Weekday::Saturday => Self::Saturday,
            Weekday::Sunday => Self::Sunday,
        }
    }
}

/// On each of `days`, at `minute`, the mode becomes `mode`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct ArmingTransition {
    /// At least one.
    pub days: Vec<Weekday>,
    /// Minutes after local midnight, `0` to `1439`.
    pub minute: u16,
    pub mode: ArmingMode,
}

/// The household's arming: the mode set by hand, the schedule, and the
/// mode in force now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct Arming {
    /// The mode in force now: the latest scheduled transition when it came
    /// after `mode` was set, else `mode`.
    pub effective_mode: ArmingMode,
    /// The mode last set by hand.
    pub mode: ArmingMode,
    /// When `mode` was set.
    pub set_at: Timestamp,
    /// The schedule's offset from UTC, in minutes.
    pub utc_offset_minutes: i32,
    pub schedule: Vec<ArmingTransition>,
}

/// Set the arming mode by hand, and replace the schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct SetArming {
    /// In force from now until the next scheduled transition.
    pub mode: ArmingMode,
    /// `-1080` to `1080`; absent keeps the current offset.
    pub utc_offset_minutes: Option<i32>,
    /// At most 32 transitions; absent keeps the current schedule, empty
    /// clears it.
    pub schedule: Option<Vec<ArmingTransition>>,
}

/// A daily window in which a rule's notifications are quiet: recorded,
/// streamed and sent to webhooks, but not pushed to phones. A window whose
/// end is before its start wraps midnight; equal ends make it empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct QuietHours {
    /// Minutes after local midnight, `0` to `1439`.
    pub start_minute: u16,
    /// Minutes after local midnight, `0` to `1439`; not included.
    pub end_minute: u16,
    /// `-1080` to `1080`.
    pub utc_offset_minutes: i32,
}

impl From<falcon_core::QuietHours> for QuietHours {
    fn from(q: falcon_core::QuietHours) -> Self {
        Self {
            start_minute: q.start_minute,
            end_minute: q.end_minute,
            utc_offset_minutes: q.utc_offset_minutes,
        }
    }
}

impl From<QuietHours> for falcon_core::QuietHours {
    fn from(q: QuietHours) -> Self {
        Self {
            start_minute: q.start_minute,
            end_minute: q.end_minute,
            utc_offset_minutes: q.utc_offset_minutes,
        }
    }
}
