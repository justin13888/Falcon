//! A raised alert and the state of each channel's delivery of it.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::AlertChannel;
use super::trigger::AlertTrigger;
use crate::{
    AlertChannelId, AlertDeliveryId, AlertNotificationId, AlertRuleId, CameraId, ReviewItemId,
    UserId,
};

/// One thing a user was told: a review item or a fault a rule matched, or a
/// test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertNotification {
    pub id: AlertNotificationId,
    pub user_id: UserId,
    /// `None` for a test notification.
    pub rule_id: Option<AlertRuleId>,
    /// What raised it. `None` for a test notification, and for one
    /// journaled before triggers existed.
    #[serde(default)]
    pub trigger: Option<AlertTrigger>,
    /// `None` for a test notification and for a fault of a store.
    pub camera_id: Option<CameraId>,
    pub review_item_id: Option<ReviewItemId>,
    /// Which occurrence of a fault it tells of: a user is told of each one
    /// once. `None` when it tells of no fault.
    #[serde(default)]
    pub fault_key: Option<String>,
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
    pub zones: Vec<String>,
    /// Raised inside the rule's quiet hours: not pushed to phones.
    pub quiet: bool,
    pub test: bool,
    pub created_at: Timestamp,
}

/// Where a delivery stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    /// Waiting for its first attempt or a retry.
    Pending,
    Delivered,
    /// Refused for good, or out of attempts.
    Failed,
}

impl DeliveryState {
    /// The stored and wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Delivered => "delivered",
            Self::Failed => "failed",
        }
    }

    /// The inverse of [`Self::as_str`].
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(Self::Pending),
            "delivered" => Some(Self::Delivered),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// One notification owed to one channel: a row of the outbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertDelivery {
    pub id: AlertDeliveryId,
    pub notification_id: AlertNotificationId,
    pub channel_id: AlertChannelId,
    pub state: DeliveryState,
    /// Attempts made so far.
    pub attempts: u32,
    /// When a pending delivery is next tried.
    pub next_attempt_at: Timestamp,
    pub last_error: Option<String>,
    pub created_at: Timestamp,
    pub delivered_at: Option<Timestamp>,
}

/// A pending delivery that is due, with what sending it needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueDelivery {
    pub delivery: AlertDelivery,
    pub channel: AlertChannel,
    pub notification: AlertNotification,
}
