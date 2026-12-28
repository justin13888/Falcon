//! Alerting (adr/0004, adr/0072): per-user rules over review items and
//! faults of the system, the household's arming mode, and the notifications
//! and deliveries the rules produce.
//!
//! `falcon-alerts` evaluates rules and drains the delivery outbox through
//! the [`AlertStore`] and [`AlertOutbox`] ports, which `falcon-db`
//! implements; the API sends a test notification through [`AlertNotifier`],
//! which `falcon-alerts` implements (adr/0077). Times of day are minutes
//! after local midnight at a fixed UTC offset: no time zone database is
//! compiled in (adr/0023).

mod arming;
mod delivery;
mod push;
mod schedule;
mod trigger;

pub use push::{PushKeys, PushServer};
pub use trigger::{
    AlertTrigger, CameraDelivery, CameraWatch, MIN_CAMERA_OFFLINE_SECONDS,
    MIN_REPLICATION_LAG_SECONDS, ReplicaBacklog,
};

use std::collections::BTreeSet;

use async_trait::async_trait;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    AlertChannelId, AlertDeliveryId, AlertRuleId, CameraGroupId, CameraId, PortError,
    ReviewSeverity, UserId,
};

pub use arming::{
    ArmingMode, ArmingState, ArmingTransition, MAX_UTC_OFFSET_MINUTES, MINUTES_PER_DAY, QuietHours,
    Weekday,
};
pub use delivery::{AlertDelivery, AlertNotification, DeliveryState, DueDelivery};

/// One user's rule: which review items and faults to be told about, and
/// when.
///
/// Every list filter is "any of"; an empty one matches everything. The
/// labels, zones and severities are properties of a review item and filter
/// no fault.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlertRule {
    pub id: AlertRuleId,
    pub user_id: UserId,
    pub name: String,
    pub enabled: bool,
    /// What raises an alert under this rule; never empty.
    pub triggers: Vec<AlertTrigger>,
    /// Cameras the item's or fault's camera may be. With `camera_groups`,
    /// one filter: it passes when its camera is named here or belongs now
    /// to a group named there, and both empty pass every camera. A fault of
    /// a store concerns every camera and passes either way.
    pub cameras: Vec<CameraId>,
    /// Camera groups (adr/0049) whose current members the item's camera
    /// may be. A group deleted since matches nothing.
    #[serde(default)]
    pub camera_groups: Vec<CameraGroupId>,
    /// Object labels, any of which the item must have tracked.
    pub labels: Vec<String>,
    /// Zones, any of which an object of the item must have counted in.
    pub zones: Vec<String>,
    /// Severities the item may have; never empty.
    pub severities: Vec<ReviewSeverity>,
    /// Arming modes the rule fires in; never empty, never `off`. Faults
    /// ignore them unless `faults_follow_arming`.
    pub arming_modes: Vec<ArmingMode>,
    /// Whether `arming_modes` limits faults as it does review items. By
    /// default a fault raises an alert in every mode, `off` included.
    pub faults_follow_arming: bool,
    /// How long a camera must have delivered no video to be offline.
    pub camera_offline_seconds: u32,
    /// How old the oldest operation an off-site store is owed must be for
    /// replication to lag.
    pub replication_lag_seconds: u32,
    /// The least time between two notifications of this rule for one
    /// trigger, and for one camera where the trigger is a camera's.
    pub cooldown_seconds: u32,
    pub quiet_hours: Option<QuietHours>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// Where a channel delivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertChannelKind {
    /// An HTTP endpoint that receives each notification as JSON signed with
    /// HMAC-SHA256.
    Webhook,
    /// A UnifiedPush endpoint on a self-hosted distributor such as ntfy.
    UnifiedPush,
    /// A browser, or a web app on a Home Screen, through its maker's push
    /// service. Messages are encrypted for that browser alone.
    WebPush,
}

impl AlertChannelKind {
    /// The stored and wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Webhook => "webhook",
            Self::UnifiedPush => "unified_push",
            Self::WebPush => "web_push",
        }
    }

    /// The inverse of [`Self::as_str`].
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "webhook" => Some(Self::Webhook),
            "unified_push" => Some(Self::UnifiedPush),
            "web_push" => Some(Self::WebPush),
            _ => None,
        }
    }
}

/// One user's subscription to push-style delivery. Every connected client
/// of the user also receives each notification over SSE, with no channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertChannel {
    pub id: AlertChannelId,
    pub user_id: UserId,
    pub name: String,
    pub kind: AlertChannelKind,
    pub url: String,
    /// The webhook's signing key, or a browser's [`PushKeys`]; `None` for
    /// UnifiedPush.
    pub secret: Option<String>,
    pub created_at: Timestamp,
}

/// The cameras a user may be told about (adr/0039).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlertAudience {
    /// Every camera: admins and accounts with `all_cameras`.
    All,
    /// Only the account's grants.
    Only(BTreeSet<CameraId>),
}

impl AlertAudience {
    #[must_use]
    pub fn allows(&self, camera: CameraId) -> bool {
        match self {
            Self::All => true,
            Self::Only(set) => set.contains(&camera),
        }
    }
}

/// What the rule engine reads and writes.
#[async_trait]
pub trait AlertStore: Send + Sync + 'static {
    /// Every enabled rule, of every user, oldest first.
    async fn enabled_rules(&self) -> Result<Vec<AlertRule>, PortError>;
    /// The cameras `user` may see now, or `None` when the account is gone
    /// or disabled.
    async fn audience(&self, user: UserId) -> Result<Option<AlertAudience>, PortError>;
    /// The household's arming, or the default when it was never set.
    async fn arming(&self) -> Result<ArmingState, PortError>;
    /// A camera's name, or `None` when it no longer exists.
    async fn camera_name(&self, camera: CameraId) -> Result<Option<String>, PortError>;
    /// The camera groups `camera` belongs to now (adr/0049).
    async fn camera_groups_of(&self, camera: CameraId) -> Result<Vec<CameraGroupId>, PortError>;
    /// When `rule` last notified of `trigger`, about `camera` or, when it
    /// is `None`, about anything.
    async fn last_notified(
        &self,
        rule: AlertRuleId,
        trigger: AlertTrigger,
        camera: Option<CameraId>,
    ) -> Result<Option<Timestamp>, PortError>;
    /// `user`'s delivery channels.
    async fn channels(&self, user: UserId) -> Result<Vec<AlertChannel>, PortError>;
    /// Record `notification` with its `deliveries`, atomically. Returns
    /// `false`, writing nothing, when its user was already notified about
    /// its review item or its fault.
    async fn record_notification(
        &self,
        notification: &AlertNotification,
        deliveries: &[AlertDelivery],
    ) -> Result<bool, PortError>;
    /// What each off-site store is still owed; one owed nothing live is
    /// left out.
    async fn replica_backlogs(&self) -> Result<Vec<ReplicaBacklog>, PortError>;
}

/// The delivery outbox the sender drains.
#[async_trait]
pub trait AlertOutbox: Send + Sync + 'static {
    /// Up to `limit` pending deliveries due at `now`: rules' notifications
    /// before test ones, so tests never hold the outbox ahead of a real
    /// alert, then earliest first.
    async fn due(&self, now: Timestamp, limit: u32) -> Result<Vec<DueDelivery>, PortError>;
    /// Take `id` for an attempt by moving its next attempt to
    /// `lease_until`, if it is still pending at `seen`. Returns whether this
    /// caller took it: of two workers that read it due, one does.
    async fn claim(
        &self,
        id: AlertDeliveryId,
        seen: Timestamp,
        lease_until: Timestamp,
    ) -> Result<bool, PortError>;
    /// The attempt numbered `attempts` succeeded at `at`.
    async fn delivered(
        &self,
        id: AlertDeliveryId,
        attempts: u32,
        at: Timestamp,
    ) -> Result<(), PortError>;
    /// The attempt numbered `attempts` failed with `error`: retry at
    /// `retry_at`, or give up when it is `None`.
    async fn failed(
        &self,
        id: AlertDeliveryId,
        attempts: u32,
        retry_at: Option<Timestamp>,
        error: &str,
    ) -> Result<(), PortError>;
    /// Delete a channel nobody is behind any more, with what is still owed
    /// to it. One already gone is no error.
    async fn drop_channel(&self, id: AlertChannelId) -> Result<(), PortError>;
    /// Delete notifications raised before `cutoff`, with their deliveries.
    async fn prune_before(&self, cutoff: Timestamp) -> Result<u64, PortError>;
}

/// Sends a user a test notification through every channel and SSE.
#[async_trait]
pub trait AlertNotifier: Send + Sync + 'static {
    /// Record and send a test notification to `user`.
    async fn send_test(&self, user: UserId) -> Result<AlertNotification, PortError>;
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
