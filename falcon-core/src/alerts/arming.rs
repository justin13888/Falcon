//! When alerts are armed, and when they keep quiet.

use std::collections::BTreeSet;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

/// Minutes in a day: every minute-of-day field is below this.
pub const MINUTES_PER_DAY: u16 = 1440;

/// The most a UTC offset may be, in minutes either way.
pub const MAX_UTC_OFFSET_MINUTES: i32 = 18 * 60;

/// Who is at home, which decides the rules that fire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArmingMode {
    /// Someone is home: only rules armed for `home` fire.
    Home,
    /// Nobody is home: only rules armed for `away` fire.
    Away,
    /// Disarmed: no rule fires for a review item. Faults still raise
    /// alerts, except under a rule with
    /// [`faults_follow_arming`](super::AlertRule::faults_follow_arming).
    Off,
}

impl ArmingMode {
    /// The stored and wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Away => "away",
            Self::Off => "off",
        }
    }

    /// The inverse of [`Self::as_str`].
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "home" => Some(Self::Home),
            "away" => Some(Self::Away),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

/// A day of the week, Monday first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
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

impl Weekday {
    /// Every day, Monday first.
    pub const ALL: [Self; 7] = [
        Self::Monday,
        Self::Tuesday,
        Self::Wednesday,
        Self::Thursday,
        Self::Friday,
        Self::Saturday,
        Self::Sunday,
    ];

    /// The day `days` days after 1970-01-01, a Thursday.
    #[must_use]
    pub fn from_days_since_epoch(days: i64) -> Self {
        // `rem_euclid(7)` is in 0..7, so the index is always in bounds.
        let index = usize::try_from((days + 3).rem_euclid(7)).unwrap_or(0);
        Self::ALL.get(index).copied().unwrap_or(Self::Monday)
    }

    /// The weekday of a civil date.
    #[must_use]
    pub fn from_jiff(day: jiff::civil::Weekday) -> Self {
        match day {
            jiff::civil::Weekday::Monday => Self::Monday,
            jiff::civil::Weekday::Tuesday => Self::Tuesday,
            jiff::civil::Weekday::Wednesday => Self::Wednesday,
            jiff::civil::Weekday::Thursday => Self::Thursday,
            jiff::civil::Weekday::Friday => Self::Friday,
            jiff::civil::Weekday::Saturday => Self::Saturday,
            jiff::civil::Weekday::Sunday => Self::Sunday,
        }
    }
}

/// A scheduled switch of the arming mode: on each of `days`, at `minute`
/// after local midnight, the mode becomes `mode`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmingTransition {
    pub days: BTreeSet<Weekday>,
    /// Minutes after local midnight, below [`MINUTES_PER_DAY`].
    pub minute: u16,
    pub mode: ArmingMode,
}

/// The household's arming: the mode last set by hand, and a weekly schedule
/// that switches it. Whichever happened last, the manual set or the latest
/// scheduled transition, decides the mode in force.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmingState {
    /// The mode last set by hand.
    pub mode: ArmingMode,
    /// When it was set.
    pub set_at: Timestamp,
    /// The offset the schedule's times are local to.
    pub utc_offset_minutes: i32,
    pub schedule: Vec<ArmingTransition>,
}

impl Default for ArmingState {
    /// Armed away since the epoch, with no schedule: a fresh install
    /// alerts on every enabled rule.
    fn default() -> Self {
        Self {
            mode: ArmingMode::Away,
            set_at: Timestamp::UNIX_EPOCH,
            utc_offset_minutes: 0,
            schedule: Vec::new(),
        }
    }
}

/// A daily window in which a rule's notifications are quiet: recorded,
/// streamed and sent to webhooks, but not pushed to phones. A window whose
/// end precedes its start runs past midnight; one whose ends are equal is
/// empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuietHours {
    /// Minutes after local midnight the window opens.
    pub start_minute: u16,
    /// Minutes after local midnight the window closes, exclusive.
    pub end_minute: u16,
    pub utc_offset_minutes: i32,
}
