//! Alerts (adr/0004, adr/0072): a user's rules over review items and
//! system faults, where their notifications go, the household's arming mode, and the
//! notifications raised.
//!
//! A time of day is a minute after local midnight, `0` to `1439`, at a
//! fixed UTC offset in minutes: the server keeps no time zone database
//! (adr/0023), so a client moves the offset when daylight saving starts
//! or ends.

use jiff::Timestamp;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::review::ReviewSeverity;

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

/// What raises an alert.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum AlertTrigger {
    /// A review item.
    ReviewItem,
    /// A running camera has delivered no video for
    /// `camera_offline_seconds`.
    CameraOffline,
    /// A camera that was offline that long delivers video again.
    CameraOnline,
    /// A camera delivers video, and none of it has been stored for 30 s.
    RecordingGap,
    /// A store refuses or fails what is written to it.
    StorageFailure,
    /// A store short of room deleted footage before its camera's recording
    /// settings would have.
    FootageEvicted,
    /// An off-site copy is `replication_lag_seconds` behind.
    ReplicationLag,
}

impl From<falcon_core::AlertTrigger> for AlertTrigger {
    fn from(t: falcon_core::AlertTrigger) -> Self {
        match t {
            falcon_core::AlertTrigger::ReviewItem => Self::ReviewItem,
            falcon_core::AlertTrigger::CameraOffline => Self::CameraOffline,
            falcon_core::AlertTrigger::CameraOnline => Self::CameraOnline,
            falcon_core::AlertTrigger::RecordingGap => Self::RecordingGap,
            falcon_core::AlertTrigger::StorageFailure => Self::StorageFailure,
            falcon_core::AlertTrigger::FootageEvicted => Self::FootageEvicted,
            falcon_core::AlertTrigger::ReplicationLag => Self::ReplicationLag,
        }
    }
}

impl From<AlertTrigger> for falcon_core::AlertTrigger {
    fn from(t: AlertTrigger) -> Self {
        match t {
            AlertTrigger::ReviewItem => Self::ReviewItem,
            AlertTrigger::CameraOffline => Self::CameraOffline,
            AlertTrigger::CameraOnline => Self::CameraOnline,
            AlertTrigger::RecordingGap => Self::RecordingGap,
            AlertTrigger::StorageFailure => Self::StorageFailure,
            AlertTrigger::FootageEvicted => Self::FootageEvicted,
            AlertTrigger::ReplicationLag => Self::ReplicationLag,
        }
    }
}

/// Which review items and system faults notify the rule's owner. Each list
/// filters only when it is not empty, and matches when any of its values
/// does. `labels`, `zones` and `severities` filter review items alone, and
/// `cameras` and `camera_groups` do not filter `storage_failure` and
/// `replication_lag`, which concern every camera.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct AlertRule {
    pub id: Uuid,
    pub name: String,
    pub enabled: bool,
    /// What raises an alert under the rule; never empty.
    pub triggers: Vec<AlertTrigger>,
    /// Only these cameras; empty, with no `camera_groups`, is every camera
    /// the owner may see. Lists only cameras the owner is granted now
    /// (adr/0039).
    pub cameras: Vec<Uuid>,
    /// How many more cameras the rule names that its owner may no longer
    /// see. They stay silent, so a rule whose cameras are all withheld
    /// matches nothing; replacing the rule drops them.
    pub withheld_cameras: u32,
    /// Only cameras that belong, when the item is evaluated, to one of
    /// these groups (adr/0049); with `cameras`, one filter that passes a
    /// camera named in either. Lists only groups that still exist and that
    /// the owner may see now.
    pub camera_groups: Vec<Uuid>,
    /// How many more groups the rule names that were deleted or that its
    /// owner may no longer see. They match nothing, so a rule whose
    /// cameras and groups are all withheld matches nothing.
    pub withheld_camera_groups: u32,
    /// Only items that tracked one of these labels.
    pub labels: Vec<String>,
    /// Only items with an object counted in one of these zones.
    pub zones: Vec<String>,
    /// Never empty.
    pub severities: Vec<ReviewSeverity>,
    /// The modes the rule fires in: `home`, `away` or both. They limit
    /// faults only with `faults_follow_arming`.
    pub arming_modes: Vec<ArmingMode>,
    /// Whether faults, too, raise alerts only in `arming_modes`. When false
    /// they do in every mode, `off` included.
    pub faults_follow_arming: bool,
    /// How long a camera delivers no video before it is offline.
    pub camera_offline_seconds: u32,
    /// How old the oldest operation an off-site store is still owed must be
    /// for `replication_lag`.
    pub replication_lag_seconds: u32,
    /// After a notification, the same trigger is silent under this rule for
    /// this long: for the same camera, or altogether for
    /// `storage_failure`, `footage_evicted` and `replication_lag`. A fault
    /// that still lasts then raises its alert late, and the end of an
    /// outage the owner was told of is never held back.
    pub cooldown_seconds: u32,
    pub quiet_hours: Option<QuietHours>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl AlertRule {
    /// `r` as its owner sees it: only the cameras `visible` allows and the
    /// groups `visible_group` allows are named, the rest counted in
    /// `withheld_cameras` and `withheld_camera_groups`.
    pub(crate) fn present(
        r: falcon_core::AlertRule,
        visible: impl Fn(falcon_core::CameraId) -> bool,
        visible_group: impl Fn(falcon_core::CameraGroupId) -> bool,
    ) -> Self {
        let (cameras, withheld): (Vec<_>, Vec<_>) =
            r.cameras.into_iter().partition(|&c| visible(c));
        let (groups, withheld_groups): (Vec<_>, Vec<_>) =
            r.camera_groups.into_iter().partition(|&g| visible_group(g));
        Self {
            id: r.id.as_uuid(),
            name: r.name,
            enabled: r.enabled,
            triggers: r.triggers.into_iter().map(Into::into).collect(),
            cameras: cameras.into_iter().map(|c| c.as_uuid()).collect(),
            withheld_cameras: u32::try_from(withheld.len()).unwrap_or(u32::MAX),
            camera_groups: groups.into_iter().map(|g| g.as_uuid()).collect(),
            withheld_camera_groups: u32::try_from(withheld_groups.len()).unwrap_or(u32::MAX),
            labels: r.labels,
            zones: r.zones,
            severities: r.severities.into_iter().map(Into::into).collect(),
            arming_modes: r.arming_modes.into_iter().map(Into::into).collect(),
            faults_follow_arming: r.faults_follow_arming,
            camera_offline_seconds: r.camera_offline_seconds,
            replication_lag_seconds: r.replication_lag_seconds,
            cooldown_seconds: r.cooldown_seconds,
            quiet_hours: r.quiet_hours.map(Into::into),
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

/// A rule to create, or the whole of a rule to replace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct AlertRuleInput {
    /// 1 to 64 characters.
    pub name: String,
    /// Absent: enabled.
    pub enabled: Option<bool>,
    /// Absent: `review_item` only. Empty is refused.
    pub triggers: Option<Vec<AlertTrigger>>,
    /// Absent or empty, with no `camera_groups`: every camera the owner may
    /// see. Each must be one the owner is granted.
    pub cameras: Option<Vec<Uuid>>,
    /// Camera groups whose current members the rule hears about, besides
    /// `cameras`; at most 32. Each must be a group the owner may see.
    pub camera_groups: Option<Vec<Uuid>>,
    /// At most 32, each 1 to 64 characters.
    pub labels: Option<Vec<String>>,
    /// At most 32, each 1 to 64 characters.
    pub zones: Option<Vec<String>>,
    /// Absent: `alert` only. Empty is refused.
    pub severities: Option<Vec<ReviewSeverity>>,
    /// Absent: `away` only. Empty or `off` is refused.
    pub arming_modes: Option<Vec<ArmingMode>>,
    /// Absent: false, so faults raise alerts whatever the arming mode.
    pub faults_follow_arming: Option<bool>,
    /// `10` to `86400`. Absent: 30.
    pub camera_offline_seconds: Option<u32>,
    /// `60` to `2592000`, 30 days. Absent: 3600.
    pub replication_lag_seconds: Option<u32>,
    /// At most 86400. Absent: 60.
    pub cooldown_seconds: Option<u32>,
    pub quiet_hours: Option<QuietHours>,
}

/// How a channel delivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum AlertChannelKind {
    /// A JSON `POST` signed with the channel's secret
    /// (`X-Falcon-Signature: t=<unix seconds>,v1=<hex HMAC-SHA256 of
    /// "<t>.<body>">`).
    Webhook,
    /// A UnifiedPush endpoint on a self-hosted distributor such as ntfy.
    UnifiedPush,
}

impl From<falcon_core::AlertChannelKind> for AlertChannelKind {
    fn from(k: falcon_core::AlertChannelKind) -> Self {
        match k {
            falcon_core::AlertChannelKind::Webhook => Self::Webhook,
            falcon_core::AlertChannelKind::UnifiedPush => Self::UnifiedPush,
        }
    }
}

impl From<AlertChannelKind> for falcon_core::AlertChannelKind {
    fn from(k: AlertChannelKind) -> Self {
        match k {
            AlertChannelKind::Webhook => Self::Webhook,
            AlertChannelKind::UnifiedPush => Self::UnifiedPush,
        }
    }
}

/// Where a user's notifications are delivered. Its secret is never shown
/// again after creation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct AlertChannel {
    pub id: Uuid,
    pub name: String,
    pub kind: AlertChannelKind,
    pub url: String,
    pub created_at: Timestamp,
}

impl From<falcon_core::AlertChannel> for AlertChannel {
    fn from(c: falcon_core::AlertChannel) -> Self {
        Self {
            id: c.id.as_uuid(),
            name: c.name,
            kind: c.kind.into(),
            url: c.url,
            created_at: c.created_at,
        }
    }
}

/// A channel to create.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct CreateAlertChannel {
    /// 1 to 64 characters.
    pub name: String,
    /// A webhook needs the `admin` permission.
    pub kind: AlertChannelKind,
    /// An absolute `http` or `https` URL, at most 2048 characters.
    pub url: String,
}

/// A channel just created. A webhook's `secret` signs its deliveries and is
/// shown here once; a UnifiedPush channel has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct CreatedAlertChannel {
    pub channel: AlertChannel,
    pub secret: Option<String>,
}

/// A notification an alert rule raised, or a test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct AlertNotification {
    pub id: Uuid,
    /// Who it is for.
    pub user_id: Uuid,
    /// The rule that raised it; absent for a test.
    pub rule_id: Option<Uuid>,
    /// What raised it; absent for a test.
    pub trigger: Option<AlertTrigger>,
    /// Absent for a test and for a fault of a store.
    pub camera_id: Option<Uuid>,
    pub review_item_id: Option<Uuid>,
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
    pub zones: Vec<String>,
    /// Raised inside the rule's quiet hours: not pushed to phones.
    pub quiet: bool,
    /// Sent by `POST /api/alerts/test`.
    pub test: bool,
    pub created_at: Timestamp,
}

impl From<falcon_core::AlertNotification> for AlertNotification {
    fn from(n: falcon_core::AlertNotification) -> Self {
        Self {
            id: n.id.as_uuid(),
            user_id: n.user_id.as_uuid(),
            rule_id: n.rule_id.map(|r| r.as_uuid()),
            trigger: n.trigger.map(Into::into),
            camera_id: n.camera_id.map(|c| c.as_uuid()),
            review_item_id: n.review_item_id.map(|r| r.as_uuid()),
            title: n.title,
            body: n.body,
            labels: n.labels,
            zones: n.zones,
            quiet: n.quiet,
            test: n.test,
            created_at: n.created_at,
        }
    }
}

/// Where a delivery stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    /// Not yet delivered; retried at `next_attempt_at`.
    Pending,
    Delivered,
    /// Refused by the receiver, or out of attempts.
    Failed,
}

impl From<falcon_core::DeliveryState> for DeliveryState {
    fn from(s: falcon_core::DeliveryState) -> Self {
        match s {
            falcon_core::DeliveryState::Pending => Self::Pending,
            falcon_core::DeliveryState::Delivered => Self::Delivered,
            falcon_core::DeliveryState::Failed => Self::Failed,
        }
    }
}

/// One notification's delivery to one channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct AlertDelivery {
    pub id: Uuid,
    pub channel_id: Uuid,
    pub state: DeliveryState,
    pub attempts: u32,
    pub next_attempt_at: Timestamp,
    /// Why the last attempt did not deliver.
    pub last_error: Option<String>,
    pub created_at: Timestamp,
    pub delivered_at: Option<Timestamp>,
}

impl From<falcon_core::AlertDelivery> for AlertDelivery {
    fn from(d: falcon_core::AlertDelivery) -> Self {
        Self {
            id: d.id.as_uuid(),
            channel_id: d.channel_id.as_uuid(),
            state: d.state.into(),
            attempts: d.attempts,
            next_attempt_at: d.next_attempt_at,
            last_error: d.last_error,
            created_at: d.created_at,
            delivered_at: d.delivered_at,
        }
    }
}

/// A notification and how each of its deliveries stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct AlertNotificationDetail {
    pub notification: AlertNotification,
    pub deliveries: Vec<AlertDelivery>,
}
