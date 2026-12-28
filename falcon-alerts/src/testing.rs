//! In-memory fakes of the alerting ports and a hand-driven clock, for the
//! engine's and the outbox's unit tests.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use falcon_core::{
    AlertAudience, AlertChannel, AlertChannelId, AlertDelivery, AlertDeliveryId, AlertNotification,
    AlertOutbox, AlertRule, AlertRuleId, AlertStore, AlertTrigger, ArmingState, CameraDelivery,
    CameraGroupId, CameraId, CameraWatch, Clock, DeliveryState, DueDelivery, PortError,
    ReplicaBacklog, UserId,
};
use jiff::{SignedDuration, Timestamp};

use crate::send::{Outcome, Sender};

/// A clock that moves only when told to.
#[derive(Debug)]
pub(crate) struct TestClock(Mutex<Timestamp>);

impl TestClock {
    pub(crate) fn at(now: Timestamp) -> Self {
        Self(Mutex::new(now))
    }

    pub(crate) fn advance(&self, by: SignedDuration) {
        let mut now = self.0.lock().unwrap();
        *now += by;
    }

    pub(crate) fn set(&self, to: Timestamp) {
        *self.0.lock().unwrap() = to;
    }
}

#[async_trait]
impl Clock for TestClock {
    fn now(&self) -> Timestamp {
        *self.0.lock().unwrap()
    }

    async fn sleep(&self, dur: Duration) {
        tokio::time::sleep(dur).await;
    }
}

/// Both alerting ports over plain collections, with the same dedup,
/// cooldown and claim semantics as the database.
#[derive(Debug, Default)]
pub(crate) struct FakeStore {
    pub(crate) rules: Mutex<Vec<AlertRule>>,
    pub(crate) audiences: Mutex<HashMap<UserId, AlertAudience>>,
    pub(crate) arming: Mutex<ArmingState>,
    pub(crate) cameras: Mutex<HashMap<CameraId, String>>,
    /// The groups each camera belongs to.
    pub(crate) groups: Mutex<HashMap<CameraId, Vec<CameraGroupId>>>,
    pub(crate) channels: Mutex<Vec<AlertChannel>>,
    pub(crate) notifications: Mutex<Vec<AlertNotification>>,
    pub(crate) deliveries: Mutex<Vec<AlertDelivery>>,
    pub(crate) backlogs: Mutex<Vec<ReplicaBacklog>>,
    /// Refuse the next notification to record.
    pub(crate) fail_next_record: Mutex<bool>,
}

impl FakeStore {
    pub(crate) fn notifications(&self) -> Vec<AlertNotification> {
        self.notifications.lock().unwrap().clone()
    }

    pub(crate) fn deliveries(&self) -> Vec<AlertDelivery> {
        self.deliveries.lock().unwrap().clone()
    }

    pub(crate) fn delivery(&self, id: AlertDeliveryId) -> AlertDelivery {
        self.deliveries()
            .into_iter()
            .find(|d| d.id == id)
            .expect("delivery")
    }

    fn update(&self, id: AlertDeliveryId, f: impl FnOnce(&mut AlertDelivery)) {
        if let Some(d) = self
            .deliveries
            .lock()
            .unwrap()
            .iter_mut()
            .find(|d| d.id == id)
        {
            f(d);
        }
    }
}

#[async_trait]
impl AlertStore for FakeStore {
    async fn enabled_rules(&self) -> Result<Vec<AlertRule>, PortError> {
        Ok(self
            .rules
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.enabled)
            .cloned()
            .collect())
    }

    async fn audience(&self, user: UserId) -> Result<Option<AlertAudience>, PortError> {
        Ok(self.audiences.lock().unwrap().get(&user).cloned())
    }

    async fn arming(&self) -> Result<ArmingState, PortError> {
        Ok(self.arming.lock().unwrap().clone())
    }

    async fn camera_name(&self, camera: CameraId) -> Result<Option<String>, PortError> {
        Ok(self.cameras.lock().unwrap().get(&camera).cloned())
    }

    async fn camera_groups_of(&self, camera: CameraId) -> Result<Vec<CameraGroupId>, PortError> {
        Ok(self
            .groups
            .lock()
            .unwrap()
            .get(&camera)
            .cloned()
            .unwrap_or_default())
    }

    async fn last_notified(
        &self,
        rule: AlertRuleId,
        trigger: AlertTrigger,
        camera: Option<CameraId>,
    ) -> Result<Option<Timestamp>, PortError> {
        Ok(self
            .notifications
            .lock()
            .unwrap()
            .iter()
            .filter(|n| n.rule_id == Some(rule) && n.trigger == Some(trigger))
            .filter(|n| camera.is_none() || n.camera_id == camera)
            .map(|n| n.created_at)
            .max())
    }

    async fn channels(&self, user: UserId) -> Result<Vec<AlertChannel>, PortError> {
        Ok(self
            .channels
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.user_id == user)
            .cloned()
            .collect())
    }

    async fn record_notification(
        &self,
        notification: &AlertNotification,
        deliveries: &[AlertDelivery],
    ) -> Result<bool, PortError> {
        if std::mem::take(&mut *self.fail_next_record.lock().unwrap()) {
            return Err(PortError::new(std::io::Error::other("database is locked")));
        }
        let mut stored = self.notifications.lock().unwrap();
        let of_user = |n: &&AlertNotification| n.user_id == notification.user_id;
        let duplicate = stored.iter().filter(of_user).any(|n| {
            (n.review_item_id.is_some() && n.review_item_id == notification.review_item_id)
                || (n.fault_key.is_some() && n.fault_key == notification.fault_key)
        });
        if duplicate {
            return Ok(false);
        }
        stored.push(notification.clone());
        self.deliveries
            .lock()
            .unwrap()
            .extend(deliveries.iter().cloned());
        Ok(true)
    }

    async fn replica_backlogs(&self) -> Result<Vec<ReplicaBacklog>, PortError> {
        Ok(self.backlogs.lock().unwrap().clone())
    }
}

/// Cameras that deliver what the test says.
#[derive(Debug, Default)]
pub(crate) struct FakeCameras(pub(crate) Mutex<Vec<CameraDelivery>>);

impl CameraWatch for FakeCameras {
    fn deliveries(&self) -> Vec<CameraDelivery> {
        self.0.lock().unwrap().clone()
    }
}

#[async_trait]
impl AlertOutbox for FakeStore {
    async fn due(&self, now: Timestamp, limit: u32) -> Result<Vec<DueDelivery>, PortError> {
        let mut due: Vec<_> = self
            .deliveries()
            .into_iter()
            .filter(|d| d.state == DeliveryState::Pending && d.next_attempt_at <= now)
            .collect();
        let notifications = self.notifications();
        let test = |d: &AlertDelivery| {
            notifications
                .iter()
                .any(|n| n.id == d.notification_id && n.test)
        };
        due.sort_by_key(|d| (test(d), d.next_attempt_at, d.id));
        let channels = self.channels.lock().unwrap().clone();
        Ok(due
            .into_iter()
            .take(limit as usize)
            .filter_map(|delivery| {
                Some(DueDelivery {
                    channel: channels
                        .iter()
                        .find(|c| c.id == delivery.channel_id)?
                        .clone(),
                    notification: notifications
                        .iter()
                        .find(|n| n.id == delivery.notification_id)?
                        .clone(),
                    delivery,
                })
            })
            .collect())
    }

    async fn claim(
        &self,
        id: AlertDeliveryId,
        seen: Timestamp,
        lease_until: Timestamp,
    ) -> Result<bool, PortError> {
        let mut won = false;
        self.update(id, |d| {
            if d.state == DeliveryState::Pending && d.next_attempt_at == seen {
                d.next_attempt_at = lease_until;
                won = true;
            }
        });
        Ok(won)
    }

    async fn delivered(
        &self,
        id: AlertDeliveryId,
        attempts: u32,
        at: Timestamp,
    ) -> Result<(), PortError> {
        self.update(id, |d| {
            d.state = DeliveryState::Delivered;
            d.attempts = attempts;
            d.delivered_at = Some(at);
            d.last_error = None;
        });
        Ok(())
    }

    async fn failed(
        &self,
        id: AlertDeliveryId,
        attempts: u32,
        retry_at: Option<Timestamp>,
        error: &str,
    ) -> Result<(), PortError> {
        self.update(id, |d| {
            d.attempts = attempts;
            d.last_error = Some(error.to_owned());
            match retry_at {
                Some(at) => d.next_attempt_at = at,
                None => d.state = DeliveryState::Failed,
            }
        });
        Ok(())
    }

    async fn drop_channel(&self, id: AlertChannelId) -> Result<(), PortError> {
        self.channels.lock().unwrap().retain(|c| c.id != id);
        self.deliveries
            .lock()
            .unwrap()
            .retain(|d| d.channel_id != id);
        Ok(())
    }

    async fn prune_before(&self, cutoff: Timestamp) -> Result<u64, PortError> {
        let mut stored = self.notifications.lock().unwrap();
        let before = stored.len();
        stored.retain(|n| n.created_at >= cutoff);
        let kept: Vec<_> = stored.iter().map(|n| n.id).collect();
        self.deliveries
            .lock()
            .unwrap()
            .retain(|d| kept.contains(&d.notification_id));
        Ok((before - stored.len()) as u64)
    }
}

/// A sender that answers from a script, then `Delivered`, counting calls.
#[derive(Debug, Default)]
pub(crate) struct ScriptedSender {
    pub(crate) script: Mutex<VecDeque<Outcome>>,
    pub(crate) calls: Mutex<Vec<AlertDeliveryId>>,
}

impl ScriptedSender {
    pub(crate) fn answering(outcomes: impl IntoIterator<Item = Outcome>) -> Self {
        Self {
            script: Mutex::new(outcomes.into_iter().collect()),
            calls: Mutex::default(),
        }
    }

    pub(crate) fn calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

#[async_trait]
impl Sender for ScriptedSender {
    async fn send(&self, due: &DueDelivery, _now: Timestamp) -> Outcome {
        self.calls.lock().unwrap().push(due.delivery.id);
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Outcome::Delivered)
    }
}
