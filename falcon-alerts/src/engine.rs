//! The rule engine (adr/0072): every review item the bus carries, and every
//! fault [`crate::FaultMonitor`] finds, is checked against every enabled
//! rule, and each user whose rule matches is notified once of it, through
//! SSE and their channels.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use falcon_core::{
    AlertAudience, AlertChannel, AlertChannelKind, AlertDelivery, AlertDeliveryId,
    AlertNotification, AlertNotificationId, AlertNotifier, AlertRule, AlertStore, AlertTrigger,
    CameraGroupId, CameraId, Clock, DeliveryState, Event, EventBus, EventPayload, EventStream,
    PortError, ReplicaBacklog, ReviewItemRow, UserId,
};
use jiff::{SignedDuration, Timestamp};
use metrics::counter;
use tokio::sync::Notify;
use tokio_stream::StreamExt as _;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::faults::{Fault, Heard};
use crate::rules::{describe, describe_fault, matches, matches_fault};

/// Turns review items and faults into notifications, and sends test
/// notifications.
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
    /// The rule notified of this trigger within its cooldown.
    Cooldown,
    /// The user was already notified about this item or fault.
    Duplicate,
}

/// What a rule matched.
#[derive(Debug, Clone, Copy)]
enum Subject<'a> {
    Item(&'a ReviewItemRow),
    Fault(&'a Fault),
}

impl Subject<'_> {
    fn trigger(self) -> AlertTrigger {
        match self {
            Self::Item(_) => AlertTrigger::ReviewItem,
            Self::Fault(fault) => fault.kind.trigger(),
        }
    }

    fn camera(self) -> Option<CameraId> {
        match self {
            Self::Item(item) => Some(item.camera_id),
            Self::Fault(fault) => fault.camera_id,
        }
    }

    /// `rule`'s notification of it, raised at `now`; `camera` names its
    /// camera.
    fn notification(self, rule: &AlertRule, camera: &str, now: Timestamp) -> AlertNotification {
        let ((title, body), item, fault_key) = match self {
            Self::Item(item) => (describe(rule, item, camera), Some(item), None),
            Self::Fault(fault) => (describe_fault(rule, fault, camera), None, Some(fault.key())),
        };
        AlertNotification {
            id: AlertNotificationId::new(),
            user_id: rule.user_id,
            rule_id: Some(rule.id),
            trigger: Some(self.trigger()),
            camera_id: self.camera(),
            review_item_id: item.map(|i| i.id),
            fault_key,
            title,
            body,
            labels: item.map(|i| i.labels.clone()).unwrap_or_default(),
            zones: item.map(|i| i.zones.clone()).unwrap_or_default(),
            quiet: rule.quiet_hours.is_some_and(|q| q.contains(now)),
            test: false,
            created_at: now,
        }
    }
}

/// What is read once for all the rules a subject is put to.
struct Evaluation<'a> {
    subject: Subject<'a>,
    now: Timestamp,
    audiences: HashMap<UserId, Option<AlertAudience>>,
    camera_name: Option<String>,
}

impl<'a> Evaluation<'a> {
    fn of(subject: Subject<'a>, now: Timestamp) -> Self {
        Self {
            subject,
            now,
            audiences: HashMap::new(),
            camera_name: None,
        }
    }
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
        let mut settled: HashSet<UserId> = HashSet::new();
        let mut raised = Vec::new();
        let rules = self.store.enabled_rules().await?;
        let groups = self.groups(&rules, Some(item.camera_id)).await?;
        let mut evaluation = Evaluation::of(Subject::Item(item), now);
        for rule in rules {
            if settled.contains(&rule.user_id) || !matches(&rule, item, &groups, mode) {
                continue;
            }
            match self.consider(&rule, &mut evaluation, false).await? {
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

    /// Notify every user one of whose rules matches `fault` and who has not
    /// `heard` of it, once: the oldest rule of a user that the fault counts
    /// for decides, cooldown permitting. Returns the notifications raised.
    ///
    /// # Errors
    ///
    /// The store's failure; notifications raised before it stand.
    pub(crate) async fn fault(
        &self,
        fault: &Fault,
        heard: &mut Heard,
    ) -> Result<Vec<AlertNotification>, PortError> {
        let trigger = fault.kind.trigger();
        let mut rules = self.store.enabled_rules().await?;
        rules.retain(|r| r.triggers.contains(&trigger) && !heard.users.contains(&r.user_id));
        if rules.is_empty() {
            return Ok(Vec::new());
        }
        let now = self.clock.now();
        let mode = self.store.arming().await?.effective_mode(now);
        let groups = self.groups(&rules, fault.camera_id).await?;
        let mut evaluation = Evaluation::of(Subject::Fault(fault), now);
        let mut raised = Vec::new();
        for rule in rules {
            let owed = fault.owed(rule.user_id);
            if heard.users.contains(&rule.user_id)
                || !matches_fault(&rule, fault, &groups, mode)
                || !(owed || fault.counts_for(&rule))
            {
                continue;
            }
            let reason = match self.consider(&rule, &mut evaluation, owed).await? {
                Ok(notification) => {
                    heard.users.insert(rule.user_id);
                    raised.push(notification);
                    continue;
                }
                Err(reason) => reason,
            };
            if reason == Suppressed::Duplicate {
                heard.users.insert(rule.user_id);
            }
            if heard.silent.insert(rule.id) {
                counter!("falcon_alerts_suppressed_total", "reason" => reason.as_str())
                    .increment(1);
            }
        }
        Ok(raised)
    }

    /// What each off-site store is still owed.
    pub(crate) async fn replica_backlogs(&self) -> Result<Vec<ReplicaBacklog>, PortError> {
        self.store.replica_backlogs().await
    }

    /// The groups `camera` belongs to now, read only when one of `rules` is
    /// scoped by group (adr/0049).
    async fn groups(
        &self,
        rules: &[AlertRule],
        camera: Option<CameraId>,
    ) -> Result<Vec<CameraGroupId>, PortError> {
        match camera {
            Some(camera) if rules.iter().any(|r| !r.camera_groups.is_empty()) => {
                self.store.camera_groups_of(camera).await
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Raise `rule`'s notification about the subject, unless something
    /// suppresses it. One that is `owed` waits for no cooldown.
    async fn consider(
        &self,
        rule: &AlertRule,
        evaluation: &mut Evaluation<'_>,
        owed: bool,
    ) -> Result<Result<AlertNotification, Suppressed>, PortError> {
        let Evaluation {
            subject,
            now,
            audiences,
            camera_name,
        } = evaluation;
        let (subject, now, camera) = (*subject, *now, subject.camera());
        let audience = match audiences.get(&rule.user_id) {
            Some(audience) => audience.clone(),
            None => {
                let audience = self.store.audience(rule.user_id).await?;
                audiences.insert(rule.user_id, audience.clone());
                audience
            }
        };
        // What befalls a store is every account's to know, as it is on the
        // event stream.
        if !audience.is_some_and(|a| camera.is_none_or(|c| a.allows(c))) {
            return Ok(Err(Suppressed::Audience));
        }
        let trigger = subject.trigger();
        let cooled = camera.filter(|_| trigger.cools_down_per_camera());
        if !owed
            && rule.cooldown_seconds > 0
            && let Some(last) = self.store.last_notified(rule.id, trigger, cooled).await?
            && now.duration_since(last)
                < SignedDuration::from_secs(i64::from(rule.cooldown_seconds))
        {
            return Ok(Err(Suppressed::Cooldown));
        }
        let name = match (&*camera_name, camera) {
            (Some(name), _) => name.clone(),
            (None, None) => String::new(),
            (None, Some(camera)) => {
                let name = self
                    .store
                    .camera_name(camera)
                    .await?
                    .unwrap_or_else(|| "a removed camera".to_owned());
                *camera_name = Some(name.clone());
                name
            }
        };
        let notification = subject.notification(rule, &name, now);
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
        let source = match (notification.test, &notification.fault_key) {
            (true, _) => "test",
            (false, Some(_)) => "fault",
            (false, None) => "rule",
        };
        counter!("falcon_alerts_notifications_total", "source" => source).increment(1);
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
            trigger: None,
            camera_id: None,
            review_item_id: None,
            fault_key: None,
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
