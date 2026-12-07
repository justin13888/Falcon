//! The rule engine (adr/0043): every review item the bus carries is
//! checked against every enabled rule, and each user whose rule matches is
//! notified once per item, through SSE and their channels.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use falcon_core::{
    AlertAudience, AlertChannel, AlertChannelKind, AlertDelivery, AlertDeliveryId,
    AlertNotification, AlertNotificationId, AlertNotifier, AlertRule, AlertStore, Clock,
    DeliveryState, Event, EventBus, EventPayload, EventStream, PortError, ReviewItemRow, UserId,
};
use jiff::{SignedDuration, Timestamp};
use metrics::counter;
use tokio::sync::Notify;
use tokio_stream::StreamExt as _;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::rules::{describe, matches};

/// Turns review items into notifications, and sends test notifications.
pub struct AlertEngine {
    store: Arc<dyn AlertStore>,
    bus: Arc<dyn EventBus>,
    clock: Arc<dyn Clock>,
    /// Woken whenever deliveries are recorded, so the outbox sends them
    /// without waiting for its next poll.
    outbox_wake: Arc<Notify>,
}

impl std::fmt::Debug for AlertEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AlertEngine").finish_non_exhaustive()
    }
}

/// Why a matching rule raised nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Suppressed {
    /// The rule's user may not see the camera, or no longer exists.
    Audience,
    /// The rule notified about this camera within its cooldown.
    Cooldown,
    /// The user was already notified about this item.
    Duplicate,
}

impl Suppressed {
    fn as_str(self) -> &'static str {
        match self {
            Self::Audience => "audience",
            Self::Cooldown => "cooldown",
            Self::Duplicate => "duplicate",
        }
    }
}

impl AlertEngine {
    #[must_use]
    pub fn new(
        store: Arc<dyn AlertStore>,
        bus: Arc<dyn EventBus>,
        clock: Arc<dyn Clock>,
        outbox_wake: Arc<Notify>,
    ) -> Self {
        Self {
            store,
            bus,
            clock,
            outbox_wake,
        }
    }

    /// Evaluate every review item `events` carries until `cancel` fires or
    /// the bus closes. Takes a subscription rather than the bus, so the
    /// caller subscribes before spawning this and misses nothing.
    pub async fn run(self: Arc<Self>, mut events: EventStream, cancel: CancellationToken) {
        info!("alert engine started");
        loop {
            let next = tokio::select! {
                () = cancel.cancelled() => break,
                next = events.next() => next,
            };
            let Some(event) = next else { break };
            match event.payload {
                EventPayload::ReviewItem(item) => {
                    if let Err(e) = self.review_item(&item).await {
                        warn!(error = %e, review_item_id = %item.id, "alert evaluation failed");
                        counter!("falcon_alerts_evaluation_failures_total").increment(1);
                    }
                }
                EventPayload::Lagged { lost } => {
                    warn!(
                        lost,
                        "alert engine lagged the bus; review item updates lost"
                    );
                    counter!("falcon_alerts_lagged_events_total").increment(lost);
                }
                _ => {}
            }
        }
        info!("alert engine stopped");
    }

    /// Notify every user one of whose rules matches `item`, once per item:
    /// the oldest matching rule of a user decides, cooldown permitting.
    /// Returns the notifications raised.
    ///
    /// # Errors
    ///
    /// The store's failure; notifications raised before it stand.
    pub async fn review_item(
        &self,
        item: &ReviewItemRow,
    ) -> Result<Vec<AlertNotification>, PortError> {
        let now = self.clock.now();
        let mode = self.store.arming().await?.effective_mode(now);
        let mut audiences: HashMap<UserId, Option<AlertAudience>> = HashMap::new();
        let mut settled: HashSet<UserId> = HashSet::new();
        let mut camera_name = None;
        let mut raised = Vec::new();
        let rules = self.store.enabled_rules().await?;
        // The camera's groups as they are now, read once and only when a
        // rule is scoped by group (adr/0049).
        let groups = if rules.iter().any(|r| !r.camera_groups.is_empty()) {
            self.store.camera_groups_of(item.camera_id).await?
        } else {
            Vec::new()
        };
        for rule in rules {
            if settled.contains(&rule.user_id) || !matches(&rule, item, &groups, mode) {
                continue;
            }
            match self
                .consider(&rule, item, now, &mut audiences, &mut camera_name)
                .await?
            {
                Ok(notification) => {
                    settled.insert(rule.user_id);
                    raised.push(notification);
                }
                Err(Suppressed::Duplicate) => {
                    settled.insert(rule.user_id);
                    counter!("falcon_alerts_suppressed_total", "reason" => "duplicate")
                        .increment(1);
                }
                Err(reason) => {
                    counter!("falcon_alerts_suppressed_total", "reason" => reason.as_str())
                        .increment(1);
                }
            }
        }
        Ok(raised)
    }

    /// Raise `rule`'s notification about `item`, unless something
    /// suppresses it.
    async fn consider(
        &self,
        rule: &AlertRule,
        item: &ReviewItemRow,
        now: Timestamp,
        audiences: &mut HashMap<UserId, Option<AlertAudience>>,
        camera_name: &mut Option<String>,
    ) -> Result<Result<AlertNotification, Suppressed>, PortError> {
        let audience = match audiences.get(&rule.user_id) {
            Some(audience) => audience.clone(),
            None => {
                let audience = self.store.audience(rule.user_id).await?;
                audiences.insert(rule.user_id, audience.clone());
                audience
            }
        };
        if !audience.is_some_and(|a| a.allows(item.camera_id)) {
            return Ok(Err(Suppressed::Audience));
        }
        if rule.cooldown_seconds > 0
            && let Some(last) = self.store.last_notified(rule.id, item.camera_id).await?
            && now.duration_since(last)
                < SignedDuration::from_secs(i64::from(rule.cooldown_seconds))
        {
            return Ok(Err(Suppressed::Cooldown));
        }
        let camera = match camera_name {
            Some(name) => name.clone(),
            None => {
                let name = self
                    .store
                    .camera_name(item.camera_id)
                    .await?
                    .unwrap_or_else(|| "a removed camera".to_owned());
                *camera_name = Some(name.clone());
                name
            }
        };
        let (title, body) = describe(rule, item, &camera);
        let quiet = rule.quiet_hours.is_some_and(|q| q.contains(now));
        let notification = AlertNotification {
            id: AlertNotificationId::new(),
            user_id: rule.user_id,
            rule_id: Some(rule.id),
            camera_id: Some(item.camera_id),
            review_item_id: Some(item.id),
            title,
            body,
            labels: item.labels.clone(),
            zones: item.zones.clone(),
            quiet,
            test: false,
            created_at: now,
        };
        if self.raise(&notification).await? {
            Ok(Ok(notification))
        } else {
            Ok(Err(Suppressed::Duplicate))
        }
    }

    /// Record `notification` with a delivery to each of its user's
    /// channels (UnifiedPush left out when it is quiet), then stream it and
    /// wake the outbox. Returns `false` when it was a duplicate.
    async fn raise(&self, notification: &AlertNotification) -> Result<bool, PortError> {
        let channels = self.store.channels(notification.user_id).await?;
        let deliveries = deliveries(notification, &channels);
        if !self
            .store
            .record_notification(notification, &deliveries)
            .await?
        {
            return Ok(false);
        }
        self.bus.publish(Event::new(EventPayload::AlertNotification(
            notification.clone(),
        )));
        if !deliveries.is_empty() {
            self.outbox_wake.notify_one();
        }
        counter!("falcon_alerts_notifications_total",
            "source" => if notification.test { "test" } else { "rule" })
        .increment(1);
        Ok(true)
    }
}

/// The deliveries `notification` owes: one per channel, due now, except
/// UnifiedPush during quiet hours.
fn deliveries(notification: &AlertNotification, channels: &[AlertChannel]) -> Vec<AlertDelivery> {
    channels
        .iter()
        .filter(|c| !(notification.quiet && c.kind == AlertChannelKind::UnifiedPush))
        .map(|c| AlertDelivery {
            id: AlertDeliveryId::new(),
            notification_id: notification.id,
            channel_id: c.id,
            state: DeliveryState::Pending,
            attempts: 0,
            next_attempt_at: notification.created_at,
            last_error: None,
            created_at: notification.created_at,
            delivered_at: None,
        })
        .collect()
}

#[async_trait]
impl AlertNotifier for AlertEngine {
    async fn send_test(&self, user: UserId) -> Result<AlertNotification, PortError> {
        let notification = AlertNotification {
            id: AlertNotificationId::new(),
            user_id: user,
            rule_id: None,
            camera_id: None,
            review_item_id: None,
            title: "Test notification".to_owned(),
            body: "Falcon alerts reach this device.".to_owned(),
            labels: Vec::new(),
            zones: Vec::new(),
            quiet: false,
            test: true,
            created_at: self.clock.now(),
        };
        // A test has no review item, so it is never a duplicate.
        self.raise(&notification).await?;
        Ok(notification)
    }
}

#[cfg(test)]
mod tests;
