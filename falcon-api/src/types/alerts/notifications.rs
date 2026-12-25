//! Raised alerts and each channel's delivery of them.

use jiff::Timestamp;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::AlertTrigger;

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
