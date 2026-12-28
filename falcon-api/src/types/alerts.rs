//! Alerts (adr/0004, adr/0072): a user's rules over review items and
//! system faults, where their notifications go, the household's arming mode, and the
//! notifications raised.
//!
//! A time of day is a minute after local midnight, `0` to `1439`, at a
//! fixed UTC offset in minutes: the server keeps no time zone database
//! (adr/0023), so a client moves the offset when daylight saving starts
//! or ends.

mod arming;
mod notifications;

use jiff::Timestamp;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::review::ReviewSeverity;

pub use arming::{Arming, ArmingMode, ArmingTransition, QuietHours, SetArming, Weekday};
pub use notifications::{AlertDelivery, AlertNotification, AlertNotificationDetail, DeliveryState};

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
    /// A browser, or the web app on a Home Screen. Needs the `keys` of its
    /// `PushSubscription`.
    WebPush,
}

impl From<falcon_core::AlertChannelKind> for AlertChannelKind {
    fn from(k: falcon_core::AlertChannelKind) -> Self {
        match k {
            falcon_core::AlertChannelKind::Webhook => Self::Webhook,
            falcon_core::AlertChannelKind::UnifiedPush => Self::UnifiedPush,
            falcon_core::AlertChannelKind::WebPush => Self::WebPush,
        }
    }
}

impl From<AlertChannelKind> for falcon_core::AlertChannelKind {
    fn from(k: AlertChannelKind) -> Self {
        match k {
            AlertChannelKind::Webhook => Self::Webhook,
            AlertChannelKind::UnifiedPush => Self::UnifiedPush,
            AlertChannelKind::WebPush => Self::WebPush,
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
    /// An absolute `http` or `https` URL, at most 2048 characters. For
    /// `web_push`, the subscription's `endpoint`.
    pub url: String,
    /// For `web_push`, and only for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<PushSubscriptionKeys>,
}

/// The `keys` of a browser's `PushSubscription`, base64url.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct PushSubscriptionKeys {
    pub p256dh: String,
    pub auth: String,
}

/// What a browser subscribes to this server's alerts with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct PushKey {
    /// The `applicationServerKey`, base64url. It never changes.
    pub public_key: String,
}

/// A channel just created. A webhook's `secret` signs its deliveries and is
/// shown here once; other channels have none to show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct CreatedAlertChannel {
    pub channel: AlertChannel,
    pub secret: Option<String>,
}
